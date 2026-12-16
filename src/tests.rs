use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper::header::{CONTENT_TYPE, HOST, LOCATION};
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Request, Response, Server, StatusCode};
use serde_json::{json, Value};

use crate::config::{
    parse_bool_flag, parse_cli_args, CliCommand, GatewayConfig, DEFAULT_BLOB_HEADER_TIMEOUT_SECS,
    DEFAULT_BLOB_IDLE_TIMEOUT_SECS, DEFAULT_MANIFEST_TIMEOUT_SECS, VERSION,
};
use crate::proxy::{
    build_http_client, classify_v2_path, handle_http_request, rewrite_location_header, V2Route,
};
use crate::state::{normalize_cache_repo, parse_image_spec, GatewayState};
use crate::warmer::{fetch_local_status, warm_images};

#[test]
fn test_cli_arg_parsing() {
    let empty: Vec<&str> = vec![];
    assert_eq!(parse_cli_args(&empty), Ok(CliCommand::Serve));
    assert_eq!(parse_cli_args(["serve"]), Ok(CliCommand::Serve));
    assert_eq!(parse_cli_args(["status"]), Ok(CliCommand::Status));
    assert_eq!(parse_cli_args(["--version"]), Ok(CliCommand::Version));
    assert_eq!(parse_cli_args(["--help"]), Ok(CliCommand::Help));

    assert_eq!(
        parse_cli_args(["warm", "--all-arch", "nginx:latest", "openjdk:8-jdk"]),
        Ok(CliCommand::Warm {
            all_arch: true,
            images: vec!["nginx:latest".to_string(), "openjdk:8-jdk".to_string()],
        })
    );
    assert_eq!(
        parse_cli_args(["--warm", "busybox"]),
        Ok(CliCommand::Warm {
            all_arch: false,
            images: vec!["busybox".to_string()],
        })
    );
    assert!(parse_cli_args(["warm"]).is_err());
    assert!(parse_cli_args(["unknown-cmd"]).is_err());
}

#[test]
fn test_route_classification_and_image_parsing() {
    assert_eq!(classify_v2_path("/v2/"), V2Route::RootPing);
    assert_eq!(classify_v2_path("/v2/_catalog"), V2Route::Catalog);
    assert_eq!(
        classify_v2_path("/v2/_easy_mirror/status"),
        V2Route::AdminStatus
    );
    assert_eq!(
        classify_v2_path("/v2/library/openjdk/manifests/8-jdk"),
        V2Route::Manifest {
            repo: "library/openjdk".to_string(),
            reference: "8-jdk".to_string(),
        }
    );
    assert_eq!(
        classify_v2_path("/v2/org/team/service/blobs/sha256:abcdef1234"),
        V2Route::Blob {
            repo: "org/team/service".to_string(),
            digest: "sha256:abcdef1234".to_string(),
        }
    );
    assert_eq!(
        classify_v2_path("/v2/myteam/app/blobs/uploads/"),
        V2Route::BlobUpload {
            repo: "myteam/app".to_string(),
        }
    );
    assert_eq!(
        classify_v2_path("/v2/myteam/app/blobs/uploads/uuid-123"),
        V2Route::BlobUpload {
            repo: "myteam/app".to_string(),
        }
    );
    assert_eq!(
        classify_v2_path("/v2/busybox/tags/list"),
        V2Route::TagsList {
            repo: "busybox".to_string(),
        }
    );

    assert_eq!(normalize_cache_repo("busybox"), "library/busybox");
    assert_eq!(normalize_cache_repo("owner/jdk"), "owner/jdk");
    assert_eq!(
        parse_image_spec("busybox"),
        ("library/busybox".to_string(), "latest".to_string())
    );
    assert_eq!(
        parse_image_spec("docker.io/openjdk:8-jdk"),
        ("library/openjdk".to_string(), "8-jdk".to_string())
    );
    assert_eq!(
        parse_image_spec("owner/jdk:1.8@sha256:deadbeef"),
        ("owner/jdk".to_string(), "sha256:deadbeef".to_string())
    );
}

