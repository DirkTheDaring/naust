use crate::registry::CanonicalRepoName;

use super::file_schema::FileConfig;
use super::{
    ConfigError, GroupConfig, RobotAccountConfig, RobotsConfig, UserAccountConfig, UsersConfig,
};

pub(super) fn resolve_oidc_config(
    file_cfg: &FileConfig,
) -> Result<naust_auth::oidc::OidcConfig, ConfigError> {
    let enabled = file_cfg.auth.oidc.enabled.unwrap_or(false);
    if !enabled {
        return Ok(naust_auth::oidc::OidcConfig {
            enabled: false,
            issuers: Vec::new(),
        });
    }

    let mut seen_names = std::collections::HashSet::new();
    let mut issuers = Vec::new();
    for raw in &file_cfg.auth.oidc.issuers {
        let name = raw.name.trim().to_string();
        if name.is_empty() {
            return Err(ConfigError::MissingRequired {
                field: "auth.oidc.issuers[].name",
            });
        }
        if !seen_names.insert(name.clone()) {
            return Err(ConfigError::InvalidValue {
                field: "auth.oidc.issuers[].name",
                message: format!("duplicate OIDC issuer name '{name}'"),
            });
        }

        let issuer = raw.issuer.trim().to_string();
        if issuer.is_empty() {
            return Err(ConfigError::MissingRequired {
                field: "auth.oidc.issuers[].issuer",
            });
        }

        let jwks_uri = raw.jwks_uri.trim().to_string();
        if !jwks_uri.starts_with("https://")
            && !jwks_uri.starts_with("http://127.0.0.1")
            && !jwks_uri.starts_with("http://localhost")
        {
            return Err(ConfigError::InvalidValue {
                field: "auth.oidc.issuers[].jwks_uri",
                message: format!(
                    "jwks_uri for issuer '{name}' must use https:// (or loopback http:// for local testing)"
                ),
            });
        }

        let mut rules = Vec::new();
        for rule in &raw.rules {
            let claim = rule.claim.trim().to_string();
            let value = rule.value.trim().to_string();
            if claim.is_empty() || value.is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "auth.oidc.issuers[].rules",
                    message: format!(
                        "OIDC rule for issuer '{name}' requires non-empty claim and value"
                    ),
                });
            }
            let mut grants = Vec::new();
            for g in &rule.grants {
                let pat = crate::rbac::RbacRepoPattern::parse(&g.repo_prefix).map_err(|e| {
                    ConfigError::InvalidValue {
                        field: "auth.oidc.issuers[].rules[].grants[].repo_prefix",
                        message: format!("invalid repo pattern '{}': {e}", g.repo_prefix),
                    }
                })?;
                grants.push(crate::rbac::Grant {
                    repo_pattern: pat,
                    actions: g.actions.clone(),
                });
            }
            if !grants.is_empty() {
                crate::rbac::validate_grants(&grants).map_err(|e| ConfigError::InvalidValue {
                    field: "auth.oidc.issuers[].rules[].grants",
                    message: format!("invalid grant in OIDC issuer '{name}': {e}"),
                })?;
            }
            rules.push(naust_auth::oidc::OidcClaimRule {
                claim,
                value,
                grants,
                allow_catalog: rule.allow_catalog.unwrap_or(false),
            });
        }

        issuers.push(naust_auth::oidc::OidcIssuerConfig {
            name,
            issuer,
            jwks_uri,
            audiences: raw.audiences.clone(),
            rules,
            max_ttl_secs: raw.max_ttl_secs,
            leeway_secs: raw.leeway_secs.unwrap_or(60),
        });
    }

    Ok(naust_auth::oidc::OidcConfig { enabled, issuers })
}

