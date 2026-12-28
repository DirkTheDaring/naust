//! Thin HTTP transport adapters for managed pull-through proxy & cache endpoints
//! (`/_admin/proxy/upstreams*`, `/_admin/proxy/repos`).
//!
//! All domain invariants, atomic TOML persistence, live snapshot hot-swap, and
//! backend-neutral cache purge live in [`crate::proxy_admin::ManagedProxyService`].

use crate::AppState;
use crate::http_api::handlers::{query_bool, registry_headers, url_encode_component};
use crate::proxy_admin::{
    CreateUpstreamInput, ManagedProxyService, ProxyAdminError, ReplaceRepoRulesInput,
    TestUpstreamInput, UpdateUpstreamInput,
};
use axum::{
    body::Body,
    extract::{Json, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use std::sync::Arc;

fn oci_error(status: StatusCode, code: &str, message: &str) -> Response {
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

fn map_proxy_error(err: ProxyAdminError) -> Response {
    match err {
        ProxyAdminError::BadRequest(msg) => {
            oci_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", &msg)
        }
        ProxyAdminError::NotFound(msg) => oci_error(StatusCode::NOT_FOUND, "NOT_FOUND", &msg),
        ProxyAdminError::Conflict(msg) => oci_error(StatusCode::CONFLICT, "CONFLICT", &msg),
        ProxyAdminError::PreconditionFailed { expected, current } => oci_error(
            StatusCode::PRECONDITION_FAILED,
            "PRECONDITION_FAILED",
            &format!("stale revision: expected \"{expected}\", current is \"{current}\""),
        ),
        ProxyAdminError::Internal(msg) => {
            tracing::error!(error = %msg, "admin proxy operation failed");
            oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "internal server error",
            )
        }
    }
}

fn json_response(status: StatusCode, revision: Option<u64>, payload: serde_json::Value) -> Response {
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

fn require_managed_proxy(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(String, Arc<ManagedProxyService>), Response> {
    let Some(svc) = state.proxy_admin.as_ref().cloned() else {
        return Err(oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "proxy management API is disabled",
        ));
    };
    let actor = crate::auth::authorize_admin_actor(state, headers)?;
    Ok((actor, svc))
}

fn if_match_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
}

pub async fn list_upstreams(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (rev, mut upstreams) = match svc.list_upstreams() {
        Ok(v) => v,
        Err(err) => return map_proxy_error(err),
    };

    let search_q = query
        .get("q")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(256).collect::<String>().to_ascii_lowercase());
    if let Some(ref q) = search_q {
        upstreams.retain(|u| {
            u.id.to_ascii_lowercase().contains(q.as_str())
                || u.base_url.to_ascii_lowercase().contains(q.as_str())
                || u.hosts.iter().any(|h| h.to_ascii_lowercase().contains(q.as_str()))
                || u.path_prefix
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(q.as_str()))
        });
    }

    let total = upstreams.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX).max(1);
    let start_idx = match query.get("last") {
        Some(cursor) => upstreams
            .iter()
            .position(|u| u.id.as_str() > cursor.as_str())
            .unwrap_or(total),
        None => 0,
    };
    let end_idx = start_idx.saturating_add(n).min(total);
    let page: Vec<_> = upstreams
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();

    let mut resp = json_response(
        StatusCode::OK,
        Some(rev),
        serde_json::json!({ "revision": rev, "upstreams": page }),
    );
    if end_idx < total
        && let (Some(n_raw), Some(last_u)) = (n_opt, page.last())
    {
        let mut link = format!(
            "</_admin/proxy/upstreams?n={n_raw}&last={}",
            url_encode_component(&last_u.id)
        );
        if let Some(ref q) = search_q {
            link.push_str(&format!("&q={}", url_encode_component(q)));
        }
        link.push_str(">; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp.headers_mut().insert(header::LINK, v);
        }
    }
    resp
}

