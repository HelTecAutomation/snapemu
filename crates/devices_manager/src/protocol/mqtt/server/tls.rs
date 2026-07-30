use std::fs::File;
use std::path::Path;
use tokio::net::TcpStream;

use serde::{Deserialize, Serialize};

use crate::protocol::mqtt::server::broker::IO;
use tokio_rustls::rustls::{
    crypto::CryptoProvider,
    server::{danger::ClientCertVerifier, WantsServerCert, WebPkiClientVerifier},
    ConfigBuilder, RootCertStore,
};
use {
    rustls_pemfile::Item,
    std::{io::BufReader, sync::Arc},
    tokio_rustls::rustls::{pki_types::PrivateKeyDer, Error as RustlsError, ServerConfig},
    tracing::error,
};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum TlsConfig {
    Rustls { capath: Option<String>, certpath: String, keypath: String },
}

impl TlsConfig {
    // Returns true only if all of the file paths inside `TlsConfig` actually exists on file system.
    // NOTE: This doesn't verify if certificate files are in required format or not.
    pub fn validate_paths(&self) -> bool {
        match self {
            TlsConfig::Rustls { capath, certpath, keypath } => {
                let ca = capath.as_ref().is_some_and(|v| Path::new(v).exists());

                ca && [certpath, keypath].iter().all(|v| Path::new(v).exists())
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Acceptor error")]
pub enum Error {
    #[error("I/O {0}")]
    Io(#[from] std::io::Error),
    #[error("No peer certificate")]
    NoPeerCertificate,
    #[error("Rustls error {0}")]
    Rustls(#[from] RustlsError),
    #[error("Server cert file {0} not found")]
    ServerCertNotFound(String),
    #[error("Invalid server cert file {0}")]
    InvalidServerCert(String),
    #[error("Invalid CA cert file {0}")]
    InvalidCACert(String),
    #[error("Invalid server key file {0}")]
    InvalidServerKey(String),
    #[error("Server private key file {0} not found")]
    ServerKeyNotFound(String),
    #[error("CA file {0} no found")]
    CaFileNotFound(String),
    RustlsNotEnabled,
    #[error("Invalid tenant id = {0}")]
    InvalidTenantId(String),
    #[error("Invalid tenant certificate")]
    InvalidTenant,
    #[error("Tenant id missing in certificate")]
    MissingTenantId,
    #[error("Tenant id missing in certificate")]
    CertificateParse,
}

/// Extract client id from certificate's subject common name field
fn extract_common_name(der: &[u8]) -> Result<Option<String>, Error> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(der).map_err(|_| Error::CertificateParse)?;
    let client_id = match cert.subject().iter_common_name().next() {
        Some(org) => match org.as_str() {
            Ok(val) => val.to_string(),
            Err(_) => return Err(Error::InvalidTenant),
        },
        None => {
            return Ok(None);
        }
    };

    if client_id.chars().any(|c| !c.is_alphanumeric()) {
        return Err(Error::InvalidTenantId(client_id));
    }

    Ok(Some(client_id))
}

#[allow(dead_code)]
pub enum TLSAcceptor {
    Rustls { acceptor: tokio_rustls::TlsAcceptor },
}

fn server_config_builder(
    provider: Arc<CryptoProvider>,
    verifier: Arc<dyn ClientCertVerifier>,
) -> Result<ConfigBuilder<ServerConfig, WantsServerCert>, RustlsError> {
    Ok(ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier))
}

fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider())
}

impl TLSAcceptor {
    pub fn new(config: &TlsConfig) -> Result<Self, Error> {
        match config {
            TlsConfig::Rustls { capath, certpath, keypath } => {
                Self::rustls(capath, certpath, keypath)
            }
        }
    }

    pub async fn accept(&self, stream: TcpStream) -> Result<(Option<String>, Box<dyn IO>), Error> {
        match self {
            TLSAcceptor::Rustls { acceptor } => {
                let stream = acceptor.accept(stream).await?;

                let tenant_id = {
                    let (_, session) = stream.get_ref();
                    session
                        .peer_certificates()
                        .map(|cert| extract_common_name(&cert[0]))
                        .transpose()?
                        .flatten()
                };
                let network = Box::new(stream);
                Ok((tenant_id, network))
            }
        }
    }

    fn rustls(
        ca_path: &Option<String>,
        cert_path: &String,
        key_path: &String,
    ) -> Result<TLSAcceptor, Error> {
        let Some(ca_path) = ca_path else {
            return Err(Error::CaFileNotFound(
                "capath must be specified in config when verify-client-cert is enabled."
                    .to_string(),
            ));
        };

        let (certs, key) = {
            // Get certificates
            let cert_file = File::open(cert_path);
            let cert_file = cert_file.map_err(|_| Error::ServerCertNotFound(cert_path.clone()))?;
            let certs = rustls_pemfile::certs(&mut BufReader::new(cert_file))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| Error::InvalidServerCert(cert_path.to_string()))?;

            // Get private key
            let key = first_private_key_in_pemfile(key_path)?;

            (certs, key)
        };

        let provider = crypto_provider();

        // Every TLS listener requires a trusted client certificate.
        let builder = {
            let ca_file = File::open(ca_path);
            let ca_file = ca_file.map_err(|_| Error::CaFileNotFound(ca_path.clone()))?;
            let ca_file = &mut BufReader::new(ca_file);
            let ca_certs = rustls_pemfile::certs(ca_file)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| Error::InvalidCACert(ca_path.to_string()))?;
            if ca_certs.is_empty() {
                return Err(Error::InvalidCACert(ca_path.to_string()));
            }

            let mut store = RootCertStore::empty();
            for ca_cert in ca_certs {
                store.add(ca_cert).map_err(|_| Error::InvalidCACert(ca_path.to_string()))?;
            }

            let verifier = WebPkiClientVerifier::builder_with_provider(
                Arc::new(store),
                Arc::clone(&provider),
            )
            .build()
            .map_err(|_| Error::InvalidCACert(ca_path.to_string()))?;
            server_config_builder(provider, verifier)?
        };

        let server_config = builder.with_single_cert(certs, key)?;

        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        Ok(TLSAcceptor::Rustls { acceptor })
    }
}

