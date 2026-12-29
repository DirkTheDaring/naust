//! Process probes. These routes sit outside `/v2` auth: a registry that
//! challenges anonymous clients with 401 is still ready to serve (ADR-017).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use std::sync::atomic::Ordering;

use crate::app_state::{AppState, AuthMetrics};

pub async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, json_headers(), r#"{"status":"ok"}"#)
}

pub async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(ref idx) = state.ref_index
        && idx.check_health().is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            json_headers(),
            r#"{"status":"not_ready","reason":"ref_index_unhealthy"}"#,
        );
    }
    (StatusCode::OK, json_headers(), r#"{"status":"ready"}"#)
}

pub async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    let ref_index_healthy = state
        .ref_index
        .as_ref()
        .map(|idx| idx.check_health().is_ok())
        .unwrap_or(true);
    let mut body = render_metrics_full(
        &state.auth_metrics,
        state.active_non_upload_requests.load(Ordering::Relaxed),
        state.active_upload_requests.load(Ordering::Relaxed),
        state.is_high_pressure.load(Ordering::Relaxed),
        state.gc_service.is_some(),
        state.ref_index.is_some(),
        ref_index_healthy,
    );
    if let Some(ref audit) = state.audit_log {
        body.push_str(&render_audit_metrics(audit.metrics()));
    }
    (StatusCode::OK, prometheus_headers(), body)
}

pub(crate) fn render_audit_metrics(metrics: &crate::audit_log::AuditMetrics) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    out.push_str(
        "# HELP naust_audit_events_recorded_total Persistent audit events recorded by operation.\n",
    );
    out.push_str("# TYPE naust_audit_events_recorded_total counter\n");
    for &op in crate::audit_log::AuditOperation::ALL {
        let _ = writeln!(
            out,
            "naust_audit_events_recorded_total{{operation=\"{}\"}} {}",
            op.as_str(),
            metrics.recorded_count(op)
        );
    }
    out.push_str("# HELP naust_audit_events_dropped_total Audit events dropped because the async buffer was full.\n");
    out.push_str("# TYPE naust_audit_events_dropped_total counter\n");
    let _ = writeln!(
        out,
        "naust_audit_events_dropped_total {}",
        metrics.dropped_total()
    );
    out
}

#[allow(dead_code)]
pub(crate) fn render_metrics(
    metrics: &AuthMetrics,
    active_non_upload: u64,
    active_upload: u64,
) -> String {
    render_metrics_full(
        metrics,
        active_non_upload,
        active_upload,
        false,
        false,
        false,
        true,
    )
}

