//! Concrete single-connection QUIC transport on `quinn`.
//! Configured for Tailscale (1200B MTU, BBR, TLS 1.3) with zero `quinn` types leaked.
use crate::sync::{MAX_FRAME_BYTES, StreamKind};
use anyhow::{Context, Result, bail, ensure};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    net::{SocketAddr, SocketAddrV6},
    path::Path,
    sync::{Arc, Once},
    time::Duration,
};

const ALPN: &[u8] = b"tau-quic/29";
const SHUTDOWN_DRAIN: Duration = Duration::from_millis(50);

fn install_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn transport_config() -> Result<Arc<quinn::TransportConfig>> {
    let mut cfg = quinn::TransportConfig::default();
    cfg.initial_mtu(1200);
    cfg.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    cfg.keep_alive_interval(Some(Duration::from_secs(15)));
    cfg.max_idle_timeout(Some(Duration::from_secs(45).try_into()?));
    cfg.max_concurrent_bidi_streams(256u32.into());
    Ok(Arc::new(cfg))
}

fn load_or_create_cert(path: Option<&Path>) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    if let Some(cert_path) = path {
        let key_path = cert_path.with_extension("key");
        if cert_path.exists() && key_path.exists() {
            let cert = std::fs::read(cert_path)?;
            let key = std::fs::read(key_path)?;
            return Ok((CertificateDer::from(cert), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key))));
        }
        let generated = rcgen::generate_simple_self_signed(vec!["tau".into(), "localhost".into()])?;
        let cert_der = generated.cert.der().to_vec();
        let key_der = generated.key_pair.serialize_der();
        if let Some(parent) = cert_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(cert_path, &cert_der)?;
        std::fs::write(&key_path, &key_der)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
        }
        return Ok((CertificateDer::from(cert_der), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der))));
    }
    let generated = rcgen::generate_simple_self_signed(vec!["tau".into(), "localhost".into()])?;
    Ok((
        CertificateDer::from(generated.cert.der().to_vec()),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(generated.key_pair.serialize_der())),
    ))
}

#[derive(Debug)]
struct TailnetCertVerifier {
    pinned_blake3: Option<String>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for TailnetCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.pinned_blake3 {
            let actual = blake3::hash(end_entity.as_ref()).to_hex().to_string();
            if &actual != expected {
                return Err(rustls::Error::General("Daemon certificate fingerprint mismatch".into()));
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub rtt_ms: u64,
    pub sent_bytes: u64,
    pub received_bytes: u64,
    pub lost_packets: u64,
    pub congestion_events: u64,
}

pub fn is_connection_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<quinn::ConnectionError>()
            || cause.is::<quinn::ReadError>()
            || cause.is::<quinn::WriteError>()
            || cause.is::<tokio::time::error::Elapsed>()
            || cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::AddrNotAvailable
                        | std::io::ErrorKind::NetworkUnreachable
                        | std::io::ErrorKind::HostUnreachable
                )
            })
    })
}

pub struct Server {
    endpoint: quinn::Endpoint,
    endpoint_v6: Option<quinn::Endpoint>,
    cert_fingerprint: String,
}

pub struct PendingConnection(quinn::Incoming);

impl PendingConnection {
    pub async fn finish(self) -> Result<Connection> {
        Ok(Connection { inner: self.0.await? })
    }
}

impl Server {
    pub fn bind(addr: SocketAddr, ipv6: Option<SocketAddrV6>, cert_path: Option<&Path>) -> Result<Self> {
        install_crypto();
        let (cert, key) = load_or_create_cert(cert_path)?;
        let cert_fingerprint = blake3::hash(cert.as_ref()).to_hex().to_string();
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        server_config.transport_config(transport_config()?);

        let endpoint = quinn::Endpoint::server(server_config.clone(), addr)
            .with_context(|| format!("Bind Tau QUIC server on {addr}"))?;
        let endpoint_v6 = match ipv6 {
            Some(v6) => Some(
                quinn::Endpoint::server(server_config, SocketAddr::V6(v6))
                    .with_context(|| format!("Bind Tau QUIC IPv6 server on {v6}"))?,
            ),
            None => None,
        };
        Ok(Self { endpoint, endpoint_v6, cert_fingerprint })
    }

    pub fn addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn addr_v6(&self) -> Result<Option<SocketAddr>> {
        self.endpoint_v6.as_ref().map(|ep| Ok(ep.local_addr()?)).transpose()
    }

    pub fn cert_fingerprint(&self) -> &str {
        &self.cert_fingerprint
    }

    pub async fn accept(&self) -> Option<PendingConnection> {
        let incoming = match &self.endpoint_v6 {
            Some(v6) => tokio::select! {
                inc = self.endpoint.accept() => inc,
                inc = v6.accept() => inc,
            },
            None => self.endpoint.accept().await,
        }?;
        Some(PendingConnection(incoming))
    }

    pub async fn shutdown(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
        if let Some(v6) = &self.endpoint_v6 {
            v6.close(0u32.into(), b"shutdown");
        }
        let _ = tokio::time::timeout(SHUTDOWN_DRAIN, self.endpoint.wait_idle()).await;
        if let Some(v6) = &self.endpoint_v6 {
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN, v6.wait_idle()).await;
        }
    }
}

#[derive(Clone)]
pub struct Client {
    endpoint_v4: quinn::Endpoint,
    endpoint_v6: Option<quinn::Endpoint>,
}

