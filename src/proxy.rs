use std::collections::BTreeSet;
use std::convert::Infallible;
use std::future::Future;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::{Bytes, HttpBody};
use hyper::client::HttpConnector;
use hyper::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION};
use hyper::{Body, Client, Method, Request, Response, StatusCode, Uri};
use serde::Deserialize;
use serde_json::json;

use crate::state::{
    log_msg, normalize_cache_repo, parse_image_spec, DebounceEntry, GatewayState,
};

pub type HttpClient = Client<HttpConnector, Body>;

pub const FULL_MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.v2+json, \
application/vnd.docker.distribution.manifest.v1+prettyjws, \
application/json";

const INDEX_MEDIA_TYPES: [&str; 2] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

const HOP_BY_HOP_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

const MAX_ADMIN_BODY_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const LOCAL_BACKEND_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2Route {
    RootPing,
    Catalog,
    AdminStatus,
    AdminRefresh,
    AdminTtl,
    Manifest { repo: String, reference: String },
    Blob { repo: String, digest: String },
    BlobUpload { repo: String },
    TagsList { repo: String },
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct StreamAccessLogged;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrimaryStreamFailure {
    Timeout,
    Transport,
}

pub async fn run_with_optional_timeout<F, T>(
    timeout_secs: u64,
    fut: F,
) -> Result<T, tokio::time::error::Elapsed>
where
    F: Future<Output = T>,
{
    if timeout_secs == 0 {
        Ok(fut.await)
    } else {
        tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await
    }
}

pub fn build_http_client() -> HttpClient {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(15)));
    connector.set_keepalive(Some(Duration::from_secs(30)));
    connector.set_nodelay(true);
    Client::builder()
        .pool_idle_timeout(Duration::from_secs(60))
        .http1_preserve_header_case(true)
        .build(connector)
}

pub fn classify_v2_path(path: &str) -> V2Route {
    match path {
        "/" | "/v2" | "/v2/" => return V2Route::RootPing,
        "/v2/_catalog" => return V2Route::Catalog,
        "/v2/_easy_mirror/status" => return V2Route::AdminStatus,
        "/v2/_easy_mirror/refresh" => return V2Route::AdminRefresh,
        "/v2/_easy_mirror/ttl" => return V2Route::AdminTtl,
        _ => {}
    }

    let Some(rest) = path.strip_prefix("/v2/") else {
        return V2Route::Unknown;
    };

    if let Some((repo, reference)) = rest.rsplit_once("/manifests/") {
        if !repo.is_empty() && !reference.is_empty() && !reference.contains('/') {
            return V2Route::Manifest {
                repo: repo.to_string(),
                reference: reference.to_string(),
            };
        }
    }

    if let Some(repo) = rest.strip_suffix("/tags/list") {
        if !repo.is_empty() {
            return V2Route::TagsList {
                repo: repo.to_string(),
            };
        }
    }

    if let Some(repo) = rest
        .strip_suffix("/blobs/uploads/")
        .or_else(|| rest.strip_suffix("/blobs/uploads"))
    {
        if !repo.is_empty() {
            return V2Route::BlobUpload {
                repo: repo.to_string(),
            };
        }
    }

    if let Some((repo, upload_id)) = rest.rsplit_once("/blobs/uploads/") {
        if !repo.is_empty() && !upload_id.is_empty() && !upload_id.contains('/') {
            return V2Route::BlobUpload {
                repo: repo.to_string(),
            };
        }
    }

    if let Some((repo, digest)) = rest.rsplit_once("/blobs/") {
        if !repo.is_empty()
            && !digest.is_empty()
            && !digest.contains('/')
            && digest != "uploads"
        {
            return V2Route::Blob {
                repo: repo.to_string(),
                digest: digest.to_string(),
            };
        }
    }

    V2Route::Unknown
}

pub fn client_supports_index(accept_header: &str) -> bool {
    if accept_header.trim().is_empty() {
        return true;
    }
    let low = accept_header.to_ascii_lowercase();
    if low.contains("*/*") {
        return true;
    }
    INDEX_MEDIA_TYPES.iter().any(|mt| low.contains(mt))
}

pub fn accept_matches(accept_header: &str, media_type: &str) -> bool {
    if media_type.trim().is_empty() {
        return false;
    }
    if accept_header.trim().is_empty() {
        return true;
    }
    let low = accept_header.to_ascii_lowercase();
    if low.contains("*/*") {
        return true;
    }
    let clean_mt = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    !clean_mt.is_empty() && low.contains(&clean_mt)
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    let s = name.as_str();
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|h| s.eq_ignore_ascii_case(h))
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ")
}

fn ensure_registry_api_header(headers: &mut HeaderMap) {
    let api_hdr = HeaderName::from_static("docker-distribution-api-version");
    if !headers.contains_key(&api_hdr) {
        headers.insert(api_hdr, HeaderValue::from_static("registry/2.0"));
    }
}

fn build_json_response(
    status: StatusCode,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    is_head: bool,
) -> Response<Body> {
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(CONTENT_LENGTH, payload.len().to_string())
        .header("Docker-Distribution-Api-Version", "registry/2.0");

    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }

    let body = if is_head {
        Body::empty()
    } else {
        Body::from(payload.to_vec())
    };
    builder.body(body).unwrap_or_else(|_| Response::new(Body::empty()))
}

