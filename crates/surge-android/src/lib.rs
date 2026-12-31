//! JNI bridge between the Android app (`dev.surge.app.Native`) and the Surge
//! C ABI in `surge-ffi`. Everything stays in Rust: Kotlin only sees a handful
//! of `external fun`s plus two callback interfaces.
//!
//! Zero-copy where it matters:
//! * Encoded screen frames from `MediaCodec` arrive as *direct* `ByteBuffer`s
//!   and are read in place ([`Java_dev_surge_app_Native_screenPush`]).
//! * Incoming mirror frames are handed to Kotlin as a direct `ByteBuffer`
//!   wrapping Surge's memory, valid only during `onFrame` — Kotlin copies them
//!   straight into a decoder input buffer.

use std::ffi::{CStr, CString, c_char, c_int, c_void};

use jni::objects::{GlobalRef, JByteBuffer, JClass, JObject, JString, JValue};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};
use jni::{JNIEnv, JavaVM};
use surge_ffi::*;

/// A Kotlin callback object plus the VM needed to call it from Surge threads.
struct Listener {
    vm: JavaVM,
    obj: GlobalRef,
}

impl Listener {
    fn new(env: &mut JNIEnv, obj: &JObject) -> Option<*mut Listener> {
        let vm = env.get_java_vm().ok()?;
        let obj = env.new_global_ref(obj).ok()?;
        Some(Box::into_raw(Box::new(Listener { vm, obj })))
    }

    /// Run `f` with an attached env. Worker threads attach once as daemons
    /// (cheap afterwards); a local frame frees per-call local refs.
    fn call(&self, f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<()>) {
        let Ok(mut env) = self.vm.attach_current_thread_as_daemon() else { return };
        let obj = self.obj.as_obj();
        let _ = env.with_local_frame(16, |env| -> jni::errors::Result<()> { f(env, obj) });
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
    }
}

struct Engine {
    h: *mut SurgeHandle,
    listener: *mut Listener,
}

struct Screen {
    s: *mut SurgeScreen,
    listener: *mut Listener,
}

// ---- helpers ----

fn cstring(env: &mut JNIEnv, s: &JString) -> Option<CString> {
    if s.is_null() {
        return None;
    }
    let s: String = env.get_string(s).ok()?.into();
    CString::new(s).ok()
}

