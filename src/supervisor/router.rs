use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::Request,
    middleware::Next,
    response::IntoResponse,
    routing::{any, get, patch, post, put},
};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::OwnedSemaphorePermit;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::trace::TraceLayer;

use crate::app_state::AppState;
use crate::auth;
use crate::http_api::handlers;
use crate::token_rate_limit::{TokenRateLimiter, limit_token_requests};

pub fn build_router(state: AppState) -> Router {
    let v2_body_limit = DefaultBodyLimit::disable();

    let v2 = Router::new()
        .route("/v2", get(handlers::v2_redirect))
        .route("/v2/", get(handlers::ping))
        .route("/v2/{*rest}", any(handlers::v2_dispatch))
        .layer(v2_body_limit)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            concurrency_limit_v2_non_upload,
        ));

    let meta = Router::new()
        .route("/_meta/whoami", get(crate::http_api::catalog::meta_whoami))
        .route(
            "/_meta/catalog",
            get(crate::http_api::catalog::meta_catalog),
        )
        .route("/_meta/orgs", get(crate::http_api::catalog::meta_orgs))
        .route(
            "/_meta/orgs/{org}/repos",
            get(crate::http_api::catalog::meta_org_repos),
        )
        .route(
            "/_meta/repos/{*name}",
            get(crate::http_api::catalog::meta_repo),
        )
        .route(
            "/_meta/tags/{*name}",
            get(crate::http_api::catalog::meta_repo_tags),
        )
        .route(
            "/_meta/artifacts/{*name}",
            get(crate::http_api::catalog::meta_repo_artifacts),
        );

    // KI-09: knobs live in Config (TOML [token] + env), visible to strict
    // validation and check-config.
    let token_rate_limit_rpm = state.config.token_rate_limit_rpm;
    let token_rate_limit_window_secs = state.config.token_rate_limit_window_secs;

    let token_rate_limiter = if token_rate_limit_rpm == 0 {
        TokenRateLimiter::disabled()
    } else {
        TokenRateLimiter::new(
            token_rate_limit_rpm,
            Duration::from_secs(token_rate_limit_window_secs.max(1)),
        )
    };

    let token = Router::new()
        .route(
            "/token",
            get(crate::http_api::auth_token::token).post(crate::http_api::auth_token::token),
        )
        .layer(axum::middleware::from_fn(move |req, next| {
            let limiter = token_rate_limiter.clone();
            async move { limit_token_requests(limiter, req, next).await }
        }));

    let admin = if state.config.admin_api.enabled {
        Router::new()
            .route(
                "/_admin/gc/health",
                get(crate::http_api::admin::admin_gc_health),
            )
            .route(
                "/_admin/gc/plan",
                post(crate::http_api::admin::admin_gc_plan),
            )
            .route(
                "/_admin/gc/quarantine",
                post(crate::http_api::admin::admin_gc_quarantine),
            )
            .route(
                "/_admin/gc/delete",
                post(crate::http_api::admin::admin_gc_delete),
            )
    } else {
        Router::new()
    };

    let admin_rbac = if state.auth_admin.is_some() {
        Router::new()
            .route(
                "/_admin/users",
                get(crate::http_api::admin_rbac::list_users)
                    .post(crate::http_api::admin_rbac::create_user),
            )
            .route(
                "/_admin/users/{name}",
                patch(crate::http_api::admin_rbac::update_user)
                    .delete(crate::http_api::admin_rbac::delete_user),
            )
            .route(
                "/_admin/groups",
                get(crate::http_api::admin_rbac::list_groups)
                    .post(crate::http_api::admin_rbac::create_group),
            )
            .route(
                "/_admin/groups/{name}",
                put(crate::http_api::admin_rbac::update_group)
                    .delete(crate::http_api::admin_rbac::delete_group),
            )
            .route(
                "/_admin/robots",
                get(crate::http_api::admin_rbac::list_robots)
                    .post(crate::http_api::admin_rbac::create_robot),
            )
            .route(
                "/_admin/robots/{name}",
                patch(crate::http_api::admin_rbac::update_robot)
                    .delete(crate::http_api::admin_rbac::delete_robot),
            )
            .route(
                "/_admin/access",
                get(crate::http_api::admin_rbac::inspect_access),
            )
            .route(
                "/_admin/access/visibility",
                put(crate::http_api::admin_rbac::set_visibility),
            )
    } else {
        Router::new()
    };

    let admin_proxy = if state.proxy_admin.is_some() {
        Router::new()
            .route(
                "/_admin/proxy/upstreams",
                get(crate::http_api::admin_proxy::list_upstreams)
                    .post(crate::http_api::admin_proxy::create_upstream),
            )
            .route(
                "/_admin/proxy/upstreams/test",
                post(crate::http_api::admin_proxy::test_upstream),
            )
            .route(
                "/_admin/proxy/upstreams/{id}",
                patch(crate::http_api::admin_proxy::update_upstream)
                    .delete(crate::http_api::admin_proxy::delete_upstream),
            )
            .route(
                "/_admin/proxy/upstreams/{id}/purge",
                post(crate::http_api::admin_proxy::purge_upstream),
            )
            .route(
                "/_admin/proxy/repos",
                get(crate::http_api::admin_proxy::list_repo_rules)
                    .put(crate::http_api::admin_proxy::replace_repo_rules),
            )
    } else {
        Router::new()
    };

    let admin_audit = Router::new().route(
        "/_admin/audit",
        get(crate::http_api::admin_audit::list_audit_events),
    );

    let admin_projects = Router::new()
        .route(
            "/_admin/policies",
            get(crate::http_api::admin_projects::get_policies)
                .put(crate::http_api::admin_projects::update_policies),
        )
        .route(
            "/_admin/projects",
            get(crate::http_api::admin_projects::list_projects),
        )
        .route(
            "/_admin/projects/{name}",
            patch(crate::http_api::admin_projects::update_project)
                .delete(crate::http_api::admin_projects::delete_project),
        )
        .route(
            "/_admin/projects/{name}/immutability",
            get(crate::http_api::admin_lifecycle::get_immutability)
                .put(crate::http_api::admin_lifecycle::put_immutability),
        )
        .route(
            "/_admin/projects/{name}/retention",
            get(crate::http_api::admin_lifecycle::get_retention)
                .put(crate::http_api::admin_lifecycle::put_retention),
        )
        .route(
            "/_admin/projects/{name}/retention/run",
            post(crate::http_api::admin_lifecycle::run_retention),
        )
        .route(
            "/_admin/projects/{name}/quota/recalculate",
            post(crate::http_api::admin_lifecycle::recalculate_quota),
        )
        .route(
            "/_meta/projects",
            post(crate::http_api::admin_projects::create_project),
        );

    let probe = Router::new()
        .route("/healthz", get(crate::http_api::health::healthz))
        .route("/readyz", get(crate::http_api::health::readyz))
        .route("/metrics", get(crate::http_api::health::metrics));

    Router::new()
        .merge(probe)
        .merge(token)
        .merge(admin)
        .merge(admin_rbac)
        .merge(admin_proxy)
        .merge(admin_audit)
        .merge(admin_projects)
        .merge(meta)
        .merge(v2)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            ip_concurrency_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state,
            request_timeout_by_path,
        ))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(log_server_errors))
}

