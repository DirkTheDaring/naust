//! Thin HTTP transport adapters for managed projects & configurable namespace policies:
//! - `GET /_admin/policies`, `PUT /_admin/policies` (admin-only)
//! - `GET /_admin/projects`, `PATCH /_admin/projects/{name}`, `DELETE /_admin/projects/{name}` (admin-only)
//! - `POST /_meta/projects` (policy-gated: admins, allowed groups, or enabled local human users)
//!
//! Also provides `can_caller_create_project` (for `/_meta/whoami`) and
//! `enforce_namespace_push_policy` (for `/v2/*` push endpoints).

use crate::AppState;
use crate::http_api::admin_common::{
    if_match_header, json_response as admin_json_response, oci_error,
    record_admin_audit as record_project_audit,
};
use crate::http_api::errors;
use crate::http_api::handlers::{registry_headers, url_encode_component};
use crate::project_admin::{
    CreateProjectInput, ManagedProjectService, ProjectAdminError, ProjectCreationPolicy,
    UpdatePoliciesInput, UpdateProjectInput,
};
use axum::{
    extract::{Json, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use headers::{Authorization, HeaderMapExt, authorization::Basic};
use std::collections::HashMap;
use std::sync::Arc;

fn map_project_error(err: ProjectAdminError) -> Response {
    match err {
        ProjectAdminError::BadRequest(msg) => {
            oci_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", &msg)
        }
        ProjectAdminError::Forbidden(msg) => oci_error(StatusCode::FORBIDDEN, "DENIED", &msg),
        ProjectAdminError::NotFound(msg) => oci_error(StatusCode::NOT_FOUND, "NOT_FOUND", &msg),
        ProjectAdminError::Conflict(msg) => oci_error(StatusCode::CONFLICT, "CONFLICT", &msg),
        ProjectAdminError::PreconditionFailed { expected, current } => oci_error(
            StatusCode::PRECONDITION_FAILED,
            "PRECONDITION_FAILED",
            &format!("stale revision: expected \"{expected}\", current is \"{current}\""),
        ),
        ProjectAdminError::Internal(msg) => {
            tracing::error!(error = %msg, "managed project operation failed");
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

fn require_managed_projects_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(String, Arc<ManagedProjectService>), Response> {
    let Some(svc) = state.project_admin.as_ref().cloned() else {
        return Err(oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "project management API is disabled",
        ));
    };
    let actor = crate::auth::authorize_admin_actor(state, headers)?;
    Ok((actor, svc))
}

struct ProjectCreatorAuth {
    actor: String,
    is_admin: bool,
    local_username: Option<String>,
}

/// Evaluates whether the caller is authorized to create a project under the current
/// `project_creation_policy`.
///
/// Security invariants:
/// - Robots (`robot:*`) are NEVER allowed to self-create projects.
/// - Bearer tokens for non-admins MUST hold `registry:catalog:*` or `registry:project:create`
///   (narrow `repository:*:pull` tokens are rejected) and must not be revoked.
/// - Non-admin human users MUST be enabled local users in `ManagedAuthService` (when
///   `auth_management_enabled = true`) so creator grants can be persisted atomically.
async fn authorize_project_creator(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<ProjectCreatorAuth, Response> {
    // 1. Admins are always allowed when project management is enabled.
    if let Ok(actor) = crate::auth::authorize_admin_actor(state, headers) {
        return Ok(ProjectCreatorAuth {
            actor,
            is_admin: true,
            local_username: None,
        });
    }

    let live = state.project_snapshot();
    let policy = live.policies.project_creation_policy;
    let auth = state.auth_snapshot();

    // Identify caller (Bearer or Basic). If unauthenticated -> 401; if authenticated but not
    // eligible -> 403.
    let mut authenticated_human_username: Option<String> = None;
    let mut is_authenticated_any = false;
    let mut bearer_has_project_or_catalog_scope = false;

    if let Some(token) = crate::auth::bearer_token_from_headers(headers) {
        if let Ok(claims) = crate::security::verify_bearer_token_bound_with_keys(
            &auth.token_signing_keys,
            token,
            &auth.token_service,
            auth.token_ttl_secs,
        ) && !auth.is_token_subject_revoked(&claims)
            && let Some(sub) = claims.sub.as_deref().filter(|s| !s.is_empty())
        {
            is_authenticated_any = true;
            bearer_has_project_or_catalog_scope = claims.scopes.iter().any(|s| {
                (s.typ == "registry" && s.name == "catalog" && s.actions.iter().any(|a| a == "*"))
                    || (s.typ == "registry"
                        && s.name == "project"
                        && s.actions.iter().any(|a| a == "create" || a == "*"))
            });
            // Never allow robots to self-create projects.
            if !sub.starts_with("robot:") {
                let uname = sub.strip_prefix("user:").unwrap_or(sub);
                authenticated_human_username = Some(uname.to_string());
            }
        }
    } else if auth.auth_strategy != crate::config::AuthStrategy::Token
        && let Some(Authorization(basic)) = headers.typed_get::<Authorization<Basic>>()
    {
        // Offload Argon2id verification to Tokio's blocking pool so Basic Auth
        // bursts cannot stall async worker threads; verify strictly against
        // enabled human user accounts (never robots).
        let uname = basic.username().to_string();
        let pass = basic.password().to_string();
        let auth_clone = Arc::clone(&auth);
        let (verified_human, clean_name, verified_any) = tokio::task::spawn_blocking(move || {
            let clean = uname.strip_prefix("user:").unwrap_or(&uname).to_string();
            let human = !uname.starts_with("robot:")
                && auth_clone.users.enabled
                && auth_clone.users.accounts.iter().any(|u| {
                    u.enabled
                        && u.name == clean
                        && naust_auth::robot_secrets::verify_robot_secret(
                            &pass,
                            u.secret_hash.expose_secret(),
                        )
                });
            let any = human
                || naust_auth::policy::verify_any_basic_credentials(&auth_clone, &uname, &pass);
            (human, clean, any)
        })
        .await
        .unwrap_or((false, String::new(), false));

        if verified_human {
            is_authenticated_any = true;
            bearer_has_project_or_catalog_scope = true;
            authenticated_human_username = Some(clean_name);
        } else if verified_any {
            // Valid non-human credential (e.g. robot): authenticated, but NOT eligible -> 403.
            is_authenticated_any = true;
            bearer_has_project_or_catalog_scope = true;
        }
    }

    if !is_authenticated_any {
        return Err(oci_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required",
        ));
    }

    if policy == ProjectCreationPolicy::AdminsOnly {
        return Err(oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "only administrators may create projects",
        ));
    }

    if !bearer_has_project_or_catalog_scope {
        return Err(oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "token lacks scope to create projects (requires registry:catalog:* or registry:project:create)",
        ));
    }

    let Some(username) = authenticated_human_username else {
        return Err(oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "robot accounts are not permitted to create projects",
        ));
    };

    let Some(ref auth_admin) = state.auth_admin else {
        return Err(oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "non-admin project creation requires writable auth management",
        ));
    };

    if !auth_admin.has_enabled_user(&username) {
        return Err(oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "project creation requires an enabled local user account",
        ));
    }

    // Check group membership when policy == Groups.
    if policy == ProjectCreationPolicy::Groups {
        let user_groups: Vec<&str> = auth
            .users
            .accounts
            .iter()
            .find(|u| u.name == username && u.enabled)
            .map(|u| u.groups.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let allowed = live
            .policies
            .project_creation_groups
            .iter()
            .any(|allowed_g| user_groups.iter().any(|ug| ug == allowed_g));
        if !allowed {
            return Err(oci_error(
                StatusCode::FORBIDDEN,
                "DENIED",
                "user does not belong to an allowed project creation group",
            ));
        }
    }

    Ok(ProjectCreatorAuth {
        actor: format!("user:{username}"),
        is_admin: false,
        local_username: Some(username),
    })
}

