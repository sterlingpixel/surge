//! `surge bench`: end-to-end throughput through the full stack (QUIC + TLS +
//! chunk hashing + disk writes) between two in-process nodes over loopback.

use std::{io::Write, time::Instant};

use anyhow::Result;
use surge_core::{
    discovery::DiscoveryOptions,
    service::{Surge, SurgeConfig, UntrustedPolicy},
    transfer::TransferOptions,
};

use crate::human;

pub async fn run(size: u64, streams: usize, chunk_mib: u32, node: surge_core::NodeOptions) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("payload.bin");
    print!("Preparing {} test file… ", human(size));
    std::io::stdout().flush()?;
    {
        let mut f = std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(&src)?);
        let block: Vec<u8> = (0..(8u32 << 20)).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let mut left = size;
        while left > 0 {
            let n = left.min(block.len() as u64) as usize;
            f.write_all(&block[..n])?;
            left -= n as u64;
        }
        f.flush()?;
    }
    println!("done");

    let base = |sub: &str, policy| SurgeConfig {
        name: format!("bench-{sub}"),
        port: 0,
        config_dir: dir.path().join(sub),
        download_dir: dir.path().join(sub).join("in"),
        untrusted: policy,
        discovery: DiscoveryOptions { mdns: false, beacon: false, beacon_port: 0 },
        ephemeral_identity: true,
        node: node.clone(),
        transfer: TransferOptions {
            streams,
            chunk_size: chunk_mib << 20,
            device_name: format!("bench-{sub}"),
            ..Default::default()
        },
        ..Default::default()
    };
    let rx = Surge::start(base("rx", UntrustedPolicy::Accept)).await?;
    let tx = Surge::start(base("tx", UntrustedPolicy::Accept)).await?;
    let addr = format!("127.0.0.1:{}", rx.local_addr()?.port());

    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let r = tx.send(&addr, std::slice::from_ref(&src)).await?;
    let wall = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds().map(|c| c - cpu0.unwrap_or(0.0));

    let ok = files_equal(&src, &dir.path().join("rx/in/payload.bin"))?;
    println!();
    println!("Transferred   {}", human(r.total_bytes));
    println!("Wall time     {wall:.2} s");
    println!("Throughput    {:.0} MB/s  ({:.2} Gbit/s)", r.total_bytes as f64 / wall / 1e6, r.total_bytes as f64 * 8.0 / wall / 1e9);
    if let Some(c) = cpu {
        println!("CPU time      {c:.2} s (sender+receiver, {:.0}% of one core)", c / wall * 100.0);
    }
    if let Some(m) = peak_rss_mb() {
        println!("Peak memory   {m:.1} MB RSS (both endpoints, one process)");
    }
    println!("Integrity     {}", if ok { "verified ✔" } else { "MISMATCH ✘" });
    Ok(())
}

fn files_equal(a: &std::path::Path, b: &std::path::Path) -> Result<bool> {
    use std::io::Read;
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 4 << 20], vec![0u8; 4 << 20]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

#[cfg(target_os = "linux")]
fn cpu_seconds() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = s.rsplit_once(')')?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks: f64 = f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?;
    Some(ticks / 100.0)
}
#[cfg(not(target_os = "linux"))]
fn cpu_seconds() -> Option<f64> {
    None
}

#[cfg(target_os = "linux")]
fn peak_rss_mb() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find(|l| l.starts_with("VmHWM:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}
#[cfg(not(target_os = "linux"))]
fn peak_rss_mb() -> Option<f64> {
    None
}
