//! Persistent, non-blocking, bounded OCI & Admin Activity / Audit Log backed by `redb 5`.
//!
//! Lives in the outer server ring so `crates/naust-core` and `crates/naust-auth` stay pure.
//! Recording an event uses `mpsc::Sender::try_send` and never blocks or fails an OCI or admin
//! request; a single background writer assigns strictly monotonic `u64` IDs, batches commits
//! via `tokio::task::spawn_blocking`, and enforces `max_events` + `retention_days` pruning.

use crate::config::AuditLogConfig;
use crate::http_api::handlers::format_rfc3339;
use http::HeaderMap;
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

const AUDIT_EVENTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("audit_events");
const MAX_BATCH_SIZE: usize = 256;
const AGE_PRUNE_INTERVAL_SECS: u64 = 60;
const CLOCK_SKEW_GUARD_SECS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuditOperation {
    #[serde(rename = "pull")]
    Pull,
    #[serde(rename = "push")]
    Push,
    #[serde(rename = "delete_tag")]
    DeleteTag,
    #[serde(rename = "delete_manifest")]
    DeleteManifest,
    #[serde(rename = "admin.user_create")]
    AdminUserCreate,
    #[serde(rename = "admin.user_update")]
    AdminUserUpdate,
    #[serde(rename = "admin.user_delete")]
    AdminUserDelete,
    #[serde(rename = "admin.group_create")]
    AdminGroupCreate,
    #[serde(rename = "admin.group_update")]
    AdminGroupUpdate,
    #[serde(rename = "admin.group_delete")]
    AdminGroupDelete,
    #[serde(rename = "admin.robot_create")]
    AdminRobotCreate,
    #[serde(rename = "admin.robot_update")]
    AdminRobotUpdate,
    #[serde(rename = "admin.robot_rotate")]
    AdminRobotRotate,
    #[serde(rename = "admin.robot_delete")]
    AdminRobotDelete,
    #[serde(rename = "admin.visibility_update")]
    AdminVisibilityUpdate,
    #[serde(rename = "admin.proxy_create")]
    AdminProxyCreate,
    #[serde(rename = "admin.proxy_update")]
    AdminProxyUpdate,
    #[serde(rename = "admin.proxy_delete")]
    AdminProxyDelete,
    #[serde(rename = "admin.proxy_purge")]
    AdminProxyPurge,
    #[serde(rename = "admin.proxy_repos_update")]
    AdminProxyReposUpdate,
    #[serde(rename = "admin.gc_plan")]
    AdminGcPlan,
    #[serde(rename = "admin.gc_quarantine")]
    AdminGcQuarantine,
    #[serde(rename = "admin.gc_delete")]
    AdminGcDelete,
    #[serde(rename = "admin.project_create")]
    AdminProjectCreate,
    #[serde(rename = "admin.project_update")]
    AdminProjectUpdate,
    #[serde(rename = "admin.project_delete")]
    AdminProjectDelete,
    #[serde(rename = "admin.policy_update")]
    AdminPolicyUpdate,
    #[serde(rename = "admin.immutability_update")]
    AdminImmutabilityUpdate,
    #[serde(rename = "admin.retention_update")]
    AdminRetentionUpdate,
    #[serde(rename = "admin.retention_run")]
    AdminRetentionRun,
    #[serde(rename = "admin.quota_update")]
    AdminQuotaUpdate,
}

impl AuditOperation {
    pub const ALL: &'static [AuditOperation] = &[
        Self::Pull,
        Self::Push,
        Self::DeleteTag,
        Self::DeleteManifest,
        Self::AdminUserCreate,
        Self::AdminUserUpdate,
        Self::AdminUserDelete,
        Self::AdminGroupCreate,
        Self::AdminGroupUpdate,
        Self::AdminGroupDelete,
        Self::AdminRobotCreate,
        Self::AdminRobotUpdate,
        Self::AdminRobotRotate,
        Self::AdminRobotDelete,
        Self::AdminVisibilityUpdate,
        Self::AdminProxyCreate,
        Self::AdminProxyUpdate,
        Self::AdminProxyDelete,
        Self::AdminProxyPurge,
        Self::AdminProxyReposUpdate,
        Self::AdminGcPlan,
        Self::AdminGcQuarantine,
        Self::AdminGcDelete,
        Self::AdminProjectCreate,
        Self::AdminProjectUpdate,
        Self::AdminProjectDelete,
        Self::AdminPolicyUpdate,
        Self::AdminImmutabilityUpdate,
        Self::AdminRetentionUpdate,
        Self::AdminRetentionRun,
        Self::AdminQuotaUpdate,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::DeleteTag => "delete_tag",
            Self::DeleteManifest => "delete_manifest",
            Self::AdminUserCreate => "admin.user_create",
            Self::AdminUserUpdate => "admin.user_update",
            Self::AdminUserDelete => "admin.user_delete",
            Self::AdminGroupCreate => "admin.group_create",
            Self::AdminGroupUpdate => "admin.group_update",
            Self::AdminGroupDelete => "admin.group_delete",
            Self::AdminRobotCreate => "admin.robot_create",
            Self::AdminRobotUpdate => "admin.robot_update",
            Self::AdminRobotRotate => "admin.robot_rotate",
            Self::AdminRobotDelete => "admin.robot_delete",
            Self::AdminVisibilityUpdate => "admin.visibility_update",
            Self::AdminProxyCreate => "admin.proxy_create",
            Self::AdminProxyUpdate => "admin.proxy_update",
            Self::AdminProxyDelete => "admin.proxy_delete",
            Self::AdminProxyPurge => "admin.proxy_purge",
            Self::AdminProxyReposUpdate => "admin.proxy_repos_update",
            Self::AdminGcPlan => "admin.gc_plan",
            Self::AdminGcQuarantine => "admin.gc_quarantine",
            Self::AdminGcDelete => "admin.gc_delete",
            Self::AdminProjectCreate => "admin.project_create",
            Self::AdminProjectUpdate => "admin.project_update",
            Self::AdminProjectDelete => "admin.project_delete",
            Self::AdminPolicyUpdate => "admin.policy_update",
            Self::AdminImmutabilityUpdate => "admin.immutability_update",
            Self::AdminRetentionUpdate => "admin.retention_update",
            Self::AdminRetentionRun => "admin.retention_run",
            Self::AdminQuotaUpdate => "admin.quota_update",
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::Pull | Self::Push | Self::DeleteTag | Self::DeleteManifest => "artifact",
            _ => "admin",
        }
    }

    pub const fn is_delete(self) -> bool {
        matches!(self, Self::DeleteTag | Self::DeleteManifest)
    }
}

