use sha2::Digest as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::app_state::AppState;
use crate::config::{Config, StorageBackend};
use crate::gc_service::GcService;
use crate::registry::digest::Digest;
use crate::storage;
use crate::task_supervisor::{TaskClassification, TaskSupervisor};

use super::router::open_fd_count_linux;

pub async fn spawn_proxy_gc(supervisor: &TaskSupervisor, state: AppState) {
    if !state.config.proxy.enabled && state.proxy_admin.is_none() {
        return;
    }

    if !state.config.proxy.upstreams.is_empty() || state.proxy_admin.is_some() {
        let interval = Duration::from_secs(state.config.proxy.gc_interval_secs.max(1));
        let st_for_loop = state.clone();

        supervisor
            .spawn_loop(
                "proxy_gc_multi_upstream",
                TaskClassification::MaintenanceScheduler,
                interval,
                None,
                move || {
                    let st = st_for_loop.clone();
                    async move {
                        let live = st.proxy_snapshot();
                        for u in &live.upstreams {
                            let Ok(_guard) = u.purge_lock.try_lock() else {
                                tracing::debug!(
                                    upstream_id = %u.id,
                                    "proxy gc skipped: purge already in progress"
                                );
                                continue;
                            };
                            match proxy_gc_once_with_usage(
                                &u.target.cache_storage,
                                u.max_cache_bytes,
                                &live.repo_rules,
                                &u.engine,
                            )
                            .await
                            {
                                Ok(used_bytes) => {
                                    u.last_used_bytes.store(used_bytes, Ordering::Relaxed);
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        upstream_id = %u.id,
                                        error = %err,
                                        "proxy gc failed for upstream"
                                    );
                                }
                            }
                        }
                        Ok(())
                    }
                },
            )
            .await;
        return;
    }
    let Some(cache_storage) = state.proxy_cache.clone() else {
        tracing::warn!("proxy gc: cache storage not configured");
        return;
    };
    let Some(proxy) = state.proxy.clone() else {
        tracing::warn!("proxy gc: proxy instance not configured");
        return;
    };
    let Some(max_cache_bytes) = state.config.proxy.max_cache_bytes else {
        return;
    };

    let interval = Duration::from_secs(state.config.proxy.gc_interval_secs.max(1));
    let repo_rules = state.config.proxy.repo_rules.clone();
    let storage = cache_storage;
    let proxy_for_gc = proxy;

    supervisor
        .spawn_loop(
            "proxy_gc",
            TaskClassification::MaintenanceScheduler,
            interval,
            None,
            move || {
                let st = storage.clone();
                let rules = repo_rules.clone();
                let prx = proxy_for_gc.clone();
                async move {
                    proxy_gc_once(&st, max_cache_bytes, &rules, &prx)
                        .await
                        .map_err(|e| format!("proxy gc run failed: {e}"))
                }
            },
        )
        .await;
}

