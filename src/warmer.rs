use std::collections::HashSet;
use std::time::Duration;

use hyper::body::HttpBody;
use hyper::header::{ACCEPT, CACHE_CONTROL, CONTENT_TYPE};
use hyper::{Body, Method, Request, StatusCode, Uri};
use serde::Deserialize;
use serde_json::json;

use crate::config::{
    DEFAULT_BLOB_HEADER_TIMEOUT_SECS, DEFAULT_BLOB_IDLE_TIMEOUT_SECS, DEFAULT_MANIFEST_TIMEOUT_SECS,
};
use crate::proxy::{build_http_client, run_with_optional_timeout, HttpClient, FULL_MANIFEST_ACCEPT};
use crate::state::parse_image_spec;

#[derive(Debug, Default, Deserialize)]
struct PlatformInfo {
    #[serde(default)]
    os: String,
    #[serde(default)]
    architecture: String,
}

#[derive(Debug, Default, Deserialize)]
struct IndexDescriptor {
    #[serde(default)]
    digest: String,
    platform: Option<PlatformInfo>,
}

#[derive(Debug, Default, Deserialize)]
struct BlobDescriptor {
    #[serde(default)]
    digest: String,
}

#[derive(Debug, Default, Deserialize)]
struct FsLayerDescriptor {
    #[serde(default, rename = "blobSum")]
    blob_sum: String,
}

#[derive(Debug, Default, Deserialize)]
struct ManifestDocument {
    manifests: Option<Vec<IndexDescriptor>>,
    config: Option<BlobDescriptor>,
    layers: Option<Vec<BlobDescriptor>>,
    #[serde(rename = "fsLayers")]
    fs_layers: Option<Vec<FsLayerDescriptor>>,
}

pub fn detect_oci_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "arm",
        "powerpc64" => "ppc64le",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        other => other,
    }
}

