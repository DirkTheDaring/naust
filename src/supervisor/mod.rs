use std::sync::Arc;
use std::time::Duration;

use crate::config::{Config, StorageBackend};
use crate::task_supervisor::{TaskClassification, TaskSupervisor};

mod router;
#[cfg(test)]
mod tests;
mod tls_bootstrap;
mod workers;

pub use router::build_router;
pub(crate) use tls_bootstrap::try_acme_renewal;
pub use workers::{
    reload_auth_from_config_paths, spawn_auth_reload_listener, spawn_blob_gc_scheduler,
    spawn_fd_diagnostics_logger, spawn_proxy_gc, spawn_proxy_scrub, spawn_retention_scheduler,
    spawn_upload_reaper,
};

use tls_bootstrap::maybe_generate_tls_certs;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum StartupPhase {
    ConfigLoaded,
    StorageInitialized,
    AuthorityAcquired,
    MembershipVerified,
    IndexInitialized,
    AppStateConstructed,
    RoutesConfigured,
    WorkersSpawned,
    ListenerBound,
    Serving,
}

#[async_trait::async_trait]
pub trait SupervisorFaultInjector: Send + Sync {
    async fn on_phase(&self, _phase: StartupPhase) -> Result<(), String> {
        Ok(())
    }
    async fn record_event(&self, _event: &'static str) {}
}

pub struct NoopFaultInjector;

#[async_trait::async_trait]
impl SupervisorFaultInjector for NoopFaultInjector {}

#[derive(Default)]
pub struct SupervisorOptions {
    pub fault_injector: Option<Arc<dyn SupervisorFaultInjector>>,
    pub shutdown_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    pub notify_bound_addr: Option<tokio::sync::oneshot::Sender<std::net::SocketAddr>>,
}

pub async fn run_server_supervisor(
    config: Arc<Config>,
    options: Option<SupervisorOptions>,
) -> Result<(), String> {
    let opts = options.unwrap_or_default();
    let injector = opts
        .fault_injector
        .unwrap_or_else(|| Arc::new(NoopFaultInjector));

    maybe_generate_tls_certs(config.as_ref()).await;
    injector.record_event("config_loaded").await;
    injector.on_phase(StartupPhase::ConfigLoaded).await?;

    let addr = config.listen_addr;

    let _fs_root_lock = if config.storage_backend == StorageBackend::Filesystem {
        match crate::fs_root_lock::FsRootLock::try_acquire(&config.fs_root) {
            Ok(l) => Some(l),
            Err(e) => {
                return Err(format!(
                    "server: failed to acquire exclusive filesystem lock ({e}); is another registry or blob-gc running?"
                ));
            }
        }
    } else {
        None
    };

    let runtime =
        match crate::runtime::build_server_runtime(config.clone(), Some(injector.clone())).await {
            Ok(r) => r,
            Err(e) => return Err(e.to_string()),
        };

    let state = runtime.app_state().clone();

    let app = build_router(state.clone());
    injector.record_event("routes_configured").await;
    if let Err(e) = injector.on_phase(StartupPhase::RoutesConfigured).await {
        let _ = runtime.release_mutation_authority().await;
        return Err(e);
    }

    let shutdown_timeout = Duration::from_secs(15);
    let supervisor = TaskSupervisor::new(shutdown_timeout);

    let runtime_for_flush = runtime.clone();
    supervisor
        .register_flush_hook(move || runtime_for_flush.flush_for_shutdown())
        .await;

    spawn_upload_reaper(
        &supervisor,
        state.blob_service.clone(),
        state.config.clone(),
        state.auth_metrics.clone(),
    )
    .await;
    spawn_blob_gc_scheduler(
        &supervisor,
        state.gc_service.clone(),
        state.config.clone(),
        state.auth_metrics.clone(),
    )
    .await;
    spawn_proxy_gc(&supervisor, state.clone()).await;
    spawn_proxy_scrub(&supervisor, state.clone()).await;
    spawn_fd_diagnostics_logger(&supervisor, state.clone()).await;
    spawn_auth_reload_listener(&supervisor, state.clone()).await;
    spawn_retention_scheduler(&supervisor, state.clone()).await;
    if let Some(writer) = runtime.take_audit_log_writer().await {
        supervisor
            .spawn(
                "audit_log_writer",
                crate::task_supervisor::TaskClassification::LongLivedTask,
                move |token| async move {
                    writer.run(token).await;
                },
            )
            .await;
    }

    injector.record_event("workers_spawned").await;
    if let Err(e) = injector.on_phase(StartupPhase::WorkersSpawned).await {
        let _ = supervisor.shutdown().await;
        let _ = runtime.release_mutation_authority().await;
        return Err(e);
    }

    let tls_cert_path = state.config.tls_cert_path.clone();
    let tls_key_path = state.config.tls_key_path.clone();
    let root_token = supervisor.root_token().clone();

    let mut shutdown_rx = opts.shutdown_rx;

    if let (Some(cert), Some(key)) = (tls_cert_path, tls_key_path) {
        let tls = match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key).await {
            Ok(t) => t,
            Err(err) => {
                let _ = supervisor.shutdown().await;
                let _ = runtime.release_mutation_authority().await;
                return Err(format!("load TLS cert/key: {err}"));
            }
        };

        // TLS lifecycle (KI-01): SAN preflight (fail-closed for ACME-managed
        // certs) and a supervised renewal/reload watcher.
        let acme_cfg = state.config.tls_acme.clone();
        if let Some(acme) = acme_cfg.as_ref() {
            if let Err(msg) =
                crate::tls_manager::preflight_startup(&cert, &acme.names, acme.allow_san_mismatch)
            {
                let _ = supervisor.shutdown().await;
                let _ = runtime.release_mutation_authority().await;
                return Err(format!("tls preflight: {msg}"));
            }
        } else {
            match crate::tls_manager::inspect_cert_pem(&cert) {
                Ok(summary) => tracing::info!(
                    cert = %cert.display(),
                    sans = ?summary.sans,
                    not_after = %summary.not_after,
                    "tls: certificate loaded (externally managed; SANs not enforced)"
                ),
                Err(e) => tracing::warn!(error = %e, "tls: could not inspect certificate"),
            }
        }
        let watch_interval = match acme_cfg.as_ref() {
            Some(acme) => Duration::from_secs(acme.renew_check_interval_secs.max(1)),
            None => Duration::from_secs(state.config.tls_reload_poll_secs.max(1)),
        };
        let watcher = Arc::new(crate::tls_manager::TlsWatcher::new(
            cert.clone(),
            key.clone(),
            acme_cfg.as_ref().map(|a| a.names.clone()),
            acme_cfg,
            tls.clone(),
        ));
        supervisor
            .spawn_loop(
                "tls_manager",
                TaskClassification::LongLivedTask,
                watch_interval,
                None,
                move || {
                    let w = watcher.clone();
                    async move { w.tick_once().await }
                },
            )
            .await;

        injector.record_event("listener_bound").await;
        if let Err(e) = injector.on_phase(StartupPhase::ListenerBound).await {
            let _ = supervisor.shutdown().await;
            let _ = runtime.release_mutation_authority().await;
            return Err(e);
        }

        if let Some(tx) = opts.notify_bound_addr {
            let _ = tx.send(addr);
        }

        let handle = axum_server::Handle::new();
        let handle_for_shutdown = handle.clone();
        supervisor
            .spawn(
                "tls_server_shutdown_watcher",
                TaskClassification::PublicServer,
                move |token_tls| async move {
                    tokio::select! {
                        _ = shutdown_signal() => {},
                        _ = token_tls.cancelled() => {},
                        _ = async {
                            if let Some(rx) = shutdown_rx.as_mut() {
                                let _ = rx.await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {},
                    }
                    handle_for_shutdown.graceful_shutdown(Some(shutdown_timeout));
                },
            )
            .await;

        injector.record_event("serving").await;
        injector.on_phase(StartupPhase::Serving).await?;

        if let Err(err) = axum_server::bind_rustls(addr, tls)
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await
        {
            let _ = supervisor.shutdown().await;
            let _ = runtime.release_mutation_authority().await;
            return Err(format!("serve https: {err}"));
        }
    } else {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(err) => {
                let _ = supervisor.shutdown().await;
                let _ = runtime.release_mutation_authority().await;
                return Err(format!("bind listen addr: {err}"));
            }
        };

        let local_addr = listener.local_addr().unwrap_or(addr);
        if let Some(tx) = opts.notify_bound_addr {
            let _ = tx.send(local_addr);
        }

        injector.record_event("listener_bound").await;
        if let Err(e) = injector.on_phase(StartupPhase::ListenerBound).await {
            let _ = supervisor.shutdown().await;
            let _ = runtime.release_mutation_authority().await;
            return Err(e);
        }

        injector.record_event("serving").await;
        injector.on_phase(StartupPhase::Serving).await?;

        let server_res = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_signal() => {},
                _ = root_token.cancelled() => {},
                _ = async {
                    if let Some(rx) = shutdown_rx.as_mut() {
                        let _ = rx.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        })
        .await;

        if let Err(err) = server_res {
            let _ = supervisor.shutdown().await;
            let _ = runtime.release_mutation_authority().await;
            return Err(format!("serve http: {err}"));
        }
    }

    injector.record_event("shutdown_started").await;
    let report = supervisor.shutdown().await;
    if !report.success {
        tracing::warn!(
            timed_out = ?report.timed_out_tasks,
            panicked = ?report.panicked_tasks,
            "graceful shutdown completed with warnings"
        );
    }
    let _ = runtime.release_mutation_authority().await;
    injector.record_event("authority_released").await;

    Ok(())
}


async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    };

    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        sigterm.recv().await;
    };

    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }

    tracing::info!("shutdown signal received");
}

