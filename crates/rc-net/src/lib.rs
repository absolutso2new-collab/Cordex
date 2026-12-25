#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bytes::Bytes;
use iroh::{Endpoint, EndpointAddr};
use rc_crypto::{ct_eq_32, RoomKey};
use rc_protocol::{
    decode_control, encode_control, ChatAttachment, ChatMessage, ControlMsg, PeerInfo, StreamMeta,
    VideoFrameHeader, CORDEX_ALPN, MAX_ATTACHMENT_B64_BYTES, MAX_CHAT_LEN, MAX_CONTROL_FRAME_BYTES,
    MAX_NICK_LEN, MAX_VIDEO_FRAME_BYTES,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, RwLock};
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

/// Compact invite ticket encoded as `CDX-<base64url>` so friends can
/// paste a single string and connect via P2P QUIC without any server setup.
#[derive(Clone, Serialize, Deserialize)]
pub struct RoomTicket {
    pub room_name: String,
    pub host_addr: EndpointAddr,
    pub room_key_b64: String,
}

impl std::fmt::Debug for RoomTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomTicket")
            .field("room_name", &self.room_name)
            .field("host_addr", &self.host_addr)
            .field("room_key_b64", &"<redacted>")
            .finish()
    }
}

impl Drop for RoomTicket {
    fn drop(&mut self) {
        self.room_key_b64.zeroize();
    }
}

impl RoomTicket {
    pub fn encode(&self) -> Result<String> {
        let json = Zeroizing::new(serde_json::to_vec(self)?);
        Ok(format!("CDX-{}", URL_SAFE_NO_PAD.encode(&*json)))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let trimmed = code.trim();
        if trimmed.len() > 8192 {
            return Err(anyhow!("Код комнаты слишком длинный"));
        }
        let body = trimmed
            .strip_prefix("CDX-")
            .ok_or_else(|| anyhow!("Неверный формат кода комнаты (ожидается CDX-...)"))?;
        let raw = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(body)
                .context("Не удалось декодировать код комнаты")?,
        );
        let mut ticket: Self = serde_json::from_slice(&raw).context("Повреждённый код комнаты")?;
        ticket.room_name = ticket.room_name.trim().chars().take(64).collect();
        if ticket.room_name.is_empty() {
            ticket.room_name = "Room".into();
        }
        let _ = RoomKey::from_base64(&ticket.room_key_b64)
            .map_err(|_| anyhow!("Некорректный ключ комнаты"))?;
        Ok(ticket)
    }
}

/// High-level events emitted to the UI / audio / video engines.
#[derive(Clone)]
pub enum NetEvent {
    Connected {
        room_name: String,
        my_peer_id: String,
        invite_code: String,
        is_host: bool,
        peers: Vec<PeerInfo>,
        messages: Vec<ChatMessage>,
    },
    PeerJoined(PeerInfo),
    PeerUpdated(PeerInfo),
    PeerLeft { peer_id: String },
    ChatMessage(ChatMessage),
    StreamAnnounced {
        peer_id: String,
        meta: Option<StreamMeta>,
    },
    ViewerCountChanged { count: u32 },
    VoiceDatagram {
        sender_id: String,
        payload: Bytes,
    },
    VideoFrame {
        sender_id: String,
        header: VideoFrameHeader,
        data: Bytes,
    },
    Disconnected { reason: String },
}

impl std::fmt::Debug for NetEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connected {
                room_name,
                my_peer_id,
                is_host,
                peers,
                messages,
                ..
            } => f
                .debug_struct("Connected")
                .field("room_name", room_name)
                .field("my_peer_id", my_peer_id)
                .field("invite_code", &"<redacted>")
                .field("is_host", is_host)
                .field("peers_len", &peers.len())
                .field("messages_len", &messages.len())
                .finish(),
            Self::PeerJoined(p) => f.debug_tuple("PeerJoined").field(&p.peer_id).finish(),
            Self::PeerUpdated(p) => f.debug_tuple("PeerUpdated").field(&p.peer_id).finish(),
            Self::PeerLeft { peer_id } => f.debug_struct("PeerLeft").field("peer_id", peer_id).finish(),
            Self::ChatMessage(m) => f.debug_tuple("ChatMessage").field(&m.id).finish(),
            Self::StreamAnnounced { peer_id, meta } => f
                .debug_struct("StreamAnnounced")
                .field("peer_id", peer_id)
                .field("active", &meta.is_some())
                .finish(),
            Self::ViewerCountChanged { count } => {
                f.debug_struct("ViewerCountChanged").field("count", count).finish()
            }
            Self::VoiceDatagram { sender_id, payload } => f
                .debug_struct("VoiceDatagram")
                .field("sender_id", sender_id)
                .field("len", &payload.len())
                .finish(),
            Self::VideoFrame { sender_id, header, .. } => f
                .debug_struct("VideoFrame")
                .field("sender_id", sender_id)
                .field("frame_id", &header.frame_id)
                .finish(),
            Self::Disconnected { reason } => {
                f.debug_struct("Disconnected").field("reason", reason).finish()
            }
        }
    }
}

/// Commands sent from UI/audio/video to the active P2P session.
#[derive(Debug)]
pub enum NetCommand {
    SendChat {
        text: String,
        target_peer_id: Option<String>,
        reply_to: Option<u64>,
        attachment: Option<ChatAttachment>,
    },
    UpdateSelfState {
        in_voice: bool,
        muted: bool,
        deafened: bool,
        speaking: bool,
        streaming: bool,
        priority: u8,
    },
    AnnounceStream(Option<StreamMeta>),
    SubscribeStream { streamer_id: String, watch: bool },
    SendVoiceDatagram(Bytes),
    SendVideoFrame {
        header: VideoFrameHeader,
        data: Bytes,
    },
    Disconnect,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize_nick(nick: &str) -> String {
    let trimmed = nick.trim();
    let s = if trimmed.is_empty() { "Guest" } else { trimmed };
    s.chars().take(MAX_NICK_LEN).collect()
}

const MAX_PEERS: usize = 32;
const MAX_HELLO_BYTES: usize = 4096;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_VIDEO_QUEUE_BYTES: usize = 8 * 1024 * 1024;
const AAD_CONTROL: &[u8] = b"cordex:ctrl:v1";
const AAD_VOICE: &[u8] = b"cordex:voice:v1";
const AAD_VIDEO: &[u8] = b"cordex:video:v1";

fn validate_attachment(att: &Option<ChatAttachment>) -> bool {
    match att {
        None => true,
        Some(a) => {
            a.name.len() <= 255
                && a.mime.len() <= 128
                && a.data_b64.len() <= MAX_ATTACHMENT_B64_BYTES
        }
    }
}

fn msg_approx_bytes(m: &ChatMessage) -> usize {
    m.text.len()
        + m.attachment
            .as_ref()
            .map(|a| a.name.len() + a.mime.len() + a.data_b64.len())
            .unwrap_or(0)
}

fn prune_history_attachments(messages: &mut Vec<ChatMessage>) {
    while messages.len() > 200 {
        messages.remove(0);
    }
    let mut total: usize = messages.iter().map(msg_approx_bytes).sum();
    for m in messages.iter_mut() {
        if total <= MAX_HISTORY_BYTES {
            break;
        }
        if let Some(att) = m.attachment.take() {
            total = total.saturating_sub(att.name.len() + att.mime.len() + att.data_b64.len());
        }
    }
    while total > MAX_HISTORY_BYTES && !messages.is_empty() {
        let removed = messages.remove(0);
        total = total.saturating_sub(msg_approx_bytes(&removed));
    }
}

async fn write_frame<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    key: &RoomKey,
    msg: &ControlMsg,
) -> Result<()> {
    let plain = encode_control(msg)?;
    let sealed = key.seal_aad(AAD_CONTROL, &plain).map_err(|e| anyhow!("{e}"))?;
    let len = sealed.len() as u32;
    w.write_all(&len.to_le_bytes()).await?;
    w.write_all(&sealed).await?;
    Ok(())
}

