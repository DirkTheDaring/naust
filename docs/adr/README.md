# Architecture Decision Records (Naust)

Naust follows a **Hexagonal (Ports & Adapters)** architecture with pure domain value types, segregated storage/index/upstream ports, transport-free application services, and strict server/CLI composition roots.

> **Conventions:** ADR numbers are immutable and never reused. Older records (`ADR-001…011`) retain pre-rename names (`registry-rust`/`registry-core`) as historical records ([ADR-012](adr-012-product-naming-naust.md)). Superseded and historical records are separated at the bottom so active architectural decisions can be read cleanly by concern.

---

## Architecture at a Glance

```text
naust-types              Pure OCI value objects (CanonicalRepoName, Digest, RepositoryAccessPattern)
naust-storage-core       Domain-free ObjectStore & read/write contracts + reusable contract suite
  ├── naust-storage-fs   Linux openat2 descriptor-relative filesystem adapter
  └── naust-storage-s3   S3 object-store adapter

naust-auth               -> naust-types               (Argon2id, HMAC tokens, RBAC, rate limiting; zero HTTP/FS/net)
naust-core               -> naust-types,              (Domain engines, ports, 7 application services; zero HTTP/auth/CLI/config)
                            naust-storage-{core,fs,s3}
naust (server + CLI)     -> naust-core, naust-auth,   (Axum HTTP, reqwest proxy, CLI, TLS/ACME, config, composition roots)
                            naust-types, naust-storage-*, acmecert-core
```

**Five load-bearing invariants:**
1. **One `ConsistencyCoordinator` per composition root** — every mutation engine and GC revalidator in a root shares the same coordinator ([ADR-001](adr-001-first-refactoring-boundary.md), [ADR-005](adr-005-server-runtime-composition-root.md)).
2. **Ports invert all external boundaries** — storage (`StorageWiring`, [ADR-003](adr-003-storage-capability-ports.md)), pull-through upstream (`UpstreamFetcher`, [ADR-010](adr-010-naust-core-crate-boundary.md)), reference index (`RefIndexPort`, [ADR-023](adr-023-crate-graph-and-domain-ports.md)), and proxy manifest-ref cache (`ManifestRefLookup`, [ADR-023](adr-023-crate-graph-and-domain-ports.md)).
3. **Transport-free core & auth** — `naust-core` and `naust-auth` contain zero HTTP, CLI (`clap`), or server-config dependencies ([ADR-010](adr-010-naust-core-crate-boundary.md), [ADR-019](adr-019-naust-auth-crate-boundary.md), [ADR-023](adr-023-crate-graph-and-domain-ports.md)).
4. **Fail-closed safety & explicit trust boundaries** — single catalog predicate, exact repository scopes, separate upload-state MAC key, and connect-time SSRF/egress defense ([ADR-024](adr-024-security-and-trust-boundaries.md)).
5. **Single-writer & safe CLI maintenance** — offline maintenance commands declare a `CommandPolicy` and unwind locks deterministically ([ADR-006](adr-006-cli-runtime-composition.md)).

---

## 1. System & Crate Boundaries

| ADR | Aspect / Decision | Status |
|---|---|---|
| **[023](adr-023-crate-graph-and-domain-ports.md)** | **Start here:** Unified Cargo workspace (`crates/naust-*`), crate graph (`naust-types`), `RefIndexPort`, `ManifestRefLookup`, removal of `clap` from `naust-core`, and server module splits | **Active** |
| [010](adr-010-naust-core-crate-boundary.md) | `naust-core` crate boundary, `UpstreamFetcher` proxy seam, core-owned policy types, boundary allowlist gate | Active *(§2.1, §2.5 amended by [023](adr-023-crate-graph-and-domain-ports.md))* |
| [019](adr-019-naust-auth-crate-boundary.md) | `naust-auth` crate boundary: pure Argon2id credentials, HMAC tokens, RBAC, and `AuthConfig` | Active *(§2.1 amended by [023](adr-023-crate-graph-and-domain-ports.md))* |

## 2. Application Layer & Composition Roots

| ADR | Aspect / Decision | Status |
|---|---|---|
| **[011](adr-011-service-census-and-server-decomposition.md)** | **Start here:** Service census (7 core + 2 server services), handler decomposition, and policy snapshots | **Active** *(§4 residues 1–2 closed by [019](adr-019-naust-auth-crate-boundary.md)/[023](adr-023-crate-graph-and-domain-ports.md))* |
| [002](adr-002-application-service-boundary.md) | Application mutation services (`BlobMutationService`, `ManifestMutationService`) and thin HTTP mutation handlers | Active *(§3.5 refined by [004](adr-004-application-read-services.md))* |
| [004](adr-004-application-read-services.md) | Five application read/query services and proxy encapsulation | Active |
| [005](adr-005-server-runtime-composition-root.md) | `src/runtime.rs` as authoritative server composition root and narrow supervisor boundary | Active |
| [006](adr-006-cli-runtime-composition.md) | `MaintenanceRuntime`, `CommandPolicy` safety taxonomy, and typed CLI exit codes | Active |

