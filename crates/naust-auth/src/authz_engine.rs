//! Authorization engine adapter powered by `tenant-authz` v0.2.0.
//!
//! Translates Naust's [`AuthConfig`] (users, groups, robots, public/private
//! prefix visibility) into immutable, validated [`AuthorizationPolicy`] snapshots
//! backed by [`PathSegmentMatcher`] and hot-swapped via [`AuthzStore`].
//!
//! Preserves all Naust security invariants (ADR-014, ADR-024):
//! - Segment-delimited matching (`*`, `org/`, `org/app` — never sibling leaks)
//! - Strict isolation between `Principal::ServiceAccount` (robots) and
//!   `Principal::User` / groups on name collision
//! - Dual-pattern (`p` + `p/`) compilation for `public_name_prefixes` /
//!   `private_name_prefixes` with `library/` normalization and fail-closed tie-break
//! - Dual-probe `inspect_prefix_access` capturing both `Exact` and `Namespace` grants

use crate::policy::AuthConfig;
use crate::rbac::{Grant, RbacRepoPattern};
use crate::security::TokenScope;
use naust_types::canonical_name::CanonicalRepoName;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use tenant_authz::authz::{
    AuthorizationPolicy, CapabilityKey, EffectiveAccessReport, GroupDefinition, MemberRule,
    PathSegmentMatcher, PolicyValidationError, PublicAccessPolicy, TenantPolicy,
};
use tenant_authz::error::SecurityError;
use tenant_authz::identity::{Principal, SystemRole};

/// Strongly-typed OCI repository capabilities for `tenant-authz`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OciCapability {
    Pull,
    Push,
    Delete,
}

impl OciCapability {
    pub const ALL: [OciCapability; 3] = [
        OciCapability::Pull,
        OciCapability::Push,
        OciCapability::Delete,
    ];

    pub fn from_action_str(raw: &str) -> Vec<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "*" => Self::ALL.to_vec(),
            "pull" => vec![Self::Pull],
            "push" => vec![Self::Push],
            "delete" => vec![Self::Delete],
            _ => Vec::new(),
        }
    }

    pub fn from_exact_action(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pull" => Some(Self::Pull),
            "push" => Some(Self::Push),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::Delete => "delete",
        }
    }
}

impl CapabilityKey for OciCapability {
    fn as_str(&self) -> &str {
        OciCapability::as_str(*self)
    }
}

/// Normalizes a repository name for visibility checks (strips leading `/`,
/// lowercases, strips leading `library/`, and fails closed on angle-bracket
/// injection smells per ADR-014/ADR-024).
fn normalize_visibility_repo(repo: &str) -> Option<String> {
    let norm = repo.trim_start_matches('/').to_ascii_lowercase();
    let stripped = norm.strip_prefix("library/").unwrap_or(&norm);
    if stripped.is_empty()
        || stripped.contains('<')
        || stripped.contains('>')
        || stripped.contains("%3c")
        || stripped.contains("%3e")
    {
        return None;
    }
    Some(stripped.to_string())
}

fn expand_grant_caps(actions: &[String]) -> Vec<OciCapability> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for a in actions {
        for cap in OciCapability::from_action_str(a) {
            if seen.insert(cap) {
                out.push(cap);
            }
        }
    }
    out
}

fn grant_has_star(grants: &[Grant]) -> bool {
    grants
        .iter()
        .any(|g| matches!(g.repo_pattern, RbacRepoPattern::All) && !g.actions.is_empty())
}

fn grant_pattern_str(pattern: &RbacRepoPattern) -> String {
    pattern.to_string()
}

fn add_prefix_dual_patterns(prefixes: &[String], out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    for raw in prefixes {
        let norm = raw.trim().trim_matches('/').to_ascii_lowercase();
        let stripped = norm.strip_prefix("library/").unwrap_or(&norm);
        if stripped.is_empty() {
            continue;
        }
        // Only emit patterns accepted by PathSegmentMatcher (valid canonical repo segments).
        if CanonicalRepoName::parse(stripped).is_err() {
            continue;
        }
        let exact = stripped.to_string();
        let ns = format!("{stripped}/");
        if seen.insert(exact.clone()) {
            out.push(exact);
        }
        if seen.insert(ns.clone()) {
            out.push(ns);
        }
    }
}

