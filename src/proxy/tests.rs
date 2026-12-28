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
            upstream_password: Some("secret".to_string()),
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
    fn evaluate_upstream_warnings_flags_cdn_redirect_policy_and_deprecated_upstreams() {
        // Known CDN registry with same_host -> REDIRECT_POLICY_BLOCKS_CDN
        let w = super::evaluate_upstream_warnings(
            "https://registry-1.docker.io",
            "same_host",
            true,
            true,
        );
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].code, "REDIRECT_POLICY_BLOCKS_CDN");

        // Same registry with any_public -> no warnings
        let ok = super::evaluate_upstream_warnings(
            "https://registry-1.docker.io",
            "any_public",
            true,
            true,
        );
        assert!(ok.is_empty());

        // Retired k8s.gcr.io with disabled redirect_policy -> DEPRECATED_UPSTREAM + REDIRECT_POLICY_BLOCKS_CDN
        let dep = super::evaluate_upstream_warnings("https://k8s.gcr.io", "disabled", true, true);
        let codes: Vec<&str> = dep.iter().map(|x| x.code.as_str()).collect();
        assert_eq!(codes, vec!["DEPRECATED_UPSTREAM", "REDIRECT_POLICY_BLOCKS_CDN"]);

        // Enabled upstream with no host or path_prefix -> NO_ROUTING_MATCHER
        let unroutable = super::evaluate_upstream_warnings(
            "https://internal.example.com",
            "same_host",
            true,
            false,
        );
        assert_eq!(unroutable.len(), 1);
        assert_eq!(unroutable[0].code, "NO_ROUTING_MATCHER");
    }
