# Naust UI Implementer API Guide

- **Audience:** Implementers of an external UI daemon (e.g., `naust-ui`, a separate Rust BFF/web service) talking to Naust over HTTP/HTTPS.
- **Applies to:** Naust `v0.9+` (OCI Distribution Spec v1.1 + `/_meta/*` + `/_admin/gc/*` + `/healthz`, `/readyz`, `/metrics`).
- **Design Principle:** Naust is a zero-JS, zero-CORS OCI registry. The UI daemon acts as a **Backend-for-Frontend (BFF)**: browsers talk to `naust-ui` (HTML/SSR/HTMX or SPA + HttpOnly session cookies), and `naust-ui` talks to `naust` over loopback or a private network using short-lived Naust Bearer tokens.

---

## 1. Connection & Authentication Model

### 1.1 Recommended BFF Topology

```text
Browser ──(HTTPS + HttpOnly Cookie)──► naust-ui (Rust BFF) ──(HTTP/HTTPS + Bearer JWT)──► naust
```

- **No CORS needed on Naust:** Because `naust-ui` proxies/aggregates calls server-side, registry credentials and signing tokens never enter browser `localStorage`.
- **Two ways to obtain a Naust Bearer token (`GET /token`):**
  1. **User/Robot Basic Auth:** `naust-ui` exchanges a user's username/password (or service robot) at `GET /token` for a short-lived HMAC-SHA256 Bearer token.
  2. **OIDC Federation (Recommended for SSO):** `naust-ui` runs the OIDC Authorization Code flow with your IdP (Keycloak, Entra ID, Okta, GitHub, etc.), receives the user's OIDC JWT, and exchanges it at `GET /token` with `Authorization: Bearer <oidc-jwt>`.

### 1.2 Minting Scoped Tokens (`GET /token` or `POST /token`)

```http
GET /token?service=<token_service>&scope=registry:catalog:*&scope=repository:acme/app:pull,delete HTTP/1.1
Authorization: Basic <base64(user:pass)>
```
*(or `Authorization: Bearer <external-oidc-jwt>` when `[auth.oidc]` is enabled on Naust).*

- **Multiple scopes:** Repeat the `scope=` query parameter (`scope=...&scope=...`).
- **Scope grammar:**
  - Catalog & `/_meta/orgs`, `/_meta/catalog`, `/_meta/repos/*`: `registry:catalog:*`
  - Admin RBAC & Access Management (`/_admin/users*`, `/_admin/groups*`, `/_admin/robots*`, `/_admin/access*`): `registry:admin:*` (only mintable by enabled users belonging to `auth.admin_groups`, default `["admins"]`; non-admins receive `403 Forbidden`)
  - Repository actions: `repository:<canonical-repo>:<actions>` where `<actions>` is a comma-separated subset of `pull`, `push`, `delete`.
  - **Important (ADR-024):** Wildcard repository scopes (`repository:*:pull` or `repository:acme/*:pull`) are rejected. Request exact repository names for per-repo actions, and `registry:catalog:*` for browsing.
- **Response (`200 OK`):**
```json
{
  "token": "eyJ...",
  "access_token": "eyJ...",
  "expires_in": 900,
  "issued_at": "2026-12-28T12:00:00Z",
  "access": [
    { "type": "registry", "name": "catalog", "actions": ["*"] },
    { "type": "repository", "name": "acme/app", "actions": ["pull", "delete"] }
  ],
  "scopes": [
    { "type": "registry", "name": "catalog", "actions": ["*"] },
    { "type": "repository", "name": "acme/app", "actions": ["pull", "delete"] }
  ]
}
```
- **Errors:** `401 Unauthorized` (bad credentials / expired OIDC JWT), `403 Forbidden` (authenticated, but RBAC denies requested scope), `429 Too Many Requests` (token rate limit hit; honor `Retry-After`).

### 1.3 Caller Identity & UI Capability Check (`GET /_meta/whoami`)

Always returns `200 OK` with `Cache-Control: no-store` (never triggers a browser Basic-auth popup). Use it to render user profile headers and conditionally show/hide **Delete** or **Push** buttons.

```http
GET /_meta/whoami?repo=acme/app HTTP/1.1
Authorization: Bearer <naust-token>
```

| Query Param | Required | Description |
|---|---|---|
| `repo` | No | Canonical repository name (e.g. `acme/app`). If provided, adds `repo_actions` evaluated against the presented credentials. Returns `400 NAME_INVALID` if malformed. |

**Response (`200 OK`):**
```json
{
  "authenticated": true,
  "subject": "user:alice",
  "auth_method": "bearer",
  "anonymous_pull": false,
  "can_catalog": true,
  "is_admin": true,
  "auth_management_enabled": true,
  "proxy_management_enabled": true,
  "project_management_enabled": true,
  "can_create_project": true,
  "audit_log_enabled": true,
  "scopes": [
    { "type": "registry", "name": "admin", "actions": ["*"] },
    { "type": "repository", "name": "acme/app", "actions": ["pull", "delete"] }
  ],
  "repo_actions": {
    "repo": "acme/app",
    "pull": true,
    "push": false,
    "delete": true
  }
}
```
- `auth_method`: `"bearer"`, `"basic"`, or `"anonymous"`.
- `is_admin`: `true` when the presented credential holds `registry:admin:*` (Bearer), belongs to an enabled admin user (Basic), or matches `[admin_api]` credentials.
- `auth_management_enabled`: `true` when `[admin_api] auth_management_enabled = true` is enabled on Naust (use this to show editable RBAC tabs vs. a read-only TOML mode badge).
- `proxy_management_enabled`: `true` when `[admin_api] proxy_management_enabled = true` is enabled on Naust (use this to show editable Proxy Cache tabs).
- `project_management_enabled`: `true` when `[admin_api] project_management_enabled = true` is enabled on Naust (explicit projects & namespace policies).
- `can_create_project`: `true` when the caller is currently permitted to call `POST /_meta/projects` under `project_creation_policy`.
- `audit_log_enabled`: `true` when `[audit_log] enabled = true` is enabled on Naust (use this to show global and per-project Activity / Audit Log views).
- If unauthenticated: `authenticated: false`, `subject: null`, `auth_method: "anonymous"`, `is_admin: false`, `scopes: []`.

