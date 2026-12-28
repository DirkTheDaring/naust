use crate::consistency::ConsistencyCoordinator;
use crate::storage::ports::ProxyStoragePort;
use crate::upload_coordinator::BlobUploadCoordinatorConfig;
use std::sync::Arc;

use super::blob::BlobMutationService;
use super::manifest::ManifestMutationService;

/// Transport-neutral target pointing to an upstream proxy and its isolated cache storage,
/// along with cache-scoped mutation services so fetched manifests, tags, and blobs are
/// stored in and read from the upstream's cache rather than primary registry storage.
#[derive(Clone)]
pub struct ProxyTarget {
    pub proxy: Arc<dyn crate::upstream::UpstreamFetcher>,
    pub cache_storage: Arc<dyn ProxyStoragePort>,
    pub cache_manifest_mutation: Arc<ManifestMutationService>,
    pub cache_blob_mutation: Arc<BlobMutationService>,
}

impl ProxyTarget {
    pub fn new(
        proxy: Arc<dyn crate::upstream::UpstreamFetcher>,
        cache_storage: Arc<dyn ProxyStoragePort>,
    ) -> Self {
        let consistency = ConsistencyCoordinator::new();
        let cache_manifest_mutation = Arc::new(ManifestMutationService::new(
            cache_storage.clone().as_manifest_lifecycle_storage_port(),
            None,
            consistency.clone(),
        ));
        let mut signing_key = Vec::with_capacity(32);
        signing_key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        signing_key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        let upload_cfg = BlobUploadCoordinatorConfig {
            signing_key,
            max_upload_bytes: 0,
            abort_on_digest_mismatch: true,
            disallow_monolithic_uploads: false,
            upload_chunk_min_bytes: None,
            gc_pin_duration_secs: 0,
            finalize_grace_secs: 0,
        };
        let cache_blob_mutation = Arc::new(BlobMutationService::new(
            cache_storage
                .clone()
                .as_blob_upload_coordinator_storage_port_arc(),
            None,
            consistency,
            upload_cfg,
        ));
        Self {
            proxy,
            cache_storage,
            cache_manifest_mutation,
            cache_blob_mutation,
        }
    }
}
