use serde::Deserialize;
use std::path::PathBuf;
use url::Url;

use super::file_schema::{FileProxySafety, FileProxyUpstreamRoute};
use super::{ConfigError, StorageBackend};

pub(super) fn sanitize_for_path_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "upstream".to_string()
    } else {
        out
    }
}

pub(super) fn cache_key_from_base_url(base_url: &str) -> String {
    let base_url = base_url.trim();
    if let Ok(u) = Url::parse(base_url)
        && let Some(host) = u.host_str()
    {
        // Include port if present to avoid collisions.
        if let Some(port) = u.port() {
            return sanitize_for_path_component(&format!("{host}_{port}"));
        }
        return sanitize_for_path_component(host);
    }
    sanitize_for_path_component(base_url)
}


#[derive(Clone, Debug)]
pub struct ProxyConfig {
    pub enabled: bool,

    // "allowlist" (default) or "any".
    pub mode: ProxyMode,

    // Upstream base URL, e.g. https://registry-1.docker.io
    pub upstream_base_url: Option<String>,

    // Optional upstream credentials (used for Bearer token exchange, e.g. Docker Hub).
    pub upstream_username: Option<String>,
    pub upstream_password: Option<naust_auth::SecretString>,

    // Safety net: explicit allowlist of upstream hosts.
    pub allowed_upstream_hosts: Vec<String>,

    /// Hosts, besides the upstream host, that may receive upstream Basic
    /// credentials during token exchange (ADR-014). Not inferred from DNS labels.
    pub token_realm_hosts: Vec<String>,

    // Safety net: even in proxy-any mode, only allow these prefixes.
    // Examples: ["library/", "myorg/"]
    pub allowed_repo_prefixes: Vec<crate::proxy::ProxyAllowedPrefix>,

    // SSRF guard: block loopback/link-local/private IPs.
    pub block_private_networks: bool,

    // Redirect policy for upstream responses (notably Docker Hub blob CDN redirects).
    pub redirect_policy: RedirectPolicy,

    // Concurrency guard: cap upstream requests.
    pub max_concurrent_upstream: usize,

    // Cache/metadata index path (local disk).
    pub index_path: PathBuf,

    // Separate cache storage location to avoid mixing push content with pull-through content.
    // - Filesystem: root directory for cached registry storage layout.
    // - S3: prefix under the configured bucket for cached content.
    pub cache_fs_root: Option<PathBuf>,
    pub cache_s3_prefix: Option<String>,

    // How often to run cache GC/eviction (seconds).
    pub gc_interval_secs: u64,

    // Optional cache scrub: scan cached manifests/tags and delete corrupt entries.
    // Useful after crashes or unclean shutdowns, and to clean legacy/corrupt files.
    pub scrub_enabled: bool,
    pub scrub_interval_secs: u64,
    pub scrub_max_files_per_run: usize,

    // Required when enabled: upper bound for cached content (best-effort enforcement).
    pub max_cache_bytes: Option<u64>,

    // Repo-specific policies (TOML only, for now).
    pub repo_rules: Vec<ProxyRepoRule>,

    // Multi-upstream routing (TOML only): route by Host (or X-Forwarded-Host) to select an
    // upstream + isolated cache. If non-empty, this instance can serve multiple upstream registries
    // without cache collisions.
    pub upstreams: Vec<ProxyUpstreamRoute>,

    // Request routing: select proxy behavior based on Host (or X-Forwarded-Host).
    pub routing_proxy_hosts: Vec<crate::proxy::ProxyHostPattern>,
    pub routing_trust_x_forwarded_host: bool,
}

#[derive(Clone, Debug)]
pub struct ProxyUpstreamRoute {
    // Host patterns (minimal '*' glob). If the effective request host matches, this upstream is
    // selected and the request runs in proxy-only mode.
    pub hosts: Vec<crate::proxy::ProxyHostPattern>,

    // Whether to use X-Forwarded-Host when matching hosts for this upstream route.
    // Only enable this if the registry is reachable only via a trusted reverse proxy.
    pub trust_x_forwarded_host: bool,

