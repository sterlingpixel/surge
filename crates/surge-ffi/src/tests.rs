//! Exercise the C ABI exactly as a foreign host would.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    sync::mpsc::{Receiver, Sender, channel},
    time::Duration,
};

use super::*;

struct Sink {
    events: Sender<serde_json::Value>,
    frames: Sender<(u64, Vec<u8>, bool)>,
}

extern "C" fn on_event(json: *const c_char, user: *mut c_void) {
    let sink = unsafe { &*(user as *const Sink) };
    let s = unsafe { CStr::from_ptr(json) }.to_str().unwrap();
    let _ = sink.events.send(serde_json::from_str(s).unwrap());
}

extern "C" fn on_frame(
    session: u64,
    data: *const u8,
    len: usize,
    _pts: u64,
    key: c_int,
    _cfg: c_int,
    user: *mut c_void,
) {
    let sink = unsafe { &*(user as *const Sink) };
    let d = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    let _ = sink.frames.send((session, d, key != 0));
}

extern "C" fn on_input(json: *const c_char, user: *mut c_void) {
    let tx = unsafe { &*(user as *const Sender<String>) };
    let _ = tx.send(unsafe { CStr::from_ptr(json) }.to_str().unwrap().to_string());
}

type Chans = (Box<Sink>, Receiver<serde_json::Value>, Receiver<(u64, Vec<u8>, bool)>);

fn sink() -> Chans {
    let (events, erx) = channel();
    let (frames, frx) = channel();
    (Box::new(Sink { events, frames }), erx, frx)
}

fn start(dir: &std::path::Path, sink: &Sink) -> *mut SurgeHandle {
    let cfg = CString::new(
        json!({
            "name": dir.file_name().unwrap().to_str().unwrap(),
            "port": 0,
            "config_dir": dir.join("cfg"),
            "download_dir": dir.join("in"),
            "untrusted": "accept",
            "mdns": false,
            "beacon": false,
            "ephemeral_identity": true,
        })
        .to_string(),
    )
    .unwrap();
    let h = unsafe {
        surge_start(cfg.as_ptr(), Some(on_event), Some(on_frame), sink as *const Sink as *mut c_void)
    };
    assert!(!h.is_null(), "start failed: {:?}", unsafe { CStr::from_ptr(surge_last_error()) });
    h
}

fn port(h: *mut SurgeHandle) -> u16 {
    let s = unsafe { surge_info(h) };
    let v: serde_json::Value = serde_json::from_str(unsafe { CStr::from_ptr(s) }.to_str().unwrap()).unwrap();
    unsafe { surge_string_free(s) };
    v["port"].as_u64().unwrap() as u16
}

fn wait_for(rx: &Receiver<serde_json::Value>, ty: &str) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let v = rx.recv_timeout(left).unwrap_or_else(|_| panic!("timed out waiting for {ty}"));
        if v["type"] == ty {
            return v;
        }
    }
}

#[test]
fn send_file_through_c_abi() {
    let tmp = tempfile::tempdir().unwrap();
    let (a_dir, b_dir) = (tmp.path().join("alice"), tmp.path().join("bob"));
    let (sa, ea, _) = sink();
    let (sb, eb, _) = sink();
    let a = start(&a_dir, &sa);
    let b = start(&b_dir, &sb);

    let src = tmp.path().join("hello.bin");
    let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &payload).unwrap();

    let target = CString::new(format!("127.0.0.1:{}", port(b))).unwrap();
    let paths = CString::new(serde_json::to_string(&[&src]).unwrap()).unwrap();
    let op = unsafe { surge_send(a, target.as_ptr(), paths.as_ptr()) };
    assert!(op > 0);
    let done = wait_for(&ea, "op_done");
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["op"], op);
    wait_for(&eb, "transfer_done");
    assert_eq!(std::fs::read(b_dir.join("in/hello.bin")).unwrap(), payload);

    // Errors surface through surge_last_error.
    let bad = CString::new("not json").unwrap();
    assert_eq!(unsafe { surge_send(a, target.as_ptr(), bad.as_ptr()) }, -1);
    assert!(!surge_last_error().is_null());

    unsafe {
        surge_stop(a);
        surge_stop(b);
    }
}

#[test]
fn screen_mirror_and_remote_input_through_c_abi() {
    let tmp = tempfile::tempdir().unwrap();
    let (sp, _ep, _) = sink(); // phone (source)
    let (stv, etv, ftv) = sink(); // TV (viewer)
    let phone = start(&tmp.path().join("phone"), &sp);
    let tv = start(&tmp.path().join("tv"), &stv);

    let (in_tx, in_rx) = channel::<String>();
    let in_tx = Box::new(in_tx);
    let target = CString::new(format!("127.0.0.1:{}", port(tv))).unwrap();
    let params = CString::new(r#"{"width":1080,"height":2400,"fps":60,"codec":"h264"}"#).unwrap();
    let scr = unsafe {
        surge_screen_start(
            phone,
            target.as_ptr(),
            params.as_ptr(),
            Some(on_input),
            &*in_tx as *const Sender<String> as *mut c_void,
        )
    };
    assert!(!scr.is_null(), "{:?}", unsafe { CStr::from_ptr(surge_last_error()) });

    let sess = wait_for(&etv, "screen_session");
    assert_eq!(sess["width"], 1080);
    assert_eq!(sess["controllable"], true);
    let session = sess["session"].as_u64().unwrap();

    let au = vec![0u8, 0, 0, 1, 0x65, 1, 2, 3];
    assert_eq!(unsafe { surge_screen_push(scr, au.as_ptr(), au.len(), 0, 1, 0) }, 1);
    let (fs, data, key) = ftv.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((fs, data, key), (session, au, true));

    // TV → phone: tap and back button.
    let tap = CString::new(r#"{"Touch":{"action":"Down","pointer":0,"x":0.25,"y":0.75}}"#).unwrap();
    assert_eq!(unsafe { surge_session_control(tv, session, tap.as_ptr()) }, 0);
    let back = CString::new(r#"{"Nav":"Back"}"#).unwrap();
    assert_eq!(unsafe { surge_session_control(tv, session, back.as_ptr()) }, 0);
    let kf = CString::new("keyframe").unwrap();
    assert_eq!(unsafe { surge_session_control(tv, session, kf.as_ptr()) }, 0);

    let got: Vec<String> = (0..3).map(|_| in_rx.recv_timeout(Duration::from_secs(10)).unwrap()).collect();
    assert!(got[0].contains("Touch") && got[0].contains("0.25"), "{got:?}");
    assert_eq!(got[1], r#"{"Nav":"Back"}"#);
    assert_eq!(got[2], r#""keyframe""#);
    assert_eq!(unsafe { surge_screen_take_keyframe_request(scr) }, 1);
    assert_eq!(unsafe { surge_screen_take_keyframe_request(scr) }, 0);

    unsafe {
        surge_screen_stop(scr);
        surge_stop(phone);
        surge_stop(tv);
    }
}
