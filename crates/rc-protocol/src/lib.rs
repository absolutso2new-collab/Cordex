#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// ALPN protocol identifier for Cordex over Iroh QUIC.
pub const CORDEX_ALPN: &[u8] = b"cordex/v1";

/// Maximum control frame size (24 MiB) to allow inline photos, voice notes, and files.
pub const MAX_CONTROL_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// Maximum base64-encoded attachment payload size (22 MiB).
pub const MAX_ATTACHMENT_B64_BYTES: usize = 22 * 1024 * 1024;

/// Maximum encrypted video frame size (4 MiB).
pub const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum chat text length in Unicode scalar values.
pub const MAX_CHAT_LEN: usize = 4096;

/// Maximum nickname length in Unicode scalar values.
pub const MAX_NICK_LEN: usize = 32;

/// Maximum file chunk size (256 KiB).
pub const FILE_CHUNK_SIZE: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame too large: {0} bytes")]
    FrameTooLarge(usize),
    #[error("invalid packet magic or tag")]
    InvalidPacket,
    #[error("serialization failed: {0}")]
    Codec(#[from] bincode::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: String,
    pub nickname: String,
    pub in_voice: bool,
    pub muted: bool,
    pub deafened: bool,
    pub speaking: bool,
    pub streaming: bool,
    pub priority: u8, // 0 = normal, 1 = IGL / priority speaker
    pub rtt_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamMeta {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub has_audio: bool,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Voice,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatAttachment {
    pub kind: AttachmentKind,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub data_b64: String,
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub sender_id: String,
    pub sender_nick: String,
    pub target_peer_id: Option<String>,
    pub text: String,
    pub reply_to: Option<u64>,
    pub attachment: Option<ChatAttachment>,
    pub timestamp_ms: u64,
}

/// Reliable control-plane messages sent over QUIC bi-directional streams.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    /// Client -> Host handshake.
    Hello {
        nickname: String,
        room_secret_hash: [u8; 32],
    },
    /// Host -> Client handshake ack with full room snapshot.
    Welcome {
        room_name: String,
        your_peer_id: String,
        peers: Vec<PeerInfo>,
        recent_messages: Vec<ChatMessage>,
    },
    /// Host -> Client rejection (wrong room secret, room full, etc.).
    Reject { reason: String },
    /// Broadcast peer state update (mute/deafen/speaking/streaming/priority).
    PeerUpdate(PeerInfo),
    /// Peer joined / left notifications.
    PeerJoined(PeerInfo),
    PeerLeft { peer_id: String },
    /// Chat messages (text + optional image/voice/file attachment, public or DM).
    ChatSend {
        text: String,
        target_peer_id: Option<String>,
        reply_to: Option<u64>,
        attachment: Option<ChatAttachment>,
    },
    ChatBroadcast(ChatMessage),
    /// Screen share lifecycle (Watch-on-Demand).
    StreamAnnounce {
        peer_id: String,
        meta: Option<StreamMeta>, // None = stopped streaming
    },
    /// Viewer requests to subscribe / unsubscribe from a streamer (Watch-on-Demand).
    StreamSubscribe {
        streamer_id: String,
        watch: bool,
    },
    /// Streamer receives live viewer count to gate GPU encoder.
    StreamViewerCount { count: u32 },
    /// Ping / Pong for RTT measurement.
    Ping { nonce: u64, sent_ms: u64 },
    Pong { nonce: u64, sent_ms: u64 },
    /// File offer metadata (actual bytes flow on dedicated QUIC stream).
    FileOffer {
        transfer_id: u64,
        sender_id: String,
        sender_nick: String,
        file_name: String,
        file_size: u64,
        sha256: [u8; 32],
    },
}

/// Datagram kind byte prefix for zero-allocation dispatch.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatagramKind {
    VoiceOpus = 1,
    ScreenAudioOpus = 2,
    VideoChunk = 3,
}

impl TryFrom<u8> for DatagramKind {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::VoiceOpus),
            2 => Ok(Self::ScreenAudioOpus),
            3 => Ok(Self::VideoChunk),
            _ => Err(ProtocolError::InvalidPacket),
        }
    }
}

/// Compact header for voice datagrams (14 bytes overhead).
#[derive(Debug, Clone, Copy)]
pub struct VoicePacketHeader {
    pub kind: DatagramKind,
    pub sender_short: u32,
    pub seq: u32,
    pub timestamp_samples: u32,
    pub flags: u8, // bit 0: priority speaker, bit 1: dtx/silence
}

impl VoicePacketHeader {
    pub const SIZE: usize = 14;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind as u8);
        out.extend_from_slice(&self.sender_short.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.timestamp_samples.to_le_bytes());
        out.push(self.flags);
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if buf.len() < Self::SIZE {
            return Err(ProtocolError::InvalidPacket);
        }
        let kind = DatagramKind::try_from(buf[0])?;
        let sender_short = u32::from_le_bytes(buf[1..5].try_into().unwrap());
        let seq = u32::from_le_bytes(buf[5..9].try_into().unwrap());
        let timestamp_samples = u32::from_le_bytes(buf[9..13].try_into().unwrap());
        let flags = buf[13];
        Ok((
            Self {
                kind,
                sender_short,
                seq,
                timestamp_samples,
                flags,
            },
            &buf[Self::SIZE..],
        ))
    }
}

/// Video frame header sent over unidirectional QUIC stream per keyframe/frame
/// or fragmented datagrams.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VideoFrameHeader {
    pub streamer_short: u32,
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub payload_len: u32,
}

pub fn encode_control(msg: &ControlMsg) -> Result<Vec<u8>, ProtocolError> {
    let payload = bincode::serialize(msg)?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_control(payload: &[u8]) -> Result<ControlMsg, ProtocolError> {
    use bincode::Options;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    Ok(bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
        .with_limit(MAX_CONTROL_FRAME_BYTES as u64)
        .deserialize(payload)?)
}

/// Short deterministic 32-bit peer tag for compact media headers.
pub fn short_peer_id(peer_id: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for b in peer_id.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_control_and_voice() {
        let msg = ControlMsg::ChatSend {
            text: "привет cordex".into(),
            target_peer_id: None,
            reply_to: Some(42),
            attachment: None,
        };
        let encoded = encode_control(&msg).unwrap();
        let len = u32::from_le_bytes(encoded[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, encoded.len() - 4);
        let decoded = decode_control(&encoded[4..]).unwrap();
        match decoded {
            ControlMsg::ChatSend { text, reply_to, .. } => {
                assert_eq!(text, "привет cordex");
                assert_eq!(reply_to, Some(42));
            }
            _ => panic!("wrong variant"),
        }

        let hdr = VoicePacketHeader {
            kind: DatagramKind::VoiceOpus,
            sender_short: short_peer_id("peer-1"),
            seq: 99,
            timestamp_samples: 48000,
            flags: 1,
        };
        let mut buf = Vec::new();
        hdr.encode(&mut buf);
        buf.extend_from_slice(&[1, 2, 3, 4]);
        let (dec_hdr, payload) = VoicePacketHeader::decode(&buf).unwrap();
        assert_eq!(dec_hdr.seq, 99);
        assert_eq!(payload, &[1, 2, 3, 4]);
    }
}
