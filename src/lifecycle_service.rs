//! Server-side Project Lifecycle & Governance orchestrator (ADR-026):
//! - Tag immutability enforcement helpers (push, tag delete, manifest delete)
//! - Tag retention runner (dry-run & live execution, per-project concurrency lock,
//!   in-memory `last_run` summaries without bumping `projects.managed.toml` revision)
//! - Per-project storage quota usage cache & backend-neutral recalculation via
//!   `CatalogQueryService` ports (`TagReader`, `ManifestReader`, `BlobCasReader`).

use crate::application::{CatalogQueryService, ManifestMutationService};
use crate::audit_log::{AuditEventInput, AuditLogService, AuditOperation};
use crate::http_api::handlers::format_rfc3339;
use crate::manifest_refs::parse_manifest_refs;
use crate::project_admin::{ManagedProjectService, ProjectAdminError, ProjectLiveState};
use crate::registry::digest::Digest;
use naust_core::lifecycle::{
    ImmutabilityRule, MAX_AFFECTED_TAGS, RetentionAction, RetentionDecision, RetentionPolicyConfig,
    TagCandidate, evaluate_retention_for_repo, match_immutability_rule,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default)]
pub struct LifecycleCapabilities {
    pub immutability_enabled: bool,
    pub retention_enabled: bool,
    pub storage_quotas_enabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetentionRunSummary {
    pub run_id: u64,
    pub started_at: String,
    pub finished_at: String,
    pub dry_run: bool,
    pub triggered_by: String,
    pub scanned_repos: usize,
    pub retained_tags: usize,
    pub deleted_tags: usize,
    pub skipped_immutable_tags: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetentionRunResult {
    pub run_id: u64,
    pub dry_run: bool,
    pub scanned_repos: usize,
    pub retained_tags: usize,
    pub deleted_tags: usize,
    pub skipped_immutable_tags: usize,
    pub truncated: bool,
    pub affected_tags: Vec<RetentionDecision>,
}

#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Internal(String),
}

impl From<ProjectAdminError> for LifecycleError {
    fn from(err: ProjectAdminError) -> Self {
        match err {
            ProjectAdminError::NotFound(m) => Self::NotFound(m),
            ProjectAdminError::Conflict(m) => Self::Conflict(m),
            other => Self::Internal(other.to_string()),
        }
    }
}

struct RetentionFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    project: String,
}

impl Drop for RetentionFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&self.project);
        }
    }
}

pub struct LifecycleService {
    capabilities: LifecycleCapabilities,
    run_seq: AtomicU64,
    in_flight_retention: Arc<Mutex<HashSet<String>>>,
    last_runs: Mutex<HashMap<String, RetentionRunSummary>>,
    quota_cache: Mutex<HashMap<String, u64>>,
}

