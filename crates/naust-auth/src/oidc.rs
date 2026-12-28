//! Stateless OIDC / JWKS federated token verification (Horizon 3).
//!
//! Pure CPU-bound cryptographic and policy evaluation: zero HTTP, zero FS, zero
//! external user database. The server binary fetches and caches JWKS documents
//! and passes them into [`verify_oidc_jwt`].
//!
//! Security invariants:
//! - Only asymmetric JWT algorithms (`RS256`, `RS384`, `RS512`, `ES256`,
//!   `ES384`, `EdDSA`) are accepted; `HS*` and `none` are unconditionally
//!   rejected to prevent algorithm-confusion attacks.
//! - Every verified token must match the configured `iss`, intersect
//!   `audiences`, be unexpired (`exp`), not before `nbf`, carry a non-empty
//!   `sub`, and match at least one configured [`OidcClaimRule`].
//! - Minted registry scopes pass through the exact same RBAC intersection
//!   (`grant_scopes_by_prefix_with_options`) as users and robots.

use base64::Engine as _;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde_json::Value;

use crate::policy::{AuthConfig, TokenDecision, TokenRejection};
use crate::rbac::{Grant, grant_scopes_by_prefix_with_options};
use crate::security::TokenScope;

/// Top-level OIDC federation configuration.
#[derive(Clone, Debug, Default)]
pub struct OidcConfig {
    pub enabled: bool,
    pub issuers: Vec<OidcIssuerConfig>,
}

/// Configuration for a single trusted OIDC issuer (e.g. GitHub Actions, GitLab CI, Keycloak).
#[derive(Clone, Debug)]
pub struct OidcIssuerConfig {
    /// Logical issuer name (used in audit subjects: `oidc:<name>:<sub>`).
    pub name: String,
    /// Exact expected `iss` claim (e.g. `https://token.actions.githubusercontent.com`).
    pub issuer: String,
    /// HTTPS JWKS endpoint URL used by the server to fetch public keys.
    pub jwks_uri: String,
    /// Allowed `aud` claim values (token `aud` must match at least one).
    pub audiences: Vec<String>,
    /// Claim-matching rules that map verified JWT claims to repository RBAC grants.
    pub rules: Vec<OidcClaimRule>,
    /// Optional cap on issued registry bearer token TTL for this issuer.
    pub max_ttl_secs: Option<u64>,
    /// Allowed clock skew in seconds for `exp`/`nbf` validation (default 60).
    pub leeway_secs: u64,
}

/// Maps a verified OIDC claim match to repository RBAC grants.
#[derive(Clone, Debug)]
pub struct OidcClaimRule {
    /// JWT claim name (e.g. `sub`, `repository_owner`, `repository`, `email`).
    pub claim: String,
    /// Exact value, or `prefix/*` for path/prefix matching, or `*` for any non-empty string value.
    pub value: String,
    /// Repository RBAC grants conferred when this rule matches.
    pub grants: Vec<Grant>,
    /// Whether this rule also confers catalog visibility (`registry:catalog:*`).
    pub allow_catalog: bool,
}

/// Verified federated identity produced by [`verify_oidc_jwt`].
#[derive(Clone, Debug)]
pub struct OidcIdentity {
    pub subject: String,
    pub grants: Vec<Grant>,
    pub allow_catalog: bool,
    pub max_ttl_secs: Option<u64>,
}

/// Typed failure reasons from OIDC JWT verification.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OidcVerifyError {
    #[error("malformed oidc jwt")]
    MalformedToken,
    #[error("unsupported or forbidden jwt algorithm")]
    UnsupportedAlgorithm,
    #[error("unknown signing key (kid)")]
    UnknownKey,
    #[error("invalid jwk key material: {0}")]
    InvalidKey(String),
    #[error("invalid jwt signature or claims: {0}")]
    InvalidToken(String),
    #[error("missing or empty subject claim")]
    MissingSubject,
    #[error("no oidc claim rule matched verified token")]
    NoMatchingRule,
}

/// Returns `true` only for allowed asymmetric OIDC algorithms.
/// Explicitly rejects symmetric HMAC (`HS*`) and `none`.
fn is_allowed_asymmetric_alg(alg: Algorithm) -> bool {
    matches!(
        alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
            | Algorithm::EdDSA
    )
}

/// Extracts the unverified `iss` claim from a 3-part JWT solely to select which
/// configured [`OidcIssuerConfig`] and JWKS to verify against.
/// Never trust this value for authorization; [`verify_oidc_jwt`] cryptographically
/// verifies `iss` against the selected issuer config.
pub fn extract_unverified_issuer(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload_bytes).ok()?;
    claims
        .get("iss")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Matches a configured [`OidcClaimRule`] value against a verified JSON claim value.
fn claim_value_matches(pattern: &str, claim_val: &Value) -> bool {
    let matches_str = |candidate: &str| -> bool {
        if candidate.is_empty() {
            return false;
        }
        if pattern == "*" {
            return true;
        }
        if let Some(prefix) = pattern.strip_suffix('*') {
            return candidate.starts_with(prefix);
        }
        candidate == pattern
    };

    match claim_val {
        Value::String(s) => matches_str(s),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .any(matches_str),
        _ => false,
    }
}

