# Current architecture

- **Role:** canonical description of what `naust` implements — components, responsibilities, boundaries, and important flows. Supersedes the archived living inventory (`../outdated/architecture/current-state.md`) and any archived note that disagrees.
- **Updated:** 2026-12-28 — reflects the unified Cargo workspace (`crates/naust-*`), `naust-types`, `naust-auth` (with stateless OIDC/JWKS), `redb 5` local indexes & bounded audit log, writable atomic-TOML control plane (`ManagedAuthService`, `ManagedProxyService`, `ManagedProjectService`), `SIGHUP` live auth reload, `/readyz` + expanded `/metrics`, and decomposed `src/supervisor/`, `src/config/`, and `src/proxy/` ([ADR-023](../adr/adr-023-crate-graph-and-domain-ports.md), [ADR-024](../adr/adr-024-security-and-trust-boundaries.md), [ADR-025](../adr/adr-025-redb-oidc-and-live-auth-reload.md), [ADR-026](../adr/adr-026-managed-control-plane-and-audit-log.md)).
- Related: **north-star strategy [`STRATEGY.md`](STRATEGY.md)** · **UI implementer API [`../ui-api.md`](../ui-api.md)** · decisions [`../adr/README.md`](../adr/README.md) · requirements [`../requirements.md`](../requirements.md) · remaining work [`../technical-debt.md`](../technical-debt.md) · data model [`data-model.md`](data-model.md) · operations [`../operations.md`](../operations.md).

## 1. What the process is

**Unified Cargo workspace (ADR-010, ADR-019, ADR-023):** All internal crates live in one repository under `crates/` sharing `[workspace.dependencies]` and a single root `Cargo.lock`:
- `crates/naust-types`: pure OCI value types (`CanonicalRepoName`, `Digest`, `RepositoryAccessPattern`).
- `crates/naust-storage-core`, `crates/naust-storage-fs`, `crates/naust-storage-s3`: domain-free `ObjectStore` contract + Linux `openat2` FS and S3 adapters.
- `crates/naust-auth`: pure authentication, Argon2id credentials, HMAC-SHA256 tokens, stateless asymmetric-only OIDC/JWKS verification, RBAC, and rate limiting (depends only on `naust-types`).
- `crates/naust-core`: registry-object primitives — storage ports + FS/S3 backends, `RefIndexPort` (`redb 5`), upload/manifest/membership/GC/eviction engines, consistency, transport-neutral application services, `policy` types, and `UpstreamFetcher`/`ManifestRefLookup` seams (zero HTTP/auth/CLI/config).
- Root `naust` (binary + lib, edition 2024): Axum HTTP transport, `src/auth.rs`, `src/oidc.rs`, `src/config/`, `src/supervisor/`, `src/tls_manager.rs` (with vendored `vendor/acmecert`), `src/proxy/`, `src/cli/`, and both composition roots. A boundary gate (`make core-boundary`) plus `rustc` enforce that `naust-core` never references server modules.

One binary with clap subcommands. Inbound HTTP is hand-routed Axum (`/v2/{*rest}`, `/token`, `/_meta/*`, optional `/_admin/{gc,users,groups,robots,access,proxy,projects,policies,audit}`, `/healthz`, `/readyz`, `/metrics`); the `/v2` parser also handles tag delete via `/v2/<name>/tags/reference/<tag>` and `_oci/ext/discover` (`src/http_api/routing.rs`). No OpenAPI or protobuf in tree.

Persistence: `FsStorage` or `S3Storage` for content; a `RefIndexPort` backed by `redb 5` (`BlobRefIndex`); an optional pull-through proxy cache with its own isolated cache storage and `redb 5` cache index; an optional bounded `redb 5` activity/audit log (`AuditLogService`); and optional atomic `0600` TOML state files (`src/managed_state.rs`) for managed RBAC, proxy upstreams, and projects/policies ([ADR-026](../adr/adr-026-managed-control-plane-and-audit-log.md)). Identity/RBAC supports static TOML or managed credentials (Basic + HMAC-signed Bearer tokens, robots, users/groups) and federated OIDC/JWKS exchange, with fail-closed Unix `SIGHUP` live reload.

