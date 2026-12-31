//! C ABI for Surge. Every platform shell (Android/Kotlin via JNI, iOS/macOS via
//! Swift, Windows via C#, Python via ctypes, Go via cgo) links this library.
//!
//! Conventions:
//! * Structured data crosses the boundary as UTF-8 JSON (`char*`).
//! * Strings returned by Surge must be freed with [`surge_string_free`].
//! * Functions returning a pointer give `NULL` on error, functions returning
//!   `int` give a negative value on error; [`surge_last_error`] explains why.
//! * Callbacks fire on Surge's worker threads; marshal to your UI thread.
//! * Video frames cross as raw byte pointers (no JSON, no copies on the
//!   viewer side beyond the network buffer).

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::json;
use surge_core::{
    PeerConn,
    cast::{ScreenSender, ScreenViewer, VideoFrame, ViewerControl, http::serve_http, media::RemoteMedia},
    protocol::{Codec, InputEvent, ScreenParams},
    service::{Surge, SurgeConfig, UntrustedPolicy},
};
use tokio::{runtime::Runtime, sync::mpsc};

// ---------------------------------------------------------------- errors ---

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_error(e: impl std::fmt::Display) {
    let s = CString::new(e.to_string().replace('\0', " ")).unwrap_or_default();
    LAST_ERROR.with(|l| *l.borrow_mut() = Some(s));
}

/// Last error on this thread, or NULL. Valid until the next Surge call on the
/// same thread; do not free.
#[unsafe(no_mangle)]
pub extern "C" fn surge_last_error() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().as_ref().map_or(ptr::null(), |s| s.as_ptr()))
}

/// Free a string returned by Surge.
///
/// # Safety
/// `s` must come from a Surge function and not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

fn out_str(s: String) -> *mut c_char {
    CString::new(s.replace('\0', " ")).map(CString::into_raw).unwrap_or(ptr::null_mut())
}

unsafe fn in_str<'a>(p: *const c_char) -> Result<&'a str> {
    anyhow::ensure!(!p.is_null(), "null string");
    Ok(unsafe { CStr::from_ptr(p) }.to_str()?)
}

// ------------------------------------------------------------- callbacks ---

/// `json` is valid only for the duration of the call.
pub type SurgeEventCb = extern "C" fn(json: *const c_char, user: *mut c_void);

/// One encoded access unit of an incoming screen cast (viewer side).
pub type SurgeFrameCb = extern "C" fn(
    session: u64,
    data: *const u8,
    len: usize,
    pts_us: u64,
    keyframe: c_int,
    config: c_int,
    user: *mut c_void,
);

#[derive(Clone, Copy)]
struct UserPtr(*mut c_void);
// SAFETY: the embedding application promises the pointer is usable from any
// thread (documented in the header).
unsafe impl Send for UserPtr {}
unsafe impl Sync for UserPtr {}

#[derive(Clone, Copy)]
struct Callbacks {
    event: Option<SurgeEventCb>,
    frame: Option<SurgeFrameCb>,
    user: UserPtr,
}

impl Callbacks {
    fn emit(&self, v: &serde_json::Value) {
        if let Some(cb) = self.event {
            if let Ok(s) = CString::new(v.to_string()) {
                cb(s.as_ptr(), self.user.0);
            }
        }
    }
}

// ---------------------------------------------------------------- handle ---

/// Viewer-side cast sessions (incoming screen mirrors / media casts).
enum Session {
    Screen(mpsc::UnboundedSender<ViewerControl>),
    Media(Arc<RemoteMedia>, tokio::task::JoinHandle<()>),
}

type Sessions = Arc<Mutex<HashMap<u64, Session>>>;

