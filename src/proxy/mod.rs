mod cache_index;
mod egress;
mod patterns;
#[cfg(test)]
mod tests;

pub use patterns::{
    ProxyAllowedPrefix, ProxyHostPattern, ProxyHostPatternError, ProxyRepoPattern,
    ProxyRepoPatternError,
};

use futures_util::StreamExt;
use reqwest::redirect::Policy;
use sha2::Digest as _;
use std::{
    collections::HashMap,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

use crate::{
    config::{EvictionPolicy, ProxyConfig, ProxyMode, ProxyRepoRule, RedirectPolicy, TagPolicy},
    registry::canonical_name::CanonicalRepoName,
    registry::digest::Digest,
};

pub(crate) use cache_index::ProxyCacheIndex;
use egress::{PrivateIpBlockingResolver, is_blocked_ip, parse_bearer_challenge};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UpstreamWarning {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct UpstreamTestResult {
    pub reachable: bool,
    pub auth_ok: bool,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovered_token_realm_host: Option<String>,
    pub warnings: Vec<UpstreamWarning>,
}

/// Evaluates generic, vendor-agnostic configuration warnings for a proxy upstream
/// (surfaced on both `GET /_admin/proxy/upstreams` and `POST /_admin/proxy/upstreams/test`).
pub fn evaluate_upstream_warnings(
    redirect_policy: &str,
    enabled: bool,
    has_routing_matcher: bool,
) -> Vec<UpstreamWarning> {
    let mut warnings = Vec::new();
    let policy = redirect_policy.trim().to_ascii_lowercase();
    if matches!(policy.as_str(), "same_host" | "disabled") {
        warnings.push(UpstreamWarning {
            code: "REDIRECT_POLICY_BLOCKS_CDN".to_string(),
            message: format!(
                "redirect_policy is '{policy}', which blocks cross-host redirects; OCI registries commonly redirect blob downloads to external CDNs or object storage, so set redirect_policy to 'any_public' unless your upstream serves blobs directly."
            ),
        });
    }

    if enabled && !has_routing_matcher {
        warnings.push(UpstreamWarning {
            code: "NO_ROUTING_MATCHER".to_string(),
            message: "upstream is enabled but has neither hosts nor path_prefix configured, so no client requests can route to it.".to_string(),
        });
    }

    warnings
}

#[derive(Clone)]
pub struct Proxy {
    cfg: ProxyConfig,
    client: reqwest::Client,
    /// Hosts that may be fetched for blobs and manifests.
    upstream_host_allow: Vec<String>,
    /// Host of `upstream_base_url` plus `token_realm_hosts`. Content-allowlist
    /// entries are not credential hosts (ADR-015).
    credential_hosts: Vec<String>,
    /// Optional Harbor-style path prefix (e.g. `"dockerhub"`). Stripped only
    /// when computing `upstream_repo`, keeping `local_repo` intact for RBAC and
    /// `Link` pagination headers.
    path_prefix: Option<String>,
    upstream_sem: Arc<Semaphore>,
    token_cache: Arc<Mutex<HashMap<String, CachedToken>>>,
    db: ProxyCacheIndex,
    singleflight: Arc<SingleFlight>,
    manifest_singleflight: Arc<ManifestSingleFlight>,
}

const MAX_TOKEN_CACHE_ENTRIES: usize = 1024;

// Moved to the core upstream seam (ADR-010 §2.2); re-exported for server-side
// consumers until the Phase 2 crate split.
pub use crate::upstream::{FetchManifestResult, ProxyError, RepoDecision, TagMeta};

#[derive(Clone, Debug)]
struct CachedToken {
    token: String,
    expires_at_unix: u64,
}

pub use crate::manifest_refs::ManifestRefs;

impl Proxy {
    pub fn new(cfg: &ProxyConfig) -> Result<Option<Self>, ProxyError> {
        if !cfg.enabled {
            return Ok(None);
        }
        let db = ProxyCacheIndex::open(&cfg.index_path)?;
        Self::new_with_shared_index(cfg, db, None)
    }

    /// Constructs a `Proxy` reusing an existing `ProxyCacheIndex` (preventing
    /// `redb` exclusive file-lock contention during hot-swap `PATCH`/`PUT` reloads).
    pub(crate) fn new_with_shared_index(
        cfg: &ProxyConfig,
        db: ProxyCacheIndex,
        path_prefix: Option<String>,
    ) -> Result<Option<Self>, ProxyError> {
        if !cfg.enabled {
            return Ok(None);
        }

        let upstream_base = cfg
            .upstream_base_url
            .as_deref()
            .ok_or(ProxyError::UpstreamNotConfigured)?;
        let upstream_url = Url::parse(upstream_base).map_err(|_| ProxyError::InvalidUpstreamUrl)?;
        let upstream_host = upstream_url
            .host_str()
            .ok_or(ProxyError::InvalidUpstreamUrl)?
            .to_string();

        // If no explicit allowlist is provided, default to allowing only the configured upstream host.
        let upstream_host_allow = if cfg.allowed_upstream_hosts.is_empty() {
            vec![upstream_host.clone()]
        } else {
            cfg.allowed_upstream_hosts.clone()
        };
        let mut credential_hosts = vec![upstream_host];
        for host in &cfg.token_realm_hosts {
            if !credential_hosts
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(host))
            {
                credential_hosts.push(host.clone());
            }
        }

        let mut client_builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(60));
        if cfg.block_private_networks {
            // The resolver is the connect-time check. A lookup performed only
            // before `send` can be rebound to a blocked address.
            client_builder = client_builder.dns_resolver(Arc::new(PrivateIpBlockingResolver));
        }
        let client = client_builder
            .build()
            .map_err(|e| ProxyError::Internal(e.to_string()))?;

        let norm_prefix = path_prefix
            .map(|p| p.trim().trim_matches('/').to_ascii_lowercase())
            .filter(|p| !p.is_empty());

        Ok(Some(Self {
            cfg: cfg.clone(),
            client,
            upstream_host_allow,
            credential_hosts,
            path_prefix: norm_prefix,
            upstream_sem: Arc::new(Semaphore::new(cfg.max_concurrent_upstream.max(1))),
            token_cache: Arc::new(Mutex::new(HashMap::new())),
            db,
            singleflight: Arc::new(SingleFlight::default()),
            manifest_singleflight: Arc::new(ManifestSingleFlight::default()),
        }))
    }

    pub(crate) fn cache_index(&self) -> ProxyCacheIndex {
        self.db.clone()
    }

    pub fn cached_entries_count(&self) -> u64 {
        self.db.entry_count()
    }

    pub fn clear_cache_index(&self) -> Result<u64, ProxyError> {
        self.db.clear_all()
    }

    pub fn path_prefix(&self) -> Option<&str> {
        self.path_prefix.as_deref()
    }

    /// SSRF-safe `/v2/` connectivity & optional credential check for `POST /_admin/proxy/upstreams/test`.
    pub async fn test_upstream_connection(
        base_url: &str,
        username: Option<&str>,
        password: Option<&str>,
        block_private_networks: bool,
        token_realm_hosts: &[String],
    ) -> UpstreamTestResult {
        let started = std::time::Instant::now();
        let fail = |msg: String, status_code: Option<u16>, reachable: bool| UpstreamTestResult {
            reachable,
            auth_ok: false,
            status_code,
            latency_ms: started.elapsed().as_millis() as u64,
            error: Some(msg),
            discovered_token_realm_host: None,
            warnings: Vec::new(),
        };

        let Ok(url) = Url::parse(base_url.trim()) else {
            return fail("invalid base_url".to_string(), None, false);
        };
        if block_private_networks && url.scheme() != "https" {
            return fail(
                "https:// is required when block_private_networks is enabled".to_string(),
                None,
                false,
            );
        }
        if !matches!(url.scheme(), "https" | "http") {
            return fail("base_url must use http:// or https://".to_string(), None, false);
        }
        let Some(host) = url.host_str() else {
            return fail("base_url missing host".to_string(), None, false);
        };
        if block_private_networks {
            if let Ok(ip) = host.parse::<std::net::IpAddr>()
                && is_blocked_ip(ip)
            {
                return fail("private/loopback upstream IP blocked".to_string(), None, false);
            }
            if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
                return fail("localhost upstream blocked".to_string(), None, false);
            }
        }

        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(10));
        if block_private_networks {
            builder = builder.dns_resolver(Arc::new(PrivateIpBlockingResolver));
        }
        let Ok(client) = builder.build() else {
            return fail("failed to build HTTP client".to_string(), None, false);
        };

        let ping_url = format!("{}/v2/", base_url.trim().trim_end_matches('/'));
        let mut req = client.get(&ping_url);
        if let (Some(u), Some(p)) = (username, password)
            && !u.is_empty()
        {
            req = req.basic_auth(u, Some(p));
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return fail(format!("connection failed: {e}"), None, false),
        };
        let status = resp.status();
        if status.is_success() {
            return UpstreamTestResult {
                reachable: true,
                auth_ok: true,
                status_code: Some(status.as_u16()),
                latency_ms: started.elapsed().as_millis() as u64,
                error: None,
                discovered_token_realm_host: None,
                warnings: Vec::new(),
            };
        }

        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<missing Location>");
            return fail(
                format!("upstream returned HTTP {} redirecting to {loc}", status.as_u16()),
                Some(status.as_u16()),
                true,
            );
        }

        if status == reqwest::StatusCode::UNAUTHORIZED {
            // Check if upstream uses Bearer token challenge and test token endpoint if reachable.
            if let Some(www) = resp
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                && let Some(challenge) = parse_bearer_challenge(www)
            {
                let mut token_url = match Url::parse(&challenge.realm) {
                    Ok(u) => u,
                    Err(_) => {
                        return fail("invalid bearer realm URL".to_string(), Some(401), true);
                    }
                };
                if block_private_networks && token_url.scheme() != "https" {
                    return fail(
                        "non-HTTPS bearer realm blocked".to_string(),
                        Some(401),
                        true,
                    );
                }
                let realm_host = token_url.host_str().unwrap_or_default().to_string();
                if block_private_networks {
                    if let Ok(ip) = realm_host.parse::<std::net::IpAddr>()
                        && is_blocked_ip(ip)
                    {
                        return fail("private/loopback bearer realm blocked".to_string(), Some(401), true);
                    }
                    if realm_host.eq_ignore_ascii_case("localhost")
                        || realm_host.ends_with(".localhost")
                    {
                        return fail("localhost bearer realm blocked".to_string(), Some(401), true);
                    }
                }
                if !challenge.service.is_empty() {
                    token_url
                        .query_pairs_mut()
                        .append_pair("service", &challenge.service);
                }
                // ADR-015 / ADR-024: only trust the exact upstream host or an explicitly
                // allowlisted `token_realm_hosts` entry (zero hardcoded vendor hostnames).
                let has_credentials = matches!(
                    (username, password),
                    (Some(u), Some(p)) if !u.trim().is_empty() && !p.trim().is_empty()
                );
                let discovered_token_realm_host = if !realm_host.is_empty()
                    && !realm_host.eq_ignore_ascii_case(host)
                {
                    Some(realm_host.clone())
                } else {
                    None
                };
                let realm_allowed = realm_host.eq_ignore_ascii_case(host)
                    || token_realm_hosts
                        .iter()
                        .any(|h| h.eq_ignore_ascii_case(&realm_host));
                let mut warnings = Vec::new();
                if !realm_allowed {
                    warnings.push(UpstreamWarning {
                        code: "TOKEN_REALM_HOST_NOT_ALLOWED".to_string(),
                        message: format!(
                            "upstream Bearer auth uses realm host '{realm_host}', which is not in safety.token_realm_hosts; add '{realm_host}' to safety.token_realm_hosts so pulls succeed."
                        ),
                    });
                }
                if has_credentials && !realm_allowed {
                    return UpstreamTestResult {
                        reachable: true,
                        auth_ok: false,
                        status_code: Some(401),
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(format!(
                            "bearer token realm host '{realm_host}' is not in safety.token_realm_hosts; credentials not sent"
                        )),
                        discovered_token_realm_host,
                        warnings,
                    };
                }
                let mut treq = client.get(token_url);
                if has_credentials
                    && let (Some(u), Some(p)) = (username, password)
                {
                    treq = treq.basic_auth(u, Some(p));
                }
                return match treq.send().await {
                    Ok(tr) if tr.status().is_success() => UpstreamTestResult {
                        reachable: true,
                        auth_ok: true,
                        status_code: Some(tr.status().as_u16()),
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: None,
                        discovered_token_realm_host,
                        warnings,
                    },
                    // Registries that require a per-repository `scope` reject unscoped
                    // anonymous `/token` probes with 401/403 even though anonymous public
                    // pulls succeed. When no credentials were provided, a reachable OCI
                    // Bearer token endpoint returning 401/403 confirms reachability.
                    Ok(tr)
                        if !has_credentials
                            && matches!(
                                tr.status(),
                                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                            ) =>
                    {
                        UpstreamTestResult {
                            reachable: true,
                            auth_ok: true,
                            status_code: Some(tr.status().as_u16()),
                            latency_ms: started.elapsed().as_millis() as u64,
                            error: None,
                            discovered_token_realm_host,
                            warnings,
                        }
                    }
                    Ok(tr) => UpstreamTestResult {
                        reachable: true,
                        auth_ok: false,
                        status_code: Some(tr.status().as_u16()),
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(format!(
                            "token endpoint returned HTTP {}",
                            tr.status().as_u16()
                        )),
                        discovered_token_realm_host,
                        warnings,
                    },
                    Err(e) => UpstreamTestResult {
                        reachable: true,
                        auth_ok: false,
                        status_code: Some(401),
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some(format!("token endpoint failed: {e}")),
                        discovered_token_realm_host,
                        warnings,
                    },
                };
            }

            return UpstreamTestResult {
                reachable: true,
                auth_ok: false,
                status_code: Some(401),
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some("upstream returned 401 Unauthorized".to_string()),
                discovered_token_realm_host: None,
                warnings: Vec::new(),
            };
        }

        fail(
            format!("upstream returned HTTP {}", status.as_u16()),
            Some(status.as_u16()),
            true,
        )
    }

    pub fn upstream_base_url_for_log(&self) -> Option<&str> {
        self.cfg.upstream_base_url.as_deref()
    }

    fn is_token_realm_host_allowed(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.');
        self.credential_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(host))
    }

    pub fn decision_for_repo(&self, repo: &str) -> Result<RepoDecision, ProxyError> {
        if !self.cfg.enabled {
            return Err(ProxyError::Disabled);
        }

        let canonical_repo =
            CanonicalRepoName::parse(repo).map_err(|_| ProxyError::RepoNotAllowed)?;

        // When path_prefix routing is configured (e.g. "dockerhub"), strip the
        // prefix only for the upstream fetch repository name while keeping
        // `local_repo` intact for RBAC and `Link` pagination headers.
        let default_upstream_repo = if let Some(ref prefix) = self.path_prefix {
            let pslash = format!("{prefix}/");
            let stripped = canonical_repo
                .as_str()
                .strip_prefix(&pslash)
                .ok_or(ProxyError::RepoNotAllowed)?;
            CanonicalRepoName::parse(stripped).map_err(|_| ProxyError::RepoNotAllowed)?
        } else {
            canonical_repo.clone()
        };

        if !self.allowed_by_prefix_safety(&default_upstream_repo) {
            return Err(ProxyError::RepoNotAllowed);
        }

        let matched_rule = self
            .match_rule(&canonical_repo)
            .or_else(|| self.match_rule(&default_upstream_repo));
        let (tag_policy, eviction_policy, upstream_repo) = match (&self.cfg.mode, matched_rule) {
            (ProxyMode::Allowlist, None) => return Err(ProxyError::RepoNotAllowed),
            (_, Some(rule)) => (
                rule.tag_policy.clone(),
                rule.eviction_policy.clone(),
                rule.upstream_repo
                    .clone()
                    .unwrap_or_else(|| default_upstream_repo.clone()),
            ),
            (ProxyMode::Any, None) => (
                TagPolicy::AlwaysRevalidate,
                EvictionPolicy::Default,
                default_upstream_repo,
            ),
        };

        Ok(RepoDecision {
            local_repo: canonical_repo,
            upstream_repo,
            tag_policy,
            eviction_policy,
        })
    }

    fn allowed_by_prefix_safety(&self, repo: &CanonicalRepoName) -> bool {
        if self.cfg.allowed_repo_prefixes.is_empty() {
            return true;
        }
        self.cfg
            .allowed_repo_prefixes
            .iter()
            .any(|p| p.matches(repo))
    }

    fn match_rule(&self, repo: &CanonicalRepoName) -> Option<&ProxyRepoRule> {
        // Precedence: Exact > Subtree (longer prefix first) > All
        let mut best_match: Option<(usize, usize, &ProxyRepoRule)> = None;
        for rule in &self.cfg.repo_rules {
            if rule.match_pattern.matches(repo) {
                let rank_info = match &rule.match_pattern {
                    ProxyRepoPattern::Exact(_) => (3, repo.as_str().len()),
                    ProxyRepoPattern::Subtree(ns) => (2, ns.as_str().len()),
                    ProxyRepoPattern::All => (1, 0),
                };
                match best_match {
                    None => {
                        best_match = Some((rank_info.0, rank_info.1, rule));
                    }
                    Some((best_rank, best_len, _)) => {
                        if rank_info.0 > best_rank
                            || (rank_info.0 == best_rank && rank_info.1 > best_len)
                        {
                            best_match = Some((rank_info.0, rank_info.1, rule));
                        }
                    }
                }
            }
        }
        best_match.map(|(_, _, rule)| rule)
    }

    fn upstream_base_url(&self) -> Result<Url, ProxyError> {
        let upstream_base = self
            .cfg
            .upstream_base_url
            .as_deref()
            .ok_or(ProxyError::UpstreamNotConfigured)?;
        Url::parse(upstream_base).map_err(|_| ProxyError::InvalidUpstreamUrl)
    }

    async fn ensure_upstream_allowed(&self, url: &Url) -> Result<(), ProxyError> {
        let host = url
            .host_str()
            .ok_or(ProxyError::InvalidUpstreamUrl)?
            .to_string();
        if !self
            .upstream_host_allow
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&host))
        {
            return Err(ProxyError::UpstreamHostNotAllowed(host));
        }

        if self.cfg.block_private_networks {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;
            for addr in addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(ProxyError::BlockedEgress(addr.to_string()));
                }
            }
        }
        Ok(())
    }

    async fn ensure_redirect_allowed(&self, url: &Url) -> Result<(), ProxyError> {
        let host = url
            .host_str()
            .ok_or(ProxyError::InvalidUpstreamUrl)?
            .to_string();

        // Only follow HTTPS redirects.
        if url.scheme() != "https" {
            return Err(ProxyError::UpstreamHostNotAllowed(host));
        }

        // Only follow redirects to the standard HTTPS port.
        if let Some(port) = url.port()
            && port != 443
        {
            return Err(ProxyError::UpstreamHostNotAllowed(host));
        }

        if self.cfg.block_private_networks {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;
            for addr in addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(ProxyError::BlockedEgress(addr.to_string()));
                }
            }
        }

        Ok(())
    }

    async fn ensure_token_realm_allowed(&self, url: &Url) -> Result<(), ProxyError> {
        let host = url
            .host_str()
            .ok_or(ProxyError::InvalidUpstreamUrl)?
            .to_string();
        if url.scheme() != "https" {
            return Err(ProxyError::UpstreamHostNotAllowed(host));
        }
        if !self.is_token_realm_host_allowed(&host) {
            return Err(ProxyError::UpstreamHostNotAllowed(host));
        }

        if self.cfg.block_private_networks {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;
            for addr in addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(ProxyError::BlockedEgress(addr.to_string()));
                }
            }
        }
        Ok(())
    }
    fn accept_manifest_header_value() -> &'static str {
        // Include both OCI and Docker media types, including manifest lists.
        "application/vnd.oci.image.manifest.v1+json, application/vnd.oci.artifact.manifest.v1+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json"
    }

    pub async fn head_blob_upstream(
        &self,
        decision: &RepoDecision,
        digest: &Digest,
    ) -> Result<u64, ProxyError> {
        let _permit = self
            .upstream_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| ProxyError::Internal(e.to_string()))?;

        let mut url = self.upstream_base_url()?;
        url.set_path(&format!(
            "/v2/{}/blobs/{}",
            decision.upstream_repo,
            digest.as_str()
        ));
        self.ensure_upstream_allowed(&url).await?;

        let resp = self
            .send_with_bearer(reqwest::Method::HEAD, url, None, Some(decision))
            .await?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProxyError::NotFound);
        }
        if !resp.status().is_success() {
            return Err(ProxyError::Upstream(format!(
                "HEAD blob status {}",
                resp.status()
            )));
        }

        let len = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(len)
    }

    pub async fn fetch_blob_into_storage(
        &self,
        decision: &RepoDecision,
        digest: &Digest,
        cache_storage: &(
             impl crate::storage::ports::BlobCasReader
             + crate::storage::repo_membership::RepositoryBlobMembershipStorage
             + ?Sized
         ),
        mutation_service: &crate::application::BlobMutationService,
    ) -> Result<(), ProxyError> {
        // Singleflight per digest to avoid thundering herd (RAII guard ensures
        // lock release and map cleanup even if the task is cancelled).
        let key = format!("blob:{}", digest.as_str());
        let _sf_guard = self.singleflight.lock_key(&key).await;

        let result = async {
            if cache_storage.head_blob(digest).await.is_ok()
                && cache_storage
                    .get_repo_blob_membership(decision.local_repo.as_str(), digest)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
            {
                return Ok(());
            }

            let _permit = self
                .upstream_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| ProxyError::Internal(e.to_string()))?;

            let mut url = self.upstream_base_url()?;
            url.set_path(&format!(
                "/v2/{}/blobs/{}",
                decision.upstream_repo,
                digest.as_str()
            ));
            self.ensure_upstream_allowed(&url).await?;

            let resp = self
                .send_with_bearer(reqwest::Method::GET, url, None, Some(decision))
                .await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(ProxyError::NotFound);
            }
            if !resp.status().is_success() {
                return Err(ProxyError::Upstream(format!(
                    "GET blob status {}",
                    resp.status()
                )));
            }

            let stream = resp.bytes_stream().map(|item| {
                item.map_err(|e| {
                    crate::storage::upload_session::UploadStreamError::Io(std::io::Error::other(
                        e.to_string(),
                    ))
                })
            });

            let pinned_stream: crate::storage::upload_session::UploadByteStream = Box::pin(stream);

            mutation_service
                .publish_verified_proxy_blob(&decision.local_repo, digest, pinned_stream)
                .await
                .map_err(|e| ProxyError::Internal(e.to_string()))?;

            self.note_blob_access(digest);
            Ok(())
        };

        result.await
    }

    pub async fn fetch_manifest_and_cache(
        &self,
        decision: &RepoDecision,
        reference: &str,
        max_bytes: usize,
        revalidate_only: bool,
        if_none_match: Option<String>,
        manifest_service: &crate::application::ManifestMutationService,
    ) -> Result<FetchManifestResult, ProxyError> {
        // Leader-follower singleflight per (method, repo, reference[, etag]) so
        // concurrent pulls coalesce into a single upstream request.
        let key = if revalidate_only {
            format!(
                "manifest:head:{}:{}:{}",
                decision.local_repo.as_str(),
                reference,
                if_none_match.as_deref().unwrap_or("")
            )
        } else {
            format!("manifest:get:{}:{}", decision.local_repo.as_str(), reference)
        };

        loop {
            match self.manifest_singleflight.join_or_lead(&key) {
                ManifestFlightRole::Follower(mut rx) => {
                    if let Some(res) = rx.borrow().clone() {
                        return res;
                    }
                    if rx.changed().await.is_ok()
                        && let Some(res) = rx.borrow().clone()
                    {
                        return res;
                    }
                    // Leader was cancelled before publishing; loop to elect a new leader.
                    continue;
                }
                ManifestFlightRole::Leader(guard) => {
                    let out = self
                        .fetch_manifest_and_cache_inner(
                            decision,
                            reference,
                            max_bytes,
                            revalidate_only,
                            if_none_match.clone(),
                            manifest_service,
                        )
                        .await;
                    return guard.finish(out);
                }
            }
        }
    }

    async fn fetch_manifest_and_cache_inner(
        &self,
        decision: &RepoDecision,
        reference: &str,
        max_bytes: usize,
        revalidate_only: bool,
        if_none_match: Option<String>,
        manifest_service: &crate::application::ManifestMutationService,
    ) -> Result<FetchManifestResult, ProxyError> {
        let _permit = self
            .upstream_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| ProxyError::Internal(e.to_string()))?;

        let result = async {
            let mut url = self.upstream_base_url()?;
            url.set_path(&format!(
                "/v2/{}/manifests/{}",
                decision.upstream_repo.as_str(),
                reference
            ));
            self.ensure_upstream_allowed(&url).await?;

            let mut extra_headers = vec![(
                reqwest::header::ACCEPT,
                Self::accept_manifest_header_value().to_string(),
            )];
            if let Some(etag) = if_none_match {
                extra_headers.push((reqwest::header::IF_NONE_MATCH, etag));
            }

            let method = if revalidate_only {
                reqwest::Method::HEAD
            } else {
                reqwest::Method::GET
            };

            let resp = self
                .send_with_bearer(method, url, Some(extra_headers), Some(decision))
                .await?;

            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(ProxyError::NotFound);
            }

            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                let etag = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let digest = resp
                    .headers()
                    .get("docker-content-digest")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| Digest::parse(s).ok());
                return Ok(FetchManifestResult::NotModified { etag, digest });
            }

            if !resp.status().is_success() {
                return Err(ProxyError::Upstream(format!(
                    "{} manifest status {}",
                    if revalidate_only { "HEAD" } else { "GET" },
                    resp.status()
                )));
            }

            let media_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "application/vnd.oci.image.manifest.v1+json".to_string());
            let etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            let upstream_digest = resp
                .headers()
                .get("docker-content-digest")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| Digest::parse(s).ok());

            if revalidate_only {
                return Ok(FetchManifestResult::HeadOk {
                    media_type,
                    etag,
                    digest: upstream_digest,
                });
            }

            let bytes = resp
                .bytes()
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;
            if bytes.len() > max_bytes {
                return Err(ProxyError::TooLarge);
            }

            // Digest check.
            let mut hasher = sha2::Sha256::new();
            sha2::Digest::update(&mut hasher, &bytes);
            let hex = hex::encode(sha2::Digest::finalize(hasher));
            let computed = Digest::parse(&format!("sha256:{hex}"))
                .map_err(|_| ProxyError::Internal("failed to parse computed digest".to_string()))?;

            if let Ok(ref_digest) = Digest::parse(reference)
                && ref_digest.hex() != computed.hex()
            {
                return Err(ProxyError::DigestMismatch);
            }
            if let Some(up) = upstream_digest
                && up.hex() != computed.hex()
            {
                // Should not happen with a correct upstream.
                return Err(ProxyError::DigestMismatch);
            }

            // Validate manifest descriptor structure before storing in local cache
            if let Err(e) = crate::manifest_refs::parse_manifest_refs(&bytes) {
                return Err(ProxyError::Upstream(format!(
                    "upstream manifest has invalid reference structure: {e}"
                )));
            }

            let evidence = crate::manifest_lifecycle::ProxyPublicationEvidence::new(
                decision.local_repo.as_str(),
                reference,
                bytes.clone(),
                Some(media_type.clone()),
                true,
                computed.clone(),
            );

            let published = manifest_service
                .publish_verified_proxy_manifest(evidence)
                .await
                .map_err(|e| {
                    ProxyError::Internal(format!("manifest service publication failed: {e}"))
                })?;

            self.index_manifest(decision.local_repo.as_str(), &published.digest, &bytes);
            self.note_manifest_access(decision.local_repo.as_str(), &published.digest);
            if Digest::parse(reference).is_err() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let expires_at_unix = match decision.tag_policy {
                    crate::config::TagPolicy::TtlSeconds(ttl) => now.saturating_add(ttl),
                    crate::config::TagPolicy::DigestOnly => 0,
                    crate::config::TagPolicy::AlwaysRevalidate => 0,
                };
                let tag_meta = TagMeta {
                    digest: published.digest.to_string(),
                    expires_at_unix,
                    etag: etag.clone(),
                };
                self.put_tag_meta(decision.local_repo.as_str(), reference, &tag_meta);
            }

            Ok(FetchManifestResult::Fetched {
                digest: published.digest,
                media_type: published.media_type,
                etag,
                bytes,
            })
        };

        result.await
    }

    pub fn get_tag_meta(&self, repo: &str, tag: &str) -> Option<TagMeta> {
        let key = format!("tagmeta::{repo}::{tag}");
        self.db
            .get(&key)
            .and_then(|v| serde_json::from_slice::<TagMeta>(&v).ok())
    }

    pub fn put_tag_meta(&self, repo: &str, tag: &str, meta: &TagMeta) {
        let key = format!("tagmeta::{repo}::{tag}");
        if let Ok(v) = serde_json::to_vec(meta) {
            self.db.insert(&key, &v);
        }
    }

    pub fn note_blob_access(&self, digest: &Digest) {
        let key = format!("blobaccess::{}", digest.hex());
        let ts = Self::now_unix();
        self.db.insert(&key, &ts.to_be_bytes());
    }

    pub fn note_manifest_access(&self, repo: &str, digest: &Digest) {
        let key = format!("manifestaccess::{repo}::{}", digest.hex());
        let ts = Self::now_unix();
        self.db.insert(&key, &ts.to_be_bytes());
    }

    pub fn note_tag_access(&self, repo: &str, tag: &str) {
        let key = format!("tagaccess::{repo}::{tag}");
        let ts = Self::now_unix();
        self.db.insert(&key, &ts.to_be_bytes());
    }

    pub fn get_tag_last_access(&self, repo: &str, tag: &str) -> Option<u64> {
        let key = format!("tagaccess::{repo}::{tag}");
        let v = self.db.get(&key)?;
        if v.len() != 8 {
            return None;
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&v);
        Some(u64::from_be_bytes(buf))
    }

    pub fn index_manifest(&self, repo: &str, digest: &Digest, bytes: &[u8]) {
        let Ok(refs) = crate::manifest_refs::parse_manifest_refs(bytes) else {
            return;
        };

        let key = format!("manifestrefs::{repo}::{}", digest.hex());
        if let Ok(encoded) = serde_json::to_vec(&refs) {
            self.db.insert(&key, &encoded);
        }
    }

    pub fn get_manifest_refs(&self, repo: &str, digest: &Digest) -> Option<ManifestRefs> {
        let key = format!("manifestrefs::{repo}::{}", digest.hex());
        self.db
            .get(&key)
            .and_then(|v| serde_json::from_slice::<ManifestRefs>(&v).ok())
    }

    pub fn get_blob_last_access(&self, digest: &Digest) -> Option<u64> {
        let key = format!("blobaccess::{}", digest.hex());
        let v = self.db.get(&key)?;
        if v.len() != 8 {
            return None;
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&v);
        Some(u64::from_be_bytes(buf))
    }

    pub fn now_unix() -> u64 {
        crate::upstream::now_unix()
    }

    pub fn ttl_expires_at(ttl_secs: u64) -> u64 {
        crate::upstream::ttl_expires_at(ttl_secs)
    }

    async fn send_with_bearer(
        &self,
        method: reqwest::Method,
        url: Url,
        extra_headers: Option<Vec<(reqwest::header::HeaderName, String)>>,
        decision: Option<&RepoDecision>,
    ) -> Result<reqwest::Response, ProxyError> {
        const MAX_REDIRECTS: usize = 5;

        // First request must be to the configured upstream host; redirects are checked separately.
        self.ensure_upstream_allowed(&url).await?;

        let mut current_url = url;
        let mut current_headers = extra_headers;
        let mut bearer_token: Option<String> = None;
        let mut redirects = 0usize;

        loop {
            if redirects > 0 {
                self.ensure_redirect_allowed(&current_url).await?;
            }

            let mut req = self.client.request(method.clone(), current_url.clone());

            if let Some(hs) = current_headers.as_ref() {
                for (name, value) in hs {
                    if let Ok(v) = reqwest::header::HeaderValue::from_str(value) {
                        req = req.header(name, v);
                    }
                }
            }

            if let Some(tok) = bearer_token.as_ref() {
                req = req.bearer_auth(tok);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;

            // Handle bearer challenge only for the original upstream host.
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && bearer_token.is_none() {
                let www = resp
                    .headers()
                    .get(reqwest::header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let Some(challenge) = parse_bearer_challenge(&www) else {
                    return Err(ProxyError::Upstream("missing bearer challenge".to_string()));
                };

                // Compute scope if not present (Docker Hub usually includes it).
                let scope = challenge.scope.or_else(|| {
                    decision.map(|d| format!("repository:{}:pull", d.upstream_repo.as_str()))
                });
                let token = self
                    .get_token(&challenge.realm, &challenge.service, scope.as_deref())
                    .await?;
                bearer_token = Some(token);
                continue;
            }

            // Upstreams (notably Docker Hub) may redirect blob downloads to a CDN.
            if matches!(
                resp.status(),
                reqwest::StatusCode::MOVED_PERMANENTLY
                    | reqwest::StatusCode::FOUND
                    | reqwest::StatusCode::SEE_OTHER
                    | reqwest::StatusCode::TEMPORARY_REDIRECT
                    | reqwest::StatusCode::PERMANENT_REDIRECT
            ) {
                // Never follow redirects for non-idempotent methods.
                if method != reqwest::Method::GET && method != reqwest::Method::HEAD {
                    return Err(ProxyError::Upstream(format!(
                        "unexpected redirect for method {}",
                        method
                    )));
                }

                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Err(ProxyError::Upstream(
                        "redirect without Location".to_string(),
                    ));
                };

                if redirects >= MAX_REDIRECTS {
                    return Err(ProxyError::Upstream(
                        "too many upstream redirects".to_string(),
                    ));
                }
                redirects += 1;

                let next_url = Url::parse(loc)
                    .or_else(|_| current_url.join(loc))
                    .map_err(|_| ProxyError::Upstream("invalid redirect location".to_string()))?;

                let host_changed = next_url.host_str() != current_url.host_str();

                match self.cfg.redirect_policy {
                    RedirectPolicy::Disabled => {
                        return Err(ProxyError::Upstream(
                            "upstream redirect blocked".to_string(),
                        ));
                    }
                    RedirectPolicy::SameHost => {
                        if host_changed {
                            return Err(ProxyError::Upstream(
                                "upstream cross-host redirect blocked".to_string(),
                            ));
                        }
                    }
                    RedirectPolicy::AnyPublic => {}
                }

                current_url = next_url;

                if host_changed {
                    // Never forward bearer auth across hosts.
                    bearer_token = None;

                    // Drop any potentially sensitive headers if we ever add them.
                    if let Some(hs) = current_headers.as_ref() {
                        let filtered: Vec<(reqwest::header::HeaderName, String)> = hs
                            .iter()
                            .filter(|(n, _)| {
                                *n != reqwest::header::AUTHORIZATION
                                    && *n != reqwest::header::COOKIE
                                    && *n != reqwest::header::PROXY_AUTHORIZATION
                            })
                            .cloned()
                            .collect();
                        current_headers = Some(filtered);
                    }
                }

                continue;
            }

            return Ok(resp);
        }
    }

    async fn get_token(
        &self,
        realm: &str,
        service: &str,
        scope: Option<&str>,
    ) -> Result<String, ProxyError> {
        let cache_key = format!("{realm}|{service}|{}", scope.unwrap_or(""));
        let now = Self::now_unix();
        {
            let cache = self.token_cache.lock().await;
            if let Some(t) = cache.get(&cache_key)
                && t.expires_at_unix > now.saturating_add(5)
            {
                return Ok(t.token.clone());
            }
        }

        let realm_url = Url::parse(realm)
            .map_err(|_| ProxyError::Upstream("invalid token realm".to_string()))?;
        self.ensure_token_realm_allowed(&realm_url).await?;

        let mut base_req = self.client.get(realm_url.clone());
        base_req = base_req.query(&[("service", service)]);
        if let Some(scope) = scope {
            base_req = base_req.query(&[("scope", scope)]);
        }

        // Optional upstream credentials (e.g. Docker Hub requires authentication to raise rate limits).
        // Treat empty strings as "not set" to avoid spurious 401s.
        let mut auth_user: Option<&str> = None;
        let mut auth_pass: Option<&str> = None;
        if let (Some(user), Some(pass)) = (
            self.cfg.upstream_username.as_deref(),
            self.cfg.upstream_password.as_deref(),
        ) {
            let user = user.trim();
            let pass = pass.trim();
            if !user.is_empty() && !pass.is_empty() {
                auth_user = Some(user);
                auth_pass = Some(pass);
            }
        }

        let mut resp = {
            let mut req = base_req;
            if let (Some(user), Some(pass)) = (auth_user, auth_pass) {
                req = req.basic_auth(user, Some(pass));
            }
            req.send()
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?
        };

        // If credentials were configured but rejected, fall back to anonymous token fetch.
        // This keeps public pulls working even if upstream creds are wrong.
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && auth_user.is_some() {
            tracing::warn!(
                token_realm = realm,
                token_service = service,
                token_scope = scope.unwrap_or(""),
                "proxy: upstream token basic auth rejected, retrying anonymously"
            );
            resp = self
                .client
                .get(realm_url.clone())
                .query(&[("service", service)])
                .query(&scope.map(|s| ("scope", s)).into_iter().collect::<Vec<_>>())
                .send()
                .await
                .map_err(|e| ProxyError::Upstream(e.to_string()))?;
        }

        if !resp.status().is_success() {
            return Err(ProxyError::Upstream(format!(
                "token endpoint status {} (realm={realm} service={service} scope={} auth_used={})",
                resp.status(),
                scope.unwrap_or(""),
                auth_user.is_some()
            )));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| ProxyError::Upstream(e.to_string()))?;
        let token = v
            .get("token")
            .or_else(|| v.get("access_token"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| ProxyError::Upstream("missing token in response".to_string()))?
            .to_string();
        let expires_in = v.get("expires_in").and_then(|e| e.as_u64()).unwrap_or(300);

        let mut cache = self.token_cache.lock().await;
        if cache.len() >= MAX_TOKEN_CACHE_ENTRIES {
            cache.retain(|_, t| t.expires_at_unix > now.saturating_add(5));
            if cache.len() >= MAX_TOKEN_CACHE_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(
            cache_key,
            CachedToken {
                token: token.clone(),
                expires_at_unix: now.saturating_add(expires_in),
            },
        );
        Ok(token)
    }
}

#[derive(Default)]
struct SingleFlight {
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

struct BlobFlightGuard {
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
    async fn lock_key(self: &Arc<Self>, key: &str) -> BlobFlightGuard {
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

type ManifestFlightResult = Result<FetchManifestResult, ProxyError>;

struct ManifestFlightEntry {
    id: u64,
    rx: tokio::sync::watch::Receiver<Option<ManifestFlightResult>>,
}

#[derive(Default)]
struct ManifestSingleFlight {
    next_id: std::sync::atomic::AtomicU64,
    in_flight: std::sync::Mutex<HashMap<String, ManifestFlightEntry>>,
}

enum ManifestFlightRole {
    Leader(ManifestLeaderGuard),
    Follower(tokio::sync::watch::Receiver<Option<ManifestFlightResult>>),
}

struct ManifestLeaderGuard {
    sf: Arc<ManifestSingleFlight>,
    key: String,
    id: u64,
    tx: Option<tokio::sync::watch::Sender<Option<ManifestFlightResult>>>,
}

impl ManifestLeaderGuard {
    fn finish(mut self, result: ManifestFlightResult) -> ManifestFlightResult {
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
    fn join_or_lead(self: &Arc<Self>, key: &str) -> ManifestFlightRole {
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            return ManifestFlightRole::Follower(entry.rx.clone());
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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


/// Core upstream seam (ADR-010 §2.2): the application layer consumes this
/// engine exclusively through this impl.
#[async_trait::async_trait]
impl crate::upstream::UpstreamFetcher for Proxy {
    fn decision_for_repo(&self, repo: &str) -> Result<RepoDecision, ProxyError> {
        Proxy::decision_for_repo(self, repo)
    }

    fn upstream_base_url_for_log(&self) -> Option<&str> {
        Proxy::upstream_base_url_for_log(self)
    }

    async fn head_blob_upstream(
        &self,
        decision: &RepoDecision,
        digest: &Digest,
    ) -> Result<u64, ProxyError> {
        Proxy::head_blob_upstream(self, decision, digest).await
    }

    async fn fetch_blob_into_storage(
        &self,
        decision: &RepoDecision,
        digest: &Digest,
        cache_storage: &dyn crate::storage::ports::ProxyStoragePort,
        mutation_service: &crate::application::BlobMutationService,
    ) -> Result<(), ProxyError> {
        Proxy::fetch_blob_into_storage(self, decision, digest, cache_storage, mutation_service)
            .await
    }

    async fn fetch_manifest_and_cache(
        &self,
        decision: &RepoDecision,
        reference: &str,
        max_bytes: usize,
        revalidate_only: bool,
        if_none_match: Option<String>,
        manifest_service: &crate::application::ManifestMutationService,
    ) -> Result<crate::upstream::FetchManifestResult, ProxyError> {
        Proxy::fetch_manifest_and_cache(
            self,
            decision,
            reference,
            max_bytes,
            revalidate_only,
            if_none_match,
            manifest_service,
        )
        .await
    }

    fn get_tag_meta(&self, repo: &str, tag: &str) -> Option<TagMeta> {
        Proxy::get_tag_meta(self, repo, tag)
    }

    fn put_tag_meta(&self, repo: &str, tag: &str, meta: &TagMeta) {
        Proxy::put_tag_meta(self, repo, tag, meta)
    }

    fn note_blob_access(&self, digest: &Digest) {
        Proxy::note_blob_access(self, digest)
    }

    fn note_manifest_access(&self, repo: &str, digest: &Digest) {
        Proxy::note_manifest_access(self, repo, digest)
    }

    fn note_tag_access(&self, repo: &str, tag: &str) {
        Proxy::note_tag_access(self, repo, tag)
    }

    fn get_manifest_refs(&self, repo: &str, digest: &Digest) -> Option<ManifestRefs> {
        Proxy::get_manifest_refs(self, repo, digest)
    }
}

impl crate::cache_eviction::ManifestRefLookup for Proxy {
    fn get_manifest_refs(&self, repo: &str, digest: &Digest) -> Option<ManifestRefs> {
        Proxy::get_manifest_refs(self, repo, digest)
    }

    fn on_manifest_parsed(&self, repo: &str, digest: &Digest, raw_bytes: &[u8]) {
        Proxy::index_manifest(self, repo, digest, raw_bytes)
    }
}

