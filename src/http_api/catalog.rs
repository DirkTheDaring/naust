use crate::{
    AppState, ProxyContext,
    http_api::errors,
    http_api::handlers::{format_rfc3339, query_bool, registry_headers, url_encode_component},
    request_routing::V2RouteMode,
    storage::{RepoTimestamps, StorageError},
};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt as _;
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

pub async fn catalog_list(
    state: AppState,
    headers: &HeaderMap,
    method: Method,
    query: &HashMap<String, String>,
    route_mode: V2RouteMode,
    proxy_ctx: Option<ProxyContext>,
) -> Response {
    match method {
        Method::GET | Method::HEAD => {
            let n = query.get("n").and_then(|s| s.parse::<usize>().ok());
            let last = query.get("last").cloned();
            let params = crate::application::CatalogQueryParams { n, last };

            let proxy_target = match route_mode {
                V2RouteMode::Default => None,
                V2RouteMode::ProxyOnly => match proxy_ctx.as_ref() {
                    Some(ctx) => Some(ctx),
                    None => return errors::internal_error().into_response(),
                },
            };

            let listed = match state
                .catalog_query_service
                .list_repositories(proxy_target)
                .await
            {
                Ok(repos) => repos,
                Err(crate::application::CatalogQueryError::Storage(StorageError::Unsupported)) => {
                    return errors::not_implemented().into_response();
                }
                Err(_) => return errors::internal_error().into_response(),
            };
            let visible = match visible_repositories(&state, headers, listed) {
                Ok(repos) => repos,
                Err(resp) => return resp,
            };
            let (page_repositories, has_more) =
                page_repository_names(visible, params.n, params.last.as_deref());
            let next_last = if has_more {
                page_repositories.last().cloned()
            } else {
                None
            };
            {
                let payload = serde_json::json!({
                    "repositories": page_repositories,
                });
                let bytes = match serde_json::to_vec(&payload) {
                    Ok(b) => b,
                    Err(_) => return errors::internal_error().into_response(),
                };

                let mut headers = registry_headers();
                headers.insert("Content-Type", "application/json".parse().unwrap());
                headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());

                if has_more
                    && let (Some(n_raw), Some(last_repo)) = (query.get("n"), next_last.as_deref())
                {
                    let last_repo = url_encode_component(last_repo);
                    let link = format!("</v2/_catalog?n={n_raw}&last={last_repo}>; rel=\"next\"");
                    if let Ok(v) = http::HeaderValue::from_str(&link) {
                        headers.insert(http::header::LINK, v);
                    }
                }

                if method == Method::HEAD {
                    return (StatusCode::OK, headers).into_response();
                }
                (StatusCode::OK, headers, Body::from(bytes)).into_response()
            }
        }
        _ => errors::method_not_allowed("GET, HEAD"),
    }
}

fn visible_repositories(
    state: &AppState,
    headers: &HeaderMap,
    repos: Vec<String>,
) -> Result<Vec<String>, Response> {
    match crate::auth::authorize_catalog(state, headers) {
        crate::auth::CatalogAccess::Denied => {
            Err(crate::auth::unauthorized_catalog_challenge(state).into_response())
        }
        crate::auth::CatalogAccess::Full => Ok(repos),
        crate::auth::CatalogAccess::PublicOnly => {
            Ok(state.authz_snapshot().filter_public_repos(repos))
        }
    }
}

fn page_repository_names(
    mut names: Vec<String>,
    n: Option<usize>,
    last: Option<&str>,
) -> (Vec<String>, bool) {
    names.sort();
    let total = names.len();
    let n_take = n.unwrap_or(usize::MAX);
    let start = match last {
        Some(last) => names
            .iter()
            .position(|name| name.as_str() > last)
            .unwrap_or(names.len()),
        None => 0,
    };
    let end = start.saturating_add(n_take).min(total);
    let page: Vec<String> = names
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    let has_more = n.is_some() && !page.is_empty() && page.len() == n_take && end < total;
    (page, has_more)
}

pub fn repo_org(name: &str) -> Option<&str> {
    name.split_once('/').map(|(org, _)| org)
}

pub fn system_time_to_rfc3339_opt(t: Option<SystemTime>) -> Option<String> {
    let t = t?;
    let secs = t.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(format_rfc3339(secs))
}

