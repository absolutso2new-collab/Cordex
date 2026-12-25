use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rc_audio::{list_audio_devices, AudioDeviceInfo, AudioSettings, VoiceEngine};
use rc_net::{host_room, join_room, NetCommand, NetEvent};
use rc_protocol::{ChatAttachment, ChatMessage, PeerInfo, StreamMeta};
use rc_video::{detect_capabilities, ScreenStreamer, StreamConfig, VideoCapabilities};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{broadcast, mpsc};

#[derive(Debug, Clone, Serialize)]
struct SystemInfo {
    audio_devices: Vec<AudioDeviceInfo>,
    video: VideoCapabilities,
}

#[derive(Debug, Clone, Serialize)]
struct RoomSnapshotPayload {
    room_name: String,
    my_peer_id: String,
    invite_code: String,
    is_host: bool,
    peers: Vec<PeerInfo>,
    messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone, Serialize)]
struct StreamAnnouncedPayload {
    peer_id: String,
    meta: Option<StreamMeta>,
}

#[derive(Debug, Clone, Serialize)]
struct VideoFramePayload {
    sender_id: String,
    frame_id: u32,
    timestamp_us: u64,
    is_keyframe: bool,
    data_b64: String,
}

#[derive(Debug, Clone, Serialize)]
struct MicTelemetryPayload {
    speaking: bool,
    level: f32,
}

struct ActiveSession {
    session_id: u64,
    voice_gen: u64,
    stream_gen: u64,
    cmd_tx: mpsc::Sender<NetCommand>,
    my_peer_id: String,
    voice: Option<Arc<VoiceEngine>>,
    in_voice: bool,
    peer_volumes: HashMap<String, f32>,
    streamer: Option<ScreenStreamer>,
    audio_settings: AudioSettings,
    is_streaming: bool,
    local_preview: Arc<AtomicBool>,
    watching_peer: Arc<Mutex<Option<String>>>,
    remote_viewers: u32,
}

impl ActiveSession {
    fn shutdown(&mut self) {
        self.local_preview.store(false, Ordering::Relaxed);
        *self.watching_peer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(s) = self.streamer.take() {
            s.stop();
        }
        self.voice.take();
        let _ = self.cmd_tx.try_send(NetCommand::Disconnect);
    }

    fn sync_viewer_count(&self) {
        if let Some(st) = self.streamer.as_ref() {
            let total = self.remote_viewers + u32::from(self.local_preview.load(Ordering::Relaxed));
            st.set_viewer_count(total);
        }
    }
}

struct AppState {
    video_caps: Mutex<VideoCapabilities>,
    session: Arc<Mutex<Option<ActiveSession>>>,
    active_session_id: Arc<AtomicU64>,
    next_session_id: AtomicU64,
    connect_gen: Arc<AtomicU64>,
    default_audio: Mutex<AudioSettings>,
}

#[tauri::command]
fn get_system_info(state: State<'_, AppState>) -> SystemInfo {
    let caps = detect_capabilities();
    if let Ok(mut g) = state.video_caps.lock() {
        *g = caps.clone();
    }
    SystemInfo {
        audio_devices: list_audio_devices(),
        video: caps,
    }
}

#[tauri::command]
async fn cmd_host_room(
    app: AppHandle,
    state: State<'_, AppState>,
    room_name: String,
    nickname: String,
) -> Result<RoomSnapshotPayload, String> {
    let gen = state.connect_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = host_room(room_name, nickname)
        .await
        .map_err(|e| format!("{e:#}"))?;
    attach_room_session(app, &state, handle, gen).await
}

#[tauri::command]
async fn cmd_join_room(
    app: AppHandle,
    state: State<'_, AppState>,
    invite_code: String,
    nickname: String,
) -> Result<RoomSnapshotPayload, String> {
    let gen = state.connect_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = join_room(invite_code, nickname)
        .await
        .map_err(|e| format!("{e:#}"))?;
    attach_room_session(app, &state, handle, gen).await
}

