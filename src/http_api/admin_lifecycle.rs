//! Thin HTTP transport adapters for Project Lifecycle & Governance endpoints (ADR-026):
//! - `GET/PUT /_admin/projects/{name}/immutability`
//! - `GET/PUT /_admin/projects/{name}/retention`
//! - `POST /_admin/projects/{name}/retention/run`
//! - `POST /_admin/projects/{name}/quota/recalculate`

use crate::AppState;
use crate::audit_log::AuditOperation;
use crate::http_api::admin_common::{
    if_match_header, json_response, oci_error, record_admin_audit,
};
use crate::lifecycle_service::LifecycleError;
use crate::project_admin::{ManagedProjectService, ProjectAdminError};
use axum::{
    extract::{Json, Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use naust_core::lifecycle::{ImmutabilityRule, RetentionPolicyConfig, RetentionRule};
use serde::Deserialize;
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
            tracing::error!(error = %msg, "admin lifecycle operation failed");
            oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "internal server error",
            )
        }
    }
}

fn map_lifecycle_error(err: LifecycleError) -> Response {
    match err {
        LifecycleError::NotFound(msg) => oci_error(StatusCode::NOT_FOUND, "NOT_FOUND", &msg),
        LifecycleError::Conflict(msg) => oci_error(StatusCode::CONFLICT, "CONFLICT", &msg),
        LifecycleError::Internal(msg) => {
            tracing::error!(error = %msg, "lifecycle service operation failed");
            oci_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "internal server error",
            )
        }
    }
}

pub(crate) fn tag_immutable_error(rule_id: &str, detail: &str) -> Response {
    oci_error(
        StatusCode::PRECONDITION_FAILED,
        "TAG_IMMUTABLE",
        &format!("{detail} (matched immutability rule '{rule_id}')"),
    )
}

pub(crate) fn quota_exceeded_error(project: &str, used: u64, quota: u64) -> Response {
    oci_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "QUOTA_EXCEEDED",
        &format!(
            "storage quota exceeded for project '{project}': used {used} bytes of {quota} bytes limit"
        ),
    )
}