---

## 2. Discovery, Search & Tag Metadata (`/_meta/*`)

All `/_meta/*` endpoints return JSON (`Content-Type: application/json`) and include `Docker-Distribution-Api-Version: registry/2.0`.

### 2.1 List Organizations (`GET /_meta/orgs`)
- **Auth:** Catalog visibility (`registry:catalog:*` or public-only when `anonymous_pull = true`).
- **Query params:**
  - `n` (optional `usize`): page size.
  - `last` (optional `string`): cursor (last org from previous page).
  - `q` (optional `string`, max 256 chars): case-insensitive substring filter applied *after* visibility filtering.
- **Response (`200 OK`):**
```json
{
  "orgs": ["acme", "library", "platform"]
}
```
- **Pagination header (when more pages exist):**
  `Link: </_meta/orgs?n=25&last=platform&q=pl>; rel="next"`

### 2.2 List Repositories in an Organization (`GET /_meta/orgs/{org}/repos`)
- **Auth:** Catalog visibility.
- **Query params:** `n`, `last`.
- **Response (`200 OK`):**
```json
{
  "org": "acme",
  "repositories": [
    {
      "name": "acme/app",
      "org": "acme",
      "public_pull": false,
      "last_change": "2026-12-28T11:30:00Z",
      "last_push": "2026-12-28T11:30:00Z",
      "last_manifest_change": "2026-12-28T11:29:58Z"
    }
  ]
}
```

### 2.3 List / Search All Repositories (`GET /_meta/catalog`)
- **Auth:** Catalog visibility.
- **Query params:**
  - `n` (optional `usize`): page size (recommended: `25`–`50`).
  - `last` (optional `string`): cursor (last repository `name` from previous page).
  - `org` (optional `string`): filter to a single org prefix.
  - `q` (optional `string`, max 256 chars): case-insensitive substring filter applied *after* visibility filtering (private repos are never disclosed to unauthorized callers).
  - `include_tags` (optional `bool`): include `tag_count` and `tags` array on each repo (use with small `n` only).
  - `include_platforms` (optional `bool`): implies `include_tags`; adds `tag_details` with platforms. Prefer `/_meta/tags/{*name}` for repo detail pages.
- **Response (`200 OK`):**
```json
{
  "repositories": [
    {
      "name": "acme/app",
      "org": "acme",
      "public_pull": false,
      "last_change": "2026-12-28T11:30:00Z",
      "last_push": "2026-12-28T11:30:00Z",
      "last_manifest_change": "2026-12-28T11:29:58Z"
    }
  ]
}
```
- **Pagination header:** `Link: </_meta/catalog?n=25&last=acme/app&q=app>; rel="next"` (preserves `org`, `q`, `include_tags`, `include_platforms`).

### 2.4 Repository Summary (`GET /_meta/repos/{*name}`)
- **Auth:** Catalog visibility (returns `404 NAME_UNKNOWN` for private repos when caller has `PublicOnly`).
- **Note:** `{*name}` supports multi-segment repository names such as `acme/team/service`.
- **Response (`200 OK`):**
```json
{
  "name": "acme/team/service",
  "org": "acme",
  "tag_count": 14,
  "public_pull": false,
  "last_change": "2026-12-28T11:30:00Z",
  "last_push": "2026-12-28T11:30:00Z",
  "last_manifest_change": "2026-12-28T11:29:58Z"
}
```

### 2.5 Paginated Enriched Tag Table (`GET /_meta/tags/{*name}`)
Eliminates the N+1 problem when rendering a repository's tag table.

- **Auth:** Repository pull permission (`repository:{name}:pull` via Bearer or Basic, or anonymous when public). Does **not** require `registry:catalog:*`.
- **Headers:** Response includes `Cache-Control: no-store`.
- **Query params:**
  - `n` (optional `usize`, default `25`, clamped `1..=100`).
  - `last` (optional `string`): cursor (last `tag` from previous page).
  - `include_platforms` (optional `bool`, default `false`): when `false`, performs fast `head_manifest` only; when `true`, resolves `kind` (`"index"` or `"manifest"`) and sorted `platforms` (e.g. `["linux/amd64", "linux/arm64"]`).
- **Response (`200 OK`):**
```json
{
  "repo": "acme/team/service",
  "total": 42,
  "tags": [
    {
      "tag": "v1.4.2",
      "digest": "sha256:4b227777d4dd1fc61c6f884f48641d02b4d121d3fd328cb08b5531fcacdabf8a",
      "media_type": "application/vnd.oci.image.index.v1+json",
      "size_bytes": 1624,
      "kind": "index",
      "platforms": ["linux/amd64", "linux/arm64"]
    }
  ]
}
```
*(When `include_platforms=false`, `kind` and `platforms` are omitted.)*
- **Pagination header:** `Link: </_meta/tags/acme/team/service?n=25&last=v1.4.2&include_platforms=true>; rel="next"`

### 2.6 Harbor-Style Artifact Listing — Tagged & Untagged (`GET /_meta/artifacts/{*name}`)

Lists **all manifests (artifacts)** in a repository by digest — including **untagged** manifests left behind after tag deletion or overwrite — so the UI can display an `Untagged` badge and let users delete artifacts by digest (`DELETE /v2/{name}/manifests/{digest}`).

- **Auth:** `repository:{name}:pull` (same as `/_meta/tags/{*name}`). Always returns `Cache-Control: no-store`.
- **Query parameters:**
  - `n` (optional `usize`, default `25`, clamped `1..=100`)
  - `last` (optional `string` digest cursor, e.g. `sha256:...`)
  - `filter` (optional `string`: `"all"` *(default)* | `"tagged"` | `"untagged"`; `400` on invalid value)
  - `include_platforms` (optional `bool`, default `false`)
