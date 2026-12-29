//! Backend-neutral reference-index port.
//!
//! Decouples domain engines (`upload_coordinator`, `manifest_lifecycle`,
//! `repository_membership_ledger`, `blob_gc`, `gc_service`) and application
//! services from the concrete `redb`-backed [`crate::blob_ref_index::BlobRefIndex`].
//!
//! All async methods accept `&dyn BlobRefIndexStoragePort` so `RefIndexPort`
//! is dyn-compatible (`Arc<dyn RefIndexPort>`).

use async_trait::async_trait;
use std::time::SystemTime;

use crate::blob_ref_index::{RefIndexError, TagRootedRefreshStats};
use crate::registry::digest::Digest;
use crate::storage::{BlobRefIndexStoragePort, TagMutation};

/// Domain-owned port for the blob reachability, pin-lease, and repository-membership index.
#[async_trait]
pub trait RefIndexPort: Send + Sync {
    // --- Pin leases ---
    fn acquire_pin(
        &self,
        digest: &Digest,
        pin_id: &str,
        until: SystemTime,
        reason: &str,
    ) -> Result<(), RefIndexError>;

    fn release_pin(&self, digest: &Digest, pin_id: &str) -> Result<bool, RefIndexError>;

    fn pin_blob(
        &self,
        digest: &Digest,
        until: SystemTime,
        reason: &str,
    ) -> Result<(), RefIndexError>;

    fn unpin_blob(&self, digest: &Digest, pin_id: &str) -> Result<bool, RefIndexError>;

    fn is_blob_pinned(&self, digest: &Digest, now: SystemTime) -> Result<bool, RefIndexError>;

    fn purge_expired_pins(&self, now: SystemTime) -> Result<u64, RefIndexError>;

    // --- Repository membership ---
    fn record_membership(&self, digest: &Digest, repo: &str) -> Result<(), RefIndexError>;

    fn remove_membership(&self, digest: &Digest, repo: &str) -> Result<bool, RefIndexError>;

    fn has_any_repo_membership(&self, digest: &Digest) -> Result<bool, RefIndexError>;

    fn get_membership_count(&self, digest: &Digest) -> Result<usize, RefIndexError>;

    // --- Health & durability ---
    fn check_health(&self) -> Result<(), RefIndexError>;

    fn mark_dirty(&self) -> Result<(), RefIndexError>;

    fn mark_ready(&self) -> Result<(), RefIndexError>;

    fn flush(&self) -> Result<(), RefIndexError>;

    // --- Reachability & lifecycle mutations ---
    fn is_blob_referenced(&self, digest: &Digest) -> Result<bool, RefIndexError>;

    fn on_tag_deleted(&self, repo: &str, tag: &str) -> Result<(), RefIndexError>;

    fn on_manifest_deleted(&self, repo: &str, digest: &Digest) -> Result<(), RefIndexError>;

    async fn ensure_healthy_or_rebuild(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        auto_rebuild_on_corruption: bool,
        rebuild_on_start: bool,
    ) -> Result<(), RefIndexError>;

    async fn on_tag_mutation(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        repo: &str,
        tag: &str,
        new_root: &Digest,
        mutation: &TagMutation,
    ) -> Result<(), RefIndexError>;

    async fn on_tag_set(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        repo: &str,
        tag: &str,
        new_root: &Digest,
        old_root: Option<Digest>,
    ) -> Result<(), RefIndexError>;

    async fn sync_repo_manifests_and_tags(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        repo: &str,
    ) -> Result<(), RefIndexError>;

    async fn sync_repo_tags(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        repo: &str,
    ) -> Result<(), RefIndexError>;

    async fn on_manifest_published(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
        repo: &str,
        digest: &Digest,
        tag: Option<&str>,
    ) -> Result<(), RefIndexError>;

    async fn rebuild(&self, storage: &dyn BlobRefIndexStoragePort) -> Result<(), RefIndexError>;

    async fn refresh_tag_rooted_conservative(
        &self,
        storage: &dyn BlobRefIndexStoragePort,
    ) -> Result<TagRootedRefreshStats, RefIndexError>;
}

#[cfg(any(test, feature = "test-mocks"))]
pub mod test_doubles {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    /// Lightweight in-memory [`RefIndexPort`] for unit tests that do not need on-disk `sled`.
    #[derive(Default)]
    pub struct InMemoryRefIndex {
        state: Mutex<InMemoryState>,
    }

    #[derive(Default)]
    struct InMemoryState {
        dirty: bool,
        pins: HashMap<(String, String), SystemTime>,
        memberships: HashMap<String, HashSet<String>>,
        referenced: HashSet<String>,
    }

    impl InMemoryRefIndex {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn set_blob_referenced(&self, digest: &Digest, referenced: bool) {
            let mut st = self.state.lock().unwrap();
            if referenced {
                st.referenced.insert(digest.as_str());
            } else {
                st.referenced.remove(&digest.as_str());
            }
        }
    }

