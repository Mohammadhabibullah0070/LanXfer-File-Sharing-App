use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use transfer_core::config::EngineConfig;
use transfer_core::identity::DeviceIdentity;
use transfer_core::manifest::scan_sources;
use transfer_core::progress::TransferControl;
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_quic, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server};
use transfer_core::CoreError;

fn temp_dir(label: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("lanxfer-p3h-{label}-{ns:x}"))
}

#[tokio::test]
async fn cancels_transfer_mid_flight_via_control_token() {
    let dir = temp_dir("cancel");
    let src = dir.join("big.bin");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(&recv).await.unwrap();

    // 8 MiB file with 64 KiB chunks -> plenty of loop iterations to observe cancel.
    let data = vec![0x5Au8; 8 * 1024 * 1024];
    tokio::fs::write(&src, &data).await.unwrap();

    let id = DeviceIdentity::generate("cancel-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();
    let cfg = EngineConfig {
        chunk_size: 64 * 1024,
        ..EngineConfig::default()
    };

    let srv_ep = server.clone();
    let db = dir.join("state.db");
    let cfg_s = cfg.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let _ = recv_batch_quic(&conn, &recv, &store, &cfg_s, "peer", None).await;
    });

    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let control = TransferControl::new();
    let ctrl_cancel = control.clone();
    // Pause then cancel promptly.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        ctrl_cancel.pause();
        tokio::time::sleep(Duration::from_millis(10)).await;
        ctrl_cancel.cancel();
    });

    let res = send_batch_quic(&conn, "tx-cancel", &[src], "cli", &cfg, &control, None).await;
    assert!(matches!(res, Err(CoreError::Cancelled)), "expected Cancelled, got {res:?}");
    conn.close(0u32.into(), b"cancel");
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
    server.wait_idle().await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[test]
fn detects_case_insensitive_collisions_in_manifest() {
    // Simulate a collision directly by passing two distinct temp dirs? On Windows FS is
    // case-insensitive so two sibling files `a.txt` and `A.txt` cannot coexist in one dir.
    // Instead test passing two separate source paths whose base names collide in case.
    let d1 = temp_dir("col1");
    let d2 = temp_dir("col2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();
    let f1 = d1.join("Report.txt");
    let f2 = d2.join("report.txt");
    std::fs::write(&f1, b"1").unwrap();
    std::fs::write(&f2, b"2").unwrap();

    let res = scan_sources(&[f1, f2], &EngineConfig::default(), |_| Ok(()));
    assert!(matches!(res, Err(CoreError::Conflict(_))), "expected case-insensitive Conflict, got {res:?}");

    let _ = std::fs::remove_dir_all(&d1);
    let _ = std::fs::remove_dir_all(&d2);
}

#[test]
fn skips_symlinks_by_default_when_supported() {
    let dir = temp_dir("symlink");
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("real.txt");
    std::fs::write(&target, b"real data").unwrap();
    let link = dir.join("link.txt");

    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&target, &link);
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&target, &link);

    match created {
        Ok(()) => {
            let mut seen = Vec::new();
            let stats = scan_sources(&[dir.clone()], &EngineConfig::default(), |e| {
                seen.push(e.entry.rel_path.join("/"));
                Ok(())
            })
            .unwrap();
            assert_eq!(stats.skipped_symlinks, 1, "symlink must be skipped by default");
            assert!(!seen.iter().any(|p| p.ends_with("link.txt")));
        }
        Err(e) => {
            // Windows without Developer Mode / admin cannot create symlinks; report honestly.
            println!("SKIPPED symlink creation (OS privilege required): {e}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn runs_two_concurrent_batch_transfers() {
    let dir = temp_dir("concurrent");
    let s1 = dir.join("one.bin");
    let s2 = dir.join("two.bin");
    let r1 = dir.join("recv1");
    let r2 = dir.join("recv2");
    tokio::fs::create_dir_all(&r1).await.unwrap();
    tokio::fs::create_dir_all(&r2).await.unwrap();
    tokio::fs::write(&s1, vec![0x11u8; 2 * 1024 * 1024]).await.unwrap();
    tokio::fs::write(&s2, vec![0x22u8; 2 * 1024 * 1024]).await.unwrap();

    async fn run_one(src: PathBuf, recv: PathBuf, db: PathBuf, tx_id: &'static str) {
        let id = DeviceIdentity::generate("conc-srv").unwrap();
        let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
        let addr = server.local_addr().unwrap();
        let client = bind_client(Some(id.fingerprint)).unwrap();
        let cfg = EngineConfig::default();

        let srv_ep = server.clone();
        let cfg_s = cfg.clone();
        let recv_c = recv.clone();
        let srv_task = tokio::spawn(async move {
            let store = TransferStore::open(&db).unwrap();
            let incoming = srv_ep.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let summary = recv_batch_quic(&conn, &recv_c, &store, &cfg_s, "peer", None)
                .await
                .unwrap();
            (summary, conn)
        });

        let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
        let sent = send_batch_quic(&conn, tx_id, &[src], "cli", &cfg, &TransferControl::new(), None)
            .await
            .unwrap();
        let (recvd, _srv_conn) = srv_task.await.unwrap();
        assert_eq!(sent.files_completed, 1);
        assert_eq!(recvd.files_completed, 1);
        conn.close(0u32.into(), b"done");
        server.wait_idle().await;
    }

    let (a, b) = tokio::join!(
        run_one(s1, r1.clone(), dir.join("d1.db"), "tx-c1"),
        run_one(s2, r2.clone(), dir.join("d2.db"), "tx-c2"),
    );
    let _ = (a, b);
    assert_eq!(tokio::fs::metadata(r1.join("one.bin")).await.unwrap().len(), 2 * 1024 * 1024);
    assert_eq!(tokio::fs::metadata(r2.join("two.bin")).await.unwrap().len(), 2 * 1024 * 1024);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
#[ignore = "slow stress test: run explicitly with -- --ignored"]
async fn transfers_10000_small_files() {
    let dir = temp_dir("10000files");
    let src = dir.join("many10k");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(&src).await.unwrap();
    tokio::fs::create_dir_all(&recv).await.unwrap();

    for i in 0..10_000u32 {
        tokio::fs::write(src.join(format!("f_{i:05}.txt")), format!("x-{i}"))
            .await
            .unwrap();
    }

    let id = DeviceIdentity::generate("10k-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();
    let cfg = EngineConfig {
        manifest_page_size: 256,
        ..EngineConfig::default()
    };

    let srv_ep = server.clone();
    let db = dir.join("10k.db");
    let cfg_s = cfg.clone();
    let recv_c = recv.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let summary = recv_batch_quic(&conn, &recv_c, &store, &cfg_s, "peer", None)
            .await
            .unwrap();
        (summary, conn)
    });

    let started = std::time::Instant::now();
    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let sent = send_batch_quic(&conn, "tx-10k", &[src], "cli", &cfg, &TransferControl::new(), None)
        .await
        .unwrap();
    let (recvd, _srv_conn) = srv_task.await.unwrap();
    let elapsed = started.elapsed();
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;

    println!("10,000 small files transferred in {:.2}s", elapsed.as_secs_f64());
    assert_eq!(sent.files_completed, 10_000);
    assert_eq!(recvd.files_completed, 10_000);
    assert_eq!(
        tokio::fs::read_to_string(recv.join("many10k/f_09999.txt")).await.unwrap(),
        "x-9999"
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
