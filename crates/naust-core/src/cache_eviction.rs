//! Proxy-cache eviction planning (remediation A3/R2, KI-02).
//!
//! Pure planning over materialized candidate rows: the composition root
//! enumerates blobs through `storage::ports::CacheEvictionPort`, attaches
//! last-access metadata from its own index, computes the protected set, and
//! hands everything here. Execution (physical deletes) goes back through the
//! port. Core never touches the proxy engine or its sled index.
//!
//! Budget semantics (deliberate change from the historical no-op walker,
//! which never deleted anything): `max_cache_bytes` bounds the TOTAL cached
//! bytes; only unprotected blobs are evictable, in LRU order
//! (never-accessed first, then oldest access, tie-broken by modification
//! time). If evicting every unprotected blob still leaves the cache over
//! budget, the plan reports the residual instead of touching protected
//! content.

use crate::manifest_refs::{ManifestParseError, ManifestRefs, parse_manifest_refs};
use crate::policy::EvictionPolicy;
use crate::registry::canonical_name::CanonicalRepoName;
use crate::registry::digest::Digest;
use crate::storage::{BlobIndexStoragePort, BlobObjectVersion, ManifestReader, StorageError};
use semver::Version;
use std::collections::HashSet;
use std::time::SystemTime;

/// Optional cache seam for manifest reference lookup during protected-blob discovery.
///
/// Composition roots with a local manifest-ref cache (e.g. a pull-through proxy index)
/// implement this trait so protected-blob traversal avoids redundant storage reads while
/// `naust-core` remains completely decoupled from proxy/sled internals.
pub trait ManifestRefLookup: Send + Sync {
    fn get_manifest_refs(&self, repo: &str, digest: &Digest) -> Option<ManifestRefs>;
    fn on_manifest_parsed(&self, _repo: &str, _digest: &Digest, _raw_bytes: &[u8]) {}
}

/// No-op [`ManifestRefLookup`] for callers without an external manifest-ref cache.
pub struct NoopManifestRefLookup;

impl ManifestRefLookup for NoopManifestRefLookup {
    fn get_manifest_refs(&self, _repo: &str, _digest: &Digest) -> Option<ManifestRefs> {
        None
    }
}

