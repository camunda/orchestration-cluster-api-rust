//! Post-quantum TLS readiness (issue #250).
//!
//! A client built with the SDK's default features must negotiate the hybrid key exchange
//! X25519MLKEM768 against a rustls/aws-lc-rs server. The server here offers its provider's
//! default groups (hybrid first), so the negotiated group reflects what the client offered
//! and preferred — if the SDK's default backend stopped offering the hybrid, this fails.
//! Parameterised over a P-384 (CNSA 1.0) and a P-256 server certificate (issue #263).
#![cfg(all(feature = "rustls", not(feature = "native-tls")))]

use std::sync::Arc;

use camunda_orchestration_sdk::{CamundaClient, CamundaOptions};
use rustls::NamedGroup;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// CNSA 1.0 chain (issue #263): the server key is ECDSA P-384.
#[tokio::test]
async fn default_client_negotiates_x25519mlkem768() {
    assert_eq!(
        negotiate(&rcgen::PKCS_ECDSA_P384_SHA384).await,
        Some(NamedGroup::X25519MLKEM768)
    );
}

/// Compatibility (issue #263): the default configuration must keep connecting to a server
/// whose chain uses a P-256 CA key, as many existing Camunda 8 deployments do.
#[tokio::test]
async fn default_client_still_connects_to_p256_chain() {
    assert_eq!(
        negotiate(&rcgen::PKCS_ECDSA_P256_SHA256).await,
        Some(NamedGroup::X25519MLKEM768)
    );
}

/// Serve one TLS handshake with a `localhost` leaf issued by a separate CA, both of key
/// type `alg`; the client trusts only the CA. Send one SDK request and return the
/// negotiated key-exchange group.
async fn negotiate(alg: &'static rcgen::SignatureAlgorithm) -> Option<NamedGroup> {
    let ca_key = rcgen::KeyPair::generate_for(alg).unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "pq_tls test CA");
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, &ca_key);

    let leaf_key = rcgen::KeyPair::generate_for(alg).unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    let cert_pem = ca_cert.pem();
    let cert_der = leaf.der().clone();
    let key_der = rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap();

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(sock).await.unwrap();
        let group = tls
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|g| g.name());
        let _ = tx.send(group);
        let mut buf = [0u8; 4096];
        let _ = tls.read(&mut buf).await;
        let body = "{}";
        let response = format!(
            "HTTP/1.1 500 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = tls.write_all(response.as_bytes()).await;
        let _ = tls.shutdown().await;
    });

    let client = CamundaClient::new(
        CamundaOptions::new()
            .with("CAMUNDA_REST_ADDRESS", format!("https://localhost:{port}"))
            .with("CAMUNDA_AUTH_STRATEGY", "NONE")
            .with("CAMUNDA_MTLS_CA", cert_pem),
    )
    .unwrap();
    // The response is irrelevant; the request only has to complete a TLS handshake. Bound
    // both the request and the receive: if the request fails before reaching the listener
    // (e.g. an inherited proxy), the server task never sends and `rx` would wait forever.
    let (request, received) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(client.get_license(), rx)
    })
    .await
    .expect("TLS handshake timed out");
    received
        .unwrap_or_else(|_| panic!("TLS handshake did not complete; request result: {request:?}"))
}