pub fn repo_meta_from_timestamps(name: &str, ts: RepoTimestamps) -> serde_json::Value {
    let last_push = system_time_to_rfc3339_opt(ts.last_tag_update);
    let last_manifest_change = system_time_to_rfc3339_opt(ts.last_manifest_update);
    let last_change_time = match (ts.last_tag_update, ts.last_manifest_update) {
        (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let last_change = system_time_to_rfc3339_opt(last_change_time);

    let org = repo_org(name);

    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), serde_json::json!(name));
    if let Some(org) = org {
        obj.insert("org".to_string(), serde_json::json!(org));
    } else {
        obj.insert("org".to_string(), serde_json::Value::Null);
    }
    obj.insert("last_change".to_string(), serde_json::json!(last_change));
    obj.insert("last_push".to_string(), serde_json::json!(last_push));
    obj.insert(
        "last_manifest_change".to_string(),
        serde_json::json!(last_manifest_change),
    );

    serde_json::Value::Object(obj)
}

pub async fn meta_orgs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let repos = match visible_repositories(&state, &headers, repos) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let mut orgs: Vec<String> = repos
        .iter()
        .filter_map(|r| repo_org(r).map(|o| o.to_string()))
        .collect();

    // Merge managed projects (including empty ones) while preventing private project
    // name enumeration: public projects are visible to all; private empty projects are
    // visible only to admins or callers holding a grant covering `<project>/`.
    let project_live = state.project_snapshot();
    if project_live.enabled && !project_live.projects.is_empty() {
        let auth = state.auth_snapshot();
        let caller = crate::auth::inspect_caller(&state, &headers);
        let caller_is_admin = caller.is_admin;
        let caller_user = caller
            .subject
            .as_deref()
            .and_then(|s| s.strip_prefix("user:").or(Some(s)))
            .and_then(|uname| {
                auth.users
                    .accounts
                    .iter()
                    .find(|u| u.name == uname && u.enabled)
            });

        for proj in &project_live.projects {
            if orgs.iter().any(|o| o == proj) {
                continue;
            }
            let (is_private, _) = auth.repo_visibility(proj);
            if !is_private || caller_is_admin {
                orgs.push(proj.clone());
                continue;
            }
            let probe = format!("{proj}/probe");
            // Check direct RBAC grants for authenticated human user (handles catalog-only Bearer tokens used by naust-ui).
            let user_has_grant = caller_user.is_some_and(|u| {
                let mut grants = u.grants.clone();
                for gname in &u.groups {
                    if let Some(g) = auth.users.groups.iter().find(|eg| eg.name == *gname) {
                        grants.extend(g.grants.clone());
                    }
                }
                crate::registry::CanonicalRepoName::parse(&probe)
                    .ok()
                    .is_some_and(|repo_name| {
                        grants.iter().any(|g| g.repo_pattern.matches(&repo_name))
                    })
            });
            if user_has_grant
                || crate::auth::authorize_repo_action(
                    &state,
                    &headers,
                    &probe,
                    crate::security::RepoAction::Pull,
                )
                .is_ok()
                || crate::auth::authorize_repo_action(
                    &state,
                    &headers,
                    &probe,
                    crate::security::RepoAction::Push,
                )
                .is_ok()
            {
                orgs.push(proj.clone());
            }
        }
    }

    orgs.sort();
    orgs.dedup();

    let search_q = normalized_search_query(&query);
    if let Some(ref q) = search_q {
        orgs.retain(|o| o.to_ascii_lowercase().contains(q.as_str()));
    }

    let total = orgs.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX);
    let start_idx = query
        .get("last")
        .and_then(|last| orgs.iter().position(|t| t == last))
        .map(|i| i.saturating_add(1))
        .unwrap_or(0);
    let end_idx = start_idx.saturating_add(n).min(total);
    let page: Vec<String> = orgs
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    let has_more = end_idx < total;

    let payload = serde_json::json!({
        "orgs": page,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    if has_more
        && let (Some(n_raw), Some(last_org)) = (
            query.get("n"),
            payload
                .get("orgs")
                .and_then(|v| v.as_array())
                .and_then(|a| a.last())
                .and_then(|x| x.as_str()),
        )
    {
        let last_org = url_encode_component(last_org);
        let mut link = format!("</_meta/orgs?n={n_raw}&last={last_org}");
        if let Some(ref q) = search_q {
            link.push_str(&format!("&q={}", url_encode_component(q)));
        }
        link.push_str(">; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(http::header::LINK, v);
        }
    }

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

pub async fn meta_org_repos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let repos = match visible_repositories(&state, &headers, repos) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let org_prefix = format!("{org}/");
    let mut matching: Vec<&String> = repos
        .iter()
        .filter(|r| r.starts_with(&org_prefix))
        .collect();
    matching.sort();

    let total = matching.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX);
    let start_idx = query
        .get("last")
        .and_then(|last| matching.iter().position(|t| *t == last))
        .map(|i| i.saturating_add(1))
        .unwrap_or(0);
    let end_idx = start_idx.saturating_add(n).min(total);
    let page: Vec<&String> = matching
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    let has_more = end_idx < total;

    let auth = state.auth_snapshot();
    let mut out_repos: Vec<serde_json::Value> = Vec::new();
    for repo in page {
        let ts: naust_core::storage::RepoTimestamps = state
            .catalog_query_service
            .repo_timestamps(repo, None)
            .await
            .unwrap_or_default();
        let mut meta = repo_meta_from_timestamps(repo, ts);
        if let Some(obj) = meta.as_object_mut() {
            obj.insert(
                "public_pull".to_string(),
                serde_json::json!(!auth.is_repo_private(repo)),
            );
        }
        out_repos.push(meta);
    }

    let payload = serde_json::json!({
        "org": org,
        "repositories": out_repos,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    if has_more
        && let (Some(n_raw), Some(last_repo)) = (
            query.get("n"),
            payload
                .get("repositories")
                .and_then(|v| v.as_array())
                .and_then(|a| a.last())
                .and_then(|x| x.get("name"))
                .and_then(|x| x.as_str()),
        )
    {
        let last_repo = url_encode_component(last_repo);
        let link = format!("</_meta/orgs/{org}/repos?n={n_raw}&last={last_repo}>; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(http::header::LINK, v);
        }
    }

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

pub async fn meta_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    match crate::auth::authorize_catalog(&state, &headers) {
        crate::auth::CatalogAccess::Denied => {
            return crate::auth::unauthorized_catalog_challenge(&state).into_response();
        }
        crate::auth::CatalogAccess::PublicOnly if state.auth_snapshot().is_repo_private(&name) => {
            return errors::name_unknown().into_response();
        }
        crate::auth::CatalogAccess::Full | crate::auth::CatalogAccess::PublicOnly => {}
    }

    let ts = match state
        .catalog_query_service
        .repo_timestamps(&name, None)
        .await
    {
        Ok(t) => t,
        // Absence (missing repository) and structurally invalid names present
        // as unknown; genuine inspection failures must not masquerade as 404.
        Err(crate::application::CatalogQueryError::Storage(StorageError::NotFound))
        | Err(crate::application::CatalogQueryError::Storage(StorageError::InvalidRepoName(_))) => {
            return errors::name_unknown().into_response();
        }
        Err(_) => return errors::internal_error().into_response(),
    };

    let tag_count = match state.tag_query_service.list_tags(&name, None).await {
        Ok(tags) => tags.len(),
        Err(crate::application::TagQueryError::NotFound) => 0,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut payload = repo_meta_from_timestamps(&name, ts);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("tag_count".to_string(), serde_json::json!(tag_count));
        obj.insert(
            "public_pull".to_string(),
            serde_json::json!(!state.auth_snapshot().is_repo_private(&name)),
        );
    }
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

pub async fn meta_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repos = match state.catalog_query_service.list_repositories(None).await {
        Ok(r) => r,
        Err(_) => return errors::internal_error().into_response(),
    };
    let mut repos = match visible_repositories(&state, &headers, repos) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    if let Some(org) = query.get("org") {
        let prefix = format!("{org}/");
        repos.retain(|r| r == org || r.starts_with(&prefix));
    }
    let search_q = normalized_search_query(&query);
    if let Some(ref q) = search_q {
        repos.retain(|r| r.to_ascii_lowercase().contains(q.as_str()));
    }
    repos.sort();

    let total = repos.len();
    let n_opt = query.get("n").and_then(|s| s.parse::<usize>().ok());
    let n = n_opt.unwrap_or(usize::MAX);
    let start_idx = query
        .get("last")
        .and_then(|last| repos.iter().position(|t| t == last))
        .map(|i| i.saturating_add(1))
        .unwrap_or(0);
    let end_idx = start_idx.saturating_add(n).min(total);
    let page: Vec<String> = repos
        .into_iter()
        .skip(start_idx)
        .take(end_idx.saturating_sub(start_idx))
        .collect();
    let has_more = end_idx < total;

    let include_platforms = query_bool(&query, "include_platforms");
    let include_tags = query_bool(&query, "include_tags") || include_platforms;

    let auth_snap = state.auth_snapshot();
    let mut repos_out: Vec<serde_json::Value> = Vec::new();
    for repo in &page {
        let public_pull = !auth_snap.is_repo_private(repo);
        match state
            .catalog_query_service
            .repo_timestamps(repo, None)
            .await
        {
            Ok(ts) => {
                let mut meta = repo_meta_from_timestamps(repo, ts);
                if let Some(obj) = meta.as_object_mut() {
                    obj.insert("public_pull".to_string(), serde_json::json!(public_pull));
                }
                if include_tags {
                    let tags = match state.tag_query_service.list_tags(repo, None).await {
                        Ok(t) => t,
                        Err(crate::application::TagQueryError::NotFound) => Vec::new(),
                        Err(_) => return errors::internal_error().into_response(),
                    };
                    if let Some(obj) = meta.as_object_mut() {
                        obj.insert("tag_count".to_string(), serde_json::json!(tags.len()));
                        obj.insert("tags".to_string(), serde_json::json!(tags));

                        if include_platforms {
                            let catalog_service = state.catalog_query_service.clone();
                            let repo = repo.to_string();
                            let tag_details = futures_util::stream::iter(
                                obj.get("tags")
                                    .and_then(|t| t.as_array())
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|t| t.as_str().map(|s| s.to_string()))
                                    .collect::<Vec<_>>(),
                            )
                            .map(|tag| {
                                let catalog_service = catalog_service.clone();
                                let repo = repo.clone();
                                async move {
                                    catalog_service
                                        .tag_platforms_for_repo(&repo, &tag, None)
                                        .await
                                }
                            })
                            .buffer_unordered(16)
                            .collect::<Vec<_>>()
                            .await;

                            let tag_details = tag_details
                                .into_iter()
                                .filter_map(Result::ok)
                                .collect::<Vec<_>>();
                            obj.insert("tag_details".to_string(), serde_json::json!(tag_details));
                        }
                    }
                }
                repos_out.push(meta);
            }
            Err(crate::application::CatalogQueryError::Storage(StorageError::NotFound)) => {
                repos_out.push(serde_json::json!({"name": repo, "org": repo_org(repo)}));
            }
            Err(_) => return errors::internal_error().into_response(),
        }
    }

    let payload = serde_json::json!({
        "repositories": repos_out,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    if has_more && let (Some(n_raw), Some(last_repo)) = (query.get("n"), page.last()) {
        let last_repo = url_encode_component(last_repo);
        let mut link = format!("</_meta/catalog?n={n_raw}&last={last_repo}");
        if let Some(org) = query.get("org") {
            let org = url_encode_component(org);
            link.push_str(&format!("&org={org}"));
        }
        if let Some(ref q) = search_q {
            link.push_str(&format!("&q={}", url_encode_component(q)));
        }
        if include_tags && !include_platforms {
            link.push_str("&include_tags=true");
        }
        if include_platforms {
            link.push_str("&include_platforms=true");
        }
        link.push_str(">; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(http::header::LINK, v);
        }
    }

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

fn normalized_search_query(query: &HashMap<String, String>) -> Option<String> {
    let raw = query.get("q")?.trim();
    if raw.is_empty() {
        return None;
    }
    let capped: String = raw.chars().take(256).collect();
    Some(capped.to_ascii_lowercase())
}

/// Paginated, enriched tag listing for UI tables (`GET /_meta/tags/{*name}`).
///
/// Enforces repository pull authorization (`RepoAction::Pull`) so users with
/// repository-scoped tokens (without catalog access) can inspect tags while
/// private repositories remain protected (ADR-024).
pub async fn meta_repo_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if crate::registry::CanonicalRepoName::parse(&name).is_err() {
        return errors::name_invalid().into_response();
    }

    if let Err(resp) = crate::auth::authorize_repo_action(
        &state,
        &headers,
        &name,
        crate::security::RepoAction::Pull,
    ) {
        return resp;
    }

    let n = query
        .get("n")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(25)
        .clamp(1, crate::application::MAX_ENRICHED_TAGS_PAGE);
    let last = query.get("last").map(|s| s.as_str());
    let include_platforms = query_bool(&query, "include_platforms");

    let page = match state
        .catalog_query_service
        .list_enriched_tags_page(&name, n, last, include_platforms, None)
        .await
    {
        Ok(p) => p,
        Err(crate::application::CatalogQueryError::Storage(StorageError::NotFound)) => {
            return errors::name_unknown().into_response();
        }
        Err(crate::application::CatalogQueryError::Storage(StorageError::InvalidRepoName(_))) => {
            return errors::name_invalid().into_response();
        }
        Err(_) => return errors::internal_error().into_response(),
    };

    let payload = serde_json::json!({
        "repo": page.repo,
        "total": page.total,
        "tags": page.tags,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    resp_headers.insert(http::header::CACHE_CONTROL, "no-store".parse().unwrap());
    if page.has_more
        && let Some(ref next_last) = page.next_last
    {
        let mut link = format!(
            "</_meta/tags/{name}?n={n}&last={}",
            url_encode_component(next_last)
        );
        if include_platforms {
            link.push_str("&include_platforms=true");
        }
        link.push_str(">; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(http::header::LINK, v);
        }
    }

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

/// Harbor-style artifact-centric listing (`GET /_meta/artifacts/{*name}`).
///
/// Lists all manifests (both tagged and untagged) in a repository so UIs can
/// display untagged artifacts and delete them by digest (`DELETE /v2/{name}/manifests/{digest}`).
pub async fn meta_repo_artifacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if crate::registry::CanonicalRepoName::parse(&name).is_err() {
        return errors::name_invalid().into_response();
    }

    if let Err(resp) = crate::auth::authorize_repo_action(
        &state,
        &headers,
        &name,
        crate::security::RepoAction::Pull,
    ) {
        return resp;
    }

    let filter = match query
        .get("filter")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("all") => crate::application::ArtifactFilter::All,
        Some("tagged") => crate::application::ArtifactFilter::Tagged,
        Some("untagged") => crate::application::ArtifactFilter::Untagged,
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                registry_headers(),
                axum::Json(serde_json::json!({
                    "errors": [{
                        "code": "INVALID_INPUT",
                        "message": "filter must be one of 'all', 'tagged', or 'untagged'"
                    }]
                })),
            )
                .into_response();
        }
    };

    let n = query
        .get("n")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(25)
        .clamp(1, crate::application::MAX_ENRICHED_TAGS_PAGE);
    let last = query.get("last").map(|s| s.as_str());
    let include_platforms = query_bool(&query, "include_platforms");

    let page = match state
        .catalog_query_service
        .list_artifacts_page(&name, n, last, filter, include_platforms, None)
        .await
    {
        Ok(p) => p,
        Err(crate::application::CatalogQueryError::Storage(StorageError::NotFound)) => {
            return errors::name_unknown().into_response();
        }
        Err(crate::application::CatalogQueryError::Storage(StorageError::InvalidRepoName(_))) => {
            return errors::name_invalid().into_response();
        }
        Err(_) => return errors::internal_error().into_response(),
    };

    let payload = serde_json::json!({
        "repo": page.repo,
        "total": page.total,
        "tagged_count": page.tagged_count,
        "untagged_count": page.untagged_count,
        "artifacts": page.artifacts,
    });
    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    resp_headers.insert(http::header::CACHE_CONTROL, "no-store".parse().unwrap());
    if page.has_more
        && let Some(ref next_last) = page.next_last
    {
        let mut link = format!(
            "</_meta/artifacts/{name}?n={n}&last={}",
            url_encode_component(next_last)
        );
        if let Some(f) = query.get("filter").filter(|s| !s.trim().is_empty()) {
            link.push_str(&format!("&filter={}", url_encode_component(f)));
        }
        if include_platforms {
            link.push_str("&include_platforms=true");
        }
        link.push_str(">; rel=\"next\"");
        if let Ok(v) = http::HeaderValue::from_str(&link) {
            resp_headers.insert(http::header::LINK, v);
        }
    }

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

/// Caller identity and UI capability check (`GET /_meta/whoami`).
///
/// Always returns `200 OK` (with `Cache-Control: no-store`) describing only
/// what the presented credentials prove — never leaking RBAC policy tables.
/// When `?repo=<name>` is passed, evaluates `pull`/`push`/`delete` against the
/// presented credentials for conditional UI rendering.
pub async fn meta_whoami(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let caller = crate::auth::inspect_caller(&state, &headers);
    let scopes_json: Vec<serde_json::Value> = caller
        .scopes
        .iter()
        .map(|s| {
            serde_json::json!({
                "type": s.typ,
                "name": s.name,
                "actions": s.actions,
            })
        })
        .collect();

    let mut payload = serde_json::json!({
        "authenticated": caller.authenticated,
        "subject": caller.subject,
        "auth_method": caller.auth_method,
        "anonymous_pull": caller.anonymous_pull,
        "can_catalog": caller.can_catalog,
        "is_admin": caller.is_admin,
        "auth_management_enabled": state.auth_admin.is_some(),
        "proxy_management_enabled": state.proxy_admin.is_some(),
        "project_management_enabled": state.project_admin.is_some(),
        "can_create_project": crate::http_api::admin_projects::can_caller_create_project(&state, &headers).await,
        "audit_log_enabled": state.audit_log.is_some(),
        "immutability_enabled": state.lifecycle.capabilities().immutability_enabled,
        "retention_enabled": state.lifecycle.capabilities().retention_enabled,
        "storage_quotas_enabled": state.lifecycle.capabilities().storage_quotas_enabled,
        "scopes": scopes_json,
    });

    if let Some(repo) = query.get("repo") {
        if crate::registry::CanonicalRepoName::parse(repo).is_err() {
            return errors::name_invalid().into_response();
        }
        let pull = crate::auth::authorize_repo_action(
            &state,
            &headers,
            repo,
            crate::security::RepoAction::Pull,
        )
        .is_ok();
        let push = crate::auth::authorize_repo_action(
            &state,
            &headers,
            repo,
            crate::security::RepoAction::Push,
        )
        .is_ok();
        let delete = crate::auth::authorize_repo_action(
            &state,
            &headers,
            repo,
            crate::security::RepoAction::Delete,
        )
        .is_ok();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "repo_actions".to_string(),
                serde_json::json!({
                    "repo": repo,
                    "pull": pull,
                    "push": push,
                    "delete": delete,
                }),
            );
        }
    }

    let bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return errors::internal_error().into_response(),
    };

    let mut resp_headers = registry_headers();
    resp_headers.insert("Content-Type", "application/json".parse().unwrap());
    resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
    resp_headers.insert(http::header::CACHE_CONTROL, "no-store".parse().unwrap());

    (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
}

#[cfg(test)]
mod tests {
    use crate::security::{TokenScope, issue_bearer_token_with_key};
    use axum::body::Body;
    use http::{Request, StatusCode};
    use sha2::Digest as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tower::ServiceExt as _;

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn setup_meta_app() -> (axum::Router, Arc<crate::config::Config>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let fs_root = dir.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();
        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.fs_root = fs_root.clone();
        cfg.anonymous_pull = true;
        cfg.users.enabled = true;
        cfg.private_name_prefixes = vec!["secret".to_string()];
        cfg.token_service = "registry.local".to_string();
        cfg.token_signing_key = naust_auth::SecretString::new("meta-test-signing-key-12345");
        cfg.token_signing_keys = vec![crate::security::TokenSigningKey {
            kid: "k1".to_string(),
            key: cfg.token_signing_key.clone(),
        }];
        cfg.token_signing_key_ephemeral = false;
        let cfg = Arc::new(cfg);

        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root,
            cfg.max_upload_bytes,
        ));
        let wiring = crate::storage::ports::StorageWiring::from_backend(storage.clone());

        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "size": 2,
                "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
            },
            "layers": []
        });
        let manifest_bytes = bytes::Bytes::from(serde_json::to_vec(&manifest_json).unwrap());
        let mut hasher = sha2::Sha256::new();
        sha2::Digest::update(&mut hasher, &manifest_bytes);
        let digest = crate::registry::digest::Digest::parse(&format!(
            "sha256:{}",
            hex::encode(sha2::Digest::finalize(hasher))
        ))
        .unwrap();

        for (repo, tags) in [
            ("acme/team/app", vec!["v1", "v2", "v3"]),
            ("library/alpine", vec!["latest"]),
            ("secret/internal", vec!["prod"]),
        ] {
            wiring
                .manifest_lifecycle()
                .put_manifest(repo, &digest, manifest_bytes.clone())
                .await
                .unwrap();
            for t in tags {
                wiring
                    .manifest_lifecycle()
                    .set_tag(repo, t, &digest)
                    .await
                    .unwrap();
            }
        }

        let state = crate::app_state::AppState::new_test(cfg.clone(), storage, None);
        let app = crate::supervisor::build_router(state);
        (app, cfg, dir)
    }

    #[tokio::test]
    async fn meta_tags_paginates_multi_segment_repo_and_enforces_pull_auth() {
        let (app, cfg, _dir) = setup_meta_app().await;

        // 1. Public multi-segment repo: page 1 (n=2)
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/acme/team/app?n=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let link = res
            .headers()
            .get(http::header::LINK)
            .expect("must include Link header")
            .to_str()
            .unwrap()
            .to_string();
        assert!(link.contains("/_meta/tags/acme/team/app?n=2&last=v2"));
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["repo"], "acme/team/app");
        assert_eq!(body["total"], 3);
        assert_eq!(body["tags"].as_array().unwrap().len(), 2);
        assert_eq!(body["tags"][0]["tag"], "v1");
        assert_eq!(body["tags"][1]["tag"], "v2");
        assert!(body["tags"][0]["size_bytes"].as_u64().unwrap() > 0);
        assert!(body["tags"][0].get("platforms").is_none());

        // 2. Page 2 with include_platforms=true
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/acme/team/app?n=2&last=v2&include_platforms=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get(http::header::LINK).is_none());
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["tags"].as_array().unwrap().len(), 1);
        assert_eq!(body["tags"][0]["tag"], "v3");
        assert_eq!(body["tags"][0]["kind"], "manifest");

        // 3. Private repo requires repository pull token (anonymous -> 401)
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/secret/internal")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 4. Repository-scoped pull token (without catalog scope!) succeeds
        let now = now_secs();
        let pull_tok = issue_bearer_token_with_key(
            &cfg.token_signing_keys[0],
            &cfg.token_service,
            Some("ci-bot"),
            &[TokenScope {
                typ: "repository".to_string(),
                name: "secret/internal".to_string(),
                actions: vec!["pull".to_string()],
            }],
            now,
            now + 300,
        )
        .unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/tags/secret/internal")
                    .header(http::header::AUTHORIZATION, format!("Bearer {pull_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn meta_whoami_and_search_and_repo_tag_count() {
        let (app, cfg, _dir) = setup_meta_app().await;

        // 1. Anonymous whoami
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami?repo=acme/team/app")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["authenticated"], false);
        assert_eq!(body["auth_method"], "anonymous");
        assert_eq!(body["repo_actions"]["pull"], true);
        assert_eq!(body["repo_actions"]["delete"], false);

        // 2. Authenticated bearer whoami with delete scope on secret/internal
        let now = now_secs();
        let tok = issue_bearer_token_with_key(
            &cfg.token_signing_keys[0],
            &cfg.token_service,
            Some("alice"),
            &[TokenScope {
                typ: "repository".to_string(),
                name: "secret/internal".to_string(),
                actions: vec!["pull".to_string(), "delete".to_string()],
            }],
            now,
            now + 300,
        )
        .unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/whoami?repo=secret/internal")
                    .header(http::header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["subject"], "alice");
        assert_eq!(body["auth_method"], "bearer");
        assert_eq!(body["repo_actions"]["pull"], true);
        assert_eq!(body["repo_actions"]["push"], false);
        assert_eq!(body["repo_actions"]["delete"], true);

        // 3. Search ?q=secret as anonymous is challenged (401) when users are enabled
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/catalog?q=secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 4. With catalog token: search ?q=a finds matching repos case-insensitively and preserves q in Link
        let cat_tok = issue_bearer_token_with_key(
            &cfg.token_signing_keys[0],
            &cfg.token_service,
            Some("alice"),
            &[TokenScope {
                typ: "registry".to_string(),
                name: "catalog".to_string(),
                actions: vec!["*".to_string()],
            }],
            now,
            now + 300,
        )
        .unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/catalog?q=a&n=1")
                    .header(http::header::AUTHORIZATION, format!("Bearer {cat_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let link = res
            .headers()
            .get(http::header::LINK)
            .expect("must have next link")
            .to_str()
            .unwrap();
        assert!(link.contains("&q=a"));

        // 5. /_meta/repos/{*name} includes tag_count
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/repos/acme/team/app")
                    .header(http::header::AUTHORIZATION, format!("Bearer {cat_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["tag_count"], 3);

        // 6. /_meta/artifacts/{*name} lists tagged + untagged manifests and supports filtering
        let storage = crate::storage::fs::FsStorage::new(cfg.fs_root.clone(), cfg.max_upload_bytes);
        use crate::storage::Storage as _;
        let untagged_cfg = br#"{"architecture":"arm64","os":"linux"}"#;
        let mut h2 = sha2::Sha256::new();
        h2.update(untagged_cfg);
        let untagged_cfg_digest =
            crate::registry::Digest::parse(&format!("sha256:{}", hex::encode(h2.finalize())))
                .unwrap();
        let u2 = storage.create_upload().await.unwrap();
        storage
            .append_upload(&u2.uuid, bytes::Bytes::from_static(untagged_cfg))
            .await
            .unwrap();
        storage
            .finalize_upload(&u2.uuid, &untagged_cfg_digest)
            .await
            .unwrap();
        let untagged_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": untagged_cfg_digest.as_str(),
                "size": untagged_cfg.len(),
            },
            "layers": []
        });
        let untagged_manifest_bytes = serde_json::to_vec(&untagged_manifest).unwrap();
        let mut hm2 = sha2::Sha256::new();
        hm2.update(&untagged_manifest_bytes);
        let untagged_manifest_digest =
            crate::registry::Digest::parse(&format!("sha256:{}", hex::encode(hm2.finalize())))
                .unwrap();
        storage
            .put_manifest(
                "acme/team/app",
                &untagged_manifest_digest,
                bytes::Bytes::from(untagged_manifest_bytes.clone()),
            )
            .await
            .unwrap();

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/artifacts/acme/team/app?filter=all&include_platforms=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["tagged_count"], 1);
        assert_eq!(body["untagged_count"], 1);
        assert_eq!(body["total"], 2);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/artifacts/acme/team/app?filter=untagged&include_platforms=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(
            body["artifacts"][0]["digest"],
            untagged_manifest_digest.as_str()
        );
        assert_eq!(body["artifacts"][0]["untagged"], true);
        assert_eq!(body["artifacts"][0]["tags"], serde_json::json!([]));
        assert_eq!(
            body["artifacts"][0]["platforms"],
            serde_json::json!(["linux/arm64"])
        );

        // Invalid filter -> 400 Bad Request
        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/artifacts/acme/team/app?filter=bogus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Non-existent repo -> 404 NAME_UNKNOWN
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_meta/artifacts/acme/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Multi-arch OCI Image Index referencing `untagged_manifest_digest` as a child:
        // child must NOT be listed as a top-level untagged artifact!
        let index_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": untagged_manifest_digest.as_str(),
                "size": untagged_manifest_bytes.len(),
                "platform": { "os": "linux", "architecture": "arm64" }
            }]
        });
        let index_bytes = serde_json::to_vec(&index_json).unwrap();
        let mut hi = sha2::Sha256::new();
        hi.update(&index_bytes);
        let index_digest =
            crate::registry::Digest::parse(&format!("sha256:{}", hex::encode(hi.finalize())))
                .unwrap();
        storage
            .put_manifest(
                "acme/team/app",
                &index_digest,
                bytes::Bytes::from(index_bytes),
            )
            .await
            .unwrap();
        storage
            .set_tag("acme/team/app", "multiarch", &index_digest)
            .await
            .unwrap();

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/_meta/artifacts/acme/team/app?filter=untagged")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["untagged_count"], 0,
            "child manifest referenced by OCI index must not appear as untagged"
        );
        assert_eq!(body["tagged_count"], 2);
    }
}