## 3. Storage, Consistency & Error Model

| ADR | Aspect / Decision | Status |
|---|---|---|
| [003](adr-003-storage-capability-ports.md) | Segregated storage capability ports (`BlobCasReader`, `ManifestStore`, `TagStore`, `GcServiceStoragePort`, etc.) | Active |
| [009](adr-009-structured-storage-error-taxonomy.md) | Structured `StorageErrorKind` taxonomy eliminating string-matching error control flow | Active |
| **[025](adr-025-redb-oidc-and-live-auth-reload.md)** | **`redb 5` embedded durability** (retiring `sled`), stateless asymmetric-only **OIDC/JWKS federation**, fail-closed Unix **`SIGHUP` live auth reload**, `/readyz`, and GC/reaper Prometheus metrics | **Active** |
| **[026](adr-026-managed-control-plane-and-audit-log.md)** | **Writable atomic-TOML control plane** (`ManagedAuthService`, `ManagedProxyService`, `ManagedProjectService`, `managed_state.rs`), bounded **`redb 5` audit log**, unified admin auth, and vendor-agnostic proxy revalidation & singleflight | **Active** |

## 4. Security & Trust Boundaries

| ADR | Aspect / Decision | Status |
|---|---|---|
| **[024](adr-024-security-and-trust-boundaries.md)** | **Authoritative:** Token format & MAC domain separation, exact repo scopes, private-name boundary matching, single `authorize_catalog` predicate, connect-time SSRF/NAT64/CGNAT egress defense, and credential-vs-content host split | **Active** *(supersedes [014](adr-014-auth-and-proxy-trust-boundaries.md), [015](adr-015-catalog-credential-and-scope-match.md), [016](adr-016-mac-egress-and-repo-identity.md))* |

## 5. Capacity, Scaling & Runtime Resource Policy

| ADR | Aspect / Decision | Status |
|---|---|---|
| [018](adr-018-request-path-capacity.md) | Bounded rejected-upload drains, offset-based blob range serving, and fast-fail `429` on `/v2` slot saturation | Active |
| [020](adr-020-unbounded-blob-capacity-and-ai-image-support.md) | Unbounded default blob capacity (`max_upload_bytes = 0`), 64 MiB S3 multipart parts, and decoupled streaming timeouts for AI container scale | Active |
| [021](adr-021-adaptive-resource-policy-and-threadpool-autotuning.md) | Adaptive resource policy engine & threadpool auto-tuning to CPU/memory budgets with explicit override precedence | Active |

## 6. Governance, Packaging & Naming (Operational Decisions)

| ADR | Aspect / Decision | Status |
|---|---|---|
| [012](adr-012-product-naming-naust.md) | Product renamed **Naust**; MIT license; historical docs retain pre-rename names | Active |
| [013](adr-013-gate-authority-and-closures.md) | Maintainer gate authority; closures of GATE-O03/04/05/06/15/16/FSD06; Linux-only `openat2` FS posture; TAG-DEC-01…06 ratifications | Active |
| [017](adr-017-ship-what-ci-can-prove.md) | Packaging inputs match `make rpm`/`make deb`; compose loopback + explicit signing key; unauthenticated `/healthz` & `/metrics` | Active |
| [022](adr-022-naust-storage-crate-renaming.md) | Storage crates renamed to `naust-storage-{core,fs,s3}` for unified ecosystem branding | Active |

---

## 7. Superseded, Historical & Convention Records

*(Preserved for audit trail and historical rationale — skip when onboarding to the current architecture.)*

| ADR | Original Topic | Status |
|---|---|---|
| [001](adr-001-first-refactoring-boundary.md) | Wave-1 refactoring slice selection (`ConsistencyCoordinator` first) | **Historical** *(per-root coordinator invariant still holds)* |
| [007](adr-007-manifest-compatibility-consolidation.md) | 10-line deprecated `manifest_publication` re-export shim | **Superseded** by [ADR-010](adr-010-naust-core-crate-boundary.md) §2.6 *(shim deleted)* |
| [008](adr-008-http-transport-test-topology.md) | File-backed `#[cfg(test)]` sidecar test modules | **Convention** *(test layout guideline)* |
| [014](adr-014-auth-and-proxy-trust-boundaries.md) | Initial auth and proxy trust boundaries | **Superseded** by [ADR-024](adr-024-security-and-trust-boundaries.md) |
| [015](adr-015-catalog-credential-and-scope-match.md) | Catalog predicate, credential hosts, and exact repository scopes | **Superseded** by [ADR-024](adr-024-security-and-trust-boundaries.md) |
| [016](adr-016-mac-egress-and-repo-identity.md) | MAC domains, NAT64/CGNAT egress, and exact `library/` repo identity | **Superseded** by [ADR-024](adr-024-security-and-trust-boundaries.md) |

---

Related docs: **architectural strategy [`../architecture/STRATEGY.md`](../architecture/STRATEGY.md)** · current architecture [`../architecture/README.md`](../architecture/README.md) · requirements [`../requirements.md`](../requirements.md) · remaining work [`../technical-debt.md`](../technical-debt.md).
