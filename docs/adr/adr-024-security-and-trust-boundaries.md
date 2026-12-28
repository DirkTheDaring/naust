# ADR-024: Consolidated Security and Trust Boundaries

* **Status:** Accepted
* **Date:** 2026-12-28
* **Authors:** Senior Software Architect
* **Scope:** Authoritative security invariants for authentication, token minting/verification, MAC domain separation, private repository matching, catalog visibility, proxy SSRF/egress defense, upstream credential hosts, and secret comparison
* **Supersedes:** [ADR-014](adr-014-auth-and-proxy-trust-boundaries.md), [ADR-015](adr-015-catalog-credential-and-scope-match.md), [ADR-016](adr-016-mac-egress-and-repo-identity.md)

---

## 1. Context

Naust's security trust boundaries were originally established across three incremental patch ADRs (ADR-014, amended by ADR-015, amended by ADR-016). Reading the effective security contract required mentally replaying three overlapping diffs. This ADR consolidates all active security decisions into a single authoritative specification without changing runtime behavior.

---

## 2. Authoritative Security Rules

### 2.1 Token Format, Signing Keys, and MAC Domain Separation
1. **Explicit server signing key required:** Offline CLI commands may generate an ephemeral key to load config, but `serve` and `check-config` refuse ephemeral keys unless `token.allow_ephemeral_signing_key` is explicitly enabled (`best_practice` profile fails at load time with no fallback).
2. **Three-part bearer tokens only:** Bearer verification accepts only three-part tokens whose HMAC covers `header.payload`. Two-part `payload.sig` tokens return `InvalidFormat`; payload-only signatures return `InvalidSignature`.
3. **Separate MAC domain for upload state:** Upload-state tokens are keyed with `HMAC-SHA256(token_signing_key, "naust.upload-state.v1")`, never the raw token signing key, and never fall back to a static key. A token from one domain cannot verify in the other.
4. **Constant-time secret comparison:** Configured admin and push secrets compare in constant time via `subtle`. User and robot credentials use Argon2id (with dummy sentinel hash timing defense in `naust-auth`).

### 2.2 Repository Identity, Private Names, and Exact Scopes
1. **Exact repository scope matching:** `matches_repo_name` is exact equality of trimmed repository names — it does **not** strip `library/`. Scope `*` and `…/*` authorize nothing at verification time. Upload-state repository binding uses the same exact-equality rule.
2. **Wildcards belong on RBAC grants, not minted tokens:** Namespace wildcards (`team/*`) are evaluated during RBAC grant matching at token mint time; minted tokens carry only canonical, exact repository names.
3. **Private-name boundary matching:** `is_repo_private` strips at most one leading `library/` and matches prefixes strictly on a `/` path boundary (prefix `private` matches `private` and `private/…`, never `private-repo` or `team/private/…`).
4. **Anonymous tokens are exact and public:** Anonymous `/token` requests are refused if any requested scope contains `*` (including `registry:catalog:*` and `registry:*`) or targets a private repository.

### 2.3 Single Catalog Visibility Predicate
Both `/v2/_catalog` (middleware + handler) and `/_meta/*` rely exclusively on `authorize_catalog`:

| `CatalogAccess` | Behavior |
|---|---|
| `Full` | Requires a Bearer token with a **non-empty subject** and `token_allows_catalog_action` (`registry:catalog` or `registry:*` — never `repository:*`), **or** Basic credentials passing the same grant intersection as token minting (including `auth.star_grants_catalog`). Sees all repositories. |
| `PublicOnly` | Anonymous/unprivileged caller when catalog auth is not required. Sees only repositories where `!is_repo_private(name)`; direct `/_meta` read of a hidden name returns `NAME_UNKNOWN`. |
| `Denied` | Returns `401 Unauthorized` with catalog challenge. |

### 2.4 Pull-Through Proxy Egress and Upstream Credentials
1. **Connect-time DNS/IP egress defense:** When `block_private_networks` is enabled, the custom `reqwest` resolver drops blocked addresses at connect time (in addition to pre-connect fast-fail checks):
   - Loopback, RFC1918, link-local, IPv6 unique-local
   - Carrier-grade NAT `100.64.0.0/10`
   - IPv4-mapped / IPv4-compatible IPv6 folded to IPv4
   - Well-known NAT64 `64:ff9b::/96` judged by its embedded IPv4 address (public IPv4 via NAT64 remains allowed; private/CGNAT/loopback IPv4 via NAT64 is blocked).
2. **Strict split between content hosts and credential hosts:**
   - **Content hosts** (`allowed_upstream_hosts`, or the upstream host if empty) govern blob/manifest fetches and redirects.
   - **Credential hosts** (upstream host + explicit `proxy.safety.token_realm_hosts`) govern which token-realm hosts may receive `upstream_username` / `upstream_password`. Last-two-label DNS inference is prohibited; CDNs in `allowed_upstream_hosts` never receive upstream Basic credentials.
3. **Safe redirect default:** `redirect_policy` defaults to `same_host` (`any_public` is opt-in for registries backed by separate blob CDNs). Cross-host redirects drop `Authorization`.

---

## 3. Consequences

* Engineers and auditors have a single source of truth for Naust's security invariants instead of reconciling ADR-014, ADR-015, and ADR-016.
* ADR-014, ADR-015, and ADR-016 remain preserved in git history as `Superseded by ADR-024` for historical rationale and audit trail.
