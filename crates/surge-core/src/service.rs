//! High-level embeddable service: what every Surge front-end (CLI, desktop and
//! mobile GUI, FFI, JSON API) drives.
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use surge_core::service::{Surge, SurgeConfig};
//! let surge = Surge::start(SurgeConfig::default()).await?;
//! let mut events = surge.subscribe();
//! surge.send("Living room TV", &["movie.mkv".into()]).await?;
//! # Ok(()) }
//! ```

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;
use tokio::sync::{broadcast, oneshot};

use crate::{
    DEFAULT_PORT, DeviceId, Identity, Node, NodeOptions, PROTOCOL_VERSION, PeerConn, TrustStore,
    cast::{
        ScreenViewer,
        media::{MediaLibrary, RemoteMedia, cast_media, serve_range},
    },
    discovery::{Discovery, DiscoveryOptions, PeerInfo},
    identity::default_config_dir,
    protocol::{Hello, Msg},
    session::{self, Incoming},
    transfer::{self, Progress, ReceiveOptions, Report, TransferOptions},
};

/// What to do with offers from devices that are not paired yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum UntrustedPolicy {
    /// Emit [`Event::IncomingOffer`] and wait for [`Surge::respond`].
    Ask,
    /// Accept everything (e.g. a kiosk or `surge receive --yes`).
    Accept,
    /// Silently refuse.
    Reject,
}

pub type ScreenHandler = Arc<dyn Fn(PeerConn, ScreenViewer) + Send + Sync>;
pub type MediaHandler = Arc<dyn Fn(PeerConn, Arc<RemoteMedia>) + Send + Sync>;

#[derive(Clone)]
pub struct SurgeConfig {
    pub name: String,
    pub port: u16,
    pub config_dir: PathBuf,
    pub download_dir: PathBuf,
    pub untrusted: UntrustedPolicy,
    /// Pair (trust) a device automatically after the user accepts its offer.
    pub trust_on_accept: bool,
    pub discovery: DiscoveryOptions,
    pub node: NodeOptions,
    pub transfer: TransferOptions,
    pub on_screen: Option<ScreenHandler>,
    pub on_media: Option<MediaHandler>,
    /// Use an in-memory identity instead of the persisted one.
    pub ephemeral_identity: bool,
}

impl Default for SurgeConfig {
    fn default() -> Self {
        let name = hostname();
        Self {
            transfer: TransferOptions { device_name: name.clone(), ..Default::default() },
            name,
            port: DEFAULT_PORT,
            config_dir: default_config_dir(),
            download_dir: dirs::download_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("Surge"),
            untrusted: UntrustedPolicy::Ask,
            trust_on_accept: true,
            discovery: DiscoveryOptions::default(),
            node: NodeOptions::default(),
            on_screen: None,
            on_media: None,
            ephemeral_identity: false,
        }
    }
}

/// Everything a UI needs to render. Serializable for the JSON API / FFI.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    PeerFound { peer: PeerInfoView },
    IncomingOffer {
        request: u64,
        from_id: String,
        from_name: String,
        files: usize,
        total_bytes: u64,
        pairing_code: String,
        trusted: bool,
    },
    TransferStarted { transfer: u64, direction: &'static str, peer: String, total_bytes: u64 },
    /// Sender side: connected to the receiver. For unpaired devices, show
    /// `pairing_code` so the user can compare it with the receiver's screen.
    Connected { transfer: u64, peer_id: String, pairing_code: String, trusted: bool },
    TransferProgress { transfer: u64, done: u64, total: u64 },
    TransferDone { transfer: u64, files: u32, bytes: u64, millis: u64, mbps: f64 },
    TransferFailed { transfer: u64, error: String },
    MediaCastStarted { peer: String, name: String },
    ScreenCastStarted { peer: String, width: u32, height: u32 },
}

#[derive(Clone, Debug, Serialize)]
pub struct PeerInfoView {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub addrs: Vec<String>,
    pub trusted: bool,
}

pub struct Surge {
    pub config: SurgeConfig,
    node: Node,
    discovery: Option<Discovery>,
    trust: Arc<TrustStore>,
    media: Arc<MediaLibrary>,
    events: broadcast::Sender<Event>,
    pending: Mutex<HashMap<u64, oneshot::Sender<bool>>>,
    next_id: AtomicU64,
}