fn build_text_response(status: StatusCode, text: &str, is_head: bool) -> Response<Body> {
    let bytes = text.as_bytes();
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(bytes.to_vec())
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(CONTENT_LENGTH, bytes.len().to_string())
        .header("Docker-Distribution-Api-Version", "registry/2.0")
        .body(body)
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

pub fn rewrite_location_header(
    location: &str,
    client_host: &str,
    client_proto: &str,
    hosted_base: &str,
    cache_base: &str,
) -> String {
    if client_host.is_empty() {
        return location.to_string();
    }
    let scheme = if client_proto.eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };

    let hosted_no_port = strip_port_from_base(hosted_base);
    let cache_no_port = strip_port_from_base(cache_base);

    for candidate in [
        hosted_base,
        cache_base,
        hosted_no_port.as_str(),
        cache_no_port.as_str(),
    ] {
        if !candidate.is_empty() && location.starts_with(candidate) {
            let suffix = &location[candidate.len()..];
            return format!("{scheme}://{client_host}{suffix}");
        }
    }
    location.to_string()
}

fn strip_port_from_base(base_url: &str) -> String {
    if let Some((scheme, rest)) = base_url.split_once("://") {
        if let Some((host, _port)) = rest.split_once(':') {
            return format!("{scheme}://{host}");
        }
    }
    String::new()
}

async fn read_body_bounded(mut body: Body, max_bytes: usize) -> Result<Bytes, String> {
    let mut buf = Vec::new();
    while let Some(chunk_res) = body.data().await {
        let chunk = chunk_res.map_err(|e| format!("body read error: {e}"))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("payload exceeds {max_bytes} bytes limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

fn resolve_client_ip(headers: &HeaderMap, peer_ip: Option<IpAddr>) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
            return first.to_string();
        }
    }
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = real_ip.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    peer_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Debug)]
struct BufferedBackendResp {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Debug)]
enum BackendFetchError {
    Timeout(String),
    Other(String),
}

impl std::fmt::Display for BackendFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendFetchError::Timeout(msg) | BackendFetchError::Other(msg) => f.write_str(msg),
        }
    }
}

async fn fetch_backend_buffered(
    client: &HttpClient,
    base_url: &str,
    method: Method,
    path_and_query: &str,
    req_headers: &HeaderMap,
    override_accept: Option<&str>,
    timeout_secs: u64,
) -> Result<BufferedBackendResp, BackendFetchError> {
    let full_url = format!("{base_url}{path_and_query}");
    let uri: Uri = full_url
        .parse()
        .map_err(|e| BackendFetchError::Other(format!("invalid backend URI '{full_url}': {e}")))?;

    let mut out_req = Request::builder().method(method.clone()).uri(uri);
    if let Some(headers_mut) = out_req.headers_mut() {
        for (k, v) in req_headers.iter() {
            if is_hop_by_hop(k)
                || k == HOST
                || k == CONTENT_LENGTH
                || k.as_str().eq_ignore_ascii_case("expect")
                || (override_accept.is_some() && k == ACCEPT)
            {
                continue;
            }
            headers_mut.append(k.clone(), v.clone());
        }
        if let Some(acc) = override_accept {
            if let Ok(hv) = HeaderValue::from_str(acc) {
                headers_mut.insert(ACCEPT, hv);
            }
        }
    }

    let req = out_req
        .body(Body::empty())
        .map_err(|e| BackendFetchError::Other(format!("request build error: {e}")))?;

    let resp = run_with_optional_timeout(timeout_secs, client.request(req))
        .await
        .map_err(|_| {
            BackendFetchError::Timeout(format!(
                "timeout ({timeout_secs}s) contacting {base_url}"
            ))
        })?
        .map_err(|e| {
            BackendFetchError::Other(format!("transport error contacting {base_url}: {e}"))
        })?;

    let status = resp.status();
    let mut headers = HeaderMap::new();
    for (k, v) in resp.headers().iter() {
        if !is_hop_by_hop(k) {
            headers.append(k.clone(), v.clone());
        }
    }
    ensure_registry_api_header(&mut headers);

    let body = if method == Method::HEAD
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        Bytes::new()
    } else {
        run_with_optional_timeout(
            timeout_secs,
            read_body_bounded(resp.into_body(), MAX_MANIFEST_BODY_BYTES),
        )
        .await
        .map_err(|_| {
            BackendFetchError::Timeout(format!(
                "timeout ({timeout_secs}s) reading response body from {base_url}"
            ))
        })?
        .map_err(BackendFetchError::Other)?
    };

    Ok(BufferedBackendResp {
        status,
        headers,
        body,
    })
}

