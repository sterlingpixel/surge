//! Desktop viewers for incoming casts, built on external players.
//!
//! * Media casts are exposed over a loopback HTTP range server and opened in
//!   mpv/VLC/ffplay or the OS default player — original quality, instant seek.
//! * Screen mirrors are piped into ffplay/mpv in low-latency mode (no buffer,
//!   frame dropping). The native GUI apps render in-process instead and add
//!   remote input.

use std::{process::Stdio, sync::Arc};

use surge_core::{
    PeerConn,
    cast::{ScreenViewer, ViewerControl, http::serve_http, media::RemoteMedia},
    service::{MediaHandler, ScreenHandler},
};
use tokio::{io::AsyncWriteExt, process::Command};

fn which(bin: &str) -> bool {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ""] } else { &[""] };
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| exts.iter().any(|e| d.join(format!("{bin}{e}")).is_file()))
    })
}

fn media_player_cmd(custom: &Option<String>, url: &str) -> Option<Command> {
    if let Some(c) = custom {
        let mut parts = c.split_whitespace();
        let mut cmd = Command::new(parts.next()?);
        cmd.args(parts).arg(url);
        return Some(cmd);
    }
    for (bin, args) in [
        ("mpv", &["--force-window=immediate", "--fs"][..]),
        ("vlc", &["--fullscreen", "--play-and-exit"][..]),
        ("ffplay", &["-fs", "-autoexit"][..]),
    ] {
        if which(bin) {
            let mut c = Command::new(bin);
            c.args(args).arg(url);
            return Some(c);
        }
    }
    let mut c = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else if which("xdg-open") {
        Command::new("xdg-open")
    } else {
        return None;
    };
    c.arg(url);
    Some(c)
}

pub fn media_handler(player: Option<String>) -> MediaHandler {
    Arc::new(move |_peer: PeerConn, media: Arc<RemoteMedia>| {
        let player = player.clone();
        tokio::spawn(async move {
            let (url, server) = match serve_http(media.clone()).await {
                Ok(v) => v,
                Err(e) => return eprintln!("cast: {e:#}"),
            };
            println!("   Streaming at {url}");
            match media_player_cmd(&player, &url) {
                Some(mut cmd) => {
                    let status = cmd.stdin(Stdio::null()).status().await;
                    if let Err(e) = status {
                        eprintln!("   could not start player: {e}");
                    }
                    let _ = media.stop().await;
                    server.abort();
                }
                None => println!("   No player found; open the URL above in any player."),
            }
        });
    })
}

fn screen_player_cmd(custom: &Option<String>) -> Option<Command> {
    if let Some(c) = custom {
        let mut parts = c.split_whitespace();
        let mut cmd = Command::new(parts.next()?);
        cmd.args(parts);
        return Some(cmd);
    }
    if which("ffplay") {
        let mut c = Command::new("ffplay");
        c.args([
            "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay", "-framedrop",
            "-probesize", "32", "-analyzeduration", "0", "-sync", "ext", "-fs", "-f", "h264", "-i", "-",
        ]);
        return Some(c);
    }
    if which("mpv") {
        let mut c = Command::new("mpv");
        c.args([
            "--no-cache", "--untimed", "--profile=low-latency", "--fs", "--demuxer-lavf-format=h264",
            "--really-quiet", "-",
        ]);
        return Some(c);
    }
    None
}

pub fn screen_handler(player: Option<String>) -> ScreenHandler {
    Arc::new(move |_peer: PeerConn, viewer: ScreenViewer| {
        let player = player.clone();
        tokio::spawn(async move {
            let mut viewer = viewer;
            let Some(mut cmd) = screen_player_cmd(&player) else {
                eprintln!("   Screen mirroring needs ffplay or mpv on PATH.");
                let _ = viewer.send_control(ViewerControl::Stop).await;
                return;
            };
            let mut child = match cmd.stdin(Stdio::piped()).spawn() {
                Ok(c) => c,
                Err(e) => return eprintln!("   could not start player: {e}"),
            };
            let mut stdin = child.stdin.take().unwrap();
            let _ = viewer.send_control(ViewerControl::RequestKeyframe).await;
            loop {
                tokio::select! {
                    f = viewer.next_frame() => match f {
                        Ok(Some(f)) => if stdin.write_all(&f.data).await.is_err() { break },
                        _ => break,
                    },
                    _ = child.wait() => break,
                }
            }
            let _ = viewer.send_control(ViewerControl::Stop).await;
            let _ = child.kill().await;
            println!("   Mirroring ended.");
        });
    })
}
