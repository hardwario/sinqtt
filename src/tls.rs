//! TLS for the MQTT connection.
//!
//! Configuration validation builds the same TLS configuration as the bridge, so that
//! `--test` finds files that exist but cannot be used.

use crate::config::MqttConfig;
use crate::error::SinqttError;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls_platform_verifier::BuilderVerifierExt;
use std::path::Path;
use std::sync::Arc;

/// Build the TLS configuration from the PEM files, or `None` if TLS is not configured.
///
/// `cafile` or a client certificate turns TLS on. Without `cafile`, the server certificate
/// is checked with the CA certificates of the operating system.
pub(crate) fn client_config(
    config: &MqttConfig,
) -> Result<Option<rustls::ClientConfig>, SinqttError> {
    if !config.uses_tls() {
        return Ok(None);
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| SinqttError::Tls(e.to_string()))?;
    let builder = match &config.cafile {
        Some(cafile) => builder.with_root_certificates(root_certificates(cafile)?),
        None => builder.with_platform_verifier().map_err(|e| {
            SinqttError::Tls(format!("cannot use the system's CA certificates: {e}"))
        })?,
    };

    let client_config = match (&config.certfile, &config.keyfile) {
        (Some(certfile), Some(keyfile)) => {
            let chain = read_certificates(certfile)
                .map_err(|e| file_error("cannot read client certificate from", certfile, &e))?;
            let key = PrivateKeyDer::from_pem_file(keyfile)
                .map_err(|e| file_error("cannot read private key from", keyfile, &e))?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| SinqttError::Tls(format!("invalid client certificate/key: {e}")))?
        }
        _ => builder.with_no_client_auth(),
    };
    Ok(Some(client_config))
}

fn root_certificates(cafile: &Path) -> Result<rustls::RootCertStore, SinqttError> {
    let certificates = read_certificates(cafile)
        .map_err(|e| file_error("cannot read CA certificates from", cafile, &e))?;
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(certificates);
    if added == 0 {
        return Err(SinqttError::Tls(format!(
            "no valid CA certificate found in {}",
            cafile.display()
        )));
    }
    Ok(roots)
}

fn read_certificates(
    path: &Path,
) -> Result<Vec<CertificateDer<'static>>, rustls::pki_types::pem::Error> {
    CertificateDer::pem_file_iter(path)?.collect()
}

fn file_error(what: &str, path: &Path, error: &dyn std::fmt::Display) -> SinqttError {
    SinqttError::Tls(format!("{what} {}: {error}", path.display()))
}