- **Response (`200 OK`):**
```json
{
  "repo": "nvidia/driver",
  "total": 2,
  "tagged_count": 1,
  "untagged_count": 1,
  "artifacts": [
    {
      "digest": "sha256:84a236c3...",
      "tags": [],
      "untagged": true,
      "media_type": "application/vnd.oci.image.manifest.v1+json",
      "size_bytes": 2617,
      "kind": "manifest",
      "platforms": ["linux/amd64"]
    },
    {
      "digest": "sha256:e35cc2b6...",
      "tags": ["595.91.07-fedora40"],
      "untagged": false,
      "media_type": "application/vnd.oci.image.manifest.v1+json",
      "size_bytes": 2616,
      "kind": "manifest",
      "platforms": ["linux/amd64"]
    }
  ]
}
```
- **Pagination header:** `Link: </_meta/artifacts/nvidia/driver?n=25&last=sha256:...&filter=untagged&include_platforms=true>; rel="next"`
- **Errors:** `400 NAME_INVALID`, `401 UNAUTHORIZED`, `404 NAME_UNKNOWN`.

---

## 3. OCI Image, Layer & Artifact Inspection (`/v2/*`)

All `/v2/*` calls below require `repository:{name}:pull` (or anonymous pull on public repos).

### 3.1 Fetch Manifest or Image Index (`GET /v2/{name}/manifests/{reference}`)
- `{reference}` can be a tag (`v1.4.2`) or digest (`sha256:...`).
- **Always send an `Accept` header** covering OCI and Docker manifest types:
  ```http
  Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json
  ```
- Read the canonical digest from the **`Docker-Content-Digest`** response header.
- **Multi-arch indexes (`manifests[]`):** Render the platform list directly from `manifests[].platform`; when the user clicks a platform, fetch `GET /v2/{name}/manifests/{child_digest}`.
- **Single image manifests:** Render layer sizes/mediaTypes from `layers[]` and total compressed size = `sum(layers[].size) + config.size`.

### 3.2 Fetch Image Config JSON (`GET /v2/{name}/blobs/{config_digest}`)
- Use `config.digest` from the image manifest to retrieve the small JSON config blob (typically 1–10 KiB).
- Contains `architecture`, `os`, `created`, `config.Env`, `config.Labels`, `config.Entrypoint`, `config.Cmd`, `config.ExposedPorts`, and `history[]` (Dockerfile layer commands).
- **Safety tip for `naust-ui`:** Only fetch blobs referenced as `manifest.config.digest` (and cap reads to e.g. 2 MiB); never stream multi-GB image layers into the UI daemon.

### 3.3 List Signatures, SBOMs & Attestations (`GET /v2/{name}/referrers/{subject_digest}`)
- OCI Distribution Spec v1.1 referrers API.
- Optional filter: `?artifactType=application/spdx+json` (or `application/vnd.dev.cosign.artifact.sig.v1+json`).
- **Response (`200 OK`, `Content-Type: application/vnd.oci.image.index.v1+json`):**
```json
{
  "schemaVersion": 2,
  "mediaType": "application/vnd.oci.image.index.v1+json",
  "manifests": [
    {
      "mediaType": "application/vnd.oci.image.manifest.v1+json",
      "digest": "sha256:...",
      "size": 812,
      "artifactType": "application/spdx+json",
      "annotations": { "org.opencontainers.image.created": "2026-12-28T11:30:00Z" }
    }
  ]
}
```

---

## 4. Mutations (Deletion)

Requires `repository:{name}:delete` (check via `GET /_meta/whoami?repo={name}` before rendering Delete buttons).

### 4.1 Delete a Tag (`DELETE /v2/{name}/tags/reference/{tag}`)
- Removes the tag pointer while leaving other tags referencing the same manifest intact.
- **Success:** `202 Accepted`.

### 4.2 Delete a Manifest by Digest (`DELETE /v2/{name}/manifests/{digest}`)
- Deletes the manifest itself (and invalidates any tags pointing to it).
- **UX tip:** Warn the user if multiple tags in `/_meta/tags/{name}` share the same `digest`.
- **Success:** `202 Accepted`.

---

## 5. Operations, Health & Admin GC Dashboard

### 5.1 Unauthenticated Probes & Metrics
| Endpoint | Auth | Purpose |
|---|---|---|
| `GET /healthz` | None | Liveness probe (`200 OK` `{"status":"ok"}`) |
| `GET /readyz` | None | Readiness probe (`200 OK` `{"status":"ready"}` or `503` `{"status":"not_ready","reason":"ref_index_unhealthy"}`) |
| `GET /metrics` | None | Prometheus text exposition (`text/plain; version=0.0.4`) |

**Key Prometheus metrics for an Ops UI dashboard:**
- Auth & OIDC: `naust_token_issued_total`, `naust_token_denied_total`, `naust_oidc_token_exchanges_total`, `naust_oidc_token_denied_total`, `naust_auth_config_reloads_total`, `naust_auth_config_reload_errors_total`
- Load & Protection: `naust_active_non_upload_requests`, `naust_active_upload_requests`, `naust_high_pressure_mode`
- Storage & GC: `naust_gc_enabled`, `naust_gc_runs_total`, `naust_gc_blobs_quarantined_total`, `naust_gc_blobs_deleted_total`, `naust_gc_errors_total`, `naust_uploads_reaped_total`, `naust_ref_index_enabled`, `naust_ref_index_healthy`

### 5.2 Admin GC Endpoints (`/_admin/gc/*`)
Enabled only when `[admin_api] enabled = true` in Naust config. Authenticated with **dedicated Admin Basic Auth** (`Authorization: Basic ...`).