pub async fn spawn_proxy_scrub(supervisor: &TaskSupervisor, state: AppState) {
    if (!state.config.proxy.enabled && state.proxy_admin.is_none())
        || !state.config.proxy.scrub_enabled
    {
        return;
    }

    if !state.config.proxy.upstreams.is_empty() || state.proxy_admin.is_some() {
        if state.config.storage_backend != StorageBackend::Filesystem {
            tracing::warn!("proxy scrub: only filesystem backend is supported currently");
            return;
        }

        let interval = Duration::from_secs(state.config.proxy.scrub_interval_secs.max(1));
        let max_files = state.config.proxy.scrub_max_files_per_run.max(1);
        let st_for_loop = state.clone();

        supervisor
            .spawn_loop(
                "proxy_scrub_multi_upstream",
                TaskClassification::MaintenanceScheduler,
                interval,
                None,
                move || {
                    let st = st_for_loop.clone();
                    async move {
                        let live = st.proxy_snapshot();
                        for u in &live.upstreams {
                            let Some(ref fs_root) = u.cache_fs_root else {
                                continue;
                            };
                            match proxy_scrub_once(fs_root, max_files).await {
                                Ok((scanned, removed)) => {
                                    if removed > 0 {
                                        tracing::info!(
                                            upstream_id = %u.id,
                                            scanned,
                                            removed,
                                            "proxy scrub: removed corrupt cache files"
                                        );
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        upstream_id = %u.id,
                                        error = %err,
                                        "proxy scrub failed"
                                    );
                                }
                            }
                        }
                        Ok(())
                    }
                },
            )
            .await;
        return;
    }
    // Recorded residual (remediation A3/R2): scrub verifies on-disk content
    // against its digest to catch local bit-rot. On S3 the object store owns
    // payload integrity (ETag/checksum validation on PUT and GET through the
    // SDK), so a registry-side scrub adds cost without adding detection.
    // Eviction, by contrast, IS backend-neutral (see proxy_gc_once).
    if state.config.storage_backend != StorageBackend::Filesystem {
        tracing::info!(
            "proxy scrub: filesystem-only by design; S3 payload integrity is enforced by the object store"
        );
        return;
    }

    let interval = Duration::from_secs(state.config.proxy.scrub_interval_secs.max(1));
    let max_files = state.config.proxy.scrub_max_files_per_run.max(1);
    let fs_root = state
        .config
        .proxy
        .cache_fs_root
        .clone()
        .unwrap_or_else(|| state.config.fs_root.join("cache"));

    supervisor
        .spawn_loop(
            "proxy_scrub",
            TaskClassification::MaintenanceScheduler,
            interval,
            None,
            move || {
                let fs = fs_root.clone();
                async move {
                    match proxy_scrub_once(&fs, max_files).await {
                        Ok((scanned, removed)) => {
                            if removed > 0 {
                                tracing::info!(
                                    scanned,
                                    removed,
                                    "proxy scrub: removed corrupted cache entries"
                                );
                            } else {
                                tracing::debug!(scanned, removed, "proxy scrub: ok");
                            }
                            Ok(())
                        }
                        Err(err) => Err(format!("proxy scrub run failed: {err}")),
                    }
                }
            },
        )
        .await;
}

pub(super) async fn proxy_scrub_once(
    fs_root: &std::path::Path,
    max_files: usize,
) -> Result<(u64, u64), String> {
    let repos_root = fs_root.join("repos");
    let mut stack: Vec<std::path::PathBuf> = vec![repos_root];
    let mut scanned: u64 = 0;
    let mut removed: u64 = 0;

    while let Some(dir) = stack.pop() {
        if (scanned as usize) >= max_files {
            break;
        }

        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(d) => d,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.to_string()),
        };

        while let Ok(Some(ent)) = rd.next_entry().await {
            if (scanned as usize) >= max_files {
                break;
            }

            let path = ent.path();
            let ft = match ent.file_type().await {
                Ok(t) => t,
                Err(_) => continue,
            };

            if ft.is_dir() {
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name == "blobs" || name == "uploads" {
                    continue;
                }
                stack.push(path);
                continue;
            }

            if !ft.is_file() {
                continue;
            }

            scanned += 1;

            let parent_name = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");

            if parent_name == "manifests" {
                let file_hex = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if file_hex.len() != 64 || !file_hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    continue;
                }

                let bytes = match tokio::fs::read(&path).await {
                    Ok(b) => b,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        tracing::debug!(error = %err, path = %path.display(), "proxy scrub: read manifest failed");
                        continue;
                    }
                };
                if bytes.is_empty() {
                    let _ = tokio::fs::remove_file(&path).await;
                    removed += 1;
                    continue;
                }

                if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                    let _ = tokio::fs::remove_file(&path).await;
                    removed += 1;
                    continue;
                }

                let mut hasher = sha2::Sha256::new();
                hasher.update(&bytes);
                let computed = hex::encode(hasher.finalize());
                if computed != file_hex {
                    let _ = tokio::fs::remove_file(&path).await;
                    removed += 1;
                }
            } else if parent_name == "tags" {
                let content = match tokio::fs::read_to_string(&path).await {
                    Ok(s) => s,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => continue,
                };
                if Digest::parse(content.trim()).is_err() {
                    let _ = tokio::fs::remove_file(&path).await;
                    removed += 1;
                }
            }
        }
    }

    Ok((scanned, removed))
}