fn cleanup_session(state: &AppState) {
    let prev = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        state.active_session_id.store(0, Ordering::SeqCst);
        g.take()
    };
    if let Some(mut s) = prev {
        s.shutdown();
    }
}

fn cleanup_session_if_id(
    session_arc: &Arc<Mutex<Option<ActiveSession>>>,
    active_sid: &Arc<AtomicU64>,
    target_id: u64,
) -> bool {
    let prev = {
        let mut g = session_arc.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().map(|s| s.session_id) == Some(target_id) {
            active_sid.store(0, Ordering::SeqCst);
            g.take()
        } else {
            None
        }
    };
    if let Some(mut s) = prev {
        s.shutdown();
        true
    } else {
        false
    }
}

async fn attach_room_session(
    app: AppHandle,
    state: &AppState,
    mut handle: rc_net::RoomHandle,
    gen: u64,
) -> Result<RoomSnapshotPayload, String> {
    if state.connect_gen.load(Ordering::SeqCst) != gen {
        let _ = handle.cmd_tx.try_send(NetCommand::Disconnect);
        return Err("Подключение отменено".into());
    }
    let snapshot = match tokio::time::timeout(Duration::from_secs(5), handle.event_rx.recv()).await
    {
        Ok(Ok(NetEvent::Connected {
            room_name,
            my_peer_id,
            invite_code,
            is_host,
            peers,
            messages,
        })) => RoomSnapshotPayload {
            room_name,
            my_peer_id,
            invite_code,
            is_host,
            peers,
            messages,
        },
        _ => {
            let _ = handle.cmd_tx.try_send(NetCommand::Disconnect);
            return Err("Не удалось получить состояние комнаты".into());
        }
    };

    let audio_settings = state
        .default_audio
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    // Do NOT auto-start voice call when entering a room; user joins voice / calls explicitly.
    let sid = state.next_session_id.fetch_add(1, Ordering::SeqCst) + 1;
    let session_arc = state.session.clone();
    let active_sid = state.active_session_id.clone();
    let watching_peer = Arc::new(Mutex::new(None::<String>));
    let old_session = {
        let mut g = session_arc.lock().unwrap_or_else(|e| e.into_inner());
        if state.connect_gen.load(Ordering::SeqCst) != gen {
            let _ = handle.cmd_tx.try_send(NetCommand::Disconnect);
            return Err("Подключение отменено".into());
        }
        active_sid.store(sid, Ordering::SeqCst);
        g.replace(ActiveSession {
            session_id: sid,
            voice_gen: 0,
            stream_gen: 0,
            cmd_tx: handle.cmd_tx.clone(),
            my_peer_id: handle.my_peer_id.clone(),
            voice: None,
            in_voice: false,
            peer_volumes: HashMap::new(),
            streamer: None,
            audio_settings,
            is_streaming: false,
            local_preview: Arc::new(AtomicBool::new(false)),
            watching_peer: watching_peer.clone(),
            remote_viewers: 0,
        })
    };
    if let Some(mut old) = old_session {
        old.shutdown();
    }

    // Event pump: resilient to broadcast Lagged errors and gated by active_session_id
    let app_ev = app.clone();
    let sess_ev = session_arc.clone();
    let active_sid_ev = active_sid.clone();
    let watching_ev = watching_peer.clone();
    let mut rx = handle.event_rx;
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    if cleanup_session_if_id(&sess_ev, &active_sid_ev, sid) {
                        let _ = app_ev.emit("cordex://disconnected", "Соединение закрыто");
                    }
                    break;
                }
            };
            if active_sid_ev.load(Ordering::SeqCst) != sid {
                break;
            }
            match ev {
                NetEvent::PeerJoined(p) => {
                    let _ = app_ev.emit("cordex://peer-joined", p);
                }
                NetEvent::PeerUpdated(p) => {
                    let _ = app_ev.emit("cordex://peer-updated", p);
                }
                NetEvent::PeerLeft { peer_id } => {
                    {
                        let mut g = sess_ev.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(s) = g.as_mut().filter(|s| s.session_id == sid) {
                            s.peer_volumes.remove(&peer_id);
                            if let Some(v) = s.voice.as_ref() {
                                v.remove_peer(&peer_id);
                            }
                        }
                    }
                    let _ = app_ev.emit("cordex://peer-left", peer_id);
                }
                NetEvent::ChatMessage(m) => {
                    let _ = app_ev.emit("cordex://chat", m);
                }
                NetEvent::StreamAnnounced { peer_id, meta } => {
                    let _ = app_ev.emit(
                        "cordex://stream-announced",
                        StreamAnnouncedPayload { peer_id, meta },
                    );
                }
                NetEvent::ViewerCountChanged { count } => {
                    if let Ok(mut g) = sess_ev.lock() {
                        if let Some(s) = g.as_mut().filter(|s| s.session_id == sid) {
                            s.remote_viewers = count;
                            s.sync_viewer_count();
                        }
                    }
                    let _ = app_ev.emit("cordex://viewer-count", count);
                }
                NetEvent::VoiceDatagram { payload, .. } => {
                    let voice_arc = {
                        let g = sess_ev.lock().unwrap_or_else(|e| e.into_inner());
                        g.as_ref()
                            .filter(|s| s.session_id == sid)
                            .and_then(|s| s.voice.clone())
                    };
                    if let Some(v) = voice_arc {
                        v.push_remote_datagram(&payload);
                    }
                }
                NetEvent::VideoFrame {
                    sender_id,
                    header,
                    data,
                } => {
                    // Drop unsolicited video frames before base64/IPC encoding
                    let is_watched = watching_ev
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_deref()
                        == Some(sender_id.as_str());
                    if !is_watched {
                        continue;
                    }
                    let _ = app_ev.emit(
                        "cordex://video-frame",
                        VideoFramePayload {
                            sender_id,
                            frame_id: header.frame_id,
                            timestamp_us: header.timestamp_us,
                            is_keyframe: header.is_keyframe,
                            data_b64: B64.encode(&data),
                        },
                    );
                }
                NetEvent::Disconnected { reason } => {
                    if cleanup_session_if_id(&sess_ev, &active_sid_ev, sid) {
                        let _ = app_ev.emit("cordex://disconnected", reason);
                    }
                    break;
                }
                NetEvent::Connected { .. } => {}
            }
        }
    });

    // Mic telemetry bound strictly to this session_id
    let app_mic = app.clone();
    let sess_mic = session_arc.clone();
    tokio::spawn(async move {
        let mut last_speaking = false;
        loop {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let info = {
                let g = sess_mic.lock().unwrap_or_else(|e| e.into_inner());
                let Some(s) = g.as_ref().filter(|s| s.session_id == sid) else {
                    break;
                };
                let (speaking, level) = s
                    .voice
                    .as_ref()
                    .map(|v| (v.is_speaking(), v.mic_level()))
                    .unwrap_or((false, 0.0));
                if speaking != last_speaking {
                    last_speaking = speaking;
                    let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                        in_voice: s.in_voice,
                        muted: s.audio_settings.muted,
                        deafened: s.audio_settings.deafened,
                        speaking,
                        streaming: s.is_streaming,
                        priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
                    });
                }
                (speaking, level)
            };
            let _ = app_mic.emit(
                "cordex://mic-telemetry",
                MicTelemetryPayload {
                    speaking: info.0,
                    level: info.1,
                },
            );
        }
    });

    Ok(snapshot)
}