| Endpoint | Request JSON (all fields optional) | Purpose |
|---|---|---|
| `GET /_admin/gc/health` | *(none)* | Check GC & ref-index health status |
| `POST /_admin/gc/plan` | `{"policy":"tag_rooted","min_age_secs":3600,"budgets":{"max_blobs":1000}}` | Dry-run GC plan (zero writes) |
| `POST /_admin/gc/quarantine` | `{"policy":"tag_rooted","min_age_secs":3600,"budgets":{...}}` | Move eligible blobs to quarantine |
| `POST /_admin/gc/delete` | `{"policy":"tag_rooted","quarantine_delay_secs":86400,"budgets":{...}}` | Permanently delete quarantined blobs |

**GC Action Response (`200 OK`):**
```json
{
  "run_id": 7,
  "stats": {
    "scanned_blobs": 420,
    "scanned_bytes": 1073741824,
    "eligible_blobs": 12,
    "eligible_bytes": 52428800,
    "quarantined_blobs": 12,
    "quarantined_bytes": 52428800,
    "restored_blobs": 0,
    "restored_bytes": 0,
    "deleted_blobs": 0,
    "deleted_bytes": 0
  }
}
```
*(Returns `409 Conflict` if another GC run is already in progress.)*

### 5.3 Admin RBAC & Visibility Management (`/_admin/users`, `/_admin/groups`, `/_admin/robots`, `/_admin/access`)
Enabled when `[admin_api] auth_management_enabled = true` (backed by an atomic, human-readable TOML file at `/var/lib/naust/auth.managed.toml`, seeded from `registry.auth.toml` on first boot). When disabled, these routes return `404 Not Found`.

- **Authentication:** Accepts any of:
  1. Naust Bearer token with `scope=registry:admin:*` (preferred for `naust-ui` acting on behalf of a signed-in admin)
  2. Admin user Basic Auth (when `auth.strategy != "token"`)
  3. Configured `[admin_api]` Basic credentials
  - Unauthenticated requests receive `401 Unauthorized`; authenticated non-admins receive `403 Forbidden`.
- **Optimistic concurrency (`ETag` / `If-Match`):** Every response returns `ETag: "<revision>"` and `"revision": <u64>`, plus `Cache-Control: no-store`. Send `If-Match: "<revision>"` on `POST`/`PATCH`/`PUT`/`DELETE` to prevent lost updates (`412 Precondition Failed` on conflict).
- **Security invariant:** Password hashes and secrets are never returned by `GET` endpoints.

#### Users (`/_admin/users`)
| Method & Path | Query / Body | Response |
|---|---|---|
| `GET /_admin/users?n=&last=&q=` | Paginated (`Link: rel="next"`), case-insensitive `?q=` | `200 OK` `{ "revision": 2, "users": [{ "name", "enabled", "groups", "grants", "max_ttl_secs", "updated_at" }] }` |
| `POST /_admin/users` | `{ "name", "password", "enabled": true, "groups": ["devs"], "grants": [{ "repo_prefix": "acme/", "actions": ["pull","push"] }], "max_ttl_secs": 3600 }` | `201 Created` `{ "revision", "user": { ... } }` (`409` if exists, `400` on invalid name/password/grant/unknown group) |
| `PATCH /_admin/users/{name}` | Partial `{ "enabled", "groups", "grants", "max_ttl_secs", "password" }` | `200 OK` `{ "revision", "user": { ... } }`. Disabling or resetting password **instantly revokes** active Bearer tokens for that user. `409` if disabling/demoting last enabled admin. |
| `DELETE /_admin/users/{name}` | *(none)* | `204 No Content`. Instantly revokes active Bearer tokens. `409` if last enabled admin. |

#### Groups (`/_admin/groups`)
| Method & Path | Query / Body | Response |
|---|---|---|
| `GET /_admin/groups?n=&last=&q=` | Paginated (`Link: rel="next"`), `?q=` | `200 OK` `{ "revision", "groups": [{ "name", "grants", "members", "updated_at" }] }` |
| `POST /_admin/groups` | `{ "name": "devs", "grants": [{ "repo_prefix": "acme/", "actions": ["pull","push"] }] }` | `201 Created` `{ "revision", "group": { ... } }` (`409` if exists) |
| `PUT /_admin/groups/{name}` | `{ "grants": [...] }` | `200 OK` `{ "revision", "group": { ... } }` |
| `DELETE /_admin/groups/{name}?force=true` | Optional `force=true` | `204 No Content`. Returns `409 Conflict` if referenced by users unless `?force=true` is passed (atomically detaches from users; still blocks removing the last enabled admin). |

#### Robots (`/_admin/robots`)
| Method & Path | Query / Body | Response |
|---|---|---|
| `GET /_admin/robots?n=&last=&q=` | Paginated (`Link: rel="next"`), `?q=` | `200 OK` `{ "revision", "robots": [{ "name", "enabled", "expires_at", "grants", "max_ttl_secs", "updated_at" }] }` |
| `POST /_admin/robots` | `{ "name": "ci-deploy", "enabled": true, "expires_at": null, "grants": [{ "repo_prefix": "tekton/", "actions": ["pull","push"] }], "max_ttl_secs": null }` | `201 Created` `{ "revision", "robot": { "name", "secret": "naust_...", "enabled": true, "expires_at": null, "grants", "max_ttl_secs", "updated_at" } }` — **`secret` is returned once only.** |
| `PATCH /_admin/robots/{name}` | Partial `{ "enabled", "expires_at", "grants", "max_ttl_secs", "rotate_secret": true }` (`"expires_at": null` clears expiration to unlimited; omitting preserves existing) | `200 OK` `{ "revision", "robot": { ... } }` (includes new `"secret"` once when `rotate_secret: true`; disabling or rotating revokes prior Bearer tokens). |
| `DELETE /_admin/robots/{name}` | *(none)* | `204 No Content` (revokes prior Bearer tokens). |

*(Lifetime semantics: `expires_at` is an optional RFC 3339 UTC expiration timestamp for the robot credential itself — `null` or omitted means **unlimited / never expires**; non-null values must be in the future on `POST`/`PATCH` (`400` otherwise). `max_ttl_secs` only caps the short-lived per-request Bearer JWT minted by `GET /token`, never the robot secret itself.)*

