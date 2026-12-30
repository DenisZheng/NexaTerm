//! Ephemeral TLS identities, exclusively compiled for unit tests.
//! Never read or write private-key files, alter OS trust, or customize verification.
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, CertifiedKey, DnType, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rustls::{
    CertificateError, ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

fn server_config(cert: Certificate, key: KeyPair) -> ServerConfig {
    ServerConfig::builder_with_provider(crate::one_shot_http::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap()
}

/// Used by actual production HTTP transport negative tests. The leaf is
/// intentionally not trusted and has the correct literal loopback IP SAN.
pub(crate) fn self_signed_server_config() -> ServerConfig {
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    server_config(cert, key_pair)
}

fn ca(name: &str) -> (Certificate, KeyPair) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let cert = params.self_signed(&key).unwrap();
    (cert, key)
}

fn signed_server() -> (ServerConfig, CertificateDer<'static>) {
    let (ca_cert, ca_key) = ca("Native TLS test root");
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .signed_by(&leaf_key, &ca_cert, &ca_key)
        .unwrap();
    (server_config(leaf, leaf_key), ca_cert.der().clone())
}

#[derive(Clone, Copy)]
enum Expect {
    Trusted,
    WrongSan,
    WrongCa,
}

/// Establish real TLS with the same ring provider and a standard verifier.
/// Roots are test-local to this isolated client and never inserted into the
/// production HTTP transport or OS. Application bytes are sent only after
/// the validated positive handshake. Negative peers must fail both sides.
async fn exchange(expect: Expect) {
    let (server, root) = signed_server();
    let mut roots = RootCertStore::empty();
    let anchor = match expect {
        Expect::WrongCa => ca("Different TLS test root").0.der().clone(),
        _ => root,
    };
    roots.add(anchor).unwrap();
    let client = ClientConfig::builder_with_provider(crate::one_shot_http::tls_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let handshake = TlsAcceptor::from(Arc::new(server)).accept(socket).await;
        if matches!(expect, Expect::Trusted) {
            let mut stream = handshake.unwrap();
            let mut marker = [0; 4];
            stream.read_exact(&mut marker).await.unwrap();
            assert_eq!(&marker, b"ping");
            stream.write_all(b"pong").await.unwrap();
            stream.shutdown().await.unwrap();
        } else {
            assert!(
                handshake.is_err(),
                "untrusted handshake must not reach application bytes"
            );
        }
    });
    let socket = TcpStream::connect(address).await.unwrap();
    let name = ServerName::try_from(match expect {
        Expect::WrongSan => "localhost",
        _ => "127.0.0.1",
    })
    .unwrap();
    let handshake = TlsConnector::from(Arc::new(client))
        .connect(name, socket)
        .await;
    match expect {
        Expect::Trusted => {
            let mut stream = handshake.unwrap();
            stream.write_all(b"ping").await.unwrap();
            let mut marker = [0; 4];
            stream.read_exact(&mut marker).await.unwrap();
            assert_eq!(&marker, b"pong");
        }
        _ => {
            let error = match handshake {
                Err(error) => error,
                Ok(_) => panic!("identity mismatch must not reach application bytes"),
            };
            let error = error
                .get_ref()
                .and_then(|e| e.downcast_ref::<rustls::Error>());
            match expect {
                Expect::WrongCa => assert!(matches!(
                    error,
                    Some(rustls::Error::InvalidCertificate(
                        CertificateError::UnknownIssuer
                    ))
                )),
                Expect::WrongSan => assert!(matches!(
                    error,
                    Some(rustls::Error::InvalidCertificate(
                        CertificateError::NotValidForName
                            | CertificateError::NotValidForNameContext { .. }
                    ))
                )),
                Expect::Trusted => unreachable!(),
            }
        }
    }
    peer.await.unwrap();
}

#[tokio::test]
async fn generated_ca_leaf_correct_ip_san_and_wrong_identity_controls() {
    timeout(Duration::from_secs(10), async {
        exchange(Expect::Trusted).await;
        exchange(Expect::WrongSan).await;
        exchange(Expect::WrongCa).await;
    })
    .await
    .expect("bounded ephemeral TLS controls");
}
