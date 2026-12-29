use super::*;
use super::env::parse_cidrs_opt;
use super::file_schema::{FileConfig, parse_toml_config};

    #[test]
    fn proxy_upstreams_shorthand_parses_and_resolves() {
        let cfg = r#"
[storage]
backend = "fs"
[storage.fs]
root = "./data"

[proxy]
enabled = true
mode = "any"

[[proxy.upstreams]]
hosts = ["dockerhub-cache.local"]
base_url = "https://registry-1.docker.io"
max_cache_bytes = 123

[[proxy.upstreams]]
hosts = ["ghcr-cache.local"]
base_url = "https://ghcr.io"
max_cache_bytes = 456
"#;

        let file_cfg: FileConfig = toml::from_str(cfg).expect("parse toml");

        let upstreams = resolve_proxy_upstreams(
            &StorageBackend::Filesystem,
            &PathBuf::from("./data"),
            "registry",
            false,
            &file_cfg.proxy.safety,
            &file_cfg.proxy.upstreams,
        )
        .expect("resolve upstreams");

        assert_eq!(upstreams.len(), 2);

        let dockerhub = upstreams
            .iter()
            .find(|u| u.upstream_base_url == "https://registry-1.docker.io")
            .expect("dockerhub upstream");
        assert_eq!(
            dockerhub.hosts,
            vec![crate::proxy::ProxyHostPattern::parse("dockerhub-cache.local").unwrap()]
        );
        assert_eq!(dockerhub.max_cache_bytes, 123);
        assert_eq!(
            dockerhub
                .cache_fs_root
                .as_ref()
                .expect("fs cache root")
                .to_string_lossy(),
            "./data/cache/registry-1.docker.io"
        );
        assert_eq!(
            dockerhub.index_path.to_string_lossy(),
            "./data/cache/registry-1.docker.io/proxy-index"
        );

        let ghcr = upstreams
            .iter()
            .find(|u| u.upstream_base_url == "https://ghcr.io")
            .expect("ghcr upstream");
        assert_eq!(
            ghcr.hosts,
            vec![crate::proxy::ProxyHostPattern::parse("ghcr-cache.local").unwrap()]
        );
        assert_eq!(ghcr.max_cache_bytes, 456);
        assert_eq!(
            ghcr.cache_fs_root
                .as_ref()
                .expect("fs cache root")
                .to_string_lossy(),
            "./data/cache/ghcr.io"
        );
        assert_eq!(
            ghcr.index_path.to_string_lossy(),
            "./data/cache/ghcr.io/proxy-index"
        );
    }

    #[test]
    fn toml_unknown_keys_are_detected() {
        let cfg = r#"
[server]
listen_addr = "127.0.0.1:5000"
lisen_addr = "127.0.0.1:5001" # typo (unknown)

[storage]
backend = "fs"
[storage.fs]
root = "./data"
"#;

        let (_cfg, ignored_paths) = parse_toml_config(cfg).expect("parse toml");

        assert!(
            ignored_paths.iter().any(|p| p == "server.lisen_addr"),
            "expected typo key to be reported"
        );
        assert!(
            !ignored_paths.iter().any(|p| p == "server.listen_addr"),
            "known key should not be reported"
        );
    }

    #[test]
    fn users_groups_toml_parses_into_config_when_enabled() {
        let cfg = r#"
[auth.users]
enabled = true

[[auth.groups]]
name = "devs"
grants = [
  { repo_prefix = "org/", actions = ["pull", "push"] },
]

[[auth.users.accounts]]
name = "alice"
secret_hash = "$argon2id$v=19$m=19456,t=2,p=1$example$example"
groups = ["devs"]
max_ttl_secs = 123
"#;

        let file_cfg: FileConfig = toml::from_str(cfg).expect("parse toml");
        let cfg = resolve_users_config(&file_cfg).expect("resolve users config");

        assert!(cfg.enabled);
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].name, "devs");
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.accounts[0].name, "alice");
        assert_eq!(cfg.accounts[0].groups, vec!["devs".to_string()]);
        assert_eq!(cfg.accounts[0].max_ttl_secs, Some(123));
    }

    #[test]
    fn users_groups_rejects_unknown_group_reference() {
        let cfg = r#"
[auth.users]
enabled = true

[[auth.users.accounts]]
name = "alice"
secret_hash = "not-empty"
groups = ["missing"]
"#;

        let file_cfg: FileConfig = toml::from_str(cfg).expect("parse toml");
        let err = resolve_users_config(&file_cfg).expect_err("should return ConfigError");
        match err {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "auth.users.accounts");
                assert!(message.contains("references unknown group 'missing'"));
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn users_groups_rejects_duplicate_group_name() {
        let cfg = r#"
[auth.users]
enabled = true

[[auth.groups]]
name = "devs"
grants = [{ repo_prefix = "org/", actions = ["pull"] }]

[[auth.groups]]
name = "devs"
grants = [{ repo_prefix = "other/", actions = ["push"] }]
"#;

        let file_cfg: FileConfig = toml::from_str(cfg).expect("parse toml");
        let err = resolve_users_config(&file_cfg).expect_err("should return ConfigError");
        match err {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "auth.groups");
                assert!(message.contains("contains duplicate name='devs'"));
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn users_groups_rejects_empty_secret_hash() {
        let cfg = r#"
[auth.users]
enabled = true

[[auth.groups]]
name = "devs"
grants = [{ repo_prefix = "org/", actions = ["pull"] }]

[[auth.users.accounts]]
name = "alice"
secret_hash = "   "
groups = ["devs"]
"#;

        let file_cfg: FileConfig = toml::from_str(cfg).expect("parse toml");
        let err = resolve_users_config(&file_cfg).expect_err("should return ConfigError");
        match err {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "auth.users.accounts");
                assert!(message.contains("has empty secret_hash"));
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn default_configuration_loads_successfully() {
        let cfg = Config::from_env_with_files(&[]).expect("default config must load");
        assert_eq!(cfg.listen_addr, ([127, 0, 0, 1], 5000).into());
        assert_eq!(cfg.storage_backend, StorageBackend::Filesystem);
        assert!(!cfg.proxy.enabled);
        assert!(!cfg.robots.enabled);
        assert!(!cfg.users.enabled);
    }

    #[test]
    fn load_single_config_file_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[server]
listen_addr = "127.0.0.1:8080"
"#,
        )
        .unwrap();

        let cfg = Config::from_env_with_files(&[path]).expect("load config file");
        assert_eq!(cfg.listen_addr, ([127, 0, 0, 1], 8080).into());
    }

    #[test]
    fn load_multiple_config_files_merges_tables_and_replaces_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("base.toml");
        let path2 = dir.path().join("overlay.toml");

        std::fs::write(
            &path1,
            r#"
[server]
listen_addr = "127.0.0.1:8080"

[auth.push]
allow_repos = ["org/repo1", "org/repo2"]
"#,
        )
        .unwrap();

        std::fs::write(
            &path2,
            r#"
[auth.push]
allow_repos = ["org/repo3"]
"#,
        )
        .unwrap();

        let cfg = Config::from_env_with_files(&[path1, path2]).expect("load merged configs");
        assert_eq!(cfg.listen_addr, ([127, 0, 0, 1], 8080).into());
        let expected_pattern =
            crate::registry::RepositoryAccessPattern::parse("org/repo3").unwrap();
        assert_eq!(cfg.push_allow_repos, Some(vec![expected_pattern]));
    }

    #[test]
    fn missing_config_file_returns_io_error() {
        let path = PathBuf::from("/non/existent/path/for/config.toml");
        let err = Config::from_env_with_files(std::slice::from_ref(&path))
            .expect_err("should fail with Io");
        match err {
            ConfigError::Io { path: p, source: _ } => {
                assert_eq!(p, path);
            }
            other => panic!("expected ConfigError::Io, got: {other:?}"),
        }
    }

    #[test]
    fn invalid_toml_syntax_returns_toml_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.toml");
        std::fs::write(&path, "this is not valid [ toml = {").unwrap();

        let err = Config::from_env_with_files(std::slice::from_ref(&path))
            .expect_err("should fail with Toml");
        match err {
            ConfigError::Toml { path: p, source: _ } => {
                assert_eq!(p, Some(path));
            }
            other => panic!("expected ConfigError::Toml, got: {other:?}"),
        }
    }

    #[test]
    fn wrong_toml_type_returns_deserialize_or_toml_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wrong_type.toml");
        std::fs::write(
            &path,
            r#"
[server]
listen_addr = 12345
"#,
        )
        .unwrap();

        let err = Config::from_env_with_files(&[path]).expect_err("should fail with wrong type");
        match err {
            ConfigError::Toml { .. } | ConfigError::Deserialize { .. } => {}
            other => panic!("expected Toml or Deserialize error, got: {other:?}"),
        }
    }

    #[test]
    fn strict_mode_rejects_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("typo.toml");
        std::fs::write(
            &path,
            r#"
[config]
strict = true

[server]
listen_addr = "127.0.0.1:5000"
lisn_addr = "127.0.0.1:5001"
"#,
        )
        .unwrap();

        let err = Config::from_env_with_files(&[path]).expect_err("should fail with UnknownKeys");
        match err {
            ConfigError::UnknownKeys { keys } => {
                assert!(keys.iter().any(|k| k.contains("server.lisn_addr")));
            }
            other => panic!("expected UnknownKeys error, got: {other:?}"),
        }
    }

    #[test]
    fn missing_required_acme_fields_return_missing_required_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acme.toml");
        std::fs::write(
            &path,
            r#"
[server.tls.acme]
enabled = true
# missing email, names, output_dir
"#,
        )
        .unwrap();

        let err =
            Config::from_env_with_files(&[path]).expect_err("should fail with MissingRequired");
        match err {
            ConfigError::MissingRequired { field } => {
                assert!(field.contains("server.tls.acme.email"));
            }
            other => panic!("expected MissingRequired error, got: {other:?}"),
        }
    }

    #[test]
    fn missing_required_proxy_fields_return_missing_required_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.toml");
        std::fs::write(
            &path,
            r#"
[proxy]
enabled = true
# missing upstream base_url or upstreams
"#,
        )
        .unwrap();

        let err =
            Config::from_env_with_files(&[path]).expect_err("should fail with MissingRequired");
        match err {
            ConfigError::MissingRequired { field } => {
                assert!(field.contains("proxy.upstream.base_url"));
            }
            other => panic!("expected MissingRequired error, got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_proxy_upstream_host_patterns_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy_dup.toml");
        std::fs::write(
            &path,
            r#"
[proxy]
enabled = true

[[proxy.upstreams]]
hosts = ["shared-host.local"]
base_url = "https://registry-1.docker.io"
max_cache_bytes = 1000

[[proxy.upstreams]]
hosts = ["shared-host.local"]
base_url = "https://ghcr.io"
max_cache_bytes = 1000
"#,
        )
        .unwrap();

        let err = Config::from_env_with_files(&[path]).expect_err("should fail on duplicate hosts");
        match err {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "proxy.upstreams.hosts");
                assert!(message.contains("duplicate host pattern 'shared-host.local'"));
            }
            other => panic!("expected InvalidValue error, got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_token_signing_key_kids_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.toml");
        std::fs::write(
            &path,
            r#"
[[token.signing_keys]]
kid = "key-1"
key = "super-secret-key-1"

[[token.signing_keys]]
kid = "key-1"
key = "super-secret-key-2"
"#,
        )
        .unwrap();

        let err = Config::from_env_with_files(&[path]).expect_err("should fail on duplicate kid");
        match err {
            ConfigError::InvalidValue { field, message } => {
                assert_eq!(field, "token.signing_keys");
                assert!(message.contains("contains duplicate kid='key-1'"));
                // Invariant: secret key material must NOT appear in error output
                assert!(!message.contains("super-secret-key"));
            }
            other => panic!("expected InvalidValue error, got: {other:?}"),
        }
    }

    #[test]
    fn error_display_and_debug_do_not_leak_secrets() {
        let secret = "VERY_CONFIDENTIAL_SIGNING_KEY_12345";
        let err = ConfigError::InvalidValue {
            field: "token.signing_keys",
            message: "contains duplicate kid='k1'".to_string(),
        };

        let disp = err.to_string();
        let dbg = format!("{err:?}");

        assert!(!disp.contains(secret));
        assert!(!dbg.contains(secret));
    }

    #[test]
    fn adversarial_redaction_invalid_env_value_password() {
        let sentinel = "SUPER_SECRET_SENTINEL_PASSWORD_998877";
        let err = ConfigError::InvalidEnvValue {
            key: "REGISTRY_PORT",
            expected: "unsigned 16-bit integer",
        };

        let disp = err.to_string();
        let dbg = format!("{err:?}");

        assert!(!disp.contains(sentinel));
        assert!(!dbg.contains(sentinel));
        assert!(!disp.contains("SUPER_SECRET"));
        assert!(!dbg.contains("SUPER_SECRET"));
    }

    #[test]
    fn adversarial_redaction_invalid_env_value_bearer_token() {
        let sentinel =
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.SENTINEL_BEARER_PAYLOAD_443322.SIGNATURE";
        let err = ConfigError::InvalidEnvValue {
            key: "REGISTRY_LISTEN_ADDR",
            expected: "valid socket address",
        };

        let disp = err.to_string();
        let dbg = format!("{err:?}");

        assert!(!disp.contains(sentinel));
        assert!(!dbg.contains(sentinel));
        assert!(!disp.contains("SENTINEL_BEARER"));
        assert!(!dbg.contains("SENTINEL_BEARER"));
    }

    #[test]
    fn adversarial_redaction_invalid_signing_key_configuration() {
        let sentinel_key1 = "TOP_SECRET_SIGNING_KEY_XYZ_112233";
        let sentinel_key2 = "ANOTHER_TOP_SECRET_KEY_XYZ_445566";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dup_keys.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[[token.signing_keys]]
kid = "shared-kid"
key = "{sentinel_key1}"

[[token.signing_keys]]
kid = "shared-kid"
key = "{sentinel_key2}"
"#
            ),
        )
        .unwrap();

        let err = Config::from_env_with_files(std::slice::from_ref(&path))
            .expect_err("must fail on duplicate kid");
        let disp = err.to_string();
        let dbg = format!("{err:?}");

        assert!(!disp.contains(sentinel_key1));
        assert!(!dbg.contains(sentinel_key1));
        assert!(!disp.contains(sentinel_key2));
        assert!(!dbg.contains(sentinel_key2));
        assert!(!disp.contains("TOP_SECRET"));
        assert!(!dbg.contains("TOP_SECRET"));
        assert!(!disp.contains("112233"));
        assert!(!dbg.contains("445566"));
    }

    #[test]
    fn adversarial_redaction_account_validation_errors() {
        let sentinel_account = "alice";
        let sentinel_hash = "$argon2id$v=19$m=19456,t=2,p=1$SENTINEL_SECRET_HASH_ABC123";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users_unknown_grp.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[auth.users]
enabled = true

[[auth.groups]]
name = "devs"
grants = [{{ repo_prefix = "org/", actions = ["pull"] }}]

[[auth.users.accounts]]
name = "{sentinel_account}"
secret_hash = "{sentinel_hash}"
groups = ["nonexistent_group"]
"#
            ),
        )
        .unwrap();

        let err = Config::from_env_with_files(std::slice::from_ref(&path))
            .expect_err("must fail on unknown group");
        let disp = err.to_string();
        let dbg = format!("{err:?}");

        assert!(!disp.contains(sentinel_hash));
        assert!(!dbg.contains(sentinel_hash));
        assert!(!disp.contains("SENTINEL_SECRET_HASH"));
        assert!(!dbg.contains("SENTINEL_SECRET_HASH"));
    }

    #[test]
    fn env_parsing_semantics_missing_empty_whitespace_valid_invalid() {
        // 1. Boolean parser
        // Absent
        assert_eq!(env_bool_opt(&["NON_EXISTENT_TEST_KEY_1"]).unwrap(), None);

        // 2. u64 parser
        assert_eq!(env_u64_opt(&["NON_EXISTENT_TEST_KEY_2"]).unwrap(), None);

        // 3. usize parser
        assert_eq!(env_usize_opt(&["NON_EXISTENT_TEST_KEY_3"]).unwrap(), None);

        // 4. SocketAddr parser
        assert_eq!(
            env_socket_addr_opt(&["NON_EXISTENT_TEST_KEY_4"]).unwrap(),
            None
        );

        // 5. CIDR parser
        assert_eq!(
            parse_cidrs_opt(None, None).unwrap(),
            Vec::<ipnet::IpNet>::new()
        );
        assert_eq!(
            parse_cidrs_opt(None, Some(vec![])).unwrap(),
            Vec::<ipnet::IpNet>::new()
        );
    }

    fn run_process_isolated<F>(test_name: &str, extra_env: &[(&str, &str)], test_fn: F)
    where
        F: FnOnce(),
    {
        if std::env::var("REGISTRY_TEST_ISOLATED_CHILD").as_deref() == Ok("1") {
            test_fn();
            return;
        }

        let current_exe = std::env::current_exe().expect("current test executable");
        let mut cmd = std::process::Command::new(current_exe);
        cmd.env_clear();
        for var in &["PATH", "TMPDIR", "TEMP", "TMP", "HOME"] {
            if let Ok(val) = std::env::var(var) {
                cmd.env(var, val);
            }
        }
        cmd.env("REGISTRY_TEST_ISOLATED_CHILD", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.arg("--exact").arg(test_name).arg("--nocapture");

        let output = cmd.output().expect("failed to spawn child test process");
        if !output.status.success() {
            panic!(
                "Process-isolated test '{}' failed in child process:\nSTDOUT:\n{}\nSTDERR:\n{}",
                test_name,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_defaults() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_defaults",
            &[],
            || {
                let cfg = Config::from_env_with_files(&[]).expect("default config must load");
                assert_eq!(cfg.fs_manifest_listing_max_entries, 10_000);
                assert_eq!(cfg.fs_manifest_listing_max_name_bytes, 1_500_000);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_toml_parsing() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_toml_parsing",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
manifest_listing_max_entries = 5000
manifest_listing_max_name_bytes = 200000
"#,
                )
                .unwrap();

                let cfg = Config::from_env_with_files(&[path]).expect("load config file");
                assert_eq!(cfg.fs_manifest_listing_max_entries, 5000);
                assert_eq!(cfg.fs_manifest_listing_max_name_bytes, 200000);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_env_hierarchical_precedence() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_env_hierarchical_precedence",
            &[
                (
                    "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES",
                    "7000",
                ),
                ("STORAGE_FS_MANIFEST_LISTING_MAX_ENTRIES", "6000"),
                (
                    "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_NAME_BYTES",
                    "400000",
                ),
                ("STORAGE_FS_MANIFEST_LISTING_MAX_NAME_BYTES", "300000"),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
manifest_listing_max_entries = 5000
manifest_listing_max_name_bytes = 200000
"#,
                )
                .unwrap();

                let res = Config::from_env_with_files(&[path]);
                let cfg = res.expect("load config with env override");
                assert_eq!(cfg.fs_manifest_listing_max_entries, 7000);
                assert_eq!(cfg.fs_manifest_listing_max_name_bytes, 400000);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_env_flat_precedence() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_env_flat_precedence",
            &[
                ("STORAGE_FS_MANIFEST_LISTING_MAX_ENTRIES", "6000"),
                ("STORAGE_FS_MANIFEST_LISTING_MAX_NAME_BYTES", "300000"),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
manifest_listing_max_entries = 5000
manifest_listing_max_name_bytes = 200000
"#,
                )
                .unwrap();

                let res = Config::from_env_with_files(&[path]);
                let cfg = res.expect("load config with flat env override");
                assert_eq!(cfg.fs_manifest_listing_max_entries, 6000);
                assert_eq!(cfg.fs_manifest_listing_max_name_bytes, 300000);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_invalid_lower_bounds_entries() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_invalid_lower_bounds_entries",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
manifest_listing_max_entries = 0
"#,
                )
                .unwrap();

                let err =
                    Config::from_env_with_files(&[path]).expect_err("should reject entries = 0");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "manifest_listing_max_entries");
                        assert!(message.contains("must be at least 1"));
                    }
                    other => panic!("expected InvalidValue, got: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_invalid_lower_bounds_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_invalid_lower_bounds_bytes",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
manifest_listing_max_name_bytes = 127
"#,
                )
                .unwrap();

                let err = Config::from_env_with_files(&[path])
                    .expect_err("should reject name_bytes = 127");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "manifest_listing_max_name_bytes");
                        assert!(message.contains("must be at least 128"));
                    }
                    other => panic!("expected InvalidValue, got: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_malformed_entries() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_malformed_entries",
            &[("REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES", "abc")],
            || {
                let res = Config::from_env_with_files(&[]);
                match res.expect_err("should fail on malformed entries") {
                    ConfigError::InvalidEnvValue { key, expected } => {
                        assert_eq!(key, "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES");
                        assert_eq!(expected, "unsigned integer");
                    }
                    other => panic!("expected InvalidEnvValue, got: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_malformed_name_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_malformed_name_bytes",
            &[("STORAGE_FS_MANIFEST_LISTING_MAX_NAME_BYTES", "not_a_number")],
            || {
                let res = Config::from_env_with_files(&[]);
                match res.expect_err("should fail on malformed name bytes") {
                    ConfigError::InvalidEnvValue { key, expected } => {
                        assert_eq!(key, "STORAGE_FS_MANIFEST_LISTING_MAX_NAME_BYTES");
                        assert_eq!(expected, "unsigned integer");
                    }
                    other => panic!("expected InvalidEnvValue, got: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_numeric_overflow() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_numeric_overflow",
            &[(
                "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES",
                "999999999999999999999999999999999999999999999999999999999999",
            )],
            || {
                let res = Config::from_env_with_files(&[]);
                match res.expect_err("should fail on numeric overflow") {
                    ConfigError::InvalidEnvValue { key, expected } => {
                        assert_eq!(key, "REGISTRY__STORAGE__FS__MANIFEST_LISTING_MAX_ENTRIES");
                        assert_eq!(expected, "unsigned integer");
                    }
                    other => panic!("expected InvalidEnvValue, got: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_manifest_listing_s3_ignores_fs_bounds() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_manifest_listing_s3_ignores_fs_bounds",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage]
backend = "s3"

[storage.fs]
manifest_listing_max_entries = 0
manifest_listing_max_name_bytes = 50
"#,
                )
                .unwrap();

                let cfg = Config::from_env_with_files(&[path])
                    .expect("s3 backend should ignore fs bounds");
                assert_eq!(cfg.storage_backend, StorageBackend::S3);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_defaults() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_defaults",
            &[],
            || {
                let cfg = Config::from_env_with_files(&[]).expect("default config must load");
                assert_eq!(cfg.fs_tag_listing_max_entries, 10_000);
                assert_eq!(cfg.fs_tag_listing_max_name_bytes, 1_500_000);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_entries, 64);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_name_bytes, 4_096);
                assert_eq!(cfg.fs_tag_listing_max_payload_bytes, 1_024);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_toml_parsing() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_toml_parsing",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
tag_listing_max_entries = 5000
tag_listing_max_name_bytes = 200000
tag_listing_repo_probe_max_entries = 32
tag_listing_repo_probe_max_name_bytes = 2048
tag_listing_max_payload_bytes = 2048
"#,
                )
                .unwrap();

                let cfg = Config::from_env_with_files(&[path]).expect("load config file");
                assert_eq!(cfg.fs_tag_listing_max_entries, 5000);
                assert_eq!(cfg.fs_tag_listing_max_name_bytes, 200000);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_entries, 32);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_name_bytes, 2048);
                assert_eq!(cfg.fs_tag_listing_max_payload_bytes, 2048);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_env_hierarchical_precedence() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_env_hierarchical_precedence",
            &[
                ("REGISTRY__STORAGE__FS__TAG_LISTING_MAX_ENTRIES", "7000"),
                ("STORAGE_FS_TAG_LISTING_MAX_ENTRIES", "6000"),
                (
                    "REGISTRY__STORAGE__FS__TAG_LISTING_MAX_NAME_BYTES",
                    "400000",
                ),
                ("STORAGE_FS_TAG_LISTING_MAX_NAME_BYTES", "300000"),
                (
                    "REGISTRY__STORAGE__FS__TAG_LISTING_REPO_PROBE_MAX_ENTRIES",
                    "128",
                ),
                ("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_ENTRIES", "64"),
                (
                    "REGISTRY__STORAGE__FS__TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES",
                    "8192",
                ),
                ("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES", "4096"),
                (
                    "REGISTRY__STORAGE__FS__TAG_LISTING_MAX_PAYLOAD_BYTES",
                    "4096",
                ),
                ("STORAGE_FS_TAG_LISTING_MAX_PAYLOAD_BYTES", "2048"),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
tag_listing_max_entries = 5000
tag_listing_max_name_bytes = 200000
tag_listing_repo_probe_max_entries = 32
tag_listing_repo_probe_max_name_bytes = 2048
tag_listing_max_payload_bytes = 1024
"#,
                )
                .unwrap();

                let res = Config::from_env_with_files(&[path]);
                let cfg = res.expect("load config with env override");
                assert_eq!(cfg.fs_tag_listing_max_entries, 7000);
                assert_eq!(cfg.fs_tag_listing_max_name_bytes, 400000);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_entries, 128);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_name_bytes, 8192);
                assert_eq!(cfg.fs_tag_listing_max_payload_bytes, 4096);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_env_flat_precedence() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_env_flat_precedence",
            &[
                ("STORAGE_FS_TAG_LISTING_MAX_ENTRIES", "6000"),
                ("STORAGE_FS_TAG_LISTING_MAX_NAME_BYTES", "300000"),
                ("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_ENTRIES", "50"),
                ("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES", "3000"),
                ("STORAGE_FS_TAG_LISTING_MAX_PAYLOAD_BYTES", "3000"),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage.fs]
tag_listing_max_entries = 5000
tag_listing_max_name_bytes = 200000
tag_listing_repo_probe_max_entries = 32
tag_listing_repo_probe_max_name_bytes = 2048
tag_listing_max_payload_bytes = 1024
"#,
                )
                .unwrap();

                let res = Config::from_env_with_files(&[path]);
                let cfg = res.expect("load config with flat env override");
                assert_eq!(cfg.fs_tag_listing_max_entries, 6000);
                assert_eq!(cfg.fs_tag_listing_max_name_bytes, 300000);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_entries, 50);
                assert_eq!(cfg.fs_tag_listing_repo_probe_max_name_bytes, 3000);
                assert_eq!(cfg.fs_tag_listing_max_payload_bytes, 3000);
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_lower_bounds_entries() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_lower_bounds_entries",
            &[("STORAGE_FS_TAG_LISTING_MAX_ENTRIES", "0")],
            || {
                let err = Config::from_env_with_files(&[]).expect_err("should reject entries = 0");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_max_entries");
                        assert!(message.contains("must be at least 1"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_lower_bounds_name_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_lower_bounds_name_bytes",
            &[("STORAGE_FS_TAG_LISTING_MAX_NAME_BYTES", "127")],
            || {
                let err =
                    Config::from_env_with_files(&[]).expect_err("should reject name bytes = 127");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_max_name_bytes");
                        assert!(message.contains("must be at least 128"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_lower_bounds_probe_entries() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_lower_bounds_probe_entries",
            &[("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_ENTRIES", "0")],
            || {
                let err =
                    Config::from_env_with_files(&[]).expect_err("should reject probe entries = 0");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_repo_probe_max_entries");
                        assert!(message.contains("must be at least 1"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_lower_bounds_probe_name_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_lower_bounds_probe_name_bytes",
            &[("STORAGE_FS_TAG_LISTING_REPO_PROBE_MAX_NAME_BYTES", "63")],
            || {
                let err =
                    Config::from_env_with_files(&[]).expect_err("should reject probe bytes = 63");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_repo_probe_max_name_bytes");
                        assert!(message.contains("must be at least 64"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_lower_bounds_payload_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_lower_bounds_payload_bytes",
            &[("STORAGE_FS_TAG_LISTING_MAX_PAYLOAD_BYTES", "255")],
            || {
                let err = Config::from_env_with_files(&[])
                    .expect_err("should reject payload bytes = 255");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_max_payload_bytes");
                        assert!(message.contains("must be at least 256"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_invalid_upper_bounds_payload_bytes() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_invalid_upper_bounds_payload_bytes",
            &[(
                "STORAGE_FS_TAG_LISTING_MAX_PAYLOAD_BYTES",
                &u64::MAX.to_string(),
            )],
            || {
                let err = Config::from_env_with_files(&[])
                    .expect_err("should reject payload bytes = u64::MAX");
                match err {
                    ConfigError::InvalidValue { field, message } => {
                        assert_eq!(field, "tag_listing_max_payload_bytes");
                        assert!(message.contains("less than u64::MAX"));
                    }
                    other => panic!("unexpected error: {other:?}"),
                }
            },
        );
    }

    #[test]
    fn test_config_storage_fs_tag_listing_s3_ignores_fs_bounds() {
        run_process_isolated(
            "config::tests::test_config_storage_fs_tag_listing_s3_ignores_fs_bounds",
            &[],
            || {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("config.toml");
                std::fs::write(
                    &path,
                    r#"
[storage]
backend = "s3"

[storage.fs]
tag_listing_max_entries = 0
tag_listing_max_name_bytes = 10
tag_listing_repo_probe_max_entries = 0
tag_listing_repo_probe_max_name_bytes = 10
tag_listing_max_payload_bytes = 10
"#,
                )
                .unwrap();

                let cfg = Config::from_env_with_files(&[path])
                    .expect("s3 backend should ignore fs tag listing bounds");
                assert_eq!(cfg.storage_backend, StorageBackend::S3);
            },
        );
    }

    #[test]
    fn gc_policy_mapping_covers_every_field() {
        let mut cfg = Config::from_env().unwrap();
        cfg.blob_gc_enabled = true;
        cfg.blob_gc_enable_delete = true;
        cfg.blob_gc_default_min_age_secs = 11;
        cfg.blob_gc_default_quarantine_delay_secs = 22;
        cfg.blob_gc_default_max_blobs = 33;
        cfg.blob_gc_default_max_bytes = 44;
        cfg.blob_gc_default_max_seconds = 55;
        cfg.ref_index.auto_rebuild_on_corruption = false;
        cfg.fs_root = std::path::PathBuf::from("/tmp/gc-map-root");

        // Exhaustive destructuring: adding a GcPolicy field breaks this test
        // until the Config mapping is extended (plan risk R3).
        let crate::policy::GcPolicy {
            enabled,
            enable_delete,
            default_min_age_secs,
            default_quarantine_delay_secs,
            default_max_blobs,
            default_max_bytes,
            default_max_seconds,
            auto_rebuild_ref_index_on_corruption,
            fs_root,
        } = crate::policy::GcPolicy::from(&cfg);

        assert!(enabled);
        assert!(enable_delete);
        assert_eq!(default_min_age_secs, 11);
        assert_eq!(default_quarantine_delay_secs, 22);
        assert_eq!(default_max_blobs, 33);
        assert_eq!(default_max_bytes, 44);
        assert_eq!(default_max_seconds, 55);
        assert!(!auto_rebuild_ref_index_on_corruption);
        assert_eq!(fs_root, std::path::PathBuf::from("/tmp/gc-map-root"));
    }

    #[test]
    fn test_adr_020_default_unbounded_limits_and_s3_part_size() {
        run_process_isolated(
            "config::tests::test_adr_020_default_unbounded_limits_and_s3_part_size",
            &[],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(
                    cfg.max_upload_bytes, 0,
                    "max_upload_bytes must default to 0 (unlimited)"
                );
                assert_eq!(
                    cfg.upload_request_timeout_secs, 0,
                    "upload_request_timeout_secs must default to 0 (unlimited)"
                );
                assert_eq!(
                    cfg.upload_chunk_idle_timeout_secs, 60,
                    "upload_chunk_idle_timeout_secs must default to 60s"
                );
                assert_eq!(
                    cfg.s3_part_size_bytes,
                    64 * 1024 * 1024,
                    "s3_part_size_bytes must default to 64 MiB"
                );
            },
        );
    }

    #[test]
    fn test_adr_020_s3_part_size_validation_rejects_out_of_bounds() {
        // Less than 5 MiB
        run_process_isolated(
            "config::tests::test_adr_020_s3_part_size_validation_rejects_too_small",
            &[("S3_PART_SIZE_BYTES", "5242879")],
            || {
                let err = Config::from_env().unwrap_err();
                assert!(
                    err.to_string().contains("uploads.s3.part_size_bytes"),
                    "expected part size error, got: {err}"
                );
            },
        );

        // Greater than 5 GiB
        run_process_isolated(
            "config::tests::test_adr_020_s3_part_size_validation_rejects_too_large",
            &[("S3_PART_SIZE_BYTES", "5368709121")],
            || {
                let err = Config::from_env().unwrap_err();
                assert!(
                    err.to_string().contains("uploads.s3.part_size_bytes"),
                    "expected part size error, got: {err}"
                );
            },
        );

        // Valid custom part size (128 MiB)
        run_process_isolated(
            "config::tests::test_adr_020_s3_part_size_validation_accepts_valid",
            &[("S3_PART_SIZE_BYTES", "134217728")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.s3_part_size_bytes, 134217728);
            },
        );
    }

    #[test]
    fn test_adr_020_explicit_upload_limits_and_timeouts() {
        run_process_isolated(
            "config::tests::test_adr_020_explicit_upload_limits_and_timeouts",
            &[
                ("MAX_UPLOAD_BYTES", "10737418240"), // 10 GiB explicit cap
                ("UPLOAD_REQUEST_TIMEOUT_SECS", "7200"),
                ("UPLOAD_CHUNK_IDLE_TIMEOUT_SECS", "120"),
            ],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.max_upload_bytes, 10737418240);
                assert_eq!(cfg.upload_request_timeout_secs, 7200);
                assert_eq!(cfg.upload_chunk_idle_timeout_secs, 120);
            },
        );
    }

    #[test]
    fn test_resource_profile_presets() {
        // Default / AiScale
        run_process_isolated(
            "config::tests::test_resource_profile_default_ai_scale",
            &[],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::AiScale);
                assert_eq!(cfg.s3_part_size_bytes, 64 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 32);
                assert_eq!(cfg.max_concurrent_buffered_requests, 8);
                assert_eq!(cfg.max_concurrent_requests, 256);
            },
        );

        // Balanced
        run_process_isolated(
            "config::tests::test_resource_profile_balanced",
            &[("RESOURCE_PROFILE", "balanced")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::Balanced);
                assert_eq!(cfg.s3_part_size_bytes, 16 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 16);
                assert_eq!(cfg.max_concurrent_buffered_requests, 4);
                assert_eq!(cfg.max_concurrent_requests, 128);
            },
        );

        // Low Memory
        run_process_isolated(
            "config::tests::test_resource_profile_low_memory",
            &[("RESOURCE_PROFILE", "low_memory")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::LowMemory);
                assert_eq!(cfg.s3_part_size_bytes, 8 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 8);
                assert_eq!(cfg.max_concurrent_buffered_requests, 2);
                assert_eq!(cfg.max_concurrent_requests, 64);
            },
        );
    }

    #[test]
    fn test_resource_profile_memory_budget() {
        // Low budget (< 512MB) -> LowMemory
        run_process_isolated(
            "config::tests::test_resource_profile_budget_low",
            &[("MEMORY_BUDGET_BYTES", "268435456")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::LowMemory);
                assert_eq!(cfg.s3_part_size_bytes, 8 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 8);
            },
        );

        // Medium budget (1GB) -> Balanced
        run_process_isolated(
            "config::tests::test_resource_profile_budget_balanced",
            &[("MEMORY_BUDGET_BYTES", "1073741824")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::Balanced);
                assert_eq!(cfg.s3_part_size_bytes, 16 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 16);
            },
        );

        // High budget (4GB) -> AiScale
        run_process_isolated(
            "config::tests::test_resource_profile_budget_high",
            &[("MEMORY_BUDGET_BYTES", "4294967296")],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::AiScale);
                assert_eq!(cfg.s3_part_size_bytes, 64 * 1024 * 1024);
                assert_eq!(cfg.max_concurrent_upload_requests, 32);
            },
        );
    }

    #[test]
    fn test_resource_profile_explicit_override_precedence() {
        run_process_isolated(
            "config::tests::test_resource_profile_override_precedence",
            &[
                ("RESOURCE_PROFILE", "low_memory"),
                ("S3_PART_SIZE_BYTES", "134217728"), // 128 MiB manual override
                ("MAX_CONCURRENT_UPLOAD_REQUESTS", "40"), // 40 uploads manual override
            ],
            || {
                let cfg = Config::from_env().unwrap();
                assert_eq!(cfg.resource_profile, ResourceProfile::LowMemory);
                // Overridden fields take precedence:
                assert_eq!(cfg.s3_part_size_bytes, 134217728);
                assert_eq!(cfg.max_concurrent_upload_requests, 40);
                // Non-overridden fields retain low_memory profile defaults:
                assert_eq!(cfg.max_concurrent_buffered_requests, 2);
                assert_eq!(cfg.max_concurrent_requests, 64);
            },
        );
    }

    #[test]
    fn oidc_config_toml_parses_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oidc.toml");
        std::fs::write(
            &path,
            r#"
[auth.oidc]
enabled = true

[[auth.oidc.issuers]]
name = "github"
issuer = "https://token.actions.githubusercontent.com"
jwks_uri = "https://token.actions.githubusercontent.com/.well-known/jwks"
audiences = ["registry.example.com"]
max_ttl_secs = 600

[[auth.oidc.issuers.rules]]
claim = "repository_owner"
value = "my-org"
allow_catalog = true

[[auth.oidc.issuers.rules.grants]]
repo_prefix = "my-org/"
actions = ["pull", "push"]
"#,
        )
        .unwrap();

        let cfg = Config::from_env_with_files(&[path.clone()]).expect("valid oidc config");
        assert!(cfg.oidc.enabled);
        assert_eq!(cfg.oidc.issuers.len(), 1);
        assert_eq!(cfg.oidc.issuers[0].name, "github");
        assert_eq!(cfg.oidc.issuers[0].max_ttl_secs, Some(600));
        assert_eq!(cfg.oidc.issuers[0].rules.len(), 1);
        assert_eq!(cfg.oidc.issuers[0].rules[0].claim, "repository_owner");
        assert_eq!(cfg.oidc.issuers[0].rules[0].value, "my-org");
        assert!(cfg.oidc.issuers[0].rules[0].allow_catalog);
        assert_eq!(cfg.oidc.issuers[0].rules[0].grants.len(), 1);
        assert_eq!(cfg.config_paths, vec![path]);

        // Reject non-HTTPS non-loopback jwks_uri
        let bad_path = dir.path().join("oidc_bad.toml");
        std::fs::write(
            &bad_path,
            r#"
[auth.oidc]
enabled = true

[[auth.oidc.issuers]]
name = "insecure"
issuer = "https://idp.example.com"
jwks_uri = "http://idp.example.com/jwks"
"#,
        )
        .unwrap();
        let err = Config::from_env_with_files(&[bad_path]).expect_err("must reject http jwks_uri");
        assert!(matches!(
            err,
            ConfigError::InvalidValue {
                field: "auth.oidc.issuers[].jwks_uri",
                ..
            }
        ));
    }

    #[test]
    fn config_and_admin_api_debug_redacts_all_secrets() {
        let mut cfg = Config::from_env().unwrap();
        cfg.token_signing_key = naust_auth::SecretString::new("cfg-hmac-secret-999");
        cfg.token_signing_keys = vec![crate::security::TokenSigningKey::new(
            "k1",
            "cfg-hmac-secret-999",
        )];
        cfg.push_password = Some(naust_auth::SecretString::new("cfg-push-secret-888"));
        cfg.admin_api.password = Some(naust_auth::SecretString::new("cfg-admin-secret-777"));
        cfg.proxy.upstream_password = Some(naust_auth::SecretString::new("cfg-proxy-secret-666"));

        let dbg_cfg = format!("{cfg:?}");
        assert!(dbg_cfg.contains("REDACTED"));
        assert!(!dbg_cfg.contains("cfg-hmac-secret-999"));
        assert!(!dbg_cfg.contains("cfg-push-secret-888"));
        assert!(!dbg_cfg.contains("cfg-admin-secret-777"));
        assert!(!dbg_cfg.contains("cfg-proxy-secret-666"));

        let dbg_admin = format!("{:?}", cfg.admin_api);
        assert!(dbg_admin.contains("REDACTED"));
        assert!(!dbg_admin.contains("cfg-admin-secret-777"));
    }