/// Lock-free, statically bounded Prometheus counters for the audit log.
pub struct AuditMetrics {
    recorded: [AtomicU64; AuditOperation::ALL.len()],
    dropped: AtomicU64,
}

impl Default for AuditMetrics {
    fn default() -> Self {
        Self {
            recorded: std::array::from_fn(|_| AtomicU64::new(0)),
            dropped: AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for AuditMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditMetrics")
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

impl AuditMetrics {
    pub fn inc_recorded(&self, op: AuditOperation) {
        self.recorded[op.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn recorded_count(&self, op: AuditOperation) -> u64 {
        self.recorded[op.index()].load(Ordering::Relaxed)
    }

    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Unassigned event submitted by OCI or admin handlers.
#[derive(Clone, Debug)]
pub struct AuditEventInput {
    pub operation: AuditOperation,
    pub actor: String,
    pub org: Option<String>,
    pub repo: Option<String>,
    pub reference: Option<String>,
    pub digest: Option<String>,
    pub size_bytes: Option<u64>,
    pub via_proxy: Option<String>,
    pub cache_hit: Option<bool>,
    pub source_ip: Option<String>,
    pub detail: Option<String>,
    pub timestamp_unix: u64,
}

impl AuditEventInput {
    pub fn new(operation: AuditOperation, actor: impl Into<String>) -> Self {
        Self {
            operation,
            actor: actor.into(),
            org: None,
            repo: None,
            reference: None,
            digest: None,
            size_bytes: None,
            via_proxy: None,
            cache_hit: None,
            source_ip: None,
            detail: None,
            timestamp_unix: now_unix_secs(),
        }
    }
}

/// Compact record persisted in `redb` keyed by `id: u64`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAuditEvent {
    timestamp_unix: u64,
    operation: AuditOperation,
    actor: String,
    org: Option<String>,
    repo: Option<String>,
    reference: Option<String>,
    digest: Option<String>,
    size_bytes: Option<u64>,
    via_proxy: Option<String>,
    cache_hit: Option<bool>,
    source_ip: Option<String>,
    detail: Option<String>,
}

/// Public JSON representation returned by `GET /_admin/audit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: u64,
    pub timestamp: String,
    pub operation: String,
    pub category: String,
    pub actor: String,
    pub org: Option<String>,
    pub repo: Option<String>,
    pub reference: Option<String>,
    pub digest: Option<String>,
    pub size_bytes: Option<u64>,
    pub via_proxy: Option<String>,
    pub cache_hit: Option<bool>,
    pub source_ip: Option<String>,
    pub detail: Option<String>,
}

impl StoredAuditEvent {
    fn into_public(self, id: u64) -> AuditEvent {
        AuditEvent {
            id,
            timestamp: format_rfc3339(self.timestamp_unix),
            operation: self.operation.as_str().to_string(),
            category: self.operation.category().to_string(),
            actor: self.actor,
            org: self.org,
            repo: self.repo,
            reference: self.reference,
            digest: self.digest,
            size_bytes: self.size_bytes,
            via_proxy: self.via_proxy,
            cache_hit: self.cache_hit,
            source_ip: self.source_ip,
            detail: self.detail,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AuditQuery {
    pub limit: usize,
    pub before_id: Option<u64>,
    pub op: Option<String>,
    pub actor: Option<String>,
    pub org: Option<String>,
    pub repo: Option<String>,
    pub q: Option<String>,
    pub from_unix: Option<u64>,
    pub to_unix: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AuditQueryPage {
    pub events: Vec<AuditEvent>,
    pub has_more: bool,
}

enum WriterMsg {
    Event(Box<AuditEventInput>),
    Flush(oneshot::Sender<()>),
}

pub struct AuditLogWriter {
    db: Arc<std::sync::RwLock<Database>>,
    path: std::path::PathBuf,
    rx: mpsc::Receiver<WriterMsg>,
    next_id: u64,
    max_events: u64,
    retention_days: u64,
    max_bytes: Option<u64>,
    last_size_compact_unix: u64,
}

#[derive(Clone)]
pub struct AuditLogService {
    db: Arc<std::sync::RwLock<Database>>,
    tx: mpsc::Sender<WriterMsg>,
    metrics: Arc<AuditMetrics>,
    trust_proxy_headers: bool,
    trusted_proxies: Vec<ipnet::IpNet>,
}

impl AuditLogService {
    /// Opens or creates the `redb 5` audit database, initializes the table, sets `0600`
    /// permissions on Unix, and returns the service handle plus its single background writer.
    pub fn open(cfg: &AuditLogConfig) -> Result<(Arc<Self>, AuditLogWriter), String> {
        Self::open_with_trusted_proxies(cfg, Vec::new())
    }

    pub fn open_with_trusted_proxies(
        cfg: &AuditLogConfig,
        trusted_proxies: Vec<ipnet::IpNet>,
    ) -> Result<(Arc<Self>, AuditLogWriter), String> {
        let path = &cfg.path;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create audit log dir {}: {e}", parent.display()))?;
        }

        let mut db = Database::create(path)
            .map_err(|e| format!("failed to open audit log redb {}: {e}", path.display()))?;

        #[cfg(unix)]
        set_owner_only_permissions(path);

        // Ensure the events table exists and read the highest existing key.
        let wtxn = db
            .begin_write()
            .map_err(|e| format!("failed to begin audit log init txn: {e}"))?;
        let last_id = {
            let table = wtxn
                .open_table(AUDIT_EVENTS_TABLE)
                .map_err(|e| format!("failed to open audit_events table: {e}"))?;
            table
                .last()
                .map_err(|e| format!("failed to read last audit_events key: {e}"))?
                .map(|(k, _)| k.value())
                .unwrap_or(0)
        };
        wtxn.commit()
            .map_err(|e| format!("failed to commit audit log init txn: {e}"))?;

        if let Some(max_bytes) = cfg.max_bytes
            && let Err(e) = enforce_max_bytes_and_compact_mut(&mut db, path, max_bytes)
        {
            tracing::warn!(error = %e, "startup audit.redb max_bytes compaction failed");
        }

        let db = Arc::new(std::sync::RwLock::new(db));
        let cap = cfg.channel_capacity.max(1);
        let (tx, rx) = mpsc::channel(cap);
        let metrics = Arc::new(AuditMetrics::default());

        let svc = Arc::new(Self {
            db: Arc::clone(&db),
            tx,
            metrics,
            trust_proxy_headers: cfg.trust_proxy_headers,
            trusted_proxies,
        });
        let writer = AuditLogWriter {
            db,
            path: path.clone(),
            rx,
            next_id: last_id.saturating_add(1),
            max_events: cfg.max_events.max(1),
            retention_days: cfg.retention_days.max(1),
            max_bytes: cfg.max_bytes,
            last_size_compact_unix: 0,
        };
        Ok((svc, writer))
    }

    pub fn metrics(&self) -> &Arc<AuditMetrics> {
        &self.metrics
    }

    pub fn trust_proxy_headers(&self) -> bool {
        self.trust_proxy_headers
    }

    /// Extracts client `source_ip` using this service's configured proxy-header policy
    /// so HTTP handlers do not need to read `state.config` directly.
    pub fn extract_source_ip_for_request(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
    ) -> Option<String> {
        extract_source_ip(
            headers,
            peer_ip,
            self.trust_proxy_headers,
            &self.trusted_proxies,
        )
    }

    /// Non-blocking enqueue. Never blocks or fails the caller.
    pub fn record(&self, input: AuditEventInput) {
        let op = input.operation;
        match self.tx.try_send(WriterMsg::Event(Box::new(input))) {
            Ok(()) => self.metrics.inc_recorded(op),
            Err(_) => {
                self.metrics.inc_dropped();
                tracing::warn!(
                    operation = op.as_str(),
                    "audit log channel full or closed; dropping event"
                );
            }
        }
    }

    /// Waits until all events enqueued before this call have been persisted to `redb`.
    /// Intended for tests and graceful shutdown verification.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(WriterMsg::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Reverse-chronological paginated query executed inside `spawn_blocking`.
    pub async fn query(&self, filter: AuditQuery) -> Result<AuditQueryPage, String> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let guard = db
                .read()
                .map_err(|_| "audit log db lock poisoned".to_string())?;
            query_redb(&guard, &filter)
        })
        .await
        .map_err(|e| format!("audit query task failed: {e}"))?
    }
}

impl AuditLogWriter {
    /// Runs the single background writer loop until `shutdown` fires or all senders drop,
    /// draining any remaining buffered events before returning.
    pub async fn run(mut self, shutdown: tokio_util::sync::CancellationToken) {
        let mut last_age_prune_unix: u64 = 0;

        loop {
            let first = tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    self.drain_and_flush(&mut last_age_prune_unix, true).await;
                    return;
                }
                msg = self.rx.recv() => match msg {
                    Some(m) => m,
                    None => return,
                }
            };

            let mut batch: Vec<AuditEventInput> = Vec::with_capacity(32);
            let mut flushers: Vec<oneshot::Sender<()>> = Vec::new();
            match first {
                WriterMsg::Event(ev) => batch.push(*ev),
                WriterMsg::Flush(tx) => flushers.push(tx),
            }

            while batch.len() < MAX_BATCH_SIZE {
                match self.rx.try_recv() {
                    Ok(WriterMsg::Event(ev)) => batch.push(*ev),
                    Ok(WriterMsg::Flush(tx)) => flushers.push(tx),
                    Err(_) => break,
                }
            }

            if !batch.is_empty() {
                let now = now_unix_secs();
                let do_age_prune =
                    now.saturating_sub(last_age_prune_unix) >= AGE_PRUNE_INTERVAL_SECS;
                if do_age_prune {
                    last_age_prune_unix = now;
                }
                self.commit_batch(batch, now, do_age_prune).await;
            }

            for tx in flushers {
                let _ = tx.send(());
            }
        }
    }

    async fn drain_and_flush(&mut self, last_age_prune_unix: &mut u64, force_prune: bool) {
        let mut batch: Vec<AuditEventInput> = Vec::new();
        let mut flushers: Vec<oneshot::Sender<()>> = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WriterMsg::Event(ev) => batch.push(*ev),
                WriterMsg::Flush(tx) => flushers.push(tx),
            }
        }
        if !batch.is_empty() {
            let now = now_unix_secs();
            if force_prune {
                *last_age_prune_unix = now;
            }
            self.commit_batch(batch, now, force_prune).await;
        }
        for tx in flushers {
            let _ = tx.send(());
        }
    }