#[test]
fn test_location_header_rewrite() {
    let rewritten = rewrite_location_header(
        "http://docker-registry:5000/v2/myteam/app/blobs/uploads/u1?_state=abc",
        "192.168.1.10:5000",
        "http",
        "http://docker-registry:5000",
        "http://docker-registry-cache:5001",
    );
    assert_eq!(
        rewritten,
        "http://192.168.1.10:5000/v2/myteam/app/blobs/uploads/u1?_state=abc"
    );

    let https_rewritten = rewrite_location_header(
        "http://docker-registry/v2/myteam/app/blobs/uploads/u1",
        "registry.example.com",
        "https",
        "http://docker-registry:5000",
        "http://docker-registry-cache:5001",
    );
    assert_eq!(
        https_rewritten,
        "https://registry.example.com/v2/myteam/app/blobs/uploads/u1"
    );
}

type MockTagRecord = (String, String, Vec<u8>);

struct MockCacheBackend {
    // repo:tag -> (digest, media_type, body)
    tags: Mutex<HashMap<String, MockTagRecord>>,
    // repo@digest -> (media_type, body)
    manifests_by_digest: Mutex<HashMap<String, (String, Vec<u8>)>>,
    // repo@blob_digest -> bytes
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    upstream_offline: AtomicBool,
    tag_lookup_delay_ms: AtomicUsize,
    tag_lookups: AtomicUsize,
    digest_lookups: AtomicUsize,
}

impl MockCacheBackend {
    fn new() -> Self {
        Self {
            tags: Mutex::new(HashMap::new()),
            manifests_by_digest: Mutex::new(HashMap::new()),
            blobs: Mutex::new(HashMap::new()),
            upstream_offline: AtomicBool::new(false),
            tag_lookup_delay_ms: AtomicUsize::new(0),
            tag_lookups: AtomicUsize::new(0),
            digest_lookups: AtomicUsize::new(0),
        }
    }

    fn publish_manifest(&self, repo: &str, tag: &str, digest: &str, media_type: &str, body: &[u8]) {
        self.tags
            .lock()
            .expect("mock tags lock")
            .insert(
                format!("{repo}:{tag}"),
                (digest.to_string(), media_type.to_string(), body.to_vec()),
            );
        self.manifests_by_digest
            .lock()
            .expect("mock digests lock")
            .insert(
                format!("{repo}@{digest}"),
                (media_type.to_string(), body.to_vec()),
            );
    }

    fn put_manifest_by_digest(&self, repo: &str, digest: &str, media_type: &str, body: &[u8]) {
        self.manifests_by_digest
            .lock()
            .expect("mock digests lock")
            .insert(
                format!("{repo}@{digest}"),
                (media_type.to_string(), body.to_vec()),
            );
    }

    fn put_blob(&self, repo: &str, digest: &str, data: &[u8]) {
        self.blobs
            .lock()
            .expect("mock blobs lock")
            .insert(format!("{repo}@{digest}"), data.to_vec());
    }
}

struct MockHostedBackend {
    manifests: Mutex<HashMap<String, (String, Vec<u8>)>>,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    uploads: Mutex<HashMap<String, Vec<u8>>>,
}

impl MockHostedBackend {
    fn new() -> Self {
        Self {
            manifests: Mutex::new(HashMap::new()),
            blobs: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
        }
    }
}

