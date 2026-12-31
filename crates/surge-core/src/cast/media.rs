//! Media casting: the viewer streams the *original* file on demand.
//!
//! The source announces a file with `Msg::CastMedia`. The viewer reads any byte
//! range via `Msg::MediaRange` on fresh bi streams (one QUIC round trip per
//! seek), typically exposed to a native player through [`super::http`].

use std::{
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use anyhow::{Context, Result, bail};
use quinn::{Connection, RecvStream, SendStream};


use crate::{
    frame::{read_msg, read_msg_opt, write_msg},
    protocol::{Hello, MediaInfo, Msg},
    session::Incoming,
    transfer::pio,
    transport::PeerConn,
};

/// Files this device currently makes available for range reads.
#[derive(Default)]
pub struct MediaLibrary {
    items: RwLock<HashMap<[u8; 16], (PathBuf, u64)>>,
}

impl MediaLibrary {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Share `path` and describe it.
    pub fn share(&self, path: &Path, from: Hello) -> Result<MediaInfo> {
        let meta = std::fs::metadata(path).with_context(|| format!("opening {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        let mut h = blake3::Hasher::new_derive_key("surge media id v1");
        h.update(path.to_string_lossy().as_bytes());
        h.update(&meta.len().to_le_bytes());
        h.update(
            &std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        );
        let mut id = [0u8; 16];
        id.copy_from_slice(&h.finalize().as_bytes()[..16]);
        self.items.write().unwrap().insert(id, (path.to_path_buf(), meta.len()));
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(MediaInfo { from, media_id: id, mime: guess_mime(&name).into(), name, size: meta.len() })
    }

    pub fn unshare(&self, id: &[u8; 16]) {
        self.items.write().unwrap().remove(id);
    }

    fn get(&self, id: &[u8; 16]) -> Option<(PathBuf, u64)> {
        self.items.read().unwrap().get(id).cloned()
    }
}

/// Source side: announce `path` to the viewer and keep it shared until the
/// viewer stops or disconnects.
pub async fn cast_media(peer: &PeerConn, lib: &Arc<MediaLibrary>, path: &Path, from: Hello) -> Result<()> {
    let info = lib.share(path, from)?;
    let id = info.media_id;
    let res = async {
        let (mut send, mut recv) = peer.conn.open_bi().await?;
        write_msg(&mut send, &Msg::CastMedia(info)).await?;
        match read_msg(&mut recv).await? {
            Msg::CastAccepted => {}
            Msg::Reject { reason } => bail!("viewer declined: {reason}"),
            other => bail!("unexpected reply {other:?}"),
        }
        // Stay alive until the viewer says Stop or the stream closes.
        while let Ok(Some(m)) = read_msg_opt::<_, Msg>(&mut recv).await {
            if m == Msg::Stop {
                break;
            }
        }
        let _ = send.finish();
        Ok(())
    }
    .await;
    lib.unshare(&id);
    res
}

/// Source side: answer one `MediaRange` request.
pub async fn serve_range(inc: Incoming, lib: &MediaLibrary) -> Result<()> {
    let Incoming { first, mut send, .. } = inc;
    let Msg::MediaRange { media_id, offset, len } = first else { bail!("not a range request") };
    let Some((path, size)) = lib.get(&media_id) else {
        let _ = send.reset(404u32.into());
        bail!("unknown media id");
    };
    let start = offset.min(size);
    let end = start.saturating_add(len).min(size);
    let file = Arc::new(tokio::task::spawn_blocking(move || File::open(path)).await??);
    const PIECE: u64 = 256 << 10;
    let mut pos = start;
    let mut buf = Vec::new();
    while pos < end {
        let n = (end - pos).min(PIECE) as usize;
        let f = file.clone();
        let mut b = std::mem::take(&mut buf);
        b.resize(n, 0);
        let at = pos;
        buf = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            pio::read_at_full(&f, &mut b[..n], at)?;
            Ok(b)
        })
        .await??;
        if send.write_all(&buf[..n]).await.is_err() {
            // Viewer seeked away and cancelled this range — normal.
            return Ok(());
        }
        pos += n as u64;
    }
    let _ = send.finish();
    Ok(())
}

/// Viewer side handle to a remote media file.
pub struct RemoteMedia {
    pub info: MediaInfo,
    conn: Connection,
    ctl: tokio::sync::Mutex<SendStream>,
}

impl RemoteMedia {
    /// Accept an incoming `CastMedia` request.
    pub async fn accept(inc: Incoming) -> Result<(Arc<Self>, RecvStream)> {
        let Incoming { peer, first, mut send, recv, .. } = inc;
        let Msg::CastMedia(info) = first else { bail!("not a media cast") };
        write_msg(&mut send, &Msg::CastAccepted).await?;
        Ok((Arc::new(Self { info, conn: peer.conn, ctl: tokio::sync::Mutex::new(send) }), recv))
    }

    /// Stream bytes `[offset, offset+len)` of the remote file.
    pub async fn open_range(&self, offset: u64, len: u64) -> Result<RecvStream> {
        let (mut send, recv) = self.conn.open_bi().await?;
        write_msg(&mut send, &Msg::MediaRange { media_id: self.info.media_id, offset, len }).await?;
        let _ = send.finish();
        Ok(recv)
    }

    /// Read a whole range into memory (small reads, tests).
    pub async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let mut r = self.open_range(offset, len).await?;
        Ok(r.read_to_end(64 << 20).await?)
    }

    /// Tell the source we are done.
    pub async fn stop(&self) -> Result<()> {
        let mut ctl = self.ctl.lock().await;
        write_msg(&mut *ctl, &Msg::Stop).await?;
        let _ = ctl.finish();
        Ok(())
    }
}

