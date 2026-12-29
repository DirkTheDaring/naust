use serde::Deserialize;
use std::{net::SocketAddr, path::PathBuf};

use crate::registry::CanonicalRepoName;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SlowConnectionPolicy {
    #[default]
    Enforce,
    AuditOnly,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResourceProfile {
    #[default]
    AiScale,
    Balanced,
    LowMemory,
}

impl std::str::FromStr for ResourceProfile {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ai_scale" | "ai" | "high_throughput" | "high" => Ok(Self::AiScale),
            "balanced" | "standard" | "medium" => Ok(Self::Balanced),
            "low_memory" | "constrained" | "low" => Ok(Self::LowMemory),
            _ => Err(()),
        }
    }
}

mod auth;
mod env;
mod file_schema;
mod proxy;
#[cfg(test)]
mod tests;
mod tls;

pub use auth::default_private_name_prefixes;
pub use proxy::{
    EvictionPolicy, ProxyConfig, ProxyMode, ProxyRepoRule, ProxyUpstreamRoute, RedirectPolicy,
    TagPolicy,
};
pub use tls::{AcmeConfig, AcmeProvider};

use auth::{resolve_oidc_config, resolve_robots_config, resolve_users_config};
use env::{
    env_bool_opt, env_socket_addr_opt, env_str_any, env_str_opt, env_u64_opt, env_usize_opt,
    parse_cidrs_opt,
};
use file_schema::{FileEvictionPolicy, FileTagPolicy, load_config_file, load_config_files};
use proxy::{normalize_host_list, resolve_proxy_upstreams};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "failed to parse TOML in {}: {source}",
        .path.as_deref().map(|p| p.to_string_lossy()).unwrap_or_else(|| "<string>".into())
    )]
    Toml {
        path: Option<PathBuf>,
        #[source]
        source: toml::de::Error,
    },

    #[error("failed to deserialize merged configuration: {source}")]
    Deserialize {
        #[source]
        source: toml::de::Error,
    },

    #[error("unknown TOML configuration keys (strict mode):\n  - {}", .keys.join("\n  - "))]
    UnknownKeys { keys: Vec<String> },

    #[error("invalid environment variable '{key}': expected {expected}")]
    InvalidEnvValue {
        key: &'static str,
        expected: &'static str,
    },

    #[error("missing required configuration: {field}")]
    MissingRequired { field: &'static str },

    #[error("invalid configuration value for '{field}': {message}")]
    InvalidValue {
        field: &'static str,
        message: String,
    },

    #[error("conflicting configuration: {message}")]
    Conflict { message: String },
}

#[derive(Clone, Debug)]
pub struct Config {
    pub listen_addr: SocketAddr,

    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    // Poll interval for detecting externally renewed cert/key files (hot reload).
    pub tls_reload_poll_secs: u64,

    pub tls_acme: Option<AcmeConfig>,

    pub push_username: Option<String>,
    pub push_password: Option<naust_auth::SecretString>,
    pub push_allow_repos: Option<Vec<crate::registry::RepositoryAccessPattern>>,
    pub push_actions: Vec<String>,
    pub push_implies_delete: bool,

    pub auth_strategy: AuthStrategy,
    pub anonymous_pull: bool,
    /// Repository names that require auth even when `anonymous_pull` is on (KI-17, ADR-014).
    /// A prefix matches the whole name or a path-boundary prefix (`private` matches
    /// `private` and `private/app`, not `private-repo`).
    pub private_name_prefixes: Vec<String>,
    pub public_name_prefixes: Vec<String>,
    pub admin_groups: Vec<String>,
    /// Whether an explicit `*` RBAC grant also confers registry catalog scope (KI-18).
    pub star_grants_catalog: bool,

    pub storage_backend: StorageBackend,

    pub fs_root: PathBuf,
    pub fs_manifest_listing_max_entries: usize,
    pub fs_manifest_listing_max_name_bytes: usize,
    pub fs_tag_listing_max_entries: usize,
    pub fs_tag_listing_max_name_bytes: usize,
    pub fs_tag_listing_repo_probe_max_entries: usize,
    pub fs_tag_listing_repo_probe_max_name_bytes: usize,
    pub fs_tag_listing_max_payload_bytes: u64,

    pub fs_gc_discovery_max_depth: usize,

    pub fs_gc_discovery_max_dir_enumerations: usize,
    pub fs_gc_discovery_max_total_discovery_entries: usize,
    pub fs_gc_discovery_max_manifest_dirs: usize,
    pub fs_gc_discovery_max_discovery_retained_path_bytes: usize,
    pub fs_gc_discovery_intermediate_dir_max_entries: usize,
    pub fs_gc_discovery_intermediate_dir_max_name_bytes: usize,
    pub fs_gc_discovery_max_terminal_dir_enumerations: usize,
    pub fs_gc_discovery_terminal_dir_max_entries: usize,
    pub fs_gc_discovery_terminal_dir_max_name_bytes: usize,
    pub fs_gc_discovery_max_total_manifest_entries: usize,
    pub fs_gc_discovery_max_manifests_read: usize,
    pub fs_gc_discovery_max_total_references: usize,
    pub fs_gc_discovery_max_retained_logical_bytes: usize,
    pub fs_gc_discovery_max_manifest_payload_bytes: Option<u64>,

    pub s3_endpoint: Option<String>,
    pub s3_region: Option<String>,
    pub s3_bucket: Option<String>,
    pub s3_prefix: String,
    // Explicit operator assertion for single-instance S3 deployment (allows online destructive GC with local Sled index).
    pub s3_single_instance_mode: bool,
    pub s3_lease_duration_secs: u64,
    pub s3_lease_renewal_interval_secs: u64,
    pub s3_max_retry_attempts: u32,
    pub s3_legacy_multipart_cleanup_policy: LegacyMultipartCleanupPolicy,
    pub s3_part_size_bytes: usize,
    pub upload_receipt_lifetime_secs: u64,
    pub gc_pin_duration_secs: u64,

    // Persistent blob reference index (used to make DELETE blob safe without full scans).
    pub ref_index: RefIndexConfig,

    pub allow_tag_overwrite: bool,

    // When true, allow cross-mounting blobs without a `from` repository.
    pub automatic_crossmount: bool,

    // Filesystem backend maintenance: clean up stale upload temp files.
    pub upload_gc_enabled: bool,
    pub upload_gc_interval_secs: u64,
    pub upload_gc_max_age_secs: u64,

    // Online blob GC safety: keep newly finalized blobs pinned for at least this long.
    // This covers the common "finalized blob exists but tag/manifest not yet written" window.
    pub blob_gc_finalize_grace_secs: u64,

    // Online blob GC operational safety toggles + defaults.
    // - enabled gates quarantine/delete (plan remains available).
    // - enable_delete gates the delete phase specifically.
    // - defaults are used by admin endpoints when request fields are omitted.
    pub blob_gc_enabled: bool,
    pub blob_gc_enable_delete: bool,
    pub blob_gc_default_min_age_secs: u64,
    pub blob_gc_default_quarantine_delay_secs: u64,
    pub blob_gc_default_max_blobs: usize,
    pub blob_gc_default_max_bytes: u64,
    pub blob_gc_default_max_seconds: u64,

    // Optional background scheduling for online blob GC (server only).
    // Disabled by default.
    pub blob_gc_schedule_enabled: bool,
    pub blob_gc_schedule_interval_secs: u64,

    // Admin-only HTTP endpoints (e.g. online blob GC triggers). Disabled by default.
    pub admin_api: AdminApiConfig,

    pub resource_profile: ResourceProfile,
    pub memory_budget_bytes: Option<usize>,

    pub max_upload_bytes: u64,
    pub max_request_body_bytes: usize,
    // Optional minimum chunk size for chunked blob uploads (OCI-Chunk-Min-Length).
    pub upload_chunk_min_bytes: Option<usize>,
    // Concurrency guard for endpoints that buffer full bodies into memory (e.g. manifest PUT,
    // proxy manifest GET when caching). Caps worst-case RAM to ~N * max_request_body_bytes.
    pub max_concurrent_buffered_requests: usize,
    // Concurrency guard for total in-flight non-upload /v2 requests (caps tasks, open files, sockets).
    pub max_concurrent_requests: usize,
    // Concurrency guard for upload endpoints (/v2/.../blobs/uploads...).
    // Upload requests can be long-lived and numerous during buildx/push; keep this bounded to
    // avoid exhausting file descriptors under retry storms or slow clients.
    pub max_concurrent_upload_requests: usize,
    pub request_timeout_secs: u64,

    // Longer timeout for upload endpoints (PATCH/PUT/POST blobs/uploads).
    pub upload_request_timeout_secs: u64,

    // Maximum silence between data chunks during streaming uploads (seconds).
    pub upload_chunk_idle_timeout_secs: u64,
    // Window duration for rolling throughput calculation (seconds).
    pub upload_rate_window_secs: u64,
    // Grace period before minimum throughput is enforced (seconds).
    pub upload_rate_grace_period_secs: u64,
    // Minimum required throughput during sliding window (bytes/second).
    pub min_upload_bytes_per_sec: u64,
    // Timeout for receiving complete HTTP request headers (seconds).
    pub header_read_timeout_secs: u64,
    // Slow connection enforcement mode ("enforce", "audit_only", "disabled").
    pub slow_connection_policy: SlowConnectionPolicy,

    // Max concurrent TCP/TLS connections per normalized client IP (/32 IPv4, /64 IPv6).
    pub max_connections_per_ip: usize,
    // CIDR subnets exempt from per-IP connection limits (e.g. CI/CD runners).
    pub trusted_bypass_cidrs: Vec<ipnet::IpNet>,
    // Upstream reverse proxy subnets trusted to provide client IP in X-Forwarded-For.
    pub trusted_proxies: Vec<ipnet::IpNet>,

    // If true, reject monolithic blob uploads (body on POST ?digest or PUT finalize).
    // This forces clients to use PATCH-based chunked uploads.
    pub disallow_monolithic_uploads: bool,

    // Upload cleanup policy: controls whether failed uploads are aborted immediately,
    // trading disk cleanup vs the ability to resume.
    pub upload_policy: UploadPolicyConfig,

    // If true, repository/org listing endpoints require authentication.
    pub catalog_requires_auth: bool,

    pub public_url: Option<String>,
    pub token_service: String,
    pub token_signing_key: naust_auth::SecretString,
    pub token_signing_keys: Vec<crate::security::TokenSigningKey>,
    /// True when the key was generated because none was configured (ADR-014).
    pub token_signing_key_ephemeral: bool,
    /// Dev opt-in: allow `serve` / `check-config` to run with an ephemeral key.
    pub allow_ephemeral_token_signing_key: bool,
    pub token_ttl_secs: u64,
    /// /token fixed-window rate limit: max requests per window (0 disables).
    pub token_rate_limit_rpm: u32,
    pub token_rate_limit_window_secs: u64,

    // Robot accounts + scoped grants for token minting.
    pub robots: RobotsConfig,

    // Harbor-lite Phase 2: human users + groups for token minting.
    pub users: UsersConfig,

    // Horizon 3: stateless OIDC / JWKS federation.
    pub oidc: naust_auth::oidc::OidcConfig,

    // Source TOML config paths (for SIGHUP live RBAC reload).
    pub config_paths: Vec<PathBuf>,

    pub proxy: ProxyConfig,
    pub audit_log: AuditLogConfig,
}

#[derive(Clone, Debug)]
pub struct AuditLogConfig {
    pub enabled: bool,
    pub path: PathBuf,
    pub max_events: u64,
    pub retention_days: u64,
    /// Optional hard on-disk file-size cap in bytes for `audit.redb` (default: 64 MiB).
    /// When exceeded, oldest entries are pruned in 20% batches and `redb` compacts the file.
    pub max_bytes: Option<u64>,
    pub channel_capacity: usize,
    pub trust_proxy_headers: bool,
}

