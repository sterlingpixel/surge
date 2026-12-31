//! `surge mirror`: desktop screen capture → H.264 (ffmpeg, zero-latency) →
//! access-unit framing → [`ScreenSender`].
//!
//! Mobile platforms use native capture + hardware encoders instead (Android
//! MediaProjection/MediaCodec, iOS ReplayKit/VideoToolbox) feeding the same
//! `ScreenSender` through the FFI layer.

use std::process::Stdio;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use surge_core::{
    cast::{ScreenSender, VideoFrame, ViewerControl},
    protocol::{Codec, ScreenParams},
    service::Surge,
};
use tokio::{io::AsyncReadExt, process::Command};

fn capture_args(fps: u32) -> Vec<String> {
    let fps = fps.to_string();
    let v: Vec<&str> = if cfg!(target_os = "linux") {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
        return ["-f", "x11grab", "-framerate", &fps, "-draw_mouse", "1", "-i", &display]
            .iter()
            .map(|s| s.to_string())
            .collect();
    } else if cfg!(target_os = "macos") {
        vec!["-f", "avfoundation", "-capture_cursor", "1", "-framerate", &fps, "-i", "1:none"]
    } else {
        vec!["-f", "gdigrab", "-framerate", &fps, "-draw_mouse", "1", "-i", "desktop"]
    };
    v.into_iter().map(String::from).collect()
}

pub async fn run(s: &Surge, to: &str, fps: u32, kbps: u32) -> Result<()> {
    let pc = s.connect(to).await?;
    let params = ScreenParams {
        from: s.hello(),
        codec: Codec::H264,
        width: 0,
        height: 0,
        fps,
        bitrate_kbps: kbps,
        controllable: false,
    };
    let mut sender = ScreenSender::start(&pc, params).await.context("starting cast")?;
    println!("Mirroring to {to} (Ctrl-C to stop)…");

    let mut child = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-nostdin"])
        .args(capture_args(fps))
        .args([
            "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-pix_fmt", "yuv420p", "-c:v", "libx264",
            "-preset", "ultrafast", "-tune", "zerolatency", "-bf", "0",
        ])
        .args(["-g", &fps.to_string(), "-b:v", &format!("{kbps}k"), "-maxrate", &format!("{kbps}k")])
        .args(["-bufsize", &format!("{}k", kbps / 2), "-x264-params", "aud=1:repeat-headers=1"])
        .args(["-f", "h264", "-"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("ffmpeg not found — install ffmpeg to mirror a desktop screen")?;
    let mut out = child.stdout.take().unwrap();
    let mut splitter = AuSplitter::default();
    let mut buf = vec![0u8; 256 << 10];
    let start = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            c = sender.control.recv() => if matches!(c, None | Some(ViewerControl::Stop)) { break },
            n = out.read(&mut buf) => {
                let n = n?;
                if n == 0 { break }
                for (data, key) in splitter.push(&buf[..n]) {
                    let f = VideoFrame { pts_us: start.elapsed().as_micros() as u64, keyframe: key, config: false, data };
                    sender.push(f);
                }
            }
        }
        if sender.is_closed() {
            break;
        }
    }
    let _ = child.kill().await;
    if sender.is_closed() {
        bail!("viewer disconnected");
    }
    Ok(())
}

/// Splits an Annex-B H.264 byte stream into access units on AUD NAL units
/// (ffmpeg is told to emit them), flagging units that contain an IDR slice.
#[derive(Default)]
pub struct AuSplitter {
    buf: Vec<u8>,
    scanned: usize,
    key: bool,
}

impl AuSplitter {
    pub fn push(&mut self, data: &[u8]) -> Vec<(Bytes, bool)> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut au_start = 0usize;
        let mut i = self.scanned.max(1);
        while i + 3 < self.buf.len() {
            if self.buf[i] == 0 && self.buf[i + 1] == 0 && self.buf[i + 2] == 1 {
                let nal = self.buf[i + 3] & 0x1f;
                let sc = if i > 0 && self.buf[i - 1] == 0 { i - 1 } else { i };
                if nal == 9 && sc > au_start {
                    out.push((Bytes::copy_from_slice(&self.buf[au_start..sc]), self.key));
                    self.key = false;
                    au_start = sc;
                }
                if nal == 5 {
                    self.key = true;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        self.buf.drain(..au_start);
        self.scanned = i - au_start;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_aud_and_flags_idr() {
        let aud = [0, 0, 0, 1, 0x09, 0xf0];
        let sps = [0, 0, 0, 1, 0x67, 1, 2];
        let idr = [0, 0, 1, 0x65, 9, 9, 9];
        let p = [0, 0, 1, 0x41, 7, 7];
        let mut stream = Vec::new();
        stream.extend(aud);
        stream.extend(sps);
        stream.extend(idr);
        stream.extend(aud);
        stream.extend(p);
        stream.extend(aud);
        let mut s = AuSplitter::default();
        // Feed byte-by-byte to exercise boundaries.
        let mut aus = Vec::new();
        for b in &stream {
            aus.extend(s.push(&[*b]));
        }
        assert_eq!(aus.len(), 2);
        assert!(aus[0].1, "first AU has IDR");
        assert!(!aus[1].1);
        assert_eq!(&aus[0].0[..], &[&aud[..], &sps[..], &idr[..]].concat()[..]);
        assert_eq!(&aus[1].0[..], &[&aud[..], &p[..]].concat()[..]);
    }
}