pub fn default_private_name_prefixes() -> Vec<String> {
    ["private", "secret", "protected", "restricted"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

pub(super) fn resolve_users_config(file_cfg: &FileConfig) -> Result<UsersConfig, ConfigError> {
    let groups = file_cfg
        .auth
        .groups
        .iter()
        .map(|g| {
            let mut grants = Vec::with_capacity(g.grants.len());
            for gr in &g.grants {
                let repo_pattern = crate::rbac::RbacRepoPattern::parse(&gr.repo_prefix)
                    .unwrap_or_else(|_| {
                        crate::rbac::RbacRepoPattern::Exact(
                            CanonicalRepoName::parse("invalid-grant").unwrap(),
                        )
                    });
                grants.push(crate::rbac::Grant {
                    repo_pattern,
                    actions: gr
                        .actions
                        .iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                });
            }
            GroupConfig {
                name: g.name.trim().to_string(),
                grants,
            }
        })
        .filter(|g| !g.name.is_empty())
        .collect::<Vec<_>>();

    // Validate group uniqueness + grants when users are enabled.
    let enabled = file_cfg.auth.users.enabled.unwrap_or(false);
    if enabled {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for g in &groups {
            if !seen.insert(g.name.clone()) {
                return Err(ConfigError::InvalidValue {
                    field: "auth.groups",
                    message: format!("contains duplicate name='{}'", g.name),
                });
            }
            if let Some(fg) = file_cfg.auth.groups.iter().find(|fg| fg.name == g.name) {
                for gr in &fg.grants {
                    crate::rbac::RbacRepoPattern::parse(&gr.repo_prefix).map_err(|e| {
                        ConfigError::InvalidValue {
                            field: "auth.groups.grants",
                            message: format!(
                                "invalid grant repo_prefix '{}' in group '{}': {e}",
                                gr.repo_prefix, g.name
                            ),
                        }
                    })?;
                }
            }
            crate::rbac::validate_grants(&g.grants).map_err(|e| ConfigError::InvalidValue {
                field: "auth.groups.grants",
                message: format!("invalid grants in group '{}': {:?}", g.name, e),
            })?;
        }
    }

    let mut accounts = Vec::new();
    for a in &file_cfg.auth.users.accounts {
        let name = a.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let mut grants = Vec::new();
        for g in &a.grants {
            let repo_pattern =
                crate::rbac::RbacRepoPattern::parse(&g.repo_prefix).map_err(|e| {
                    ConfigError::InvalidValue {
                        field: "auth.users.accounts[].grants[].repo_prefix",
                        message: format!(
                            "invalid repo pattern '{}' for user '{}': {e}",
                            g.repo_prefix, name
                        ),
                    }
                })?;
            grants.push(crate::rbac::Grant {
                repo_pattern,
                actions: g
                    .actions
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            });
        }
        if !grants.is_empty() {
            crate::rbac::validate_grants(&grants).map_err(|e| ConfigError::InvalidValue {
                field: "auth.users.accounts[].grants",
                message: format!("invalid grant for user '{name}': {e}"),
            })?;
        }
        accounts.push(UserAccountConfig {
            name,
            secret_hash: naust_auth::SecretString::new(a.secret_hash.trim()),
            enabled: a.enabled.unwrap_or(true),
            groups: a
                .groups
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            grants,
            max_ttl_secs: a.max_ttl_secs,
        });
    }

    let users = UsersConfig {
        enabled,
        groups: groups.clone(),
        accounts,
    };

    if users.enabled {
        for a in &users.accounts {
            if a.secret_hash.expose_secret().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "auth.users.accounts",
                    message: format!("entry '{}' has empty secret_hash", a.name),
                });
            }
            for grp in &a.groups {
                if !groups.iter().any(|g| g.name == *grp) {
                    return Err(ConfigError::InvalidValue {
                        field: "auth.users.accounts",
                        message: format!("account '{}' references unknown group '{}'", a.name, grp),
                    });
                }
            }
        }
    }

    Ok(users)
}

pub(super) fn resolve_robots_config(file_cfg: &FileConfig) -> Result<RobotsConfig, ConfigError> {
    let enabled = file_cfg.auth.robots.enabled.unwrap_or(false);
    let mut accounts = Vec::with_capacity(file_cfg.auth.robots.accounts.len());
    for a in &file_cfg.auth.robots.accounts {
        let name = a.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let expires_at_unix = match a.expires_at.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                let dt = time::OffsetDateTime::parse(
                    raw.trim(),
                    &time::format_description::well_known::Rfc3339,
                )
                .map_err(|_| ConfigError::InvalidValue {
                    field: "auth.robots.accounts.expires_at",
                    message: format!("robot '{name}' has invalid RFC 3339 expires_at '{raw}'"),
                })?;
                let ts = dt.unix_timestamp();
                if ts < 0 {
                    return Err(ConfigError::InvalidValue {
                        field: "auth.robots.accounts.expires_at",
                        message: format!("robot '{name}' has negative expires_at timestamp"),
                    });
                }
                Some(ts as u64)
            }
            _ => None,
        };
        accounts.push(RobotAccountConfig {
            name,
            secret_hash: naust_auth::SecretString::new(a.secret_hash.trim()),
            enabled: a.enabled.unwrap_or(true),
            expires_at_unix,
            grants: a
                .grants
                .iter()
                .map(|g| {
                    let repo_pattern = crate::rbac::RbacRepoPattern::parse(&g.repo_prefix)
                        .unwrap_or_else(|_| {
                            crate::rbac::RbacRepoPattern::Exact(
                                CanonicalRepoName::parse("invalid-grant").unwrap(),
                            )
                        });
                    crate::rbac::Grant {
                        repo_pattern,
                        actions: g
                            .actions
                            .iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect(),
                    }
                })
                .collect(),
            max_ttl_secs: a.max_ttl_secs,
        });
    }
    let robots = RobotsConfig { enabled, accounts };

    if robots.enabled {
        let mut seen = std::collections::HashSet::new();
        for a in &robots.accounts {
            if !seen.insert(a.name.clone()) {
                return Err(ConfigError::InvalidValue {
                    field: "auth.robots.accounts",
                    message: format!("contains duplicate robot account name='{}'", a.name),
                });
            }
            if a.secret_hash.expose_secret().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "auth.robots.accounts",
                    message: format!("entry '{}' has empty secret_hash", a.name),
                });
            }
            if let Some(fa) = file_cfg
                .auth
                .robots
                .accounts
                .iter()
                .find(|fa| fa.name == a.name)
            {
                for gr in &fa.grants {
                    crate::rbac::RbacRepoPattern::parse(&gr.repo_prefix).map_err(|e| {
                        ConfigError::InvalidValue {
                            field: "auth.robots.accounts.grants",
                            message: format!(
                                "invalid grant repo_prefix '{}' for robot '{}': {e}",
                                gr.repo_prefix, a.name
                            ),
                        }
                    })?;
                }
            }
            crate::rbac::validate_grants(&a.grants).map_err(|e| ConfigError::InvalidValue {
                field: "auth.robots.accounts.grants",
                message: format!("invalid grants for robot '{}': {:?}", a.name, e),
            })?;
        }
    }

    Ok(robots)
}
