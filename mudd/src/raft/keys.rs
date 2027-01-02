//! TLS from a cluster's secret alone: no certificates to make or renew.
//!
//! The servers of a cluster share one key pair, worked out from the secret.
//! A server shows the public key as it is (RFC 7250), and who calls accepts
//! that key and no other. So whoever lacks the secret can neither pass for a
//! server nor listen in.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::sign::CertifiedKey;
use rustls::version::TLS13;
use rustls::{
    AlertDescription, CertificateError, ClientConfig, DigitallySignedStruct, ServerConfig,
    SignatureScheme,
};
use sha2::{Digest, Sha256};

use super::invitation::ClusterSecret;

/// An Ed25519 private key in PKCS #8 (RFC 8410) is this and its 32 bytes
const PKCS8_ED25519: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// A value for one use, from which neither the secret nor the value for
/// another use can be found
fn derive(secret: &ClusterSecret, purpose: &str) -> [u8; 32] {
    let digest = Sha256::new()
        .chain_update(b"mudcroft cluster ")
        .chain_update(purpose)
        .chain_update(b"\0")
        .chain_update(secret.bytes())
        .finalize();
    std::array::from_fn(|i| digest[i])
}

/// What a caller says to show that it has the secret
pub(super) fn password(secret: &ClusterSecret) -> Vec<u8> {
    derive(secret, "hello").to_vec()
}

fn key_pair(
    secret: &ClusterSecret,
) -> Result<(Arc<CertifiedKey>, CertificateDer<'static>), rustls::Error> {
    let private = [&PKCS8_ED25519[..], &derive(secret, "key")].concat();
    let key = aws_lc_rs::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(private))?;
    let public = key
        .public_key()
        .ok_or_else(|| rustls::Error::General("no public key".to_string()))?;
    // (rustls passes raw public keys as certificates)
    let public = CertificateDer::from(public.as_ref().to_vec());
    Ok((
        Arc::new(CertifiedKey::new(vec![public.clone()], key)),
        public,
    ))
}

/// Both sides' TLS configuration
pub(super) fn tls(secret: &ClusterSecret) -> Result<(ServerConfig, ClientConfig), rustls::Error> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let (pair, public) = key_pair(secret)?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(pair)));
    let client = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ThatKey { public, provider }))
        .with_no_client_auth();
    Ok((server, client))
}

/// What a caller tells a server that shows another key
pub(super) const NOT_THAT_KEY: AlertDescription = AlertDescription::AccessDenied;

/// Accepts one public key
#[derive(Debug)]
struct ThatKey {
    public: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for ThatKey {
    fn verify_server_cert(
        &self,
        shown: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if shown.as_ref() == self.public.as_ref() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".to_string()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let key = SubjectPublicKeyInfoDer::from(cert.as_ref());
        let schemes = &self.provider.signature_verification_algorithms;
        verify_tls13_signature_with_raw_key(message, &key, signature, schemes)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether who has `caller` takes a server with `server` for its own
    async fn accepts(caller: &ClusterSecret, server: &ClusterSecret) -> bool {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls(server).unwrap().0));
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls(caller).unwrap().1));
        let name = ServerName::try_from("any").unwrap();
        let (called, answered) = tokio::join!(connector.connect(name, near), acceptor.accept(far));
        if called.is_err() {
            let told = answered.expect_err("refused").to_string();
            assert!(told.contains(&format!("{NOT_THAT_KEY:?}")), "{told}");
        }
        called.is_ok()
    }

    #[tokio::test]
    async fn test_only_the_same_secret_connects() {
        let (ours, other) = (ClusterSecret::random(), ClusterSecret::random());
        assert!(accepts(&ours, &ours).await);
        assert!(!accepts(&ours, &other).await);
        assert_ne!(password(&ours), password(&other));
        assert_ne!(password(&ours), ours.bytes());
    }
}