async fn read_frame_limited<R: AsyncReadExt + Unpin>(
    r: &mut R,
    key: &RoomKey,
    max_len: usize,
) -> Result<ControlMsg> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > max_len {
        return Err(anyhow!("Invalid encrypted frame size: {len}"));
    }
    let mut sealed = Vec::with_capacity(len.min(64 * 1024));
    r.take(len as u64).read_to_end(&mut sealed).await?;
    if sealed.len() != len {
        return Err(anyhow!("Unexpected EOF in encrypted frame"));
    }
    let plain = key.open_aad(AAD_CONTROL, &sealed).map_err(|e| anyhow!("{e}"))?;
    if plain.len() < 4 {
        return Err(anyhow!("Truncated control frame"));
    }
    let inner_len = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
    if inner_len != plain.len() - 4 {
        return Err(anyhow!("Control frame length mismatch"));
    }
    Ok(decode_control(&plain[4..])?)
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R, key: &RoomKey) -> Result<ControlMsg> {
    read_frame_limited(r, key, MAX_CONTROL_FRAME_BYTES + 64).await
}

fn decode_video_header(buf: &[u8]) -> Result<VideoFrameHeader> {
    use bincode::Options;
    Ok(bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
        .with_limit(1024)
        .deserialize(buf)?)
}

/// Active room handle returned to the caller.
pub struct RoomHandle {
    pub cmd_tx: mpsc::Sender<NetCommand>,
    pub event_rx: broadcast::Receiver<NetEvent>,
    pub invite_code: String,
    pub my_peer_id: String,
    pub is_host: bool,
}

/// Backpressure-aware video frame queue:
/// - Never drops keyframes (flushes stale queued GOP if behind so viewers always recover).
/// - Drops trailing delta frames when congested and waits for next keyframe to avoid corrupt H.264 refs.
#[derive(Clone)]
struct VideoQueue {
    inner: Arc<std::sync::Mutex<VideoQueueInner>>,
    notify: Arc<tokio::sync::Notify>,
}

struct VideoQueueInner {
    frames: std::collections::VecDeque<(bool, Bytes)>,
    queued_bytes: usize,
    drop_until_key: bool,
    closed: bool,
}

impl VideoQueue {
    fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(VideoQueueInner {
                frames: std::collections::VecDeque::with_capacity(16),
                queued_bytes: 0,
                drop_until_key: false,
                closed: false,
            })),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn push(&self, is_keyframe: bool, frame: Bytes) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed {
                return;
            }
            if is_keyframe {
                // Always flush stale backlog on keyframe so viewers jump straight to live
                g.frames.clear();
                g.queued_bytes = frame.len();
                g.drop_until_key = false;
                g.frames.push_back((true, frame));
            } else if g.drop_until_key {
                return;
            } else if g.frames.len() >= 8 || g.queued_bytes + frame.len() > MAX_VIDEO_QUEUE_BYTES {
                g.drop_until_key = true;
                return;
            } else {
                g.queued_bytes += frame.len();
                g.frames.push_back((false, frame));
            }
        }
        self.notify.notify_one();
    }

    /// Push a cached keyframe for instant initial paint while keeping `drop_until_key = true`
    /// so subsequent live delta frames referencing skipped P-frames are ignored until the next real keyframe.
    fn push_cached_keyframe(&self, frame: Bytes) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed {
                return;
            }
            g.frames.clear();
            g.queued_bytes = frame.len();
            g.drop_until_key = true;
            g.frames.push_back((true, frame));
        }
        self.notify.notify_one();
    }

    fn reset_until_keyframe(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.frames.clear();
        g.queued_bytes = 0;
        g.drop_until_key = true;
    }

    fn close(&self) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            g.frames.clear();
            g.queued_bytes = 0;
        }
        self.notify.notify_waiters();
    }

    async fn pop(&self) -> Option<(bool, Bytes)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = g.frames.pop_front() {
                    g.queued_bytes = g.queued_bytes.saturating_sub(item.1.len());
                    return Some(item);
                }
                if g.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

struct ConnectedClient {
    conn_id: u64,
    conn: iroh::endpoint::Connection,
    ctrl_tx: mpsc::Sender<ControlMsg>,
    video_q: VideoQueue,
}

struct HostState {
    room_name: String,
    room_key: RoomKey,
    peers: HashMap<String, PeerInfo>,
    clients: HashMap<String, ConnectedClient>,
    messages: Vec<ChatMessage>,
    next_msg_id: u64,
    next_conn_id: u64,
    /// streamer_id -> set of viewer peer_ids (Watch-on-Demand).
    watchers: HashMap<String, HashSet<String>>,
    streams: HashMap<String, StreamMeta>,
    /// Cached latest sealed keyframe per streamer so newly subscribed viewers start instantly.
    last_keyframes: std::sync::Mutex<HashMap<String, Bytes>>,
}