fn record_proxy_audit(
    state: &AppState,
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    op: crate::audit_log::AuditOperation,
    actor: &str,
    detail: Option<String>,
) {
    let mut ev = crate::audit_log::AuditEventInput::new(op, actor.to_string());
    ev.detail = detail;
    ev.source_ip = crate::audit_log::extract_source_ip(
        headers,
        crate::http_api::handlers::extract_peer_ip(extensions),
        state.config.audit_log.trust_proxy_headers,
        &state.config.trusted_proxies,
    );
    state.record_audit(ev);
}

pub async fn create_upstream(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateUpstreamInput>,
) -> Response {
    let (actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(ref raw_p) = input.path_prefix {
        let norm = raw_p.trim().trim_matches('/').to_ascii_lowercase();
        if !norm.is_empty() && state.project_snapshot().contains_project(&norm) {
            return oci_error(
                StatusCode::CONFLICT,
                "CONFLICT",
                &format!("path_prefix '{norm}' collides with an existing managed project"),
            );
        }
    }
    match svc.create_upstream(&actor, input, if_match_header(&headers)) {
        Ok((rev, upstream)) => {
            record_proxy_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProxyCreate,
                &actor,
                Some(format!("upstream:{}", upstream.id)),
            );
            json_response(
                StatusCode::CREATED,
                Some(rev),
                serde_json::json!({ "revision": rev, "upstream": upstream }),
            )
        }
        Err(err) => map_proxy_error(err),
    }
}

pub async fn update_upstream(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<String>,
    Json(input): Json<UpdateUpstreamInput>,
) -> Response {
    let (actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(Some(ref raw_p)) = input.path_prefix {
        let norm = raw_p.trim().trim_matches('/').to_ascii_lowercase();
        if !norm.is_empty() && state.project_snapshot().contains_project(&norm) {
            return oci_error(
                StatusCode::CONFLICT,
                "CONFLICT",
                &format!("path_prefix '{norm}' collides with an existing managed project"),
            );
        }
    }
    match svc.update_upstream(&actor, &id, input, if_match_header(&headers)) {
        Ok((rev, upstream)) => {
            record_proxy_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProxyUpdate,
                &actor,
                Some(format!("upstream:{}", upstream.id)),
            );
            json_response(
                StatusCode::OK,
                Some(rev),
                serde_json::json!({ "revision": rev, "upstream": upstream }),
            )
        }
        Err(err) => map_proxy_error(err),
    }
}

pub async fn delete_upstream(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let purge_cache = query_bool(&query, "purge_cache");
    match svc
        .delete_upstream(&actor, &id, purge_cache, if_match_header(&headers))
        .await
    {
        Ok(rev) => {
            record_proxy_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProxyDelete,
                &actor,
                Some(format!("upstream:{id} purge_cache={purge_cache}")),
            );
            let mut h = registry_headers();
            h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            if let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\"")) {
                h.insert(header::ETAG, etag);
            }
            (StatusCode::NO_CONTENT, h).into_response()
        }
        Err(err) => map_proxy_error(err),
    }
}

pub async fn test_upstream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<TestUpstreamInput>,
) -> Response {
    let (_actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.test_upstream(input).await {
        Ok(result) => json_response(StatusCode::OK, None, serde_json::json!(result)),
        Err(err) => map_proxy_error(err),
    }
}

pub async fn list_repo_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let (_actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.list_repo_rules() {
        Ok((rev, repos)) => json_response(
            StatusCode::OK,
            Some(rev),
            serde_json::json!({ "revision": rev, "repos": repos }),
        ),
        Err(err) => map_proxy_error(err),
    }
}

pub async fn replace_repo_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<ReplaceRepoRulesInput>,
) -> Response {
    let (actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.replace_repo_rules(&actor, input, if_match_header(&headers)) {
        Ok((rev, repos)) => {
            record_proxy_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProxyReposUpdate,
                &actor,
                Some(format!("rules={}", repos.len())),
            );
            json_response(
                StatusCode::OK,
                Some(rev),
                serde_json::json!({ "revision": rev, "repos": repos }),
            )
        }
        Err(err) => map_proxy_error(err),
    }
}

