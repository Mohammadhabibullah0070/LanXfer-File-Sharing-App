//! Framed TCP + TLS 1.3 fallback transport sharing the exact same `ControlMessage`
//! wire protocol and certificate fingerprint pinning as QUIC.

use std::net::SocketAddr;
use std::sync::Arc;

use rustls::pki_types::ServerName;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};

use crate::identity::DeviceIdentity;
use crate::transport::{build_tls_client_config, build_tls_server_config};
use crate::{CoreError, Result};

/// Listening TCP + TLS 1.3 endpoint.
pub struct TcpTlsServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
}

impl TcpTlsServer {
    pub async fn bind(bind_addr: SocketAddr, identity: &DeviceIdentity) -> Result<Self> {
        let tls_cfg = build_tls_server_config(identity)?;
        let listener = TcpListener::bind(bind_addr).await?;
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));
        Ok(Self { listener, acceptor })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    pub async fn accept(&self) -> Result<(server::TlsStream<TcpStream>, SocketAddr)> {
        let (tcp, addr) = self.listener.accept().await?;
        let _ = tcp.set_nodelay(true);
        let tls = self
            .acceptor
            .accept(tcp)
            .await
            .map_err(|e| CoreError::Tls(format!("TCP TLS accept failed: {e}")))?;
        Ok((tls, addr))
    }
}

/// Connect to a peer over TCP + TLS 1.3 pinning `expected_fp` when provided.
pub async fn connect_tcp_tls(
    addr: SocketAddr,
    expected_fp: Option<[u8; 32]>,
) -> Result<client::TlsStream<TcpStream>> {
    let tls_cfg = build_tls_client_config(expected_fp);
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let server_name = ServerName::try_from("lanxfer")
        .map_err(|e| CoreError::Tls(format!("invalid server name: {e}")))?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| CoreError::Tls(format!("TCP TLS handshake failed: {e}")))?;
    Ok(tls)
}
