use crate::registry::CanonicalRepoName;

use super::file_schema::FileConfig;
use super::{
    ConfigError, GroupConfig, RobotAccountConfig, RobotsConfig, UserAccountConfig, UsersConfig,
};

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

    let users = UsersConfig {
        enabled,
        groups: groups.clone(),
        accounts: file_cfg
            .auth
            .users
            .accounts
            .iter()
            .map(|a| UserAccountConfig {
                name: a.name.trim().to_string(),
                secret_hash: a.secret_hash.trim().to_string(),
                groups: a
                    .groups
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                max_ttl_secs: a.max_ttl_secs,
            })
            .filter(|a| !a.name.is_empty())
            .collect(),
    };

    if users.enabled {
        for a in &users.accounts {
            if a.secret_hash.is_empty() {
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
    let robots = RobotsConfig {
        enabled,
        accounts: file_cfg
            .auth
            .robots
            .accounts
            .iter()
            .map(|a| RobotAccountConfig {
                name: a.name.trim().to_string(),
                secret_hash: a.secret_hash.trim().to_string(),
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
            })
            .filter(|a| !a.name.is_empty())
            .collect(),
    };

    if robots.enabled {
        let mut seen = std::collections::HashSet::new();
        for a in &robots.accounts {
            if !seen.insert(a.name.clone()) {
                return Err(ConfigError::InvalidValue {
                    field: "auth.robots.accounts",
                    message: format!("contains duplicate robot account name='{}'", a.name),
                });
            }
            if a.secret_hash.is_empty() {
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

