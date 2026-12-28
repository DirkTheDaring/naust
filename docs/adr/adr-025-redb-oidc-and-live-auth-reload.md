# ADR-025: `redb 5` Embedded Durability, Stateless OIDC/JWKS Federation, and Fail-Closed Live Auth Reload

- **Status:** Accepted
- **Date:** 2026-12-28
- **Related:** [ADR-019](adr-019-naust-auth-crate-boundary.md), [ADR-023](adr-023-crate-graph-and-domain-ports.md), [ADR-024](adr-024-security-and-trust-boundaries.md), [STRATEGY.md](../architecture/STRATEGY.md)

## 1. Context

Three operational and sustainability gaps remained after the unified workspace and port-segregation refactor ([ADR-023](adr-023-crate-graph-and-domain-ports.md)):

1. **Unmaintained embedded KV store:** `BlobRefIndex` (`RefIndexPort`) and the pull-through proxy cache index (`src/proxy/cache_index.rs`) depended on `sled 0.34`, which has been unmaintained since 2021.
2. **Static-only CI credentials:** Teams running GitHub Actions, GitLab CI, Kubernetes workload identity, or Keycloak had to mint and rotate long-lived static robot passwords.
3. **Restart-bound RBAC/key updates & limited probes:** Updating RBAC grants, OIDC issuers, or signing keys required restarting the registry process; `/healthz` did not distinguish process liveness from reference-index readiness, and `/metrics` did not expose GC execution or upload-reaper counters.

## 2. Decisions

### 2.1 Replace `sled 0.34` with `redb 5` for All Local Indexes
- Both `BlobRefIndex` (`crates/naust-core/src/blob_ref_index.rs`, behind `RefIndexPort`) and `ProxyCacheIndex` (`src/proxy/cache_index.rs`) use **`redb 5`** (pure Rust, ACID MVCC copy-on-write B-trees, zero C/native dependencies).
- `sled` is completely removed from `Cargo.toml` and `Cargo.lock`.
- `BlobRefIndex` retains its `SCHEMA_VERSION=2` logical tables (`meta`, `tag_to_root`, `root_counts`, `repo_roots`, `rev_edges`, `pins`, `repo_memberships`) and remains a strictly derived, rebuildable local index.

### 2.2 Stateless Asymmetric-Only OIDC / JWKS Federation
- **Crate boundary preserved ([ADR-019](adr-019-naust-auth-crate-boundary.md)):** Cryptographic JWT verification (`verify_oidc_jwt`) and claim-to-RBAC mapping (`decide_token_scopes_for_oidc`) live in pure `crates/naust-auth/src/oidc.rs` using `jsonwebtoken` with `aws_lc_rs` (zero HTTP/FS/network deps in `naust-auth`).
- **Asymmetric algorithms only:** Only `RS256`, `RS384`, `RS512`, `ES256`, `ES384`, and `EdDSA` are accepted. Symmetric (`HS*`) and `none` algorithms are unconditionally rejected.
- **Bounded, deduplicated JWKS cache:** `src/oidc.rs` (`OidcJwksCache`) fetches configured `https://` (or loopback `http://`) `jwks_uri` endpoints with:
  - 300s cache TTL and 30s forced-refresh cooldown on unknown `kid`,
  - per-URI singleflight locking to prevent thundering-herd refreshes,
  - `redirect::Policy::none()`, 10s request timeout, and a streaming 512 KiB response cap (safe against unbounded chunked responses).
- **Token exchange:** `/token` accepts `Authorization: Bearer <oidc-jwt>`, verifies the external JWT against configured `[auth.oidc]` issuers/rules, and mints a short-lived Naust HMAC-SHA256 bearer token scoped strictly to `requested ∩ rule_grants`.

### 2.3 Fail-Closed Live Auth Reload on Unix `SIGHUP`
- `AppState` holds a live `auth_live: Arc<RwLock<Arc<AuthConfig>>>` snapshot read by `src/auth.rs`, `src/http_api/catalog.rs`, and `src/token_service.rs`.
- A supervised Unix `SIGHUP` listener (`src/supervisor/workers.rs::spawn_auth_reload_listener`) reloads configuration from the server's configured file paths plus environment overrides, runs `Config::ensure_server_token_key()`, and atomically swaps `auth_live`.
- **Fail-closed:** Any I/O, parse, or validation error retains the previous valid `AuthConfig` and increments `naust_auth_config_reload_errors_total`. In dev mode (`allow_ephemeral_token_signing_key = true`), existing ephemeral signing keys are preserved across reloads so live tokens are not invalidated.

### 2.4 Readiness Probe and Operational Prometheus Metrics
- `/readyz` returns `200 OK` when the `redb 5` reference index passes `check_health()` (or is disabled) and `503 Service Unavailable` when unhealthy, keeping `/healthz` strictly as a process liveness probe.
- `/metrics` exposes OIDC exchange/denial counters, live auth reload/error counters, scheduled GC run/quarantine/delete/error counters, upload-reaper counts, high-pressure mode, and `naust_ref_index_healthy`.

## 3. Consequences

- Zero external databases are required for enterprise CI federation, live RBAC/key rotation, or ACID local indexing.
- Operators upgrading from `sled`-backed local indexes simply point at an empty ref-index path (or run `naust ref-index rebuild`), because the local index is derived from storage.
- `make core-boundary` and `cargo clippy --workspace --lib -- -D warnings` remain clean.