/// Cryptographically verifies an OIDC JWT against a configured issuer and its JWKS,
/// then evaluates claim-to-grant rules.
pub fn verify_oidc_jwt(
    token: &str,
    issuer_cfg: &OidcIssuerConfig,
    jwks: &JwkSet,
) -> Result<OidcIdentity, OidcVerifyError> {
    let header = decode_header(token).map_err(|_| OidcVerifyError::MalformedToken)?;
    if !is_allowed_asymmetric_alg(header.alg) {
        return Err(OidcVerifyError::UnsupportedAlgorithm);
    }

    let jwk = if let Some(ref kid) = header.kid {
        jwks.find(kid).ok_or(OidcVerifyError::UnknownKey)?
    } else if jwks.keys.len() == 1 {
        &jwks.keys[0]
    } else {
        return Err(OidcVerifyError::UnknownKey);
    };

    let decoding_key =
        DecodingKey::from_jwk(jwk).map_err(|e| OidcVerifyError::InvalidKey(e.to_string()))?;

    let mut validation = Validation::new(header.alg);
    validation.leeway = issuer_cfg.leeway_secs;
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.set_issuer(&[&issuer_cfg.issuer]);
    if !issuer_cfg.audiences.is_empty() {
        validation.set_audience(&issuer_cfg.audiences);
    } else {
        validation.validate_aud = false;
    }

    let token_data = decode::<serde_json::Map<String, Value>>(token, &decoding_key, &validation)
        .map_err(|e| OidcVerifyError::InvalidToken(e.to_string()))?;

    let claims = token_data.claims;
    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(OidcVerifyError::MissingSubject)?;

    let mut matched_any = false;
    let mut grants: Vec<Grant> = Vec::new();
    let mut allow_catalog = false;

    for rule in &issuer_cfg.rules {
        if let Some(claim_val) = claims.get(&rule.claim)
            && claim_value_matches(&rule.value, claim_val)
        {
            matched_any = true;
            grants.extend(rule.grants.iter().cloned());
            allow_catalog |= rule.allow_catalog;
        }
    }

    if !matched_any {
        return Err(OidcVerifyError::NoMatchingRule);
    }

    Ok(OidcIdentity {
        subject: format!("oidc:{}:{sub}", issuer_cfg.name),
        grants,
        allow_catalog,
        max_ttl_secs: issuer_cfg.max_ttl_secs,
    })
}

