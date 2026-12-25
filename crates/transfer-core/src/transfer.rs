use std::collections::HashSet;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::config::{ConflictPolicy, EngineConfig};
use crate::conflict::{keep_both_path, part_path_for};
use crate::manifest::{EntryKind, scan_sources};
use crate::path_safety::{relative_components, safe_join};
use crate::progress::{ProgressReporter, ProgressSnapshot, TransferControl, TransferState};
use crate::protocol::{ControlMessage, read_frame_with_limit, write_frame};
use crate::store::TransferStore;
use crate::{CoreError, DEFAULT_CHUNK_SIZE, Result};

/// Summary returned after a single-file send or receive finishes.
#[derive(Debug, Clone)]
pub struct TransferSummary {
    pub transfer_id: String,
    pub bytes_total: u64,
    pub chunks_sent_or_written: u64,
    pub chunks_skipped_resume: u64,
    pub blake3_hex: String,
}

/// Summary returned after a multi-file / folder batch transfer finishes.
#[derive(Debug, Clone)]
pub struct BatchSummary {
    pub transfer_id: String,
    pub files_completed: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
    pub bytes_total: u64,
    pub chunks_transferred: u64,
    pub chunks_resumed: u64,
    pub skipped_symlinks: u64,
}

/// Stream a file's full-file BLAKE3 digest without loading it into memory.
pub async fn hash_file_blake3(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn mtime_ns_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

async fn wait_if_paused(control: &TransferControl) -> Result<()> {
    while control.is_paused() {
        if control.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if control.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    Ok(())
}

async fn wait_if_paused_sync<W: AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin>(
    control: &TransferControl,
    send: &mut W,
    recv: &mut R,
    transfer_id: &str,
    max_frame_len: usize,
    reporter: &mut ProgressReporter,
    current_file: &str,
    send_pause_frame: bool,
) -> Result<()> {
    if !control.is_paused() {
        if control.is_cancelled() {
            let _ = write_frame(
                send,
                &ControlMessage::Cancel {
                    transfer_id: transfer_id.to_owned(),
                    reason: "cancelled".into(),
                },
            )
            .await;
            let _ = send.flush().await;
            return Err(CoreError::Cancelled);
        }
        return Ok(());
    }

    reporter.emit(TransferState::Paused, current_file, true);
    if send_pause_frame {
        let _ = write_frame(
            send,
            &ControlMessage::Pause {
                transfer_id: transfer_id.to_owned(),
            },
        )
        .await;
        let _ = send.flush().await;
    }

    'outer: loop {
        let mut read_fut = Box::pin(read_frame_with_limit(recv, max_frame_len));
        loop {
            tokio::select! {
                res = &mut read_fut => {
                    match res {
                        Ok(ControlMessage::Resume { .. }) => {
                            control.resume();
                            reporter.emit(TransferState::Transferring, current_file, true);
                            return Ok(());
                        }
                        Ok(ControlMessage::Cancel { .. }) => {
                            control.cancel();
                            return Err(CoreError::Cancelled);
                        }
                        Ok(ControlMessage::Pause { .. }) => {
                            continue 'outer;
                        }
                        Ok(other) => {
                            return Err(CoreError::Protocol(format!(
                                "unexpected frame while paused: {other:?}"
                            )));
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                    if control.is_cancelled() {
                        let _ = write_frame(
                            send,
                            &ControlMessage::Cancel {
                                transfer_id: transfer_id.to_owned(),
                                reason: "cancelled while paused".into(),
                            },
                        )
                        .await;
                        let _ = send.flush().await;
                        return Err(CoreError::Cancelled);
                    }
                    if !control.is_paused() {
                        let _ = write_frame(
                            send,
                            &ControlMessage::Resume {
                                transfer_id: transfer_id.to_owned(),
                            },
                        )
                        .await;
                        let _ = send.flush().await;
                        reporter.emit(TransferState::Transferring, current_file, true);
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Send one or more files and/or folders over QUIC using paginated manifests.
#[allow(clippy::too_many_arguments)]
pub async fn send_batch_quic(
    conn: &quinn::Connection,
    transfer_id: &str,
    sources: &[PathBuf],
    sender_name: &str,
    config: &EngineConfig,
    control: &TransferControl,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary> {
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| CoreError::Transport(format!("open_bi failed: {e}")))?;
    let summary = send_batch_stream(
        &mut send,
        &mut recv,
        transfer_id,
        sources,
        sender_name,
        config,
        control,
        progress_tx,
    )
    .await?;
    let _ = send.finish();
    Ok(summary)
}

/// Send one or more files and/or folders over a framed TCP + TLS 1.3 stream.
#[allow(clippy::too_many_arguments)]
pub async fn send_batch_tcp<S>(
    tls_stream: S,
    transfer_id: &str,
    sources: &[PathBuf],
    sender_name: &str,
    config: &EngineConfig,
    control: &TransferControl,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut recv, mut send) = tokio::io::split(tls_stream);
    send_batch_stream(
        &mut send,
        &mut recv,
        transfer_id,
        sources,
        sender_name,
        config,
        control,
        progress_tx,
    )
    .await
}

/// Transport-agnostic batch sender shared by QUIC and Framed TCP + TLS 1.3.
#[allow(clippy::too_many_arguments)]
pub async fn send_batch_stream<W, R>(
    send: &mut W,
    recv: &mut R,
    transfer_id: &str,
    sources: &[PathBuf],
    sender_name: &str,
    config: &EngineConfig,
    control: &TransferControl,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    let mut file_entries = Vec::new();
    let mut manifest_entries = Vec::new();
    let stats = scan_sources(sources, config, |local| {
        if local.entry.kind == EntryKind::File {
            file_entries.push(local.clone());
        }
        manifest_entries.push(local.entry);
        Ok(())
    })?;

    let chunk_size = config.chunk_size.max(4096);
    let chunk_u32 = u32::try_from(chunk_size)
        .map_err(|_| CoreError::Protocol("chunk size overflows u32".into()))?;
    let mut reporter = ProgressReporter::new(
        transfer_id.to_owned(),
        progress_tx,
        config.progress_interval,
        stats.total_files,
        stats.total_bytes,
    );
    reporter.set_files(
        file_entries
            .iter()
            .take(64)
            .map(|e| crate::progress::FileProgressItem {
                name: e.entry.rel_path.join("/"),
                bytes_done: 0,
                bytes_total: e.entry.size_bytes,
                state: "queued".to_owned(),
            })
            .collect(),
    );
    reporter.emit(TransferState::Offering, "", true);

    write_frame(
        send,
        &ControlMessage::BatchOffer {
            transfer_id: transfer_id.to_owned(),
            sender_name: sender_name.to_owned(),
            total_entries: stats.total_entries,
            total_files: stats.total_files,
            total_dirs: stats.total_dirs,
            total_bytes: stats.total_bytes,
            chunk_size: chunk_u32,
        },
    )
    .await?;

    // Stream manifest pages respecting configured page size.
    let page_size = config.manifest_page_size.max(1);
    let mut page_count: u64 = 0;
    for chunk in manifest_entries.chunks(page_size) {
        wait_if_paused(control).await?;
        write_frame(
            send,
            &ControlMessage::ManifestPage {
                transfer_id: transfer_id.to_owned(),
                page_index: page_count,
                entries: chunk.to_vec(),
            },
        )
        .await?;
        page_count += 1;
    }
    drop(manifest_entries);

    write_frame(
        send,
        &ControlMessage::ManifestComplete {
            transfer_id: transfer_id.to_owned(),
            page_count,
        },
    )
    .await?;

    match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
        ControlMessage::BatchAccept { .. } => {}
        ControlMessage::Decline { reason, .. } => {
            reporter.emit(TransferState::Declined, "", true);
            return Err(CoreError::Protocol(format!("batch declined: {reason}")));
        }
        ControlMessage::Cancel { .. } => return Err(CoreError::Cancelled),
        other => {
            return Err(CoreError::Protocol(format!(
                "expected BatchAccept/Decline, got {other:?}"
            )));
        }
    }

    let mut buf = vec![0u8; chunk_size];
    let mut files_completed: u64 = 0;
    let mut files_skipped: u64 = 0;
    let mut chunks_transferred: u64 = 0;
    let mut chunks_resumed: u64 = 0;

    for (file_idx, item) in file_entries.into_iter().enumerate() {
        reporter.update_file(file_idx, 0, "active");
        if control.is_cancelled() {
            let _ = write_frame(
                send,
                &ControlMessage::Cancel {
                    transfer_id: transfer_id.to_owned(),
                    reason: "cancelled by sender".into(),
                },
            )
            .await;
            reporter.emit(TransferState::Cancelled, "", true);
            return Err(CoreError::Cancelled);
        }
        wait_if_paused(control).await?;

        let rel_display = item.entry.rel_path.join("/");
        let meta = fs::metadata(&item.abs_path).await?;
        let file_size = meta.len();
        let src_mtime_ns = mtime_ns_of(&meta);

        write_frame(
            send,
            &ControlMessage::FileStart {
                transfer_id: transfer_id.to_owned(),
                entry_id: item.entry.entry_id,
                rel_path: item.entry.rel_path.clone(),
                file_size,
                src_mtime_ns,
            },
        )
        .await?;

        let (skip_file, verified_set): (bool, HashSet<u64>) =
            match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
                ControlMessage::FileResume {
                    skip_file,
                    verified_chunks,
                    ..
                } => (skip_file, verified_chunks.into_iter().collect()),
                ControlMessage::Cancel { .. } => return Err(CoreError::Cancelled),
                other => {
                    return Err(CoreError::Protocol(format!(
                        "expected FileResume, got {other:?}"
                    )));
                }
            };

        if skip_file {
            files_skipped += 1;
            reporter.files_done += 1;
            reporter.update_file(file_idx, file_size, "skipped");
            reporter.bytes_done = reporter.bytes_done.saturating_add(file_size);
            reporter.emit(TransferState::Transferring, &rel_display, false);
            continue;
        }

        let mut file = File::open(&item.abs_path).await?;
        let mut hasher = blake3::Hasher::new();
        let mut offset: u64 = 0;
        let mut chunk_index: u64 = 0;

        while offset < file_size {
            wait_if_paused_sync(
                control,
                send,
                recv,
                transfer_id,
                config.max_frame_payload_len,
                &mut reporter,
                &rel_display,
                true,
            )
            .await?;
            let to_read = usize::try_from(file_size - offset)
                .unwrap_or(chunk_size)
                .min(chunk_size);
            file.read_exact(&mut buf[..to_read]).await?;
            let slice = &buf[..to_read];
            hasher.update(slice);

            if verified_set.contains(&chunk_index) {
                chunks_resumed += 1;
            } else {
                let chunk_blake3 = *blake3::hash(slice).as_bytes();
                let len_u32 = u32::try_from(to_read)
                    .map_err(|_| CoreError::Protocol("chunk length overflows u32".into()))?;
                write_frame(
                    send,
                    &ControlMessage::ChunkHeader {
                        transfer_id: transfer_id.to_owned(),
                        chunk_index,
                        offset,
                        length: len_u32,
                        chunk_blake3,
                    },
                )
                .await?;
                send.write_all(slice)
                    .await
                    .map_err(|e| CoreError::Transport(format!("stream write failed: {e}")))?;
                send.flush()
                    .await
                    .map_err(|e| CoreError::Transport(format!("stream flush failed: {e}")))?;

                loop {
                    match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
                        ControlMessage::ChunkAck { ok: true, .. } => break,
                        ControlMessage::ChunkAck { ok: false, .. } => {
                            return Err(CoreError::IntegrityMismatch(format!(
                                "peer rejected chunk {chunk_index} of {rel_display}"
                            )));
                        }
                        ControlMessage::Pause { .. } => {
                            control.pause();
                            wait_if_paused_sync(
                                control,
                                send,
                                recv,
                                transfer_id,
                                config.max_frame_payload_len,
                                &mut reporter,
                                &rel_display,
                                false,
                            )
                            .await?;
                        }
                        ControlMessage::Resume { .. } => {
                            control.resume();
                            reporter.emit(TransferState::Transferring, &rel_display, true);
                        }
                        ControlMessage::Cancel { .. } => {
                            control.cancel();
                            return Err(CoreError::Cancelled);
                        }
                        other => {
                            return Err(CoreError::Protocol(format!(
                                "expected ChunkAck, got {other:?}"
                            )));
                        }
                    }
                }
                chunks_transferred += 1;
            }

            offset += to_read as u64;
            chunk_index += 1;
            reporter.add_file_bytes(file_idx, to_read as u64);
            reporter.bytes_done = reporter.bytes_done.saturating_add(to_read as u64);
            reporter.emit(TransferState::Transferring, &rel_display, false);
        }

        let post_meta = fs::metadata(&item.abs_path).await?;
        if post_meta.len() != file_size || mtime_ns_of(&post_meta) != src_mtime_ns {
            return Err(CoreError::SourceChanged(item.abs_path.display().to_string()));
        }

        let file_blake3 = *hasher.finalize().as_bytes();
        write_frame(
            send,
            &ControlMessage::FileFinalize {
                transfer_id: transfer_id.to_owned(),
                entry_id: item.entry.entry_id,
                file_blake3,
            },
        )
        .await?;

        match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
            ControlMessage::FileFinalizeAck { ok: true, .. } => {}
            ControlMessage::FileFinalizeAck {
                ok: false, message, ..
            } => {
                return Err(CoreError::IntegrityMismatch(format!(
                    "{rel_display}: {message}"
                )));
            }
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected FileFinalizeAck, got {other:?}"
                )));
            }
        }

        files_completed += 1;
        reporter.update_file(file_idx, file_size, "done");
        reporter.files_done += 1;
        reporter.emit(TransferState::Transferring, &rel_display, false);
    }

    write_frame(
        send,
        &ControlMessage::BatchComplete {
            transfer_id: transfer_id.to_owned(),
            files_completed,
            dirs_created: stats.total_dirs,
            files_skipped,
        },
    )
    .await?;

    reporter.emit(TransferState::Completed, "", true);

    Ok(BatchSummary {
        transfer_id: transfer_id.to_owned(),
        files_completed,
        files_skipped,
        dirs_created: stats.total_dirs,
        bytes_total: stats.total_bytes,
        chunks_transferred,
        chunks_resumed,
        skipped_symlinks: stats.skipped_symlinks,
    })
}

