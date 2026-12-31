use crate::{AppState, http_api::errors, http_api::handlers::registry_headers, security};
use axum::{
    body::Body,
    extract::{RawQuery, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use headers::{Authorization, HeaderMapExt, authorization::Basic};
use url::form_urlencoded;

/// Maximum accepted body size for `POST /token` (`application/x-www-form-urlencoded`).
const MAX_TOKEN_FORM_BODY_BYTES: usize = 64 * 1024;

pub use naust_auth::policy::{
    TokenDecision, TokenRejection, parse_scopes, sanitize_token_scopes, service_param_is_valid,
    token_scope_requests_repo_action, wants_push_from_token_scopes,
};

pub fn wants_auth_from_token_scopes(
    cfg: &crate::config::Config,
    token_scopes: &[security::TokenScope],
) -> bool {
    naust_auth::policy::wants_auth_from_token_scopes(&cfg.into(), token_scopes)
}

pub fn decide_token_scopes_for_request(
    cfg: &crate::config::Config,
    token_scopes: &[security::TokenScope],
    basic: Option<(String, String)>,
) -> Result<TokenDecision, TokenRejection> {
    naust_auth::policy::decide_token_scopes_for_request(&cfg.into(), token_scopes, basic)
}

pub fn token_unauthorized() -> Response {
    let mut resp = errors::unauthorized("authentication required");
    let basic = "Basic realm=\"registry\"";
    if let Ok(v) = http::HeaderValue::from_str(basic) {
        resp.headers_mut().insert(http::header::WWW_AUTHENTICATE, v);
    }
    resp
}

pub fn issue_token(
    state: &AppState,
    subject: Option<&str>,
    scopes: &[security::TokenScope],
    iat: u64,
    exp: u64,
) -> Result<String, security::TokenError> {
    let auth = state.auth_snapshot();
    let signing_key = auth
        .token_signing_keys
        .first()
        .ok_or(security::TokenError::InvalidSigningKey)?;

    security::issue_bearer_token_with_key(
        signing_key,
        &auth.token_service,
        subject,
        scopes,
        iat,
        exp,
    )
}

pub async fn token(
    State(state): State<AppState>,
    method: Method,
    raw_query: RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Parse (transport concern) …
    let mut service_param: Option<String> = None;
    let mut scopes_raw: Vec<String> = Vec::new();
    let mut grant_type: Option<String> = None;
    let mut form_username: Option<String> = None;
    let mut form_password: Option<String> = None;

    let raw = raw_query.0.unwrap_or_default();
    for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
        if k == "service" {
            service_param = Some(v.into_owned());
        } else if k == "scope" {
            scopes_raw.push(v.into_owned());
        }
    }

    // Docker Distribution OAuth2 token spec (`POST /token` with
    // `application/x-www-form-urlencoded` body, used by containerd / Helm / ORAS):
    // reads `service`, `scope`, `grant_type`, `username`, and `password` from the
    // request body when present.
    if method == Method::POST {
        let bytes = match axum::body::to_bytes(body, MAX_TOKEN_FORM_BODY_BYTES).await {
            Ok(b) => b,
            Err(_) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    registry_headers(),
                    Body::empty(),
                )
                    .into_response();
            }
        };
        if !bytes.is_empty() {
            for (k, v) in form_urlencoded::parse(&bytes) {
                match k.as_ref() {
                    "service" => service_param = Some(v.into_owned()),
                    "scope" => scopes_raw.push(v.into_owned()),
                    "grant_type" => grant_type = Some(v.into_owned()),
                    "username" => form_username = Some(v.into_owned()),
                    "password" => form_password = Some(v.into_owned()),
                    _ => {}
                }
            }
        }
    }

    // Reject unsupported OAuth2 grant types (e.g. `refresh_token`) instead of
    // falling through to an anonymous zero-scope token.
    if let Some(gt) = grant_type.as_deref()
        && !gt.eq_ignore_ascii_case("password")
    {
        return token_unauthorized();
    }

    let mut basic = headers
        .typed_get::<Authorization<Basic>>()
        .map(|Authorization(b)| (b.username().to_string(), b.password().to_string()));
    if basic.is_none()
        && let Some(u) = form_username
    {
        basic = Some((u, form_password.unwrap_or_default()));
    }

    // `grant_type=password` MUST supply credentials (Basic header or form fields).
    if grant_type
        .as_deref()
        .is_some_and(|gt| gt.eq_ignore_ascii_case("password"))
        && basic.is_none()
    {
        return token_unauthorized();
    }

    let bearer_oidc = crate::auth::bearer_token_from_headers(&headers);

    // … delegate (R4/KI-26 + Horizon 3 OIDC exchange: issuance lives in TokenService) …
    let outcome = state
        .token_svc
        .issue_async(service_param.as_deref(), &scopes_raw, basic, bearer_oidc)
        .await;

    // … format.
    match outcome {
        crate::token_service::TokenOutcome::Issued { body } => {
            let bytes = match serde_json::to_vec(&body) {
                Ok(b) => b,
                Err(_) => return errors::internal_error().into_response(),
            };
            let mut resp_headers = registry_headers();
            resp_headers.insert("Content-Type", "application/json".parse().unwrap());
            resp_headers.insert("Content-Length", bytes.len().to_string().parse().unwrap());
            (StatusCode::OK, resp_headers, Body::from(bytes)).into_response()
        }
        crate::token_service::TokenOutcome::Unauthorized => token_unauthorized(),
        crate::token_service::TokenOutcome::Denied(msg) => errors::denied(msg).into_response(),
        crate::token_service::TokenOutcome::NameInvalid => errors::name_invalid(),
        crate::token_service::TokenOutcome::Internal => errors::internal_error().into_response(),
    }
}