pub struct SurgeHandle {
    rt: Runtime,
    surge: Arc<Surge>,
    sessions: Sessions,
    next_op: AtomicU64,
    cb: Callbacks,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FfiConfig {
    name: Option<String>,
    port: Option<u16>,
    config_dir: Option<PathBuf>,
    download_dir: Option<PathBuf>,
    /// "ask" (default) | "accept" | "reject"
    untrusted: Option<String>,
    streams: Option<usize>,
    mdns: Option<bool>,
    beacon: Option<bool>,
    ephemeral_identity: Option<bool>,
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Start the engine. `config_json` may be NULL or e.g.
/// `{"name":"Pixel 9","download_dir":"/sdcard/Download/Surge","untrusted":"ask"}`.
/// Events (see `Event` in surge-core) arrive on `on_event` as JSON. Incoming
/// screen mirrors deliver frames on `on_frame` (may be NULL to refuse them).
///
/// # Safety
/// `config_json` must be NULL or a valid C string. `user` must be safe to use
/// from any thread until [`surge_stop`] returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_start(
    config_json: *const c_char,
    on_event: Option<SurgeEventCb>,
    on_frame: Option<SurgeFrameCb>,
    user: *mut c_void,
) -> *mut SurgeHandle {
    let r = (|| -> Result<SurgeHandle> {
        let fc: FfiConfig = if config_json.is_null() {
            FfiConfig::default()
        } else {
            serde_json::from_str(unsafe { in_str(config_json)? }).context("config json")?
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4)))
            .thread_name("surge")
            .enable_all()
            .build()?;
        let cb = Callbacks { event: on_event, frame: on_frame, user: UserPtr(user) };
        let sessions: Sessions = Default::default();
        let mut cfg = SurgeConfig::default();
        if let Some(n) = fc.name {
            cfg.transfer.device_name = n.clone();
            cfg.name = n;
        }
        if let Some(p) = fc.port {
            cfg.port = p;
        }
        if let Some(d) = fc.config_dir {
            cfg.config_dir = d;
        }
        if let Some(d) = fc.download_dir {
            cfg.download_dir = d;
        }
        if let Some(s) = fc.streams {
            cfg.transfer.streams = s.clamp(1, 64);
        }
        if let Some(m) = fc.mdns {
            cfg.discovery.mdns = m;
        }
        if let Some(b) = fc.beacon {
            cfg.discovery.beacon = b;
        }
        cfg.ephemeral_identity = fc.ephemeral_identity.unwrap_or(false);
        cfg.untrusted = match fc.untrusted.as_deref() {
            None | Some("ask") => UntrustedPolicy::Ask,
            Some("accept") => UntrustedPolicy::Accept,
            Some("reject") => UntrustedPolicy::Reject,
            Some(o) => return Err(anyhow!("untrusted must be ask|accept|reject, got {o}")),
        };
        cfg.on_media = Some(media_handler(cb, sessions.clone()));
        if on_frame.is_some() {
            cfg.on_screen = Some(screen_handler(cb, sessions.clone()));
        }
        let surge = rt.block_on(Surge::start(cfg))?;
        // Forward engine events to the host.
        let mut ev = surge.subscribe();
        rt.spawn(async move {
            loop {
                match ev.recv().await {
                    Ok(e) => cb.emit(&serde_json::to_value(&e).unwrap_or_default()),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
        Ok(SurgeHandle { rt, surge, sessions, next_op: AtomicU64::new(1), cb })
    })();
    match r {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(e) => {
            set_error(format!("{e:#}"));
            ptr::null_mut()
        }
    }
}

fn media_handler(cb: Callbacks, sessions: Sessions) -> surge_core::service::MediaHandler {
    Arc::new(move |peer: PeerConn, media: Arc<RemoteMedia>| {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            match serve_http(media.clone()).await {
                Ok((url, task)) => {
                    let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
                    cb.emit(&json!({
                        "type": "media_session",
                        "session": id,
                        "peer": peer.peer_id.short(),
                        "name": media.info.name,
                        "mime": media.info.mime,
                        "size": media.info.size,
                        // Hand this to ExoPlayer / AVPlayer / MediaPlayer / <video>.
                        "url": url,
                    }));
                    sessions.lock().unwrap().insert(id, Session::Media(media, task));
                }
                Err(e) => cb.emit(&json!({"type": "error", "error": format!("media http: {e:#}")})),
            }
        });
    })
}

fn screen_handler(cb: Callbacks, sessions: Sessions) -> surge_core::service::ScreenHandler {
    Arc::new(move |peer: PeerConn, viewer: ScreenViewer| {
        let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let (params, mut frames, mut ctl) = viewer.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<ViewerControl>();
        sessions.lock().unwrap().insert(id, Session::Screen(tx));
        cb.emit(&json!({
            "type": "screen_session",
            "session": id,
            "peer": peer.peer_id.short(),
            "name": params.from.name,
            "codec": format!("{:?}", params.codec).to_lowercase(),
            "width": params.width,
            "height": params.height,
            "fps": params.fps,
            "controllable": params.controllable,
        }));
        // Control writer (input / keyframe requests / stop).
        tokio::spawn(async move {
            while let Some(c) = rx.recv().await {
                let m = match c {
                    ViewerControl::Input(e) => surge_core::protocol::Msg::Input(e),
                    ViewerControl::RequestKeyframe => surge_core::protocol::Msg::RequestKeyframe,
                    ViewerControl::Bitrate(kbps) => surge_core::protocol::Msg::Bitrate { kbps },
                    ViewerControl::Stop => surge_core::protocol::Msg::Stop,
                };
                let stop = matches!(m, surge_core::protocol::Msg::Stop);
                if surge_core::frame::write_msg(&mut ctl, &m).await.is_err() || stop {
                    break;
                }
            }
            let _ = ctl.finish();
        });
        // Frame reader → host decoder.
        let sessions = sessions.clone();
        tokio::spawn(async move {
            let frame_cb = cb.frame.expect("checked at start");
            while let Ok(Some(f)) = surge_core::cast::recv_frame(&mut frames).await {
                frame_cb(id, f.data.as_ptr(), f.data.len(), f.pts_us, f.keyframe as c_int, f.config as c_int, cb.user.0);
            }
            sessions.lock().unwrap().remove(&id);
            cb.emit(&json!({"type": "session_ended", "session": id}));
        });
    })
}

unsafe fn handle<'a>(h: *mut SurgeHandle) -> Result<&'a SurgeHandle> {
    unsafe { h.as_ref() }.ok_or_else(|| anyhow!("null handle"))
}

/// Stop the engine and free the handle.
///
/// # Safety
/// `h` must come from [`surge_start`] and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_stop(h: *mut SurgeHandle) {
    if h.is_null() {
        return;
    }
    let SurgeHandle { rt, surge, sessions, .. } = *unsafe { Box::from_raw(h) };
    for (_, s) in sessions.lock().unwrap().drain() {
        if let Session::Media(_, t) = s {
            t.abort();
        }
    }
    {
        let _g = rt.enter();
        surge.node().close();
        drop(surge);
    }
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
}

