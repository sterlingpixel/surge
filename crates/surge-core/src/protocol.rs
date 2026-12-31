//! Wire messages. Every control frame is a [`Msg`] (see [`crate::frame`]).
//!
//! Stream layout on one QUIC connection:
//! * **bi streams** – opened by an initiator; the first `Msg` states the purpose
//!   (`Offer`, `CastScreen`, `CastMedia`, `MediaRange`, `Ping`).
//! * **uni streams** – bulk transfer data; first frame is [`DataHello`], then a
//!   sequence of `ChunkHeader` frames each followed by `len` raw bytes and a
//!   32-byte BLAKE3 trailer of those bytes.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub name: String,
    pub platform: String,
    pub version: u32,
}

/// One entry in a transfer offer. `path` is relative and `/`-separated.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// Deterministic for (sender, file set) so a retried offer resumes.
    pub transfer_id: [u8; 16],
    pub from: Hello,
    pub chunk_size: u32,
    pub files: Vec<FileEntry>,
}

impl Offer {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Receiver's answer: per-file bitmap (u64 words) of chunks it already has.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Accept {
    pub have: Vec<Vec<u64>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    Av1,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScreenParams {
    pub from: Hello,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Whether the source accepts input events (false on iOS).
    pub controllable: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MediaInfo {
    pub from: Hello,
    pub media_id: [u8; 16],
    pub name: String,
    pub size: u64,
    pub mime: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchAction {
    Down,
    Move,
    Up,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Back,
    Home,
    Recents,
    Power,
    VolumeUp,
    VolumeDown,
    PlayPause,
}

/// Remote-control input. Coordinates are normalized to 0.0..=1.0 so they
/// survive any scaling between source and viewer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum InputEvent {
    Touch { action: TouchAction, pointer: u8, x: f32, y: f32 },
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
    Key { code: u32, down: bool, mods: u8 },
    Text(String),
    Nav(NavKey),
    Clipboard(String),
}

/// Header of one encoded video access unit on a screen-cast stream.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub pts_us: u64,
    pub keyframe: bool,
    /// Codec config (SPS/PPS/VPS) rather than picture data.
    pub config: bool,
    pub len: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Msg {
    Hello(Hello),
    Ping,
    Pong,

    // ---- transfer ----
    Offer(Offer),
    Accept(Accept),
    Reject { reason: String },
    /// Sender has pushed every missing chunk over `streams` data streams in
    /// total (cumulative across resend rounds of this transfer).
    SenderDone { streams: u32 },
    /// Receiver verified and saved everything.
    Complete { files: u32, bytes: u64 },
    /// Receiver is missing chunks (e.g. hash mismatch); sender should resend.
    Missing { have: Vec<Vec<u64>> },

    // ---- cast ----
    CastScreen(ScreenParams),
    CastMedia(MediaInfo),
    CastAccepted,
    MediaRange { media_id: [u8; 16], offset: u64, len: u64 },
    RequestKeyframe,
    Bitrate { kbps: u32 },
    Input(InputEvent),
    Stop,
}

/// First frame of every transfer data (uni) stream.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataHello {
    pub transfer_id: [u8; 16],
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHeader {
    pub file: u32,
    pub index: u64,
    pub len: u32,
}