impl Default for AuditLogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: PathBuf::from("./data/audit.redb"),
            max_events: 100_000,
            retention_days: 90,
            max_bytes: Some(64 * 1024 * 1024),
            channel_capacity: 4096,
            trust_proxy_headers: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AdminApiConfig {
    pub enabled: bool,
    pub username: Option<String>,
    pub password: Option<naust_auth::SecretString>,
    pub auth_management_enabled: bool,
    pub auth_state_path: PathBuf,
    pub proxy_management_enabled: bool,
    pub proxy_state_path: PathBuf,
    pub project_management_enabled: bool,
    pub project_state_path: PathBuf,
    pub immutability_enabled: bool,
    pub retention_enabled: bool,
    pub storage_quotas_enabled: bool,
}

#[derive(Clone, Debug)]
pub struct RefIndexConfig {
    pub enabled: bool,
    pub path: PathBuf,
    pub rebuild_on_start: bool,
    pub auto_rebuild_on_corruption: bool,
}

pub use naust_auth::policy::{
    AuthConfig, AuthStrategy, GroupConfig, RobotAccountConfig, RobotsConfig, UserAccountConfig,
    UsersConfig,
};

// Moved to the core policy module (ADR-010 §2.3); re-exported here so server-side
// consumers keep compiling until the Phase 2 crate split.
pub use crate::policy::LegacyMultipartCleanupPolicy;

/// Composition-time mapping into the core GC policy (ADR-010 §2.3).
impl From<&Config> for crate::policy::GcPolicy {
    fn from(cfg: &Config) -> Self {
        crate::policy::GcPolicy {
            enabled: cfg.blob_gc_enabled,
            enable_delete: cfg.blob_gc_enable_delete,
            default_min_age_secs: cfg.blob_gc_default_min_age_secs,
            default_quarantine_delay_secs: cfg.blob_gc_default_quarantine_delay_secs,
            default_max_blobs: cfg.blob_gc_default_max_blobs,
            default_max_bytes: cfg.blob_gc_default_max_bytes,
            default_max_seconds: cfg.blob_gc_default_max_seconds,
            auto_rebuild_ref_index_on_corruption: cfg.ref_index.auto_rebuild_on_corruption,
            fs_root: cfg.fs_root.clone(),
        }
    }
}

/// Composition-time mapping into the auth policy (ADR-019).
impl From<&Config> for naust_auth::AuthConfig {
    fn from(cfg: &Config) -> Self {
        naust_auth::AuthConfig {
            auth_strategy: cfg.auth_strategy,
            anonymous_pull: cfg.anonymous_pull,
            catalog_requires_auth: cfg.catalog_requires_auth,
            star_grants_catalog: cfg.star_grants_catalog,
            push_username: cfg.push_username.clone(),
            push_password: cfg.push_password.clone(),
            push_actions: cfg.push_actions.clone(),
            push_implies_delete: cfg.push_implies_delete,
            push_allow_repos: cfg.push_allow_repos.clone(),
            robots: cfg.robots.clone(),
            users: cfg.users.clone(),
            oidc: cfg.oidc.clone(),
            token_service: cfg.token_service.clone(),
            token_signing_keys: cfg.token_signing_keys.clone(),
            token_ttl_secs: cfg.token_ttl_secs,
            private_name_prefixes: cfg.private_name_prefixes.clone(),
            public_name_prefixes: cfg.public_name_prefixes.clone(),
            admin_groups: cfg.admin_groups.clone(),
            revoked_before: std::collections::HashMap::new(),
        }
    }
}

impl Config {
    pub fn token_primary_signing_key(&self) -> &crate::security::TokenSigningKey {
        self.token_signing_keys.first().unwrap_or_else(|| {
            panic!(
                "token_signing_keys is empty (misconfiguration): set TOKEN_SIGNING_KEY, token.signing_key, or token.signing_keys"
            )
        })
    }
}

#[derive(Clone, Debug)]
pub struct UploadPolicyConfig {
    pub abort_on_error: bool,
    pub abort_on_digest_mismatch: bool,
    // TOML only (for now): repo-specific overrides.
    pub repo_rules: Vec<UploadRepoPolicyRule>,
}

#[derive(Clone, Debug)]
pub struct UploadRepoPolicyRule {
    pub match_pattern: String,
    pub abort_on_error: Option<bool>,
    pub abort_on_digest_mismatch: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub struct ResolvedUploadPolicy {
    pub abort_on_error: bool,
    pub abort_on_digest_mismatch: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageBackend {
    Filesystem,
    S3,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_env_with_files(&[])
    }

    pub fn from_env_with_files(config_paths: &[PathBuf]) -> Result<Self, ConfigError> {
        // Precedence:
        //   defaults < config file(s) < env vars
        let loaded = if config_paths.is_empty() {
            load_config_file()?
        } else {
            load_config_files(config_paths)?
        };
        let file_cfg = loaded.cfg;

        let best_practice = env_bool_opt(&["BEST_PRACTICE"])?.unwrap_or(false)
            || file_cfg
                .profile
                .name
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("best_practice"))
                .unwrap_or(false);

        // Optional strict config parsing: fail fast on unknown keys/typos.
        // - enabled by env vars, TOML [config].strict, or best_practice profile.
        let strict_config = env_bool_opt(&["REGISTRY__CONFIG__STRICT", "STRICT_CONFIG"])?
            .or(file_cfg.config.strict)
            .unwrap_or(best_practice);
        if !loaded.ignored_paths.is_empty() {
            if strict_config {
                let mut paths = loaded.ignored_paths;
                paths.sort();
                paths.dedup();
                return Err(ConfigError::UnknownKeys { keys: paths });
            } else {
                let mut paths = loaded.ignored_paths;
                paths.sort();
                paths.dedup();
                eprintln!(
                    "Warning: unknown TOML keys ignored (set STRICT_CONFIG=1 to fail fast):\n  - {}",
                    paths.join("\n  - ")
                );
            }
        }

        let listen_addr = env_socket_addr_opt(&["REGISTRY__SERVER__LISTEN_ADDR", "LISTEN_ADDR"])?
            .unwrap_or_else(|| {
                file_cfg
                    .server
                    .listen_addr
                    .unwrap_or_else(|| ([127, 0, 0, 1], 5000).into())
            });

        let mut tls_cert_path = env_str_opt(&["REGISTRY__SERVER__TLS__CERT_PATH", "TLS_CERT_PATH"])
            .or_else(|| file_cfg.server.tls.cert_path.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut tls_key_path = env_str_opt(&["REGISTRY__SERVER__TLS__KEY_PATH", "TLS_KEY_PATH"])
            .or_else(|| file_cfg.server.tls.key_path.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        // ACME TLS provisioning (DNS-01 via acmecert-core).
        let acme_enabled =
            env_bool_opt(&["REGISTRY__SERVER__TLS__ACME__ENABLED", "TLS_ACME_ENABLED"])?
                .or(file_cfg.server.tls.acme.enabled)
                .unwrap_or(false);

        let tls_acme = if acme_enabled {
            let provider_raw =
                env_str_opt(&["REGISTRY__SERVER__TLS__ACME__PROVIDER", "TLS_ACME_PROVIDER"])
                    .or_else(|| file_cfg.server.tls.acme.provider.clone())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "ispone".to_string());

            let email = env_str_opt(&["REGISTRY__SERVER__TLS__ACME__EMAIL", "TLS_ACME_EMAIL"])
                .or_else(|| file_cfg.server.tls.acme.email.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or(ConfigError::MissingRequired {
                    field: "server.tls.acme.email (or TLS_ACME_EMAIL)",
                })?;

            let names = {
                let mut out =
                    env_str_opt(&["REGISTRY__SERVER__TLS__ACME__NAMES", "TLS_ACME_NAMES"])
                        .map(|s| {
                            s.split(',')
                                .map(|p| p.trim().to_string())
                                .filter(|p| !p.is_empty())
                                .collect::<Vec<_>>()
                        })
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| file_cfg.server.tls.acme.names.clone());
                out.retain(|s| !s.trim().is_empty());
                if out.is_empty() {
                    return Err(ConfigError::MissingRequired {
                        field: "server.tls.acme.names (or TLS_ACME_NAMES)",
                    });
                }
                out
            };

            let output_dir = env_str_opt(&[
                "REGISTRY__SERVER__TLS__ACME__OUTPUT_DIR",
                "TLS_ACME_OUTPUT_DIR",
            ])
            .or_else(|| file_cfg.server.tls.acme.output_dir.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingRequired {
                field: "server.tls.acme.output_dir (or TLS_ACME_OUTPUT_DIR)",
            })?;

            let allow_first_wildcard = env_bool_opt(&[
                "REGISTRY__SERVER__TLS__ACME__ALLOW_FIRST_WILDCARD",
                "TLS_ACME_ALLOW_FIRST_WILDCARD",
            ])?
            .or(file_cfg.server.tls.acme.allow_first_wildcard)
            .unwrap_or(false);

            let renewal_window_secs = env_u64_opt(&[
                "REGISTRY__SERVER__TLS__ACME__RENEWAL_WINDOW_SECS",
                "TLS_ACME_RENEWAL_WINDOW_SECS",
            ])?
            .or(file_cfg.server.tls.acme.renewal_window_secs)
            .unwrap_or(30 * 24 * 60 * 60);

            let renew_check_interval_secs = env_u64_opt(&[
                "REGISTRY__SERVER__TLS__ACME__RENEW_CHECK_INTERVAL_SECS",
                "TLS_ACME_RENEW_CHECK_INTERVAL_SECS",
            ])?
            .or(file_cfg.server.tls.acme.renew_check_interval_secs)
            .unwrap_or(12 * 60 * 60);

            let allow_san_mismatch = env_bool_opt(&[
                "REGISTRY__SERVER__TLS__ACME__ALLOW_SAN_MISMATCH",
                "TLS_ACME_ALLOW_SAN_MISMATCH",
            ])?
            .or(file_cfg.server.tls.acme.allow_san_mismatch)
            .unwrap_or(false);

            let proxy = env_str_opt(&["REGISTRY__SERVER__TLS__ACME__PROXY", "TLS_ACME_PROXY"])
                .or_else(|| file_cfg.server.tls.acme.proxy.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            let debug = env_bool_opt(&["REGISTRY__SERVER__TLS__ACME__DEBUG", "TLS_ACME_DEBUG"])?
                .or(file_cfg.server.tls.acme.debug)
                .unwrap_or(false);

            let propagation_check_disabled = env_bool_opt(&[
                "REGISTRY__SERVER__TLS__ACME__PROPAGATION_CHECK_DISABLED",
                "TLS_ACME_PROPAGATION_CHECK_DISABLED",
            ])?
            .or(file_cfg.server.tls.acme.propagation_check_disabled)
            .unwrap_or(false);

            let propagation_check_strict = env_bool_opt(&[
                "REGISTRY__SERVER__TLS__ACME__PROPAGATION_CHECK_STRICT",
                "TLS_ACME_PROPAGATION_CHECK_STRICT",
            ])?
            .or(file_cfg.server.tls.acme.propagation_check_strict)
            .unwrap_or(false);

            let provider = match provider_raw.as_str() {
                "ispone" => {
                    let base_url = env_str_opt(&[
                        "REGISTRY__SERVER__TLS__ACME__ISPONE__BASE_URL",
                        "TLS_ACME_ISPONE_BASE_URL",
                    ])
                    .or_else(|| file_cfg.server.tls.acme.ispone.base_url.clone())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or(ConfigError::MissingRequired {
                        field: "server.tls.acme.ispone.base_url (or TLS_ACME_ISPONE_BASE_URL)",
                    })?;

                    let authorization = env_str_opt(&[
                        "REGISTRY__SERVER__TLS__ACME__ISPONE__AUTHORIZATION",
                        "TLS_ACME_ISPONE_AUTHORIZATION",
                    ])
                    .or_else(|| file_cfg.server.tls.acme.ispone.authorization.clone())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or(ConfigError::MissingRequired {
                        field: "server.tls.acme.ispone.authorization (or TLS_ACME_ISPONE_AUTHORIZATION)",
                    })?;

                    AcmeProvider::Ispone {
                        base_url,
                        authorization,
                    }
                }
                "exec_path" | "exec" => {
                    let exec_path = env_str_opt(&[
                        "REGISTRY__SERVER__TLS__ACME__EXEC_PATH__EXEC_PATH",
                        "TLS_ACME_EXEC_PATH",
                    ])
                    .or_else(|| file_cfg.server.tls.acme.exec_path.exec_path.clone())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .ok_or(ConfigError::MissingRequired {
                        field: "server.tls.acme.exec_path.exec_path (or TLS_ACME_EXEC_PATH)",
                    })?;
                    AcmeProvider::ExecPath { exec_path }
                }
                _ => {
                    return Err(ConfigError::InvalidValue {
                        field: "server.tls.acme.provider",
                        message: "unknown provider: expected 'ispone' or 'exec_path'".into(),
                    });
                }
            };

            // When ACME is enabled, default TLS cert/key paths to the generated output.
            let generated_cert = output_dir.join("cert.pem");
            let generated_key = output_dir.join("key.pem");

            match (&tls_cert_path, &tls_key_path) {
                (None, None) => {
                    tls_cert_path = Some(generated_cert.clone());
                    tls_key_path = Some(generated_key.clone());
                }
                (Some(cert), Some(key)) => {
                    if cert != &generated_cert || key != &generated_key {
                        return Err(ConfigError::Conflict {
                            message: format!(
                                "ACME is enabled but TLS cert/key paths do not match ACME output_dir. Expected cert_path={generated_cert:?} key_path={generated_key:?}"
                            ),
                        });
                    }
                }
                _ => {
                    return Err(ConfigError::Conflict {
                        message: "ACME is enabled but only one of TLS cert/key paths is set; set both or neither".into(),
                    });
                }
            }

            Some(AcmeConfig {
                email,
                names,
                output_dir,
                allow_first_wildcard,
                renewal_window_secs,
                renew_check_interval_secs,
                allow_san_mismatch,
                proxy,
                debug,
                propagation_check_disabled,
                propagation_check_strict,
                provider,
            })
        } else {
            None
        };

        let push_username = env_str_opt(&["REGISTRY__AUTH__PUSH__USERNAME", "REGISTRY_USERNAME"])
            .or_else(|| file_cfg.auth.push.username.clone());
        let push_password = env_str_opt(&["REGISTRY__AUTH__PUSH__PASSWORD", "REGISTRY_PASSWORD"])
            .or_else(|| file_cfg.auth.push.password.clone())
            .map(naust_auth::SecretString::new);

        let auth_strategy_raw = env_str_opt(&[
            "REGISTRY__AUTH__STRATEGY",
            "REGISTRY_AUTH_STRATEGY",
            "AUTH_STRATEGY",
        ])
        .or_else(|| file_cfg.auth.strategy.clone())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "token".to_string());
        let auth_strategy = match auth_strategy_raw.as_str() {
            "bearer" | "token" => AuthStrategy::Token,
            "basic" => AuthStrategy::Basic,
            "both" | "basic_and_token" => AuthStrategy::Both,
            _ => {
                return Err(ConfigError::InvalidValue {
                    field: "auth.strategy",
                    message: "unknown strategy: expected 'token', 'basic', or 'both'".into(),
                });
            }
        };

        let anonymous_pull = env_bool_opt(&[
            "REGISTRY__AUTH__ANONYMOUS_PULL",
            "REGISTRY_AUTH_ANONYMOUS_PULL",
            "REGISTRY_ANONYMOUS_PULL",
            "AUTH_ANONYMOUS_PULL",
        ])?
        .or(file_cfg.auth.anonymous_pull)
        .unwrap_or(true);

        let private_name_prefixes = env_str_opt(&["REGISTRY__AUTH__PRIVATE_NAME_PREFIXES"])
            .map(|v| {
                v.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            })
            .or_else(|| file_cfg.auth.private_name_prefixes.clone())
            .unwrap_or_else(default_private_name_prefixes);

        let public_name_prefixes = env_str_opt(&["REGISTRY__AUTH__PUBLIC_NAME_PREFIXES"])
            .map(|v| {
                v.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            })
            .or_else(|| file_cfg.auth.public_name_prefixes.clone())
            .unwrap_or_default();

        let admin_groups = env_str_opt(&["REGISTRY__AUTH__ADMIN_GROUPS"])
            .map(|v| {
                v.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            })
            .or_else(|| file_cfg.auth.admin_groups.clone())
            .unwrap_or_else(|| vec!["admins".to_string()]);

        let star_grants_catalog = env_bool_opt(&["REGISTRY__AUTH__STAR_GRANTS_CATALOG"])?
            .or(file_cfg.auth.star_grants_catalog)
            .unwrap_or(true);

        let push_allow_repos_raw = env_str_opt(&[
            "REGISTRY__AUTH__PUSH__ALLOW_REPOS",
            "REGISTRY_PUSH_ALLOW_REPOS",
        ])
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| file_cfg.auth.push.allow_repos.clone())
        .filter(|v| !v.is_empty());

        let push_actions = env_str_opt(&[
            "REGISTRY__AUTH__PUSH__ACTIONS",
            "REGISTRY_AUTH_ACTIONS",
            "REGISTRY_PUSH_ACTIONS",
        ])
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| file_cfg.auth.push.actions.clone())
        .unwrap_or_else(|| vec!["pull".to_string(), "push".to_string()]);

