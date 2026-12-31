/* surge.h — C ABI for the Surge engine.
 *
 * Link against libsurge_ffi.{so,dylib,dll,a}. Used by the Android (JNI),
 * iOS/macOS (Swift), Windows (C#/P/Invoke), Python (ctypes) and Go (cgo) apps.
 *
 * Conventions
 *  - Structured data is UTF-8 JSON. Strings returned by Surge are freed with
 *    surge_string_free().
 *  - Pointer-returning calls give NULL on failure, int-returning calls give a
 *    negative value; surge_last_error() explains (thread-local, do not free).
 *  - Callbacks run on Surge worker threads. Marshal to your UI thread.
 */
#ifndef SURGE_H
#define SURGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct SurgeHandle SurgeHandle;
typedef struct SurgeScreen SurgeScreen;

/* Engine event as JSON: peer_found, incoming_offer, transfer_started,
 * transfer_progress, transfer_done, transfer_failed, media_session (with a
 * loopback "url" to hand to the native player), screen_session,
 * session_ended, op_done. `json` is valid only during the call. */
typedef void (*SurgeEventCb)(const char *json, void *user);

/* One encoded access unit (H.264/H.265/AV1 Annex-B) of an incoming mirror.
 * Feed straight into MediaCodec / VideoToolbox / MF / VAAPI. */
typedef void (*SurgeFrameCb)(uint64_t session, const uint8_t *data, size_t len,
                             uint64_t pts_us, int keyframe, int config, void *user);

/* Remote input for the mirroring source to inject (JSON InputEvent),
 * or "keyframe" / "stop" / {"Bitrate":kbps}. */
typedef void (*SurgeInputCb)(const char *json, void *user);

/* ---- lifecycle ---- */

/* config_json (nullable): {"name","port","config_dir","download_dir",
 *   "untrusted":"ask|accept|reject","streams","mdns","beacon","ephemeral_identity"}
 * on_frame may be NULL to refuse incoming screen mirrors. */
SurgeHandle *surge_start(const char *config_json, SurgeEventCb on_event,
                         SurgeFrameCb on_frame, void *user);
void surge_stop(SurgeHandle *h);

char *surge_info(SurgeHandle *h);   /* {"id","name","platform","port","download_dir"} */
char *surge_peers(SurgeHandle *h);  /* [{"id","name","platform","addrs","trusted"}] */

/* ---- transfer ---- */

/* target: device name, id prefix, or "ip:port". paths_json: ["a.mkv","dir/"].
 * Returns an op id; completion arrives as {"type":"op_done","op":id,...}. */
int64_t surge_send(SurgeHandle *h, const char *target, const char *paths_json);

/* Answer an incoming_offer event (accept != 0). Returns 1 if it was pending. */
int surge_respond(SurgeHandle *h, uint64_t request, int accept);

/* ---- casting: source side ---- */

/* Original-quality media cast with instant seek (no transcoding). */
int64_t surge_cast_media(SurgeHandle *h, const char *target, const char *path);

/* params_json: {"width","height","fps":60,"bitrate_kbps":12000,
 *               "codec":"h264|h265|av1","controllable":true}. Blocks until accepted. */
SurgeScreen *surge_screen_start(SurgeHandle *h, const char *target,
                                const char *params_json, SurgeInputCb on_input,
                                void *user);
/* Never blocks. 1 = queued, 0 = dropped for latency (send a keyframe next),
 * -1 = viewer gone. */
int surge_screen_push(SurgeScreen *s, const uint8_t *data, size_t len,
                      uint64_t pts_us, int keyframe, int config);
/* 1 if the encoder should emit an IDR now. Poll once per frame. */
int surge_screen_take_keyframe_request(SurgeScreen *s);
void surge_screen_stop(SurgeScreen *s);

/* ---- casting: viewer side ---- */

/* Send input to a screen_session: {"Touch":{"action":"Down","pointer":0,"x":0.5,"y":0.5}},
 * {"Scroll":{...}}, {"Key":{"code":..,"down":true,"mods":0}}, {"Text":"hi"},
 * {"Nav":"Back|Home|Recents|Power|VolumeUp|VolumeDown|PlayPause"},
 * {"Clipboard":"..."}, or "keyframe" / "stop". Media sessions accept "stop". */
int surge_session_control(SurgeHandle *h, uint64_t session, const char *input_json);

/* ---- misc ---- */
const char *surge_last_error(void);
void surge_string_free(char *s);
const char *surge_version(void);

#ifdef __cplusplus
}
#endif
#endif /* SURGE_H */
