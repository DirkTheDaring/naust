//! Concurrency coalescing (singleflight) for pull-through proxy fetches.
//!
//! - [`SingleFlight`]: per-digest mutual exclusion for streaming blob downloads
//!   with RAII [`BlobFlightGuard`] cleanup (cancellation-safe, race-free map
//!   pruning under the lock).
//! - [`ManifestSingleFlight`]: leader-follower coalescing for manifest `GET`
//!   and conditional `HEAD` revalidations using `tokio::sync::watch`. If a
//!   leader is cancelled mid-flight, [`ManifestLeaderGuard::drop`] removes the
//!   entry and wakes followers to elect a new leader.

use crate::upstream::{FetchManifestResult, ProxyError};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(super) struct SingleFlight {
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

pub(super) struct BlobFlightGuard {
    singleflight: Arc<SingleFlight>,
    key: String,
    arc: Arc<tokio::sync::Mutex<()>>,
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for BlobFlightGuard {
    fn drop(&mut self) {
        drop(self._guard.take());
        let mut map = self
            .singleflight
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if Arc::strong_count(&self.arc) == 2
            && let Some(existing) = map.get(&self.key)
            && Arc::ptr_eq(existing, &self.arc)
        {
            map.remove(&self.key);
        }
    }
}

impl SingleFlight {
    pub(super) async fn lock_key(self: &Arc<Self>, key: &str) -> BlobFlightGuard {
        let key_string = key.to_string();
        let arc = {
            let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(key_string.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = arc.clone().lock_owned().await;
        BlobFlightGuard {
            singleflight: Arc::clone(self),
            key: key_string,
            arc,
            _guard: Some(guard),
        }
    }
}

pub(super) type ManifestFlightResult = Result<FetchManifestResult, ProxyError>;

pub(super) struct ManifestFlightEntry {
    id: u64,
    rx: tokio::sync::watch::Receiver<Option<ManifestFlightResult>>,
}

#[derive(Default)]
pub(super) struct ManifestSingleFlight {
    next_id: AtomicU64,
    pub(super) in_flight: std::sync::Mutex<HashMap<String, ManifestFlightEntry>>,
}

pub(super) enum ManifestFlightRole {
    Leader(ManifestLeaderGuard),
    Follower(tokio::sync::watch::Receiver<Option<ManifestFlightResult>>),
}

pub(super) struct ManifestLeaderGuard {
    sf: Arc<ManifestSingleFlight>,
    key: String,
    id: u64,
    tx: Option<tokio::sync::watch::Sender<Option<ManifestFlightResult>>>,
}

impl ManifestLeaderGuard {
    pub(super) fn finish(mut self, result: ManifestFlightResult) -> ManifestFlightResult {
        {
            let mut map = self.sf.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key).is_some_and(|e| e.id == self.id) {
                map.remove(&self.key);
            }
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result.clone()));
        }
        result
    }
}

impl Drop for ManifestLeaderGuard {
    fn drop(&mut self) {
        if self.tx.is_some() {
            let mut map = self.sf.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key).is_some_and(|e| e.id == self.id) {
                map.remove(&self.key);
            }
            drop(self.tx.take());
        }
    }
}

impl ManifestSingleFlight {
    pub(super) fn join_or_lead(self: &Arc<Self>, key: &str) -> ManifestFlightRole {
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            return ManifestFlightRole::Follower(entry.rx.clone());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::watch::channel(None);
        map.insert(key.to_string(), ManifestFlightEntry { id, rx });
        ManifestFlightRole::Leader(ManifestLeaderGuard {
            sf: Arc::clone(self),
            key: key.to_string(),
            id,
            tx: Some(tx),
        })
    }
}
