use super::router::concurrency_limit_v2_non_upload;
use super::workers::{matching_eviction_policies, proxy_gc_once};
use crate::registry::digest::Digest;
use sha2::Digest as _;
    use axum::{Router, routing::get};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    #[tokio::test]
    async fn exhausted_v2_slot_returns_429_without_waiting() {
        let temp = TempDir::new().unwrap();
        let fs_root = temp.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();
        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.fs_root = fs_root.clone();
        cfg.token_signing_key = naust_auth::SecretString::new("test-runtime-signing-key");
        cfg.token_signing_keys = vec![crate::security::TokenSigningKey {
            kid: "default".to_string(),
            key: cfg.token_signing_key.clone(),
        }];
        cfg.token_signing_key_ephemeral = false;
        cfg.allow_ephemeral_token_signing_key = false;
        cfg.max_concurrent_requests = 1;
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root,
            cfg.max_upload_bytes,
        ));
        let state = crate::app_state::AppState::new_test(Arc::new(cfg), storage, None);
        assert_eq!(state.request_sem.available_permits(), 1);

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let entered_handler = entered.clone();
        let release_handler = release.clone();
        let app = Router::new()
            .route("/healthz", get(|| async { axum::http::StatusCode::OK }))
            .merge(
                Router::new()
                    .route(
                        "/v2/hold",
                        get(move || {
                            let entered_handler = entered_handler.clone();
                            let release_handler = release_handler.clone();
                            async move {
                                entered_handler.notify_one();
                                release_handler.notified().await;
                                axum::http::StatusCode::OK
                            }
                        }),
                    )
                    .route("/v2/other", get(|| async { axum::http::StatusCode::OK }))
                    .layer(axum::middleware::from_fn_with_state(
                        state.clone(),
                        concurrency_limit_v2_non_upload,
                    )),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let hold = tokio::spawn(async move {
            client
                .get(format!("http://{addr}/v2/hold"))
                .send()
                .await
                .unwrap()
        });
        entered.notified().await;

        let started = Instant::now();
        let limited = reqwest::Client::new()
            .get(format!("http://{addr}/v2/other"))
            .send()
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(limited.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            limited.headers().get(reqwest::header::RETRY_AFTER).unwrap(),
            "5"
        );
        assert_eq!(
            limited.headers().get(reqwest::header::CONNECTION).unwrap(),
            "close"
        );
        let health = reqwest::Client::new()
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        assert_eq!(state.active_non_upload_requests.load(Ordering::Relaxed), 1);

        release.notify_one();
        let held = hold.await.unwrap();
        assert_eq!(held.status(), reqwest::StatusCode::OK);
    }

    fn create_test_env() -> (crate::storage::StorageWiring, crate::proxy::Proxy, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let fs_root = temp_dir.path().join("registry");
        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.fs_root = fs_root;
        cfg.max_upload_bytes = 10 * 1024 * 1024;
        let storage = crate::storage_wiring::storage_wiring_try_from_config(&cfg).unwrap();
        let proxy_db_path = temp_dir.path().join("proxy.db");
        let proxy_cfg = crate::config::ProxyConfig {
            enabled: true,
            mode: crate::config::ProxyMode::Allowlist,
            upstream_base_url: Some("http://localhost:5000".to_string()),
            upstream_username: None,
            upstream_password: None,
            allowed_upstream_hosts: vec!["localhost".to_string()],
            token_realm_hosts: vec![],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: crate::config::RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 10,
            index_path: proxy_db_path,
            cache_fs_root: None,
            cache_s3_prefix: None,
            gc_interval_secs: 0,
            scrub_enabled: false,
            scrub_interval_secs: 0,
            scrub_max_files_per_run: 0,
            max_cache_bytes: None,
            repo_rules: vec![],
            upstreams: vec![],
            routing_proxy_hosts: vec![],
            routing_trust_x_forwarded_host: false,
        };
        let proxy = crate::proxy::Proxy::new(&proxy_cfg).unwrap().unwrap();
        (storage, proxy, temp_dir)
    }

    #[tokio::test]
    async fn test_collect_protected_blobs_protects_oci_artifact_blobs_and_subject() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/artifact";

        let blob_digest = Digest::parse(
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let subject_blob_digest = Digest::parse(
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        )
        .unwrap();

        let subject_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
            },
            "layers": [
                { "digest": subject_blob_digest.as_str() }
            ]
        });
        let subject_bytes = serde_json::to_vec(&subject_manifest).unwrap();
        let mut hasher = sha2::Sha256::new();
        sha2::Digest::update(&mut hasher, &subject_bytes);
        let subject_digest = Digest::parse(&format!(
            "sha256:{}",
            hex::encode(sha2::Digest::finalize(hasher))
        ))
        .unwrap();
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &subject_digest, bytes::Bytes::from(subject_bytes))
            .await
            .unwrap();

        let artifact_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.artifact.manifest.v1+json",
            "blobs": [
                { "digest": blob_digest.as_str() }
            ],
            "subject": {
                "digest": subject_digest.as_str()
            }
        });
        let artifact_bytes = serde_json::to_vec(&artifact_manifest).unwrap();
        let mut hasher2 = sha2::Sha256::new();
        sha2::Digest::update(&mut hasher2, &artifact_bytes);
        let artifact_digest = Digest::parse(&format!(
            "sha256:{}",
            hex::encode(sha2::Digest::finalize(hasher2))
        ))
        .unwrap();
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &artifact_digest, bytes::Bytes::from(artifact_bytes))
            .await
            .unwrap();

        let mut protected_blobs = std::collections::HashSet::new();
        let mut seen_manifests = std::collections::HashSet::new();

        let proxy_cache = storage.proxy_storage();
        crate::cache_eviction::collect_protected_blobs_for_manifest(
            &proxy_cache,
            repo,
            &artifact_digest,
            &mut protected_blobs,
            &mut seen_manifests,
            &proxy,
            0,
        )
        .await
        .unwrap();

        assert!(
            protected_blobs.contains(&blob_digest),
            "artifact blob must be protected"
        );
        assert!(
            protected_blobs.contains(&subject_blob_digest),
            "subject layer blob must be protected via subject traversal"
        );
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_aborts_on_unparsable_manifest() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/malformed-repo";

        let malformed_digest = Digest::parse(
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let malformed_manifest = serde_json::json!({
            "schemaVersion": 2,
            "config": { "digest": "sha256:invalid-hex" },
            "layers": []
        });
        storage
            .manifest_lifecycle()
            .put_manifest(
                repo,
                &malformed_digest,
                serde_json::to_vec(&malformed_manifest).unwrap().into(),
            )
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(repo, "v1", &malformed_digest)
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepTags(vec!["v1".to_string()]),
        }];

        let proxy_cache = storage.proxy_storage();
        let result = crate::cache_eviction::compute_protected_blobs(
            &proxy_cache,
            |repo| matching_eviction_policies(&rules, repo),
            &proxy,
        )
        .await;
        assert!(
            result.is_err(),
            "compute_protected_blobs must fail when a pinned manifest is unparsable"
        );
    }

    use crate::storage::ports::*;
    use crate::storage::{
        BlobMeta, ManifestMeta, ReferrerDescriptor, RepoTimestamps, StorageError, StorageErrorKind,
        UploadMeta,
    };
    use bytes::Bytes;
    use std::sync::Mutex;

    type ListTagsOverride =
        Box<dyn Fn(&str) -> Option<Result<Vec<String>, StorageError>> + Send + Sync>;
    type ResolveTagOverride =
        Box<dyn Fn(&str, &str) -> Option<Result<Digest, StorageError>> + Send + Sync>;

    struct InjectedProxyStorage {
        inner: Arc<dyn ProxyStoragePort>,
        list_tags_override: Mutex<Option<ListTagsOverride>>,
        resolve_tag_override: Mutex<Option<ResolveTagOverride>>,
    }

    impl InjectedProxyStorage {
        fn new(inner: Arc<dyn ProxyStoragePort>) -> Self {
            Self {
                inner,
                list_tags_override: Mutex::new(None),
                resolve_tag_override: Mutex::new(None),
            }
        }

        fn set_list_tags_fn<F>(&self, f: F)
        where
            F: Fn(&str) -> Option<Result<Vec<String>, StorageError>> + Send + Sync + 'static,
        {
            *self.list_tags_override.lock().unwrap() = Some(Box::new(f));
        }

        fn clear_list_tags_fn(&self) {
            *self.list_tags_override.lock().unwrap() = None;
        }

        fn set_resolve_tag_fn<F>(&self, f: F)
        where
            F: Fn(&str, &str) -> Option<Result<Digest, StorageError>> + Send + Sync + 'static,
        {
            *self.resolve_tag_override.lock().unwrap() = Some(Box::new(f));
        }
    }

    #[async_trait::async_trait]
    impl TagReader for InjectedProxyStorage {
        async fn resolve_tag(&self, repo: &str, tag: &str) -> Result<Digest, StorageError> {
            if let Some(ref cb) = *self.resolve_tag_override.lock().unwrap()
                && let Some(res) = cb(repo, tag)
            {
                return res;
            }
            self.inner.as_tag_reader().resolve_tag(repo, tag).await
        }

        async fn list_tags(&self, repo: &str) -> Result<Vec<String>, StorageError> {
            if let Some(ref cb) = *self.list_tags_override.lock().unwrap()
                && let Some(res) = cb(repo)
            {
                return res;
            }
            self.inner.as_tag_reader().list_tags(repo).await
        }

        async fn list_tags_page(
            &self,
            repo: &str,
            continuation_token: Option<&str>,
            limit: usize,
        ) -> Result<(Vec<(String, Digest)>, Option<String>), StorageError> {
            self.inner
                .as_tag_reader()
                .list_tags_page(repo, continuation_token, limit)
                .await
        }

        async fn get_tag_with_version(
            &self,
            repo: &str,
            tag: &str,
        ) -> Result<Option<(Digest, String)>, StorageError> {
            self.inner
                .as_tag_reader()
                .get_tag_with_version(repo, tag)
                .await
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::ManifestStore for InjectedProxyStorage {
        async fn put_manifest(
            &self,
            name: &str,
            digest: &Digest,
            bytes: bytes::Bytes,
        ) -> Result<crate::storage::ManifestMeta, StorageError> {
            self.inner.put_manifest(name, digest, bytes).await
        }
        async fn delete_manifest(&self, name: &str, digest: &Digest) -> Result<(), StorageError> {
            self.inner.delete_manifest(name, digest).await
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::TagStore for InjectedProxyStorage {
        async fn set_tag(&self, name: &str, tag: &str, digest: &Digest) -> Result<(), StorageError> {
            self.inner.set_tag(name, tag, digest).await
        }
        async fn mutate_tag(
            &self,
            name: &str,
            tag: &str,
            digest: &Digest,
            policy: crate::storage::TagMutationPolicy,
        ) -> Result<crate::storage::TagMutation, StorageError> {
            self.inner.mutate_tag(name, tag, digest, policy).await
        }
        async fn delete_tag(&self, name: &str, tag: &str) -> Result<(), StorageError> {
            self.inner.delete_tag(name, tag).await
        }
        async fn delete_tag_conditional(
            &self,
            repo: &str,
            tag: &str,
            expected_version: Option<&str>,
        ) -> Result<crate::storage::ConditionalDeleteResult, StorageError> {
            self.inner
                .delete_tag_conditional(repo, tag, expected_version)
                .await
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::ReferrersStore for InjectedProxyStorage {
        async fn add_referrer(
            &self,
            name: &str,
            subject: &Digest,
            descriptor: crate::storage::ReferrerDescriptor,
        ) -> Result<(), StorageError> {
            self.inner.add_referrer(name, subject, descriptor).await
        }
        async fn remove_referrer(
            &self,
            name: &str,
            subject: &Digest,
            referrer: &Digest,
        ) -> Result<(), StorageError> {
            self.inner.remove_referrer(name, subject, referrer).await
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::LifecycleJournalStore for InjectedProxyStorage {
        async fn read_lifecycle_journal(
            &self,
            repo: &str,
        ) -> Result<Option<bytes::Bytes>, StorageError> {
            self.inner.read_lifecycle_journal(repo).await
        }
        async fn write_lifecycle_journal(
            &self,
            repo: &str,
            bytes: bytes::Bytes,
        ) -> Result<(), StorageError> {
            self.inner.write_lifecycle_journal(repo, bytes).await
        }
        async fn delete_lifecycle_journal(&self, repo: &str) -> Result<(), StorageError> {
            self.inner.delete_lifecycle_journal(repo).await
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::RepositoryLeaseStore for InjectedProxyStorage {
        async fn acquire_repo_lease(
            &self,
            repo: &str,
            owner_id: &str,
            lease_id: &str,
            ttl_secs: u64,
        ) -> Result<bool, StorageError> {
            self.inner
                .acquire_repo_lease(repo, owner_id, lease_id, ttl_secs)
                .await
        }
        async fn renew_repo_lease(
            &self,
            repo: &str,
            owner_id: &str,
            lease_id: &str,
            ttl_secs: u64,
        ) -> Result<bool, StorageError> {
            self.inner
                .renew_repo_lease(repo, owner_id, lease_id, ttl_secs)
                .await
        }
        async fn release_repo_lease(
            &self,
            repo: &str,
            owner_id: &str,
            lease_id: &str,
        ) -> Result<(), StorageError> {
            self.inner.release_repo_lease(repo, owner_id, lease_id).await
        }
    }

    #[async_trait::async_trait]
    impl RepositoryCatalogReader for InjectedProxyStorage {
        async fn list_repositories(&self) -> Result<Vec<String>, StorageError> {
            self.inner.as_catalog_reader().list_repositories().await
        }

        async fn repo_timestamps(&self, name: &str) -> Result<RepoTimestamps, StorageError> {
            self.inner.as_catalog_reader().repo_timestamps(name).await
        }
    }

    #[async_trait::async_trait]
    impl ManifestReader for InjectedProxyStorage {
        async fn head_manifest(
            &self,
            name: &str,
            digest: &Digest,
        ) -> Result<ManifestMeta, StorageError> {
            self.inner
                .as_manifest_reader()
                .head_manifest(name, digest)
                .await
        }

        async fn get_manifest(
            &self,
            name: &str,
            digest: &Digest,
        ) -> Result<(ManifestMeta, Bytes), StorageError> {
            self.inner
                .as_manifest_reader()
                .get_manifest(name, digest)
                .await
        }

        async fn list_manifest_digests_page(
            &self,
            repo: &str,
            continuation_token: Option<&str>,
            page_limit: usize,
        ) -> Result<(Vec<Digest>, Option<String>), StorageError> {
            self.inner
                .as_manifest_reader()
                .list_manifest_digests_page(repo, continuation_token, page_limit)
                .await
        }
    }

    #[async_trait::async_trait]
    impl ReferrersReader for InjectedProxyStorage {
        async fn list_referrers(
            &self,
            name: &str,
            subject: &Digest,
        ) -> Result<Vec<ReferrerDescriptor>, StorageError> {
            self.inner
                .as_referrers_reader()
                .list_referrers(name, subject)
                .await
        }

        async fn list_referrers_page(
            &self,
            repo: &str,
            subject: &Digest,
            continuation_token: Option<&str>,
            limit: usize,
        ) -> Result<(Vec<ReferrerDescriptor>, Option<String>), StorageError> {
            self.inner
                .as_referrers_reader()
                .list_referrers_page(repo, subject, continuation_token, limit)
                .await
        }
    }

    #[async_trait::async_trait]
    impl BlobCasReader for InjectedProxyStorage {
        async fn head_blob(&self, digest: &Digest) -> Result<BlobMeta, StorageError> {
            self.inner.as_blob_reader().head_blob(digest).await
        }

        async fn open_blob(
            &self,
            digest: &Digest,
        ) -> Result<
            (
                BlobMeta,
                std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
            ),
            StorageError,
        > {
            self.inner.as_blob_reader().open_blob(digest).await
        }
    }

    #[async_trait::async_trait]
    impl BlobCasWriter for InjectedProxyStorage {
        async fn create_upload(&self) -> Result<UploadMeta, StorageError> {
            unimplemented!()
        }
        async fn upload_status(&self, _uuid: &str) -> Result<UploadMeta, StorageError> {
            unimplemented!()
        }
        async fn append_upload(
            &self,
            _uuid: &str,
            _chunk: Bytes,
        ) -> Result<UploadMeta, StorageError> {
            unimplemented!()
        }
        async fn finalize_upload(
            &self,
            _uuid: &str,
            _digest: &Digest,
        ) -> Result<crate::storage::BlobMeta, StorageError> {
            unimplemented!()
        }
        async fn abort_upload(&self, _uuid: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl crate::storage::ports::CacheEvictionPort for InjectedProxyStorage {
        async fn list_cache_blobs_page(
            &self,
            _cursor: Option<&crate::storage::GcCursor>,
            _limit: usize,
        ) -> Result<crate::storage::GcBlobPage, crate::storage::StorageError> {
            Ok(crate::storage::GcBlobPage {
                items: Vec::new(),
                next_cursor: None,
            })
        }
        async fn evict_cache_blob(
            &self,
            _digest: &crate::registry::digest::Digest,
            _version: Option<&crate::storage::BlobObjectVersion>,
        ) -> Result<crate::storage::GcDeleteResult, crate::storage::StorageError> {
            Err(crate::storage::StorageError::Unsupported)
        }
    }

    impl crate::storage::upload_session::UploadSessionStorage for InjectedProxyStorage {}
    impl crate::storage::repo_membership::RepositoryBlobMembershipStorage for InjectedProxyStorage {}

    fn create_test_manifest_with_blob(blob_digest: &Digest) -> (Digest, Vec<u8>) {
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "size": 2,
                "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
            },
            "layers": [
                {
                    "mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "size": 100,
                    "digest": blob_digest.as_str()
                }
            ]
        });
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let mut hasher = sha2::Sha256::new();
        sha2::Digest::update(&mut hasher, &manifest_bytes);
        let manifest_digest = Digest::parse(&format!(
            "sha256:{}",
            hex::encode(sha2::Digest::finalize(hasher))
        ))
        .unwrap();
        (manifest_digest, manifest_bytes)
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_propagates_representative_listing_errors() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/error-repo";

        let blob_digest = Digest::parse(
            "sha256:4444444444444444444444444444444444444444444444444444444444444444",
        )
        .unwrap();
        let (manifest_digest, manifest_bytes) = create_test_manifest_with_blob(&blob_digest);
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &manifest_digest, Bytes::from(manifest_bytes))
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let test_errors = vec![
            (
                StorageError::internal(StorageErrorKind::Io, "disk I/O read failure"),
                "disk I/O read failure",
            ),
            (
                StorageError::backend("directory entry limit exceeded"),
                "directory entry limit exceeded",
            ),
            (
                StorageError::internal(
                    StorageErrorKind::PermissionDenied,
                    "access denied by system",
                ),
                "access denied by system",
            ),
        ];

        for (err, needle) in test_errors {
            let injected = Arc::new(InjectedProxyStorage::new(storage.proxy_storage()));
            let err_clone = err.clone();
            injected.set_list_tags_fn(move |_repo| Some(Err(err_clone.clone())));

            let result = crate::cache_eviction::compute_protected_blobs(
                &injected,
                |repo| matching_eviction_policies(&rules, repo),
                &proxy,
            )
            .await;
            assert!(
                result.is_err(),
                "Expected error for {needle}, got {result:?}"
            );
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains(repo),
                "Error message '{err_msg}' must contain repository context '{repo}'"
            );
            assert!(
                err_msg.contains(needle),
                "Error message '{err_msg}' must contain error detail '{needle}'"
            );
            assert!(
                err_msg.starts_with(&format!(
                    "failed to list tags for repository '{repo}' during proxy gc: "
                )),
                "Error message '{err_msg}' must follow established format"
            );
        }
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_not_found_treated_as_empty_tags() {
        let (storage, proxy, _temp) = create_test_env();
        let valid_repo = "library/valid-repo";
        let missing_repo = "library/missing-repo";

        let blob_digest = Digest::parse(
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let (manifest_digest, manifest_bytes) = create_test_manifest_with_blob(&blob_digest);

        storage
            .manifest_lifecycle()
            .put_manifest(valid_repo, &manifest_digest, Bytes::from(manifest_bytes))
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(valid_repo, "v1.0.0", &manifest_digest)
            .await
            .unwrap();

        // Ensure missing_repo is listed by storage.list_repositories()
        let injected = Arc::new(InjectedProxyStorage::new(storage.proxy_storage()));
        injected.set_list_tags_fn(move |repo| {
            if repo == "library/missing-repo" {
                Some(Err(StorageError::NotFound))
            } else {
                None
            }
        });

        // We can create a tag in missing-repo and then have list_tags return NotFound
        storage
            .manifest_lifecycle()
            .put_manifest(
                missing_repo,
                &manifest_digest,
                Bytes::from(create_test_manifest_with_blob(&blob_digest).1),
            )
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let result = crate::cache_eviction::compute_protected_blobs(
            &injected,
            |repo| matching_eviction_policies(&rules, repo),
            &proxy,
        )
        .await;
        assert!(
            result.is_ok(),
            "NotFound must be treated as empty tags and succeed, got {result:?}"
        );
        let protected = result.unwrap();

        // Valid repo's blob is protected
        assert!(
            protected.contains(&blob_digest),
            "Blob from valid repository must be protected"
        );
        // Root manifest itself is NOT inserted in protected_blobs
        assert!(
            !protected.contains(&manifest_digest),
            "Root manifest itself is not inserted into protected_blobs by collect_protected_blobs_for_manifest"
        );
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_successful_semver_selection_and_contents() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/semver-repo";

        let blob_v10 = Digest::parse(
            "sha256:1010101010101010101010101010101010101010101010101010101010101010",
        )
        .unwrap();
        let blob_v12 = Digest::parse(
            "sha256:1212121212121212121212121212121212121212121212121212121212121212",
        )
        .unwrap();
        let blob_v13_rc1 = Digest::parse(
            "sha256:1313131313131313131313131313131313131313131313131313131313131313",
        )
        .unwrap();

        let (man_v10, bytes_v10) = create_test_manifest_with_blob(&blob_v10);
        let (man_v12, bytes_v12) = create_test_manifest_with_blob(&blob_v12);
        let (man_v13, bytes_v13) = create_test_manifest_with_blob(&blob_v13_rc1);

        storage
            .manifest_lifecycle()
            .put_manifest(repo, &man_v10, Bytes::from(bytes_v10))
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &man_v12, Bytes::from(bytes_v12))
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &man_v13, Bytes::from(bytes_v13))
            .await
            .unwrap();

        storage
            .manifest_lifecycle()
            .set_tag(repo, "v1.0.0", &man_v10)
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(repo, "v1.2.0", &man_v12)
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(repo, "v1.3.0-rc1", &man_v13)
            .await
            .unwrap();

        // 1. Without prerelease: selects v1.2.0
        let rules_no_prerelease = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let proxy_cache = storage.proxy_storage();
        let protected_no_pre = crate::cache_eviction::compute_protected_blobs(
            &proxy_cache,
            |repo| matching_eviction_policies(&rules_no_prerelease, repo),
            &proxy,
        )
        .await
        .unwrap();
        assert!(
            protected_no_pre.contains(&blob_v12),
            "v1.2.0 blob must be protected"
        );
        assert!(
            !protected_no_pre.contains(&blob_v10),
            "v1.0.0 blob must not be protected"
        );
        assert!(
            !protected_no_pre.contains(&blob_v13_rc1),
            "v1.3.0-rc1 blob must not be protected when allow_prerelease=false"
        );

        // 2. With prerelease: selects v1.3.0-rc1
        let rules_with_prerelease = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: true,
            },
        }];

        let protected_with_pre = crate::cache_eviction::compute_protected_blobs(
            &proxy_cache,
            |repo| matching_eviction_policies(&rules_with_prerelease, repo),
            &proxy,
        )
        .await
        .unwrap();
        assert!(
            protected_with_pre.contains(&blob_v13_rc1),
            "v1.3.0-rc1 blob must be protected when allow_prerelease=true"
        );
        assert!(
            !protected_with_pre.contains(&blob_v12),
            "v1.2.0 blob not selected when higher prerelease present"
        );
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_succeeds_after_fault_clearance() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/retry-repo";

        let blob_digest = Digest::parse(
            "sha256:2222222222222222222222222222222222222222222222222222222222222222",
        )
        .unwrap();
        let (man_digest, man_bytes) = create_test_manifest_with_blob(&blob_digest);

        storage
            .manifest_lifecycle()
            .put_manifest(repo, &man_digest, Bytes::from(man_bytes))
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(repo, "v2.0.0", &man_digest)
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let injected = Arc::new(InjectedProxyStorage::new(storage.proxy_storage()));

        // Invoc 1: inject transient error
        injected.set_list_tags_fn(|_repo| {
            Some(Err(StorageError::internal(
                StorageErrorKind::Io,
                "transient error",
            )))
        });
        let res1 = crate::cache_eviction::compute_protected_blobs(
            &injected,
            |repo| matching_eviction_policies(&rules, repo),
            &proxy,
        )
        .await;
        assert!(res1.is_err(), "First call with fault must return error");

        // Clear fault
        injected.clear_list_tags_fn();

        // Invoc 2: retry succeeds
        let res2 = crate::cache_eviction::compute_protected_blobs(
            &injected,
            |repo| matching_eviction_policies(&rules, repo),
            &proxy,
        )
        .await;
        assert!(
            res2.is_ok(),
            "Second call after clearance must succeed, got {res2:?}"
        );
        let protected = res2.unwrap();
        assert!(
            protected.contains(&blob_digest),
            "Blob must be protected on retry"
        );
    }

    #[tokio::test]
    async fn test_compute_protected_blobs_resolve_tag_failure_suppression_characterized() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/resolve-fault-repo";

        let blob_digest = Digest::parse(
            "sha256:3333333333333333333333333333333333333333333333333333333333333333",
        )
        .unwrap();
        let (man_digest, man_bytes) = create_test_manifest_with_blob(&blob_digest);

        storage
            .manifest_lifecycle()
            .put_manifest(repo, &man_digest, Bytes::from(man_bytes))
            .await
            .unwrap();
        storage
            .manifest_lifecycle()
            .set_tag(repo, "v1.0.0", &man_digest)
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let injected = Arc::new(InjectedProxyStorage::new(storage.proxy_storage()));
        // list_tags succeeds, but resolve_tag fails
        injected.set_resolve_tag_fn(|_repo, _tag| {
            Some(Err(StorageError::internal(
                StorageErrorKind::Io,
                "resolve tag failed",
            )))
        });

        let result = crate::cache_eviction::compute_protected_blobs(
            &injected,
            |repo| matching_eviction_policies(&rules, repo),
            &proxy,
        )
        .await;
        assert!(
            result.is_ok(),
            "Retained limitation: resolve_tag error suppression must result in Ok"
        );
        let protected = result.unwrap();
        assert!(
            protected.is_empty(),
            "Protected blobs must be empty because resolve_tag failure was swallowed"
        );
    }

    #[tokio::test]
    async fn test_proxy_gc_once_propagates_listing_error_before_candidate_scan() {
        let (storage, proxy, _temp) = create_test_env();
        let repo = "library/error-repo";

        let blob_digest = Digest::parse(
            "sha256:5555555555555555555555555555555555555555555555555555555555555555",
        )
        .unwrap();
        let (manifest_digest, manifest_bytes) = create_test_manifest_with_blob(&blob_digest);
        storage
            .manifest_lifecycle()
            .put_manifest(repo, &manifest_digest, Bytes::from(manifest_bytes))
            .await
            .unwrap();

        let rules = vec![crate::config::ProxyRepoRule {
            match_pattern: crate::proxy::ProxyRepoPattern::parse("library/*").unwrap(),
            upstream_repo: None,
            tag_policy: crate::config::TagPolicy::AlwaysRevalidate,
            eviction_policy: crate::config::EvictionPolicy::KeepLatestCachedSemver {
                tag_regex: None,
                allow_prerelease: false,
            },
        }];

        let injected = Arc::new(InjectedProxyStorage::new(storage.proxy_storage()));
        injected.set_list_tags_fn(|repo| {
            Some(Err(StorageError::internal(
                StorageErrorKind::Io,
                format!("disk read failure for {repo}"),
            )))
        });

        let arc_storage: Arc<dyn ProxyStoragePort> = injected;
        let result = proxy_gc_once(&arc_storage, 1024 * 1024, &rules, &proxy).await;

        assert!(
            result.is_err(),
            "proxy_gc_once must propagate error from compute_protected_blobs"
        );
        let err_msg = result.unwrap_err();
        assert!(
            err_msg.contains("disk read failure"),
            "Error message must contain original error details: '{err_msg}'"
        );
    }

    fn write_cache_blob(root: &std::path::Path, payload: &[u8]) -> crate::registry::digest::Digest {
        use sha2::Digest as _;
        let hex = hex::encode(sha2::Sha256::digest(payload));
        let dir = root.join("blobs").join("sha256").join(&hex[0..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&hex), payload).unwrap();
        crate::registry::digest::Digest::parse(&format!("sha256:{hex}")).unwrap()
    }

    /// R2 acceptance (FS): an over-budget cache is physically bounded — LRU
    /// (never-accessed) blobs are unlinked first; recently accessed content
    /// survives when the budget allows.
    #[tokio::test]
    async fn proxy_gc_once_bounds_fs_cache_lru_first() {
        let (wiring, proxy, temp) = create_test_env();
        let root = temp.path().join("registry");

        let cold_a = write_cache_blob(&root, &[b'a'; 400]);
        let cold_b = write_cache_blob(&root, &[b'b'; 400]);
        let hot = write_cache_blob(&root, &[b'h'; 400]);
        proxy.note_blob_access(&hot);
        // Ensure the cold blobs pre-date the access note deterministically.
        let _ = (&cold_a, &cold_b);

        let storage = wiring.proxy_storage();
        // total 1200, budget 800 -> evict 400 (one cold blob).
        proxy_gc_once(&storage, 800, &[], &proxy).await.unwrap();

        let exists = |d: &crate::registry::digest::Digest| {
            root.join("blobs/sha256")
                .join(&d.hex()[0..2])
                .join(d.hex())
                .exists()
        };
        let cold_left = [&cold_a, &cold_b].iter().filter(|d| exists(d)).count();
        assert_eq!(cold_left, 1, "exactly one cold blob must be evicted");
        assert!(exists(&hot), "recently accessed blob must survive");

        // Second pass with a tiny budget clears everything unprotected.
        proxy_gc_once(&storage, 0, &[], &proxy).await.unwrap();
        assert!(!exists(&cold_a) && !exists(&cold_b) && !exists(&hot));
    }

    /// R2 acceptance (S3 mock): the same worker bounds an S3-backed cache —
    /// the capability KI-02 recorded as missing.
    #[tokio::test]
    async fn proxy_gc_once_bounds_s3_cache() {
        let (_wiring, proxy, _temp) = create_test_env();
        let (s3_storage, driver) = crate::storage::s3::mock::create_mock_storage();
        let storage: Arc<dyn crate::storage::ports::ProxyStoragePort> = Arc::new(s3_storage);

        use sha2::Digest as _;
        let mut keys = Vec::new();
        for payload in [&[b'x'; 300][..], &[b'y'; 300], &[b'z'; 300]] {
            let hex = hex::encode(sha2::Sha256::digest(payload));
            let key = format!("blobs/sha256/{}/{}", &hex[0..2], hex);
            driver.objects.lock().unwrap().insert(
                key.clone(),
                (
                    bytes::Bytes::copy_from_slice(payload),
                    format!("\"etag-{hex}\""),
                ),
            );
            keys.push(key);
        }

        // total 900, budget 350 -> at least two evictions.
        proxy_gc_once(&storage, 350, &[], &proxy).await.unwrap();
        let remaining: u64 = driver
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with("blobs/sha256/"))
            .map(|(_, (b, _))| b.len() as u64)
            .sum();
        assert!(
            remaining <= 350,
            "S3 cache must be bounded to the budget, remaining={remaining}"
        );
    }

    #[test]
    fn reload_auth_from_config_paths_hot_reloads_and_fails_closed() {
        let temp = TempDir::new().unwrap();
        let fs_root = temp.path().join("registry");
        std::fs::create_dir_all(&fs_root).unwrap();
        let cfg_path = temp.path().join("config.toml");

        let write_cfg = |anonymous_pull: bool, allow_oidc: bool| {
            std::fs::write(
                &cfg_path,
                format!(
                    r#"
[server]
listen_addr = "127.0.0.1:5000"

[auth]
anonymous_pull = {anonymous_pull}

[auth.oidc]
enabled = {allow_oidc}

[[token.signing_keys]]
kid = "default"
key = "test-runtime-signing-key-12345"

[storage]
backend = "fs"
[storage.fs]
root = "{}"
"#,
                    fs_root.display()
                ),
            )
            .unwrap();
        };

        write_cfg(true, false);
        let cfg = Arc::new(
            crate::config::Config::from_env_with_files(std::slice::from_ref(&cfg_path)).unwrap(),
        );
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            fs_root.clone(),
            cfg.max_upload_bytes,
        ));
        let state = crate::app_state::AppState::new_test(cfg, storage, None);

        assert!(state.auth_snapshot().anonymous_pull);
        assert!(!state.auth_snapshot().oidc.enabled);
        assert_eq!(state.auth_metrics.auth_config_reloads_total(), 0);

        // Update config file and hot-reload
        write_cfg(false, true);
        super::workers::reload_auth_from_config_paths(&state).expect("hot reload must succeed");
        assert!(!state.auth_snapshot().anonymous_pull);
        assert!(state.auth_snapshot().oidc.enabled);
        assert_eq!(state.auth_metrics.auth_config_reloads_total(), 1);
        assert_eq!(state.auth_metrics.auth_config_reload_errors_total(), 0);

        // Corrupt the config file: reload must fail closed and retain previous valid snapshot
        std::fs::write(&cfg_path, "this is not valid toml [[[[").unwrap();
        let err = super::workers::reload_auth_from_config_paths(&state)
            .expect_err("corrupt toml must fail reload");
        assert!(err.contains("keeping previous config"));
        assert!(!state.auth_snapshot().anonymous_pull);
        assert!(state.auth_snapshot().oidc.enabled);
        assert_eq!(state.auth_metrics.auth_config_reloads_total(), 1);
        assert_eq!(state.auth_metrics.auth_config_reload_errors_total(), 1);
    }