        let push_implies_delete = env_bool_opt(&[
            "REGISTRY__AUTH__PUSH_IMPLIES_DELETE",
            "REGISTRY_PUSH_IMPLIES_DELETE",
        ])?
        .or(file_cfg.auth.push.implies_delete)
        .unwrap_or(false);

        let push_allow_repos = match push_allow_repos_raw {
            Some(raw_list) => {
                let mut parsed_list = Vec::with_capacity(raw_list.len());
                for entry in raw_list {
                    let pat =
                        crate::registry::RepositoryAccessPattern::parse(&entry).map_err(|err| {
                            ConfigError::InvalidValue {
                                field: "auth.push.allow_repos",
                                message: format!(
                                    "invalid repository access pattern '{entry}': {err}"
                                ),
                            }
                        })?;
                    parsed_list.push(pat);
                }
                Some(parsed_list)
            }
            None => None,
        };

        let storage_backend_raw = env_str_opt(&["REGISTRY__STORAGE__BACKEND", "STORAGE_BACKEND"])
            .or_else(|| file_cfg.storage.backend.clone())
            .unwrap_or_else(|| "fs".to_string());
        let storage_backend = match storage_backend_raw.trim().to_ascii_lowercase().as_str() {
            "fs" | "filesystem" => StorageBackend::Filesystem,
            "s3" => StorageBackend::S3,
            other => {
                eprintln!("Unknown STORAGE_BACKEND='{other}', defaulting to fs");
                StorageBackend::Filesystem
            }
        };

