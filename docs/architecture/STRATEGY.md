# Naust — North-Star Architectural Strategy

* **Status:** Active
* **Date:** 2026-12-28
* **Scope:** Long-term architectural identity, design trade-offs, explicit non-goals, structural invariants, technology roadmap, and PR/ADR fitness gates.
* **Companion docs:** [Current Architecture](README.md) · [ADRs](../adr/README.md) · [Data Model](data-model.md) · [Adaptive Resource Policy](adaptive-resource-policy.md) · [Operations](../operations.md)

---

## 1. The North Star

> **Naust is a high-integrity, zero-external-database, Linux-first OCI container & artifact registry and pull-through cache — built for self-hosters and AI-scale workloads, deliberately trading active-active multi-writer clustering for single-binary operational simplicity, fail-closed security, and provable crash safety.**

### Four Architectural Pillars (Ordered by Priority)

When two design goals conflict, higher-numbered pillars yield to lower-numbered ones:

1. **Fail-Closed Correctness & Security** — Never serve unowned tenant blobs, never silently treat corruption as absence, never leak credentials across hosts, never delete a blob unless all 5 GC safety axes pass.
2. **Zero-Ops Single-Binary Deployment** — One Rust binary (`naust`), zero required external databases (no Postgres, no Redis, no etcd), declarative TOML/env config, built-in ACME TLS with live reload, and safe offline CLI maintenance.
3. **AI-Scale Streaming & Bounded Resource Use** — Unbounded default blob sizes, 64 MiB S3 multipart parts, offset-based range streaming, anti-Slowloris throughput guards, and adaptive CPU/memory auto-tuning without buffering large payloads in RAM.
4. **Compiler-Enforced Modularity** — Hexagonal (Ports & Adapters) architecture enforced by a unified Cargo workspace (`crates/naust-*`), where inner domain/auth/storage-contract crates have zero coupling to HTTP, CLI, or server config.

---

## 2. Explicit Non-Goals (Scope Fence)

A clear strategy is defined as much by what it **refuses** to build:

| Non-Goal | Rationale |
|---|---|
| **No external metadata database (Postgres / Redis / etcd)** | Preserves zero-ops deployment and eliminates distributed state failure modes. |
| **No active-active multi-writer clustering** | Single-writer-per-root (fenced via `FsRootLock` + `RuntimeMutationAuthority`) or active-passive failover is the explicit contract. |
| **No built-in Web UI or CVE vulnerability scanner** | Keep the registry binary small and auditable; expose clean `/_meta/*` and `/metrics` APIs for external UIs and scanners. |
| **No non-Linux `FsStorage` backend** | Linux `openat2(RESOLVE_BENEATH \| RESOLVE_NO_SYMLINKS \| RESOLVE_NO_MAGICLINKS)` is a hard containment invariant ([ADR-013](../adr/adr-013-gate-authority-and-closures.md)). |
| **No new bespoke `FsStorage`-only feature seams** | `FsStorage` is feature-complete and frozen; all new storage/metadata capabilities must be built once on `naust-storage-core`'s `ObjectStore` contract. |
| **No multi-repo crate sprawl** | All `naust-*` crates live in one Cargo workspace (`crates/naust-*`) with one `Cargo.lock` and one `[workspace.dependencies]` table ([ADR-023](../adr/adr-023-crate-graph-and-domain-ports.md)). |

---

## 3. Architectural Style & Dependency Law

Naust is structured as a **concentric Hexagonal Cargo Workspace**. Dependencies point **strictly inward** and are enforced by `rustc`:

```mermaid
graph TD
    subgraph Outer["Delivery & Composition Shell (root crate: naust)"]
        HTTP["HTTP Transport (Axum)<br/>src/http_api/ · src/supervisor/router.rs"]
        CLI["CLI & MaintenanceRuntime<br/>src/cli/"]
        PROXY["Pull-Through Proxy (reqwest)<br/>src/proxy.rs"]
        TLS["TLS & ACME Manager<br/>src/tls_manager.rs · vendor/acmecert"]
        COMP["Composition Roots & Config<br/>src/runtime.rs · src/config/ · src/storage_wiring/"]
    end

    subgraph Core["Application & Domain Rings (Transport-, Auth-, CLI-, Config-Free)"]
        CORE["naust-core<br/>7 Application Services · Domain Engines<br/>Storage Ports · RefIndexPort · UpstreamFetcher · ManifestRefLookup"]
        AUTH["naust-auth<br/>Argon2id · HMAC Tokens · RBAC · Rate Limit"]
    end

    subgraph Storage["Storage Contract & Low-Level Adapters"]
        SC["naust-storage-core<br/>ObjectStore · ObjectKey · PageToken · Contract Suite"]
        SFS["naust-storage-fs<br/>Linux openat2 Contained FS"]
        SS3["naust-storage-s3<br/>S3 ObjectStore Adapter"]
    end

    subgraph Inner["Pure Value Objects (Zero I/O, Zero Async)"]
        TYPES["naust-types<br/>CanonicalRepoName · Digest · RepositoryAccessPattern"]
    end

    HTTP & CLI & PROXY & COMP --> CORE
    HTTP & COMP --> AUTH
    COMP --> TLS
    CORE --> SC & SFS & SS3 & TYPES
    AUTH --> TYPES
    SFS & SS3 --> SC
```