/// Receive a multi-file / folder batch over QUIC.
#[allow(clippy::too_many_arguments)]
pub async fn recv_batch_quic(
    conn: &quinn::Connection,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary> {
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| CoreError::Transport(format!("accept_bi failed: {e}")))?;
    let summary = recv_batch_stream(
        &mut send,
        &mut recv,
        dest_dir,
        store,
        config,
        peer_id,
        progress_tx,
    )
    .await?;
    let _ = send.finish();
    Ok(summary)
}

/// Receive a multi-file / folder batch over a framed TCP + TLS 1.3 stream.
#[allow(clippy::too_many_arguments)]
pub async fn recv_batch_tcp<S>(
    tls_stream: S,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut recv, mut send) = tokio::io::split(tls_stream);
    recv_batch_stream(
        &mut send,
        &mut recv,
        dest_dir,
        store,
        config,
        peer_id,
        progress_tx,
    )
    .await
}

/// Receive a batch after the caller has already read `BatchOffer` (enables showing
/// sender, file count, and total size before prompting Accept / Decline).
#[allow(clippy::too_many_arguments)]
pub async fn recv_batch_after_offer<W, R>(
    send: &mut W,
    recv: &mut R,
    transfer_id: String,
    total_entries: u64,
    total_files: u64,
    total_dirs: u64,
    total_bytes: u64,
    chunk_size: u32,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    recv_batch_inner(
        send,
        recv,
        transfer_id,
        total_entries,
        total_files,
        total_dirs,
        total_bytes,
        chunk_size,
        dest_dir,
        store,
        config,
        peer_id,
        None,
        progress_tx,
    )
    .await
}

