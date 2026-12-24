use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rc_audio::{list_audio_devices, AudioDeviceInfo, AudioSettings, VoiceEngine};
use rc_net::{host_room, join_room, NetCommand, NetEvent};
use rc_protocol::{ChatMessage, PeerInfo, StreamMeta};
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
    cmd_tx: mpsc::UnboundedSender<NetCommand>,
    my_peer_id: String,
    voice: Option<VoiceEngine>,
    streamer: Option<ScreenStreamer>,
    audio_settings: AudioSettings,
    is_streaming: bool,
    local_preview: bool,
    remote_viewers: u32,
}

impl ActiveSession {
    fn shutdown(&mut self) {
        if let Some(s) = self.streamer.take() {
            s.stop();
        }
        self.voice.take();
        let _ = self.cmd_tx.send(NetCommand::Disconnect);
    }

    fn sync_viewer_count(&self) {
        if let Some(st) = self.streamer.as_ref() {
            let total = self.remote_viewers + u32::from(self.local_preview);
            st.set_viewer_count(total);
        }
    }
}

struct AppState {
    video_caps: Mutex<VideoCapabilities>,
    session: Arc<Mutex<Option<ActiveSession>>>,
    next_session_id: AtomicU64,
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
    cleanup_session(&state);
    let handle = host_room(room_name, nickname)
        .await
        .map_err(|e| format!("{e:#}"))?;
    attach_room_session(app, &state, handle).await
}

#[tauri::command]
async fn cmd_join_room(
    app: AppHandle,
    state: State<'_, AppState>,
    invite_code: String,
    nickname: String,
) -> Result<RoomSnapshotPayload, String> {
    cleanup_session(&state);
    let handle = join_room(invite_code, nickname)
        .await
        .map_err(|e| format!("{e:#}"))?;
    attach_room_session(app, &state, handle).await
}

fn cleanup_session(state: &AppState) {
    if let Ok(mut g) = state.session.lock() {
        if let Some(mut s) = g.take() {
            s.shutdown();
        }
    }
}

fn cleanup_session_if_id(session_arc: &Arc<Mutex<Option<ActiveSession>>>, target_id: u64) {
    if let Ok(mut g) = session_arc.lock() {
        if g.as_ref().map(|s| s.session_id) == Some(target_id) {
            if let Some(mut s) = g.take() {
                s.shutdown();
            }
        }
    }
}

