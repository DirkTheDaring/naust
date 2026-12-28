use std::time::Duration;

use crate::config::Config;

#[derive(Debug)]
pub(crate) enum AcmeAttemptError {
    /// Invalid ACME configuration — fatal at startup (exit 2), never retried.
    Config(String),
    /// Provisioning/renewal attempt failed — retried by the TLS manager;
    /// startup falls back to an existing certificate when present.
    Provisioning(String),
}

impl std::fmt::Display for AcmeAttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(m) => write!(f, "acme config: {m}"),
            Self::Provisioning(m) => write!(f, "acme provisioning: {m}"),
        }
    }
}

/// One ACME provisioning/renewal attempt (renews only inside `renewal_window`).
/// Non-exiting: callable at startup AND from the runtime TLS manager (KI-01).
pub(crate) async fn try_acme_renewal(
    acme: &crate::config::AcmeConfig,
) -> Result<(), AcmeAttemptError> {
    use acmecert_core::prefab::{ExecHook, IsponeHttpHook};
    use acmecert_core::types::{AuthorizationHeader, ProxyUrl};

    let proxy = match acme.proxy.as_deref() {
        Some(s) => match s.parse::<ProxyUrl>() {
            Ok(p) => Some(p),
            Err(_) => {
                return Err(AcmeAttemptError::Config(format!(
                    "acme.proxy is not a valid URL: {s}"
                )));
            }
        },
        None => None,
    };
    let _ = &proxy;

    let propagation_check = acmecert_core::api::PropagationCheck::from_flags(
        acme.propagation_check_disabled,
        acme.propagation_check_strict,
    );

    let req = acmecert_core::simple::PemDirRequest::new(
        acme.email.clone(),
        acme.names.clone(),
        acme.output_dir.clone(),
    );
    let opts = acmecert_core::simple::PemDirOptions {
        allow_first_wildcard: acme.allow_first_wildcard,
        proxy: acme.proxy.clone(),
        propagation_check,
        renewal_window: Duration::from_secs(acme.renewal_window_secs.max(1)),
    };

    match &acme.provider {
        crate::config::AcmeProvider::Ispone {
            base_url,
            authorization,
        } => {
            let authorization = AuthorizationHeader::from_token_or_header_value(authorization)
                .map_err(|e| {
                    AcmeAttemptError::Config(format!("acme.ispone.authorization is invalid: {e}"))
                })?;
            let hook = IsponeHttpHook::new(base_url.clone(), authorization, proxy, acme.debug)
                .map_err(|e| {
                    AcmeAttemptError::Config(format!(
                        "failed to initialize ispone hook (base_url {base_url}): {e}"
                    ))
                })?;
            acmecert_core::simple::generate_pem_dir(req, opts, &hook)
                .await
                .map(|_provisioned| ())
                .map_err(|e| AcmeAttemptError::Provisioning(format!("{e:?}")))
        }
        crate::config::AcmeProvider::ExecPath { exec_path } => {
            let hook = ExecHook {
                path: exec_path.clone(),
                debug: acme.debug,
            };
            acmecert_core::simple::generate_pem_dir(req, opts, &hook)
                .await
                .map(|_provisioned| ())
                .map_err(|e| AcmeAttemptError::Provisioning(format!("{e:?}")))
        }
    }
}

pub(super) async fn maybe_generate_tls_certs(cfg: &Config) {
    let Some(acme) = cfg.tls_acme.as_ref() else {
        return;
    };

    tracing::info!(
        output_dir = %acme.output_dir.display(),
        names = ?acme.names,
        provider = %match &acme.provider {
            crate::config::AcmeProvider::Ispone { .. } => "ispone",
            crate::config::AcmeProvider::ExecPath { .. } => "exec_path",
        },
        "acme: ensuring TLS certificate"
    );

    match try_acme_renewal(acme).await {
        Ok(()) => tracing::info!("acme: TLS certificate ready"),
        Err(AcmeAttemptError::Config(msg)) => {
            tracing::error!(
                error = %msg,
                output_dir = %acme.output_dir.display(),
                names = ?acme.names,
                "acme configuration is invalid"
            );
            std::process::exit(2);
        }
        Err(AcmeAttemptError::Provisioning(msg)) => {
            let cert_path = acme.output_dir.join("cert.pem");
            let key_path = acme.output_dir.join("key.pem");
            if cert_path.exists() && key_path.exists() {
                tracing::warn!(
                    error = %msg,
                    cert_path = %cert_path.display(),
                    key_path = %key_path.display(),
                    "acme: provisioning failed; using existing certificate"
                );
            } else {
                tracing::error!(
                    error = %msg,
                    cert_path = %cert_path.display(),
                    key_path = %key_path.display(),
                    output_dir = %acme.output_dir.display(),
                    names = ?acme.names,
                    "acme: provisioning failed and no existing certificate is present"
                );
                std::process::exit(1);
            }
        }
    }
}