#[tauri::command]
fn cmd_leave_room(state: State<'_, AppState>) {
    state.connect_gen.fetch_add(1, Ordering::SeqCst);
    cleanup_session(&state);
}

#[tauri::command]
async fn cmd_join_voice(state: State<'_, AppState>) -> Result<(), String> {
    let (sid, vgen, my_id, audio_cfg, tx_voice, vols) = {
        let mut g = state.session.lock().map_err(|_| "Lock error")?;
        let s = g.as_mut().ok_or("Не подключено к комнате")?;
        if s.in_voice {
            return Ok(());
        }
        s.voice_gen += 1;
        (
            s.session_id,
            s.voice_gen,
            s.my_peer_id.clone(),
            s.audio_settings.clone(),
            s.cmd_tx.clone(),
            s.peer_volumes.clone(),
        )
    };

    // Start WASAPI audio streams outside the session Mutex so Tokio workers never block
    let voice = Arc::new(
        tokio::task::spawn_blocking(move || {
            VoiceEngine::start(my_id, audio_cfg, move |pkt| {
                let _ = tx_voice.try_send(NetCommand::SendVoiceDatagram(pkt));
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))?,
    );

    for (pid, vol) in vols {
        voice.set_peer_volume(&pid, vol);
    }

    let (stale_voice, latest_vols, latest_audio, attached) = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g
            .as_mut()
            .filter(|s| s.session_id == sid && s.voice_gen == vgen)
        {
            let prev = s.voice.replace(voice.clone());
            s.in_voice = true;
            let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                in_voice: true,
                muted: s.audio_settings.muted,
                deafened: s.audio_settings.deafened,
                speaking: false,
                streaming: s.is_streaming,
                priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
            });
            (prev, s.peer_volumes.clone(), s.audio_settings.clone(), true)
        } else {
            (Some(voice.clone()), HashMap::new(), AudioSettings::default(), false)
        }
    };
    drop(stale_voice);
    if !attached {
        return Err("Подключение к голосу отменено".into());
    }
    // Reapply any peer_volumes / audio_settings changed while WASAPI was initializing
    for (pid, vol) in latest_vols {
        voice.set_peer_volume(&pid, vol);
    }
    let _ = tokio::task::spawn_blocking(move || voice.update_settings(latest_audio)).await;
    Ok(())
}