/// Compiled, immutable authorization snapshot derived from [`AuthConfig`].
pub struct CompiledAuthz {
    /// Policy including `PublicAccessPolicy` (used for anonymous pulls, catalog
    /// filtering, and Admin UI `who_can_access` introspection).
    public_policy: AuthorizationPolicy<OciCapability>,
    /// Policy WITHOUT `PublicAccessPolicy` (used for strict authenticated user &
    /// robot grant evaluation in Basic Auth and `/token` scope downscoping).
    strict_policy: AuthorizationPolicy<OciCapability>,
    /// Users (enabled) holding a `*` grant directly or via a group (for `star_grants_catalog`).
    star_users: HashSet<String>,
    /// Robots holding a `*` grant (for `star_grants_catalog`).
    star_robots: HashSet<String>,
}

impl std::fmt::Debug for CompiledAuthz {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledAuthz")
            .field("star_users", &self.star_users.len())
            .field("star_robots", &self.star_robots.len())
            .finish()
    }
}

impl CompiledAuthz {
    /// Compiles an [`AuthConfig`] into validated `tenant-authz` policies.
    pub fn compile(cfg: &AuthConfig) -> Result<Self, PolicyValidationError> {
        let matcher = Arc::new(PathSegmentMatcher);

        // Build GroupDefinitions populated with enabled user members.
        let mut group_members: HashMap<String, Vec<String>> = HashMap::new();
        for g in &cfg.users.groups {
            group_members.entry(g.name.clone()).or_default();
        }
        if cfg.users.enabled {
            for u in &cfg.users.accounts {
                if !u.enabled {
                    continue;
                }
                for gname in &u.groups {
                    if let Some(members) = group_members.get_mut(gname)
                        && !members.contains(&u.name)
                    {
                        members.push(u.name.clone());
                    }
                }
            }
        }
        let group_defs: Vec<GroupDefinition> = group_members
            .into_iter()
            .filter(|(name, _)| !name.trim().is_empty())
            .map(|(name, users)| GroupDefinition { name, users })
            .collect();

        // Track `*` grant holders for `star_grants_catalog`.
        let star_groups: HashSet<&str> = cfg
            .users
            .groups
            .iter()
            .filter(|g| grant_has_star(&g.grants))
            .map(|g| g.name.as_str())
            .collect();
        let mut star_users = HashSet::new();
        if cfg.users.enabled {
            for u in &cfg.users.accounts {
                if !u.enabled {
                    continue;
                }
                if grant_has_star(&u.grants)
                    || u.groups.iter().any(|g| star_groups.contains(g.as_str()))
                {
                    star_users.insert(u.name.clone());
                }
            }
        }
        let mut star_robots = HashSet::new();
        if cfg.robots.enabled {
            for r in &cfg.robots.accounts {
                if !r.enabled {
                    continue;
                }
                if grant_has_star(&r.grants) {
                    star_robots.insert(r.name.clone());
                }
            }
        }

        // Collect all member rules (groups, enabled users, enabled robots).
        let mut rules: Vec<MemberRule<OciCapability>> = Vec::new();

        for g in &cfg.users.groups {
            if g.name.trim().is_empty() {
                continue;
            }
            for grant in &g.grants {
                let caps = expand_grant_caps(&grant.actions);
                if caps.is_empty() {
                    continue;
                }
                rules.push(
                    MemberRule::group_grants(g.name.clone(), caps)
                        .with_resource_allow([grant_pattern_str(&grant.repo_pattern)]),
                );
            }
        }

        if cfg.users.enabled {
            for u in &cfg.users.accounts {
                if !u.enabled || u.name.trim().is_empty() {
                    continue;
                }
                for grant in &u.grants {
                    let caps = expand_grant_caps(&grant.actions);
                    if caps.is_empty() {
                        continue;
                    }
                    rules.push(
                        MemberRule::user_grants(u.name.clone(), caps)
                            .with_resource_allow([grant_pattern_str(&grant.repo_pattern)]),
                    );
                }
            }
        }

        if cfg.robots.enabled {
            for r in &cfg.robots.accounts {
                if !r.enabled || r.name.trim().is_empty() {
                    continue;
                }
                for grant in &r.grants {
                    let caps = expand_grant_caps(&grant.actions);
                    if caps.is_empty() {
                        continue;
                    }
                    rules.push(
                        MemberRule::service_account_grants(r.name.clone(), caps)
                            .with_resource_allow([grant_pattern_str(&grant.repo_pattern)]),
                    );
                }
            }
        }

        // Build PublicAccessPolicy with dual exact + namespace patterns.
        let mut public_patterns = Vec::new();
        let mut private_patterns = Vec::new();
        add_prefix_dual_patterns(&cfg.public_name_prefixes, &mut public_patterns);
        add_prefix_dual_patterns(&cfg.private_name_prefixes, &mut private_patterns);

        let public_access = PublicAccessPolicy::new()
            .with_default_public(cfg.anonymous_pull)
            .with_public_capabilities([OciCapability::Pull])
            .with_public_patterns(public_patterns)
            .with_private_patterns(private_patterns);

        let public_tenant = TenantPolicy::new("default")
            .with_members(rules.clone())
            .with_public_access(public_access);
        let strict_tenant = TenantPolicy::new("default").with_members(rules);

        let public_policy = AuthorizationPolicy::builder(OciCapability::ALL)
            .with_resource_matcher(matcher.clone())
            .with_groups(group_defs.clone())
            .with_default_tenant(public_tenant)
            .build()?;

        let strict_policy = AuthorizationPolicy::builder(OciCapability::ALL)
            .with_resource_matcher(matcher)
            .with_groups(group_defs)
            .with_default_tenant(strict_tenant)
            .build()?;

        Ok(Self {
            public_policy,
            strict_policy,
            star_users,
            star_robots,
        })
    }