#### Per-Prefix Visibility & Effective Access (`/_admin/access`)
| Method & Path | Query / Body | Response |
|---|---|---|
| `GET /_admin/access?prefix=acme/` | Required `prefix` | `200 OK` `{ "revision", "prefix": "acme", "public_pull": false, "visibility_source": "explicit_private"\|"explicit_public"\|"inherited", "groups": [{ "name", "actions" }], "users": [{ "name", "enabled", "actions", "via_groups" }] }` |
| `PUT /_admin/access/visibility` | `{ "prefix": "acme/", "public_pull": true \| false \| null }` (`null` clears the explicit override to inherit global/parent visibility) | `200 OK` `{ "revision", "prefix", "public_pull", "visibility_source" }` |

*(Visibility precedence: longest path-boundary prefix match wins between explicit public and explicit private prefixes; equal-length ties fail closed to private; unmatched prefixes inherit global `anonymous_pull`.)*

### 5.4 Managed Pull-Through Proxy & Cache Admin API (`/_admin/proxy/*`)
Enabled when `[admin_api] proxy_management_enabled = true` (backed by an atomic, human-readable TOML file at `/var/lib/naust/proxy.managed.toml`, seeded from `registry.core.toml` on first boot). When disabled, these routes return `404 Not Found`.

- **Authentication:** Same as §5.3 (`scope=registry:admin:*` Bearer token, admin Basic Auth, or `[admin_api]` credentials).
- **Optimistic concurrency:** Returns `ETag: "<revision>"`, `"revision": <u64>`, and `Cache-Control: no-store`; honors `If-Match` (`412 Precondition Failed` on stale writes).
- **Credential redaction:** Upstream passwords are never returned in any response — responses include `"username"` and `"has_password": true|false`.
- **Routing modes:** Each upstream supports host-based routing (`hosts`) and/or Harbor-style `path_prefix` routing (e.g. `path_prefix = "dockerhub"` → `GET /v2/dockerhub/library/alpine/...` fetches `library/alpine` upstream while keeping `dockerhub/library/alpine` for RBAC and `Link` headers). Matching `path_prefix` routes are strictly read-only (`405 Method Not Allowed` on `POST`/`PUT`/`PATCH`/`DELETE`).

#### Upstreams (`/_admin/proxy/upstreams`)
| Method & Path | Query / Body | Response |
|---|---|---|
| `GET /_admin/proxy/upstreams?n=&last=&q=` | Paginated (`Link: rel="next"`), `?q=` searches id/base_url/hosts/path_prefix | `200 OK` `{ "revision", "upstreams": [{ "id", "enabled", "base_url", "hosts", "trust_x_forwarded_host", "path_prefix", "username", "has_password", "max_cache_bytes", "cache_stats": { "used_bytes", "cached_entries" }, "safety": { ... }, "warnings": [{ "code", "message" }], "updated_at" }] }` |
| `POST /_admin/proxy/upstreams` | `{ "id", "enabled": true, "base_url", "hosts": [...], "path_prefix": "dockerhub", "username", "password", "max_cache_bytes", "safety": { ... } }` | `201 Created` `{ "revision", "upstream": { ... } }` (`400` if `id == "test"` or both `hosts` and `path_prefix` empty; `409` on `id`/host/`path_prefix` collision) |
| `PATCH /_admin/proxy/upstreams/{id}` | Partial update (omit `password` to keep; `"clear_credentials": true` removes creds; `"path_prefix": null` clears prefix) | `200 OK` `{ "revision", "upstream": { ... } }` (hot-swaps live without restart) |
| `DELETE /_admin/proxy/upstreams/{id}?purge_cache=false` | Optional `purge_cache=true` | `204 No Content` |

#### Test Connection, Policy Overrides & Manual Purge
| Method & Path | Body | Response |
|---|---|---|
| `POST /_admin/proxy/upstreams/test` | `{ "base_url", "username", "password", "upstream_id", "block_private_networks": true, "redirect_policy", "token_realm_hosts" }` (reuses stored creds, `redirect_policy`, and `token_realm_hosts` if `upstream_id` given and omitted, only when `base_url` host matches stored upstream — `400` otherwise) | `200 OK` `{ "reachable", "auth_ok", "status_code", "latency_ms", "error", "discovered_token_realm_host", "warnings": [{ "code", "message" }] }` (connect-time SSRF-protected, 10s timeout) |
| `GET /_admin/proxy/repos` | *(none)* | `200 OK` `{ "revision", "repos": [{ "match", "upstream_repo", "tag_policy", "eviction" }] }` |
| `PUT /_admin/proxy/repos` | `{ "repos": [...] }` | `200 OK` `{ "revision", "repos": [...] }` (rebuilds live proxy wrappers immediately) |
| `POST /_admin/proxy/upstreams/{id}/purge` | *(none)* | `200 OK` `{ "purged_entries", "reclaimed_bytes" }` (`409 Conflict` if purge/GC is already running for that upstream) |

- **Configuration warnings (`warnings` array on upstreams & `/test`, vendor-agnostic):**
  - `REDIRECT_POLICY_BLOCKS_CDN`: `redirect_policy` is `"same_host"` or `"disabled"` — OCI registries commonly redirect blob downloads to external CDNs/object storage, so set `"any_public"` unless blobs are served directly from the upstream host.
  - `TOKEN_REALM_HOST_NOT_ALLOWED` *(returned by `/test` alongside `"discovered_token_realm_host"`)*: the upstream's Bearer `WWW-Authenticate` realm uses a different hostname not yet listed in `safety.token_realm_hosts`; add it so pulls and credentials succeed.
  - `NO_ROUTING_MATCHER`: upstream is enabled with neither `hosts` nor `path_prefix`.

---

## 6. Pagination, Caching & Error Contract

