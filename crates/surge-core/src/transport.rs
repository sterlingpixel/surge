//! QUIC transport: one endpoint per device acting as both server and client.
//!
//! Tuned for LAN bulk throughput and resilience:
//! * BBR congestion control, large flow-control windows, big UDP socket buffers.
//! * 2 s keepalive and a 30 s idle timeout, so short Wi-Fi blips never drop the
//!   connection (QUIC just retransmits once the link returns).
//! * QUIC connection migration keeps sessions alive across IP/network changes.
//! * Mutual TLS 1.3 with self-signed certs; identity = hash of the peer cert,
//!   pinned/trusted at the application layer (see [`crate::trust`]).

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, IdleTimeout, ServerConfig,
    TransportConfig, VarInt,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::{
    DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};

use crate::{
    ALPN,
    identity::{DeviceId, Identity, device_id_of},
};

/// Tunables for a [`Node`].
#[derive(Clone, Debug)]
pub struct NodeOptions {
    /// Per-stream receive window.
    pub stream_window: u64,
    /// Connection-wide receive/send window.
    pub conn_window: u64,
    /// UDP socket send/receive buffer size.
    pub socket_buffer: usize,
    pub keepalive: Duration,
    pub idle_timeout: Duration,
    /// Upper bound for path-MTU discovery. Defaults to 1452 (standard 1500-byte
    /// Ethernet/Wi-Fi), which avoids jumbo-probe losses on consumer routers and
    /// lets Linux UDP GSO pack ~44 QUIC packets per 64 KiB `sendmsg`. Raise to
    /// 8952 (`--mtu 8952`) on jumbo-frame 10 GbE fabrics.
    pub max_mtu: u16,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            stream_window: 8 << 20,
            conn_window: 16 << 20,
            socket_buffer: 8 << 20,
            keepalive: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(30),
            max_mtu: 1452,
        }
    }
}

/// A local Surge endpoint.
#[derive(Clone)]
pub struct Node {
    endpoint: Endpoint,
    identity: Identity,
}

/// An authenticated connection to a peer.
#[derive(Clone)]
pub struct PeerConn {
    pub conn: Connection,
    pub peer_id: DeviceId,
    /// 6-digit code both sides display during first-time pairing. Identical on
    /// both ends iff no one is in the middle.
    pub pairing_code: String,
}

impl PeerConn {
    pub fn remote_addr(&self) -> SocketAddr {
        self.conn.remote_address()
    }
    /// Current smoothed RTT.
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }
}

/// `ring` keeps cross-compiling to Android/iOS free of cmake/clang. A
/// post-quantum (aws-lc-rs) provider can be enabled later behind a feature.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport_config(opts: &NodeOptions) -> Result<TransportConfig> {
    let mut t = TransportConfig::default();
    let mut mtu = quinn::MtuDiscoveryConfig::default();
    mtu.upper_bound(opts.max_mtu.max(1200));
    t.max_concurrent_uni_streams(VarInt::from_u32(256))
        .max_concurrent_bidi_streams(VarInt::from_u32(256))
        .stream_receive_window(VarInt::try_from(opts.stream_window)?)
        .receive_window(VarInt::try_from(opts.conn_window)?)
        .send_window(opts.conn_window)
        .keep_alive_interval(Some(opts.keepalive))
        .max_idle_timeout(Some(IdleTimeout::try_from(opts.idle_timeout)?))
        .datagram_receive_buffer_size(Some(4 << 20))
        .mtu_discovery_config(Some(mtu))
        .congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    Ok(t)
}

