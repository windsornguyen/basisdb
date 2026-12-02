//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Invalid certificates are refused before HTTP dispatch on either listener.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, ensure};
use axum::{Router, routing::get};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, date_time_ymd,
};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use super::*;
use crate::listener::Capped;

pub(crate) struct Certificates {
    pub(crate) directory: tempfile::TempDir,
    pub(crate) node: Arc<TlsConfig>,
    client: Arc<TlsConfig>,
    foreign: Arc<TlsConfig>,
    expired: Arc<TlsConfig>,
    future: Arc<TlsConfig>,
    wrong_name: Arc<TlsConfig>,
}

fn create_authority() -> Result<CertifiedIssuer<'static, KeyPair>> {
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = date_time_ymd(2000, 1, 1);
    params.not_after = date_time_ymd(2100, 1, 1);
    Ok(CertifiedIssuer::self_signed(params, KeyPair::generate()?)?)
}

fn write_identity(
    dir: &Path,
    name: &str,
    ca: &CertifiedIssuer<'_, KeyPair>,
    address: &str,
    years: (i32, i32),
) -> Result<()> {
    let mut params = CertificateParams::new(vec![address.to_owned()])?;
    params.extended_key_usages =
        vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.not_before = date_time_ymd(years.0, 1, 1);
    params.not_after = date_time_ymd(years.1, 1, 1);
    let key = KeyPair::generate()?;
    let cert = params.signed_by(&key, ca)?;
    fs_err::write(dir.join(format!("{name}.crt")), cert.pem())?;
    fs_err::write(dir.join(format!("{name}.key")), key.serialize_pem())?;
    Ok(())
}

impl Certificates {
    pub(crate) fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let dir = directory.path();
        let peer_ca = create_authority()?;
        let client_ca = create_authority()?;
        let foreign_ca = create_authority()?;
        fs_err::write(dir.join("peer-ca.crt"), peer_ca.pem())?;
        fs_err::write(dir.join("client-ca.crt"), client_ca.pem())?;
        fs_err::write(dir.join("foreign-ca.crt"), foreign_ca.pem())?;
        for (name, issuer, address, years) in [
            ("node", &peer_ca, "127.0.0.1", (2020, 2100)),
            ("client", &client_ca, "127.0.0.1", (2020, 2100)),
            ("foreign", &foreign_ca, "127.0.0.1", (2020, 2100)),
            ("expired", &peer_ca, "127.0.0.1", (2000, 2001)),
            ("future", &peer_ca, "127.0.0.1", (2099, 2100)),
            ("wrong-name", &peer_ca, "127.0.0.2", (2020, 2100)),
        ] {
            write_identity(dir, name, issuer, address, years)?;
        }
        let load = |name| {
            TlsConfig::load(
                &dir.join(format!("{name}.crt")),
                &dir.join(format!("{name}.key")),
                &dir.join("peer-ca.crt"),
                &dir.join("client-ca.crt"),
            )
            .map(Arc::new)
        };
        Ok(Self {
            node: load("node")?,
            client: load("client")?,
            foreign: load("foreign")?,
            expired: load("expired")?,
            future: load("future")?,
            wrong_name: load("wrong-name")?,
            directory,
        })
    }
}

struct Server {
    addr: SocketAddr,
    dispatched: Arc<AtomicUsize>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn start(config: Arc<ServerConfig>) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let dispatched = Arc::new(AtomicUsize::new(0));
        let count = dispatched.clone();
        let app = Router::new().route(
            "/",
            get(move || async move {
                count.fetch_add(1, Ordering::Relaxed);
                "accepted"
            }),
        );
        let listener = Secure::new(Capped::new(listener, 8), Some(config));
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopping.await;
                })
                .await
        });
        Ok(Self { addr, dispatched, stop, task })
    }

    async fn stop(self) -> Result<()> {
        let _ = self.stop.send(());
        self.task.await??;
        Ok(())
    }
}

async fn request(addr: SocketAddr, config: Arc<ClientConfig>) -> Result<()> {
    let tcp = TcpStream::connect(addr).await?;
    let name = ServerName::IpAddress(addr.ip().into());
    let mut config = (*config).clone();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let mut stream = TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    ensure!(response.starts_with(b"HTTP/1.1 200"), "request was not accepted");
    Ok(())
}

#[tokio::test]
async fn require_trusted_current_certificates_before_dispatch() -> Result<()> {
    let certs = Certificates::new()?;
    for config in [&certs.node.peer_server, &certs.node.client_server] {
        let server = Server::start(config.clone()).await?;
        for invalid in [&certs.foreign, &certs.expired, &certs.future] {
            assert!(request(server.addr, invalid.node_client.clone()).await.is_err());
        }
        let anonymous = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(load_roots(&certs.directory.path().join("peer-ca.crt"))?)
        .with_no_client_auth();
        assert!(request(server.addr, Arc::new(anonymous)).await.is_err());
        let mut plaintext = TcpStream::connect(server.addr).await?;
        plaintext.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await?;
        let mut response = Vec::new();
        let _ = plaintext.read_to_end(&mut response).await;
        assert!(!response.starts_with(b"HTTP/"));
        assert_eq!(server.dispatched.load(Ordering::Relaxed), 0);
        request(server.addr, certs.node.node_client.clone()).await?;
        assert_eq!(server.dispatched.load(Ordering::Relaxed), 1);
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn separate_listener_trust() -> Result<()> {
    let certs = Certificates::new()?;
    let peer = Server::start(certs.node.peer_server.clone()).await?;
    assert!(request(peer.addr, certs.client.node_client.clone()).await.is_err());
    assert_eq!(peer.dispatched.load(Ordering::Relaxed), 0);
    peer.stop().await?;
    let client = Server::start(certs.node.client_server.clone()).await?;
    request(client.addr, certs.client.node_client.clone()).await?;
    request(client.addr, certs.node.node_client.clone()).await?;
    client.stop().await?;
    Ok(())
}

#[tokio::test]
async fn verify_server_identity_without_blocking_on_a_stalled_handshake() -> Result<()> {
    let certs = Certificates::new()?;
    for invalid in [&certs.wrong_name, &certs.foreign, &certs.expired, &certs.future] {
        let server = Server::start(invalid.peer_server.clone()).await?;
        assert!(request(server.addr, certs.node.node_client.clone()).await.is_err());
        assert_eq!(server.dispatched.load(Ordering::Relaxed), 0);
        server.stop().await?;
    }
    let server = Server::start(certs.node.peer_server.clone()).await?;
    let stalled = TcpStream::connect(server.addr).await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        request(server.addr, certs.node.node_client.clone()),
    )
    .await??;
    drop(stalled);
    server.stop().await?;
    Ok(())
}

#[test]
fn reject_invalid_identity_files() -> Result<()> {
    let certs = Certificates::new()?;
    let dir = certs.directory.path();
    assert!(
        TlsConfig::load(
            &dir.join("node.crt"),
            &dir.join("client.key"),
            &dir.join("peer-ca.crt"),
            &dir.join("client-ca.crt")
        )
        .is_err()
    );
    fs_err::write(dir.join("empty.crt"), "")?;
    assert!(
        TlsConfig::load(
            &dir.join("node.crt"),
            &dir.join("node.key"),
            &dir.join("empty.crt"),
            &dir.join("client-ca.crt")
        )
        .is_err()
    );
    Ok(())
}
