//! Tiny loopback HTTP/1.1 server exposing a [`RemoteMedia`] with full Range
//! support, so any native player (mpv, VLC, ExoPlayer, AVPlayer, browsers)
//! can play a cast file with instant seeking.

use std::{net::SocketAddr, sync::Arc};

use anyhow::Result;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

use super::media::RemoteMedia;

/// Serve `media` on `127.0.0.1:<random>`; returns the URL and the server task.
pub async fn serve_http(media: Arc<RemoteMedia>) -> Result<(String, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = listener.local_addr()?;
    let name = urlencode(&media.info.name);
    let url = format!("http://{addr}/{name}");
    let task = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let m = media.clone();
            tokio::spawn(async move {
                if let Err(e) = handle(sock, m).await {
                    tracing::debug!("http: {e:#}");
                }
            });
        }
    });
    Ok((url, task))
}

/// Parse a `Range: bytes=…` value against `size` into an inclusive range.
pub fn parse_range(v: &str, size: u64) -> Option<(u64, u64)> {
    let spec = v.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    if size == 0 {
        return None;
    }
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let s: u64 = a.parse().ok()?;
        let e: u64 = if b.is_empty() { size - 1 } else { b.parse::<u64>().ok()?.min(size - 1) };
        (s, e)
    };
    if start > end || start >= size { None } else { Some((start, end)) }
}

async fn handle(mut sock: TcpStream, media: Arc<RemoteMedia>) -> Result<()> {
    sock.set_nodelay(true)?;
    loop {
        // Read the request head.
        let mut head = Vec::with_capacity(1024);
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte).await? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
            if head.len() > 16 << 10 {
                return Ok(());
            }
        }
        let text = String::from_utf8_lossy(&head);
        let mut lines = text.lines();
        let req = lines.next().unwrap_or("");
        let method = req.split(' ').next().unwrap_or("");
        let mut range = None;
        let mut keep_alive = true;
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "range" => range = Some(v.trim().to_string()),
                    "connection" if v.trim().eq_ignore_ascii_case("close") => keep_alive = false,
                    _ => {}
                }
            }
        }
        let size = media.info.size;
        let mime = &media.info.mime;
        if method != "GET" && method != "HEAD" {
            sock.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await?;
            return Ok(());
        }
        let (status, start, end) = match range.as_deref() {
            Some(r) => match parse_range(r, size) {
                Some((s, e)) => ("206 Partial Content", s, e),
                None => {
                    let h = format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n"
                    );
                    sock.write_all(h.as_bytes()).await?;
                    continue;
                }
            },
            None => ("200 OK", 0, size.saturating_sub(1)),
        };
        let len = if size == 0 { 0 } else { end - start + 1 };
        let mut h = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nCache-Control: no-store\r\n"
        );
        if status.starts_with("206") {
            h.push_str(&format!("Content-Range: bytes {start}-{end}/{size}\r\n"));
        }
        h.push_str(if keep_alive { "Connection: keep-alive\r\n\r\n" } else { "Connection: close\r\n\r\n" });
        sock.write_all(h.as_bytes()).await?;
        if method == "GET" && len > 0 {
            let mut body = media.open_range(start, len).await?;
            let copied = tokio::io::copy(&mut body, &mut sock).await?;
            if copied != len {
                return Ok(());
            }
        }
        if !keep_alive {
            return Ok(());
        }
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=990-5000", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=5-1", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
    }
}
