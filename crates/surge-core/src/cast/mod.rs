//! Casting: live screen mirroring and media casting.
//!
//! ## Screen
//! The source opens a bi stream with `Msg::CastScreen(params)`. After
//! `CastAccepted`, the source → viewer direction carries encoded access units
//! (`FrameHeader` + bytes). The viewer → source direction carries control:
//! `Input`, `RequestKeyframe`, `Bitrate`, `Stop`.
//!
//! Latency control: [`ScreenSender`] holds a tiny queue of 2 frames. If the
//! network can't keep up, pending delta frames are dropped and the encoder is
//! asked for a keyframe, so the viewer always shows the newest picture and
//! never builds up a buffer.
//!
//! ## Media
//! See [`media`]: the viewer pulls byte ranges of the original file on demand
//! and plays them with any native player via a local HTTP endpoint. Nothing is
//! transcoded, so quality is the original and seeking is instant.

pub mod http;
pub mod media;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, bail};
use quinn::{RecvStream, SendStream};
use tokio::sync::mpsc;

use crate::{
    frame::{read_msg, read_msg_opt, write_msg},
    protocol::{FrameHeader, InputEvent, Msg, ScreenParams},
    session::Incoming,
    transport::PeerConn,
};

/// One encoded video access unit.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub pts_us: u64,
    pub keyframe: bool,
    pub config: bool,
    pub data: bytes::Bytes,
}

/// Write one frame: header frame followed by the raw bytes.
pub async fn send_frame(s: &mut SendStream, f: &VideoFrame) -> Result<()> {
    let h = FrameHeader { pts_us: f.pts_us, keyframe: f.keyframe, config: f.config, len: f.data.len() as u32 };
    write_msg(s, &h).await?;
    s.write_all(&f.data).await?;
    Ok(())
}

/// Read one frame; `None` when the source ended the stream.
pub async fn recv_frame(r: &mut RecvStream) -> Result<Option<VideoFrame>> {
    let Some(h) = read_msg_opt::<_, FrameHeader>(r).await? else { return Ok(None) };
    if h.len as usize > 64 << 20 {
        bail!("frame too large");
    }
    let mut data = vec![0u8; h.len as usize];
    r.read_exact(&mut data).await?;
    Ok(Some(VideoFrame { pts_us: h.pts_us, keyframe: h.keyframe, config: h.config, data: data.into() }))
}

/// Control messages flowing back from the viewer to the source.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewerControl {
    Input(InputEvent),
    RequestKeyframe,
    Bitrate(u32),
    Stop,
}

/// Source side of a screen cast.
pub struct ScreenSender {
    tx: mpsc::Sender<VideoFrame>,
    need_keyframe: Arc<AtomicBool>,
    waiting_for_key: bool,
    /// Control events from the viewer (input, keyframe requests…).
    pub control: mpsc::UnboundedReceiver<ViewerControl>,
}