impl LifecycleService {
    pub fn new(capabilities: LifecycleCapabilities) -> Self {
        Self {
            capabilities,
            run_seq: AtomicU64::new(1),
            in_flight_retention: Arc::new(Mutex::new(HashSet::new())),
            last_runs: Mutex::new(HashMap::new()),
            quota_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn capabilities(&self) -> LifecycleCapabilities {
        self.capabilities
    }

    /// Splits `"project/sub/repo"` into `("project", "sub/repo")`.
    /// Single-segment root repos have no project and return `None`.
    pub fn split_project_repo(repo: &str) -> Option<(&str, &str)> {
        let (project, rel) = repo.split_once('/')?;
        if project.is_empty() || rel.is_empty() {
            return None;
        }
        Some((project, rel))
    }

    /// Returns the first enabled immutability rule matching `(repo, tag)` if
    /// immutability is enabled and `repo` belongs to a managed project.
    pub fn matching_immutability_rule(
        &self,
        project_live: &ProjectLiveState,
        repo: &str,
        tag: &str,
    ) -> Option<ImmutabilityRule> {
        if !self.capabilities.immutability_enabled || !project_live.enabled {
            return None;
        }
        let (project, rel_repo) = Self::split_project_repo(repo)?;
        let rules = project_live.immutability_rules_for(project);
        if rules.is_empty() {
            return None;
        }
        match_immutability_rule(rules, rel_repo, tag).cloned()
    }

    /// Checks whether any tag in `repo` resolving to `digest` is protected by an
    /// active immutability rule. Fails closed on storage errors so an I/O error
    /// can never bypass tag immutability via `DELETE /v2/{repo}/manifests/{digest}`.
    pub async fn manifest_delete_blocked_by_immutability(
        &self,
        project_live: &ProjectLiveState,
        catalog_query: &CatalogQueryService,
        repo: &str,
        digest: &Digest,
    ) -> Result<Option<(String, ImmutabilityRule)>, crate::storage::StorageError> {
        if !self.capabilities.immutability_enabled || !project_live.enabled {
            return Ok(None);
        }
        let Some((project, rel_repo)) = Self::split_project_repo(repo) else {
            return Ok(None);
        };
        let rules = project_live.immutability_rules_for(project);
        if rules.is_empty() {
            return Ok(None);
        }
        let tags = match catalog_query.tag_reader().list_tags(repo).await {
            Ok(t) => t,
            Err(crate::storage::StorageError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        for tag in tags {
            if let Some(rule) = match_immutability_rule(rules, rel_repo, &tag) {
                match catalog_query.tag_reader().resolve_tag(repo, &tag).await {
                    Ok(resolved) if resolved == *digest => {
                        return Ok(Some((tag, rule.clone())));
                    }
                    Ok(_) | Err(crate::storage::StorageError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(None)
    }

    pub fn last_run_for(&self, project: &str) -> Option<RetentionRunSummary> {
        self.last_runs
            .lock()
            .ok()
            .and_then(|m| m.get(project).cloned())
    }

    fn acquire_retention_guard(
        &self,
        project: &str,
    ) -> Result<RetentionFlightGuard, LifecycleError> {
        let mut guard = self
            .in_flight_retention
            .lock()
            .map_err(|_| LifecycleError::Internal("retention lock poisoned".into()))?;
        if !guard.insert(project.to_string()) {
            return Err(LifecycleError::Conflict(format!(
                "retention run already in progress for project '{project}'"
            )));
        }
        Ok(RetentionFlightGuard {
            in_flight: Arc::clone(&self.in_flight_retention),
            project: project.to_string(),
        })
    }

    /// Executes a dry-run or live tag retention pass for `project`.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_retention(
        &self,
        project: &str,
        dry_run: bool,
        triggered_by: &str,
        project_admin: &ManagedProjectService,
        catalog_query: &CatalogQueryService,
        manifest_service: &ManifestMutationService,
        audit_log: Option<&AuditLogService>,
    ) -> Result<RetentionRunResult, LifecycleError> {
        let _flight = self.acquire_retention_guard(project)?;

        let (_, retention_cfg): (u64, RetentionPolicyConfig) =
            project_admin.get_retention(project)?;
        let (_, imm_rules): (u64, Vec<ImmutabilityRule>) = if self.capabilities.immutability_enabled
        {
            project_admin.get_immutability(project)?
        } else {
            (0, Vec::new())
        };

        let run_id = self.run_seq.fetch_add(1, Ordering::Relaxed);
        let started_unix = now_unix();
        let started_at = format_rfc3339(started_unix);

        let all_repos = catalog_query
            .list_repositories(None)
            .await
            .map_err(|e| LifecycleError::Internal(format!("list repositories failed: {e}")))?;

        let prefix = format!("{project}/");
        let project_repos: Vec<String> = all_repos
            .into_iter()
            .filter(|r| r.starts_with(&prefix))
            .collect();

        let mut scanned_repos = 0usize;
        let mut retained_tags = 0usize;
        let mut deleted_tags = 0usize;
        let mut skipped_immutable_tags = 0usize;
        let mut affected_tags: Vec<RetentionDecision> = Vec::new();
        let mut truncated = false;
        let mut first_error: Option<String> = None;

        let tag_reader = catalog_query.tag_reader();
        let manifest_reader = catalog_query.manifest_reader();
        let blob_reader = catalog_query.blob_reader();

        for repo in project_repos {
            let Some((_, rel_repo)) = Self::split_project_repo(&repo) else {
                continue;
            };
            scanned_repos += 1;

            let tags = match tag_reader.list_tags(&repo).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(error = %e, repo = %repo, "retention: failed to list tags");
                    if first_error.is_none() {
                        first_error = Some(format!("list_tags({repo}): {e}"));
                    }
                    continue;
                }
            };

            let repo_updated_unix = catalog_query
                .repo_timestamps(&repo, None)
                .await
                .ok()
                .and_then(|t| t.last_tag_update.or(t.last_manifest_update))
                .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            let mut candidates = Vec::with_capacity(tags.len());
            for tag in tags {
                let mut last_modified_unix = repo_updated_unix;
                if let Ok(digest) = tag_reader.resolve_tag(&repo, &tag).await
                    && let Ok((_, bytes)) = manifest_reader.get_manifest(&repo, &digest).await
                {
                    if let Some(ts) = extract_created_unix(&bytes) {
                        last_modified_unix = ts;
                    } else if let Ok(refs) = parse_manifest_refs(&bytes)
                        && let Some(cfg_digest) = refs.config.as_ref()
                        && let Ok((_, mut reader)) = blob_reader.open_blob(cfg_digest).await
                    {
                        let mut buf = Vec::new();
                        let mut limited = tokio::io::AsyncReadExt::take(&mut reader, 64 * 1024);
                        if tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut buf)
                            .await
                            .is_ok()
                            && let Some(ts) = extract_created_unix(&buf)
                        {
                            last_modified_unix = ts;
                        }
                    }
                }
                candidates.push(TagCandidate {
                    repo: repo.clone(),
                    rel_repo: rel_repo.to_string(),
                    tag,
                    last_modified_unix,
                });
            }

            let decisions = evaluate_retention_for_repo(
                &candidates,
                &retention_cfg.rules,
                &imm_rules,
                started_unix,
            );

            for decision in decisions {
                match decision.action {
                    RetentionAction::Retain => {
                        retained_tags += 1;
                    }
                    RetentionAction::Immutable => {
                        skipped_immutable_tags += 1;
                    }
                    RetentionAction::Delete => {
                        if !dry_run {
                            match manifest_service
                                .delete_tag(&decision.repo, &decision.tag, true)
                                .await
                            {
                                Ok(_) => {
                                    deleted_tags += 1;
                                    if let Some(audit) = audit_log {
                                        let mut ev = AuditEventInput::new(
                                            AuditOperation::DeleteTag,
                                            triggered_by.to_string(),
                                        );
                                        ev.org = Some(project.to_string());
                                        ev.repo = Some(decision.repo.clone());
                                        ev.reference = Some(decision.tag.clone());
                                        ev.detail = Some(format!(
                                            "retention run_id={run_id}: {}",
                                            decision.reason
                                        ));
                                        audit.record(ev);
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        repo = %decision.repo,
                                        tag = %decision.tag,
                                        "retention: delete_tag failed"
                                    );
                                    if first_error.is_none() {
                                        first_error = Some(format!(
                                            "delete_tag({}:{}): {e}",
                                            decision.repo, decision.tag
                                        ));
                                    }
                                    continue;
                                }
                            }
                        } else {
                            deleted_tags += 1;
                        }
                    }
                }

                if affected_tags.len() < MAX_AFFECTED_TAGS {
                    affected_tags.push(decision);
                } else {
                    truncated = true;
                }
            }
        }

        if !dry_run && deleted_tags > 0 {
            self.invalidate_project_usage(project);
        }

        let finished_at = format_rfc3339(now_unix());
        let summary = RetentionRunSummary {
            run_id,
            started_at,
            finished_at,
            dry_run,
            triggered_by: triggered_by.to_string(),
            scanned_repos,
            retained_tags,
            deleted_tags,
            skipped_immutable_tags,
            error: first_error,
        };
        if let Ok(mut guard) = self.last_runs.lock() {
            guard.insert(project.to_string(), summary);
        }

        Ok(RetentionRunResult {
            run_id,
            dry_run,
            scanned_repos,
            retained_tags,
            deleted_tags,
            skipped_immutable_tags,
            truncated,
            affected_tags,
        })
    }

    /// Computes unique blob + manifest bytes referenced by all repositories under
    /// `<project>/` strictly via backend-neutral `CatalogQueryService` ports,
    /// caching the result in memory.
    pub async fn recalculate_project_usage(
        &self,
        project: &str,
        catalog_query: &CatalogQueryService,
    ) -> Result<u64, LifecycleError> {
        let all_repos = catalog_query
            .list_repositories(None)
            .await
            .map_err(|e| LifecycleError::Internal(format!("list repositories failed: {e}")))?;

        let prefix = format!("{project}/");
        let project_repos: Vec<String> = all_repos
            .into_iter()
            .filter(|r| r.starts_with(&prefix))
            .collect();

        let tag_reader = catalog_query.tag_reader();
        let manifest_reader = catalog_query.manifest_reader();
        let blob_reader = catalog_query.blob_reader();

        let mut seen_manifests: HashSet<Digest> = HashSet::new();
        let mut seen_blobs: HashSet<Digest> = HashSet::new();
        let mut total_bytes: u64 = 0;

        for repo in project_repos {
            let tags = tag_reader.list_tags(&repo).await.unwrap_or_default();
            let mut pending_manifests: Vec<Digest> = Vec::new();
            for tag in tags {
                if let Ok(d) = tag_reader.resolve_tag(&repo, &tag).await {
                    pending_manifests.push(d);
                }
            }

            while let Some(mdigest) = pending_manifests.pop() {
                if !seen_manifests.insert(mdigest.clone()) {
                    continue;
                }
                let Ok((meta, bytes)) = manifest_reader.get_manifest(&repo, &mdigest).await else {
                    continue;
                };
                total_bytes = total_bytes.saturating_add(meta.size);

                if let Ok(refs) = parse_manifest_refs(&bytes) {
                    for child in &refs.manifests {
                        if !seen_manifests.contains(child) {
                            pending_manifests.push(child.clone());
                        }
                    }
                    for blob_digest in refs.blob_references() {
                        if seen_blobs.insert(blob_digest.clone())
                            && let Ok(bmeta) = blob_reader.head_blob(blob_digest).await
                        {
                            total_bytes = total_bytes.saturating_add(bmeta.size);
                        }
                    }
                }
            }
        }

        if let Ok(mut guard) = self.quota_cache.lock() {
            guard.insert(project.to_string(), total_bytes);
        }
        Ok(total_bytes)
    }

    pub async fn get_or_compute_usage_bytes(
        &self,
        project: &str,
        catalog_query: &CatalogQueryService,
    ) -> u64 {
        if let Ok(guard) = self.quota_cache.lock()
            && let Some(&cached) = guard.get(project)
        {
            return cached;
        }
        self.recalculate_project_usage(project, catalog_query)
            .await
            .unwrap_or(0)
    }

    pub fn cached_usage_bytes(&self, project: &str) -> Option<u64> {
        self.quota_cache
            .lock()
            .ok()
            .and_then(|g| g.get(project).copied())
    }

    pub fn note_bytes_added(&self, project: &str, delta: u64) {
        if delta == 0 {
            return;
        }
        if let Ok(mut guard) = self.quota_cache.lock()
            && let Some(entry) = guard.get_mut(project)
        {
            *entry = entry.saturating_add(delta);
        }
    }

    pub fn invalidate_project_usage(&self, project: &str) {
        if let Ok(mut guard) = self.quota_cache.lock() {
            guard.remove(project);
        }
    }

    pub fn invalidate_all_usage(&self) {
        if let Ok(mut guard) = self.quota_cache.lock() {
            guard.clear();
        }
    }

    /// Clears all ephemeral runtime state (`quota_cache` and `last_runs`) for a
    /// deleted project so a future project with the same name starts clean.
    pub fn clear_project_runtime_state(&self, project: &str) {
        if let Ok(mut guard) = self.quota_cache.lock() {
            guard.remove(project);
        }
        if let Ok(mut guard) = self.last_runs.lock() {
            guard.remove(project);
        }
    }

    /// Returns `Some((project, used_bytes, quota_bytes))` when storage quotas are
    /// enabled and `repo` belongs to a project with a configured quota limit.
    pub async fn project_quota_status(
        &self,
        project_live: &ProjectLiveState,
        catalog_query: &CatalogQueryService,
        repo: &str,
    ) -> Option<(String, u64, u64)> {
        if !self.capabilities.storage_quotas_enabled || !project_live.enabled {
            return None;
        }
        let (project, _) = Self::split_project_repo(repo)?;
        let quota = project_live.quota_for(project)?;
        let used = self
            .get_or_compute_usage_bytes(project, catalog_query)
            .await;
        Some((project.to_string(), used, quota))
    }

    /// Checks whether a push to `repo` adding `incoming_bytes` would exceed the
    /// project's configured `storage_quota_bytes`.
    ///
    /// - When `incoming_bytes == 0` (upload initiation fast-fail), rejects if
    ///   `used_bytes >= quota`.
    /// - When `incoming_bytes > 0` (`PUT` blob/manifest), rejects if
    ///   `used_bytes + incoming_bytes > quota`.
    pub async fn check_quota_for_push(
        &self,
        project_live: &ProjectLiveState,
        catalog_query: &CatalogQueryService,
        repo: &str,
        incoming_bytes: u64,
    ) -> Result<(), (String, u64, u64)> {
        if !self.capabilities.storage_quotas_enabled || !project_live.enabled {
            return Ok(());
        }
        let Some((project, _)) = Self::split_project_repo(repo) else {
            return Ok(());
        };
        let Some(quota) = project_live.quota_for(project) else {
            return Ok(());
        };
        let used = self
            .get_or_compute_usage_bytes(project, catalog_query)
            .await;
        let exceeded = if incoming_bytes == 0 {
            used >= quota
        } else {
            used.saturating_add(incoming_bytes) > quota
        };
        if exceeded {
            return Err((project.to_string(), used, quota));
        }
        Ok(())
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Extracts an RFC 3339 creation timestamp from an OCI manifest annotation
/// (`org.opencontainers.image.created`) or an OCI image config (`created`).
fn extract_created_unix(json_bytes: &[u8]) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let raw = v
        .get("annotations")
        .and_then(|a| a.get("org.opencontainers.image.created"))
        .and_then(|s| s.as_str())
        .or_else(|| v.get("created").and_then(|s| s.as_str()))?;
    let dt =
        time::OffsetDateTime::parse(raw.trim(), &time::format_description::well_known::Rfc3339)
            .ok()?;
    u64::try_from(dt.unix_timestamp()).ok()
}
