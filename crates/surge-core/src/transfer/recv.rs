//! Receiving side: plan (or resume) → accept → verify+write chunks in place →
//! persist progress → finalize (atomic rename).

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::Ordering,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use quinn::RecvStream;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

use super::{
    Progress, Rejected, Report, bit_get, bit_set, chunk_count, empty_bitmap,
    names::{sanitize_rel_path, unique_name},
    pio,
};
use crate::{
    frame::{read_msg, read_msg_opt, write_msg},
    protocol::{Accept, ChunkHeader, Msg, Offer},
    session::Incoming,
    transport::PeerConn,
};

/// Called with each incoming offer; resolve to `true` to accept.
pub type Decider = Arc<dyn Fn(&PeerConn, &Offer) -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Clone)]
pub struct ReceiveOptions {
    pub dest: PathBuf,
    /// `None` = accept everything.
    pub decide: Option<Decider>,
    pub max_files: usize,
    pub io_buf: usize,
    /// How often progress is made durable for resume.
    pub flush_interval: Duration,
}

impl ReceiveOptions {
    pub fn new(dest: impl Into<PathBuf>) -> Self {
        Self {
            dest: dest.into(),
            decide: None,
            max_files: 1_000_000,
            io_buf: 256 << 10,
            flush_interval: Duration::from_secs(2),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RecvState {
    /// Final absolute paths (lossy UTF-8) per offer entry.
    paths: Vec<String>,
    have: Vec<Vec<u64>>,
}

struct Shared {
    finals: Vec<PathBuf>,
    parts: Vec<PathBuf>,
    sizes: Vec<u64>,
    chunk: u32,
    have: Mutex<Vec<Vec<u64>>>,
    dirty: Mutex<HashSet<u32>>,
    progress: Arc<Progress>,
    io_buf: usize,
}

fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".surge-part");
    PathBuf::from(s)
}

/// One in-flight receive per (sender, transfer): a newer connection for the
/// same transfer (e.g. after a drop) cancels the stale one and takes over.
struct Slot {
    lock: tokio::sync::Mutex<()>,
    cancel: Mutex<Arc<Notify>>,
}
static ACTIVE: LazyLock<Mutex<HashMap<String, Arc<Slot>>>> = LazyLock::new(Default::default);

/// Handle an incoming `Offer` request (the `first` message of `inc`).
pub async fn receive_offer(
    inc: Incoming,
    opts: &ReceiveOptions,
    progress: Arc<Progress>,
) -> Result<Report> {
    let Incoming { peer, first, mut send, mut recv, registry } = inc;
    let Msg::Offer(offer) = first else { bail!("not an offer") };

    let reject = |reason: &str| Msg::Reject { reason: reason.to_string() };
    if !(64 << 10..=64 << 20).contains(&offer.chunk_size) {
        write_msg(&mut send, &reject("unsupported chunk size")).await?;
        bail!(Rejected("unsupported chunk size".into()));
    }
    if offer.files.len() > opts.max_files {
        write_msg(&mut send, &reject("too many files")).await?;
        bail!(Rejected("too many files".into()));
    }
    if let Some(decide) = &opts.decide {
        if !decide(&peer, &offer).await {
            write_msg(&mut send, &reject("declined")).await?;
            let _ = send.finish();
            return Err(Rejected("declined".into()).into());
        }
    }
    let start = Instant::now();

    // Serialize with any stale receive of the same transfer.
    let key = {
        let mut h = blake3::Hasher::new_derive_key("surge recv state v1");
        h.update(&peer.peer_id.0);
        h.update(&offer.transfer_id);
        h.update(opts.dest.to_string_lossy().as_bytes());
        hex::encode(&h.finalize().as_bytes()[..16])
    };
    let slot = ACTIVE
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_insert_with(|| {
            Arc::new(Slot { lock: Default::default(), cancel: Mutex::new(Arc::new(Notify::new())) })
        })
        .clone();
    slot.cancel.lock().unwrap().notify_one();
    let _guard = slot.lock.lock().await;
    let cancel = Arc::new(Notify::new());
    *slot.cancel.lock().unwrap() = cancel.clone();

    let state_path = opts.dest.join(".surge-state").join(format!("{key}.state"));
    let (dest, sp, off) = (opts.dest.clone(), state_path.clone(), offer.clone());
    let (finals, have) =
        tokio::task::spawn_blocking(move || plan_or_resume(&dest, &off, &sp)).await??;

    let sizes: Vec<u64> = offer.files.iter().map(|f| if f.is_dir { 0 } else { f.size }).collect();
    let total: u64 = sizes.iter().sum();
    let have_bytes: u64 = offer
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            (0..chunk_count(sizes[i], offer.chunk_size))
                .filter(|&c| bit_get(&have[i], c))
                .map(|c| chunk_len(f.size, offer.chunk_size, c) as u64)
                .sum::<u64>()
        })
        .sum();
    progress.total.store(total, Ordering::Relaxed);
    progress.done.store(have_bytes, Ordering::Relaxed);

    let shared = Arc::new(Shared {
        parts: finals.iter().map(|p| part_path(p)).collect(),
        finals,
        sizes,
        chunk: offer.chunk_size,
        have: Mutex::new(have.clone()),
        dirty: Mutex::new(HashSet::new()),
        progress: progress.clone(),
        io_buf: opts.io_buf.max(16 << 10),
    });

    let mut streams = registry.register(offer.transfer_id);
    write_msg(&mut send, &Msg::Accept(Accept { have })).await?;

    // Data stream processors.
    let (fin_tx, mut fin_rx) = watch::channel(0u32);
    let sh = shared.clone();
    let acceptor = tokio::spawn(async move {
        let fin_tx = Arc::new(fin_tx);
        while let Some(s) = streams.rx.recv().await {
            let sh = sh.clone();
            let fin_tx = fin_tx.clone();
            tokio::spawn(async move {
                if let Err(e) = process_stream(s, &sh).await {
                    tracing::debug!("data stream ended early: {e:#}");
                }
                fin_tx.send_modify(|c| *c += 1);
            });
        }
    });

    // Periodic durability.
    let sh = shared.clone();
    let sp = state_path.clone();
    let interval = opts.flush_interval;
    let flusher = tokio::spawn(async move {
        let mut t = tokio::time::interval(interval);
        t.tick().await;
        loop {
            t.tick().await;
            let _ = persist(sh.clone(), sp.clone()).await;
        }
    });

    let result: Result<Report> = async {
        loop {
            let msg: Msg = tokio::select! {
                m = read_msg(&mut recv) => m?,
                _ = cancel.notified() => bail!("superseded by a newer connection"),
            };
            let Msg::SenderDone { streams: n } = msg else { bail!("unexpected message {msg:?}") };
            // Every stream is acknowledged by QUIC before SenderDone is sent, so
            // the data is local; wait for our tasks to finish writing it.
            let _ = tokio::time::timeout(Duration::from_secs(60), fin_rx.wait_for(|c| *c >= n)).await;
            let snapshot = shared.have.lock().unwrap().clone();
            if is_complete(&shared, &snapshot) {
                let sh = shared.clone();
                let sp = state_path.clone();
                let files = tokio::task::spawn_blocking(move || finalize(&sh, &sp)).await??;
                write_msg(&mut send, &Msg::Complete { files, bytes: total }).await?;
                let _ = send.finish();
                // Give the final frame a moment to be delivered.
                let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
                return Ok(Report {
                    files,
                    total_bytes: total,
                    wire_bytes: progress.wire.load(Ordering::Relaxed),
                    elapsed: start.elapsed(),
                });
            }
            write_msg(&mut send, &Msg::Missing { have: snapshot }).await?;
        }
    }
    .await;

    acceptor.abort();
    flusher.abort();
    if result.is_err() {
        // Make whatever arrived durable so the next attempt resumes.
        let _ = persist(shared.clone(), state_path.clone()).await;
    }
    result
}