### 6.1 Pagination (`Link` Header)
Paginated endpoints (`/_meta/orgs`, `/_meta/orgs/{org}/repos`, `/_meta/catalog`, `/_meta/tags/{*name}`, `/v2/_catalog`, `/v2/{name}/tags/list`) return a standard RFC 5988 header when more items exist:
```http
Link: </_meta/catalog?n=25&last=acme/app&q=app>; rel="next"
```
`naust-ui` should either follow the relative path inside `<...>` directly or extract `last` for its own URL query state. Absence of `Link` means the final page has been reached.

### 6.2 Standard Error Envelope
All OCI and `/_meta/*` error responses use the standard OCI error JSON envelope:
```json
{
  "errors": [
    { "code": "UNAUTHORIZED", "message": "authentication required" }
  ]
}
```
Common status codes:
- `400 Bad Request` (`NAME_INVALID`) — invalid repository name
- `401 Unauthorized` (`UNAUTHORIZED`) — missing/expired/insufficient token (check `WWW-Authenticate` and re-mint via `/token`)
- `403 Forbidden` (`DENIED`) — valid identity, denied by RBAC or push allowlist
- `404 Not Found` (`NAME_UNKNOWN`, `MANIFEST_UNKNOWN`, `BLOB_UNKNOWN`)
- `409 Conflict` (`CONFLICT`) — duplicate user/group/robot, group still referenced, last-admin protection, or GC already running
- `412 Precondition Failed` (`PRECONDITION_FAILED`) — stale `If-Match` revision on `/_admin/*` RBAC mutation
- `429 Too Many Requests` — concurrency or `/token` rate limit exceeded; inspect `Retry-After`
- `503 Service Unavailable` — `/readyz` unhealthy

### 6.3 Safe Caching in `naust-ui`
- **Cache aggressively (immutable):** Manifests fetched by `sha256:...` digest, image config blobs fetched by `sha256:...` digest.
- **Never cache long-term (`no-store`):** `/_meta/whoami`, `/_meta/tags/{*name}`, `/_meta/catalog`, `/_meta/orgs`, `/_meta/repos/{*name}`, `/v2/{name}/referrers/{digest}`, and manifests fetched by mutable tag name.

---

## 7. Quick Reference: UI Screen → API Calls

| UI Screen | Calls Made by `naust-ui` |
|---|---|
| **Login / Session Init** | `GET /token?service=...&scope=registry:catalog:*` → `GET /_meta/whoami` |
| **Org & Repo Explorer + Search** | `GET /_meta/orgs?n=50&q=...` · `GET /_meta/catalog?n=25&org=...&q=...` |
| **Repository Detail & Tag Table** | `GET /_meta/repos/{name}` · `GET /_meta/whoami?repo={name}` · `GET /_meta/tags/{name}?n=25&include_platforms=true` |
| **Tag / Manifest / Layer Inspector** | `GET /v2/{name}/manifests/{digest}` · `GET /v2/{name}/blobs/{config_digest}` · `GET /v2/{name}/referrers/{digest}` |
| **Delete Tag / Manifest** | `GET /token?service=...&scope=repository:{name}:delete` → `DELETE /v2/{name}/tags/reference/{tag}` (or `/manifests/{digest}`) |
| **Admin Ops & GC Dashboard** | `GET /healthz` · `GET /readyz` · `GET /metrics` · `GET /_admin/gc/health` · `POST /_admin/gc/{plan,quarantine,delete}` |
| **User Management** | `GET /token?scope=registry:admin:*` → `GET /_admin/users?n=25&q=...` · `POST /_admin/users` · `PATCH /_admin/users/{name}` · `DELETE /_admin/users/{name}` |
| **Group & Grant Management** | `GET /_admin/groups?n=25&q=...` · `POST /_admin/groups` · `PUT /_admin/groups/{name}` · `DELETE /_admin/groups/{name}[?force=true]` |
| **Robot Management** | `GET /_admin/robots?n=25&q=...` · `POST /_admin/robots` · `PATCH /_admin/robots/{name}` · `DELETE /_admin/robots/{name}` |
| **Project Visibility & Access** | `GET /_admin/access?prefix={prefix}` · `PUT /_admin/access/visibility` |
| **Proxy Caches (List / Create / Edit)** | `GET /_admin/proxy/upstreams?n=25&q=...` · `POST /_admin/proxy/upstreams` · `PATCH /_admin/proxy/upstreams/{id}` · `DELETE /_admin/proxy/upstreams/{id}[?purge_cache=true]` |
| **Test Upstream Connection** | `POST /_admin/proxy/upstreams/test` |
| **Proxy Policy Overrides & Purge** | `GET /_admin/proxy/repos` · `PUT /_admin/proxy/repos` · `POST /_admin/proxy/upstreams/{id}/purge` |
| **Activity / Audit Log (Global & Project)** | `GET /_admin/audit?n=25[&before_id=...][&org=...][&op=...][&repo=...][&actor=...][&q=...][&from=...&to=...]` |
| **Managed Projects & Policies** | `GET /_admin/projects?n=25&q=...` · `POST /_meta/projects` · `PATCH /_admin/projects/{name}` · `DELETE /_admin/projects/{name}` · `GET /_admin/policies` · `PUT /_admin/policies` |

---

## 8. Persistent Activity / Audit Log (`/_admin/audit`)

Enabled via `[audit_log] enabled = true` (check `"audit_log_enabled"` in `GET /_meta/whoami`). When disabled, `/_admin/audit` returns `404 Not Found` (`UNSUPPORTED`) with zero background disk I/O. Bounded by `max_events` (default `100000`), `retention_days` (default `90`), and `max_bytes` (default `67108864` / 64 MiB — prunes oldest entries in 20% increments and runs `redb` compaction when exceeded).