/// Minimal extension → MIME table for common media.
pub fn guess_mime(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" | "m2ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Identity, Node, session};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn media_ranges_match_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        let data: Vec<u8> = (0..1_000_003u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let local = "127.0.0.1:0".parse().unwrap();
        let source = Node::bind(Identity::ephemeral().unwrap(), local, Default::default()).unwrap();
        let viewer = Node::bind(Identity::ephemeral().unwrap(), local, Default::default()).unwrap();
        let lib = MediaLibrary::new();

        // Viewer: accept the cast and hand the RemoteMedia to the test.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let v = viewer.clone();
        tokio::spawn(async move {
            let pc = v.accept().await.unwrap().unwrap();
            session::serve(pc, move |inc| {
                let tx = tx.clone();
                async move {
                    let (m, _ctl) = RemoteMedia::accept(inc).await?;
                    tx.send(m).unwrap();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .await
        });

        let pc = source.connect(viewer.local_addr().unwrap()).await.unwrap();
        // Source serves range requests on its side of the connection.
        let lib2 = lib.clone();
        tokio::spawn(session::serve(pc.clone(), move |inc| {
            let lib = lib2.clone();
            async move { serve_range(inc, &lib).await }
        }));
        let from = Hello { name: "laptop".into(), platform: "linux".into(), version: 1 };
        let p2 = path.clone();
        let lib3 = lib.clone();
        let caster = tokio::spawn(async move { cast_media(&pc, &lib3, &p2, from).await });

        let media = rx.recv().await.unwrap();
        assert_eq!(media.info.size, data.len() as u64);
        assert_eq!(media.info.mime, "video/mp4");
        assert_eq!(media.read_range(0, 100).await.unwrap(), &data[..100]);
        assert_eq!(media.read_range(999_000, 10_000).await.unwrap(), &data[999_000..]);
        assert_eq!(media.read_range(5_000_000, 10).await.unwrap(), Vec::<u8>::new());
        media.stop().await.unwrap();
        caster.await.unwrap().unwrap();
    }
}
