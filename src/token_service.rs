//! Server-side token issuance service (remediation R4/A1, KI-26; Horizon 3 OIDC
//! federated exchange + live-reloadable AuthConfig): the `/token` handler
//! delegates here instead of orchestrating decision, allowlist, signing,
//! metrics, and events inline.

use crate::app_state::AuthMetrics;
use crate::http_api::auth_token::{
    TokenRejection, parse_scopes, sanitize_token_scopes, service_param_is_valid,
    token_scope_requests_repo_action, wants_push_from_token_scopes,
};
use crate::oidc::OidcJwksCache;
use crate::security;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub enum TokenOutcome {
    Issued { body: serde_json::Value },
    Unauthorized,
    Denied(&'static str),
    NameInvalid,
    Internal,
}

pub struct TokenService {
    auth: Arc<RwLock<Arc<naust_auth::AuthConfig>>>,
    authz: naust_auth::AuthzStore,
    oidc_jwks: Arc<OidcJwksCache>,
    metrics: Arc<AuthMetrics>,
}

impl TokenService {
    pub fn new(auth: Arc<naust_auth::AuthConfig>, metrics: Arc<AuthMetrics>) -> Self {
        Self::new_live(Arc::new(RwLock::new(auth)), Arc::new(OidcJwksCache::new()), metrics)
    }

    pub fn new_live(
        auth: Arc<RwLock<Arc<naust_auth::AuthConfig>>>,
        oidc_jwks: Arc<OidcJwksCache>,
        metrics: Arc<AuthMetrics>,
    ) -> Self {
        let authz = {
            let snap = auth.read().expect("auth config rwlock poisoned");
            naust_auth::AuthzStore::from_config(&snap)
        };
        Self::new_live_with_authz(auth, authz, oidc_jwks, metrics)
    }

    pub fn new_live_with_authz(
        auth: Arc<RwLock<Arc<naust_auth::AuthConfig>>>,
        authz: naust_auth::AuthzStore,
        oidc_jwks: Arc<OidcJwksCache>,
        metrics: Arc<AuthMetrics>,
    ) -> Self {
        Self {
            auth,
            authz,
            oidc_jwks,
            metrics,
        }
    }

    fn auth_snapshot(&self) -> Arc<naust_auth::AuthConfig> {
        self.auth
            .read()
            .expect("auth config rwlock poisoned")
            .clone()
    }

    fn deny(&self, reason: &'static str, detail: &str) {
        self.metrics.inc_token_denied();
        tracing::info!(
            event = "token_denied",
            reason,
            detail,
            "token request denied"
        );
    }

    pub fn issue(
        &self,
        service_param: Option<&str>,
        scopes_raw: &[String],
        basic: Option<(String, String)>,
    ) -> TokenOutcome {
        let auth = self.auth_snapshot();
        if !service_param_is_valid(service_param, &auth.token_service) {
            self.deny("invalid_service", service_param.unwrap_or(""));
            return TokenOutcome::Denied("invalid token service");
        }

        let scopes = scopes_raw
            .iter()
            .flat_map(|s| parse_scopes(s))
            .collect::<Vec<_>>();
        let token_scopes = sanitize_token_scopes(&scopes);

        let authz = self.authz.load();
        let decision = match naust_auth::policy::decide_token_scopes_for_request_with_authz(
            &auth,
            &authz,
            &token_scopes,
            basic,
        ) {
                Ok(d) => d,
                Err(TokenRejection::Unauthorized) => {
                    self.deny("unauthorized", "");
                    return TokenOutcome::Unauthorized;
                }
                Err(TokenRejection::Denied(msg)) => {
                    self.deny("policy", msg);
                    return TokenOutcome::Denied(msg);
                }
            };

        self.finalize_decision(&auth, decision)
    }

    /// Async token issuance supporting both Basic/anonymous auth and stateless
    /// OIDC/JWKS federated JWT exchange (`Authorization: Bearer <oidc-jwt>`).
    pub async fn issue_async(
        &self,
        service_param: Option<&str>,
        scopes_raw: &[String],
        basic: Option<(String, String)>,
        bearer_oidc: Option<&str>,
    ) -> TokenOutcome {
        let auth = self.auth_snapshot();
        if !service_param_is_valid(service_param, &auth.token_service) {
            self.deny("invalid_service", service_param.unwrap_or(""));
            return TokenOutcome::Denied("invalid token service");
        }

        let scopes = scopes_raw
            .iter()
            .flat_map(|s| parse_scopes(s))
            .collect::<Vec<_>>();
        let token_scopes = sanitize_token_scopes(&scopes);

        if let Some(oidc_jwt) = bearer_oidc {
            if !auth.oidc.enabled {
                self.metrics.inc_oidc_token_denied();
                self.deny("oidc_disabled", "");
                return TokenOutcome::Unauthorized;
            }
            let Some(iss) = naust_auth::oidc::extract_unverified_issuer(oidc_jwt) else {
                self.metrics.inc_oidc_token_denied();
                self.deny("oidc_malformed", "");
                return TokenOutcome::Unauthorized;
            };
            let Some(issuer_cfg) = auth.oidc.issuers.iter().find(|i| i.issuer == iss) else {
                self.metrics.inc_oidc_token_denied();
                self.deny("oidc_unknown_issuer", &iss);
                return TokenOutcome::Unauthorized;
            };

            let jwks = match self.oidc_jwks.get_jwks(&issuer_cfg.jwks_uri, false).await {
                Ok(j) => j,
                Err(err) => {
                    self.metrics.inc_oidc_token_denied();
                    tracing::warn!(issuer = %issuer_cfg.name, error = %err, "oidc jwks fetch failed");
                    return TokenOutcome::Unauthorized;
                }
            };

            let verified = match naust_auth::oidc::verify_oidc_jwt(oidc_jwt, issuer_cfg, &jwks) {
                Ok(id) => Ok(id),
                Err(naust_auth::oidc::OidcVerifyError::UnknownKey) => {
                    match self.oidc_jwks.get_jwks(&issuer_cfg.jwks_uri, true).await {
                        Ok(refreshed) => {
                            naust_auth::oidc::verify_oidc_jwt(oidc_jwt, issuer_cfg, &refreshed)
                        }
                        Err(_) => Err(naust_auth::oidc::OidcVerifyError::UnknownKey),
                    }
                }
                Err(other) => Err(other),
            };

            let identity = match verified {
                Ok(id) => id,
                Err(err) => {
                    self.metrics.inc_oidc_token_denied();
                    self.deny("oidc_verify_failed", &err.to_string());
                    return TokenOutcome::Unauthorized;
                }
            };

            let decision = match naust_auth::oidc::decide_token_scopes_for_oidc(
                &auth,
                &token_scopes,
                &identity,
            ) {
                Ok(d) => d,
                Err(TokenRejection::Unauthorized) => {
                    self.metrics.inc_oidc_token_denied();
                    self.deny("oidc_unauthorized", "");
                    return TokenOutcome::Unauthorized;
                }
                Err(TokenRejection::Denied(msg)) => {
                    self.metrics.inc_oidc_token_denied();
                    self.deny("oidc_policy", msg);
                    return TokenOutcome::Denied(msg);
                }
            };

            let outcome = self.finalize_decision(&auth, decision);
            if matches!(outcome, TokenOutcome::Issued { .. }) {
                self.metrics.inc_oidc_token_exchanges();
            }
            return outcome;
        }

        let authz = self.authz.load();
        let decision = match naust_auth::policy::decide_token_scopes_for_request_with_authz(
            &auth,
            &authz,
            &token_scopes,
            basic,
        ) {
                Ok(d) => d,
                Err(TokenRejection::Unauthorized) => {
                    self.deny("unauthorized", "");
                    return TokenOutcome::Unauthorized;
                }
                Err(TokenRejection::Denied(msg)) => {
                    self.deny("policy", msg);
                    return TokenOutcome::Denied(msg);
                }
            };

        self.finalize_decision(&auth, decision)
    }

    fn finalize_decision(
        &self,
        auth: &naust_auth::AuthConfig,
        decision: naust_auth::policy::TokenDecision,
    ) -> TokenOutcome {
        if (wants_push_from_token_scopes(&decision.scopes)
            || decision
                .scopes
                .iter()
                .any(|s| token_scope_requests_repo_action(s, security::RepoAction::Delete)))
            && let Some(allowlist) = auth.push_allow_repos.as_deref()
        {
            for scope in &decision.scopes {
                if scope.typ == "repository" {
                    let Ok(canonical_repo) = crate::registry::CanonicalRepoName::parse(&scope.name)
                    else {
                        return TokenOutcome::NameInvalid;
                    };
                    if !crate::auth::push_repository_allowed(allowlist, &canonical_repo) {
                        self.deny("push_allowlist", &scope.name);
                        return TokenOutcome::Denied("push not allowed for this repository");
                    }
                }
            }
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0))
            .as_secs();
        let exp = now.saturating_add(decision.ttl_secs);

        let signing_key = auth
            .token_signing_keys
            .first()
            .cloned()
            .unwrap_or_else(|| security::TokenSigningKey {
                kid: "default".to_string(),
                key: String::new(),
            });
        let token = match security::issue_bearer_token_with_key(
            &signing_key,
            &auth.token_service,
            decision.subject.as_deref(),
            &decision.scopes,
            now,
            exp,
        ) {
            Ok(t) => t,
            Err(_) => {
                self.metrics.inc_token_internal_error();
                tracing::error!(event = "token_error", "token signing failed");
                return TokenOutcome::Internal;
            }
        };

        let scopes_json: Vec<serde_json::Value> = decision
            .scopes
            .iter()
            .map(|s| {
                serde_json::json!({
                    "type": s.typ,
                    "name": s.name,
                    "actions": s.actions,
                })
            })
            .collect();

        self.metrics.inc_token_issued();
        tracing::info!(
            event = "token_issued",
            subject = ?decision.subject,
            scopes = decision.scopes.len(),
            ttl_secs = decision.ttl_secs,
            "token issued"
        );

        TokenOutcome::Issued {
            body: serde_json::json!({
                "token": token,
                "access_token": token,
                "expires_in": decision.ttl_secs,
                "issued_at": crate::http_api::handlers::format_rfc3339(now),
                "access": scopes_json,
                "scopes": scopes_json,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use jsonwebtoken::jwk::{
        AlgorithmParameters, CommonParameters, Jwk, JwkSet, KeyAlgorithm,
        OctetKeyPairParameters, OctetKeyPairType, PublicKeyUse,
    };
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use naust_auth::oidc::{OidcClaimRule, OidcConfig, OidcIssuerConfig};
    use naust_auth::rbac::{Grant, RbacRepoPattern};
    use std::sync::RwLock;

    fn make_ed25519_test_key(kid: &str) -> (EncodingKey, JwkSet) {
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
        let mut pkcs8 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        pkcs8.extend_from_slice(&rfc_seed);
        let enc = EncodingKey::from_ed_der(&pkcs8);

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
                x: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rfc_pub),
            }),
        };
        (enc, JwkSet { keys: vec![jwk] })
    }

    #[tokio::test]
    async fn oidc_bearer_exchange_mints_scoped_naust_token_and_records_metrics() {
        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.anonymous_pull = false;
        cfg.token_service = "registry.local".to_string();
        cfg.token_signing_keys = vec![security::TokenSigningKey {
            kid: "k1".to_string(),
            key: "super-secret-signing-key-for-test".to_string(),
        }];
        cfg.oidc = OidcConfig {
            enabled: true,
            issuers: vec![OidcIssuerConfig {
                name: "gha".to_string(),
                issuer: "https://token.actions.githubusercontent.com".to_string(),
                jwks_uri: "https://token.actions.githubusercontent.com/.well-known/jwks"
                    .to_string(),
                audiences: vec!["registry.local".to_string()],
                max_ttl_secs: Some(300),
                leeway_secs: 60,
                rules: vec![OidcClaimRule {
                    claim: "repository_owner".to_string(),
                    value: "acme".to_string(),
                    grants: vec![Grant {
                        repo_pattern: RbacRepoPattern::parse("acme/").unwrap(),
                        actions: vec!["pull".to_string(), "push".to_string()],
                    }],
                    allow_catalog: false,
                }],
            }],
        };

        let (enc, jwks) = make_ed25519_test_key("gha-key-1");
        let jwks_cache = Arc::new(OidcJwksCache::new());
        jwks_cache
            .insert_for_test(
                "https://token.actions.githubusercontent.com/.well-known/jwks",
                jwks,
            )
            .await;

        let auth = Arc::new(naust_auth::AuthConfig::from(&cfg));
        let auth_live = Arc::new(RwLock::new(auth));
        let metrics = Arc::new(AuthMetrics::default());
        let svc = TokenService::new_live(auth_live, jwks_cache, metrics.clone());

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("gha-key-1".to_string());
        let claims = serde_json::json!({
            "iss": "https://token.actions.githubusercontent.com",
            "sub": "repo:acme/app:ref:refs/heads/main",
            "aud": "registry.local",
            "exp": now + 600,
            "repository_owner": "acme",
        });
        let oidc_jwt = encode(&header, &claims, &enc).unwrap();

        let outcome = svc
            .issue_async(
                Some("registry.local"),
                &["repository:acme/app:pull,push".to_string()],
                None,
                Some(&oidc_jwt),
            )
            .await;

        let body = match outcome {
            TokenOutcome::Issued { body } => body,
            _ => panic!("expected Issued outcome from OIDC bearer exchange"),
        };
        let minted = body["token"].as_str().expect("minted token");
        let verified = security::verify_bearer_token_bound_with_keys(
            &cfg.token_signing_keys,
            minted,
            "registry.local",
            cfg.token_ttl_secs,
        )
        .expect("minted token must verify");
        assert!(security::token_allows_repo_action(
            &verified,
            "acme/app",
            security::RepoAction::Push
        ));
        assert!(!security::token_allows_repo_action(
            &verified,
            "other/app",
            security::RepoAction::Pull
        ));
        assert_eq!(body["expires_in"].as_u64(), Some(300));
        assert_eq!(metrics.oidc_token_exchanges_total(), 1);
        assert_eq!(metrics.oidc_token_denied_total(), 0);

        // Requesting an unauthorized repo via OIDC must be denied and increment oidc_token_denied_total
        let denied = svc
            .issue_async(
                Some("registry.local"),
                &["repository:other/app:push".to_string()],
                None,
                Some(&oidc_jwt),
            )
            .await;
        assert!(matches!(denied, TokenOutcome::Denied(_)));
        assert_eq!(metrics.oidc_token_denied_total(), 1);
    }
}
