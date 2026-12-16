use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{GatewayConfig, VERSION};

pub fn log_msg(msg: &str) {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    println!("[{ts}] [registry-mirror-proxy] {msg}");
}

pub fn normalize_cache_repo(repo: &str) -> String {
    if repo.contains('/') {
        repo.to_string()
    } else {
        format!("library/{repo}")
    }
}

pub fn parse_image_spec(image: &str) -> (String, String) {
    let mut img = image.trim();
    for prefix in ["docker.io/", "index.docker.io/", "registry-1.docker.io/"] {
        if let Some(stripped) = img.strip_prefix(prefix) {
            img = stripped;
            break;
        }
    }

    let (repo_part, reference) = if let Some((before_at, digest)) = img.split_once('@') {
        let clean_repo = match before_at.rsplit_once(':') {
            Some((r, after_colon)) if !after_colon.contains('/') => r,
            _ => before_at,
        };
        (clean_repo, digest)
    } else {
        match img.rsplit_once(':') {
            Some((r, tag)) if !tag.contains('/') && !tag.is_empty() => (r, tag),
            _ => (img, "latest"),
        }
    };

    (normalize_cache_repo(repo_part), reference.to_string())
}

#[derive(Debug, Clone)]
pub struct DebounceEntry {
    pub digest: String,
    pub media_type: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownDigestEntry {
    pub digest: String,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistentData {
    #[serde(default)]
    hosted_repos: BTreeSet<String>,
    #[serde(default)]
    last_known_digests: HashMap<String, KnownDigestEntry>,
}

#[derive(Debug, Default)]
pub struct GatewayStats {
    pub debounce_hits: AtomicU64,
    pub upstream_revalidations: AtomicU64,
    pub digest_updates: AtomicU64,
    pub offline_fallbacks: AtomicU64,
    pub hosted_hits: AtomicU64,
    pub pushes: AtomicU64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub debounce_hits: u64,
    pub upstream_revalidations: u64,
    pub digest_updates: u64,
    pub offline_fallbacks: u64,
    pub hosted_hits: u64,
    pub pushes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub status: String,
    pub engine: String,
    pub version: String,
    pub tag_ttl_seconds: u64,
    pub active_debounced_tags: usize,
    pub known_tags: usize,
    pub hosted_repos: Vec<String>,
    pub private_prefixes: Vec<String>,
    pub stats: StatsSnapshot,
}

impl StatusSnapshot {
    pub fn to_brief_line(&self) -> String {
        format!(
            "Engine: Rust v{} | Tag TTL: {}s | Known Tags: {} | Revalidations: {} (Updates: {}, Debounce Hits: {}) | Private Repos: {}",
            self.version,
            self.tag_ttl_seconds,
            self.known_tags,
            self.stats.upstream_revalidations,
            self.stats.digest_updates,
            self.stats.debounce_hits,
            self.hosted_repos.len()
        )
    }
}

type TagKey = (String, String);
type SingleflightLock = Arc<tokio::sync::Mutex<()>>;

pub struct GatewayState {
    pub config: GatewayConfig,
    tag_ttl_secs: AtomicU64,
    debounce_cache: RwLock<HashMap<TagKey, DebounceEntry>>,
    persistent: RwLock<PersistentData>,
    persist_file_lock: Mutex<()>,
    inflight_locks: Mutex<HashMap<TagKey, SingleflightLock>>,
    pub stats: GatewayStats,
}

impl GatewayState {
    pub fn new(config: GatewayConfig) -> Self {
        let initial_ttl = config.initial_tag_ttl_secs;
        let loaded = Self::load_from_disk(&config.state_file, initial_ttl);

        Self {
            config,
            tag_ttl_secs: AtomicU64::new(initial_ttl),
            debounce_cache: RwLock::new(HashMap::new()),
            persistent: RwLock::new(loaded),
            persist_file_lock: Mutex::new(()),
            inflight_locks: Mutex::new(HashMap::new()),
            stats: GatewayStats::default(),
        }
    }

    fn load_from_disk(path: &str, ttl: u64) -> PersistentData {
        if path.is_empty() || !Path::new(path).is_file() {
            return PersistentData::default();
        }
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<PersistentData>(&raw) {
                Ok(data) => {
                    log_msg(&format!(
                        "Loaded state: {} private repo(s), {} known tag digest(s), TTL={}s",
                        data.hosted_repos.len(),
                        data.last_known_digests.len(),
                        ttl
                    ));
                    data
                }
                Err(err) => {
                    log_msg(&format!("Warning: malformed state file {path}: {err}"));
                    PersistentData::default()
                }
            },
            Err(err) => {
                log_msg(&format!("Warning: could not read state file {path}: {err}"));
                PersistentData::default()
            }
        }
    }

    fn save_to_disk(&self) {
        let path_str = self.config.state_file.trim();
        if path_str.is_empty() {
            return;
        }
        let _file_guard = self
            .persist_file_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let snapshot = {
            let mut guard = self.persistent.write().unwrap_or_else(|e| e.into_inner());
            if guard.last_known_digests.len() > 5000 {
                let mut entries: Vec<(String, KnownDigestEntry)> =
                    guard.last_known_digests.drain().collect();
                entries.sort_by(|a, b| b.1.updated_at.cmp(&a.1.updated_at));
                entries.truncate(4000);
                guard.last_known_digests = entries.into_iter().collect();
            }
            guard.clone()
        };

        let path = Path::new(path_str);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(err) = fs::create_dir_all(parent) {
                    log_msg(&format!(
                        "Warning: failed to create state directory {}: {err}",
                        parent.display()
                    ));
                    return;
                }
            }
        }