/// Same as `recv_batch_after_offer`, with bidirectional Pause/Resume/Cancel control.
#[allow(clippy::too_many_arguments)]
pub async fn recv_batch_after_offer_controlled<W, R>(
    send: &mut W,
    recv: &mut R,
    transfer_id: String,
    total_entries: u64,
    total_files: u64,
    total_dirs: u64,
    total_bytes: u64,
    chunk_size: u32,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    control: &TransferControl,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    recv_batch_inner(
        send,
        recv,
        transfer_id,
        total_entries,
        total_files,
        total_dirs,
        total_bytes,
        chunk_size,
        dest_dir,
        store,
        config,
        peer_id,
        Some(control),
        progress_tx,
    )
    .await
}

/// Transport-agnostic batch receiver shared by QUIC and Framed TCP + TLS 1.3.
#[allow(clippy::too_many_arguments)]
pub async fn recv_batch_stream<W, R>(
    send: &mut W,
    recv: &mut R,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    let (transfer_id, total_entries, total_files, total_dirs, total_bytes, chunk_size) =
        match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
            ControlMessage::BatchOffer {
                transfer_id,
                total_entries,
                total_files,
                total_dirs,
                total_bytes,
                chunk_size,
                ..
            } => (
                transfer_id,
                total_entries,
                total_files,
                total_dirs,
                total_bytes,
                chunk_size,
            ),
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected BatchOffer, got {other:?}"
                )));
            }
        };

    recv_batch_inner(
        send,
        recv,
        transfer_id,
        total_entries,
        total_files,
        total_dirs,
        total_bytes,
        chunk_size,
        dest_dir,
        store,
        config,
        peer_id,
        None,
        progress_tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn recv_batch_inner<W, R>(
    send: &mut W,
    recv: &mut R,
    transfer_id: String,
    total_entries: u64,
    total_files: u64,
    total_dirs: u64,
    total_bytes: u64,
    chunk_size: u32,
    dest_dir: &Path,
    store: &TransferStore,
    config: &EngineConfig,
    peer_id: &str,
    control: Option<&TransferControl>,
    progress_tx: Option<mpsc::Sender<ProgressSnapshot>>,
) -> Result<BatchSummary>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{

    if total_entries > config.max_total_entries {
        write_frame(
            send,
            &ControlMessage::Decline {
                transfer_id: transfer_id.clone(),
                reason: "entry count exceeds receiver limit".into(),
            },
        )
        .await?;
        return Err(CoreError::LimitExceeded(format!(
            "incoming entry count {total_entries} exceeds {}",
            config.max_total_entries
        )));
    }

    store.upsert_batch_transfer(
        &transfer_id,
        "recv",
        peer_id,
        total_files,
        total_bytes,
        chunk_size,
        "offering",
    )?;

    let mut received_entries: u64 = 0;
    let mut recv_files: Vec<crate::progress::FileProgressItem> = Vec::new();
    let mut recv_file_idx: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    loop {
        match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
            ControlMessage::ManifestPage { entries, .. } => {
                received_entries = received_entries.saturating_add(entries.len() as u64);
                if received_entries > config.max_total_entries {
                    return Err(CoreError::LimitExceeded("manifest page overflow".into()));
                }
                for e in &entries {
                    let _ = safe_join(dest_dir, &e.rel_path)?;
                    if e.kind == EntryKind::File && recv_files.len() < 64 {
                        let idx = recv_files.len();
                        recv_file_idx.insert(e.entry_id, idx);
                        recv_files.push(crate::progress::FileProgressItem {
                            name: e.rel_path.join("/"),
                            bytes_done: 0,
                            bytes_total: e.size_bytes,
                            state: "queued".to_owned(),
                        });
                    }
                }
                store.insert_manifest_page(&transfer_id, &entries)?;
            }
            ControlMessage::ManifestComplete { .. } => break,
            ControlMessage::Cancel { .. } => return Err(CoreError::Cancelled),
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected ManifestPage/ManifestComplete, got {other:?}"
                )));
            }
        }
    }

    // Create all directories (including empty directories) safely under `dest_dir`.
    let mut dirs_created: u64 = 0;
    for dir_rel in store.list_dir_entries(&transfer_id)? {
        let parts: Vec<String> = dir_rel.split('/').map(ToOwned::to_owned).collect();
        let target = safe_join(dest_dir, &parts)?;
        fs::create_dir_all(&target).await?;
        dirs_created += 1;
    }

    store.set_state(&transfer_id, "transferring")?;
    write_frame(
        send,
        &ControlMessage::BatchAccept {
            transfer_id: transfer_id.clone(),
        },
    )
    .await?;

    let mut reporter = ProgressReporter::new(
        transfer_id.clone(),
        progress_tx,
        config.progress_interval,
        total_files,
        total_bytes,
    );
    reporter.set_files(recv_files);
    reporter.emit(TransferState::Transferring, "", true);

    let mut files_completed: u64 = 0;
    let mut files_skipped: u64 = 0;
    let mut chunks_transferred: u64 = 0;
    let mut chunks_resumed: u64 = 0;

    loop {
        match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
            ControlMessage::FileStart {
                entry_id,
                rel_path,
                file_size,
                src_mtime_ns,
                ..
            } => {
                let rel_display = rel_path.join("/");
                let cur_file_idx = recv_file_idx.get(&entry_id).copied();
                if let Some(idx) = cur_file_idx {
                    reporter.update_file(idx, 0, "active");
                }
                let mut final_path = safe_join(dest_dir, &rel_path)?;
                if let Some(parent) = final_path.parent() {
                    fs::create_dir_all(parent).await?;
                }

                // Apply conflict policy before touching existing destination files.
                if final_path.exists() {
                    match config.conflict_policy {
                        ConflictPolicy::Skip => {
                            store.set_entry_state(&transfer_id, entry_id, "skipped", None)?;
                            if let Some(idx) = cur_file_idx {
                                reporter.update_file(idx, file_size, "skipped");
                            }
                            files_skipped += 1;
                            reporter.files_done += 1;
                            reporter.bytes_done = reporter.bytes_done.saturating_add(file_size);
                            write_frame(
                                send,
                                &ControlMessage::FileResume {
                                    transfer_id: transfer_id.clone(),
                                    entry_id,
                                    skip_file: true,
                                    verified_chunks: Vec::new(),
                                },
                            )
                            .await?;
                            continue;
                        }
                        ConflictPolicy::KeepBoth => {
                            final_path = keep_both_path(&final_path);
                        }
                        ConflictPolicy::Replace => {}
                        ConflictPolicy::Ask => {
                            store.set_error(
                                &transfer_id,
                                &format!("conflict at {}", final_path.display()),
                            )?;
                            return Err(CoreError::Conflict(final_path.display().to_string()));
                        }
                    }
                }

                let part_path = part_path_for(&final_path);

                if let Some(prev_mtime) = store.entry_src_mtime(&transfer_id, entry_id)?
                    && prev_mtime != src_mtime_ns
                {
                    store.clear_entry_chunks(&transfer_id, entry_id)?;
                }

                let mut part_file = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&part_path)
                    .await?;
                let part_len = part_file.metadata().await?.len();

                let mut verified_chunks = Vec::new();
                for (idx, off, len, expected_hash) in
                    store.list_entry_verified_chunks(&transfer_id, entry_id)?
                {
                    let end = off.saturating_add(u64::from(len));
                    if end <= part_len {
                        let mut vbuf = vec![0u8; len as usize];
                        part_file.seek(SeekFrom::Start(off)).await?;
                        if part_file.read_exact(&mut vbuf).await.is_ok()
                            && *blake3::hash(&vbuf).as_bytes() == expected_hash
                        {
                            verified_chunks.push(idx);
                            reporter.bytes_done =
                                reporter.bytes_done.saturating_add(u64::from(len));
                        }
                    }
                }
                chunks_resumed = chunks_resumed.saturating_add(verified_chunks.len() as u64);

                write_frame(
                    send,
                    &ControlMessage::FileResume {
                        transfer_id: transfer_id.clone(),
                        entry_id,
                        skip_file: false,
                        verified_chunks,
                    },
                )
                .await?;

                let file_blake3 = loop {
                    match read_frame_with_limit(recv, config.max_frame_payload_len).await? {
                        ControlMessage::ChunkHeader {
                            chunk_index,
                            offset,
                            length,
                            chunk_blake3,
                            ..
                        } => {
                            let mut cbuf = vec![0u8; length as usize];
                            recv.read_exact(&mut cbuf).await.map_err(|e| {
                                CoreError::Transport(format!("stream read failed: {e}"))
                            })?;
                            let ok = *blake3::hash(&cbuf).as_bytes() == chunk_blake3;
                            if ok {
                                part_file.seek(SeekFrom::Start(offset)).await?;
                                part_file.write_all(&cbuf).await?;
                                part_file.flush().await?;
                                store.record_entry_verified_chunk(
                                    &transfer_id,
                                    entry_id,
                                    chunk_index,
                                    offset,
                                    length,
                                    &chunk_blake3,
                                )?;
                                store.add_verified_bytes(&transfer_id, u64::from(length))?;
                                chunks_transferred += 1;
                                if let Some(idx) = cur_file_idx {
                                    reporter.add_file_bytes(idx, u64::from(length));
                                }
                                reporter.bytes_done =
                                    reporter.bytes_done.saturating_add(u64::from(length));
                                reporter.emit(TransferState::Transferring, &rel_display, false);
                            }
                            if !ok {
                                write_frame(
                                    send,
                                    &ControlMessage::ChunkAck {
                                        transfer_id: transfer_id.clone(),
                                        chunk_index,
                                        ok: false,
                                    },
                                )
                                .await?;
                                return Err(CoreError::IntegrityMismatch(format!(
                                    "chunk {chunk_index} mismatch in {rel_display}"
                                )));
                            }
                            if let Some(ctrl) = control {
                                if ctrl.is_cancelled() {
                                    let _ = write_frame(
                                        send,
                                        &ControlMessage::Cancel {
                                            transfer_id: transfer_id.clone(),
                                            reason: "cancelled by receiver".into(),
                                        },
                                    )
                                    .await;
                                    let _ = send.flush().await;
                                    store.set_state(&transfer_id, "cancelled")?;
                                    return Err(CoreError::Cancelled);
                                }
                                if ctrl.is_paused() {
                                    // Send Pause and wait BEFORE sending ChunkAck so the sender
                                    // stays parked in its ChunkAck loop and never sends Chunk N+1
                                    // while the receiver is paused.
                                    wait_if_paused_sync(
                                        ctrl,
                                        send,
                                        recv,
                                        &transfer_id,
                                        config.max_frame_payload_len,
                                        &mut reporter,
                                        &rel_display,
                                        true,
                                    )
                                    .await?;
                                }
                            }
                            write_frame(
                                send,
                                &ControlMessage::ChunkAck {
                                    transfer_id: transfer_id.clone(),
                                    chunk_index,
                                    ok: true,
                                },
                            )
                            .await?;
                            let _ = send.flush().await;
                        }
                        ControlMessage::FileFinalize { file_blake3, .. } => break file_blake3,
                        ControlMessage::Pause { .. } => {
                            if let Some(ctrl) = control {
                                ctrl.pause();
                                wait_if_paused_sync(
                                    ctrl,
                                    send,
                                    recv,
                                    &transfer_id,
                                    config.max_frame_payload_len,
                                    &mut reporter,
                                    &rel_display,
                                    false,
                                )
                                .await?;
                            } else {
                                reporter.emit(TransferState::Paused, &rel_display, true);
                            }
                        }
                        ControlMessage::Resume { .. } => {
                            if let Some(ctrl) = control {
                                ctrl.resume();
                            }
                            reporter.emit(TransferState::Transferring, &rel_display, true);
                        }
                        ControlMessage::Cancel { .. } => {
                            if let Some(ctrl) = control {
                                ctrl.cancel();
                            }
                            store.set_state(&transfer_id, "cancelled")?;
                            return Err(CoreError::Cancelled);
                        }
                        other => {
                            return Err(CoreError::Protocol(format!(
                                "expected ChunkHeader/FileFinalize, got {other:?}"
                            )));
                        }
                    }
                };

                part_file.sync_all().await?;
                drop(part_file);

                let actual_full = hash_file_blake3(&part_path).await?;
                if actual_full != file_blake3 {
                    store.set_entry_state(&transfer_id, entry_id, "failed", Some(&actual_full))?;
                    write_frame(
                        send,
                        &ControlMessage::FileFinalizeAck {
                            transfer_id: transfer_id.clone(),
                            entry_id,
                            ok: false,
                            message: "full-file BLAKE3 mismatch".into(),
                        },
                    )
                    .await?;
                    return Err(CoreError::IntegrityMismatch(rel_display));
                }

                fs::rename(&part_path, &final_path).await?;
                store.set_entry_state(&transfer_id, entry_id, "completed", Some(&actual_full))?;
                if let Some(idx) = cur_file_idx {
                    reporter.update_file(idx, file_size, "done");
                }
                files_completed += 1;
                reporter.files_done += 1;

                write_frame(
                    send,
                    &ControlMessage::FileFinalizeAck {
                        transfer_id: transfer_id.clone(),
                        entry_id,
                        ok: true,
                        message: "ok".into(),
                    },
                )
                .await?;
            }
            ControlMessage::BatchComplete { .. } => break,
            ControlMessage::Cancel { .. } => {
                store.set_state(&transfer_id, "cancelled")?;
                return Err(CoreError::Cancelled);
            }
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected FileStart/BatchComplete, got {other:?}"
                )));
            }
        }
    }

    store.set_state(&transfer_id, "completed")?;
    reporter.emit(TransferState::Completed, "", true);

    Ok(BatchSummary {
        transfer_id,
        files_completed,
        files_skipped,
        dirs_created: dirs_created.max(total_dirs),
        bytes_total: total_bytes,
        chunks_transferred,
        chunks_resumed,
        skipped_symlinks: 0,
    })
}