#[tauri::command]
fn cmd_leave_voice(state: State<'_, AppState>) -> Result<(), String> {
    let prev = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.voice_gen += 1;
            s.in_voice = false;
            let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                in_voice: false,
                muted: s.audio_settings.muted,
                deafened: s.audio_settings.deafened,
                speaking: false,
                streaming: s.is_streaming,
                priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
            });
            s.voice.take()
        } else {
            None
        }
    };
    // Drop WASAPI streams outside the session lock
    drop(prev);
    Ok(())
}

#[tauri::command]
fn cmd_send_chat(
    state: State<'_, AppState>,
    text: String,
    target_peer_id: Option<String>,
    reply_to: Option<u64>,
    attachment: Option<ChatAttachment>,
) -> Result<(), String> {
    if text.len() > rc_protocol::MAX_CHAT_LEN * 4 {
        return Err("Сообщение слишком длинное".into());
    }
    if let Some(ref att) = attachment {
        if att.name.len() > 255 || att.mime.len() > 128 {
            return Err("Некорректные метаданные файла".into());
        }
        if att.data_b64.len() > rc_protocol::MAX_ATTACHMENT_B64_BYTES {
            return Err("Файл превышает допустимый размер".into());
        }
    }
    let g = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.as_ref().ok_or("Не подключено к комнате")?;
    s.cmd_tx
        .try_send(NetCommand::SendChat {
            text,
            target_peer_id,
            reply_to,
            attachment,
        })
        .map_err(|_| "Очередь отправки переполнена или канал закрыт".into())
}