pub async fn purge_upstream(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<String>,
) -> Response {
    let (actor, svc) = match require_managed_proxy(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.purge_upstream(&actor, &id).await {
        Ok(res) => {
            record_proxy_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProxyPurge,
                &actor,
                Some(format!(
                    "upstream:{id} purged_entries={} reclaimed_bytes={}",
                    res.purged_entries, res.reclaimed_bytes
                )),
            );
            json_response(StatusCode::OK, None, serde_json::json!(res))
        }
        Err(err) => map_proxy_error(err),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use base64::Engine as _;
    use http::{Method, Request, StatusCode, header};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    fn basic_header(user: &str, pass: &str) -> String {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        format!("Basic {encoded}")
    }

    async fn read_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn setup_managed_proxy_app() -> (
        axum::Router,
        crate::AppState,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();
        let proxy_state_path = dir.path().join("proxy.managed.toml");
        let cfg_path = dir.path().join("config.toml");
        let admin_hash = naust_auth::robot_secrets::hash_robot_secret("admin-pass-123").unwrap();

        std::fs::write(
            &cfg_path,
            format!(
                r#"
[server]
listen_addr = "127.0.0.1:5000"

[auth]
strategy = "both"
anonymous_pull = true
admin_groups = ["admins"]

[auth.users]
enabled = true

[[auth.users.accounts]]
name = "dietmar"
secret_hash = "{admin_hash}"
groups = ["admins"]

[[auth.groups]]
name = "admins"
grants = [{{ repo_prefix = "*", actions = ["pull", "push", "delete"] }}]

[[token.signing_keys]]
kid = "k1"
key = "managed-proxy-test-signing-key-12345"

[admin_api]
proxy_management_enabled = true
proxy_state_path = "{}"

[storage]
backend = "fs"
[storage.fs]
root = "{}"
"#,
                proxy_state_path.display(),
                fs_root.display()
            ),
        )
        .unwrap();

        let cfg = Arc::new(crate::config::Config::from_env_with_files(&[cfg_path]).unwrap());
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root,
            cfg.max_upload_bytes,
        ));
        let state = crate::AppState::new_test(cfg, storage, None);
        let app = crate::supervisor::build_router(state.clone());
        (app, state, proxy_state_path, dir)
    }

    #[tokio::test]
    async fn proxy_crud_hotswap_path_prefix_readonly_test_ssrf_repos_and_purge() {
        let (app, state, proxy_state_path, _dir) = setup_managed_proxy_app();
        assert!(proxy_state_path.exists());
        let auth_hdr = basic_header("dietmar", "admin-pass-123");

        // 1. /_meta/whoami advertises proxy_management_enabled = true
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let whoami = read_json(resp).await;
        assert_eq!(whoami["proxy_management_enabled"], true);

        // 2. Reject reserved id "test" (400) and unreachable upstream with no hosts/path_prefix (400)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":"test","base_url":"https://ghcr.io","hosts":["ghcr.local"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":"orphan","base_url":"https://ghcr.io","hosts":[]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 3. Create upstream 'docker-hub' with host + path_prefix + password (redacted in response)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":"docker-hub","base_url":"https://registry-1.docker.io","hosts":["docker-io.local"],"path_prefix":"dockerhub","username":"u1","password":"super-secret-password","max_cache_bytes":1048576}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let etag1 = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let body = read_json(resp).await;
        assert_eq!(body["upstream"]["id"], "docker-hub");
        assert_eq!(body["upstream"]["has_password"], true);
        assert!(body["upstream"].get("password").is_none());

        // 4. Verify Proxy::decision_for_repo strips path_prefix for upstream_repo while preserving local_repo
        {
            let live = state.proxy_snapshot();
            let rt = live.upstreams.iter().find(|u| u.id == "docker-hub").unwrap();
            let dec = rt.engine.decision_for_repo("dockerhub/library/alpine").unwrap();
            assert_eq!(dec.local_repo.as_str(), "dockerhub/library/alpine");
            assert_eq!(dec.upstream_repo.as_str(), "library/alpine");
        }

        // 5. Write (POST) to path_prefix namespace is rejected with 405 Method Not Allowed
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v2/dockerhub/library/alpine/blobs/uploads/")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        // 6. PATCH reuses redb handle (no lock conflict), clears path_prefix via null, and bumps revision
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/proxy/upstreams/docker-hub")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::IF_MATCH, &etag1)
                    .body(Body::from(r#"{"path_prefix":null,"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let patched = read_json(resp).await;
        assert!(patched["upstream"]["path_prefix"].is_null());
        assert_eq!(patched["upstream"]["enabled"], false);
        assert_eq!(patched["upstream"]["has_password"], true); // omitted password preserved

        // Disabled upstream is skipped by routing
        let mut h = http::HeaderMap::new();
        h.insert(header::HOST, "docker-io.local".parse().unwrap());
        assert!(state.proxy_snapshot().match_request(&h, None).is_none());

        // 7. Stale If-Match on DELETE ?purge_cache=true returns 412 WITHOUT purging
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/proxy/upstreams/docker-hub?purge_cache=true")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::IF_MATCH, &etag1)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // 7b. Credential-exfiltration guard: upstream_id with mismatched base_url host returns 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams/test")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"base_url":"https://attacker.example.com","upstream_id":"docker-hub","block_private_networks":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 8. Test Connection SSRF blocks loopback when block_private_networks = true
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams/test")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"base_url":"https://127.0.0.1:5000","block_private_networks":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let test_res = read_json(resp).await;
        assert_eq!(test_res["reachable"], false);

        // Test Connection succeeds against local mock /v2/ when block_private_networks = false
        let mock_app = axum::Router::new().route("/v2/", axum::routing::get(|| async { StatusCode::OK }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams/test")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"base_url":"http://{addr}","block_private_networks":false}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let test_ok = read_json(resp).await;
        assert_eq!(test_ok["reachable"], true);
        assert_eq!(test_ok["auth_ok"], true);
        assert_eq!(test_ok["status_code"], 200);

        // 9. PUT /_admin/proxy/repos rebuilds live proxies without redb lock error
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/proxy/repos")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"repos":[{"match":"library/*","tag_policy":{"ttl_seconds":600},"eviction":{"keep_tags":["latest"]}}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(state.proxy_snapshot().repo_rules.len(), 1);

        // 10. Manual purge succeeds, and returns 409 when purge_lock is already held
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams/docker-hub/purge")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let lock = state.proxy_snapshot().upstreams[0].purge_lock.clone();
        let _held = lock.lock().await;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams/docker-hub/purge")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        drop(_held);

        // 11. DELETE ?purge_cache=true removes upstream cleanly
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/proxy/upstreams/docker-hub?purge_cache=true")
                    .header(header::AUTHORIZATION, &auth_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(state.proxy_snapshot().upstreams.is_empty());
    }

    #[test]
    fn corrupt_managed_proxy_toml_fails_closed_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("proxy.managed.toml");
        std::fs::write(&state_path, "not valid toml [[[[").unwrap();

        let cfg = Arc::new(crate::config::Config::from_env().unwrap());
        let proxy_live = Arc::new(std::sync::RwLock::new(Arc::new(
            crate::proxy_admin::ProxyLiveState::default(),
        )));

        let err = crate::proxy_admin::ManagedProxyService::open_or_seed(
            state_path,
            cfg,
            proxy_live,
        )
        .err()
        .expect("corrupt proxy.managed.toml must fail closed");
        assert!(err.contains("corrupt") && err.contains(".prev"), "got: {err}");
    }
}