        let fs_root = env_str_opt(&["REGISTRY__STORAGE__FS__ROOT", "STORAGE_FS_ROOT"])
            .or_else(|| file_cfg.storage.fs.root.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./data"));

        let fs_manifest_listing_max_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES",
            "STORAGE_FS_MANIFEST_LISTING_MAX_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.manifest_listing_max_entries)
        .unwrap_or(crate::storage::fs::manifest_listing::DEFAULT_MANIFEST_LISTING_MAX_ENTRIES);

        let fs_manifest_listing_max_name_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_NAME_BYTES",
            "STORAGE_FS_MANIFEST_LISTING_MAX_NAME_BYTES",
        ])?
        .or(file_cfg.storage.fs.manifest_listing_max_name_bytes)
        .unwrap_or(crate::storage::fs::manifest_listing::DEFAULT_MANIFEST_LISTING_MAX_NAME_BYTES);

        let fs_tag_listing_max_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__TAG_LISTING_MAX_ENTRIES",
            "STORAGE_FS_TAG_LISTING_MAX_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.tag_listing_max_entries)
        .unwrap_or(crate::storage::fs::tag_listing::DEFAULT_TAG_LISTING_MAX_ENTRIES);

        let fs_tag_listing_max_name_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__TAG_LISTING_MAX_NAME_BYTES",
            "STORAGE_FS_TAG_LISTING_MAX_NAME_BYTES",
        ])?
        .or(file_cfg.storage.fs.tag_listing_max_name_bytes)
        .unwrap_or(crate::storage::fs::tag_listing::DEFAULT_TAG_LISTING_MAX_NAME_BYTES);

        let fs_tag_listing_repo_probe_max_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__TAG_LISTING_REPO_PROBE_MAX_ENTRIES",
            "STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.tag_listing_repo_probe_max_entries)
        .unwrap_or(crate::storage::fs::tag_listing::DEFAULT_TAG_LISTING_REPO_PROBE_MAX_ENTRIES);

        let fs_tag_listing_repo_probe_max_name_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES",
            "STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES",
        ])?
        .or(file_cfg.storage.fs.tag_listing_repo_probe_max_name_bytes)
        .unwrap_or(crate::storage::fs::tag_listing::DEFAULT_TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES);

        let fs_tag_listing_max_payload_bytes = env_u64_opt(&[
            "REGISTRY__STORAGE__FS__TAG_LISTING_MAX_PAYLOAD_BYTES",
            "STORAGE_FS_TAG_LISTING_MAX_PAYLOAD_BYTES",
        ])?
        .or(file_cfg.storage.fs.tag_listing_max_payload_bytes)
        .unwrap_or(crate::storage::fs::tag_listing::DEFAULT_TAG_LISTING_MAX_PAYLOAD_BYTES);

        let fs_gc_discovery_max_depth = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_DEPTH",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_DEPTH",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_depth)
        .unwrap_or(32);

        let fs_gc_discovery_max_dir_enumerations = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_DIR_ENUMERATIONS",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_DIR_ENUMERATIONS",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_dir_enumerations)
        .unwrap_or(10_000);

        let fs_gc_discovery_max_total_discovery_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_TOTAL_DISCOVERY_ENTRIES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_TOTAL_DISCOVERY_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_total_discovery_entries)
        .unwrap_or(250_000);

        let fs_gc_discovery_max_manifest_dirs = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_MANIFEST_DIRS",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_MANIFEST_DIRS",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_manifest_dirs)
        .unwrap_or(10_000);

        let fs_gc_discovery_max_discovery_retained_path_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_DISCOVERY_RETAINED_PATH_BYTES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_DISCOVERY_RETAINED_PATH_BYTES",
        ])?
        .or(file_cfg
            .storage
            .fs
            .gc
            .discovery
            .max_discovery_retained_path_bytes)
        .unwrap_or(10_485_760);

        let fs_gc_discovery_intermediate_dir_max_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__INTERMEDIATE_DIR_MAX_ENTRIES",
            "REGISTRY_BLOB_GC_DISCOVERY_INTERMEDIATE_DIR_MAX_ENTRIES",
        ])?
        .or(file_cfg
            .storage
            .fs
            .gc
            .discovery
            .intermediate_dir_max_entries)
        .unwrap_or(1_000);

        let fs_gc_discovery_intermediate_dir_max_name_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__INTERMEDIATE_DIR_MAX_NAME_BYTES",
            "REGISTRY_BLOB_GC_DISCOVERY_INTERMEDIATE_DIR_MAX_NAME_BYTES",
        ])?
        .or(file_cfg
            .storage
            .fs
            .gc
            .discovery
            .intermediate_dir_max_name_bytes)
        .unwrap_or(100_000);

        let fs_gc_discovery_max_terminal_dir_enumerations = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_TERMINAL_DIR_ENUMERATIONS",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_TERMINAL_DIR_ENUMERATIONS",
        ])?
        .or(file_cfg
            .storage
            .fs
            .gc
            .discovery
            .max_terminal_dir_enumerations)
        .unwrap_or(10_000);

        let fs_gc_discovery_terminal_dir_max_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__TERMINAL_DIR_MAX_ENTRIES",
            "REGISTRY_BLOB_GC_DISCOVERY_TERMINAL_DIR_MAX_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.terminal_dir_max_entries)
        .unwrap_or(10_000);

        let fs_gc_discovery_terminal_dir_max_name_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__TERMINAL_DIR_MAX_NAME_BYTES",
            "REGISTRY_BLOB_GC_DISCOVERY_TERMINAL_DIR_MAX_NAME_BYTES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.terminal_dir_max_name_bytes)
        .unwrap_or(1_500_000);

        let fs_gc_discovery_max_total_manifest_entries = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_TOTAL_MANIFEST_ENTRIES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_TOTAL_MANIFEST_ENTRIES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_total_manifest_entries)
        .unwrap_or(250_000);

        let fs_gc_discovery_max_manifests_read = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_MANIFESTS_READ",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_MANIFESTS_READ",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_manifests_read)
        .unwrap_or(50_000);

        let fs_gc_discovery_max_total_references = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_TOTAL_REFERENCES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_TOTAL_REFERENCES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_total_references)
        .unwrap_or(250_000);

        let fs_gc_discovery_max_retained_logical_bytes = env_usize_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_RETAINED_LOGICAL_BYTES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_RETAINED_LOGICAL_BYTES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_retained_logical_bytes)
        .unwrap_or(33_554_432);

        let fs_gc_discovery_max_manifest_payload_bytes = env_u64_opt(&[
            "REGISTRY__STORAGE__FS__GC__DISCOVERY__MAX_MANIFEST_PAYLOAD_BYTES",
            "REGISTRY_BLOB_GC_DISCOVERY_MAX_MANIFEST_PAYLOAD_BYTES",
        ])?
        .or(file_cfg.storage.fs.gc.discovery.max_manifest_payload_bytes);

        if storage_backend == StorageBackend::Filesystem {
            if fs_manifest_listing_max_entries
                < crate::storage::fs::manifest_listing::MIN_MANIFEST_LISTING_ENTRIES
            {
                return Err(ConfigError::InvalidValue {
                    field: "manifest_listing_max_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_manifest_listing_max_name_bytes
                < crate::storage::fs::manifest_listing::MIN_MANIFEST_LISTING_NAME_BYTES
            {
                return Err(ConfigError::InvalidValue {
                    field: "manifest_listing_max_name_bytes",
                    message: "must be at least 128".to_string(),
                });
            }

            if fs_tag_listing_max_entries < crate::storage::fs::tag_listing::MIN_TAG_LISTING_ENTRIES
            {
                return Err(ConfigError::InvalidValue {
                    field: "tag_listing_max_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_tag_listing_max_name_bytes
                < crate::storage::fs::tag_listing::MIN_TAG_LISTING_NAME_BYTES
            {
                return Err(ConfigError::InvalidValue {
                    field: "tag_listing_max_name_bytes",
                    message: "must be at least 128".to_string(),
                });
            }
            if fs_tag_listing_repo_probe_max_entries
                < crate::storage::fs::tag_listing::MIN_TAG_LISTING_REPO_PROBE_ENTRIES
            {
                return Err(ConfigError::InvalidValue {
                    field: "tag_listing_repo_probe_max_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_tag_listing_repo_probe_max_name_bytes
                < crate::storage::fs::tag_listing::MIN_TAG_LISTING_REPO_PROBE_NAME_BYTES
            {
                return Err(ConfigError::InvalidValue {
                    field: "tag_listing_repo_probe_max_name_bytes",
                    message: "must be at least 64".to_string(),
                });
            }
            if fs_tag_listing_max_payload_bytes
                < crate::storage::fs::tag_listing::MIN_TAG_LISTING_PAYLOAD_BYTES
                || fs_tag_listing_max_payload_bytes == u64::MAX
            {
                return Err(ConfigError::InvalidValue {
                    field: "tag_listing_max_payload_bytes",
                    message: "must be at least 256 and less than u64::MAX".to_string(),
                });
            }

            if fs_gc_discovery_max_depth < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_depth",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_dir_enumerations < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_dir_enumerations",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_total_discovery_entries < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_total_discovery_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_manifest_dirs < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_manifest_dirs",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_discovery_retained_path_bytes < 65536 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_discovery_retained_path_bytes",
                    message: "must be at least 65536 bytes".to_string(),
                });
            }
            if fs_gc_discovery_intermediate_dir_max_entries < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.intermediate_dir_max_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_intermediate_dir_max_name_bytes < 128 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.intermediate_dir_max_name_bytes",
                    message: "must be at least 128 bytes".to_string(),
                });
            }
            if fs_gc_discovery_max_terminal_dir_enumerations < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_terminal_dir_enumerations",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_terminal_dir_max_entries < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.terminal_dir_max_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_terminal_dir_max_name_bytes < 128 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.terminal_dir_max_name_bytes",
                    message: "must be at least 128 bytes".to_string(),
                });
            }
            if fs_gc_discovery_max_total_manifest_entries < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_total_manifest_entries",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_manifests_read < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_manifests_read",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_total_references < 1 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_total_references",
                    message: "must be at least 1".to_string(),
                });
            }
            if fs_gc_discovery_max_retained_logical_bytes < 131072 {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_retained_logical_bytes",
                    message: "must be at least 131072 bytes".to_string(),
                });
            }
            if let Some(ceiling) = fs_gc_discovery_max_manifest_payload_bytes
                && (ceiling < 1024 || ceiling == u64::MAX)
            {
                return Err(ConfigError::InvalidValue {
                    field: "storage.fs.gc.discovery.max_manifest_payload_bytes",
                    message: "must be at least 1024 and less than u64::MAX".to_string(),
                });
            }
        }

        let admin_api_enabled =
            env_bool_opt(&["REGISTRY__ADMIN_API__ENABLED", "ADMIN_API_ENABLED"])?
                .or(file_cfg.admin_api.enabled)
                .unwrap_or(false);
        let admin_api_username =
            env_str_opt(&["REGISTRY__ADMIN_API__USERNAME", "ADMIN_API_USERNAME"])
                .or_else(|| file_cfg.admin_api.username.clone());
        let admin_api_password =
            env_str_opt(&["REGISTRY__ADMIN_API__PASSWORD", "ADMIN_API_PASSWORD"])
                .or_else(|| file_cfg.admin_api.password.clone())
                .map(naust_auth::SecretString::new);
        let admin_api_auth_management_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__AUTH_MANAGEMENT_ENABLED",
            "ADMIN_API_AUTH_MANAGEMENT_ENABLED",
        ])?
        .or(file_cfg.admin_api.auth_management_enabled)
        .unwrap_or(false);
        let admin_api_auth_state_path = env_str_opt(&[
            "REGISTRY__ADMIN_API__AUTH_STATE_PATH",
            "ADMIN_API_AUTH_STATE_PATH",
        ])
        .or_else(|| file_cfg.admin_api.auth_state_path.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/naust/auth.managed.toml"));
        let admin_api_proxy_management_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__PROXY_MANAGEMENT_ENABLED",
            "ADMIN_API_PROXY_MANAGEMENT_ENABLED",
        ])?
        .or(file_cfg.admin_api.proxy_management_enabled)
        .unwrap_or(false);
        let admin_api_proxy_state_path = env_str_opt(&[
            "REGISTRY__ADMIN_API__PROXY_STATE_PATH",
            "ADMIN_API_PROXY_STATE_PATH",
        ])
        .or_else(|| file_cfg.admin_api.proxy_state_path.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/naust/proxy.managed.toml"));

        let admin_api_project_management_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__PROJECT_MANAGEMENT_ENABLED",
            "ADMIN_API_PROJECT_MANAGEMENT_ENABLED",
        ])?
        .or(file_cfg.admin_api.project_management_enabled)
        .unwrap_or(false);
        let admin_api_project_state_path = env_str_opt(&[
            "REGISTRY__ADMIN_API__PROJECT_STATE_PATH",
            "ADMIN_API_PROJECT_STATE_PATH",
        ])
        .or_else(|| file_cfg.admin_api.project_state_path.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./data/projects.managed.toml"));

        let admin_api_immutability_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__IMMUTABILITY_ENABLED",
            "ADMIN_API_IMMUTABILITY_ENABLED",
        ])?
        .or(file_cfg.admin_api.immutability_enabled)
        .unwrap_or(false);
        let admin_api_retention_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__RETENTION_ENABLED",
            "ADMIN_API_RETENTION_ENABLED",
        ])?
        .or(file_cfg.admin_api.retention_enabled)
        .unwrap_or(false);
        let admin_api_storage_quotas_enabled = env_bool_opt(&[
            "REGISTRY__ADMIN_API__STORAGE_QUOTAS_ENABLED",
            "ADMIN_API_STORAGE_QUOTAS_ENABLED",
        ])?
        .or(file_cfg.admin_api.storage_quotas_enabled)
        .unwrap_or(false);

        let s3_endpoint = env_str_opt(&["REGISTRY__STORAGE__S3__ENDPOINT", "STORAGE_S3_ENDPOINT"])
            .or_else(|| file_cfg.storage.s3.endpoint.clone());
        let s3_region = env_str_opt(&["REGISTRY__STORAGE__S3__REGION", "STORAGE_S3_REGION"])
            .or_else(|| file_cfg.storage.s3.region.clone());
        let s3_bucket = env_str_opt(&["REGISTRY__STORAGE__S3__BUCKET", "STORAGE_S3_BUCKET"])
            .or_else(|| file_cfg.storage.s3.bucket.clone());
        let s3_prefix = env_str_opt(&["REGISTRY__STORAGE__S3__PREFIX", "STORAGE_S3_PREFIX"])
            .or_else(|| file_cfg.storage.s3.prefix.clone())
            .unwrap_or_else(|| "registry".to_string());
        let s3_single_instance_mode = env_bool_opt(&[
            "REGISTRY__STORAGE__S3__SINGLE_INSTANCE_MODE",
            "S3_SINGLE_INSTANCE_MODE",
        ])?
        .or(file_cfg.storage.s3.single_instance_mode)
        .unwrap_or(false);

        let s3_lease_duration_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__S3__LEASE_DURATION_SECS",
            "S3_LEASE_DURATION_SECS",
        ])?
        .or(file_cfg.uploads.s3.lease_duration_secs)
        .unwrap_or(300);

        let s3_lease_renewal_interval_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__S3__LEASE_RENEWAL_INTERVAL_SECS",
            "S3_LEASE_RENEWAL_INTERVAL_SECS",
        ])?
        .or(file_cfg.uploads.s3.lease_renewal_interval_secs)
        .unwrap_or(60);

        let s3_max_retry_attempts = env_usize_opt(&[
            "REGISTRY__UPLOADS__S3__MAX_RETRY_ATTEMPTS",
            "S3_MAX_RETRY_ATTEMPTS",
        ])?
        .map(|v| v as u32)
        .or(file_cfg.uploads.s3.max_retry_attempts)
        .unwrap_or(3);

        let s3_legacy_multipart_cleanup_policy_str = env_str_opt(&[
            "REGISTRY__UPLOADS__S3__LEGACY_MULTIPART_CLEANUP_POLICY",
            "S3_LEGACY_MULTIPART_CLEANUP_POLICY",
        ])
        .or_else(|| file_cfg.uploads.s3.legacy_multipart_cleanup_policy.clone());

        let s3_legacy_multipart_cleanup_policy = match s3_legacy_multipart_cleanup_policy_str
            .as_deref()
        {
            None | Some("disabled") | Some("") => LegacyMultipartCleanupPolicy::Disabled,
            Some("current_format_only") => LegacyMultipartCleanupPolicy::CurrentFormatOnly,
            Some("operator_confirmed_all_unknown") => {
                LegacyMultipartCleanupPolicy::OperatorConfirmedAllUnknown
            }
            Some(other) => {
                return Err(ConfigError::InvalidValue {
                    field: "uploads.s3.legacy_multipart_cleanup_policy",
                    message: format!(
                        "invalid policy '{other}': expected 'disabled', 'current_format_only', or 'operator_confirmed_all_unknown'"
                    ),
                });
            }
        };

        let resource_profile_str =
            env_str_opt(&["REGISTRY__RESOURCES__PROFILE", "RESOURCE_PROFILE"])
                .or_else(|| file_cfg.resources.profile.clone());

        let memory_budget_bytes = env_usize_opt(&[
            "REGISTRY__RESOURCES__MEMORY_BUDGET_BYTES",
            "MEMORY_BUDGET_BYTES",
        ])?
        .or(file_cfg.resources.memory_budget_bytes);

        let resource_profile = match resource_profile_str.as_deref() {
            Some("low_memory") | Some("constrained") | Some("low") => ResourceProfile::LowMemory,
            Some("balanced") | Some("standard") | Some("medium") => ResourceProfile::Balanced,
            Some("ai_scale") | Some("high_throughput") | Some("ai") | Some("high") => {
                ResourceProfile::AiScale
            }
            None => {
                if let Some(budget) = memory_budget_bytes {
                    if budget < 512 * 1024 * 1024 {
                        ResourceProfile::LowMemory
                    } else if budget < 2 * 1024 * 1024 * 1024 {
                        ResourceProfile::Balanced
                    } else {
                        ResourceProfile::AiScale
                    }
                } else {
                    ResourceProfile::AiScale
                }
            }
            Some(other) => {
                return Err(ConfigError::InvalidValue {
                    field: "resources.profile",
                    message: format!(
                        "invalid resource profile '{other}': expected 'ai_scale', 'balanced', or 'low_memory'"
                    ),
                });
            }
        };

        let (
            default_s3_part_size,
            default_concurrent_uploads,
            default_concurrent_buffered,
            default_concurrent_requests,
        ) = match resource_profile {
            ResourceProfile::AiScale => (
                64 * 1024 * 1024,
                32,
                if best_practice { 4 } else { 8 },
                if best_practice { 64 } else { 256 },
            ),
            ResourceProfile::Balanced => (16 * 1024 * 1024, 16, 4, 128),
            ResourceProfile::LowMemory => (8 * 1024 * 1024, 8, 2, 64),
        };

        let s3_part_size_bytes = env_usize_opt(&[
            "REGISTRY__UPLOADS__S3__PART_SIZE_BYTES",
            "S3_PART_SIZE_BYTES",
        ])?
        .or(file_cfg.uploads.s3.part_size_bytes)
        .unwrap_or(default_s3_part_size);

        if !(5 * 1024 * 1024..=5 * 1024 * 1024 * 1024).contains(&s3_part_size_bytes) {
            return Err(ConfigError::InvalidValue {
                field: "uploads.s3.part_size_bytes",
                message: format!(
                    "part_size_bytes ({s3_part_size_bytes}) must be between 5 MiB (5242880) and 5 GiB (5368709120)"
                ),
            });
        }

        let upload_receipt_lifetime_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__RECEIPT_LIFETIME_SECS",
            "UPLOAD_RECEIPT_LIFETIME_SECS",
        ])?
        .or(file_cfg.uploads.receipt_lifetime_secs)
        .unwrap_or(72 * 3600);

        let gc_pin_duration_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__GC_PIN_DURATION_SECS",
            "GC_PIN_DURATION_SECS",
        ])?
        .or(file_cfg.uploads.gc_pin_duration_secs)
        .unwrap_or(3600);

        let ref_index_enabled = env_bool_opt(&[
            "REGISTRY__STORAGE__REF_INDEX__ENABLED",
            "STORAGE_REF_INDEX_ENABLED",
        ])?
        .or(file_cfg.storage.ref_index.enabled)
        .unwrap_or(true);

        let ref_index_path = env_str_opt(&[
            "REGISTRY__STORAGE__REF_INDEX__PATH",
            "STORAGE_REF_INDEX_PATH",
        ])
        .or_else(|| file_cfg.storage.ref_index.path.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| fs_root.join("ref-index"));

        let ref_index_rebuild_on_start = env_bool_opt(&[
            "REGISTRY__STORAGE__REF_INDEX__REBUILD_ON_START",
            "STORAGE_REF_INDEX_REBUILD_ON_START",
        ])?
        .or(file_cfg.storage.ref_index.rebuild_on_start)
        .unwrap_or(false);

        let ref_index_auto_rebuild_on_corruption = env_bool_opt(&[
            "REGISTRY__STORAGE__REF_INDEX__AUTO_REBUILD_ON_CORRUPTION",
            "STORAGE_REF_INDEX_AUTO_REBUILD_ON_CORRUPTION",
        ])?
        .or(file_cfg.storage.ref_index.auto_rebuild_on_corruption)
        .unwrap_or(true);

        let allow_tag_overwrite = env_bool_opt(&[
            "REGISTRY__FEATURES__ALLOW_TAG_OVERWRITE",
            "ALLOW_TAG_OVERWRITE",
        ])?
        .or(file_cfg.features.allow_tag_overwrite)
        .unwrap_or(!best_practice);

        let automatic_crossmount = env_bool_opt(&[
            "REGISTRY__FEATURES__AUTOMATIC_CROSSMOUNT",
            "REGISTRY_AUTOMATIC_CROSSMOUNT",
        ])?
        .or(file_cfg.features.automatic_crossmount)
        .unwrap_or(false);

        let upload_gc_enabled =
            env_bool_opt(&["REGISTRY__UPLOADS__GC_ENABLED", "UPLOAD_GC_ENABLED"])?
                .or(file_cfg.uploads.gc_enabled)
                .unwrap_or(true);

        let upload_gc_interval_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__GC_INTERVAL_SECS",
            "UPLOAD_GC_INTERVAL_SECS",
        ])?
        .or(file_cfg.uploads.gc_interval_secs)
        .unwrap_or(3600);

        let upload_gc_max_age_secs = env_u64_opt(&[
            "REGISTRY__UPLOADS__GC_MAX_AGE_SECS",
            "UPLOAD_GC_MAX_AGE_SECS",
        ])?
        .or(file_cfg.uploads.gc_max_age_secs)
        .unwrap_or(24 * 3600);

        let blob_gc_finalize_grace_secs = env_u64_opt(&[
            "REGISTRY__BLOB_GC__FINALIZE_GRACE_SECS",
            "BLOB_GC_FINALIZE_GRACE_SECS",
        ])?
        .or(file_cfg.blob_gc.finalize_grace_secs)
        .unwrap_or(72 * 3600);

        // Online blob GC safety toggles + defaults.
        // Defaults are conservative and match docs/blob-gc-online.md.
        let blob_gc_enabled = env_bool_opt(&["REGISTRY__BLOB_GC__ENABLED", "BLOB_GC_ENABLED"])?
            .or(file_cfg.blob_gc.enabled)
            .unwrap_or(false);
        let blob_gc_enable_delete =
            env_bool_opt(&["REGISTRY__BLOB_GC__ENABLE_DELETE", "BLOB_GC_ENABLE_DELETE"])?
                .or(file_cfg.blob_gc.enable_delete)
                .unwrap_or(false);
        let blob_gc_default_min_age_secs = env_u64_opt(&[
            "REGISTRY__BLOB_GC__DEFAULT_MIN_AGE_SECS",
            "BLOB_GC_DEFAULT_MIN_AGE_SECS",
        ])?
        .or(file_cfg.blob_gc.default_min_age_secs)
        .unwrap_or(7 * 24 * 3600);
        let blob_gc_default_quarantine_delay_secs = env_u64_opt(&[
            "REGISTRY__BLOB_GC__DEFAULT_QUARANTINE_DELAY_SECS",
            "BLOB_GC_DEFAULT_QUARANTINE_DELAY_SECS",
        ])?
        .or(file_cfg.blob_gc.default_quarantine_delay_secs)
        .unwrap_or(24 * 3600);

        let blob_gc_default_max_blobs = env_usize_opt(&[
            "REGISTRY__BLOB_GC__DEFAULT_MAX_BLOBS",
            "BLOB_GC_DEFAULT_MAX_BLOBS",
        ])?
        .or(file_cfg.blob_gc.default_max_blobs)
        .unwrap_or(1000);
        let blob_gc_default_max_bytes = env_u64_opt(&[
            "REGISTRY__BLOB_GC__DEFAULT_MAX_BYTES",
            "BLOB_GC_DEFAULT_MAX_BYTES",
        ])?
        .or(file_cfg.blob_gc.default_max_bytes)
        .unwrap_or(u64::MAX);
        let blob_gc_default_max_seconds = env_u64_opt(&[
            "REGISTRY__BLOB_GC__DEFAULT_MAX_SECONDS",
            "BLOB_GC_DEFAULT_MAX_SECONDS",
        ])?
        .or(file_cfg.blob_gc.default_max_seconds)
        .unwrap_or(60);

        let blob_gc_schedule_enabled = env_bool_opt(&[
            "REGISTRY__BLOB_GC__SCHEDULE_ENABLED",
            "BLOB_GC_SCHEDULE_ENABLED",
        ])?
        .or(file_cfg.blob_gc.schedule_enabled)
        .unwrap_or(false);

        let blob_gc_schedule_interval_secs = env_u64_opt(&[
            "REGISTRY__BLOB_GC__SCHEDULE_INTERVAL_SECS",
            "BLOB_GC_SCHEDULE_INTERVAL_SECS",
        ])?
        .or(file_cfg.blob_gc.schedule_interval_secs)
        .unwrap_or(7 * 24 * 3600);

        let max_upload_bytes =
            env_u64_opt(&["REGISTRY__LIMITS__MAX_UPLOAD_BYTES", "MAX_UPLOAD_BYTES"])?
                .or(file_cfg.limits.max_upload_bytes)
                .unwrap_or(0);

        let max_request_body_bytes = env_usize_opt(&[
            "REGISTRY__LIMITS__MAX_REQUEST_BODY_BYTES",
            "MAX_REQUEST_BODY_BYTES",
        ])?
        .or(file_cfg.limits.max_request_body_bytes)
        .unwrap_or(32 * 1024 * 1024);

        let upload_chunk_min_bytes = env_usize_opt(&[
            "REGISTRY__LIMITS__UPLOAD_CHUNK_MIN_BYTES",
            "UPLOAD_CHUNK_MIN_BYTES",
        ])?
        .or(file_cfg.limits.upload_chunk_min_bytes);

        let max_concurrent_buffered_requests = env_usize_opt(&[
            "REGISTRY__LIMITS__MAX_CONCURRENT_BUFFERED_REQUESTS",
            "MAX_CONCURRENT_BUFFERED_REQUESTS",
        ])?
        .or(file_cfg.limits.max_concurrent_buffered_requests)
        .unwrap_or(default_concurrent_buffered)
        .max(1);

        let max_concurrent_requests = env_usize_opt(&[
            "REGISTRY__LIMITS__MAX_CONCURRENT_REQUESTS",
            "MAX_CONCURRENT_REQUESTS",
        ])?
        .or(file_cfg.limits.max_concurrent_requests)
        .unwrap_or(default_concurrent_requests)
        .max(1);

        let max_concurrent_upload_requests = env_usize_opt(&[
            "REGISTRY__LIMITS__MAX_CONCURRENT_UPLOAD_REQUESTS",
            "MAX_CONCURRENT_UPLOAD_REQUESTS",
        ])?
        .or(file_cfg.limits.max_concurrent_upload_requests)
        // Uploads are long-lived and can easily exhaust file descriptors when clients retry
        // behind proxies; keep the default bounded according to profile.
        .unwrap_or(max_concurrent_requests.min(default_concurrent_uploads))
        .max(1);

        let request_timeout_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__REQUEST_TIMEOUT_SECS",
            "REQUEST_TIMEOUT_SECS",
        ])?
        .or(file_cfg.timeouts.request_timeout_secs)
        .unwrap_or(if best_practice { 60 } else { 300 });

        let upload_request_timeout_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__UPLOAD_REQUEST_TIMEOUT_SECS",
            "UPLOAD_REQUEST_TIMEOUT_SECS",
        ])?
        .or(file_cfg.timeouts.upload_request_timeout_secs)
        .unwrap_or(0);

        let upload_chunk_idle_timeout_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__UPLOAD_CHUNK_IDLE_TIMEOUT_SECS",
            "UPLOAD_CHUNK_IDLE_TIMEOUT_SECS",
        ])?
        .or(file_cfg.timeouts.upload_chunk_idle_timeout_secs)
        .unwrap_or(60);

        let upload_rate_window_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__UPLOAD_RATE_WINDOW_SECS",
            "UPLOAD_RATE_WINDOW_SECS",
        ])?
        .or(file_cfg.timeouts.upload_rate_window_secs)
        .unwrap_or(10);

        let upload_rate_grace_period_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__UPLOAD_RATE_GRACE_PERIOD_SECS",
            "UPLOAD_RATE_GRACE_PERIOD_SECS",
        ])?
        .or(file_cfg.timeouts.upload_rate_grace_period_secs)
        .unwrap_or(15);

        let min_upload_bytes_per_sec = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__MIN_UPLOAD_BYTES_PER_SEC",
            "MIN_UPLOAD_BYTES_PER_SEC",
        ])?
        .or(file_cfg.timeouts.min_upload_bytes_per_sec)
        .unwrap_or(32768);

        let header_read_timeout_secs = env_u64_opt(&[
            "REGISTRY__TIMEOUTS__HEADER_READ_TIMEOUT_SECS",
            "HEADER_READ_TIMEOUT_SECS",
        ])?
        .or(file_cfg.timeouts.header_read_timeout_secs)
        .unwrap_or(10);

        let slow_connection_policy_str = env_str_opt(&[
            "REGISTRY__TIMEOUTS__SLOW_CONNECTION_POLICY",
            "SLOW_CONNECTION_POLICY",
        ])
        .or_else(|| file_cfg.timeouts.slow_connection_policy.clone());

        let slow_connection_policy = match slow_connection_policy_str
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("audit_only") | Some("audit") => SlowConnectionPolicy::AuditOnly,
            Some("disabled") | Some("disable") | Some("off") => SlowConnectionPolicy::Disabled,
            _ => SlowConnectionPolicy::Enforce,
        };

        let max_connections_per_ip = env_u64_opt(&[
            "REGISTRY__LIMITS__MAX_CONNECTIONS_PER_IP",
            "MAX_CONNECTIONS_PER_IP",
        ])?
        .map(|v| v as usize)
        .or(file_cfg.limits.max_connections_per_ip)
        .unwrap_or(50);

        let trusted_bypass_cidrs = parse_cidrs_opt(
            env_str_any(&[
                "REGISTRY__LIMITS__TRUSTED_BYPASS_CIDRS",
                "TRUSTED_BYPASS_CIDRS",
            ]),
            file_cfg.limits.trusted_bypass_cidrs.clone(),
        )?;

        let trusted_proxies = parse_cidrs_opt(
            env_str_any(&["REGISTRY__LIMITS__TRUSTED_PROXIES", "TRUSTED_PROXIES"]),
            file_cfg.limits.trusted_proxies.clone(),
        )?;

        let disallow_monolithic_uploads = env_bool_opt(&[
            "REGISTRY__UPLOADS__DISALLOW_MONOLITHIC_UPLOADS",
            "DISALLOW_MONOLITHIC_UPLOADS",
        ])?
        .or(file_cfg.uploads.disallow_monolithic_uploads)
        .unwrap_or(best_practice);

        let uploads_abort_on_error =
            env_bool_opt(&["REGISTRY__UPLOADS__ABORT_ON_ERROR", "UPLOAD_ABORT_ON_ERROR"])?
                .or(file_cfg.uploads.abort_on_error)
                .unwrap_or(false);
        let uploads_abort_on_digest_mismatch = env_bool_opt(&[
            "REGISTRY__UPLOADS__ABORT_ON_DIGEST_MISMATCH",
            "UPLOAD_ABORT_ON_DIGEST_MISMATCH",
        ])?
        .or(file_cfg.uploads.abort_on_digest_mismatch)
        .unwrap_or(false);

        let upload_policy = UploadPolicyConfig {
            abort_on_error: uploads_abort_on_error,
            abort_on_digest_mismatch: uploads_abort_on_digest_mismatch,
            repo_rules: file_cfg
                .uploads
                .repos
                .iter()
                .map(|r| UploadRepoPolicyRule {
                    match_pattern: r.match_pattern.clone(),
                    abort_on_error: r.abort_on_error,
                    abort_on_digest_mismatch: r.abort_on_digest_mismatch,
                })
                .collect(),
        };

        let catalog_requires_auth =
            env_bool_opt(&["REGISTRY__CATALOG__REQUIRES_AUTH", "CATALOG_REQUIRES_AUTH"])?
                .or(file_cfg.catalog.requires_auth)
                .unwrap_or(best_practice);

        let public_url = env_str_opt(&["REGISTRY__SERVER__PUBLIC_URL", "PUBLIC_URL"])
            .or_else(|| file_cfg.server.public_url.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let token_service = env_str_opt(&["REGISTRY__TOKEN__SERVICE", "TOKEN_SERVICE"])
            .or_else(|| file_cfg.token.service.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "naust".to_string());

        let env_token_signing_key =
            env_str_opt(&["REGISTRY__TOKEN__SIGNING_KEY", "TOKEN_SIGNING_KEY"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

        let raw_file_signing_keys_count = file_cfg.token.signing_keys.len();

        let file_signing_keys = file_cfg
            .token
            .signing_keys
            .iter()
            .map(|k| crate::security::TokenSigningKey::new(k.kid.trim(), k.key.trim()))
            .filter(|k| !k.kid.is_empty() && !k.key.expose_secret().is_empty())
            .collect::<Vec<_>>();

        if raw_file_signing_keys_count > 0 && file_signing_keys.is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "token.signing_keys",
                message: "present but contains no valid entries (each entry requires non-empty kid and key)".into(),
            });
        }
        if raw_file_signing_keys_count > file_signing_keys.len() {
            eprintln!(
                "Warning: token.signing_keys contains {} invalid entries (missing/empty kid or key); ignoring them",
                raw_file_signing_keys_count - file_signing_keys.len()
            );
        }

        let allow_ephemeral_token_signing_key = env_bool_opt(&[
            "REGISTRY__TOKEN__ALLOW_EPHEMERAL_SIGNING_KEY",
            "TOKEN_ALLOW_EPHEMERAL_SIGNING_KEY",
        ])?
        .or(file_cfg.token.allow_ephemeral_signing_key)
        .unwrap_or(false);

        let mut token_signing_key_ephemeral = false;
        let (token_signing_key, token_signing_keys) = if !file_signing_keys.is_empty() {
            if env_token_signing_key.is_some() {
                eprintln!(
                    "Warning: TOKEN_SIGNING_KEY is set but token.signing_keys is present; ignoring env TOKEN_SIGNING_KEY"
                );
            }

            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for k in &file_signing_keys {
                if !seen.insert(k.kid.clone()) {
                    return Err(ConfigError::InvalidValue {
                        field: "token.signing_keys",
                        message: format!("contains duplicate kid='{}'", k.kid),
                    });
                }
            }

            (file_signing_keys[0].key.clone(), file_signing_keys)
        } else {
            let token_signing_key = match env_token_signing_key
                .or_else(|| file_cfg.token.signing_key.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(k) => k,
                None => {
                    if best_practice {
                        return Err(ConfigError::MissingRequired {
                            field: "token.signing_key (required in best_practice profile)",
                        });
                    }
                    token_signing_key_ephemeral = true;
                    eprintln!(
                        "Warning: no token signing key configured; generated an ephemeral key. serve and check-config refuse it unless token.allow_ephemeral_signing_key is true"
                    );
                    uuid::Uuid::new_v4().to_string()
                }
            };

            let token_signing_key = naust_auth::SecretString::new(token_signing_key);
            let token_signing_keys = vec![crate::security::TokenSigningKey {
                kid: "default".to_string(),
                key: token_signing_key.clone(),
            }];

            (token_signing_key, token_signing_keys)
        };

        let token_rate_limit_rpm =
            env_u64_opt(&["REGISTRY__TOKEN__RATE_LIMIT_RPM", "TOKEN_RATE_LIMIT_RPM"])?
                .map(|v| v.min(u32::MAX as u64) as u32)
                .or(file_cfg.token.rate_limit_rpm)
                .unwrap_or(1200);
        let token_rate_limit_window_secs = env_u64_opt(&[
            "REGISTRY__TOKEN__RATE_LIMIT_WINDOW_SECS",
            "TOKEN_RATE_LIMIT_WINDOW_SECS",
        ])?
        .or(file_cfg.token.rate_limit_window_secs)
        .unwrap_or(60);

        let token_ttl_secs = env_u64_opt(&["REGISTRY__TOKEN__TTL_SECS", "TOKEN_TTL_SECS"])?
            .or(file_cfg.token.ttl_secs)
            .unwrap_or(600);

        let robots = resolve_robots_config(&file_cfg)?;

        let users = resolve_users_config(&file_cfg)?;
        let oidc = resolve_oidc_config(&file_cfg)?;
        let config_paths_owned = config_paths.to_vec();

        let proxy_enabled = env_bool_opt(&["REGISTRY__PROXY__ENABLED", "PROXY_ENABLED"])?
            .or(file_cfg.proxy.enabled)
            .unwrap_or(false);

        let proxy_mode_raw =
            env_str_opt(&["REGISTRY__PROXY__MODE", "PROXY_MODE"]).or(file_cfg.proxy.mode.clone());
        let proxy_mode = match proxy_mode_raw
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("any") => ProxyMode::Any,
            _ => ProxyMode::Allowlist,
        };

        let upstream_base_url = env_str_opt(&[
            "REGISTRY__PROXY__UPSTREAM__BASE_URL",
            "PROXY_UPSTREAM_BASE_URL",
        ])
        .or_else(|| file_cfg.proxy.upstream.base_url.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

        let upstream_username = env_str_opt(&[
            "REGISTRY__PROXY__UPSTREAM__USERNAME",
            "PROXY_UPSTREAM_USERNAME",
        ])
        .or_else(|| file_cfg.proxy.upstream.username.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
        let upstream_password = env_str_opt(&[
            "REGISTRY__PROXY__UPSTREAM__PASSWORD",
            "PROXY_UPSTREAM_PASSWORD",
        ])
        .or_else(|| file_cfg.proxy.upstream.password.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(naust_auth::SecretString::new);

        let allowed_upstream_hosts = env_str_opt(&[
            "REGISTRY__PROXY__SAFETY__ALLOWED_UPSTREAM_HOSTS",
            "PROXY_ALLOWED_UPSTREAM_HOSTS",
        ])
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| file_cfg.proxy.safety.allowed_upstream_hosts.clone())
        .unwrap_or_default();

        let token_realm_hosts = normalize_host_list(
            env_str_opt(&[
                "REGISTRY__PROXY__SAFETY__TOKEN_REALM_HOSTS",
                "PROXY_TOKEN_REALM_HOSTS",
            ])
            .map(|s| {
                s.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .or_else(|| file_cfg.proxy.safety.token_realm_hosts.clone())
            .unwrap_or_default(),
        );

        let allowed_repo_prefixes_raw = env_str_opt(&[
            "REGISTRY__PROXY__SAFETY__ALLOWED_REPO_PREFIXES",
            "PROXY_ALLOWED_REPO_PREFIXES",
        ])
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| file_cfg.proxy.safety.allowed_repo_prefixes.clone())
        .unwrap_or_default();

        let mut allowed_repo_prefixes = Vec::new();
        for p in allowed_repo_prefixes_raw {
            let prefix = crate::proxy::ProxyAllowedPrefix::parse(&p).map_err(|e| {
                ConfigError::InvalidValue {
                    field: "proxy.safety.allowed_repo_prefixes",
                    message: format!("invalid allowed_repo_prefix '{p}': {e}"),
                }
            })?;
            allowed_repo_prefixes.push(prefix);
        }

        let block_private_networks = env_bool_opt(&[
            "REGISTRY__PROXY__SAFETY__BLOCK_PRIVATE_NETWORKS",
            "PROXY_BLOCK_PRIVATE_NETWORKS",
        ])?
        .or(file_cfg.proxy.safety.block_private_networks)
        .unwrap_or(true);

        let redirect_policy = env_str_opt(&[
            "REGISTRY__PROXY__SAFETY__REDIRECT_POLICY",
            "PROXY_REDIRECT_POLICY",
        ])
        .and_then(|s| s.parse::<RedirectPolicy>().ok())
        .or(file_cfg.proxy.safety.redirect_policy)
        .unwrap_or_default();

        let max_concurrent_upstream = env_usize_opt(&[
            "REGISTRY__PROXY__SAFETY__MAX_CONCURRENT_UPSTREAM",
            "PROXY_MAX_CONCURRENT_UPSTREAM",
        ])?
        .or(file_cfg.proxy.safety.max_concurrent_upstream)
        .unwrap_or(16);

        let cache_fs_root =
            env_str_opt(&["REGISTRY__PROXY__CACHE__FS_ROOT", "PROXY_CACHE_FS_ROOT"])
                .or_else(|| file_cfg.proxy.cache.fs_root.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    if storage_backend == StorageBackend::Filesystem {
                        Some(fs_root.join("cache"))
                    } else {
                        None
                    }
                });

        let cache_s3_prefix =
            env_str_opt(&["REGISTRY__PROXY__CACHE__S3_PREFIX", "PROXY_CACHE_S3_PREFIX"])
                .or_else(|| file_cfg.proxy.cache.s3_prefix.clone())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if storage_backend == StorageBackend::S3 {
                        Some(format!("{}/cache", s3_prefix.trim_end_matches('/')))
                    } else {
                        None
                    }
                });

        let index_path = env_str_opt(&["REGISTRY__PROXY__CACHE__INDEX_PATH", "PROXY_INDEX_PATH"])
            .or_else(|| file_cfg.proxy.cache.index_path.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| cache_fs_root.as_ref().map(|p| p.join("proxy-index")))
            .unwrap_or_else(|| PathBuf::from("./data/cache/proxy-index"));

        let max_cache_bytes = env_u64_opt(&[
            "REGISTRY__PROXY__CACHE__MAX_CACHE_BYTES",
            "PROXY_MAX_CACHE_BYTES",
        ])?
        .or(file_cfg.proxy.cache.max_cache_bytes);

        let gc_interval_secs = env_u64_opt(&[
            "REGISTRY__PROXY__CACHE__GC_INTERVAL_SECS",
            "PROXY_GC_INTERVAL_SECS",
        ])?
        .or(file_cfg.proxy.cache.gc_interval_secs)
        .unwrap_or(3600);

        let scrub_enabled = env_bool_opt(&[
            "REGISTRY__PROXY__CACHE__SCRUB_ENABLED",
            "PROXY_SCRUB_ENABLED",
        ])?
        .or(file_cfg.proxy.cache.scrub_enabled)
        .unwrap_or(false);

        let scrub_interval_secs = env_u64_opt(&[
            "REGISTRY__PROXY__CACHE__SCRUB_INTERVAL_SECS",
            "PROXY_SCRUB_INTERVAL_SECS",
        ])?
        .or(file_cfg.proxy.cache.scrub_interval_secs)
        .unwrap_or(3600)
        .max(1);

        let scrub_max_files_per_run = env_usize_opt(&[
            "REGISTRY__PROXY__CACHE__SCRUB_MAX_FILES_PER_RUN",
            "PROXY_SCRUB_MAX_FILES_PER_RUN",
        ])?
        .or(file_cfg.proxy.cache.scrub_max_files_per_run)
        .unwrap_or(2000)
        .max(1);

        let mut repo_rules = Vec::new();
        for r in &file_cfg.proxy.repos {
            let tag_policy = match r.tag_policy {
                FileTagPolicy::DigestOnly => TagPolicy::DigestOnly,
                FileTagPolicy::TtlSeconds(s) => TagPolicy::TtlSeconds(s),
                FileTagPolicy::AlwaysRevalidate => TagPolicy::AlwaysRevalidate,
            };
            let eviction_policy = match &r.eviction {
                FileEvictionPolicy::Default => EvictionPolicy::Default,
                FileEvictionPolicy::KeepTags { tags } => EvictionPolicy::KeepTags(tags.clone()),
                FileEvictionPolicy::KeepLatestCachedSemver {
                    tag_regex,
                    allow_prerelease,
                } => EvictionPolicy::KeepLatestCachedSemver {
                    tag_regex: tag_regex.clone(),
                    allow_prerelease: allow_prerelease.unwrap_or(false),
                },
            };
            let match_pattern =
                crate::proxy::ProxyRepoPattern::parse(&r.match_pattern).map_err(|e| {
                    ConfigError::InvalidValue {
                        field: "proxy.repos.match_pattern",
                        message: format!(
                            "invalid proxy repo match_pattern '{}': {e}",
                            r.match_pattern
                        ),
                    }
                })?;
            let upstream_repo = match &r.upstream_repo {
                Some(s) if !s.trim().is_empty() => {
                    let canon = CanonicalRepoName::parse(s.trim()).map_err(|e| {
                        ConfigError::InvalidValue {
                            field: "proxy.repos.upstream_repo",
                            message: format!("invalid upstream_repo '{s}': {e}"),
                        }
                    })?;
                    Some(canon)
                }
                _ => None,
            };
            repo_rules.push(ProxyRepoRule {
                match_pattern,
                upstream_repo,
                tag_policy,
                eviction_policy,
            });
        }

        let routing_proxy_hosts_raw = env_str_opt(&[
            "REGISTRY__PROXY__ROUTING__PROXY_HOSTS",
            "PROXY_ROUTING_PROXY_HOSTS",
        ])
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| file_cfg.proxy.routing.proxy_hosts.clone())
        .unwrap_or_default();

        let mut routing_proxy_hosts = Vec::new();
        for h in routing_proxy_hosts_raw {
            let pat = crate::proxy::ProxyHostPattern::parse(&h).map_err(|e| {
                ConfigError::InvalidValue {
                    field: "proxy.routing.proxy_hosts",
                    message: format!("invalid host pattern '{h}': {e}"),
                }
            })?;
            routing_proxy_hosts.push(pat);
        }

        let routing_trust_x_forwarded_host = env_bool_opt(&[
            "REGISTRY__PROXY__ROUTING__TRUST_X_FORWARDED_HOST",
            "PROXY_ROUTING_TRUST_X_FORWARDED_HOST",
        ])?
        .or(file_cfg.proxy.routing.trust_x_forwarded_host)
        .unwrap_or(false);

        let upstreams = resolve_proxy_upstreams(
            &storage_backend,
            &fs_root,
            &s3_prefix,
            routing_trust_x_forwarded_host,
            &file_cfg.proxy.safety,
            &file_cfg.proxy.upstreams,
        )?;

        if proxy_enabled {
            // Either single-upstream mode (proxy.upstream.*) or multi-upstream mode (proxy.upstreams).
            if upstream_base_url.is_none() && upstreams.is_empty() {
                return Err(ConfigError::MissingRequired {
                    field: "proxy.upstream.base_url (or PROXY_UPSTREAM_BASE_URL) OR proxy.upstreams[]",
                });
            }
            // In single-upstream mode, keep the existing requirement.
            if upstreams.is_empty() && max_cache_bytes.is_none() {
                return Err(ConfigError::MissingRequired {
                    field: "proxy.cache.max_cache_bytes (or PROXY_MAX_CACHE_BYTES)",
                });
            }
        }

        let proxy = ProxyConfig {
            enabled: proxy_enabled,
            mode: proxy_mode,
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
            gc_interval_secs,
            scrub_enabled,
            scrub_interval_secs,
            scrub_max_files_per_run,
            max_cache_bytes,
            repo_rules,
            upstreams,
            routing_proxy_hosts,
            routing_trust_x_forwarded_host,
        };

        if storage_backend == StorageBackend::S3 {
            if s3_lease_renewal_interval_secs >= s3_lease_duration_secs {
                return Err(ConfigError::InvalidValue {
                    field: "uploads.s3.lease_renewal_interval_secs",
                    message: format!(
                        "lease_renewal_interval_secs ({s3_lease_renewal_interval_secs}) must be strictly less than lease_duration_secs ({s3_lease_duration_secs})"
                    ),
                });
            }
            if s3_max_retry_attempts == 0 {
                return Err(ConfigError::InvalidValue {
                    field: "uploads.s3.max_retry_attempts",
                    message: "max_retry_attempts must be at least 1".into(),
                });
            }
            if blob_gc_enabled
                && blob_gc_enable_delete
                && ref_index_enabled
                && !s3_single_instance_mode
            {
                return Err(ConfigError::Conflict {
                    message: "Unsafe S3 online GC topology: destructive online GC (blob_gc.enable_delete = true) with S3 storage backend and a process-local redb index is unsafe in multi-instance topologies. You must explicitly configure 'storage.s3.single_instance_mode = true' (or env 'S3_SINGLE_INSTANCE_MODE=1') to affirm that only a single registry instance operates against this S3 namespace, or disable destructive online GC.".into(),
                });
            }
            if admin_api_auth_management_enabled && !s3_single_instance_mode {
                return Err(ConfigError::Conflict {
                    message: "Unsafe S3 auth management topology: admin_api.auth_management_enabled = true uses a local managed TOML file and requires storage.s3.single_instance_mode = true (or env S3_SINGLE_INSTANCE_MODE=1).".into(),
                });
            }
            if admin_api_proxy_management_enabled && !s3_single_instance_mode {
                return Err(ConfigError::Conflict {
                    message: "Unsafe S3 proxy management topology: admin_api.proxy_management_enabled = true uses a local managed TOML file and requires storage.s3.single_instance_mode = true (or env S3_SINGLE_INSTANCE_MODE=1).".into(),
                });
            }
            if admin_api_project_management_enabled && !s3_single_instance_mode {
                return Err(ConfigError::Conflict {
                    message: "Unsafe S3 project management topology: admin_api.project_management_enabled = true uses a local managed TOML file and requires storage.s3.single_instance_mode = true (or env S3_SINGLE_INSTANCE_MODE=1).".into(),
                });
            }
        }

        if (admin_api_immutability_enabled
            || admin_api_retention_enabled
            || admin_api_storage_quotas_enabled)
            && !admin_api_project_management_enabled
        {
            return Err(ConfigError::Conflict {
                message: "Project lifecycle features (immutability_enabled, retention_enabled, storage_quotas_enabled) require admin_api.project_management_enabled = true.".into(),
            });
        }

        if upload_receipt_lifetime_secs < upload_gc_max_age_secs {
            return Err(ConfigError::InvalidValue {
                field: "uploads.receipt_lifetime_secs",
                message: format!(
                    "receipt_lifetime_secs ({upload_receipt_lifetime_secs}) must be >= upload_gc_max_age_secs ({upload_gc_max_age_secs})"
                ),
            });
        }

        let tls_reload_poll_secs = env_u64_opt(&[
            "REGISTRY__SERVER__TLS__RELOAD_POLL_SECS",
            "TLS_RELOAD_POLL_SECS",
        ])?
        .or(file_cfg.server.tls.reload_poll_secs)
        .unwrap_or(300);

        let audit_log_enabled =
            env_bool_opt(&["REGISTRY__AUDIT_LOG__ENABLED", "AUDIT_LOG_ENABLED"])?
                .or(file_cfg.audit_log.enabled)
                .unwrap_or(false);
        let audit_log_path = env_str_opt(&["REGISTRY__AUDIT_LOG__PATH", "AUDIT_LOG_PATH"])
            .or_else(|| file_cfg.audit_log.path.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| fs_root.join("audit.redb"));
        let audit_log_max_events =
            env_u64_opt(&["REGISTRY__AUDIT_LOG__MAX_EVENTS", "AUDIT_LOG_MAX_EVENTS"])?
                .or(file_cfg.audit_log.max_events)
                .unwrap_or(100_000);
        let audit_log_retention_days = env_u64_opt(&[
            "REGISTRY__AUDIT_LOG__RETENTION_DAYS",
            "AUDIT_LOG_RETENTION_DAYS",
        ])?
        .or(file_cfg.audit_log.retention_days)
        .unwrap_or(90);
        let audit_log_max_bytes =
            env_u64_opt(&["REGISTRY__AUDIT_LOG__MAX_BYTES", "AUDIT_LOG_MAX_BYTES"])?
                .or(file_cfg.audit_log.max_bytes)
                .or(Some(64 * 1024 * 1024));
        let audit_log_channel_capacity = env_usize_opt(&[
            "REGISTRY__AUDIT_LOG__CHANNEL_CAPACITY",
            "AUDIT_LOG_CHANNEL_CAPACITY",
        ])?
        .or(file_cfg.audit_log.channel_capacity)
        .unwrap_or(4096);
        let audit_log_trust_proxy_headers = env_bool_opt(&[
            "REGISTRY__AUDIT_LOG__TRUST_PROXY_HEADERS",
            "AUDIT_LOG_TRUST_PROXY_HEADERS",
        ])?
        .or(file_cfg.audit_log.trust_proxy_headers)
        .unwrap_or(false);

        if audit_log_enabled {
            if audit_log_path.as_os_str().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "audit_log.path",
                    message: "must not be empty when audit_log.enabled = true".into(),
                });
            }
            if audit_log_max_events == 0 {
                return Err(ConfigError::InvalidValue {
                    field: "audit_log.max_events",
                    message: "must be >= 1".into(),
                });
            }
            if audit_log_retention_days == 0 {
                return Err(ConfigError::InvalidValue {
                    field: "audit_log.retention_days",
                    message: "must be >= 1".into(),
                });
            }
            if let Some(mb) = audit_log_max_bytes
                && mb < 1_048_576
            {
                return Err(ConfigError::InvalidValue {
                    field: "audit_log.max_bytes",
                    message: "must be >= 1048576 (1 MiB)".into(),
                });
            }
            if audit_log_channel_capacity == 0 {
                return Err(ConfigError::InvalidValue {
                    field: "audit_log.channel_capacity",
                    message: "must be >= 1".into(),
                });
            }
        }

        let audit_log = AuditLogConfig {
            enabled: audit_log_enabled,
            path: audit_log_path,
            max_events: audit_log_max_events,
            retention_days: audit_log_retention_days,
            max_bytes: audit_log_max_bytes,
            channel_capacity: audit_log_channel_capacity,
            trust_proxy_headers: audit_log_trust_proxy_headers,
        };

        Ok(Self {
            listen_addr,
            tls_cert_path,
            tls_key_path,
            tls_reload_poll_secs,
            tls_acme,
            push_username,
            push_password,
            push_allow_repos,
            push_actions,
            push_implies_delete,
            auth_strategy,
            anonymous_pull,
            private_name_prefixes,
            public_name_prefixes,
            admin_groups,
            star_grants_catalog,
            storage_backend,
            fs_root,
            fs_manifest_listing_max_entries,
            fs_manifest_listing_max_name_bytes,
            fs_tag_listing_max_entries,
            fs_tag_listing_max_name_bytes,
            fs_tag_listing_repo_probe_max_entries,
            fs_tag_listing_repo_probe_max_name_bytes,
            fs_tag_listing_max_payload_bytes,
            fs_gc_discovery_max_depth,

            fs_gc_discovery_max_dir_enumerations,
            fs_gc_discovery_max_total_discovery_entries,
            fs_gc_discovery_max_manifest_dirs,
            fs_gc_discovery_max_discovery_retained_path_bytes,
            fs_gc_discovery_intermediate_dir_max_entries,
            fs_gc_discovery_intermediate_dir_max_name_bytes,
            fs_gc_discovery_max_terminal_dir_enumerations,
            fs_gc_discovery_terminal_dir_max_entries,
            fs_gc_discovery_terminal_dir_max_name_bytes,
            fs_gc_discovery_max_total_manifest_entries,
            fs_gc_discovery_max_manifests_read,
            fs_gc_discovery_max_total_references,
            fs_gc_discovery_max_retained_logical_bytes,
            fs_gc_discovery_max_manifest_payload_bytes,
            s3_endpoint,
            s3_region,
            s3_bucket,
            s3_prefix,
            s3_single_instance_mode,
            s3_lease_duration_secs,
            s3_lease_renewal_interval_secs,
            s3_max_retry_attempts,
            s3_legacy_multipart_cleanup_policy,
            s3_part_size_bytes,
            upload_receipt_lifetime_secs,
            gc_pin_duration_secs,

            ref_index: RefIndexConfig {
                enabled: ref_index_enabled,
                path: ref_index_path,
                rebuild_on_start: ref_index_rebuild_on_start,
                auto_rebuild_on_corruption: ref_index_auto_rebuild_on_corruption,
            },
            allow_tag_overwrite,
            automatic_crossmount,
            upload_gc_enabled,
            upload_gc_interval_secs,
            upload_gc_max_age_secs,
            blob_gc_finalize_grace_secs,
            blob_gc_enabled,
            blob_gc_enable_delete,
            blob_gc_default_min_age_secs,
            blob_gc_default_quarantine_delay_secs,
            blob_gc_default_max_blobs,
            blob_gc_default_max_bytes,
            blob_gc_default_max_seconds,
            blob_gc_schedule_enabled,
            blob_gc_schedule_interval_secs,
            admin_api: AdminApiConfig {
                enabled: admin_api_enabled,
                username: admin_api_username,
                password: admin_api_password,
                auth_management_enabled: admin_api_auth_management_enabled,
                auth_state_path: admin_api_auth_state_path,
                proxy_management_enabled: admin_api_proxy_management_enabled,
                proxy_state_path: admin_api_proxy_state_path,
                project_management_enabled: admin_api_project_management_enabled,
                project_state_path: admin_api_project_state_path,
                immutability_enabled: admin_api_immutability_enabled,
                retention_enabled: admin_api_retention_enabled,
                storage_quotas_enabled: admin_api_storage_quotas_enabled,
            },
            resource_profile,
            memory_budget_bytes,
            max_upload_bytes,
            max_request_body_bytes,
            upload_chunk_min_bytes,
            max_concurrent_buffered_requests,
            max_concurrent_requests,
            max_concurrent_upload_requests,
            request_timeout_secs,
            upload_request_timeout_secs,
            upload_chunk_idle_timeout_secs,
            upload_rate_window_secs,
            upload_rate_grace_period_secs,
            min_upload_bytes_per_sec,
            header_read_timeout_secs,
            slow_connection_policy,

            max_connections_per_ip,
            trusted_bypass_cidrs,
            trusted_proxies,

            disallow_monolithic_uploads,
            upload_policy,
            catalog_requires_auth,
            public_url,
            token_service,
            token_signing_key,
            token_signing_keys,
            token_signing_key_ephemeral,
            allow_ephemeral_token_signing_key,
            token_ttl_secs,
            token_rate_limit_rpm,
            token_rate_limit_window_secs,

            robots,
            users,
            oidc,
            config_paths: config_paths_owned,

            proxy,
            audit_log,
        })
    }

    pub fn resolved_upload_policy_for_repo(&self, repo: &str) -> ResolvedUploadPolicy {
        for rule in &self.upload_policy.repo_rules {
            if crate::glob::wildcard_match(&rule.match_pattern, repo) {
                return ResolvedUploadPolicy {
                    abort_on_error: rule
                        .abort_on_error
                        .unwrap_or(self.upload_policy.abort_on_error),
                    abort_on_digest_mismatch: rule
                        .abort_on_digest_mismatch
                        .unwrap_or(self.upload_policy.abort_on_digest_mismatch),
                };
            }
        }
        ResolvedUploadPolicy {
            abort_on_error: self.upload_policy.abort_on_error,
            abort_on_digest_mismatch: self.upload_policy.abort_on_digest_mismatch,
        }
    }
    /// `serve` and `check-config` refuse a generated signing key unless the
    /// operator opted in (ADR-014).
    pub fn ensure_server_token_key(&self) -> Result<(), ConfigError> {
        if self.token_signing_key_ephemeral && !self.allow_ephemeral_token_signing_key {
            Err(ConfigError::MissingRequired {
                field: "token.signing_key (set token.signing_key or token.signing_keys; token.allow_ephemeral_signing_key is for local development only)",
            })
        } else if self.token_signing_keys.is_empty()
            || self.token_signing_key.expose_secret().is_empty()
        {
            Err(ConfigError::MissingRequired {
                field: "token.signing_key",
            })
        } else {
            Ok(())
        }
    }

    pub fn auth_configured(&self) -> bool {
        !self.anonymous_pull
            || (self.push_username.is_some() && self.push_password.is_some())
            || (self.robots.enabled && !self.robots.accounts.is_empty())
            || (self.users.enabled && !self.users.accounts.is_empty())
    }

    /// KI-17 (resolved) / ADR-014: the private-name override is explicit
    /// configuration (`auth.private_name_prefixes`), matched on a path boundary.
    /// Angle-bracket/encoding smells stay hardcoded — they indicate injection
    /// attempts, not naming policy.
    pub fn is_repo_private(&self, repo: &str) -> bool {
        naust_auth::AuthConfig::is_repo_private_with_prefixes(
            self.anonymous_pull,
            &self.private_name_prefixes,
            repo,
        )
    }
}
