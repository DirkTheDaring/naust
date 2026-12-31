//! Thin HTTP transport adapters for managed RBAC & visibility endpoints
//! (`/_admin/users`, `/_admin/groups`, `/_admin/robots`, `/_admin/access`).
//!
//! All domain invariants, atomic TOML persistence, Argon2id hashing, and
//! optimistic concurrency live in [`crate::auth_admin::ManagedAuthService`].

use crate::AppState;
use crate::auth_admin::{
    AuthAdminError, CreateGroupInput, CreateRobotInput, CreateUserInput, ManagedAuthService,
    SetVisibilityInput, UpdateGroupInput, UpdateRobotInput, UpdateUserInput,
};
use crate::http_api::admin_common::{
    if_match_header, json_response as admin_json_response, oci_error, record_admin_audit,
};
use crate::http_api::handlers::{query_bool, registry_headers, url_encode_component};
use axum::{
    extract::{Json, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use std::sync::Arc;

fn map_admin_error(err: AuthAdminError) -> Response {
    match err {
        AuthAdminError::BadRequest(msg) => {
            oci_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", &msg)
        }
        AuthAdminError::NotFound(msg) => oci_error(StatusCode::NOT_FOUND, "NOT_FOUND", &msg),
        AuthAdminError::Conflict(msg) => oci_error(StatusCode::CONFLICT, "CONFLICT", &msg),
        AuthAdminError::PreconditionFailed { expected, current } => oci_error(
            StatusCode::PRECONDITION_FAILED,
            "PRECONDITION_FAILED",
            &format!("stale revision: expected \"{expected}\", current is \"{current}\""),
        ),
        AuthAdminError::Internal(msg) => {
            tracing::error!(error = %msg, "admin RBAC operation failed");
            oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "internal server error",
            )
        }
    }
}

fn json_response(status: StatusCode, revision: u64, payload: serde_json::Value) -> Response {
    admin_json_response(status, Some(revision), payload)
}

fn require_managed_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(String, Arc<ManagedAuthService>), Response> {
    let Some(svc) = state.auth_admin.as_ref().cloned() else {
        return Err(oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "auth management API is disabled",
        ));
    };
    let actor = crate::auth::authorize_admin_actor(state, headers)?;
    Ok((actor, svc))
}

fn normalized_search_q(query: &HashMap<String, String>) -> Option<String> {
    let raw = query.get("q")?.trim();
    if raw.is_empty() {
        return None;
    }
    let capped: String = raw.chars().take(256).collect();
    Some(capped.to_ascii_lowercase())
}

fn paginate_named<T, F>(
    mut items: Vec<T>,
    name_of: F,
    query: &HashMap<String, String>,
    base_path: &str,
) -> (Vec<T>, Option<String>)
where
    F: Fn(&T) -> &str,
{
    let search_q = normalized_search_q(query);
    if let Some(ref q) = search_q {
        items.retain(|item| name_of(item).to_ascii_lowercase().contains(q.as_str()));
    }
    let total = items.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX).max(1);
    let start_idx = match query.get("last") {
        Some(cursor) => items
            .iter()
            .position(|item| name_of(item) > cursor.as_str())
            .unwrap_or(total),
        None => 0,
    };
    let end_idx = start_idx.saturating_add(n).min(total);
    let page: Vec<T> = items
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    let link = if end_idx < total
        && let (Some(n_raw), Some(last_item)) = (n_opt, page.last())
    {
        let mut l = format!(
            "<{base_path}?n={n_raw}&last={}",
            url_encode_component(name_of(last_item))
        );
        if let Some(ref q) = search_q {
            l.push_str(&format!("&q={}", url_encode_component(q)));
        }
        l.push_str(">; rel=\"next\"");
        Some(l)
    } else {
        None
    };
    (page, link)
}

fn with_optional_link(mut resp: Response, link: Option<String>) -> Response {
    if let Some(l) = link
        && let Ok(v) = http::HeaderValue::from_str(&l)
    {
        resp.headers_mut().insert(header::LINK, v);
    }
    resp
}

// --- Users ---

pub async fn list_users(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (rev, users) = svc.list_users().await;
    let (page, link) = paginate_named(users, |u| u.name.as_str(), &query, "/_admin/users");
    let resp = json_response(
        StatusCode::OK,
        rev,
        serde_json::json!({ "revision": rev, "users": page }),
    );
    with_optional_link(resp, link)
}