    /// Compiles `cfg`, falling back to a fail-closed empty policy if an invalid
    /// pattern is encountered (should never happen on validated `AuthConfig`).
    pub fn compile_or_fail_closed(cfg: &AuthConfig) -> Self {
        Self::compile(cfg).unwrap_or_else(|_| {
            let empty_pub = AuthorizationPolicy::builder(OciCapability::ALL)
                .with_resource_matcher(Arc::new(PathSegmentMatcher))
                .with_default_tenant(TenantPolicy::new("default"))
                .build()
                .expect("empty fail-closed policy must build");
            let empty_strict = AuthorizationPolicy::builder(OciCapability::ALL)
                .with_resource_matcher(Arc::new(PathSegmentMatcher))
                .with_default_tenant(TenantPolicy::new("default"))
                .build()
                .expect("empty fail-closed policy must build");
            Self {
                public_policy: empty_pub,
                strict_policy: empty_strict,
                star_users: HashSet::new(),
                star_robots: HashSet::new(),
            }
        })
    }

    /// Returns `true` if `repo` allows anonymous pull under `PublicAccessPolicy`.
    pub fn is_public_pull(&self, repo: &str) -> bool {
        let Some(norm) = normalize_visibility_repo(repo) else {
            return false;
        };
        self.public_policy
            .check_permission_default(Principal::Anonymous, &norm, &OciCapability::Pull)
            .is_ok()
    }

    /// Filters a list of repository names to those visible to anonymous callers.
    pub fn filter_public_repos(&self, repos: Vec<String>) -> Vec<String> {
        repos
            .into_iter()
            .filter(|name| self.is_public_pull(name))
            .collect()
    }

    /// Checks whether an enabled user's explicit/group grants allow `action` on `repo`.
    pub fn check_user_permission(
        &self,
        username: &str,
        repo: &CanonicalRepoName,
        action: OciCapability,
    ) -> bool {
        self.strict_policy
            .check_permission_default(
                Principal::user(username, SystemRole::User),
                repo.as_str(),
                &action,
            )
            .is_ok()
    }

    /// Checks whether a robot/service account's explicit grants allow `action` on `repo`.
    pub fn check_robot_permission(
        &self,
        robot_name: &str,
        repo: &CanonicalRepoName,
        action: OciCapability,
    ) -> bool {
        self.strict_policy
            .check_permission_default(
                Principal::service_account(robot_name),
                repo.as_str(),
                &action,
            )
            .is_ok()
    }

