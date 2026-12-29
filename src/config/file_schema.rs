use serde::Deserialize;
use std::net::SocketAddr;
use std::path::PathBuf;
use toml::Value;

use super::env::env_str_any;
use super::{ConfigError, RedirectPolicy};

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileConfig {
    #[serde(default)]
    pub(super) config: FileConfigMeta,
    #[serde(default)]
    pub(super) profile: FileProfile,
    #[serde(default)]
    pub(super) resources: FileResources,
    #[serde(default)]
    pub(super) server: FileServer,
    #[serde(default)]
    pub(super) auth: FileAuth,
    #[serde(default)]
    pub(super) token: FileToken,
    #[serde(default)]
    pub(super) storage: FileStorage,
    #[serde(default)]
    pub(super) features: FileFeatures,
    #[serde(default)]
    pub(super) uploads: FileUploads,
    #[serde(default)]
    pub(super) limits: FileLimits,
    #[serde(default)]
    pub(super) timeouts: FileTimeouts,
    #[serde(default)]
    pub(super) catalog: FileCatalog,

    #[serde(default)]
    pub(super) blob_gc: FileBlobGc,

    #[serde(default)]
    pub(super) admin_api: FileAdminApi,

    #[serde(default)]
    pub(super) audit_log: FileAuditLog,

    #[serde(default)]
    pub(super) proxy: FileProxy,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileBlobGc {
    #[serde(default)]
    pub(super) finalize_grace_secs: Option<u64>,

    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) enable_delete: Option<bool>,

    #[serde(default)]
    pub(super) default_min_age_secs: Option<u64>,

    #[serde(default)]
    pub(super) default_quarantine_delay_secs: Option<u64>,

    #[serde(default)]
    pub(super) default_max_blobs: Option<usize>,

    #[serde(default)]
    pub(super) default_max_bytes: Option<u64>,

    #[serde(default)]
    pub(super) default_max_seconds: Option<u64>,

    #[serde(default)]
    pub(super) schedule_enabled: Option<bool>,

    #[serde(default)]
    pub(super) schedule_interval_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileAdminApi {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) username: Option<String>,

    #[serde(default)]
    pub(super) password: Option<String>,

    #[serde(default)]
    pub(super) auth_management_enabled: Option<bool>,

    #[serde(default)]
    pub(super) auth_state_path: Option<String>,

    #[serde(default)]
    pub(super) proxy_management_enabled: Option<bool>,

    #[serde(default)]
    pub(super) proxy_state_path: Option<String>,

    #[serde(default)]
    pub(super) project_management_enabled: Option<bool>,

    #[serde(default)]
    pub(super) project_state_path: Option<String>,

    #[serde(default)]
    pub(super) immutability_enabled: Option<bool>,

    #[serde(default)]
    pub(super) retention_enabled: Option<bool>,

    #[serde(default)]
    pub(super) storage_quotas_enabled: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileAuditLog {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) path: Option<String>,

    #[serde(default)]
    pub(super) max_events: Option<u64>,

    #[serde(default)]
    pub(super) retention_days: Option<u64>,

    #[serde(default)]
    pub(super) max_bytes: Option<u64>,

    #[serde(default)]
    pub(super) channel_capacity: Option<usize>,

    #[serde(default)]
    pub(super) trust_proxy_headers: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileConfigMeta {
    // When enabled, fail fast if the TOML contains unknown keys (helps catch typos).
    #[serde(default)]
    pub(super) strict: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct LoadedFileConfig {
    pub(super) cfg: FileConfig,
    pub(super) ignored_paths: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxy {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) mode: Option<String>,

    #[serde(default)]
    pub(super) upstream: FileProxyUpstream,

    #[serde(default)]
    pub(super) safety: FileProxySafety,

    #[serde(default)]
    pub(super) cache: FileProxyCache,

    #[serde(default)]
    pub(super) routing: FileProxyRouting,

    #[serde(default)]
    pub(super) upstreams: Vec<FileProxyUpstreamRoute>,

    #[serde(default)]
    pub(super) repos: Vec<FileProxyRepoRule>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyUpstreamRoute {
    // Host patterns (minimal '*' glob).
    #[serde(default)]
    pub(super) hosts: Vec<String>,

    // Shorthand form (optional): allow flat keys in [[proxy.upstreams]] entries.
    // These are equivalent to the nested [proxy.upstreams.routing]/[proxy.upstreams.upstream]/[proxy.upstreams.cache] blocks.
    #[serde(default)]
    pub(super) trust_x_forwarded_host: Option<bool>,
    #[serde(default)]
    pub(super) base_url: Option<String>,
    #[serde(default)]
    pub(super) username: Option<String>,
    #[serde(default)]
    pub(super) password: Option<String>,
    #[serde(default)]
    pub(super) max_cache_bytes: Option<u64>,

    #[serde(default)]
    pub(super) routing: FileProxyUpstreamRouting,

    #[serde(default)]
    pub(super) upstream: FileProxyUpstream,

    #[serde(default)]
    pub(super) safety: FileProxySafety,

    #[serde(default)]
    pub(super) cache: FileProxyRouteCache,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyUpstreamRouting {
    #[serde(default)]
    pub(super) hosts: Option<Vec<String>>,
    #[serde(default)]
    pub(super) trust_x_forwarded_host: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyRouteCache {
    #[serde(default)]
    pub(super) index_path: Option<String>,
    #[serde(default)]
    pub(super) fs_root: Option<String>,
    #[serde(default)]
    pub(super) s3_prefix: Option<String>,
    #[serde(default)]
    pub(super) max_cache_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyUpstream {
    #[serde(default)]
    pub(super) base_url: Option<String>,

    #[serde(default)]
    pub(super) username: Option<String>,
    #[serde(default)]
    pub(super) password: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyRouting {
    #[serde(default)]
    pub(super) proxy_hosts: Option<Vec<String>>,
    #[serde(default)]
    pub(super) trust_x_forwarded_host: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxySafety {
    #[serde(default)]
    pub(super) allowed_upstream_hosts: Option<Vec<String>>,
    #[serde(default)]
    pub(super) token_realm_hosts: Option<Vec<String>>,
    #[serde(default)]
    pub(super) allowed_repo_prefixes: Option<Vec<String>>,
    #[serde(default)]
    pub(super) block_private_networks: Option<bool>,
    #[serde(default)]
    pub(super) redirect_policy: Option<RedirectPolicy>,
    #[serde(default)]
    pub(super) max_concurrent_upstream: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyCache {
    #[serde(default)]
    pub(super) index_path: Option<String>,
    #[serde(default)]
    pub(super) fs_root: Option<String>,
    #[serde(default)]
    pub(super) s3_prefix: Option<String>,
    #[serde(default)]
    pub(super) max_cache_bytes: Option<u64>,
    #[serde(default)]
    pub(super) gc_interval_secs: Option<u64>,

    #[serde(default)]
    pub(super) scrub_enabled: Option<bool>,
    #[serde(default)]
    pub(super) scrub_interval_secs: Option<u64>,
    #[serde(default)]
    pub(super) scrub_max_files_per_run: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProxyRepoRule {
    #[serde(rename = "match")]
    pub(super) match_pattern: String,

    #[serde(default)]
    pub(super) upstream_repo: Option<String>,

    #[serde(default)]
    pub(super) tag_policy: FileTagPolicy,

    #[serde(default)]
    pub(super) eviction: FileEvictionPolicy,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FileTagPolicy {
    #[default]
    DigestOnly,
    TtlSeconds(u64),
    AlwaysRevalidate,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum FileEvictionPolicy {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "keep_tags")]
    KeepTags { tags: Vec<String> },
    #[serde(rename = "keep_latest_cached_semver")]
    KeepLatestCachedSemver {
        #[serde(default)]
        tag_regex: Option<String>,
        #[serde(default)]
        allow_prerelease: Option<bool>,
    },
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileProfile {
    #[serde(default)]
    pub(super) name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileResources {
    #[serde(default)]
    pub(super) profile: Option<String>,
    #[serde(default)]
    pub(super) memory_budget_bytes: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileServer {
    #[serde(default)]
    pub(super) listen_addr: Option<SocketAddr>,
    #[serde(default)]
    pub(super) public_url: Option<String>,
    #[serde(default)]
    pub(super) tls: FileTls,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTls {
    #[serde(default)]
    pub(super) cert_path: Option<String>,
    #[serde(default)]
    pub(super) key_path: Option<String>,
    #[serde(default)]
    pub(super) reload_poll_secs: Option<u64>,

    #[serde(default)]
    pub(super) acme: FileTlsAcme,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTlsAcme {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    // "ispone" or "exec_path".
    #[serde(default)]
    pub(super) provider: Option<String>,

    #[serde(default)]
    pub(super) email: Option<String>,

    #[serde(default)]
    pub(super) names: Vec<String>,

    // Directory where acmecert-core writes cert.pem + key.pem.
    #[serde(default)]
    pub(super) output_dir: Option<String>,

    #[serde(default)]
    pub(super) allow_first_wildcard: Option<bool>,

    #[serde(default)]
    pub(super) renewal_window_secs: Option<u64>,

    #[serde(default)]
    pub(super) renew_check_interval_secs: Option<u64>,

    #[serde(default)]
    pub(super) allow_san_mismatch: Option<bool>,

    // Optional HTTP proxy for ACME + hook calls.
    #[serde(default)]
    pub(super) proxy: Option<String>,

    #[serde(default)]
    pub(super) debug: Option<bool>,

    // DNS TXT propagation pre-checks.
    #[serde(default)]
    pub(super) propagation_check_disabled: Option<bool>,
    #[serde(default)]
    pub(super) propagation_check_strict: Option<bool>,

    #[serde(default)]
    pub(super) ispone: FileTlsAcmeIspone,

    #[serde(default)]
    pub(super) exec_path: FileTlsAcmeExec,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTlsAcmeIspone {
    #[serde(default)]
    pub(super) base_url: Option<String>,
    #[serde(default)]
    pub(super) authorization: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTlsAcmeExec {
    #[serde(default)]
    pub(super) exec_path: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileAuth {
    #[serde(default)]
    pub(super) strategy: Option<String>,

    #[serde(default)]
    pub(super) anonymous_pull: Option<bool>,

    #[serde(default)]
    pub(super) private_name_prefixes: Option<Vec<String>>,

    #[serde(default)]
    pub(super) public_name_prefixes: Option<Vec<String>>,

    #[serde(default)]
    pub(super) admin_groups: Option<Vec<String>>,

    #[serde(default)]
    pub(super) star_grants_catalog: Option<bool>,

    #[serde(default)]
    pub(super) push: FilePushAuth,

    #[serde(default)]
    pub(super) robots: FileRobots,

    #[serde(default)]
    pub(super) users: FileUsers,

    #[serde(default)]
    pub(super) groups: Vec<FileAuthGroup>,

    #[serde(default)]
    pub(super) oidc: FileOidc,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileOidc {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) issuers: Vec<FileOidcIssuer>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileOidcIssuer {
    pub(super) name: String,
    pub(super) issuer: String,
    pub(super) jwks_uri: String,

    #[serde(default)]
    pub(super) audiences: Vec<String>,

    #[serde(default)]
    pub(super) rules: Vec<FileOidcRule>,

    #[serde(default)]
    pub(super) max_ttl_secs: Option<u64>,

    #[serde(default)]
    pub(super) leeway_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileOidcRule {
    pub(super) claim: String,
    pub(super) value: String,

    #[serde(default)]
    pub(super) grants: Vec<FileRobotGrant>,

    #[serde(default)]
    pub(super) allow_catalog: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileUsers {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) accounts: Vec<FileUserAccount>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileUserAccount {
    pub(super) name: String,
    pub(super) secret_hash: String,

    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) groups: Vec<String>,

    #[serde(default)]
    pub(super) grants: Vec<FileRobotGrant>,

    #[serde(default)]
    pub(super) max_ttl_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileAuthGroup {
    pub(super) name: String,

    #[serde(default)]
    pub(super) grants: Vec<FileRobotGrant>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileRobots {
    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) accounts: Vec<FileRobotAccount>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileRobotAccount {
    pub(super) name: String,
    pub(super) secret_hash: String,

    #[serde(default)]
    pub(super) enabled: Option<bool>,

    #[serde(default)]
    pub(super) expires_at: Option<String>,

    #[serde(default)]
    pub(super) grants: Vec<FileRobotGrant>,

    #[serde(default)]
    pub(super) max_ttl_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileRobotGrant {
    pub(super) repo_prefix: String,

    #[serde(default)]
    pub(super) actions: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FilePushAuth {
    #[serde(default)]
    pub(super) username: Option<String>,
    #[serde(default)]
    pub(super) password: Option<String>,
    #[serde(default)]
    pub(super) allow_repos: Option<Vec<String>>,
    #[serde(default)]
    pub(super) actions: Option<Vec<String>>,
    #[serde(default)]
    pub(super) implies_delete: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileToken {
    #[serde(default)]
    pub(super) service: Option<String>,
    #[serde(default)]
    pub(super) signing_key: Option<String>,
    #[serde(default)]
    pub(super) allow_ephemeral_signing_key: Option<bool>,
    #[serde(default)]
    pub(super) signing_keys: Vec<FileTokenSigningKey>,
    #[serde(default)]
    pub(super) ttl_secs: Option<u64>,
    #[serde(default)]
    pub(super) rate_limit_rpm: Option<u32>,
    #[serde(default)]
    pub(super) rate_limit_window_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTokenSigningKey {
    pub(super) kid: String,
    pub(super) key: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorage {
    #[serde(default)]
    pub(super) backend: Option<String>,
    #[serde(default)]
    pub(super) fs: FileStorageFs,
    #[serde(default)]
    pub(super) s3: FileStorageS3,

    #[serde(default)]
    pub(super) ref_index: FileStorageRefIndex,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorageRefIndex {
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    #[serde(default)]
    pub(super) path: Option<String>,
    #[serde(default)]
    pub(super) rebuild_on_start: Option<bool>,
    #[serde(default)]
    pub(super) auto_rebuild_on_corruption: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorageFs {
    #[serde(default)]
    pub(super) root: Option<String>,
    #[serde(default)]
    pub(super) manifest_listing_max_entries: Option<usize>,
    #[serde(default)]
    pub(super) manifest_listing_max_name_bytes: Option<usize>,
    #[serde(default)]
    pub(super) tag_listing_max_entries: Option<usize>,
    #[serde(default)]
    pub(super) tag_listing_max_name_bytes: Option<usize>,
    #[serde(default)]
    pub(super) tag_listing_repo_probe_max_entries: Option<usize>,
    #[serde(default)]
    pub(super) tag_listing_repo_probe_max_name_bytes: Option<usize>,
    #[serde(default)]
    pub(super) tag_listing_max_payload_bytes: Option<u64>,
    #[serde(default)]
    pub(super) gc: FileStorageFsGc,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorageFsGc {
    #[serde(default)]
    pub(super) discovery: FileStorageFsGcDiscovery,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorageFsGcDiscovery {
    #[serde(default)]
    pub(super) max_depth: Option<usize>,
    #[serde(default)]
    pub(super) max_dir_enumerations: Option<usize>,
    #[serde(default)]
    pub(super) max_total_discovery_entries: Option<usize>,
    #[serde(default)]
    pub(super) max_manifest_dirs: Option<usize>,
    #[serde(default)]
    pub(super) max_discovery_retained_path_bytes: Option<usize>,
    #[serde(default)]
    pub(super) intermediate_dir_max_entries: Option<usize>,
    #[serde(default)]
    pub(super) intermediate_dir_max_name_bytes: Option<usize>,
    #[serde(default)]
    pub(super) max_terminal_dir_enumerations: Option<usize>,
    #[serde(default)]
    pub(super) terminal_dir_max_entries: Option<usize>,
    #[serde(default)]
    pub(super) terminal_dir_max_name_bytes: Option<usize>,
    #[serde(default)]
    pub(super) max_total_manifest_entries: Option<usize>,
    #[serde(default)]
    pub(super) max_manifests_read: Option<usize>,
    #[serde(default)]
    pub(super) max_total_references: Option<usize>,
    #[serde(default)]
    pub(super) max_retained_logical_bytes: Option<usize>,
    #[serde(default)]
    pub(super) max_manifest_payload_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileStorageS3 {
    #[serde(default)]
    pub(super) endpoint: Option<String>,
    #[serde(default)]
    pub(super) region: Option<String>,
    #[serde(default)]
    pub(super) bucket: Option<String>,
    #[serde(default)]
    pub(super) prefix: Option<String>,
    #[serde(default)]
    pub(super) single_instance_mode: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileFeatures {
    #[serde(default)]
    pub(super) allow_tag_overwrite: Option<bool>,
    #[serde(default)]
    pub(super) automatic_crossmount: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileUploadsS3 {
    #[serde(default)]
    pub(super) lease_duration_secs: Option<u64>,
    #[serde(default)]
    pub(super) lease_renewal_interval_secs: Option<u64>,
    #[serde(default)]
    pub(super) max_retry_attempts: Option<u32>,
    #[serde(default)]
    pub(super) legacy_multipart_cleanup_policy: Option<String>,
    #[serde(default)]
    pub(super) part_size_bytes: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileUploads {
    #[serde(default)]
    pub(super) disallow_monolithic_uploads: Option<bool>,

    #[serde(default)]
    pub(super) abort_on_error: Option<bool>,
    #[serde(default)]
    pub(super) abort_on_digest_mismatch: Option<bool>,

    #[serde(default)]
    pub(super) gc_enabled: Option<bool>,
    #[serde(default)]
    pub(super) gc_interval_secs: Option<u64>,
    #[serde(default)]
    pub(super) gc_max_age_secs: Option<u64>,

    #[serde(default)]
    pub(super) s3: FileUploadsS3,

    #[serde(default)]
    pub(super) receipt_lifetime_secs: Option<u64>,
    #[serde(default)]
    pub(super) gc_pin_duration_secs: Option<u64>,

    #[serde(default)]
    pub(super) repos: Vec<FileUploadRepoPolicy>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileUploadRepoPolicy {
    #[serde(rename = "match")]
    pub(super) match_pattern: String,
    #[serde(default)]
    pub(super) abort_on_error: Option<bool>,
    #[serde(default)]
    pub(super) abort_on_digest_mismatch: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileLimits {
    #[serde(default)]
    pub(super) max_upload_bytes: Option<u64>,
    #[serde(default)]
    pub(super) max_request_body_bytes: Option<usize>,
    #[serde(default)]
    pub(super) upload_chunk_min_bytes: Option<usize>,
    #[serde(default)]
    pub(super) max_concurrent_buffered_requests: Option<usize>,
    #[serde(default)]
    pub(super) max_concurrent_requests: Option<usize>,
    #[serde(default)]
    pub(super) max_concurrent_upload_requests: Option<usize>,
    #[serde(default)]
    pub(super) max_connections_per_ip: Option<usize>,
    #[serde(default)]
    pub(super) trusted_bypass_cidrs: Option<Vec<String>>,
    #[serde(default)]
    pub(super) trusted_proxies: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileTimeouts {
    #[serde(default)]
    pub(super) request_timeout_secs: Option<u64>,
    #[serde(default)]
    pub(super) upload_request_timeout_secs: Option<u64>,
    #[serde(default)]
    pub(super) upload_chunk_idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub(super) upload_rate_window_secs: Option<u64>,
    #[serde(default)]
    pub(super) upload_rate_grace_period_secs: Option<u64>,
    #[serde(default)]
    pub(super) min_upload_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub(super) header_read_timeout_secs: Option<u64>,
    #[serde(default)]
    pub(super) slow_connection_policy: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct FileCatalog {
    pub(super) requires_auth: Option<bool>,
}

pub(super) fn merge_toml_value(into: &mut Value, overlay: Value) {
    match (into, overlay) {
        (Value::Table(into_tbl), Value::Table(overlay_tbl)) => {
            for (k, v) in overlay_tbl {
                match into_tbl.get_mut(&k) {
                    Some(existing) => merge_toml_value(existing, v),
                    None => {
                        into_tbl.insert(k, v);
                    }
                }
            }
        }
        // Arrays/lists are replaced wholesale.
        (into_any, overlay_any) => {
            *into_any = overlay_any;
        }
    }
}

pub(super) fn load_config_files(paths: &[PathBuf]) -> Result<LoadedFileConfig, ConfigError> {
    let mut merged = Value::Table(toml::map::Map::new());
    let mut ignored_paths = Vec::<String>::new();

    for path in paths {
        let contents = std::fs::read_to_string(path).map_err(|err| ConfigError::Io {
            path: path.clone(),
            source: err,
        })?;

        // Validate unknown keys per file.
        let (_cfg, ignored) = parse_toml_config(&contents).map_err(|err| ConfigError::Toml {
            path: Some(path.clone()),
            source: err,
        })?;
        for p in ignored {
            ignored_paths.push(format!("{}: {p}", path.display()));
        }

        let table: toml::Table =
            contents
                .parse::<toml::Table>()
                .map_err(|err| ConfigError::Toml {
                    path: Some(path.clone()),
                    source: err,
                })?;
        merge_toml_value(&mut merged, Value::Table(table));
    }

    let cfg: FileConfig = merged
        .try_into()
        .map_err(|err| ConfigError::Deserialize { source: err })?;
    Ok(LoadedFileConfig { cfg, ignored_paths })
}

pub(super) fn parse_toml_config(
    contents: &str,
) -> Result<(FileConfig, Vec<String>), toml::de::Error> {
    let mut ignored_paths = Vec::<String>::new();
    let deser = toml::de::Deserializer::parse(contents)?;
    let cfg = serde_ignored::deserialize(deser, |path| {
        ignored_paths.push(path.to_string());
    })?;
    Ok((cfg, ignored_paths))
}

pub(super) fn load_config_file() -> Result<LoadedFileConfig, ConfigError> {
    let Some((_key, path)) =
        env_str_any(&["CONFIG_PATH", "REGISTRY__CONFIG_PATH", "REGISTRY_TOML_PATH"])
    else {
        return Ok(LoadedFileConfig::default());
    };
    let path = path.trim();
    if path.is_empty() {
        return Ok(LoadedFileConfig::default());
    }
    let p = PathBuf::from(path);
    let contents = std::fs::read_to_string(&p).map_err(|err| ConfigError::Io {
        path: p.clone(),
        source: err,
    })?;
    let (cfg, ignored_paths) = parse_toml_config(&contents).map_err(|err| ConfigError::Toml {
        path: Some(p),
        source: err,
    })?;
    Ok(LoadedFileConfig { cfg, ignored_paths })
}
