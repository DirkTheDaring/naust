use crate::rbac::{self, Grant};
use crate::robot_secrets;
use crate::security::{self, TokenSigningKey};
use naust_types::access_pattern::push_repository_allowed;
use naust_types::canonical_name::CanonicalRepoName;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AuthStrategy {
    #[default]
    Token,
    Basic,
    Both,
}

#[derive(Clone, Debug, Default)]
pub struct RobotsConfig {
    pub enabled: bool,
    pub accounts: Vec<RobotAccountConfig>,
}

#[derive(Clone, Debug, Default)]
pub struct UsersConfig {
    pub enabled: bool,
    pub accounts: Vec<UserAccountConfig>,
    pub groups: Vec<GroupConfig>,
}

#[derive(Clone, Debug)]
pub struct UserAccountConfig {
    pub name: String,
    pub secret_hash: crate::SecretString,
    pub enabled: bool,
    pub groups: Vec<String>,
    pub grants: Vec<Grant>,
    pub max_ttl_secs: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct GroupConfig {
    pub name: String,
    pub grants: Vec<Grant>,
}

#[derive(Clone, Debug)]
pub struct RobotAccountConfig {
    pub name: String,
    pub secret_hash: crate::SecretString,
    pub enabled: bool,
    /// Optional UNIX timestamp (seconds) after which this robot credential is rejected.
    /// `None` means unlimited lifetime (never expires unless rotated or deleted).
    pub expires_at_unix: Option<u64>,
    pub grants: Vec<Grant>,
    pub max_ttl_secs: Option<u64>,
}

impl RobotAccountConfig {
    pub fn is_expired_at(&self, now_unix: u64) -> bool {
        self.expires_at_unix.is_some_and(|exp| now_unix >= exp)
    }

    pub fn is_active_at(&self, now_unix: u64) -> bool {
        self.enabled && !self.is_expired_at(now_unix)
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilitySource {
    ExplicitPublic,
    ExplicitPrivate,
    Inherited,
}

impl VisibilitySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ExplicitPublic => "explicit_public",
            Self::ExplicitPrivate => "explicit_private",
            Self::Inherited => "inherited",
        }
    }
}

#[derive(Clone, Debug)]
pub struct AuthConfig {
    pub auth_strategy: AuthStrategy,
    pub anonymous_pull: bool,
    pub catalog_requires_auth: bool,
    pub star_grants_catalog: bool,
    pub push_username: Option<String>,
    pub push_password: Option<crate::SecretString>,
    pub push_actions: Vec<String>,
    pub push_implies_delete: bool,
    pub push_allow_repos: Option<Vec<naust_types::RepositoryAccessPattern>>,
    pub robots: RobotsConfig,
    pub users: UsersConfig,
    pub oidc: crate::oidc::OidcConfig,
    pub token_service: String,
    pub token_signing_keys: Vec<TokenSigningKey>,
    pub token_ttl_secs: u64,
    pub private_name_prefixes: Vec<String>,
    pub public_name_prefixes: Vec<String>,
    pub admin_groups: Vec<String>,
    /// Managed subject (`user:<name>` or `robot:<name>`) -> unix seconds before which
    /// any previously minted Bearer token (`iat < ts`) is rejected immediately.
    pub revoked_before: std::collections::HashMap<String, u64>,
}

impl AuthConfig {
    pub fn auth_configured(&self) -> bool {
        !self.anonymous_pull
            || (self.push_username.is_some() && self.push_password.is_some())
            || (self.robots.enabled && !self.robots.accounts.is_empty())
            || (self.users.enabled && !self.users.accounts.is_empty())
    }

    pub fn is_repo_private_with_prefixes(
        anonymous_pull: bool,
        private_name_prefixes: &[String],
        repo: &str,
    ) -> bool {
        Self::repo_visibility_with_prefixes(anonymous_pull, private_name_prefixes, &[], repo).0
    }