#[tauri::command]
fn cmd_save_attachment(
    app: AppHandle,
    name: String,
    data_b64: String,
) -> Result<String, String> {
    if data_b64.len() > rc_protocol::MAX_CONTROL_FRAME_BYTES {
        return Err("Файл превышает допустимый размер".into());
    }
    let raw = B64.decode(&data_b64).map_err(|_| "Некорректные данные файла")?;
    let base_name = std::path::Path::new(&name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin");
    let cleaned: String = base_name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '/' | '\\'
                        | ':'
                        | '*'
                        | '?'
                        | '"'
                        | '<'
                        | '>'
                        | '|'
                        | '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect();
    let trimmed_raw = cleaned.trim_matches(|c| c == '.' || c == ' ');
    let trimmed_unstripped: String = if trimmed_raw.chars().count() > 120 {
        let p = std::path::Path::new(trimmed_raw);
        let stem: String = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .chars()
            .take(100)
            .collect::<String>()
            .trim_matches(|c| c == '.' || c == ' ')
            .to_string();
        match p.extension().and_then(|e| e.to_str()) {
            Some(ext) if !ext.is_empty() => {
                let ext_cut: String = ext
                    .chars()
                    .take(16)
                    .collect::<String>()
                    .trim_matches(|c| c == '.' || c == ' ')
                    .to_string();
                if ext_cut.is_empty() {
                    stem
                } else {
                    format!("{stem}.{ext_cut}")
                }
            }
            _ => stem,
        }
    } else {
        trimmed_raw.to_string()
    };
    let trimmed = trimmed_unstripped
        .trim_matches(|c| c == '.' || c == ' ')
        .to_string();
    let first_seg_upper = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let is_reserved = matches!(
        first_seg_upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            | "COM0" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "COM\u{00B9}" | "COM\u{00B2}" | "COM\u{00B3}"
            | "LPT0" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
            | "LPT\u{00B9}" | "LPT\u{00B2}" | "LPT\u{00B3}"
    );
    let safe_name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." || is_reserved {
        "file.bin".to_string()
    } else {
        trimmed
    };

    let dir = app
        .path()
        .download_dir()
        .map_err(|_| "Не удалось определить папку Загрузки".to_string())?
        .join("Cordex_Files");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let meta = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("Папка сохранения не может быть символической ссылкой".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reject NTFS junctions / reparse points
        if (meta.file_attributes() & 0x0400) != 0 {
            return Err("Папка сохранения не может быть точкой повторной обработки".into());
        }
    }

    use std::io::Write;
    for attempt in 0u32..1000 {
        let candidate_name = if attempt == 0 {
            safe_name.clone()
        } else {
            format!("{attempt}_{safe_name}")
        };
        let dest = dir.join(&candidate_name);
        if dest.parent() != Some(dir.as_path()) {
            return Err("Некорректный путь сохранения".into());
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
        {
            Ok(mut f) => {
                f.write_all(&raw).map_err(|e| e.to_string())?;
                drop(f);
                // Mark downloaded P2P attachments with Windows Mark-of-the-Web (ZoneId=3)
                #[cfg(windows)]
                {
                    let mut motw = dest.as_os_str().to_os_string();
                    motw.push(":Zone.Identifier");
                    let _ = std::fs::write(motw, b"[ZoneTransfer]\r\nZoneId=3\r\n");
                }
                return Ok(dest.to_string_lossy().into_owned());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Не удалось подобрать уникальное имя файла".into())
}

#[tauri::command]
async fn cmd_update_audio(
    state: State<'_, AppState>,
    mut settings: AudioSettings,
) -> Result<(), String> {
    settings.vad_threshold = if settings.vad_threshold.is_finite() {
        settings.vad_threshold.clamp(0.0, 1.0)
    } else {
        0.55
    };
    settings.input_gain = if settings.input_gain.is_finite() {
        settings.input_gain.clamp(0.0, 2.0)
    } else {
        1.0
    };
    settings.output_gain = if settings.output_gain.is_finite() {
        settings.output_gain.clamp(0.0, 2.0)
    } else {
        1.0
    };
    {
        let mut d = state.default_audio.lock().unwrap_or_else(|e| e.into_inner());
        *d = settings.clone();
    }
    let voice_arc = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.audio_settings = settings.clone();
            let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                in_voice: s.in_voice,
                muted: settings.muted,
                deafened: settings.deafened,
                speaking: s.voice.as_ref().map(|v| v.is_speaking()).unwrap_or(false),
                streaming: s.is_streaming,
                priority: if settings.priority_speaker { 1 } else { 0 },
            });
            s.voice.clone()
        } else {
            None
        }
    };
    // Run potential WASAPI hot-swap outside session Mutex on blocking thread
    if let Some(v) = voice_arc {
        let _ = tokio::task::spawn_blocking(move || v.update_settings(settings)).await;
    }
    Ok(())
}