/// Intersects requested OCI token scopes with a verified [`OidcIdentity`]'s RBAC grants.
pub fn decide_token_scopes_for_oidc(
    cfg: &AuthConfig,
    token_scopes: &[TokenScope],
    identity: &OidcIdentity,
) -> Result<TokenDecision, TokenRejection> {
    let mut granted = grant_scopes_by_prefix_with_options(
        token_scopes,
        &identity.grants,
        cfg.star_grants_catalog,
    );

    if identity.allow_catalog {
        for req in token_scopes {
            if req.typ == "registry"
                && (req.name == "catalog" || req.name == "*")
                && !granted
                    .iter()
                    .any(|g| g.typ == "registry" && g.name == req.name)
            {
                granted.push(req.clone());
            }
        }
    }

    if !token_scopes.is_empty() && granted.is_empty() {
        return Err(TokenRejection::Denied("insufficient scope"));
    }

    let ttl_secs = identity
        .max_ttl_secs
        .map(|cap| cfg.token_ttl_secs.min(cap))
        .unwrap_or(cfg.token_ttl_secs);

    Ok(TokenDecision {
        subject: Some(identity.subject.clone()),
        scopes: granted,
        ttl_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rbac::RbacRepoPattern;
    use jsonwebtoken::jwk::{
        AlgorithmParameters, CommonParameters, Jwk, KeyAlgorithm, OctetKeyPairParameters,
        OctetKeyPairType, PublicKeyUse,
    };
    use jsonwebtoken::{EncodingKey, Header, encode};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn make_ed25519_keypair(kid: &str) -> (EncodingKey, JwkSet) {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        // Generate an Ed25519 PKCS#8 keypair using aws-lc-rs (already linked via jsonwebtoken).
        // For a self-contained deterministic test vector, use a fixed valid RFC 8032 Ed25519 keypair:
        // PKCS#8 v1 Ed25519 private key (seed = 32 bytes of 0x11)
        let seed = [0x11u8; 32];
        // Build PKCS#8 v1 DER for Ed25519: 30 2e 02 01 00 30 05 06 03 2b 65 70 04 22 04 20 <32-byte seed>
        let mut pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        pkcs8.extend_from_slice(&seed);
        let encoding_key = EncodingKey::from_ed_der(&pkcs8);

        // Derive the corresponding public key via aws_lc_rs through a quick sign/verify?
        // Actually, jsonwebtoken's EdDSA DecodingKey::from_jwk takes base64url(x) (32-byte public key).
        // Let's compute the exact public key for seed [0x11; 32] or use a known RFC 8032 test vector!
        // RFC 8032 §7.1 TEST 1:
        // secret key: 9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60
        // public key: d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a
        let rfc_seed: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];
        let rfc_pub: [u8; 32] = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ];
        let _ = encoding_key;
        let mut rfc_pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        rfc_pkcs8.extend_from_slice(&rfc_seed);
        let enc = EncodingKey::from_ed_der(&rfc_pkcs8);

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: Some(PublicKeyUse::Signature),
                key_operations: None,
                key_algorithm: Some(KeyAlgorithm::EdDSA),
                key_id: Some(kid.to_string()),
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::OctetKeyPair(OctetKeyPairParameters {
                key_type: OctetKeyPairType::OctetKeyPair,
                curve: jsonwebtoken::jwk::EllipticCurve::Ed25519,
                x: URL_SAFE_NO_PAD.encode(rfc_pub),
            }),
        };
        (enc, JwkSet { keys: vec![jwk] })
    }

    fn test_issuer_cfg() -> OidcIssuerConfig {
        OidcIssuerConfig {
            name: "github".to_string(),
            issuer: "https://token.actions.githubusercontent.com".to_string(),
            jwks_uri: "https://token.actions.githubusercontent.com/.well-known/jwks".to_string(),
            audiences: vec!["naust-registry".to_string()],
            rules: vec![OidcClaimRule {
                claim: "repository_owner".to_string(),
                value: "DirkTheDaring".to_string(),
                grants: vec![Grant {
                    repo_pattern: RbacRepoPattern::parse("team/").unwrap(),
                    actions: vec!["pull".to_string(), "push".to_string()],
                }],
                allow_catalog: false,
            }],
            max_ttl_secs: Some(300),
            leeway_secs: 60,
        }
    }

    #[test]
    fn eddsa_oidc_jwt_verifies_and_maps_grants() {
        let (enc, jwks) = make_ed25519_keypair("k1");
        let cfg = test_issuer_cfg();
        let now = now_secs();
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("k1".to_string());
        let claims = serde_json::json!({
            "iss": "https://token.actions.githubusercontent.com",
            "aud": "naust-registry",
            "sub": "repo:DirkTheDaring/naust:ref:refs/heads/main",
            "repository_owner": "DirkTheDaring",
            "iat": now,
            "exp": now + 600
        });
        let jwt = encode(&header, &claims, &enc).unwrap();

        assert_eq!(
            extract_unverified_issuer(&jwt).as_deref(),
            Some("https://token.actions.githubusercontent.com")
        );

        let id = verify_oidc_jwt(&jwt, &cfg, &jwks).expect("valid oidc jwt");
        assert_eq!(
            id.subject,
            "oidc:github:repo:DirkTheDaring/naust:ref:refs/heads/main"
        );
        assert_eq!(id.grants.len(), 1);
        assert_eq!(id.max_ttl_secs, Some(300));
    }

    #[test]
    fn hs256_algorithm_confusion_is_rejected() {
        let (_enc, jwks) = make_ed25519_keypair("k1");
        let cfg = test_issuer_cfg();
        let now = now_secs();
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("k1".to_string());
        let claims = serde_json::json!({
            "iss": "https://token.actions.githubusercontent.com",
            "aud": "naust-registry",
            "sub": "attacker",
            "repository_owner": "DirkTheDaring",
            "exp": now + 600
        });
        let jwt = encode(
            &header,
            &claims,
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        assert_eq!(
            verify_oidc_jwt(&jwt, &cfg, &jwks).unwrap_err(),
            OidcVerifyError::UnsupportedAlgorithm
        );
    }

    #[test]
    fn unmatched_claim_rule_fails_closed() {
        let (enc, jwks) = make_ed25519_keypair("k1");
        let cfg = test_issuer_cfg();
        let now = now_secs();
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("k1".to_string());
        let claims = serde_json::json!({
            "iss": "https://token.actions.githubusercontent.com",
            "aud": "naust-registry",
            "sub": "repo:other/app:ref:refs/heads/main",
            "repository_owner": "other",
            "exp": now + 600
        });
        let jwt = encode(&header, &claims, &enc).unwrap();
        assert_eq!(
            verify_oidc_jwt(&jwt, &cfg, &jwks).unwrap_err(),
            OidcVerifyError::NoMatchingRule
        );
    }

    #[test]
    fn expired_oidc_token_is_rejected() {
        let (enc, jwks) = make_ed25519_keypair("k1");
        let cfg = test_issuer_cfg();
        let now = now_secs();
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("k1".to_string());
        let claims = serde_json::json!({
            "iss": "https://token.actions.githubusercontent.com",
            "aud": "naust-registry",
            "sub": "repo:DirkTheDaring/naust:ref:refs/heads/main",
            "repository_owner": "DirkTheDaring",
            "exp": now.saturating_sub(3600)
        });
        let jwt = encode(&header, &claims, &enc).unwrap();
        assert!(matches!(
            verify_oidc_jwt(&jwt, &cfg, &jwks),
            Err(OidcVerifyError::InvalidToken(_))
        ));
    }
}
