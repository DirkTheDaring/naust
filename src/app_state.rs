use http::HeaderMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

use crate::application::{
    BlobMutationService, BlobReadService, CatalogQueryService, ManifestMutationService,
    ManifestReadService, ProxyTarget, ReferrersQueryService, TagQueryService,
};
use crate::config::Config;
use crate::gc_service;
use crate::ip_concurrency;
use crate::proxy;

#[derive(Debug, Default)]
pub struct AuthMetrics {
    token_issued_total: AtomicU64,
    token_denied_total: AtomicU64,
    token_internal_error_total: AtomicU64,
    oidc_token_exchanges_total: AtomicU64,
    oidc_token_denied_total: AtomicU64,
    auth_config_reloads_total: AtomicU64,
    auth_config_reload_errors_total: AtomicU64,
    gc_runs_total: AtomicU64,
    gc_blobs_quarantined_total: AtomicU64,
    gc_blobs_deleted_total: AtomicU64,
    gc_errors_total: AtomicU64,
    uploads_reaped_total: AtomicU64,
}

impl AuthMetrics {
    pub fn token_issued_total(&self) -> u64 {
        self.token_issued_total.load(Ordering::Relaxed)
    }

    pub fn token_denied_total(&self) -> u64 {
        self.token_denied_total.load(Ordering::Relaxed)
    }

    pub fn token_internal_error_total(&self) -> u64 {
        self.token_internal_error_total.load(Ordering::Relaxed)
    }

    pub fn oidc_token_exchanges_total(&self) -> u64 {
        self.oidc_token_exchanges_total.load(Ordering::Relaxed)
    }

    pub fn oidc_token_denied_total(&self) -> u64 {
        self.oidc_token_denied_total.load(Ordering::Relaxed)
    }

    pub fn auth_config_reloads_total(&self) -> u64 {
        self.auth_config_reloads_total.load(Ordering::Relaxed)
    }

    pub fn auth_config_reload_errors_total(&self) -> u64 {
        self.auth_config_reload_errors_total.load(Ordering::Relaxed)
    }

    pub fn gc_runs_total(&self) -> u64 {
        self.gc_runs_total.load(Ordering::Relaxed)
    }

    pub fn gc_blobs_quarantined_total(&self) -> u64 {
        self.gc_blobs_quarantined_total.load(Ordering::Relaxed)
    }

    pub fn gc_blobs_deleted_total(&self) -> u64 {
        self.gc_blobs_deleted_total.load(Ordering::Relaxed)
    }

    pub fn gc_errors_total(&self) -> u64 {
        self.gc_errors_total.load(Ordering::Relaxed)
    }

    pub fn uploads_reaped_total(&self) -> u64 {
        self.uploads_reaped_total.load(Ordering::Relaxed)
    }

