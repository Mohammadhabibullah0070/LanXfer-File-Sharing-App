use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::mpsc;
use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::identity::{DeviceIdentity, parse_fingerprint_hex};
use transfer_core::progress::TransferControl;
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_quic, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server};
use transfer_core::{DEFAULT_CHUNK_SIZE, discovery};

#[derive(Parser)]
#[command(name = "transfer-cli", about = "Headless CLI for the cross-platform LAN file transfer engine")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum ConflictArg {
    Ask,
    KeepBoth,
    Skip,
    Replace,
}

impl From<ConflictArg> for ConflictPolicy {
    fn from(value: ConflictArg) -> Self {
        match value {
            ConflictArg::Ask => ConflictPolicy::Ask,
            ConflictArg::KeepBoth => ConflictPolicy::KeepBoth,
            ConflictArg::Skip => ConflictPolicy::Skip,
            ConflictArg::Replace => ConflictPolicy::Replace,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Generate an ephemeral Ed25519 identity and print its BLAKE3 fingerprint.
    Identity {
        #[arg(long, default_value = "lanxfer-cli")]
        name: String,
    },
    /// Browse for nearby _lanxfer._udp.local. services via mDNS.
    Discover {
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Receive files and folders over QUIC + TLS 1.3.
    Recv {
        #[arg(long, default_value = "0.0.0.0:0")]
        bind: SocketAddr,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long, default_value = "recv-state.db")]
        db: PathBuf,
        #[arg(long, default_value = "lanxfer-recv")]
        name: String,
        #[arg(long, default_value_t = false)]
        advertise: bool,
        #[arg(long, value_enum, default_value_t = ConflictArg::Ask)]
        conflict: ConflictArg,
    },
    /// Send one or more files/folders over QUIC + TLS 1.3.
    Send {
        #[arg(long)]
        addr: SocketAddr,
        #[arg(long = "path", required = true)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        peer_fingerprint: Option<String>,
        #[arg(long)]
        transfer_id: Option<String>,
        #[arg(long, default_value = "lanxfer-send")]
        name: String,
        #[arg(long, default_value_t = DEFAULT_CHUNK_SIZE)]
        chunk_size: usize,
    },
    /// List recent transfer history from the SQLite database.
    History {
        #[arg(long, default_value = "recv-state.db")]
        db: PathBuf,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Run a loopback multi-file + folder + empty-dir verification test.
    Selftest {
        #[arg(long, default_value_t = 16)]
        size_mb: usize,
    },
    /// Run loopback QUIC + TLS 1.3 chunk-size sweep benchmark (1, 2, 4, 8 MiB).
    Bench {
        #[arg(long, default_value_t = 64)]
        size_mb: usize,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.cmd {
        Command::Identity { name } => {
            let id = DeviceIdentity::generate(&name)?;
            println!("fingerprint={}", id.fingerprint_hex());
        }
        Command::Discover { seconds } => {
            let peers = discovery::browse_once(Duration::from_secs(seconds))?;
            if peers.is_empty() {
                println!("No peers discovered within {seconds}s.");
            } else {
                for p in peers {
                    println!(
                        "{} [{}] id={} addrs={:?}",
                        p.display_name, p.os_type, p.short_id, p.addrs
                    );
                }
            }
        }
        Command::Recv {
            bind,
            dest,
            db,
            name,
            advertise,
            conflict,
        } => {
            let id = DeviceIdentity::generate(&name)?;
            let ep = bind_server(bind, &id)?;
            let local = ep.local_addr()?;
            println!("listening={local}");
            println!("fingerprint={}", id.fingerprint_hex());

            let _mdns = if advertise {
                let short = &id.fingerprint_hex()[..8];
                Some(discovery::advertise(&name, short, local.port())?)
            } else {
                None
            };

            let store = TransferStore::open(&db)?;
            let incoming = ep
                .accept()
                .await
                .ok_or_else(|| anyhow::anyhow!("endpoint closed"))?;
            let conn = incoming.await?;
            let config = EngineConfig {
                conflict_policy: conflict.into(),
                ..EngineConfig::default()
            };
            let summary = recv_batch_quic(&conn, &dest, &store, &config, "peer", None).await?;
            println!(
                "received id={} files={} skipped={} dirs={} bytes={} resumed_chunks={}",
                summary.transfer_id,
                summary.files_completed,
                summary.files_skipped,
                summary.dirs_created,
                summary.bytes_total,
                summary.chunks_resumed
            );
        }
        Command::Send {
            addr,
            paths,
            peer_fingerprint,
            transfer_id,
            name,
            chunk_size,
        } => {
            let expected = match peer_fingerprint {
                Some(hex) => Some(parse_fingerprint_hex(&hex)?),
                None => None,
            };
            let ep = bind_client(expected)?;
            let conn = ep.connect(addr, "lanxfer")?.await?;
            let tx_id = transfer_id.unwrap_or_else(uuid_simple);
            let config = EngineConfig {
                chunk_size,
                ..EngineConfig::default()
            };
            let (ptx, mut prx) = mpsc::channel::<transfer_core::ProgressSnapshot>(16);
            let progress_task = tokio::spawn(async move {
                while let Some(snap) = prx.recv().await {
                    let mib_s = snap.bytes_per_sec / (1024.0 * 1024.0);
                    println!(
                        "[{:?}] {}/{} files ({:.1} MiB/s) {}",
                        snap.state, snap.files_done, snap.files_total, mib_s, snap.current_file
                    );
                }
            });
            let summary = send_batch_quic(
                &conn,
                &tx_id,
                &paths,
                &name,
                &config,
                &TransferControl::new(),
                Some(ptx),
            )
            .await?;
            let _ = progress_task.await;
            println!(
                "sent id={} files={} skipped={} dirs={} bytes={} resumed_chunks={}",
                summary.transfer_id,
                summary.files_completed,
                summary.files_skipped,
                summary.dirs_created,
                summary.bytes_total,
                summary.chunks_resumed
            );
        }
        Command::History { db, limit } => {
            let store = TransferStore::open(&db)?;
            let rows = store.list_history(limit)?;
            if rows.is_empty() {
                println!("No transfer history found.");
            } else {
                for r in rows {
                    println!(
                        "{} | {} | {} | {}/{} bytes ({} files) | {}",
                        r.transfer_id,
                        r.direction,
                        r.state,
                        r.bytes_verified,
                        r.total_bytes,
                        r.total_files,
                        r.error_message.unwrap_or_default()
                    );
                }
            }
        }
        Command::Selftest { size_mb } => {
            run_selftest(size_mb).await?;
        }
        Command::Bench { size_mb } => {
            run_bench(size_mb).await?;
        }
    }
    Ok(())
}

fn uuid_simple() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("tx-{ns:x}")
}

async fn write_payload(path: &std::path::Path, size_mb: usize) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut f = tokio::fs::File::create(path).await?;
    let mut block = vec![0u8; 1024 * 1024];
    for i in 0..size_mb {
        for (j, b) in block.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ j.wrapping_mul(17)) & 0xff) as u8;
        }
        f.write_all(&block).await?;
    }
    f.sync_all().await?;
    Ok(())
}

