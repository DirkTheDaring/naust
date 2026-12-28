use std::{fmt, str::FromStr};

use crate::registry::canonical_name::{CanonicalRepoName, RepoNameError};

/// Host pattern for proxy upstream routing.
///
/// Invariants:
/// - `All`: wildcard `*` matches all hosts.
/// - `DomainWildcard(suffix)`: domain wildcard pattern starting with `*.` (e.g. `*.docker.io`).
///   Matches subdomains (e.g. `sub.docker.io`, `a.b.docker.io`). Does NOT match bare `docker.io`.
/// - `Exact(host)`: exact host matching (e.g. `docker.io`, `registry.company.com`).
///   Case-insensitive ASCII matching.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProxyHostPattern {
    All,
    DomainWildcard(String),
    Exact(String),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProxyHostPatternError {
    #[error("empty proxy host pattern")]
    Empty,
    #[error("invalid wildcard in proxy host pattern: '{0}'")]
    InvalidWildcard(String),
}

impl ProxyHostPattern {
    pub fn parse(s: &str) -> Result<Self, ProxyHostPatternError> {
        let trimmed = s.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return Err(ProxyHostPatternError::Empty);
        }
        if trimmed == "*" {
            return Ok(Self::All);
        }
        if let Some(suffix) = trimmed.strip_prefix("*.") {
            if suffix.is_empty() || suffix.contains('*') {
                return Err(ProxyHostPatternError::InvalidWildcard(trimmed));
            }
            return Ok(Self::DomainWildcard(suffix.to_string()));
        }
        if trimmed.contains('*') {
            return Err(ProxyHostPatternError::InvalidWildcard(trimmed));
        }
        Ok(Self::Exact(trimmed))
    }

    pub fn matches(&self, host: &str) -> bool {
        let host_norm = host.trim().to_ascii_lowercase();
        if host_norm.is_empty() {
            return false;
        }
        match self {
            Self::All => true,
            Self::Exact(exact) => exact == &host_norm,
            Self::DomainWildcard(suffix) => {
                if host_norm.ends_with(suffix) && host_norm.len() > suffix.len() {
                    let prefix_part = &host_norm[..host_norm.len() - suffix.len()];
                    prefix_part.ends_with('.')
                } else {
                    false
                }
            }
        }
    }
}

impl fmt::Display for ProxyHostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => write!(f, "*"),
            Self::DomainWildcard(s) => write!(f, "*.{s}"),
            Self::Exact(s) => write!(f, "{s}"),
        }
    }
}

impl FromStr for ProxyHostPattern {
    type Err = ProxyHostPatternError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Repository pattern for proxy routing and caching rules.
///
/// Invariants:
/// - `All`: wildcard `*` matches any repository.
/// - `Subtree(prefix)`: pattern `prefix/*` (e.g. `library/*`, `org/sub/*`).
///   Matches repository names strictly under `{prefix}/` (e.g. `library/ubuntu`) and `{prefix}`.
///   Never matches sibling names (e.g. `library-secret`).
/// - `Exact(repo)`: pattern `repo` (e.g. `library/ubuntu`).
///   Matches iff `repo == candidate`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProxyRepoPattern {
    All,
    Subtree(CanonicalRepoName),
    Exact(CanonicalRepoName),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProxyRepoPatternError {
    #[error("empty proxy repository pattern")]
    Empty,
    #[error("invalid repository name in proxy pattern: {0}")]
    InvalidRepoName(#[from] RepoNameError),
    #[error("invalid wildcard syntax in proxy repository pattern: '{0}'")]
    InvalidSyntax(String),
}

impl ProxyRepoPattern {
    pub fn parse(s: &str) -> Result<Self, ProxyRepoPatternError> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(ProxyRepoPatternError::Empty);
        }
        if trimmed == "*" {
            return Ok(Self::All);
        }
        if let Some(base) = trimmed.strip_suffix("/*") {
            if base.is_empty() {
                return Err(ProxyRepoPatternError::Empty);
            }
            let canonical = CanonicalRepoName::parse(base)?;
            Ok(Self::Subtree(canonical))
        } else if trimmed.contains('*') {
            Err(ProxyRepoPatternError::InvalidSyntax(trimmed.to_string()))
        } else {
            let canonical = CanonicalRepoName::parse(trimmed)?;
            Ok(Self::Exact(canonical))
        }
    }

    pub fn matches(&self, candidate: &CanonicalRepoName) -> bool {
        match self {
            Self::All => true,
            Self::Exact(exact) => exact == candidate,
            Self::Subtree(prefix) => {
                if prefix == candidate {
                    return true;
                }
                let cand_str = candidate.as_str();
                let prefix_str = prefix.as_str();
                if cand_str.starts_with(prefix_str) {
                    let next_byte = cand_str.as_bytes().get(prefix_str.len());
                    next_byte == Some(&b'/')
                } else {
                    false
                }
            }
        }
    }
}

impl fmt::Display for ProxyRepoPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => write!(f, "*"),
            Self::Subtree(ns) => write!(f, "{}/*", ns.as_str()),
            Self::Exact(exact) => write!(f, "{}", exact.as_str()),
        }
    }
}

impl FromStr for ProxyRepoPattern {
    type Err = ProxyRepoPatternError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Allowed repository namespace prefix for proxy safety checks.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProxyAllowedPrefix(pub CanonicalRepoName);

impl ProxyAllowedPrefix {
    pub fn parse(s: &str) -> Result<Self, RepoNameError> {
        let trimmed = s.trim().trim_end_matches('/');
        let canonical = CanonicalRepoName::parse(trimmed)?;
        Ok(Self(canonical))
    }

    pub fn matches(&self, candidate: &CanonicalRepoName) -> bool {
        let cand_str = candidate.as_str();
        let prefix_str = self.0.as_str();
        if cand_str == prefix_str {
            return true;
        }
        if cand_str.starts_with(prefix_str) {
            let next_byte = cand_str.as_bytes().get(prefix_str.len());
            next_byte == Some(&b'/')
        } else {
            false
        }
    }
}

impl fmt::Display for ProxyAllowedPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/", self.0.as_str())
    }
}