### The Five Boundary Laws
1. **`naust-types`** depends only on `serde` and `thiserror`. No async, no I/O, no crypto.
2. **`naust-storage-core`** is domain-free (knows nothing about OCI manifests, tags, or auth).
3. **`naust-auth`** depends only on `naust-types` + pure crypto. Zero HTTP, zero filesystem, zero network, zero `naust-core`.
4. **`naust-core`** depends only on `naust-types` and storage crates. Zero `axum`, zero `reqwest`, zero `clap`, zero server `Config`, zero `naust-auth`.
5. **Outer shell (`naust`)** is the *only* place where `Config` is parsed, concrete adapters (`BlobRefIndex`, `FsStorage`, `S3Storage`, `Proxy`) are instantiated, and HTTP/CLI lifecycles are orchestrated.

---

## 4. Load-Bearing System Invariants

These six invariants are architectural law — any change that weakens them requires an explicit ADR:

1. **One `ConsistencyCoordinator` per composition root:** Every mutation engine and GC revalidator within a root shares the same coordinator to enforce mutation/GC-revalidation exclusion ([ADR-001](../adr/adr-001-first-refactoring-boundary.md), [ADR-005](../adr/adr-005-server-runtime-composition-root.md)).
2. **Seven-step ordered upload finalization:** Session validation → ref-index heal (**before** pin gate) → `PinLeaseGuard` (fail-closed health check + heartbeat) → dirty mark → CAS commit + repo membership under `MutationGuard` → index update + flush → pin release.
3. **Five-axis fail-closed GC deletion:** A blob is deleted only if *all five* pass: no active pin lease, zero repository memberships, not policy-reachable, no active manifest WAL journal, and age ≥ `min_age`.
4. **Single-writer fenced authority:** Server and mutating CLI commands acquire locks in strict order (`FsRootLock` → `RuntimeMutationAuthority`) and unwind deterministically on startup or command failure ([ADR-006](../adr/adr-006-cli-runtime-composition.md)).
5. **Unified security & trust boundaries:** Three-part bearer tokens only, derived MAC key for upload state (`"naust.upload-state.v1"`), exact repository scope matching (no wildcard scopes, no `library/` alias), single `authorize_catalog` visibility predicate, connect-time SSRF/NAT64/CGNAT egress filtering, and strict content-vs-credential host separation ([ADR-024](../adr/adr-024-security-and-trust-boundaries.md)).
6. **Bounded memory on request paths:** Large blobs stream directly from/to storage; rejected upload bodies drain up to a hard cap before closing; `/v2` concurrency saturation fails fast with `429` ([ADR-018](../adr/adr-018-request-path-capacity.md), [ADR-020](../adr/adr-020-unbounded-blob-capacity-and-ai-image-support.md)).

---

## 5. Subsystem Strategies

### 5.1 Storage Strategy (`ObjectStore`-First, Freeze Bespoke FS)
- **`FsStorage` is feature-complete and frozen.** It delivers hardened Linux self-hosting; do not invest in new filesystem-specific code paths.
- **All new storage/metadata features target `naust-storage-core::ObjectStore`** so `FsStorage` and `S3Storage` stay at parity.
- **Internal omnibus `Storage` trait** remains an implementation detail inside `naust-core` (never exposed to consumers) and may be retired incrementally as remaining families move onto `ObjectStore` domains.

### 5.2 Local Index Strategy (`redb 5` — `sled` Retired)
- Both `BlobRefIndex` (behind `RefIndexPort`) and the pull-through proxy cache index (`src/proxy/cache_index.rs`) run on **`redb 5`** (pure Rust, ACID MVCC transactions, zero C/native dependencies, actively maintained).
- Unmaintained `sled 0.34` has been completely removed from the workspace and `Cargo.lock`.

### 5.3 Pull-Through Proxy Strategy
- Treat pull-through caching as a cohesive, modular server adapter (`src/proxy/{mod,client,egress,patterns,cache_index}.rs`) implementing `naust-core`'s `UpstreamFetcher` and `ManifestRefLookup` ports — not a parallel mini-registry with ad-hoc storage/eviction logic.