async fn spawn_mock_cache(mock: Arc<MockCacheBackend>) -> SocketAddr {
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let builder = Server::try_bind(&addr).expect("bind mock cache");
    let local_addr = builder.local_addr();

    let svc = make_service_fn(move |_| {
        let m = Arc::clone(&mock);
        async move {
            Ok::<_, Infallible>(service_fn(move |req: Request<Body>| {
                let m = Arc::clone(&m);
                async move {
                    let path = req.uri().path().to_string();
                    if path == "/v2/_catalog" {
                        let out = br#"{"repositories":["owner/jdk","library/busybox"]}"#;
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Body::from(out.as_slice()))
                                .expect("catalog response"),
                        );
                    }

                    if let Some(rest) = path.strip_prefix("/v2/") {
                        if let Some((repo, reference)) = rest.rsplit_once("/manifests/") {
                            if reference.starts_with("sha256:") {
                                m.digest_lookups.fetch_add(1, Ordering::SeqCst);
                                let found = m
                                    .manifests_by_digest
                                    .lock()
                                    .expect("digests lock")
                                    .get(&format!("{repo}@{reference}"))
                                    .cloned();
                                if let Some((mt, body)) = found {
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header(CONTENT_TYPE, mt)
                                        .header("Docker-Content-Digest", reference)
                                        .body(Body::from(body))
                                        .expect("digest hit response"));
                                }
                            } else {
                                m.tag_lookups.fetch_add(1, Ordering::SeqCst);
                                let delay = m.tag_lookup_delay_ms.load(Ordering::SeqCst);
                                if delay > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay as u64)).await;
                                }
                                if m.upstream_offline.load(Ordering::SeqCst) {
                                    return Ok(Response::builder()
                                        .status(StatusCode::TOO_MANY_REQUESTS)
                                        .body(Body::from("rate limited"))
                                        .expect("429 response"));
                                }
                                let found = m
                                    .tags
                                    .lock()
                                    .expect("tags lock")
                                    .get(&format!("{repo}:{reference}"))
                                    .cloned();
                                if let Some((dgst, mt, body)) = found {
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header(CONTENT_TYPE, mt)
                                        .header("Docker-Content-Digest", dgst)
                                        .body(Body::from(body))
                                        .expect("tag hit response"));
                                }
                            }
                        } else if let Some((repo, digest)) = rest.rsplit_once("/blobs/") {
                            let found = m
                                .blobs
                                .lock()
                                .expect("blobs lock")
                                .get(&format!("{repo}@{digest}"))
                                .cloned();
                            if let Some(bytes) = found {
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/octet-stream")
                                    .body(Body::from(bytes))
                                    .expect("blob response"));
                            }
                        }
                    }

                    Ok(Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Body::from(r#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#))
                        .expect("404 response"))
                }
            }))
        }
    });

    tokio::spawn(builder.serve(svc));
    local_addr
}