    async fn commit_batch(
        &mut self,
        batch: Vec<AuditEventInput>,
        now_unix: u64,
        do_age_prune: bool,
    ) {
        const SIZE_COMPACT_COOLDOWN_SECS: u64 = 60;

        let db = Arc::clone(&self.db);
        let path = self.path.clone();
        let start_id = self.next_id;
        let max_events = self.max_events;
        let retention_days = self.retention_days;
        let max_bytes = self.max_bytes;
        let allow_size_compact = max_bytes.is_some()
            && (self.last_size_compact_unix == 0
                || now_unix.saturating_sub(self.last_size_compact_unix)
                    >= SIZE_COMPACT_COOLDOWN_SECS);
        let batch_len = batch.len() as u64;

        let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
            {
                let guard = db
                    .read()
                    .map_err(|_| "audit log db lock poisoned".to_string())?;
                write_batch_and_prune(
                    &guard,
                    start_id,
                    batch,
                    max_events,
                    retention_days,
                    now_unix,
                    do_age_prune,
                )?;
            }
            if allow_size_compact
                && let Some(limit) = max_bytes
                && std::fs::metadata(&path)
                    .map(|m| m.len() > limit)
                    .unwrap_or(false)
            {
                match db.write() {
                    Ok(mut guard) => {
                        if let Err(e) = enforce_max_bytes_and_compact_mut(&mut guard, &path, limit)
                        {
                            tracing::warn!(
                                error = %e,
                                "audit log max_bytes compaction failed after batch commit"
                            );
                        } else {
                            return Ok(true);
                        }
                    }
                    Err(_) => {
                        tracing::warn!("audit log db lock poisoned during max_bytes compaction");
                    }
                }
            }
            Ok(false)
        })
        .await;

        match res {
            Ok(Ok(did_compact)) => {
                self.next_id = self.next_id.saturating_add(batch_len);
                if did_compact {
                    self.last_size_compact_unix = now_unix;
                }
            }
            Ok(Err(e)) => {
                tracing::error!(error = %e, "audit log redb batch write failed");
            }
            Err(e) => {
                tracing::error!(error = %e, "audit log writer blocking task panicked");
            }
        }
    }
}

