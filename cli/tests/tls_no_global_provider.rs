//! restact#799 (ADR-0133): the client library never installs a process-wide rustls provider.
//! After a library client is built and used (plain http and https), the process default is still
//! unset and an embedder's own `install_default()` succeeds. ONE test per file: the default
//! provider is process-global, so this binary must be the only thing that could set it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A plain-http origin answering every request with an empty 200.
async fn http_origin() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    port
}

/// An https origin with a self-signed certificate; returns its port and the certificate PEM
/// (the CA a client must trust). Its ServerConfig names its provider explicitly, so the
/// fixture itself never touches the process default.
async fn https_origin() -> (u16, String) {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
    )
    .unwrap();
    let pem = cert.pem();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(s).await else { return };
                let mut b = [0u8; 2048];
                let _ = tls.read(&mut b).await;
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (port, pem)
}

#[tokio::test(flavor = "multi_thread")]
async fn building_and_using_library_clients_leaves_the_process_default_provider_unset() {
    let http_port = http_origin().await;
    let (https_port, _) = https_origin().await;
    // A second origin whose CA is the only trust source, via SSL_CERT_FILE (read on the first
    // https client build, so set it before that; this file has one test, so one process).
    let (trusted_port, trusted_pem) = https_origin().await;
    let ca = std::env::temp_dir().join(format!("restact-799-ca-{}.pem", std::process::id()));
    std::fs::write(&ca, trusted_pem).unwrap();
    std::env::set_var("SSL_CERT_FILE", &ca);
    std::env::set_var("SSL_CERT_DIR", "");

    let http = restact::host::build_client(reqwest::Client::builder(), false).unwrap();
    let https = restact::host::build_client(reqwest::Client::builder(), true).unwrap();

    let ok = http.get(format!("http://127.0.0.1:{http_port}/")).send().await.unwrap();
    assert!(ok.status().is_success());
    // The https request is refused (unknown CA) but still drives the client's TLS stack.
    let err = https.get(format!("https://127.0.0.1:{https_port}/")).send().await.unwrap_err();
    assert!(!format!("{err:?}").to_lowercase().contains("panick"), "{err:?}");

    // A server whose CA is in SSL_CERT_FILE is ACCEPTED, with no process provider installed. Only
    // Linux reads SSL_CERT_FILE; elsewhere the platform verifier asks the OS trust store.
    let trusted = https.get(format!("https://localhost:{trusted_port}/")).send().await;
    let _ = std::fs::remove_file(&ca);
    #[cfg(target_os = "linux")]
    assert!(trusted.unwrap().status().is_success());
    #[cfg(not(target_os = "linux"))]
    drop(trusted);

    // The HostClient constructor goes through the same builder path.
    restact::host::HostClient::new(&format!("http://127.0.0.1:{http_port}"), None).unwrap();

    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "library code installed a process-wide rustls provider (restact#799)"
    );
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("an embedder's own install_default() must succeed after the library built clients");
}