        let serialized = match serde_json::to_string_pretty(&snapshot) {
            Ok(s) => s,
            Err(err) => {
                log_msg(&format!("Warning: failed to serialize state JSON: {err}"));
                return;
            }
        };

        let tmp_path = format!("{path_str}.tmp.{}", std::process::id());
        if let Err(err) = fs::write(&tmp_path, serialized) {
            log_msg(&format!("Warning: failed writing temp state {tmp_path}: {err}"));
            return;
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            log_msg(&format!("Warning: failed atomic rename to {path_str}: {err}"));
        }
    }

    pub fn tag_ttl(&self) -> u64 {
        self.tag_ttl_secs.load(Ordering::Relaxed)
    }

    pub fn set_tag_ttl(&self, new_ttl: u64) {
        self.tag_ttl_secs.store(new_ttl, Ordering::Relaxed);
        if new_ttl == 0 {
            self.clear_debounce(None, None);
        }
        log_msg(&format!("Updated mutable tag debounce TTL to {new_ttl}s"));
    }

    pub fn is_hosted_preferred(&self, repo: &str) -> bool {
        {
            let guard = self.persistent.read().unwrap_or_else(|e| e.into_inner());
            if guard.hosted_repos.contains(repo) {
                return true;
            }
        }
        let repo_with_slash = format!("{repo}/");
        for prefix in &self.config.private_prefixes {
            if repo.starts_with(prefix) || repo_with_slash == *prefix {
                return true;
            }
        }
        false
    }

    pub fn register_hosted_repo(&self, repo: &str) {
        self.stats.pushes.fetch_add(1, Ordering::Relaxed);
        let inserted = {
            let mut guard = self.persistent.write().unwrap_or_else(|e| e.into_inner());
            guard.hosted_repos.insert(repo.to_string())
        };
        if inserted {
            self.save_to_disk();
            log_msg(&format!("Registered private hosted repository: {repo}"));
        }
    }

    pub fn get_singleflight_lock(&self, cache_repo: &str, tag: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = (cache_repo.to_string(), tag.to_string());
        let mut guard = self.inflight_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            return Arc::clone(existing);
        }
        if guard.len() > 2048 {
            guard.retain(|_, lk| Arc::strong_count(lk) > 1);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(key, Arc::clone(&lock));
        lock
    }

    pub fn get_debounced(&self, cache_repo: &str, tag: &str) -> Option<DebounceEntry> {
        let now = Instant::now();
        let key = (cache_repo.to_string(), tag.to_string());
        let guard = self.debounce_cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .filter(|entry| now < entry.expires_at)
            .cloned()
    }

    pub fn remove_debounced(&self, cache_repo: &str, tag: &str) {
        let key = (cache_repo.to_string(), tag.to_string());
        let mut guard = self
            .debounce_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&key);
    }

    pub fn get_last_known_digest(&self, cache_repo: &str, tag: &str) -> Option<String> {
        let key = format!("{cache_repo}:{tag}");
        let guard = self.persistent.read().unwrap_or_else(|e| e.into_inner());
        guard
            .last_known_digests
            .get(&key)
            .map(|e| e.digest.clone())
            .filter(|d| d.starts_with("sha256:"))
    }

    pub fn record_digest(&self, cache_repo: &str, tag: &str, digest: &str, media_type: &str) {
        let clean_mt = media_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let key_str = format!("{cache_repo}:{tag}");

        let ttl = self.tag_ttl();
        if ttl > 0 {
            let mut d_guard = self
                .debounce_cache
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if d_guard.len() > 10_000 {
                let now = Instant::now();
                d_guard.retain(|_, v| now < v.expires_at);
            }
            d_guard.insert(
                (cache_repo.to_string(), tag.to_string()),
                DebounceEntry {
                    digest: digest.to_string(),
                    media_type: clean_mt.clone(),
                    expires_at: Instant::now() + Duration::from_secs(ttl),
                },
            );
        }

        let changed = {
            let mut p_guard = self.persistent.write().unwrap_or_else(|e| e.into_inner());
            let prev_digest = p_guard
                .last_known_digests
                .get(&key_str)
                .map(|e| e.digest.clone());

            if let Some(ref prev) = prev_digest {
                if prev != digest {
                    self.stats.digest_updates.fetch_add(1, Ordering::Relaxed);
                    let prev_short: String = prev.chars().take(19).collect();
                    let new_short: String = digest.chars().take(19).collect();
                    log_msg(&format!(
                        "Detected upstream tag update for {key_str}: {prev_short} -> {new_short}"
                    ));
                }
            }

            if prev_digest.as_deref() != Some(digest) {
                p_guard.last_known_digests.insert(
                    key_str,
                    KnownDigestEntry {
                        digest: digest.to_string(),
                        media_type: clean_mt,
                        updated_at: Utc::now().timestamp(),
                    },
                );
                true
            } else {
                false
            }
        };

        if changed {
            self.save_to_disk();
        }
    }

    pub fn clear_debounce(&self, repo: Option<&str>, tag: Option<&str>) -> usize {
        let mut guard = self
            .debounce_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(target_repo) = repo.filter(|r| !r.is_empty()) else {
            let count = guard.len();
            guard.clear();
            return count;
        };

        let normalized = normalize_cache_repo(target_repo);
        let before = guard.len();
        guard.retain(|(r, t), _| {
            let repo_match = r == target_repo || r == &normalized;
            let tag_match = match tag.filter(|tg| !tg.is_empty()) {
                Some(wanted_tag) => t == wanted_tag,
                None => true,
            };
            !(repo_match && tag_match)
        });
        before.saturating_sub(guard.len())
    }

    pub fn status_snapshot(&self) -> StatusSnapshot {
        let now = Instant::now();
        let active_debounced = {
            let guard = self.debounce_cache.read().unwrap_or_else(|e| e.into_inner());
            guard.values().filter(|e| now < e.expires_at).count()
        };

        let (known_tags, hosted_repos) = {
            let guard = self.persistent.read().unwrap_or_else(|e| e.into_inner());
            (
                guard.last_known_digests.len(),
                guard.hosted_repos.iter().cloned().collect(),
            )
        };

        StatusSnapshot {
            status: "ok".to_string(),
            engine: "rust".to_string(),
            version: VERSION.to_string(),
            tag_ttl_seconds: self.tag_ttl(),
            active_debounced_tags: active_debounced,
            known_tags,
            hosted_repos,
            private_prefixes: self.config.private_prefixes.clone(),
            stats: StatsSnapshot {
                debounce_hits: self.stats.debounce_hits.load(Ordering::Relaxed),
                upstream_revalidations: self.stats.upstream_revalidations.load(Ordering::Relaxed),
                digest_updates: self.stats.digest_updates.load(Ordering::Relaxed),
                offline_fallbacks: self.stats.offline_fallbacks.load(Ordering::Relaxed),
                hosted_hits: self.stats.hosted_hits.load(Ordering::Relaxed),
                pushes: self.stats.pushes.load(Ordering::Relaxed),
            },
        }
    }
}