fn chunk_len(size: u64, chunk: u32, idx: u64) -> u32 {
    (size - idx * chunk as u64).min(chunk as u64) as u32
}

fn is_complete(sh: &Shared, have: &[Vec<u64>]) -> bool {
    sh.sizes.iter().enumerate().all(|(i, &s)| {
        (0..chunk_count(s, sh.chunk)).all(|c| bit_get(&have[i], c))
    })
}

async fn process_stream(mut s: RecvStream, sh: &Shared) -> Result<()> {
    let mut cur: Option<(u32, Arc<File>)> = None;
    let mut pool: Vec<Vec<u8>> = Vec::with_capacity(2);
    while let Some(h) = read_msg_opt::<_, ChunkHeader>(&mut s).await? {
        let fi = h.file as usize;
        let Some(&size) = sh.sizes.get(fi) else { bail!("bad file index") };
        if h.index >= chunk_count(size, sh.chunk) || h.len != chunk_len(size, sh.chunk, h.index) {
            bail!("bad chunk header {h:?}");
        }
        let file = match &cur {
            Some((f, file)) if *f == h.file => file.clone(),
            _ => {
                let p = sh.parts[fi].clone();
                let f = Arc::new(
                    tokio::task::spawn_blocking(move || OpenOptions::new().write(true).open(p))
                        .await??,
                );
                cur = Some((h.file, f.clone()));
                f
            }
        };
        let off = h.index * sh.chunk as u64;
        let len = h.len as usize;
        let mut hasher = blake3::Hasher::new();
        let mut inflight: Option<tokio::task::JoinHandle<io::Result<Vec<u8>>>> = None;
        let mut pos = 0usize;
        // Double-buffered: receive piece k+1 while piece k is written to disk.
        while pos < len {
            let n = (len - pos).min(sh.io_buf);
            let mut buf = pool.pop().unwrap_or_default();
            if buf.len() < n {
                buf.resize(n, 0);
            }
            s.read_exact(&mut buf[..n]).await?;
            hasher.update(&buf[..n]);
            if let Some(h) = inflight.take() {
                pool.push(h.await??);
            }
            let f = file.clone();
            let at = off + pos as u64;
            inflight = Some(tokio::task::spawn_blocking(move || {
                pio::write_at_full(&f, &buf[..n], at)?;
                Ok(buf)
            }));
            pos += n;
            sh.progress.wire.fetch_add(n as u64, Ordering::Relaxed);
        }
        if let Some(h) = inflight.take() {
            pool.push(h.await??);
        }
        let mut trailer = [0u8; 32];
        s.read_exact(&mut trailer).await?;
        if hasher.finalize().as_bytes() == &trailer {
            let mut have = sh.have.lock().unwrap();
            if !bit_get(&have[fi], h.index) {
                bit_set(&mut have[fi], h.index);
                sh.progress.done.fetch_add(len as u64, Ordering::Relaxed);
            }
            drop(have);
            sh.dirty.lock().unwrap().insert(h.file);
        } else {
            tracing::warn!("chunk {} of file {} failed verification; will be resent", h.index, fi);
        }
    }
    Ok(())
}