pub async fn create_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateUserInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .create_user(&actor, input, if_match_header(&headers))
        .await
    {
        Ok((rev, user)) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminUserCreate,
                &actor,
                None,
                Some(format!("user:{}", user.name)),
            );
            json_response(
                StatusCode::CREATED,
                rev,
                serde_json::json!({ "revision": rev, "user": user }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn update_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(input): Json<UpdateUserInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .update_user(&actor, &name, input, if_match_header(&headers))
        .await
    {
        Ok((rev, user)) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminUserUpdate,
                &actor,
                None,
                Some(format!("user:{}", user.name)),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({ "revision": rev, "user": user }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn delete_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .delete_user(&actor, &name, if_match_header(&headers))
        .await
    {
        Ok(rev) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminUserDelete,
                &actor,
                None,
                Some(format!("user:{name}")),
            );
            let mut h = registry_headers();
            h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            if let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\"")) {
                h.insert(header::ETAG, etag);
            }
            (StatusCode::NO_CONTENT, h).into_response()
        }
        Err(err) => map_admin_error(err),
    }
}

// --- Groups ---

pub async fn list_groups(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (rev, groups) = svc.list_groups().await;
    let (page, link) = paginate_named(groups, |g| g.name.as_str(), &query, "/_admin/groups");
    let resp = json_response(
        StatusCode::OK,
        rev,
        serde_json::json!({ "revision": rev, "groups": page }),
    );
    with_optional_link(resp, link)
}