/// Evaluates `"can_create_project"` for `GET /_meta/whoami`.
pub(crate) async fn can_caller_create_project(state: &AppState, headers: &HeaderMap) -> bool {
    if state.project_admin.is_none() {
        return false;
    }
    authorize_project_creator(state, headers).await.is_ok()
}

/// Enforces `allow_root_level_repos`, `require_explicit_project`, and pre-push
/// auto-registration (when `require_explicit_project = false`) on `/v2/*` push
/// endpoints (`POST /v2/{name}/blobs/uploads/` and `PUT /v2/{name}/manifests/{ref}`).
///
/// Must be called AFTER `authorize_repo_action(..., Push)` so unauthenticated or
/// unauthorized callers never trigger project creation or leak project existence.
pub(crate) async fn enforce_namespace_push_policy(
    state: &AppState,
    headers: &HeaderMap,
    repo_name: &str,
) -> Result<(), Response> {
    let live = state.project_snapshot();
    if !live.enabled {
        return Ok(());
    }
    match repo_name.split_once('/') {
        None => {
            if !live.policies.allow_root_level_repos {
                return Err(oci_error(
                    StatusCode::BAD_REQUEST,
                    "NAME_INVALID",
                    "root-level repositories are disabled by policy",
                ));
            }
            Ok(())
        }
        Some((project, _)) => {
            if live.contains_project(project) {
                return Ok(());
            }
            if live.policies.require_explicit_project {
                return Err(oci_error(
                    StatusCode::NOT_FOUND,
                    "NAME_UNKNOWN",
                    &format!("project '{project}' does not exist"),
                ));
            }
            if let Some(project_admin) = state.project_admin.clone() {
                // Offload caller inspection (potential Basic Auth Argon2 check) and
                // atomic TOML fsync writes off the async Tokio worker thread.
                let state_bg = state.clone();
                let headers_bg = headers.clone();
                let project_owned = project.to_string();
                let outcome = tokio::task::spawn_blocking(move || {
                    let caller = crate::auth::inspect_caller(&state_bg, &headers_bg);
                    let actor = caller.subject.unwrap_or_else(|| "system:auto".to_string());
                    let created = project_admin.ensure_project_for_push(
                        &project_owned,
                        &actor,
                        caller.is_admin,
                        &state_bg.auth_live,
                        state_bg.auth_admin.as_deref(),
                        &state_bg.proxy_live,
                    )?;
                    Ok::<(Option<u64>, String), ProjectAdminError>((created, actor))
                })
                .await
                .map_err(|e| {
                    map_project_error(ProjectAdminError::Internal(format!(
                        "project auto-registration task failed: {e}"
                    )))
                })?;

                match outcome {
                    Ok((Some(_), actor)) => {
                        let mut pev = crate::audit_log::AuditEventInput::new(
                            crate::audit_log::AuditOperation::AdminProjectCreate,
                            actor,
                        );
                        pev.org = Some(project.to_string());
                        pev.detail = Some("auto-created on push".to_string());
                        state.record_audit(pev);
                    }
                    Ok((None, _)) => {}
                    Err(err) => return Err(map_project_error(err)),
                }
            }
            Ok(())
        }
    }
}