## 2. Components and dependencies

```mermaid
graph TD
    subgraph Delivery
        HTTP["Axum router + handlers<br/>src/supervisor.rs (router), src/http_api/"]
        CLI["CLI maintenance commands<br/>src/cli/ (MaintenanceRuntime + CommandPolicy)"]
    end
    subgraph Application["Application layer (naust-core: application/, HTTP-framework-free)"]
        SVC["7 services: blob / manifest mutation,<br/>blob / manifest read, catalog / tag / referrers query"]
    end
    subgraph Engines["Domain engines"]
        UC["BlobUploadCoordinator"]
        ML["ManifestLifecycleService (WAL journal)"]
        LED["RepositoryMembershipLedger"]
        GC["GcService + blob_gc"]
        PX["Proxy (pull-through)"]
    end
    subgraph Storage
        W["StorageWiring — 15 narrow port views<br/>naust-core/src/storage/ports/"]
        FS["FsStorage"]
        S3["S3Storage"]
        DOM["6 shared ObjectStore domains<br/>tags · manifests · referrers ·<br/>membership point ops · journal · repo timestamps"]
        CONT["Contained FS authorities<br/>storage-fs FsMetadataReader (openat2)<br/>(sibling crate)"]
    end
    IDX[("redb 5 BlobRefIndex<br/>7 tables, SCHEMA_VERSION=2")]
    CC["ConsistencyCoordinator<br/>(one per composition root)"]

    HTTP --> SVC
    CLI --> W
    SVC --> UC & ML & LED & PX
    SVC --> W
    UC & ML & LED & GC --> W
    UC & GC --> IDX
    UC & ML & LED & GC -->|guards| CC
    W --> FS & S3
    FS --> CONT
    FS --> DOM
    S3 --> DOM
```

Evidence for every edge: audit passes A–C (`../outdated/audit/2026-09-19-doc-reconciliation-notes.md` §5.1–§5.6). The former dashed admin-GC//token bypass edge was removed 2026-09-26 (ADR-011): both endpoints now delegate through server services.

**Component responsibilities**

| Component | Responsibility | Key sources |
|---|---|---|
| Supervisor | Process lifecycle: TLS/ACME startup (`tls_bootstrap.rs`), router & middleware (`router.rs`), workers (`workers.rs`: reaper, GC scheduler, proxy GC/scrub), graceful shutdown (`mod.rs`). Contains zero concrete-storage references | `src/supervisor/` |
| Server composition root | 8-phase startup: storage wiring → mutation authority → membership readiness preflight (fail-closed) → ref-index open/heal → proxy init → coordinator + GcService → service assembly → `AppState` | `src/runtime.rs` (`build_server_runtime`, `assemble_application_services`) |
| CLI composition root | `MaintenanceRuntime` + six-variant `CommandPolicy` (Pure … BreakGlass); strict lock order FsRootLock → RuntimeMutationAuthority; builds its own coordinator per operation | `src/cli/runtime.rs`, `src/cli/policy.rs` |
| HTTP transport | Parse/auth/delegate/format. Dispatcher (`handlers.rs`) + family handlers (`blobs.rs`/`manifests.rs`/`uploads.rs`) + thin admin adapters (`admin*.rs`, `admin_common.rs`); transfer knobs via `HttpTransferPolicy`; `/token` → `TokenService`, `/_admin/gc` → `GcAdminService` (ADR-011, ADR-026) | `src/http_api/`, `src/token_service.rs`, `src/gc_admin.rs` |
| Control plane & audit | Optional hot-swappable RBAC, proxy upstreams/repos, and managed projects/policies backed by atomic `0600` TOML (`managed_state.rs`, `ETag`/`If-Match`), plus non-blocking bounded `redb 5` activity/audit log (ADR-026) | `src/managed_state.rs`, `src/{auth,proxy,project}_admin.rs`, `src/audit_log.rs` |
| Application services | Transport-neutral use-cases; own query policy (sorting, cursors, `has_more`). Framework-free (zero Axum/http types; KI-07 resolved by the ADR-010 split) | `naust-core/src/application/` |
| Domain engines | Upload state machine + pins, manifest WAL lifecycle, repo↔blob membership, GC planning/quarantine/delete, proxy fetch/publish | `naust-core/src/{upload_coordinator,manifest_lifecycle,repository_membership_ledger,gc_service}.rs` + `blob_gc/`; proxy engine stays server-side in `src/proxy/` |
| Storage ports | `StorageWiring::from_backend` is generic over port traits (no `dyn Storage`); stores 15 `Arc<dyn …Port>` views over one shared backend instance | `naust-core/src/storage/ports/mod.rs` |
| Backends | `FsStorage` (contained authorities + per-family `FsObjectStore`), `S3Storage` (shared lazy `S3ObjectStore`, ETag-conditional mutation) | `naust-core/src/storage/{fs,s3}.rs` |