pub(crate) fn render_metrics_full(
    metrics: &AuthMetrics,
    active_non_upload: u64,
    active_upload: u64,
    high_pressure: bool,
    gc_enabled: bool,
    ref_index_enabled: bool,
    ref_index_healthy: bool,
) -> String {
    format!(
        "\
# HELP naust_token_issued_total Bearer tokens minted by /token.\n\
# TYPE naust_token_issued_total counter\n\
naust_token_issued_total {issued}\n\
# HELP naust_token_denied_total Token requests denied before a token was minted.\n\
# TYPE naust_token_denied_total counter\n\
naust_token_denied_total {denied}\n\
# HELP naust_token_internal_error_total Token requests that failed while minting.\n\
# TYPE naust_token_internal_error_total counter\n\
naust_token_internal_error_total {errors}\n\
# HELP naust_oidc_token_exchanges_total Federated OIDC JWTs exchanged for Naust bearer tokens.\n\
# TYPE naust_oidc_token_exchanges_total counter\n\
naust_oidc_token_exchanges_total {oidc_exchanges}\n\
# HELP naust_oidc_token_denied_total Federated OIDC token exchange requests denied.\n\
# TYPE naust_oidc_token_denied_total counter\n\
naust_oidc_token_denied_total {oidc_denied}\n\
# HELP naust_auth_config_reloads_total Successful live RBAC/auth configuration reloads.\n\
# TYPE naust_auth_config_reloads_total counter\n\
naust_auth_config_reloads_total {auth_reloads}\n\
# HELP naust_auth_config_reload_errors_total Failed live RBAC/auth configuration reloads.\n\
# TYPE naust_auth_config_reload_errors_total counter\n\
naust_auth_config_reload_errors_total {auth_reload_errors}\n\
# HELP naust_gc_runs_total Completed scheduled blob GC cleanup runs.\n\
# TYPE naust_gc_runs_total counter\n\
naust_gc_runs_total {gc_runs}\n\
# HELP naust_gc_blobs_quarantined_total Blobs quarantined by scheduled GC runs.\n\
# TYPE naust_gc_blobs_quarantined_total counter\n\
naust_gc_blobs_quarantined_total {gc_quarantined}\n\
# HELP naust_gc_blobs_deleted_total Blobs permanently deleted by scheduled GC runs.\n\
# TYPE naust_gc_blobs_deleted_total counter\n\
naust_gc_blobs_deleted_total {gc_deleted}\n\
# HELP naust_gc_errors_total Failed scheduled blob GC runs.\n\
# TYPE naust_gc_errors_total counter\n\
naust_gc_errors_total {gc_errors}\n\
# HELP naust_uploads_reaped_total Expired upload sessions and receipts cleaned by the upload reaper.\n\
# TYPE naust_uploads_reaped_total counter\n\
naust_uploads_reaped_total {uploads_reaped}\n\
# HELP naust_active_non_upload_requests Non-upload HTTP requests currently in flight.\n\
# TYPE naust_active_non_upload_requests gauge\n\
naust_active_non_upload_requests {active_non_upload}\n\
# HELP naust_active_upload_requests Upload HTTP requests currently in flight.\n\
# TYPE naust_active_upload_requests gauge\n\
naust_active_upload_requests {active_upload}\n\
# HELP naust_high_pressure_mode Whether adaptive Slowloris high-pressure defense is active (0 or 1).\n\
# TYPE naust_high_pressure_mode gauge\n\
naust_high_pressure_mode {high_pressure}\n\
# HELP naust_gc_enabled Whether online blob garbage collection is enabled (0 or 1).\n\
# TYPE naust_gc_enabled gauge\n\
naust_gc_enabled {gc_enabled}\n\
# HELP naust_ref_index_enabled Whether the redb reference index is enabled (0 or 1).\n\
# TYPE naust_ref_index_enabled gauge\n\
naust_ref_index_enabled {ref_index_enabled}\n\
# HELP naust_ref_index_healthy Whether the redb reference index passes health checks (0 or 1).\n\
# TYPE naust_ref_index_healthy gauge\n\
naust_ref_index_healthy {ref_index_healthy}\n",
        issued = metrics.token_issued_total(),
        denied = metrics.token_denied_total(),
        errors = metrics.token_internal_error_total(),
        oidc_exchanges = metrics.oidc_token_exchanges_total(),
        oidc_denied = metrics.oidc_token_denied_total(),
        auth_reloads = metrics.auth_config_reloads_total(),
        auth_reload_errors = metrics.auth_config_reload_errors_total(),
        gc_runs = metrics.gc_runs_total(),
        gc_quarantined = metrics.gc_blobs_quarantined_total(),
        gc_deleted = metrics.gc_blobs_deleted_total(),
        gc_errors = metrics.gc_errors_total(),
        uploads_reaped = metrics.uploads_reaped_total(),
        active_non_upload = active_non_upload,
        active_upload = active_upload,
        high_pressure = u8::from(high_pressure),
        gc_enabled = u8::from(gc_enabled),
        ref_index_enabled = u8::from(ref_index_enabled),
        ref_index_healthy = u8::from(ref_index_healthy),
    )
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers
}

fn prometheus_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "text/plain; version=0.0.4; charset=utf-8".parse().unwrap(),
    );
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_text_exposes_token_counters_and_in_flight_gauges() {
        let metrics = AuthMetrics::default();
        metrics.inc_token_issued();
        metrics.inc_token_denied();
        metrics.inc_token_denied();
        metrics.inc_oidc_token_exchanges();
        metrics.inc_auth_config_reloads();
        metrics.record_gc_run(4, 2);
        metrics.add_uploads_reaped(3);
        let body = render_metrics_full(&metrics, 3, 1, true, true, true, true);
        assert!(body.contains("naust_token_issued_total 1\n"));
        assert!(body.contains("naust_token_denied_total 2\n"));
        assert!(body.contains("naust_token_internal_error_total 0\n"));
        assert!(body.contains("naust_oidc_token_exchanges_total 1\n"));
        assert!(body.contains("naust_oidc_token_denied_total 0\n"));
        assert!(body.contains("naust_auth_config_reloads_total 1\n"));
        assert!(body.contains("naust_auth_config_reload_errors_total 0\n"));
        assert!(body.contains("naust_gc_runs_total 1\n"));
        assert!(body.contains("naust_gc_blobs_quarantined_total 4\n"));
        assert!(body.contains("naust_gc_blobs_deleted_total 2\n"));
        assert!(body.contains("naust_gc_errors_total 0\n"));
        assert!(body.contains("naust_uploads_reaped_total 3\n"));
        assert!(body.contains("naust_active_non_upload_requests 3\n"));
        assert!(body.contains("naust_active_upload_requests 1\n"));
        assert!(body.contains("naust_high_pressure_mode 1\n"));
        assert!(body.contains("naust_gc_enabled 1\n"));
        assert!(body.contains("naust_ref_index_enabled 1\n"));
        assert!(body.contains("naust_ref_index_healthy 1\n"));
        assert!(!body.contains("repository"));
    }
}
