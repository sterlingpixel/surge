//! Surge desktop app: a thin Tauri shell over `surge-core`.
//!
//! * Engine events are forwarded to the UI as `surge` events.
//! * Incoming screen mirrors stream raw H.264/H.265 access units to the UI
//!   over a binary IPC channel, where WebCodecs decodes them with hardware
//!   acceleration; mouse/keyboard input flows back as remote control.
//! * Incoming media casts are exposed as a loopback HTTP URL with range
//!   support and played in a fullscreen <video> (or the system player).

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Value, json};
use surge_core::{
    PeerConn,
    cast::{ScreenViewer, ViewerControl, http::serve_http, media::RemoteMedia, recv_frame},
    frame::write_msg,
    protocol::{InputEvent, Msg},
    service::{Surge, SurgeConfig},
};
use tauri::{AppHandle, Emitter, Manager, State, ipc::Channel};
use tokio::sync::{mpsc, oneshot};

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

enum Session {
    /// Screen mirror waiting for (or attached to) a UI frame channel.
    Screen {
        control: mpsc::UnboundedSender<ViewerControl>,
        attach: Option<oneshot::Sender<Channel<tauri::ipc::InvokeResponseBody>>>,
    },
    Media(Arc<RemoteMedia>),
}

#[derive(Default)]
struct Sessions(Mutex<HashMap<u64, Session>>);

struct Engine(Arc<Surge>);

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
fn info(engine: State<'_, Engine>) -> CmdResult<Value> {
    let s = &engine.0;
    Ok(json!({
        "id": s.device_id().to_string(),
        "short": s.device_id().short(),
        "name": s.config.name,
        "platform": surge_core::platform(),
        "port": s.local_addr().map_err(err)?.port(),
        "download_dir": s.config.download_dir,
    }))
}

#[tauri::command]
fn peers(engine: State<'_, Engine>) -> Value {
    serde_json::to_value(engine.0.peers()).unwrap_or_default()
}

#[tauri::command]
async fn send(engine: State<'_, Engine>, target: String, paths: Vec<PathBuf>) -> CmdResult<Value> {
    let r = engine.0.send(&target, &paths).await.map_err(|e| format!("{e:#}"))?;
    Ok(json!({"files": r.files, "bytes": r.total_bytes, "seconds": r.elapsed.as_secs_f64(), "mbps": r.mbps()}))
}

#[tauri::command]
fn respond(engine: State<'_, Engine>, request: u64, accept: bool) -> bool {
    engine.0.respond(request, accept)
}

#[tauri::command]
async fn cast(engine: State<'_, Engine>, target: String, path: PathBuf) -> CmdResult<()> {
    engine.0.cast_media(&target, &path).await.map_err(|e| format!("{e:#}"))
}

/// Attach the UI's binary channel to a screen session. Each message is
/// `[u64 pts_us LE][u8 flags: 1=key 2=config][access unit…]`.
#[tauri::command]
fn watch_screen(
    sessions: State<'_, Sessions>,
    session: u64,
    frames: Channel<tauri::ipc::InvokeResponseBody>,
) -> CmdResult<()> {
    let mut map = sessions.0.lock().unwrap();
    match map.get_mut(&session) {
        Some(Session::Screen { attach, control }) => {
            let tx = attach.take().ok_or("already attached")?;
            tx.send(frames).map_err(|_| "session ended")?;
            // Start the picture immediately.
            let _ = control.send(ViewerControl::RequestKeyframe);
            Ok(())
        }
        _ => Err("no such screen session".into()),
    }
}

/// Remote input: `{"Touch":{...}}`, `{"Nav":"Back"}`, `{"Text":"..."}`, or the
/// strings "keyframe" / "stop".
#[tauri::command]
fn control(app: AppHandle, sessions: State<'_, Sessions>, session: u64, input: Value) -> CmdResult<()> {
    let ctl = match &input {
        Value::String(s) if s == "keyframe" => ViewerControl::RequestKeyframe,
        Value::String(s) if s == "stop" => ViewerControl::Stop,
        v => ViewerControl::Input(serde_json::from_value::<InputEvent>(v.clone()).map_err(err)?),
    };
    let mut map = sessions.0.lock().unwrap();
    match map.get(&session) {
        Some(Session::Screen { control, .. }) => control.send(ctl).map_err(|_| "session ended".to_string()),
        Some(Session::Media(m)) if ctl == ViewerControl::Stop => {
            let m = m.clone();
            map.remove(&session);
            tauri::async_runtime::spawn(async move {
                let _ = m.stop().await;
            });
            let _ = app.emit("surge", json!({"type": "session_ended", "session": session}));
            Ok(())
        }
        Some(Session::Media(_)) => Err("media sessions only accept stop".into()),
        None => Err("no such session".into()),
    }
}