fn require_feature_admin(
    state: &AppState,
    headers: &HeaderMap,
    feature_enabled: bool,
    feature_label: &str,
) -> Result<(String, Arc<ManagedProjectService>), Response> {
    if !feature_enabled {
        return Err(oci_error(
            StatusCode::NOT_FOUND,
            "UNSUPPORTED",
            &format!("{feature_label} API is disabled"),
        ));
    }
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

// --- Tag Immutability ---

#[derive(Debug, Deserialize)]
pub struct PutImmutabilityRequest {
    pub rules: Vec<ImmutabilityRule>,
}

pub async fn get_immutability(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let (_actor, svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().immutability_enabled,
        "tag immutability",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.get_immutability(&name) {
        Ok((rev, rules)) => json_response(
            StatusCode::OK,
            Some(rev),
            serde_json::json!({
                "revision": rev,
                "project": name,
                "rules": rules,
            }),
        ),
        Err(e) => map_project_error(e),
    }
}

pub async fn put_immutability(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(req): Json<PutImmutabilityRequest>,
) -> Response {
    let (actor, svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().immutability_enabled,
        "tag immutability",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let if_match = if_match_header(&headers);
    match svc.put_immutability(&actor, &name, req.rules, if_match) {
        Ok((rev, rules)) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                AuditOperation::AdminImmutabilityUpdate,
                &actor,
                Some(name.clone()),
                Some(format!("rules={}", rules.len())),
            );
            json_response(
                StatusCode::OK,
                Some(rev),
                serde_json::json!({
                    "revision": rev,
                    "project": name,
                    "rules": rules,
                }),
            )
        }
        Err(e) => map_project_error(e),
    }
}

// --- Tag Retention ---

#[derive(Debug, Deserialize)]
pub struct PutRetentionRequest {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub rules: Vec<RetentionRule>,
}

#[derive(Debug, Deserialize)]
pub struct RunRetentionRequest {
    #[serde(default)]
    pub dry_run: bool,
}

pub async fn get_retention(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let (_actor, svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().retention_enabled,
        "tag retention",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match svc.get_retention(&name) {
        Ok((rev, policy)) => {
            let last_run = state.lifecycle.last_run_for(&name);
            json_response(
                StatusCode::OK,
                Some(rev),
                serde_json::json!({
                    "revision": rev,
                    "project": name,
                    "enabled": policy.enabled,
                    "schedule": policy.schedule,
                    "rules": policy.rules,
                    "last_run": last_run,
                }),
            )
        }
        Err(e) => map_project_error(e),
    }
}

pub async fn put_retention(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(req): Json<PutRetentionRequest>,
) -> Response {
    let (actor, svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().retention_enabled,
        "tag retention",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let if_match = if_match_header(&headers);
    let policy = RetentionPolicyConfig {
        enabled: req.enabled,
        schedule: req.schedule,
        rules: req.rules,
    };
    match svc.put_retention(&actor, &name, policy, if_match) {
        Ok((rev, saved)) => {
            let last_run = state.lifecycle.last_run_for(&name);
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                AuditOperation::AdminRetentionUpdate,
                &actor,
                Some(name.clone()),
                Some(format!(
                    "enabled={} rules={}",
                    saved.enabled,
                    saved.rules.len()
                )),
            );
            json_response(
                StatusCode::OK,
                Some(rev),
                serde_json::json!({
                    "revision": rev,
                    "project": name,
                    "enabled": saved.enabled,
                    "schedule": saved.schedule,
                    "rules": saved.rules,
                    "last_run": last_run,
                }),
            )
        }
        Err(e) => map_project_error(e),
    }
}

pub async fn run_retention(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(req): Json<RunRetentionRequest>,
) -> Response {
    let (actor, svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().retention_enabled,
        "tag retention",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state
        .lifecycle
        .run_retention(
            &name,
            req.dry_run,
            &actor,
            &svc,
            &state.catalog_query_service,
            &state.manifest_service,
            state.audit_log.as_deref(),
        )
        .await
    {
        Ok(res) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                AuditOperation::AdminRetentionRun,
                &actor,
                Some(name),
                Some(format!(
                    "run_id={} dry_run={} deleted={} retained={} immutable={}",
                    res.run_id,
                    res.dry_run,
                    res.deleted_tags,
                    res.retained_tags,
                    res.skipped_immutable_tags
                )),
            );
            json_response(
                StatusCode::OK,
                None,
                serde_json::to_value(&res).unwrap_or_default(),
            )
        }
        Err(e) => map_lifecycle_error(e),
    }
}

// --- Storage Quota Recalculation ---

pub async fn recalculate_quota(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> Response {
    let (actor, _svc) = match require_feature_admin(
        &state,
        &headers,
        state.lifecycle.capabilities().storage_quotas_enabled,
        "storage quotas",
    ) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let live = state.project_snapshot();
    if !live.contains_project(&name) {
        return oci_error(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            &format!("project '{name}' not found"),
        );
    }
    let quota = live.quota_for(&name);
    match state
        .lifecycle
        .recalculate_project_usage(&name, &state.catalog_query_service)
        .await
    {
        Ok(used_bytes) => {
            record_admin_audit(
                &state,
                &headers,
                &extensions,
                AuditOperation::AdminQuotaUpdate,
                &actor,
                Some(name.clone()),
                Some(format!("recalculated used_bytes={used_bytes}")),
            );
            json_response(
                StatusCode::OK,
                None,
                serde_json::json!({
                    "project": name,
                    "used_bytes": used_bytes,
                    "storage_quota_bytes": quota,
                }),
            )
        }
        Err(e) => map_lifecycle_error(e),
    }
}

#[cfg(test)]
mod tests {
    use crate::AppState;
    use crate::config::Config;
    use crate::storage::fs::FsStorage;
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use base64::Engine as _;
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn basic_auth(user: &str, pass: &str) -> String {
        let raw = format!("{user}:{pass}");
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
        )
    }

    async fn read_json(resp: axum::response::Response) -> serde_json::Value {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "invalid json on HTTP {status} ({e}): {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    }

    async fn push_blob_and_manifest(
        router: &axum::Router,
        auth_header: &str,
        repo: &str,
        tag: &str,
        config_payload: &[u8],
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        use sha2::Digest as _;
        let cfg_digest = format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(config_payload))
        );

        // 1. Start upload
        let start = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v2/{repo}/blobs/uploads/"))
                    .header(header::AUTHORIZATION, auth_header)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if start.status() != StatusCode::ACCEPTED {
            let st = start.status();
            let body = read_json(start).await;
            return (st, None, body);
        }
        let loc = start
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        // 2. Finalize upload
        let sep = if loc.contains('?') { '&' } else { '?' };
        let put_blob = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("{loc}{sep}digest={cfg_digest}"))
                    .header(header::AUTHORIZATION, auth_header)
                    .header(header::CONTENT_LENGTH, config_payload.len().to_string())
                    .body(Body::from(config_payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        if put_blob.status() != StatusCode::CREATED {
            let st = put_blob.status();
            let body = read_json(put_blob).await;
            return (st, None, body);
        }

        // 3. Put manifest
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": cfg_digest,
                "size": config_payload.len()
            },
            "layers": []
        });
        let mbytes = serde_json::to_vec(&manifest).unwrap();
        let put_m = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/v2/{repo}/manifests/{tag}"))
                    .header(header::AUTHORIZATION, auth_header)
                    .header(
                        header::CONTENT_TYPE,
                        "application/vnd.oci.image.manifest.v1+json",
                    )
                    .body(Body::from(mbytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = put_m.status();
        let digest = put_m
            .headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = if status.is_success() {
            serde_json::Value::Null
        } else {
            read_json(put_m).await
        };
        (status, digest, body)
    }

    #[tokio::test]
    async fn lifecycle_immutability_retention_and_quotas_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_env().unwrap();
        cfg.fs_root = tmp.path().join("storage");
        std::fs::create_dir_all(&cfg.fs_root).unwrap();
        cfg.admin_api.enabled = true;
        cfg.admin_api.username = Some("admin".into());
        cfg.admin_api.password = Some(naust_auth::SecretString::new("adminpass"));
        cfg.admin_api.project_management_enabled = true;
        cfg.admin_api.project_state_path = tmp.path().join("projects.managed.toml");
        cfg.admin_api.immutability_enabled = true;
        cfg.admin_api.retention_enabled = true;
        cfg.admin_api.storage_quotas_enabled = true;
        cfg.push_username = Some("admin".into());
        cfg.push_password = Some(naust_auth::SecretString::new("adminpass"));
        cfg.push_implies_delete = true;
        cfg.auth_strategy = crate::config::AuthStrategy::Basic;

        let storage = Arc::new(FsStorage::new(cfg.fs_root.clone(), 10 * 1024 * 1024));
        let state = AppState::new_test(Arc::new(cfg), storage, None);
        let router = crate::supervisor::build_router(state);
        let admin_auth = basic_auth("admin", "adminpass");

        // 1. /_meta/whoami exposes all 3 lifecycle capability flags
        let who_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(who_resp.status(), StatusCode::OK);
        let who = read_json(who_resp).await;
        assert_eq!(who["immutability_enabled"], true);
        assert_eq!(who["retention_enabled"], true);
        assert_eq!(who["storage_quotas_enabled"], true);

        // 2. Create project "acme"
        let create_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_meta/projects")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "name": "acme", "description": "Acme" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let rev = read_json(create_resp).await["revision"].as_u64().unwrap();

        // 3. Configure tag immutability rule: protect v* except *-rc*
        let put_imm = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/_admin/projects/acme/immutability")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, format!("\"{rev}\""))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "rules": [{
                                "id": "imm-release",
                                "enabled": true,
                                "repo_pattern": "**",
                                "tag_pattern": "v*",
                                "exclude_tag_pattern": "*-rc*"
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_imm.status(), StatusCode::OK);
        let rev = read_json(put_imm).await["revision"].as_u64().unwrap();

        // Stale If-Match returns 412
        let stale = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/_admin/projects/acme/immutability")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, "\"1\"")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::json!({ "rules": [] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);

        // 4. First push of immutable tag v1.0.0 succeeds; overwrite fails 412 TAG_IMMUTABLE
        let (st, d_v1, _) =
            push_blob_and_manifest(&router, &admin_auth, "acme/app", "v1.0.0", b"{\"v\":1}").await;
        assert_eq!(st, StatusCode::CREATED);
        let d_v1 = d_v1.unwrap();

        let (st2, _, body2) =
            push_blob_and_manifest(&router, &admin_auth, "acme/app", "v1.0.0", b"{\"v\":2}").await;
        assert_eq!(st2, StatusCode::PRECONDITION_FAILED);
        assert_eq!(body2["errors"][0]["code"], "TAG_IMMUTABLE");

        // Deleting immutable tag fails 412 TAG_IMMUTABLE
        let del_tag = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v2/acme/app/tags/reference/v1.0.0")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_tag.status(), StatusCode::PRECONDITION_FAILED);

        // Deleting manifest referenced by immutable tag fails 412 TAG_IMMUTABLE
        let del_man = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/v2/acme/app/manifests/{d_v1}"))
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_man.status(), StatusCode::PRECONDITION_FAILED);

        // Excluded tag v1.0.0-rc1 can be pushed and overwritten
        let (st_rc1, _, _) = push_blob_and_manifest(
            &router,
            &admin_auth,
            "acme/app",
            "v1.0.0-rc1",
            b"{\"rc\":1}",
        )
        .await;
        assert_eq!(st_rc1, StatusCode::CREATED);
        let (st_rc2, _, _) = push_blob_and_manifest(
            &router,
            &admin_auth,
            "acme/app",
            "v1.0.0-rc1",
            b"{\"rc\":2}",
        )
        .await;
        assert_eq!(st_rc2, StatusCode::CREATED);

        // Push another disposable tag dev-1
        let (st_dev, _, _) =
            push_blob_and_manifest(&router, &admin_auth, "acme/app", "dev-1", b"{\"dev\":1}").await;
        assert_eq!(st_dev, StatusCode::CREATED);

        // 5. Retention policy: keep only "latest" (0 of others) -> dry-run then live run
        let put_ret = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/_admin/projects/acme/retention")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, format!("\"{rev}\""))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "enabled": true,
                            "schedule": "0 3 * * *",
                            "rules": [{
                                "id": "ret-clean",
                                "enabled": true,
                                "repo_pattern": "**",
                                "tag_pattern": "**",
                                "keep_tags": ["latest"]
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_ret.status(), StatusCode::OK);
        let rev = read_json(put_ret).await["revision"].as_u64().unwrap();

        // Dry run
        let dry_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_admin/projects/acme/retention/run")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "dry_run": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dry_resp.status(), StatusCode::OK);
        let dry = read_json(dry_resp).await;
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["deleted_tags"], 2); // dev-1 + v1.0.0-rc1
        assert_eq!(dry["skipped_immutable_tags"], 1); // v1.0.0

        // Live run deletes dev-1 + v1.0.0-rc1, preserves immutable v1.0.0, and does NOT bump config revision
        let live_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_admin/projects/acme/retention/run")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "dry_run": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live_resp.status(), StatusCode::OK);
        let live = read_json(live_resp).await;
        assert_eq!(live["deleted_tags"], 2);
        assert_eq!(live["skipped_immutable_tags"], 1);

        // Verify GET retention reports last_run and unchanged revision
        let get_ret = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_admin/projects/acme/retention")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_ret.status(), StatusCode::OK);
        let ret_json = read_json(get_ret).await;
        assert_eq!(ret_json["revision"], rev);
        assert_eq!(ret_json["last_run"]["deleted_tags"], 2);

        // 6. Per-project storage quota: recalculate, enforce 413 QUOTA_EXCEEDED, then lift quota
        let recalc = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/_admin/projects/acme/quota/recalculate")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(recalc.status(), StatusCode::OK);
        let recalc_json = read_json(recalc).await;
        let used = recalc_json["used_bytes"].as_u64().unwrap();
        assert!(used > 0);

        // Set quota to `used + 10` bytes
        let patch_q = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/_admin/projects/acme")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, format!("\"{rev}\""))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "storage_quota_bytes": used + 10 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_q.status(), StatusCode::OK);
        let rev = read_json(patch_q).await["revision"].as_u64().unwrap();

        // Pushing a 200-byte blob must fail with 413 QUOTA_EXCEEDED
        let big_cfg = vec![b'x'; 200];
        let (st_q, _, body_q) =
            push_blob_and_manifest(&router, &admin_auth, "acme/app", "quota-test", &big_cfg).await;
        assert_eq!(st_q, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body_q["errors"][0]["code"], "QUOTA_EXCEEDED");

        // Clear quota (`null`) -> push succeeds!
        let clear_q = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/_admin/projects/acme")
                    .header(header::AUTHORIZATION, &admin_auth)
                    .header(header::IF_MATCH, format!("\"{rev}\""))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "storage_quota_bytes": null }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clear_q.status(), StatusCode::OK);

        let (st_ok, _, _) =
            push_blob_and_manifest(&router, &admin_auth, "acme/app", "quota-test", &big_cfg).await;
        assert_eq!(st_ok, StatusCode::CREATED);
    }
}