pub(super) fn matching_eviction_policies(
    repo_rules: &[crate::config::ProxyRepoRule],
    repo: &crate::registry::canonical_name::CanonicalRepoName,
) -> Vec<crate::policy::EvictionPolicy> {
    repo_rules
        .iter()
        .filter(|rule| rule.match_pattern.matches(repo))
        .map(|rule| rule.eviction_policy.clone())
        .collect()
}

pub(super) async fn proxy_gc_once(
    storage: &Arc<dyn storage::ports::ProxyStoragePort>,
    max_cache_bytes: u64,
    repo_rules: &[crate::config::ProxyRepoRule],
    proxy: &crate::proxy::Proxy,
) -> Result<(), String> {
    let _ = proxy_gc_once_with_usage(storage, max_cache_bytes, repo_rules, proxy).await?;
    Ok(())
}

pub(super) async fn proxy_gc_once_with_usage(
    storage: &Arc<dyn storage::ports::ProxyStoragePort>,
    max_cache_bytes: u64,
    repo_rules: &[crate::config::ProxyRepoRule],
    proxy: &crate::proxy::Proxy,
) -> Result<u64, String> {
    use crate::storage::ports::CacheEvictionPort as _;

    let protected = crate::cache_eviction::compute_protected_blobs(
        storage.as_ref(),
        |repo| matching_eviction_policies(repo_rules, repo),
        proxy,
    )
    .await
    .map_err(|e| e.to_string())?;

    // Enumerate through the port (backend-neutral, contained) and attach the
    // engine's access metadata — the two seams the core planner deliberately
    // does not own (remediation A3).
    let mut candidates = Vec::new();
    let mut cursor = None;
    loop {
        let page = storage
            .list_cache_blobs_page(cursor.as_ref(), 500)
            .await
            .map_err(|e| format!("cache enumeration failed: {e}"))?;
        for item in page.items {
            let last_access = proxy.get_blob_last_access(&item.digest);
            candidates.push(crate::cache_eviction::CacheBlobCandidate {
                digest: item.digest,
                size: item.size,
                last_modified: item.last_modified,
                last_access,
                version: item.version,
            });
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }

    let plan = crate::cache_eviction::plan_evictions_typed(candidates, &protected, max_cache_bytes);
    if plan.evict.is_empty() {
        tracing::debug!(
            total_bytes = plan.total_bytes,
            max_cache_bytes,
            "proxy eviction: cache within budget"
        );
        return Ok(plan.total_bytes);
    }

    let mut evicted: u64 = 0;
    let mut freed_bytes: u64 = 0;
    let mut skipped: u64 = 0;
    for candidate in plan.evict {
        match storage
            .evict_cache_blob(&candidate.digest, Some(&candidate.version))
            .await
        {
            Ok(storage::GcDeleteResult::Deleted) => {
                evicted += 1;
                freed_bytes = freed_bytes.saturating_add(candidate.size);
            }
            // NotFound / PreconditionFailed: the blob vanished or was
            // re-fetched since enumeration — leave the fresh content alone.
            Ok(_) => skipped += 1,
            Err(err) => {
                skipped += 1;
                tracing::warn!(
                    digest = %candidate.digest,
                    error = %err,
                    "proxy eviction: failed to evict cached blob"
                );
            }
        }
    }

    tracing::info!(
        evicted,
        freed_bytes,
        skipped,
        total_bytes = plan.total_bytes,
        max_cache_bytes,
        "proxy eviction: cache bounded via CacheEvictionPort"
    );
    if plan.residual_over_budget > 0 {
        tracing::warn!(
            residual_over_budget = plan.residual_over_budget,
            max_cache_bytes,
            "proxy eviction: protected content alone exceeds the cache budget"
        );
    }
    Ok(plan.total_bytes.saturating_sub(freed_bytes))
}


pub async fn spawn_upload_reaper(
    supervisor: &TaskSupervisor,
    blob_service: Arc<crate::application::BlobMutationService>,
    config: Arc<Config>,
    metrics: Arc<crate::app_state::AuthMetrics>,
) {
    if !config.upload_gc_enabled {
        return;
    }

    let interval = Duration::from_secs(config.upload_gc_interval_secs.max(1));
    let max_age_secs = config.upload_gc_max_age_secs;
    let receipt_ttl_secs = 3600;

    supervisor
        .spawn_loop(
            "upload_reaper",
            TaskClassification::MaintenanceScheduler,
            interval,
            None,
            move || {
                let svc = blob_service.clone();
                let m = metrics.clone();
                async move {
                    match svc
                        .reap_expired_uploads(max_age_secs, receipt_ttl_secs)
                        .await
                    {
                        Ok(count) => {
                            m.add_uploads_reaped(count as u64);
                            if count > 0 {
                                tracing::info!(
                                    reaped = count,
                                    "upload reaper: cleaned expired upload sessions / receipts"
                                );
                            }
                            Ok(())
                        }
                        Err(err) => Err(format!("upload reaper cleanup failed: {err}")),
                    }
                }
            },
        )
        .await;
}

pub async fn spawn_fd_diagnostics_logger(supervisor: &TaskSupervisor, state: AppState) {
    let interval_secs = std::env::var("REGISTRY_DIAG_FD_LOG_INTERVAL_SECS")
        .ok()
        .or_else(|| std::env::var("FD_LOG_INTERVAL_SECS").ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    if interval_secs == 0 {
        return;
    }

    supervisor
        .spawn_loop(
            "fd_diagnostics_logger",
            TaskClassification::LongLivedTask,
            Duration::from_secs(interval_secs.max(1)),
            None,
            move || {
                let st = state.clone();
                async move {
                    tracing::info!(
                        open_fds = open_fd_count_linux(),
                        active_non_upload = st.active_non_upload_requests.load(Ordering::Relaxed),
                        active_upload = st.active_upload_requests.load(Ordering::Relaxed),
                        non_upload_available_permits = st.request_sem.available_permits(),
                        upload_available_permits = st.upload_request_sem.available_permits(),
                        "fd diagnostics"
                    );
                    Ok(())
                }
            },
        )
        .await;
}

pub async fn spawn_blob_gc_scheduler(
    supervisor: &TaskSupervisor,
    gc_service: Option<Arc<GcService>>,
    config: Arc<Config>,
    metrics: Arc<crate::app_state::AuthMetrics>,
) {
    if !config.blob_gc_schedule_enabled {
        return;
    }

    let Some(service) = gc_service else {
        tracing::warn!("blob gc scheduler enabled but gc service unavailable");
        return;
    };

    let interval = Duration::from_secs(config.blob_gc_schedule_interval_secs.max(1));

    supervisor
        .spawn_loop(
            "blob_gc_scheduler",
            TaskClassification::MaintenanceScheduler,
            interval,
            Some(tokio::time::MissedTickBehavior::Skip),
            move || {
                let s = service.clone();
                let m = metrics.clone();
                async move {
                    tracing::info!(
                        event = "blob_gc",
                        action = "scheduled_cleanup",
                        "starting scheduled blob gc cleanup"
                    );

                    match s.scheduled_cleanup_once().await {
                        Ok(stats) => {
                            let deleted_blobs = stats
                                .delete
                                .as_ref()
                                .map(|s| s.deleted_blobs)
                                .unwrap_or(0);
                            m.record_gc_run(stats.quarantine.quarantined_blobs, deleted_blobs);
                            tracing::info!(
                                event = "blob_gc",
                                action = "scheduled_cleanup",
                                quarantined_blobs = stats.quarantine.quarantined_blobs,
                                quarantined_bytes = stats.quarantine.quarantined_bytes,
                                restored_blobs = stats.quarantine.restored_blobs,
                                restored_bytes = stats.quarantine.restored_bytes,
                                deleted_blobs,
                                deleted_bytes =
                                    stats.delete.as_ref().map(|s| s.deleted_bytes).unwrap_or(0),
                                "scheduled blob gc cleanup finished"
                            );
                            Ok(())
                        }
                        Err(crate::gc_service::GcServiceError::AlreadyRunning) => {
                            tracing::info!(
                                event = "blob_gc",
                                action = "scheduled_cleanup",
                                "scheduled blob gc skipped (already running)"
                            );
                            Ok(())
                        }
                        Err(crate::gc_service::GcServiceError::Disabled) => {
                            tracing::warn!(
                                event = "blob_gc",
                                action = "scheduled_cleanup",
                                "blob gc scheduler enabled but blob_gc.enabled=false"
                            );
                            Ok(())
                        }
                        Err(err) => {
                            m.inc_gc_errors();
                            Err(format!("scheduled blob gc cleanup failed: {err}"))
                        }
                    }
                }
            },
        )
        .await;
}

/// Reloads auth/RBAC/OIDC configuration from the server's configured file paths
/// (plus environment overrides) and swaps the live `AuthConfig` snapshot.
///
/// Fail-closed: if reading or validating the config fails, the previously active
/// `AuthConfig` remains in force and `auth_config_reload_errors_total` is incremented.
pub fn reload_auth_from_config_paths(state: &AppState) -> Result<(), String> {
    let reloaded = if state.config.config_paths.is_empty() {
        Config::from_env()
    } else {
        Config::from_env_with_files(&state.config.config_paths)
    }
    .and_then(|cfg| {
        cfg.ensure_server_token_key()?;
        Ok(cfg)
    });

    match reloaded {
        Ok(cfg) => {
            let mut next_auth = naust_auth::AuthConfig::from(&cfg);
            // In dev mode with an ephemeral signing key, preserve the live signing
            // keys across SIGHUP so active bearer tokens are not invalidated.
            if cfg.token_signing_key_ephemeral && cfg.allow_ephemeral_token_signing_key {
                next_auth.token_signing_keys = state.auth_snapshot().token_signing_keys.clone();
            }
            // When managed auth is active, re-overlay auth.managed.toml on top of
            // freshly reloaded static config so SIGHUP never clobbers UI-managed RBAC.
            if let Some(ref managed) = state.auth_admin {
                match managed.overlay_from_disk(&next_auth) {
                    Ok(overlaid) => next_auth = overlaid,
                    Err(err) => {
                        state.auth_metrics.inc_auth_config_reload_errors();
                        let msg = format!(
                            "auth config reload failed while overlaying managed auth (keeping previous config): {err}"
                        );
                        tracing::warn!(error = %err, "managed auth overlay failed on SIGHUP; keeping previous valid auth config");
                        return Err(msg);
                    }
                }
            }
            if let Err(err) = naust_auth::CompiledAuthz::compile(&next_auth) {
                state.auth_metrics.inc_auth_config_reload_errors();
                let msg = format!(
                    "auth config reload failed while compiling authorization policy (keeping previous config): {err}"
                );
                tracing::warn!(error = %err, "authorization policy compile failed on SIGHUP; keeping previous valid auth config");
                return Err(msg);
            }
            let new_auth = Arc::new(next_auth);
            let users_count = new_auth.users.accounts.len();
            let robots_count = new_auth.robots.accounts.len();
            let oidc_issuers = new_auth.oidc.issuers.len();
            state.reload_auth(new_auth);
            state.auth_metrics.inc_auth_config_reloads();
            if let Some(ref managed_proxy) = state.proxy_admin
                && let Err(err) = managed_proxy.reload_from_disk()
            {
                tracing::warn!(error = %err, "managed proxy reload failed on SIGHUP; keeping previous valid proxy state");
            }
            if let Some(ref managed_projects) = state.project_admin
                && let Err(err) = managed_projects.reload_from_disk()
            {
                tracing::warn!(error = %err, "managed projects reload failed on SIGHUP; keeping previous valid project state");
            }
            tracing::info!(
                users = users_count,
                robots = robots_count,
                oidc_issuers,
                "auth config reloaded cleanly"
            );
            Ok(())
        }
        Err(err) => {
            state.auth_metrics.inc_auth_config_reload_errors();
            let msg = format!("auth config reload failed (keeping previous config): {err}");
            tracing::warn!(error = %err, "auth config reload failed; keeping previous valid auth config");
            Err(msg)
        }
    }
}

/// Spawns a supervised Unix `SIGHUP` listener that hot-reloads auth/RBAC/OIDC
/// configuration without restarting the server or dropping active connections.
pub async fn spawn_auth_reload_listener(supervisor: &TaskSupervisor, state: AppState) {
    #[cfg(unix)]
    {
        supervisor
            .spawn(
                "auth_reload_listener",
                TaskClassification::LongLivedTask,
                move |token| async move {
                    use tokio::signal::unix::{SignalKind, signal};
                    let mut sighup = match signal(SignalKind::hangup()) {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to install SIGHUP handler for live auth reload");
                            return;
                        }
                    };
                    loop {
                        tokio::select! {
                            _ = token.cancelled() => break,
                            recv = sighup.recv() => {
                                if recv.is_none() {
                                    break;
                                }
                                let _ = reload_auth_from_config_paths(&state);
                            }
                        }
                    }
                },
            )
            .await;
    }
    #[cfg(not(unix))]
    {
        let _ = (supervisor, state);
    }
}

/// Spawns a supervised background worker that evaluates per-project UTC cron
/// retention schedules once per minute and executes live retention runs.
pub async fn spawn_retention_scheduler(supervisor: &TaskSupervisor, state: AppState) {
    if !state.lifecycle.capabilities().retention_enabled || state.project_admin.is_none() {
        return;
    }
    supervisor
        .spawn(
            "retention_scheduler",
            TaskClassification::LongLivedTask,
            move |token| async move {
                let mut last_minute_key: i64 = -1;
                let mut ticker = tokio::time::interval(Duration::from_secs(30));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        _ = ticker.tick() => {
                            let now = time::OffsetDateTime::now_utc();
                            let minute_key = now.unix_timestamp() / 60;
                            if minute_key == last_minute_key {
                                continue;
                            }
                            last_minute_key = minute_key;
                            let Some(project_admin) = state.project_admin.as_ref() else {
                                continue;
                            };
                            let scheduled = project_admin.list_scheduled_retentions();
                            for (project, policy) in scheduled {
                                if token.is_cancelled() {
                                    break;
                                }
                                let Some(ref expr) = policy.schedule else {
                                    continue;
                                };
                                let Ok(cron) = naust_core::lifecycle::CronSchedule::parse(expr) else {
                                    continue;
                                };
                                if !cron.matches_utc(now) {
                                    continue;
                                }
                                match state
                                    .lifecycle
                                    .run_retention(
                                        &project,
                                        false,
                                        "schedule",
                                        project_admin,
                                        &state.catalog_query_service,
                                        &state.manifest_service,
                                        state.audit_log.as_deref(),
                                    )
                                    .await
                                {
                                    Ok(res) => {
                                        tracing::info!(
                                            project = %project,
                                            run_id = res.run_id,
                                            deleted = res.deleted_tags,
                                            retained = res.retained_tags,
                                            immutable = res.skipped_immutable_tags,
                                            "scheduled tag retention completed"
                                        );
                                    }
                                    Err(crate::lifecycle_service::LifecycleError::Conflict(_)) => {
                                        tracing::debug!(
                                            project = %project,
                                            "skipping scheduled retention tick: run already in progress"
                                        );
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            project = %project,
                                            error = %err,
                                            "scheduled tag retention failed"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            },
        )
        .await;
}

