use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::identity::DeviceIdentity;
use transfer_core::manifest::scan_sources;
use transfer_core::progress::TransferControl;
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_quic, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server};

fn temp_dir(label: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("lanxfer-p3-{label}-{ns:x}"))
}

async fn run_batch(
    sources: Vec<PathBuf>,
    recv_dir: PathBuf,
    db: PathBuf,
    config: EngineConfig,
) -> (
    transfer_core::transfer::BatchSummary,
    transfer_core::transfer::BatchSummary,
) {
    let id = DeviceIdentity::generate("p3-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();

    let srv_ep = server.clone();
    let cfg_s = config.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let summary = recv_batch_quic(&conn, &recv_dir, &store, &cfg_s, "p3-peer", None)
            .await
            .unwrap();
        (summary, conn)
    });

    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let sent = send_batch_quic(
        &conn,
        "tx-p3",
        &sources,
        "p3-client",
        &config,
        &TransferControl::new(),
        None,
    )
    .await
    .unwrap();
    let (recvd, _srv_conn) = srv_task.await.unwrap();
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;
    (sent, recvd)
}

#[tokio::test]
async fn transfers_nested_folders_empty_dirs_and_unicode() {
    let dir = temp_dir("nested");
    let src = dir.join("root");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(src.join("a/b/c")).await.unwrap();
    tokio::fs::create_dir_all(src.join("empty_one")).await.unwrap();
    tokio::fs::create_dir_all(src.join("a/empty_two")).await.unwrap();
    tokio::fs::create_dir_all(&recv).await.unwrap();
    tokio::fs::write(src.join("a/b/c/data.bin"), b"deep payload").await.unwrap();
    tokio::fs::write(src.join("café_日本語.txt"), "bonjour 世界".as_bytes())
        .await
        .unwrap();

    let db = dir.join("state.db");
    let (sent, recvd) = run_batch(vec![src], recv.clone(), db.clone(), EngineConfig::default()).await;

    assert_eq!(sent.files_completed, 2);
    assert_eq!(recvd.files_completed, 2);
    assert!(recv.join("root/empty_one").is_dir());
    assert!(recv.join("root/a/empty_two").is_dir());
    assert_eq!(
        tokio::fs::read(recv.join("root/a/b/c/data.bin")).await.unwrap(),
        b"deep payload"
    );
    assert_eq!(
        tokio::fs::read_to_string(recv.join("root/café_日本語.txt")).await.unwrap(),
        "bonjour 世界"
    );

    let store = TransferStore::open(&db).unwrap();
    let history = store.list_history(10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, "completed");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn handles_keep_both_and_skip_conflict_policies() {
    let dir = temp_dir("conflict");
    let src_file = dir.join("note.txt");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(&recv).await.unwrap();
    tokio::fs::write(&src_file, b"new content").await.unwrap();
    tokio::fs::write(recv.join("note.txt"), b"original content").await.unwrap();

    // KeepBoth saves as `note (1).txt` without overwriting original.
    let cfg_keep = EngineConfig {
        conflict_policy: ConflictPolicy::KeepBoth,
        ..EngineConfig::default()
    };
    let (_s, r) = run_batch(
        vec![src_file.clone()],
        recv.clone(),
        dir.join("keep.db"),
        cfg_keep,
    )
    .await;
    assert_eq!(r.files_completed, 1);
    assert_eq!(
        tokio::fs::read(recv.join("note.txt")).await.unwrap(),
        b"original content"
    );
    assert_eq!(
        tokio::fs::read(recv.join("note (1).txt")).await.unwrap(),
        b"new content"
    );

    // Skip leaves existing file untouched and skips transfer.
    let cfg_skip = EngineConfig {
        conflict_policy: ConflictPolicy::Skip,
        ..EngineConfig::default()
    };
    let (s2, r2) = run_batch(
        vec![src_file],
        recv.clone(),
        dir.join("skip.db"),
        cfg_skip,
    )
    .await;
    assert_eq!(s2.files_skipped, 1);
    assert_eq!(r2.files_skipped, 1);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn transfers_1000_small_files_with_paginated_manifest() {
    let dir = temp_dir("1000files");
    let src = dir.join("many");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(&src).await.unwrap();
    tokio::fs::create_dir_all(&recv).await.unwrap();

    for i in 0..1000u32 {
        let p = src.join(format!("f_{i:04}.txt"));
        tokio::fs::write(&p, format!("item-{i}")).await.unwrap();
    }

    let cfg = EngineConfig {
        manifest_page_size: 128, // forces 8+ manifest pages
        ..EngineConfig::default()
    };
    let (sent, recvd) = run_batch(vec![src], recv.clone(), dir.join("many.db"), cfg).await;
    assert_eq!(sent.files_completed, 1000);
    assert_eq!(recvd.files_completed, 1000);
    assert_eq!(
        tokio::fs::read_to_string(recv.join("many/f_0999.txt")).await.unwrap(),
        "item-999"
    );

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[test]
fn rejects_manifest_exceeding_entry_limit() {
    let dir = temp_dir("limit");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..5u32 {
        std::fs::write(dir.join(format!("a_{i}.txt")), b"x").unwrap();
    }
    let cfg = EngineConfig {
        max_total_entries: 3,
        ..EngineConfig::default()
    };
    let res = scan_sources(&[dir.clone()], &cfg, |_| Ok(()));
    assert!(res.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