async fn spawn_mock_hosted(mock: Arc<MockHostedBackend>) -> SocketAddr {
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let builder = Server::try_bind(&addr).expect("bind mock hosted");
    let local_addr = builder.local_addr();
    let base_origin = format!("http://{local_addr}");

    let svc = make_service_fn(move |_| {
        let m = Arc::clone(&mock);
        let origin = base_origin.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |req: Request<Body>| {
                let m = Arc::clone(&m);
                let origin = origin.clone();
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();

                    if path == "/v2/_catalog" && method == Method::GET {
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Body::from(r#"{"repositories":["myteam/app"]}"#))
                                .expect("hosted catalog"),
                        );
                    }

                    if let Some(rest) = path.strip_prefix("/v2/") {
                        // Start upload: POST /v2/<repo>/blobs/uploads/
                        if method == Method::POST && rest.ends_with("/blobs/uploads/") {
                            let repo = rest.trim_end_matches("/blobs/uploads/");
                            let loc = format!("{origin}/v2/{repo}/blobs/uploads/u-100");
                            m.uploads
                                .lock()
                                .expect("uploads lock")
                                .insert("u-100".to_string(), Vec::new());
                            return Ok(Response::builder()
                                .status(StatusCode::ACCEPTED)
                                .header(LOCATION, loc)
                                .body(Body::empty())
                                .expect("202 upload started"));
                        }

                        // Chunked upload: PATCH /v2/<repo>/blobs/uploads/<id>
                        if method == Method::PATCH && rest.contains("/blobs/uploads/") {
                            let (repo, uid) = rest
                                .rsplit_once("/blobs/uploads/")
                                .expect("upload path split");
                            let bytes = hyper::body::to_bytes(req.into_body())
                                .await
                                .expect("read patch body");
                            m.uploads
                                .lock()
                                .expect("uploads lock")
                                .entry(uid.to_string())
                                .or_default()
                                .extend_from_slice(&bytes);
                            let loc = format!("{origin}/v2/{repo}/blobs/uploads/{uid}");
                            return Ok(Response::builder()
                                .status(StatusCode::ACCEPTED)
                                .header(LOCATION, loc)
                                .body(Body::empty())
                                .expect("202 patch accepted"));
                        }

                        // Finalize blob upload: PUT /v2/<repo>/blobs/uploads/<id>?digest=sha256:...
                        if method == Method::PUT && rest.contains("/blobs/uploads/") {
                            let (repo, uid) = rest
                                .rsplit_once("/blobs/uploads/")
                                .expect("upload path split");
                            let extra = hyper::body::to_bytes(req.into_body())
                                .await
                                .expect("read put body");
                            let mut buf = m
                                .uploads
                                .lock()
                                .expect("uploads lock")
                                .remove(uid)
                                .unwrap_or_default();
                            buf.extend_from_slice(&extra);
                            let digest = query
                                .strip_prefix("digest=")
                                .unwrap_or("sha256:unknown");
                            m.blobs
                                .lock()
                                .expect("hosted blobs lock")
                                .insert(format!("{repo}@{digest}"), buf);
                            let loc = format!("{origin}/v2/{repo}/blobs/{digest}");
                            return Ok(Response::builder()
                                .status(StatusCode::CREATED)
                                .header(LOCATION, loc)
                                .header("Docker-Content-Digest", digest)
                                .body(Body::empty())
                                .expect("201 blob created"));
                        }

                        // Push manifest: PUT /v2/<repo>/manifests/<ref>
                        if method == Method::PUT && rest.contains("/manifests/") {
                            let (repo, reference) =
                                rest.rsplit_once("/manifests/").expect("manifest split");
                            let ct = req
                                .headers()
                                .get(CONTENT_TYPE)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("application/vnd.oci.image.manifest.v1+json")
                                .to_string();
                            let bytes = hyper::body::to_bytes(req.into_body())
                                .await
                                .expect("manifest body")
                                .to_vec();
                            m.manifests
                                .lock()
                                .expect("hosted manifests lock")
                                .insert(format!("{repo}:{reference}"), (ct, bytes));
                            return Ok(Response::builder()
                                .status(StatusCode::CREATED)
                                .header("Docker-Content-Digest", "sha256:hostedmanifest1111")
                                .body(Body::empty())
                                .expect("201 manifest created"));
                        }

                        // Read manifest: GET/HEAD /v2/<repo>/manifests/<ref>
                        if (method == Method::GET || method == Method::HEAD)
                            && rest.contains("/manifests/")
                        {
                            let (repo, reference) =
                                rest.rsplit_once("/manifests/").expect("manifest split");
                            let found = m
                                .manifests
                                .lock()
                                .expect("hosted manifests lock")
                                .get(&format!("{repo}:{reference}"))
                                .cloned();
                            if let Some((ct, bytes)) = found {
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, ct)
                                    .header("Docker-Content-Digest", "sha256:hostedmanifest1111")
                                    .body(Body::from(bytes))
                                    .expect("200 hosted manifest"));
                            }
                        }

                        // Read blob: GET /v2/<repo>/blobs/<digest>
                        if (method == Method::GET || method == Method::HEAD)
                            && rest.contains("/blobs/")
                        {
                            let (repo, digest) =
                                rest.rsplit_once("/blobs/").expect("blob split");
                            let found = m
                                .blobs
                                .lock()
                                .expect("hosted blobs lock")
                                .get(&format!("{repo}@{digest}"))
                                .cloned();
                            if let Some(bytes) = found {
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/octet-stream")
                                    .body(Body::from(bytes))
                                    .expect("200 hosted blob"));
                            }
                        }
                    }

                    Ok(Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Body::from(r#"{"errors":[{"code":"NAME_UNKNOWN"}]}"#))
                        .expect("404 hosted"))
                }
            }))
        }
    });

    tokio::spawn(builder.serve(svc));
    local_addr
}

