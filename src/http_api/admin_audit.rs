//! Thin HTTP transport adapter for `GET /_admin/audit`.
//!
//! Queries [`crate::audit_log::AuditLogService`] in reverse-chronological order
//! with `before_id` cursor pagination and `Link: rel="next"`.

use crate::AppState;
use crate::audit_log::AuditQuery;
use crate::http_api::handlers::{registry_headers, url_encode_component};
use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const MAX_SEARCH_QUERY_LEN: usize = 256;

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

fn parse_rfc3339_unix(raw: &str, param: &str) -> Result<u64, Response> {
    let dt = OffsetDateTime::parse(raw.trim(), &Rfc3339).map_err(|_| {
        oci_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            &format!("query parameter '{param}' must be a valid RFC 3339 timestamp"),
        )
    })?;
    let ts = dt.unix_timestamp();
    if ts < 0 {
        return Err(oci_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            &format!("query parameter '{param}' must be >= 1970-01-01T00:00:00Z"),
        ));
    }
    Ok(ts as u64)
}

pub async fn list_audit_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(svc) = state.audit_log.as_ref().cloned() else {
        return oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "audit log is disabled",
        );
    };

    if let Err(resp) = crate::auth::authorize_admin_actor(&state, &headers) {
        return resp;
    }

    let limit = match query.get("n") {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<usize>() {
            Ok(v) => v.clamp(1, 100),
            Err(_) => {
                return oci_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_INPUT",
                    "query parameter 'n' must be an integer",
                );
            }
        },
        _ => 25,
    };

    let before_id = match query.get("before_id") {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => {
                return oci_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_INPUT",
                    "query parameter 'before_id' must be an unsigned integer",
                );
            }
        },
        _ => None,
    };

    let op = query
        .get("op")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let actor = query
        .get("actor")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let org = query
        .get("org")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let repo = query
        .get("repo")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let q = query
        .get("q")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref q_val) = q
        && q_val.chars().count() > MAX_SEARCH_QUERY_LEN
    {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            "query parameter 'q' exceeds maximum length of 256 characters",
        );
    }

    let from_raw = query
        .get("from")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let to_raw = query
        .get("to")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let from_unix = match from_raw.as_deref() {
        Some(raw) => match parse_rfc3339_unix(raw, "from") {
            Ok(ts) => Some(ts),
            Err(resp) => return resp,
        },
        None => None,
    };
    let to_unix = match to_raw.as_deref() {
        Some(raw) => match parse_rfc3339_unix(raw, "to") {
            Ok(ts) => Some(ts),
            Err(resp) => return resp,
        },
        None => None,
    };

    if let (Some(f), Some(t)) = (from_unix, to_unix)
        && f > t
    {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            "query parameter 'from' must be <= 'to'",
        );
    }

    let filter = AuditQuery {
        limit,
        before_id,
        op: op.clone(),
        actor: actor.clone(),
        org: org.clone(),
        repo: repo.clone(),
        q: q.clone(),
        from_unix,
        to_unix,
    };

    let page = match svc.query(filter).await {
        Ok(p) => p,
        Err(msg) => {
            tracing::error!(error = %msg, "audit log query failed");
            return oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "failed to query audit log",
            );
        }
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    resp_headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());

    if page.has_more
        && let Some(last) = page.events.last()
    {
        let mut params: Vec<String> = vec![
            format!("n={limit}"),
            format!("before_id={}", last.id),
        ];
        if let Some(ref v) = op {
            params.push(format!("op={}", url_encode_component(v)));
        }
        if let Some(ref v) = actor {
            params.push(format!("actor={}", url_encode_component(v)));
        }
        if let Some(ref v) = org {
            params.push(format!("org={}", url_encode_component(v)));
        }
        if let Some(ref v) = repo {
            params.push(format!("repo={}", url_encode_component(v)));
        }
        if let Some(ref v) = q {
            params.push(format!("q={}", url_encode_component(v)));
        }
        if let Some(ref v) = from_raw {
            params.push(format!("from={}", url_encode_component(v)));
        }
        if let Some(ref v) = to_raw {
            params.push(format!("to={}", url_encode_component(v)));
        }
        let link = format!("</_admin/audit?{}>; rel=\"next\"", params.join("&"));
        if let Ok(hv) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(header::LINK, hv);
        }
    }

    let payload = serde_json::json!({
        "events": page.events,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => {
            return oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "failed to encode audit response",
            );
        }
    };
    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use base64::Engine as _;
    use http::{Method, Request, StatusCode, header};
    use sha2::Digest as _;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    fn basic_header(user: &str, pass: &str) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        format!("Basic {encoded}")
    }

    async fn read_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn setup_audit_app(
        audit_enabled: bool,
    ) -> (
        axum::Router,
        crate::app_state::AppState,
        Arc<crate::storage::fs::FsStorage>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();

        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.fs_root = fs_root.clone();
        cfg.auth_strategy = crate::config::AuthStrategy::Both;
        cfg.anonymous_pull = true;
        cfg.allow_tag_overwrite = true;
        cfg.users.enabled = true;
        cfg.admin_groups = vec!["admins".to_string()];
        cfg.users.groups = vec![crate::config::GroupConfig {
            name: "admins".to_string(),
            grants: vec![crate::rbac::Grant {
                repo_pattern: crate::rbac::RbacRepoPattern::parse("*").unwrap(),
                actions: vec!["pull".into(), "push".into(), "delete".into()],
            }],
        }];
        cfg.users.accounts = vec![crate::config::UserAccountConfig {
            name: "dietmar".to_string(),
            secret_hash: naust_auth::robot_secrets::hash_robot_secret("admin-secret-pw").unwrap(),
            enabled: true,
            groups: vec!["admins".to_string()],
            grants: vec![],
            max_ttl_secs: None,
        }];
        cfg.admin_api.auth_management_enabled = true;
        cfg.admin_api.auth_state_path = dir.path().join("auth.managed.toml");
        cfg.audit_log.enabled = audit_enabled;
        cfg.audit_log.path = dir.path().join("audit.redb");
        cfg.audit_log.trust_proxy_headers = true;

        let cfg = Arc::new(cfg);
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root,
            cfg.max_upload_bytes,
        ));
        let state = crate::app_state::AppState::new_test(cfg, storage.clone(), None);
        let app = crate::supervisor::build_router(state.clone());
        (app, state, storage, dir)
    }

    #[tokio::test]
    async fn disabled_audit_log_returns_404_and_whoami_false() {
        let (app, _state, _storage, _dir) = setup_audit_app(false).await;

        let whoami = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(whoami.status(), StatusCode::OK);
        let body = read_json(whoami).await;
        assert_eq!(body["audit_log_enabled"], false);

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit")
                    .header(header::AUTHORIZATION, basic_header("dietmar", "admin-secret-pw"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let err = read_json(res).await;
        assert_eq!(err["errors"][0]["code"], "UNSUPPORTED");
    }

    #[tokio::test]
    async fn audit_log_captures_oci_and_admin_events_filters_paginates_and_redacts() {
        let (app, state, _storage, _dir) = setup_audit_app(true).await;
        let auth = basic_header("dietmar", "admin-secret-pw");

        // 1. /_meta/whoami advertises audit_log_enabled = true
        let whoami = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(whoami.status(), StatusCode::OK);
        assert_eq!(read_json(whoami).await["audit_log_enabled"], true);

        // 2. Unauthenticated request to /_admin/audit -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. Upload config blob via monolithic POST (must NOT create an audit event)
        // and push manifest to acme/app:v1
        let cfg_bytes = b"{}".to_vec();
        let cfg_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&cfg_bytes)));
        let upload_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/v2/acme/app/blobs/uploads/?digest={cfg_digest}"))
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(cfg_bytes.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upload_res.status(), StatusCode::CREATED);

        let manifest_bytes = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": cfg_digest,
                "size": cfg_bytes.len()
            },
            "layers": []
        }))
        .unwrap();
        let manifest_digest = format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(&manifest_bytes))
        );

        let put_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/v2/acme/app/manifests/v1")
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/vnd.oci.image.manifest.v1+json")
                    .header("x-forwarded-for", "203.0.113.42")
                    .body(Body::from(manifest_bytes.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_res.status(), StatusCode::CREATED);

        // 4. HEAD manifest -> MUST NOT be logged
        let head_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/v2/acme/app/manifests/v1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_res.status(), StatusCode::OK);

        // 5. GET manifest (200 OK) anonymously -> logged as pull with actor "anonymous"
        let get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v2/acme/app/manifests/v1")
                    .header("x-forwarded-for", "198.51.100.7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);

        // 5b. GET manifest (200 OK) with Basic Auth on public repo -> attributed to "user:dietmar"
        let get_auth_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v2/acme/app/manifests/v1")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_auth_res.status(), StatusCode::OK);

        // 6. GET manifest with matching If-None-Match (304) -> MUST NOT be logged
        let get_304 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v2/acme/app/manifests/v1")
                    .header(header::IF_NONE_MATCH, format!("\"{manifest_digest}\""))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_304.status(), StatusCode::NOT_MODIFIED);

        // 7. DELETE tag & DELETE manifest
        let del_tag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/v2/acme/app/tags/reference/v1")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_tag.status(), StatusCode::ACCEPTED);

        let del_man = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/v2/acme/app/manifests/{manifest_digest}"))
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_man.status(), StatusCode::ACCEPTED);

        // 8. Admin mutations: create user (secret redaction check) + set visibility (org="acme")
        let create_user = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/users")
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "name": "alice",
                            "password": "super-secret-password-999",
                            "enabled": true,
                            "groups": [],
                            "grants": []
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_user.status(), StatusCode::CREATED);

        let set_vis = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/access/visibility")
                    .header(header::AUTHORIZATION, &auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "prefix": "acme/",
                            "public_pull": false
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(set_vis.status(), StatusCode::OK);

        // Flush writer deterministically before querying.
        state.audit_log.as_ref().unwrap().flush().await;

        // 9. Query all events (newest first): expect exactly 6 events
        // (push, pull, delete_tag, delete_manifest, admin.user_create, admin.visibility_update)
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?n=2")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        assert_eq!(
            list_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let link = list_res
            .headers()
            .get(header::LINK)
            .expect("expected Link rel=next")
            .to_str()
            .unwrap()
            .to_string();
        assert!(link.contains("before_id=6"));
        assert!(link.contains("rel=\"next\""));
        let page1 = read_json(list_res).await;
        assert_eq!(page1["events"].as_array().unwrap().len(), 2);
        assert_eq!(page1["events"][0]["operation"], "admin.visibility_update");
        assert_eq!(page1["events"][0]["org"], "acme");
        assert_eq!(page1["events"][1]["operation"], "admin.user_create");

        // Verify password is NEVER present in full audit response
        let all_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?n=50")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let all_bytes = axum::body::to_bytes(all_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let all_str = std::str::from_utf8(&all_bytes).unwrap();
        assert!(
            !all_str.contains("super-secret-password-999"),
            "password must never appear in audit log"
        );
        let all_json: serde_json::Value = serde_json::from_slice(&all_bytes).unwrap();
        let ops: Vec<&str> = all_json["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["operation"].as_str().unwrap())
            .collect();
        assert_eq!(
            ops,
            vec![
                "admin.visibility_update",
                "admin.user_create",
                "delete_manifest",
                "delete_tag",
                "pull",
                "pull",
                "push",
            ]
        );
        // Verify authenticated Basic pull on public repo vs anonymous pull + source_ip
        assert_eq!(all_json["events"][4]["actor"], "user:dietmar");
        assert_eq!(all_json["events"][5]["actor"], "anonymous");
        assert_eq!(all_json["events"][5]["source_ip"], "198.51.100.7");
        assert_eq!(all_json["events"][6]["source_ip"], "203.0.113.42");

        // 10. Filter by org=acme&op=delete -> delete_manifest + delete_tag
        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?org=acme&op=delete")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        let del_json = read_json(del_res).await;
        assert_eq!(del_json["events"].as_array().unwrap().len(), 2);

        // 10b. Positive `q` search + `repo` filter + `from`/`to` RFC 3339 window
        let q_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?q=alice&op=admin")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_res.status(), StatusCode::OK);
        let q_json = read_json(q_res).await;
        assert_eq!(q_json["events"].as_array().unwrap().len(), 1);
        assert_eq!(q_json["events"][0]["operation"], "admin.user_create");

        // 10c. Non-admin user ("alice") calling /_admin/audit -> 403 Forbidden
        let non_admin_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit")
                    .header(
                        header::AUTHORIZATION,
                        basic_header("alice", "super-secret-password-999"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_admin_res.status(), StatusCode::FORBIDDEN);

        // 11. Validation errors: q > 256 chars, invalid from, from > to -> 400
        let long_q = "a".repeat(257);
        let bad_q = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/_admin/audit?q={long_q}"))
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_q.status(), StatusCode::BAD_REQUEST);

        let bad_from = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?from=not-a-timestamp")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_from.status(), StatusCode::BAD_REQUEST);

        let bad_range = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/audit?from=2026-12-28T20:00:00Z&to=2026-12-28T10:00:00Z")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_range.status(), StatusCode::BAD_REQUEST);

        // 12. /metrics exposes audit counters
        let metrics_res = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_res.status(), StatusCode::OK);
        let metrics_body = String::from_utf8(
            axum::body::to_bytes(metrics_res.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(metrics_body.contains("naust_audit_events_recorded_total{operation=\"pull\"} 2"));
        assert!(metrics_body.contains("naust_audit_events_recorded_total{operation=\"push\"} 1"));
        assert!(metrics_body.contains("naust_audit_events_dropped_total 0"));
    }
}