impl Surge {
    /// Bind, advertise, and start serving incoming requests.
    pub async fn start(config: SurgeConfig) -> Result<Arc<Self>> {
        let identity = if config.ephemeral_identity {
            Identity::ephemeral()?
        } else {
            Identity::load_or_create(&config.config_dir)?
        };
        let trust = Arc::new(if config.ephemeral_identity {
            TrustStore::in_memory()
        } else {
            TrustStore::load(&config.config_dir.join("trusted.tsv"))?
        });
        let bind: SocketAddr = ([0, 0, 0, 0], config.port).into();
        let node = match Node::bind(identity.clone(), bind, config.node.clone()) {
            Ok(n) => n,
            // Port busy (another instance): fall back to an ephemeral port;
            // discovery advertises whatever we actually got.
            Err(_) => Node::bind(identity, ([0, 0, 0, 0], 0).into(), config.node.clone())?,
        };
        let port = node.local_addr()?.port();
        let discovery = if config.discovery.mdns || config.discovery.beacon {
            Some(Discovery::start(node.device_id(), &config.name, port, config.discovery.clone()).await?)
        } else {
            None
        };
        let (events, _) = broadcast::channel(1024);
        let surge = Arc::new(Surge {
            config,
            node,
            discovery,
            trust,
            media: MediaLibrary::new(),
            events,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        });
        surge.clone().spawn_accept_loop();
        surge.clone().spawn_discovery_events();
        Ok(surge)
    }