impl Client {
    pub fn bind() -> Result<Self> {
        Self::bind_pinned(None)
    }

    pub fn bind_pinned(fingerprint: Option<String>) -> Result<Self> {
        install_crypto();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TailnetCertVerifier {
                pinned_blake3: fingerprint,
                provider,
            }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut client_config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        client_config.transport_config(transport_config()?);

        let mut endpoint_v4 = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap())
            .context("Bind IPv4 QUIC client socket")?;
        endpoint_v4.set_default_client_config(client_config.clone());
        let endpoint_v6 = quinn::Endpoint::client("[::]:0".parse().unwrap()).ok().map(|mut ep| {
            ep.set_default_client_config(client_config);
            ep
        });
        Ok(Self { endpoint_v4, endpoint_v6 })
    }

    pub async fn connect(&self, addr: SocketAddr) -> Result<Connection> {
        let endpoint = match addr {
            SocketAddr::V4(_) => &self.endpoint_v4,
            SocketAddr::V6(_) => self.endpoint_v6.as_ref().context("IPv6 QUIC client socket unavailable")?,
        };
        let inner = endpoint
            .connect(addr, "tau")?
            .await
            .with_context(|| format!("Connect QUIC to {addr}"))?;
        Ok(Connection { inner })
    }

    pub async fn connect_host(&self, host: &str, port: u16) -> Result<Connection> {
        let mut addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .with_context(|| format!("Resolve {host}:{port}"))?
            .collect();
        ensure!(!addrs.is_empty(), "No addresses resolved for {host}:{port}");
        // Prefer IPv4 first on dual-stack hosts for predictable loopback/Tailscale behavior, fallback to any resolved addr.
        addrs.sort_by_key(|a| a.is_ipv6());
        let mut last_err = None;
        for addr in addrs {
            match self.connect(addr).await {
                Ok(conn) => return Ok(conn),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap())
    }

    pub async fn shutdown(&self) {
        self.endpoint_v4.close(0u32.into(), b"shutdown");
        if let Some(v6) = &self.endpoint_v6 {
            v6.close(0u32.into(), b"shutdown");
        }
        let _ = tokio::time::timeout(SHUTDOWN_DRAIN, self.endpoint_v4.wait_idle()).await;
        if let Some(v6) = &self.endpoint_v6 {
            let _ = tokio::time::timeout(SHUTDOWN_DRAIN, v6.wait_idle()).await;
        }
    }
}

#[derive(Clone)]
pub struct Connection {
    inner: quinn::Connection,
}

impl Connection {
    pub async fn open(&self, kind: StreamKind) -> Result<Stream> {
        let (mut send, recv) = self.inner.open_bi().await?;
        send.write_all(&[kind as u8]).await?;
        Ok(Stream { send, recv })
    }

    pub async fn accept(&self) -> Result<(StreamKind, Stream)> {
        let (send, mut recv) = self.inner.accept_bi().await?;
        let mut tag = [0u8; 1];
        recv.read_exact(&mut tag).await.context("Read stream kind tag")?;
        let kind = StreamKind::from_byte(tag[0]).context("Unknown QUIC stream kind")?;
        Ok((kind, Stream { send, recv }))
    }

    pub fn stats(&self) -> Stats {
        let s = self.inner.stats();
        Stats {
            rtt_ms: self.inner.rtt().as_millis() as u64,
            sent_bytes: s.udp_tx.bytes,
            received_bytes: s.udp_rx.bytes,
            lost_packets: s.path.lost_packets,
            congestion_events: s.path.congestion_events,
        }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.inner.remote_address()
    }

    pub fn close(&self, reason: &str) {
        self.inner.close(0u32.into(), reason.as_bytes());
    }

    pub async fn closed(&self) {
        let _ = self.inner.closed().await;
    }
}

pub struct Stream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

pub struct SendHalf(quinn::SendStream);
pub struct RecvHalf(quinn::RecvStream);

impl Stream {
    pub fn split(self) -> (SendHalf, RecvHalf) {
        (SendHalf(self.send), RecvHalf(self.recv))
    }

    pub async fn send_json<T: Serialize>(&mut self, value: &T) -> Result<()> {
        write_frame(&mut self.send, value).await
    }

    pub async fn recv_json<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        read_frame(&mut self.recv).await
    }

    pub async fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.send.write_all(buf).await?;
        Ok(())
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.recv.read(buf).await?.unwrap_or(0))
    }

    pub fn finish(&mut self) -> Result<()> {
        self.send.finish()?;
        Ok(())
    }
}

impl SendHalf {
    pub async fn send_json<T: Serialize>(&mut self, value: &T) -> Result<()> {
        write_frame(&mut self.0, value).await
    }

    pub fn finish(&mut self) -> Result<()> {
        self.0.finish()?;
        Ok(())
    }
}

impl RecvHalf {
    pub async fn recv_json<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        read_frame(&mut self.0).await
    }
}

async fn write_frame<T: Serialize>(send: &mut quinn::SendStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_FRAME_BYTES, "Frame exceeds {MAX_FRAME_BYTES} bytes");
    send.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<Option<T>> {
    let mut header = [0u8; 4];
    match recv.read_exact(&mut header).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(err) => bail!(err),
    }
    let len = u32::from_be_bytes(header) as usize;
    ensure!(len <= MAX_FRAME_BYTES, "Incoming frame exceeds {MAX_FRAME_BYTES} bytes");
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}
