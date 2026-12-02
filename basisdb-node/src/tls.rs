//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Certificate authentication for peer and client connections.

mod listener;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) use listener::Secure;

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

/// A node identity and independent trust bundles for peers and API clients.
#[derive(Clone)]
pub struct TlsConfig {
    pub(crate) peer_server: Arc<ServerConfig>,
    pub(crate) client_server: Arc<ServerConfig>,
    pub(crate) node_client: Arc<ClientConfig>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TlsConfig").finish_non_exhaustive()
    }
}

impl TlsConfig {
    /// Load PEM identity and CA files. Node certificates need both server and client usages.
    pub fn load(cert: &Path, key: &Path, peer_ca: &Path, client_ca: &Path) -> Result<Self> {
        let chain = load_certificates(cert)?;
        let key = PrivateKeyDer::from_pem_file(key).context("reading TLS private key")?;
        let peers = load_roots(peer_ca)?;
        let mut clients = load_roots(client_ca)?;
        clients.roots.extend(peers.roots.iter().cloned());
        let peer_server = configure_server(chain.clone(), key.clone_key(), peers.clone())?;
        let client_server = configure_server(chain.clone(), key.clone_key(), clients)?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let node_client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(peers)
            .with_client_auth_cert(chain, key)
            .context("configuring node TLS identity")?;
        Ok(Self { peer_server, client_server, node_client: Arc::new(node_client) })
    }
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = fs_err::read(path).with_context(|| format!("reading {}", path.display()))?;
    let certs = CertificateDer::pem_slice_iter(&bytes).collect::<Result<Vec<_>, _>>()?;
    ensure!(!certs.is_empty(), "{} contains no certificates", path.display());
    Ok(certs)
}

fn load_roots(path: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in load_certificates(path)? {
        roots.add(cert).context("parsing TLS trust anchor")?;
    }
    Ok(roots)
}

fn configure_server(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    roots: RootCertStore,
) -> Result<Arc<ServerConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .context("configuring TLS client verification")?;
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)
        .context("configuring TLS server identity")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}