    pub fn device_id(&self) -> DeviceId {
        self.node.device_id()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.node.local_addr()
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    pub fn trust_store(&self) -> &TrustStore {
        &self.trust
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn peers(&self) -> Vec<PeerInfoView> {
        self.discovery
            .as_ref()
            .map(|d| d.peers().into_iter().map(|p| self.view(p)).collect())
            .unwrap_or_default()
    }

    fn view(&self, p: PeerInfo) -> PeerInfoView {
        PeerInfoView {
            trusted: self.trust.is_trusted(&p.id),
            id: p.id.to_string(),
            name: p.name,
            platform: p.platform,
            addrs: p.addrs.iter().map(|a| a.to_string()).collect(),
        }
    }

    /// Answer an [`Event::IncomingOffer`].
    pub fn respond(&self, request: u64, accept: bool) -> bool {
        match self.pending.lock().unwrap().remove(&request) {
            Some(tx) => tx.send(accept).is_ok(),
            None => false,
        }
    }

    /// Resolve `target` (an `ip:port`, a device id / prefix, or a device name)
    /// to a current address and expected device id.
    pub async fn resolve(&self, target: &str) -> Result<(SocketAddr, Option<DeviceId>)> {
        if let Ok(addr) = target.parse::<SocketAddr>() {
            return Ok((addr, None));
        }
        let d = self.discovery.as_ref().ok_or_else(|| anyhow!("discovery disabled; use ip:port"))?;
        let p = d
            .find(target, Duration::from_secs(5))
            .await
            .ok_or_else(|| anyhow!("no device named '{target}' found on the network"))?;
        let addr = *p.addrs.first().ok_or_else(|| anyhow!("device has no address"))?;
        Ok((addr, Some(p.id)))
    }

    /// Send files/folders to `target`, reconnecting and resuming on drops.
    pub async fn send(&self, target: &str, paths: &[PathBuf]) -> Result<Report> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let progress = Progress::new();
        let (addr, expect) = self.resolve(target).await?;
        let target = target.to_string();
        let _ = self.events.send(Event::TransferStarted {
            transfer: id,
            direction: "send",
            peer: target.clone(),
            total_bytes: 0,
        });
        let ticker = self.spawn_progress(id, progress.clone());
        let mut first = Some((addr, expect));
        let (events, trust) = (self.events.clone(), self.trust.clone());
        let on_connect = move |pc: &PeerConn| {
            let _ = events.send(Event::Connected {
                transfer: id,
                peer_id: pc.peer_id.to_string(),
                pairing_code: pc.pairing_code.clone(),
                trusted: trust.is_trusted(&pc.peer_id),
            });
        };
        let res = transfer::send_with_retry(
            &self.node,
            || {
                let first = first.take();
                let target = target.clone();
                async move {
                    match first {
                        Some(f) => Ok(f),
                        None => self.resolve(&target).await,
                    }
                }
            },
            &on_connect,
            paths,
            &self.config.transfer,
            &progress,
            Duration::from_secs(600),
        )
        .await;
        ticker.abort();
        self.emit_result(id, &res);
        res
    }

    /// Cast a media file to `target`; returns when the viewer stops.
    pub async fn cast_media(&self, target: &str, path: &std::path::Path) -> Result<()> {
        let (addr, expect) = self.resolve(target).await?;
        let pc = match expect {
            Some(id) => self.node.connect_to(addr, id).await?,
            None => self.node.connect(addr).await?,
        };
        // Serve range requests that the viewer sends back on this connection.
        let me = self.self_arc_handler();
        tokio::spawn(session::serve(pc.clone(), me));
        cast_media(&pc, &self.media, path, self.hello()).await
    }

    /// Open a connection to `target` (for screen casting from the platform layer).
    pub async fn connect(&self, target: &str) -> Result<PeerConn> {
        let (addr, expect) = self.resolve(target).await?;
        match expect {
            Some(id) => self.node.connect_to(addr, id).await,
            None => self.node.connect(addr).await,
        }
    }

    pub fn hello(&self) -> Hello {
        Hello { name: self.config.name.clone(), platform: crate::platform().into(), version: PROTOCOL_VERSION }
    }

    fn self_arc_handler(&self) -> impl Fn(Incoming) -> futures::future::BoxFuture<'static, Result<()>> + Send + Sync + 'static {
        let media = self.media.clone();
        move |inc: Incoming| {
            let media = media.clone();
            Box::pin(async move {
                match inc.first {
                    Msg::MediaRange { .. } => serve_range(inc, &media).await,
                    _ => Ok(()),
                }
            })
        }
    }

    fn spawn_progress(&self, id: u64, p: Arc<Progress>) -> tokio::task::JoinHandle<()> {
        let events = self.events.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_millis(250));
            loop {
                t.tick().await;
                let (done, total) = p.snapshot();
                let _ = events.send(Event::TransferProgress { transfer: id, done, total });
            }
        })
    }

    fn emit_result(&self, id: u64, res: &Result<Report>) {
        let ev = match res {
            Ok(r) => Event::TransferDone {
                transfer: id,
                files: r.files,
                bytes: r.total_bytes,
                millis: r.elapsed.as_millis() as u64,
                mbps: r.mbps(),
            },
            Err(e) => Event::TransferFailed { transfer: id, error: format!("{e:#}") },
        };
        let _ = self.events.send(ev);
    }

    fn spawn_discovery_events(self: Arc<Self>) {
        let Some(d) = &self.discovery else { return };
        let mut rx = d.subscribe();
        let weak = Arc::downgrade(&self);
        tokio::spawn(async move {
            while let Ok(p) = rx.recv().await {
                let Some(s) = weak.upgrade() else { break };
                let _ = s.events.send(Event::PeerFound { peer: s.view(p) });
            }
        });
    }

    fn spawn_accept_loop(self: Arc<Self>) {
        let weak = Arc::downgrade(&self);
        let node = self.node.clone();
        tokio::spawn(async move {
            while let Some(conn) = node.accept().await {
                let Ok(pc) = conn else { continue };
                let Some(s) = weak.upgrade() else { break };
                tokio::spawn(session::serve(pc, move |inc| {
                    let s = s.clone();
                    async move { s.handle(inc).await }
                }));
            }
        });
    }

    async fn handle(self: Arc<Self>, inc: Incoming) -> Result<()> {
        match &inc.first {
            Msg::Offer(_) => self.handle_offer(inc).await,
            Msg::MediaRange { .. } => serve_range(inc, &self.media).await,
            Msg::CastMedia(info) => {
                let Some(h) = self.config.on_media.clone() else {
                    return decline(inc, "media casting not supported here").await;
                };
                let name = info.name.clone();
                let peer = inc.peer.clone();
                let (media, _ctl) = RemoteMedia::accept(inc).await?;
                let _ = self.events.send(Event::MediaCastStarted { peer: peer.peer_id.short(), name });
                h(peer, media);
                Ok(())
            }
            Msg::CastScreen(p) => {
                let Some(h) = self.config.on_screen.clone() else {
                    return decline(inc, "screen casting not supported here").await;
                };
                let (w, hgt) = (p.width, p.height);
                let peer = inc.peer.clone();
                let viewer = ScreenViewer::accept(inc).await?;
                let _ = self
                    .events
                    .send(Event::ScreenCastStarted { peer: peer.peer_id.short(), width: w, height: hgt });
                h(peer, viewer);
                Ok(())
            }
            Msg::Ping => {
                let mut send = inc.send;
                crate::frame::write_msg(&mut send, &Msg::Pong).await?;
                let _ = send.finish();
                Ok(())
            }
            other => bail!("unsupported request {other:?}"),
        }
    }

    async fn handle_offer(self: Arc<Self>, inc: Incoming) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let progress = Progress::new();
        let mut opts = ReceiveOptions::new(&self.config.download_dir);
        let me = Arc::downgrade(&self);
        opts.decide = Some(Arc::new(move |peer: &PeerConn, offer: &crate::protocol::Offer| {
            let me = me.clone();
            let peer = peer.clone();
            let offer = offer.clone();
            Box::pin(async move {
                let Some(s) = me.upgrade() else { return false };
                s.decide(id, &peer, &offer).await
            })
        }));
        let ticker = self.spawn_progress(id, progress.clone());
        let res = transfer::receive_offer(inc, &opts, progress.clone()).await;
        ticker.abort();
        if !matches!(&res, Err(e) if e.is::<transfer::Rejected>()) {
            self.emit_result(id, &res);
        }
        res.map(|_| ())
    }

    async fn decide(&self, id: u64, peer: &PeerConn, offer: &crate::protocol::Offer) -> bool {
        let trusted = self.trust.is_trusted(&peer.peer_id);
        let accept = if trusted {
            true
        } else {
            match self.config.untrusted {
                UntrustedPolicy::Accept => true,
                UntrustedPolicy::Reject => false,
                UntrustedPolicy::Ask => {
                    let (tx, rx) = oneshot::channel();
                    self.pending.lock().unwrap().insert(id, tx);
                    let _ = self.events.send(Event::IncomingOffer {
                        request: id,
                        from_id: peer.peer_id.to_string(),
                        from_name: offer.from.name.clone(),
                        files: offer.files.iter().filter(|f| !f.is_dir).count(),
                        total_bytes: offer.total_bytes(),
                        pairing_code: peer.pairing_code.clone(),
                        trusted,
                    });
                    let r = tokio::time::timeout(Duration::from_secs(120), rx).await;
                    self.pending.lock().unwrap().remove(&id);
                    matches!(r, Ok(Ok(true)))
                }
            }
        };
        if accept {
            if !trusted && self.config.trust_on_accept {
                let _ = self.trust.trust(peer.peer_id, &offer.from.name);
            }
            let _ = self.events.send(Event::TransferStarted {
                transfer: id,
                direction: "receive",
                peer: offer.from.name.clone(),
                total_bytes: offer.total_bytes(),
            });
        }
        accept
    }
}