### 8.1 Query Events (`GET /_admin/audit`)
- **Auth:** Admin actor (`scope=registry:admin:*` Bearer token, admin Basic Auth, or `[admin_api]` credentials). Always returns `Cache-Control: no-store`.
- **Query parameters:**
  - `n` (optional `usize`, default `25`, clamped `1..=100`): page size.
  - `before_id` (optional `u64`): reverse-chronological cursor (returns events with `id < before_id`, newest first).
  - `op` (optional `string`): exact operation (`pull`, `push`, `delete_tag`, `delete_manifest`, `admin.*`) or group (`artifact`, `admin`, `delete`).
  - `actor` (optional `string`): case-insensitive substring match on `actor`.
  - `org` (optional `string`): exact match on `org` (for Harbor-style *Project → Logs*).
  - `repo` (optional `string`): segment-aware prefix match (`acme/app` matches `acme/app` and `acme/app/...`, not `acme/app-v2`).
  - `q` (optional `string`, max 256 chars; `400` if exceeded): case-insensitive substring match across `actor`, `repo`, `reference`, `digest`, `operation`, `detail`.
  - `from` / `to` (optional RFC 3339 timestamps; `400` if invalid or `from > to`): inclusive time window.
- **Response (`200 OK`):**
```json
{
  "events": [
    {
      "id": 1042,
      "timestamp": "2026-12-28T18:10:00Z",
      "operation": "pull",
      "category": "artifact",
      "actor": "user:dietmar",
      "org": "acme",
      "repo": "acme/app",
      "reference": "v1.4.2",
      "digest": "sha256:4b227777...",
      "size_bytes": 1624,
      "via_proxy": null,
      "cache_hit": null,
      "source_ip": "192.168.178.235",
      "detail": null
    }
  ]
}
```
- **Pagination header (when older matching events exist):**
  `Link: </_admin/audit?n=25&before_id=1018&org=acme&op=pull>; rel="next"` (preserves all active filter params).
- **Captured operations:**
  - Artifact (`category: "artifact"`): `pull` (`GET` `200 OK` only — excludes `HEAD` and `304`), `push` (`PUT` `201`), `delete_tag`, `delete_manifest`.
  - Admin (`category: "admin"`): `admin.user_{create,update,delete}`, `admin.group_{create,update,delete}`, `admin.robot_{create,update,rotate,delete}`, `admin.visibility_update`, `admin.proxy_{create,update,delete,purge,repos_update}`, `admin.gc_{plan,quarantine,delete}`, `admin.project_{create,update,delete}`, `admin.policy_update`.
- **Prometheus metrics (`/metrics`, when enabled):**
  - `naust_audit_events_recorded_total{operation="..."}`
  - `naust_audit_events_dropped_total`

---

## 9. Managed Projects & Namespace Policies (`/_admin/projects`, `/_meta/projects`, `/_admin/policies`)

Enabled via `[admin_api] project_management_enabled = true` (backed by atomic `/var/lib/naust/projects.managed.toml`, seeded on first boot from existing storage namespaces). When disabled, these endpoints return `404 Not Found` (`UNSUPPORTED`).

### 9.1 Namespace Policies (`GET /_admin/policies`, `PUT /_admin/policies`)
- **Auth:** Admin actor (`authorize_admin_actor`). Supports `ETag` / `If-Match` (`412 Precondition Failed` on stale revision) and `Cache-Control: no-store`.
- **Payload (`200 OK`):**
```json
{
  "revision": 1,
  "policies": {
    "project_creation_policy": "admins_only",
    "project_creation_groups": [],
    "require_explicit_project": false,
    "default_project_visibility": "private",
    "allow_root_level_repos": true,
    "max_projects": 1000,
    "max_projects_per_user": 20
  }
}
```
- `project_creation_policy`: `"admins_only"` | `"groups"` | `"authenticated"` (`"groups"` and `"authenticated"` require `auth_management_enabled = true`).
- `require_explicit_project`: when `true`, pushes to `<project>/<repo>` fail with `404 NAME_UNKNOWN` if `<project>` is not registered (even for `*` admins; unauthenticated pushes still get `401`).
- `allow_root_level_repos`: when `false`, single-segment pushes fail with `400 NAME_INVALID`.

### 9.2 Projects CRUD (`/_admin/projects`, `/_meta/projects`)
| Method & Path | Auth & Body | Response |
|---|---|---|
| `GET /_admin/projects?n=&last=&q=` | Admin-only; paginated (`Link: rel="next"`) | `200 OK` `{ "revision", "projects": [{ "name", "description", "public_pull", "visibility_source", "repo_count", "created_by", "created_at", "updated_at" }] }` |
| `POST /_meta/projects` | Policy-gated (`can_create_project == true`; robots & repo-scoped tokens rejected `403`); `{ "name", "description", "public_pull": true \| false \| null }` | `201 Created` `{ "revision", "project": { ... } }` (`409` on duplicate, existing repos under `<name>/`, proxy `path_prefix` collision, or quota exceeded). Non-admin creators are automatically granted `pull`/`push`/`delete` on `<name>/`. |
| `PATCH /_admin/projects/{name}` | Admin-only, `If-Match`; `{ "description", "public_pull": true \| false \| null }` | `200 OK` `{ "revision", "project": { ... } }` |
| `DELETE /_admin/projects/{name}` | Admin-only, `If-Match` | `204 No Content` (`409` if `repo_count > 0`; clears `<name>` visibility override & exact `<name>/` direct non-admin grants on delete) |

---

## 13. Project Lifecycle & Governance APIs (Tag Immutability, Tag Retention, Storage Quotas)

All three capabilities are opt-in under `[admin_api]` and require `project_management_enabled = true`:

```toml
[admin_api]
project_management_enabled = true
immutability_enabled = true
retention_enabled = true
storage_quotas_enabled = true
```

### 13.1 Capability Discovery (`GET /_meta/whoami`)

Additive boolean fields returned by `GET /_meta/whoami`:
```json
{
  "immutability_enabled": true,
  "retention_enabled": true,
  "storage_quotas_enabled": true
}
```
When disabled, dedicated endpoints return `404 Not Found` (`UNSUPPORTED`).