// --- Single-file v0 functions preserved for Phase 2 compatibility ---

/// Send a single file over an established QUIC connection with bounded streaming,
/// per-chunk BLAKE3, resume negotiation, and final full-file BLAKE3 verification.
pub async fn send_file_quic(
    conn: &quinn::Connection,
    transfer_id: &str,
    src_path: &Path,
    sender_name: &str,
    chunk_size: usize,
) -> Result<TransferSummary> {
    let meta = fs::metadata(src_path).await?;
    if !meta.is_file() {
        return Err(CoreError::InvalidPath("source is not a regular file".into()));
    }
    let file_size = meta.len();
    let src_mtime_ns = mtime_ns_of(&meta);
    let file_name = src_path
        .file_name()
        .ok_or_else(|| CoreError::InvalidPath("missing file name".into()))?;
    let rel_path = relative_components(Path::new(file_name))?;
    let chunk_u32 = u32::try_from(chunk_size)
        .map_err(|_| CoreError::Protocol("chunk size overflows u32".into()))?;

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| CoreError::Transport(format!("open_bi failed: {e}")))?;

    write_frame(
        &mut send,
        &ControlMessage::Offer {
            transfer_id: transfer_id.to_owned(),
            rel_path,
            file_size,
            chunk_size: chunk_u32,
            src_mtime_ns,
            sender_name: sender_name.to_owned(),
        },
    )
    .await?;

    let verified_set: HashSet<u64> = match read_frame_with_limit(&mut recv, crate::MAX_FRAME_PAYLOAD_LEN).await? {
        ControlMessage::Accept {
            verified_chunks, ..
        } => verified_chunks.into_iter().collect(),
        ControlMessage::Decline { reason, .. } => {
            return Err(CoreError::Protocol(format!("transfer declined: {reason}")));
        }
        other => {
            return Err(CoreError::Protocol(format!(
                "expected Accept/Decline, got {other:?}"
            )));
        }
    };

    let mut file = File::open(src_path).await?;
    let mut buf = vec![0u8; chunk_size];
    let mut file_hasher = blake3::Hasher::new();
    let mut chunk_index: u64 = 0;
    let mut offset: u64 = 0;
    let mut sent_chunks: u64 = 0;
    let mut skipped_chunks: u64 = 0;

    while offset < file_size {
        let to_read = usize::try_from(file_size - offset)
            .unwrap_or(chunk_size)
            .min(chunk_size);
        file.read_exact(&mut buf[..to_read]).await?;
        let slice = &buf[..to_read];
        file_hasher.update(slice);

        if verified_set.contains(&chunk_index) {
            skipped_chunks += 1;
        } else {
            let chunk_blake3 = *blake3::hash(slice).as_bytes();
            let len_u32 = u32::try_from(to_read)
                .map_err(|_| CoreError::Protocol("chunk length overflows u32".into()))?;
            write_frame(
                &mut send,
                &ControlMessage::ChunkHeader {
                    transfer_id: transfer_id.to_owned(),
                    chunk_index,
                    offset,
                    length: len_u32,
                    chunk_blake3,
                },
            )
            .await?;
            send.write_all(slice)
                .await
                .map_err(|e| CoreError::Transport(format!("stream write failed: {e}")))?;
            send.flush()
                .await
                .map_err(|e| CoreError::Transport(format!("stream flush failed: {e}")))?;

            match read_frame_with_limit(&mut recv, crate::MAX_FRAME_PAYLOAD_LEN).await? {
                ControlMessage::ChunkAck { ok: true, .. } => {}
                ControlMessage::ChunkAck { ok: false, .. } => {
                    return Err(CoreError::IntegrityMismatch(format!(
                        "peer rejected chunk {chunk_index}"
                    )));
                }
                other => {
                    return Err(CoreError::Protocol(format!(
                        "expected ChunkAck, got {other:?}"
                    )));
                }
            }
            sent_chunks += 1;
        }

        offset += to_read as u64;
        chunk_index += 1;
    }

    let post_meta = fs::metadata(src_path).await?;
    if post_meta.len() != file_size || mtime_ns_of(&post_meta) != src_mtime_ns {
        return Err(CoreError::SourceChanged(src_path.display().to_string()));
    }

    let file_blake3 = *file_hasher.finalize().as_bytes();
    write_frame(
        &mut send,
        &ControlMessage::Finalize {
            transfer_id: transfer_id.to_owned(),
            file_blake3,
        },
    )
    .await?;

    match read_frame_with_limit(&mut recv, crate::MAX_FRAME_PAYLOAD_LEN).await? {
        ControlMessage::FinalizeAck { ok: true, .. } => {}
        ControlMessage::FinalizeAck {
            ok: false, message, ..
        } => {
            return Err(CoreError::IntegrityMismatch(message));
        }
        other => {
            return Err(CoreError::Protocol(format!(
                "expected FinalizeAck, got {other:?}"
            )));
        }
    }

    let _ = send.finish();

    Ok(TransferSummary {
        transfer_id: transfer_id.to_owned(),
        bytes_total: file_size,
        chunks_sent_or_written: sent_chunks,
        chunks_skipped_resume: skipped_chunks,
        blake3_hex: crate::identity::to_hex(&file_blake3),
    })
}