/// Prunes oldest entries in 20% increments and physically compacts `audit.redb`
/// when its on-disk size exceeds `max_bytes`.
fn enforce_max_bytes_and_compact_mut(
    db: &mut Database,
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<(), String> {
    const MAX_PASSES: usize = 3;

    let before_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if before_bytes <= max_bytes {
        return Ok(());
    }

    let mut total_pruned: u64 = 0;
    for _ in 0..MAX_PASSES {
        let current_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if current_bytes <= max_bytes {
            break;
        }

        let wtxn = db
            .begin_write()
            .map_err(|e| format!("size prune begin_write failed: {e}"))?;
        let pruned_this_pass = {
            let mut table = wtxn
                .open_table(AUDIT_EVENTS_TABLE)
                .map_err(|e| format!("size prune open_table failed: {e}"))?;
            let total = table
                .len()
                .map_err(|e| format!("size prune table.len failed: {e}"))?;
            if total <= 1 {
                0
            } else {
                let to_drop = (total.div_ceil(5)).max(1).min(total - 1) as usize;
                let mut keys = Vec::with_capacity(to_drop);
                for entry in table
                    .iter()
                    .map_err(|e| format!("size prune table.iter failed: {e}"))?
                    .take(to_drop)
                {
                    let (k, _) = entry.map_err(|e| format!("size prune iter item failed: {e}"))?;
                    keys.push(k.value());
                }
                for k in &keys {
                    table
                        .remove(*k)
                        .map_err(|e| format!("size prune remove failed: {e}"))?;
                }
                keys.len() as u64
            }
        };
        wtxn.commit()
            .map_err(|e| format!("size prune commit failed: {e}"))?;
        total_pruned = total_pruned.saturating_add(pruned_this_pass);

        let _ = db
            .compact(redb::CompactionMode::Balanced)
            .map_err(|e| format!("audit log redb compact failed: {e}"))?;

        if pruned_this_pass == 0 {
            break;
        }
    }

    let after_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    tracing::info!(
        before_bytes,
        after_bytes,
        max_bytes,
        pruned_events = total_pruned,
        "compacted audit.redb to enforce max_bytes"
    );
    Ok(())
}

fn write_batch_and_prune(
    db: &Database,
    start_id: u64,
    batch: Vec<AuditEventInput>,
    max_events: u64,
    retention_days: u64,
    now_unix: u64,
    do_age_prune: bool,
) -> Result<(), String> {
    let wtxn = db
        .begin_write()
        .map_err(|e| format!("begin_write failed: {e}"))?;
    {
        let mut table = wtxn
            .open_table(AUDIT_EVENTS_TABLE)
            .map_err(|e| format!("open_table failed: {e}"))?;

        let mut id = start_id;
        for ev in batch {
            let stored = StoredAuditEvent {
                timestamp_unix: ev.timestamp_unix,
                operation: ev.operation,
                actor: ev.actor,
                org: ev.org,
                repo: ev.repo,
                reference: ev.reference,
                digest: ev.digest,
                size_bytes: ev.size_bytes,
                via_proxy: ev.via_proxy,
                cache_hit: ev.cache_hit,
                source_ip: ev.source_ip,
                detail: ev.detail,
            };
            let bytes =
                serde_json::to_vec(&stored).map_err(|e| format!("serialize failed: {e}"))?;
            table
                .insert(id, bytes.as_slice())
                .map_err(|e| format!("insert failed: {e}"))?;
            id = id.saturating_add(1);
        }

        // Cap pruning: keep at most `max_events` newest entries.
        let total = table.len().map_err(|e| format!("table.len failed: {e}"))?;
        if total > max_events {
            let excess = (total - max_events) as usize;
            let mut to_remove: Vec<u64> = Vec::with_capacity(excess);
            for entry in table
                .iter()
                .map_err(|e| format!("table.iter failed: {e}"))?
                .take(excess)
            {
                let (k, _) = entry.map_err(|e| format!("iter item failed: {e}"))?;
                to_remove.push(k.value());
            }
            for k in to_remove {
                table
                    .remove(k)
                    .map_err(|e| format!("prune remove failed: {e}"))?;
            }
        }

        // Age-based pruning: remove oldest entries older than `retention_days`.
        if do_age_prune {
            let cutoff = now_unix.saturating_sub(retention_days.saturating_mul(86_400));
            let mut expired_keys: Vec<u64> = Vec::new();
            for entry in table
                .iter()
                .map_err(|e| format!("table.iter failed: {e}"))?
            {
                let (k, v) = entry.map_err(|e| format!("iter item failed: {e}"))?;
                if let Ok(ev) = serde_json::from_slice::<StoredAuditEvent>(v.value()) {
                    if ev.timestamp_unix < cutoff {
                        expired_keys.push(k.value());
                    } else if ev.timestamp_unix > cutoff.saturating_add(CLOCK_SKEW_GUARD_SECS) {
                        break;
                    }
                }
            }
            for k in expired_keys {
                table
                    .remove(k)
                    .map_err(|e| format!("age prune remove failed: {e}"))?;
            }
        }
    }
    wtxn.commit().map_err(|e| format!("commit failed: {e}"))?;
    Ok(())
}

fn query_redb(db: &Database, filter: &AuditQuery) -> Result<AuditQueryPage, String> {
    let limit = filter.limit.clamp(1, 100);
    let rtxn = db
        .begin_read()
        .map_err(|e| format!("begin_read failed: {e}"))?;
    let table = rtxn
        .open_table(AUDIT_EVENTS_TABLE)
        .map_err(|e| format!("open_table failed: {e}"))?;

    let op_lower = filter.op.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let actor_lower = filter
        .actor
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let org_exact = filter
        .org
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let repo_filter = filter
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let q_lower = filter
        .q
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let iter = match filter.before_id {
        Some(before) => table
            .range(..before)
            .map_err(|e| format!("range failed: {e}"))?,
        None => table.range(..).map_err(|e| format!("range failed: {e}"))?,
    };

    let mut matched: Vec<AuditEvent> = Vec::with_capacity(limit + 1);
    for entry in iter.rev() {
        let (k, v) = entry.map_err(|e| format!("iter item failed: {e}"))?;
        let id = k.value();
        let Ok(stored) = serde_json::from_slice::<StoredAuditEvent>(v.value()) else {
            continue;
        };

        // Early-stop with 60s NTP clock-skew guard.
        if let Some(from) = filter.from_unix {
            if stored.timestamp_unix.saturating_add(CLOCK_SKEW_GUARD_SECS) < from {
                break;
            }
            if stored.timestamp_unix < from {
                continue;
            }
        }
        if let Some(to) = filter.to_unix
            && stored.timestamp_unix > to
        {
            continue;
        }

        if let Some(ref op) = op_lower
            && !matches_op_filter(stored.operation, op)
        {
            continue;
        }

        if let Some(ref actor_q) = actor_lower
            && !stored.actor.to_ascii_lowercase().contains(actor_q)
        {
            continue;
        }

        if let Some(org) = org_exact
            && stored.org.as_deref() != Some(org)
        {
            continue;
        }

        if let Some(repo_q) = repo_filter
            && !matches_repo_filter(stored.repo.as_deref(), repo_q)
        {
            continue;
        }

        if let Some(ref q) = q_lower
            && !matches_search_query(&stored, q)
        {
            continue;
        }

        matched.push(stored.into_public(id));
        if matched.len() > limit {
            break;
        }
    }

    let has_more = matched.len() > limit;
    if has_more {
        matched.truncate(limit);
    }

    Ok(AuditQueryPage {
        events: matched,
        has_more,
    })
}

fn matches_op_filter(op: AuditOperation, filter: &str) -> bool {
    match filter {
        "" => true,
        "artifact" => op.category() == "artifact",
        "admin" => op.category() == "admin",
        "delete" => op.is_delete(),
        other => op.as_str() == other,
    }
}

/// Segment-aware prefix matching so `acme/app` matches `acme/app` and `acme/app/sub`
/// without falsely matching sibling `acme/app-v2`.
fn matches_repo_filter(event_repo: Option<&str>, query: &str) -> bool {
    let Some(repo) = event_repo else {
        return false;
    };
    if query.ends_with('/') {
        return repo.starts_with(query);
    }
    repo == query || (repo.starts_with(query) && repo.as_bytes().get(query.len()) == Some(&b'/'))
}

fn matches_search_query(ev: &StoredAuditEvent, q_lower: &str) -> bool {
    if ev.actor.to_ascii_lowercase().contains(q_lower) || ev.operation.as_str().contains(q_lower) {
        return true;
    }
    if ev
        .repo
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains(q_lower))
    {
        return true;
    }
    if ev
        .reference
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains(q_lower))
    {
        return true;
    }
    if ev
        .digest
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains(q_lower))
    {
        return true;
    }
    if ev
        .detail
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains(q_lower))
    {
        return true;
    }
    false
}