fn jstr(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s).map(|j| j.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// Convert and free a Surge-owned string.
fn take(env: &mut JNIEnv, p: *mut c_char) -> jstring {
    if p.is_null() {
        return std::ptr::null_mut();
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { surge_string_free(p) };
    jstr(env, &s)
}

fn engine<'a>(h: jlong) -> Option<&'a Engine> {
    unsafe { (h as *const Engine).as_ref() }
}

fn screen<'a>(s: jlong) -> Option<&'a Screen> {
    unsafe { (s as *const Screen).as_ref() }
}

fn b(v: bool) -> jboolean {
    if v { JNI_TRUE } else { JNI_FALSE }
}

// ---- callbacks from Surge ----

extern "C" fn on_event(json: *const c_char, user: *mut c_void) {
    let l = unsafe { &*(user as *const Listener) };
    let s = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    l.call(|env, obj| {
        let js = env.new_string(&*s)?;
        env.call_method(obj, "onEvent", "(Ljava/lang/String;)V", &[JValue::Object(&js)])?;
        Ok(())
    });
}

extern "C" fn on_frame(
    session: u64,
    data: *const u8,
    len: usize,
    pts_us: u64,
    keyframe: c_int,
    config: c_int,
    user: *mut c_void,
) {
    let l = unsafe { &*(user as *const Listener) };
    l.call(|env, obj| {
        // SAFETY: Surge keeps `data` alive for the duration of this call and
        // Kotlin is documented not to retain the buffer.
        let buf = unsafe { env.new_direct_byte_buffer(data as *mut u8, len)? };
        env.call_method(
            obj,
            "onFrame",
            "(JLjava/nio/ByteBuffer;JZZ)V",
            &[
                JValue::Long(session as i64),
                JValue::Object(&buf),
                JValue::Long(pts_us as i64),
                JValue::Bool(b(keyframe != 0)),
                JValue::Bool(b(config != 0)),
            ],
        )?;
        Ok(())
    });
}

extern "C" fn on_input(json: *const c_char, user: *mut c_void) {
    let l = unsafe { &*(user as *const Listener) };
    let s = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    l.call(|env, obj| {
        let js = env.new_string(&*s)?;
        env.call_method(obj, "onInput", "(Ljava/lang/String;)V", &[JValue::Object(&js)])?;
        Ok(())
    });
}

// ---- lifecycle ----

/// `listener` implements `SurgeListener { onEvent(String); onFrame(long, ByteBuffer, long, boolean, boolean) }`.
/// Returns an engine handle, or 0 (see `lastError`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_start<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    config: JString<'l>,
    listener: JObject<'l>,
) -> jlong {
    let cfg = cstring(&mut env, &config);
    let Some(l) = Listener::new(&mut env, &listener) else { return 0 };
    let h = unsafe {
        surge_start(
            cfg.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            Some(on_event),
            Some(on_frame),
            l as *mut c_void,
        )
    };
    if h.is_null() {
        drop(unsafe { Box::from_raw(l) });
        return 0;
    }
    Box::into_raw(Box::new(Engine { h, listener: l })) as jlong
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_stop<'l>(_: JNIEnv<'l>, _: JClass<'l>, h: jlong) {
    if h == 0 {
        return;
    }
    let e = unsafe { Box::from_raw(h as *mut Engine) };
    // surge_stop joins the runtime, so no callback can run after it returns.
    unsafe { surge_stop(e.h) };
    drop(unsafe { Box::from_raw(e.listener) });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_info<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, h: jlong) -> jstring {
    let Some(e) = engine(h) else { return std::ptr::null_mut() };
    let p = unsafe { surge_info(e.h) };
    take(&mut env, p)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_peers<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, h: jlong) -> jstring {
    let Some(e) = engine(h) else { return std::ptr::null_mut() };
    let p = unsafe { surge_peers(e.h) };
    take(&mut env, p)
}

// ---- transfer & media ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_send<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    h: jlong,
    target: JString<'l>,
    paths_json: JString<'l>,
) -> jlong {
    let (Some(e), Some(t), Some(p)) = (engine(h), cstring(&mut env, &target), cstring(&mut env, &paths_json)) else {
        return -1;
    };
    unsafe { surge_send(e.h, t.as_ptr(), p.as_ptr()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_castMedia<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    h: jlong,
    target: JString<'l>,
    path: JString<'l>,
) -> jlong {
    let (Some(e), Some(t), Some(p)) = (engine(h), cstring(&mut env, &target), cstring(&mut env, &path)) else {
        return -1;
    };
    unsafe { surge_cast_media(e.h, t.as_ptr(), p.as_ptr()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_respond<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    h: jlong,
    request: jlong,
    accept: jboolean,
) -> jboolean {
    let Some(e) = engine(h) else { return JNI_FALSE };
    b(unsafe { surge_respond(e.h, request as u64, (accept != 0) as c_int) } == 1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_control<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    h: jlong,
    session: jlong,
    json: JString<'l>,
) -> jint {
    let (Some(e), Some(j)) = (engine(h), cstring(&mut env, &json)) else { return -1 };
    unsafe { surge_session_control(e.h, session as u64, j.as_ptr()) }
}

// ---- screen casting (source side) ----

/// Blocks until the viewer accepts — call off the main thread. `listener`
/// implements `InputListener { onInput(String) }`. Returns a screen handle or 0.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_screenStart<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    h: jlong,
    target: JString<'l>,
    params_json: JString<'l>,
    listener: JObject<'l>,
) -> jlong {
    let (Some(e), Some(t), Some(p)) = (engine(h), cstring(&mut env, &target), cstring(&mut env, &params_json)) else {
        return 0;
    };
    let Some(l) = Listener::new(&mut env, &listener) else { return 0 };
    let s = unsafe { surge_screen_start(e.h, t.as_ptr(), p.as_ptr(), Some(on_input), l as *mut c_void) };
    if s.is_null() {
        drop(unsafe { Box::from_raw(l) });
        return 0;
    }
    Box::into_raw(Box::new(Screen { s, listener: l })) as jlong
}

/// Push one encoded access unit from a direct `ByteBuffer` (MediaCodec output)
/// without copying. Returns 1 queued, 0 dropped (request a keyframe), -1 gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_screenPush<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    s: jlong,
    buf: JByteBuffer<'l>,
    offset: jint,
    len: jint,
    pts_us: jlong,
    keyframe: jboolean,
    config: jboolean,
) -> jint {
    let Some(sc) = screen(s) else { return -1 };
    let Ok(base) = env.get_direct_buffer_address(&buf) else { return -1 };
    let Ok(cap) = env.get_direct_buffer_capacity(&buf) else { return -1 };
    let (off, n) = (offset.max(0) as usize, len.max(0) as usize);
    if off.checked_add(n).is_none_or(|end| end > cap) {
        return -1;
    }
    unsafe {
        surge_screen_push(
            sc.s,
            base.add(off),
            n,
            pts_us.max(0) as u64,
            (keyframe != 0) as c_int,
            (config != 0) as c_int,
        )
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_screenTakeKeyframeRequest<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    s: jlong,
) -> jboolean {
    let Some(sc) = screen(s) else { return JNI_FALSE };
    b(unsafe { surge_screen_take_keyframe_request(sc.s) } == 1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_screenStop<'l>(_: JNIEnv<'l>, _: JClass<'l>, s: jlong) {
    if s == 0 {
        return;
    }
    let sc = unsafe { Box::from_raw(s as *mut Screen) };
    unsafe { surge_screen_stop(sc.s) };
    drop(unsafe { Box::from_raw(sc.listener) });
}

// ---- misc ----

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_lastError<'l>(mut env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    let p = surge_last_error();
    if p.is_null() {
        return std::ptr::null_mut();
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    jstr(&mut env, &s)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_surge_app_Native_version<'l>(mut env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    let s = unsafe { CStr::from_ptr(surge_version()) }.to_string_lossy().into_owned();
    jstr(&mut env, &s)
}