    /// Evaluates `(is_private, VisibilitySource)` using longest path-boundary prefix
    /// matching between `private_name_prefixes` and `public_name_prefixes`.
    /// Equal-length conflicts fail closed to private; unmatched repos fall back to
    /// `!anonymous_pull` (ADR-024).
    pub fn repo_visibility_with_prefixes(
        anonymous_pull: bool,
        private_name_prefixes: &[String],
        public_name_prefixes: &[String],
        repo: &str,
    ) -> (bool, VisibilitySource) {
        let raw = repo.trim_start_matches('/');
        let norm = raw.to_ascii_lowercase();
        let r = norm.strip_prefix("library/").unwrap_or(&norm);
        if r.contains('<') || r.contains('>') || r.contains("%3c") || r.contains("%3e") {
            return (true, VisibilitySource::ExplicitPrivate);
        }

        let longest_priv = private_name_prefixes
            .iter()
            .filter(|p| repo_matches_private_prefix(r, p))
            .map(|p| p.trim().trim_matches('/').len())
            .max()
            .unwrap_or(0);
        let longest_pub = public_name_prefixes
            .iter()
            .filter(|p| repo_matches_private_prefix(r, p))
            .map(|p| p.trim().trim_matches('/').len())
            .max()
            .unwrap_or(0);

        if longest_priv > longest_pub {
            (true, VisibilitySource::ExplicitPrivate)
        } else if longest_pub > longest_priv {
            (false, VisibilitySource::ExplicitPublic)
        } else if longest_priv > 0 {
            // Tie -> fail closed to private.
            (true, VisibilitySource::ExplicitPrivate)
        } else {
            (!anonymous_pull, VisibilitySource::Inherited)
        }
    }

    pub fn repo_visibility(&self, repo: &str) -> (bool, VisibilitySource) {
        Self::repo_visibility_with_prefixes(
            self.anonymous_pull,
            &self.private_name_prefixes,
            &self.public_name_prefixes,
            repo,
        )
    }

    pub fn is_repo_private(&self, repo: &str) -> bool {
        self.repo_visibility(repo).0
    }

    pub fn user_effective_grants(&self, account: &UserAccountConfig) -> Vec<Grant> {
        let mut union_grants: Vec<Grant> = account.grants.clone();
        for group_name in &account.groups {
            if let Some(group) = self.users.groups.iter().find(|g| g.name == *group_name) {
                union_grants.extend(group.grants.clone());
            }
        }
        union_grants
    }

    pub fn user_is_admin(&self, account: &UserAccountConfig) -> bool {
        account.enabled
            && account
                .groups
                .iter()
                .any(|g| self.admin_groups.iter().any(|ag| ag == g))
    }

    /// Returns `true` if the Bearer token's managed subject has been disabled,
    /// deleted, or explicitly revoked (`iat < revoked_before`).
    /// Never blocks external OIDC or legacy `push_username` subjects.
    pub fn is_token_subject_revoked(&self, claims: &security::TokenClaims) -> bool {
        let Some(sub) = claims.sub.as_deref() else {
            return false;
        };
        if let Some(&revoked_at) = self.revoked_before.get(sub)
            && claims.iat.unwrap_or(0) < revoked_at
        {
            return true;
        }
        if let Some(uname) = sub.strip_prefix("user:")
            && self.users.enabled
        {
            match self.users.accounts.iter().find(|a| a.name == uname) {
                Some(acc) if acc.enabled => {}
                _ => return true,
            }
        }
        if let Some(rname) = sub.strip_prefix("robot:")
            && self.robots.enabled
        {
            let now = now_unix_secs();
            match self.robots.accounts.iter().find(|a| a.name == rname) {
                Some(acc) if acc.is_active_at(now) => {}
                _ => return true,
            }
        }
        false
    }

    pub fn catalog_auth_required(&self) -> bool {
        self.catalog_requires_auth
            || !self.anonymous_pull
            || self.push_username.is_some()
            || self.users.enabled
            || self.robots.enabled
    }
}

