//! Shared HTTP transport helpers for `/_admin/*` endpoints:
//! OCI JSON error envelope, `no-store` JSON responses with optional `ETag`,
//! `If-Match` extraction, and unified audit event recording.

use crate::AppState;
use crate::audit_log::{AuditEventInput, AuditOperation};
use crate::http_api::handlers::{extract_peer_ip, registry_headers};
use axum::{
    body::Body,
    http::{Extensions, HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

pub(crate) fn oci_error(status: StatusCode, code: &str, message: &str) -> Response {
    let payload = serde_json::json!({
        "errors": [{
            "code": code,
            "message": message,
        }]
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let mut headers = registry_headers();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    (status, headers, Body::from(bytes)).into_response()
}

pub(crate) fn json_response(
    status: StatusCode,
    revision: Option<u64>,
    payload: serde_json::Value,
) -> Response {
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => {
            return oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "failed to encode response",
            );
        }
    };
    let mut headers = registry_headers();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    if let Some(rev) = revision
        && let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\""))
    {
        headers.insert(header::ETAG, etag);
    }
    (status, headers, Body::from(bytes)).into_response()
}

pub(crate) fn if_match_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok())
}

pub(crate) fn record_admin_audit(
    state: &AppState,
    headers: &HeaderMap,
    extensions: &Extensions,
    op: AuditOperation,
    actor: &str,
    org: Option<String>,
    detail: Option<String>,
) {
    let Some(ref audit) = state.audit_log else {
        return;
    };
    let mut ev = AuditEventInput::new(op, actor.to_string());
    ev.org = org;
    ev.detail = detail;
    ev.source_ip = audit.extract_source_ip_for_request(headers, extract_peer_ip(extensions));
    audit.record(ev);
}