#[tauri::command]
fn cmd_set_peer_volume(
    state: State<'_, AppState>,
    peer_id: String,
    volume: f32,
) -> Result<(), String> {
    let mut g = state.session.lock().map_err(|_| "Lock error")?;
    if let Some(s) = g.as_mut() {
        let clamped = volume.clamp(0.0, 2.0);
        s.peer_volumes.insert(peer_id.clone(), clamped);
        if let Some(v) = s.voice.as_ref() {
            v.set_peer_volume(&peer_id, clamped);
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct StartShareArgs {
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    monitor_index: u32,
}

#[tauri::command]
async fn cmd_start_screen_share(
    app: AppHandle,
    state: State<'_, AppState>,
    args: StartShareArgs,
) -> Result<StreamMeta, String> {
    let caps = state
        .video_caps
        .lock()
        .map(|g| g.clone())
        .map_err(|_| "Lock error")?;

    // Extract session params and detach old streamer outside the lock
    let (sid, sgen, my_id, tx_net, local_preview_flag, prev_streamer) = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let s = g.as_mut().ok_or("Не подключено к комнате")?;
        s.stream_gen += 1;
        (
            s.session_id,
            s.stream_gen,
            s.my_peer_id.clone(),
            s.cmd_tx.clone(),
            s.local_preview.clone(),
            s.streamer.take(),
        )
    };
    let had_prev = prev_streamer.is_some();
    if let Some(prev) = prev_streamer {
        prev.stop();
    }

    let cfg = StreamConfig {
        width: args.width.clamp(640, 3840),
        height: args.height.clamp(360, 2160),
        fps: args.fps.clamp(15, 60),
        bitrate_kbps: args.bitrate_kbps.clamp(1000, 30000),
        monitor_index: args.monitor_index.min(16),
        window_title: None,
        capture_audio: false,
    };

    let app_local = app.clone();
    let tx_frame = tx_net.clone();
    let my_id_cb = my_id.clone();
    let local_preview_cb = local_preview_flag.clone();

    let streamer = match ScreenStreamer::start(caps, cfg, my_id, move |header, data| {
        let _ = tx_frame.try_send(NetCommand::SendVideoFrame {
            header,
            data: data.clone(),
        });
        // Skip base64 + IPC overhead completely when local preview is closed
        if local_preview_cb.load(Ordering::Relaxed) {
            let _ = app_local.emit(
                "cordex://video-frame",
                VideoFramePayload {
                    sender_id: my_id_cb.clone(),
                    frame_id: header.frame_id,
                    timestamp_us: header.timestamp_us,
                    is_keyframe: header.is_keyframe,
                    data_b64: B64.encode(&data),
                },
            );
        }
    }) {
        Ok(st) => st,
        Err(e) => {
            if had_prev {
                let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(s) = g.as_mut().filter(|s| s.session_id == sid && s.stream_gen == sgen) {
                    s.is_streaming = false;
                    s.local_preview.store(false, Ordering::Relaxed);
                    let _ = s.cmd_tx.try_send(NetCommand::AnnounceStream(None));
                    let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                        in_voice: s.in_voice,
                        muted: s.audio_settings.muted,
                        deafened: s.audio_settings.deafened,
                        speaking: false,
                        streaming: false,
                        priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
                    });
                }
            }
            return Err(format!("{e:#}"));
        }
    };

    let meta = streamer.meta();
    let old_streamer = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = g
            .as_mut()
            .filter(|s| s.session_id == sid && s.stream_gen == sgen)
        else {
            drop(g);
            streamer.stop();
            return Err("Трансляция была отменена".into());
        };
        s.is_streaming = true;
        s.local_preview.store(true, Ordering::Relaxed);
        let _ = s.cmd_tx.try_send(NetCommand::AnnounceStream(Some(meta.clone())));
        let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
            in_voice: s.in_voice,
            muted: s.audio_settings.muted,
            deafened: s.audio_settings.deafened,
            speaking: false,
            streaming: true,
            priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
        });
        let old = s.streamer.replace(streamer);
        s.sync_viewer_count();
        old
    };
    if let Some(old) = old_streamer {
        old.stop();
    }
    Ok(meta)
}