    #[async_trait]
    impl RefIndexPort for InMemoryRefIndex {
        fn acquire_pin(
            &self,
            digest: &Digest,
            pin_id: &str,
            until: SystemTime,
            _reason: &str,
        ) -> Result<(), RefIndexError> {
            let mut st = self.state.lock().unwrap();
            let key = (digest.as_str().to_string(), pin_id.to_string());
            if let Some(&existing) = st.pins.get(&key)
                && existing >= until
            {
                return Ok(());
            }
            st.pins.insert(key, until);
            Ok(())
        }

        fn release_pin(&self, digest: &Digest, pin_id: &str) -> Result<bool, RefIndexError> {
            let mut st = self.state.lock().unwrap();
            Ok(st
                .pins
                .remove(&(digest.as_str().to_string(), pin_id.to_string()))
                .is_some())
        }

        fn pin_blob(
            &self,
            digest: &Digest,
            until: SystemTime,
            reason: &str,
        ) -> Result<(), RefIndexError> {
            self.acquire_pin(digest, "default", until, reason)
        }

        fn unpin_blob(&self, digest: &Digest, pin_id: &str) -> Result<bool, RefIndexError> {
            self.release_pin(digest, pin_id)
        }

        fn is_blob_pinned(&self, digest: &Digest, now: SystemTime) -> Result<bool, RefIndexError> {
            let st = self.state.lock().unwrap();
            let key = digest.as_str();
            Ok(st.pins.iter().any(|((d, _), exp)| *d == key && *exp > now))
        }

        fn purge_expired_pins(&self, now: SystemTime) -> Result<u64, RefIndexError> {
            let mut st = self.state.lock().unwrap();
            let before = st.pins.len();
            st.pins.retain(|_, exp| *exp > now);
            Ok((before - st.pins.len()) as u64)
        }

        fn record_membership(&self, digest: &Digest, repo: &str) -> Result<(), RefIndexError> {
            let mut st = self.state.lock().unwrap();
            st.memberships
                .entry(digest.as_str().to_string())
                .or_default()
                .insert(repo.to_string());
            Ok(())
        }

        fn remove_membership(&self, digest: &Digest, repo: &str) -> Result<bool, RefIndexError> {
            let mut st = self.state.lock().unwrap();
            let removed = st
                .memberships
                .get_mut(&digest.as_str())
                .map(|set| set.remove(repo))
                .unwrap_or(false);
            Ok(removed)
        }

        fn has_any_repo_membership(&self, digest: &Digest) -> Result<bool, RefIndexError> {
            let st = self.state.lock().unwrap();
            Ok(st
                .memberships
                .get(&digest.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false))
        }

        fn get_membership_count(&self, digest: &Digest) -> Result<usize, RefIndexError> {
            let st = self.state.lock().unwrap();
            Ok(st
                .memberships
                .get(&digest.as_str())
                .map(|s| s.len())
                .unwrap_or(0))
        }

        fn check_health(&self) -> Result<(), RefIndexError> {
            let st = self.state.lock().unwrap();
            if st.dirty {
                return Err(RefIndexError::Corrupt("index is dirty".to_string()));
            }
            Ok(())
        }

        fn mark_dirty(&self) -> Result<(), RefIndexError> {
            self.state.lock().unwrap().dirty = true;
            Ok(())
        }

        fn mark_ready(&self) -> Result<(), RefIndexError> {
            self.state.lock().unwrap().dirty = false;
            Ok(())
        }

        fn flush(&self) -> Result<(), RefIndexError> {
            Ok(())
        }

        fn is_blob_referenced(&self, digest: &Digest) -> Result<bool, RefIndexError> {
            let st = self.state.lock().unwrap();
            Ok(st.referenced.contains(&digest.as_str()))
        }

        fn on_tag_deleted(&self, _repo: &str, _tag: &str) -> Result<(), RefIndexError> {
            Ok(())
        }

        fn on_manifest_deleted(&self, _repo: &str, _digest: &Digest) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn ensure_healthy_or_rebuild(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            auto_rebuild_on_corruption: bool,
            rebuild_on_start: bool,
        ) -> Result<(), RefIndexError> {
            if rebuild_on_start || (auto_rebuild_on_corruption && self.check_health().is_err()) {
                self.mark_ready()?;
            }
            self.check_health()
        }

        async fn on_tag_mutation(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            _repo: &str,
            _tag: &str,
            _new_root: &Digest,
            _mutation: &TagMutation,
        ) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn on_tag_set(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            _repo: &str,
            _tag: &str,
            _new_root: &Digest,
            _old_root: Option<Digest>,
        ) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn sync_repo_manifests_and_tags(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            _repo: &str,
        ) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn sync_repo_tags(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            _repo: &str,
        ) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn on_manifest_published(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
            _repo: &str,
            _digest: &Digest,
            _tag: Option<&str>,
        ) -> Result<(), RefIndexError> {
            Ok(())
        }

        async fn rebuild(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
        ) -> Result<(), RefIndexError> {
            self.mark_ready()
        }

        async fn refresh_tag_rooted_conservative(
            &self,
            _storage: &dyn BlobRefIndexStoragePort,
        ) -> Result<TagRootedRefreshStats, RefIndexError> {
            self.check_health()?;
            Ok(TagRootedRefreshStats::default())
        }
    }
}
