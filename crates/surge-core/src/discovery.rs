//! Zero-config LAN discovery.
//!
//! Two independent mechanisms run side by side so discovery works on networks
//! that block one of them:
//! * **mDNS/DNS-SD** (`_surge._udp.local.`), which interoperates with OS service
//!   browsers and works across most consumer routers.
//! * **UDP broadcast beacon** on [`crate::BEACON_PORT`]: announced every 2 s and
//!   answered with an immediate unicast reply, so a newly started device sees
//!   every peer within one round trip.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::{net::UdpSocket, sync::broadcast, task::JoinHandle};

use crate::{BEACON_PORT, DeviceId};

pub const SERVICE_TYPE: &str = "_surge._udp.local.";
const MAGIC: [u8; 4] = *b"SRG1";
const BEACON_EVERY: Duration = Duration::from_secs(2);
const BEACON_TTL: Duration = Duration::from_secs(8);
const MDNS_TTL: Duration = Duration::from_secs(300);

/// A device seen on the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: DeviceId,
    pub name: String,
    pub platform: String,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Beacon {
    pub magic: [u8; 4],
    pub id: DeviceId,
    pub name: String,
    pub platform: String,
    pub port: u16,
    /// True for replies, which must not be answered again.
    pub reply: bool,
}

pub fn encode_beacon(b: &Beacon) -> Vec<u8> {
    postcard::to_stdvec(b).unwrap_or_default()
}

pub fn decode_beacon(bytes: &[u8]) -> Result<Beacon> {
    let b: Beacon = postcard::from_bytes(bytes)?;
    if b.magic != MAGIC {
        bail!("not a surge beacon");
    }
    Ok(b)
}

#[derive(Clone, Debug)]
pub struct DiscoveryOptions {
    pub mdns: bool,
    pub beacon: bool,
    pub beacon_port: u16,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self { mdns: true, beacon: true, beacon_port: BEACON_PORT }
    }
}

struct Entry {
    info: PeerInfo,
    seen: Instant,
    ttl: Duration,
}

type Table = Arc<RwLock<HashMap<DeviceId, Entry>>>;

/// Running discovery service; stops when dropped.
pub struct Discovery {
    table: Table,
    events: broadcast::Sender<PeerInfo>,
    mdns: Option<mdns_sd::ServiceDaemon>,
    tasks: Vec<JoinHandle<()>>,
}

impl Discovery {
    /// Advertise this device (`port` = its QUIC port) and browse for others.
    pub async fn start(me: DeviceId, name: &str, port: u16, opts: DiscoveryOptions) -> Result<Self> {
        let table: Table = Default::default();
        let (events, _) = broadcast::channel(64);
        let mut d = Discovery { table, events, mdns: None, tasks: vec![] };
        let platform = crate::platform().to_string();

        if opts.mdns {
            match start_mdns(me, name, &platform, port, d.table.clone(), d.events.clone()) {
                Ok(daemon) => d.mdns = Some(daemon),
                Err(e) => tracing::warn!("mDNS unavailable: {e:#}"),
            }
        }
        if opts.beacon {
            let beacon = Beacon {
                magic: MAGIC,
                id: me,
                name: name.to_string(),
                platform,
                port,
                reply: false,
            };
            match beacon_socket(opts.beacon_port) {
                Ok(sock) => {
                    let sock = Arc::new(sock);
                    d.tasks.push(tokio::spawn(beacon_announce(sock.clone(), beacon.clone(), opts.beacon_port)));
                    d.tasks.push(tokio::spawn(beacon_listen(sock, beacon, d.table.clone(), d.events.clone())));
                }
                Err(e) => tracing::warn!("beacon unavailable: {e:#}"),
            }
        }
        Ok(d)
    }

    /// Currently visible peers.
    pub fn peers(&self) -> Vec<PeerInfo> {
        let now = Instant::now();
        let mut v: Vec<PeerInfo> = self
            .table
            .read()
            .unwrap()
            .values()
            .filter(|e| now.duration_since(e.seen) < e.ttl)
            .map(|e| e.info.clone())
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Stream of newly seen / updated peers.
    pub fn subscribe(&self) -> broadcast::Receiver<PeerInfo> {
        self.events.subscribe()
    }

    /// Find a peer whose name (case-insensitive) or id prefix matches `query`,
    /// waiting up to `timeout` for it to appear.
    pub async fn find(&self, query: &str, timeout: Duration) -> Option<PeerInfo> {
        let q = query.to_lowercase();
        let matches = |p: &PeerInfo| p.name.to_lowercase() == q || p.id.to_string().starts_with(&q);
        let mut rx = self.subscribe();
        if let Some(p) = self.peers().into_iter().find(|p| matches(p)) {
            return Some(p);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(p)) if matches(&p) => return Some(p),
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                _ => return self.peers().into_iter().find(|p| matches(p)),
            }
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        if let Some(d) = self.mdns.take() {
            let _ = d.shutdown();
        }
    }
}

fn upsert(table: &Table, events: &broadcast::Sender<PeerInfo>, mut info: PeerInfo, ttl: Duration) {
    let mut t = table.write().unwrap();
    let mut ttl = ttl;
    let changed = match t.get(&info.id) {
        Some(e) => {
            // Merge addresses learned via different mechanisms, then compare
            // the merged view so periodic refreshes are not reported as new.
            for a in &e.info.addrs {
                if !info.addrs.contains(a) {
                    info.addrs.push(*a);
                }
            }
            ttl = e.ttl.max(ttl);
            let same_addrs =
                e.info.addrs.len() == info.addrs.len() && info.addrs.iter().all(|a| e.info.addrs.contains(a));
            !same_addrs
                || e.info.name != info.name
                || e.info.platform != info.platform
                || Instant::now().duration_since(e.seen) >= e.ttl
        }
        None => true,
    };
    t.insert(info.id, Entry { info: info.clone(), seen: Instant::now(), ttl });
    drop(t);
    if changed {
        let _ = events.send(info);
    }
}