### 5.4 Identity & Authentication Strategy
- **Default mode:** Zero-ops static TOML users/groups/robots (Argon2id) + self-minted HMAC-SHA256 bearer tokens.
- **Enterprise federation:** Stateless **OIDC/JWKS token verification** in `crates/naust-auth` (`oidc.rs`, asymmetric-only RS/ES/EdDSA) paired with server-side JWKS caching (`src/oidc.rs`) and `/token` bearer exchange — enabling GitHub Actions, GitLab CI, Kubernetes workload identity, and Keycloak federation without a user database.
- **Live auth reload:** Unix `SIGHUP` reloads RBAC, OIDC, and token signing key configuration into a live `RwLock<Arc<AuthConfig>>` snapshot without restart (fail-closed: keeps the previous valid snapshot on error).

### 5.5 Operational & Observability Strategy
- Primary packaging targets: Linux OCI containers, `systemd` units, `.deb`, and `.rpm` ([ADR-017](../adr/adr-017-ship-what-ci-can-prove.md)).
- Adaptive resource policy (`AiScale`, `Balanced`, `LowMemory`) tunes runtime pools and S3 part sizes to container CPU/RAM budgets ([ADR-021](../adr/adr-021-adaptive-resource-policy-and-threadpool-autotuning.md)).
- Unauthenticated `/healthz` and `/metrics` (Prometheus text) + structured `tracing` logs form the observability contract.

---

## 6. Three-Horizon Architectural Roadmap

| Horizon | Goal | Key Deliverables | Exit Criteria |
|---|---|---|---|
| **Horizon 1: Structural Clarity** *(Done)* | Eliminate remaining monoliths and keep docs/workspace aligned | 1. Unified Cargo workspace (`crates/naust-*`) *(Done)*<br>2. `RefIndexPort` + `ManifestRefLookup` + clean ADR index *(Done)*<br>3. Decompose `src/proxy.rs` into `src/proxy/{mod,patterns,egress,cache_index,tests}.rs` *(Done)*<br>4. Keep `docs/architecture/README.md` synced to workspace *(Done)* | All workspace & integration tests green |
| **Horizon 2: Durability Modernization** *(Done)* | Eliminate unmaintained `sled 0.34` dependency | 1. Migrate `BlobRefIndex` (`RefIndexPort`) to `redb 5` *(Done)*<br>2. Migrate proxy cache index (`src/proxy/cache_index.rs`) to `redb 5` *(Done)*<br>3. Remove `sled` from `Cargo.toml` and `Cargo.lock` *(Done)* | `sled` removed from `Cargo.lock`; crash/adversarial GC & lifecycle suites 100% green |
| **Horizon 3: Enterprise Self-Hosting** *(Done)* | High-leverage operational features without breaking zero-ops | 1. Stateless OIDC/JWKS verifier in `crates/naust-auth` + JWKS cache & `/token` exchange *(Done)*<br>2. Live RBAC/OIDC/signing-key config reload on Unix `SIGHUP` (fail-closed) *(Done)*<br>3. Expanded Prometheus metrics for OIDC exchanges/denials, auth reloads/errors, high-pressure mode, GC, and ref-index *(Done)* | Federated CI pulls/pushes work without static robot secrets; zero external DBs added |

---

## 7. Architectural Fitness Checklist (PR & ADR Gate)

Before merging any significant change or accepting a new ADR, verify:

1. **Boundary check:** Does `make core-boundary` pass, and are `naust-types`, `naust-storage-core`, `naust-auth`, and `naust-core` free of outer-ring dependencies?
2. **Port check:** Does any new domain engine or application service depend on a concrete adapter (`FsStorage`, `S3Storage`, `BlobRefIndex`, `Proxy`, `Config`) instead of a port or policy struct?
3. **FS-freeze check:** If adding storage/metadata behavior, is it implemented on `ObjectStore` rather than adding bespoke `FsStorage`-only code?
4. **Fail-closed check:** On corrupt metadata, missing index, or storage error, does the path fail closed rather than silently returning `NotFound` or skipping authorization?
5. **Memory & streaming check:** Does the hot path avoid buffering unbounded request/response bodies in memory?
6. **Single-writer / consistency check:** Do mutations go through `ConsistencyCoordinator` and respect `RuntimeMutationAuthority`?
7. **ADR hygiene check:** If this changes a boundary, invariant, or security rule, is it recorded in `docs/adr/` and indexed in [docs/adr/README.md](../adr/README.md)?
