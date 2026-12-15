//! restact#799 (ADR-0133): an embedder that installs its own rustls provider FIRST keeps it. The
//! library builds and uses its clients without panicking and without replacing the embedder's
//! process default. ONE test per file (process-global state).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread")]
async fn an_embedder_provider_installed_first_is_neither_replaced_nor_broken() {
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().install_default().unwrap();
    let before = std::sync::Arc::as_ptr(rustls::crypto::CryptoProvider::get_default().unwrap());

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

    let http = restact::host::build_client(reqwest::Client::builder(), false).unwrap();
    let _https = restact::host::build_client(reqwest::Client::builder(), true).unwrap();
    let r = http.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap();
    assert!(r.status().is_success());

    let after = std::sync::Arc::as_ptr(rustls::crypto::CryptoProvider::get_default().unwrap());
    assert_eq!(before, after, "the library replaced the embedder's process default provider");
}