async fn log_server_errors(req: Request<axum::body::Body>, next: Next) -> impl IntoResponse {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let start = Instant::now();

    let response = next.run(req).await;
    let status = response.status();

    if status.is_server_error() {
        tracing::error!(
            method = %method,
            path = %path,
            status = %status,
            latency_ms = start.elapsed().as_millis(),
            "request returned 5xx"
        );
    }

    response
}

async fn request_timeout_by_path(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let timeout_secs = if is_streaming_path(&path) {
        state.config.upload_request_timeout_secs
    } else {
        state.config.request_timeout_secs
    };

    if timeout_secs == 0 {
        next.run(req).await
    } else {
        match tokio::time::timeout(Duration::from_secs(timeout_secs), next.run(req)).await {
            Ok(resp) => resp,
            Err(_) => {
                tracing::warn!(%method, path = %path, timeout_secs, "request timed out");
                axum::http::StatusCode::REQUEST_TIMEOUT.into_response()
            }
        }
    }
}

async fn ip_concurrency_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> axum::response::Response {
    let path = req.uri().path();
    if path == "/v2"
        || path == "/v2/"
        || path == "/healthz"
        || path == "/metrics"
        || path.starts_with("/_meta/")
        || path.starts_with("/_admin/gc/health")
    {
        return next.run(req).await;
    }

    let peer_addr = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or_else(|| std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)));

    let effective_ip = crate::request_routing::resolve_trusted_client_ip(
        peer_addr,
        req.headers(),
        &state.config.trusted_proxies,
    );

    match state.ip_limiter.acquire(effective_ip) {
        Ok(guard) => {
            let resp = next.run(req).await;
            drop(guard);
            resp
        }
        Err(()) => {
            tracing::warn!(
                client_ip = %effective_ip,
                peer_ip = %peer_addr,
                max = state.config.max_connections_per_ip,
                "connection limit per IP exceeded"
            );
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", "5")],
                "Too many concurrent requests from your IP",
            )
                .into_response()
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn open_fd_count_linux() -> Option<u64> {
    let rd = std::fs::read_dir("/proc/self/fd").ok()?;
    Some(rd.count() as u64)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn open_fd_count_linux() -> Option<u64> {
    None
}

fn unix_seconds_now() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs(),
        Err(_) => 0,
    }
}