/// `{"id","name","platform","port","download_dir"}`.
///
/// # Safety
/// `h` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_info(h: *mut SurgeHandle) -> *mut c_char {
    match unsafe { handle(h) }.and_then(|h| {
        Ok(json!({
            "id": h.surge.device_id().to_string(),
            "name": h.surge.config.name,
            "platform": surge_core::platform(),
            "port": h.surge.local_addr()?.port(),
            "download_dir": h.surge.config.download_dir,
        })
        .to_string())
    }) {
        Ok(s) => out_str(s),
        Err(e) => {
            set_error(e);
            ptr::null_mut()
        }
    }
}

/// JSON array of discovered devices.
///
/// # Safety
/// `h` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_peers(h: *mut SurgeHandle) -> *mut c_char {
    match unsafe { handle(h) } {
        Ok(h) => out_str(serde_json::to_string(&h.surge.peers()).unwrap_or_else(|_| "[]".into())),
        Err(e) => {
            set_error(e);
            ptr::null_mut()
        }
    }
}

/// Start sending `paths_json` (a JSON array of file/folder paths) to `target`
/// (device name, id prefix, or ip:port). Returns an operation id; completion
/// arrives as `{"type":"op_done","op":id,"ok":true,...}` on the event callback,
/// with `transfer_*` progress events in between.
///
/// # Safety
/// `h` must be a live handle; strings must be valid C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_send(h: *mut SurgeHandle, target: *const c_char, paths_json: *const c_char) -> i64 {
    let r = (|| -> Result<i64> {
        let h = unsafe { handle(h)? };
        let target = unsafe { in_str(target)? }.to_string();
        let paths: Vec<PathBuf> = serde_json::from_str(unsafe { in_str(paths_json)? }).context("paths json")?;
        anyhow::ensure!(!paths.is_empty(), "no paths");
        let op = h.next_op.fetch_add(1, Ordering::Relaxed);
        let (s, cb) = (h.surge.clone(), h.cb);
        h.rt.spawn(async move {
            let v = match s.send(&target, &paths).await {
                Ok(r) => json!({"type": "op_done", "op": op, "ok": true, "files": r.files,
                    "bytes": r.total_bytes, "seconds": r.elapsed.as_secs_f64(), "mbps": r.mbps()}),
                Err(e) => json!({"type": "op_done", "op": op, "ok": false, "error": format!("{e:#}")}),
            };
            cb.emit(&v);
        });
        Ok(op as i64)
    })();
    r.unwrap_or_else(|e| {
        set_error(format!("{e:#}"));
        -1
    })
}

