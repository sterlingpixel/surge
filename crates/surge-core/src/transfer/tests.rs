use std::{path::Path, sync::Arc, time::Duration};

use tokio::sync::mpsc;

use super::*;
use crate::{Identity, Node, session};

fn local() -> std::net::SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn write_pattern(path: &Path, size: usize, seed: u8) {
    let data: Vec<u8> = (0..size).map(|i| (i as u32).wrapping_mul(2654435761).wrapping_add(seed as u32) as u8).collect();
    std::fs::write(path, data).unwrap();
}

/// Start a receiving node; every finished receive is reported on the channel.
fn start_receiver(dest: &Path) -> (Node, mpsc::UnboundedReceiver<anyhow::Result<Report>>) {
    let node = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut opts = ReceiveOptions::new(dest);
    opts.flush_interval = Duration::from_millis(50);
    let n = node.clone();
    tokio::spawn(async move {
        while let Some(Ok(pc)) = n.accept().await {
            let tx = tx.clone();
            let opts = opts.clone();
            tokio::spawn(session::serve(pc, move |inc| {
                let tx = tx.clone();
                let opts = opts.clone();
                async move {
                    let r = receive_offer(inc, &opts, Progress::new()).await;
                    if let Err(e) = &r { eprintln!("RECEIVER ERROR: {e:?}"); }
                    let _ = tx.send(r);
                    Ok(())
                }
            }));
        }
    });
    (node, rx)
}

fn sender() -> Node {
    Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfer_tree_matches() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let root = src.path().join("album");
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    write_pattern(&root.join("big.bin"), 3 * 1024 * 1024 + 12345, 1);
    write_pattern(&root.join("sub/small.txt"), 777, 2);
    write_pattern(&root.join("sub/deeper/zero"), 0, 3);
    let loose = src.path().join("loose.dat");
    write_pattern(&loose, 200_000, 4);

    let (rx_node, mut reports) = start_receiver(dst.path());
    let tx_node = sender();
    let pc = tx_node.connect(rx_node.local_addr().unwrap()).await.unwrap();
    let opts = TransferOptions { chunk_size: 256 << 10, streams: 4, io_buf: 64 << 10, ..Default::default() };
    let report = send_paths(&pc, &[root.clone(), loose.clone()], &opts, &Progress::new()).await.unwrap();
    let rr = reports.recv().await.unwrap().unwrap();

    assert_eq!(report.files, 4);
    assert_eq!(rr.files, 4);
    let d = dst.path();
    for rel in ["album/big.bin", "album/sub/small.txt", "album/sub/deeper/zero"] {
        assert_eq!(std::fs::read(d.join(rel)).unwrap(), std::fs::read(src.path().join(rel)).unwrap(), "{rel}");
    }
    assert_eq!(std::fs::read(d.join("loose.dat")).unwrap(), std::fs::read(&loose).unwrap());
    assert!(d.join("album/empty").is_dir());
    // No leftovers.
    let leftovers: Vec<_> = walk(d).into_iter().filter(|p| p.to_string_lossy().ends_with(".surge-part")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(std::fs::read_dir(d.join(".surge-state")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_overwrite() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let f = src.path().join("photo.jpg");
    write_pattern(&f, 5000, 9);
    std::fs::write(dst.path().join("photo.jpg"), b"precious").unwrap();

    let (rx_node, mut reports) = start_receiver(dst.path());
    let pc = sender().connect(rx_node.local_addr().unwrap()).await.unwrap();
    send_paths(&pc, &[f.clone()], &TransferOptions::default(), &Progress::new()).await.unwrap();
    reports.recv().await.unwrap().unwrap();
    assert_eq!(std::fs::read(dst.path().join("photo.jpg")).unwrap(), b"precious");
    assert_eq!(std::fs::read(dst.path().join("photo (1).jpg")).unwrap(), std::fs::read(&f).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_interrupt() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let f = src.path().join("movie.mkv");
    let size = 8 * 1024 * 1024;
    write_pattern(&f, size, 7);

    let (rx_node, mut reports) = start_receiver(dst.path());
    let addr = rx_node.local_addr().unwrap();
    let tx_node = sender();
    let opts = TransferOptions { chunk_size: 64 << 10, streams: 4, io_buf: 16 << 10, ..Default::default() };

    // First attempt: kill the connection once ~half is through.
    let pc = tx_node.connect(addr).await.unwrap();
    let progress = Progress::new();
    let killer = {
        let (p, conn) = (progress.clone(), pc.conn.clone());
        tokio::spawn(async move {
            loop {
                if p.wire.load(std::sync::atomic::Ordering::Relaxed) >= (size / 2) as u64 {
                    conn.close(0u32.into(), b"simulated drop");
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
    };
    let first = send_paths(&pc, &[f.clone()], &opts, &progress).await;
    killer.await.unwrap();
    assert!(first.is_err(), "first attempt should be interrupted");
    // Receiver records the failure (and persists progress).
    assert!(reports.recv().await.unwrap().is_err());

    // Second attempt resumes.
    let progress2 = Progress::new();
    let report = send_with_retry(
        &tx_node,
        || async move { Ok((addr, None)) },
        &|_| {},
        &[f.clone()],
        &opts,
        &progress2,
        Duration::from_secs(20),
    )
    .await
    .unwrap();
    reports.recv().await.unwrap().unwrap();
    assert!(report.wire_bytes < size as u64, "resumed transfer resent everything: {}", report.wire_bytes);
    assert_eq!(std::fs::read(dst.path().join("movie.mkv")).unwrap(), std::fs::read(&f).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declined_offer_is_rejected() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let f = src.path().join("x");
    write_pattern(&f, 10, 1);

    let node = Node::bind(Identity::ephemeral().unwrap(), local(), Default::default()).unwrap();
    let mut opts = ReceiveOptions::new(dst.path());
    opts.decide = Some(Arc::new(|_, _| Box::pin(async { false })));
    let n = node.clone();
    tokio::spawn(async move {
        let pc = n.accept().await.unwrap().unwrap();
        session::serve(pc, move |inc| {
            let opts = opts.clone();
            async move {
                let _ = receive_offer(inc, &opts, Progress::new()).await;
                Ok(())
            }
        })
        .await
    });
    let pc = sender().connect(node.local_addr().unwrap()).await.unwrap();
    let err = send_paths(&pc, &[f], &TransferOptions::default(), &Progress::new()).await.unwrap_err();
    assert!(err.is::<Rejected>(), "{err:#}");
    assert!(!dst.path().join("x").exists());
}

fn walk(p: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(p).unwrap() {
        let e = e.unwrap().path();
        if e.is_dir() {
            out.extend(walk(&e));
        }
        out.push(e);
    }
    out
}