async fn run_selftest(size_mb: usize) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("lanxfer-selftest-{}", uuid_simple()));
    let src_root = dir.join("src_tree");
    let recv_dir = dir.join("recv");
    tokio::fs::create_dir_all(src_root.join("nested/deep")).await?;
    tokio::fs::create_dir_all(src_root.join("empty_dir")).await?;
    tokio::fs::create_dir_all(&recv_dir).await?;

    let big = src_root.join("payload.bin");
    write_payload(&big, size_mb).await?;
    tokio::fs::write(src_root.join("nested/deep/hello_héllo.txt"), b"unicode ok").await?;
    let db = dir.join("state.db");

    let id = DeviceIdentity::generate("selftest-server")?;
    let server = bind_server("127.0.0.1:0".parse()?, &id)?;
    let addr = server.local_addr()?;
    let client = bind_client(Some(id.fingerprint))?;
    let config = EngineConfig::default();

    let srv_ep = server.clone();
    let recv_dir_c = recv_dir.clone();
    let db_c = db.clone();
    let cfg_c = config.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db_c)?;
        let incoming = srv_ep
            .accept()
            .await
            .ok_or_else(|| anyhow::anyhow!("no incoming"))?;
        let conn = incoming.await?;
        let summary = recv_batch_quic(&conn, &recv_dir_c, &store, &cfg_c, "selftest", None).await?;
        Ok::<_, anyhow::Error>((summary, conn))
    });

    let conn = client.connect(addr, "lanxfer")?.await?;
    let tx_id = uuid_simple();
    let sent = send_batch_quic(
        &conn,
        &tx_id,
        &[src_root],
        "selftest-client",
        &config,
        &TransferControl::new(),
        None,
    )
    .await?;
    let (recvd, _srv_conn) = srv_task.await??;
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;

    anyhow::ensure!(sent.files_completed == recvd.files_completed, "file count mismatch");
    anyhow::ensure!(recv_dir.join("src_tree/empty_dir").is_dir(), "empty dir missing");
    anyhow::ensure!(
        recv_dir.join("src_tree/nested/deep/hello_héllo.txt").is_file(),
        "unicode nested file missing"
    );

    println!(
        "SELFTEST PASS: {} files, {} dirs, {} MiB payload verified over QUIC TLS 1.3",
        recvd.files_completed, recvd.dirs_created, size_mb
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

async fn run_bench(size_mb: usize) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("lanxfer-bench-{}", uuid_simple()));
    tokio::fs::create_dir_all(&dir).await?;
    let src = dir.join("bench.bin");
    write_payload(&src, size_mb).await?;

    println!("Loopback QUIC + TLS 1.3 disk-to-disk benchmark ({size_mb} MiB):");
    println!("Note: debug builds are slower than --release; run with --release for accurate numbers.");
    for chunk_mib in [1usize, 2, 4, 8] {
        let recv_dir = dir.join(format!("recv_{chunk_mib}"));
        tokio::fs::create_dir_all(&recv_dir).await?;
        let db = dir.join(format!("state_{chunk_mib}.db"));

        let id = DeviceIdentity::generate("bench-srv")?;
        let server = bind_server("127.0.0.1:0".parse()?, &id)?;
        let addr = server.local_addr()?;
        let client = bind_client(Some(id.fingerprint))?;
        let config = EngineConfig {
            chunk_size: chunk_mib * 1024 * 1024,
            conflict_policy: ConflictPolicy::Replace,
            ..EngineConfig::default()
        };

        let srv_ep = server.clone();
        let recv_c = recv_dir.clone();
        let cfg_c = config.clone();
        let srv_task = tokio::spawn(async move {
            let store = TransferStore::open(&db)?;
            let incoming = srv_ep
                .accept()
                .await
                .ok_or_else(|| anyhow::anyhow!("no incoming"))?;
            let conn = incoming.await?;
            let summary = recv_batch_quic(&conn, &recv_c, &store, &cfg_c, "bench", None).await?;
            Ok::<_, anyhow::Error>((summary, conn))
        });

        let started = Instant::now();
        let conn = client.connect(addr, "lanxfer")?.await?;
        let _sent = send_batch_quic(
            &conn,
            &format!("bench-{chunk_mib}"),
            std::slice::from_ref(&src),
            "bench-cli",
            &config,
            &TransferControl::new(),
            None,
        )
        .await?;
        let (_recvd, _srv_conn) = srv_task.await??;
        let elapsed = started.elapsed().as_secs_f64();
        conn.close(0u32.into(), b"done");
        server.wait_idle().await;

        let mib_per_s = size_mb as f64 / elapsed.max(0.0001);
        println!("  chunk={chunk_mib} MiB -> {elapsed:.3}s ({mib_per_s:.1} MiB/s)");
    }

    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
