//! `surge` — command-line front-end for the Surge engine.

mod api;
mod bench;
mod mirror;
mod viewer;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};
use surge_core::service::{Event, Surge, SurgeConfig, UntrustedPolicy};

#[derive(Parser)]
#[command(name = "surge", version, about = "Blazing-fast local file transfer and casting")]
struct Cli {
    /// Device name shown to others (default: hostname).
    #[arg(long, global = true)]
    name: Option<String>,
    /// QUIC port (0 = random).
    #[arg(long, global = true, default_value_t = surge_core::DEFAULT_PORT)]
    port: u16,
    /// Verbose logs.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show this device's identity.
    Id,
    /// List devices on the network.
    Devices {
        /// Seconds to listen.
        #[arg(long, default_value_t = 3)]
        wait: u64,
    },
    /// Send files or folders.
    Send {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Device name, id prefix, or ip:port.
        #[arg(long, short)]
        to: String,
        /// Parallel streams.
        #[arg(long, default_value_t = 4)]
        streams: usize,
    },
    /// Receive files and casts (stays running).
    #[command(alias = "receive")]
    Listen {
        /// Where to save files.
        #[arg(long, short)]
        dir: Option<PathBuf>,
        /// Accept from unpaired devices without asking.
        #[arg(long, short)]
        yes: bool,
        /// Media player command for casts (default: auto-detect mpv/vlc/ffplay).
        #[arg(long)]
        player: Option<String>,
    },
    /// Cast a media file to a device (original quality, instant seek).
    Cast {
        file: PathBuf,
        #[arg(long, short)]
        to: String,
    },
    /// Mirror this desktop's screen to a device (needs ffmpeg).
    Mirror {
        #[arg(long, short)]
        to: String,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 12_000)]
        kbps: u32,
    },
    /// Measure throughput (loopback by default).
    Bench {
        /// Size, e.g. 512M, 2G.
        #[arg(long, default_value = "1G")]
        size: String,
        #[arg(long, default_value_t = 4)]
        streams: usize,
        /// Chunk size in MiB.
        #[arg(long, default_value_t = 4)]
        chunk_mib: u32,
        /// QUIC connection window in MiB (memory vs. throughput).
        #[arg(long)]
        window_mib: Option<u64>,
        /// Path-MTU ceiling (1452 emulates a standard 1500-byte LAN/Wi-Fi).
        #[arg(long)]
        mtu: Option<u16>,
    },
    /// Manage paired devices.
    Trust {
        #[command(subcommand)]
        action: TrustCmd,
    },
    /// Run the local JSON control API for scripting from any language.
    Api {
        #[arg(long, default_value = "127.0.0.1:47880")]
        listen: String,
        #[arg(long, short)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum TrustCmd {
    List,
    Revoke { id: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(if cli.verbose { "surge=debug,surge_core=debug" } else { "warn" })
        .with_writer(std::io::stderr)
        .init();

    let mut cfg = SurgeConfig::default();
    if let Some(n) = &cli.name {
        cfg.name = n.clone();
        cfg.transfer.device_name = n.clone();
    }
    cfg.port = cli.port;

    match cli.cmd {
        Cmd::Id => {
            let id = surge_core::Identity::load_or_create(&cfg.config_dir)?;
            println!("name      {}", cfg.name);
            println!("device id {}", id.device_id());
            println!("platform  {}", surge_core::platform());
            println!("config    {}", cfg.config_dir.display());
            println!("downloads {}", cfg.download_dir.display());
        }
        Cmd::Devices { wait } => {
            cfg.port = 0;
            let s = Surge::start(cfg).await?;
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let peers = s.peers();
            if peers.is_empty() {
                println!("No devices found. Is `surge listen` running on the other device?");
            }
            for p in peers {
                println!(
                    "{:<24} {:<8} {:<10} {}{}",
                    p.name,
                    &p.id[..8],
                    p.platform,
                    p.addrs.join(", "),
                    if p.trusted { "  (paired)" } else { "" }
                );
            }
        }
        Cmd::Send { paths, to, streams } => {
            for p in &paths {
                if !p.exists() {
                    bail!("{} does not exist", p.display());
                }
            }
            cfg.port = 0;
            cfg.transfer.streams = streams;
            let s = Surge::start(cfg).await?;
            let bar = progress_bar();
            let ui = spawn_progress_ui(&s, bar.clone());
            println!("Waiting for {to} to accept…");
            let r = s.send(&to, &paths).await;
            ui.abort();
            bar.finish_and_clear();
            let r = r?;
            println!(
                "Sent {} file(s), {} in {:.2}s — {:.1} MB/s",
                r.files,
                human(r.total_bytes),
                r.elapsed.as_secs_f64(),
                r.mbps()
            );
        }
        Cmd::Listen { dir, yes, player } => {
            if let Some(d) = dir {
                cfg.download_dir = d;
            }
            cfg.untrusted = if yes { UntrustedPolicy::Accept } else { UntrustedPolicy::Ask };
            cfg.on_media = Some(viewer::media_handler(player.clone()));
            cfg.on_screen = Some(viewer::screen_handler(player));
            let s = Surge::start(cfg).await?;
            println!(
                "Surge listening as \"{}\" ({}) on port {} — saving to {}",
                s.config.name,
                s.device_id().short(),
                s.local_addr()?.port(),
                s.config.download_dir.display()
            );
            run_listener(s).await?;
        }
        Cmd::Cast { file, to } => {
            cfg.port = 0;
            let s = Surge::start(cfg).await?;
            println!("Casting {} to {to}… (Ctrl-C to stop)", file.display());
            s.cast_media(&to, &file).await?;
            println!("Cast ended.");
        }
        Cmd::Mirror { to, fps, kbps } => {
            cfg.port = 0;
            let s = Surge::start(cfg).await?;
            mirror::run(&s, &to, fps, kbps).await?;
        }
        Cmd::Bench { size, streams, chunk_mib, window_mib, mtu } => {
            let mut node = surge_core::NodeOptions::default();
            if let Some(w) = window_mib {
                node.conn_window = w << 20;
                node.stream_window = node.stream_window.min(w << 20);
            }
            if let Some(m) = mtu {
                node.max_mtu = m;
            }
            bench::run(parse_size(&size)?, streams, chunk_mib, node).await?;
        }
        Cmd::Trust { action } => {
            let store = surge_core::TrustStore::load(&cfg.config_dir.join("trusted.tsv"))?;
            match action {
                TrustCmd::List => {
                    for (id, name) in store.list() {
                        println!("{id}  {name}");
                    }
                }
                TrustCmd::Revoke { id } => {
                    let id: surge_core::DeviceId = id.parse()?;
                    println!("{}", if store.revoke(&id)? { "revoked" } else { "not paired" });
                }
            }
        }
        Cmd::Api { listen, dir } => {
            if let Some(d) = dir {
                cfg.download_dir = d;
            }
            let s = Surge::start(cfg).await?;
            api::serve(s, &listen).await?;
        }
    }
    Ok(())
}

async fn run_listener(s: Arc<Surge>) -> Result<()> {
    let mut ev = s.subscribe();
    let mut bars: std::collections::HashMap<u64, ProgressBar> = Default::default();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            e = ev.recv() => {
                let Ok(e) = e else { continue };
                match e {
                    Event::IncomingOffer { request, from_name, files, total_bytes, pairing_code, .. } => {
                        println!();
                        println!("📥 {from_name} wants to send {files} file(s), {}", human(total_bytes));
                        println!("   Pairing code: {pairing_code} — check it matches the sender's screen.");
                        let s2 = s.clone();
                        tokio::task::spawn_blocking(move || {
                            use std::io::Write;
                            print!("   Accept and pair? [y/N] ");
                            let _ = std::io::stdout().flush();
                            let mut line = String::new();
                            let _ = std::io::stdin().read_line(&mut line);
                            s2.respond(request, line.trim().eq_ignore_ascii_case("y"));
                        });
                    }
                    Event::TransferStarted { transfer, direction: "receive", peer, total_bytes } => {
                        println!("Receiving {} from {peer}…", human(total_bytes));
                        let b = progress_bar();
                        b.set_length(total_bytes);
                        bars.insert(transfer, b);
                    }
                    Event::TransferProgress { transfer, done, total } => {
                        if let Some(b) = bars.get(&transfer) {
                            b.set_length(total);
                            b.set_position(done);
                        }
                    }
                    Event::TransferDone { transfer, files, bytes, millis, mbps } => {
                        if let Some(b) = bars.remove(&transfer) { b.finish_and_clear(); }
                        println!("✅ Received {files} file(s), {} in {:.2}s — {mbps:.1} MB/s", human(bytes), millis as f64 / 1000.0);
                    }
                    Event::TransferFailed { transfer, error } => {
                        if let Some(b) = bars.remove(&transfer) { b.abandon(); }
                        println!("⚠️  Transfer paused: {error} (it will resume when the sender reconnects)");
                    }
                    Event::MediaCastStarted { peer, name } => println!("▶️  {peer} is casting {name}"),
                    Event::ScreenCastStarted { peer, width, height } => println!("🖥️  {peer} is mirroring its screen ({width}×{height})"),
                    _ => {}
                }
            }
        }
    }
}

fn spawn_progress_ui(s: &Arc<Surge>, bar: ProgressBar) -> tokio::task::JoinHandle<()> {
    let mut ev = s.subscribe();
    tokio::spawn(async move {
        let mut shown = false;
        while let Ok(e) = ev.recv().await {
            match e {
                Event::TransferProgress { done, total, .. } => {
                    bar.set_length(total);
                    bar.set_position(done);
                }
                Event::Connected { pairing_code, trusted: false, .. } if !shown => {
                    shown = true;
                    bar.println(format!("Pairing code: {pairing_code} — it must match the receiver's screen."));
                }
                _ => {}
            }
        }
    })
}

fn progress_bar() -> ProgressBar {
    let b = ProgressBar::new(0);
    b.set_style(
        ProgressStyle::with_template("{bar:40.cyan/blue} {bytes}/{total_bytes} {binary_bytes_per_sec} eta {eta}")
            .unwrap(),
    );
    b
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.2} {}", U[i]) }
}

fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_uppercase();
    let (num, mul) = match s.chars().last() {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        _ => (s.as_str(), 1),
    };
    Ok((num.parse::<f64>()? * mul as f64) as u64)
}
