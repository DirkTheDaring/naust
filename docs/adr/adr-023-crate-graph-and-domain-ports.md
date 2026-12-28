# ADR-023: Crate Graph, Domain Ports, and Post-Refactoring Topology

* **Status:** Accepted
* **Date:** 2026-12-28
* **Authors:** Senior Software Architect
* **Scope:** Multi-crate Cargo workspace (`crates/naust-{types,storage-core,storage-fs,storage-s3,auth,core}` + root `naust`), `[workspace.dependencies]`, `RefIndexPort`, `ManifestRefLookup`, removal of `clap` from `naust-core`, and reconciliation of ADR-010 / ADR-011 / ADR-019 drifts
* **Amends:** [ADR-010](adr-010-naust-core-crate-boundary.md) (§2.1, §2.5), [ADR-011](adr-011-service-census-and-server-decomposition.md) (§4 residues 1 & 2), [ADR-019](adr-019-naust-auth-crate-boundary.md) (§2.1)

---

## 1. Context & Problem Statement

Since ADR-010, ADR-011, and ADR-019 were accepted, the codebase evolved in ways that made the architecture cleaner but left three documented statements out of date:

1. **Undocumented `naust-types` crate & fragmented multi-repo/vendoring topology:** ADR-019 §2.1 stated that `naust-auth` depends on `naust-core` for `CanonicalRepoName`. Pure OCI domain value types were extracted into `naust-types`, breaking the `naust-auth -> naust-core` edge, and maintaining 6 separate sibling repositories mirrored into `vendor/` with 6 `Cargo.lock` files added maintenance friction with no external consumers.
2. **Concrete `sled` and `clap` leakage inside `naust-core`:** ADR-010 §2.5 accepted concrete `BlobRefIndex` (`sled`) across domain engines and `upload_coordinator` matched directly on `sled::Error` variants. In addition, `BlobGcPolicy` derived `clap::ValueEnum`, leaking the CLI framework into `naust-core`.
3. **Split-brain proxy eviction policy & server-layer god modules:** `EvictionPolicy` lived in `naust-core::policy` while its evaluation (`compute_protected_blobs`, `pick_latest_semver_tag`) lived in `src/supervisor.rs` with stringly-typed `Result<HashSet<String>, String>`. Meanwhile, `src/http_api/uploads.rs` and `src/http_api/handlers.rs` retained inline auth verification and `WWW-Authenticate` construction (ADR-011 §4 residue 2).

---

## 2. Decisions

### 2.1 Authoritative Crate Dependency Graph

```text
naust-types               (pure value objects: CanonicalRepoName, Digest, RepositoryAccessPattern)
naust-storage-core        (domain-free ObjectStore & read/write contracts + contract test suite)
  ├── naust-storage-fs    (Linux openat2 descriptor-relative filesystem adapter)
  └── naust-storage-s3    (S3 object-store adapter)

naust-auth                -> naust-types  (pure Argon2id, HMAC tokens, RBAC, rate limiting; zero HTTP/FS/net)
naust-core                -> naust-types, naust-storage-{core,fs,s3}  (domain engines, ports, application services; zero HTTP/auth/CLI/config)
naust (binary + lib)      -> naust-core, naust-auth, naust-types, naust-storage-*, acmecert-core, axum, clap, reqwest
```

All internal `naust-*` crates are members of a single root Cargo `[workspace]` under `crates/naust-*`, sharing `[workspace.dependencies]` and a single root `Cargo.lock` (while root `naust` stays at the repository root so Dockerfile and packaging paths remain stable). Only the external `acmecert-core` dependency remains under `vendor/acmecert`.

### 2.2 `RefIndexPort` — Isolating `sled` Behind a Dyn-Compatible Port

* `naust-core` defines `#[async_trait] pub trait RefIndexPort: Send + Sync` in `crates/naust-core/src/ref_index_port.rs` (all async storage parameters use `&dyn BlobRefIndexStoragePort` for dyn-compatibility).
* `RefIndexError` exposes backend-neutral structured variants (`Io`, `Configuration`, `Internal`, `Corrupt`, `Storage`, `ManifestParse`, `ResourceLimit`, `NotFound`). `From<sled::Error>` is localized to `blob_ref_index.rs`.
* Domain engines (`blob_gc`, `gc_service`, `repository_membership_ledger`, `upload_coordinator`, `manifest_lifecycle`), application services (`BlobMutationService`, `ManifestMutationService`), `AppState`, and `src/runtime.rs` depend on `RefIndexPort`, never concrete `BlobRefIndex`.
* `BlobRefIndex::open` remains at composition roots (`src/runtime.rs`, `src/cli/runtime.rs`). An `InMemoryRefIndex` test double is provided under `#[cfg(any(test, feature = "test-mocks"))]`.

### 2.3 `ManifestRefLookup` & Reuniting `EvictionPolicy` with Core Evaluation

* `compute_protected_blobs`, `collect_protected_blobs_for_manifest`, and `pick_latest_semver_tag` live in `naust-core::cache_eviction` alongside `EvictionPolicy` and `plan_evictions_typed`.
* `naust-core` remains decoupled from `Proxy` via `trait ManifestRefLookup` and decoupled from `config::ProxyRepoRule` via a `policies_for_repo: impl Fn(&CanonicalRepoName) -> Vec<EvictionPolicy>` closure.
* Protected sets are strongly typed `HashSet<Digest>` with structured `CacheProtectionError`.

### 2.4 Zero CLI Framework in `naust-core`

* `clap` is removed from `crates/naust-core/Cargo.toml`. CLI flag enums (`CliBlobGcPolicy`) live in `src/cli/mod.rs` and convert into domain enums via `From`.

### 2.5 Closure of ADR-011 §4 Residues 1 & 2 and Server Module Decomposition

* **ADR-011 §4 residue 1** (token/auth functions taking `&Config`): closed by ADR-019 (`AuthConfig` + `From<&Config>`).
* **ADR-011 §4 residue 2** (inline auth & `WWW-Authenticate` in HTTP handlers): closed by consolidating challenge formatting (`unauthorized_ping_challenge`) and repo-action/cross-mount authorization (`authorize_repo_action`, `allows_repo_pull`) into `src/auth.rs` while preserving HTTP/1.1 rejected-body draining in `upload_session`.
* `src/supervisor.rs` is decomposed into `src/supervisor/{mod,tls_bootstrap,router,workers,tests}.rs` and `src/config.rs` into `src/config/{mod,auth,env,file_schema,proxy,tls,tests}.rs`.

---

## 3. Consequences

* `naust-auth` has zero dependency on `naust-core`.
* `sled::` references in `naust-core` are strictly confined to `blob_ref_index.rs`.
* `clap` is strictly confined to the binary crate `naust`.
* Storage backends (`storage::fs`, `storage::s3`) remain inside `naust-core` for now (ADR-010 §2.4); extracting them into separate registry-adapter crates remains an independent future step if a second `naust-core` consumer requires it.
