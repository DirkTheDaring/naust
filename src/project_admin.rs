//! Server-side managed projects & configurable namespace policies backed by an atomic,
//! human-readable TOML file (`projects.managed.toml`).
//!
//! Mirrors [`crate::auth_admin::ManagedAuthService`] and
//! [`crate::proxy_admin::ManagedProxyService`] (ADR-011, ADR-025):
//! - `crates/naust-core` and `crates/naust-auth` remain 100% pure (zero TOML/HTTP I/O).
//! - Live project & policy state is held in `Arc<RwLock<Arc<ProjectLiveState>>>` so push
//!   guards, `/_meta/orgs`, `/_meta/whoami`, and proxy collision checks observe mutations
//!   immediately without restart.
//! - Visibility (`public_pull` / `visibility_source`) is NEVER duplicated here: it is
//!   computed dynamically from `auth_snapshot()`, keeping `auth.managed.toml` / `auth_live`
//!   as the single source of truth.

use crate::auth_admin::{AuthAdminError, ManagedAuthService, SetVisibilityInput};
use crate::http_api::handlers::format_rfc3339;
use crate::managed_state::{ManagedDocument, ManagedStore};
use crate::proxy_admin::ProxyLiveState;
use naust_auth::AuthConfig;
use naust_core::lifecycle::{
    ImmutabilityRule, RetentionPolicyConfig, validate_immutability_rules, validate_retention_policy,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const PROJECTS_SCHEMA_VERSION: u32 = 1;
const MAX_PROJECT_NAME_LEN: usize = 63;
const MAX_DESCRIPTION_LEN: usize = 512;
const RESERVED_NAMES: &[&str] = &[
    "_meta", "_admin", "_oci", "v2", "token", "healthz", "readyz", "metrics",
];

#[derive(Debug, thiserror::Error)]
pub enum ProjectAdminError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("stale revision: expected ETag \"{expected}\", current revision is \"{current}\"")]
    PreconditionFailed { expected: String, current: u64 },
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<AuthAdminError> for ProjectAdminError {
    fn from(err: AuthAdminError) -> Self {
        match err {
            AuthAdminError::BadRequest(m) => Self::BadRequest(m),
            AuthAdminError::NotFound(m) => Self::NotFound(m),
            AuthAdminError::Conflict(m) => Self::Conflict(m),
            AuthAdminError::PreconditionFailed { expected, current } => {
                Self::PreconditionFailed { expected, current }
            }
            AuthAdminError::Internal(m) => Self::Internal(m),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectCreationPolicy {
    #[default]
    AdminsOnly,
    Groups,
    Authenticated,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultProjectVisibility {
    #[default]
    Private,
    Public,
    Inherit,
}

fn default_true() -> bool {
    true
}

fn default_max_projects() -> usize {
    1000
}

fn default_max_projects_per_user() -> usize {
    20
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespacePolicies {
    #[serde(default)]
    pub project_creation_policy: ProjectCreationPolicy,
    #[serde(default)]
    pub project_creation_groups: Vec<String>,
    #[serde(default)]
    pub require_explicit_project: bool,
    #[serde(default)]
    pub default_project_visibility: DefaultProjectVisibility,
    #[serde(default = "default_true")]
    pub allow_root_level_repos: bool,
    #[serde(default = "default_max_projects")]
    pub max_projects: usize,
    #[serde(default = "default_max_projects_per_user")]
    pub max_projects_per_user: usize,
    #[serde(default)]
    pub default_project_storage_quota_bytes: Option<u64>,
}

impl Default for NamespacePolicies {
    fn default() -> Self {
        Self {
            project_creation_policy: ProjectCreationPolicy::AdminsOnly,
            project_creation_groups: Vec::new(),
            require_explicit_project: false,
            default_project_visibility: DefaultProjectVisibility::Private,
            allow_root_level_repos: true,
            max_projects: default_max_projects(),
            max_projects_per_user: default_max_projects_per_user(),
            default_project_storage_quota_bytes: None,
        }
    }
}

/// Live hot-swappable snapshot shared across `/v2/*` push guards, `/_meta/orgs`,
/// `/_meta/whoami`, and `ManagedProxyService` collision checks.
#[derive(Clone, Debug, Default)]
pub struct ProjectLiveState {
    pub enabled: bool,
    pub policies: NamespacePolicies,
    pub projects: HashSet<String>,
    pub immutability_by_project: HashMap<String, Vec<ImmutabilityRule>>,
    pub quotas_by_project: HashMap<String, Option<u64>>,
}

impl ProjectLiveState {
    pub fn contains_project(&self, name: &str) -> bool {
        self.enabled && self.projects.contains(name)
    }

    pub fn immutability_rules_for(&self, project: &str) -> &[ImmutabilityRule] {
        self.immutability_by_project
            .get(project)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn quota_for(&self, project: &str) -> Option<u64> {
        self.quotas_by_project.get(project).copied().flatten()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredProject {
    name: String,
    #[serde(default)]
    description: String,
    created_by: String,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    storage_quota_bytes: Option<u64>,
    #[serde(default)]
    immutability_rules: Vec<ImmutabilityRule>,
    #[serde(default)]
    retention: RetentionPolicyConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManagedProjectsDocument {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default = "default_revision")]
    revision: u64,
    #[serde(default)]
    policies: NamespacePolicies,
    #[serde(default)]
    projects: Vec<StoredProject>,
}

impl ManagedDocument for ManagedProjectsDocument {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn set_revision(&mut self, rev: u64) {
        self.revision = rev;
    }
}

fn default_schema_version() -> u32 {
    PROJECTS_SCHEMA_VERSION
}

fn default_revision() -> u64 {
    1
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectDto {
    pub name: String,
    pub description: String,
    pub public_pull: bool,
    pub visibility_source: &'static str,
    pub repo_count: usize,
    pub used_bytes: u64,
    pub storage_quota_bytes: Option<u64>,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateProjectInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `None` = omitted (use `default_project_visibility`),
    /// `Some(Some(true/false))` = explicit visibility,
    /// `Some(None)` = explicit JSON `null` (inherit).
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub public_pull: Option<Option<bool>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateProjectInput {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub public_pull: Option<Option<bool>>,
    /// `None` = omitted (preserve existing), `Some(None)` = JSON `null` (unlimited),
    /// `Some(Some(bytes))` = explicit quota limit.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub storage_quota_bytes: Option<Option<u64>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UpdatePoliciesInput {
    pub project_creation_policy: ProjectCreationPolicy,
    #[serde(default)]
    pub project_creation_groups: Vec<String>,
    #[serde(default)]
    pub require_explicit_project: bool,
    #[serde(default)]
    pub default_project_visibility: DefaultProjectVisibility,
    #[serde(default = "default_true")]
    pub allow_root_level_repos: bool,
    #[serde(default = "default_max_projects")]
    pub max_projects: usize,
    #[serde(default = "default_max_projects_per_user")]
    pub max_projects_per_user: usize,
    #[serde(default)]
    pub default_project_storage_quota_bytes: Option<u64>,
}

pub fn validate_project_name(raw: &str) -> Result<String, ProjectAdminError> {
    if raw.is_empty() || raw.len() > MAX_PROJECT_NAME_LEN {
        return Err(ProjectAdminError::BadRequest(format!(
            "project name must be 1..={MAX_PROJECT_NAME_LEN} lowercase ASCII characters"
        )));
    }
    if raw.contains('/') {
        return Err(ProjectAdminError::BadRequest(
            "project name must be a single namespace segment without '/'".to_string(),
        ));
    }
    if raw.contains("..") {
        return Err(ProjectAdminError::BadRequest(
            "project name must not contain '..'".to_string(),
        ));
    }
    let bytes = raw.as_bytes();
    let is_alnum_lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum_lower(bytes[0]) || !is_alnum_lower(bytes[bytes.len() - 1]) {
        return Err(ProjectAdminError::BadRequest(
            "project name must start and end with a lowercase ASCII letter or digit".to_string(),
        ));
    }
    if !bytes
        .iter()
        .all(|&b| is_alnum_lower(b) || b == b'.' || b == b'_' || b == b'-')
    {
        return Err(ProjectAdminError::BadRequest(
            "project name must contain only lowercase ASCII letters, digits, '.', '_', or '-'"
                .to_string(),
        ));
    }
    if RESERVED_NAMES.contains(&raw) {
        return Err(ProjectAdminError::Conflict(format!(
            "project name '{raw}' is reserved"
        )));
    }
    Ok(raw.to_string())
}

fn validate_description(raw: &str) -> Result<String, ProjectAdminError> {
    if raw.chars().count() > MAX_DESCRIPTION_LEN {
        return Err(ProjectAdminError::BadRequest(format!(
            "description exceeds maximum length of {MAX_DESCRIPTION_LEN} characters"
        )));
    }
    if raw
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\x7f')
    {
        return Err(ProjectAdminError::BadRequest(
            "description contains disallowed control characters".to_string(),
        ));
    }
    Ok(raw.to_string())
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_rfc3339(secs)
}

fn check_if_match(if_match: Option<&str>, current_rev: u64) -> Result<(), ProjectAdminError> {
    crate::managed_state::check_if_match(if_match, current_rev)
        .map_err(|(expected, current)| ProjectAdminError::PreconditionFailed { expected, current })
}

fn validate_document(doc: &ManagedProjectsDocument) -> Result<(), ProjectAdminError> {
    if doc.schema_version != PROJECTS_SCHEMA_VERSION {
        return Err(ProjectAdminError::BadRequest(format!(
            "unsupported projects.managed.toml schema_version {}",
            doc.schema_version
        )));
    }
    if doc.policies.max_projects == 0 {
        return Err(ProjectAdminError::BadRequest(
            "policies.max_projects must be >= 1".to_string(),
        ));
    }
    if doc.policies.max_projects_per_user == 0 {
        return Err(ProjectAdminError::BadRequest(
            "policies.max_projects_per_user must be >= 1".to_string(),
        ));
    }
    let mut seen = HashSet::new();
    for p in &doc.projects {
        let name = validate_project_name(&p.name)?;
        validate_description(&p.description)?;
        validate_immutability_rules(&p.immutability_rules)
            .map_err(ProjectAdminError::BadRequest)?;
        validate_retention_policy(&p.retention).map_err(ProjectAdminError::BadRequest)?;
        if !seen.insert(name.clone()) {
            return Err(ProjectAdminError::Conflict(format!(
                "duplicate project '{name}' in projects.managed.toml"
            )));
        }
    }
    Ok(())
}

fn build_live_state(doc: &ManagedProjectsDocument) -> ProjectLiveState {
    ProjectLiveState {
        enabled: true,
        policies: doc.policies.clone(),
        projects: doc.projects.iter().map(|p| p.name.clone()).collect(),
        immutability_by_project: doc
            .projects
            .iter()
            .filter(|p| !p.immutability_rules.is_empty())
            .map(|p| (p.name.clone(), p.immutability_rules.clone()))
            .collect(),
        quotas_by_project: doc
            .projects
            .iter()
            .map(|p| (p.name.clone(), p.storage_quota_bytes))
            .collect(),
    }
}

fn count_repos_by_project(repos: &[String]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for repo in repos {
        if let Some((org, _)) = repo.split_once('/')
            && !org.is_empty()
        {
            *counts.entry(org.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

pub struct ManagedProjectService {
    store: ManagedStore<ManagedProjectsDocument, ProjectLiveState, ProjectAdminError>,
}

impl ManagedProjectService {
    /// Opens an existing `projects.managed.toml` (failing closed if corrupt) or seeds it
    /// with a backfill of all top-level namespaces already present in storage.
    pub fn open_or_seed(
        path: PathBuf,
        existing_repos: &[String],
        project_live: Arc<RwLock<Arc<ProjectLiveState>>>,
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        proxy_live: &RwLock<Arc<ProxyLiveState>>,
    ) -> Result<Self, String> {
        let mut seeded_count: Option<usize> = None;
        let store = ManagedStore::open_or_seed(
            path.clone(),
            "managed projects state",
            project_live,
            validate_document,
            build_live_state,
            || {
                let now = now_rfc3339();
                let mut orgs: Vec<String> = count_repos_by_project(existing_repos)
                    .into_keys()
                    .filter(|o| validate_project_name(o).is_ok())
                    .collect();
                orgs.sort();
                orgs.dedup();
                let projects: Vec<StoredProject> = orgs
                    .into_iter()
                    .map(|name| StoredProject {
                        name,
                        description: String::new(),
                        created_by: "system:backfill".to_string(),
                        created_at: now.clone(),
                        updated_at: now.clone(),
                        storage_quota_bytes: None,
                        immutability_rules: Vec::new(),
                        retention: RetentionPolicyConfig::default(),
                    })
                    .collect();
                seeded_count = Some(projects.len());
                Ok(ManagedProjectsDocument {
                    schema_version: PROJECTS_SCHEMA_VERSION,
                    revision: 1,
                    policies: NamespacePolicies::default(),
                    projects,
                })
            },
        )?;
        if let Some(count) = seeded_count {
            tracing::info!(
                path = %path.display(),
                backfilled_projects = count,
                "seeded managed projects state from existing storage namespaces"
            );
        }

        let svc = Self { store };
        // Also reconcile any unmanaged storage namespaces that appeared while
        // `projects.managed.toml` already existed (e.g. from prior pushes or
        // while project management was temporarily disabled).
        if seeded_count.is_none()
            && let Err(err) =
                svc.reconcile_existing_namespaces(existing_repos, auth_live, auth_admin, proxy_live)
        {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to reconcile unmanaged storage namespaces on startup"
            );
        }
        Ok(svc)
    }

    fn reconcile_existing_namespaces(
        &self,
        existing_repos: &[String],
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        proxy_live: &RwLock<Arc<ProxyLiveState>>,
    ) -> Result<usize, String> {
        let mut doc = self.lock_state().map_err(|e| e.to_string())?;
        let active_proxy_prefixes: std::collections::HashSet<String> = proxy_live
            .read()
            .ok()
            .map(|pl| {
                pl.upstreams
                    .iter()
                    .filter_map(|u| u.path_prefix.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut missing: Vec<String> = count_repos_by_project(existing_repos)
            .into_keys()
            .filter(|o| validate_project_name(o).is_ok())
            .filter(|o| {
                if active_proxy_prefixes.contains(o) {
                    tracing::warn!(
                        namespace = %o,
                        "skipping startup project reconciliation for namespace colliding with active proxy path_prefix"
                    );
                    false
                } else {
                    true
                }
            })
            .filter(|o| !doc.projects.iter().any(|p| p.name == *o))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        missing.sort();
        missing.dedup();
        let mut adopted = 0usize;
        for name in &missing {
            let desired_visibility = match doc.policies.default_project_visibility {
                DefaultProjectVisibility::Public => Some(true),
                DefaultProjectVisibility::Private => Some(false),
                DefaultProjectVisibility::Inherit => None,
            }
            .filter(|_| {
                auth_admin.is_some()
                    && !auth_live.read().ok().is_some_and(|a| {
                        a.repo_visibility(name).1 != naust_auth::policy::VisibilitySource::Inherited
                    })
            });
            self.register_project_locked(
                &mut doc,
                name,
                String::new(),
                "system:backfill",
                desired_visibility,
                None,
                auth_admin,
            )
            .map_err(|e| e.to_string())?;
            adopted += 1;
        }
        tracing::info!(
            reconciled_projects = adopted,
            projects = ?missing,
            revision = doc.revision,
            "adopted unmanaged storage namespaces into managed projects state"
        );
        Ok(adopted)
    }

    /// Single internal registration path for persisting a new [`StoredProject`]
    /// alongside any optional `auth.managed.toml` visibility/creator-grant mutation
    /// (with fail-closed rollback on commit failure and consistent `project_admin -> auth_admin`
    /// lock ordering).
    #[allow(clippy::too_many_arguments)]
    fn register_project_locked(
        &self,
        doc: &mut ManagedProjectsDocument,
        name: &str,
        description: String,
        actor: &str,
        desired_visibility: Option<bool>,
        grant_user: Option<&str>,
        auth_admin: Option<&ManagedAuthService>,
    ) -> Result<(u64, StoredProject), ProjectAdminError> {
        let touched_auth = desired_visibility.is_some() || grant_user.is_some();
        if let Some(aa) = auth_admin
            && touched_auth
        {
            aa.apply_project_creation_auth(actor, name, desired_visibility, grant_user)?;
        }

        let now = now_rfc3339();
        let stored = StoredProject {
            name: name.to_string(),
            description,
            created_by: actor.to_string(),
            created_at: now.clone(),
            updated_at: now,
            storage_quota_bytes: doc.policies.default_project_storage_quota_bytes,
            immutability_rules: Vec::new(),
            retention: RetentionPolicyConfig::default(),
        };

        let mut candidate = doc.clone();
        candidate.projects.push(stored.clone());
        candidate.projects.sort_by(|a, b| a.name.cmp(&b.name));

        let rev = match self.commit_locked(&mut candidate) {
            Ok(r) => r,
            Err(err) => {
                if let Some(aa) = auth_admin
                    && touched_auth
                {
                    let _ = aa.cleanup_project_auth_state(actor, name);
                }
                return Err(err);
            }
        };
        *doc = candidate;
        Ok((rev, stored))
    }

    /// Pre-push auto-registration for a multi-segment namespace (`<project>/<repo>`)
    /// when `require_explicit_project = false`.
    ///
    /// Called *before* blob upload initiation or manifest publication so
    /// `default_project_storage_quota_bytes`, `default_project_visibility`,
    /// `max_projects`, and proxy `path_prefix` collision guards are enforced
    /// atomically before any bytes are written to storage.
    ///
    /// Returns `Ok(Some(revision))` if a new project was created, or `Ok(None)`
    /// if the project already existed (idempotent under concurrent pushes).
    pub fn ensure_project_for_push(
        &self,
        project: &str,
        actor: &str,
        is_admin: bool,
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        proxy_live: &RwLock<Arc<ProxyLiveState>>,
    ) -> Result<Option<u64>, ProjectAdminError> {
        let name = validate_project_name(project)?;
        if let Ok(pl) = proxy_live.read()
            && pl
                .upstreams
                .iter()
                .any(|u| u.path_prefix.as_deref() == Some(name.as_str()))
        {
            return Err(ProjectAdminError::Conflict(format!(
                "project name '{name}' collides with an active proxy path_prefix"
            )));
        }

        let mut doc = self.lock_state()?;
        if doc.projects.iter().any(|p| p.name == name) {
            return Ok(None);
        }
        // Re-check under the lock to eliminate TOCTOU with concurrent PUT /_admin/policies.
        if doc.policies.require_explicit_project {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{name}' does not exist"
            )));
        }
        if doc.projects.len() >= doc.policies.max_projects {
            return Err(ProjectAdminError::Conflict(format!(
                "global project quota ({}) exceeded",
                doc.policies.max_projects
            )));
        }
        if !is_admin {
            let owned_count = doc
                .projects
                .iter()
                .filter(|p| p.created_by == actor)
                .count();
            if owned_count >= doc.policies.max_projects_per_user {
                return Err(ProjectAdminError::Conflict(format!(
                    "per-user project quota ({}) exceeded",
                    doc.policies.max_projects_per_user
                )));
            }
        }

        let desired_visibility = match doc.policies.default_project_visibility {
            DefaultProjectVisibility::Public => Some(true),
            DefaultProjectVisibility::Private => Some(false),
            DefaultProjectVisibility::Inherit => None,
        }
        .filter(|_| {
            // Preserve any explicit visibility rule already set in auth.managed.toml.
            auth_admin.is_some()
                && !auth_live.read().ok().is_some_and(|a| {
                    a.repo_visibility(&name).1 != naust_auth::policy::VisibilitySource::Inherited
                })
        });

        let (rev, _stored) = self.register_project_locked(
            &mut doc,
            &name,
            String::new(),
            actor,
            desired_visibility,
            None,
            auth_admin,
        )?;

        tracing::info!(
            event = "admin_project_mutation",
            actor,
            action = "auto_create_project_on_push",
            target = %name,
            revision = rev,
            "auto-registered pushed namespace as managed project"
        );
        Ok(Some(rev))
    }

    /// Ensures a managed project exists for every concrete top-level namespace
    /// referenced by a robot's grant prefixes (e.g. `"knative/"`, `"knative/app"`).
    ///
    /// Skips wildcard/glob prefixes (e.g. `"*"`, `"team-*"`), invalid project names,
    /// and names that collide with an active pull-through proxy `path_prefix`.
    /// Uses [`Self::register_project_locked`] so `default_project_visibility`,
    /// `default_project_storage_quota_bytes`, `max_projects`, and `project_admin -> auth_admin`
    /// lock ordering are enforced identically to explicit project creation.
    ///
    /// Returns the list of newly created project names (empty if all already existed).
    pub fn ensure_projects_for_grants(
        &self,
        grant_prefixes: &[String],
        actor: &str,
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        proxy_live: &RwLock<Arc<ProxyLiveState>>,
    ) -> Result<Vec<String>, ProjectAdminError> {
        let mut candidates = std::collections::BTreeSet::new();
        for prefix in grant_prefixes {
            let trimmed = prefix.trim().trim_start_matches('/');
            let first_seg = trimmed.split('/').next().unwrap_or("");
            if first_seg.is_empty() || first_seg.contains('*') {
                continue;
            }
            if let Ok(valid_name) = validate_project_name(first_seg) {
                candidates.insert(valid_name);
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let proxy_prefixes: std::collections::HashSet<String> = proxy_live
            .read()
            .ok()
            .map(|pl| {
                pl.upstreams
                    .iter()
                    .filter_map(|u| u.path_prefix.clone())
                    .collect()
            })
            .unwrap_or_default();

        let mut doc = self.lock_state()?;
        let mut created = Vec::new();
        for name in candidates {
            if doc.projects.iter().any(|p| p.name == name) {
                continue;
            }
            if proxy_prefixes.contains(&name) {
                tracing::debug!(
                    project = %name,
                    actor,
                    "skipping auto-project creation for grant matching proxy path_prefix"
                );
                continue;
            }
            if doc.projects.len() >= doc.policies.max_projects {
                tracing::warn!(
                    project = %name,
                    max_projects = doc.policies.max_projects,
                    actor,
                    "cannot auto-create project for robot grant: global max_projects quota reached"
                );
                break;
            }

            let desired_visibility = match doc.policies.default_project_visibility {
                DefaultProjectVisibility::Public => Some(true),
                DefaultProjectVisibility::Private => Some(false),
                DefaultProjectVisibility::Inherit => None,
            }
            .filter(|_| {
                auth_admin.is_some()
                    && !auth_live.read().ok().is_some_and(|a| {
                        a.repo_visibility(&name).1
                            != naust_auth::policy::VisibilitySource::Inherited
                    })
            });

            let (rev, _stored) = self.register_project_locked(
                &mut doc,
                &name,
                String::new(),
                actor,
                desired_visibility,
                None,
                auth_admin,
            )?;

            tracing::info!(
                event = "admin_project_mutation",
                actor,
                action = "auto_create_project_on_robot_grant",
                target = %name,
                revision = rev,
                "auto-registered managed project for robot grant"
            );
            created.push(name);
        }

        Ok(created)
    }

    /// Re-reads and validates `projects.managed.toml` on Unix `SIGHUP` (fail-closed).
    pub fn reload_from_disk(&self) -> Result<(), String> {
        self.store.reload_from_disk()
    }

    fn lock_state(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, ManagedProjectsDocument>, ProjectAdminError> {
        self.store.lock().map_err(ProjectAdminError::Internal)
    }

    fn commit_locked(
        &self,
        candidate: &mut ManagedProjectsDocument,
    ) -> Result<u64, ProjectAdminError> {
        self.store
            .commit_candidate(candidate, ProjectAdminError::Internal)
    }

    fn stored_to_dto(
        p: &StoredProject,
        auth: &AuthConfig,
        repo_counts: &HashMap<String, usize>,
    ) -> ProjectDto {
        let (is_private, source) = auth.repo_visibility(&p.name);
        ProjectDto {
            name: p.name.clone(),
            description: p.description.clone(),
            public_pull: !is_private,
            visibility_source: source.as_str(),
            repo_count: repo_counts.get(&p.name).copied().unwrap_or(0),
            used_bytes: 0,
            storage_quota_bytes: p.storage_quota_bytes,
            created_by: p.created_by.clone(),
            created_at: p.created_at.clone(),
            updated_at: p.updated_at.clone(),
        }
    }

    pub fn get_policies(&self) -> Result<(u64, NamespacePolicies), ProjectAdminError> {
        let doc = self.lock_state()?;
        Ok((doc.revision, doc.policies.clone()))
    }

    pub fn update_policies(
        &self,
        actor: &str,
        input: UpdatePoliciesInput,
        if_match: Option<&str>,
        auth: &AuthConfig,
        auth_management_enabled: bool,
    ) -> Result<(u64, NamespacePolicies), ProjectAdminError> {
        if input.project_creation_policy != ProjectCreationPolicy::AdminsOnly
            && !auth_management_enabled
        {
            return Err(ProjectAdminError::Conflict(
                "non-admin project_creation_policy requires admin_api.auth_management_enabled = true"
                    .to_string(),
            ));
        }
        if input.max_projects == 0 {
            return Err(ProjectAdminError::BadRequest(
                "max_projects must be >= 1".to_string(),
            ));
        }
        if input.max_projects_per_user == 0 {
            return Err(ProjectAdminError::BadRequest(
                "max_projects_per_user must be >= 1".to_string(),
            ));
        }

        let mut groups: Vec<String> = Vec::new();
        for g in &input.project_creation_groups {
            let trimmed = g.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !auth.users.groups.iter().any(|eg| eg.name == trimmed) {
                return Err(ProjectAdminError::BadRequest(format!(
                    "unknown group '{trimmed}' in project_creation_groups"
                )));
            }
            if !groups.iter().any(|x| x == trimmed) {
                groups.push(trimmed.to_string());
            }
        }
        groups.sort();

        let next_policies = NamespacePolicies {
            project_creation_policy: input.project_creation_policy,
            project_creation_groups: groups,
            require_explicit_project: input.require_explicit_project,
            default_project_visibility: input.default_project_visibility,
            allow_root_level_repos: input.allow_root_level_repos,
            max_projects: input.max_projects,
            max_projects_per_user: input.max_projects_per_user,
            default_project_storage_quota_bytes: input.default_project_storage_quota_bytes,
        };

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        candidate.policies = next_policies.clone();
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_project_policy_mutation",
            actor,
            action = "update_policies",
            revision = rev,
            require_explicit_project = next_policies.require_explicit_project,
            allow_root_level_repos = next_policies.allow_root_level_repos,
            "updated managed namespace policies"
        );
        Ok((rev, next_policies))
    }

    pub fn list_projects(
        &self,
        auth: &AuthConfig,
        existing_repos: &[String],
    ) -> Result<(u64, Vec<ProjectDto>), ProjectAdminError> {
        let doc = self.lock_state()?;
        let counts = count_repos_by_project(existing_repos);
        let mut out: Vec<ProjectDto> = doc
            .projects
            .iter()
            .map(|p| Self::stored_to_dto(p, auth, &counts))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((doc.revision, out))
    }

    pub fn create_project(
        &self,
        actor: &str,
        is_admin: bool,
        creator_local_username: Option<&str>,
        input: CreateProjectInput,
        if_match: Option<&str>,
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        proxy_live: &ProxyLiveState,
        existing_repos: &[String],
    ) -> Result<(u64, ProjectDto), ProjectAdminError> {
        let name = validate_project_name(&input.name)?;
        let description = validate_description(&input.description)?;

        // Bidirectional collision check against active proxy path_prefix routes.
        if proxy_live
            .upstreams
            .iter()
            .any(|u| u.path_prefix.as_deref() == Some(name.as_str()))
        {
            return Err(ProjectAdminError::Conflict(format!(
                "project name '{name}' collides with an active proxy path_prefix"
            )));
        }

        // Anti-squatting guard: reject if any repo already exists under `<name>/`.
        let repo_counts = count_repos_by_project(existing_repos);
        if repo_counts.get(&name).copied().unwrap_or(0) > 0 {
            return Err(ProjectAdminError::Conflict(format!(
                "namespace '{name}' already contains existing repositories"
            )));
        }

        // Anti-squatting guard for non-admin creators: reject if `<name>` already has an
        // explicit visibility rule in auth.managed.toml.
        if !is_admin
            && let Some(aa) = auth_admin
            && aa.has_explicit_visibility_override(&name)
        {
            return Err(ProjectAdminError::Conflict(format!(
                "namespace '{name}' already has an explicit visibility rule"
            )));
        }

        // Lock projects state, check preconditions, duplicates, and quotas.
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        if doc.projects.iter().any(|p| p.name == name) {
            return Err(ProjectAdminError::Conflict(format!(
                "project '{name}' already exists"
            )));
        }
        if doc.projects.len() >= doc.policies.max_projects {
            return Err(ProjectAdminError::Conflict(format!(
                "global project quota ({}) exceeded",
                doc.policies.max_projects
            )));
        }
        if !is_admin {
            let owned_count = doc
                .projects
                .iter()
                .filter(|p| p.created_by == actor)
                .count();
            if owned_count >= doc.policies.max_projects_per_user {
                return Err(ProjectAdminError::Conflict(format!(
                    "per-user project quota ({}) exceeded",
                    doc.policies.max_projects_per_user
                )));
            }
        }

        // Resolve desired visibility action. When `public_pull` is omitted and writable
        // auth management is disabled, gracefully inherit static visibility instead of failing.
        let desired_visibility: Option<bool> = match input.public_pull {
            Some(explicit) => explicit, // Some(true) / Some(false) / None (explicit null = inherit)
            None if auth_admin.is_none() => None,
            None => match doc.policies.default_project_visibility {
                DefaultProjectVisibility::Private => Some(false),
                DefaultProjectVisibility::Public => Some(true),
                DefaultProjectVisibility::Inherit => None,
            },
        };

        // Prevent non-admin creators from bypassing a private/inherit default policy
        // to expose public projects anonymously.
        if !is_admin
            && desired_visibility == Some(true)
            && doc.policies.default_project_visibility != DefaultProjectVisibility::Public
        {
            return Err(ProjectAdminError::Forbidden(
                "non-admin users cannot create public projects unless default_project_visibility is 'public'"
                    .to_string(),
            ));
        }

        let grant_user = if !is_admin {
            Some(creator_local_username.ok_or_else(|| {
                ProjectAdminError::Forbidden(
                    "non-admin project creation requires an enabled local managed user account"
                        .to_string(),
                )
            })?)
        } else {
            None
        };

        if (desired_visibility.is_some() || grant_user.is_some()) && auth_admin.is_none() {
            return Err(ProjectAdminError::Conflict(
                "explicit project visibility and non-admin project creation require admin_api.auth_management_enabled = true"
                    .to_string(),
            ));
        }

        // Fail-closed commit order via unified registration engine.
        let (rev, stored) = self.register_project_locked(
            &mut doc,
            &name,
            description,
            actor,
            desired_visibility,
            grant_user,
            auth_admin,
        )?;

        let auth = auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| ProjectAdminError::Internal("auth_live lock poisoned".into()))?;
        let dto = Self::stored_to_dto(&stored, &auth, &repo_counts);

        tracing::info!(
            event = "admin_project_mutation",
            actor,
            action = "create_project",
            target = %name,
            public_pull = dto.public_pull,
            revision = rev,
            "created managed project"
        );
        Ok((rev, dto))
    }

    pub fn update_project(
        &self,
        actor: &str,
        name: &str,
        input: UpdateProjectInput,
        if_match: Option<&str>,
        auth_live: &RwLock<Arc<AuthConfig>>,
        auth_admin: Option<&ManagedAuthService>,
        existing_repos: &[String],
    ) -> Result<(u64, ProjectDto), ProjectAdminError> {
        let new_desc = match input.description {
            Some(ref d) => Some(validate_description(d)?),
            None => None,
        };

        if input.public_pull.is_some() && auth_admin.is_none() {
            return Err(ProjectAdminError::Conflict(
                "updating project visibility requires admin_api.auth_management_enabled = true"
                    .to_string(),
            ));
        }

        // Hold projects lock across validation, visibility mutation, and commit
        // (consistent lock order project_admin -> auth_admin) to eliminate any TOCTOU
        // race where auth.managed.toml changes before a 412 Precondition Failed.
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;
        let mut candidate = doc.clone();
        let Some(p) = candidate.projects.iter_mut().find(|p| p.name == name) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{name}' not found"
            )));
        };

        if let (Some(vis_opt), Some(aa)) = (input.public_pull, auth_admin) {
            aa.set_visibility_sync(
                actor,
                SetVisibilityInput {
                    prefix: name.to_string(),
                    public_pull: vis_opt,
                },
                None,
            )?;
        }

        if let Some(d) = new_desc {
            p.description = d;
        }
        if let Some(quota_opt) = input.storage_quota_bytes {
            p.storage_quota_bytes = quota_opt;
        }
        p.updated_at = now_rfc3339();
        let updated_stored = p.clone();

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        let auth = auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| ProjectAdminError::Internal("auth_live lock poisoned".into()))?;
        let repo_counts = count_repos_by_project(existing_repos);
        let dto = Self::stored_to_dto(&updated_stored, &auth, &repo_counts);

        tracing::info!(
            event = "admin_project_mutation",
            actor,
            action = "update_project",
            target = %name,
            revision = rev,
            "updated managed project"
        );
        Ok((rev, dto))
    }

    pub fn delete_project(
        &self,
        actor: &str,
        name: &str,
        if_match: Option<&str>,
        auth_admin: Option<&ManagedAuthService>,
        existing_repos: &[String],
    ) -> Result<u64, ProjectAdminError> {
        let repo_counts = count_repos_by_project(existing_repos);
        let count = repo_counts.get(name).copied().unwrap_or(0);
        if count > 0 {
            return Err(ProjectAdminError::Conflict(format!(
                "cannot delete project '{name}': {count} repository(ies) still exist"
            )));
        }

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.projects.iter().position(|p| p.name == name) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{name}' not found"
            )));
        };
        candidate.projects.remove(idx);

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        // Ghost-permission & stale-visibility cleanup in auth.managed.toml.
        if let Some(aa) = auth_admin
            && let Err(err) = aa.cleanup_project_auth_state(actor, name)
        {
            tracing::warn!(
                error = %err,
                project = %name,
                "failed to clean up auth visibility/grants after deleting empty project"
            );
        }

        tracing::info!(
            event = "admin_project_mutation",
            actor,
            action = "delete_project",
            target = %name,
            revision = rev,
            "deleted managed project"
        );
        Ok(rev)
    }

    pub fn get_immutability(
        &self,
        project: &str,
    ) -> Result<(u64, Vec<ImmutabilityRule>), ProjectAdminError> {
        let doc = self.lock_state()?;
        let Some(p) = doc.projects.iter().find(|p| p.name == project) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{project}' not found"
            )));
        };
        Ok((doc.revision, p.immutability_rules.clone()))
    }

    pub fn put_immutability(
        &self,
        actor: &str,
        project: &str,
        rules: Vec<ImmutabilityRule>,
        if_match: Option<&str>,
    ) -> Result<(u64, Vec<ImmutabilityRule>), ProjectAdminError> {
        validate_immutability_rules(&rules).map_err(ProjectAdminError::BadRequest)?;
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;
        let mut candidate = doc.clone();
        let Some(p) = candidate.projects.iter_mut().find(|p| p.name == project) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{project}' not found"
            )));
        };
        p.immutability_rules = rules.clone();
        p.updated_at = now_rfc3339();
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;
        tracing::info!(
            event = "admin_immutability_mutation",
            actor,
            project,
            rule_count = rules.len(),
            revision = rev,
            "updated project tag immutability rules"
        );
        Ok((rev, rules))
    }

    pub fn get_retention(
        &self,
        project: &str,
    ) -> Result<(u64, RetentionPolicyConfig), ProjectAdminError> {
        let doc = self.lock_state()?;
        let Some(p) = doc.projects.iter().find(|p| p.name == project) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{project}' not found"
            )));
        };
        Ok((doc.revision, p.retention.clone()))
    }

    pub fn put_retention(
        &self,
        actor: &str,
        project: &str,
        mut policy: RetentionPolicyConfig,
        if_match: Option<&str>,
    ) -> Result<(u64, RetentionPolicyConfig), ProjectAdminError> {
        policy.schedule = policy
            .schedule
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        validate_retention_policy(&policy).map_err(ProjectAdminError::BadRequest)?;
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;
        let mut candidate = doc.clone();
        let Some(p) = candidate.projects.iter_mut().find(|p| p.name == project) else {
            return Err(ProjectAdminError::NotFound(format!(
                "project '{project}' not found"
            )));
        };
        p.retention = policy.clone();
        p.updated_at = now_rfc3339();
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;
        tracing::info!(
            event = "admin_retention_mutation",
            actor,
            project,
            enabled = policy.enabled,
            rule_count = policy.rules.len(),
            revision = rev,
            "updated project tag retention policy"
        );
        Ok((rev, policy))
    }

    /// Returns `(project_name, RetentionPolicyConfig)` for every project with
    /// an enabled retention policy and non-empty cron schedule.
    pub fn list_scheduled_retentions(&self) -> Vec<(String, RetentionPolicyConfig)> {
        let Ok(doc) = self.lock_state() else {
            return Vec::new();
        };
        doc.projects
            .iter()
            .filter(|p| p.retention.enabled && p.retention.schedule.is_some())
            .map(|p| (p.name.clone(), p.retention.clone()))
            .collect()
    }
}
