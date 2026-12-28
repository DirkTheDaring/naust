use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use std::path::Path;
use std::sync::Arc;

use crate::upstream::ProxyError;

const TABLE_PROXY_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("proxy_cache");
const REDB_FILENAME: &str = "index.redb";

/// Embedded `redb`-backed metadata index for the pull-through proxy cache
/// (tag freshness metadata, blob/manifest/tag access timestamps, and parsed manifest refs).
#[derive(Clone)]
pub(super) struct ProxyCacheIndex {
    db: Arc<redb::Database>,
}

impl ProxyCacheIndex {
    pub(super) fn open(path: &Path) -> Result<Self, ProxyError> {
        let db_file = if path.is_file() {
            path.to_path_buf()
        } else {
            std::fs::create_dir_all(path).map_err(|e| ProxyError::Internal(e.to_string()))?;
            path.join(REDB_FILENAME)
        };
        let db = Arc::new(
            redb::Database::create(&db_file).map_err(|e| ProxyError::Internal(e.to_string()))?,
        );
        {
            let txn = db
                .begin_write()
                .map_err(|e| ProxyError::Internal(e.to_string()))?;
            let _ = txn
                .open_table(TABLE_PROXY_CACHE)
                .map_err(|e| ProxyError::Internal(e.to_string()))?;
            txn.commit()
                .map_err(|e| ProxyError::Internal(e.to_string()))?;
        }
        Ok(Self { db })
    }

    pub(super) fn get(&self, key: &str) -> Option<Vec<u8>> {
        let txn = self.db.begin_read().ok()?;
        let table = txn.open_table(TABLE_PROXY_CACHE).ok()?;
        table.get(key).ok()?.map(|g| g.value().to_vec())
    }

    pub(super) fn insert(&self, key: &str, value: &[u8]) {
        let Ok(txn) = self.db.begin_write() else {
            return;
        };
        {
            let Ok(mut table) = txn.open_table(TABLE_PROXY_CACHE) else {
                return;
            };
            let _ = table.insert(key, value);
        }
        let _ = txn.commit();
    }
}