### 13.2 Pattern Matching Syntax (Shared by Immutability & Retention)
- Default syntax is **glob**: `*` matches any chars within one segment (no `/`), `**` matches across `/`, `?` matches one char.
- Explicit regex syntax uses a **`re:` prefix** (e.g. `re:^release-[0-9]+\.[0-9]+$`), compiled with linear-time Rust `regex` bounded to 64 KiB.
- Limits: max 64 rules per project per feature, max 256 chars per pattern, unique `id` per rule list.

### 13.3 Tag Immutability Rules (`/_admin/projects/{name}/immutability`)

- **Enforcement:**
  - `PUT /v2/{repo}/manifests/{tag}`: brand-new immutable tag succeeds once (`201 Created`); subsequent overwrites are atomically rejected with **`412 Precondition Failed`** (`code: "TAG_IMMUTABLE"`).
  - `DELETE /v2/{repo}/tags/reference/{tag}` and `DELETE /v2/{repo}/manifests/{tag}`: rejected with **`412 Precondition Failed`** (`code: "TAG_IMMUTABLE"`).
  - `DELETE /v2/{repo}/manifests/{digest}`: rejected with **`412 Precondition Failed`** (`code: "TAG_IMMUTABLE"`) if any tag referencing `digest` matches an enabled immutability rule.
- `GET /_admin/projects/{name}/immutability` (`authorize_admin_actor`, `ETag`, `Cache-Control: no-store`):
  ```json
  {
    "revision": 4,
    "project": "acme",
    "rules": [
      {
        "id": "imm-1",
        "enabled": true,
        "repo_pattern": "**",
        "tag_pattern": "v*",
        "exclude_repo_pattern": null,
        "exclude_tag_pattern": "*-rc*"
      }
    ]
  }
  ```
- `PUT /_admin/projects/{name}/immutability` (`If-Match` honored; `412` on stale revision) — replaces rule list atomically. Emits audit event `admin.immutability_update`.

### 13.4 Tag Retention & Auto-Cleanup (`/_admin/projects/{name}/retention`)

- **Semantics:**
  - Tags not matched by any enabled retention rule are retained.
  - Matched tags preserved by any matching rule's keep criteria (`keep_tags`, `keep_last_n`, `keep_days`, `keep_latest_semver` with `allow_prerelease`) are retained; timestamps use backend-neutral `ManifestMeta.last_modified`.
  - Tags protected by an active Tag Immutability rule are **never** deleted (`action: "immutable"`, counted in `skipped_immutable_tags`).
  - Optional 5-field UTC cron `schedule` (e.g. `"0 3 * * *"`), evaluated by a supervised background worker. `last_run` is stored in memory (does **not** bump `projects.managed.toml`'s `revision`).
- `GET /_admin/projects/{name}/retention` (`authorize_admin_actor`, `ETag`, `Cache-Control: no-store`):
  ```json
  {
    "revision": 5,
    "project": "acme",
    "enabled": true,
    "schedule": "0 3 * * *",
    "rules": [
      {
        "id": "ret-1",
        "enabled": true,
        "repo_pattern": "**",
        "tag_pattern": "**",
        "exclude_repo_pattern": null,
        "exclude_tag_pattern": null,
        "keep_last_n": 10,
        "keep_days": 30,
        "keep_tags": ["latest"],
        "keep_latest_semver": 3,
        "allow_prerelease": false
      }
    ],
    "last_run": {
      "run_id": 1,
      "started_at": "2026-12-28T03:00:00Z",
      "finished_at": "2026-12-28T03:00:01Z",
      "dry_run": false,
      "triggered_by": "schedule",
      "scanned_repos": 4,
      "retained_tags": 12,
      "deleted_tags": 5,
      "skipped_immutable_tags": 2,
      "error": null
    }
  }
  ```
- `PUT /_admin/projects/{name}/retention` (`If-Match` honored) — validates cron schedule & rules, saves atomically. Emits `admin.retention_update`.
- `POST /_admin/projects/{name}/retention/run` — body `{ "dry_run": true | false }`. Rejects concurrent runs on the same project with **`409 Conflict`**. Returns `{ "run_id", "dry_run", "scanned_repos", "retained_tags", "deleted_tags", "skipped_immutable_tags", "truncated", "affected_tags": [{ "repo", "tag", "action": "delete" | "retain" | "immutable", "reason" }] }` (`affected_tags` capped at 500). Emits `admin.retention_run` (and `delete_tag` for each removed tag when `dry_run: false`).

### 13.5 Per-Project Storage Quotas

- **Accounting:** `used_bytes` is the sum of unique blob bytes + manifest bytes referenced by all repositories under `<project>/` (deduplicated within the project via backend-neutral storage ports, cached in memory and invalidated on delete / retention / GC delete).
- **Additive DTO fields:**
  - `ManagedProject` (`GET /_admin/projects`, `POST /_meta/projects`, `PATCH /_admin/projects/{name}`): adds `"used_bytes": <u64>` and `"storage_quota_bytes": <u64 | null>`.
  - `PATCH /_admin/projects/{name}`: accepts `"storage_quota_bytes": <u64 | null>` (omit to keep current, `null` for unlimited). Emits `admin.quota_update` when changed.
  - `NamespacePolicies` (`GET/PUT /_admin/policies`): adds `"default_project_storage_quota_bytes": <u64 | null>`.
- **Enforcement on Push:**
  - `POST /v2/{repo}/blobs/uploads/`: fast-fails with **`413 Payload Too Large`** (`code: "QUOTA_EXCEEDED"`) if `used_bytes >= storage_quota_bytes`.
  - `PUT /v2/{repo}/blobs/uploads/{uuid}` & `PUT /v2/{repo}/manifests/{ref}`: rejects with **`413 Payload Too Large`** (`code: "QUOTA_EXCEEDED"`) if `used_bytes + incoming_bytes > storage_quota_bytes` (skipping blobs already owned by the repository).
- **Recalculation:** `POST /_admin/projects/{name}/quota/recalculate` (`authorize_admin_actor`) → `200 OK` `{ "project", "used_bytes", "storage_quota_bytes" }`. Emits `admin.quota_update`.