pub async fn fetch_local_status(base_url: &str) -> Result<String, String> {
    let client = build_http_client();
    let url = format!("{base_url}/v2/_easy_mirror/status?format=brief");
    let uri: Uri = url.parse().map_err(|e| format!("invalid status URI: {e}"))?;
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .map_err(|e| format!("request build error: {e}"))?;

    let resp = tokio::time::timeout(Duration::from_secs(5), client.request(req))
        .await
        .map_err(|_| format!("timeout connecting to gateway at {base_url}"))?
        .map_err(|e| format!("failed connecting to gateway at {base_url}: {e}"))?;

    if resp.status() != StatusCode::OK {
        return Err(format!("gateway returned HTTP {}", resp.status()));
    }

    let bytes = hyper::body::to_bytes(resp.into_body())
        .await
        .map_err(|e| format!("failed reading status response: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn warm_images(base_url: &str, images: &[String], all_arch: bool) -> Result<(), String> {
    warm_images_with_timeouts(
        base_url,
        images,
        all_arch,
        DEFAULT_MANIFEST_TIMEOUT_SECS,
        DEFAULT_BLOB_HEADER_TIMEOUT_SECS,
        DEFAULT_BLOB_IDLE_TIMEOUT_SECS,
    )
    .await
}

pub async fn warm_images_with_timeouts(
    base_url: &str,
    images: &[String],
    all_arch: bool,
    manifest_timeout_secs: u64,
    blob_header_timeout_secs: u64,
    blob_idle_timeout_secs: u64,
) -> Result<(), String> {
    let client = build_http_client();
    let mut failures = 0usize;

    for img in images {
        if let Err(err) = warm_single_image(
            &client,
            base_url,
            img,
            all_arch,
            manifest_timeout_secs,
            blob_header_timeout_secs,
            blob_idle_timeout_secs,
        )
        .await
        {
            eprintln!("  [ERROR] Failed to warm '{img}': {err}");
            failures += 1;
        }
    }

    if failures > 0 {
        Err(format!("{failures} image(s) failed to warm"))
    } else {
        Ok(())
    }
}

pub async fn warm_single_image(
    client: &HttpClient,
    base_url: &str,
    image_spec: &str,
    all_arch: bool,
    manifest_timeout_secs: u64,
    blob_header_timeout_secs: u64,
    blob_idle_timeout_secs: u64,
) -> Result<(), String> {
    let (repo, reference) = parse_image_spec(image_spec);

    // 1. Invalidate debounce cache so sync always checks latest upstream digest
    let refresh_url = format!("{base_url}/v2/_easy_mirror/refresh");
    if let Ok(refresh_uri) = refresh_url.parse::<Uri>() {
        let payload = json!({ "repo": repo, "tag": reference }).to_string();
        if let Ok(refresh_req) = Request::builder()
            .method(Method::POST)
            .uri(refresh_uri)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
        {
            let _ = tokio::time::timeout(Duration::from_secs(10), client.request(refresh_req)).await;
        }
    }

    // 2. Fetch top-level manifest or multi-arch index
    let (top_doc, top_digest) =
        fetch_manifest_doc(client, base_url, &repo, &reference, manifest_timeout_secs).await?;
    let target_arch = detect_oci_arch();
    let mut leaf_docs: Vec<ManifestDocument> = Vec::new();

    if let Some(entries) = top_doc.manifests {
        let mut selected: Vec<&IndexDescriptor> = Vec::new();
        for item in &entries {
            if item.digest.is_empty() {
                continue;
            }
            let (os_name, arch_name) = match &item.platform {
                Some(p) => (p.os.as_str(), p.architecture.as_str()),
                None => ("", ""),
            };
            // Skip buildx attestation pseudo-manifests (os=unknown / architecture=unknown)
            if os_name.is_empty()
                || os_name == "unknown"
                || arch_name.is_empty()
                || arch_name == "unknown"
            {
                continue;
            }
            if all_arch || (os_name == "linux" && arch_name == target_arch) {
                selected.push(item);
            }
        }
        if selected.is_empty() {
            if let Some(first) = entries.iter().find(|e| !e.digest.is_empty()) {
                selected.push(first);
            }
        }

        for item in selected {
            let (child_doc, _) = fetch_manifest_doc(
                client,
                base_url,
                &repo,
                &item.digest,
                manifest_timeout_secs,
            )
            .await?;
            leaf_docs.push(child_doc);
        }
    } else {
        leaf_docs.push(top_doc);
    }

    // 3. Stream every unique config & layer blob through pull-through cache (O(1) RAM)
    let mut seen_blobs: HashSet<String> = HashSet::new();
    let mut total_blobs = 0usize;
    let mut total_bytes = 0u64;

    for doc in leaf_docs {
        let mut digests: Vec<String> = Vec::new();
        if let Some(cfg) = doc.config {
            if !cfg.digest.is_empty() {
                digests.push(cfg.digest);
            }
        }
        if let Some(layers) = doc.layers {
            for layer in layers {
                if !layer.digest.is_empty() {
                    digests.push(layer.digest);
                }
            }
        }
        if let Some(fs_layers) = doc.fs_layers {
            for fs_layer in fs_layers {
                if !fs_layer.blob_sum.is_empty() {
                    digests.push(fs_layer.blob_sum);
                }
            }
        }

        for digest in digests {
            if !seen_blobs.insert(digest.clone()) {
                continue;
            }
            total_blobs += 1;
            total_bytes += stream_blob_discard(
                client,
                base_url,
                &repo,
                &digest,
                blob_header_timeout_secs,
                blob_idle_timeout_secs,
            )
            .await?;
        }
    }

    let short_dgst: String = top_digest.chars().take(19).collect();
    let mib = (total_bytes as f64) / (1024.0 * 1024.0);
    println!(
        "  -> {repo}:{reference} ({short_dgst}) | {total_blobs} blobs verified ({mib:.1} MiB)"
    );
    Ok(())
}

async fn fetch_manifest_doc(
    client: &HttpClient,
    base_url: &str,
    repo: &str,
    reference: &str,
    timeout_secs: u64,
) -> Result<(ManifestDocument, String), String> {
    let url = format!("{base_url}/v2/{repo}/manifests/{reference}");
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("invalid manifest URI '{url}': {e}"))?;
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(ACCEPT, FULL_MANIFEST_ACCEPT)
        .header(CACHE_CONTROL, "no-cache")
        .body(Body::empty())
        .map_err(|e| format!("request build error: {e}"))?;

    let resp = run_with_optional_timeout(timeout_secs, client.request(req))
        .await
        .map_err(|_| format!("timeout ({timeout_secs}s) fetching manifest {repo}:{reference}"))?
        .map_err(|e| format!("network error fetching manifest {repo}:{reference}: {e}"))?;

    if resp.status() != StatusCode::OK {
        return Err(format!(
            "manifest {repo}:{reference} returned HTTP {}",
            resp.status()
        ));
    }

    let digest = resp
        .headers()
        .get("docker-content-digest")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(reference)
        .to_string();

    let raw_bytes = run_with_optional_timeout(timeout_secs, hyper::body::to_bytes(resp.into_body()))
        .await
        .map_err(|_| {
            format!("timeout ({timeout_secs}s) reading manifest body {repo}:{reference}")
        })?
        .map_err(|e| format!("error reading manifest body {repo}:{reference}: {e}"))?;

    let doc: ManifestDocument = serde_json::from_slice(&raw_bytes)
        .map_err(|e| format!("invalid manifest JSON for {repo}:{reference}: {e}"))?;

    Ok((doc, digest))
}

async fn stream_blob_discard(
    client: &HttpClient,
    base_url: &str,
    repo: &str,
    digest: &str,
    header_timeout_secs: u64,
    idle_timeout_secs: u64,
) -> Result<u64, String> {
    let url = format!("{base_url}/v2/{repo}/blobs/{digest}");
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("invalid blob URI '{url}': {e}"))?;
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .map_err(|e| format!("request build error: {e}"))?;

    let resp = run_with_optional_timeout(header_timeout_secs, client.request(req))
        .await
        .map_err(|_| format!("timeout ({header_timeout_secs}s) requesting blob {digest}"))?
        .map_err(|e| format!("network error requesting blob {digest}: {e}"))?;

    if resp.status() != StatusCode::OK {
        return Err(format!("blob {digest} returned HTTP {}", resp.status()));
    }

    let mut body = resp.into_body();
    let mut downloaded = 0u64;
    while let Some(chunk_res) = run_with_optional_timeout(idle_timeout_secs, body.data())
        .await
        .map_err(|_| {
            format!("stream idle timeout ({idle_timeout_secs}s) on blob {digest} after {downloaded} bytes")
        })?
    {
        let chunk = chunk_res.map_err(|e| format!("stream error on blob {digest}: {e}"))?;
        downloaded += chunk.len() as u64;
    }

    Ok(downloaded)
}
