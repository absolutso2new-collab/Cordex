import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Check,
  Copy,
  HeadphoneOff,
  Headphones,
  LogOut,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  Send,
  Settings,
  X,
} from "lucide-react";
import {
  DEFAULT_AUDIO_SETTINGS,
  type AudioSettings,
  type ChatMessage,
  type PeerInfo,
  type RoomSnapshot,
  type StreamMeta,
  type SystemInfo,
} from "./types";
import { VideoPlayer } from "./components/VideoPlayer";

function initials(name: string): string {
  const clean = name.trim();
  if (!clean) return "CX";
  const parts = clean.split(/\s+/);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return clean.slice(0, 2).toUpperCase();
}

function formatTime(ms: number): string {
  const d = new Date(ms);
  return d.toLocaleTimeString("ru-RU", { hour: "2-digit", minute: "2-digit" });
}

export default function App() {
  const [sysInfo, setSysInfo] = useState<SystemInfo | null>(null);
  const [audio, setAudio] = useState<AudioSettings>(DEFAULT_AUDIO_SETTINGS);
  const audioRef = useRef<AudioSettings>(DEFAULT_AUDIO_SETTINGS);
  const [mode, setMode] = useState<"create" | "join">("create");
  const [nickname, setNickname] = useState(() => localStorage.getItem("cordex_nick") || "w3ritt");
  const [roomName, setRoomName] = useState("Squad");
  const [joinCode, setJoinCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [room, setRoom] = useState<RoomSnapshot | null>(null);
  const roomRef = useRef<RoomSnapshot | null>(null);
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [chatInput, setChatInput] = useState("");
  const [copied, setCopied] = useState(false);
  const copiedTimerRef = useRef<number | null>(null);

  const [streams, setStreams] = useState<Record<string, StreamMeta>>({});
  const [watchingId, setWatchingId] = useState<string | null>(null);
  const [isStreaming, setIsStreaming] = useState(false);
  const [startingShare, setStartingShare] = useState(false);
  const [shareModal, setShareModal] = useState(false);
  const [shareRes, setShareRes] = useState<"1080p" | "1440p" | "4k">("1080p");
  const [shareFps, setShareFps] = useState<30 | 60>(60);
  const [shareBitrate, setShareBitrate] = useState(10000);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [selectedPeer, setSelectedPeer] = useState<string | null>(null);
  const [peerVolumes, setPeerVolumes] = useState<Record<string, number>>({});
  const [micLevel, setMicLevel] = useState(0);

  const chatEndRef = useRef<HTMLDivElement | null>(null);

  const resetRoomState = () => {
    roomRef.current = null;
    setRoom(null);
    setPeers([]);
    setMessages([]);
    setStreams({});
    setWatchingId(null);
    setIsStreaming(false);
    setStartingShare(false);
    setShareModal(false);
    setSelectedPeer(null);
    setPeerVolumes({});
    setMicLevel(0);
  };

  useEffect(() => {
    invoke<SystemInfo>("get_system_info")
      .then(setSysInfo)
      .catch(() => {});
    return () => {
      if (copiedTimerRef.current) window.clearTimeout(copiedTimerRef.current);
    };
  }, []);

  useEffect(() => {
    const unsubs: Array<() => void> = [];
    let cancelled = false;

    const bind = async () => {
      const reg = [
        listen<PeerInfo>("cordex://peer-joined", (e) => {
          setPeers((prev) =>
            prev.some((p) => p.peer_id === e.payload.peer_id)
              ? prev.map((p) => (p.peer_id === e.payload.peer_id ? e.payload : p))
              : [...prev, e.payload]
          );
        }),
        listen<PeerInfo>("cordex://peer-updated", (e) => {
          setPeers((prev) =>
            prev.map((p) => (p.peer_id === e.payload.peer_id ? e.payload : p))
          );
        }),
        listen<string>("cordex://peer-left", (e) => {
          setPeers((prev) => prev.filter((p) => p.peer_id !== e.payload));
          setStreams((prev) => {
            const copy = { ...prev };
            delete copy[e.payload];
            return copy;
          });
          setWatchingId((cur) => (cur === e.payload ? null : cur));
        }),
        listen<ChatMessage>("cordex://chat", (e) => {
          setMessages((prev) => [...prev.slice(-199), e.payload]);
        }),
        listen<{ peer_id: string; meta: StreamMeta | null }>("cordex://stream-announced", (e) => {
          setStreams((prev) => {
            const copy = { ...prev };
            if (e.payload.meta) copy[e.payload.peer_id] = e.payload.meta;
            else delete copy[e.payload.peer_id];
            return copy;
          });
          if (!e.payload.meta) {
            setWatchingId((cur) => (cur === e.payload.peer_id ? null : cur));
          }
        }),
        listen<{ speaking: boolean; level: number }>("cordex://mic-telemetry", (e) => {
          setMicLevel(e.payload.level);
        }),
        listen<string>("cordex://disconnected", (e) => {
          resetRoomState();
          setError(e.payload);
        }),
      ];

      const settled = await Promise.allSettled(reg);
      for (const r of settled) {
        if (r.status === "fulfilled") {
          if (cancelled) r.value();
          else unsubs.push(r.value);
        }
      }
    };

    bind();
    return () => {
      cancelled = true;
      unsubs.forEach((f) => f());
    };
  }, []);

  useEffect(() => {
    chatEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [messages.length]);

  // Close open modals on Escape
  useEffect(() => {
    if (!shareModal && !settingsOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setShareModal(false);
        setSettingsOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [shareModal, settingsOpen]);

  const applyAudio = async (patch: Partial<AudioSettings>) => {
    const next = { ...audioRef.current, ...patch };
    audioRef.current = next;
    setAudio(next);
    try {
      await invoke("cmd_update_audio", { settings: next });
    } catch {
      // ignore
    }
  };

  // Global Push-to-Talk via Backquote or Mouse4 when PTT mode enabled
  useEffect(() => {
    if (!audio.ptt_mode || !room) return;
    const setPtt = (active: boolean) => {
      if (audioRef.current.ptt_active === active) return;
      applyAudio({ ptt_active: active });
    };
    const isTypingTarget = (t: EventTarget | null) => {
      const el = t as HTMLElement | null;
      return (
        el &&
        (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable)
      );
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.repeat || isTypingTarget(e.target)) return;
      if (e.code === "Backquote") setPtt(true);
    };
    const onKeyUp = (e: KeyboardEvent) => {
      if (e.code === "Backquote") setPtt(false);
    };
    const onMouseDown = (e: MouseEvent) => {
      if (e.button === 3) setPtt(true);
    };
    const onMouseUp = (e: MouseEvent) => {
      if (e.button === 3) setPtt(false);
    };
    const onBlur = () => setPtt(false);

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp);
    window.addEventListener("mousedown", onMouseDown);
    window.addEventListener("mouseup", onMouseUp);
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp);
      window.removeEventListener("mousedown", onMouseDown);
      window.removeEventListener("mouseup", onMouseUp);
      window.removeEventListener("blur", onBlur);
      setPtt(false);
    };
  }, [audio.ptt_mode, room]);

  const handleEnterRoom = async () => {
    if (busy || (mode === "join" && !joinCode.trim())) return;
    setError(null);
    setBusy(true);
    localStorage.setItem("cordex_nick", nickname.trim() || "Guest");
    try {
      const snap =
        mode === "create"
          ? await invoke<RoomSnapshot>("cmd_host_room", {
              roomName: roomName.trim() || "Squad",
              nickname: nickname.trim() || "Guest",
            })
          : await invoke<RoomSnapshot>("cmd_join_room", {
              inviteCode: joinCode.trim(),
              nickname: nickname.trim() || "Guest",
            });
      roomRef.current = snap;
      setRoom(snap);
      setPeers(snap.peers);
      setMessages(snap.messages);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const handleLeave = async () => {
    await invoke("cmd_leave_room").catch(() => {});
    resetRoomState();
    setError(null);
  };

  const handleSendChat = async () => {
    const text = chatInput.trim();
    if (!text) return;
    setChatInput("");
    try {
      await invoke("cmd_send_chat", { text, replyTo: null });
    } catch (e) {
      setChatInput(text);
      setError(String(e));
    }
  };

  const copyInvite = () => {
    if (!room) return;
    navigator.clipboard
      .writeText(room.invite_code)
      .then(() => {
        setCopied(true);
        if (copiedTimerRef.current) window.clearTimeout(copiedTimerRef.current);
        copiedTimerRef.current = window.setTimeout(() => setCopied(false), 1800);
      })
      .catch(() => {});
  };

  const startShare = async () => {
    if (startingShare || !roomRef.current) return;
    setError(null);
    setStartingShare(true);
    const dims =
      shareRes === "4k"
        ? { width: 3840, height: 2160 }
        : shareRes === "1440p"
        ? { width: 2560, height: 1440 }
        : { width: 1920, height: 1080 };
    try {
      const meta = await invoke<StreamMeta>("cmd_start_screen_share", {
        args: {
          ...dims,
          fps: shareFps,
          bitrate_kbps: shareBitrate,
          monitor_index: 0,
        },
      });
      const activeRoom = roomRef.current;
      if (!activeRoom) return;
      setIsStreaming(true);
      setShareModal(false);
      setStreams((prev) => ({ ...prev, [activeRoom.my_peer_id]: meta }));
      setWatchingId(activeRoom.my_peer_id);
    } catch (e) {
      setError(String(e));
    } finally {
      setStartingShare(false);
    }
  };

  const stopShare = async () => {
    await invoke("cmd_stop_screen_share").catch(() => {});
    setIsStreaming(false);
    if (room) {
      setStreams((prev) => {
        const copy = { ...prev };
        delete copy[room.my_peer_id];
        return copy;
      });
      if (watchingId === room.my_peer_id) setWatchingId(null);
    }
  };

  const toggleWatch = async (streamerId: string, watch: boolean) => {
    if (watch && watchingId && watchingId !== streamerId) {
      await invoke("cmd_watch_stream", { streamerId: watchingId, watch: false }).catch(
        () => {}
      );
    }
    await invoke("cmd_watch_stream", { streamerId, watch }).catch(() => {});
    setWatchingId(watch ? streamerId : null);
  };

  const activeWatchMeta = watchingId ? streams[watchingId] : null;
  const activeWatchNick =
    peers.find((p) => p.peer_id === watchingId)?.nickname || "Screen";
  const otherLiveStreams = Object.entries(streams).filter(([id]) => id !== watchingId);

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="brand">
          <span className="brand-mark">
            <svg width="12" height="12" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <path
                d="M11.5 3.5A5.5 5.5 0 1 0 11.5 12.5"
                stroke="#ECEEF2"
                strokeWidth="2.2"
                strokeLinecap="round"
              />
              <circle cx="11.5" cy="8" r="1.8" fill="#3B82F6" />
            </svg>
          </span>
          <span>Cordex</span>
        </div>

        {room && (
          <div className="topbar-center">
            <span className="room-title">{room.room_name}</span>
            <button className="btn" onClick={copyInvite} title="Копировать код приглашения">
              {copied ? <Check size={13} /> : <Copy size={13} />}
              <span>{copied ? "Скопировано" : "Код комнаты"}</span>
            </button>
          </div>
        )}

        <div className="topbar-actions">
          <button
            className="icon-btn"
            onClick={() => setSettingsOpen(true)}
            title="Настройки голоса"
          >
            <Settings size={15} />
          </button>
        </div>
      </header>

      {!room ? (
        <main className="lobby-wrap">
          <div className="lobby-card">
            <div className="tabs">
              <button
                className={`tab-btn ${mode === "create" ? "active" : ""}`}
                onClick={() => {
                  setMode("create");
                  setError(null);
                }}
              >
                Создать комнату
              </button>
              <button
                className={`tab-btn ${mode === "join" ? "active" : ""}`}
                onClick={() => {
                  setMode("join");
                  setError(null);
                }}
              >
                Войти по коду
              </button>
            </div>

            <div className="field">
              <label>Никнейм</label>
              <input
                className="input"
                value={nickname}
                maxLength={32}
                onChange={(e) => setNickname(e.target.value)}
                placeholder="Ваш ник"
              />
            </div>

            {mode === "create" ? (
              <div className="field">
                <label>Название комнаты</label>
                <input
                  className="input"
                  value={roomName}
                  maxLength={40}
                  onChange={(e) => setRoomName(e.target.value)}
                  onKeyDown={(e) =>
                    e.key === "Enter" && !e.nativeEvent.isComposing && handleEnterRoom()
                  }
                  placeholder="Squad"
                />
              </div>
            ) : (
              <div className="field">
                <label>Код приглашения</label>
                <input
                  className="input mono"
                  value={joinCode}
                  onChange={(e) => setJoinCode(e.target.value)}
                  onKeyDown={(e) =>
                    e.key === "Enter" && !e.nativeEvent.isComposing && handleEnterRoom()
                  }
                  placeholder="CDX-..."
                />
              </div>
            )}

            {error && <div className="error-box">{error}</div>}

            <button
              className="btn btn-primary"
              disabled={busy || (mode === "join" && !joinCode.trim())}
              onClick={handleEnterRoom}
            >
              {busy
                ? "Подключение..."
                : mode === "create"
                ? "Создать P2P комнату"
                : "Подключиться"}
            </button>
          </div>
        </main>
      ) : (
        <main className="workspace">
          <aside className="sidebar">
            <div className="sidebar-section">
              <div className="section-label">Участники ({peers.length})</div>
              {peers.map((p) => {
                const vol = peerVolumes[p.peer_id] ?? 100;
                const hasStream = Boolean(streams[p.peer_id]);
                const isSelf = p.peer_id === room.my_peer_id;
                return (
                  <div className="peer-row" key={p.peer_id}>
                    <div
                      className={`peer-main ${isSelf ? "is-self" : ""}`}
                      onClick={() =>
                        !isSelf &&
                        setSelectedPeer((cur) => (cur === p.peer_id ? null : p.peer_id))
                      }
                    >
                      <span className={`avatar ${p.speaking ? "speaking" : ""}`}>
                        {initials(p.nickname)}
                      </span>
                      <span className="peer-name">
                        {p.nickname}
                        {isSelf ? " (вы)" : ""}
                      </span>
                      <span className="peer-icons">
                        {hasStream && (
                          <button
                            className="live-tag"
                            onClick={(e) => {
                              e.stopPropagation();
                              toggleWatch(p.peer_id, watchingId !== p.peer_id);
                            }}
                          >
                            LIVE
                          </button>
                        )}
                        {p.muted && <MicOff size={13} />}
                        {p.deafened && <HeadphoneOff size={13} />}
                      </span>
                    </div>

                    {selectedPeer === p.peer_id && !isSelf && (
                      <div className="peer-vol">
                        <input
                          type="range"
                          min={0}
                          max={200}
                          value={vol}
                          onChange={(e) => {
                            const v = Number(e.target.value);
                            setPeerVolumes((prev) => ({ ...prev, [p.peer_id]: v }));
                            invoke("cmd_set_peer_volume", {
                              peerId: p.peer_id,
                              volume: v / 100,
                            }).catch(() => {});
                          }}
                        />
                        <span>{vol}%</span>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>

            <div className="voice-dock">
              <div className="mic-meter">
                <div
                  className="mic-meter-fill"
                  style={{ transform: `scaleX(${Math.min(1, micLevel * 1.4)})` }}
                />
              </div>
              <div className="dock-controls">
                <button
                  className={`icon-btn ${audio.muted ? "danger" : ""}`}
                  onClick={() => applyAudio({ muted: !audio.muted })}
                  title={audio.muted ? "Включить микрофон" : "Выключить микрофон"}
                >
                  {audio.muted ? <MicOff size={15} /> : <Mic size={15} />}
                </button>
                <button
                  className={`icon-btn ${audio.deafened ? "danger" : ""}`}
                  onClick={() => applyAudio({ deafened: !audio.deafened })}
                  title={audio.deafened ? "Включить звук" : "Отключить звук"}
                >
                  {audio.deafened ? <HeadphoneOff size={15} /> : <Headphones size={15} />}
                </button>
                <button
                  className={`icon-btn ${isStreaming ? "active" : ""}`}
                  onClick={() => (isStreaming ? stopShare() : setShareModal(true))}
                  title={isStreaming ? "Остановить демку" : "Демонстрация экрана"}
                >
                  {isStreaming ? <MonitorOff size={15} /> : <Monitor size={15} />}
                </button>
                <button
                  className="icon-btn danger"
                  onClick={handleLeave}
                  title="Выйти из комнаты"
                >
                  <LogOut size={15} />
                </button>
              </div>
            </div>
          </aside>

          <section className="main-col">
            {activeWatchMeta && watchingId && (
              <VideoPlayer
                streamerId={watchingId}
                streamerNick={activeWatchNick}
                meta={activeWatchMeta}
                onClose={() => toggleWatch(watchingId, false)}
              />
            )}

            {otherLiveStreams.map(([sid, meta]) => {
              const nick = peers.find((p) => p.peer_id === sid)?.nickname || "Участник";
              return (
                <div className="stream-banner" key={sid}>
                  <div className="video-meta">
                    <span className="live-dot" />
                    <span>{nick} транслирует экран</span>
                    <span className="mono-stat">
                      {meta.width}x{meta.height}
                    </span>
                    <span className="mono-stat">{meta.fps} FPS</span>
                  </div>
                  <button className="btn btn-primary" onClick={() => toggleWatch(sid, true)}>
                    Смотреть
                  </button>
                </div>
              );
            })}

            {error && (
              <div className="room-error-wrap">
                <div className="error-box error-dismiss">
                  <span>{error}</span>
                  <button
                    className="icon-btn"
                    onClick={() => setError(null)}
                    title="Скрыть ошибку"
                  >
                    <X size={13} />
                  </button>
                </div>
              </div>
            )}

            <div className="chat-wrap">
              <div className="chat-list">
                {messages.length === 0 ? (
                  <div className="chat-empty">Чат зашифрован E2EE (XChaCha20-Poly1305)</div>
                ) : (
                  messages.map((m) => (
                    <div className="chat-msg" key={m.id}>
                      <div className="chat-msg-head">
                        <span className="chat-nick">{m.sender_nick}</span>
                        <span className="chat-time">{formatTime(m.timestamp_ms)}</span>
                      </div>
                      <div className="chat-text">{m.text}</div>
                    </div>
                  ))
                )}
                <div ref={chatEndRef} />
              </div>

              <div className="chat-input-bar">
                <input
                  className="input"
                  value={chatInput}
                  onChange={(e) => setChatInput(e.target.value)}
                  onKeyDown={(e) =>
                    e.key === "Enter" && !e.nativeEvent.isComposing && handleSendChat()
                  }
                  placeholder="Сообщение в комнату..."
                />
                <button
                  className="btn btn-primary"
                  disabled={!chatInput.trim()}
                  onClick={handleSendChat}
                  title="Отправить"
                >
                  <Send size={14} />
                </button>
              </div>
            </div>
          </section>
        </main>
      )}

      {shareModal && (
        <div className="modal-backdrop" onClick={() => setShareModal(false)}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h3>Демонстрация экрана</h3>
              <button className="icon-btn" onClick={() => setShareModal(false)}>
                <X size={14} />
              </button>
            </div>
            <div className="grid-2">
              <div className="field">
                <label>Разрешение</label>
                <select
                  className="select mono"
                  value={shareRes}
                  onChange={(e) => setShareRes(e.target.value as "1080p" | "1440p" | "4k")}
                >
                  <option value="1080p">1920x1080</option>
                  <option value="1440p">2560x1440</option>
                  <option value="4k">3840x2160</option>
                </select>
              </div>
              <div className="field">
                <label>Частота кадров</label>
                <select
                  className="select mono"
                  value={shareFps}
                  onChange={(e) => setShareFps(Number(e.target.value) as 30 | 60)}
                >
                  <option value={60}>60 FPS</option>
                  <option value={30}>30 FPS</option>
                </select>
              </div>
            </div>
            <div className="field">
              <label>
                Битрейт: <span className="mono">{(shareBitrate / 1000).toFixed(0)} Mbps</span>
              </label>
              <input
                className="range"
                type="range"
                min={3000}
                max={25000}
                step={1000}
                value={shareBitrate}
                onChange={(e) => setShareBitrate(Number(e.target.value))}
              />
            </div>
            <button
              className="btn btn-primary"
              disabled={startingShare}
              onClick={startShare}
            >
              {startingShare
                ? "Запуск..."
                : `Начать трансляцию (${sysInfo?.video.encoder_h264 || "GPU"})`}
            </button>
          </div>
        </div>
      )}

      {settingsOpen && (
        <div className="modal-backdrop" onClick={() => setSettingsOpen(false)}>
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h3>Настройки голоса</h3>
              <button className="icon-btn" onClick={() => setSettingsOpen(false)}>
                <X size={14} />
              </button>
            </div>

            <div className="field">
              <label>Микрофон</label>
              <select
                className="select"
                value={audio.input_device || ""}
                onChange={(e) => applyAudio({ input_device: e.target.value || null })}
              >
                <option value="">Системный по умолчанию</option>
                {sysInfo?.audio_devices
                  .filter((d) => d.is_input)
                  .map((d, idx) => (
                    <option key={`${d.name}-${idx}`} value={d.name}>
                      {d.name}
                    </option>
                  ))}
              </select>
            </div>

            <div className="field">
              <label>Устройство вывода</label>
              <select
                className="select"
                value={audio.output_device || ""}
                onChange={(e) => applyAudio({ output_device: e.target.value || null })}
              >
                <option value="">Системный по умолчанию</option>
                {sysInfo?.audio_devices
                  .filter((d) => !d.is_input)
                  .map((d, idx) => (
                    <option key={`${d.name}-${idx}`} value={d.name}>
                      {d.name}
                    </option>
                  ))}
              </select>
            </div>

            <label className="toggle-row">
              <span>Шумоподавление RNNoise</span>
              <input
                type="checkbox"
                checked={audio.noise_suppression}
                onChange={(e) => applyAudio({ noise_suppression: e.target.checked })}
              />
            </label>

            <label className="toggle-row">
              <span>Push-to-Talk (~ или Mouse4)</span>
              <input
                type="checkbox"
                checked={audio.ptt_mode}
                onChange={(e) => applyAudio({ ptt_mode: e.target.checked })}
              />
            </label>

            <label className="toggle-row">
              <span>Приоритет голоса (IGL Ducking)</span>
              <input
                type="checkbox"
                checked={audio.priority_speaker}
                onChange={(e) => applyAudio({ priority_speaker: e.target.checked })}
              />
            </label>

            <label className="toggle-row">
              <span>Проверка микрофона (Loopback)</span>
              <input
                type="checkbox"
                checked={audio.loopback_test}
                onChange={(e) => applyAudio({ loopback_test: e.target.checked })}
              />
            </label>

            <div className="field">
              <label>
                Порог активации VAD:{" "}
                <span className="mono">{Math.round(audio.vad_threshold * 100)}%</span>
              </label>
              <input
                className="range"
                type="range"
                min={0.1}
                max={0.9}
                step={0.05}
                value={audio.vad_threshold}
                onChange={(e) => applyAudio({ vad_threshold: Number(e.target.value) })}
              />
            </div>
          </div>
        </div>
      )}

      <footer className="statusbar">
        <div className="status-left">
          <span className={`status-dot ${room ? "ok" : ""}`} />
          <span>{room ? "P2P QUIC E2EE" : "Ready"}</span>
          {sysInfo && (
            <span>
              GPU {sysInfo.video.vendor.toUpperCase()} ({sysInfo.video.encoder_h264})
            </span>
          )}
          <span>{audio.noise_suppression ? "RNNoise ON" : "RNNoise OFF"}</span>
        </div>
        <div>v1.0.0 / P2P / w3ritt</div>
      </footer>
    </div>
  );
}