## 3. Layering state and boundaries

Wave 1 (ADR-001…009) is landed for production consumers; Wave 2 (filesystem containment + ObjectStore migration) is landed through streaming CAS listing. Precisely:

- **Framework independence:** the application layer lives in `naust-core`, which cannot reference HTTP, auth, or config modules at all (compiler-enforced across the crate boundary; `make core-boundary`). KI-07 is resolved: `upload_state` moved to `naust-core/src/upload_lifecycle/`.
- **ADR-010 seams (2026-09-26):** `GcService`/`blob_gc` take core `policy::GcPolicy` (mapped from `Config` via a tested `From` impl) and select deletion strategy via the `gc_strategy()` port capability, never a backend enum; the application layer consumes the proxy engine only through `upstream::UpstreamFetcher` (12 methods; the reqwest engine in `src/proxy/` implements it); the `Config`→`StorageWiring` factories live server-side in `src/storage_wiring/`.
- **Port consumption:** no production consumer holds the omnibus `Storage` trait or `dyn Storage` (all such sites are test-only). The omnibus trait *is* still the internal implementation vehicle: the port impl macros expand to `Storage::<method>` for both backends (`naust-core/src/storage/ports/mod.rs`). Recorded fact, undecided as policy (assessment Q1 → technical-debt §6).
- **Composition roots:** server = `runtime.rs` then `supervisor.rs`; CLI = `cli/runtime.rs` + `cli/policy.rs`. `ServerRuntime` holds exactly `app_state`, optional `ref_index`, and the mutation-authority mutex.
- **`ConsistencyCoordinator` scope:** per composition root, not process-global (server: one; CLI: one per operation; task supervisor: one). Within each root the ADR-001 encapsulation holds.
- **Bypasses closed (2026-09-26, ADR-011):** `/_admin/gc/*` delegates to `GcAdminService`; `/token` delegates to `TokenService`; the flat `AppState` field list is a recorded accepted residue (ADR-011 §4).
- **Auth boundary:** single middleware (`auth.rs::require_auth_middleware`) for `/v2/*`; anonymous pull default-on, overridden by path-boundary `auth.private_name_prefixes` (ADR-014; anonymous tokens cannot carry `*` repository scopes); `/token` mints HMAC-SHA256 JWT-shaped tokens from a key ring; RBAC is deny-by-default with granted ⊆ requested ∩ policy (`src/rbac.rs`). Catalog and `/_meta` share one visibility decision.

## 4. Filesystem / ObjectStore cutover state

All enumerated production **read** families are descriptor-contained (pinned root, `openat2` `RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS|RESOLVE_NO_MAGICLINKS` *(sibling)*); mutations go through contained authorities (`f555e5f`) with durability barriers (`8c0ac64`); GC discovery and the upload reaper are contained; CAS listing streams with a bounded top-K heap (no `FsListingBudgets`; `naust-core/src/storage/fs/listing.rs:311-477`). Six families are backend-neutral over `storage_core::ObjectStore` for both backends (diagram above).

Remaining **ambient/unmigrated** surfaces (canonical tracking: [`../technical-debt.md`](../technical-debt.md) KI-22…KI-25, GATE-O04/O05):