    pub fn inc_token_issued(&self) -> u64 {
        self.token_issued_total.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_token_denied(&self) -> u64 {
        self.token_denied_total.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_token_internal_error(&self) -> u64 {
        self.token_internal_error_total
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn inc_oidc_token_exchanges(&self) -> u64 {
        self.oidc_token_exchanges_total
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn inc_oidc_token_denied(&self) -> u64 {
        self.oidc_token_denied_total.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn inc_auth_config_reloads(&self) -> u64 {
        self.auth_config_reloads_total
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn inc_auth_config_reload_errors(&self) -> u64 {
        self.auth_config_reload_errors_total
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub fn record_gc_run(&self, quarantined: u64, deleted: u64) {
        self.gc_runs_total.fetch_add(1, Ordering::Relaxed);
        if quarantined > 0 {
            self.gc_blobs_quarantined_total
                .fetch_add(quarantined, Ordering::Relaxed);
        }
        if deleted > 0 {
            self.gc_blobs_deleted_total
                .fetch_add(deleted, Ordering::Relaxed);
        }
    }

    pub fn inc_gc_errors(&self) -> u64 {
        self.gc_errors_total.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn add_uploads_reaped(&self, count: u64) {
        if count > 0 {
            self.uploads_reaped_total
                .fetch_add(count, Ordering::Relaxed);
        }
    }
}

pub type ProxyContext = ProxyTarget;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// Per-family handler policy snapshot (R4/KI-26): handlers read this,
    /// not `config`, for transfer knobs.
    pub transfer_policy: Arc<crate::http_api::policy::HttpTransferPolicy>,
    pub auth: Arc<naust_auth::AuthConfig>,
    /// Live-reloadable RBAC/auth configuration snapshot (Horizon 3, updated on SIGHUP).
    pub auth_live: Arc<std::sync::RwLock<Arc<naust_auth::AuthConfig>>>,
    /// Pre-compiled `tenant-authz` authorization snapshot kept in atomic lockstep with `auth_live`.
    pub authz: naust_auth::AuthzStore,
    pub auth_metrics: Arc<AuthMetrics>,
    pub ref_index: Option<Arc<dyn crate::ref_index_port::RefIndexPort>>,
    pub gc_service: Option<Arc<gc_service::GcService>>,
    /// Admin GC facade (R4/KI-26): owns the run-id sequence and defaults.
    pub gc_admin: Arc<crate::gc_admin::GcAdminService>,
    /// Managed RBAC/auth facade (atomic TOML store, enabled via admin_api.auth_management_enabled).
    pub auth_admin: Option<Arc<crate::auth_admin::ManagedAuthService>>,
    /// Live-reloadable multi-upstream proxy snapshot (managed via /_admin/proxy/* or seeded from config).
    pub proxy_live: Arc<std::sync::RwLock<Arc<crate::proxy_admin::ProxyLiveState>>>,
    /// Managed pull-through proxy facade (atomic TOML store, enabled via admin_api.proxy_management_enabled).
    pub proxy_admin: Option<Arc<crate::proxy_admin::ManagedProxyService>>,
    /// Live-reloadable managed projects & namespace policies snapshot.
    pub project_live: Arc<std::sync::RwLock<Arc<crate::project_admin::ProjectLiveState>>>,
    /// Managed projects & policies facade (atomic TOML store, enabled via admin_api.project_management_enabled).
    pub project_admin: Option<Arc<crate::project_admin::ManagedProjectService>>,
    /// Project lifecycle & governance orchestrator (immutability, retention, per-project quotas).
    pub lifecycle: Arc<crate::lifecycle_service::LifecycleService>,
    /// Persistent OCI & admin activity log (redb 5, enabled via audit_log.enabled).
    pub audit_log: Option<Arc<crate::audit_log::AuditLogService>>,
    /// Token issuance facade (R4/KI-26): the /token handler delegates here.
    pub token_svc: Arc<crate::token_service::TokenService>,
    pub proxy: Option<Arc<proxy::Proxy>>,
    pub proxy_cache: Option<Arc<dyn crate::storage::ports::ProxyStoragePort>>,
    // Multi-upstream: proxy/cache selected per request host.
    pub proxy_upstreams: Vec<ProxyTarget>,
    // Concrete per-upstream engines for server-side workers (GC/scrub); the
    // application layer only ever sees the ProxyTarget trait objects above.
    pub proxy_upstream_engines: Vec<Arc<proxy::Proxy>>,
    pub buffered_body_sem: Arc<Semaphore>,
    pub request_sem: Arc<Semaphore>,
    pub upload_request_sem: Arc<Semaphore>,

    // Diagnostics: in-flight request counters and rate-limited saturation logs.
    pub active_non_upload_requests: Arc<AtomicU64>,
    pub active_upload_requests: Arc<AtomicU64>,
    pub last_sem_saturation_log_unix_secs: Arc<AtomicU64>,

    // Security & Anti-Slowloris:
    pub ip_limiter: Arc<ip_concurrency::IpConcurrencyLimiter>,
    pub is_high_pressure: Arc<std::sync::atomic::AtomicBool>,

    // Focused Application Services:
    pub blob_service: Arc<BlobMutationService>,
    pub manifest_service: Arc<ManifestMutationService>,
    pub blob_read_service: Arc<BlobReadService>,
    pub manifest_read_service: Arc<ManifestReadService>,
    pub catalog_query_service: Arc<CatalogQueryService>,
    pub tag_query_service: Arc<TagQueryService>,
    pub referrers_query_service: Arc<ReferrersQueryService>,
}

impl AppState {
    pub fn auth_snapshot(&self) -> Arc<naust_auth::AuthConfig> {
        self.auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::clone(&self.auth))
    }

    pub fn authz_snapshot(&self) -> Arc<naust_auth::CompiledAuthz> {
        self.authz.load()
    }

    pub fn reload_auth(&self, new_auth: Arc<naust_auth::AuthConfig>) {
        self.authz.replace_from_config(&new_auth);
        if let Ok(mut guard) = self.auth_live.write() {
            *guard = new_auth;
        }
    }

    pub fn proxy_snapshot(&self) -> Arc<crate::proxy_admin::ProxyLiveState> {
        self.proxy_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(crate::proxy_admin::ProxyLiveState::default()))
    }

    pub fn project_snapshot(&self) -> Arc<crate::project_admin::ProjectLiveState> {
        self.project_live
            .read()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|_| Arc::new(crate::project_admin::ProjectLiveState::default()))
    }

    pub fn resolve_proxy_for_request(
        &self,
        headers: &HeaderMap,
        repo: Option<&str>,
    ) -> (
        crate::request_routing::V2RouteMode,
        Option<ProxyTarget>,
        bool,
    ) {
        let (mode, target, by_prefix, _id) = self.resolve_proxy_for_request_with_id(headers, repo);
        (mode, target, by_prefix)
    }

    pub fn resolve_proxy_for_request_with_id(
        &self,
        headers: &HeaderMap,
        repo: Option<&str>,
    ) -> (
        crate::request_routing::V2RouteMode,
        Option<ProxyTarget>,
        bool,
        Option<String>,
    ) {
        let live = self.proxy_snapshot();
        if let Some((target, by_prefix, id)) = live.match_request_with_id(headers, repo) {
            return (
                crate::request_routing::V2RouteMode::ProxyOnly,
                Some(target),
                by_prefix,
                Some(id),
            );
        }

        // Fallback: static single-upstream mode (when no multi-upstream live match).
        let mode = if !live.upstreams.is_empty() {
            crate::request_routing::V2RouteMode::Default
        } else {
            crate::request_routing::v2_route_mode_for_request(&self.config.proxy, headers)
        };
        let (target, id) = match (self.proxy.as_ref(), self.proxy_cache.as_ref()) {
            (Some(proxy), Some(cache)) if live.upstreams.is_empty() => (
                Some(ProxyTarget::new(proxy.clone(), cache.clone())),
                Some("default".to_string()),
            ),
            _ => (None, None),
        };
        (mode, target, false, id)
    }

    pub fn record_audit(&self, input: crate::audit_log::AuditEventInput) {
        if let Some(ref svc) = self.audit_log {
            svc.record(input);
        }
    }

    pub fn proxy_context_for_request(&self, headers: &HeaderMap) -> Option<ProxyTarget> {
        self.resolve_proxy_for_request(headers, None).1
    }

    pub fn current_stream_guard_params(&self) -> (Duration, u64) {
        let total_permits = self.config.max_concurrent_upload_requests.max(1) as f64;
        let active = self.active_upload_requests.load(Ordering::Relaxed) as f64;
        let load_ratio = active / total_permits;

        let currently_high = self.is_high_pressure.load(Ordering::Relaxed);
        let new_high = if currently_high {
            load_ratio >= 0.70
        } else {
            load_ratio >= 0.85
        };

        if new_high != currently_high {
            self.is_high_pressure.store(new_high, Ordering::Relaxed);
            tracing::info!(
                high_pressure = new_high,
                load_ratio = %format!("{:.1}%", load_ratio * 100.0),
                "adaptive slowloris defense mode transitioned"
            );
        }

        if new_high {
            (
                Duration::from_secs(self.config.upload_chunk_idle_timeout_secs.min(8)),
                self.config.min_upload_bytes_per_sec.saturating_mul(2),
            )
        } else {
            (
                Duration::from_secs(self.config.upload_chunk_idle_timeout_secs),
                self.config.min_upload_bytes_per_sec,
            )
        }
    }

    pub fn new_test(
        cfg: Arc<Config>,
        storage: Arc<crate::storage::fs::FsStorage>,
        gc_service: Option<Arc<crate::gc_service::GcService>>,
    ) -> Self {
        let wiring = crate::storage::ports::StorageWiring::from_backend(storage);
        crate::runtime::build_test_app_state(cfg, wiring, None, None, None, gc_service)
    }

    pub fn new_test_with_proxy(
        cfg: Arc<Config>,
        storage: Arc<crate::storage::fs::FsStorage>,
        ref_index: Option<Arc<dyn crate::ref_index_port::RefIndexPort>>,
        proxy: Option<Arc<crate::proxy::Proxy>>,
        proxy_cache: Option<Arc<dyn crate::storage::ports::ProxyStoragePort>>,
    ) -> Self {
        let wiring = crate::storage::ports::StorageWiring::from_backend(storage);
        crate::runtime::build_test_app_state(cfg, wiring, ref_index, proxy, proxy_cache, None)
    }
}