    /// Computes `granted ⊆ requested ∩ policy` for an enabled user.
    pub fn intersect_user_scopes(
        &self,
        username: &str,
        scopes: &[TokenScope],
        star_grants_catalog: bool,
    ) -> Vec<TokenScope> {
        let has_star = self.star_users.contains(username);
        self.intersect_principal_scopes(
            Principal::user(username, SystemRole::User),
            has_star,
            scopes,
            star_grants_catalog,
        )
    }

    /// Computes `granted ⊆ requested ∩ policy` for a robot/service account.
    pub fn intersect_robot_scopes(
        &self,
        robot_name: &str,
        scopes: &[TokenScope],
        star_grants_catalog: bool,
    ) -> Vec<TokenScope> {
        let has_star = self.star_robots.contains(robot_name);
        self.intersect_principal_scopes(
            Principal::service_account(robot_name),
            has_star,
            scopes,
            star_grants_catalog,
        )
    }

    fn intersect_principal_scopes(
        &self,
        principal: Principal<'_>,
        has_star: bool,
        scopes: &[TokenScope],
        star_grants_catalog: bool,
    ) -> Vec<TokenScope> {
        let mut out = Vec::new();
        for scope in scopes {
            if scope.typ == "registry" && scope.name == "catalog" {
                if star_grants_catalog && has_star {
                    let allowed: Vec<String> = scope
                        .actions
                        .iter()
                        .filter(|a| a.as_str() == "*")
                        .cloned()
                        .collect();
                    if !allowed.is_empty() {
                        out.push(TokenScope {
                            typ: scope.typ.clone(),
                            name: scope.name.clone(),
                            actions: allowed,
                        });
                    }
                }
                continue;
            }
            if scope.typ != "repository" {
                continue;
            }
            // Reject non-canonical / wildcard repo names in requested scopes (ADR-014/ADR-024).
            let Ok(canonical) = CanonicalRepoName::parse(&scope.name) else {
                continue;
            };
            let requested_caps: HashSet<OciCapability> = scope
                .actions
                .iter()
                .flat_map(|a| OciCapability::from_action_str(a))
                .collect();
            if requested_caps.is_empty() {
                continue;
            }

            let granted = self
                .strict_policy
                .intersect_capabilities_default(principal, &[(canonical.as_str(), requested_caps)]);
            if let Some((_, caps)) = granted.into_iter().next() {
                // Preserve deterministic action ordering (pull, push, delete).
                let mut actions = Vec::new();
                for cap in OciCapability::ALL {
                    if caps.contains(&cap) {
                        actions.push(cap.as_str().to_string());
                    }
                }
                if !actions.is_empty() {
                    out.push(TokenScope {
                        typ: "repository".to_string(),
                        name: canonical.as_str().to_string(),
                        actions,
                    });
                }
            }
        }
        out
    }

    /// Reverse-lookup introspection for `GET /_admin/access?prefix=...`.
    ///
    /// Uses `strict_policy` so `PublicAccessPolicy` never inflates explicit user/group
    /// grants, and runs a dual probe for non-trailing-`/` prefixes so both
    /// `Exact("acme/app")` and `Namespace("acme/app/")` grants are reported accurately.
    pub fn inspect_prefix_access(
        &self,
        raw_prefix: &str,
    ) -> Result<EffectiveAccessReport<OciCapability>, SecurityError> {
        let trimmed = raw_prefix.trim();
        let mut merged = if trimmed == "*" {
            self.strict_policy.who_can_access_default("_/_")?
        } else if let Some(base) = trimmed.strip_suffix('/') {
            let probe = format!("{base}/_");
            self.strict_policy.who_can_access_default(&probe)?
        } else {
            // Non-trailing-`/` query (e.g. "acme" or "acme/app"): union exact + namespace probes.
            let mut exact_report = self.strict_policy.who_can_access_default(trimmed)?;
            let ns_probe = format!("{trimmed}/_");
            let ns_report = self.strict_policy.who_can_access_default(&ns_probe)?;
            for (u, caps) in ns_report.users {
                exact_report.users.entry(u).or_default().extend(caps);
            }
            for (g, caps) in ns_report.groups {
                exact_report.groups.entry(g).or_default().extend(caps);
            }
            for (sa, caps) in ns_report.service_accounts {
                exact_report
                    .service_accounts
                    .entry(sa)
                    .or_default()
                    .extend(caps);
            }
            exact_report
        };

        let public_pull = if trimmed == "*" {
            self.is_public_pull("_/_")
        } else {
            self.is_public_pull(trimmed.trim_end_matches('/'))
        };
        merged.public_access = public_pull;
        merged.public_capabilities = if public_pull {
            HashSet::from([OciCapability::Pull])
        } else {
            HashSet::new()
        };
        Ok(merged)
    }
}