/// Receive a single file over an accepted QUIC stream with SQLite checkpoints,
/// `.part` staging, per-chunk & full-file BLAKE3 verification, and atomic rename.
pub async fn recv_file_quic(
    conn: &quinn::Connection,
    dest_dir: &Path,
    store: &TransferStore,
    allow_overwrite: bool,
) -> Result<TransferSummary> {
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| CoreError::Transport(format!("accept_bi failed: {e}")))?;

    let (transfer_id, rel_path, file_size, chunk_size, src_mtime_ns) =
        match read_frame_with_limit(&mut recv, crate::MAX_FRAME_PAYLOAD_LEN).await? {
            ControlMessage::Offer {
                transfer_id,
                rel_path,
                file_size,
                chunk_size,
                src_mtime_ns,
                ..
            } => (transfer_id, rel_path, file_size, chunk_size, src_mtime_ns),
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected Offer, got {other:?}"
                )));
            }
        };

    let final_path = safe_join(dest_dir, &rel_path)?;
    if final_path.exists() && !allow_overwrite {
        write_frame(
            &mut send,
            &ControlMessage::Decline {
                transfer_id: transfer_id.clone(),
                reason: "destination file already exists".into(),
            },
        )
        .await?;
        return Err(CoreError::Conflict(final_path.display().to_string()));
    }
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    let part_path = part_path_for(&final_path);

    if let Some(prev_mtime) = store.existing_src_mtime(&transfer_id)?
        && prev_mtime != src_mtime_ns
    {
        store.clear_chunks(&transfer_id)?;
    }

    store.upsert_transfer(
        &transfer_id,
        &rel_path.join("/"),
        file_size,
        chunk_size,
        src_mtime_ns,
        &part_path.to_string_lossy(),
        &final_path.to_string_lossy(),
        "transferring",
    )?;

    let mut part_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&part_path)
        .await?;
    let current_part_len = part_file.metadata().await?.len();

    let mut verified_chunks = Vec::new();
    for (idx, off, len, expected_hash) in store.list_verified_chunks(&transfer_id)? {
        let end = off.saturating_add(u64::from(len));
        if end <= current_part_len {
            let mut verify_buf = vec![0u8; len as usize];
            part_file.seek(SeekFrom::Start(off)).await?;
            if part_file.read_exact(&mut verify_buf).await.is_ok()
                && *blake3::hash(&verify_buf).as_bytes() == expected_hash
            {
                verified_chunks.push(idx);
            }
        }
    }
    let resumed_count = verified_chunks.len() as u64;

    write_frame(
        &mut send,
        &ControlMessage::Accept {
            transfer_id: transfer_id.clone(),
            verified_chunks,
        },
    )
    .await?;

    let mut written_chunks: u64 = 0;
    let file_blake3 = loop {
        match read_frame_with_limit(&mut recv, crate::MAX_FRAME_PAYLOAD_LEN).await? {
            ControlMessage::ChunkHeader {
                chunk_index,
                offset,
                length,
                chunk_blake3,
                ..
            } => {
                let mut buf = vec![0u8; length as usize];
                recv.read_exact(&mut buf)
                    .await
                    .map_err(|e| CoreError::Transport(format!("stream read failed: {e}")))?;
                let actual = *blake3::hash(&buf).as_bytes();
                let ok = actual == chunk_blake3;
                if ok {
                    part_file.seek(SeekFrom::Start(offset)).await?;
                    part_file.write_all(&buf).await?;
                    part_file.flush().await?;
                    store.record_verified_chunk(
                        &transfer_id,
                        chunk_index,
                        offset,
                        length,
                        &chunk_blake3,
                    )?;
                    written_chunks += 1;
                }
                write_frame(
                    &mut send,
                    &ControlMessage::ChunkAck {
                        transfer_id: transfer_id.clone(),
                        chunk_index,
                        ok,
                    },
                )
                .await?;
                if !ok {
                    return Err(CoreError::IntegrityMismatch(format!(
                        "chunk {chunk_index} BLAKE3 mismatch"
                    )));
                }
            }
            ControlMessage::Finalize { file_blake3, .. } => break file_blake3,
            other => {
                return Err(CoreError::Protocol(format!(
                    "expected ChunkHeader or Finalize, got {other:?}"
                )));
            }
        }
    };

    part_file.sync_all().await?;
    drop(part_file);

    let actual_full = hash_file_blake3(&part_path).await?;
    if actual_full != file_blake3 {
        store.set_state(&transfer_id, "failed")?;
        write_frame(
            &mut send,
            &ControlMessage::FinalizeAck {
                transfer_id: transfer_id.clone(),
                ok: false,
                message: "full-file BLAKE3 verification failed".into(),
            },
        )
        .await?;
        return Err(CoreError::IntegrityMismatch(
            "full-file BLAKE3 verification failed".into(),
        ));
    }

    fs::rename(&part_path, &final_path).await?;
    store.set_state(&transfer_id, "completed")?;

    write_frame(
        &mut send,
        &ControlMessage::FinalizeAck {
            transfer_id: transfer_id.clone(),
            ok: true,
            message: "ok".into(),
        },
    )
    .await?;
    let _ = send.finish();

    Ok(TransferSummary {
        transfer_id,
        bytes_total: file_size,
        chunks_sent_or_written: written_chunks,
        chunks_skipped_resume: resumed_count,
        blake3_hex: crate::identity::to_hex(&actual_full),
    })
}
