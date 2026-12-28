//! Server-side OIDC JWKS HTTP fetcher and TTL cache (Horizon 3).
//!
//! Fetches public signing keys (`JwkSet`) from configured HTTPS `jwks_uri`
//! endpoints with TTL caching and rate-limited forced refresh on unknown `kid`,
//! then delegates all cryptographic verification and RBAC rule evaluation to
//! pure `naust_auth::oidc`.

use jsonwebtoken::jwk::JwkSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const JWKS_CACHE_TTL: Duration = Duration::from_secs(300);
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
const JWKS_MAX_BODY_BYTES: usize = 512 * 1024;

struct CachedJwks {
    jwks: Arc<JwkSet>,
    fetched_at: Instant,
}

#[derive(Clone)]
pub struct OidcJwksCache {
    client: reqwest::Client,
    entries: Arc<RwLock<HashMap<String, CachedJwks>>>,
}

impl Default for OidcJwksCache {
    fn default() -> Self {
        Self::new()
    }
}

impl OidcJwksCache {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            entries: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Pre-populates a JWKS entry (useful for deterministic unit/integration tests).
    #[cfg(test)]
    pub async fn insert_for_test(&self, jwks_uri: &str, jwks: JwkSet) {
        let mut map = self.entries.write().await;
        map.insert(
            jwks_uri.to_string(),
            CachedJwks {
                jwks: Arc::new(jwks),
                fetched_at: Instant::now(),
            },
        );
    }

    pub async fn get_jwks(
        &self,
        jwks_uri: &str,
        force_refresh: bool,
    ) -> Result<Arc<JwkSet>, String> {
        let now = Instant::now();
        {
            let map = self.entries.read().await;
            if let Some(entry) = map.get(jwks_uri) {
                let age = now.saturating_duration_since(entry.fetched_at);
                if (!force_refresh && age < JWKS_CACHE_TTL)
                    || (force_refresh && age < JWKS_REFRESH_COOLDOWN)
                {
                    return Ok(Arc::clone(&entry.jwks));
                }
            }
        }

        let resp = self
            .client
            .get(jwks_uri)
            .send()
            .await
            .map_err(|e| format!("jwks fetch failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("jwks fetch returned status {}", resp.status()));
        }
        if let Some(len) = resp.content_length()
            && len as usize > JWKS_MAX_BODY_BYTES
        {
            return Err("jwks response exceeds maximum allowed size".to_string());
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("jwks body read failed: {e}"))?;
        if body.len() > JWKS_MAX_BODY_BYTES {
            return Err("jwks response exceeds maximum allowed size".to_string());
        }
        let jwks: JwkSet =
            serde_json::from_slice(&body).map_err(|e| format!("invalid jwks json: {e}"))?;
        let arc = Arc::new(jwks);

        let mut map = self.entries.write().await;
        map.insert(
            jwks_uri.to_string(),
            CachedJwks {
                jwks: Arc::clone(&arc),
                fetched_at: Instant::now(),
            },
        );
        Ok(arc)
    }
}
