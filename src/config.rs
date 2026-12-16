use std::env;
use std::net::{IpAddr, SocketAddr};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const DEFAULT_MANIFEST_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_BLOB_HEADER_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_BLOB_IDLE_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub listen_addr: SocketAddr,
    pub cache_backend_url: String,
    pub hosted_backend_url: String,
    pub state_file: String,
    pub initial_tag_ttl_secs: u64,
    pub private_prefixes: Vec<String>,
    pub access_log: bool,
    pub manifest_timeout_secs: u64,
    pub blob_header_timeout_secs: u64,
    pub blob_idle_timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Serve,
    Warm {
        all_arch: bool,
        images: Vec<String>,
    },
    Status,
    Version,
    Help,
}

impl GatewayConfig {
    pub fn from_env() -> Self {
        let host_str = env_non_empty("GATEWAY_LISTEN_HOST").unwrap_or_else(|| "0.0.0.0".to_string());
        let ip: IpAddr = host_str.parse().unwrap_or_else(|_| IpAddr::from([0, 0, 0, 0]));
        let port: u16 = env_non_empty("GATEWAY_LISTEN_PORT")
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(3000);

        let cache_backend_url = normalize_base_url(&resolve_backend_url(
            "CACHE_BACKEND_URL",
            "CACHE_BACKEND_HOST",
            "CACHE_BACKEND_PORT",
            "docker-registry-cache",
            5001,
        ));

        let hosted_backend_url = normalize_base_url(&resolve_backend_url(
            "HOSTED_BACKEND_URL",
            "HOSTED_BACKEND_HOST",
            "HOSTED_BACKEND_PORT",
            "docker-registry",
            5000,
        ));

        let state_file = env::var("GATEWAY_STATE_FILE")
            .unwrap_or_else(|_| "/var/lib/registry/.easy-gateway-state.json".to_string());

        let initial_tag_ttl_secs = env_non_empty("DOCKER_TAG_TTL")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60);

        let raw_prefixes = env_non_empty("DOCKER_PRIVATE_PREFIXES").unwrap_or_default();
        let private_prefixes = raw_prefixes
            .split(',')
            .map(|p| p.trim().trim_matches('/'))
            .filter(|p| !p.is_empty())
            .map(|p| format!("{p}/"))
            .collect();

        let access_log = env_bool("GATEWAY_ACCESS_LOG", true);
        let manifest_timeout_secs = env_u64(
            "GATEWAY_MANIFEST_TIMEOUT_SECS",
            DEFAULT_MANIFEST_TIMEOUT_SECS,
        );
        let blob_header_timeout_secs = env_u64(
            "GATEWAY_BLOB_HEADER_TIMEOUT_SECS",
            DEFAULT_BLOB_HEADER_TIMEOUT_SECS,
        );
        let blob_idle_timeout_secs = env_u64(
            "GATEWAY_BLOB_IDLE_TIMEOUT_SECS",
            DEFAULT_BLOB_IDLE_TIMEOUT_SECS,
        );

        Self {
            listen_addr: SocketAddr::new(ip, port),
            cache_backend_url,
            hosted_backend_url,
            state_file,
            initial_tag_ttl_secs,
            private_prefixes,
            access_log,
            manifest_timeout_secs,
            blob_header_timeout_secs,
            blob_idle_timeout_secs,
        }
    }
}

pub fn parse_bool_flag(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn env_bool(key: &str, default: bool) -> bool {
    env_non_empty(key)
        .map(|v| parse_bool_flag(&v, default))
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    env_non_empty(key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn resolve_backend_url(
    url_key: &str,
    host_key: &str,
    port_key: &str,
    default_host: &str,
    default_port: u16,
) -> String {
    if let Some(full_url) = env_non_empty(url_key) {
        return full_url;
    }
    // Backward compatibility with legacy DOCKER_REGISTRY_URL if set for hosted
    if url_key == "HOSTED_BACKEND_URL" {
        if let Some(legacy_url) = env_non_empty("DOCKER_REGISTRY_URL") {
            return legacy_url;
        }
    }
    let host = env_non_empty(host_key).unwrap_or_else(|| default_host.to_string());
    let port = env_non_empty(port_key)
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(default_port);
    format!("http://{host}:{port}")
}

pub fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let collected: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let Some(first) = collected.first() else {
        return Ok(CliCommand::Serve);
    };

    match first.as_str() {
        "serve" => Ok(CliCommand::Serve),
        "status" | "--status" => Ok(CliCommand::Status),
        "--version" | "-V" | "version" => Ok(CliCommand::Version),
        "--help" | "-h" | "help" => Ok(CliCommand::Help),
        "warm" | "--warm" => {
            let mut all_arch = false;
            let mut images = Vec::new();
            for arg in collected.iter().skip(1) {
                if arg == "--all-arch" {
                    all_arch = true;
                } else if arg == "--help" || arg == "-h" {
                    return Ok(CliCommand::Help);
                } else if arg.starts_with('-') {
                    return Err(format!("Unknown warm option: '{arg}'"));
                } else {
                    images.push(arg.clone());
                }
            }
            if images.is_empty() {
                return Err(
                    "Usage: registry-mirror-proxy warm [--all-arch] <image1> [image2 ...]".to_string(),
                );
            }
            Ok(CliCommand::Warm { all_arch, images })
        }
        other => Err(format!(
            "Unknown subcommand or flag: '{other}'. Run 'registry-mirror-proxy --help' for usage."
        )),
    }
}

pub fn print_usage() {
    println!(
        "\
registry-mirror-proxy v{VERSION}
Smart OCI Registry V2 Pull-Through & Group Gateway (zero docker.sock)

USAGE:
    registry-mirror-proxy [serve]
    registry-mirror-proxy warm [--all-arch] <image1> [image2 ...]
    registry-mirror-proxy status
    registry-mirror-proxy --version | --help

ENVIRONMENT VARIABLES:
    GATEWAY_LISTEN_HOST      Listen bind address (default: 0.0.0.0)
    GATEWAY_LISTEN_PORT      Listen TCP port (default: 3000)
    CACHE_BACKEND_URL        Pull-through cache registry URL (default: http://docker-registry-cache:5001)
    HOSTED_BACKEND_URL       Private hosted registry URL (default: http://docker-registry:5000)
    DOCKER_TAG_TTL                   Mutable tag digest debounce window in seconds (default: 60, 0 = always revalidate)
    DOCKER_PRIVATE_PREFIXES          Comma-separated private repo prefixes routed to hosted first
    GATEWAY_STATE_FILE               Persistent state JSON path (default: /var/lib/registry/.easy-gateway-state.json)
    GATEWAY_ACCESS_LOG               Enable per-request & blob stream logging (default: true)
    GATEWAY_MANIFEST_TIMEOUT_SECS    Upstream manifest request timeout in seconds (default: 180, 0 = unlimited)
    GATEWAY_BLOB_HEADER_TIMEOUT_SECS Blob response-header wait timeout in seconds (default: 300, 0 = unlimited)
    GATEWAY_BLOB_IDLE_TIMEOUT_SECS   Blob stream per-chunk idle timeout in seconds (default: 600, 0 = unlimited)"
    );
}