#[tokio::test]
async fn test_end_to_end_gateway_mutable_tags_singleflight_push_and_warmer() {
    let mock_cache = Arc::new(MockCacheBackend::new());
    let mock_hosted = Arc::new(MockHostedBackend::new());

    let cache_addr = spawn_mock_cache(Arc::clone(&mock_cache)).await;
    let hosted_addr = spawn_mock_hosted(Arc::clone(&mock_hosted)).await;

    let tmp_state_path = std::env::temp_dir().join(format!(
        "rmp-test-state-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_state_path);

    let cfg = GatewayConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        cache_backend_url: format!("http://{cache_addr}"),
        hosted_backend_url: format!("http://{hosted_addr}"),
        state_file: tmp_state_path.to_string_lossy().to_string(),
        initial_tag_ttl_secs: 60,
        private_prefixes: vec![],
        access_log: true,
        manifest_timeout_secs: DEFAULT_MANIFEST_TIMEOUT_SECS,
        blob_header_timeout_secs: DEFAULT_BLOB_HEADER_TIMEOUT_SECS,
        blob_idle_timeout_secs: DEFAULT_BLOB_IDLE_TIMEOUT_SECS,
    };

    let gw_state = Arc::new(GatewayState::new(cfg));
    let gw_client = build_http_client();
    let gw_builder = Server::try_bind(&SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind gw");
    let gw_addr = gw_builder.local_addr();
    let gw_url = format!("http://{gw_addr}");

    let state_for_srv = Arc::clone(&gw_state);
    let client_for_srv = gw_client.clone();
    let make_svc = make_service_fn(move |_| {
        let st = Arc::clone(&state_for_srv);
        let cl = client_for_srv.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |req| {
                handle_http_request(req, cl.clone(), Arc::clone(&st))
            }))
        }
    });
    tokio::spawn(gw_builder.serve(make_svc));

    let http = build_http_client();

    // 1. Mutable Tag Same-Version Update Flow (e.g. owner/jdk:1.8 build-1 -> build-2)
    let dgst_v1 = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    let dgst_v2 = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    let body_v1 = br#"{"schemaVersion":2,"config":{"digest":"sha256:cfg1"}}"#;
    let body_v2 = br#"{"schemaVersion":2,"config":{"digest":"sha256:cfg2"}}"#;

    mock_cache.publish_manifest(
        "owner/jdk",
        "1.8",
        dgst_v1,
        "application/vnd.oci.image.manifest.v1+json",
        body_v1,
    );

    // First pull -> REVALIDATED
    let r1 = http
        .get(
            format!("{gw_url}/v2/owner/jdk/manifests/1.8")
                .parse()
                .expect("uri"),
        )
        .await
        .expect("r1");
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(
        r1.headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok()),
        Some(dgst_v1)
    );
    assert_eq!(
        r1.headers()
            .get("x-easy-mirror-cache")
            .and_then(|v| v.to_str().ok()),
        Some("REVALIDATED")
    );
    assert_eq!(mock_cache.tag_lookups.load(Ordering::SeqCst), 1);

    // Second pull (HEAD + GET) within 60s window -> HIT-DEBOUNCED, zero upstream tag calls!
    let head_req = Request::builder()
        .method(Method::HEAD)
        .uri(format!("{gw_url}/v2/owner/jdk/manifests/1.8"))
        .body(Body::empty())
        .expect("head req");
    let r_head = http.request(head_req).await.expect("r_head");
    assert_eq!(r_head.status(), StatusCode::OK);
    assert_eq!(
        r_head
            .headers()
            .get("x-easy-mirror-cache")
            .and_then(|v| v.to_str().ok()),
        Some("HIT-DEBOUNCED")
    );
    assert_eq!(mock_cache.tag_lookups.load(Ordering::SeqCst), 1);

    // Upstream image owner overwrites owner/jdk:1.8 with build-2!
    mock_cache.publish_manifest(
        "owner/jdk",
        "1.8",
        dgst_v2,
        "application/vnd.oci.image.manifest.v1+json",
        body_v2,
    );

    // Trigger manual refresh (/v2/_easy_mirror/refresh)
    let refresh_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{gw_url}/v2/_easy_mirror/refresh"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"image":"owner/jdk:1.8"}"#))
        .expect("refresh req");
    let r_ref = http.request(refresh_req).await.expect("r_ref");
    assert_eq!(r_ref.status(), StatusCode::OK);

    // Next pull immediately syncs build-2!
    let r_v2 = http
        .get(
            format!("{gw_url}/v2/owner/jdk/manifests/1.8")
                .parse()
                .expect("uri"),
        )
        .await
        .expect("r_v2");
    assert_eq!(
        r_v2.headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok()),
        Some(dgst_v2)
    );
    let r_v2_bytes = hyper::body::to_bytes(r_v2.into_body())
        .await
        .expect("r_v2 body");
    assert_eq!(r_v2_bytes.as_ref(), body_v2);

    // 2. Concurrent Singleflight Coalescing Test (16 simultaneous pulls -> 1 upstream call)
    let nginx_dgst = "sha256:3333333333333333333333333333333333333333333333333333333333333333";
    mock_cache.publish_manifest(
        "library/nginx",
        "latest",
        nginx_dgst,
        "application/vnd.oci.image.manifest.v1+json",
        br#"{"schemaVersion":2}"#,
    );
    mock_cache.tag_lookup_delay_ms.store(40, Ordering::SeqCst);
    let before_lookups = mock_cache.tag_lookups.load(Ordering::SeqCst);

    let mut join_handles = Vec::new();
    for _ in 0..16 {
        let cl = http.clone();
        let u = format!("{gw_url}/v2/library/nginx/manifests/latest");
        join_handles.push(tokio::spawn(async move {
            let resp = cl.get(u.parse().expect("nginx uri")).await.expect("pull");
            assert_eq!(resp.status(), StatusCode::OK);
        }));
    }
    for h in join_handles {
        h.await.expect("task join");
    }
    mock_cache.tag_lookup_delay_ms.store(0, Ordering::SeqCst);
    let after_lookups = mock_cache.tag_lookups.load(Ordering::SeqCst);
    assert_eq!(
        after_lookups - before_lookups,
        1,
        "16 concurrent pulls must coalesce into exactly 1 upstream revalidation"
    );

    // 3. Offline / Rate-Limit Fallback Test (TTL=0 + upstream 429 -> serves last_known_digests)
    let ttl_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{gw_url}/v2/_easy_mirror/ttl"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"ttl":0}"#))
        .expect("ttl req");
    let _ = http.request(ttl_req).await.expect("ttl resp");

    mock_cache.upstream_offline.store(true, Ordering::SeqCst);
    let r_offline = http
        .get(
            format!("{gw_url}/v2/owner/jdk/manifests/1.8")
                .parse()
                .expect("uri"),
        )
        .await
        .expect("offline resp");
    assert_eq!(r_offline.status(), StatusCode::OK);
    assert_eq!(
        r_offline
            .headers()
            .get("x-easy-mirror-cache")
            .and_then(|v| v.to_str().ok()),
        Some("OFFLINE-FALLBACK")
    );
    assert_eq!(
        r_offline
            .headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok()),
        Some(dgst_v2)
    );
    mock_cache.upstream_offline.store(false, Ordering::SeqCst);

    // 4. Multi-Arch Pre-Warmer & Single-Segment 'busybox' Normalization
    let idx_dgst = "sha256:idx0000000000000000000000000000000000000000000000000000000000000";
    let amd_dgst = "sha256:amd0000000000000000000000000000000000000000000000000000000000000";
    let arm_dgst = "sha256:arm0000000000000000000000000000000000000000000000000000000000000";
    let idx_json = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {"digest": amd_dgst, "platform": {"os": "linux", "architecture": "amd64"}},
            {"digest": arm_dgst, "platform": {"os": "linux", "architecture": "arm64"}},
            {"digest": "sha256:attestation", "platform": {"os": "unknown", "architecture": "unknown"}}
        ]
    });
    let amd_manifest = json!({
        "schemaVersion": 2,
        "config": {"digest": "sha256:cfg_amd"},
        "layers": [{"digest": "sha256:layer_amd"}]
    });
    let arm_manifest = json!({
        "schemaVersion": 2,
        "config": {"digest": "sha256:cfg_arm"},
        "layers": [{"digest": "sha256:layer_arm"}]
    });

    mock_cache.publish_manifest(
        "library/busybox",
        "latest",
        idx_dgst,
        "application/vnd.oci.image.index.v1+json",
        idx_json.to_string().as_bytes(),
    );
    mock_cache.put_manifest_by_digest(
        "library/busybox",
        amd_dgst,
        "application/vnd.oci.image.manifest.v1+json",
        amd_manifest.to_string().as_bytes(),
    );
    mock_cache.put_manifest_by_digest(
        "library/busybox",
        arm_dgst,
        "application/vnd.oci.image.manifest.v1+json",
        arm_manifest.to_string().as_bytes(),
    );
    for b in [
        "sha256:cfg_amd",
        "sha256:layer_amd",
        "sha256:cfg_arm",
        "sha256:layer_arm",
    ] {
        mock_cache.put_blob("library/busybox", b, b"mock-layer-binary-content");
    }

    warm_images(&gw_url, &["busybox:latest".to_string()], true)
        .await
        .expect("warm multi-arch busybox");

    // 5. Private Hosted Registry Push + Location Rewrite + Priority Pull
    let post_up = Request::builder()
        .method(Method::POST)
        .uri(format!("{gw_url}/v2/myteam/app/blobs/uploads/"))
        .header(HOST, "mirror.lan:5000")
        .body(Body::empty())
        .expect("post upload");
    let up_resp = http.request(post_up).await.expect("up_resp");
    assert_eq!(up_resp.status(), StatusCode::ACCEPTED);
    let loc_hdr = up_resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("Location header");
    assert!(
        loc_hdr.starts_with("http://mirror.lan:5000/v2/myteam/app/blobs/uploads/"),
        "Location must rewrite internal backend host to client Host header, got: {loc_hdr}"
    );
    let upload_path = loc_hdr.trim_start_matches("http://mirror.lan:5000");

    let patch_up = Request::builder()
        .method(Method::PATCH)
        .uri(format!("{gw_url}{upload_path}"))
        .header(HOST, "mirror.lan:5000")
        .body(Body::from("private-app-layer-data"))
        .expect("patch req");
    let patch_resp = http.request(patch_up).await.expect("patch resp");
    assert_eq!(patch_resp.status(), StatusCode::ACCEPTED);

    let put_blob = Request::builder()
        .method(Method::PUT)
        .uri(format!("{gw_url}{upload_path}?digest=sha256:privblob1"))
        .header(HOST, "mirror.lan:5000")
        .body(Body::empty())
        .expect("put blob req");
    let put_blob_resp = http.request(put_blob).await.expect("put blob resp");
    assert_eq!(put_blob_resp.status(), StatusCode::CREATED);

    let priv_manifest_body = br#"{"schemaVersion":2,"layers":[{"digest":"sha256:privblob1"}]}"#;
    let put_mf = Request::builder()
        .method(Method::PUT)
        .uri(format!("{gw_url}/v2/myteam/app/manifests/1.0"))
        .header(CONTENT_TYPE, "application/vnd.oci.image.manifest.v1+json")
        .body(Body::from(priv_manifest_body.as_slice()))
        .expect("put mf req");
    let put_mf_resp = http.request(put_mf).await.expect("put mf resp");
    assert_eq!(put_mf_resp.status(), StatusCode::CREATED);

    // Pull private image back -> served directly from hosted-private!
    let pull_priv = http
        .get(
            format!("{gw_url}/v2/myteam/app/manifests/1.0")
                .parse()
                .expect("priv uri"),
        )
        .await
        .expect("pull priv");
    assert_eq!(pull_priv.status(), StatusCode::OK);
    assert_eq!(
        pull_priv
            .headers()
            .get("x-easy-mirror-source")
            .and_then(|v| v.to_str().ok()),
        Some("hosted-private")
    );

    // Verify status endpoint (JSON + brief text format) and merged _catalog
    let brief = fetch_local_status(&gw_url).await.expect("brief status");
    assert!(brief.contains(&format!("Engine: Rust v{VERSION}")));
    assert!(brief.contains("Private Repos: 1"));

    let cat_resp = http
        .get(format!("{gw_url}/v2/_catalog").parse().expect("cat uri"))
        .await
        .expect("cat resp");
    let cat_bytes = hyper::body::to_bytes(cat_resp.into_body())
        .await
        .expect("cat bytes");
    let cat_val: Value = serde_json::from_slice(&cat_bytes).expect("cat json");
    let repos = cat_val["repositories"].as_array().expect("repos array");
    assert_eq!(repos.len(), 3);

    let _ = std::fs::remove_file(&tmp_state_path);
}

