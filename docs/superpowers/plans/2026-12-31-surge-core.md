# Surge Phase 1–2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the shared Rust engine (secure QUIC transport, discovery, pairing, parallel resumable file transfer, cast and media-cast protocol) plus a CLI that proves it end to end.

**Architecture:** `surge-core` is a tokio library. A device has one QUIC endpoint (server + client) authenticated by a self-signed cert whose BLAKE3 hash is the device id. Transfers use one control bi-stream plus N parallel uni data streams, with positional writes and a resume bitmap. Casting reuses the same connection.

**Tech Stack:** Rust 2024, tokio, quinn 0.11 (BBR), rustls 0.23 (ring), rcgen, blake3, postcard/serde, mdns-sd, clap.

**Spec:** `docs/superpowers/specs/2026-12-31-surge-design.md`

## Global Constraints
- TLS 1.3 only, ALPN `surge/1`, mutual cert auth. Device id = hex(BLAKE3(cert DER))[..32].
- mDNS service type `_surge._udp.local.`. Default port 47800 (0 = ephemeral in tests).
- Chunk size 4 MiB, 8 parallel data streams by default. Both configurable in `TransferOptions`.
- Incoming files are written to `<name>.surge-part` with a sidecar `<name>.surge-part.map`, then atomically renamed after BLAKE3 verification.
- File names from peers are sanitized: no path traversal, no absolute paths.
- Every frame on a stream is a u32-LE length prefix followed by a postcard payload, max 16 MiB.

## Review Focus
1. Malicious file names (`../../etc/passwd`, `C:\x`, empty) → sanitized into the target dir (test in Task 3).
2. Connection killed mid-transfer → resend sends only missing chunks, and the final hash matches (test in Task 3).
3. Zero-byte files and empty directories → transferred correctly (test in Task 3).
4. Untrusted peer when `require_trust` is on → rejected before any data is written (test in Task 2).
5. Name collision with an existing file → saved as `name (1).ext` and never overwritten (test in Task 3).

---

### Task 1: Identity, framing, protocol messages
**Files:** `crates/surge-core/src/{identity.rs,frame.rs,protocol.rs,lib.rs}`
**Produces:** `Identity::load_or_create(dir) -> Result<Identity>`, `Identity::ephemeral()`, `identity.device_id() -> DeviceId`, `device_id_of(cert_der:&[u8]) -> DeviceId`, `frame::{write_msg, read_msg}`, enum `Msg`.
- [ ] Tests: `identity_persists_and_reloads` (same id twice), `frame_roundtrip` (Msg survives write/read over a duplex).
- [ ] Implement and make the tests pass. Commit.

### Task 2: Transport, pairing code, trust store
**Files:** `transport.rs`, `trust.rs`
**Produces:** `Node::bind(identity, addr, opts) -> Node`, `node.connect(addr) -> PeerConn`, `node.accept() -> PeerConn`, `PeerConn{conn, peer_id}`, `pairing_code(a,b)->String` (6 digits, symmetric), `TrustStore::{load, trust, is_trusted}`.
- [ ] Tests: `connect_and_identify` (both sides see the other's id), `pairing_code_symmetric`, `untrusted_rejected`.
- [ ] Implement and make the tests pass. Commit.

### Task 3: Parallel resumable transfer
**Files:** `transfer/{mod.rs,send.rs,recv.rs,resume.rs,names.rs}`
**Produces:** `send_paths(&PeerConn, paths, TransferOptions, progress_tx) -> Result<Report>`, `receive(&PeerConn, dest_dir, ReceiveOptions, progress_tx) -> Result<Report>`.
- [ ] Tests: `transfer_tree_matches` (dir with nested and zero-byte files), `resume_after_interrupt`, `sanitizes_names`, `no_overwrite`.
- [ ] Implement and make the tests pass. Commit.

### Task 4: Discovery
**Files:** `discovery.rs`
**Produces:** `Discovery::start(identity, name, port) -> Discovery`, `discovery.peers() -> Vec<PeerInfo>`, `discovery.events() -> broadcast::Receiver<PeerInfo>`. mDNS plus a UDP broadcast beacon on port 47801.
- [ ] Test: `beacon_roundtrip` (encode/decode of the beacon payload; mDNS is integration-only).
- [ ] Implement and make the test pass. Commit.

### Task 5: CLI + benchmark
**Files:** `crates/surge-cli/src/main.rs`
**Commands:** `surge id`, `surge receive [--dir] [--port]`, `surge send <paths..> --to <addr|name>`, `surge devices`, `surge bench --size 2G`, `surge cast-media <file> --to`, `surge watch` (media receiver).
- [ ] Smoke test: send a 1 GiB file over loopback between two processes and compare hashes. Commit.

### Task 6: Cast protocol + media cast
**Files:** `cast/{mod.rs,media.rs,screen.rs}`
**Produces:** `serve_media(&PeerConn, path)` (answers `RangeRequest{offset,len}`), `MediaReader` (an AsyncRead+AsyncSeek over the remote file, with read-ahead), screen-frame types `FrameHeader` and `InputEvent` with `send_frame`/`recv_frame`.
- [ ] Tests: `media_ranges_match_file`, `frame_roundtrip`. Commit.

### Task 7: Platform shells (scaffold)
**Files:** `apps/` README per platform, plus a `surge-ffi` crate exposing a C ABI for Kotlin/Swift.
- [ ] `cargo check --target x86_64-pc-windows-gnu` and the Android target if the toolchain is available. Commit.