fn buffered_to_client_response(
    mut resp: BufferedBackendResp,
    badge_header: Option<(&'static str, &'static str)>,
    is_head: bool,
) -> Response<Body> {
    if let Some((hk, hv)) = badge_header {
        let name = HeaderName::from_static(hk);
        resp.headers.insert(name, HeaderValue::from_static(hv));
    }

    // Ensure Content-Length matches actual payload even when responding to HEAD after internal GET
    if !resp.headers.contains_key(CONTENT_LENGTH) && !resp.body.is_empty() {
        if let Ok(cl) = HeaderValue::from_str(&resp.body.len().to_string()) {
            resp.headers.insert(CONTENT_LENGTH, cl);
        }
    }

    let out_body = if is_head {
        Body::empty()
    } else {
        Body::from(resp.body)
    };

    let mut out = Response::new(out_body);
    *out.status_mut() = resp.status;
    *out.headers_mut() = resp.headers;
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn handle_http_request(
    req: Request<Body>,
    client: HttpClient,
    state: Arc<GatewayState>,
) -> Result<Response<Body>, Infallible> {
    handle_http_request_with_addr(req, client, state, None).await
}

pub async fn handle_http_request_with_addr(
    req: Request<Body>,
    client: HttpClient,
    state: Arc<GatewayState>,
    peer_ip: Option<IpAddr>,
) -> Result<Response<Body>, Infallible> {
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(|q| q.to_string());
    let route = classify_v2_path(&path);
    let client_ip = resolve_client_ip(req.headers(), peer_ip);
    let range_hdr = header_str(req.headers(), "range");

    let resp = dispatch_http_request(
        req,
        &method,
        &path,
        query.as_deref(),
        &route,
        &client_ip,
        started,
        client,
        Arc::clone(&state),
    )
    .await;

    let should_log = state.config.access_log
        && resp.extensions().get::<StreamAccessLogged>().is_none()
        && !(route == V2Route::AdminStatus && resp.status().is_success());

    if should_log {
        let elapsed_ms = started.elapsed().as_millis();
        let status = resp.status().as_u16();
        let cache_tag = header_str(resp.headers(), "x-easy-mirror-cache");
        let source_tag = header_str(resp.headers(), "x-easy-mirror-source");
        let badge = if !cache_tag.is_empty() {
            cache_tag
        } else if !source_tag.is_empty() {
            source_tag
        } else {
            match route {
                V2Route::RootPing => "ping".to_string(),
                V2Route::Catalog => "catalog".to_string(),
                V2Route::AdminStatus | V2Route::AdminRefresh | V2Route::AdminTtl => {
                    "admin".to_string()
                }
                V2Route::BlobUpload { .. } => "hosted-upload".to_string(),
                _ => String::new(),
            }
        };
        let badge_part = if badge.is_empty() {
            String::new()
        } else {
            format!(" [{badge}]")
        };
        let range_part = if range_hdr.is_empty() {
            String::new()
        } else {
            format!(" range={range_hdr}")
        };
        let size_part = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|n| format!(" size={}", format_bytes(n)))
            .unwrap_or_default();

        log_msg(&format!(
            "{client_ip} {method} {path} -> {status}{badge_part}{range_part}{size_part} ({elapsed_ms}ms)"
        ));
    }

    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_http_request(
    req: Request<Body>,
    method: &Method,
    path: &str,
    query: Option<&str>,
    route: &V2Route,
    client_ip: &str,
    started: Instant,
    client: HttpClient,
    state: Arc<GatewayState>,
) -> Response<Body> {
    // 1. Registry V2 Root Ping
    if *route == V2Route::RootPing && (*method == Method::GET || *method == Method::HEAD) {
        return build_json_response(StatusCode::OK, &[], b"{}", *method == Method::HEAD);
    }

    // 2. Admin Management Endpoints
    match route {
        V2Route::AdminStatus if *method == Method::GET || *method == Method::HEAD => {
            return handle_admin_status(query, *method == Method::HEAD, &state);
        }
        V2Route::AdminRefresh if *method == Method::POST => {
            return handle_admin_refresh(req.into_body(), &state).await;
        }
        V2Route::AdminTtl if *method == Method::POST => {
            return handle_admin_ttl(req.into_body(), &state).await;
        }
        _ => {}
    }

    // 3. Write Operations & Resumable Upload Endpoints -> Private Hosted Registry
    if matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) || matches!(route, V2Route::BlobUpload { .. })
    {
        return proxy_write_to_hosted(req, route, &client, &state).await;
    }

    if *method != Method::GET && *method != Method::HEAD {
        return build_json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &[],
            br#"{"errors":[{"code":"UNSUPPORTED","message":"method not allowed"}]}"#,
            false,
        );
    }

    let req_headers = req.headers().clone();
    let q_suffix = match query {
        Some(q) if !q.is_empty() => format!("?{q}"),
        _ => String::new(),
    };

    // 4. Merged Catalog
    if *route == V2Route::Catalog {
        return handle_catalog(method, &q_suffix, &req_headers, &client, &state).await;
    }

    // 5. Smart Mutable-Tag Manifest Read
    if let V2Route::Manifest { repo, reference } = route {
        return handle_manifest_read(
            method,
            repo,
            reference,
            &q_suffix,
            &req_headers,
            &client,
            &state,
        )
        .await;
    }

    // 6. Zero-Copy Streaming Blob & Tags Read
    match route {
        V2Route::Blob { repo, digest } => {
            let subpath = format!("blobs/{digest}");
            return handle_blob_or_tags_stream(
                method,
                repo,
                &subpath,
                path,
                &q_suffix,
                &req_headers,
                client_ip,
                started,
                true,
                &client,
                &state,
            )
            .await;
        }
        V2Route::TagsList { repo } => {
            return handle_blob_or_tags_stream(
                method,
                repo,
                "tags/list",
                path,
                &q_suffix,
                &req_headers,
                client_ip,
                started,
                false,
                &client,
                &state,
            )
            .await;
        }
        _ => {}
    }

    build_json_response(
        StatusCode::NOT_FOUND,
        &[],
        br#"{"errors":[{"code":"NAME_UNKNOWN","message":"endpoint not found"}]}"#,
        *method == Method::HEAD,
    )
}