/// Thread-safe, lock-free-snapshot store holding the live [`CompiledAuthz`].
#[derive(Clone, Debug)]
pub struct AuthzStore {
    inner: Arc<RwLock<Arc<CompiledAuthz>>>,
}

impl AuthzStore {
    pub fn new(compiled: CompiledAuthz) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Arc::new(compiled))),
        }
    }

    pub fn from_config(cfg: &AuthConfig) -> Self {
        Self::new(CompiledAuthz::compile_or_fail_closed(cfg))
    }

    pub fn load(&self) -> Arc<CompiledAuthz> {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn replace(&self, next: CompiledAuthz) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = Arc::new(next);
    }

    pub fn replace_from_config(&self, cfg: &AuthConfig) {
        self.replace(CompiledAuthz::compile_or_fail_closed(cfg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{
        GroupConfig, RobotAccountConfig, RobotsConfig, UserAccountConfig, UsersConfig,
    };

    fn test_auth_config() -> AuthConfig {
        AuthConfig {
            auth_strategy: crate::policy::AuthStrategy::Token,
            anonymous_pull: true,
            catalog_requires_auth: false,
            star_grants_catalog: true,
            push_username: None,
            push_password: None,
            push_actions: vec!["pull".into(), "push".into()],
            push_implies_delete: false,
            push_allow_repos: None,
            oidc: crate::oidc::OidcConfig::default(),
            token_service: "naust".to_string(),
            token_signing_keys: Vec::new(),
            token_ttl_secs: 600,
            private_name_prefixes: vec!["private".to_string(), "acme/secret".to_string()],
            public_name_prefixes: vec!["private/public-sub".to_string()],
            admin_groups: vec!["admins".to_string()],
            revoked_before: HashMap::new(),
            users: UsersConfig {
                enabled: true,
                groups: vec![GroupConfig {
                    name: "devs".to_string(),
                    grants: vec![
                        Grant::try_new("acme/", vec!["pull".into(), "push".into()]).unwrap(),
                    ],
                }],
                accounts: vec![
                    UserAccountConfig {
                        name: "alice".to_string(),
                        secret_hash: crate::SecretString::new(""),
                        enabled: true,
                        groups: vec!["devs".to_string()],
                        grants: vec![Grant::try_new("acme/app", vec!["delete".into()]).unwrap()],
                        max_ttl_secs: None,
                    },
                    UserAccountConfig {
                        name: "disabled-bob".to_string(),
                        secret_hash: crate::SecretString::new(""),
                        enabled: false,
                        groups: vec!["devs".to_string()],
                        grants: vec![Grant::try_new("*", vec!["*".into()]).unwrap()],
                        max_ttl_secs: None,
                    },
                    UserAccountConfig {
                        name: "ci".to_string(),
                        secret_hash: crate::SecretString::new(""),
                        enabled: true,
                        groups: vec![],
                        grants: vec![Grant::try_new("*", vec!["*".into()]).unwrap()],
                        max_ttl_secs: None,
                    },
                ],
            },
            robots: RobotsConfig {
                enabled: true,
                accounts: vec![RobotAccountConfig {
                    name: "ci".to_string(), // intentional collision with human user "ci"
                    secret_hash: crate::SecretString::new(""),
                    enabled: true,
                    expires_at_unix: None,
                    grants: vec![Grant::try_new("builds/", vec!["push".into()]).unwrap()],
                    max_ttl_secs: None,
                }],
            },
        }
    }

    #[test]
    fn public_visibility_dual_patterns_and_library_normalization() {
        let authz = CompiledAuthz::compile(&test_auth_config()).unwrap();

        assert!(authz.is_public_pull("library/alpine"));
        assert!(authz.is_public_pull("public/app"));
        assert!(!authz.is_public_pull("private"));
        assert!(!authz.is_public_pull("private/app"));
        assert!(!authz.is_public_pull("library/private/app"));
        assert!(authz.is_public_pull("private/public-sub/img"));
        assert!(!authz.is_public_pull("acme/secret"));
        assert!(!authz.is_public_pull("acme/secret/db"));
        assert!(authz.is_public_pull("acme/secret-sibling/img"));
        // Angle-bracket injection smells fail closed to private.
        assert!(!authz.is_public_pull("public/<script>"));

        // Equal-length conflict between public_name_prefixes and private_name_prefixes
        // must fail closed to private.
        let mut tie_cfg = test_auth_config();
        tie_cfg.public_name_prefixes.push("tie-org".to_string());
        tie_cfg.private_name_prefixes.push("tie-org".to_string());
        let tie_authz = CompiledAuthz::compile(&tie_cfg).unwrap();
        assert!(!tie_authz.is_public_pull("tie-org"));
        assert!(!tie_authz.is_public_pull("tie-org/app"));
    }

    #[test]
    fn robot_vs_user_isolation_and_disabled_user_exclusion() {
        let authz = CompiledAuthz::compile(&test_auth_config()).unwrap();
        let acme_app = CanonicalRepoName::parse("acme/app").unwrap();
        let acme_sibling = CanonicalRepoName::parse("acme-secret/app").unwrap();
        let builds_img = CanonicalRepoName::parse("builds/img").unwrap();

        // Alice inherits group devs (pull/push on acme/) + direct delete on acme/app
        assert!(authz.check_user_permission("alice", &acme_app, OciCapability::Pull));
        assert!(authz.check_user_permission("alice", &acme_app, OciCapability::Push));
        assert!(authz.check_user_permission("alice", &acme_app, OciCapability::Delete));
        // Segment boundary: acme/ must NOT match acme-secret/app
        assert!(!authz.check_user_permission("alice", &acme_sibling, OciCapability::Pull));

        // Disabled user gets zero access even with `*` grant
        assert!(!authz.check_user_permission("disabled-bob", &acme_app, OciCapability::Pull));

        // ServiceAccount "ci" is strictly isolated from User "ci" (who has `*` grant!)
        assert!(authz.check_robot_permission("ci", &builds_img, OciCapability::Push));
        assert!(!authz.check_robot_permission("ci", &acme_app, OciCapability::Pull));
        assert!(authz.check_user_permission("ci", &acme_app, OciCapability::Delete));
    }

    #[test]
    fn intersect_scopes_and_dual_probe_inspect_access() {
        let authz = CompiledAuthz::compile(&test_auth_config()).unwrap();

        let scopes = vec![
            TokenScope {
                typ: "repository".into(),
                name: "acme/app".into(),
                actions: vec!["pull".into(), "push".into(), "delete".into()],
            },
            TokenScope {
                typ: "repository".into(),
                name: "other/app".into(),
                actions: vec!["pull".into()],
            },
        ];
        let granted = authz.intersect_user_scopes("alice", &scopes, true);
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].name, "acme/app");
        assert_eq!(granted[0].actions, vec!["pull", "push", "delete"]);

        // Dual probe on "acme/app" captures BOTH Exact("acme/app") delete AND Namespace("acme/") pull/push!
        let report = authz.inspect_prefix_access("acme/app").unwrap();
        let alice_caps = report.users.get("alice").unwrap();
        assert!(alice_caps.contains(&OciCapability::Pull));
        assert!(alice_caps.contains(&OciCapability::Push));
        assert!(alice_caps.contains(&OciCapability::Delete));
        assert!(report.groups.contains_key("devs"));
    }

    #[test]
    fn authz_store_swaps_atomically() {
        let cfg = test_auth_config();
        let store = AuthzStore::from_config(&cfg);
        assert!(store.load().is_public_pull("public/app"));

        let mut next = cfg;
        next.anonymous_pull = false;
        store.replace_from_config(&next);
        assert!(!store.load().is_public_pull("public/app"));
    }
}