/// Host a new P2P room using Iroh QUIC.
pub async fn host_room(room_name: String, nickname: String) -> Result<RoomHandle> {
    let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
        .alpns(vec![CORDEX_ALPN.to_vec()])
        .bind()
        .await
        .context("Не удалось поднять P2P QUIC endpoint")?;

    // Wait briefly for relay/address discovery so the ticket contains reachable addrs.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), endpoint.online()).await;

    let my_peer_id = endpoint.id().to_string();
    let host_addr = endpoint.addr();
    let room_key = RoomKey::generate();
    let ticket = RoomTicket {
        room_name: room_name.clone(),
        host_addr,
        room_key_b64: room_key.to_base64(),
    };
    let invite_code = ticket.encode()?;

    let host_peer = PeerInfo {
        peer_id: my_peer_id.clone(),
        nickname: sanitize_nick(&nickname),
        in_voice: false,
        muted: false,
        deafened: false,
        speaking: false,
        streaming: false,
        priority: 0,
        rtt_ms: 0,
    };

    let mut peers_map = HashMap::new();
    peers_map.insert(my_peer_id.clone(), host_peer.clone());

    let state = Arc::new(RwLock::new(HostState {
        room_name: room_name.clone(),
        room_key: room_key.clone(),
        peers: peers_map,
        clients: HashMap::new(),
        messages: Vec::new(),
        next_msg_id: 1,
        next_conn_id: 1,
        watchers: HashMap::new(),
        streams: HashMap::new(),
        last_keyframes: std::sync::Mutex::new(HashMap::new()),
    }));

    let (event_tx, event_rx) = broadcast::channel(512);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NetCommand>(256);

    let _ = event_tx.send(NetEvent::Connected {
        room_name: room_name.clone(),
        my_peer_id: my_peer_id.clone(),
        invite_code: invite_code.clone(),
        is_host: true,
        peers: vec![host_peer],
        messages: vec![],
    });

    // Accept loop for incoming peers (bounded handshake concurrency)
    let accept_state = state.clone();
    let accept_events = event_tx.clone();
    let accept_ep = endpoint.clone();
    let host_id_clone = my_peer_id.clone();
    let handshake_sem = Arc::new(tokio::sync::Semaphore::new(MAX_PEERS));

    tokio::spawn(async move {
        while let Some(incoming) = accept_ep.accept().await {
            let Ok(permit) = handshake_sem.clone().try_acquire_owned() else {
                warn!("Room connection limit reached, dropping incoming peer");
                continue;
            };
            let st = accept_state.clone();
            let ev = accept_events.clone();
            let host_id = host_id_clone.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_incoming_peer(incoming, st, ev, host_id, permit).await {
                    warn!("Peer session ended: {e:#}");
                }
            });
        }
    });

    // Host local command loop
    let cmd_state = state.clone();
    let cmd_events = event_tx.clone();
    let cmd_ep = endpoint.clone();
    let host_id = my_peer_id.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                NetCommand::Disconnect => {
                    let _ = cmd_events.send(NetEvent::Disconnected {
                        reason: "Комната закрыта".into(),
                    });
                    break;
                }
                NetCommand::SendChat {
                    text,
                    target_peer_id,
                    reply_to,
                    attachment,
                } => {
                    if !validate_attachment(&attachment) {
                        continue;
                    }
                    let clean: String = text.trim().chars().take(MAX_CHAT_LEN).collect();
                    if clean.is_empty() && attachment.is_none() {
                        continue;
                    }
                    let mut guard = cmd_state.write().await;
                    if let Some(ref target) = target_peer_id {
                        if target.is_empty() || target == &host_id || !guard.peers.contains_key(target) {
                            continue;
                        }
                    }
                    let nick = guard
                        .peers
                        .get(&host_id)
                        .map(|p| p.nickname.clone())
                        .unwrap_or_else(|| "Host".into());
                    let msg = ChatMessage {
                        id: guard.next_msg_id,
                        sender_id: host_id.clone(),
                        sender_nick: nick,
                        target_peer_id: target_peer_id.clone(),
                        text: clean,
                        reply_to,
                        attachment,
                        timestamp_ms: now_ms(),
                    };
                    guard.next_msg_id += 1;
                    if let Some(ref target) = target_peer_id {
                        if let Some(c) = guard.clients.get(target) {
                            let _ = c.ctrl_tx.try_send(ControlMsg::ChatBroadcast(msg.clone()));
                        }
                    } else {
                        guard.messages.push(msg.clone());
                        prune_history_attachments(&mut guard.messages);
                        for c in guard.clients.values() {
                            let _ = c.ctrl_tx.try_send(ControlMsg::ChatBroadcast(msg.clone()));
                        }
                    }
                    let _ = cmd_events.send(NetEvent::ChatMessage(msg));
                }
                NetCommand::UpdateSelfState {
                    in_voice,
                    muted,
                    deafened,
                    speaking,
                    streaming,
                    priority,
                } => {
                    let mut guard = cmd_state.write().await;
                    if let Some(p) = guard.peers.get_mut(&host_id) {
                        p.in_voice = in_voice;
                        p.muted = muted;
                        p.deafened = deafened;
                        p.speaking = speaking;
                        p.streaming = streaming;
                        p.priority = priority;
                        let updated = p.clone();
                        for c in guard.clients.values() {
                            let _ = c.ctrl_tx.try_send(ControlMsg::PeerUpdate(updated.clone()));
                        }
                        let _ = cmd_events.send(NetEvent::PeerUpdated(updated));
                    }
                }
                NetCommand::AnnounceStream(meta) => {
                    let mut guard = cmd_state.write().await;
                    if let Some(m) = &meta {
                        guard.streams.insert(host_id.clone(), m.clone());
                    } else {
                        guard.streams.remove(&host_id);
                        guard.watchers.remove(&host_id);
                        guard
                            .last_keyframes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&host_id);
                    }
                    for c in guard.clients.values() {
                        let _ = c.ctrl_tx.try_send(ControlMsg::StreamAnnounce {
                            peer_id: host_id.clone(),
                            meta: meta.clone(),
                        });
                    }
                    let _ = cmd_events.send(NetEvent::StreamAnnounced {
                        peer_id: host_id.clone(),
                        meta,
                    });
                }
                NetCommand::SubscribeStream { streamer_id, watch } => {
                    if streamer_id == host_id {
                        continue;
                    }
                    let mut guard = cmd_state.write().await;
                    if !guard.streams.contains_key(&streamer_id) {
                        continue;
                    }
                    let set = guard.watchers.entry(streamer_id.clone()).or_default();
                    let changed = if watch {
                        set.insert(host_id.clone())
                    } else {
                        set.remove(&host_id)
                    };
                    let count = set.len() as u32;
                    if count == 0 {
                        guard.watchers.remove(&streamer_id);
                    }
                    if watch {
                        let cached = guard
                            .last_keyframes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&streamer_id)
                            .cloned();
                        if let Some(raw_kf) = cached {
                            if let Ok(plain) = guard.room_key.open_aad(AAD_VIDEO, &raw_kf) {
                                if plain.len() >= 4 {
                                    let hlen = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
                                    if hlen <= 1024 && hlen <= plain.len() - 4 {
                                        if let Ok(header) = decode_video_header(&plain[4..4 + hlen]) {
                                            if header.payload_len as usize == plain.len() - 4 - hlen {
                                                let data = Bytes::copy_from_slice(&plain[4 + hlen..]);
                                                let _ = cmd_events.send(NetEvent::VideoFrame {
                                                    sender_id: streamer_id.clone(),
                                                    header,
                                                    data,
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if changed {
                        if let Some(streamer) = guard.clients.get(&streamer_id) {
                            let _ = streamer.ctrl_tx.try_send(ControlMsg::StreamViewerCount { count });
                        }
                    }
                }
                NetCommand::SendVoiceDatagram(payload) => {
                    let guard = cmd_state.read().await;
                    if !guard
                        .peers
                        .get(&host_id)
                        .map(|p| p.in_voice && !p.muted)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Ok(sealed) = guard.room_key.seal_aad(AAD_VOICE, &payload) {
                        let bytes = Bytes::from(sealed);
                        for (cid, c) in &guard.clients {
                            if guard
                                .peers
                                .get(cid)
                                .map(|p| p.in_voice && !p.deafened)
                                .unwrap_or(false)
                            {
                                if c.conn.max_datagram_size().map(|m| bytes.len() <= m).unwrap_or(true) {
                                    let _ = c.conn.send_datagram(bytes.clone());
                                }
                            }
                        }
                    }
                }
                NetCommand::SendVideoFrame { header, data } => {
                    let guard = cmd_state.read().await;
                    if !guard.streams.contains_key(&host_id) {
                        continue;
                    }
                    let viewers = guard.watchers.get(&host_id);
                    let has_viewers = viewers.map(|s| !s.is_empty()).unwrap_or(false);
                    if !has_viewers && !header.is_keyframe {
                        continue;
                    }
                    let Ok(hdr_bytes) = bincode::serialize(&header) else {
                        continue;
                    };
                    let mut frame_buf = Vec::with_capacity(4 + hdr_bytes.len() + data.len());
                    frame_buf.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
                    frame_buf.extend_from_slice(&hdr_bytes);
                    frame_buf.extend_from_slice(&data);
                    if let Ok(sealed) = guard.room_key.seal_aad(AAD_VIDEO, &frame_buf) {
                        if sealed.len() > MAX_VIDEO_FRAME_BYTES {
                            continue;
                        }
                        let sealed_bytes = Bytes::from(sealed);
                        if header.is_keyframe {
                            guard
                                .last_keyframes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(host_id.clone(), sealed_bytes.clone());
                        }
                        if let Some(set) = viewers {
                            for vid in set {
                                if let Some(client) = guard.clients.get(vid) {
                                    client.video_q.push(header.is_keyframe, sealed_bytes.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        cmd_ep.close().await;
    });

    info!("Cordex room hosted: {}", room_name);
    Ok(RoomHandle {
        cmd_tx,
        event_rx,
        invite_code,
        my_peer_id,
        is_host: true,
    })
}

async fn handle_incoming_peer(
    incoming: iroh::endpoint::Incoming,
    state: Arc<RwLock<HostState>>,
    event_tx: broadcast::Sender<NetEvent>,
    host_id: String,
    handshake_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let conn = tokio::time::timeout(std::time::Duration::from_secs(5), incoming)
        .await
        .map_err(|_| anyhow!("Handshake timeout"))??;
    let peer_id = conn.remote_id().to_string();
    if peer_id == host_id {
        conn.close(5u32.into(), b"self");
        return Err(anyhow!("Self connection rejected"));
    }
    let (mut send, mut recv) =
        tokio::time::timeout(std::time::Duration::from_secs(5), conn.accept_bi())
            .await
            .map_err(|_| anyhow!("Control stream timeout"))??;

    let room_key = state.read().await.room_key.clone();
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_frame_limited(&mut recv, &room_key, MAX_HELLO_BYTES),
    )
    .await
    .map_err(|_| anyhow!("Hello timeout"))??;
    let (nickname, commitment) = match first {
        ControlMsg::Hello {
            nickname,
            room_secret_hash,
        } => (sanitize_nick(&nickname), room_secret_hash),
        _ => {
            conn.close(1u32.into(), b"bad hello");
            return Err(anyhow!("Expected Hello"));
        }
    };

    if !ct_eq_32(&commitment, &room_key.handshake_commitment()) {
        drop(handshake_permit);
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            write_frame(
                &mut send,
                &room_key,
                &ControlMsg::Reject {
                    reason: "Неверный ключ комнаты".into(),
                },
            ),
        )
        .await;
        let _ = send.finish();
        conn.close(2u32.into(), b"bad key");
        return Err(anyhow!("Bad room key from {peer_id}"));
    }
    // Release handshake permit immediately after auth completes
    drop(handshake_permit);

    let peer_info = PeerInfo {
        peer_id: peer_id.clone(),
        nickname,
        in_voice: false,
        muted: false,
        deafened: false,
        speaking: false,
        streaming: false,
        priority: 0,
        rtt_ms: 0,
    };

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMsg>(256);
    let video_q = VideoQueue::new();

    let (my_conn_id, welcome, was_replaced) = {
        let mut guard = state.write().await;
        if guard.clients.len() >= MAX_PEERS && !guard.clients.contains_key(&peer_id) {
            drop(guard);
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                write_frame(
                    &mut send,
                    &room_key,
                    &ControlMsg::Reject {
                        reason: "Комната переполнена".into(),
                    },
                ),
            )
            .await;
            let _ = send.finish();
            conn.close(3u32.into(), b"full");
            return Err(anyhow!("Room full"));
        }
        let cid = guard.next_conn_id;
        guard.next_conn_id += 1;
        let mut replaced = false;
        if let Some(old) = guard.clients.remove(&peer_id) {
            replaced = true;
            old.conn.close(4u32.into(), b"replaced");
            let had_stream = guard.streams.remove(&peer_id).is_some();
            guard.watchers.remove(&peer_id);
            guard
                .last_keyframes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&peer_id);
            let mut affected_streamers = Vec::new();
            for (sid, set) in guard.watchers.iter_mut() {
                if set.remove(&peer_id) {
                    affected_streamers.push((sid.clone(), set.len() as u32));
                }
            }
            guard.watchers.retain(|_, s| !s.is_empty());
            if had_stream {
                for c in guard.clients.values() {
                    let _ = c.ctrl_tx.try_send(ControlMsg::StreamAnnounce {
                        peer_id: peer_id.clone(),
                        meta: None,
                    });
                }
                let _ = event_tx.send(NetEvent::StreamAnnounced {
                    peer_id: peer_id.clone(),
                    meta: None,
                });
            }
            for (sid, count) in affected_streamers {
                if sid == host_id {
                    let _ = event_tx.send(NetEvent::ViewerCountChanged { count });
                } else if let Some(s) = guard.clients.get(&sid) {
                    let _ = s.ctrl_tx.try_send(ControlMsg::StreamViewerCount { count });
                }
            }
        }
        guard.peers.insert(peer_id.clone(), peer_info.clone());
        for c in guard.clients.values() {
            let _ = c.ctrl_tx.try_send(ControlMsg::PeerJoined(peer_info.clone()));
        }
        // Queue active streams BEFORE releasing guard so StreamAnnounce(None) cannot overtake them
        for (sid, meta) in &guard.streams {
            let _ = ctrl_tx.try_send(ControlMsg::StreamAnnounce {
                peer_id: sid.clone(),
                meta: Some(meta.clone()),
            });
        }
        guard.clients.insert(
            peer_id.clone(),
            ConnectedClient {
                conn_id: cid,
                conn: conn.clone(),
                ctrl_tx: ctrl_tx.clone(),
                video_q: video_q.clone(),
            },
        );
        let w = ControlMsg::Welcome {
            room_name: guard.room_name.clone(),
            your_peer_id: peer_id.clone(),
            peers: guard.peers.values().cloned().collect(),
            recent_messages: guard.messages.clone(),
        };
        (cid, w, replaced)
    };
    if let Err(e) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        write_frame(&mut send, &room_key, &welcome),
    )
    .await
    .map_err(|_| anyhow!("Welcome write timeout"))
    .and_then(|r| r)
    {
        conn.close(0u32.into(), b"welcome failed");
        let mut guard = state.write().await;
        if guard
            .clients
            .get(&peer_id)
            .map(|c| c.conn_id == my_conn_id)
            .unwrap_or(false)
        {
            guard.peers.remove(&peer_id);
            guard.clients.remove(&peer_id);
            for c in guard.clients.values() {
                let _ = c.ctrl_tx.try_send(ControlMsg::PeerLeft {
                    peer_id: peer_id.clone(),
                });
            }
            if was_replaced {
                let _ = event_tx.send(NetEvent::PeerLeft {
                    peer_id: peer_id.clone(),
                });
            }
        }
        return Err(e);
    }
    let _ = event_tx.send(NetEvent::PeerJoined(peer_info));

    // Dedicated ordered video writer stream to this client
    let vw_conn = conn.clone();
    let vw_q = video_q.clone();
    let video_writer_task = tokio::spawn(async move {
        let mut uni: Option<iroh::endpoint::SendStream> = None;
        while let Some((is_key, frame)) = vw_q.pop().await {
            for attempt in 0..2 {
                if uni.is_none() {
                    match vw_conn.open_uni().await {
                        Ok(s) => uni = Some(s),
                        Err(_) => return,
                    }
                }
                if let Some(s) = uni.as_mut() {
                    let len = frame.len() as u32;
                    let res = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        s.write_all(&len.to_le_bytes()).await?;
                        s.write_all(&frame).await
                    })
                    .await;
                    if matches!(res, Ok(Ok(()))) {
                        break;
                    }
                    let _ = s.reset(0u32.into());
                    uni = None;
                    if is_key && attempt == 0 {
                        continue;
                    }
                    vw_q.reset_until_keyframe();
                    break;
                }
            }
        }
    });

    // Writer task for control frames to this peer
    let write_key = room_key.clone();
    let w_conn = conn.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_rx.recv().await {
            let res = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                write_frame(&mut send, &write_key, &msg),
            )
            .await;
            if !matches!(res, Ok(Ok(()))) {
                w_conn.close(0u32.into(), b"ctrl write err");
                break;
            }
        }
    });

    // Datagram forwarder (voice): forward from this peer to host + all other peers
    let dg_conn = conn.clone();
    let dg_state = state.clone();
    let dg_events = event_tx.clone();
    let dg_peer = peer_id.clone();
    let dg_peer_short = rc_protocol::short_peer_id(&peer_id);
    let dg_host_id = host_id.clone();
    let dg_key = room_key.clone();
    let datagram_task = tokio::spawn(async move {
        let mut rl_window = std::time::Instant::now();
        let mut rl_count: u32 = 0;
        while let Ok(raw) = dg_conn.read_datagram().await {
            // Rate-limit voice datagrams (~75 pkt/s) to prevent Opus decode DoS
            let now = std::time::Instant::now();
            if now.duration_since(rl_window) >= std::time::Duration::from_secs(1) {
                rl_window = now;
                rl_count = 0;
            }
            rl_count += 1;
            if rl_count > 75 {
                continue;
            }
            let guard = dg_state.read().await;
            let Some(sender_info) = guard.peers.get(&dg_peer) else {
                continue;
            };
            if !sender_info.in_voice || sender_info.muted {
                continue;
            }
            if let Ok(plain) = dg_key.open_aad(AAD_VOICE, &raw) {
                let Ok((hdr, _)) = rc_protocol::VoicePacketHeader::decode(&plain) else {
                    continue;
                };
                if hdr.sender_short != dg_peer_short {
                    continue;
                }
                // Drop unauthorized priority speaker flag
                if (hdr.flags & 1) != 0 && sender_info.priority == 0 {
                    continue;
                }
                if guard
                    .peers
                    .get(&dg_host_id)
                    .map(|p| p.in_voice && !p.deafened)
                    .unwrap_or(false)
                {
                    let _ = dg_events.send(NetEvent::VoiceDatagram {
                        sender_id: dg_peer.clone(),
                        payload: Bytes::from(plain),
                    });
                }
                for (cid, client) in &guard.clients {
                    if cid != &dg_peer
                        && guard
                            .peers
                            .get(cid)
                            .map(|p| p.in_voice && !p.deafened)
                            .unwrap_or(false)
                    {
                        if client
                            .conn
                            .max_datagram_size()
                            .map(|m| raw.len() <= m)
                            .unwrap_or(true)
                        {
                            let _ = client.conn.send_datagram(raw.clone());
                        }
                    }
                }
            }
        }
    });

    // Ordered video stream reader from this peer (1 persistent uni-stream = strict frame order)
    let vid_conn = conn.clone();
    let vid_state = state.clone();
    let vid_events = event_tx.clone();
    let vid_peer = peer_id.clone();
    let vid_peer_short = rc_protocol::short_peer_id(&peer_id);
    let vid_key = room_key.clone();
    let vid_host_id = host_id.clone();
    let video_task = tokio::spawn(async move {
        let mut rl_window = std::time::Instant::now();
        let mut rl_frames: u32 = 0;
        let mut rl_keyframes: u32 = 0;
        while let Ok(mut uni) = vid_conn.accept_uni().await {
            let mut len_buf = [0u8; 4];
            loop {
                if uni.read_exact(&mut len_buf).await.is_err() {
                    break;
                }
                let len = u32::from_le_bytes(len_buf) as usize;
                if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
                    break;
                }
                let mut raw = Vec::with_capacity(len.min(64 * 1024));
                let read_res = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    (&mut uni).take(len as u64).read_to_end(&mut raw),
                )
                .await;
                if !matches!(read_res, Ok(Ok(_))) || raw.len() != len {
                    break;
                }
                // Rate-limit incoming video frames (<=75 fps) to prevent CPU/IPC flood
                let now = std::time::Instant::now();
                if now.duration_since(rl_window) >= std::time::Duration::from_secs(1) {
                    rl_window = now;
                    rl_frames = 0;
                    rl_keyframes = 0;
                }
                rl_frames += 1;
                if rl_frames > 75 {
                    continue;
                }
                // Do not break uni-stream if StreamAnnounce hasn't arrived yet (QUIC stream ordering)
                let (is_streaming, host_watching, other_viewers): (bool, bool, Vec<VideoQueue>) = {
                    let guard = vid_state.read().await;
                    if !guard.streams.contains_key(&vid_peer) {
                        (false, false, Vec::new())
                    } else if let Some(watchers) = guard.watchers.get(&vid_peer) {
                        let hw = watchers.contains(&vid_host_id);
                        let others = watchers
                            .iter()
                            .filter(|w| *w != &vid_host_id && *w != &vid_peer)
                            .filter_map(|w| guard.clients.get(w).map(|c| c.video_q.clone()))
                            .collect();
                        (true, hw, others)
                    } else {
                        (true, false, Vec::new())
                    }
                };
                if !is_streaming {
                    continue;
                }
                let raw_bytes = Bytes::from(raw);
                if let Ok(plain) = vid_key.open_aad(AAD_VIDEO, &raw_bytes) {
                    if plain.len() >= 4 {
                        let hlen = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
                        if hlen <= 1024 && hlen <= plain.len() - 4 {
                            if let Ok(header) = decode_video_header(&plain[4..4 + hlen]) {
                                if header.streamer_short != vid_peer_short
                                    || header.payload_len as usize != plain.len() - 4 - hlen
                                {
                                    continue;
                                }
                                if header.is_keyframe {
                                    rl_keyframes += 1;
                                    if rl_keyframes > 5 {
                                        continue;
                                    }
                                    let guard = vid_state.read().await;
                                    if guard.streams.contains_key(&vid_peer) {
                                        guard
                                            .last_keyframes
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .insert(vid_peer.clone(), raw_bytes.clone());
                                    }
                                }
                                if !host_watching && other_viewers.is_empty() {
                                    continue;
                                }
                                for q in other_viewers {
                                    q.push(header.is_keyframe, raw_bytes.clone());
                                }
                                if host_watching {
                                    let data = Bytes::copy_from_slice(&plain[4 + hlen..]);
                                    let _ = vid_events.send(NetEvent::VideoFrame {
                                        sender_id: vid_peer.clone(),
                                        header,
                                        data,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    // Control reader loop (with per-peer rate limiting & conn_id verification)
    let mut ctrl_window = std::time::Instant::now();
    let mut ctrl_count: u32 = 0;
    let mut att_last = std::time::Instant::now() - std::time::Duration::from_secs(10);
    while let Ok(msg) = read_frame(&mut recv, &room_key).await {
        let now = std::time::Instant::now();
        if now.duration_since(ctrl_window) >= std::time::Duration::from_secs(1) {
            ctrl_window = now;
            ctrl_count = 0;
        }
        ctrl_count += 1;
        if ctrl_count > 30 {
            continue;
        }
        if !state
            .read()
            .await
            .clients
            .get(&peer_id)
            .map(|c| c.conn_id == my_conn_id)
            .unwrap_or(false)
        {
            break;
        }
        match msg {
            ControlMsg::ChatSend {
                text,
                target_peer_id,
                reply_to,
                attachment,
            } => {
                if attachment.is_some() {
                    if now.duration_since(att_last) < std::time::Duration::from_millis(800) {
                        continue;
                    }
                    att_last = now;
                }
                if !validate_attachment(&attachment) {
                    continue;
                }
                let clean: String = text.trim().chars().take(MAX_CHAT_LEN).collect();
                if clean.is_empty() && attachment.is_none() {
                    continue;
                }
                let mut guard = state.write().await;
                if let Some(ref target) = target_peer_id {
                    if target.is_empty() || target == &peer_id || !guard.peers.contains_key(target) {
                        continue;
                    }
                }
                let nick = guard
                    .peers
                    .get(&peer_id)
                    .map(|p| p.nickname.clone())
                    .unwrap_or_else(|| "Guest".into());
                let chat = ChatMessage {
                    id: guard.next_msg_id,
                    sender_id: peer_id.clone(),
                    sender_nick: nick,
                    target_peer_id: target_peer_id.clone(),
                    text: clean,
                    reply_to,
                    attachment,
                    timestamp_ms: now_ms(),
                };
                guard.next_msg_id += 1;
                if let Some(ref target) = target_peer_id {
                    // Private DM: deliver only to sender and target (never broadcast to room or Welcome history)
                    if let Some(sender_c) = guard.clients.get(&peer_id) {
                        let _ = sender_c.ctrl_tx.try_send(ControlMsg::ChatBroadcast(chat.clone()));
                    }
                    if target == &host_id {
                        let _ = event_tx.send(NetEvent::ChatMessage(chat));
                    } else if target != &peer_id {
                        if let Some(target_c) = guard.clients.get(target) {
                            let _ = target_c.ctrl_tx.try_send(ControlMsg::ChatBroadcast(chat));
                        }
                    }
                } else {
                    guard.messages.push(chat.clone());
                    prune_history_attachments(&mut guard.messages);
                    for c in guard.clients.values() {
                        let _ = c.ctrl_tx.try_send(ControlMsg::ChatBroadcast(chat.clone()));
                    }
                    let _ = event_tx.send(NetEvent::ChatMessage(chat));
                }
            }
            ControlMsg::PeerUpdate(info) => {
                let mut guard = state.write().await;
                let is_streaming = guard.streams.contains_key(&peer_id);
                if let Some(existing) = guard.peers.get_mut(&peer_id) {
                    existing.in_voice = info.in_voice;
                    existing.muted = info.muted;
                    existing.deafened = info.deafened;
                    existing.speaking = info.speaking && info.in_voice && !info.muted;
                    existing.streaming = is_streaming;
                    existing.priority = info.priority.min(1);
                    let updated = existing.clone();
                    for c in guard.clients.values() {
                        let _ = c.ctrl_tx.try_send(ControlMsg::PeerUpdate(updated.clone()));
                    }
                    let _ = event_tx.send(NetEvent::PeerUpdated(updated));
                }
            }
            ControlMsg::StreamAnnounce { meta, .. } => {
                let mut guard = state.write().await;
                if let Some(m) = &meta {
                    guard.streams.insert(peer_id.clone(), m.clone());
                } else {
                    guard.streams.remove(&peer_id);
                    guard.watchers.remove(&peer_id);
                    guard
                        .last_keyframes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&peer_id);
                }
                for c in guard.clients.values() {
                    let _ = c.ctrl_tx.try_send(ControlMsg::StreamAnnounce {
                        peer_id: peer_id.clone(),
                        meta: meta.clone(),
                    });
                }
                let _ = event_tx.send(NetEvent::StreamAnnounced {
                    peer_id: peer_id.clone(),
                    meta,
                });
            }
            ControlMsg::StreamSubscribe { streamer_id, watch } => {
                if streamer_id == peer_id {
                    continue;
                }
                let mut guard = state.write().await;
                if !guard.streams.contains_key(&streamer_id) {
                    continue;
                }
                let (changed, count) = if watch {
                    let set = guard.watchers.entry(streamer_id.clone()).or_default();
                    let inserted = set.insert(peer_id.clone());
                    (inserted, set.len() as u32)
                } else {
                    let (removed, c) = if let Some(set) = guard.watchers.get_mut(&streamer_id) {
                        let rem = set.remove(&peer_id);
                        (rem, set.len() as u32)
                    } else {
                        (false, 0)
                    };
                    if c == 0 {
                        guard.watchers.remove(&streamer_id);
                    }
                    (removed, c)
                };
                if watch {
                    let cached_kf = guard
                        .last_keyframes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&streamer_id)
                        .cloned();
                    if let Some(viewer) = guard.clients.get(&peer_id) {
                        if let Some(kf) = cached_kf {
                            viewer.video_q.push_cached_keyframe(kf);
                        } else {
                            viewer.video_q.reset_until_keyframe();
                        }
                    }
                }
                if changed {
                    if streamer_id == host_id {
                        let _ = event_tx.send(NetEvent::ViewerCountChanged { count });
                    } else if let Some(s) = guard.clients.get(&streamer_id) {
                        let _ = s.ctrl_tx.try_send(ControlMsg::StreamViewerCount { count });
                    }
                }
            }
            ControlMsg::Ping { nonce, sent_ms } => {
                let _ = ctrl_tx.try_send(ControlMsg::Pong { nonce, sent_ms });
            }
            _ => debug!("Unhandled control msg from {peer_id}"),
        }
    }

    video_q.close();
    writer_task.abort();
    video_writer_task.abort();
    datagram_task.abort();
    video_task.abort();
    conn.close(0u32.into(), b"closed");
    let removed = {
        let mut guard = state.write().await;
        let is_current = guard
            .clients
            .get(&peer_id)
            .map(|c| c.conn_id == my_conn_id)
            .unwrap_or(false);
        if is_current {
            guard.peers.remove(&peer_id);
            guard.clients.remove(&peer_id);
            guard.streams.remove(&peer_id);
            guard.watchers.remove(&peer_id);
            guard
                .last_keyframes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&peer_id);
            let mut affected_streamers = Vec::new();
            for (sid, set) in guard.watchers.iter_mut() {
                if set.remove(&peer_id) {
                    affected_streamers.push((sid.clone(), set.len() as u32));
                }
            }
            guard.watchers.retain(|_, s| !s.is_empty());
            for (sid, count) in affected_streamers {
                if sid == host_id {
                    let _ = event_tx.send(NetEvent::ViewerCountChanged { count });
                } else if let Some(s) = guard.clients.get(&sid) {
                    let _ = s.ctrl_tx.try_send(ControlMsg::StreamViewerCount { count });
                }
            }
            for c in guard.clients.values() {
                let _ = c.ctrl_tx.try_send(ControlMsg::PeerLeft {
                    peer_id: peer_id.clone(),
                });
            }
            true
        } else {
            false
        }
    };
    if removed {
        let _ = event_tx.send(NetEvent::PeerLeft { peer_id });
    }
    Ok(())
}

/// Join an existing P2P room using an invite code (`CDX-...`).
pub async fn join_room(invite_code: String, nickname: String) -> Result<RoomHandle> {
    let ticket = RoomTicket::decode(&invite_code)?;
    let room_key = RoomKey::from_base64(&ticket.room_key_b64)
        .map_err(|_| anyhow!("Некорректный ключ комнаты"))?;

    let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
        .alpns(vec![CORDEX_ALPN.to_vec()])
        .bind()
        .await
        .context("Не удалось поднять P2P QUIC endpoint")?;

    let conn = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        endpoint.connect(ticket.host_addr.clone(), CORDEX_ALPN),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            endpoint.close().await;
            return Err(e).context("Не удалось подключиться к комнате (проверьте код или сеть)");
        }
        Err(_) => {
            endpoint.close().await;
            return Err(anyhow!("Таймаут подключения к комнате"));
        }
    };

    let clean_nick = sanitize_nick(&nickname);
    let handshake_res: Result<_> = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(
            &mut send,
            &room_key,
            &ControlMsg::Hello {
                nickname: clean_nick.clone(),
                room_secret_hash: room_key.handshake_commitment(),
            },
        )
        .await?;
        let resp = read_frame(&mut recv, &room_key).await?;
        Ok((send, recv, resp))
    })
    .await
    .map_err(|_| anyhow!("Таймаут рукопожатия с хостом"))
    .and_then(|r| r);

    let (mut send, mut recv, resp) = match handshake_res {
        Ok(v) => v,
        Err(e) => {
            conn.close(0u32.into(), b"handshake failed");
            endpoint.close().await;
            return Err(e);
        }
    };

    let (room_name, my_peer_id, mut peers, mut recent_messages) = match resp {
        ControlMsg::Welcome {
            room_name,
            your_peer_id,
            peers,
            recent_messages,
        } => (room_name, your_peer_id, peers, recent_messages),
        ControlMsg::Reject { reason } => {
            conn.close(0u32.into(), b"rejected");
            endpoint.close().await;
            return Err(anyhow!("Отказ подключения: {reason}"));
        }
        _ => {
            conn.close(0u32.into(), b"bad welcome");
            endpoint.close().await;
            return Err(anyhow!("Неожиданный ответ от хоста"));
        }
    };

    // Enforce client-side bounds against malicious host Welcome payloads
    peers.truncate(MAX_PEERS + 1);
    for p in &mut peers {
        p.nickname = sanitize_nick(&p.nickname);
    }
    recent_messages.retain(|m| validate_attachment(&m.attachment));
    prune_history_attachments(&mut recent_messages);

    let (event_tx, event_rx) = broadcast::channel(512);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NetCommand>(256);

    let short_to_peer: Arc<RwLock<HashMap<u32, String>>> = Arc::new(RwLock::new(
        peers
            .iter()
            .map(|p| (rc_protocol::short_peer_id(&p.peer_id), p.peer_id.clone()))
            .collect(),
    ));

    let _ = event_tx.send(NetEvent::Connected {
        room_name,
        my_peer_id: my_peer_id.clone(),
        invite_code: invite_code.clone(),
        is_host: false,
        peers,
        messages: recent_messages,
    });

    // Control reader
    let r_events = event_tx.clone();
    let r_key = room_key.clone();
    let r_map = short_to_peer.clone();
    let r_my_id = my_peer_id.clone();
    let r_task = tokio::spawn(async move {
        while let Ok(msg) = read_frame(&mut recv, &r_key).await {
            match msg {
                ControlMsg::PeerJoined(mut p) => {
                    p.nickname = sanitize_nick(&p.nickname);
                    let mut map = r_map.write().await;
                    if map.len() < MAX_PEERS * 2 || map.contains_key(&rc_protocol::short_peer_id(&p.peer_id)) {
                        map.insert(rc_protocol::short_peer_id(&p.peer_id), p.peer_id.clone());
                        drop(map);
                        let _ = r_events.send(NetEvent::PeerJoined(p));
                    }
                }
                ControlMsg::PeerUpdate(mut p) => {
                    p.nickname = sanitize_nick(&p.nickname);
                    let _ = r_events.send(NetEvent::PeerUpdated(p));
                }
                ControlMsg::PeerLeft { peer_id } => {
                    r_map
                        .write()
                        .await
                        .remove(&rc_protocol::short_peer_id(&peer_id));
                    let _ = r_events.send(NetEvent::PeerLeft { peer_id });
                }
                ControlMsg::ChatBroadcast(mut m) => {
                    if !validate_attachment(&m.attachment) {
                        continue;
                    }
                    // Drop foreign DMs not addressed to or sent by us
                    if let Some(ref target) = m.target_peer_id {
                        if target != &r_my_id && m.sender_id != r_my_id {
                            continue;
                        }
                    }
                    m.text = m.text.chars().take(MAX_CHAT_LEN).collect();
                    let _ = r_events.send(NetEvent::ChatMessage(m));
                }
                ControlMsg::StreamAnnounce { peer_id, meta } => {
                    let mut map = r_map.write().await;
                    if map.len() < MAX_PEERS * 2 || map.contains_key(&rc_protocol::short_peer_id(&peer_id)) {
                        map.insert(rc_protocol::short_peer_id(&peer_id), peer_id.clone());
                    }
                    drop(map);
                    let _ = r_events.send(NetEvent::StreamAnnounced { peer_id, meta });
                }
                ControlMsg::StreamViewerCount { count } => {
                    let _ = r_events.send(NetEvent::ViewerCountChanged { count });
                }
                _ => {}
            }
        }
        let _ = r_events.send(NetEvent::Disconnected {
            reason: "Соединение с хостом потеряно".into(),
        });
    });

    // Voice datagram reader
    let dg_conn = conn.clone();
    let dg_events = event_tx.clone();
    let dg_key = room_key.clone();
    let dg_task = tokio::spawn(async move {
        while let Ok(raw) = dg_conn.read_datagram().await {
            if let Ok(plain) = dg_key.open_aad(AAD_VOICE, &raw) {
                let _ = dg_events.send(NetEvent::VoiceDatagram {
                    sender_id: "remote".into(),
                    payload: Bytes::from(plain),
                });
            }
        }
    });

    // Ordered video uni-stream reader on client
    let v_conn = conn.clone();
    let v_events = event_tx.clone();
    let v_key = room_key.clone();
    let v_map = short_to_peer.clone();
    let v_task = tokio::spawn(async move {
        while let Ok(mut uni) = v_conn.accept_uni().await {
            let mut len_buf = [0u8; 4];
            loop {
                if uni.read_exact(&mut len_buf).await.is_err() {
                    break;
                }
                let len = u32::from_le_bytes(len_buf) as usize;
                if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
                    break;
                }
                let mut raw = Vec::with_capacity(len.min(64 * 1024));
                let read_res = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    (&mut uni).take(len as u64).read_to_end(&mut raw),
                )
                .await;
                if !matches!(read_res, Ok(Ok(_))) || raw.len() != len {
                    break;
                }
                if let Ok(plain) = v_key.open_aad(AAD_VIDEO, &raw) {
                    if plain.len() >= 4 {
                        let hlen = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
                        if hlen <= 1024 && hlen <= plain.len() - 4 {
                            if let Ok(header) = decode_video_header(&plain[4..4 + hlen]) {
                                if header.payload_len as usize != plain.len() - 4 - hlen {
                                    continue;
                                }
                                let sender_id = v_map
                                    .read()
                                    .await
                                    .get(&header.streamer_short)
                                    .cloned()
                                    .unwrap_or_else(|| "remote".into());
                                let data = Bytes::copy_from_slice(&plain[4 + hlen..]);
                                let _ = v_events.send(NetEvent::VideoFrame {
                                    sender_id,
                                    header,
                                    data,
                                });
                            }
                        }
                    }
                }
            }
        }
    });

    // Dedicated ordered video writer stream from client -> host (keyframe priority)
    let vid_q = VideoQueue::new();
    let vw_conn = conn.clone();
    let vw_q = vid_q.clone();
    let vw_task = tokio::spawn(async move {
        let mut uni: Option<iroh::endpoint::SendStream> = None;
        while let Some((is_key, frame)) = vw_q.pop().await {
            for attempt in 0..2 {
                if uni.is_none() {
                    match vw_conn.open_uni().await {
                        Ok(s) => uni = Some(s),
                        Err(_) => return,
                    }
                }
                if let Some(s) = uni.as_mut() {
                    let len = frame.len() as u32;
                    let res = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        s.write_all(&len.to_le_bytes()).await?;
                        s.write_all(&frame).await
                    })
                    .await;
                    if matches!(res, Ok(Ok(()))) {
                        break;
                    }
                    let _ = s.reset(0u32.into());
                    uni = None;
                    if is_key && attempt == 0 {
                        continue;
                    }
                    vw_q.reset_until_keyframe();
                    break;
                }
            }
        }
    });

    // Command writer (exits immediately on host disconnect so Endpoint/tasks never leak)
    let w_conn = conn.clone();
    let w_ep = endpoint.clone();
    let w_key = room_key.clone();
    let my_id_clone = my_peer_id.clone();
    tokio::spawn(async move {
        loop {
            let cmd = tokio::select! {
                _ = w_conn.closed() => break,
                c = cmd_rx.recv() => match c {
                    Some(c) => c,
                    None => break,
                }
            };
            match cmd {
                NetCommand::Disconnect => {
                    break;
                }
                NetCommand::SendChat {
                    text,
                    target_peer_id,
                    reply_to,
                    attachment,
                } => {
                    if write_frame(
                        &mut send,
                        &w_key,
                        &ControlMsg::ChatSend {
                            text,
                            target_peer_id,
                            reply_to,
                            attachment,
                        },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                NetCommand::UpdateSelfState {
                    in_voice,
                    muted,
                    deafened,
                    speaking,
                    streaming,
                    priority,
                } => {
                    let info = PeerInfo {
                        peer_id: my_id_clone.clone(),
                        nickname: clean_nick.clone(),
                        in_voice,
                        muted,
                        deafened,
                        speaking,
                        streaming,
                        priority,
                        rtt_ms: 0,
                    };
                    if write_frame(&mut send, &w_key, &ControlMsg::PeerUpdate(info))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                NetCommand::AnnounceStream(meta) => {
                    if write_frame(
                        &mut send,
                        &w_key,
                        &ControlMsg::StreamAnnounce {
                            peer_id: my_id_clone.clone(),
                            meta,
                        },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                NetCommand::SubscribeStream { streamer_id, watch } => {
                    if write_frame(
                        &mut send,
                        &w_key,
                        &ControlMsg::StreamSubscribe { streamer_id, watch },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                NetCommand::SendVoiceDatagram(payload) => {
                    if let Ok(sealed) = w_key.seal_aad(AAD_VOICE, &payload) {
                        if w_conn.max_datagram_size().map(|m| sealed.len() <= m).unwrap_or(true) {
                            let _ = w_conn.send_datagram(Bytes::from(sealed));
                        }
                    }
                }
                NetCommand::SendVideoFrame { header, data } => {
                    if let Ok(hdr_bytes) = bincode::serialize(&header) {
                        let mut frame_buf = Vec::with_capacity(4 + hdr_bytes.len() + data.len());
                        frame_buf.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
                        frame_buf.extend_from_slice(&hdr_bytes);
                        frame_buf.extend_from_slice(&data);
                        if let Ok(sealed) = w_key.seal_aad(AAD_VIDEO, &frame_buf) {
                            if sealed.len() <= MAX_VIDEO_FRAME_BYTES {
                                vid_q.push(header.is_keyframe, Bytes::from(sealed));
                            }
                        }
                    }
                }
            }
        }
        vid_q.close();
        r_task.abort();
        dg_task.abort();
        v_task.abort();
        vw_task.abort();
        w_conn.close(0u32.into(), b"bye");
        w_ep.close().await;
    });

    Ok(RoomHandle {
        cmd_tx,
        event_rx,
        invite_code,
        my_peer_id,
        is_host: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn p2p_host_and_join_chat_roundtrip() {
        let mut host = host_room("TestRoom".into(), "HostUser".into())
            .await
            .expect("host_room");
        let code = host.invite_code.clone();
        assert!(code.starts_with("CDX-"));

        let client = join_room(code, "FriendUser".into())
            .await
            .expect("join_room");

        client
            .cmd_tx
            .try_send(NetCommand::SendChat {
                text: "Привет по QUIC P2P!".into(),
                target_peer_id: None,
                reply_to: None,
                attachment: None,
            })
            .unwrap();

        let mut received = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) =
                tokio::time::timeout(std::time::Duration::from_secs(2), host.event_rx.recv()).await
            {
                if let NetEvent::ChatMessage(m) = ev {
                    if m.text == "Привет по QUIC P2P!" && m.sender_nick == "FriendUser" {
                        received = true;
                        break;
                    }
                }
            }
        }
        assert!(received, "Host did not receive E2EE P2P chat message");

        let _ = client.cmd_tx.try_send(NetCommand::Disconnect);
        let _ = host.cmd_tx.try_send(NetCommand::Disconnect);
    }

    #[tokio::test]
    async fn p2p_video_frame_both_directions() {
        let mut host = host_room("VidRoom".into(), "HostUser".into()).await.unwrap();
        let code = host.invite_code.clone();
        let mut client = join_room(code, "ClientUser".into()).await.unwrap();

        // Drain initial events briefly
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let meta = StreamMeta {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: rc_protocol::VideoCodec::H264,
            has_audio: false,
            bitrate_kbps: 10000,
        };

        // 1) Host announces stream -> Client subscribes -> Host sends keyframe -> Client receives
        host.cmd_tx.try_send(NetCommand::AnnounceStream(Some(meta.clone()))).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        client
            .cmd_tx
            .try_send(NetCommand::SubscribeStream {
                streamer_id: host.my_peer_id.clone(),
                watch: true,
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let hdr1 = VideoFrameHeader {
            streamer_short: rc_protocol::short_peer_id(&host.my_peer_id),
            frame_id: 1,
            timestamp_us: 1000,
            is_keyframe: true,
            codec: rc_protocol::VideoCodec::H264,
            payload_len: 16,
        };
        host.cmd_tx
            .try_send(NetCommand::SendVideoFrame {
                header: hdr1,
                data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
            })
            .unwrap();

        let mut client_got = false;
        let dl1 = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < dl1 {
            if let Ok(Ok(NetEvent::VideoFrame { sender_id, header, .. })) =
                tokio::time::timeout(std::time::Duration::from_secs(1), client.event_rx.recv()).await
            {
                assert_eq!(sender_id, host.my_peer_id);
                assert_eq!(header.frame_id, 1);
                client_got = true;
                break;
            }
        }
        assert!(client_got, "Client did not receive Host video frame");

        // 2) Client announces stream -> Host subscribes -> Client sends keyframe -> Host receives
        client.cmd_tx.try_send(NetCommand::AnnounceStream(Some(meta))).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        host.cmd_tx
            .try_send(NetCommand::SubscribeStream {
                streamer_id: client.my_peer_id.clone(),
                watch: true,
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let hdr2 = VideoFrameHeader {
            streamer_short: rc_protocol::short_peer_id(&client.my_peer_id),
            frame_id: 2,
            timestamp_us: 2000,
            is_keyframe: true,
            codec: rc_protocol::VideoCodec::H264,
            payload_len: 16,
        };
        client
            .cmd_tx
            .try_send(NetCommand::SendVideoFrame {
                header: hdr2,
                data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
            })
            .unwrap();

        let mut host_got = false;
        let dl2 = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < dl2 {
            if let Ok(Ok(NetEvent::VideoFrame { sender_id, header, .. })) =
                tokio::time::timeout(std::time::Duration::from_secs(1), host.event_rx.recv()).await
            {
                assert_eq!(sender_id, client.my_peer_id);
                assert_eq!(header.frame_id, 2);
                host_got = true;
                break;
            }
        }
        assert!(host_got, "Host did not receive Client video frame");

        let _ = client.cmd_tx.try_send(NetCommand::Disconnect);
        let _ = host.cmd_tx.try_send(NetCommand::Disconnect);
    }
}
