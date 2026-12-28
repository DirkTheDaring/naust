//! Server-side managed pull-through proxy service backed by an atomic,
//! human-readable TOML file (`proxy.managed.toml`, default
//! `/var/lib/naust/proxy.managed.toml`).
//!
//! Mirrors [`crate::auth_admin::ManagedAuthService`] (ADR-011, ADR-024, ADR-025):
//! - `crates/naust-core` and `crates/naust-auth` remain 100% untouched by proxy admin I/O.
//! - Live proxy state is held in `Arc<RwLock<Arc<ProxyLiveState>>>` so routing and
//!   background GC/scrub workers observe mutations immediately without restart.
//! - Existing `redb 5` `ProxyCacheIndex` and `ProxyStoragePort` handles are reused
//!   by stable upstream `id` across `PATCH`/`PUT` mutations to prevent `redb` file-lock
//!   contention.

use crate::application::ProxyTarget;
use crate::config::{
    Config, EvictionPolicy, ProxyConfig, ProxyMode, ProxyRepoRule, RedirectPolicy, StorageBackend,
    TagPolicy,
};
use crate::http_api::handlers::format_rfc3339;
use crate::proxy::{
    Proxy, ProxyAllowedPrefix, ProxyHostPattern, ProxyRepoPattern, UpstreamTestResult,
    UpstreamWarning, evaluate_upstream_warnings,
};
use crate::registry::canonical_name::CanonicalRepoName;
use crate::storage::ports::ProxyStoragePort;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const PROXY_SCHEMA_VERSION: u32 = 1;
const MAX_ID_LEN: usize = 63;
const RESERVED_PREFIXES: &[&str] = &[
    "_meta", "_admin", "_oci", "v2", "token", "healthz", "readyz", "metrics",
];

#[derive(Debug, thiserror::Error)]
pub enum ProxyAdminError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("stale revision: expected ETag \"{expected}\", current revision is \"{current}\"")]
    PreconditionFailed { expected: String, current: u64 },
    #[error("internal error: {0}")]
    Internal(String),
}

/// Live runtime entry for a single configured upstream.
#[derive(Clone)]
pub struct LiveUpstreamRuntime {
    pub id: String,
    pub enabled: bool,
    pub hosts: Vec<ProxyHostPattern>,
    pub trust_x_forwarded_host: bool,
    pub path_prefix: Option<String>,
    pub max_cache_bytes: u64,
    pub cache_fs_root: Option<PathBuf>,
    pub target: ProxyTarget,
    pub engine: Arc<Proxy>,
    pub purge_lock: Arc<tokio::sync::Mutex<()>>,
    pub last_used_bytes: Arc<AtomicU64>,
}

/// Live hot-swappable proxy snapshot shared by request routing, `AppState`,
/// and the unified `proxy_gc` / `proxy_scrub` background workers.
#[derive(Clone, Default)]
pub struct ProxyLiveState {
    pub enabled: bool,
    pub upstreams: Vec<LiveUpstreamRuntime>,
    pub repo_rules: Vec<ProxyRepoRule>,
}

impl ProxyLiveState {
    /// Matches a request to an enabled upstream either by `Host`/`X-Forwarded-Host`
    /// or by Harbor-style `path_prefix` (e.g. `dockerhub/...`).
    ///
    /// Returns `Some((ProxyTarget, matched_by_path_prefix))`.
    pub fn match_request(
        &self,
        headers: &HeaderMap,
        repo: Option<&str>,
    ) -> Option<(ProxyTarget, bool)> {
        self.match_request_with_id(headers, repo)
            .map(|(target, by_prefix, _id)| (target, by_prefix))
    }

    /// Same as [`Self::match_request`], also returning the matched upstream `id`.
    pub fn match_request_with_id(
        &self,
        headers: &HeaderMap,
        repo: Option<&str>,
    ) -> Option<(ProxyTarget, bool, String)> {
        if !self.enabled || self.upstreams.is_empty() {
            return None;
        }

        let host_direct = crate::request_routing::effective_host_for_request(headers, false);
        let host_forwarded = crate::request_routing::effective_host_for_request(headers, true);

        // 1. Host-based match takes precedence.
        for u in &self.upstreams {
            if !u.enabled || u.hosts.is_empty() {
                continue;
            }
            let host = if u.trust_x_forwarded_host {
                host_forwarded.as_deref()
            } else {
                host_direct.as_deref()
            };
            if let Some(h) = host
                && u.hosts.iter().any(|p| p.matches(h))
            {
                return Some((u.target.clone(), false, u.id.clone()));
            }
        }

        // 2. Optional Harbor-style path_prefix match on the repository name.
        if let Some(repo_name) = repo {
            let norm = repo_name.trim_start_matches('/').to_ascii_lowercase();
            for u in &self.upstreams {
                if !u.enabled {
                    continue;
                }
                if let Some(ref prefix) = u.path_prefix {
                    let pslash = format!("{prefix}/");
                    if norm.starts_with(&pslash) {
                        return Some((u.target.clone(), true, u.id.clone()));
                    }
                }
            }
        }

        None
    }

    pub fn has_host_match(&self, headers: &HeaderMap) -> bool {
        self.match_request(headers, None).is_some()
    }
}

// --- DTOs ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxySafetyDto {
    #[serde(default)]
    pub allowed_upstream_hosts: Vec<String>,
    #[serde(default)]
    pub token_realm_hosts: Vec<String>,
    #[serde(default)]
    pub allowed_repo_prefixes: Vec<String>,
    #[serde(default = "default_redirect_policy_str")]
    pub redirect_policy: String,
    #[serde(default = "default_true")]
    pub block_private_networks: bool,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_upstream: usize,
}

