//! Server-side managed RBAC service backed by an atomic, human-readable TOML file
//! (`auth.managed.toml`, default `/var/lib/naust/auth.managed.toml`).
//!
//! Preserves Naust's Hexagonal Architecture (ADR-011, ADR-019, ADR-024):
//! - `crates/naust-auth` stays 100% pure compute (zero FS/HTTP).
//! - HTTP handlers (`src/http_api/admin_rbac.rs`) are thin parse/auth/delegate adapters.
//! - Every mutation runs under an async write mutex, checks optional `If-Match`
//!   optimistic concurrency, offloads Argon2id hashing to `spawn_blocking`, writes
//!   atomically (`0600` temp file -> `fsync` -> `rename` -> `fsync` dir, keeping a
//!   `.prev` backup), swaps `AppState::auth_live`, and increments reload metrics.

use crate::app_state::AuthMetrics;
use crate::http_api::handlers::format_rfc3339;
use naust_auth::policy::{
    AuthConfig, GroupConfig, RobotAccountConfig, RobotsConfig, UserAccountConfig, UsersConfig,
    VisibilitySource,
};
use naust_auth::rbac::{Grant, RbacRepoPattern, validate_grants};
use naust_auth::robot_secrets::hash_robot_secret;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MANAGED_SCHEMA_VERSION: u32 = 1;
const MAX_PASSWORD_BYTES: usize = 1024;
const MAX_IDENTIFIER_LEN: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum AuthAdminError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("stale revision: expected ETag \"{expected}\", current revision is \"{current}\"")]
    PreconditionFailed { expected: String, current: u64 },
    #[error("internal error: {0}")]
    Internal(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrantDto {
    pub repo_prefix: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UserDto {
    pub name: String,
    pub enabled: bool,
    pub groups: Vec<String>,
    pub grants: Vec<GrantDto>,
    pub max_ttl_secs: Option<u64>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GroupDto {
    pub name: String,
    pub grants: Vec<GrantDto>,
    pub members: Vec<String>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RobotDto {
    pub name: String,
    pub enabled: bool,
    pub expires_at: Option<String>,
    pub grants: Vec<GrantDto>,
    pub max_ttl_secs: Option<u64>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreatedRobotDto {
    pub name: String,
    pub secret: String,
    pub enabled: bool,
    pub expires_at: Option<String>,
    pub grants: Vec<GrantDto>,
    pub max_ttl_secs: Option<u64>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccessGroupEntry {
    pub name: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccessUserEntry {
    pub name: String,
    pub enabled: bool,
    pub actions: Vec<String>,
    pub via_groups: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccessInspectDto {
    pub revision: u64,
    pub prefix: String,
    pub public_pull: bool,
    pub visibility_source: &'static str,
    pub groups: Vec<AccessGroupEntry>,
    pub users: Vec<AccessUserEntry>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateUserInput {
    pub name: String,
    pub password: naust_auth::SecretString,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub grants: Vec<GrantDto>,
    #[serde(default)]
    pub max_ttl_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateUserInput {
    #[serde(default)]
    pub password: Option<naust_auth::SecretString>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub groups: Option<Vec<String>>,
    #[serde(default)]
    pub grants: Option<Vec<GrantDto>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub max_ttl_secs: Option<Option<u64>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateGroupInput {
    pub name: String,
    #[serde(default)]
    pub grants: Vec<GrantDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UpdateGroupInput {
    #[serde(default)]
    pub grants: Vec<GrantDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateRobotInput {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional RFC 3339 UTC expiration timestamp. `null` or omitted means unlimited lifetime.
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub grants: Vec<GrantDto>,
    #[serde(default)]
    pub max_ttl_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateRobotInput {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// `Some(Some(rfc3339))` sets expiration; `Some(None)` clears expiration (unlimited); `None` preserves existing.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub expires_at: Option<Option<String>>,
    #[serde(default)]
    pub grants: Option<Vec<GrantDto>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub max_ttl_secs: Option<Option<u64>>,
    #[serde(default)]
    pub rotate_secret: Option<bool>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Deserialize)]
pub struct SetVisibilityInput {
    pub prefix: String,
    /// `Some(true)` = explicit public, `Some(false)` = explicit private, `None` = inherit default.
    #[serde(default)]
    pub public_pull: Option<bool>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredGrant {
    repo_prefix: String,
    actions: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredUser {
    name: String,
    secret_hash: crate::managed_state::PersistedSecret,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    grants: Vec<StoredGrant>,
    #[serde(default)]
    max_ttl_secs: Option<u64>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredGroup {
    name: String,
    #[serde(default)]
    grants: Vec<StoredGrant>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredRobot {
    name: String,
    secret_hash: crate::managed_state::PersistedSecret,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    #[serde(default)]
    grants: Vec<StoredGrant>,
    #[serde(default)]
    max_ttl_secs: Option<u64>,
    #[serde(default)]
    updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ManagedAuthDocument {
    schema_version: u32,
    revision: u64,
    #[serde(default)]
    users_enabled: bool,
    #[serde(default)]
    robots_enabled: bool,
    #[serde(default)]
    private_name_prefixes: Vec<String>,
    #[serde(default)]
    public_name_prefixes: Vec<String>,
    #[serde(default)]
    revoked_before: BTreeMap<String, u64>,
    #[serde(default)]
    groups: Vec<StoredGroup>,
    #[serde(default)]
    users: Vec<StoredUser>,
    #[serde(default)]
    robots: Vec<StoredRobot>,
}

pub struct ManagedAuthService {
    path: PathBuf,
    auth_live: Arc<RwLock<Arc<AuthConfig>>>,
    authz: naust_auth::AuthzStore,
    metrics: Arc<AuthMetrics>,
    state: Mutex<ManagedAuthDocument>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    format_rfc3339(now_unix_secs())
}

pub fn validate_identifier(kind: &str, name: &str) -> Result<String, AuthAdminError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_IDENTIFIER_LEN {
        return Err(AuthAdminError::BadRequest(format!(
            "{kind} must be 1..={MAX_IDENTIFIER_LEN} characters"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(AuthAdminError::BadRequest(format!(
            "{kind} '{trimmed}' contains invalid characters (allowed: A-Z, a-z, 0-9, '.', '_', '-')"
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_expires_at_unix(raw: &str) -> Result<u64, String> {
    let dt =
        time::OffsetDateTime::parse(raw.trim(), &time::format_description::well_known::Rfc3339)
            .map_err(|_| format!("invalid RFC 3339 timestamp '{raw}'"))?;
    let ts = dt.unix_timestamp();
    if ts < 0 {
        return Err(format!(
            "expires_at '{raw}' must be >= 1970-01-01T00:00:00Z"
        ));
    }
    Ok(ts as u64)
}

fn validate_future_expires_at(raw: Option<String>) -> Result<Option<String>, AuthAdminError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let ts = parse_expires_at_unix(trimmed).map_err(AuthAdminError::BadRequest)?;
    if ts <= now_unix_secs() {
        return Err(AuthAdminError::BadRequest(
            "expires_at must be in the future (or null for unlimited lifetime)".to_string(),
        ));
    }
    Ok(Some(crate::http_api::handlers::format_rfc3339(ts)))
}

fn validate_password(
    password: &naust_auth::SecretString,
) -> Result<naust_auth::SecretString, AuthAdminError> {
    let cleaned = password.expose_secret().trim_end_matches(['\n', '\r']);
    if cleaned.is_empty() || cleaned.len() > MAX_PASSWORD_BYTES {
        return Err(AuthAdminError::BadRequest(format!(
            "password must be 1..={MAX_PASSWORD_BYTES} bytes"
        )));
    }
    Ok(naust_auth::SecretString::new(cleaned))
}

fn normalize_visibility_prefix(raw: &str) -> Result<String, AuthAdminError> {
    let cleaned = raw.trim().trim_matches('/').to_ascii_lowercase();
    if cleaned.is_empty() || cleaned.contains('*') || cleaned.contains("..") {
        return Err(AuthAdminError::BadRequest(
            "prefix must be a non-empty repository or namespace prefix without '*' or '..'"
                .to_string(),
        ));
    }
    if cleaned.len() > 255
        || !cleaned.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'/' | b'-' | b'_' | b'.')
        })
    {
        return Err(AuthAdminError::BadRequest(format!(
            "prefix '{raw}' contains invalid characters"
        )));
    }
    Ok(cleaned)
}

fn parse_and_validate_grants(
    dtos: &[GrantDto],
) -> Result<(Vec<Grant>, Vec<StoredGrant>), AuthAdminError> {
    let mut parsed = Vec::with_capacity(dtos.len());
    let mut stored = Vec::with_capacity(dtos.len());
    for g in dtos {
        let pat = RbacRepoPattern::parse(g.repo_prefix.trim()).map_err(|e| {
            AuthAdminError::BadRequest(format!(
                "invalid grant repo_prefix '{}': {e}",
                g.repo_prefix
            ))
        })?;
        let actions: Vec<String> = g
            .actions
            .iter()
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        parsed.push(Grant {
            repo_pattern: pat,
            actions: actions.clone(),
        });
        stored.push(StoredGrant {
            repo_prefix: g.repo_prefix.trim().to_string(),
            actions,
        });
    }
    if !parsed.is_empty() {
        validate_grants(&parsed).map_err(|e| AuthAdminError::BadRequest(e.to_string()))?;
    }
    Ok((parsed, stored))
}

fn grant_to_stored(g: &Grant) -> StoredGrant {
    StoredGrant {
        repo_prefix: match &g.repo_pattern {
            RbacRepoPattern::All => "*".to_string(),
            RbacRepoPattern::Namespace(p) => format!("{}/", p.as_str()),
            RbacRepoPattern::Exact(e) => e.as_str().to_string(),
        },
        actions: g.actions.clone(),
    }
}

fn stored_to_dto(g: &StoredGrant) -> GrantDto {
    GrantDto {
        repo_prefix: g.repo_prefix.clone(),
        actions: g.actions.clone(),
    }
}

fn stored_grants_to_rbac(stored: &[StoredGrant]) -> Result<Vec<Grant>, String> {
    let mut out = Vec::with_capacity(stored.len());
    for g in stored {
        let pat = RbacRepoPattern::parse(&g.repo_prefix)
            .map_err(|e| format!("invalid grant '{}': {e}", g.repo_prefix))?;
        out.push(Grant {
            repo_pattern: pat,
            actions: g.actions.clone(),
        });
    }
    if !out.is_empty() {
        validate_grants(&out).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

fn seed_document_from_auth(auth: &AuthConfig) -> ManagedAuthDocument {
    let ts = now_rfc3339();
    ManagedAuthDocument {
        schema_version: MANAGED_SCHEMA_VERSION,
        revision: 1,
        users_enabled: auth.users.enabled,
        robots_enabled: auth.robots.enabled,
        private_name_prefixes: auth.private_name_prefixes.clone(),
        public_name_prefixes: auth.public_name_prefixes.clone(),
        revoked_before: auth
            .revoked_before
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect(),
        groups: auth
            .users
            .groups
            .iter()
            .map(|g| StoredGroup {
                name: g.name.clone(),
                grants: g.grants.iter().map(grant_to_stored).collect(),
                updated_at: ts.clone(),
            })
            .collect(),
        users: auth
            .users
            .accounts
            .iter()
            .map(|u| StoredUser {
                name: u.name.clone(),
                secret_hash: crate::managed_state::PersistedSecret::from_secret(&u.secret_hash),
                enabled: u.enabled,
                groups: u.groups.clone(),
                grants: u.grants.iter().map(grant_to_stored).collect(),
                max_ttl_secs: u.max_ttl_secs,
                updated_at: ts.clone(),
            })
            .collect(),
        robots: auth
            .robots
            .accounts
            .iter()
            .map(|r| StoredRobot {
                name: r.name.clone(),
                secret_hash: crate::managed_state::PersistedSecret::from_secret(&r.secret_hash),
                enabled: r.enabled,
                expires_at: r
                    .expires_at_unix
                    .map(crate::http_api::handlers::format_rfc3339),
                grants: r.grants.iter().map(grant_to_stored).collect(),
                max_ttl_secs: r.max_ttl_secs,
                updated_at: ts.clone(),
            })
            .collect(),
    }
}

fn apply_document_to_auth(
    doc: &ManagedAuthDocument,
    base: &AuthConfig,
) -> Result<AuthConfig, String> {
    if doc.schema_version != MANAGED_SCHEMA_VERSION {
        return Err(format!(
            "unsupported managed auth schema_version {}",
            doc.schema_version
        ));
    }

    let mut seen_groups = std::collections::HashSet::new();
    let mut groups = Vec::with_capacity(doc.groups.len());
    for g in &doc.groups {
        if !seen_groups.insert(g.name.as_str()) {
            return Err(format!(
                "duplicate group '{}' in managed auth state",
                g.name
            ));
        }
        groups.push(GroupConfig {
            name: g.name.clone(),
            grants: stored_grants_to_rbac(&g.grants)?,
        });
    }

    let mut seen_users = std::collections::HashSet::new();
    let mut users = Vec::with_capacity(doc.users.len());
    for u in &doc.users {
        if !seen_users.insert(u.name.as_str()) {
            return Err(format!("duplicate user '{}' in managed auth state", u.name));
        }
        if u.secret_hash.as_str().trim().is_empty() {
            return Err(format!(
                "user '{}' has empty secret_hash in managed auth state",
                u.name
            ));
        }
        for grp in &u.groups {
            if !seen_groups.contains(grp.as_str()) {
                return Err(format!(
                    "user '{}' references unknown group '{}' in managed auth state",
                    u.name, grp
                ));
            }
        }
        users.push(UserAccountConfig {
            name: u.name.clone(),
            secret_hash: u.secret_hash.to_secret_string(),
            enabled: u.enabled,
            groups: u.groups.clone(),
            grants: stored_grants_to_rbac(&u.grants)?,
            max_ttl_secs: u.max_ttl_secs,
        });
    }

    let mut seen_robots = std::collections::HashSet::new();
    let mut robots = Vec::with_capacity(doc.robots.len());
    for r in &doc.robots {
        if !seen_robots.insert(r.name.as_str()) {
            return Err(format!(
                "duplicate robot '{}' in managed auth state",
                r.name
            ));
        }
        if r.secret_hash.as_str().trim().is_empty() {
            return Err(format!(
                "robot '{}' has empty secret_hash in managed auth state",
                r.name
            ));
        }
        let expires_at_unix = match r.expires_at.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                Some(parse_expires_at_unix(raw).map_err(|e| {
                    format!(
                        "robot '{}' has invalid expires_at in managed auth state: {e}",
                        r.name
                    )
                })?)
            }
            _ => None,
        };
        robots.push(RobotAccountConfig {
            name: r.name.clone(),
            secret_hash: r.secret_hash.to_secret_string(),
            enabled: r.enabled,
            expires_at_unix,
            grants: stored_grants_to_rbac(&r.grants)?,
            max_ttl_secs: r.max_ttl_secs,
        });
    }

    let mut next = base.clone();
    next.users = UsersConfig {
        enabled: doc.users_enabled || !users.is_empty(),
        groups,
        accounts: users,
    };
    next.robots = RobotsConfig {
        enabled: doc.robots_enabled || !robots.is_empty(),
        accounts: robots,
    };
    next.private_name_prefixes = doc.private_name_prefixes.clone();
    next.public_name_prefixes = doc.public_name_prefixes.clone();
    next.revoked_before = doc
        .revoked_before
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    Ok(next)
}

fn write_atomic_toml(path: &Path, doc: &ManagedAuthDocument) -> Result<(), String> {
    crate::managed_state::write_atomic_toml(path, doc, "managed auth state")
}

fn check_if_match(if_match: Option<&str>, current_rev: u64) -> Result<(), AuthAdminError> {
    crate::managed_state::check_if_match(if_match, current_rev)
        .map_err(|(expected, current)| AuthAdminError::PreconditionFailed { expected, current })
}

fn count_enabled_admins(doc: &ManagedAuthDocument, admin_groups: &[String]) -> usize {
    doc.users
        .iter()
        .filter(|u| {
            u.enabled
                && u.groups
                    .iter()
                    .any(|g| admin_groups.iter().any(|ag| ag == g))
        })
        .count()
}

fn prune_revocations(doc: &mut ManagedAuthDocument, token_ttl_secs: u64) {
    let cutoff = now_unix_secs().saturating_sub(token_ttl_secs.saturating_add(60));
    doc.revoked_before.retain(|_, ts| *ts >= cutoff);
}

fn generate_robot_secret() -> String {
    use base64::Engine as _;
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let mut raw = [0u8; 32];
    raw[..16].copy_from_slice(a.as_bytes());
    raw[16..].copy_from_slice(b.as_bytes());
    format!(
        "naust_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    )
}

async fn hash_password_blocking(
    secret: naust_auth::SecretString,
) -> Result<crate::managed_state::PersistedSecret, AuthAdminError> {
    tokio::task::spawn_blocking(move || hash_robot_secret(secret.expose_secret()))
        .await
        .map_err(|e| AuthAdminError::Internal(format!("password hashing task failed: {e}")))?
        .map(crate::managed_state::PersistedSecret::new)
        .map_err(|e| AuthAdminError::Internal(format!("password hashing failed: {e}")))
}

impl ManagedAuthService {
    pub fn open_or_seed(
        path: PathBuf,
        auth_live: Arc<RwLock<Arc<AuthConfig>>>,
        metrics: Arc<AuthMetrics>,
    ) -> Result<Self, String> {
        let base_auth = auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| "auth_live lock poisoned".to_string())?;
        let authz = naust_auth::AuthzStore::from_config(&base_auth);
        Self::open_or_seed_with_authz(path, auth_live, authz, metrics)
    }

    /// Opens an existing `auth.managed.toml` (failing closed if corrupt) or seeds it
    /// from the initial `AuthConfig` when missing, then overlays it onto both
    /// `auth_live` and the shared `tenant-authz` [`naust_auth::AuthzStore`].
    pub fn open_or_seed_with_authz(
        path: PathBuf,
        auth_live: Arc<RwLock<Arc<AuthConfig>>>,
        authz: naust_auth::AuthzStore,
        metrics: Arc<AuthMetrics>,
    ) -> Result<Self, String> {
        let base_auth = auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| "auth_live lock poisoned".to_string())?;

        let doc = if path.exists() {
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                format!(
                    "failed to read managed auth state {}: {e} (check permissions or restore .prev backup)",
                    path.display()
                )
            })?;
            let parsed: ManagedAuthDocument = toml::from_str(&raw).map_err(|e| {
                format!(
                    "managed auth state {} is corrupt: {e} (restore from {}.prev or remove to re-seed from static config)",
                    path.display(),
                    path.display()
                )
            })?;
            if parsed.schema_version != MANAGED_SCHEMA_VERSION {
                return Err(format!(
                    "unsupported managed auth schema_version {} in {}",
                    parsed.schema_version,
                    path.display()
                ));
            }
            parsed
        } else {
            let seeded = seed_document_from_auth(&base_auth);
            write_atomic_toml(&path, &seeded)?;
            tracing::info!(
                path = %path.display(),
                users = seeded.users.len(),
                groups = seeded.groups.len(),
                robots = seeded.robots.len(),
                "seeded managed auth state from static configuration"
            );
            seeded
        };

        let merged = apply_document_to_auth(&doc, &base_auth)?;
        let compiled = naust_auth::CompiledAuthz::compile(&merged)
            .map_err(|e| format!("failed to compile authorization policy: {e}"))?;
        authz.replace(compiled);
        if let Ok(mut guard) = auth_live.write() {
            *guard = Arc::new(merged);
        }

        Ok(Self {
            path,
            auth_live,
            authz,
            metrics,
            state: Mutex::new(doc),
        })
    }

    /// Re-applies the managed TOML state on top of a freshly reloaded static `AuthConfig`
    /// (used by `SIGHUP` so static config reloads never clobber UI-managed RBAC, and so
    /// emergency manual edits to `auth.managed.toml` are synchronized into `self.state`).
    pub fn overlay_from_disk(&self, static_base: &AuthConfig) -> Result<AuthConfig, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "managed auth state lock poisoned".to_string())?;
        let raw = std::fs::read_to_string(&self.path).map_err(|e| {
            format!(
                "failed to read managed auth state {}: {e}",
                self.path.display()
            )
        })?;
        let doc: ManagedAuthDocument = toml::from_str(&raw).map_err(|e| {
            format!(
                "failed to parse managed auth state {}: {e}",
                self.path.display()
            )
        })?;
        let merged = apply_document_to_auth(&doc, static_base)?;
        let compiled = naust_auth::CompiledAuthz::compile(&merged)
            .map_err(|e| format!("failed to compile authorization policy: {e}"))?;
        self.authz.replace(compiled);
        *guard = doc;
        Ok(merged)
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, ManagedAuthDocument>, AuthAdminError> {
        self.state
            .lock()
            .map_err(|_| AuthAdminError::Internal("managed auth state lock poisoned".to_string()))
    }

    fn commit_locked(&self, doc: &mut ManagedAuthDocument) -> Result<u64, AuthAdminError> {
        let base_auth = self
            .auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| AuthAdminError::Internal("auth_live lock poisoned".to_string()))?;

        prune_revocations(doc, base_auth.token_ttl_secs);
        doc.revision = doc.revision.saturating_add(1);

        // Validate full AuthConfig AND compiled tenant-authz policy before touching disk.
        let next_auth =
            apply_document_to_auth(doc, &base_auth).map_err(AuthAdminError::BadRequest)?;
        let compiled = naust_auth::CompiledAuthz::compile(&next_auth).map_err(|e| {
            AuthAdminError::BadRequest(format!("invalid authorization policy: {e}"))
        })?;

        write_atomic_toml(&self.path, doc).map_err(AuthAdminError::Internal)?;

        self.authz.replace(compiled);
        if let Ok(mut guard) = self.auth_live.write() {
            *guard = Arc::new(next_auth);
        }
        self.metrics.inc_auth_config_reloads();
        Ok(doc.revision)
    }

    fn current_admin_groups(&self) -> Vec<String> {
        self.auth_live
            .read()
            .map(|g| g.admin_groups.clone())
            .unwrap_or_else(|_| vec!["admins".to_string()])
    }

    pub async fn list_users(&self) -> (u64, Vec<UserDto>) {
        let doc = self.state.lock().expect("managed auth state lock");
        let mut out: Vec<UserDto> = doc
            .users
            .iter()
            .map(|u| UserDto {
                name: u.name.clone(),
                enabled: u.enabled,
                groups: u.groups.clone(),
                grants: u.grants.iter().map(stored_to_dto).collect(),
                max_ttl_secs: u.max_ttl_secs,
                updated_at: u.updated_at.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        (doc.revision, out)
    }

    pub async fn create_user(
        &self,
        actor: &str,
        input: CreateUserInput,
        if_match: Option<&str>,
    ) -> Result<(u64, UserDto), AuthAdminError> {
        let name = validate_identifier("username", &input.name)?;
        let password = validate_password(&input.password)?;
        let (_, stored_grants) = parse_and_validate_grants(&input.grants)?;
        let secret_hash = hash_password_blocking(password).await?;

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        if doc.users.iter().any(|u| u.name == name) {
            return Err(AuthAdminError::Conflict(format!(
                "user '{name}' already exists"
            )));
        }
        for grp in &input.groups {
            if !doc.groups.iter().any(|g| g.name == *grp) {
                return Err(AuthAdminError::BadRequest(format!(
                    "referenced group '{grp}' does not exist"
                )));
            }
        }

        let updated_at = now_rfc3339();
        let stored = StoredUser {
            name: name.clone(),
            secret_hash,
            enabled: input.enabled,
            groups: input.groups.clone(),
            grants: stored_grants.clone(),
            max_ttl_secs: input.max_ttl_secs,
            updated_at: updated_at.clone(),
        };
        let mut candidate = doc.clone();
        candidate.users_enabled = true;
        candidate.users.push(stored);
        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "create_user",
            target = %name,
            revision = rev,
            "created managed user"
        );

        Ok((
            rev,
            UserDto {
                name,
                enabled: input.enabled,
                groups: input.groups,
                grants: stored_grants.iter().map(stored_to_dto).collect(),
                max_ttl_secs: input.max_ttl_secs,
                updated_at,
            },
        ))
    }

    pub async fn update_user(
        &self,
        actor: &str,
        name: &str,
        input: UpdateUserInput,
        if_match: Option<&str>,
    ) -> Result<(u64, UserDto), AuthAdminError> {
        let new_hash = match input.password {
            Some(ref p) => Some(hash_password_blocking(validate_password(p)?).await?),
            None => None,
        };
        let new_grants = match input.grants {
            Some(ref g) => Some(parse_and_validate_grants(g)?.1),
            None => None,
        };

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let admin_groups = self.current_admin_groups();
        let had_admins = count_enabled_admins(&doc, &admin_groups) > 0;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.users.iter().position(|u| u.name == name) else {
            return Err(AuthAdminError::NotFound(format!("user '{name}' not found")));
        };

        if let Some(ref grps) = input.groups {
            for grp in grps {
                if !candidate.groups.iter().any(|g| g.name == *grp) {
                    return Err(AuthAdminError::BadRequest(format!(
                        "referenced group '{grp}' does not exist"
                    )));
                }
            }
            candidate.users[idx].groups = grps.clone();
        }
        let mut revoke = false;
        if let Some(enabled) = input.enabled {
            if !enabled && candidate.users[idx].enabled {
                revoke = true;
            }
            candidate.users[idx].enabled = enabled;
        }
        if let Some(hash) = new_hash {
            candidate.users[idx].secret_hash = hash;
            revoke = true;
        }
        if let Some(grants) = new_grants {
            candidate.users[idx].grants = grants;
        }
        if let Some(ttl_opt) = input.max_ttl_secs {
            candidate.users[idx].max_ttl_secs = ttl_opt;
        }

        if had_admins && count_enabled_admins(&candidate, &admin_groups) == 0 {
            return Err(AuthAdminError::Conflict(
                "cannot disable or demote the last remaining enabled admin user".to_string(),
            ));
        }

        let updated_at = now_rfc3339();
        candidate.users[idx].updated_at = updated_at.clone();
        if revoke {
            candidate
                .revoked_before
                .insert(format!("user:{name}"), now_unix_secs());
        }

        let dto = UserDto {
            name: candidate.users[idx].name.clone(),
            enabled: candidate.users[idx].enabled,
            groups: candidate.users[idx].groups.clone(),
            grants: candidate.users[idx]
                .grants
                .iter()
                .map(stored_to_dto)
                .collect(),
            max_ttl_secs: candidate.users[idx].max_ttl_secs,
            updated_at,
        };

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "update_user",
            target = %name,
            revoked = revoke,
            revision = rev,
            "updated managed user"
        );

        Ok((rev, dto))
    }

    pub async fn delete_user(
        &self,
        actor: &str,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<u64, AuthAdminError> {
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let admin_groups = self.current_admin_groups();
        let had_admins = count_enabled_admins(&doc, &admin_groups) > 0;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.users.iter().position(|u| u.name == name) else {
            return Err(AuthAdminError::NotFound(format!("user '{name}' not found")));
        };
        candidate.users.remove(idx);

        if had_admins && count_enabled_admins(&candidate, &admin_groups) == 0 {
            return Err(AuthAdminError::Conflict(
                "cannot delete the last remaining enabled admin user".to_string(),
            ));
        }

        candidate
            .revoked_before
            .insert(format!("user:{name}"), now_unix_secs());

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "delete_user",
            target = %name,
            revision = rev,
            "deleted managed user"
        );
        Ok(rev)
    }

    pub async fn list_groups(&self) -> (u64, Vec<GroupDto>) {
        let doc = self.state.lock().expect("managed auth state lock");
        let mut out: Vec<GroupDto> = doc
            .groups
            .iter()
            .map(|g| {
                let mut members: Vec<String> = doc
                    .users
                    .iter()
                    .filter(|u| u.groups.iter().any(|ug| ug == &g.name))
                    .map(|u| u.name.clone())
                    .collect();
                members.sort();
                GroupDto {
                    name: g.name.clone(),
                    grants: g.grants.iter().map(stored_to_dto).collect(),
                    members,
                    updated_at: g.updated_at.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        (doc.revision, out)
    }

    pub async fn create_group(
        &self,
        actor: &str,
        input: CreateGroupInput,
        if_match: Option<&str>,
    ) -> Result<(u64, GroupDto), AuthAdminError> {
        let name = validate_identifier("group name", &input.name)?;
        let (_, stored_grants) = parse_and_validate_grants(&input.grants)?;

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        if doc.groups.iter().any(|g| g.name == name) {
            return Err(AuthAdminError::Conflict(format!(
                "group '{name}' already exists"
            )));
        }

        let updated_at = now_rfc3339();
        let mut candidate = doc.clone();
        candidate.groups.push(StoredGroup {
            name: name.clone(),
            grants: stored_grants.clone(),
            updated_at: updated_at.clone(),
        });

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "create_group",
            target = %name,
            revision = rev,
            "created managed group"
        );

        Ok((
            rev,
            GroupDto {
                name,
                grants: stored_grants.iter().map(stored_to_dto).collect(),
                members: Vec::new(),
                updated_at,
            },
        ))
    }

    pub async fn update_group(
        &self,
        actor: &str,
        name: &str,
        input: UpdateGroupInput,
        if_match: Option<&str>,
    ) -> Result<(u64, GroupDto), AuthAdminError> {
        let (_, stored_grants) = parse_and_validate_grants(&input.grants)?;

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.groups.iter().position(|g| g.name == name) else {
            return Err(AuthAdminError::NotFound(format!(
                "group '{name}' not found"
            )));
        };
        let updated_at = now_rfc3339();
        candidate.groups[idx].grants = stored_grants.clone();
        candidate.groups[idx].updated_at = updated_at.clone();

        let mut members: Vec<String> = candidate
            .users
            .iter()
            .filter(|u| u.groups.iter().any(|ug| ug == name))
            .map(|u| u.name.clone())
            .collect();
        members.sort();

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "update_group",
            target = %name,
            revision = rev,
            "updated managed group"
        );

        Ok((
            rev,
            GroupDto {
                name: name.to_string(),
                grants: stored_grants.iter().map(stored_to_dto).collect(),
                members,
                updated_at,
            },
        ))
    }

    pub async fn delete_group(
        &self,
        actor: &str,
        name: &str,
        force: bool,
        if_match: Option<&str>,
    ) -> Result<u64, AuthAdminError> {
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let admin_groups = self.current_admin_groups();
        let had_admins = count_enabled_admins(&doc, &admin_groups) > 0;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.groups.iter().position(|g| g.name == name) else {
            return Err(AuthAdminError::NotFound(format!(
                "group '{name}' not found"
            )));
        };

        let referencing: Vec<String> = candidate
            .users
            .iter()
            .filter(|u| u.groups.iter().any(|ug| ug == name))
            .map(|u| u.name.clone())
            .collect();

        if !referencing.is_empty() && !force {
            return Err(AuthAdminError::Conflict(format!(
                "group '{name}' is still referenced by {} user(s); pass ?force=true to detach",
                referencing.len()
            )));
        }

        if force {
            for u in &mut candidate.users {
                u.groups.retain(|ug| ug != name);
            }
        }
        candidate.groups.remove(idx);

        if had_admins && count_enabled_admins(&candidate, &admin_groups) == 0 {
            return Err(AuthAdminError::Conflict(
                "cannot delete group because it removes the last remaining enabled admin user"
                    .to_string(),
            ));
        }

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "delete_group",
            target = %name,
            force,
            revision = rev,
            "deleted managed group"
        );
        Ok(rev)
    }

    pub fn current_revision(&self) -> u64 {
        self.state.lock().expect("managed auth state lock").revision
    }

    pub async fn list_robots(&self) -> (u64, Vec<RobotDto>) {
        let doc = self.state.lock().expect("managed auth state lock");
        let mut out: Vec<RobotDto> = doc
            .robots
            .iter()
            .map(|r| RobotDto {
                name: r.name.clone(),
                enabled: r.enabled,
                expires_at: r.expires_at.clone(),
                grants: r.grants.iter().map(stored_to_dto).collect(),
                max_ttl_secs: r.max_ttl_secs,
                updated_at: r.updated_at.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        (doc.revision, out)
    }

    pub async fn create_robot(
        &self,
        actor: &str,
        input: CreateRobotInput,
        if_match: Option<&str>,
    ) -> Result<(u64, CreatedRobotDto), AuthAdminError> {
        let name = validate_identifier("robot name", &input.name)?;
        let expires_at = validate_future_expires_at(input.expires_at)?;
        let (_, stored_grants) = parse_and_validate_grants(&input.grants)?;
        let plaintext_secret = generate_robot_secret();
        let secret_hash =
            hash_password_blocking(naust_auth::SecretString::new(plaintext_secret.as_str()))
                .await?;

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        if doc.robots.iter().any(|r| r.name == name) {
            return Err(AuthAdminError::Conflict(format!(
                "robot '{name}' already exists"
            )));
        }

        let updated_at = now_rfc3339();
        let mut candidate = doc.clone();
        candidate.robots_enabled = true;
        candidate.robots.push(StoredRobot {
            name: name.clone(),
            secret_hash,
            enabled: input.enabled,
            expires_at: expires_at.clone(),
            grants: stored_grants.clone(),
            max_ttl_secs: input.max_ttl_secs,
            updated_at: updated_at.clone(),
        });

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "create_robot",
            target = %name,
            revision = rev,
            "created managed robot"
        );

        Ok((
            rev,
            CreatedRobotDto {
                name,
                secret: plaintext_secret,
                enabled: input.enabled,
                expires_at,
                grants: stored_grants.iter().map(stored_to_dto).collect(),
                max_ttl_secs: input.max_ttl_secs,
                updated_at,
            },
        ))
    }

    pub async fn update_robot(
        &self,
        actor: &str,
        name: &str,
        input: UpdateRobotInput,
        if_match: Option<&str>,
    ) -> Result<(u64, serde_json::Value), AuthAdminError> {
        let new_expires_at = match input.expires_at {
            Some(opt) => Some(validate_future_expires_at(opt)?),
            None => None,
        };
        let new_grants = match input.grants {
            Some(ref g) => Some(parse_and_validate_grants(g)?.1),
            None => None,
        };
        let rotated_secret = if input.rotate_secret.unwrap_or(false) {
            let s = generate_robot_secret();
            let h = hash_password_blocking(naust_auth::SecretString::new(s.as_str())).await?;
            Some((s, h))
        } else {
            None
        };

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.robots.iter().position(|r| r.name == name) else {
            return Err(AuthAdminError::NotFound(format!(
                "robot '{name}' not found"
            )));
        };
        let mut revoke = false;
        if let Some(enabled) = input.enabled {
            if !enabled && candidate.robots[idx].enabled {
                revoke = true;
            }
            candidate.robots[idx].enabled = enabled;
        }
        if let Some(exp_opt) = new_expires_at {
            candidate.robots[idx].expires_at = exp_opt;
        }
        if let Some(grants) = new_grants {
            candidate.robots[idx].grants = grants;
        }
        if let Some(ttl_opt) = input.max_ttl_secs {
            candidate.robots[idx].max_ttl_secs = ttl_opt;
        }
        let mut returned_secret: Option<String> = None;
        if let Some((plain, hash)) = rotated_secret {
            candidate.robots[idx].secret_hash = hash;
            revoke = true;
            returned_secret = Some(plain);
        }
        if revoke {
            candidate
                .revoked_before
                .insert(format!("robot:{name}"), now_unix_secs());
        }
        let updated_at = now_rfc3339();
        candidate.robots[idx].updated_at = updated_at.clone();

        let enabled = candidate.robots[idx].enabled;
        let expires_at = candidate.robots[idx].expires_at.clone();
        let grants_dto: Vec<GrantDto> = candidate.robots[idx]
            .grants
            .iter()
            .map(stored_to_dto)
            .collect();
        let max_ttl_secs = candidate.robots[idx].max_ttl_secs;

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "update_robot",
            target = %name,
            rotated_secret = returned_secret.is_some(),
            revision = rev,
            "updated managed robot"
        );

        let mut obj = serde_json::json!({
            "name": name,
            "enabled": enabled,
            "expires_at": expires_at,
            "grants": grants_dto,
            "max_ttl_secs": max_ttl_secs,
            "updated_at": updated_at,
        });
        if let Some(secret) = returned_secret
            && let Some(m) = obj.as_object_mut()
        {
            m.insert("secret".to_string(), serde_json::json!(secret));
        }
        Ok((rev, obj))
    }

    pub async fn delete_robot(
        &self,
        actor: &str,
        name: &str,
        if_match: Option<&str>,
    ) -> Result<u64, AuthAdminError> {
        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        let Some(idx) = candidate.robots.iter().position(|r| r.name == name) else {
            return Err(AuthAdminError::NotFound(format!(
                "robot '{name}' not found"
            )));
        };
        candidate.robots.remove(idx);
        candidate
            .revoked_before
            .insert(format!("robot:{name}"), now_unix_secs());

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "delete_robot",
            target = %name,
            revision = rev,
            "deleted managed robot"
        );
        Ok(rev)
    }

    pub async fn inspect_access(
        &self,
        raw_prefix: &str,
    ) -> Result<AccessInspectDto, AuthAdminError> {
        let prefix = normalize_visibility_prefix(raw_prefix)?;
        let doc = self.state.lock().expect("managed auth state lock");
        let auth = self
            .auth_live
            .read()
            .map(|g| Arc::clone(&*g))
            .map_err(|_| AuthAdminError::Internal("auth_live lock poisoned".to_string()))?;

        let (is_private, source) = auth.repo_visibility(&prefix);
        let authz = self.authz.load();
        let report = authz
            .inspect_prefix_access(&prefix)
            .map_err(|e| AuthAdminError::BadRequest(format!("invalid prefix '{prefix}': {e}")))?;

        let format_caps =
            |caps: &std::collections::HashSet<naust_auth::OciCapability>| -> Vec<String> {
                let mut out = Vec::new();
                for c in naust_auth::OciCapability::ALL {
                    if caps.contains(&c) {
                        out.push(c.as_str().to_string());
                    }
                }
                out.sort();
                out
            };

        let mut groups_out: Vec<AccessGroupEntry> = report
            .groups
            .iter()
            .filter_map(|(name, caps)| {
                let acts = format_caps(caps);
                if acts.is_empty() {
                    None
                } else {
                    Some(AccessGroupEntry {
                        name: name.clone(),
                        actions: acts,
                    })
                }
            })
            .collect();
        groups_out.sort_by(|a, b| a.name.cmp(&b.name));

        let mut users_out = Vec::new();
        for (uname, caps) in &report.users {
            let acts = format_caps(caps);
            if acts.is_empty() {
                continue;
            }
            let account = auth.users.accounts.iter().find(|u| &u.name == uname);
            let mut via_groups: Vec<String> = account
                .map(|u| {
                    u.groups
                        .iter()
                        .filter(|g| report.groups.contains_key(*g))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            via_groups.sort();
            users_out.push(AccessUserEntry {
                name: uname.clone(),
                enabled: account.is_none_or(|u| u.enabled),
                actions: acts,
                via_groups,
            });
        }
        users_out.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(AccessInspectDto {
            revision: doc.revision,
            prefix,
            public_pull: !is_private,
            visibility_source: source.as_str(),
            groups: groups_out,
            users: users_out,
        })
    }

    pub async fn set_visibility(
        &self,
        actor: &str,
        input: SetVisibilityInput,
        if_match: Option<&str>,
    ) -> Result<(u64, String, bool, VisibilitySource), AuthAdminError> {
        self.set_visibility_sync(actor, input, if_match)
    }

    pub fn set_visibility_sync(
        &self,
        actor: &str,
        input: SetVisibilityInput,
        if_match: Option<&str>,
    ) -> Result<(u64, String, bool, VisibilitySource), AuthAdminError> {
        let prefix = normalize_visibility_prefix(&input.prefix)?;

        let mut doc = self.lock_state()?;
        check_if_match(if_match, doc.revision)?;

        let mut candidate = doc.clone();
        candidate
            .private_name_prefixes
            .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);
        candidate
            .public_name_prefixes
            .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);

        match input.public_pull {
            Some(true) => candidate.public_name_prefixes.push(prefix.clone()),
            Some(false) => candidate.private_name_prefixes.push(prefix.clone()),
            None => {} // Inherit global/parent visibility
        }
        candidate.private_name_prefixes.sort();
        candidate.public_name_prefixes.sort();

        let rev = self.commit_locked(&mut candidate)?;
        *doc = candidate;

        let (is_private, source) = self
            .auth_live
            .read()
            .map(|g| g.repo_visibility(&prefix))
            .unwrap_or((true, VisibilitySource::Inherited));

        tracing::info!(
            event = "admin_rbac_mutation",
            actor,
            action = "set_visibility",
            target = %prefix,
            public_pull = !is_private,
            visibility_source = source.as_str(),
            revision = rev,
            "updated prefix visibility"
        );

        Ok((rev, prefix, !is_private, source))
    }

    /// Returns `true` if `prefix` already has an explicit visibility rule (public or private)
    /// in `auth.managed.toml`. Used by anti-squatting guards on self-service project creation.
    pub fn has_explicit_visibility_override(&self, raw_prefix: &str) -> bool {
        let Ok(prefix) = normalize_visibility_prefix(raw_prefix) else {
            return false;
        };
        let Ok(doc) = self.state.lock() else {
            return false;
        };
        doc.private_name_prefixes
            .iter()
            .chain(doc.public_name_prefixes.iter())
            .any(|p| p.trim().trim_matches('/').to_ascii_lowercase() == prefix)
    }

    /// Returns `true` if `username` exists as an enabled local managed user.
    pub fn has_enabled_user(&self, username: &str) -> bool {
        let Ok(doc) = self.state.lock() else {
            return false;
        };
        doc.users.iter().any(|u| u.name == username && u.enabled)
    }

    /// Fail-closed atomic helper for project creation: sets optional `<project>` visibility
    /// and (for non-admin creators) grants `pull`/`push`/`delete` on `<project>/` in a single
    /// atomic commit BEFORE `projects.managed.toml` is written.
    pub fn apply_project_creation_auth(
        &self,
        actor: &str,
        project: &str,
        public_pull: Option<bool>,
        grant_creator_username: Option<&str>,
    ) -> Result<(), AuthAdminError> {
        let prefix = normalize_visibility_prefix(project)?;
        let mut doc = self.lock_state()?;
        let mut candidate = doc.clone();

        if let Some(is_public) = public_pull {
            candidate
                .private_name_prefixes
                .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);
            candidate
                .public_name_prefixes
                .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);
            if is_public {
                candidate.public_name_prefixes.push(prefix.clone());
            } else {
                candidate.private_name_prefixes.push(prefix.clone());
            }
            candidate.private_name_prefixes.sort();
            candidate.public_name_prefixes.sort();
        }

        if let Some(username) = grant_creator_username {
            let Some(user) = candidate
                .users
                .iter_mut()
                .find(|u| u.name == username && u.enabled)
            else {
                return Err(AuthAdminError::Conflict(format!(
                    "user '{username}' is not an enabled managed user"
                )));
            };
            let grant_prefix = format!("{prefix}/");
            let actions = vec!["pull".to_string(), "push".to_string(), "delete".to_string()];
            if let Some(existing) = user
                .grants
                .iter_mut()
                .find(|g| g.repo_prefix == grant_prefix)
            {
                existing.actions = actions;
            } else {
                user.grants.push(StoredGrant {
                    repo_prefix: grant_prefix,
                    actions,
                });
            }
            user.updated_at = now_rfc3339();
        }

        if public_pull.is_some() || grant_creator_username.is_some() {
            let rev = self.commit_locked(&mut candidate)?;
            *doc = candidate;
            tracing::info!(
                event = "admin_rbac_mutation",
                actor,
                action = "project_creation_auth",
                target = %prefix,
                grant_creator = grant_creator_username.unwrap_or(""),
                revision = rev,
                "applied visibility/creator grant for new project"
            );
        }
        Ok(())
    }

    /// Ghost-permission cleanup on empty project deletion (or rollback on failed project commit):
    /// clears explicit `<project>` visibility override and detaches exact `<project>/` direct
    /// grants from non-admin users in a single atomic commit.
    pub fn cleanup_project_auth_state(
        &self,
        actor: &str,
        project: &str,
    ) -> Result<(), AuthAdminError> {
        let prefix = normalize_visibility_prefix(project)?;
        let grant_prefix = format!("{prefix}/");
        let admin_groups = self.current_admin_groups();

        let mut doc = self.lock_state()?;
        let mut candidate = doc.clone();
        let mut changed = false;

        let before_priv = candidate.private_name_prefixes.len();
        candidate
            .private_name_prefixes
            .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);
        if candidate.private_name_prefixes.len() != before_priv {
            changed = true;
        }

        let before_pub = candidate.public_name_prefixes.len();
        candidate
            .public_name_prefixes
            .retain(|p| p.trim().trim_matches('/').to_ascii_lowercase() != prefix);
        if candidate.public_name_prefixes.len() != before_pub {
            changed = true;
        }

        for user in &mut candidate.users {
            let is_admin_user = user
                .groups
                .iter()
                .any(|g| admin_groups.iter().any(|ag| ag == g));
            if is_admin_user {
                continue;
            }
            let before_grants = user.grants.len();
            user.grants.retain(|g| g.repo_prefix != grant_prefix);
            if user.grants.len() != before_grants {
                user.updated_at = now_rfc3339();
                changed = true;
            }
        }

        if changed {
            let rev = self.commit_locked(&mut candidate)?;
            *doc = candidate;
            tracing::info!(
                event = "admin_rbac_mutation",
                actor,
                action = "cleanup_project_auth",
                target = %prefix,
                revision = rev,
                "cleaned up visibility and direct non-admin grants for deleted project"
            );
        }
        Ok(())
    }
}
