//! Sending side: offer → push missing chunks in parallel → confirm.

use std::{
    fs::File,
    future::Future,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use quinn::Connection;
use tokio::task::JoinSet;

use super::{
    Progress, Rejected, Report, TransferOptions, bit_get, chunk_count, empty_bitmap, pio,
};
use crate::{
    DeviceId, Node, PROTOCOL_VERSION,
    frame::{read_msg, write_msg},
    protocol::{ChunkHeader, DataHello, FileEntry, Hello, Msg, Offer},
    transport::PeerConn,
};

/// A file or directory to send, with its local source path.
#[derive(Clone, Debug)]
pub struct LocalEntry {
    pub entry: FileEntry,
    pub src: PathBuf,
    pub mtime_ns: u128,
}

/// Expand `paths` (files and directories, recursively) into transfer entries.
/// Relative names start at each path's final component. Symlinks inside
/// directories are skipped.
pub fn collect_entries(paths: &[PathBuf]) -> Result<Vec<LocalEntry>> {
    let mut out = Vec::new();
    for p in paths {
        let meta = std::fs::metadata(p).with_context(|| format!("reading {}", p.display()))?;
        let name = p
            .file_name()
            .ok_or_else(|| anyhow!("cannot send {}", p.display()))?
            .to_string_lossy()
            .into_owned();
        push(&mut out, p, name.clone(), &meta);
        if meta.is_dir() {
            walk(&mut out, p, &name)?;
        }
    }
    Ok(out)
}

fn push(out: &mut Vec<LocalEntry>, p: &Path, rel: String, meta: &std::fs::Metadata) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    out.push(LocalEntry {
        entry: FileEntry {
            path: rel,
            size: if meta.is_dir() { 0 } else { meta.len() },
            is_dir: meta.is_dir(),
        },
        src: p.to_path_buf(),
        mtime_ns,
    });
}

fn walk(out: &mut Vec<LocalEntry>, dir: &Path, rel: &str) -> Result<()> {
    let mut items: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    items.sort_by_key(|e| e.file_name());
    for item in items {
        let ft = item.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let child_rel = format!("{rel}/{}", item.file_name().to_string_lossy());
        let meta = item.metadata()?;
        push(out, &item.path(), child_rel.clone(), &meta);
        if ft.is_dir() {
            walk(out, &item.path(), &child_rel)?;
        }
    }
    Ok(())
}

