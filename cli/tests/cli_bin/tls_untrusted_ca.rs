//! An https origin whose certificate comes from an unknown CA is refused by both HTTP clients
//! (`client::Client`, reached through the binary, and `HostClient`). Holds under any trust posture.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

struct Origin {
    port: u16,
    app_bytes: Arc<AtomicUsize>,
}

async fn untrusted_origin() -> Origin {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.subject_alt_names.push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let app_bytes = Arc::new(AtomicUsize::new(0));
    let seen = app_bytes.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let acceptor = acceptor.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                if let Ok(mut t) = acceptor.accept(s).await {
                    let mut b = [0u8; 1024];
                    if let Ok(n) = t.read(&mut b).await {
                        seen.fetch_add(n, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    Origin { port, app_bytes }
}

fn refused_text(e: &str) -> bool {
    let e = e.to_lowercase();
    e.contains("certificate") || e.contains("unknownissuer") || e.contains("unknown issuer")
}

#[tokio::test(flavor = "multi_thread")]
async fn host_client_refuses_an_unknown_ca() {
    let o = untrusted_origin().await;
    let c = restact::host::HostClient::new(&format!("https://127.0.0.1:{}", o.port), None).unwrap();
    let err = format!("{:#}", c.with_bearer(None).discover().await.unwrap_err());
    assert!(refused_text(&err), "{err}");
    assert_eq!(o.app_bytes.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_client_refuses_an_unknown_ca() {
    let o = untrusted_origin().await;
    let url = format!("https://127.0.0.1:{}", o.port);
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_restact"))
            .args(["--url", &url, "discover"])
            .env_remove("RESTACT_URL")
            .env_remove("RESTACT_TOKEN")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{err}");
    // The CLI's transport error is deliberately terse: it must be refused, and no request byte
    // may reach the origin.
    assert!(err.contains("cannot reach"), "{err}");
    assert_eq!(o.app_bytes.load(Ordering::SeqCst), 0);
}
