use rustls::pki_types::pem::PemObject;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use rcgen::generate_simple_self_signed;
use rustls::DigitallySignedStruct;
use rustls::RootCertStore;
use rustls::SignatureScheme;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;

use crate::error::{Error, Result};

pub(crate) const ALPN_PROTOCOL: &[u8] = b"muxtls/1";

/// Client-side TLS configuration wrapper.
#[derive(Clone)]
pub struct ClientConfig {
    pub(crate) inner: Arc<rustls::ClientConfig>,
}

/// Server-side TLS configuration wrapper.
#[derive(Clone)]
pub struct ServerConfig {
    pub(crate) inner: Arc<rustls::ServerConfig>,
}

impl ClientConfig {
    /// Uses explicit rustls settings and requires the sole configured ALPN on every connection.
    /// The caller is responsible for certificate verification and session policy.
    /// Early data must be disabled. The stream protocol has no replay policy.
    pub fn from_rustls(config: rustls::ClientConfig) -> Result<Self> {
        if config.enable_early_data {
            return Err(Error::Config("TLS early data must be disabled".into()));
        }
        if !matches!(config.alpn_protocols.as_slice(), [p] if (1..=255).contains(&p.len())) {
            return Err(Error::Config("exactly one valid ALPN is required".into()));
        }
        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Builds a client config from native platform root certificates.
    pub fn with_native_roots() -> Result<Self> {
        let roots = native_roots()?;
        let mut config = client_builder()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Builds a client config using platform certificate verification.
    #[cfg(feature = "platform-verifier")]
    pub fn with_platform_verifier() -> Result<Self> {
        let builder = client_builder()?;
        let verifier = rustls_platform_verifier::Verifier::new(builder.crypto_provider().clone())?;
        let mut config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Builds a client config using platform verification and a client certificate.
    #[cfg(feature = "platform-verifier")]
    pub fn with_platform_verifier_and_client_auth(
        client_certs: Vec<CertificateDer<'static>>,
        client_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        if client_certs.is_empty() {
            return Err(Error::Config(
                "at least one client certificate is required".to_owned(),
            ));
        }
        let builder = client_builder()?;
        let verifier = rustls_platform_verifier::Verifier::new(builder.crypto_provider().clone())?;
        let mut config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(client_certs, client_key)
            .map_err(|e| Error::Config(e.to_string()))?;
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Builds an insecure testing-only client config that skips certificate verification.
    pub fn dangerous_insecure_no_verify_for_testing() -> Self {
        let builder =
            client_builder().expect("the configured crypto provider must support TLS 1.3");
        let algorithms = builder.crypto_provider().signature_verification_algorithms;
        let mut config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureNoVerify(algorithms)))
            .with_no_client_auth();
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Self {
            inner: Arc::new(config),
        }
    }

    /// Creates a client config that trusts one or more custom root certificates.
    pub fn with_custom_roots(certs: Vec<CertificateDer<'static>>) -> Result<Self> {
        let roots = root_store(certs, "custom root")?;
        let mut config = client_builder()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Builds a client config from native roots and a client certificate.
    ///
    /// The certificate is sent only when the server requests client
    /// authentication.
    pub fn with_native_roots_and_client_auth(
        client_certs: Vec<CertificateDer<'static>>,
        client_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        Self::with_roots_and_client_auth(native_roots()?, client_certs, client_key)
    }

    /// Builds a client config from custom roots and a client certificate.
    pub fn with_custom_roots_and_client_auth(
        roots: Vec<CertificateDer<'static>>,
        client_certs: Vec<CertificateDer<'static>>,
        client_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        Self::with_roots_and_client_auth(
            root_store(roots, "custom root")?,
            client_certs,
            client_key,
        )
    }

    fn with_roots_and_client_auth(
        roots: RootCertStore,
        client_certs: Vec<CertificateDer<'static>>,
        client_key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        if client_certs.is_empty() {
            return Err(Error::Config(
                "at least one client certificate is required".to_owned(),
            ));
        }
        let mut config = client_builder()?
            .with_root_certificates(roots)
            .with_client_auth_cert(client_certs, client_key)
            .map_err(|e| Error::Config(e.to_string()))?;
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    pub(crate) fn server_name(server_name: &str) -> Result<ServerName<'static>> {
        ServerName::try_from(server_name.to_owned())
            .map_err(|_| Error::InvalidDnsName(server_name.to_owned()))
    }
}

impl ServerConfig {
    /// Uses explicit rustls settings and requires the sole configured ALPN on every connection.
    /// The caller is responsible for certificate verification and session policy.
    /// Early data must be disabled. The stream protocol has no replay policy.
    pub fn from_rustls(config: rustls::ServerConfig) -> Result<Self> {
        if config.max_early_data_size != 0 {
            return Err(Error::Config("TLS early data must be disabled".into()));
        }
        if !matches!(config.alpn_protocols.as_slice(), [p] if (1..=255).contains(&p.len())) {
            return Err(Error::Config("exactly one valid ALPN is required".into()));
        }
        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Loads a server certificate chain and private key from PEM files.
    pub fn from_pem_files(cert_path: impl AsRef<Path>, key_path: impl AsRef<Path>) -> Result<Self> {
        let mut cert_reader = BufReader::new(File::open(cert_path)?);
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_reader_iter(&mut cert_reader)
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::Config(e.to_string()))?;

        if certs.is_empty() {
            return Err(Error::Config(
                "no certificates found in PEM file".to_owned(),
            ));
        }

        let mut key_reader = BufReader::new(File::open(key_path)?);
        let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_reader(&mut key_reader)
            .map_err(|e| Error::Config(e.to_string()))?;

        Self::from_der(certs, key)
    }

    /// Creates a server config from DER certificates and private key.
    pub fn from_der(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<Self> {
        if certs.is_empty() {
            return Err(Error::Config(
                "at least one server certificate is required".to_owned(),
            ));
        }
        let mut config = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| Error::Config(e.to_string()))?;
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Creates a server config that requires a trusted client certificate.
    pub fn from_der_with_client_auth(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        client_roots: Vec<CertificateDer<'static>>,
    ) -> Result<Self> {
        if certs.is_empty() {
            return Err(Error::Config(
                "at least one server certificate is required".to_owned(),
            ));
        }
        let client_roots = Arc::new(root_store(client_roots, "client root")?);
        let builder = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?;
        let verifier = WebPkiClientVerifier::builder_with_provider(
            client_roots,
            builder.crypto_provider().clone(),
        )
        .build()
        .map_err(|e| Error::Config(e.to_string()))?;
        let mut config = builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .map_err(|e| Error::Config(e.to_string()))?;
        config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

        Ok(Self {
            inner: Arc::new(config),
        })
    }

    /// Generates a self-signed certificate for local development or tests.
    pub fn self_signed_for_localhost() -> Result<(Self, CertificateDer<'static>)> {
        let cert =
            generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .map_err(|e| Error::Config(e.to_string()))?;

        let cert_der: CertificateDer<'static> = cert.cert.der().clone();
        let key_der = PrivateKeyDer::try_from(cert.signing_key.serialize_der())
            .map_err(|e| Error::Config(e.to_string()))?;

        let cfg = Self::from_der(vec![cert_der.clone()], key_der)?;
        Ok((cfg, cert_der))
    }
}

fn ring_provider() -> Arc<CryptoProvider> {
    static RING: std::sync::OnceLock<Arc<CryptoProvider>> = std::sync::OnceLock::new();
    // Keep the existing ring backend as the fallback for applications without a provider.
    #[allow(deprecated)]
    RING.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

fn crypto_provider() -> Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(ring_provider)
}

fn client_builder() -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>> {
    Ok(
        rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?,
    )
}

fn native_roots() -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let cert_result = rustls_native_certs::load_native_certs();
    let (_, ignored) = roots.add_parsable_certificates(cert_result.certs);
    if roots.is_empty() {
        let details = cert_result
            .errors
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "the platform returned no usable certificates".to_owned());
        return Err(Error::Config(format!(
            "no usable native root certificates: {details}"
        )));
    }
    if ignored > 0 || !cert_result.errors.is_empty() {
        tracing::warn!(
            errors = cert_result.errors.len(),
            ignored,
            "some native root certificates could not be loaded"
        );
    }
    Ok(roots)
}

fn root_store(
    certs: Vec<CertificateDer<'static>>,
    certificate_kind: &'static str,
) -> Result<RootCertStore> {
    if certs.is_empty() {
        return Err(Error::Config(format!(
            "at least one {certificate_kind} certificate is required"
        )));
    }
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots.add(cert).map_err(|e| Error::Config(e.to_string()))?;
    }
    Ok(roots)
}

#[derive(Debug)]
struct InsecureNoVerify(rustls::crypto::WebPkiSupportedAlgorithms);

impl ServerCertVerifier for InsecureNoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}