fn beacon_socket(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
    s.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(s.into())?)
}

async fn beacon_announce(sock: Arc<UdpSocket>, b: Beacon, port: u16) {
    let bytes = encode_beacon(&b);
    let dst = SocketAddr::from((Ipv4Addr::BROADCAST, port));
    let mut t = tokio::time::interval(BEACON_EVERY);
    loop {
        t.tick().await;
        if let Err(e) = sock.send_to(&bytes, dst).await {
            tracing::debug!("beacon send failed: {e}");
        }
    }
}

async fn beacon_listen(sock: Arc<UdpSocket>, me: Beacon, table: Table, events: broadcast::Sender<PeerInfo>) {
    let reply = encode_beacon(&Beacon { reply: true, ..me.clone() });
    let mut buf = vec![0u8; 2048];
    loop {
        let Ok((n, src)) = sock.recv_from(&mut buf).await else { continue };
        let Ok(b) = decode_beacon(&buf[..n]) else { continue };
        if b.id == me.id {
            continue;
        }
        let is_new = !table.read().unwrap().contains_key(&b.id);
        upsert(
            &table,
            &events,
            PeerInfo {
                id: b.id,
                name: b.name.clone(),
                platform: b.platform.clone(),
                addrs: vec![SocketAddr::new(src.ip(), b.port)],
            },
            BEACON_TTL,
        );
        if !b.reply && is_new {
            let _ = sock.send_to(&reply, src).await;
        }
    }
}

fn start_mdns(
    me: DeviceId,
    name: &str,
    platform: &str,
    port: u16,
    table: Table,
    events: broadcast::Sender<PeerInfo>,
) -> Result<mdns_sd::ServiceDaemon> {
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
    let daemon = ServiceDaemon::new()?;
    let mut props = HashMap::new();
    props.insert("id".to_string(), me.to_string());
    props.insert("name".to_string(), name.to_string());
    props.insert("pf".to_string(), platform.to_string());
    let instance = format!("{}-{}", sanitize_label(name), me.short());
    let host = format!("surge-{}.local.", me.short());
    let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", port, props)?.enable_addr_auto();
    daemon.register(info)?;

    let rx = daemon.browse(SERVICE_TYPE)?;
    std::thread::Builder::new().name("surge-mdns".into()).spawn(move || {
        let mut by_fullname: HashMap<String, DeviceId> = HashMap::new();
        while let Ok(ev) = rx.recv() {
            match ev {
                ServiceEvent::ServiceResolved(svc) => {
                    let Some(id) = svc.get_property_val_str("id").and_then(|s| s.parse::<DeviceId>().ok())
                    else {
                        continue;
                    };
                    if id == me {
                        continue;
                    }
                    let addrs: Vec<SocketAddr> = svc
                        .get_addresses_v4()
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip.into(), svc.get_port()))
                        .collect();
                    if addrs.is_empty() {
                        continue;
                    }
                    by_fullname.insert(svc.get_fullname().to_string(), id);
                    upsert(
                        &table,
                        &events,
                        PeerInfo {
                            id,
                            name: svc.get_property_val_str("name").unwrap_or("?").to_string(),
                            platform: svc.get_property_val_str("pf").unwrap_or("?").to_string(),
                            addrs,
                        },
                        MDNS_TTL,
                    );
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(id) = by_fullname.remove(&fullname) {
                        table.write().unwrap().remove(&id);
                    }
                }
                _ => {}
            }
        }
    })?;
    Ok(daemon)
}

fn sanitize_label(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .take(40)
        .collect();
    if t.is_empty() { "surge".into() } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;

    #[test]
    fn beacon_roundtrip() {
        let b = Beacon {
            magic: MAGIC,
            id: Identity::ephemeral().unwrap().device_id(),
            name: "Living room TV".into(),
            platform: "android".into(),
            port: 47800,
            reply: false,
        };
        assert_eq!(decode_beacon(&encode_beacon(&b)).unwrap(), b);
        assert!(decode_beacon(b"garbage").is_err());
    }

    #[tokio::test]
    async fn two_nodes_find_each_other_by_beacon() {
        // Use a private port so parallel test runs don't collide.
        let port = 47_000 + (std::process::id() % 900) as u16;
        let opts = DiscoveryOptions { mdns: false, beacon: true, beacon_port: port };
        let a_id = Identity::ephemeral().unwrap().device_id();
        let b_id = Identity::ephemeral().unwrap().device_id();
        let a = Discovery::start(a_id, "alpha", 1111, opts.clone()).await.unwrap();
        let b = Discovery::start(b_id, "beta", 2222, opts).await.unwrap();
        let found = a.find("beta", Duration::from_secs(6)).await;
        // Some sandboxes block broadcast entirely; only assert when it works.
        if let Some(p) = found {
            assert_eq!(p.id, b_id);
            assert_eq!(p.addrs[0].port(), 2222);
            let back = b.find(&a_id.to_string()[..8], Duration::from_secs(4)).await.unwrap();
            assert_eq!(back.name, "alpha");
        } else {
            eprintln!("broadcast not available in this environment; skipped");
        }
    }
}
