use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::manifest::ManifestEntry;
use crate::{CoreError, MAX_FRAME_PAYLOAD_LEN, Result};

pub const FRAME_MAGIC: [u8; 2] = *b"LX";
pub const FRAME_VERSION: u8 = 1;
pub const FRAME_HEADER_LEN: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMessage {
    // --- Single-file v0 messages (Phase 2 compatibility) ---
    Offer {
        transfer_id: String,
        rel_path: Vec<String>,
        file_size: u64,
        chunk_size: u32,
        src_mtime_ns: i64,
        sender_name: String,
    },
    Accept {
        transfer_id: String,
        verified_chunks: Vec<u64>,
    },
    Decline {
        transfer_id: String,
        reason: String,
    },
    ChunkHeader {
        transfer_id: String,
        chunk_index: u64,
        offset: u64,
        length: u32,
        chunk_blake3: [u8; 32],
    },
    ChunkAck {
        transfer_id: String,
        chunk_index: u64,
        ok: bool,
    },
    Finalize {
        transfer_id: String,
        file_blake3: [u8; 32],
    },
    FinalizeAck {
        transfer_id: String,
        ok: bool,
        message: String,
    },

    // --- Paginated multi-file / folder batch protocol (Phase 3) ---
    BatchOffer {
        transfer_id: String,
        sender_name: String,
        total_entries: u64,
        total_files: u64,
        total_dirs: u64,
        total_bytes: u64,
        chunk_size: u32,
    },
    ManifestPage {
        transfer_id: String,
        page_index: u64,
        entries: Vec<ManifestEntry>,
    },
    ManifestComplete {
        transfer_id: String,
        page_count: u64,
    },
    BatchAccept {
        transfer_id: String,
    },
    FileStart {
        transfer_id: String,
        entry_id: u64,
        rel_path: Vec<String>,
        file_size: u64,
        src_mtime_ns: i64,
    },
    FileResume {
        transfer_id: String,
        entry_id: u64,
        skip_file: bool,
        verified_chunks: Vec<u64>,
    },
    FileFinalize {
        transfer_id: String,
        entry_id: u64,
        file_blake3: [u8; 32],
    },
    FileFinalizeAck {
        transfer_id: String,
        entry_id: u64,
        ok: bool,
        message: String,
    },
    BatchComplete {
        transfer_id: String,
        files_completed: u64,
        dirs_created: u64,
        files_skipped: u64,
    },
    Cancel {
        transfer_id: String,
        reason: String,
    },
    Pause {
        transfer_id: String,
    },
    Resume {
        transfer_id: String,
    },

    // --- Live encrypted pairing handshake (Phase 4) ---
    PairRequest {
        device_id: String,
        device_name: String,
        os_type: String,
        cert_der: Vec<u8>,
        token_hex: String,
    },
    PairResult {
        accepted: bool,
        device_id: String,
        device_name: String,
        os_type: String,
        cert_der: Vec<u8>,
        reason: String,
    },
}

fn msg_type_tag(msg: &ControlMessage) -> u8 {
    match msg {
        ControlMessage::Offer { .. } => 1,
        ControlMessage::Accept { .. } => 2,
        ControlMessage::Decline { .. } => 3,
        ControlMessage::ChunkHeader { .. } => 4,
        ControlMessage::ChunkAck { .. } => 5,
        ControlMessage::Finalize { .. } => 6,
        ControlMessage::FinalizeAck { .. } => 7,
        ControlMessage::BatchOffer { .. } => 10,
        ControlMessage::ManifestPage { .. } => 11,
        ControlMessage::ManifestComplete { .. } => 12,
        ControlMessage::BatchAccept { .. } => 13,
        ControlMessage::FileStart { .. } => 14,
        ControlMessage::FileResume { .. } => 15,
        ControlMessage::FileFinalize { .. } => 16,
        ControlMessage::FileFinalizeAck { .. } => 17,
        ControlMessage::BatchComplete { .. } => 18,
        ControlMessage::Cancel { .. } => 19,
        ControlMessage::PairRequest { .. } => 20,
        ControlMessage::PairResult { .. } => 21,
        ControlMessage::Pause { .. } => 22,
        ControlMessage::Resume { .. } => 23,
    }
}

pub fn encode_frame(msg: &ControlMessage) -> Result<Vec<u8>> {
    encode_frame_with_limit(msg, MAX_FRAME_PAYLOAD_LEN)
}

pub fn encode_frame_with_limit(msg: &ControlMessage, max_len: usize) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > max_len {
        return Err(CoreError::LimitExceeded(format!(
            "outgoing frame payload {} exceeds max {max_len}",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| CoreError::Protocol("payload length overflows u32".into()))?;
    let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    buf.extend_from_slice(&FRAME_MAGIC);
    buf.push(FRAME_VERSION);
    buf.push(msg_type_tag(msg));
    buf.extend_from_slice(&len_u32.to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, msg: &ControlMessage) -> Result<()> {
    let bytes = encode_frame(msg)?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ControlMessage> {
    read_frame_with_limit(reader, MAX_FRAME_PAYLOAD_LEN).await
}

pub async fn read_frame_with_limit<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_len: usize,
) -> Result<ControlMessage> {
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr).await?;
    if hdr[0..2] != FRAME_MAGIC {
        return Err(CoreError::Protocol("invalid frame magic".into()));
    }
    if hdr[2] != FRAME_VERSION {
        return Err(CoreError::Protocol(format!(
            "unsupported frame version {}",
            hdr[2]
        )));
    }
    let payload_len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if payload_len > max_len {
        return Err(CoreError::LimitExceeded(format!(
            "incoming frame payload {payload_len} exceeds max {max_len}"
        )));
    }
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;
    let msg: ControlMessage = serde_json::from_slice(&payload)?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrips_control_frame() {
        let msg = ControlMessage::Finalize {
            transfer_id: "tx-1".into(),
            file_blake3: [7u8; 32],
        };
        let encoded = encode_frame(&msg).unwrap();
        let mut cursor = std::io::Cursor::new(encoded);
        let decoded = read_frame(&mut cursor).await.unwrap();
        match decoded {
            ControlMessage::Finalize {
                transfer_id,
                file_blake3,
            } => {
                assert_eq!(transfer_id, "tx-1");
                assert_eq!(file_blake3, [7u8; 32]);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[tokio::test]
    async fn rejects_oversized_frame_header() {
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&FRAME_MAGIC);
        hdr.push(FRAME_VERSION);
        hdr.push(1);
        hdr.extend_from_slice(&((MAX_FRAME_PAYLOAD_LEN as u32) + 1).to_be_bytes());
        let mut cursor = std::io::Cursor::new(hdr);
        assert!(read_frame(&mut cursor).await.is_err());
    }
}
