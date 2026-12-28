# ADR-026: Writable Atomic-TOML Control Plane, Persistent Audit Log, and Hardened Proxy Runtime

* **Status:** Active
* **Date:** 2026-12-28
* **Scope:** Server-side control-plane persistence (`ManagedAuthService`, `ManagedProxyService`, `ManagedProjectService`), bounded `redb 5` activity/audit logging (`AuditLogService`), and vendor-agnostic pull-through proxy revalidation & singleflight coalescing.
* **Related:** [ADR-011](adr-011-service-census-and-server-decomposition.md), [ADR-023](adr-023-crate-graph-and-domain-ports.md), [ADR-024](adr-024-security-and-trust-boundaries.md), [ADR-025](adr-025-redb-oidc-and-live-auth-reload.md), [STRATEGY.md](../architecture/STRATEGY.md), [ui-api.md](../ui-api.md).

---

## 1. Context

External management UIs (such as `naust-ui`) require runtime CRUD over RBAC accounts/groups/robots/visibility, pull-through proxy upstreams and repo policies, first-class managed projects and namespace policies, and a queryable activity/audit log — without introducing an external database (Postgres/Redis/SQLite), weakening single-binary zero-ops deployment, or leaking transport/config concerns into `naust-core` or `naust-auth`.

---

## 2. Decisions

### 2.1 Atomic Human-Readable TOML State Files (`src/managed_state.rs`)
- All three writable management services (`ManagedAuthService`, `ManagedProxyService`, `ManagedProjectService`) persist state in human-readable, operator-recoverable `0600` TOML files under `/var/lib/naust/` (`auth.managed.toml`, `proxy.managed.toml`, `projects.managed.toml`) via shared atomic temp-file → `fsync` → `rename` + `.prev` backup helpers in `src/managed_state.rs`.
- **Fail-closed startup:** Corrupt managed state files fail startup rather than silently falling back to empty or static config. First-boot seeding populates from static config / existing namespaces only when the managed file does not exist.
- **Optimistic concurrency:** Every managed resource carries a monotonic `revision: u64` returned in `ETag: "<revision>"` and JSON responses; mutations honor `If-Match` and fail with `412 Precondition Failed` on stale revisions.
- **Zero-restart hot-swap:** Mutations atomically persist to disk and swap live `Arc<RwLock<...>>` snapshots (`auth_config`, `proxy_live`, `project_state`) in memory.
- **Feature-gated opt-in:** Each management API is independently gated (`auth_management_enabled`, `proxy_management_enabled`, `project_management_enabled`); when disabled, its routes return `404 Not Found` and static TOML behavior is unchanged.

### 2.2 Unified Admin Authorization & Thin HTTP Adapters (`src/http_api/admin_common.rs`)
- All `/_admin/*` endpoints (RBAC, proxy, projects, policies, audit, and GC) authorize callers through `authorize_admin_actor` (accepting `scope=registry:admin:*` Bearer tokens, admin user Basic Auth, or dedicated `[admin_api]` Basic credentials) and share OCI error envelopes, `ETag`/`Cache-Control: no-store` response formatting, and audit recording via `src/http_api/admin_common.rs`.
- Handlers read live snapshots (`auth_snapshot()`, `transfer_policy`, `gc_admin`) rather than `state.config`.
- Service modules (`app_state.rs`, `auth_admin.rs`, `proxy_admin.rs`, `project_admin.rs`, `audit_log.rs`) remain free of `axum` types (using `http::HeaderMap` where header extraction is needed).

### 2.3 Non-Blocking Bounded Persistent Audit Log (`src/audit_log.rs`)
- High-signal OCI events (`pull`, `push`, `delete_tag`, `delete_manifest`) and all admin mutations are enqueued via non-blocking `try_send` into a bounded `tokio::sync::mpsc` channel; a background supervisor task batches writes into `redb 5` (`/var/lib/naust/audit.redb`) and prunes by `max_events` and `retention_days`.
- Recording an audit event never blocks or fails an OCI or admin request; channel drops increment `naust_audit_events_dropped_total`.
- Source IP extraction trusts `X-Forwarded-For` (rightmost untrusted IP) / `X-Real-IP` only when `trust_proxy_headers = true` and the peer IP matches `trusted_proxies`.

### 2.4 Vendor-Agnostic Pull-Through Proxy, Isolated Cache Storage, & SingleFlight (`src/proxy/`)
- **Zero hardcoded vendor hostnames:** Bearer token realms are discovered dynamically from `WWW-Authenticate` challenges on `/v2/` probes; configuration warnings (`REDIRECT_POLICY_BLOCKS_CDN`, `TOKEN_REALM_HOST_NOT_ALLOWED`, `NO_ROUTING_MATCHER`) are purely policy-driven.
- **Isolated cache storage:** `ProxyTarget` owns cache-scoped `ManifestMutationService` and `BlobMutationService` backed by the upstream's `cache_storage`, keeping pure `BlobReadService` and `ManifestReadService` free of mutation services and preventing proxy writes from leaking into primary registry storage.
- **Fresh mutable tags & coalesced parallel pulls:** `ProxyMode::Any` defaults to `TagPolicy::AlwaysRevalidate` (conditional `HEAD` + `If-None-Match` with proper `304 Not Modified` and `200 OK` → `HeadOk` handling). Concurrent pulls coalesce via `src/proxy/singleflight.rs`: leader-follower `ManifestSingleFlight` (`tokio::sync::watch`, cancellation-safe leader promotion) for manifests and RAII `BlobFlightGuard` + post-lock cache re-check for streaming blobs.

---

## 3. Consequences

- `naust-core` and `naust-auth` remain 100% transport-, config-, and persistence-free (`make core-boundary` clean).
- Operators can inspect, diff, back up, or hand-recover any managed state file directly in TOML without specialized database tooling.
- `naust-ui` can manage users, groups, robots, visibility, proxy caches, projects, policies, GC, and audit logs cleanly over HTTP with a single admin Bearer token model.