impl ScreenSender {
    /// Offer a cast to `peer` and wait for the viewer to accept.
    pub async fn start(peer: &PeerConn, params: ScreenParams) -> Result<Self> {
        let (mut send, mut recv) = peer.conn.open_bi().await?;
        write_msg(&mut send, &Msg::CastScreen(params)).await?;
        match read_msg(&mut recv).await? {
            Msg::CastAccepted => {}
            Msg::Reject { reason } => bail!("viewer declined: {reason}"),
            other => bail!("unexpected reply {other:?}"),
        }
        let need_keyframe = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel::<VideoFrame>(2);
        tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                if send_frame(&mut send, &f).await.is_err() {
                    break;
                }
            }
            let _ = send.finish();
        });
        let (ctl_tx, control) = mpsc::unbounded_channel();
        let nk = need_keyframe.clone();
        tokio::spawn(async move {
            while let Ok(Some(m)) = read_msg_opt::<_, Msg>(&mut recv).await {
                let c = match m {
                    Msg::Input(e) => ViewerControl::Input(e),
                    Msg::RequestKeyframe => {
                        nk.store(true, Ordering::Relaxed);
                        ViewerControl::RequestKeyframe
                    }
                    Msg::Bitrate { kbps } => ViewerControl::Bitrate(kbps),
                    Msg::Stop => ViewerControl::Stop,
                    _ => continue,
                };
                if ctl_tx.send(c).is_err() {
                    break;
                }
            }
            let _ = ctl_tx.send(ViewerControl::Stop);
        });
        Ok(Self { tx, need_keyframe, waiting_for_key: false, control })
    }

    /// Queue a frame without ever blocking the capture/encode loop.
    /// Returns `false` if it was dropped (the encoder should emit a keyframe).
    pub fn push(&mut self, f: VideoFrame) -> bool {
        if self.waiting_for_key && !(f.keyframe || f.config) {
            return false;
        }
        match self.tx.try_send(f) {
            Ok(()) => {
                self.waiting_for_key = false;
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.waiting_for_key = true;
                self.need_keyframe.store(true, Ordering::Relaxed);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// True once since the last call if the encoder should produce an IDR frame.
    pub fn take_keyframe_request(&self) -> bool {
        self.need_keyframe.swap(false, Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Viewer side of a screen cast.
pub struct ScreenViewer {
    pub params: ScreenParams,
    frames: RecvStream,
    ctl: SendStream,
}

impl ScreenViewer {
    /// Accept an incoming `CastScreen` request.
    pub async fn accept(inc: Incoming) -> Result<Self> {
        let Incoming { first, mut send, recv, .. } = inc;
        let Msg::CastScreen(params) = first else { bail!("not a screen cast") };
        write_msg(&mut send, &Msg::CastAccepted).await?;
        Ok(Self { params, frames: recv, ctl: send })
    }

    pub async fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        recv_frame(&mut self.frames).await
    }

    pub async fn send_control(&mut self, c: ViewerControl) -> Result<()> {
        let m = match c {
            ViewerControl::Input(e) => Msg::Input(e),
            ViewerControl::RequestKeyframe => Msg::RequestKeyframe,
            ViewerControl::Bitrate(kbps) => Msg::Bitrate { kbps },
            ViewerControl::Stop => Msg::Stop,
        };
        write_msg(&mut self.ctl, &m).await
    }

    /// Split into independent frame-reader and control-writer halves.
    pub fn split(self) -> (ScreenParams, RecvStream, SendStream) {
        (self.params, self.frames, self.ctl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Identity, Node,
        protocol::{Codec, Hello, TouchAction},
        session,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_frames_and_input_roundtrip() {
        let local = "127.0.0.1:0".parse().unwrap();
        let viewer = Node::bind(Identity::ephemeral().unwrap(), local, Default::default()).unwrap();
        let source = Node::bind(Identity::ephemeral().unwrap(), local, Default::default()).unwrap();
        let (got_tx, mut got_rx) = mpsc::unbounded_channel();
        let v = viewer.clone();
        tokio::spawn(async move {
            let pc = v.accept().await.unwrap().unwrap();
            session::serve(pc, move |inc| {
                let got_tx = got_tx.clone();
                async move {
                    let mut sv = ScreenViewer::accept(inc).await?;
                    sv.send_control(ViewerControl::Input(InputEvent::Touch {
                        action: TouchAction::Down,
                        pointer: 0,
                        x: 0.5,
                        y: 0.25,
                    }))
                    .await?;
                    while let Some(f) = sv.next_frame().await? {
                        got_tx.send(f).unwrap();
                    }
                    Ok(())
                }
            })
            .await
        });

        let pc = source.connect(viewer.local_addr().unwrap()).await.unwrap();
        let params = ScreenParams {
            from: Hello { name: "phone".into(), platform: "android".into(), version: 1 },
            codec: Codec::H264,
            width: 1080,
            height: 2400,
            fps: 60,
            bitrate_kbps: 12_000,
            controllable: true,
        };
        let mut s = ScreenSender::start(&pc, params).await.unwrap();
        let first = VideoFrame { pts_us: 0, keyframe: true, config: false, data: vec![1u8; 5000].into() };
        assert!(s.push(first.clone()));
        let ctl = s.control.recv().await.unwrap();
        assert!(matches!(ctl, ViewerControl::Input(InputEvent::Touch { x, .. }) if x == 0.5));
        let got = got_rx.recv().await.unwrap();
        assert_eq!(got.data, first.data);
        assert!(got.keyframe);
    }
}