pub(super) async fn concurrency_limit_v2_non_upload(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> axum::response::Response {
    let path = req.uri().path();
    let (is_upload, sem, active_counter, sem_name, sem_limit) = if is_upload_path(path) {
        (
            true,
            state.upload_request_sem.clone(),
            state.active_upload_requests.clone(),
            "upload",
            state.config.max_concurrent_upload_requests,
        )
    } else {
        (
            false,
            state.request_sem.clone(),
            state.active_non_upload_requests.clone(),
            "non_upload",
            state.config.max_concurrent_requests,
        )
    };

    let _permit: OwnedSemaphorePermit = match sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            let now = unix_seconds_now();
            let last = state
                .last_sem_saturation_log_unix_secs
                .load(Ordering::Relaxed);
            if now.saturating_sub(last) >= 10 {
                state
                    .last_sem_saturation_log_unix_secs
                    .store(now, Ordering::Relaxed);
                tracing::warn!(
                    sem = sem_name,
                    is_upload,
                    sem_limit,
                    available_permits = sem.available_permits(),
                    active_non_upload = state.active_non_upload_requests.load(Ordering::Relaxed),
                    active_upload = state.active_upload_requests.load(Ordering::Relaxed),
                    open_fds = open_fd_count_linux(),
                    "concurrency limit reached; waiting for permit"
                );
            }

            return (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [
                    (axum::http::header::RETRY_AFTER, "5"),
                    (axum::http::header::CONNECTION, "close"),
                ],
                "Too many concurrent requests",
            )
                .into_response();
        }
    };

    active_counter.fetch_add(1, Ordering::Relaxed);
    let response = next.run(req).await;
    active_counter.fetch_sub(1, Ordering::Relaxed);

    response
}

fn is_upload_path(path: &str) -> bool {
    matches!(
        crate::http_api::routing::OciRoute::parse(path),
        crate::http_api::routing::OciRoute::UploadInitiate { .. }
            | crate::http_api::routing::OciRoute::UploadSession { .. }
    )
}

fn is_streaming_path(path: &str) -> bool {
    matches!(
        crate::http_api::routing::OciRoute::parse(path),
        crate::http_api::routing::OciRoute::UploadInitiate { .. }
            | crate::http_api::routing::OciRoute::UploadSession { .. }
            | crate::http_api::routing::OciRoute::Blob { .. }
    )
}
