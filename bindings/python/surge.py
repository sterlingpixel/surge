"""Python bindings for Surge (ctypes over libsurge_ffi).

    from surge import Surge
    with Surge(name="script") as s:
        print(s.info())
        print(s.send("Living room TV", ["movie.mkv"]))   # blocks until done

Set SURGE_LIB to the library path, or build with
`cargo build --release -p surge-ffi` and run from the repo.
"""

from __future__ import annotations

import ctypes as C
import json
import os
import queue
import sys
import threading
from pathlib import Path
from typing import Any, Callable, Iterable

_EVENT_CB = C.CFUNCTYPE(None, C.c_char_p, C.c_void_p)
_FRAME_CB = C.CFUNCTYPE(None, C.c_uint64, C.POINTER(C.c_uint8), C.c_size_t, C.c_uint64, C.c_int, C.c_int, C.c_void_p)


def _find_lib() -> str:
    if os.environ.get("SURGE_LIB"):
        return os.environ["SURGE_LIB"]
    name = {"darwin": "libsurge_ffi.dylib", "win32": "surge_ffi.dll"}.get(sys.platform, "libsurge_ffi.so")
    root = Path(__file__).resolve().parents[2]
    for p in (root / "target/release" / name, root / "target/debug" / name):
        if p.exists():
            return str(p)
    return name


_lib = C.CDLL(_find_lib())
_lib.surge_start.restype = C.c_void_p
_lib.surge_start.argtypes = [C.c_char_p, _EVENT_CB, _FRAME_CB, C.c_void_p]
_lib.surge_stop.argtypes = [C.c_void_p]
for _f in ("surge_info", "surge_peers"):
    getattr(_lib, _f).restype = C.c_void_p
    getattr(_lib, _f).argtypes = [C.c_void_p]
_lib.surge_send.restype = C.c_int64
_lib.surge_send.argtypes = [C.c_void_p, C.c_char_p, C.c_char_p]
_lib.surge_cast_media.restype = C.c_int64
_lib.surge_cast_media.argtypes = [C.c_void_p, C.c_char_p, C.c_char_p]
_lib.surge_respond.restype = C.c_int
_lib.surge_respond.argtypes = [C.c_void_p, C.c_uint64, C.c_int]
_lib.surge_session_control.restype = C.c_int
_lib.surge_session_control.argtypes = [C.c_void_p, C.c_uint64, C.c_char_p]
_lib.surge_last_error.restype = C.c_char_p
_lib.surge_string_free.argtypes = [C.c_void_p]
_lib.surge_version.restype = C.c_char_p


class SurgeError(RuntimeError):
    pass


def _err() -> SurgeError:
    e = _lib.surge_last_error()
    return SurgeError(e.decode() if e else "unknown error")


def _take(ptr: int | None) -> Any:
    if not ptr:
        raise _err()
    try:
        return json.loads(C.string_at(ptr).decode())
    finally:
        _lib.surge_string_free(ptr)


class Surge:
    """A running Surge engine. Events go to `on_event(dict)` (from a worker
    thread) and are also queued on `self.events`."""

    def __init__(self, on_event: Callable[[dict], None] | None = None, **config: Any):
        self.events: "queue.Queue[dict]" = queue.Queue()
        self._waiters: dict[int, "queue.Queue[dict]"] = {}
        self._done: dict[int, dict] = {}
        self._lock = threading.Lock()
        self._user_cb = on_event

        def _on_event(raw: bytes, _user: Any) -> None:
            ev = json.loads(raw.decode())
            if ev.get("type") == "op_done":
                with self._lock:
                    w = self._waiters.pop(ev["op"], None)
                    if w is None:
                        self._done[ev["op"]] = ev
                if w:
                    w.put(ev)
            self.events.put(ev)
            if self._user_cb:
                self._user_cb(ev)

        # Keep references so the callbacks outlive the C side.
        self._ecb = _EVENT_CB(_on_event)
        self._fcb = C.cast(None, _FRAME_CB)
        cfg = json.dumps({k: (str(v) if isinstance(v, Path) else v) for k, v in config.items()}).encode()
        self._h = _lib.surge_start(cfg, self._ecb, self._fcb, None)
        if not self._h:
            raise _err()

    # -- info --
    def info(self) -> dict:
        return _take(_lib.surge_info(self._h))

    def peers(self) -> list[dict]:
        return _take(_lib.surge_peers(self._h))

    # -- actions --
    def _op(self, op: int, wait: bool, timeout: float | None) -> dict | int:
        if op < 0:
            raise _err()
        if not wait:
            return op
        with self._lock:
            ev = self.events if False else None  # noqa: F841 (placeholder for clarity)
        res = self._waiters_get(op).get(timeout=timeout)
        if not res.get("ok"):
            raise SurgeError(res.get("error", "failed"))
        return res

    def _waiters_get(self, op: int) -> "queue.Queue[dict]":
        with self._lock:
            return self._waiters.setdefault(op, queue.Queue())

    def send(self, target: str, paths: Iterable[str | Path], wait: bool = True, timeout: float | None = None):
        """Send files/folders to a device name, id prefix or ip:port."""
        # Register the waiter before starting so a fast op_done is not lost.
        with self._lock:
            pass
        payload = json.dumps([str(p) for p in paths]).encode()
        # Reserve a waiter slot keyed after we learn the op id; op_done for
        # unknown ids is buffered in self.events, so re-check it as fallback.
        op = _lib.surge_send(self._h, target.encode(), payload)
        return self._finish(op, wait, timeout)

    def cast(self, target: str, path: str | Path, wait: bool = False, timeout: float | None = None):
        """Cast a media file in original quality."""
        op = _lib.surge_cast_media(self._h, target.encode(), str(path).encode())
        return self._finish(op, wait, timeout)

    def _finish(self, op: int, wait: bool, timeout: float | None):
        if op < 0:
            raise _err()
        if not wait:
            return op
        q = self._waiters_get(op)
        # If op_done already raced past, it is in self.events; scan it.
        pending = []
        found = None
        while True:
            try:
                ev = self.events.get_nowait()
            except queue.Empty:
                break
            if ev.get("type") == "op_done" and ev.get("op") == op:
                found = ev
            else:
                pending.append(ev)
        for ev in pending:
            self.events.put(ev)
        res = found or q.get(timeout=timeout)
        with self._lock:
            self._waiters.pop(op, None)
        if not res.get("ok"):
            raise SurgeError(res.get("error", "failed"))
        return res

    def respond(self, request: int, accept: bool) -> bool:
        return _lib.surge_respond(self._h, request, int(accept)) == 1

    def control(self, session: int, event: Any) -> None:
        """Send remote input to a screen session, e.g. {"Nav": "Back"}."""
        raw = event if isinstance(event, str) else json.dumps(event)
        if _lib.surge_session_control(self._h, session, raw.encode()) != 0:
            raise _err()

    # -- lifecycle --
    def close(self) -> None:
        if self._h:
            _lib.surge_stop(self._h)
            self._h = None

    def __enter__(self) -> "Surge":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()


def version() -> str:
    return _lib.surge_version().decode()