impl Node {
    /// Bind a node on `addr` (use port 0 for ephemeral).
    pub fn bind(identity: Identity, addr: SocketAddr, opts: NodeOptions) -> Result<Node> {
        let transport = Arc::new(transport_config(&opts)?);
        let prov = provider();

        // --- server side: require a client cert, accept any self-signed one ---
        let mut server_tls = rustls::ServerConfig::builder_with_provider(prov.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(AnyCert::new(&prov)))
            .with_single_cert(identity.cert_chain(), identity.private_key())?;
        server_tls.alpn_protocols = vec![ALPN.to_vec()];
        server_tls.max_early_data_size = 0;
        let mut server_cfg =
            ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_tls)?));
        server_cfg.transport_config(transport.clone());
        server_cfg.migration(true);

        // --- client side ---
        let mut client_tls = rustls::ClientConfig::builder_with_provider(prov.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert::new(&prov)))
            .with_client_auth_cert(identity.cert_chain(), identity.private_key())?;
        client_tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut client_cfg = ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_tls)?));
        client_cfg.transport_config(transport);

        let socket = make_socket(addr, opts.socket_buffer)?;
        let mut endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server_cfg),
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        endpoint.set_default_client_config(client_cfg);
        Ok(Node { endpoint, identity })
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Connect to a peer at `addr`.
    pub async fn connect(&self, addr: SocketAddr) -> Result<PeerConn> {
        let conn = self
            .endpoint
            .connect(addr, "surge.local")?
            .await
            .with_context(|| format!("connecting to {addr}"))?;
        self.wrap(conn)
    }

    /// Connect and require the peer to be `expected`.
    pub async fn connect_to(&self, addr: SocketAddr, expected: DeviceId) -> Result<PeerConn> {
        let pc = self.connect(addr).await?;
        if pc.peer_id != expected {
            pc.conn.close(VarInt::from_u32(1), b"unexpected peer");
            return Err(anyhow!("peer at {addr} is {} not {}", pc.peer_id, expected));
        }
        Ok(pc)
    }

    /// Wait for the next incoming connection. `None` once the endpoint is closed.
    pub async fn accept(&self) -> Option<Result<PeerConn>> {
        let incoming = self.endpoint.accept().await?;
        Some(async move { self.wrap(incoming.await?) }.await)
    }

    fn wrap(&self, conn: Connection) -> Result<PeerConn> {
        let peer_cert = peer_cert(&conn)?;
        let peer_id = device_id_of(&peer_cert);
        let pairing_code = pairing_code(self.identity.cert_der(), &peer_cert);
        Ok(PeerConn { conn, peer_id, pairing_code })
    }

    pub fn close(&self) {
        self.endpoint.close(VarInt::from_u32(0), b"bye");
    }

    pub async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }
}

fn peer_cert(conn: &Connection) -> Result<Vec<u8>> {
    let any = conn.peer_identity().ok_or_else(|| anyhow!("peer sent no certificate"))?;
    let certs = any
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow!("unexpected peer identity type"))?;
    let first = certs.first().ok_or_else(|| anyhow!("empty peer certificate chain"))?;
    Ok(first.as_ref().to_vec())
}

/// Symmetric 6-digit short authentication string over both certificates.
pub fn pairing_code(a_cert: &[u8], b_cert: &[u8]) -> String {
    let (lo, hi) = if a_cert <= b_cert { (a_cert, b_cert) } else { (b_cert, a_cert) };
    let mut h = blake3::Hasher::new_derive_key("surge pairing code v1");
    h.update(&(lo.len() as u64).to_le_bytes());
    h.update(lo);
    h.update(hi);
    let out = h.finalize();
    let n = u64::from_le_bytes(out.as_bytes()[..8].try_into().unwrap()) % 1_000_000;
    format!("{n:06}")
}

fn make_socket(addr: SocketAddr, buf: usize) -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv6() { Domain::IPV6 } else { Domain::IPV4 };
    let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        // Dual-stack where the OS allows it.
        let _ = s.set_only_v6(false);
    }
    // Best effort: the OS may clamp these (e.g. net.core.rmem_max on Linux).
    let _ = s.set_recv_buffer_size(buf);
    let _ = s.set_send_buffer_size(buf);
    s.bind(&addr.into())?;
    s.set_nonblocking(true)?;
    Ok(s.into())
}

/// Accepts any certificate (identity is checked by the app via its hash) but
/// still verifies handshake signatures, proving possession of the private key.
#[derive(Debug)]
struct AnyCert {
    algs: WebPkiSupportedAlgorithms,
}

impl AnyCert {
    fn new(p: &CryptoProvider) -> Self {
        Self { algs: p.signature_verification_algorithms }
    }
}

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 not supported".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for AnyCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 not supported".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn local() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    #[tokio::test]
    async fn connect_and_identify() {
        let a = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
        let b = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
        let b_addr = b.local_addr().unwrap();
        let (ca, cb) = tokio::join!(a.connect(b_addr), async { b.accept().await.unwrap() });
        let (ca, cb) = (ca.unwrap(), cb.unwrap());
        assert_eq!(ca.peer_id, b.device_id());
        assert_eq!(cb.peer_id, a.device_id());
        assert_eq!(ca.pairing_code, cb.pairing_code);
        assert_eq!(ca.pairing_code.len(), 6);
    }

    #[tokio::test]
    async fn connect_to_rejects_wrong_peer() {
        let a = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
        let b = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
        let b_addr = b.local_addr().unwrap();
        let wrong = Identity::ephemeral().unwrap().device_id();
        tokio::spawn(async move {
            let _c = b.accept().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        assert!(a.connect_to(b_addr, wrong).await.is_err());
    }

    #[test]
    fn pairing_code_symmetric() {
        let x = Identity::ephemeral().unwrap();
        let y = Identity::ephemeral().unwrap();
        assert_eq!(
            pairing_code(x.cert_der(), y.cert_der()),
            pairing_code(y.cert_der(), x.cert_der())
        );
    }
}