async fn handle_manifest_read(
    method: &Method,
    repo: &str,
    reference: &str,
    q_suffix: &str,
    req_headers: &HeaderMap,
    client: &HttpClient,
    state: &Arc<GatewayState>,
) -> Response<Body> {
    let is_head = *method == Method::HEAD;
    let cache_repo = normalize_cache_repo(repo);
    let client_accept = header_str(req_headers, "accept");
    let cache_control = header_str(req_headers, "cache-control").to_ascii_lowercase();

    let default_accept: Option<&str> = if client_accept.trim().is_empty() {
        Some(FULL_MANIFEST_ACCEPT)
    } else {
        None
    };

    // Helper: check local private Hosted registry (<repo> and library/<repo> for single-segment)
    let try_hosted = || async {
        let mut candidates = vec![repo.to_string()];
        if !repo.contains('/') {
            candidates.push(format!("library/{repo}"));
        }
        for cand in candidates {
            let path = format!("/v2/{cand}/manifests/{reference}{q_suffix}");
            if let Ok(resp) = fetch_backend_buffered(
                client,
                &state.config.hosted_backend_url,
                method.clone(),
                &path,
                req_headers,
                None,
                LOCAL_BACKEND_TIMEOUT_SECS,
            )
            .await
            {
                if resp.status == StatusCode::OK {
                    return Some(resp);
                }
            }
        }
        None
    };

    // 1. Private Hosted-Preferred Repositories
    if state.is_hosted_preferred(repo) {
        if let Some(hosted_resp) = try_hosted().await {
            state.stats.hosted_hits.fetch_add(1, Ordering::Relaxed);
            return buffered_to_client_response(
                hosted_resp,
                Some(("x-easy-mirror-source", "hosted-private")),
                is_head,
            );
        }
    }

    // 2. Immutable Digest Pull (sha256:...)
    if reference.starts_with("sha256:") {
        let cache_path = format!("/v2/{cache_repo}/manifests/{reference}");
        let cache_res = fetch_backend_buffered(
            client,
            &state.config.cache_backend_url,
            method.clone(),
            &cache_path,
            req_headers,
            default_accept,
            state.config.manifest_timeout_secs,
        )
        .await;

        if let Ok(resp) = &cache_res {
            if resp.status == StatusCode::OK {
                if let Ok(owned_resp) = cache_res {
                    return buffered_to_client_response(
                        owned_resp,
                        Some(("x-easy-mirror-source", "cache-digest")),
                        is_head,
                    );
                }
            }
        }

        if let Some(hosted_resp) = try_hosted().await {
            state.stats.hosted_hits.fetch_add(1, Ordering::Relaxed);
            return buffered_to_client_response(
                hosted_resp,
                Some(("x-easy-mirror-source", "hosted-fallback")),
                is_head,
            );
        }

        return match cache_res {
            Ok(err_resp) => buffered_to_client_response(err_resp, None, is_head),
            Err(err) => {
                let short_ref: String = reference.chars().take(19).collect();
                log_msg(&format!(
                    "Warning: cache digest lookup error for {cache_repo}@{short_ref}: {err}"
                ));
                let status = match err {
                    BackendFetchError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
                    BackendFetchError::Other(_) => StatusCode::BAD_GATEWAY,
                };
                build_json_response(
                    status,
                    &[],
                    br#"{"errors":[{"code":"UNAVAILABLE","message":"cache backend unreachable"}]}"#,
                    is_head,
                )
            }
        };
    }

    // 3. Mutable Tag Pull (e.g. latest, jdk:1.8)
    let bypass_debounce = state.tag_ttl() == 0
        || cache_control.contains("no-cache")
        || cache_control.contains("max-age=0");
    let supports_index = client_supports_index(&client_accept);
    let cache_override_accept: Option<&str> = if supports_index || client_accept.trim().is_empty() {
        Some(FULL_MANIFEST_ACCEPT)
    } else {
        None
    };

    let cache_repo_ref = cache_repo.as_str();
    let try_serve_debounced = |entry: DebounceEntry, badge: &'static str| async move {
        let digest_path = format!("/v2/{cache_repo_ref}/manifests/{}", entry.digest);
        if let Ok(resp) = fetch_backend_buffered(
            client,
            &state.config.cache_backend_url,
            method.clone(),
            &digest_path,
            req_headers,
            cache_override_accept,
            LOCAL_BACKEND_TIMEOUT_SECS,
        )
        .await
        {
            if resp.status == StatusCode::OK {
                state.stats.debounce_hits.fetch_add(1, Ordering::Relaxed);
                return Some(buffered_to_client_response(
                    resp,
                    Some(("x-easy-mirror-cache", badge)),
                    is_head,
                ));
            }
        }
        None
    };

    if !bypass_debounce {
        if let Some(entry) = state.get_debounced(&cache_repo, reference) {
            if accept_matches(&client_accept, &entry.media_type) {
                if let Some(hit_resp) = try_serve_debounced(entry, "HIT-DEBOUNCED").await {
                    return hit_resp;
                }
                state.remove_debounced(&cache_repo, reference);
            }
        }
    }

    // Singleflight per-(repo, tag) lock coalesces concurrent pulls into 1 upstream check
    let sf_lock = state.get_singleflight_lock(&cache_repo, reference);
    let _sf_guard = sf_lock.lock().await;

    if !bypass_debounce {
        if let Some(entry) = state.get_debounced(&cache_repo, reference) {
            if accept_matches(&client_accept, &entry.media_type) {
                if let Some(hit_resp) = try_serve_debounced(entry, "HIT-COALESCED").await {
                    return hit_resp;
                }
            }
        }
    }

    // Always issue GET internally so registry:2 pull-through cache checks upstream Docker Hub
    // via HEAD and fetches/persists any updated manifest in one single roundtrip
    let revalidate_path = format!("/v2/{cache_repo}/manifests/{reference}");
    let revalidate_res = fetch_backend_buffered(
        client,
        &state.config.cache_backend_url,
        Method::GET,
        &revalidate_path,
        req_headers,
        cache_override_accept,
        state.config.manifest_timeout_secs,
    )
    .await;

    if let Ok(ref resp) = revalidate_res {
        if resp.status == StatusCode::OK {
            state
                .stats
                .upstream_revalidations
                .fetch_add(1, Ordering::Relaxed);
            let digest = header_str(&resp.headers, "docker-content-digest");
            let media_type = header_str(&resp.headers, "content-type");
            if digest.trim().starts_with("sha256:") && supports_index {
                state.record_digest(&cache_repo, reference, digest.trim(), media_type.trim());
            }
            if let Ok(owned_resp) = revalidate_res {
                return buffered_to_client_response(
                    owned_resp,
                    Some(("x-easy-mirror-cache", "REVALIDATED")),
                    is_head,
                );
            }
        }

        // 401 / 403 / 404 -> Image does not exist on Docker Hub; try private Hosted registry (:15000)
        if matches!(
            resp.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ) {
            if let Some(hosted_resp) = try_hosted().await {
                state.stats.hosted_hits.fetch_add(1, Ordering::Relaxed);
                return buffered_to_client_response(
                    hosted_resp,
                    Some(("x-easy-mirror-source", "hosted-fallback")),
                    is_head,
                );
            }
        }
    }

    let should_offline_fallback = match &revalidate_res {
        Err(err) => {
            log_msg(&format!(
                "Warning: upstream revalidation error for {cache_repo}:{reference}: {err}"
            ));
            true
        }
        Ok(resp) => {
            resp.status == StatusCode::TOO_MANY_REQUESTS || resp.status.is_server_error()
        }
    };

    if should_offline_fallback {
        if let Some(known_digest) = state.get_last_known_digest(&cache_repo, reference) {
            let fallback_path = format!("/v2/{cache_repo}/manifests/{known_digest}");
            if let Ok(f_resp) = fetch_backend_buffered(
                client,
                &state.config.cache_backend_url,
                method.clone(),
                &fallback_path,
                req_headers,
                cache_override_accept,
                LOCAL_BACKEND_TIMEOUT_SECS,
            )
            .await
            {
                if f_resp.status == StatusCode::OK {
                    state
                        .stats
                        .offline_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                    let short_dgst: String = known_digest.chars().take(19).collect();
                    log_msg(&format!(
                        "Served offline cached digest for {cache_repo}:{reference} ({short_dgst})"
                    ));
                    return buffered_to_client_response(
                        f_resp,
                        Some(("x-easy-mirror-cache", "OFFLINE-FALLBACK")),
                        is_head,
                    );
                }
            }
        }

        if let Some(hosted_resp) = try_hosted().await {
            state
                .stats
                .offline_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return buffered_to_client_response(
                hosted_resp,
                Some(("x-easy-mirror-cache", "HOSTED-OFFLINE-FALLBACK")),
                is_head,
            );
        }
    }

    match revalidate_res {
        Ok(err_resp) => buffered_to_client_response(err_resp, None, is_head),
        Err(BackendFetchError::Timeout(_)) => build_json_response(
            StatusCode::GATEWAY_TIMEOUT,
            &[],
            br#"{"errors":[{"code":"UNAVAILABLE","message":"upstream registry timed out"}]}"#,
            is_head,
        ),
        Err(BackendFetchError::Other(_)) => build_json_response(
            StatusCode::BAD_GATEWAY,
            &[],
            br#"{"errors":[{"code":"UNAVAILABLE","message":"upstream registry unreachable"}]}"#,
            is_head,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn observe_blob_stream(
    mut backend_body: Body,
    expected_len: Option<u64>,
    idle_timeout_secs: u64,
    access_log: bool,
    client_ip: String,
    method: Method,
    client_path: String,
    status_code: u16,
    backend_label: &'static str,
    started: Instant,
) -> Body {
    let (mut sender, out_body) = Body::channel();

    tokio::spawn(async move {
        let mut transferred: u64 = 0;
        let expected_suffix = expected_len
            .map(|n| format!(" / {}", format_bytes(n)))
            .unwrap_or_default();

        loop {
            let next_chunk =
                run_with_optional_timeout(idle_timeout_secs, backend_body.data()).await;
            match next_chunk {
                Ok(Some(Ok(chunk))) => {
                    let chunk_len = chunk.len() as u64;
                    if sender.send_data(chunk).await.is_err() {
                        let secs = started.elapsed().as_secs_f64();
                        log_msg(&format!(
                            "{client_ip} {method} {client_path} -> {status_code} [{backend_label}] client-disconnected after {}{expected_suffix} in {secs:.1}s",
                            format_bytes(transferred)
                        ));
                        return;
                    }
                    transferred = transferred.saturating_add(chunk_len);
                }
                Ok(Some(Err(err))) => {
                    let secs = started.elapsed().as_secs_f64();
                    log_msg(&format!(
                        "Warning: {client_ip} {method} {client_path} -> {status_code} [{backend_label}] stream-error after {}{expected_suffix} in {secs:.1}s: {err}",
                        format_bytes(transferred)
                    ));
                    sender.abort();
                    return;
                }
                Ok(None) => {
                    let secs = started.elapsed().as_secs_f64();
                    if let Some(expected) = expected_len {
                        if transferred < expected {
                            log_msg(&format!(
                                "Warning: {client_ip} {method} {client_path} -> {status_code} [{backend_label}] stream-truncated {} / {} in {secs:.1}s",
                                format_bytes(transferred),
                                format_bytes(expected)
                            ));
                            sender.abort();
                            return;
                        }
                    }
                    if access_log {
                        let mib_per_sec = if secs > 0.001 {
                            (transferred as f64 / (1024.0 * 1024.0)) / secs
                        } else {
                            0.0
                        };
                        log_msg(&format!(
                            "{client_ip} {method} {client_path} -> {status_code} [{backend_label}] stream-done {} in {secs:.1}s ({mib_per_sec:.2} MiB/s)",
                            format_bytes(transferred)
                        ));
                    }
                    return;
                }
                Err(_) => {
                    let secs = started.elapsed().as_secs_f64();
                    log_msg(&format!(
                        "Warning: {client_ip} {method} {client_path} -> {status_code} [{backend_label}] stream-idle-timeout ({idle_timeout_secs}s) after {}{expected_suffix} in {secs:.1}s",
                        format_bytes(transferred)
                    ));
                    sender.abort();
                    return;
                }
            }
        }
    });

    out_body
}

#[allow(clippy::too_many_arguments)]
async fn handle_blob_or_tags_stream(
    method: &Method,
    repo: &str,
    subpath: &str,
    client_path: &str,
    q_suffix: &str,
    req_headers: &HeaderMap,
    client_ip: &str,
    started: Instant,
    is_blob: bool,
    client: &HttpClient,
    state: &Arc<GatewayState>,
) -> Response<Body> {
    let is_head = *method == Method::HEAD;
    let cache_repo = normalize_cache_repo(repo);
    let client_host = header_str(req_headers, "host");
    let client_proto = header_str(req_headers, "x-forwarded-proto");
    let range_hdr = header_str(req_headers, "range");

    let mut targets: Vec<(String, String, &'static str)> = Vec::with_capacity(3);
    if state.is_hosted_preferred(repo) {
        targets.push((
            state.config.hosted_backend_url.clone(),
            format!("/v2/{repo}/{subpath}{q_suffix}"),
            "hosted",
        ));
        targets.push((
            state.config.cache_backend_url.clone(),
            format!("/v2/{cache_repo}/{subpath}{q_suffix}"),
            "cache",
        ));
    } else {
        targets.push((
            state.config.cache_backend_url.clone(),
            format!("/v2/{cache_repo}/{subpath}{q_suffix}"),
            "cache",
        ));
        targets.push((
            state.config.hosted_backend_url.clone(),
            format!("/v2/{repo}/{subpath}{q_suffix}"),
            "hosted",
        ));
        if !repo.contains('/') {
            targets.push((
                state.config.hosted_backend_url.clone(),
                format!("/v2/library/{repo}/{subpath}{q_suffix}"),
                "hosted",
            ));
        }
    }

    let mut last_error_response: Option<Response<Body>> = None;
    let mut primary_failure: Option<PrimaryStreamFailure> = None;
    let header_timeout_secs = state.config.blob_header_timeout_secs;

    for (idx, (base_url, target_path, backend_label)) in targets.iter().enumerate() {
        let full_url = format!("{base_url}{target_path}");
        let Ok(uri) = full_url.parse::<Uri>() else {
            continue;
        };

        let mut req_builder = Request::builder().method(method.clone()).uri(uri);
        if let Some(h_mut) = req_builder.headers_mut() {
            for (k, v) in req_headers.iter() {
                if !is_hop_by_hop(k) && k != HOST && !k.as_str().eq_ignore_ascii_case("expect") {
                    h_mut.append(k.clone(), v.clone());
                }
            }
        }
        let Ok(out_req) = req_builder.body(Body::empty()) else {
            continue;
        };

        // Timeout applies only to receiving response headers; body streams with per-chunk idle timeout
        match run_with_optional_timeout(header_timeout_secs, client.request(out_req)).await {
            Ok(Ok(backend_resp)) => {
                let code = backend_resp.status();
                let acceptable = matches!(
                    code,
                    StatusCode::OK
                        | StatusCode::PARTIAL_CONTENT
                        | StatusCode::NOT_MODIFIED
                        | StatusCode::TEMPORARY_REDIRECT
                );

                let (parts, body) = backend_resp.into_parts();
                let mut clean_headers = HeaderMap::new();
                for (k, v) in parts.headers.iter() {
                    if is_hop_by_hop(k) {
                        continue;
                    }
                    if k == LOCATION {
                        if let Ok(loc_str) = v.to_str() {
                            let rewritten = rewrite_location_header(
                                loc_str,
                                &client_host,
                                &client_proto,
                                &state.config.hosted_backend_url,
                                &state.config.cache_backend_url,
                            );
                            if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                                clean_headers.insert(LOCATION, hv);
                                continue;
                            }
                        }
                    }
                    clean_headers.append(k.clone(), v.clone());
                }
                ensure_registry_api_header(&mut clean_headers);
                clean_headers.insert(
                    HeaderName::from_static("x-easy-mirror-source"),
                    HeaderValue::from_static(backend_label),
                );

                if acceptable {
                    let expected_len = clean_headers
                        .get(CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok());

                    let should_observe = is_blob
                        && !is_head
                        && matches!(code, StatusCode::OK | StatusCode::PARTIAL_CONTENT);

                    let out_body = if is_head {
                        Body::empty()
                    } else if should_observe {
                        if state.config.access_log {
                            let ttfb_ms = started.elapsed().as_millis();
                            let range_part = if range_hdr.is_empty() {
                                String::new()
                            } else {
                                format!(" range={range_hdr}")
                            };
                            let size_part = expected_len
                                .map(|n| format!(" size={}", format_bytes(n)))
                                .unwrap_or_default();
                            log_msg(&format!(
                                "{client_ip} {method} {client_path} -> {} [{backend_label}] stream-start{range_part}{size_part} (ttfb {ttfb_ms}ms)",
                                code.as_u16()
                            ));
                        }
                        observe_blob_stream(
                            body,
                            expected_len,
                            state.config.blob_idle_timeout_secs,
                            state.config.access_log,
                            client_ip.to_string(),
                            method.clone(),
                            client_path.to_string(),
                            code.as_u16(),
                            backend_label,
                            started,
                        )
                    } else {
                        body
                    };

                    let mut resp_out = Response::new(out_body);
                    *resp_out.status_mut() = code;
                    *resp_out.headers_mut() = clean_headers;
                    if should_observe {
                        resp_out.extensions_mut().insert(StreamAccessLogged);
                    }
                    return resp_out;
                }

                if idx == 0 && code != StatusCode::NOT_FOUND {
                    log_msg(&format!(
                        "Warning: {client_ip} {method} {client_path} [{backend_label}] returned HTTP {} from {full_url}",
                        code.as_u16()
                    ));
                }

                let mut resp_out = Response::new(if is_head { Body::empty() } else { body });
                *resp_out.status_mut() = code;
                *resp_out.headers_mut() = clean_headers;

                if idx == 0 || code != StatusCode::NOT_FOUND {
                    last_error_response = Some(resp_out);
                }
            }
            Ok(Err(err)) => {
                if idx == 0 {
                    primary_failure = Some(PrimaryStreamFailure::Transport);
                    log_msg(&format!(
                        "Warning: {client_ip} {method} {client_path} [{backend_label}] stream attempt error on {full_url}: {err}"
                    ));
                }
            }
            Err(_) => {
                if idx == 0 {
                    primary_failure = Some(PrimaryStreamFailure::Timeout);
                    log_msg(&format!(
                        "Warning: {client_ip} {method} {client_path} [{backend_label}] stream header timeout ({header_timeout_secs}s) on {full_url}"
                    ));
                }
            }
        }
    }

    if let Some(err_resp) = last_error_response {
        return err_resp;
    }

    match primary_failure {
        Some(PrimaryStreamFailure::Timeout) => build_json_response(
            StatusCode::GATEWAY_TIMEOUT,
            &[],
            br#"{"errors":[{"code":"UNAVAILABLE","message":"upstream registry timed out"}]}"#,
            is_head,
        ),
        Some(PrimaryStreamFailure::Transport) => build_json_response(
            StatusCode::BAD_GATEWAY,
            &[],
            br#"{"errors":[{"code":"UNAVAILABLE","message":"upstream registry unreachable"}]}"#,
            is_head,
        ),
        None => build_json_response(
            StatusCode::NOT_FOUND,
            &[],
            br#"{"errors":[{"code":"BLOB_UNKNOWN","message":"blob unknown to registry"}]}"#,
            is_head,
        ),
    }
}

async fn proxy_write_to_hosted(
    req: Request<Body>,
    route: &V2Route,
    client: &HttpClient,
    state: &Arc<GatewayState>,
) -> Response<Body> {
    let method = req.method().clone();
    let is_head = method == Method::HEAD;
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let client_host = header_str(req.headers(), "host");
    let client_proto = header_str(req.headers(), "x-forwarded-proto");

    let full_url = format!("{}{}", state.config.hosted_backend_url, path_and_query);
    let Ok(uri) = full_url.parse::<Uri>() else {
        return build_json_response(
            StatusCode::BAD_REQUEST,
            &[],
            br#"{"errors":[{"code":"UNSUPPORTED","message":"invalid request target"}]}"#,
            is_head,
        );
    };

    let (parts, incoming_body) = req.into_parts();
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    if let Some(h_mut) = builder.headers_mut() {
        for (k, v) in parts.headers.iter() {
            // Strip hop-by-hop, Host, and Expect (hyper::Server handles client 100-continue natively)
            if is_hop_by_hop(k) || k == HOST || k.as_str().eq_ignore_ascii_case("expect") {
                continue;
            }
            h_mut.append(k.clone(), v.clone());
        }
    }

    let Ok(out_req) = builder.body(incoming_body) else {
        return build_json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &[],
            br#"{"errors":[{"code":"UNAVAILABLE","message":"failed to construct hosted request"}]}"#,
            is_head,
        );
    };

    let backend_resp = match client.request(out_req).await {
        Ok(r) => r,
        Err(err) => {
            log_msg(&format!(
                "Warning: hosted write error ({method} {path_and_query}): {err}"
            ));
            return build_json_response(
                StatusCode::BAD_GATEWAY,
                &[],
                br#"{"errors":[{"code":"UNAVAILABLE","message":"private hosted registry unreachable"}]}"#,
                is_head,
            );
        }
    };

    let status = backend_resp.status();
    if method == Method::PUT && status.is_success() {
        if let V2Route::Manifest { repo, reference } = route {
            state.register_hosted_repo(repo);
            state.clear_debounce(Some(repo), Some(reference));
        }
    }

    let (resp_parts, resp_body) = backend_resp.into_parts();
    let mut clean_headers = HeaderMap::new();
    for (k, v) in resp_parts.headers.iter() {
        if is_hop_by_hop(k) {
            continue;
        }
        if k == LOCATION {
            if let Ok(loc_str) = v.to_str() {
                let rewritten = rewrite_location_header(
                    loc_str,
                    &client_host,
                    &client_proto,
                    &state.config.hosted_backend_url,
                    &state.config.cache_backend_url,
                );
                if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                    clean_headers.insert(LOCATION, hv);
                    continue;
                }
            }
        }
        clean_headers.append(k.clone(), v.clone());
    }
    ensure_registry_api_header(&mut clean_headers);
    clean_headers.insert(
        HeaderName::from_static("x-easy-mirror-source"),
        HeaderValue::from_static("hosted-write"),
    );

    let mut out = Response::new(if is_head { Body::empty() } else { resp_body });
    *out.status_mut() = status;
    *out.headers_mut() = clean_headers;
    out
}