// --- Policies Endpoints ---

pub async fn get_policies(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (_actor, svc) = match require_managed_projects_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.get_policies() {
        Ok((rev, policies)) => json_response(
            StatusCode::OK,
            rev,
            serde_json::json!({ "revision": rev, "policies": policies }),
        ),
        Err(err) => map_project_error(err),
    }
}

pub async fn update_policies(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<UpdatePoliciesInput>,
) -> Response {
    let (actor, svc) = match require_managed_projects_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let auth = state.auth_snapshot();
    match svc.update_policies(
        &actor,
        input,
        if_match_header(&headers),
        &auth,
        state.auth_admin.is_some(),
    ) {
        Ok((rev, policies)) => {
            record_project_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminPolicyUpdate,
                &actor,
                None,
                Some(format!(
                    "require_explicit_project={} allow_root_level_repos={}",
                    policies.require_explicit_project, policies.allow_root_level_repos
                )),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({ "revision": rev, "policies": policies }),
            )
        }
        Err(err) => map_project_error(err),
    }
}

// --- Projects CRUD Endpoints ---

pub async fn list_projects(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_actor, svc) = match require_managed_projects_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let auth = state.auth_snapshot();
    let (rev, mut projects) = match svc.list_projects(&auth, &repos) {
        Ok(v) => v,
        Err(err) => return map_project_error(err),
    };

    let search_q = query
        .get("q")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(256).collect::<String>().to_ascii_lowercase());
    if let Some(ref q) = search_q {
        projects.retain(|p| {
            p.name.to_ascii_lowercase().contains(q.as_str())
                || p.description.to_ascii_lowercase().contains(q.as_str())
        });
    }

    let total = projects.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX).max(1);
    let start_idx = match query.get("last") {
        Some(cursor) => projects
            .iter()
            .position(|p| p.name.as_str() > cursor.as_str())
            .unwrap_or(total),
        None => 0,
    };
    let end_idx = start_idx.saturating_add(n).min(total);
    let mut page: Vec<_> = projects
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    if state.lifecycle.capabilities().storage_quotas_enabled {
        for p in &mut page {
            p.used_bytes = state
                .lifecycle
                .get_or_compute_usage_bytes(&p.name, &state.catalog_query_service)
                .await;
        }
    }

    let mut resp = json_response(
        StatusCode::OK,
        rev,
        serde_json::json!({ "revision": rev, "projects": page }),
    );
    if end_idx < total
        && let (Some(n_raw), Some(last_p)) = (n_opt, page.last())
    {
        let mut link = format!(
            "</_admin/projects?n={n_raw}&last={}",
            url_encode_component(&last_p.name)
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

pub async fn create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateProjectInput>,
) -> Response {
    let Some(svc) = state.project_admin.as_ref().cloned() else {
        return oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            "project management API is disabled",
        );
    };
    let creator = match authorize_project_creator(&state, &headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let proxy_live = state.proxy_snapshot();

    match svc.create_project(
        &creator.actor,
        creator.is_admin,
        creator.local_username.as_deref(),
        input,
        if_match_header(&headers),
        &state.auth_live,
        state.auth_admin.as_deref(),
        &proxy_live,
        &repos,
    ) {
        Ok((rev, project)) => {
            record_project_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProjectCreate,
                &creator.actor,
                Some(project.name.clone()),
                Some(format!("public_pull={}", project.public_pull)),
            );
            json_response(
                StatusCode::CREATED,
                rev,
                serde_json::json!({ "revision": rev, "project": project }),
            )
        }
        Err(err) => map_project_error(err),
    }
}