/// Snapshot bitmap → fdatasync touched files → write state. Ordering makes
/// every bit in the saved state refer to data that is already on disk.
async fn persist(sh: Arc<Shared>, state_path: PathBuf) -> Result<()> {
    let snapshot = sh.have.lock().unwrap().clone();
    let dirty: Vec<u32> = sh.dirty.lock().unwrap().drain().collect();
    tokio::task::spawn_blocking(move || -> Result<()> {
        for fi in dirty {
            if let Ok(f) = OpenOptions::new().write(true).open(&sh.parts[fi as usize]) {
                let _ = f.sync_data();
            }
        }
        write_state(&state_path, &sh.finals, &snapshot)
    })
    .await?
}

fn write_state(path: &Path, finals: &[PathBuf], have: &[Vec<u64>]) -> Result<()> {
    let st = RecvState {
        paths: finals.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        have: have.to_vec(),
    };
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, postcard::to_stdvec(&st)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Resume from saved state if it matches the offer, else lay out a fresh,
/// collision-free set of destination paths and preallocate part files.
fn plan_or_resume(dest: &Path, offer: &Offer, state_path: &Path) -> Result<(Vec<PathBuf>, Vec<Vec<u64>>)> {
    std::fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let n_chunks = |i: usize| {
        let f = &offer.files[i];
        if f.is_dir { 0 } else { chunk_count(f.size, offer.chunk_size) }
    };

    if let Ok(bytes) = std::fs::read(state_path) {
        if let Ok(st) = postcard::from_bytes::<RecvState>(&bytes) {
            let shape_ok = st.paths.len() == offer.files.len()
                && st.have.len() == offer.files.len()
                && (0..offer.files.len()).all(|i| st.have[i].len() == n_chunks(i).div_ceil(64) as usize);
            if shape_ok {
                let finals: Vec<PathBuf> = st.paths.iter().map(PathBuf::from).collect();
                let mut have = st.have;
                for (i, f) in offer.files.iter().enumerate() {
                    if f.is_dir {
                        std::fs::create_dir_all(&finals[i])?;
                    } else if f.size == 0 {
                        if !finals[i].exists() {
                            File::create(&finals[i])?;
                        }
                    } else if !part_path(&finals[i]).exists() {
                        // Part vanished: start that file over.
                        have[i] = empty_bitmap(n_chunks(i));
                        prealloc(&part_path(&finals[i]), f.size)?;
                    }
                }
                return Ok((finals, have));
            }
        }
    }

    let mut top_map: HashMap<String, String> = HashMap::new();
    let mut taken_top: HashSet<String> = HashSet::new();
    let mut planned: HashSet<PathBuf> = HashSet::new();
    let mut finals = Vec::with_capacity(offer.files.len());
    let mut have = Vec::with_capacity(offer.files.len());
    for (i, f) in offer.files.iter().enumerate() {
        let rel = sanitize_rel_path(&f.path).unwrap_or_else(|| PathBuf::from("unnamed"));
        let mut comps = rel.components();
        let top = comps.next().unwrap().as_os_str().to_string_lossy().into_owned();
        let rest: PathBuf = comps.collect();
        let mapped = top_map
            .entry(top.clone())
            .or_insert_with(|| {
                let u = unique_name(dest, &top, &taken_top);
                taken_top.insert(u.clone());
                u
            })
            .clone();
        let mut path = dest.join(mapped);
        if !rest.as_os_str().is_empty() {
            path.push(rest);
        }
        if !f.is_dir && planned.contains(&path) {
            // Two offer entries sanitized to the same name.
            let parent = path.parent().unwrap().to_path_buf();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let taken: HashSet<String> = planned
                .iter()
                .filter(|p| p.parent() == Some(&parent))
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            path = parent.join(unique_name(&parent, &name, &taken));
        }
        if f.is_dir {
            std::fs::create_dir_all(&path)?;
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if f.size == 0 {
                File::create(&path)?;
            } else {
                prealloc(&part_path(&path), f.size)?;
            }
            planned.insert(path.clone());
        }
        have.push(empty_bitmap(n_chunks(i)));
        finals.push(path);
    }
    write_state(state_path, &finals, &have)?;
    Ok((finals, have))
}

fn prealloc(p: &Path, size: u64) -> Result<()> {
    let f = OpenOptions::new().create(true).write(true).truncate(false).open(p)?;
    f.set_len(size)?;
    Ok(())
}

fn finalize(sh: &Shared, state_path: &Path) -> Result<u32> {
    let mut files = 0u32;
    for (i, &size) in sh.sizes.iter().enumerate() {
        if size == 0 {
            if sh.finals[i].is_file() {
                files += 1;
            }
            continue;
        }
        let part = &sh.parts[i];
        File::open(part)?.sync_all().ok();
        let mut target = sh.finals[i].clone();
        if target.exists() {
            let parent = target.parent().unwrap().to_path_buf();
            let name = target.file_name().unwrap().to_string_lossy().into_owned();
            target = parent.join(unique_name(&parent, &name, &HashSet::new()));
        }
        std::fs::rename(part, &target)
            .with_context(|| format!("renaming into {}", target.display()))?;
        files += 1;
    }
    let _ = std::fs::remove_file(state_path);
    Ok(files)
}