    pub upstream_base_url: String,
    pub upstream_username: Option<String>,
    pub upstream_password: Option<naust_auth::SecretString>,

    // Safety settings (can be different per upstream).
    pub allowed_upstream_hosts: Vec<String>,
    pub token_realm_hosts: Vec<String>,
    pub allowed_repo_prefixes: Vec<crate::proxy::ProxyAllowedPrefix>,
    pub block_private_networks: bool,
    pub redirect_policy: RedirectPolicy,
    pub max_concurrent_upstream: usize,

    // Cache settings (must be unique per upstream to avoid collisions).
    pub index_path: PathBuf,
    pub cache_fs_root: Option<PathBuf>,
    pub cache_s3_prefix: Option<String>,
    pub max_cache_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyMode {
    Allowlist,
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum RedirectPolicy {
    Disabled,
    #[default]
    SameHost,
    AnyPublic,
}

impl std::str::FromStr for RedirectPolicy {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "disabled" => Ok(Self::Disabled),
            "same_host" => Ok(Self::SameHost),
            "any_public" => Ok(Self::AnyPublic),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProxyRepoRule {
    pub match_pattern: crate::proxy::ProxyRepoPattern,
    pub upstream_repo: Option<crate::registry::canonical_name::CanonicalRepoName>,
    pub tag_policy: TagPolicy,
    pub eviction_policy: EvictionPolicy,
}

// Moved to the core policy module (ADR-010 §2.3); re-exported here so server-side
// consumers keep compiling until the Phase 2 crate split.
pub use crate::policy::TagPolicy;

// Moved to the core policy module (ADR-010 §2.3); re-exported here so server-side
// consumers keep compiling until the Phase 2 crate split.
pub use crate::policy::EvictionPolicy;


pub(super) fn normalize_host_list(hosts: Vec<String>) -> Vec<String> {
    hosts
        .into_iter()
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}


pub(super) fn resolve_proxy_upstreams(
    storage_backend: &StorageBackend,
    fs_root: &std::path::Path,
    s3_prefix: &str,
    routing_trust_x_forwarded_host: bool,
    global_safety: &FileProxySafety,
    file_upstreams: &[FileProxyUpstreamRoute],
) -> Result<Vec<ProxyUpstreamRoute>, ConfigError> {
    let mut upstreams = Vec::new();
    for r in file_upstreams.iter() {
        let mut raw_hosts = Vec::new();
        raw_hosts.extend(
            r.hosts
                .iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty()),
        );
        if let Some(extra) = r.routing.hosts.as_ref() {
            raw_hosts.extend(
                extra
                    .iter()
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty()),
            );
        }

        if raw_hosts.is_empty() {
            continue;
        }

        let mut hosts = Vec::new();
        for h in raw_hosts {
            let pat = crate::proxy::ProxyHostPattern::parse(&h).map_err(|e| {
                ConfigError::InvalidValue {
                    field: "proxy.upstreams.hosts",
                    message: format!("invalid upstream host pattern '{h}': {e}"),
                }
            })?;
            if !hosts.contains(&pat) {
                hosts.push(pat);
            }
        }

        let upstream_base_url = r
            .upstream
            .base_url
            .as_deref()
            .or(r.base_url.as_deref())
            .unwrap_or("")
            .trim()
            .to_string();

        if upstream_base_url.is_empty() {
            return Err(ConfigError::MissingRequired {
                field: "proxy.upstreams[].upstream.base_url",
            });
        }

        let max_cache_bytes = r.cache.max_cache_bytes.or(r.max_cache_bytes).unwrap_or(0);
        if max_cache_bytes == 0 {
            return Err(ConfigError::MissingRequired {
                field: "proxy.upstreams[].cache.max_cache_bytes",
            });
        }

        let cache_key = cache_key_from_base_url(&upstream_base_url);

        let trust_x_forwarded_host = r
            .routing
            .trust_x_forwarded_host
            .or(r.trust_x_forwarded_host)
            .unwrap_or(routing_trust_x_forwarded_host);

        let derived_cache_fs_root = fs_root.join("cache").join(&cache_key);
        let derived_index_path = derived_cache_fs_root.join("proxy-index");
        let derived_cache_s3_prefix =
            format!("{}/cache/{}", s3_prefix.trim_end_matches('/'), cache_key);

        let upstream_username = r
            .upstream
            .username
            .clone()
            .or_else(|| r.username.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let upstream_password = r
            .upstream
            .password
            .clone()
            .or_else(|| r.password.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(naust_auth::SecretString::new);

        let cache_fs_root = r
            .cache
            .fs_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cache_s3_prefix = r
            .cache
            .s3_prefix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        let allowed_upstream_hosts = r
            .safety
            .allowed_upstream_hosts
            .clone()
            .or_else(|| global_safety.allowed_upstream_hosts.clone())
            .unwrap_or_default();
        let token_realm_hosts = normalize_host_list(
            r.safety
                .token_realm_hosts
                .clone()
                .or_else(|| global_safety.token_realm_hosts.clone())
                .unwrap_or_default(),
        );

        let raw_prefixes = r
            .safety
            .allowed_repo_prefixes
            .clone()
            .or_else(|| global_safety.allowed_repo_prefixes.clone())
            .unwrap_or_default();
        let mut allowed_repo_prefixes = Vec::new();
        for p in raw_prefixes {
            let prefix = crate::proxy::ProxyAllowedPrefix::parse(&p).map_err(|e| {
                ConfigError::InvalidValue {
                    field: "proxy.upstreams.safety.allowed_repo_prefixes",
                    message: format!("invalid allowed_repo_prefix '{p}': {e}"),
                }
            })?;
            allowed_repo_prefixes.push(prefix);
        }

        let block_private_networks = r
            .safety
            .block_private_networks
            .or(global_safety.block_private_networks)
            .unwrap_or(true);

        let redirect_policy = r
            .safety
            .redirect_policy
            .or(global_safety.redirect_policy)
            .unwrap_or_default();
        let max_concurrent_upstream = r
            .safety
            .max_concurrent_upstream
            .or(global_safety.max_concurrent_upstream)
            .unwrap_or(16);

        let cache_fs_root = match storage_backend {
            StorageBackend::Filesystem => {
                Some(cache_fs_root.unwrap_or_else(|| derived_cache_fs_root.clone()))
            }
            StorageBackend::S3 => None,
        };

        let cache_s3_prefix = match storage_backend {
            StorageBackend::Filesystem => None,
            StorageBackend::S3 => Some(
                cache_s3_prefix
                    .clone()
                    .unwrap_or_else(|| derived_cache_s3_prefix.clone()),
            ),
        };

        let index_path = r
            .cache
            .index_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| match storage_backend {
                StorageBackend::Filesystem => match &cache_fs_root {
                    Some(root) => root.join("proxy-index"),
                    None => derived_cache_fs_root.join("proxy-index"),
                },
                StorageBackend::S3 => derived_index_path.clone(),
            });

        upstreams.push(ProxyUpstreamRoute {
            hosts,
            trust_x_forwarded_host,
            upstream_base_url,
            upstream_username,
            upstream_password,
            allowed_upstream_hosts,
            token_realm_hosts,
            allowed_repo_prefixes,
            block_private_networks,
            redirect_policy,
            max_concurrent_upstream,
            index_path,
            cache_fs_root,
            cache_s3_prefix,
            max_cache_bytes,
        });
    }

    // Validate: upstream host patterns must be unique across routes.
    let mut seen: std::collections::HashMap<crate::proxy::ProxyHostPattern, usize> =
        std::collections::HashMap::new();
    for (idx, up) in upstreams.iter().enumerate() {
        for host_pat in &up.hosts {
            if let Some(prev) = seen.insert(host_pat.clone(), idx) {
                return Err(ConfigError::InvalidValue {
                    field: "proxy.upstreams.hosts",
                    message: format!(
                        "duplicate host pattern '{host_pat}' across routes (indices {prev} and {idx})"
                    ),
                });
            }
        }
    }

    Ok(upstreams)
}