impl Default for ProxySafetyDto {
    fn default() -> Self {
        Self {
            allowed_upstream_hosts: Vec::new(),
            token_realm_hosts: Vec::new(),
            allowed_repo_prefixes: Vec::new(),
            redirect_policy: default_redirect_policy_str(),
            block_private_networks: true,
            max_concurrent_upstream: default_max_concurrent(),
        }
    }
}

fn default_redirect_policy_str() -> String {
    "any_public".to_string()
}

fn default_true() -> bool {
    true
}

fn default_max_concurrent() -> usize {
    16
}

#[derive(Clone, Debug, Serialize)]
pub struct CacheStatsDto {
    pub used_bytes: u64,
    pub cached_entries: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpstreamDto {
    pub id: String,
    pub enabled: bool,
    pub base_url: String,
    pub hosts: Vec<String>,
    pub trust_x_forwarded_host: bool,
    pub path_prefix: Option<String>,
    pub username: Option<String>,
    pub has_password: bool,
    pub max_cache_bytes: u64,
    pub cache_stats: CacheStatsDto,
    pub safety: ProxySafetyDto,
    pub warnings: Vec<UpstreamWarning>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateUpstreamInput {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub base_url: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub trust_x_forwarded_host: bool,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_max_cache_bytes")]
    pub max_cache_bytes: u64,
    #[serde(default)]
    pub safety: ProxySafetyDto,
}

fn default_max_cache_bytes() -> u64 {
    10 * 1024 * 1024 * 1024
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateUpstreamInput {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub hosts: Option<Vec<String>>,
    #[serde(default)]
    pub trust_x_forwarded_host: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub path_prefix: Option<Option<String>>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub clear_credentials: Option<bool>,
    #[serde(default)]
    pub max_cache_bytes: Option<u64>,
    #[serde(default)]
    pub safety: Option<ProxySafetyDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TestUpstreamInput {
    pub base_url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub upstream_id: Option<String>,
    #[serde(default = "default_true")]
    pub block_private_networks: bool,
    #[serde(default)]
    pub redirect_policy: Option<String>,
    #[serde(default)]
    pub token_realm_hosts: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TagPolicyDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvictionPolicyDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_latest_semver: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_prerelease: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoRuleDto {
    #[serde(rename = "match")]
    pub match_pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_policy: Option<TagPolicyDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eviction: Option<EvictionPolicyDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReplaceRepoRulesInput {
    #[serde(default)]
    pub repos: Vec<RepoRuleDto>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PurgeResultDto {
    pub purged_entries: u64,
    pub reclaimed_bytes: u64,
}

// --- Persisted TOML schema ---

#[derive(Clone, Serialize, Deserialize)]
struct StoredUpstream {
    id: String,
    #[serde(default = "default_true")]
    enabled: bool,
    base_url: String,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    trust_x_forwarded_host: bool,
    #[serde(default)]
    path_prefix: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    max_cache_bytes: u64,
    #[serde(default)]
    cache_fs_root: Option<String>,
    #[serde(default)]
    cache_index_path: Option<String>,
    #[serde(default)]
    cache_s3_prefix: Option<String>,
    #[serde(default)]
    safety: ProxySafetyDto,
    #[serde(default)]
    updated_at: String,
}

impl std::fmt::Debug for StoredUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredUpstream")
            .field("id", &self.id)
            .field("enabled", &self.enabled)
            .field("base_url", &self.base_url)
            .field("hosts", &self.hosts)
            .field("path_prefix", &self.path_prefix)
            .field("username", &self.username)
            .field("has_password", &self.password.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManagedProxyDocument {
    schema_version: u32,
    revision: u64,
    #[serde(default)]
    upstreams: Vec<StoredUpstream>,
    #[serde(default)]
    repos: Vec<RepoRuleDto>,
}

pub struct ManagedProxyService {
    path: PathBuf,
    base_config: Arc<Config>,
    proxy_live: Arc<RwLock<Arc<ProxyLiveState>>>,
    state: Mutex<ManagedProxyDocument>,
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_rfc3339(secs)
}

fn validate_upstream_id(raw: &str) -> Result<String, ProxyAdminError> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > MAX_ID_LEN {
        return Err(ProxyAdminError::BadRequest(format!(
            "upstream id must be 1..={MAX_ID_LEN} characters"
        )));
    }
    if id == "test" {
        return Err(ProxyAdminError::BadRequest(
            "upstream id 'test' is reserved".to_string(),
        ));
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(ProxyAdminError::BadRequest(format!(
            "upstream id '{raw}' must match ^[a-z0-9][a-z0-9-]{{0,62}}$"
        )));
    }
    Ok(id)
}

fn validate_path_prefix(raw: &str) -> Result<String, ProxyAdminError> {
    let p = raw.trim().trim_matches('/').to_ascii_lowercase();
    if p.is_empty() || p.len() > MAX_ID_LEN || p.contains('/') {
        return Err(ProxyAdminError::BadRequest(
            "path_prefix must be a single path segment (1..=63 chars, no '/')".to_string(),
        ));
    }
    if RESERVED_PREFIXES.contains(&p.as_str()) {
        return Err(ProxyAdminError::BadRequest(format!(
            "path_prefix '{p}' is reserved"
        )));
    }
    let bytes = p.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ProxyAdminError::BadRequest(format!(
            "path_prefix '{raw}' contains invalid characters"
        )));
    }
    Ok(p)
}

fn validate_base_url(raw: &str, block_private_networks: bool) -> Result<String, ProxyAdminError> {
    let trimmed = raw.trim().trim_end_matches('/').to_string();
    let url = url::Url::parse(&trimmed)
        .map_err(|_| ProxyAdminError::BadRequest(format!("invalid base_url '{raw}'")))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(ProxyAdminError::BadRequest(
            "base_url must use https:// or http://".to_string(),
        ));
    }
    if block_private_networks && url.scheme() != "https" {
        return Err(ProxyAdminError::BadRequest(
            "base_url must use https:// when block_private_networks is true".to_string(),
        ));
    }
    if url.host_str().is_none() {
        return Err(ProxyAdminError::BadRequest(
            "base_url must include a host".to_string(),
        ));
    }
    Ok(trimmed)
}

fn parse_redirect_policy(s: &str) -> Result<RedirectPolicy, ProxyAdminError> {
    s.trim().parse::<RedirectPolicy>().map_err(|()| {
        ProxyAdminError::BadRequest(format!(
            "invalid redirect_policy '{s}' (expected disabled, same_host, or any_public)"
        ))
    })
}

fn redirect_policy_to_str(p: RedirectPolicy) -> String {
    match p {
        RedirectPolicy::Disabled => "disabled".to_string(),
        RedirectPolicy::SameHost => "same_host".to_string(),
        RedirectPolicy::AnyPublic => "any_public".to_string(),
    }
}

fn parse_repo_rule_dto(dto: &RepoRuleDto) -> Result<ProxyRepoRule, ProxyAdminError> {
    let match_pattern = ProxyRepoPattern::parse(&dto.match_pattern).map_err(|e| {
        ProxyAdminError::BadRequest(format!("invalid repo rule match '{}': {e}", dto.match_pattern))
    })?;
    let upstream_repo = match dto.upstream_repo.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(
            CanonicalRepoName::parse(s.trim()).map_err(|e| {
                ProxyAdminError::BadRequest(format!("invalid upstream_repo '{s}': {e}"))
            })?,
        ),
        _ => None,
    };
    let tag_policy = match &dto.tag_policy {
        None => TagPolicy::DigestOnly,
        Some(tp) => {
            if let Some(ttl) = tp.ttl_seconds {
                TagPolicy::TtlSeconds(ttl)
            } else if let Some(ref mode) = tp.mode {
                match mode.trim().to_ascii_lowercase().as_str() {
                    "always_revalidate" => TagPolicy::AlwaysRevalidate,
                    "digest_only" => TagPolicy::DigestOnly,
                    other => {
                        return Err(ProxyAdminError::BadRequest(format!(
                            "invalid tag_policy mode '{other}'"
                        )));
                    }
                }
            } else {
                TagPolicy::DigestOnly
            }
        }
    };
    let eviction_policy = match &dto.eviction {
        None => EvictionPolicy::Default,
        Some(ev) => {
            if let Some(ref tags) = ev.keep_tags {
                EvictionPolicy::KeepTags(tags.clone())
            } else if ev.keep_latest_semver.unwrap_or(false) {
                EvictionPolicy::KeepLatestCachedSemver {
                    tag_regex: ev.tag_regex.clone(),
                    allow_prerelease: ev.allow_prerelease.unwrap_or(false),
                }
            } else {
                EvictionPolicy::Default
            }
        }
    };
    Ok(ProxyRepoRule {
        match_pattern,
        upstream_repo,
        tag_policy,
        eviction_policy,
    })
}

fn repo_rule_to_dto(rule: &ProxyRepoRule) -> RepoRuleDto {
    let match_pattern = match &rule.match_pattern {
        ProxyRepoPattern::All => "*".to_string(),
        ProxyRepoPattern::Subtree(ns) => format!("{}/*", ns.as_str()),
        ProxyRepoPattern::Exact(e) => e.as_str().to_string(),
    };
    let tag_policy = match &rule.tag_policy {
        TagPolicy::DigestOnly => Some(TagPolicyDto {
            ttl_seconds: None,
            mode: Some("digest_only".to_string()),
        }),
        TagPolicy::AlwaysRevalidate => Some(TagPolicyDto {
            ttl_seconds: None,
            mode: Some("always_revalidate".to_string()),
        }),
        TagPolicy::TtlSeconds(s) => Some(TagPolicyDto {
            ttl_seconds: Some(*s),
            mode: None,
        }),
    };
    let eviction = match &rule.eviction_policy {
        EvictionPolicy::Default => None,
        EvictionPolicy::KeepTags(tags) => Some(EvictionPolicyDto {
            keep_tags: Some(tags.clone()),
            keep_latest_semver: None,
            tag_regex: None,
            allow_prerelease: None,
        }),
        EvictionPolicy::KeepLatestCachedSemver {
            tag_regex,
            allow_prerelease,
        } => Some(EvictionPolicyDto {
            keep_tags: None,
            keep_latest_semver: Some(true),
            tag_regex: tag_regex.clone(),
            allow_prerelease: Some(*allow_prerelease),
        }),
    };
    RepoRuleDto {
        match_pattern,
        upstream_repo: rule.upstream_repo.as_ref().map(|r| r.as_str().to_string()),
        tag_policy,
        eviction,
    }
}

fn check_if_match(if_match: Option<&str>, current_rev: u64) -> Result<(), ProxyAdminError> {
    let Some(raw) = if_match else {
        return Ok(());
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        return Ok(());
    }
    let stripped = trimmed
        .strip_prefix("W/")
        .unwrap_or(trimmed)
        .trim_matches('"');
    if stripped == current_rev.to_string() {
        Ok(())
    } else {
        Err(ProxyAdminError::PreconditionFailed {
            expected: stripped.to_string(),
            current: current_rev,
        })
    }
}

fn derive_seed_id(hosts: &[ProxyHostPattern], base_url: &str, used: &mut HashSet<String>) -> String {
    let raw = hosts
        .first()
        .map(|h| {
            let s = h.to_string();
            s.split('.').next().unwrap_or("upstream").to_string()
        })
        .or_else(|| {
            url::Url::parse(base_url)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.split('.').next().unwrap_or("upstream").to_string()))
        })
        .unwrap_or_else(|| "upstream".to_string());

    let mut base: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    base = base.trim_matches('-').to_string();
    if base.is_empty() || base == "test" {
        base = "upstream".to_string();
    }
    base.truncate(MAX_ID_LEN.saturating_sub(4));

    if used.insert(base.clone()) {
        return base;
    }
    for n in 2..=999 {
        let cand = format!("{base}-{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    format!("upstream-{}", used.len())
}

fn seed_document_from_config(cfg: &Config) -> ManagedProxyDocument {
    let ts = now_rfc3339();
    let mut used_ids = HashSet::new();
    let mut upstreams = Vec::new();

    for (i, u) in cfg.proxy.upstreams.iter().enumerate() {
        let id = derive_seed_id(&u.hosts, &u.upstream_base_url, &mut used_ids);
        // Preserve existing cache-upstream-{i} paths if already present on disk
        // so upgrading existing installations does not orphan cached blobs.
        let legacy_fs = cfg.fs_root.join(format!("cache-upstream-{i}"));
        let cache_fs_root = u
            .cache_fs_root
            .as_ref()
            .map(|p| p.display().to_string())
            .or_else(|| {
                if legacy_fs.exists() {
                    Some(legacy_fs.display().to_string())
                } else {
                    None
                }
            });
        let cache_index_path = if u.index_path.exists() {
            Some(u.index_path.display().to_string())
        } else {
            None
        };
        upstreams.push(StoredUpstream {
            id,
            enabled: true,
            base_url: u.upstream_base_url.clone(),
            hosts: u.hosts.iter().map(|h| h.to_string()).collect(),
            trust_x_forwarded_host: u.trust_x_forwarded_host,
            path_prefix: None,
            username: u.upstream_username.clone(),
            password: u.upstream_password.clone(),
            max_cache_bytes: u.max_cache_bytes,
            cache_fs_root,
            cache_index_path,
            cache_s3_prefix: u.cache_s3_prefix.clone(),
            safety: ProxySafetyDto {
                allowed_upstream_hosts: u.allowed_upstream_hosts.clone(),
                token_realm_hosts: u.token_realm_hosts.clone(),
                allowed_repo_prefixes: u
                    .allowed_repo_prefixes
                    .iter()
                    .map(|p| p.to_string())
                    .collect(),
                redirect_policy: redirect_policy_to_str(u.redirect_policy),
                block_private_networks: u.block_private_networks,
                max_concurrent_upstream: u.max_concurrent_upstream,
            },
            updated_at: ts.clone(),
        });
    }

    let repos = cfg.proxy.repo_rules.iter().map(repo_rule_to_dto).collect();
    ManagedProxyDocument {
        schema_version: PROXY_SCHEMA_VERSION,
        revision: 1,
        upstreams,
        repos,
    }
}

fn validate_document(doc: &ManagedProxyDocument) -> Result<(), ProxyAdminError> {
    if doc.schema_version != PROXY_SCHEMA_VERSION {
        return Err(ProxyAdminError::BadRequest(format!(
            "unsupported proxy state schema_version {}",
            doc.schema_version
        )));
    }
    let mut seen_ids = HashSet::new();
    let mut seen_hosts = HashSet::new();
    let mut seen_prefixes = HashSet::new();

    for u in &doc.upstreams {
        let id = validate_upstream_id(&u.id)?;
        if !seen_ids.insert(id.clone()) {
            return Err(ProxyAdminError::Conflict(format!(
                "duplicate upstream id '{id}'"
            )));
        }
        validate_base_url(&u.base_url, u.safety.block_private_networks)?;
        let _ = parse_redirect_policy(&u.safety.redirect_policy)?;
        for p in &u.safety.allowed_repo_prefixes {
            ProxyAllowedPrefix::parse(p).map_err(|e| {
                ProxyAdminError::BadRequest(format!("invalid allowed_repo_prefix '{p}': {e}"))
            })?;
        }
        if u.hosts.is_empty() && u.path_prefix.as_deref().unwrap_or("").trim().is_empty() {
            return Err(ProxyAdminError::BadRequest(format!(
                "upstream '{id}' must specify at least one host or a path_prefix"
            )));
        }
        for h in &u.hosts {
            let pat = ProxyHostPattern::parse(h).map_err(|e| {
                ProxyAdminError::BadRequest(format!("invalid host pattern '{h}': {e}"))
            })?;
            let key = pat.to_string().to_ascii_lowercase();
            if !seen_hosts.insert(key.clone()) {
                return Err(ProxyAdminError::Conflict(format!(
                    "host pattern '{key}' is already assigned to another upstream"
                )));
            }
        }
        if let Some(ref raw_p) = u.path_prefix {
            let norm = validate_path_prefix(raw_p)?;
            if !seen_prefixes.insert(norm.clone()) {
                return Err(ProxyAdminError::Conflict(format!(
                    "path_prefix '{norm}' is already assigned to another upstream"
                )));
            }
        }
    }

    for r in &doc.repos {
        let _ = parse_repo_rule_dto(r)?;
    }
    Ok(())
}

fn write_file_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn write_atomic_toml(path: &Path, doc: &ManagedProxyDocument) -> Result<(), String> {
    let serialized = toml::to_string_pretty(doc)
        .map_err(|e| format!("failed to serialize managed proxy TOML: {e}"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;

    if path.exists() {
        let mut prev_name = path.as_os_str().to_os_string();
        prev_name.push(".prev");
        let prev_path = PathBuf::from(prev_name);
        if let Ok(existing) = std::fs::read(path) {
            let _ = write_file_0600(&prev_path, &existing);
        }
    }

    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp_name);

    write_file_0600(&tmp_path, serialized.as_bytes())
        .map_err(|e| format!("failed to write temp proxy state {}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path)
        .map_err(|e| format!("failed to atomically rename proxy state to {}: {e}", path.display()))?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn build_live_state(
    doc: &ManagedProxyDocument,
    base_cfg: &Config,
    previous: &ProxyLiveState,
) -> Result<ProxyLiveState, ProxyAdminError> {
    let mut existing_by_id: HashMap<&str, &LiveUpstreamRuntime> = HashMap::new();
    for prev in &previous.upstreams {
        existing_by_id.insert(prev.id.as_str(), prev);
    }

    let mut repo_rules = Vec::with_capacity(doc.repos.len());
    for r in &doc.repos {
        repo_rules.push(parse_repo_rule_dto(r)?);
    }

    let mut live_upstreams = Vec::with_capacity(doc.upstreams.len());
    for u in &doc.upstreams {
        let hosts: Vec<ProxyHostPattern> = u
            .hosts
            .iter()
            .map(|h| ProxyHostPattern::parse(h))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ProxyAdminError::BadRequest(e.to_string()))?;
        let allowed_repo_prefixes: Vec<ProxyAllowedPrefix> = u
            .safety
            .allowed_repo_prefixes
            .iter()
            .map(|p| ProxyAllowedPrefix::parse(p))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ProxyAdminError::BadRequest(e.to_string()))?;
        let redirect_policy = parse_redirect_policy(&u.safety.redirect_policy)?;

        let cache_fs_root = u
            .cache_fs_root
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| base_cfg.fs_root.join("cache").join(&u.id));
        let index_path = u
            .cache_index_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| cache_fs_root.join("proxy-index"));
        let cache_s3_prefix = u
            .cache_s3_prefix
            .clone()
            .unwrap_or_else(|| format!("cache/{}", u.id));

        let pcfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Any,
            upstream_base_url: Some(u.base_url.clone()),
            upstream_username: u.username.clone(),
            upstream_password: u.password.clone(),
            allowed_upstream_hosts: u.safety.allowed_upstream_hosts.clone(),
            token_realm_hosts: u.safety.token_realm_hosts.clone(),
            allowed_repo_prefixes,
            block_private_networks: u.safety.block_private_networks,
            redirect_policy,
            max_concurrent_upstream: u.safety.max_concurrent_upstream.max(1),
            index_path: index_path.clone(),
            cache_fs_root: Some(cache_fs_root.clone()),
            cache_s3_prefix: Some(cache_s3_prefix.clone()),
            gc_interval_secs: base_cfg.proxy.gc_interval_secs,
            scrub_enabled: base_cfg.proxy.scrub_enabled,
            scrub_interval_secs: base_cfg.proxy.scrub_interval_secs,
            scrub_max_files_per_run: base_cfg.proxy.scrub_max_files_per_run,
            max_cache_bytes: Some(u.max_cache_bytes),
            repo_rules: repo_rules.clone(),
            upstreams: Vec::new(),
            routing_proxy_hosts: Vec::new(),
            routing_trust_x_forwarded_host: false,
        };

        // Reuse existing redb ProxyCacheIndex, ProxyStoragePort, purge_lock, and
        // last_used_bytes when updating an existing upstream id.
        let (engine, cache_storage, purge_lock, last_used_bytes) =
            if let Some(prev) = existing_by_id.get(u.id.as_str()) {
                let db = prev.engine.cache_index();
                let engine = Proxy::new_with_shared_index(&pcfg, db, u.path_prefix.clone())
                    .map_err(|e| ProxyAdminError::Internal(format!("rebuild proxy '{}': {e}", u.id)))?
                    .ok_or_else(|| ProxyAdminError::Internal("proxy unexpectedly disabled".into()))?;
                (
                    Arc::new(engine),
                    prev.target.cache_storage.clone(),
                    prev.purge_lock.clone(),
                    prev.last_used_bytes.clone(),
                )
            } else {
                let db = crate::proxy::ProxyCacheIndex::open(&index_path)
                    .map_err(|e| ProxyAdminError::Internal(format!("open proxy index '{}': {e}", u.id)))?;
                let engine = Proxy::new_with_shared_index(&pcfg, db, u.path_prefix.clone())
                    .map_err(|e| ProxyAdminError::Internal(format!("create proxy '{}': {e}", u.id)))?
                    .ok_or_else(|| ProxyAdminError::Internal("proxy unexpectedly disabled".into()))?;
                let mut cache_cfg = base_cfg.clone();
                if cache_cfg.storage_backend == StorageBackend::Filesystem {
                    cache_cfg.fs_root = cache_fs_root.clone();
                } else {
                    let base_prefix = cache_cfg.s3_prefix.trim_end_matches('/');
                    cache_cfg.s3_prefix = if base_prefix.is_empty() {
                        cache_s3_prefix
                    } else {
                        format!("{base_prefix}/{cache_s3_prefix}")
                    };
                }
                let wiring = crate::storage_wiring::storage_wiring_try_from_config(&cache_cfg)
                    .map_err(|e| ProxyAdminError::Internal(format!("create proxy cache storage '{}': {e}", u.id)))?;
                let cache_storage: Arc<dyn ProxyStoragePort> = wiring.proxy_storage();
                (
                    Arc::new(engine),
                    cache_storage,
                    Arc::new(tokio::sync::Mutex::new(())),
                    Arc::new(AtomicU64::new(0)),
                )
            };

        let target = ProxyTarget::new(engine.clone(), cache_storage);
        live_upstreams.push(LiveUpstreamRuntime {
            id: u.id.clone(),
            enabled: u.enabled,
            hosts,
            trust_x_forwarded_host: u.trust_x_forwarded_host,
            path_prefix: u
                .path_prefix
                .as_ref()
                .map(|p| p.trim().trim_matches('/').to_ascii_lowercase()),
            max_cache_bytes: u.max_cache_bytes,
            cache_fs_root: if base_cfg.storage_backend == StorageBackend::Filesystem {
                Some(cache_fs_root)
            } else {
                None
            },
            target,
            engine,
            purge_lock,
            last_used_bytes,
        });
    }

    Ok(ProxyLiveState {
        enabled: !live_upstreams.is_empty() || base_cfg.proxy.enabled,
        upstreams: live_upstreams,
        repo_rules,
    })
}

async fn purge_runtime_cache(rt: &LiveUpstreamRuntime) -> Result<PurgeResultDto, ProxyAdminError> {
    let _guard = rt.purge_lock.try_lock().map_err(|_| {
        ProxyAdminError::Conflict(format!(
            "purge or eviction already in progress for upstream '{}'",
            rt.id
        ))
    })?;

    let mut purged_entries: u64 = 0;
    let mut reclaimed_bytes: u64 = 0;
    let mut cursor = None;
    loop {
        let page = rt
            .target
            .cache_storage
            .list_cache_blobs_page(cursor.as_ref(), 500)
            .await
            .map_err(|e| ProxyAdminError::Internal(format!("list cache blobs failed: {e}")))?;
        for item in page.items {
            if let Ok(crate::storage::GcDeleteResult::Deleted) = rt
                .target
                .cache_storage
                .evict_cache_blob(&item.digest, Some(&item.version))
                .await
            {
                purged_entries = purged_entries.saturating_add(1);
                reclaimed_bytes = reclaimed_bytes.saturating_add(item.size);
            }
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }

    let cleared_meta = rt
        .engine
        .clear_cache_index()
        .map_err(|e| ProxyAdminError::Internal(format!("clear proxy cache index failed: {e}")))?;
    purged_entries = purged_entries.max(cleared_meta);
    rt.last_used_bytes.store(0, Ordering::Relaxed);

    Ok(PurgeResultDto {
        purged_entries,
        reclaimed_bytes,
    })
}

impl ManagedProxyService {
    /// Opens an existing `proxy.managed.toml` (failing closed if corrupt) or seeds it
    /// from `base_config.proxy`, builds the live `ProxyLiveState`, and installs it.
    pub fn open_or_seed(
        path: PathBuf,
        base_config: Arc<Config>,
        proxy_live: Arc<RwLock<Arc<ProxyLiveState>>>,
    ) -> Result<Self, String> {
        let doc = if path.exists() {
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                format!(
                    "failed to read managed proxy state {}: {e} (check permissions or restore .prev backup)",
                    path.display()
                )
            })?;
            let parsed: ManagedProxyDocument = toml::from_str(&raw).map_err(|e| {
                format!(
                    "managed proxy state {} is corrupt: {e} (restore from {}.prev or remove to re-seed)",
                    path.display(),
                    path.display()
                )
            })?;
            validate_document(&parsed).map_err(|e| e.to_string())?;
            parsed
        } else {
            let seeded = seed_document_from_config(&base_config);
            validate_document(&seeded).map_err(|e| e.to_string())?;
            write_atomic_toml(&path, &seeded)?;
            tracing::info!(
                path = %path.display(),
                upstreams = seeded.upstreams.len(),
                repo_rules = seeded.repos.len(),
                "seeded managed proxy state from static configuration"
            );
            seeded
        };

        let prev = proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(ProxyLiveState::default()));
        let live = build_live_state(&doc, &base_config, &prev).map_err(|e| e.to_string())?;
        if let Ok(mut guard) = proxy_live.write() {
            *guard = Arc::new(live);
        }

        Ok(Self {
            path,
            base_config,
            proxy_live,
            state: Mutex::new(doc),
        })
    }