#[tauri::command]
fn cmd_stop_screen_share(state: State<'_, AppState>) -> Result<(), String> {
    let prev = {
        let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.stream_gen += 1;
            s.is_streaming = false;
            s.local_preview.store(false, Ordering::Relaxed);
            let _ = s.cmd_tx.try_send(NetCommand::AnnounceStream(None));
            let _ = s.cmd_tx.try_send(NetCommand::UpdateSelfState {
                in_voice: s.in_voice,
                muted: s.audio_settings.muted,
                deafened: s.audio_settings.deafened,
                speaking: false,
                streaming: false,
                priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
            });
            s.streamer.take()
        } else {
            None
        }
    };
    if let Some(st) = prev {
        st.stop();
    }
    Ok(())
}

#[tauri::command]
fn cmd_watch_stream(
    state: State<'_, AppState>,
    streamer_id: String,
    watch: bool,
) -> Result<(), String> {
    let mut g = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.as_mut().ok_or("Не подключено к комнате")?;
    if streamer_id == s.my_peer_id {
        s.local_preview.store(watch, Ordering::Relaxed);
        s.sync_viewer_count();
        return Ok(());
    }
    {
        let mut w = s.watching_peer.lock().unwrap_or_else(|e| e.into_inner());
        if watch {
            *w = Some(streamer_id.clone());
        } else if w.as_deref() == Some(streamer_id.as_str()) {
            *w = None;
        }
    }
    s.cmd_tx
        .try_send(NetCommand::SubscribeStream { streamer_id, watch })
        .map_err(|_| "Канал закрыт".into())
}

#[tauri::command]
fn cmd_set_always_on_top(app: AppHandle, enabled: bool) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        win.set_always_on_top(enabled).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter("cordex=info,rc_net=info,rc_audio=info,rc_video=info")
        .init();

    let state = AppState {
        video_caps: Mutex::new(detect_capabilities()),
        session: Arc::new(Mutex::new(None)),
        active_session_id: Arc::new(AtomicU64::new(0)),
        next_session_id: AtomicU64::new(0),
        connect_gen: Arc::new(AtomicU64::new(0)),
        default_audio: Mutex::new(AudioSettings::default()),
    };

    let session_for_close = state.session.clone();
    let active_sid_for_close = state.active_session_id.clone();
    let connect_gen_for_close = state.connect_gen.clone();

    tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_system_info,
            cmd_host_room,
            cmd_join_room,
            cmd_leave_room,
            cmd_join_voice,
            cmd_leave_voice,
            cmd_send_chat,
            cmd_save_attachment,
            cmd_update_audio,
            cmd_set_peer_volume,
            cmd_start_screen_share,
            cmd_stop_screen_share,
            cmd_watch_stream,
            cmd_set_always_on_top,
        ])
        .on_window_event(move |_win, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                connect_gen_for_close.fetch_add(1, Ordering::SeqCst);
                active_sid_for_close.store(0, Ordering::SeqCst);
                let prev = session_for_close
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(mut s) = prev {
                    s.shutdown();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Cordex");
}