/// Derives the top-level org/namespace segment from a repo name or visibility prefix.
/// Returns `None` for single-segment root repos (e.g. `"alpine"`) or empty strings.
pub fn derive_org(repo_or_prefix: &str) -> Option<String> {
    let trimmed = repo_or_prefix.trim().trim_start_matches('/');
    let (first, _) = trimmed.split_once('/')?;
    if first.is_empty() || first == "*" {
        None
    } else {
        Some(first.to_string())
    }
}

/// Extracts client IP using peer `SocketAddr` by default.
///
/// When `trust_proxy_headers = true` AND the peer IP is trusted (loopback, in
/// `trusted_proxies`, or `None` in unit tests):
/// 1. Prefer `X-Real-IP` (overwritten by reverse proxies like Traefik with the true client IP).
/// 2. Otherwise walk `X-Forwarded-For` from **right to left** (`rsplit(',')`), skipping
///    loopback / `trusted_proxies` hops and returning the rightmost untrusted IP — never the
///    attacker-controlled leftmost value.
pub fn extract_source_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trust_proxy_headers: bool,
    trusted_proxies: &[ipnet::IpNet],
) -> Option<String> {
    let is_trusted_hop = |ip: IpAddr| -> bool {
        ip.is_loopback() || trusted_proxies.iter().any(|net| net.contains(&ip))
    };

    let peer_is_trusted = match peer_ip {
        Some(ip) => is_trusted_hop(ip),
        None => true, // unit tests without ConnectInfo
    };

    if trust_proxy_headers && peer_is_trusted {
        if let Some(xri) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            && let Ok(ip) = xri.parse::<IpAddr>()
        {
            return Some(ip.to_string());
        }
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let mut last_valid: Option<IpAddr> = None;
            for part in xff.rsplit(',').map(str::trim) {
                if let Ok(ip) = part.parse::<IpAddr>() {
                    last_valid = Some(ip);
                    if !is_trusted_hop(ip) {
                        return Some(ip.to_string());
                    }
                }
            }
            if let Some(ip) = last_valid {
                return Some(ip.to_string());
            }
        }
    }
    peer_ip.map(|ip| ip.to_string())
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_cfg(dir: &TempDir) -> AuditLogConfig {
        AuditLogConfig {
            enabled: true,
            path: dir.path().join("audit.redb"),
            max_events: 1000,
            retention_days: 90,
            max_bytes: None,
            channel_capacity: 64,
            trust_proxy_headers: false,
        }
    }

    #[test]
    fn derive_org_and_repo_filter_segment_boundaries() {
        assert_eq!(derive_org("acme/app"), Some("acme".to_string()));
        assert_eq!(derive_org("acme/team/app"), Some("acme".to_string()));
        assert_eq!(derive_org("acme/"), Some("acme".to_string()));
        assert_eq!(derive_org("alpine"), None);
        assert_eq!(derive_org("*"), None);

        assert!(matches_repo_filter(Some("acme/app"), "acme/app"));
        assert!(matches_repo_filter(Some("acme/app/sub"), "acme/app"));
        assert!(!matches_repo_filter(Some("acme/app-v2"), "acme/app"));
        assert!(matches_repo_filter(Some("acme/app"), "acme/"));
        assert!(!matches_repo_filter(Some("acme2/app"), "acme/"));
    }

    #[test]
    fn extract_source_ip_respects_trust_proxy_headers() {
        let mut headers = HeaderMap::new();
        // Attacker sent spoofed 1.2.3.4; Traefik appended real client 203.0.113.5, then proxy 10.0.0.1.
        headers.insert(
            "x-forwarded-for",
            "1.2.3.4, 203.0.113.5, 10.0.0.1".parse().unwrap(),
        );
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let untrusted_peer: IpAddr = "198.51.100.99".parse().unwrap();
        let trusted: Vec<ipnet::IpNet> = vec!["10.0.0.0/8".parse().unwrap()];

        // Disabled -> peer IP
        assert_eq!(
            extract_source_ip(&headers, Some(loopback), false, &trusted).as_deref(),
            Some("127.0.0.1")
        );
        // Enabled + loopback peer -> rightmost untrusted IP (203.0.113.5, NOT spoofed 1.2.3.4!)
        assert_eq!(
            extract_source_ip(&headers, Some(loopback), true, &trusted).as_deref(),
            Some("203.0.113.5")
        );
        // Enabled + untrusted direct peer -> ignore forged XFF, return real peer IP!
        assert_eq!(
            extract_source_ip(&headers, Some(untrusted_peer), true, &trusted).as_deref(),
            Some("198.51.100.99")
        );
        // X-Real-IP takes precedence over XFF when peer is trusted
        headers.insert("x-real-ip", "198.51.100.42".parse().unwrap());
        assert_eq!(
            extract_source_ip(&headers, Some(loopback), true, &trusted).as_deref(),
            Some("198.51.100.42")
        );
    }

    #[tokio::test]
    async fn monotonic_ids_filtering_cursor_pagination_and_pruning() {
        let dir = TempDir::new().unwrap();
        let mut cfg = test_cfg(&dir);
        cfg.max_events = 5;
        cfg.retention_days = 7;

        let (svc, writer) = AuditLogService::open(&cfg).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(writer.run(token.clone()));

        let now = now_unix_secs();
        // Record 7 events (oldest 2 should be pruned by max_events = 5)
        for i in 0..7u64 {
            let mut ev = AuditEventInput::new(
                if i % 2 == 0 {
                    AuditOperation::Pull
                } else {
                    AuditOperation::Push
                },
                format!("user:u{i}"),
            );
            ev.org = Some(if i < 5 { "acme" } else { "beta" }.to_string());
            ev.repo = Some(if i < 5 { "acme/app" } else { "beta/svc" }.to_string());
            ev.reference = Some(format!("v{i}"));
            ev.timestamp_unix = now - (10 - i);
            svc.record(ev);
        }
        svc.flush().await;

        let page1 = svc
            .query(AuditQuery {
                limit: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page1.events.len(), 2);
        assert!(page1.has_more);
        assert_eq!(page1.events[0].id, 7);
        assert_eq!(page1.events[1].id, 6);

        let page2 = svc
            .query(AuditQuery {
                limit: 10,
                before_id: Some(6),
                ..Default::default()
            })
            .await
            .unwrap();
        // IDs 1 and 2 were pruned by max_events=5 -> remaining before 6 are 5, 4, 3.
        let ids: Vec<u64> = page2.events.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![5, 4, 3]);
        assert!(!page2.has_more);

        // Filter by org
        let acme = svc
            .query(AuditQuery {
                limit: 10,
                org: Some("acme".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(acme.events.len(), 3);

        token.cancel();
        handle.await.unwrap();
        drop(svc);

        // Reopen DB: next_id must continue monotonically at 8!
        let (svc2, writer2) = AuditLogService::open(&cfg).unwrap();
        let token2 = tokio_util::sync::CancellationToken::new();
        let handle2 = tokio::spawn(writer2.run(token2.clone()));
        svc2.record(AuditEventInput::new(
            AuditOperation::DeleteTag,
            "user:dietmar",
        ));
        svc2.flush().await;

        let latest = svc2
            .query(AuditQuery {
                limit: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(latest.events[0].id, 8);
        assert_eq!(latest.events[0].operation, "delete_tag");

        token2.cancel();
        handle2.await.unwrap();
    }

    #[tokio::test]
    async fn non_blocking_drop_increments_metric_when_channel_full() {
        let dir = TempDir::new().unwrap();
        let mut cfg = test_cfg(&dir);
        cfg.channel_capacity = 2;

        // Open without spawning writer so channel fills deterministically.
        let (svc, _writer) = AuditLogService::open(&cfg).unwrap();
        svc.record(AuditEventInput::new(AuditOperation::Pull, "anonymous"));
        svc.record(AuditEventInput::new(AuditOperation::Pull, "anonymous"));
        svc.record(AuditEventInput::new(AuditOperation::Pull, "anonymous"));

        assert_eq!(svc.metrics().recorded_count(AuditOperation::Pull), 2);
        assert_eq!(svc.metrics().dropped_total(), 1);
    }

    #[tokio::test]
    async fn age_based_retention_pruning_and_time_window_query() {
        let dir = TempDir::new().unwrap();
        let mut cfg = test_cfg(&dir);
        cfg.retention_days = 7;

        let (svc, writer) = AuditLogService::open(&cfg).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(writer.run(token.clone()));

        let now = now_unix_secs();
        // Old event (10 days ago) should be pruned by retention_days = 7.
        let mut old_ev = AuditEventInput::new(AuditOperation::Pull, "user:old");
        old_ev.timestamp_unix = now - 10 * 86_400;
        svc.record(old_ev);

        // Recent event (2 hours ago) with proxy metadata.
        let mut mid_ev = AuditEventInput::new(AuditOperation::Pull, "user:mid");
        mid_ev.org = Some("library".to_string());
        mid_ev.repo = Some("library/alpine".to_string());
        mid_ev.via_proxy = Some("docker-io".to_string());
        mid_ev.cache_hit = Some(true);
        mid_ev.timestamp_unix = now - 7200;
        svc.record(mid_ev);

        // Newest event (10 seconds ago).
        let mut new_ev = AuditEventInput::new(AuditOperation::Push, "user:new");
        new_ev.timestamp_unix = now - 10;
        svc.record(new_ev);

        svc.flush().await;

        let all = svc
            .query(AuditQuery {
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            all.events.len(),
            2,
            "expired 10-day-old event must be pruned"
        );
        assert_eq!(all.events[0].actor, "user:new");
        assert_eq!(all.events[1].actor, "user:mid");
        assert_eq!(all.events[1].via_proxy.as_deref(), Some("docker-io"));
        assert_eq!(all.events[1].cache_hit, Some(true));

        // Time-window query matching only the middle event
        let windowed = svc
            .query(AuditQuery {
                limit: 10,
                from_unix: Some(now - 10_000),
                to_unix: Some(now - 3600),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(windowed.events.len(), 1);
        assert_eq!(windowed.events[0].actor, "user:mid");

        token.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn max_bytes_prunes_oldest_events_and_compacts_redb() {
        let dir = TempDir::new().unwrap();
        let mut cfg = test_cfg(&dir);
        cfg.max_events = 10_000;
        cfg.channel_capacity = 512;
        cfg.max_bytes = None;

        // First populate enough events with ~1 KB detail payloads so audit.redb grows noticeably.
        let (svc, writer) = AuditLogService::open(&cfg).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(writer.run(token.clone()));

        let big_detail = "x".repeat(1024);
        for i in 0..300u64 {
            let mut ev = AuditEventInput::new(AuditOperation::Pull, format!("user:u{i}"));
            ev.repo = Some(format!("acme/repo-{i}"));
            ev.detail = Some(big_detail.clone());
            svc.record(ev);
        }
        svc.flush().await;
        token.cancel();
        handle.await.unwrap();
        drop(svc);

        let before_size = std::fs::metadata(&cfg.path).unwrap().len();
        assert!(
            before_size > 200_000,
            "expected populated audit.redb > 200 KiB, got {before_size}"
        );

        // Reopen with a tighter max_bytes cap (half of before_size) -> startup compaction prunes oldest & compacts.
        cfg.max_bytes = Some(before_size / 2);
        let (svc2, writer2) = AuditLogService::open(&cfg).unwrap();
        let token2 = tokio_util::sync::CancellationToken::new();
        let handle2 = tokio::spawn(writer2.run(token2.clone()));

        let page = svc2
            .query(AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap();
        // Newest event (u299) is retained while oldest events were pruned.
        assert_eq!(page.events[0].actor, "user:u299");
        let after_size = std::fs::metadata(&cfg.path).unwrap().len();
        assert!(
            after_size < before_size,
            "expected compacted audit.redb ({after_size}) < before ({before_size})"
        );

        token2.cancel();
        handle2.await.unwrap();
    }
}