fn transfer_id(entries: &[LocalEntry], chunk: u32) -> [u8; 16] {
    let mut h = blake3::Hasher::new_derive_key("surge transfer id v1");
    h.update(&chunk.to_le_bytes());
    for e in entries {
        h.update(e.entry.path.as_bytes());
        h.update(&[0, e.entry.is_dir as u8]);
        h.update(&e.entry.size.to_le_bytes());
        h.update(&e.mtime_ns.to_le_bytes());
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(&h.finalize().as_bytes()[..16]);
    id
}

/// Send files/directories to a connected peer.
pub async fn send_paths(
    peer: &PeerConn,
    paths: &[PathBuf],
    opts: &TransferOptions,
    progress: &Arc<Progress>,
) -> Result<Report> {
    let paths = paths.to_vec();
    let entries = tokio::task::spawn_blocking(move || collect_entries(&paths)).await??;
    send_entries(peer, Arc::new(entries), opts, progress, Instant::now()).await
}

/// Send with automatic reconnect + resume. `resolve` is called before every
/// attempt and returns where the peer currently is (address may change when
/// it roams between networks) and optionally which device id to insist on.
/// `on_connect` fires after each successful (re)connection, e.g. to show the
/// pairing code.
pub async fn send_with_retry<F, Fut>(
    node: &Node,
    mut resolve: F,
    on_connect: &(dyn Fn(&PeerConn) + Send + Sync),
    paths: &[PathBuf],
    opts: &TransferOptions,
    progress: &Arc<Progress>,
    give_up_after: Duration,
) -> Result<Report>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(SocketAddr, Option<DeviceId>)>>,
{
    let p = paths.to_vec();
    let entries = Arc::new(tokio::task::spawn_blocking(move || collect_entries(&p)).await??);
    let start = Instant::now();
    let deadline = start + give_up_after;
    let mut backoff = Duration::from_millis(150);
    loop {
        let attempt = async {
            let (addr, expect) = resolve().await?;
            let pc = match expect {
                Some(id) => node.connect_to(addr, id).await?,
                None => node.connect(addr).await?,
            };
            on_connect(&pc);
            send_entries(&pc, entries.clone(), opts, progress, start).await
        };
        match attempt.await {
            Ok(r) => return Ok(r),
            Err(e) if e.is::<Rejected>() => return Err(e),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e.context("giving up after retries"));
                }
                tracing::warn!("transfer interrupted ({e:#}); reconnecting in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

async fn send_entries(
    peer: &PeerConn,
    entries: Arc<Vec<LocalEntry>>,
    opts: &TransferOptions,
    progress: &Arc<Progress>,
    start: Instant,
) -> Result<Report> {
    let chunk = opts.chunk_size;
    let offer = Offer {
        transfer_id: transfer_id(&entries, chunk),
        from: Hello {
            name: opts.device_name.clone(),
            platform: crate::platform().into(),
            version: PROTOCOL_VERSION,
        },
        chunk_size: chunk,
        files: entries.iter().map(|e| e.entry.clone()).collect(),
    };
    let total = offer.total_bytes();
    progress.total.store(total, Ordering::Relaxed);

    let (mut ctl_tx, mut ctl_rx) = peer.conn.open_bi().await?;
    write_msg(&mut ctl_tx, &Msg::Offer(offer.clone())).await?;
    let mut have = match read_msg(&mut ctl_rx).await? {
        Msg::Accept(a) => a.have,
        Msg::Reject { reason } => return Err(Rejected(reason).into()),
        other => bail!("unexpected reply to offer: {other:?}"),
    };

    let mut streams_total = 0u32;
    for _round in 0..8 {
        let jobs = missing_jobs(&offer, &have);
        let missing: u64 = jobs.iter().map(|&(f, c)| chunk_len(&offer, f, c) as u64).sum();
        progress.done.store(total - missing, Ordering::Relaxed);
        if !jobs.is_empty() {
            streams_total += push_chunks(&peer.conn, &offer, &entries, jobs, opts, progress).await?;
        }
        write_msg(&mut ctl_tx, &Msg::SenderDone { streams: streams_total }).await?;
        match read_msg(&mut ctl_rx).await? {
            Msg::Complete { files, bytes } => {
                let _ = ctl_tx.finish();
                return Ok(Report {
                    files,
                    total_bytes: bytes,
                    wire_bytes: progress.wire.load(Ordering::Relaxed),
                    elapsed: start.elapsed(),
                });
            }
            Msg::Missing { have: h } => {
                tracing::warn!("receiver reported missing chunks; resending");
                have = h;
            }
            other => bail!("unexpected reply: {other:?}"),
        }
    }
    bail!("transfer did not converge")
}

fn chunk_len(offer: &Offer, file: u32, idx: u64) -> u32 {
    let size = offer.files[file as usize].size;
    let off = idx * offer.chunk_size as u64;
    (size - off).min(offer.chunk_size as u64) as u32
}

fn missing_jobs(offer: &Offer, have: &[Vec<u64>]) -> Vec<(u32, u64)> {
    let mut jobs = Vec::new();
    for (i, f) in offer.files.iter().enumerate() {
        if f.is_dir || f.size == 0 {
            continue;
        }
        let n = chunk_count(f.size, offer.chunk_size);
        let empty;
        let bm = match have.get(i) {
            Some(b) if b.len() == n.div_ceil(64) as usize => b,
            _ => {
                empty = empty_bitmap(n);
                &empty
            }
        };
        for c in 0..n {
            if !bit_get(bm, c) {
                jobs.push((i as u32, c));
            }
        }
    }
    jobs
}

/// Push `jobs` over parallel uni streams. Returns how many streams were used.
async fn push_chunks(
    conn: &Connection,
    offer: &Offer,
    entries: &Arc<Vec<LocalEntry>>,
    jobs: Vec<(u32, u64)>,
    opts: &TransferOptions,
    progress: &Arc<Progress>,
) -> Result<u32> {
    let n = opts.streams.clamp(1, 64).min(jobs.len());
    let jobs = Arc::new(jobs);
    let next = Arc::new(AtomicUsize::new(0));
    let offer = Arc::new(offer.clone());
    let mut set = JoinSet::new();
    for _ in 0..n {
        set.spawn(worker(
            conn.clone(),
            offer.clone(),
            entries.clone(),
            jobs.clone(),
            next.clone(),
            opts.io_buf.max(16 << 10),
            progress.clone(),
        ));
    }
    let mut first_err = None;
    while let Some(r) = set.join_next().await {
        if let Err(e) = r.map_err(anyhow::Error::from).and_then(|r| r) {
            first_err.get_or_insert(e);
            set.abort_all();
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(n as u32),
    }
}

type ReadResult = io::Result<(Vec<u8>, usize)>;

fn spawn_read(
    f: Arc<File>,
    mut buf: Vec<u8>,
    offset: u64,
    n: usize,
) -> tokio::task::JoinHandle<ReadResult> {
    tokio::task::spawn_blocking(move || {
        if buf.len() < n {
            buf.resize(n, 0);
        }
        pio::read_at_full(&f, &mut buf[..n], offset)?;
        Ok((buf, n))
    })
}

async fn worker(
    conn: Connection,
    offer: Arc<Offer>,
    entries: Arc<Vec<LocalEntry>>,
    jobs: Arc<Vec<(u32, u64)>>,
    next: Arc<AtomicUsize>,
    io_buf: usize,
    progress: Arc<Progress>,
) -> Result<()> {
    let mut s = conn.open_uni().await?;
    write_msg(&mut s, &DataHello { transfer_id: offer.transfer_id }).await?;
    let mut cur: Option<(u32, Arc<File>)> = None;
    let mut pool: Vec<Vec<u8>> = Vec::with_capacity(2);
    let chunk = offer.chunk_size as u64;

    loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(&(fi, ci)) = jobs.get(i) else { break };
        let file = match &cur {
            Some((f, h)) if *f == fi => h.clone(),
            _ => {
                let path = entries[fi as usize].src.clone();
                let h = Arc::new(
                    tokio::task::spawn_blocking(move || File::open(&path))
                        .await?
                        .context("opening source file")?,
                );
                cur = Some((fi, h.clone()));
                h
            }
        };
        let off = ci * chunk;
        let len = chunk_len(&offer, fi, ci) as usize;
        write_msg(&mut s, &ChunkHeader { file: fi, index: ci, len: len as u32 }).await?;

        // Double-buffered: read piece k+1 from disk while piece k goes out.
        let mut hasher = blake3::Hasher::new();
        let first = len.min(io_buf);
        let mut pending = Some(spawn_read(file.clone(), pool.pop().unwrap_or_default(), off, first));
        let mut pos = 0usize;
        while let Some(h) = pending.take() {
            let (buf, n) = h.await??;
            pos += n;
            if pos < len {
                let m = (len - pos).min(io_buf);
                let spare = pool.pop().unwrap_or_default();
                pending = Some(spawn_read(file.clone(), spare, off + pos as u64, m));
            }
            hasher.update(&buf[..n]);
            s.write_all(&buf[..n]).await?;
            progress.done.fetch_add(n as u64, Ordering::Relaxed);
            progress.wire.fetch_add(n as u64, Ordering::Relaxed);
            pool.push(buf);
        }
        s.write_all(hasher.finalize().as_bytes()).await?;
    }
    s.finish()?;
    // Wait until the peer has acknowledged every byte of this stream.
    let _ = s.stopped().await;
    Ok(())
}