#[derive(Deserialize)]
struct CatalogDoc {
    #[serde(default)]
    repositories: Vec<String>,
}

async fn handle_catalog(
    method: &Method,
    q_suffix: &str,
    req_headers: &HeaderMap,
    client: &HttpClient,
    state: &Arc<GatewayState>,
) -> Response<Body> {
    let is_head = *method == Method::HEAD;
    let mut merged = BTreeSet::new();
    let path = format!("/v2/_catalog{q_suffix}");

    for base in [
        &state.config.cache_backend_url,
        &state.config.hosted_backend_url,
    ] {
        if let Ok(resp) = fetch_backend_buffered(
            client,
            base,
            Method::GET,
            &path,
            req_headers,
            None,
            LOCAL_BACKEND_TIMEOUT_SECS,
        )
        .await
        {
            if resp.status == StatusCode::OK && !resp.body.is_empty() {
                if let Ok(doc) = serde_json::from_slice::<CatalogDoc>(&resp.body) {
                    for item in doc.repositories {
                        if !item.is_empty() {
                            merged.insert(item);
                        }
                    }
                }
            }
        }
    }

    let payload = serde_json::to_vec(&json!({
        "repositories": merged.into_iter().collect::<Vec<_>>()
    }))
    .unwrap_or_else(|_| b"{\"repositories\":[]}".to_vec());

    build_json_response(StatusCode::OK, &[], &payload, is_head)
}

