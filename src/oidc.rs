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
use tokio::sync::{Mutex, RwLock};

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
    /// Per-URI singleflight locks to prevent thundering-herd JWKS fetches
    /// when a cache TTL expires or a new `kid` rotates in.
    inflight: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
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
            inflight: Arc::new(Mutex::new(HashMap::new())),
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

    async fn lookup_fresh(&self, jwks_uri: &str, force_refresh: bool) -> Option<Arc<JwkSet>> {
        let now = Instant::now();
        let map = self.entries.read().await;
        let entry = map.get(jwks_uri)?;
        let age = now.saturating_duration_since(entry.fetched_at);
        if (!force_refresh && age < JWKS_CACHE_TTL)
            || (force_refresh && age < JWKS_REFRESH_COOLDOWN)
        {
            return Some(Arc::clone(&entry.jwks));
        }
        None
    }

    pub async fn get_jwks(
        &self,
        jwks_uri: &str,
        force_refresh: bool,
    ) -> Result<Arc<JwkSet>, String> {
        if let Some(hit) = self.lookup_fresh(jwks_uri, force_refresh).await {
            return Ok(hit);
        }

        // Singleflight per jwks_uri: only one concurrent refresh per URI.
        let uri_lock = {
            let mut locks = self.inflight.lock().await;
            Arc::clone(
                locks
                    .entry(jwks_uri.to_string())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _guard = uri_lock.lock().await;

        // Re-check cache after acquiring singleflight lock.
        if let Some(hit) = self.lookup_fresh(jwks_uri, force_refresh).await {
            return Ok(hit);
        }

        let mut resp = self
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

        // Bounded streaming read: enforces JWKS_MAX_BODY_BYTES even when
        // Content-Length is omitted (chunked transfer encoding).
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("jwks body read failed: {e}"))?
        {
            if body.len().saturating_add(chunk.len()) > JWKS_MAX_BODY_BYTES {
                return Err("jwks response exceeds maximum allowed size".to_string());
            }
            body.extend_from_slice(&chunk);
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn jwks_cache_rejects_oversized_chunked_response_and_deduplicates_concurrent_fetches() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let app = Router::new()
            .route(
                "/jwks",
                get(move || {
                    let h = hits_clone.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        r#"{"keys":[]}"#
                    }
                }),
            )
            .route(
                "/oversized",
                get(|| async move {
                    // Chunked stream exceeding JWKS_MAX_BODY_BYTES without Content-Length
                    let chunk = bytes::Bytes::from(vec![b' '; 64 * 1024]);
                    let stream = futures_util::stream::iter(
                        (0..12).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
                    );
                    Body::from_stream(stream)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cache = Arc::new(OidcJwksCache::new());
        let uri = format!("http://{addr}/jwks");

        // 8 concurrent fetches must collapse into 1 upstream request via singleflight
        let mut handles = Vec::new();
        for _ in 0..8 {
            let c = cache.clone();
            let u = uri.clone();
            handles.push(tokio::spawn(async move { c.get_jwks(&u, false).await }));
        }
        for h in handles {
            let jwks = h.await.unwrap().expect("jwks fetch must succeed");
            assert!(jwks.keys.is_empty());
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Oversized chunked response must be rejected cleanly
        let err = cache
            .get_jwks(&format!("http://{addr}/oversized"), false)
            .await
            .expect_err("oversized jwks must be rejected");
        assert!(err.contains("maximum allowed size"), "got: {err}");
    }
}