#[test]
fn test_parse_bool_flag() {
    assert!(parse_bool_flag("true", false));
    assert!(parse_bool_flag("1", false));
    assert!(parse_bool_flag("yes", false));
    assert!(parse_bool_flag("ON", false));
    assert!(!parse_bool_flag("false", true));
    assert!(!parse_bool_flag("0", true));
    assert!(!parse_bool_flag("no", true));
    assert!(!parse_bool_flag("off", true));
    assert!(parse_bool_flag("invalid", true));
    assert!(!parse_bool_flag("invalid", false));
}

#[tokio::test]
async fn test_blob_timeout_returns_504_and_idle_timeout_aborts_stream() {
    let mock_hosted = Arc::new(MockHostedBackend::new());
    let hosted_addr = spawn_mock_hosted(Arc::clone(&mock_hosted)).await;

    // Mock cache that simulates:
    // - /blobs/sha256:slowheader -> delays 3s before responding (exceeds 1s header timeout)
    // - /blobs/sha256:stallstream -> sends 200 + 1 chunk, then stalls 3s (exceeds 1s idle timeout)
    // - /blobs/sha256:fastok -> streams 2 chunks cleanly
    let slow_builder = Server::try_bind(&SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind slow");
    let slow_addr = slow_builder.local_addr();
    let slow_svc = make_service_fn(|_| async {
        Ok::<_, Infallible>(service_fn(|req: Request<Body>| async move {
            let path = req.uri().path().to_string();
            if path.ends_with("/blobs/sha256:slowheader") {
                tokio::time::sleep(Duration::from_secs(3)).await;
                return Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from("too-late"))
                        .expect("slow header resp"),
                );
            }
            if path.ends_with("/blobs/sha256:stallstream") {
                let (mut tx, body) = Body::channel();
                tokio::spawn(async move {
                    let _ = tx.send_data(hyper::body::Bytes::from_static(b"part1")).await;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let _ = tx.send_data(hyper::body::Bytes::from_static(b"part2")).await;
                });
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Length", "10")
                    .body(body)
                    .expect("stall stream resp"));
            }
            if path.ends_with("/blobs/sha256:fastok") {
                let (mut tx, body) = Body::channel();
                tokio::spawn(async move {
                    let _ = tx.send_data(hyper::body::Bytes::from_static(b"hello-")).await;
                    let _ = tx.send_data(hyper::body::Bytes::from_static(b"world")).await;
                });
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Length", "11")
                    .body(body)
                    .expect("fast ok resp"));
            }
            Ok(Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .expect("404 resp"))
        }))
    });
    tokio::spawn(slow_builder.serve(slow_svc));

    let cfg = GatewayConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        cache_backend_url: format!("http://{slow_addr}"),
        hosted_backend_url: format!("http://{hosted_addr}"),
        state_file: String::new(),
        initial_tag_ttl_secs: 60,
        private_prefixes: vec![],
        access_log: true,
        manifest_timeout_secs: 5,
        blob_header_timeout_secs: 1,
        blob_idle_timeout_secs: 1,
    };

    let gw_state = Arc::new(GatewayState::new(cfg));
    let gw_client = build_http_client();
    let gw_builder = Server::try_bind(&SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind gw");
    let gw_addr = gw_builder.local_addr();
    let gw_url = format!("http://{gw_addr}");

    let state_for_srv = Arc::clone(&gw_state);
    let client_for_srv = gw_client.clone();
    let make_svc = make_service_fn(move |_| {
        let st = Arc::clone(&state_for_srv);
        let cl = client_for_srv.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |req| {
                handle_http_request(req, cl.clone(), Arc::clone(&st))
            }))
        }
    });
    tokio::spawn(gw_builder.serve(make_svc));

    let http = build_http_client();

    // 1. Header timeout on cache backend must return 504 Gateway Timeout (not 404 BLOB_UNKNOWN)
    let resp_504 = http
        .get(
            format!("{gw_url}/v2/library/python/blobs/sha256:slowheader")
                .parse()
                .expect("slowheader uri"),
        )
        .await
        .expect("504 request");
    assert_eq!(resp_504.status(), StatusCode::GATEWAY_TIMEOUT);

    // 2. Stalled blob stream must abort cleanly on idle timeout instead of hanging
    let resp_stall = http
        .get(
            format!("{gw_url}/v2/library/python/blobs/sha256:stallstream")
                .parse()
                .expect("stallstream uri"),
        )
        .await
        .expect("stall request");
    assert_eq!(resp_stall.status(), StatusCode::OK);
    let read_res = hyper::body::to_bytes(resp_stall.into_body()).await;
    assert!(
        read_res.is_err(),
        "stalled blob stream must error out when idle timeout aborts transfer"
    );

    // 3. Normal streamed blob delivers full payload and tags source header
    let resp_ok = http
        .get(
            format!("{gw_url}/v2/library/python/blobs/sha256:fastok")
                .parse()
                .expect("fastok uri"),
        )
        .await
        .expect("fastok request");
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(
        resp_ok
            .headers()
            .get("x-easy-mirror-source")
            .and_then(|v| v.to_str().ok()),
        Some("cache")
    );
    let ok_bytes = hyper::body::to_bytes(resp_ok.into_body())
        .await
        .expect("read fastok body");
    assert_eq!(ok_bytes.as_ref(), b"hello-world");
}