/// Cast a local media file to `target` in original quality. Returns an op id;
/// `op_done` fires when the viewer stops.
///
/// # Safety
/// `h` must be a live handle; strings must be valid C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_cast_media(h: *mut SurgeHandle, target: *const c_char, path: *const c_char) -> i64 {
    let r = (|| -> Result<i64> {
        let h = unsafe { handle(h)? };
        let target = unsafe { in_str(target)? }.to_string();
        let path = PathBuf::from(unsafe { in_str(path)? });
        anyhow::ensure!(path.is_file(), "{} is not a file", path.display());
        let op = h.next_op.fetch_add(1, Ordering::Relaxed);
        let (s, cb) = (h.surge.clone(), h.cb);
        h.rt.spawn(async move {
            let r = s.cast_media(&target, &path).await;
            cb.emit(&json!({"type": "op_done", "op": op, "ok": r.is_ok(),
                "error": r.err().map(|e| format!("{e:#}"))}));
        });
        Ok(op as i64)
    })();
    r.unwrap_or_else(|e| {
        set_error(format!("{e:#}"));
        -1
    })
}

/// Answer an `incoming_offer` event. Returns 1 if the request was pending.
///
/// # Safety
/// `h` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_respond(h: *mut SurgeHandle, request: u64, accept: c_int) -> c_int {
    match unsafe { handle(h) } {
        Ok(h) => h.surge.respond(request, accept != 0) as c_int,
        Err(e) => {
            set_error(e);
            -1
        }
    }
}

// --------------------------------------------------- viewer-side sessions ---

/// Send remote input to the device mirroring into `session`. `input_json` is a
/// serde `InputEvent`, e.g. `{"Touch":{"action":"Down","pointer":0,"x":0.5,"y":0.5}}`,
/// `{"Nav":"Back"}`, `{"Text":"hello"}`. Special values: `"keyframe"`, `"stop"`.
///
/// # Safety
/// `h` must be a live handle; `input_json` a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_session_control(h: *mut SurgeHandle, session: u64, input_json: *const c_char) -> c_int {
    let r = (|| -> Result<()> {
        let h = unsafe { handle(h)? };
        let s = unsafe { in_str(input_json)? };
        let ctl = match s.trim() {
            "\"keyframe\"" | "keyframe" => ViewerControl::RequestKeyframe,
            "\"stop\"" | "stop" => ViewerControl::Stop,
            j => ViewerControl::Input(serde_json::from_str::<InputEvent>(j).context("input json")?),
        };
        let mut map = h.sessions.lock().unwrap();
        match map.get(&session) {
            Some(Session::Screen(tx)) => tx.send(ctl).map_err(|_| anyhow!("session ended"))?,
            Some(Session::Media(m, t)) if ctl == ViewerControl::Stop => {
                let m = m.clone();
                t.abort();
                map.remove(&session);
                h.rt.spawn(async move {
                    let _ = m.stop().await;
                });
            }
            Some(Session::Media(..)) => anyhow::bail!("media sessions only accept \"stop\""),
            None => anyhow::bail!("no such session"),
        }
        Ok(())
    })();
    match r {
        Ok(()) => 0,
        Err(e) => {
            set_error(format!("{e:#}"));
            -1
        }
    }
}

// --------------------------------------------------- source-side mirroring ---

/// Source side of a screen mirror. The platform captures and hardware-encodes
/// the screen (MediaCodec / VideoToolbox / Media Foundation / VAAPI) and pushes
/// access units here.
pub struct SurgeScreen {
    sender: Mutex<ScreenSender>,
    rt: tokio::runtime::Handle,
}

/// Input events from the viewer for the source to inject (JSON `InputEvent`).
pub type SurgeInputCb = extern "C" fn(json: *const c_char, user: *mut c_void);

#[derive(Deserialize)]
struct ScreenStartParams {
    width: u32,
    height: u32,
    #[serde(default = "d_fps")]
    fps: u32,
    #[serde(default = "d_kbps")]
    bitrate_kbps: u32,
    /// "h264" | "h265" | "av1"
    #[serde(default)]
    codec: Option<String>,
    #[serde(default = "d_true")]
    controllable: bool,
}
fn d_fps() -> u32 {
    60
}
fn d_kbps() -> u32 {
    12_000
}
fn d_true() -> bool {
    true
}

