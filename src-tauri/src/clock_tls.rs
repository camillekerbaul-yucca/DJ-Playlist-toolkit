//! HTTPS that still works on a machine whose clock is wrong.
//!
//! A clock set in the past (or future) makes every certificate look "not valid
//! yet" (or "expired"). Only for those two errors, the certificate is checked
//! again at a date inside its own validity window: the chain still has to lead
//! to a trusted root, the signatures and the host name still have to match.
//! Nothing else is relaxed.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};

const UNKNOWN: u8 = 0;
const OK: u8 = 1;
const SKEWED: u8 = 2;

/// What the TLS handshakes so far said about this machine's clock.
static CLOCK: AtomicU8 = AtomicU8::new(UNKNOWN);

pub fn clock_state_known() -> bool {
    CLOCK.load(Ordering::Relaxed) != UNKNOWN
}

pub fn clock_skewed() -> bool {
    CLOCK.load(Ordering::Relaxed) == SKEWED
}

#[derive(Debug)]
struct ClockTolerant(Arc<WebPkiServerVerifier>);

/// A date inside the certificate's validity, when the error is only about time.
fn date_inside(err: &Error) -> Option<UnixTime> {
    const HOUR: u64 = 3600;
    match err {
        Error::InvalidCertificate(CertificateError::NotValidYetContext { not_before, .. }) => {
            Some(UnixTime::since_unix_epoch(std::time::Duration::from_secs(not_before.as_secs() + HOUR)))
        }
        Error::InvalidCertificate(CertificateError::ExpiredContext { not_after, .. }) => {
            Some(UnixTime::since_unix_epoch(std::time::Duration::from_secs(not_after.as_secs().saturating_sub(HOUR))))
        }
        _ => None,
    }
}

impl ServerCertVerifier for ClockTolerant {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let mut result = self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        if result.is_ok() {
            let _ = CLOCK.compare_exchange(UNKNOWN, OK, Ordering::Relaxed, Ordering::Relaxed);
            return result;
        }
        // The leaf and then an intermediate may each be off: a few tries at most.
        for _ in 0..3 {
            let Some(at) = result.as_ref().err().and_then(date_inside) else { break };
            result = self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, at);
            if result.is_ok() {
                CLOCK.store(SKEWED, Ordering::Relaxed);
                break;
            }
        }
        result
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

pub fn client_config() -> Result<ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|e| e.to_string())?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ClockTolerant(inner)))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_time_errors_get_a_second_chance() {
        let t = |s| UnixTime::since_unix_epoch(std::time::Duration::from_secs(s));
        let early = Error::InvalidCertificate(CertificateError::NotValidYetContext { time: t(100), not_before: t(10_000) });
        assert_eq!(date_inside(&early).unwrap().as_secs(), 13_600);
        let late = Error::InvalidCertificate(CertificateError::ExpiredContext { time: t(90_000), not_after: t(50_000) });
        assert_eq!(date_inside(&late).unwrap().as_secs(), 46_400);
        assert!(date_inside(&Error::InvalidCertificate(CertificateError::UnknownIssuer)).is_none());
        assert!(date_inside(&Error::InvalidCertificate(CertificateError::NotValidForName)).is_none());
        assert!(date_inside(&Error::InvalidCertificate(CertificateError::BadSignature)).is_none());
    }
}