| Surface | State |
|---|---|
| `meta/membership_ready.json` + `meta/migration_checkpoint.json` writes | pathname `atomic_write_file` (deferral recorded in `membership_domain.rs`) |
| Repo lease | pathname flock `repos/<repo>/.repo_lock`; `renew` is a no-op (KI-12; no recorded rationale) |
| Repository-existence probe | contained but backend-specific ("later phase", KI-23) |
| Membership tree enumeration | per-backend pinned-reader seam (`ObjectStore::list_page` cannot express it, KI-24) |
| Reaper inspection reads | follow-up noted in code (KI-25) |
| `fs::write_membership_sync` | unmigrated blocking writer (KI-22) |
| Test-only ambient `compute_fs_blob_version` | `#[cfg(test)]` reference implementation only |

## 5. Important flows

### 5.1 Blob upload finalization (seven steps, order is load-bearing)

```mermaid
sequenceDiagram
    participant H as HTTP handler
    participant B as BlobMutationService
    participant U as UploadCoordinator
    participant I as BlobRefIndex (redb 5)
    participant C as ConsistencyCoordinator
    participant S as Storage (ports)
    H->>B: finalize upload (digest)
    B->>U: finalize_upload
    U->>S: 1 begin-finalize (session validation)
    U->>I: 2 ensure_healthy_or_rebuild (heal BEFORE pin gate)
    U->>I: 3 acquire PinLeaseGuard (fail-closed health check, TTL heartbeat)
    U->>I: 4 mark dirty
    U->>C: 5 acquire MutationGuard
    U->>S: 5 commit CAS blob + link membership (contained authorities)
    U->>I: 6 index update + flush
    U->>I: 7 release pin
    U-->>H: 201 Created
```

Evidence: `naust-core/src/upload_coordinator.rs` (STEP comments; line refs pre-split: 596-673); the heal-before-pin ordering is the `be34b2e` fix, test-covered. Historical designs describe six steps without the heal — that text is archived.

### 5.2 GC deletion protection (five axes, all must pass)

pin absent → membership count = 0 → not policy-reachable (fail-closed discovery) → no active WAL journal record → older than `min_age`. Evidence: `naust-core/src/blob_gc/validation.rs` (pre-split lines 101-181). Strategies: FS two-phase quarantine+delayed-delete; S3 direct ETag-conditional delete, fail-closed unless bucket versioning is fully disabled. Operational detail: [`../operations.md`](../operations.md).

### 5.3 Startup and membership gate

`build_server_runtime` refuses to boot when storage is non-empty and membership is not `Ready` (`RuntimeBuildError::MembershipBackfillRequired`, `src/runtime.rs:346-393`); empty storage is auto-marked ready. The backfill is a one-shot operator CLI migration with a resumable checkpoint (phases Applying/Verifying/Ready/Failed, 60 s owner lease).

### 5.4 Adaptive Resource Policy and thread auto-tuning

`src/config.rs` evaluates `ResourceProfile` (`AiScale`, `Balanced`, `LowMemory`) and `memory_budget_bytes` to auto-tune worker threads, blocking thread pool size, upload/buffered request concurrency semaphores, and S3 multipart part sizes (8 MiB to 64 MiB), while guaranteeing that explicit operator configuration takes strict precedence. Full architecture: [`adaptive-resource-policy.md`](adaptive-resource-policy.md) and [ADR-021](../adr/adr-021-adaptive-resource-policy-and-threadpool-autotuning.md).

## 6. Verification posture

Unit/integration suites are in-tree (20 black-box suites + sidecar unit modules per ADR-008; core unit tests now live in `naust-core` (sibling repository) — run `cargo test --workspace`, not bare `cargo test`). Executed evidence at the ADR-010 split (2026-09-26, commits `eafd5c7…9aa1164` + docs commit): `cargo test --workspace --locked` = 1489 passed / 0 failed (excluding the live suite) / 14 ignored, with core standalone 909/0/13; all four conformance matrices (fs, basic, token, s3) green; live-MinIO `s3_live_integration` = 32/0/1 × 5 consecutive runs (MinIO container started for qualification and stopped afterwards); release build + `make core-boundary` clean. Older stale-evidence notes (KI-20, GATE-O06/O16) remain tracked in the technical-debt register.
