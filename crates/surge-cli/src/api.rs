//! Local JSON control API — drive Surge from any language with plain HTTP.
//!
//! Binds to loopback by default. If `SURGE_API_TOKEN` is set, every request
//! must carry `Authorization: Bearer <token>`.
//!
//! | Method | Path          | Body                         | Result                       |
//! |--------|---------------|------------------------------|------------------------------|
//! | GET    | `/v1/info`    |                              | device id, name, port        |
//! | GET    | `/v1/peers`   |                              | discovered peers             |
//! | GET    | `/v1/events`  |                              | NDJSON event stream          |
//! | POST   | `/v1/send`    | `{"to": "...", "paths": []}` | transfer report (blocking)   |
//! | POST   | `/v1/respond` | `{"request": 1, "accept": b}`| `{"ok": bool}`               |
//! | POST   | `/v1/cast`    | `{"to": "...", "path": "."}` | 202, cast runs in background |

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use surge_core::service::Surge;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const MAX_BODY: usize = 1 << 20;

#[derive(Deserialize)]
struct SendReq {
    to: String,
    paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct RespondReq {
    request: u64,
    accept: bool,
}

#[derive(Deserialize)]
struct CastReq {
    to: String,
    path: PathBuf,
}

pub async fn serve(s: Arc<Surge>, listen: &str) -> Result<()> {
    let l = TcpListener::bind(listen).await.with_context(|| format!("bind {listen}"))?;
    let token = std::env::var("SURGE_API_TOKEN").ok().filter(|t| !t.is_empty());
    eprintln!(
        "Surge API on http://{} (device {} \"{}\", QUIC port {}){}",
        l.local_addr()?,
        s.device_id().short(),
        s.config.name,
        s.local_addr()?.port(),
        if token.is_some() { " — bearer token required" } else { "" }
    );
    let token = Arc::new(token);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            r = l.accept() => {
                let (sock, _) = r?;
                let (s, token) = (s.clone(), token.clone());
                tokio::spawn(async move {
                    if let Err(e) = handle(sock, s, &token).await {
                        tracing::debug!("api connection: {e:#}");
                    }
                });
            }
        }
    }
}

struct Request {
    method: String,
    path: String,
    auth: Option<String>,
    body: Vec<u8>,
}

async fn read_request(r: &mut BufReader<TcpStream>) -> Result<Option<Request>> {
    let mut line = String::new();
    if r.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let (mut len, mut auth) = (0usize, None);
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).await? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "content-length" => len = v.parse()?,
                "authorization" => auth = Some(v.to_string()),
                _ => {}
            }
        }
    }
    anyhow::ensure!(len <= MAX_BODY, "body too large");
    let mut body = vec![0; len];
    r.read_exact(&mut body).await?;
    Ok(Some(Request { method, path, auth, body }))
}

async fn handle(sock: TcpStream, s: Arc<Surge>, token: &Option<String>) -> Result<()> {
    let mut r = BufReader::new(sock);
    while let Some(req) = read_request(&mut r).await? {
        if let Some(t) = token {
            let ok = req.auth.as_deref().and_then(|a| a.strip_prefix("Bearer ")).is_some_and(|a| {
                // Constant-time-ish compare.
                a.len() == t.len() && a.bytes().zip(t.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
            });
            if !ok {
                respond(r.get_mut(), 401, &json!({"error": "unauthorized"})).await?;
                continue;
            }
        }
        let path = req.path.split('?').next().unwrap_or_default();
        match (req.method.as_str(), path) {
            ("GET", "/v1/events") => return stream_events(r.into_inner(), s).await,
            _ => {
                let (code, v) = route(&s, &req.method, path, &req.body).await;
                respond(r.get_mut(), code, &v).await?;
            }
        }
    }
    Ok(())
}

async fn route(s: &Arc<Surge>, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
    let res: Result<(u16, Value)> = async {
        Ok(match (method, path) {
            ("GET", "/v1/info") => (
                200,
                json!({
                    "id": s.device_id().to_string(),
                    "name": s.config.name,
                    "platform": surge_core::platform(),
                    "port": s.local_addr()?.port(),
                    "download_dir": s.config.download_dir,
                    "protocol": surge_core::PROTOCOL_VERSION,
                }),
            ),
            ("GET", "/v1/peers") => (200, serde_json::to_value(s.peers())?),
            ("POST", "/v1/send") => {
                let q: SendReq = serde_json::from_slice(body)?;
                match s.send(&q.to, &q.paths).await {
                    Ok(r) => (
                        200,
                        json!({
                            "files": r.files,
                            "bytes": r.total_bytes,
                            "seconds": r.elapsed.as_secs_f64(),
                            "mbps": r.mbps(),
                        }),
                    ),
                    Err(e) => (502, json!({"error": format!("{e:#}")})),
                }
            }
            ("POST", "/v1/respond") => {
                let q: RespondReq = serde_json::from_slice(body)?;
                let ok = s.respond(q.request, q.accept);
                (if ok { 200 } else { 404 }, json!({"ok": ok}))
            }
            ("POST", "/v1/cast") => {
                let q: CastReq = serde_json::from_slice(body)?;
                anyhow::ensure!(q.path.is_file(), "{} is not a file", q.path.display());
                let s = s.clone();
                tokio::spawn(async move {
                    if let Err(e) = s.cast_media(&q.to, &q.path).await {
                        tracing::warn!("cast failed: {e:#}");
                    }
                });
                (202, json!({"ok": true}))
            }
            _ => (404, json!({"error": "not found"})),
        })
    }
    .await;
    res.unwrap_or_else(|e| (400, json!({"error": format!("{e:#}")})))
}

async fn respond(w: &mut TcpStream, code: u16, v: &Value) -> Result<()> {
    let body = serde_json::to_vec(v)?;
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    w.write_all(head.as_bytes()).await?;
    w.write_all(&body).await?;
    Ok(())
}

async fn stream_events(mut w: TcpStream, s: Arc<Surge>) -> Result<()> {
    let mut ev = s.subscribe();
    w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").await?;
    // Current peers first so clients don't miss already-discovered devices.
    for p in s.peers() {
        let mut line = serde_json::to_vec(&json!({"type": "peer_found", "peer": p}))?;
        line.push(b'\n');
        w.write_all(&line).await?;
    }
    loop {
        match ev.recv().await {
            Ok(e) => {
                let mut line = serde_json::to_vec(&e)?;
                line.push(b'\n');
                w.write_all(&line).await?;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return Ok(()),
        }
    }
}