fn on_media(app: AppHandle) -> surge_core::service::MediaHandler {
    Arc::new(move |peer: PeerConn, media: Arc<RemoteMedia>| {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            match serve_http(media.clone()).await {
                Ok((url, _task)) => {
                    let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
                    app.state::<Sessions>().0.lock().unwrap().insert(id, Session::Media(media.clone()));
                    let _ = app.emit(
                        "surge",
                        json!({"type": "media_session", "session": id, "peer": peer.peer_id.short(),
                               "name": media.info.name, "mime": media.info.mime, "size": media.info.size, "url": url}),
                    );
                }
                Err(e) => {
                    let _ = app.emit("surge", json!({"type": "error", "error": format!("{e:#}")}));
                }
            }
        });
    })
}

fn on_screen(app: AppHandle) -> surge_core::service::ScreenHandler {
    Arc::new(move |peer: PeerConn, viewer: ScreenViewer| {
        let app = app.clone();
        let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let (params, mut frames, mut ctl) = viewer.split();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ViewerControl>();
        let (attach_tx, attach_rx) = oneshot::channel();
        app.state::<Sessions>()
            .0
            .lock()
            .unwrap()
            .insert(id, Session::Screen { control: ctl_tx, attach: Some(attach_tx) });
        let _ = app.emit(
            "surge",
            json!({"type": "screen_session", "session": id, "peer": peer.peer_id.short(),
                   "name": params.from.name, "platform": params.from.platform,
                   "codec": format!("{:?}", params.codec).to_lowercase(),
                   "width": params.width, "height": params.height, "fps": params.fps,
                   "controllable": params.controllable}),
        );
        tauri::async_runtime::spawn(async move {
            while let Some(c) = ctl_rx.recv().await {
                let m = match c {
                    ViewerControl::Input(e) => Msg::Input(e),
                    ViewerControl::RequestKeyframe => Msg::RequestKeyframe,
                    ViewerControl::Bitrate(kbps) => Msg::Bitrate { kbps },
                    ViewerControl::Stop => Msg::Stop,
                };
                let stop = matches!(m, Msg::Stop);
                if write_msg(&mut ctl, &m).await.is_err() || stop {
                    break;
                }
            }
            let _ = ctl.finish();
        });
        tauri::async_runtime::spawn(async move {
            // Wait for the UI to open a viewer; drop frames until then.
            let Ok(chan) = attach_rx.await else { return };
            let mut buf = Vec::with_capacity(256 << 10);
            while let Ok(Some(f)) = recv_frame(&mut frames).await {
                buf.clear();
                buf.extend_from_slice(&f.pts_us.to_le_bytes());
                buf.push(f.keyframe as u8 | (f.config as u8) << 1);
                buf.extend_from_slice(&f.data);
                if chan.send(tauri::ipc::InvokeResponseBody::Raw(buf.clone())).is_err() {
                    break;
                }
            }
            app.state::<Sessions>().0.lock().unwrap().remove(&id);
            let _ = app.emit("surge", json!({"type": "session_ended", "session": id}));
        });
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Sessions::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let cfg = SurgeConfig {
                on_media: Some(on_media(handle.clone())),
                on_screen: Some(on_screen(handle.clone())),
                ..Default::default()
            };
            let surge = tauri::async_runtime::block_on(Surge::start(cfg))?;
            let mut ev = surge.subscribe();
            tauri::async_runtime::spawn(async move {
                loop {
                    match ev.recv().await {
                        Ok(e) => {
                            let _ = handle.emit("surge", &e);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            app.manage(Engine(surge));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![info, peers, send, respond, cast, watch_screen, control])
        .run(tauri::generate_context!())
        .expect("error while running Surge");
}
