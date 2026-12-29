use super::egress::is_blocked_ip;
use super::*;
use std::net::IpAddr;
    use tempfile::TempDir;

    fn create_test_proxy() -> (Proxy, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("proxy.db");
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Allowlist,
            upstream_base_url: Some("http://localhost:5000".to_string()),
            upstream_username: None,
            upstream_password: None,
            allowed_upstream_hosts: vec!["localhost".to_string()],
            token_realm_hosts: vec!["auth.example.test".to_string()],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 10,
            index_path: db_path,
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
        let proxy = Proxy::new(&cfg).unwrap().unwrap();
        (proxy, temp_dir)
    }

    #[test]
    fn mapped_ipv4_addresses_are_blocked_like_ipv4() {
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let mapped_link_local: IpAddr = "::ffff:169.254.169.254".parse().unwrap();
        let mapped_public: IpAddr = "::ffff:1.1.1.1".parse().unwrap();
        let public_v6: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        assert!(is_blocked_ip(mapped_loopback));
        assert!(is_blocked_ip(mapped_link_local));
        assert!(!is_blocked_ip(mapped_public));
        assert!(!is_blocked_ip(public_v6));
        assert!(is_blocked_ip("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn nat64_to_a_blocked_ipv4_and_cgnat_are_blocked() {
        let nat64_loopback: IpAddr = "64:ff9b::7f00:1".parse().unwrap();
        let nat64_private: IpAddr = "64:ff9b::c0a8:1".parse().unwrap();
        let nat64_public: IpAddr = "64:ff9b::101:101".parse().unwrap();
        let cgnat_low: IpAddr = "100.64.0.1".parse().unwrap();
        let cgnat_high: IpAddr = "100.127.255.1".parse().unwrap();
        let below_cgnat: IpAddr = "100.63.255.255".parse().unwrap();
        let above_cgnat: IpAddr = "100.128.0.1".parse().unwrap();
        assert!(is_blocked_ip(nat64_loopback));
        assert!(is_blocked_ip(nat64_private));
        assert!(!is_blocked_ip(nat64_public));
        assert!(is_blocked_ip(cgnat_low));
        assert!(is_blocked_ip(cgnat_high));
        assert!(!is_blocked_ip(below_cgnat));
        assert!(!is_blocked_ip(above_cgnat));
    }

    #[test]
    fn token_realm_hosts_are_explicit() {
        let (proxy, _temp) = create_test_proxy();
        assert!(proxy.is_token_realm_host_allowed("localhost"));
        assert!(proxy.is_token_realm_host_allowed("auth.example.test"));
        assert!(!proxy.is_token_realm_host_allowed("evil.example.test"));
        assert!(!proxy.is_token_realm_host_allowed("auth.docker.io"));
    }

    #[test]
    fn content_allowlist_hosts_are_not_credential_hosts() {
        let temp_dir = TempDir::new().unwrap();
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Allowlist,
            upstream_base_url: Some("https://registry.example.test".to_string()),
            upstream_username: Some("user".to_string()),
            upstream_password: Some(naust_auth::SecretString::new("secret")),
            allowed_upstream_hosts: vec![
                "registry.example.test".to_string(),
                "cdn.example.test".to_string(),
            ],
            token_realm_hosts: vec!["auth.example.test".to_string()],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: RedirectPolicy::SameHost,
            max_concurrent_upstream: 10,
            index_path: temp_dir.path().join("proxy.db"),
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
        let proxy = Proxy::new(&cfg).unwrap().unwrap();
        assert!(
            proxy
                .upstream_host_allow
                .iter()
                .any(|h| h == "cdn.example.test")
        );
        assert!(proxy.is_token_realm_host_allowed("registry.example.test"));
        assert!(proxy.is_token_realm_host_allowed("auth.example.test"));
        assert!(!proxy.is_token_realm_host_allowed("cdn.example.test"));
    }

    #[test]
    fn test_index_manifest_handles_oci_artifact_blobs_and_subject() {
        let (proxy, _temp) = create_test_proxy();
        let repo = "library/artifact";
        let digest = Digest::parse(
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let blob_digest = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let subject_digest =
            "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        let artifact_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.artifact.manifest.v1+json",
            "blobs": [{ "digest": blob_digest }],
            "subject": { "digest": subject_digest }
        });
        let bytes = serde_json::to_vec(&artifact_json).unwrap();

        proxy.index_manifest(repo, &digest, &bytes);
        let refs = proxy
            .get_manifest_refs(repo, &digest)
            .expect("indexed refs");

        let blob_refs: Vec<String> = refs.blob_references().map(|d| d.as_str()).collect();
        assert_eq!(blob_refs, vec![blob_digest]);

        let manifest_refs: Vec<String> = refs.manifest_references().map(|d| d.as_str()).collect();
        assert_eq!(manifest_refs, vec![subject_digest]);
    }

    #[test]
    fn test_index_manifest_handles_image_manifest_and_index() {
        let (proxy, _temp) = create_test_proxy();
        let repo = "library/image";
        let img_digest = Digest::parse(
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let cfg_digest = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let layer_digest =
            "sha256:3333333333333333333333333333333333333333333333333333333333333333";

        let img_json = serde_json::json!({
            "schemaVersion": 2,
            "config": { "digest": cfg_digest },
            "layers": [{ "digest": layer_digest }]
        });
        proxy.index_manifest(repo, &img_digest, &serde_json::to_vec(&img_json).unwrap());

        let refs = proxy
            .get_manifest_refs(repo, &img_digest)
            .expect("indexed image refs");
        let blob_refs: Vec<String> = refs.blob_references().map(|d| d.as_str()).collect();
        assert_eq!(blob_refs, vec![cfg_digest, layer_digest]);
    }

    #[test]
    fn test_index_manifest_rejects_malformed_and_does_not_index_partial_graph() {
        let (proxy, _temp) = create_test_proxy();
        let repo = "library/malformed";
        let digest = Digest::parse(
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();

        // Mixed valid and invalid layer digest
        let malformed_json = serde_json::json!({
            "schemaVersion": 2,
            "config": { "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222" },
            "layers": [
                { "digest": "sha256:invalid-hex" }
            ]
        });
        proxy.index_manifest(repo, &digest, &serde_json::to_vec(&malformed_json).unwrap());

        assert!(
            proxy.get_manifest_refs(repo, &digest).is_none(),
            "malformed manifest must not be indexed in proxy db"
        );
    }

    #[tokio::test]
    async fn test_upstream_connection_handles_scoped_anonymous_bearer_registries() {
        use axum::{
            Router,
            http::{HeaderValue, StatusCode, header},
            response::IntoResponse,
            routing::get,
        };

        async fn spawn_mock_registry(token_status: StatusCode) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let base_url = format!("http://{addr}");
            let realm = format!("{base_url}/token");

            let app = Router::new()
                .route(
                    "/v2/",
                    get(move || {
                        let www = format!("Bearer realm=\"{realm}\",service=\"mock.registry\"");
                        async move {
                            (
                                StatusCode::UNAUTHORIZED,
                                [(
                                    header::WWW_AUTHENTICATE,
                                    HeaderValue::from_str(&www).unwrap(),
                                )],
                            )
                                .into_response()
                        }
                    }),
                )
                .route(
                    "/token",
                    get(move || async move { (token_status, "").into_response() }),
                );

            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            base_url
        }

        // GHCR-style anonymous probe: /token returns 403 without a repo scope -> ok for anonymous.
        let ghcr_url = spawn_mock_registry(StatusCode::FORBIDDEN).await;
        let anon_ghcr = Proxy::test_upstream_connection(&ghcr_url, None, None, false, &[]).await;
        assert!(anon_ghcr.reachable);
        assert!(anon_ghcr.auth_ok, "expected auth_ok=true for anonymous 403 scoped token endpoint: {anon_ghcr:?}");
        assert_eq!(anon_ghcr.status_code, Some(403));
        assert!(anon_ghcr.error.is_none());

        // Quay-style anonymous probe: /token returns 401 without a repo scope -> ok for anonymous.
        let quay_url = spawn_mock_registry(StatusCode::UNAUTHORIZED).await;
        let anon_quay = Proxy::test_upstream_connection(&quay_url, None, None, false, &[]).await;
        assert!(anon_quay.reachable);
        assert!(anon_quay.auth_ok, "expected auth_ok=true for anonymous 401 scoped token endpoint: {anon_quay:?}");
        assert_eq!(anon_quay.status_code, Some(401));
        assert!(anon_quay.error.is_none());

        // With explicit credentials, 401 or 403 MUST still fail auth_ok!
        let auth_fail =
            Proxy::test_upstream_connection(&quay_url, Some("user"), Some("bad-pass"), false, &[])
                .await;
        assert!(auth_fail.reachable);
        assert!(!auth_fail.auth_ok, "invalid credentials must fail auth_ok");
        assert_eq!(auth_fail.status_code, Some(401));
        assert!(auth_fail.error.is_some());

        // 500 on token endpoint MUST fail even anonymously.
        let err_url = spawn_mock_registry(StatusCode::INTERNAL_SERVER_ERROR).await;
        let anon_err = Proxy::test_upstream_connection(&err_url, None, None, false, &[]).await;
        assert!(anon_err.reachable);
        assert!(!anon_err.auth_ok, "500 from token endpoint must fail auth_ok");
        assert_eq!(anon_err.status_code, Some(500));
        assert!(anon_err.error.is_some());
    }

    #[test]
    fn evaluate_upstream_warnings_are_vendor_agnostic() {
        let w = super::evaluate_upstream_warnings("same_host", true, true);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].code, "REDIRECT_POLICY_BLOCKS_CDN");

        let ok = super::evaluate_upstream_warnings("any_public", true, true);
        assert!(ok.is_empty());

        let unroutable = super::evaluate_upstream_warnings("any_public", true, false);
        assert_eq!(unroutable.len(), 1);
        assert_eq!(unroutable[0].code, "NO_ROUTING_MATCHER");

        let both = super::evaluate_upstream_warnings("disabled", true, false);
        let codes: Vec<&str> = both.iter().map(|x| x.code.as_str()).collect();
        assert_eq!(codes, vec!["REDIRECT_POLICY_BLOCKS_CDN", "NO_ROUTING_MATCHER"]);
    }

    #[test]
    fn proxy_mode_any_defaults_to_always_revalidate() {
        let tmp = std::env::temp_dir().join(format!("naust-proxy-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Any,
            upstream_base_url: Some("http://127.0.0.1:5000".to_string()),
            upstream_username: None,
            upstream_password: None,
            allowed_upstream_hosts: vec!["127.0.0.1".to_string()],
            token_realm_hosts: vec![],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 4,
            index_path: tmp.join("index"),
            cache_fs_root: None,
            cache_s3_prefix: None,
            gc_interval_secs: 3600,
            scrub_enabled: false,
            scrub_interval_secs: 3600,
            scrub_max_files_per_run: 100,
            max_cache_bytes: None,
            repo_rules: vec![],
            upstreams: vec![],
            routing_proxy_hosts: vec![],
            routing_trust_x_forwarded_host: false,
        };
        let proxy = Proxy::new(&cfg).unwrap().unwrap();
        let decision = proxy.decision_for_repo("library/alpine").unwrap();
        assert!(matches!(decision.tag_policy, TagPolicy::AlwaysRevalidate));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn manifest_singleflight_coalesces_parallel_fetches_and_handles_leader_cancel() {
        use axum::{
            Router,
            http::{HeaderValue, StatusCode, header},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let manifest_bytes: &'static [u8] = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","size":2},"layers":[]}"#;
        let expected_digest = {
            use sha2::Digest as _;
            Digest::parse(&format!("sha256:{}", hex::encode(sha2::Sha256::digest(manifest_bytes))))
                .unwrap()
        };

        let get_count = Arc::new(AtomicUsize::new(0));
        let head_count = Arc::new(AtomicUsize::new(0));
        let get_c = get_count.clone();
        let head_c = head_count.clone();
        let d_hdr = expected_digest.as_str();

        let app = Router::new().route(
            "/v2/library/alpine/manifests/latest",
            get(move |req: axum::http::Request<axum::body::Body>| {
                let is_head = req.method() == axum::http::Method::HEAD;
                let get_c = get_c.clone();
                let head_c = head_c.clone();
                let d_hdr = d_hdr.clone();
                async move {
                    // Brief delay so all 10 concurrent tasks overlap in-flight.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    if is_head {
                        head_c.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::NOT_MODIFIED,
                            [
                                (
                                    header::ETAG,
                                    HeaderValue::from_str(&format!("\"{d_hdr}\"")).unwrap(),
                                ),
                                (
                                    header::HeaderName::from_static("docker-content-digest"),
                                    HeaderValue::from_str(&d_hdr).unwrap(),
                                ),
                            ],
                        )
                            .into_response()
                    } else {
                        get_c.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [
                                (
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static(
                                        "application/vnd.oci.image.manifest.v1+json",
                                    ),
                                ),
                                (
                                    header::ETAG,
                                    HeaderValue::from_str(&format!("\"{d_hdr}\"")).unwrap(),
                                ),
                                (
                                    header::HeaderName::from_static("docker-content-digest"),
                                    HeaderValue::from_str(&d_hdr).unwrap(),
                                ),
                            ],
                            manifest_bytes,
                        )
                            .into_response()
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = std::env::temp_dir().join(format!("naust-sf-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Any,
            upstream_base_url: Some(format!("http://{addr}")),
            upstream_username: None,
            upstream_password: None,
            allowed_upstream_hosts: vec!["127.0.0.1".to_string()],
            token_realm_hosts: vec![],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 16,
            index_path: tmp.join("index"),
            cache_fs_root: None,
            cache_s3_prefix: None,
            gc_interval_secs: 3600,
            scrub_enabled: false,
            scrub_interval_secs: 3600,
            scrub_max_files_per_run: 100,
            max_cache_bytes: None,
            repo_rules: vec![],
            upstreams: vec![],
            routing_proxy_hosts: vec![],
            routing_trust_x_forwarded_host: false,
        };
        let proxy = Arc::new(Proxy::new(&cfg).unwrap().unwrap());
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            tmp.join("cache"),
            10 * 1024 * 1024,
        ));
        let target = Arc::new(crate::application::ProxyTarget::new(
            proxy.clone(),
            storage.clone(),
        ));
        let decision = proxy.decision_for_repo("library/alpine").unwrap();

        // 1. 10 parallel cold GETs must coalesce into exactly 1 upstream GET.
        let mut handles = Vec::new();
        for _ in 0..10 {
            let p = proxy.clone();
            let t = target.clone();
            let d = decision.clone();
            handles.push(tokio::spawn(async move {
                p.fetch_manifest_and_cache(
                    &d,
                    "latest",
                    1024 * 1024,
                    false,
                    None,
                    t.cache_manifest_mutation.as_ref(),
                )
                .await
                .unwrap()
            }));
        }
        for h in handles {
            let res = h.await.unwrap();
            match res {
                FetchManifestResult::Fetched { digest, .. } => assert_eq!(digest, expected_digest),
                other => panic!("expected Fetched, got {other:?}"),
            }
        }
        assert_eq!(
            get_count.load(Ordering::SeqCst),
            1,
            "10 parallel GETs must coalesce into 1 upstream GET"
        );

        // 2. 10 parallel warm HEAD revalidations must coalesce into exactly 1 upstream HEAD.
        let etag = format!("\"{}\"", expected_digest.as_str());
        let mut head_handles = Vec::new();
        for _ in 0..10 {
            let p = proxy.clone();
            let t = target.clone();
            let d = decision.clone();
            let et = etag.clone();
            head_handles.push(tokio::spawn(async move {
                p.fetch_manifest_and_cache(
                    &d,
                    "latest",
                    1024 * 1024,
                    true,
                    Some(et),
                    t.cache_manifest_mutation.as_ref(),
                )
                .await
                .unwrap()
            }));
        }
        for h in head_handles {
            let res = h.await.unwrap();
            assert!(matches!(res, FetchManifestResult::NotModified { .. }));
        }
        assert_eq!(
            head_count.load(Ordering::SeqCst),
            1,
            "10 parallel HEAD revalidations must coalesce into 1 upstream HEAD"
        );

        // 3. Leader cancellation promotes a waiting follower cleanly with no leaked map entries.
        let sf = Arc::new(super::ManifestSingleFlight::default());
        let leader_guard = match sf.join_or_lead("k") {
            super::ManifestFlightRole::Leader(g) => g,
            _ => panic!("first caller must be leader"),
        };
        let mut follower_rx = match sf.join_or_lead("k") {
            super::ManifestFlightRole::Follower(rx) => rx,
            _ => panic!("second caller must be follower"),
        };
        drop(leader_guard); // simulate cancellation without calling finish()
        assert!(
            follower_rx.changed().await.is_err(),
            "follower must observe channel close on leader drop"
        );
        // Next join_or_lead must elect a new leader and leave map empty once finished.
        let promoted = match sf.join_or_lead("k") {
            super::ManifestFlightRole::Leader(g) => g,
            _ => panic!("caller after cancellation must become leader"),
        };
        let _ = promoted.finish(Err(ProxyError::NotFound));
        assert!(sf.in_flight.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn latest_tag_updates_via_always_revalidate_without_redundant_gets() {
        use axum::{
            Router,
            http::{HeaderMap, HeaderValue, StatusCode, header},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let v1_bytes: &'static [u8] = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","size":2},"layers":[]}"#;
        let v2_bytes: &'static [u8] = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:1111111111111111111111111111111111111111111111111111111111111111","size":2},"layers":[]}"#;
        let d1 = {
            use sha2::Digest as _;
            Digest::parse(&format!("sha256:{}", hex::encode(sha2::Sha256::digest(v1_bytes))))
                .unwrap()
        };
        let d2 = {
            use sha2::Digest as _;
            Digest::parse(&format!("sha256:{}", hex::encode(sha2::Sha256::digest(v2_bytes))))
                .unwrap()
        };

        let use_v2 = Arc::new(AtomicBool::new(false));
        let get_count = Arc::new(AtomicUsize::new(0));
        let head_count = Arc::new(AtomicUsize::new(0));

        let use_v2_c = use_v2.clone();
        let get_c = get_count.clone();
        let head_c = head_count.clone();
        let d1_s = d1.as_str();
        let d2_s = d2.as_str();

        let app = Router::new().route(
            "/v2/library/app/manifests/latest",
            get(move |headers: HeaderMap, req: axum::http::Request<axum::body::Body>| {
                let is_head = req.method() == axum::http::Method::HEAD;
                let v2 = use_v2_c.load(Ordering::SeqCst);
                let (bytes, d_str) = if v2 { (v2_bytes, d2_s.clone()) } else { (v1_bytes, d1_s.clone()) };
                let etag = format!("\"{d_str}\"");
                let inm = headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let get_c = get_c.clone();
                let head_c = head_c.clone();
                async move {
                    if is_head {
                        head_c.fetch_add(1, Ordering::SeqCst);
                        if inm.as_deref() == Some(etag.as_str()) {
                            return (
                                StatusCode::NOT_MODIFIED,
                                [
                                    (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                                    (
                                        header::HeaderName::from_static("docker-content-digest"),
                                        HeaderValue::from_str(&d_str).unwrap(),
                                    ),
                                ],
                            )
                                .into_response();
                        }
                        return (
                            StatusCode::OK,
                            [
                                (
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static(
                                        "application/vnd.oci.image.manifest.v1+json",
                                    ),
                                ),
                                (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                                (
                                    header::HeaderName::from_static("docker-content-digest"),
                                    HeaderValue::from_str(&d_str).unwrap(),
                                ),
                            ],
                        )
                            .into_response();
                    }
                    get_c.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        [
                            (
                                header::CONTENT_TYPE,
                                HeaderValue::from_static(
                                    "application/vnd.oci.image.manifest.v1+json",
                                ),
                            ),
                            (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                            (
                                header::HeaderName::from_static("docker-content-digest"),
                                HeaderValue::from_str(&d_str).unwrap(),
                            ),
                        ],
                        bytes,
                    )
                        .into_response()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = std::env::temp_dir().join(format!("naust-latest-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Any,
            upstream_base_url: Some(format!("http://{addr}")),
            upstream_username: None,
            upstream_password: None,
            allowed_upstream_hosts: vec!["127.0.0.1".to_string()],
            token_realm_hosts: vec![],
            allowed_repo_prefixes: vec![],
            block_private_networks: false,
            redirect_policy: RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 4,
            index_path: tmp.join("index"),
            cache_fs_root: None,
            cache_s3_prefix: None,
            gc_interval_secs: 3600,
            scrub_enabled: false,
            scrub_interval_secs: 3600,
            scrub_max_files_per_run: 100,
            max_cache_bytes: None,
            repo_rules: vec![],
            upstreams: vec![],
            routing_proxy_hosts: vec![],
            routing_trust_x_forwarded_host: false,
        };
        let proxy = Arc::new(Proxy::new(&cfg).unwrap().unwrap());
        let storage = Arc::new(crate::storage::fs::FsStorage::new(
            tmp.join("cache"),
            10 * 1024 * 1024,
        ));
        let target = crate::application::ProxyTarget::new(proxy, storage.clone());
        let read_svc = crate::application::ManifestReadService::new(
            storage.clone(),
            storage.clone(),
            1024 * 1024,
            None,
        );

        // 1. Cold pull -> 1 GET, 0 HEADs, returns v1.
        let r1 = read_svc
            .get_manifest("library/app", "latest", Some(&target), true, None)
            .await
            .unwrap();
        assert_eq!(r1.digest, d1);
        assert_eq!(r1.cache_hit, Some(false));
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        assert_eq!(head_count.load(Ordering::SeqCst), 0);

        // 2. Warm pull while unchanged -> 1 HEAD (304), still 1 GET, cache_hit = true!
        let r2 = read_svc
            .get_manifest("library/app", "latest", Some(&target), true, None)
            .await
            .unwrap();
        assert_eq!(r2.digest, d1);
        assert_eq!(r2.cache_hit, Some(true));
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        assert_eq!(head_count.load(Ordering::SeqCst), 1);

        // 3. Upstream updates `latest` to v2 -> HEAD sees new digest -> 1 GET fetches v2!
        use_v2.store(true, Ordering::SeqCst);
        let r3 = read_svc
            .get_manifest("library/app", "latest", Some(&target), true, None)
            .await
            .unwrap();
        assert_eq!(r3.digest, d2);
        assert_eq!(r3.cache_hit, Some(false));
        assert_eq!(get_count.load(Ordering::SeqCst), 2);
        assert_eq!(head_count.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn proxy_cached_token_and_config_debug_redact_secrets() {
        let cached = CachedToken {
            token: naust_auth::SecretString::new("eyJ-upstream-bearer-secret-token"),
            expires_at_unix: 9_999_999_999,
        };
        let dbg_cached = format!("{cached:?}");
        assert!(dbg_cached.contains("REDACTED"));
        assert!(!dbg_cached.contains("eyJ-upstream-bearer-secret-token"));

        let temp_dir = TempDir::new().unwrap();
        let cfg = ProxyConfig {
            enabled: true,
            mode: ProxyMode::Allowlist,
            upstream_base_url: Some("https://registry.example.test".to_string()),
            upstream_username: Some("puller".to_string()),
            upstream_password: Some(naust_auth::SecretString::new("upstream-pass-xyz")),
            allowed_upstream_hosts: vec![],
            token_realm_hosts: vec![],
            allowed_repo_prefixes: vec![],
            block_private_networks: true,
            redirect_policy: RedirectPolicy::AnyPublic,
            max_concurrent_upstream: 4,
            index_path: temp_dir.path().join("proxy.db"),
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
        let dbg_cfg = format!("{cfg:?}");
        assert!(dbg_cfg.contains("REDACTED"));
        assert!(!dbg_cfg.contains("upstream-pass-xyz"));
    }