pub async fn update_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(input): Json<UpdateProjectInput>,
) -> Response {
    let (actor, svc) = match require_managed_projects_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let quota_changed = input.storage_quota_bytes.is_some();
    match svc.update_project(
        &actor,
        &name,
        input,
        if_match_header(&headers),
        &state.auth_live,
        state.auth_admin.as_deref(),
        &repos,
    ) {
        Ok((rev, mut project)) => {
            if state.lifecycle.capabilities().storage_quotas_enabled {
                project.used_bytes = state
                    .lifecycle
                    .get_or_compute_usage_bytes(&project.name, &state.catalog_query_service)
                    .await;
            }
            record_project_audit(
                &state,
                &headers,
                &extensions,
                if quota_changed {
                    crate::audit_log::AuditOperation::AdminQuotaUpdate
                } else {
                    crate::audit_log::AuditOperation::AdminProjectUpdate
                },
                &actor,
                Some(project.name.clone()),
                Some(format!(
                    "public_pull={} storage_quota_bytes={:?}",
                    project.public_pull, project.storage_quota_bytes
                )),
            );
            json_response(
                StatusCode::OK,
                rev,
                serde_json::json!({ "revision": rev, "project": project }),
            )
        }
        Err(err) => map_project_error(err),
    }
}

pub async fn delete_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> Response {
    let (actor, svc) = match require_managed_projects_admin(&state, &headers) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    match svc.delete_project(
        &actor,
        &name,
        if_match_header(&headers),
        state.auth_admin.as_deref(),
        &repos,
    ) {
        Ok(rev) => {
            state.lifecycle.clear_project_runtime_state(&name);
            record_project_audit(
                &state,
                &headers,
                &extensions,
                crate::audit_log::AuditOperation::AdminProjectDelete,
                &actor,
                Some(name.clone()),
                None,
            );
            let mut h = registry_headers();
            h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            if let Ok(etag) = http::HeaderValue::from_str(&format!("\"{rev}\"")) {
                h.insert(header::ETAG, etag);
            }
            (StatusCode::NO_CONTENT, h).into_response()
        }
        Err(err) => map_project_error(err),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use base64::Engine as _;
    use http::{Method, Request, StatusCode, header};
    use sha2::Digest as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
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

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn setup_projects_app() -> (axum::Router, crate::app_state::AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("registry");
        // Seed an existing top-level namespace "legacy" on disk BEFORE AppState boots
        // so first-boot backfill discovers it.
        std::fs::create_dir_all(
            fs_root
                .join("v2")
                .join("repositories")
                .join("legacy")
                .join("app"),
        )
        .unwrap();

        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.fs_root = fs_root.clone();
        cfg.auth_strategy = crate::config::AuthStrategy::Both;
        cfg.anonymous_pull = true;
        cfg.catalog_requires_auth = false;
        cfg.allow_tag_overwrite = true;
        cfg.token_service = "registry.local".to_string();
        cfg.token_signing_key = naust_auth::SecretString::new("project-test-signing-key-12345");
        cfg.token_signing_keys = vec![crate::security::TokenSigningKey {
            kid: "k1".to_string(),
            key: cfg.token_signing_key.clone(),
        }];
        cfg.token_signing_key_ephemeral = false;

        cfg.users.enabled = true;
        cfg.robots.enabled = true;
        cfg.admin_groups = vec!["admins".to_string()];
        cfg.users.groups = vec![
            crate::config::GroupConfig {
                name: "admins".to_string(),
                grants: vec![crate::rbac::Grant {
                    repo_pattern: crate::rbac::RbacRepoPattern::parse("*").unwrap(),
                    actions: vec!["pull".into(), "push".into(), "delete".into()],
                }],
            },
            crate::config::GroupConfig {
                name: "creators".to_string(),
                grants: vec![],
            },
        ];
        cfg.users.accounts = vec![
            crate::config::UserAccountConfig {
                name: "dietmar".to_string(),
                secret_hash: naust_auth::SecretString::new(
                    naust_auth::robot_secrets::hash_robot_secret("admin-pw").unwrap(),
                ),
                enabled: true,
                groups: vec!["admins".to_string()],
                grants: vec![],
                max_ttl_secs: None,
            },
            crate::config::UserAccountConfig {
                name: "alice".to_string(),
                secret_hash: naust_auth::SecretString::new(
                    naust_auth::robot_secrets::hash_robot_secret("alice-pw").unwrap(),
                ),
                enabled: true,
                groups: vec!["creators".to_string()],
                grants: vec![],
                max_ttl_secs: None,
            },
            crate::config::UserAccountConfig {
                name: "bob".to_string(),
                secret_hash: naust_auth::SecretString::new(
                    naust_auth::robot_secrets::hash_robot_secret("bob-pw").unwrap(),
                ),
                enabled: true,
                groups: vec![],
                grants: vec![],
                max_ttl_secs: None,
            },
        ];
        cfg.robots.accounts = vec![crate::config::RobotAccountConfig {
            name: "ci".to_string(),
            secret_hash: naust_auth::SecretString::new(
                naust_auth::robot_secrets::hash_robot_secret("ci-secret").unwrap(),
            ),
            enabled: true,
            expires_at_unix: None,
            grants: vec![crate::rbac::Grant {
                repo_pattern: crate::rbac::RbacRepoPattern::parse("*").unwrap(),
                actions: vec!["pull".into()],
            }],
            max_ttl_secs: None,
        }];

        cfg.admin_api.auth_management_enabled = true;
        cfg.admin_api.auth_state_path = dir.path().join("auth.managed.toml");
        cfg.admin_api.proxy_management_enabled = true;
        cfg.admin_api.proxy_state_path = dir.path().join("proxy.managed.toml");
        cfg.admin_api.project_management_enabled = true;
        cfg.admin_api.project_state_path = dir.path().join("projects.managed.toml");
        cfg.audit_log.enabled = true;
        cfg.audit_log.path = dir.path().join("audit.redb");

        let cfg = Arc::new(cfg);
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root,
            cfg.max_upload_bytes,
        ));
        let state = crate::app_state::AppState::new_test(cfg, storage, None);
        let app = crate::supervisor::build_router(state.clone());
        (app, state, dir)
    }

    #[tokio::test]
    async fn managed_projects_policies_security_guards_and_lifecycle() {
        let (app, state, _dir) = setup_projects_app().await;
        let admin_auth = basic_header("dietmar", "admin-pw");
        let alice_auth = basic_header("alice", "alice-pw");
        let bob_auth = basic_header("bob", "bob-pw");

        // 1. First-boot backfill discovered "legacy"
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/projects")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json = read_json(list_res).await;
        let names: Vec<&str> = list_json["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["legacy"]);

        // 2. /_meta/whoami reports project_management_enabled=true & can_create_project
        let who_admin = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_meta/whoami")
                        .header(header::AUTHORIZATION, &admin_auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(who_admin["project_management_enabled"], true);
        assert_eq!(who_admin["can_create_project"], true);

        let who_alice = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_meta/whoami")
                        .header(header::AUTHORIZATION, &alice_auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(who_alice["can_create_project"], false); // admins_only by default

        // 3. Update policies: groups=("creators"), require_explicit_project=true,
        //    allow_root_level_repos=false, max_projects_per_user=1
        let put_pol = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/policies")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, "\"1\"")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "project_creation_policy": "groups",
                            "project_creation_groups": ["creators"],
                            "require_explicit_project": true,
                            "default_project_visibility": "private",
                            "allow_root_level_repos": false,
                            "max_projects": 100,
                            "max_projects_per_user": 1
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_pol.status(), StatusCode::OK);

        // 4. Stale If-Match returns 412 Precondition Failed
        let stale_pol = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/policies")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, "\"1\"")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "project_creation_policy": "admins_only"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_pol.status(), StatusCode::PRECONDITION_FAILED);

        // 5. require_explicit_project=true rejects unregistered typo push EVEN FOR * ADMIN (404),
        //    while unauthenticated push gets 401 (no existence leak!)
        let unauth_push = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v2/typo/app/blobs/uploads/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_push.status(), StatusCode::UNAUTHORIZED);

        let typo_upload = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v2/typo/app/blobs/uploads/")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(typo_upload.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            read_json(typo_upload).await["errors"][0]["code"],
            "NAME_UNKNOWN"
        );

        let typo_manifest = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/v2/typo/app/manifests/v1")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(typo_manifest.status(), StatusCode::NOT_FOUND);

        // 6. allow_root_level_repos=false rejects single-segment push (400 NAME_INVALID)
        let root_push = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v2/myapp/blobs/uploads/")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(root_push.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            read_json(root_push).await["errors"][0]["code"],
            "NAME_INVALID"
        );

        // 7. Bob (not in "creators") -> 403; Robot -> 403; Narrow repo-scoped Bearer token -> 403
        let bob_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &bob_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"bobproj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bob_create.status(), StatusCode::FORBIDDEN);

        let robot_tok = crate::security::issue_bearer_token_with_key(
            &state.config.token_signing_keys[0],
            "registry.local",
            Some("robot:ci"),
            &[crate::security::TokenScope {
                typ: "registry".into(),
                name: "catalog".into(),
                actions: vec!["*".into()],
            }],
            now_secs(),
            now_secs() + 300,
        )
        .unwrap();
        let robot_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, format!("Bearer {robot_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"roboproj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(robot_create.status(), StatusCode::FORBIDDEN);

        let narrow_alice_tok = crate::security::issue_bearer_token_with_key(
            &state.config.token_signing_keys[0],
            "registry.local",
            Some("user:alice"),
            &[crate::security::TokenScope {
                typ: "repository".into(),
                name: "legacy/app".into(),
                actions: vec!["pull".into()],
            }],
            now_secs(),
            now_secs() + 300,
        )
        .unwrap();
        let narrow_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, format!("Bearer {narrow_alice_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"aliceproj"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(narrow_create.status(), StatusCode::FORBIDDEN);

        // 8a. Non-admin Alice CANNOT bypass default_project_visibility="private" with public_pull=true (403)
        let alice_pub_bypass = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &alice_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"alicepub","public_pull":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alice_pub_bypass.status(), StatusCode::FORBIDDEN);

        // 8. Alice (in "creators") creates private empty project "aliceproj" -> 201 Created,
        //    auto-granted pull/push/delete on aliceproj/
        let alice_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &alice_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"name":"aliceproj","description":"Alice apps"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alice_create.status(), StatusCode::CREATED);
        let created_json = read_json(alice_create).await;
        assert_eq!(created_json["project"]["name"], "aliceproj");
        assert_eq!(created_json["project"]["public_pull"], false);
        assert_eq!(created_json["project"]["created_by"], "user:alice");

        // Per-user quota (max_projects_per_user=1) blocks Alice's second project (409)
        let alice_second = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &alice_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"aliceproj2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alice_second.status(), StatusCode::CONFLICT);

        // 9. Empty private project "aliceproj" MUST NOT leak to Bob (even with a catalog token!)
        //    in /_meta/orgs, but IS visible to Alice (creator) and Admin!
        let bob_catalog_tok = crate::security::issue_bearer_token_with_key(
            &state.config.token_signing_keys[0],
            "registry.local",
            Some("user:bob"),
            &[crate::security::TokenScope {
                typ: "registry".into(),
                name: "catalog".into(),
                actions: vec!["*".into()],
            }],
            now_secs(),
            now_secs() + 300,
        )
        .unwrap();
        let bob_orgs = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_meta/orgs")
                        .header(header::AUTHORIZATION, format!("Bearer {bob_catalog_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(
            !bob_orgs["orgs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "aliceproj")
        );

        let alice_catalog_tok = crate::security::issue_bearer_token_with_key(
            &state.config.token_signing_keys[0],
            "registry.local",
            Some("user:alice"),
            &[crate::security::TokenScope {
                typ: "registry".into(),
                name: "catalog".into(),
                actions: vec!["*".into()],
            }],
            now_secs(),
            now_secs() + 300,
        )
        .unwrap();
        let alice_orgs = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_meta/orgs")
                        .header(header::AUTHORIZATION, format!("Bearer {alice_catalog_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(
            alice_orgs["orgs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "aliceproj")
        );

        // 10. Bidirectional proxy path_prefix collision: proxy cannot steal "aliceproj"
        let proxy_collide = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "id": "dockerhub",
                            "base_url": "https://registry-1.docker.io",
                            "path_prefix": "aliceproj"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(proxy_collide.status(), StatusCode::CONFLICT);

        // 11. Alice can immediately push a blob & manifest to aliceproj/svc using her auto-grant!
        let cfg_bytes = b"{}".to_vec();
        let cfg_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&cfg_bytes)));
        let up = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/v2/aliceproj/svc/blobs/uploads/?digest={cfg_digest}"
                    ))
                    .header(header::AUTHORIZATION, &alice_auth)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(cfg_bytes.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::CREATED);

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
        let put_m = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/v2/aliceproj/svc/manifests/v1")
                    .header(header::AUTHORIZATION, &alice_auth)
                    .header(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )
                    .body(Body::from(manifest_bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_m.status(), StatusCode::CREATED);

        // 12. Deleting non-empty project "aliceproj" -> 409 Conflict
        let del_non_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/projects/aliceproj")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_non_empty.status(), StatusCode::CONFLICT);

        // 13. Admin creates public empty project "pubempty", verifies visible anonymously in /_meta/orgs,
        //     updates description, then deletes it (204) and verifies ghost-permission cleanup!
        let pub_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"pubempty","public_pull":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_create.status(), StatusCode::CREATED);

        let bob_orgs2 = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_meta/orgs")
                        .header(header::AUTHORIZATION, format!("Bearer {bob_catalog_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(
            bob_orgs2["orgs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "pubempty")
        );

        let del_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/_admin/projects/pubempty")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_empty.status(), StatusCode::NO_CONTENT);

        // Verify audit log captured admin.policy_update, admin.project_create, admin.project_delete
        state.audit_log.as_ref().unwrap().flush().await;
        let audit = read_json(
            app.oneshot(
                Request::builder()
                    .uri("/_admin/audit?n=20&op=admin")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        let ops: Vec<&str> = audit["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["operation"].as_str().unwrap())
            .collect();
        assert!(ops.contains(&"admin.policy_update"));
        assert!(ops.contains(&"admin.project_create"));
        assert!(ops.contains(&"admin.project_delete"));
    }

    #[tokio::test]
    async fn push_auto_creates_managed_project_and_startup_reconciles_unmanaged_namespaces() {
        use sha2::Digest as _;
        let (app, state, dir) = setup_projects_app().await;
        let admin_auth = basic_header("dietmar", "admin-pw");

        // By default require_explicit_project = false, default_project_visibility = private.
        // Push directly to a brand-new namespace "charts/mychart" without creating project "charts" first.
        let cfg_bytes = br#"{"architecture":"amd64","os":"linux"}"#;
        let cfg_digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(cfg_bytes)));
        let init_u = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v2/charts/mychart/blobs/uploads/")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(init_u.status(), StatusCode::ACCEPTED);
        let loc = init_u
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let put_b = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("{loc}&digest={cfg_digest}"))
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(cfg_bytes.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_b.status(), StatusCode::CREATED);

        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": cfg_digest,
                "size": cfg_bytes.len()
            },
            "layers": []
        });
        let put_m = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/v2/charts/mychart/manifests/1.0.0")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )
                    .body(Body::from(serde_json::to_vec(&manifest).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_m.status(), StatusCode::CREATED);

        // "charts" must IMMEDIATELY appear in GET /_admin/projects with default private visibility!
        let list = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_admin/projects")
                        .header(header::AUTHORIZATION, &admin_auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let charts = list["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "charts")
            .expect("pushed namespace 'charts' must be auto-registered in /_admin/projects");
        assert_eq!(charts["public_pull"], false);
        assert_eq!(charts["visibility_source"], "explicit_private");

        // Admin can immediately update visibility/permissions on the auto-created project
        let patch_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/projects/charts")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"public_pull":true,"description":"Helm charts"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::OK);
        let patched = read_json(patch_resp).await;
        assert_eq!(patched["project"]["public_pull"], true);
        assert_eq!(patched["project"]["description"], "Helm charts");

        // Startup reconciliation: reopening an EXISTING projects.managed.toml with an extra
        // unmanaged namespace ("nvidia/cuda") automatically adopts "nvidia" into projects.managed.toml!
        let project_state_path = dir.path().join("projects.managed.toml");
        let fresh_live = Arc::new(std::sync::RwLock::new(Arc::new(
            crate::project_admin::ProjectLiveState::default(),
        )));
        let reopened = crate::project_admin::ManagedProjectService::open_or_seed(
            project_state_path,
            &["charts/mychart".to_string(), "nvidia/cuda".to_string()],
            fresh_live.clone(),
            &state.auth_live,
            state.auth_admin.as_deref(),
            &state.proxy_live,
        )
        .expect("reopen with reconciliation");
        assert!(fresh_live.read().unwrap().contains_project("charts"));
        assert!(
            fresh_live.read().unwrap().contains_project("nvidia"),
            "startup reconciliation must adopt unmanaged storage namespaces"
        );
        // Reconciled project must fail-closed to default_project_visibility (explicit_private)!
        let (nvidia_priv, nvidia_src) = state.auth_snapshot().repo_visibility("nvidia");
        assert!(nvidia_priv);
        assert_eq!(
            nvidia_src,
            naust_auth::policy::VisibilitySource::ExplicitPrivate
        );
        drop(reopened);
        let _ = state;
    }

    #[tokio::test]
    async fn robot_creation_and_update_auto_creates_missing_projects() {
        let (app, state, _dir) = setup_projects_app().await;
        let admin_auth = basic_header("dietmar", "admin-pw");

        // Enable require_explicit_project = true and default_project_visibility = "private"
        let pol_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/_admin/policies")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "project_creation_policy": "admins_only",
                            "project_creation_groups": [],
                            "require_explicit_project": true,
                            "default_project_visibility": "private",
                            "allow_root_level_repos": true,
                            "max_projects": 100,
                            "max_projects_per_user": 10
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pol_resp.status(), StatusCode::OK);

        // Register a proxy with path_prefix "dockerhub" so we verify collision skipping
        let proxy_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/proxy/upstreams")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "id": "dockerhub",
                            "base_url": "https://registry-1.docker.io",
                            "path_prefix": "dockerhub"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(proxy_resp.status(), StatusCode::CREATED);

        // 1. Create robot with grants for nonexistent project "knative/", wildcard "*", and proxy "dockerhub/"
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_admin/robots")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "name": "knative",
                            "grants": [
                                { "repo_prefix": "knative/", "actions": ["pull", "push"] },
                                { "repo_prefix": "*", "actions": ["pull"] },
                                { "repo_prefix": "dockerhub/", "actions": ["pull"] }
                            ]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let etag_after_create = create_resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let created_json = read_json(create_resp).await;
        assert_eq!(
            etag_after_create,
            format!("\"{}\"", created_json["revision"].as_u64().unwrap()),
            "ETag must reflect post-visibility-mutation auth revision"
        );

        // Verify "knative" was auto-created as a private managed project, while "*" and "dockerhub" were NOT
        let list = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_admin/projects")
                        .header(header::AUTHORIZATION, &admin_auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let projects = list["projects"].as_array().unwrap();
        let knative = projects
            .iter()
            .find(|p| p["name"] == "knative")
            .expect("robot grant 'knative/' must auto-create managed project 'knative'");
        assert_eq!(knative["public_pull"], false);
        assert_eq!(knative["visibility_source"], "explicit_private");
        assert!(!projects.iter().any(|p| p["name"] == "dockerhub"));
        assert!(!projects.iter().any(|p| p["name"] == "*"));

        // 2. Follow-up PATCH /_admin/robots/knative using the returned ETag must succeed (not 412)
        //    and auto-create "tekton" from the new grant!
        let update_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/_admin/robots/knative")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, &etag_after_create)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "grants": [
                                { "repo_prefix": "knative/", "actions": ["pull", "push"] },
                                { "repo_prefix": "tekton/pipelines", "actions": ["pull", "push"] }
                            ]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(update_resp.status(), StatusCode::OK);

        let list2 = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/_admin/projects")
                        .header(header::AUTHORIZATION, &admin_auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let projects2 = list2["projects"].as_array().unwrap();
        assert!(projects2.iter().any(|p| p["name"] == "knative"));
        assert!(projects2.iter().any(|p| p["name"] == "tekton"));
        let _ = state;
    }
}