async fn attach_room_session(
    app: AppHandle,
    state: &AppState,
    mut handle: rc_net::RoomHandle,
) -> Result<RoomSnapshotPayload, String> {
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
            let _ = handle.cmd_tx.send(NetCommand::Disconnect);
            return Err("Не удалось получить состояние комнаты".into());
        }
    };

    let audio_settings = state
        .default_audio
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let tx_voice = handle.cmd_tx.clone();
    let voice = VoiceEngine::start(
        handle.my_peer_id.clone(),
        audio_settings.clone(),
        move |pkt| {
            let _ = tx_voice.send(NetCommand::SendVoiceDatagram(pkt));
        },
    )
    .ok();

    let sid = state.next_session_id.fetch_add(1, Ordering::SeqCst) + 1;
    let session_arc = state.session.clone();
    {
        let mut g = session_arc.lock().map_err(|_| "State lock poisoned")?;
        if let Some(mut old) = g.replace(ActiveSession {
            session_id: sid,
            cmd_tx: handle.cmd_tx.clone(),
            my_peer_id: handle.my_peer_id.clone(),
            voice,
            streamer: None,
            audio_settings,
            is_streaming: false,
            local_preview: false,
            remote_viewers: 0,
        }) {
            old.shutdown();
        }
    }

    // Event pump: resilient to broadcast Lagged errors
    let app_ev = app.clone();
    let sess_ev = session_arc.clone();
    let mut rx = handle.event_rx;
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            match ev {
                NetEvent::PeerJoined(p) => {
                    let _ = app_ev.emit("cordex://peer-joined", p);
                }
                NetEvent::PeerUpdated(p) => {
                    let _ = app_ev.emit("cordex://peer-updated", p);
                }
                NetEvent::PeerLeft { peer_id } => {
                    if let Ok(g) = sess_ev.lock() {
                        if let Some(s) = g.as_ref().filter(|s| s.session_id == sid) {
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
                    if let Ok(g) = sess_ev.lock() {
                        if let Some(s) = g.as_ref().filter(|s| s.session_id == sid) {
                            if let Some(v) = s.voice.as_ref() {
                                v.push_remote_datagram(&payload);
                            }
                        }
                    }
                }
                NetEvent::VideoFrame {
                    sender_id,
                    header,
                    data,
                } => {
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
                    cleanup_session_if_id(&sess_ev, sid);
                    let _ = app_ev.emit("cordex://disconnected", reason);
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
                let Ok(g) = sess_mic.lock() else { break };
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
                    let _ = s.cmd_tx.send(NetCommand::UpdateSelfState {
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
    cleanup_session(&state);
}

#[tauri::command]
fn cmd_send_chat(
    state: State<'_, AppState>,
    text: String,
    reply_to: Option<u64>,
) -> Result<(), String> {
    let g = state.session.lock().map_err(|_| "Lock error")?;
    let s = g.as_ref().ok_or("Не подключено к комнате")?;
    s.cmd_tx
        .send(NetCommand::SendChat { text, reply_to })
        .map_err(|_| "Канал закрыт".into())
}

#[tauri::command]
fn cmd_update_audio(state: State<'_, AppState>, settings: AudioSettings) -> Result<(), String> {
    if let Ok(mut d) = state.default_audio.lock() {
        *d = settings.clone();
    }
    let mut g = state.session.lock().map_err(|_| "Lock error")?;
    if let Some(s) = g.as_mut() {
        s.audio_settings = settings.clone();
        if let Some(v) = s.voice.as_ref() {
            v.update_settings(settings.clone());
        }
        let _ = s.cmd_tx.send(NetCommand::UpdateSelfState {
            muted: settings.muted,
            deafened: settings.deafened,
            speaking: s.voice.as_ref().map(|v| v.is_speaking()).unwrap_or(false),
            streaming: s.is_streaming,
            priority: if settings.priority_speaker { 1 } else { 0 },
        });
    }
    Ok(())
}

#[tauri::command]
fn cmd_set_peer_volume(
    state: State<'_, AppState>,
    peer_id: String,
    volume: f32,
) -> Result<(), String> {
    let g = state.session.lock().map_err(|_| "Lock error")?;
    if let Some(s) = g.as_ref() {
        if let Some(v) = s.voice.as_ref() {
            v.set_peer_volume(&peer_id, volume);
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
    let (sid, my_id, tx_net, prev_streamer) = {
        let mut g = state.session.lock().map_err(|_| "Lock error")?;
        let s = g.as_mut().ok_or("Не подключено к комнате")?;
        (
            s.session_id,
            s.my_peer_id.clone(),
            s.cmd_tx.clone(),
            s.streamer.take(),
        )
    };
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

    let streamer = ScreenStreamer::start(caps, cfg, my_id, move |header, data| {
        let _ = tx_frame.send(NetCommand::SendVideoFrame {
            header,
            data: data.clone(),
        });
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
    })
    .map_err(|e| format!("{e:#}"))?;

    let meta = streamer.meta();
    let mut g = state.session.lock().map_err(|_| "Lock error")?;
    let Some(s) = g.as_mut().filter(|s| s.session_id == sid) else {
        streamer.stop();
        return Err("Сессия была закрыта".into());
    };
    s.is_streaming = true;
    s.local_preview = true;
    let _ = s.cmd_tx.send(NetCommand::AnnounceStream(Some(meta.clone())));
    let _ = s.cmd_tx.send(NetCommand::UpdateSelfState {
        muted: s.audio_settings.muted,
        deafened: s.audio_settings.deafened,
        speaking: false,
        streaming: true,
        priority: if s.audio_settings.priority_speaker { 1 } else { 0 },
    });
    s.streamer = Some(streamer);
    s.sync_viewer_count();
    Ok(meta)
}

#[tauri::command]
fn cmd_stop_screen_share(state: State<'_, AppState>) -> Result<(), String> {
    let prev = {
        let mut g = state.session.lock().map_err(|_| "Lock error")?;
        if let Some(s) = g.as_mut() {
            s.is_streaming = false;
            s.local_preview = false;
            let _ = s.cmd_tx.send(NetCommand::AnnounceStream(None));
            let _ = s.cmd_tx.send(NetCommand::UpdateSelfState {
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
    let mut g = state.session.lock().map_err(|_| "Lock error")?;
    let s = g.as_mut().ok_or("Не подключено к комнате")?;
    if streamer_id == s.my_peer_id {
        s.local_preview = watch;
        s.sync_viewer_count();
        return Ok(());
    }
    s.cmd_tx
        .send(NetCommand::SubscribeStream { streamer_id, watch })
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
        next_session_id: AtomicU64::new(0),
        default_audio: Mutex::new(AudioSettings::default()),
    };

    let session_for_close = state.session.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_system_info,
            cmd_host_room,
            cmd_join_room,
            cmd_leave_room,
            cmd_send_chat,
            cmd_update_audio,
            cmd_set_peer_volume,
            cmd_start_screen_share,
            cmd_stop_screen_share,
            cmd_watch_stream,
            cmd_set_always_on_top,
        ])
        .on_window_event(move |_win, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                if let Ok(mut g) = session_for_close.lock() {
                    if let Some(mut s) = g.take() {
                        s.shutdown();
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Cordex");
}