async fn decline(inc: Incoming, reason: &str) -> Result<()> {
    let mut send = inc.send;
    crate::frame::write_msg(&mut send, &Msg::Reject { reason: reason.into() }).await?;
    let _ = send.finish();
    Ok(())
}

/// Best-effort friendly device name.
pub fn hostname() -> String {
    std::env::var("SURGE_NAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}-device", crate::platform()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dir: &std::path::Path, policy: UntrustedPolicy) -> SurgeConfig {
        SurgeConfig {
            name: "test".into(),
            port: 0,
            config_dir: dir.join("cfg"),
            download_dir: dir.join("dl"),
            untrusted: policy,
            discovery: DiscoveryOptions { mdns: false, beacon: false, beacon_port: 0 },
            ephemeral_identity: true,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ask_then_accept_then_trusted() {
        let d = tempfile::tempdir().unwrap();
        let rx_svc = Surge::start(cfg(d.path(), UntrustedPolicy::Ask)).await.unwrap();
        let tx_svc = Surge::start(cfg(&d.path().join("s"), UntrustedPolicy::Ask)).await.unwrap();
        let file = d.path().join("hello.txt");
        std::fs::write(&file, b"hi there").unwrap();
        let addr = format!("127.0.0.1:{}", rx_svc.local_addr().unwrap().port());

        let mut ev = rx_svc.subscribe();
        let svc = rx_svc.clone();
        let answer = tokio::spawn(async move {
            loop {
                if let Ok(Event::IncomingOffer { request, pairing_code, .. }) = ev.recv().await {
                    assert_eq!(pairing_code.len(), 6);
                    assert!(svc.respond(request, true));
                    return;
                }
            }
        });
        let r = tx_svc.send(&addr, std::slice::from_ref(&file)).await.unwrap();
        answer.await.unwrap();
        assert_eq!(r.files, 1);
        assert_eq!(std::fs::read(d.path().join("dl/hello.txt")).unwrap(), b"hi there");
        // Now paired: a second send needs no prompt.
        assert!(rx_svc.trust_store().is_trusted(&tx_svc.device_id()));
        tx_svc.send(&addr, &[file]).await.unwrap();
        assert!(d.path().join("dl/hello (1).txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reject_policy_refuses() {
        let d = tempfile::tempdir().unwrap();
        let rx_svc = Surge::start(cfg(d.path(), UntrustedPolicy::Reject)).await.unwrap();
        let tx_svc = Surge::start(cfg(&d.path().join("s"), UntrustedPolicy::Ask)).await.unwrap();
        let file = d.path().join("x.bin");
        std::fs::write(&file, b"x").unwrap();
        let addr = format!("127.0.0.1:{}", rx_svc.local_addr().unwrap().port());
        let err = tx_svc.send(&addr, &[file]).await.unwrap_err();
        assert!(err.is::<transfer::Rejected>());
    }
}
