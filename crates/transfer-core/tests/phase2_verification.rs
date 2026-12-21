use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use transfer_core::identity::DeviceIdentity;
use transfer_core::store::TransferStore;
use transfer_core::transfer::{hash_file_blake3, recv_file_quic, send_file_quic};
use transfer_core::transport::{bind_client, bind_server};
use transfer_core::discovery;

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("lanxfer-{label}-{ns:x}"))
}

async fn write_pattern_file(path: &std::path::Path, size: usize) -> Vec<u8> {
    let mut data = vec![0u8; size];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37) ^ (i >> 8).wrapping_mul(13)) & 0xff) as u8;
    }
    let mut f = tokio::fs::File::create(path).await.unwrap();
    f.write_all(&data).await.unwrap();
    f.sync_all().await.unwrap();
    data
}

#[tokio::test]
async fn resumes_from_verified_sqlite_checkpoints() {
    let dir = unique_temp_dir("resume");
    let recv_dir = dir.join("recv");
    tokio::fs::create_dir_all(&recv_dir).await.unwrap();
    let src = dir.join("sample.bin");
    let db = dir.join("state.db");
    let chunk_size: usize = 64 * 1024;
    let total_size = chunk_size * 4;
    let data = write_pattern_file(&src, total_size).await;

    let meta = tokio::fs::metadata(&src).await.unwrap();
    let mtime_ns = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;

    // Seed `.part` file with first 2 valid chunks + SQLite checkpoints.
    let part_path = recv_dir.join("sample.bin.part");
    let mut pf = tokio::fs::File::create(&part_path).await.unwrap();
    pf.write_all(&data[..chunk_size * 2]).await.unwrap();
    pf.sync_all().await.unwrap();
    drop(pf);

    let tx_id = "tx-resume-test";
    let store = TransferStore::open(&db).unwrap();
    store
        .upsert_transfer(
            tx_id,
            "sample.bin",
            total_size as u64,
            chunk_size as u32,
            mtime_ns,
            &part_path.to_string_lossy(),
            &recv_dir.join("sample.bin").to_string_lossy(),
            "paused",
        )
        .unwrap();
    for idx in 0..2u64 {
        let off = idx as usize * chunk_size;
        let h = *blake3::hash(&data[off..off + chunk_size]).as_bytes();
        store
            .record_verified_chunk(tx_id, idx, off as u64, chunk_size as u32, &h)
            .unwrap();
    }
    drop(store);

    let id = DeviceIdentity::generate("resume-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();

    let srv_ep = server.clone();
    let recv_dir_c = recv_dir.clone();
    let db_c = db.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db_c).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let summary = recv_file_quic(&conn, &recv_dir_c, &store, false).await.unwrap();
        (summary, conn)
    });

    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let sent = send_file_quic(&conn, tx_id, &src, "client", chunk_size)
        .await
        .unwrap();
    let (recvd, _srv_conn) = srv_task.await.unwrap();
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;

    assert_eq!(sent.chunks_skipped_resume, 2, "sender should skip 2 verified chunks");
    assert_eq!(sent.chunks_sent_or_written, 2, "sender should send only 2 remaining chunks");
    assert_eq!(recvd.chunks_skipped_resume, 2, "receiver should resume 2 chunks");
    assert_eq!(sent.blake3_hex, recvd.blake3_hex);

    let final_hash = hash_file_blake3(&recv_dir.join("sample.bin")).await.unwrap();
    assert_eq!(final_hash, *blake3::hash(&data).as_bytes());
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn detects_corrupted_part_chunk_and_resends() {
    let dir = unique_temp_dir("corrupt");
    let recv_dir = dir.join("recv");
    tokio::fs::create_dir_all(&recv_dir).await.unwrap();
    let src = dir.join("sample.bin");
    let db = dir.join("state.db");
    let chunk_size: usize = 64 * 1024;
    let total_size = chunk_size * 3;
    let data = write_pattern_file(&src, total_size).await;

    let meta = tokio::fs::metadata(&src).await.unwrap();
    let mtime_ns = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;

    // Seed `.part` with chunk 0 valid, chunk 1 CORRUPTED.
    let part_path = recv_dir.join("sample.bin.part");
    let mut pf = tokio::fs::File::create(&part_path).await.unwrap();
    pf.write_all(&data[..chunk_size * 2]).await.unwrap();
    pf.seek(std::io::SeekFrom::Start((chunk_size + 10) as u64))
        .await
        .unwrap();
    pf.write_all(&[data[chunk_size + 10] ^ 0xff]).await.unwrap();
    pf.sync_all().await.unwrap();
    drop(pf);

    let tx_id = "tx-corrupt-test";
    let store = TransferStore::open(&db).unwrap();
    store
        .upsert_transfer(
            tx_id,
            "sample.bin",
            total_size as u64,
            chunk_size as u32,
            mtime_ns,
            &part_path.to_string_lossy(),
            &recv_dir.join("sample.bin").to_string_lossy(),
            "paused",
        )
        .unwrap();
    for idx in 0..2u64 {
        let off = idx as usize * chunk_size;
        let h = *blake3::hash(&data[off..off + chunk_size]).as_bytes();
        store
            .record_verified_chunk(tx_id, idx, off as u64, chunk_size as u32, &h)
            .unwrap();
    }
    drop(store);

    let id = DeviceIdentity::generate("corrupt-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();

    let srv_ep = server.clone();
    let recv_dir_c = recv_dir.clone();
    let db_c = db.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db_c).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let summary = recv_file_quic(&conn, &recv_dir_c, &store, false).await.unwrap();
        (summary, conn)
    });

    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let sent = send_file_quic(&conn, tx_id, &src, "client", chunk_size)
        .await
        .unwrap();
    let (recvd, _srv_conn) = srv_task.await.unwrap();
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;

    assert_eq!(sent.chunks_skipped_resume, 1, "only uncorrupted chunk 0 should be skipped");
    assert_eq!(sent.chunks_sent_or_written, 2, "corrupted chunk 1 and missing chunk 2 must be sent");
    assert_eq!(sent.blake3_hex, recvd.blake3_hex);

    let mut recovered = Vec::new();
    tokio::fs::File::open(recv_dir.join("sample.bin"))
        .await
        .unwrap()
        .read_to_end(&mut recovered)
        .await
        .unwrap();
    assert_eq!(recovered, data);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn invalidates_checkpoints_when_source_mtime_changes() {
    let dir = unique_temp_dir("src-changed");
    let recv_dir = dir.join("recv");
    tokio::fs::create_dir_all(&recv_dir).await.unwrap();
    let src = dir.join("sample.bin");
    let db = dir.join("state.db");
    let chunk_size: usize = 64 * 1024;
    let total_size = chunk_size * 2;
    let data = write_pattern_file(&src, total_size).await;

    let part_path = recv_dir.join("sample.bin.part");
    tokio::fs::write(&part_path, &data[..chunk_size]).await.unwrap();

    let tx_id = "tx-mtime-test";
    let store = TransferStore::open(&db).unwrap();
    store
        .upsert_transfer(
            tx_id,
            "sample.bin",
            total_size as u64,
            chunk_size as u32,
            12345, // intentionally stale mtime
            &part_path.to_string_lossy(),
            &recv_dir.join("sample.bin").to_string_lossy(),
            "paused",
        )
        .unwrap();
    let h0 = *blake3::hash(&data[..chunk_size]).as_bytes();
    store
        .record_verified_chunk(tx_id, 0, 0, chunk_size as u32, &h0)
        .unwrap();
    drop(store);

    let id = DeviceIdentity::generate("mtime-srv").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(id.fingerprint)).unwrap();

    let srv_ep = server.clone();
    let recv_dir_c = recv_dir.clone();
    let db_c = db.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db_c).unwrap();
        let incoming = srv_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let summary = recv_file_quic(&conn, &recv_dir_c, &store, false).await.unwrap();
        (summary, conn)
    });

    let conn = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let sent = send_file_quic(&conn, tx_id, &src, "client", chunk_size)
        .await
        .unwrap();
    let (_recvd, _srv_conn) = srv_task.await.unwrap();
    conn.close(0u32.into(), b"done");
    server.wait_idle().await;

    assert_eq!(sent.chunks_skipped_resume, 0, "stale mtime must invalidate all checkpoints");
    assert_eq!(sent.chunks_sent_or_written, 2);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[test]
fn mdns_advertise_and_browse_roundtrip() {
    let short_id = "ph2test1";
    let (daemon, _fullname) = discovery::advertise("LanXferSpike", short_id, 49152).unwrap();
    let peers = discovery::browse_once(Duration::from_secs(3)).unwrap();
    let _ = daemon.shutdown();
    println!("Discovered {} peer(s): {:?}", peers.len(), peers);
    assert!(
        peers.iter().any(|p| p.short_id == short_id),
        "expected to discover advertised peer {short_id}, got: {peers:?}"
    );
}