    /// Re-reads and validates `proxy.managed.toml` on Unix `SIGHUP` so emergency
    /// manual edits take effect without restart (fail-closed: retains previous state).
    pub fn reload_from_disk(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "managed proxy state lock poisoned".to_string())?;
        let raw = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("failed to read managed proxy state {}: {e}", self.path.display()))?;
        let doc: ManagedProxyDocument = toml::from_str(&raw)
            .map_err(|e| format!("failed to parse managed proxy state {}: {e}", self.path.display()))?;
        validate_document(&doc).map_err(|e| e.to_string())?;
        let prev = self
            .proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(ProxyLiveState::default()));
        let live = build_live_state(&doc, &self.base_config, &prev).map_err(|e| e.to_string())?;
        if let Ok(mut live_guard) = self.proxy_live.write() {
            *live_guard = Arc::new(live);
        }
        *guard = doc;
        Ok(())
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, ManagedProxyDocument>, ProxyAdminError> {
        self.state
            .lock()
            .map_err(|_| ProxyAdminError::Internal("managed proxy state lock poisoned".into()))
    }

    fn commit_locked(&self, candidate: &mut ManagedProxyDocument) -> Result<u64, ProxyAdminError> {
        validate_document(candidate)?;
        candidate.revision = candidate.revision.saturating_add(1);

        let prev = self
            .proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| ProxyAdminError::Internal("proxy_live lock poisoned".into()))?;
        let next_live = build_live_state(candidate, &self.base_config, &prev)?;

        write_atomic_toml(&self.path, candidate).map_err(ProxyAdminError::Internal)?;

        if let Ok(mut guard) = self.proxy_live.write() {
            *guard = Arc::new(next_live);
        }
        Ok(candidate.revision)
    }

    fn stored_to_dto(&self, u: &StoredUpstream, live: &ProxyLiveState) -> UpstreamDto {
        let stats = live
            .upstreams
            .iter()
            .find(|rt| rt.id == u.id)
            .map(|rt| CacheStatsDto {
                used_bytes: rt.last_used_bytes.load(Ordering::Relaxed),
                cached_entries: rt.engine.cached_entries_count(),
            })
            .unwrap_or(CacheStatsDto {
                used_bytes: 0,
                cached_entries: 0,
            });
        let has_routing_matcher = !u.hosts.is_empty()
            || u.path_prefix
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
        let warnings = evaluate_upstream_warnings(
            &u.safety.redirect_policy,
            u.enabled,
            has_routing_matcher,
        );
        UpstreamDto {
            id: u.id.clone(),
            enabled: u.enabled,
            base_url: u.base_url.clone(),
            hosts: u.hosts.clone(),
            trust_x_forwarded_host: u.trust_x_forwarded_host,
            path_prefix: u.path_prefix.clone(),
            username: u.username.clone(),
            has_password: u.password.as_deref().is_some_and(|p| !p.is_empty()),
            max_cache_bytes: u.max_cache_bytes,
            cache_stats: stats,
            safety: u.safety.clone(),
            warnings,
            updated_at: u.updated_at.clone(),
        }
    }

    pub fn list_upstreams(&self) -> Result<(u64, Vec<UpstreamDto>), ProxyAdminError> {
        let doc = self.lock_state()?;
        let live = self
            .proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| ProxyAdminError::Internal("proxy_live lock poisoned".into()))?;
        let mut out: Vec<UpstreamDto> = doc
            .upstreams
            .iter()
            .map(|u| self.stored_to_dto(u, &live))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((doc.revision, out))
    }

    pub fn create_upstream(
        &self,
        actor: &str,
        input: CreateUpstreamInput,
        if_match: Option<&str>,
    ) -> Result<(u64, UpstreamDto), ProxyAdminError> {
        let id = validate_upstream_id(&input.id)?;
        let base_url = validate_base_url(&input.base_url, input.safety.block_private_networks)?;
        let path_prefix = match input.path_prefix {
            Some(ref p) if !p.trim().is_empty() => Some(validate_path_prefix(p)?),
            _ => None,
        };

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let stored = StoredUpstream {
            id: id.clone(),
            enabled: input.enabled,
            base_url,
            hosts: input.hosts,
            trust_x_forwarded_host: input.trust_x_forwarded_host,
            path_prefix,
            username: input.username.filter(|s| !s.trim().is_empty()),
            password: input.password.filter(|s| !s.is_empty()),
            max_cache_bytes: input.max_cache_bytes,
            cache_fs_root: None,
            cache_index_path: None,
            cache_s3_prefix: None,
            safety: input.safety,
            updated_at: now_rfc3339(),
        };

        let mut candidate = doc.clone();
        candidate.upstreams.push(stored.clone());
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        let live = self
            .proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(ProxyLiveState::default()));
        let dto = self.stored_to_dto(&stored, &live);

        tracing::info!(
            event = "admin_proxy_mutation",
            actor,
            action = "create_upstream",
            target = %id,
            revision = rev,
            "created managed proxy upstream"
        );
        Ok((rev, dto))
    }

    pub fn update_upstream(
        &self,
        actor: &str,
        id: &str,
        input: UpdateUpstreamInput,
        if_match: Option<&str>,
    ) -> Result<(u64, UpstreamDto), ProxyAdminError> {
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.upstreams.iter().position(|u| u.id == id) else {
            return Err(ProxyAdminError::NotFound(format!(
                "upstream '{id}' not found"
            )));
        };

        if let Some(enabled) = input.enabled {
            candidate.upstreams[idx].enabled = enabled;
        }
        if let Some(safety) = input.safety {
            candidate.upstreams[idx].safety = safety;
        }
        if let Some(base_url) = input.base_url {
            candidate.upstreams[idx].base_url = validate_base_url(
                &base_url,
                candidate.upstreams[idx].safety.block_private_networks,
            )?;
        }
        if let Some(hosts) = input.hosts {
            candidate.upstreams[idx].hosts = hosts;
        }
        if let Some(trust) = input.trust_x_forwarded_host {
            candidate.upstreams[idx].trust_x_forwarded_host = trust;
        }
        if let Some(prefix_opt) = input.path_prefix {
            candidate.upstreams[idx].path_prefix = match prefix_opt {
                Some(p) if !p.trim().is_empty() => Some(validate_path_prefix(&p)?),
                _ => None,
            };
        }
        if input.clear_credentials.unwrap_or(false) {
            candidate.upstreams[idx].username = None;
            candidate.upstreams[idx].password = None;
        } else {
            if let Some(u) = input.username {
                candidate.upstreams[idx].username = if u.trim().is_empty() { None } else { Some(u) };
            }
            if let Some(p) = input.password {
                candidate.upstreams[idx].password = if p.is_empty() { None } else { Some(p) };
            }
        }
        if let Some(max_bytes) = input.max_cache_bytes {
            candidate.upstreams[idx].max_cache_bytes = max_bytes;
        }
        candidate.upstreams[idx].updated_at = now_rfc3339();
        let updated_stored = candidate.upstreams[idx].clone();

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        let live = self
            .proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(ProxyLiveState::default()));
        let dto = self.stored_to_dto(&updated_stored, &live);

        tracing::info!(
            event = "admin_proxy_mutation",
            actor,
            action = "update_upstream",
            target = %id,
            revision = rev,
            "updated managed proxy upstream"
        );
        Ok((rev, dto))
    }

    pub async fn delete_upstream(
        &self,
        actor: &str,
        id: &str,
        purge_cache: bool,
        if_match: Option<&str>,
    ) -> Result<u64, ProxyAdminError> {
        // Validate If-Match and upstream existence BEFORE purging cache so a
        // stale ETag (412) or unknown id (404) never destructively wipes data.
        let rt_for_purge = {
            let doc = self.lock_state()?;
            check_if_match(if_match, doc.revision)?;
            if !doc.upstreams.iter().any(|u| u.id == id) {
                return Err(ProxyAdminError::NotFound(format!(
                    "upstream '{id}' not found"
                )));
            }
            if purge_cache {
                self.proxy_live
                    .read()
                    .ok()
                    .and_then(|g| g.upstreams.iter().find(|u| u.id == id).cloned())
            } else {
                None
            }
        };

        if let Some(rt) = rt_for_purge {
            let _ = purge_runtime_cache(&rt).await?;
        }

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.upstreams.iter().position(|u| u.id == id) else {
            return Err(ProxyAdminError::NotFound(format!(
                "upstream '{id}' not found"
            )));
        };
        candidate.upstreams.remove(idx);

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_proxy_mutation",
            actor,
            action = "delete_upstream",
            target = %id,
            purge_cache,
            revision = rev,
            "deleted managed proxy upstream"
        );
        Ok(rev)
    }

    pub async fn test_upstream(
        &self,
        input: TestUpstreamInput,
    ) -> Result<UpstreamTestResult, ProxyAdminError> {
        let (username, password, effective_redirect_policy, token_realm_hosts) =
            if let Some(ref uid) = input.upstream_id {
                let doc = self.lock_state()?;
                let stored = doc
                    .upstreams
                    .iter()
                    .find(|u| u.id == *uid)
                    .ok_or_else(|| ProxyAdminError::NotFound(format!("upstream '{uid}' not found")))?;
                // ADR-024: prevent credential exfiltration by only reusing stored
                // credentials when the tested base_url matches the stored upstream host.
                let stored_host = url::Url::parse(&stored.base_url)
                    .ok()
                    .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
                let req_host = url::Url::parse(input.base_url.trim())
                    .ok()
                    .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()));
                if stored_host != req_host {
                    return Err(ProxyAdminError::BadRequest(
                        "cannot reuse stored credentials from upstream_id for a different base_url host"
                            .to_string(),
                    ));
                }
                let u = input.username.or_else(|| stored.username.clone());
                let p = input.password.or_else(|| stored.password.clone());
                let rp = input
                    .redirect_policy
                    .clone()
                    .unwrap_or_else(|| stored.safety.redirect_policy.clone());
                let realms = input
                    .token_realm_hosts
                    .clone()
                    .unwrap_or_else(|| stored.safety.token_realm_hosts.clone());
                (u, p, rp, realms)
            } else {
                let rp = input
                    .redirect_policy
                    .clone()
                    .unwrap_or_else(default_redirect_policy_str);
                let realms = input.token_realm_hosts.clone().unwrap_or_default();
                (input.username, input.password, rp, realms)
            };

        let mut res = Proxy::test_upstream_connection(
            &input.base_url,
            username.as_deref(),
            password.as_deref(),
            input.block_private_networks,
            &token_realm_hosts,
        )
        .await;
        res.warnings.extend(evaluate_upstream_warnings(
            &effective_redirect_policy,
            true,
            true,
        ));
        Ok(res)
    }

    pub fn list_repo_rules(&self) -> Result<(u64, Vec<RepoRuleDto>), ProxyAdminError> {
        let doc = self.lock_state()?;
        Ok((doc.revision, doc.repos.clone()))
    }

    pub fn replace_repo_rules(
        &self,
        actor: &str,
        input: ReplaceRepoRulesInput,
        if_match: Option<&str>,
    ) -> Result<(u64, Vec<RepoRuleDto>), ProxyAdminError> {
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        candidate.repos = input.repos.clone();
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_proxy_mutation",
            actor,
            action = "replace_repo_rules",
            target = "proxy.repos",
            count = input.repos.len(),
            revision = rev,
            "updated managed proxy repo rules"
        );
        Ok((rev, input.repos))
    }

    pub async fn purge_upstream(
        &self,
        actor: &str,
        id: &str,
    ) -> Result<PurgeResultDto, ProxyAdminError> {
        let rt = self
            .proxy_live
            .read()
            .map_err(|_| ProxyAdminError::Internal("proxy_live lock poisoned".into()))?
            .upstreams
            .iter()
            .find(|u| u.id == id)
            .cloned()
            .ok_or_else(|| ProxyAdminError::NotFound(format!("upstream '{id}' not found")))?;

        let result = purge_runtime_cache(&rt).await?;

        tracing::info!(
            event = "admin_proxy_mutation",
            actor,
            action = "purge_upstream",
            target = %id,
            purged_entries = result.purged_entries,
            reclaimed_bytes = result.reclaimed_bytes,
            "purged managed proxy upstream cache"
        );
        Ok(result)
    }
}