/// Get the first private key in a PEM file
fn first_private_key_in_pemfile(key_path: &String) -> Result<PrivateKeyDer<'static>, Error> {
    // Get private key
    let key_file = File::open(key_path);
    let key_file = key_file.map_err(|_| Error::ServerKeyNotFound(key_path.clone()))?;

    let rd = &mut BufReader::new(key_file);

    // keep reading Items one by one to find a Key, return error if none found.
    loop {
        let item = rustls_pemfile::read_one(rd).map_err(|err| {
            error!("Error reading key file: {:?}", err);
            Error::InvalidServerKey(key_path.clone())
        })?;

        match item {
            Some(Item::Sec1Key(key)) => {
                return Ok(key.into());
            }
            Some(Item::Pkcs1Key(key)) => {
                return Ok(key.into());
            }
            Some(Item::Pkcs8Key(key)) => {
                return Ok(key.into());
            }
            None => {
                error!("No private key found in {:?}", key_path);
                return Err(Error::InvalidServerKey(key_path.clone()));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
        KeyPair, KeyUsagePurpose,
    };
    use tokio::io::duplex;
    use tokio_rustls::rustls::{
        ClientConfig,
        client::danger::HandshakeSignatureValid,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
        server::{danger::ClientCertVerified, ResolvesServerCertUsingSni},
        DigitallySignedStruct, DistinguishedName, SignatureScheme,
    };
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    #[derive(Debug)]
    struct RequiredClientAuth;

    impl ClientCertVerifier for RequiredClientAuth {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, RustlsError> {
            unimplemented!()
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, RustlsError> {
            unimplemented!()
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, RustlsError> {
            unimplemented!()
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            Vec::new()
        }
    }

    #[test]
    fn server_config_builder_uses_client_certificate_verifier() {
        let config = server_config_builder(crypto_provider(), Arc::new(RequiredClientAuth))
            .unwrap()
            .with_cert_resolver(Arc::new(ResolvesServerCertUsingSni::new()));

        assert!(format!("{config:?}").contains("RequiredClientAuth"));
    }

    fn certificate_authority(name: &str) -> (Certificate, KeyPair) {
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        let key = KeyPair::generate().unwrap();
        (params.self_signed(&key).unwrap(), key)
    }

    fn leaf_certificate(
        ca: &Certificate,
        ca_key: &KeyPair,
        common_name: &str,
        server: bool,
    ) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let names = if server { vec![common_name.to_string()] } else { Vec::new() };
        let mut params = CertificateParams::new(names).unwrap();
        params.distinguished_name.push(DnType::CommonName, common_name);
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        params.extended_key_usages.push(if server {
            ExtendedKeyUsagePurpose::ServerAuth
        } else {
            ExtendedKeyUsagePurpose::ClientAuth
        });
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, ca, ca_key).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        (cert.der().clone(), key)
    }

    fn test_server_config(
        ca: CertificateDer<'static>,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    ) -> ServerConfig {
        let provider = crypto_provider();
        let mut roots = RootCertStore::empty();
        roots.add(ca).unwrap();
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::clone(&provider),
        )
        .build()
        .unwrap();
        server_config_builder(provider, verifier)
            .unwrap()
            .with_single_cert(vec![cert], key)
            .unwrap()
    }

    fn test_client_config(
        ca: CertificateDer<'static>,
        identity: Option<(CertificateDer<'static>, PrivateKeyDer<'static>)>,
    ) -> ClientConfig {
        let provider = crypto_provider();
        let mut roots = RootCertStore::empty();
        roots.add(ca).unwrap();
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        match identity {
            Some((cert, key)) => builder.with_client_auth_cert(vec![cert], key).unwrap(),
            None => builder.with_no_client_auth(),
        }
    }

    async fn handshake_succeeds(server: ServerConfig, client: ClientConfig) -> bool {
        let (client_io, server_io) = duplex(4096);
        let accept = TlsAcceptor::from(Arc::new(server)).accept(server_io);
        let connect = TlsConnector::from(Arc::new(client)).connect(
            ServerName::try_from("localhost").unwrap(),
            client_io,
        );
        let (server_result, client_result) = tokio::join!(accept, connect);
        server_result.is_ok() && client_result.is_ok()
    }

    #[tokio::test]
    async fn mtls_accepts_only_clients_signed_by_the_configured_ca() {
        let (trusted_ca, trusted_ca_key) = certificate_authority("trusted-ca");
        let (untrusted_ca, untrusted_ca_key) = certificate_authority("untrusted-ca");
        let (server_cert, server_key) =
            leaf_certificate(&trusted_ca, &trusted_ca_key, "localhost", true);
        let (client_cert, client_key) =
            leaf_certificate(&trusted_ca, &trusted_ca_key, "client1", false);
        let (untrusted_client_cert, untrusted_client_key) =
            leaf_certificate(&untrusted_ca, &untrusted_ca_key, "client2", false);

        let server = test_server_config(
            trusted_ca.der().clone(),
            server_cert.clone(),
            server_key.clone_key(),
        );
        let client = test_client_config(
            trusted_ca.der().clone(),
            Some((client_cert, client_key)),
        );
        assert!(handshake_succeeds(server, client).await);

        let server = test_server_config(
            trusted_ca.der().clone(),
            server_cert.clone(),
            server_key.clone_key(),
        );
        let client = test_client_config(trusted_ca.der().clone(), None);
        assert!(!handshake_succeeds(server, client).await);

        let server = test_server_config(
            trusted_ca.der().clone(),
            server_cert,
            server_key,
        );
        let client = test_client_config(
            trusted_ca.der().clone(),
            Some((untrusted_client_cert, untrusted_client_key)),
        );
        assert!(!handshake_succeeds(server, client).await);
    }
}
