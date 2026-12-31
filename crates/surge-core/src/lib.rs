//! # surge-core
//!
//! The shared engine behind every Surge app (desktop, mobile, TV, CLI).
//!
//! * [`identity`]  – per-device certificate; the device id is a hash of it.
//! * [`transport`] – tuned QUIC endpoint (BBR, big windows, keepalive, migration).
//! * [`session`]   – per-connection router that multiplexes transfers and casts.
//! * [`transfer`]  – parallel, resumable, hash-verified file transfer.
//! * [`discovery`] – zero-config LAN discovery (mDNS + UDP beacon).
//! * [`cast`]      – screen-cast frame/input protocol and media casting.
//! * [`trust`]     – paired-device store.
//! * [`service`]   – high-level embeddable API used by every front-end.

pub mod cast;
pub mod discovery;
pub mod frame;
pub mod identity;
pub mod protocol;
pub mod service;
pub mod session;
pub mod transfer;
pub mod transport;
pub mod trust;

pub use identity::{DeviceId, Identity};
pub use transport::{Node, NodeOptions, PeerConn};
pub use trust::TrustStore;

/// ALPN protocol id; bumped on incompatible wire changes.
pub const ALPN: &[u8] = b"surge/1";
/// Protocol version exchanged in `Hello`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Default QUIC port.
pub const DEFAULT_PORT: u16 = 47800;
/// Default UDP discovery beacon port.
pub const BEACON_PORT: u16 = 47801;

/// Short platform tag used in discovery and hello messages.
pub fn platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    }
}