pub fn repo_matches_private_prefix(repo: &str, prefix: &str) -> bool {
    let prefix = prefix.trim().trim_matches('/').to_ascii_lowercase();
    if prefix.is_empty() {
        return false;
    }
    repo == prefix || repo.starts_with(&format!("{prefix}/"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogAccess {
    Full,
    PublicOnly,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenRejection {
    Unauthorized,
    Denied(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenDecision {
    pub subject: Option<String>,
    pub scopes: Vec<security::TokenScope>,
    pub ttl_secs: u64,
}

pub fn configured_secrets_match(
    user: &str,
    pass: &str,
    expected_user: &str,
    expected_pass: &str,
) -> bool {
    let user_ok = security::constant_time_eq(user, expected_user);
    let pass_ok = security::constant_time_eq(pass, expected_pass);
    user_ok && pass_ok
}

pub fn verify_any_basic_credentials(cfg: &AuthConfig, user: &str, pass: &str) -> bool {
    if cfg.robots.enabled
        && let Some(account) = cfg.robots.accounts.iter().find(|a| a.name == user)
    {
        if !account.is_active_at(now_unix_secs()) {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        return robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret());
    }
    if cfg.users.enabled
        && let Some(account) = cfg.users.accounts.iter().find(|a| a.name == user)
    {
        if !account.enabled {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        return robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret());
    }
    if let (Some(expected_user), Some(expected_pass)) = (
        cfg.push_username.as_deref(),
        cfg.push_password.as_ref().map(|s| s.expose_secret()),
    ) && configured_secrets_match(user, pass, expected_user, expected_pass)
    {
        return true;
    }
    if cfg.robots.enabled || cfg.users.enabled {
        let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
    }
    false
}

pub fn basic_allows_catalog(cfg: &AuthConfig, user: &str, pass: &str) -> bool {
    let requested = [security::TokenScope {
        typ: "registry".to_string(),
        name: "catalog".to_string(),
        actions: vec!["*".to_string()],
    }];

    if cfg.robots.enabled
        && let Some(account) = cfg.robots.accounts.iter().find(|a| a.name == user)
    {
        if !account.is_active_at(now_unix_secs()) {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        if robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret()) {
            return !rbac::grant_scopes_by_prefix_with_options(
                &requested,
                &account.grants,
                cfg.star_grants_catalog,
            )
            .is_empty();
        }
        return false;
    }

    if cfg.users.enabled
        && let Some(account) = cfg.users.accounts.iter().find(|a| a.name == user)
    {
        if !account.enabled {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        if robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret()) {
            let union_grants = cfg.user_effective_grants(account);
            return !rbac::grant_scopes_by_prefix_with_options(
                &requested,
                &union_grants,
                cfg.star_grants_catalog,
            )
            .is_empty();
        }
        return false;
    }

    if let (Some(expected_user), Some(expected_pass)) = (
        cfg.push_username.as_deref(),
        cfg.push_password.as_ref().map(|s| s.expose_secret()),
    ) && configured_secrets_match(user, pass, expected_user, expected_pass)
    {
        return cfg.push_implies_delete
            || cfg
                .push_actions
                .iter()
                .any(|a| a == "*" || a == "pull" || a == "push");
    }

    if cfg.robots.enabled || cfg.users.enabled {
        let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
    }
    false
}

pub fn verify_direct_basic_access(
    cfg: &AuthConfig,
    user: &str,
    pass: &str,
    repo: &CanonicalRepoName,
    action: &str,
) -> bool {
    let authz = crate::authz_engine::CompiledAuthz::compile_or_fail_closed(cfg);
    verify_direct_basic_access_with_authz(cfg, &authz, user, pass, repo, action)
}

pub fn verify_direct_basic_access_with_authz(
    cfg: &AuthConfig,
    authz: &crate::authz_engine::CompiledAuthz,
    user: &str,
    pass: &str,
    repo: &CanonicalRepoName,
    action: &str,
) -> bool {
    let cap = crate::authz_engine::OciCapability::from_exact_action(action);

    // 1. Try Robots (strictly isolated as Principal::ServiceAccount)
    if cfg.robots.enabled
        && let Some(account) = cfg.robots.accounts.iter().find(|a| a.name == user)
    {
        if !account.is_active_at(now_unix_secs()) {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        if robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret()) {
            return cap.is_some_and(|c| authz.check_robot_permission(&account.name, repo, c));
        }
        return false;
    }

    // 2. Try Users (Principal::User + group membership)
    if cfg.users.enabled
        && let Some(account) = cfg.users.accounts.iter().find(|a| a.name == user)
    {
        if !account.enabled {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        if robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret()) {
            return cap.is_some_and(|c| authz.check_user_permission(&account.name, repo, c));
        }
        return false;
    }

    // 3. Fallback to global basic auth
    if let (Some(expected_user), Some(expected_pass)) = (
        cfg.push_username.as_deref(),
        cfg.push_password.as_ref().map(|s| s.expose_secret()),
    ) && configured_secrets_match(user, pass, expected_user, expected_pass)
    {
        let action_norm = action.to_ascii_lowercase();
        let action_allowed = if cfg.push_implies_delete {
            action_norm == "pull" || action_norm == "push" || action_norm == "delete"
        } else {
            cfg.push_actions
                .iter()
                .any(|a| a == "*" || a.eq_ignore_ascii_case(&action_norm))
        };
        if !action_allowed {
            return false;
        }
        if let Some(allowlist) = cfg.push_allow_repos.as_deref() {
            return push_repository_allowed(allowlist, repo);
        }
        return true;
    }

    if cfg.robots.enabled || cfg.users.enabled {
        let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
    }
    false
}

pub fn parse_scopes(raw: &str) -> Vec<security::TokenScope> {
    let mut out = Vec::new();
    for token in raw.split_whitespace() {
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.split(':').collect();
        if parts.len() >= 3 {
            let typ = parts[0].trim().to_ascii_lowercase();
            let name = parts[1].to_string();
            let actions = parts[2]
                .split(',')
                .map(|a| a.trim().to_ascii_lowercase())
                .filter(|a| !a.is_empty())
                .collect::<Vec<_>>();
            let mut unique_actions = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for a in actions {
                if seen.insert(a.clone()) {
                    unique_actions.push(a);
                }
            }
            out.push(security::TokenScope {
                typ,
                name,
                actions: unique_actions,
            });
        } else if parts.len() == 2 {
            let typ = parts[0].trim().to_ascii_lowercase();
            let name = parts[1].to_string();
            out.push(security::TokenScope {
                typ,
                name,
                actions: vec!["pull".to_string()],
            });
        }
    }
    out
}

pub fn sanitize_token_scopes(scopes: &[security::TokenScope]) -> Vec<security::TokenScope> {
    let mut out = Vec::new();
    for s in scopes {
        let typ_lower = s.typ.to_ascii_lowercase();
        if typ_lower != "repository" && typ_lower != "registry" && typ_lower != "repo" {
            continue;
        }
        let canonical_typ = if typ_lower == "repo" {
            "repository".to_string()
        } else {
            typ_lower
        };

        if s.name.trim().is_empty() {
            continue;
        }

        let mut valid_actions = Vec::new();
        for a in &s.actions {
            let a_lower = a.to_ascii_lowercase();
            if a_lower == "pull"
                || a_lower == "push"
                || a_lower == "delete"
                || a_lower == "*"
                || a_lower == "read"
            {
                valid_actions.push(a_lower);
            }
        }

        if valid_actions.is_empty() {
            continue;
        }

        out.push(security::TokenScope {
            typ: canonical_typ,
            name: s.name.clone(),
            actions: valid_actions,
        });
    }
    out
}

pub fn token_scope_requests_repo_action(
    scope: &security::TokenScope,
    action: security::RepoAction,
) -> bool {
    let action_str = action.as_str();
    if scope.typ != "repository" && scope.typ != "repo" {
        return false;
    }
    scope.actions.iter().any(|a| a == action_str || a == "*")
}

pub fn wants_push_from_token_scopes(scopes: &[security::TokenScope]) -> bool {
    scopes
        .iter()
        .any(|s| token_scope_requests_repo_action(s, security::RepoAction::Push))
}

pub fn wants_auth_from_token_scopes(
    cfg: &AuthConfig,
    token_scopes: &[security::TokenScope],
) -> bool {
    let wants_push = wants_push_from_token_scopes(token_scopes);
    let wants_delete = token_scopes
        .iter()
        .any(|s| token_scope_requests_repo_action(s, security::RepoAction::Delete));
    let wants_catalog = token_scopes.iter().any(scope_is_registry_catalog);
    let wants_admin = token_scopes.iter().any(scope_is_registry_admin);
    let wants_private = token_scopes.iter().any(|s| cfg.is_repo_private(&s.name));
    let wants_expansive = token_scopes
        .iter()
        .any(|s| scope_name_is_expansive(&s.name));
    wants_push
        || wants_delete
        || wants_admin
        || wants_private
        || wants_expansive
        || (wants_catalog && cfg.catalog_auth_required())
}

fn scope_name_is_expansive(name: &str) -> bool {
    name.trim().trim_start_matches('/').contains('*')
}

fn scope_is_registry_catalog(scope: &security::TokenScope) -> bool {
    scope.typ == "registry" && (scope.name == "catalog" || scope.name == "*")
}

pub fn scope_is_registry_admin(scope: &security::TokenScope) -> bool {
    scope.typ == "registry" && scope.name == "admin" && scope.actions.iter().any(|a| a == "*")
}

pub fn token_allows_admin(claims: &security::TokenClaims) -> bool {
    claims.scopes.iter().any(scope_is_registry_admin)
}

pub fn basic_allows_admin(cfg: &AuthConfig, user: &str, pass: &str) -> bool {
    if cfg.users.enabled
        && let Some(account) = cfg.users.accounts.iter().find(|a| a.name == user)
    {
        if !cfg.user_is_admin(account) {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return false;
        }
        return robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret());
    }
    if cfg.users.enabled {
        let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
    }
    false
}

fn anonymous_scope_may_be_issued(cfg: &AuthConfig, scope: &security::TokenScope) -> bool {
    if scope_name_is_expansive(&scope.name)
        || scope_is_registry_catalog(scope)
        || scope_is_registry_admin(scope)
    {
        return false;
    }
    let is_repo = scope.typ == "repository" || scope.typ == "repo" || scope.typ == "image";
    !(is_repo && cfg.is_repo_private(&scope.name))
}

pub fn decide_token_scopes_for_request(
    cfg: &AuthConfig,
    token_scopes: &[security::TokenScope],
    basic: Option<(String, String)>,
) -> Result<TokenDecision, TokenRejection> {
    let authz = crate::authz_engine::CompiledAuthz::compile_or_fail_closed(cfg);
    decide_token_scopes_for_request_with_authz(cfg, &authz, token_scopes, basic)
}

pub fn decide_token_scopes_for_request_with_authz(
    cfg: &AuthConfig,
    authz: &crate::authz_engine::CompiledAuthz,
    token_scopes: &[security::TokenScope],
    basic: Option<(String, String)>,
) -> Result<TokenDecision, TokenRejection> {
    let wants_push = wants_push_from_token_scopes(token_scopes);
    let wants_auth = wants_auth_from_token_scopes(cfg, token_scopes);
    let requires_auth = wants_auth || !cfg.anonymous_pull;

    // Only issue an anonymous token when the caller did NOT supply Basic credentials.
    // If Basic credentials ARE supplied (e.g. `helm registry login` / `docker login`
    // with empty scope), we MUST verify them and reject invalid passwords with 401.
    if !requires_auth && basic.is_none() {
        let scopes: Vec<security::TokenScope> = token_scopes
            .iter()
            .filter(|s| anonymous_scope_may_be_issued(cfg, s))
            .cloned()
            .collect();
        if scopes.len() != token_scopes.len() {
            return Err(TokenRejection::Unauthorized);
        }
        return Ok(TokenDecision {
            subject: None,
            scopes,
            ttl_secs: cfg.token_ttl_secs,
        });
    }

    // Helper: when `anonymous_pull = true`, a validly authenticated principal
    // requesting public pull scopes retains public pull access even without an
    // explicit RBAC grant for that public repository.
    let merge_public_pull_scopes = |granted: &mut Vec<security::TokenScope>| {
        if !cfg.anonymous_pull {
            return;
        }
        for req in token_scopes {
            let is_pull_only = req.actions.iter().all(|a| a == "pull");
            if is_pull_only
                && anonymous_scope_may_be_issued(cfg, req)
                && !granted
                    .iter()
                    .any(|g| g.typ == req.typ && g.name == req.name)
            {
                granted.push(req.clone());
            }
        }
    };

    if cfg.robots.enabled
        && let Some((user, pass)) = basic.as_ref()
        && let Some(account) = cfg.robots.accounts.iter().find(|a| a.name == *user)
    {
        let now = now_unix_secs();
        if !account.is_active_at(now) {
            let _ = robot_secrets::verify_robot_secret(pass, robot_secrets::DUMMY_SENTINEL_HASH);
            return Err(TokenRejection::Unauthorized);
        }
        if robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret()) {
            let mut granted = if token_scopes.is_empty() {
                Vec::new()
            } else {
                authz.intersect_robot_scopes(&account.name, token_scopes, cfg.star_grants_catalog)
            };
            merge_public_pull_scopes(&mut granted);
            if !token_scopes.is_empty() && granted.is_empty() {
                return Err(TokenRejection::Denied("action not allowed by robot policy"));
            }

            let granted_wants_push = wants_push_from_token_scopes(&granted);
            if wants_push && !granted_wants_push {
                return Err(TokenRejection::Denied("push not allowed by robot policy"));
            }

            let mut ttl_secs = match account.max_ttl_secs {
                Some(max) if max > 0 => cfg.token_ttl_secs.min(max),
                _ => cfg.token_ttl_secs,
            };
            if let Some(exp) = account.expires_at_unix {
                let remaining = exp.saturating_sub(now);
                if remaining == 0 {
                    return Err(TokenRejection::Unauthorized);
                }
                ttl_secs = ttl_secs.min(remaining);
            }

            return Ok(TokenDecision {
                subject: Some(format!("robot:{}", account.name)),
                scopes: granted,
                ttl_secs,
            });
        }
    }

    if cfg.users.enabled
        && let Some((user, pass)) = basic.as_ref()
        && let Some(account) = cfg.users.accounts.iter().find(|a| a.name == *user)
        && account.enabled
        && robot_secrets::verify_robot_secret(pass, account.secret_hash.expose_secret())
    {
        let non_admin_scopes: Vec<security::TokenScope> = token_scopes
            .iter()
            .filter(|s| !scope_is_registry_admin(s))
            .cloned()
            .collect();
        let wants_admin = token_scopes.iter().any(scope_is_registry_admin);

        let mut granted = if non_admin_scopes.is_empty() {
            Vec::new()
        } else {
            authz.intersect_user_scopes(&account.name, &non_admin_scopes, cfg.star_grants_catalog)
        };
        merge_public_pull_scopes(&mut granted);

        if wants_admin {
            if cfg.user_is_admin(account) {
                granted.push(security::TokenScope {
                    typ: "registry".to_string(),
                    name: "admin".to_string(),
                    actions: vec!["*".to_string()],
                });
            } else if non_admin_scopes.is_empty() {
                return Err(TokenRejection::Denied("admin access required"));
            }
        }

        if !token_scopes.is_empty() && granted.is_empty() {
            return Err(TokenRejection::Denied("action not allowed by user policy"));
        }

        let granted_wants_push = wants_push_from_token_scopes(&granted);
        if wants_push && !granted_wants_push {
            return Err(TokenRejection::Denied("push not allowed by user policy"));
        }

        let ttl_secs = match account.max_ttl_secs {
            Some(max) if max > 0 => cfg.token_ttl_secs.min(max),
            _ => cfg.token_ttl_secs,
        };

        return Ok(TokenDecision {
            subject: Some(format!("user:{}", account.name)),
            scopes: granted,
            ttl_secs,
        });
    }

    // Legacy global push auth
    let Some(expected_user) = cfg.push_username.as_deref() else {
        return Err(TokenRejection::Unauthorized);
    };
    let Some(expected_pass) = cfg.push_password.as_ref().map(|s| s.expose_secret()) else {
        return Err(TokenRejection::Unauthorized);
    };
    let Some((user, pass)) = basic else {
        return Err(TokenRejection::Unauthorized);
    };
    if !configured_secrets_match(&user, &pass, expected_user, expected_pass) {
        return Err(TokenRejection::Unauthorized);
    }

    if token_scopes.is_empty() {
        return Ok(TokenDecision {
            subject: Some(expected_user.to_string()),
            scopes: Vec::new(),
            ttl_secs: cfg.token_ttl_secs,
        });
    }

    let mut granted: Vec<security::TokenScope> = Vec::new();
    for scope in token_scopes {
        if scope.typ == "registry" && (scope.name == "catalog" || scope.name == "*") {
            if cfg.push_implies_delete
                || cfg
                    .push_actions
                    .iter()
                    .any(|a| a == "*" || a == "pull" || a == "push")
            {
                granted.push(scope.clone());
            }
            continue;
        }

        if scope.typ != "repository" {
            continue;
        }

        let Ok(canonical_repo) = CanonicalRepoName::parse(scope.name.trim()) else {
            continue;
        };

        if let Some(allowlist) = cfg.push_allow_repos.as_deref()
            && !push_repository_allowed(allowlist, &canonical_repo)
        {
            return Err(TokenRejection::Denied(
                "push not allowed for requested repository",
            ));
        }

        let mut allowed_actions: Vec<String> = Vec::new();
        for action in &scope.actions {
            let action_norm = action.to_ascii_lowercase();
            let action_allowed = if cfg.push_implies_delete {
                action_norm == "pull" || action_norm == "push" || action_norm == "delete"
            } else {
                cfg.push_actions
                    .iter()
                    .any(|a| a == "*" || a.eq_ignore_ascii_case(&action_norm))
            };
            if action_allowed && !allowed_actions.contains(&action_norm) {
                allowed_actions.push(action_norm);
            }
        }

        if allowed_actions.is_empty() {
            return Err(TokenRejection::Denied("action not allowed by push policy"));
        }

        granted.push(security::TokenScope {
            typ: scope.typ.clone(),
            name: canonical_repo.to_string(),
            actions: allowed_actions,
        });
    }

    Ok(TokenDecision {
        subject: Some(expected_user.to_string()),
        scopes: granted,
        ttl_secs: cfg.token_ttl_secs,
    })
}

pub fn service_param_is_valid(param: Option<&str>, configured: &str) -> bool {
    match param {
        None => true,
        Some(p) => p == configured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_visibility_precedence_and_fail_closed_tie() {
        let privs = vec!["acme".to_string()];
        let pubs = vec!["acme/public".to_string()];

        // Nested public override beats shorter private prefix
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(true, &privs, &pubs, "acme/app"),
            (true, VisibilitySource::ExplicitPrivate)
        );
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(true, &privs, &pubs, "acme/public/tool"),
            (false, VisibilitySource::ExplicitPublic)
        );
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(true, &privs, &pubs, "other/app"),
            (false, VisibilitySource::Inherited)
        );

        // Equal-length conflict fails closed to private
        let tie_priv = vec!["acme".to_string()];
        let tie_pub = vec!["acme".to_string()];
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(true, &tie_priv, &tie_pub, "acme/app"),
            (true, VisibilitySource::ExplicitPrivate)
        );

        // Global anonymous_pull = false with explicit public prefix
        let oss_pub = vec!["oss".to_string()];
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(false, &[], &oss_pub, "oss/image"),
            (false, VisibilitySource::ExplicitPublic)
        );
        assert_eq!(
            AuthConfig::repo_visibility_with_prefixes(false, &[], &oss_pub, "team/image"),
            (true, VisibilitySource::Inherited)
        );
    }

    #[test]
    fn robot_enabled_and_expires_at_enforced_and_ttl_clamped() {
        let now = now_unix_secs();
        let secret = "robot-test-secret";
        let hash = robot_secrets::hash_robot_secret(secret).expect("hash");
        let grant = Grant::try_new("tekton/", vec!["pull".into(), "push".into()]).unwrap();
        let requested = [security::TokenScope {
            typ: "repository".to_string(),
            name: "tekton/tekton-pipelines".to_string(),
            actions: vec!["pull".to_string(), "push".to_string()],
        }];

        let mut cfg = AuthConfig {
            auth_strategy: AuthStrategy::Both,
            anonymous_pull: false,
            catalog_requires_auth: true,
            star_grants_catalog: false,
            push_username: None,
            push_password: None,
            push_actions: vec![],
            push_implies_delete: false,
            push_allow_repos: None,
            robots: RobotsConfig {
                enabled: true,
                accounts: vec![
                    RobotAccountConfig {
                        name: "unlimited".to_string(),
                        secret_hash: crate::SecretString::new(hash.as_str()),
                        enabled: true,
                        expires_at_unix: None,
                        grants: vec![grant.clone()],
                        max_ttl_secs: None,
                    },
                    RobotAccountConfig {
                        name: "expiring".to_string(),
                        secret_hash: crate::SecretString::new(hash.as_str()),
                        enabled: true,
                        expires_at_unix: Some(now + 45),
                        grants: vec![grant.clone()],
                        max_ttl_secs: None,
                    },
                    RobotAccountConfig {
                        name: "expired".to_string(),
                        secret_hash: crate::SecretString::new(hash.as_str()),
                        enabled: true,
                        expires_at_unix: Some(now.saturating_sub(5)),
                        grants: vec![grant.clone()],
                        max_ttl_secs: None,
                    },
                    RobotAccountConfig {
                        name: "disabled".to_string(),
                        secret_hash: crate::SecretString::new(hash.as_str()),
                        enabled: false,
                        expires_at_unix: None,
                        grants: vec![grant],
                        max_ttl_secs: None,
                    },
                ],
            },
            users: UsersConfig::default(),
            oidc: crate::oidc::OidcConfig::default(),
            token_service: "naust".to_string(),
            token_signing_keys: vec![],
            token_ttl_secs: 600,
            private_name_prefixes: vec![],
            public_name_prefixes: vec![],
            admin_groups: vec![],
            revoked_before: std::collections::HashMap::new(),
        };

        // Unlimited robot succeeds with server default TTL.
        let dec = decide_token_scopes_for_request(
            &cfg,
            &requested,
            Some(("unlimited".into(), secret.into())),
        )
        .expect("unlimited robot allowed");
        assert_eq!(dec.ttl_secs, 600);

        // Expiring robot succeeds with Bearer TTL clamped to remaining lifetime.
        let dec_exp = decide_token_scopes_for_request(
            &cfg,
            &requested,
            Some(("expiring".into(), secret.into())),
        )
        .expect("expiring robot allowed");
        assert!(dec_exp.ttl_secs <= 45 && dec_exp.ttl_secs > 0);

        // Expired and disabled robots are rejected on /token, Basic Auth, and active JWTs.
        assert_eq!(
            decide_token_scopes_for_request(
                &cfg,
                &requested,
                Some(("expired".into(), secret.into())),
            ),
            Err(TokenRejection::Unauthorized)
        );
        assert_eq!(
            decide_token_scopes_for_request(
                &cfg,
                &requested,
                Some(("disabled".into(), secret.into())),
            ),
            Err(TokenRejection::Unauthorized)
        );
        assert!(!verify_any_basic_credentials(&cfg, "expired", secret));
        assert!(!verify_any_basic_credentials(&cfg, "disabled", secret));

        let claims_for = |sub: &str| security::TokenClaims {
            iss: Some("naust".into()),
            aud: Some("naust".into()),
            sub: Some(sub.into()),
            iat: Some(now),
            exp: now + 600,
            jti: None,
            kid: None,
            scopes: vec![],
        };
        assert!(!cfg.is_token_subject_revoked(&claims_for("robot:unlimited")));
        assert!(cfg.is_token_subject_revoked(&claims_for("robot:expired")));
        assert!(cfg.is_token_subject_revoked(&claims_for("robot:disabled")));

        // Clearing expires_at_unix back to None restores unlimited access.
        cfg.robots.accounts[2].expires_at_unix = None;
        assert!(verify_any_basic_credentials(&cfg, "expired", secret));
    }

    #[test]
    fn basic_creds_on_token_endpoint_are_verified_even_when_anonymous_pull_enabled() {
        let secret = "valid-robot-secret";
        let hash = robot_secrets::hash_robot_secret(secret).expect("hash");
        let grant = Grant::try_new("knative/", vec!["pull".into(), "push".into()]).unwrap();

        let cfg = AuthConfig {
            auth_strategy: AuthStrategy::Both,
            anonymous_pull: true,
            catalog_requires_auth: false,
            star_grants_catalog: false,
            push_username: None,
            push_password: None,
            push_actions: vec![],
            push_implies_delete: false,
            push_allow_repos: None,
            robots: RobotsConfig {
                enabled: true,
                accounts: vec![RobotAccountConfig {
                    name: "knative".to_string(),
                    secret_hash: crate::SecretString::new(hash.as_str()),
                    enabled: true,
                    expires_at_unix: None,
                    grants: vec![grant],
                    max_ttl_secs: None,
                }],
            },
            users: UsersConfig::default(),
            oidc: crate::oidc::OidcConfig::default(),
            token_service: "naust".to_string(),
            token_signing_keys: vec![],
            token_ttl_secs: 600,
            private_name_prefixes: vec!["private".to_string()],
            public_name_prefixes: vec![],
            admin_groups: vec![],
            revoked_before: std::collections::HashMap::new(),
        };

        // 1. Login probe (empty scopes) with WRONG password MUST return Unauthorized (401),
        //    never silently mint an anonymous token!
        assert_eq!(
            decide_token_scopes_for_request(
                &cfg,
                &[],
                Some(("knative".into(), "wrong-password".into())),
            ),
            Err(TokenRejection::Unauthorized)
        );

        // 2. Login probe (empty scopes) with VALID password returns authenticated subject.
        let login_ok =
            decide_token_scopes_for_request(&cfg, &[], Some(("knative".into(), secret.into())))
                .expect("valid login must succeed");
        assert_eq!(login_ok.subject.as_deref(), Some("robot:knative"));
        assert!(login_ok.scopes.is_empty());

        // 3. Authenticated robot pulling a public repo outside its grants still succeeds.
        let public_pull = [security::TokenScope {
            typ: "repository".to_string(),
            name: "library/alpine".to_string(),
            actions: vec!["pull".to_string()],
        }];
        let pub_ok = decide_token_scopes_for_request(
            &cfg,
            &public_pull,
            Some(("knative".into(), secret.into())),
        )
        .expect("authenticated robot can pull public repo");
        assert_eq!(pub_ok.subject.as_deref(), Some("robot:knative"));
        assert_eq!(pub_ok.scopes, public_pull);

        // 4. Anonymous caller (no Basic header) pulling public repo still gets anonymous token.
        let anon_ok = decide_token_scopes_for_request(&cfg, &public_pull, None)
            .expect("anonymous public pull allowed");
        assert_eq!(anon_ok.subject, None);
        assert_eq!(anon_ok.scopes, public_pull);
    }
}