pub async fn create_group(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateGroupInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .create_group(&actor, input, if_match_header(&headers))
        .await
    {
        Ok((rev, group)) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminGroupCreate,
                &actor,
                None,
                Some(format!("group:{}", group.name)),
            );
            json_response(
                StatusCode::CREATED,
                rev,
                serde_json::json!({ "revision": rev, "group": group }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn update_group(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(input): Json<UpdateGroupInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .update_group(&actor, &name, input, if_match_header(&headers))
        .await
    {
        Ok((rev, group)) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminGroupUpdate,
                &actor,
                None,
                Some(format!("group:{}", group.name)),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({ "revision": rev, "group": group }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn delete_group(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let force = query_bool(&query, "force");
    match svc
        .delete_group(&actor, &name, force, if_match_header(&headers))
        .await
    {
        Ok(rev) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminGroupDelete,
                &actor,
                None,
                Some(format!("group:{name}")),
            );
            let mut h = registry_headers();
            h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            if let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\"")) {
                h.insert(header::ETAG, etag);
            }
            (StatusCode::NO_CONTENT, h).into_response()
        }
        Err(err) => map_admin_error(err),
    }
}

// --- Robots ---

pub async fn list_robots(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (rev, robots) = svc.list_robots().await;
    let (page, link) = paginate_named(robots, |r| r.name.as_str(), &query, "/_admin/robots");
    let resp = json_response(
        StatusCode::OK,
        rev,
        serde_json::json!({ "revision": rev, "robots": page }),
    );
    with_optional_link(resp, link)
}

async fn ensure_projects_for_robot_grants(
    state: &AppState,
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    actor: &str,
    grant_prefixes: Vec<String>,
) {
    let Some(proj_svc) = state.project_admin.clone() else {
        return;
    };
    if grant_prefixes.is_empty() {
        return;
    }
    let auth_live = state.auth_live.clone();
    let auth_admin = state.auth_admin.clone();
    let proxy_live = state.proxy_live.clone();
    let actor_owned = actor.to_string();

    let result = tokio::task::spawn_blocking(move || {
        proj_svc.ensure_projects_for_grants(
            &grant_prefixes,
            &actor_owned,
            &auth_live,
            auth_admin.as_deref(),
            &proxy_live,
        )
    })
    .await;

    match result {
        Ok(Ok(created)) => {
            for project_name in created {
                record_admin_audit(
                    state,
                    headers,
                    extensions,
                    crate::audit_log::AuditOperation::AdminProjectCreate,
                    actor,
                    Some(project_name.clone()),
                    Some(format!("project:{project_name}")),
                );
            }
        }
        Ok(Err(err)) => {
            tracing::warn!(
                actor,
                error = ?err,
                "failed to auto-create managed project(s) for robot grants"
            );
        }
        Err(join_err) => {
            tracing::error!(
                actor,
                error = %join_err,
                "blocking task panicked while auto-creating managed project(s) for robot grants"
            );
        }
    }
}

pub async fn create_robot(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateRobotInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let grant_prefixes: Vec<String> = input.grants.iter().map(|g| g.repo_prefix.clone()).collect();
    match svc
        .create_robot(&actor, input, if_match_header(&headers))
        .await
    {
        Ok((_rev, robot)) => {
            ensure_projects_for_robot_grants(&state, &headers, &extensions, &actor, grant_prefixes)
                .await;
            let rev = svc.current_revision();
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminRobotCreate,
                &actor,
                None,
                Some(format!("robot:{}", robot.name)),
            );
            json_response(
                StatusCode::CREATED,
                rev,
                serde_json::json!({ "revision": rev, "robot": robot }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn update_robot(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(input): Json<UpdateRobotInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let is_rotate = input.rotate_secret.unwrap_or(false);
    let grant_prefixes: Vec<String> = input
        .grants
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|g| g.repo_prefix.clone())
        .collect();
    match svc
        .update_robot(&actor, &name, input, if_match_header(&headers))
        .await
    {
        Ok((_rev, robot)) => {
            if !grant_prefixes.is_empty() {
                ensure_projects_for_robot_grants(
                    &state,
                    &headers,
                    &extensions,
                    &actor,
                    grant_prefixes,
                )
                .await;
            }
            let rev = svc.current_revision();
            let op = if is_rotate {
                crate::audit_log::AuditOperation::AdminRobotRotate
            } else {
                crate::audit_log::AuditOperation::AdminRobotUpdate
            };
            let robot_name = robot
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(name.as_str());
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                op,
                &actor,
                None,
                Some(format!("robot:{robot_name}")),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({ "revision": rev, "robot": robot }),
            )
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn delete_robot(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .delete_robot(&actor, &name, if_match_header(&headers))
        .await
    {
        Ok(rev) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminRobotDelete,
                &actor,
                None,
                Some(format!("robot:{name}")),
            );
            let mut h = registry_headers();
            h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            if let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\"")) {
                h.insert(header::ETAG, etag);
            }
            (StatusCode::NO_CONTENT, h).into_response()
        }
        Err(err) => map_admin_error(err),
    }
}

// --- Access & Visibility ---

pub async fn inspect_access(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(prefix) = query.get("prefix") else {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "INVALID_INPUT",
            "query parameter 'prefix' is required",
        );
    };
    match svc.inspect_access(prefix).await {
        Ok(dto) => {
            let rev = dto.revision;
            json_response(StatusCode::OK, rev, serde_json::json!(dto))
        }
        Err(err) => map_admin_error(err),
    }
}

pub async fn set_visibility(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<SetVisibilityInput>,
) -> Response {
    let (actor, svc) = match require_managed_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc
        .set_visibility(&actor, input, if_match_header(&headers))
        .await
    {
        Ok((rev, prefix, public_pull, source)) => {
            let vis_org = prefix
                .trim()
                .trim_matches('/')
                .split('/')
                .next()
                .filter(|s| !s.is_empty() && *s != "*")
                .map(|s| s.to_string());
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminVisibilityUpdate,
                &actor,
                vis_org,
                Some(format!("prefix={prefix} public_pull={public_pull}")),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({
                    "revision": rev,
                    "prefix": prefix,
                    "public_pull": public_pull,
                    "visibility_source": source.as_str(),
                }),
            )
        }
        Err(err) => map_admin_error(err),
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
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        format!("Basic {encoded}")
    }

    async fn read_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn setup_managed_app() -> (
        axum::Router,
        crate::AppState,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();
        let state_path = dir.path().join("auth.managed.toml");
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
private_name_prefixes = ["secret"]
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
key = "managed-rbac-test-signing-key-12345"

[admin_api]
auth_management_enabled = true
auth_state_path = "{}"

[storage]
backend = "fs"
[storage.fs]
root = "{}"
"#,
                state_path.display(),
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
        (app, state, state_path, dir)
    }

    async fn mint_token(
        app: &axum::Router,
        user: &str,
        pass: &str,
        scopes: &[&str],
    ) -> (StatusCode, serde_json::Value) {
        let qs = scopes
            .iter()
            .map(|s| format!("scope={s}"))
            .collect::<Vec<_>>()
            .join("&");
        let uri = format!("/token?service=naust&{qs}");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, basic_header(user, pass))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = read_json(resp).await;
        (status, body)
    }

    #[tokio::test]
    async fn full_rbac_crud_last_admin_etag_visibility_revocation_and_sighup_overlay() {
        let (app, state, state_path, _dir) = setup_managed_app();
        assert!(
            state_path.exists(),
            "auth.managed.toml must be seeded on startup"
        );

        // 1. Admin mints registry:admin:* token and checks /_meta/whoami
        let (st, tok_body) =
            mint_token(&app, "dietmar", "admin-pass-123", &["registry:admin:*"]).await;
        assert_eq!(st, StatusCode::OK);
        let admin_tok = tok_body["token"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let whoami = read_json(resp).await;
        assert_eq!(whoami["is_admin"], true);
        assert_eq!(whoami["auth_management_enabled"], true);

        // 2. Last-admin guard: deleting dietmar fails with 409
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/users/dietmar")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // 3. Create group 'devs' and user 'alice'
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/groups")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "name": "devs",
                            "grants": [{ "repo_prefix": "acme/", "actions": ["pull", "push"] }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let etag_after_group = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let mut prev_os = state_path.as_os_str().to_os_string();
        prev_os.push(".prev");
        assert!(std::path::PathBuf::from(prev_os).exists());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/users")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::IF_MATCH, &etag_after_group)
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "name": "alice",
                            "password": "alice-secret-password",
                            "enabled": true,
                            "groups": ["devs"],
                            "grants": [],
                            "max_ttl_secs": 600
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created_user = read_json(resp).await;
        assert!(created_user["user"].get("secret_hash").is_none());

        // 4. Stale If-Match returns 412 Precondition Failed
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/users/alice")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::IF_MATCH, &etag_after_group)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // 5. Non-admin alice cannot mint registry:admin:* (403) and cannot call /_admin/users (403)
        let (st, _) = mint_token(
            &app,
            "alice",
            "alice-secret-password",
            &["registry:admin:*"],
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, alice_tok_body) = mint_token(
            &app,
            "alice",
            "alice-secret-password",
            &["repository:acme/app:pull,push"],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let alice_tok = alice_tok_body["token"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/users")
                    .header(header::AUTHORIZATION, format!("Bearer {alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 6. Per-prefix visibility: make acme/ private
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/access/visibility")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prefix":"acme/","public_pull":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.auth_snapshot().is_repo_private("acme/app"));

        // Alice's Bearer token works for private acme/app BEFORE disabling alice
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/acme/app")
                    .header(header::AUTHORIZATION, format!("Bearer {alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 7. Instant Bearer revocation + clearing max_ttl_secs via explicit null
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/users/alice")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"enabled":false,"max_ttl_secs":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let patched_alice = read_json(resp).await;
        assert!(patched_alice["user"]["max_ttl_secs"].is_null());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/acme/app")
                    .header(header::AUTHORIZATION, format!("Bearer {alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 8. Access inspect + inherit reset (null)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/access?prefix=acme/")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let acc = read_json(resp).await;
        assert_eq!(acc["public_pull"], false);
        assert_eq!(acc["visibility_source"], "explicit_private");
        assert!(
            acc["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["name"] == "devs")
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/access/visibility")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"prefix":"acme/","public_pull":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!state.auth_snapshot().is_repo_private("acme/app"));

        // 9. Delete group referenced by alice: 409 without ?force=true, 204 with ?force=true
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/groups/devs")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/groups/devs?force=true")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // 10. Robot CRUD: secret returned once on POST, works for /token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/robots")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"ci-bot","grants":[{"repo_prefix":"acme/","actions":["pull","push"]}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let robot_created = read_json(resp).await;
        let robot_secret = robot_created["robot"]["secret"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(robot_secret.starts_with("naust_"));

        let (st, _) =
            mint_token(&app, "ci-bot", &robot_secret, &["repository:acme/app:push"]).await;
        assert_eq!(st, StatusCode::OK);

        // 11. SIGHUP reload preserves UI-managed alice & ci-bot from auth.managed.toml
        crate::supervisor::reload_auth_from_config_paths(&state)
            .expect("SIGHUP reload must preserve managed overlay");
        let snap = state.auth_snapshot();
        assert!(snap.users.accounts.iter().any(|u| u.name == "alice"));
        assert!(snap.robots.accounts.iter().any(|r| r.name == "ci-bot"));
    }

    #[test]
    fn corrupt_managed_auth_toml_fails_closed_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("auth.managed.toml");
        std::fs::write(&state_path, "this is not valid toml [[[[").unwrap();

        let cfg = crate::config::Config::from_env().unwrap();
        let auth_live = Arc::new(std::sync::RwLock::new(Arc::new(
            naust_auth::AuthConfig::from(&cfg),
        )));
        let metrics = Arc::new(crate::app_state::AuthMetrics::default());

        let err =
            crate::auth_admin::ManagedAuthService::open_or_seed(state_path, auth_live, metrics)
                .err()
                .expect("corrupt auth.managed.toml must fail closed on startup");
        assert!(
            err.contains("corrupt") && err.contains(".prev"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn revocation_persists_across_simulated_restart() {
        let (app, state, state_path, _dir) = setup_managed_app();
        let (st, tok_body) =
            mint_token(&app, "dietmar", "admin-pass-123", &["registry:admin:*"]).await;
        assert_eq!(st, StatusCode::OK);
        let admin_tok = tok_body["token"].as_str().unwrap().to_string();

        // Create user bob, mint a token with iat in the past, then delete bob
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/users")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"bob","password":"bob-password-123","enabled":true,"groups":[],"grants":[]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let old_claims = crate::security::TokenClaims {
            iss: Some("naust".to_string()),
            aud: Some("naust".to_string()),
            sub: Some("user:bob".to_string()),
            iat: Some(now.saturating_sub(10)),
            kid: None,
            exp: now + 600,
            jti: None,
            scopes: vec![],
        };

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/users/bob")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Simulate restart: open a brand-new ManagedAuthService from the same auth.managed.toml
        let fresh_live = Arc::new(std::sync::RwLock::new(Arc::new(
            naust_auth::AuthConfig::from(state.config.as_ref()),
        )));
        let _restarted = crate::auth_admin::ManagedAuthService::open_or_seed(
            state_path,
            fresh_live.clone(),
            Arc::new(crate::app_state::AuthMetrics::default()),
        )
        .expect("reopen managed auth after restart");

        let reloaded_auth = fresh_live.read().unwrap().clone();
        assert!(
            reloaded_auth.revoked_before.contains_key("user:bob"),
            "revoked_before must be persisted in auth.managed.toml"
        );
        assert!(
            reloaded_auth.is_token_subject_revoked(&old_claims),
            "deleted user's prior token must remain revoked after restart"
        );
    }

    #[tokio::test]
    async fn robot_creation_with_grants_unlimited_and_optional_expiration() {
        let (app, state, _state_path, _dir) = setup_managed_app();
        let (st, tok_body) =
            mint_token(&app, "dietmar", "admin-pass-123", &["registry:admin:*"]).await;
        assert_eq!(st, StatusCode::OK);
        let admin_tok = tok_body["token"].as_str().unwrap().to_string();

        // 1. Create robot with grants + unlimited lifetime (expires_at: null)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/robots")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"tekton","enabled":true,"expires_at":null,"grants":[{"repo_prefix":"tekton/","actions":["pull","push"]}],"max_ttl_secs":null}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created = read_json(resp).await;
        assert_eq!(created["robot"]["name"], "tekton");
        assert_eq!(created["robot"]["enabled"], true);
        assert!(created["robot"]["expires_at"].is_null());
        assert_eq!(created["robot"]["grants"][0]["repo_prefix"], "tekton/");
        let secret = created["robot"]["secret"].as_str().unwrap().to_string();

        // Robot can immediately mint a push token for tekton/tekton-pipelines
        let auth = state.auth_snapshot();
        let req_scopes = [crate::security::TokenScope {
            typ: "repository".to_string(),
            name: "tekton/tekton-pipelines".to_string(),
            actions: vec!["pull".to_string(), "push".to_string()],
        }];
        naust_auth::policy::decide_token_scopes_for_request(
            &auth,
            &req_scopes,
            Some(("tekton".into(), secret.clone())),
        )
        .expect("robot with creation grants should immediately be allowed");

        // 2. Reject past expires_at on creation
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/robots")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"past-bot","expires_at":"2020-01-01T00:00:00Z","grants":[]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 3. PATCH robot to set future expires_at, then clear back to unlimited (null), and disable
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/robots/tekton")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"expires_at":"2099-01-01T00:00:00Z"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let updated = read_json(resp).await;
        assert_eq!(updated["robot"]["expires_at"], "2099-01-01T00:00:00Z");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/robots/tekton")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"expires_at":null,"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let disabled = read_json(resp).await;
        assert!(disabled["robot"]["expires_at"].is_null());
        assert_eq!(disabled["robot"]["enabled"], false);

        // Disabled robot is immediately rejected
        let auth_after = state.auth_snapshot();
        assert_eq!(
            naust_auth::policy::decide_token_scopes_for_request(
                &auth_after,
                &req_scopes,
                Some(("tekton".into(), secret)),
            ),
            Err(naust_auth::policy::TokenRejection::Unauthorized)
        );
    }
}
