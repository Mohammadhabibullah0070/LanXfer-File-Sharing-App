use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use transfer_core::identity::DeviceIdentity;
use transfer_core::pairing::{DEFAULT_PAIR_TTL_SECS, PairingToken, QrPairingOffer};
use transfer_core::protocol::{ControlMessage, read_frame, write_frame};
use transfer_core::store::TransferStore;
use transfer_core::tcp_transport::{TcpTlsServer, connect_tcp_tls};
use transfer_core::transport::{bind_client, bind_server};
use transfer_core::trust::{MAX_PAIR_FAILURES_PER_WINDOW, PeerTrustStatus};
use transfer_core::discovery;

fn temp_db(label: &str) -> (PathBuf, PathBuf) {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("lanxfer-p4-{label}-{ns:x}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("trust.db");
    (dir, db)
}

#[test]
fn trust_store_pairs_detects_key_change_and_revokes() {
    let (dir, db) = temp_db("trust");
    let store = TransferStore::open(&db).unwrap();
    let id1 = DeviceIdentity::generate("alice").unwrap();
    let id2 = DeviceIdentity::generate("alice-impostor").unwrap();

    assert_eq!(
        store.check_peer_trust("dev-alice", &id1.cert_der).unwrap(),
        PeerTrustStatus::Unknown
    );

    store
        .pair_device("dev-alice", "Alice Phone", "android", &id1.cert_der, Some("192.168.1.10:5000"))
        .unwrap();
    assert_eq!(
        store.check_peer_trust("dev-alice", &id1.cert_der).unwrap(),
        PeerTrustStatus::Trusted
    );
    assert_eq!(store.list_trusted_devices(false).unwrap().len(), 1);

    // Same device ID presenting a different certificate triggers KeyChanged warning!
    match store.check_peer_trust("dev-alice", &id2.cert_der).unwrap() {
        PeerTrustStatus::KeyChanged {
            expected_fp,
            actual_fp,
        } => {
            assert_eq!(expected_fp, id1.fingerprint_hex());
            assert_eq!(actual_fp, id2.fingerprint_hex());
        }
        other => panic!("expected KeyChanged, got {other:?}"),
    }

    // Revocation blocks future trusted connections.
    assert!(store.revoke_device("dev-alice").unwrap());
    assert_eq!(
        store.check_peer_trust("dev-alice", &id1.cert_der).unwrap(),
        PeerTrustStatus::Revoked
    );
    assert!(store.list_trusted_devices(false).unwrap().is_empty());
    assert_eq!(store.list_trusted_devices(true).unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pairing_rate_limit_locks_out_after_max_failures() {
    let (dir, db) = temp_db("ratelimit");
    let store = TransferStore::open(&db).unwrap();
    let peer = "192.168.1.50";

    for _ in 0..(MAX_PAIR_FAILURES_PER_WINDOW - 1) {
        store.record_pairing_attempt(peer, false).unwrap();
        assert!(store.check_pairing_rate_limit(peer).is_ok());
    }
    store.record_pairing_attempt(peer, false).unwrap();
    assert!(
        store.check_pairing_rate_limit(peer).is_err(),
        "must lock out after max failed attempts"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qr_pairing_roundtrip_redaction_and_expiry() {
    let id = DeviceIdentity::generate("qr-host").unwrap();
    let addr = "192.168.1.20:48000".parse().unwrap();
    let (offer, token) =
        QrPairingOffer::create("My PC", &id.fingerprint, vec![addr], DEFAULT_PAIR_TTL_SECS).unwrap();

    // Debug output must never leak the secret pairing token.
    let dbg = format!("{offer:?}");
    assert!(!dbg.contains(&token.to_hex_secret()), "pairing token leaked in Debug!");
    assert!(dbg.contains("<redacted>"));

    let encoded = offer.encode_qr_payload().unwrap();
    let parsed = QrPairingOffer::parse_qr_payload(&encoded).unwrap();
    assert!(parsed.verify_token(&token).is_ok());

    let wrong = PairingToken::generate().unwrap();
    assert!(parsed.verify_token(&wrong).is_err());

    let mut expired = parsed;
    expired.expires_at_unix = 0;
    assert!(expired.verify_not_expired().is_err());
}

#[tokio::test]
async fn quic_tls_rejects_wrong_pinned_fingerprint() {
    let srv_id = DeviceIdentity::generate("real-srv").unwrap();
    let other_id = DeviceIdentity::generate("wrong-pin").unwrap();
    let server = bind_server("127.0.0.1:0".parse().unwrap(), &srv_id).unwrap();
    let addr = server.local_addr().unwrap();

    let srv_ep = server.clone();
    let _srv = tokio::spawn(async move {
        let _ = srv_ep.accept().await;
    });

    let client = bind_client(Some(other_id.fingerprint)).unwrap();
    let res = client.connect(addr, "lanxfer").unwrap().await;
    assert!(res.is_err(), "QUIC TLS handshake must reject mismatched fingerprint");
    server.close(0u32.into(), b"done");
}

#[tokio::test]
async fn tcp_tls_fallback_pinned_frame_exchange_and_mitm_rejection() {
    let srv_id = DeviceIdentity::generate("tcp-srv").unwrap();
    let wrong_id = DeviceIdentity::generate("wrong-srv").unwrap();
    let server = TcpTlsServer::bind("127.0.0.1:0".parse().unwrap(), &srv_id)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();

    let srv_task = tokio::spawn(async move {
        // First connection: wrong pin fails handshake on client side.
        let _ = server.accept().await;
        // Second connection: valid pinned frame exchange.
        let (mut tls, _peer) = server.accept().await.unwrap();
        let msg = read_frame(&mut tls).await.unwrap();
        write_frame(
            &mut tls,
            &ControlMessage::BatchAccept {
                transfer_id: match msg {
                    ControlMessage::BatchOffer { transfer_id, .. } => transfer_id,
                    other => panic!("unexpected msg: {other:?}"),
                },
            },
        )
        .await
        .unwrap();
    });

    // 1. MITM / wrong-pin attempt must fail.
    let bad = connect_tcp_tls(addr, Some(wrong_id.fingerprint)).await;
    assert!(bad.is_err(), "TCP TLS must reject mismatched fingerprint");

    // 2. Correctly pinned connection exchanges exact same ControlMessage frames.
    let mut good = connect_tcp_tls(addr, Some(srv_id.fingerprint))
        .await
        .unwrap();
    write_frame(
        &mut good,
        &ControlMessage::BatchOffer {
            transfer_id: "tcp-tx-1".into(),
            sender_name: "win".into(),
            total_entries: 1,
            total_files: 1,
            total_dirs: 0,
            total_bytes: 123,
            chunk_size: 65536,
        },
    )
    .await
    .unwrap();
    match read_frame(&mut good).await.unwrap() {
        ControlMessage::BatchAccept { transfer_id } => assert_eq!(transfer_id, "tcp-tx-1"),
        other => panic!("unexpected reply: {other:?}"),
    }
    let _ = srv_task.await;
}

#[test]
fn discovery_diagnostics_returns_report() {
    let report = discovery::browse_with_diagnostics(Duration::from_millis(250)).unwrap();
    assert!(report.elapsed_ms >= 200);
    if report.peers.is_empty() {
        assert!(report.hint.is_some());
    }
}

#[tokio::test]
async fn tcp_tls_full_batch_transfer_with_nested_dirs() {
    use transfer_core::config::EngineConfig;
    use transfer_core::progress::TransferControl;
    use transfer_core::transfer::{recv_batch_tcp, send_batch_tcp};

    let (dir, db) = temp_db("tcp-batch");
    let src = dir.join("tcp_tree");
    let recv = dir.join("recv");
    tokio::fs::create_dir_all(src.join("sub/empty")).await.unwrap();
    tokio::fs::create_dir_all(&recv).await.unwrap();
    let payload = vec![0xA5u8; 512 * 1024];
    tokio::fs::write(src.join("sub/data.bin"), &payload).await.unwrap();

    let srv_id = DeviceIdentity::generate("tcp-batch-srv").unwrap();
    let server = TcpTlsServer::bind("127.0.0.1:0".parse().unwrap(), &srv_id)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();
    let cfg = EngineConfig::default();

    let cfg_s = cfg.clone();
    let recv_c = recv.clone();
    let srv_task = tokio::spawn(async move {
        let store = TransferStore::open(&db).unwrap();
        let (tls, _peer) = server.accept().await.unwrap();
        recv_batch_tcp(tls, &recv_c, &store, &cfg_s, "tcp-peer", None)
            .await
            .unwrap()
    });

    let tls_client = connect_tcp_tls(addr, Some(srv_id.fingerprint))
        .await
        .unwrap();
    let sent = send_batch_tcp(
        tls_client,
        "tx-tcp-batch",
        &[src],
        "tcp-client",
        &cfg,
        &TransferControl::new(),
        None,
    )
    .await
    .unwrap();
    let recvd = srv_task.await.unwrap();

    assert_eq!(sent.files_completed, 1);
    assert_eq!(recvd.files_completed, 1);
    assert!(recv.join("tcp_tree/sub/empty").is_dir());
    assert_eq!(tokio::fs::read(recv.join("tcp_tree/sub/data.bin")).await.unwrap(), payload);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_qr_pairing_handshake_over_quic_tls() {
    use transfer_core::pairing::{handle_pair_request_stream, send_pair_request_stream};

    let (dir, db_srv) = temp_db("live-pair");
    let db_cli = dir.join("cli.db");
    let srv_id = DeviceIdentity::generate("pair-srv").unwrap();
    let cli_id = DeviceIdentity::generate("pair-cli").unwrap();
    let (offer, token) = QrPairingOffer::create(
        "Host PC",
        &srv_id.fingerprint,
        vec![],
        DEFAULT_PAIR_TTL_SECS,
    )
    .unwrap();

    let server = bind_server("127.0.0.1:0".parse().unwrap(), &srv_id).unwrap();
    let addr = server.local_addr().unwrap();
    let client = bind_client(Some(srv_id.fingerprint)).unwrap();

    // 1. Invalid token must be rejected and recorded.
    let bad_token = PairingToken::generate().unwrap();
    let srv_ep = server.clone();
    let srv_id_1 = srv_id.clone();
    let tok_1 = token.clone();
    let db_s1 = db_srv.clone();
    let exp_1 = offer.expires_at_unix;
    let t1 = tokio::spawn(async move {
        let store = TransferStore::open(&db_s1).unwrap();
        let conn = srv_ep.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let res = handle_pair_request_stream(
            &mut send,
            &mut recv,
            &srv_id_1,
            "Host PC",
            "127.0.0.1",
            &tok_1,
            exp_1,
            &store,
        )
        .await;
        let _ = send.finish();
        (res, conn)
    });

    let c1 = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let (mut cs1, mut cr1) = c1.open_bi().await.unwrap();
    let store_c = TransferStore::open(&db_cli).unwrap();
    let bad_res = send_pair_request_stream(
        &mut cs1,
        &mut cr1,
        &cli_id,
        "Phone",
        "127.0.0.1",
        &bad_token,
        &store_c,
    )
    .await;
    assert!(bad_res.is_err(), "wrong QR token must be rejected");
    let (s1_res, _sc1) = t1.await.unwrap();
    assert!(s1_res.is_err());
    c1.close(0u32.into(), b"done");

    // 2. Valid token pairs both sides and persists into trusted_devices.
    let srv_ep2 = server.clone();
    let srv_id_2 = srv_id.clone();
    let tok_2 = token.clone();
    let db_s2 = db_srv.clone();
    let exp_2 = offer.expires_at_unix;
    let t2 = tokio::spawn(async move {
        let store = TransferStore::open(&db_s2).unwrap();
        let conn = srv_ep2.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let res = handle_pair_request_stream(
            &mut send,
            &mut recv,
            &srv_id_2,
            "Host PC",
            "127.0.0.1",
            &tok_2,
            exp_2,
            &store,
        )
        .await;
        let _ = send.finish();
        (res, conn)
    });

    let c2 = client.connect(addr, "lanxfer").unwrap().await.unwrap();
    let (mut cs2, mut cr2) = c2.open_bi().await.unwrap();
    let paired_srv_id = send_pair_request_stream(
        &mut cs2,
        &mut cr2,
        &cli_id,
        "Phone",
        "127.0.0.1",
        &token,
        &store_c,
    )
    .await
    .unwrap();
    let (s2_res, _sc2) = t2.await.unwrap();
    assert_eq!(s2_res.unwrap(), cli_id.fingerprint_hex());
    assert_eq!(paired_srv_id, srv_id.fingerprint_hex());

    let store_s = TransferStore::open(&db_srv).unwrap();
    assert_eq!(
        store_s.check_peer_trust(&cli_id.fingerprint_hex(), &cli_id.cert_der).unwrap(),
        PeerTrustStatus::Trusted
    );
    assert_eq!(
        store_c.check_peer_trust(&srv_id.fingerprint_hex(), &srv_id.cert_der).unwrap(),
        PeerTrustStatus::Trusted
    );

    c2.close(0u32.into(), b"done");
    server.wait_idle().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spake2_pin_pairing_matches_and_rejects_wrong_pin() {
    use transfer_core::pake::PakeSession;

    // Matching PIN derives identical shared key & confirms both roles.
    let (init, msg_a) = PakeSession::start_initiator("482917").unwrap();
    let (resp, msg_b) = PakeSession::start_responder("482917").unwrap();
    let k_a = init.finish(&msg_b).unwrap();
    let k_b = resp.finish(&msg_a).unwrap();
    assert!(k_a.matches(&k_b));
    let tag_a = k_a.confirmation_tag(b"initiator");
    assert!(k_b.verify_tag(b"initiator", &tag_a));

    // Wrong PIN derives different key and fails confirmation.
    let (init2, msg_a2) = PakeSession::start_initiator("482917").unwrap();
    let (resp2, msg_b2) = PakeSession::start_responder("000000").unwrap();
    let k_a2 = init2.finish(&msg_b2).unwrap();
    let k_b2 = resp2.finish(&msg_a2).unwrap();
    assert!(!k_a2.matches(&k_b2));
    assert!(!k_b2.verify_tag(b"initiator", &k_a2.confirmation_tag(b"initiator")));

    // Too-short PIN rejected.
    assert!(PakeSession::start_initiator("123").is_err());
}
