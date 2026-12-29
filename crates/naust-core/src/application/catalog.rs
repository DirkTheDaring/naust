use super::errors::CatalogQueryError;
use super::proxy::ProxyTarget;
use crate::storage::ports::{BlobCasReader, ManifestReader, RepositoryCatalogReader, TagReader};
use std::sync::Arc;

pub const MAX_ENRICHED_TAGS_PAGE: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EnrichedTagEntry {
    pub tag: String,
    pub digest: String,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrichedTagPage {
    pub repo: String,
    pub tags: Vec<EnrichedTagEntry>,
    pub total: usize,
    pub has_more: bool,
    pub next_last: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ArtifactFilter {
    #[default]
    All,
    Tagged,
    Untagged,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ArtifactEntry {
    pub digest: String,
    pub tags: Vec<String>,
    pub untagged: bool,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactPage {
    pub repo: String,
    pub artifacts: Vec<ArtifactEntry>,
    pub total: usize,
    pub tagged_count: usize,
    pub untagged_count: usize,
    pub has_more: bool,
    pub next_last: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CatalogQueryParams {
    pub n: Option<usize>,
    pub last: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogPage {
    pub repositories: Vec<String>,
    pub total: usize,
    pub has_more: bool,
    pub next_last: Option<String>,
}

fn platform_triplet(os: &str, arch: &str, variant: Option<&str>) -> String {
    match variant {
        Some(v) => format!("{os}/{arch}/{v}"),
        None => format!("{os}/{arch}"),
    }
}

pub struct CatalogQueryService {
    catalog_reader: Arc<dyn RepositoryCatalogReader>,
    tag_reader: Arc<dyn TagReader>,
    manifest_reader: Arc<dyn ManifestReader>,
    blob_reader: Arc<dyn BlobCasReader>,
}

impl CatalogQueryService {
    pub fn new(
        catalog_reader: Arc<dyn RepositoryCatalogReader>,
        tag_reader: Arc<dyn TagReader>,
        manifest_reader: Arc<dyn ManifestReader>,
        blob_reader: Arc<dyn BlobCasReader>,
    ) -> Self {
        Self {
            catalog_reader,
            tag_reader,
            manifest_reader,
            blob_reader,
        }
    }

    pub fn catalog_reader(&self) -> &Arc<dyn RepositoryCatalogReader> {
        &self.catalog_reader
    }

    pub fn tag_reader(&self) -> &Arc<dyn TagReader> {
        &self.tag_reader
    }

    pub fn manifest_reader(&self) -> &Arc<dyn ManifestReader> {
        &self.manifest_reader
    }

    pub fn blob_reader(&self) -> &Arc<dyn BlobCasReader> {
        &self.blob_reader
    }

    pub async fn query_catalog(
        &self,
        params: CatalogQueryParams,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<CatalogPage, CatalogQueryError> {
        let reader: &dyn RepositoryCatalogReader = proxy_target
            .map(|t| t.cache_storage.as_catalog_reader())
            .unwrap_or(self.catalog_reader.as_ref());
        let mut all = reader
            .list_repositories()
            .await
            .map_err(CatalogQueryError::Storage)?;
        all.sort();
        let total = all.len();

        let n = params.n.unwrap_or(usize::MAX);
        let start_idx = match params.last.as_deref() {
            Some(last) => all
                .iter()
                .position(|t| t.as_str() > last)
                .unwrap_or(all.len()),
            None => 0,
        };

        let end_idx = start_idx.saturating_add(n).min(total);
        let repositories: Vec<String> = all
            .into_iter()
            .skip(start_idx)
            .take(end_idx.saturating_sub(start_idx))
            .collect();

        let has_more = params.n.is_some()
            && !repositories.is_empty()
            && repositories.len() == n
            && end_idx < total;
        let next_last = if has_more {
            repositories.last().cloned()
        } else {
            None
        };

        Ok(CatalogPage {
            repositories,
            total,
            has_more,
            next_last,
        })
    }

    pub async fn list_repositories(
        &self,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<Vec<String>, CatalogQueryError> {
        let reader: &dyn RepositoryCatalogReader = proxy_target
            .map(|t| t.cache_storage.as_catalog_reader())
            .unwrap_or(self.catalog_reader.as_ref());
        reader
            .list_repositories()
            .await
            .map_err(CatalogQueryError::Storage)
    }

    pub async fn repo_timestamps(
        &self,
        repo: &str,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<crate::storage::RepoTimestamps, CatalogQueryError> {
        let reader: &dyn RepositoryCatalogReader = proxy_target
            .map(|t| t.cache_storage.as_catalog_reader())
            .unwrap_or(self.catalog_reader.as_ref());
        reader
            .repo_timestamps(repo)
            .await
            .map_err(CatalogQueryError::Storage)
    }

    pub async fn tag_platforms_for_repo(
        &self,
        repo: &str,
        tag: &str,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<serde_json::Value, CatalogQueryError> {
        let tag_reader: &dyn TagReader = proxy_target
            .map(|t| t.cache_storage.as_tag_reader())
            .unwrap_or(self.tag_reader.as_ref());
        let manifest_reader: &dyn ManifestReader = proxy_target
            .map(|t| t.cache_storage.as_manifest_reader())
            .unwrap_or(self.manifest_reader.as_ref());
        let blob_reader: &dyn BlobCasReader = proxy_target
            .map(|t| t.cache_storage.as_blob_reader())
            .unwrap_or(self.blob_reader.as_ref());

        let digest = tag_reader
            .resolve_tag(repo, tag)
            .await
            .map_err(CatalogQueryError::Storage)?;
        let (meta, bytes) = manifest_reader
            .get_manifest(repo, &digest)
            .await
            .map_err(CatalogQueryError::Storage)?;

        let v: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);

        let mut platforms: std::collections::HashSet<String> = std::collections::HashSet::new();
        let kind: &str;

        if let Some(manifests) = v.get("manifests").and_then(|m| m.as_array()) {
            kind = "index";
            for m in manifests {
                let p = m.get("platform");
                let Some(os) = p.and_then(|p| p.get("os")).and_then(|x| x.as_str()) else {
                    continue;
                };
                let Some(arch) = p
                    .and_then(|p| p.get("architecture"))
                    .and_then(|x| x.as_str())
                else {
                    continue;
                };
                let variant = p.and_then(|p| p.get("variant")).and_then(|x| x.as_str());
                platforms.insert(platform_triplet(os, arch, variant));
            }
        } else {
            kind = "manifest";
            if let Some(cfg_digest) = v
                .get("config")
                .and_then(|c| c.get("digest"))
                .and_then(|d| d.as_str())
            {
                if let Ok(cfg_d) = crate::registry::digest::Digest::parse(cfg_digest) {
                    if let Ok((b_meta, mut reader)) = blob_reader.open_blob(&cfg_d).await {
                        if (b_meta.size as usize) <= 1024 * 1024 {
                            use tokio::io::AsyncReadExt;
                            let mut buf = Vec::with_capacity(b_meta.size as usize);
                            let mut chunk = [0u8; 8192];
                            while buf.len() <= 1024 * 1024 {
                                let n = reader.read(&mut chunk).await.unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                            }
                            if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&buf) {
                                if let (Some(os), Some(arch)) = (
                                    cfg.get("os").and_then(|x| x.as_str()),
                                    cfg.get("architecture").and_then(|x| x.as_str()),
                                ) {
                                    let variant = cfg.get("variant").and_then(|x| x.as_str());
                                    platforms.insert(platform_triplet(os, arch, variant));
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut platforms: Vec<String> = platforms.into_iter().collect();
        platforms.sort();

        Ok(serde_json::json!({
            "tag": tag,
            "digest": digest.as_str(),
            "media_type": meta.media_type,
            "size_bytes": meta.size,
            "kind": kind,
            "platforms": platforms,
        }))
    }

    /// Paginated, enriched tag listing for UI metadata (`/_meta/tags/{*name}`).
    ///
    /// Clamps page size to `1..=MAX_ENRICHED_TAGS_PAGE` and resolves manifest
    /// metadata (and optionally platforms) concurrently for the current page only.
    pub async fn list_enriched_tags_page(
        &self,
        repo: &str,
        n: usize,
        last: Option<&str>,
        include_platforms: bool,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<EnrichedTagPage, CatalogQueryError> {
        use futures_util::StreamExt as _;

        crate::registry::canonical_name::CanonicalRepoName::parse(repo).map_err(|_| {
            CatalogQueryError::Storage(crate::storage::StorageError::InvalidRepoName(
                repo.to_string(),
            ))
        })?;

        let tag_reader: &dyn TagReader = proxy_target
            .map(|t| t.cache_storage.as_tag_reader())
            .unwrap_or(self.tag_reader.as_ref());
        let manifest_reader: &dyn ManifestReader = proxy_target
            .map(|t| t.cache_storage.as_manifest_reader())
            .unwrap_or(self.manifest_reader.as_ref());

        let mut all_tags = tag_reader
            .list_tags(repo)
            .await
            .map_err(CatalogQueryError::Storage)?;
        all_tags.sort();

        let total = all_tags.len();
        let page_size = n.clamp(1, MAX_ENRICHED_TAGS_PAGE);
        let start_idx = match last {
            Some(cursor) => all_tags
                .iter()
                .position(|t| t.as_str() > cursor)
                .unwrap_or(total),
            None => 0,
        };
        let end_idx = start_idx.saturating_add(page_size).min(total);
        let page_tags: Vec<String> = all_tags
            .into_iter()
            .skip(start_idx)
            .take(end_idx.saturating_sub(start_idx))
            .collect();
        let has_more = end_idx < total;
        let next_last = if has_more {
            page_tags.last().cloned()
        } else {
            None
        };

        let entries: Vec<EnrichedTagEntry> = futures_util::stream::iter(page_tags)
            .map(|tag| async move {
                if include_platforms {
                    match self.tag_platforms_for_repo(repo, &tag, proxy_target).await {
                        Ok(val) => Some(EnrichedTagEntry {
                            tag,
                            digest: val
                                .get("digest")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            media_type: val
                                .get("media_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            size_bytes: val.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0),
                            kind: val
                                .get("kind")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            platforms: val.get("platforms").and_then(|v| v.as_array()).map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                    .collect()
                            }),
                        }),
                        Err(_) => None,
                    }
                } else {
                    let digest = tag_reader.resolve_tag(repo, &tag).await.ok()?;
                    let meta = manifest_reader.head_manifest(repo, &digest).await.ok()?;
                    Some(EnrichedTagEntry {
                        tag,
                        digest: digest.as_str().to_string(),
                        media_type: meta.media_type,
                        size_bytes: meta.size,
                        kind: None,
                        platforms: None,
                    })
                }
            })
            .buffered(16)
            .filter_map(|opt| async move { opt })
            .collect()
            .await;

        Ok(EnrichedTagPage {
            repo: repo.to_string(),
            tags: entries,
            total,
            has_more,
            next_last,
        })
    }

    /// Harbor-style artifact-centric listing (`/_meta/artifacts/{*name}`): returns
    /// all manifests in `repo` (both tagged and untagged) with their attached tags,
    /// `untagged` flag, media type, size, and optional platform breakdown.
    pub async fn list_artifacts_page(
        &self,
        repo: &str,
        n: usize,
        last: Option<&str>,
        filter: ArtifactFilter,
        include_platforms: bool,
        proxy_target: Option<&ProxyTarget>,
    ) -> Result<ArtifactPage, CatalogQueryError> {
        use futures_util::StreamExt as _;
        use std::collections::HashMap;

        crate::registry::canonical_name::CanonicalRepoName::parse(repo).map_err(|_| {
            CatalogQueryError::Storage(crate::storage::StorageError::InvalidRepoName(
                repo.to_string(),
            ))
        })?;

        let tag_reader: &dyn TagReader = proxy_target
            .map(|t| t.cache_storage.as_tag_reader())
            .unwrap_or(self.tag_reader.as_ref());
        let manifest_reader: &dyn ManifestReader = proxy_target
            .map(|t| t.cache_storage.as_manifest_reader())
            .unwrap_or(self.manifest_reader.as_ref());
        let blob_reader: &dyn BlobCasReader = proxy_target
            .map(|t| t.cache_storage.as_blob_reader())
            .unwrap_or(self.blob_reader.as_ref());

        // 1. Collect all manifest digests in the repository.
        let mut all_digests: Vec<crate::registry::digest::Digest> = Vec::new();
        let mut m_cursor: Option<String> = None;
        loop {
            match manifest_reader
                .list_manifest_digests_page(repo, m_cursor.as_deref(), 256)
                .await
            {
                Ok((page, next)) => {
                    all_digests.extend(page);
                    if next.is_none() {
                        break;
                    }
                    m_cursor = next;
                }
                Err(crate::storage::StorageError::NotFound) if m_cursor.is_none() => {
                    return Err(CatalogQueryError::Storage(
                        crate::storage::StorageError::NotFound,
                    ));
                }
                Err(crate::storage::StorageError::NotFound) => break,
                Err(e) => return Err(CatalogQueryError::Storage(e)),
            }
        }

        // 2. Build reverse map: digest -> sorted tags.
        let mut digest_tags: HashMap<String, Vec<String>> = HashMap::new();
        let mut t_cursor: Option<String> = None;
        loop {
            match tag_reader
                .list_tags_page(repo, t_cursor.as_deref(), 256)
                .await
            {
                Ok((page, next)) => {
                    for (tag, digest) in page {
                        digest_tags.entry(digest.as_str()).or_default().push(tag);
                    }
                    if next.is_none() {
                        break;
                    }
                    t_cursor = next;
                }
                Err(crate::storage::StorageError::NotFound) => break,
                Err(e) => return Err(CatalogQueryError::Storage(e)),
            }
        }
        for tags in digest_tags.values_mut() {
            tags.sort();
            tags.dedup();
        }

        all_digests.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        all_digests.dedup();

        // Distinguish an empty/nonexistent repository from a real repo (consistent with /_meta/tags).
        if all_digests.is_empty() && digest_tags.is_empty() {
            let catalog_reader: &dyn RepositoryCatalogReader = proxy_target
                .map(|t| t.cache_storage.as_catalog_reader())
                .unwrap_or(self.catalog_reader.as_ref());
            catalog_reader
                .repo_timestamps(repo)
                .await
                .map_err(CatalogQueryError::Storage)?;
        }

        // 3. Identify child manifests referenced by any OCI Image Index / Docker Manifest List
        //    in this repo so platform sub-manifests are never falsely shown as deletable
        //    "untagged" top-level artifacts (matching Harbor 2.x behavior).
        let index_children_sets: Vec<Vec<String>> =
            futures_util::stream::iter(all_digests.iter().cloned())
                .map(|d| async move {
                    let Ok(meta) = manifest_reader.head_manifest(repo, &d).await else {
                        return Vec::new();
                    };
                    let mt = meta.media_type.to_ascii_lowercase();
                    if !(mt.contains("index") || mt.contains("manifest.list") || mt.is_empty()) {
                        return Vec::new();
                    }
                    let Ok((_, bytes)) = manifest_reader.get_manifest(repo, &d).await else {
                        return Vec::new();
                    };
                    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                        return Vec::new();
                    };
                    v.get("manifests")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|item| {
                                    item.get("digest")
                                        .and_then(|x| x.as_str())
                                        .map(|s| s.to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .buffer_unordered(16)
                .collect()
                .await;
        let referenced_children: std::collections::HashSet<String> =
            index_children_sets.into_iter().flatten().collect();

        let mut tagged_count = 0usize;
        let mut untagged_count = 0usize;
        let mut filtered: Vec<(crate::registry::digest::Digest, Vec<String>)> =
            Vec::with_capacity(all_digests.len());
        for d in all_digests {
            let d_str = d.as_str();
            let tags = digest_tags.remove(&d_str).unwrap_or_default();
            let is_untagged = tags.is_empty();
            // Exclude untagged child manifests referenced by a parent index/manifest list.
            if is_untagged && referenced_children.contains(&d_str) {
                continue;
            }
            if is_untagged {
                untagged_count += 1;
            } else {
                tagged_count += 1;
            }
            let keep = match filter {
                ArtifactFilter::All => true,
                ArtifactFilter::Tagged => !is_untagged,
                ArtifactFilter::Untagged => is_untagged,
            };
            if keep {
                filtered.push((d, tags));
            }
        }

        let total = filtered.len();
        let page_size = n.clamp(1, MAX_ENRICHED_TAGS_PAGE);
        let start_idx = match last {
            Some(cursor) => filtered
                .iter()
                .position(|(d, _)| d.as_str().as_str() > cursor)
                .unwrap_or(total),
            None => 0,
        };
        let end_idx = start_idx.saturating_add(page_size).min(total);
        let page_items: Vec<(crate::registry::digest::Digest, Vec<String>)> = filtered
            .into_iter()
            .skip(start_idx)
            .take(end_idx.saturating_sub(start_idx))
            .collect();
        let has_more = end_idx < total;
        let next_last = if has_more {
            page_items.last().map(|(d, _)| d.as_str())
        } else {
            None
        };

        let artifacts: Vec<ArtifactEntry> = futures_util::stream::iter(page_items)
            .map(|(digest, tags)| async move {
                let untagged = tags.is_empty();
                if include_platforms {
                    let (meta, bytes) = manifest_reader.get_manifest(repo, &digest).await.ok()?;
                    let (kind, platforms) =
                        extract_manifest_kind_and_platforms(&bytes, blob_reader).await;
                    Some(ArtifactEntry {
                        digest: digest.as_str(),
                        tags,
                        untagged,
                        media_type: meta.media_type,
                        size_bytes: meta.size,
                        kind: Some(kind.to_string()),
                        platforms: Some(platforms),
                    })
                } else {
                    let meta = manifest_reader.head_manifest(repo, &digest).await.ok()?;
                    Some(ArtifactEntry {
                        digest: digest.as_str(),
                        tags,
                        untagged,
                        media_type: meta.media_type,
                        size_bytes: meta.size,
                        kind: None,
                        platforms: None,
                    })
                }
            })
            .buffered(16)
            .filter_map(|opt| async move { opt })
            .collect()
            .await;

        Ok(ArtifactPage {
            repo: repo.to_string(),
            artifacts,
            total,
            tagged_count,
            untagged_count,
            has_more,
            next_last,
        })
    }
}

async fn extract_manifest_kind_and_platforms(
    bytes: &[u8],
    blob_reader: &dyn BlobCasReader,
) -> (&'static str, Vec<String>) {
    let mut platforms: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return ("manifest", Vec::new());
    };
    let kind = if let Some(arr) = v.get("manifests").and_then(|m| m.as_array()) {
        for item in arr {
            if let Some(p) = item.get("platform")
                && let (Some(os), Some(arch)) = (
                    p.get("os").and_then(|x| x.as_str()),
                    p.get("architecture").and_then(|x| x.as_str()),
                )
            {
                let variant = p.get("variant").and_then(|x| x.as_str());
                platforms.insert(platform_triplet(os, arch, variant));
            }
        }
        "index"
    } else {
        if let Some(cfg_digest) = v
            .get("config")
            .and_then(|c| c.get("digest"))
            .and_then(|d| d.as_str())
            && let Ok(cfg_d) = crate::registry::digest::Digest::parse(cfg_digest)
            && let Ok((b_meta, mut reader)) = blob_reader.open_blob(&cfg_d).await
            && (b_meta.size as usize) <= 1024 * 1024
        {
            use tokio::io::AsyncReadExt as _;
            let mut buf = Vec::with_capacity(b_meta.size as usize);
            let mut chunk = [0u8; 8192];
            while buf.len() <= 1024 * 1024 {
                let n = reader.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&buf)
                && let (Some(os), Some(arch)) = (
                    cfg.get("os").and_then(|x| x.as_str()),
                    cfg.get("architecture").and_then(|x| x.as_str()),
                )
            {
                let variant = cfg.get("variant").and_then(|x| x.as_str());
                platforms.insert(platform_triplet(os, arch, variant));
            }
        }
        "manifest"
    };
    (kind, platforms.into_iter().collect())
}
