//! Gedeeld MQTT-TLS-transport voor de Zigbee2MQTT-adapter en de MQTT-export.
//!
//! `rumqttc`'s `TlsConfiguration::default()` paniekt wanneer de
//! systeemcertificaatstore niet geladen kan worden. Deze helper bouwt de
//! rustls-configuratie zelf, met de systeemcertificaten en een Mozilla-roots-
//! fallback. `tls_insecure` volgt paho's `tls_insecure_set(True)`: de
//! handtekening van de server wordt nog gecontroleerd, maar de certificaatketen
//! en hostnaam niet.

use rumqttc::{TlsConfiguration, Transport};
use std::sync::Arc;

#[derive(Debug)]
struct NoCertificateVerification;

impl rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerifier
    for NoCertificateVerification
{
    fn verify_server_cert(
        &self,
        _end_entity: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>],
        _server_name: &rumqttc::tokio_rustls::rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rumqttc::tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerified,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        Ok(rumqttc::tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        dss: &rumqttc::tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
        rumqttc::tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rumqttc::tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        dss: &rumqttc::tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        rumqttc::tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        rumqttc::tokio_rustls::rustls::Error,
    > {
        let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
        rumqttc::tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rumqttc::tokio_rustls::rustls::SignatureScheme> {
        rumqttc::tokio_rustls::rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Bouw een rustls-transport voor MQTT (TLS aan).
pub fn tls_transport(insecure: bool) -> Result<Transport, String> {
    let provider = rumqttc::tokio_rustls::rustls::crypto::ring::default_provider();
    let builder =
        rumqttc::tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?;
    if !insecure {
        let config = builder
            .with_root_certificates(tls_root_store())
            .with_no_client_auth();
        return Ok(Transport::Tls(TlsConfiguration::Rustls(Arc::new(config))));
    }
    let config = builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
        .with_no_client_auth();
    Ok(Transport::Tls(TlsConfiguration::Rustls(Arc::new(config))))
}

fn tls_root_store() -> rumqttc::tokio_rustls::rustls::RootCertStore {
    let mut roots = rumqttc::tokio_rustls::rustls::RootCertStore::empty();
    match rustls_native_certs::load_native_certs() {
        Ok(certs) => {
            for cert in certs {
                let _ = roots.add(cert);
            }
        }
        Err(error) => {
            tracing::warn!(
                "MQTT: systeemcertificaten konden niet geladen worden ({error}); Mozilla-roots worden gebruikt"
            );
        }
    }
    if roots.is_empty() {
        roots.roots = webpki_roots::TLS_SERVER_ROOTS.to_vec();
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_rustls_transport_for_validating_and_insecure_modes() {
        for insecure in [false, true] {
            let transport = tls_transport(insecure).expect("TLS-transport");
            assert!(matches!(
                transport,
                Transport::Tls(TlsConfiguration::Rustls(_))
            ));
        }
    }
}