/// Structured errors returned while computing protected blobs for proxy cache eviction.
#[derive(Debug, thiserror::Error)]
pub enum CacheProtectionError {
    #[error("failed to list repositories during proxy gc: {0}")]
    ListRepositories(#[source] StorageError),
    #[error("failed to list tags for repository '{repo}' during proxy gc: {source}")]
    ListTags {
        repo: String,
        #[source]
        source: StorageError,
    },
    #[error("get_manifest {repo}@{digest}: {source}")]
    GetManifest {
        repo: String,
        digest: Digest,
        #[source]
        source: StorageError,
    },
    #[error("unparsable manifest {repo}@{digest}: {source}")]
    ParseManifest {
        repo: String,
        digest: Digest,
        #[source]
        source: ManifestParseError,
    },
}

/// Computes the set of blob digests protected from proxy-cache eviction according to
/// the caller-supplied per-repository [`EvictionPolicy`] rules.
///
/// The closure `policies_for_repo` decouples core eviction logic from server-side
/// repository matching configuration (`ProxyRepoRule` / `ProxyRepoPattern`).
pub async fn compute_protected_blobs<F>(
    storage: &(impl BlobIndexStoragePort + ?Sized),
    policies_for_repo: F,
    ref_lookup: &(impl ManifestRefLookup + ?Sized),
) -> Result<HashSet<Digest>, CacheProtectionError>
where
    F: Fn(&CanonicalRepoName) -> Vec<EvictionPolicy>,
{
    let repos = storage
        .list_repositories()
        .await
        .map_err(CacheProtectionError::ListRepositories)?;
    let mut protected_blobs: HashSet<Digest> = HashSet::new();
    let mut seen_manifests: HashSet<(String, Digest)> = HashSet::new();

    for repo in repos {
        let Ok(canonical_repo) = CanonicalRepoName::parse(&repo) else {
            continue;
        };
        for policy in policies_for_repo(&canonical_repo) {
            let mut pinned_tags: Vec<String> = Vec::new();
            match policy {
                EvictionPolicy::KeepTags(tags) => {
                    pinned_tags.extend(tags);
                }
                EvictionPolicy::KeepLatestCachedSemver {
                    tag_regex,
                    allow_prerelease,
                } => {
                    let tags = match storage.list_tags(&repo).await {
                        Ok(tags) => tags,
                        Err(StorageError::NotFound) => Vec::new(),
                        Err(source) => {
                            return Err(CacheProtectionError::ListTags { repo, source });
                        }
                    };
                    if let Some(latest) =
                        pick_latest_semver_tag(tags, tag_regex.as_deref(), allow_prerelease)
                    {
                        pinned_tags.push(latest);
                    }
                }
                EvictionPolicy::Default => {}
            }

            for tag in pinned_tags {
                if let Ok(digest) = storage.resolve_tag(&repo, &tag).await {
                    collect_protected_blobs_for_manifest(
                        storage,
                        &repo,
                        &digest,
                        &mut protected_blobs,
                        &mut seen_manifests,
                        ref_lookup,
                        0,
                    )
                    .await?;
                }
            }
        }
    }

    Ok(protected_blobs)
}

/// Traverses a manifest (and nested child/subject manifests up to depth 5) to collect
/// all referenced blob digests into `protected_blobs`.
pub async fn collect_protected_blobs_for_manifest(
    storage: &(impl ManifestReader + ?Sized),
    repo: &str,
    digest: &Digest,
    protected_blobs: &mut HashSet<Digest>,
    seen_manifests: &mut HashSet<(String, Digest)>,
    ref_lookup: &(impl ManifestRefLookup + ?Sized),
    depth: usize,
) -> Result<(), CacheProtectionError> {
    let mut stack: Vec<(Digest, usize)> = vec![(digest.clone(), depth)];
    while let Some((digest, depth)) = stack.pop() {
        if depth >= 5 {
            continue;
        }
        let key = (repo.to_string(), digest.clone());
        if !seen_manifests.insert(key) {
            continue;
        }

        let refs = if let Some(r) = ref_lookup.get_manifest_refs(repo, &digest) {
            r
        } else {
            let (_meta, bytes) =
                storage
                    .get_manifest(repo, &digest)
                    .await
                    .map_err(|source| CacheProtectionError::GetManifest {
                        repo: repo.to_string(),
                        digest: digest.clone(),
                        source,
                    })?;
            let r = parse_manifest_refs(&bytes).map_err(|source| {
                CacheProtectionError::ParseManifest {
                    repo: repo.to_string(),
                    digest: digest.clone(),
                    source,
                }
            })?;
            ref_lookup.on_manifest_parsed(repo, &digest, &bytes);
            r
        };

        for child in refs.manifest_references() {
            stack.push((child.clone(), depth + 1));
        }
        for blob in refs.blob_references() {
            protected_blobs.insert(blob.clone());
        }
    }
    Ok(())
}

/// Selects the highest SemVer tag from `tags`, optionally filtered by `tag_regex`
/// and prerelease eligibility.
pub fn pick_latest_semver_tag(
    tags: Vec<String>,
    tag_regex: Option<&str>,
    allow_prerelease: bool,
) -> Option<String> {
    let re = tag_regex.and_then(|r| regex::Regex::new(r).ok());
    let mut best: Option<(Version, String)> = None;

    for tag in tags {
        if let Some(re) = &re
            && !re.is_match(&tag)
        {
            continue;
        }

        let parsed = Version::parse(tag.strip_prefix('v').unwrap_or(&tag)).ok();
        let Some(v) = parsed else { continue };
        if !allow_prerelease && !v.pre.is_empty() {
            continue;
        }
        match &best {
            Some((best_v, _)) if &v <= best_v => {}
            _ => best = Some((v, tag)),
        }
    }
    best.map(|(_, t)| t)
}

#[derive(Clone, Debug)]
pub struct CacheBlobCandidate {
    pub digest: Digest,
    pub size: u64,
    pub last_modified: SystemTime,
    /// Unix seconds of the last recorded access, if the index knows one.
    pub last_access: Option<u64>,
    /// Enumerated object version; carried through so deletes stay conditional.
    pub version: BlobObjectVersion,
}

#[derive(Debug, Default)]
pub struct EvictionPlan {
    /// Blobs to evict, in eviction (LRU-first) order.
    pub evict: Vec<CacheBlobCandidate>,
    pub total_bytes: u64,
    pub evictable_bytes: u64,
    pub planned_freed_bytes: u64,
    /// Bytes that remain over budget even after evicting everything
    /// unprotected (0 when the plan reaches the budget).
    pub residual_over_budget: u64,
}

pub fn plan_evictions(
    candidates: Vec<CacheBlobCandidate>,
    protected_hex: &HashSet<String>,
    max_cache_bytes: u64,
) -> EvictionPlan {
    let total_bytes: u64 = candidates.iter().map(|c| c.size).sum();
    let evictable: Vec<CacheBlobCandidate> = candidates
        .into_iter()
        .filter(|c| {
            !protected_hex.contains(c.digest.hex()) && !protected_hex.contains(&c.digest.as_str())
        })
        .collect();
    let evictable_bytes: u64 = evictable.iter().map(|c| c.size).sum();

    build_eviction_plan(evictable, total_bytes, evictable_bytes, max_cache_bytes)
}

/// Strongly typed proxy-cache eviction planning using canonical `Digest` identifiers.
pub fn plan_evictions_typed(
    candidates: Vec<CacheBlobCandidate>,
    protected: &HashSet<Digest>,
    max_cache_bytes: u64,
) -> EvictionPlan {
    let total_bytes: u64 = candidates.iter().map(|c| c.size).sum();
    let evictable: Vec<CacheBlobCandidate> = candidates
        .into_iter()
        .filter(|c| !protected.contains(&c.digest))
        .collect();
    let evictable_bytes: u64 = evictable.iter().map(|c| c.size).sum();

    build_eviction_plan(evictable, total_bytes, evictable_bytes, max_cache_bytes)
}

fn build_eviction_plan(
    mut evictable: Vec<CacheBlobCandidate>,
    total_bytes: u64,
    evictable_bytes: u64,
    max_cache_bytes: u64,
) -> EvictionPlan {
    let mut plan = EvictionPlan {
        evict: Vec::new(),
        total_bytes,
        evictable_bytes,
        planned_freed_bytes: 0,
        residual_over_budget: 0,
    };
    if total_bytes <= max_cache_bytes {
        return plan;
    }

    // LRU order: never-accessed first (None < Some), then oldest access,
    // tie-broken by oldest modification time.
    evictable
        .sort_by(|a, b| (a.last_access, a.last_modified).cmp(&(b.last_access, b.last_modified)));

    let need = total_bytes - max_cache_bytes;
    for candidate in evictable {
        if plan.planned_freed_bytes >= need {
            break;
        }
        plan.planned_freed_bytes = plan.planned_freed_bytes.saturating_add(candidate.size);
        plan.evict.push(candidate);
    }
    plan.residual_over_budget = need.saturating_sub(plan.planned_freed_bytes);
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cand(hex_byte: u8, size: u64, access: Option<u64>, mtime_secs: u64) -> CacheBlobCandidate {
        let hex: String = format!("{:02x}", hex_byte).repeat(32);
        CacheBlobCandidate {
            digest: Digest::parse(&format!("sha256:{hex}")).unwrap(),
            size,
            last_modified: SystemTime::UNIX_EPOCH + Duration::from_secs(mtime_secs),
            last_access: access,
            version: BlobObjectVersion(format!("v{hex_byte}")),
        }
    }

    #[test]
    fn under_budget_evicts_nothing() {
        let plan = plan_evictions(vec![cand(1, 100, None, 1)], &HashSet::new(), 100);
        assert!(plan.evict.is_empty());
        assert_eq!(plan.total_bytes, 100);
        assert_eq!(plan.residual_over_budget, 0);
    }

    #[test]
    fn evicts_lru_first_until_budget_met() {
        // total 600, budget 300 -> need 300.
        let candidates = vec![
            cand(1, 200, Some(50), 1), // recently accessed
            cand(2, 200, None, 9),     // never accessed, newer mtime
            cand(3, 200, None, 2),     // never accessed, older mtime -> first
        ];
        let plan = plan_evictions(candidates, &HashSet::new(), 300);
        let order: Vec<&str> = plan.evict.iter().map(|c| c.version.0.as_str()).collect();
        // Never-accessed evicted before accessed; older mtime breaks the tie.
        assert_eq!(order, vec!["v3", "v2"]);
        assert_eq!(plan.planned_freed_bytes, 400);
        assert_eq!(plan.residual_over_budget, 0);
    }

    #[test]
    fn protected_blobs_count_toward_budget_but_are_never_evicted() {
        let protected: HashSet<String> = [cand(1, 0, None, 0).digest.hex().to_string()]
            .into_iter()
            .collect();
        // protected 500 + unprotected 100, budget 300 -> need 300, only 100 evictable.
        let candidates = vec![cand(1, 500, None, 1), cand(2, 100, None, 2)];
        let plan = plan_evictions(candidates, &protected, 300);
        assert_eq!(plan.evict.len(), 1);
        assert_eq!(plan.evict[0].version.0, "v2");
        assert_eq!(plan.planned_freed_bytes, 100);
        assert_eq!(plan.residual_over_budget, 200);
    }

    #[test]
    fn oldest_access_evicted_before_newer() {
        let candidates = vec![
            cand(1, 10, Some(100), 1),
            cand(2, 10, Some(5), 1),
            cand(3, 10, Some(60), 1),
        ];
        let plan = plan_evictions(candidates, &HashSet::new(), 0);
        let order: Vec<&str> = plan.evict.iter().map(|c| c.version.0.as_str()).collect();
        assert_eq!(order, vec!["v2", "v3", "v1"]);
    }

    #[test]
    fn protected_blobs_with_canonical_sha256_prefix_are_never_evicted() {
        // Protect candidate 1 using canonical "sha256:..." format rather than bare hex
        let protected: HashSet<String> = [cand(1, 0, None, 0).digest.as_str().to_string()]
            .into_iter()
            .collect();
        let candidates = vec![cand(1, 500, None, 1), cand(2, 100, None, 2)];
        let plan = plan_evictions(candidates, &protected, 300);
        assert_eq!(plan.evict.len(), 1);
        assert_eq!(plan.evict[0].version.0, "v2");
        assert_eq!(plan.planned_freed_bytes, 100);
        assert_eq!(plan.residual_over_budget, 200);
    }

    #[test]
    fn protected_blobs_strongly_typed_digest_set() {
        // Strongly typed HashSet<Digest>
        let protected: HashSet<Digest> = [cand(1, 0, None, 0).digest].into_iter().collect();
        let candidates = vec![cand(1, 500, None, 1), cand(2, 100, None, 2)];
        let plan = plan_evictions_typed(candidates, &protected, 300);
        assert_eq!(plan.evict.len(), 1);
        assert_eq!(plan.evict[0].version.0, "v2");
        assert_eq!(plan.planned_freed_bytes, 100);
        assert_eq!(plan.residual_over_budget, 200);
    }
}
