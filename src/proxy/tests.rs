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