/// Offer a mirror of this screen to `target`; blocks until the viewer accepts.
/// `params_json`: `{"width":1080,"height":2400,"fps":60,"bitrate_kbps":12000,
/// "codec":"h264","controllable":true}`.
///
/// # Safety
/// `h` must be a live handle; strings valid; `user` usable from any thread
/// until [`surge_screen_stop`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_screen_start(
    h: *mut SurgeHandle,
    target: *const c_char,
    params_json: *const c_char,
    on_input: Option<SurgeInputCb>,
    user: *mut c_void,
) -> *mut SurgeScreen {
    let r = (|| -> Result<SurgeScreen> {
        let h = unsafe { handle(h)? };
        let target = unsafe { in_str(target)? };
        let p: ScreenStartParams = serde_json::from_str(unsafe { in_str(params_json)? }).context("params json")?;
        let codec = match p.codec.as_deref().unwrap_or("h264") {
            "h264" => Codec::H264,
            "h265" | "hevc" => Codec::H265,
            "av1" => Codec::Av1,
            o => anyhow::bail!("unknown codec {o}"),
        };
        let params = ScreenParams {
            from: h.surge.hello(),
            codec,
            width: p.width,
            height: p.height,
            fps: p.fps,
            bitrate_kbps: p.bitrate_kbps,
            controllable: p.controllable,
        };
        let surge = h.surge.clone();
        let mut sender = h.rt.block_on(async move {
            let pc = surge.connect(target).await?;
            ScreenSender::start(&pc, params).await
        })?;
        // Pump viewer control → host input callback.
        let user = UserPtr(user);
        let (_tx, dummy) = mpsc::unbounded_channel();
        let mut control = std::mem::replace(&mut sender.control, dummy);
        h.rt.spawn(async move {
            while let Some(c) = control.recv().await {
                let v = match c {
                    ViewerControl::Input(e) => serde_json::to_value(&e).unwrap_or_default(),
                    ViewerControl::RequestKeyframe => json!("keyframe"),
                    ViewerControl::Bitrate(k) => json!({"Bitrate": k}),
                    ViewerControl::Stop => json!("stop"),
                };
                if let (Some(cb), Ok(s)) = (on_input, CString::new(v.to_string())) {
                    let u = user;
                    cb(s.as_ptr(), u.0);
                }
            }
        });
        Ok(SurgeScreen { sender: Mutex::new(sender), rt: h.rt.handle().clone() })
    })();
    match r {
        Ok(s) => Box::into_raw(Box::new(s)),
        Err(e) => {
            set_error(format!("{e:#}"));
            ptr::null_mut()
        }
    }
}

/// Push one encoded access unit. Never blocks. Returns 1 if queued, 0 if
/// dropped to protect latency (encode a keyframe next), -1 if the viewer left.
///
/// # Safety
/// `s` must be live; `data` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_screen_push(
    s: *mut SurgeScreen,
    data: *const u8,
    len: usize,
    pts_us: u64,
    keyframe: c_int,
    config: c_int,
) -> c_int {
    let Some(s) = (unsafe { s.as_ref() }) else { return -1 };
    if data.is_null() && len > 0 {
        return -1;
    }
    let bytes = if len == 0 {
        bytes::Bytes::new()
    } else {
        bytes::Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(data, len) })
    };
    let mut snd = s.sender.lock().unwrap();
    if snd.is_closed() {
        return -1;
    }
    let _g = s.rt.enter();
    snd.push(VideoFrame { pts_us, keyframe: keyframe != 0, config: config != 0, data: bytes }) as c_int
}

/// 1 if the encoder should emit an IDR/keyframe now (viewer joined, recovered
/// from loss, or frames were dropped). Poll once per frame.
///
/// # Safety
/// `s` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_screen_take_keyframe_request(s: *mut SurgeScreen) -> c_int {
    unsafe { s.as_ref() }.is_some_and(|s| s.sender.lock().unwrap().take_keyframe_request()) as c_int
}

/// End the mirror and free it.
///
/// # Safety
/// `s` must come from [`surge_screen_start`] and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn surge_screen_stop(s: *mut SurgeScreen) {
    if !s.is_null() {
        drop(unsafe { Box::from_raw(s) });
    }
}

/// Library version string (static; do not free).
#[unsafe(no_mangle)]
pub extern "C" fn surge_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

#[cfg(test)]
mod tests;
