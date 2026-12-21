use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use transfer_core::config::{ConflictPolicy, EngineConfig};
use transfer_core::identity::DeviceIdentity;
use transfer_core::progress::{ProgressSnapshot, TransferControl, TransferState};
use transfer_core::protocol::{ControlMessage, read_frame_with_limit};
use transfer_core::store::TransferStore;
use transfer_core::transfer::{recv_batch_after_offer_controlled, send_batch_quic};
use transfer_core::transport::{bind_client, bind_server};

async fn run_pause_resume_case(pause_by_sender: bool, resume_by_sender: bool) {
    let uniq = format!(
        "lanxfer_pause_test_{}_{}_{}_{}",
        std::process::id(),
        pause_by_sender,
        resume_by_sender,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    );
    let root = std::env::temp_dir().join(uniq);
    std::fs::create_dir_all(&root).expect("mkdir root");
    let src_file = root.join("movie.bin");
    // 16 MiB with 1 MiB chunks => 16 chunks, plenty of time to pause mid-flight.
    let data: Vec<u8> = (0..(16 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src_file, &data).expect("write src");
    let dest_dir = root.join("recv");
    std::fs::create_dir_all(&dest_dir).expect("mkdir dest");

    let srv_id = DeviceIdentity::generate("srv").expect("id");
    let srv_fp = srv_id.fingerprint;
    let server = bind_server(SocketAddr::from(([127, 0, 0, 1], 0)), &srv_id).expect("bind server");
    let srv_addr = server.local_addr().expect("local addr");
    let client = bind_client(Some(srv_fp)).expect("bind client");

    let store = Arc::new(TransferStore::open(&root.join("db.sqlite")).expect("store"));
    let cfg = EngineConfig {
        chunk_size: 1024 * 1024,
        conflict_policy: ConflictPolicy::Replace,
        ..EngineConfig::default()
    };

    let tx_ctrl = TransferControl::new();
    let rx_ctrl = TransferControl::new();

    let (tx_ptx, mut tx_prx) = mpsc::channel::<ProgressSnapshot>(64);
    let (rx_ptx, mut rx_prx) = mpsc::channel::<ProgressSnapshot>(64);

    let cfg_rx = cfg.clone();
    let dest_rx = dest_dir.clone();
    let store_rx = Arc::clone(&store);
    let rx_ctrl_task = rx_ctrl.clone();
    let server_task = tokio::spawn(async move {
        let incoming = server.accept().await.expect("accept");
        let conn = incoming.await.expect("conn");
        let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
        let offer = read_frame_with_limit(&mut recv, cfg_rx.max_frame_payload_len)
            .await
            .expect("offer");
        let ControlMessage::BatchOffer {
            transfer_id,
            sender_name,
            total_entries,
            total_files,
            total_dirs,
            total_bytes,
            chunk_size,
        } = offer
        else {
            panic!("expected BatchOffer");
        };
        let res = recv_batch_after_offer_controlled(
            &mut send,
            &mut recv,
            transfer_id,
            total_entries,
            total_files,
            total_dirs,
            total_bytes,
            chunk_size,
            &dest_rx,
            &store_rx,
            &cfg_rx,
            &sender_name,
            &rx_ctrl_task,
            Some(rx_ptx),
        )
        .await;
        let _ = send.finish();
        conn.close(0u32.into(), b"done");
        res
    });

    let cfg_tx = cfg.clone();
    let tx_ctrl_task = tx_ctrl.clone();
    let src_list = vec![src_file];
    let client_task = tokio::spawn(async move {
        let conn = client
            .connect(srv_addr, "lanxfer")
            .expect("connect")
            .await
            .expect("conn");
        let res = send_batch_quic(
            &conn,
            "tx-sync-test",
            &src_list,
            "sender",
            &cfg_tx,
            &tx_ctrl_task,
            Some(tx_ptx),
        )
        .await;
        // Wait briefly for receiver to finish reading BatchComplete before closing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        conn.close(0u32.into(), b"done");
        res
    });

    // Wait until transfer has actually started sending chunks before triggering Pause.
    let start_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= start_deadline {
            panic!("transfer did not enter Transferring state");
        }
        tokio::select! {
            Some(s) = tx_prx.recv() => {
                if s.state == TransferState::Transferring && s.bytes_done > 0 { break; }
            }
            Some(s) = rx_prx.recv() => {
                if s.state == TransferState::Transferring && s.bytes_done > 0 { break; }
            }
        }
    }

    // Trigger pause mid-flight.
    if pause_by_sender {
        tx_ctrl.pause();
    } else {
        rx_ctrl.pause();
    }

    // Confirm BOTH sides observe TransferState::Paused within 5 seconds.
    let mut tx_saw_paused = false;
    let mut rx_saw_paused = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(tx_saw_paused && rx_saw_paused) && tokio::time::Instant::now() < deadline {
        tokio::select! {
            Some(s) = tx_prx.recv() => {
                if s.state == TransferState::Paused { tx_saw_paused = true; }
            }
            Some(s) = rx_prx.recv() => {
                if s.state == TransferState::Paused { rx_saw_paused = true; }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    assert!(
        tx_saw_paused && rx_saw_paused,
        "both sides must pause (pause_by_sender={pause_by_sender}, tx={tx_saw_paused}, rx={rx_saw_paused})"
    );

    // Resume from the chosen side!
    if resume_by_sender {
        tx_ctrl.resume();
    } else {
        rx_ctrl.resume();
    }

    // Drain progress channels so tasks never block, and assert BOTH complete within 10s!
    let drain_tx = tokio::spawn(async move { while tx_prx.recv().await.is_some() {} });
    let drain_rx = tokio::spawn(async move { while rx_prx.recv().await.is_some() {} });

    let (srv_res, cli_res) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(server_task, client_task)
    })
    .await
    .expect("transfer must complete after resume (no hang!)");

    drain_tx.abort();
    drain_rx.abort();

    let srv_summary = srv_res.expect("srv join").expect("srv ok");
    let cli_summary = cli_res.expect("cli join").expect("cli ok");
    assert_eq!(srv_summary.files_completed, 1);
    assert_eq!(cli_summary.files_completed, 1);
    assert_eq!(std::fs::read(dest_dir.join("movie.bin")).expect("read out"), data);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sender_pause_sender_resume_completes() {
    run_pause_resume_case(true, true).await;
}

#[tokio::test]
async fn sender_pause_receiver_resume_completes() {
    run_pause_resume_case(true, false).await;
}

#[tokio::test]
async fn receiver_pause_receiver_resume_completes() {
    run_pause_resume_case(false, false).await;
}

#[tokio::test]
async fn receiver_pause_sender_resume_completes() {
    run_pause_resume_case(false, true).await;
}