fn handle_admin_status(
    query: Option<&str>,
    is_head: bool,
    state: &Arc<GatewayState>,
) -> Response<Body> {
    let snapshot = state.status_snapshot();
    let wants_brief = query
        .map(|q| {
            q.split('&')
                .any(|pair| pair == "format=brief" || pair == "brief=1")
        })
        .unwrap_or(false);

    if wants_brief {
        return build_text_response(StatusCode::OK, &snapshot.to_brief_line(), is_head);
    }

    let payload = serde_json::to_vec_pretty(&snapshot).unwrap_or_else(|_| b"{}".to_vec());
    build_json_response(StatusCode::OK, &[], &payload, is_head)
}

#[derive(Default, Deserialize)]
struct RefreshRequest {
    #[serde(default)]
    all: bool,
    image: Option<String>,
    repo: Option<String>,
    tag: Option<String>,
}

async fn handle_admin_refresh(body: Body, state: &Arc<GatewayState>) -> Response<Body> {
    let raw = match read_body_bounded(body, MAX_ADMIN_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            let msg = json!({"status": "error", "message": err}).to_string();
            return build_json_response(StatusCode::BAD_REQUEST, &[], msg.as_bytes(), false);
        }
    };

    let parsed: RefreshRequest = if raw.iter().all(|b| b.is_ascii_whitespace()) {
        RefreshRequest::default()
    } else {
        match serde_json::from_slice(&raw) {
            Ok(p) => p,
            Err(err) => {
                let msg = json!({"status": "error", "message": format!("invalid JSON: {err}")})
                    .to_string();
                return build_json_response(StatusCode::BAD_REQUEST, &[], msg.as_bytes(), false);
            }
        }
    };

    let image_str = parsed.image.as_deref().unwrap_or("").trim();
    let repo_str = parsed.repo.as_deref().unwrap_or("").trim();

    let resp_val = if parsed.all || (image_str.is_empty() && repo_str.is_empty()) {
        let cleared = state.clear_debounce(None, None);
        json!({
            "status": "ok",
            "scope": "all",
            "cleared": cleared,
        })
    } else {
        let (repo, tag_opt) = if !image_str.is_empty() {
            let (r, t) = parse_image_spec(image_str);
            (r, Some(t))
        } else {
            let r = normalize_cache_repo(repo_str);
            let t = parsed
                .tag
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            (r, t)
        };
        let cleared = state.clear_debounce(Some(&repo), tag_opt.as_deref());
        json!({
            "status": "ok",
            "repo": repo,
            "tag": tag_opt.unwrap_or_else(|| "*".to_string()),
            "cleared": cleared,
        })
    };

    log_msg(&format!("Manual cache refresh triggered: {resp_val}"));
    let payload = serde_json::to_vec(&resp_val).unwrap_or_else(|_| b"{}".to_vec());
    build_json_response(StatusCode::OK, &[], &payload, false)
}

#[derive(Deserialize)]
struct TtlRequest {
    ttl: Option<u64>,
}

async fn handle_admin_ttl(body: Body, state: &Arc<GatewayState>) -> Response<Body> {
    let raw = match read_body_bounded(body, MAX_ADMIN_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            let msg = json!({"status": "error", "message": err}).to_string();
            return build_json_response(StatusCode::BAD_REQUEST, &[], msg.as_bytes(), false);
        }
    };

    let new_ttl = if raw.iter().all(|b| b.is_ascii_whitespace()) {
        60
    } else {
        match serde_json::from_slice::<TtlRequest>(&raw) {
            Ok(req) => req.ttl.unwrap_or(60),
            Err(err) => {
                let msg = json!({"status": "error", "message": format!("invalid JSON: {err}")})
                    .to_string();
                return build_json_response(StatusCode::BAD_REQUEST, &[], msg.as_bytes(), false);
            }
        }
    };

    state.set_tag_ttl(new_ttl);
    let payload = serde_json::to_vec(&json!({
        "status": "ok",
        "tag_ttl_seconds": new_ttl,
    }))
    .unwrap_or_else(|_| b"{}".to_vec());
    build_json_response(StatusCode::OK, &[], &payload, false)
}
