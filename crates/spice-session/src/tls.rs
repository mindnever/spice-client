//! rustls client configuration with SPICE's certificate-verification modes:
//! host name (default), certificate subject (`host-subject`), or none.

use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::{Error, Result, TlsOptions};

pub(crate) fn client_config(opts: &TlsOptions) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let algorithms = provider.signature_verification_algorithms;

    let verifier: Arc<dyn ServerCertVerifier> = if opts.insecure {
        Arc::new(NoVerification { algorithms })
    } else {
        let pem = opts.ca_pem.as_deref().ok_or_else(|| {
            Error::Config("TLS needs a CA certificate (ca= in .vv file or --ca-file), or --insecure".into())
        })?;
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            let cert = cert.map_err(|e| Error::Config(format!("invalid CA certificate: {e}")))?;
            roots.add(cert).map_err(|e| Error::Config(format!("unusable CA certificate: {e}")))?;
        }
        if roots.is_empty() {
            return Err(Error::Config("CA file contains no certificate".into()));
        }
        let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| Error::Tls(e.to_string()))?;
        Arc::new(SpiceVerifier { webpki, host_subject: opts.host_subject.as_deref().map(parse_subject) })
    };

    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Chain verification against the configured CA, plus either host-name or
/// subject matching.
#[derive(Debug)]
struct SpiceVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    host_subject: Option<Vec<(String, String)>>,
}

impl ServerCertVerifier for SpiceVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let result = self.webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        let Some(expected) = &self.host_subject else { return result };
        match result {
            Ok(_)
            | Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => {}
            Err(e) => return Err(e),
        }
        let (_, cert) = x509_parser::parse_x509_certificate(end_entity)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let actual = parse_subject(&cert.subject().to_string());
        if same_subject(&actual, expected) {
            Ok(ServerCertVerified::assertion())
        } else {
            tracing::error!(subject = %cert.subject(), "certificate subject does not match host-subject");
            Err(rustls::Error::InvalidCertificate(CertificateError::NotValidForName))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

/// Accepts any certificate but still checks handshake signatures.
#[derive(Debug)]
struct NoVerification {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Splits `"C=IL, O=Red Hat, CN=host"` into `(KEY, value)` pairs.
fn parse_subject(s: &str) -> Vec<(String, String)> {
    s.split([',', '+'])
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((k.trim().to_ascii_uppercase(), v.trim().to_owned()))
        })
        .collect()
}

fn same_subject(a: &[(String, String)], b: &[(String, String)]) -> bool {
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    a.sort();
    b.sort();
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_matching_ignores_order_and_spacing() {
        let a = parse_subject("C=IL, L=Raanana, O=Red Hat, CN=my server");
        let b = parse_subject("CN=my server,O=Red Hat,  L=Raanana,c=IL");
        assert!(same_subject(&a, &b));
        assert!(!same_subject(&a, &parse_subject("C=IL, CN=other")));
    }

    #[test]
    fn tls_requires_ca_unless_insecure() {
        assert!(client_config(&TlsOptions::default()).is_err());
        assert!(client_config(&TlsOptions { insecure: true, ..Default::default() }).is_ok());
    }
}
