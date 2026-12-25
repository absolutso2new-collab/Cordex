import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Check,
  Copy,
  Download,
  FileText,
  Hash,
  HeadphoneOff,
  Headphones,
  LogOut,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  Paperclip,
  Phone,
  PhoneOff,
  Plus,
  Reply,
  Send,
  Settings,
  Square,
  Users,
  Volume2,
  X,
} from "lucide-react";
import {
  DEFAULT_AUDIO_SETTINGS,
  type AudioSettings,
  type ChatAttachment,
  type ChatMessage,
  type PeerInfo,
  type RecentRoom,
  type RoomSnapshot,
  type StreamMeta,
  type SystemInfo,
} from "./types";
import { VideoPlayer } from "./components/VideoPlayer";
import { VoiceNotePlayer } from "./components/VoiceNotePlayer";
import { ProfileMediaDrawer } from "./components/ProfileMediaDrawer";

const MAX_UPLOAD_BYTES = 16 * 1024 * 1024; // 16 MB inline E2EE attachment limit
const ALLOWED_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
  "image/avif",
]);

function isSafeImage(att: ChatAttachment | null | undefined): att is ChatAttachment {
  return Boolean(att && att.kind === "Image" && ALLOWED_IMAGE_MIMES.has(att.mime));
}

function initials(name: string): string {
  const clean = name.trim();
  if (!clean) return "CX";
  const parts = clean.split(/\s+/);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return clean.slice(0, 2).toUpperCase();
}

function avatarColorClass(seed: string): string {
  let h = 0;
  for (let i = 0; i < seed.length; i++) {
    h = (h * 31 + seed.charCodeAt(i)) | 0;
  }
  return `av-${Math.abs(h) % 6}`;
}

function formatTime(ms: number): string {
  const d = new Date(ms);
  return d.toLocaleTimeString("ru-RU", { hour: "2-digit", minute: "2-digit" });
}

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

function fileToBase64(file: Blob): Promise<string> {
  if (file.size === 0) return Promise.resolve("");
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const res = typeof reader.result === "string" ? reader.result : "";
      const idx = res.indexOf(",");
      resolve(idx >= 0 ? res.slice(idx + 1) : res);
    };
    reader.onerror = () => reject(new Error("Не удалось прочитать файл"));
    reader.onabort = () => reject(new Error("Чтение файла прервано"));
    reader.readAsDataURL(file);
  });
}

function inferImageMime(file: File): string {
  const raw = (file.type || "").split(";")[0].trim().toLowerCase();
  if (raw) return raw;
  const ext = file.name.split(".").pop()?.toLowerCase() || "";
  if (ext === "png") return "image/png";
  if (ext === "jpg" || ext === "jpeg") return "image/jpeg";
  if (ext === "webp") return "image/webp";
  if (ext === "gif") return "image/gif";
  if (ext === "avif") return "image/avif";
  return "application/octet-stream";
}

function capMessageAttachments(list: ChatMessage[]): ChatMessage[] {
  const MAX_MEM_B64 = 24 * 1024 * 1024;
  let total = 0;
  for (const m of list) {
    if (m.attachment) total += m.attachment.data_b64.length;
  }
  if (total <= MAX_MEM_B64) return list;
  const out = list.slice();
  for (let i = 0; i < out.length && total > MAX_MEM_B64; i++) {
    const att = out[i].attachment;
    if (att) {
      total -= att.data_b64.length;
      out[i] = {
        ...out[i],
        text: out[i].text || "[вложение выгружено]",
        attachment: null,
      };
    }
  }
  return out;
}

export default function App() {
  const [sysInfo, setSysInfo] = useState<SystemInfo | null>(null);
  const [audio, setAudio] = useState<AudioSettings>(DEFAULT_AUDIO_SETTINGS);
  const audioRef = useRef<AudioSettings>(DEFAULT_AUDIO_SETTINGS);

  const [mode, setMode] = useState<"create" | "join">("create");
  const [nickname, setNickname] = useState(() => localStorage.getItem("cordex_nick") || "w3ritt");
  const [roomName, setRoomName] = useState("Squad");
  const [joinCode, setJoinCode] = useState("");
  const [recentRooms, setRecentRooms] = useState<RecentRoom[]>(() => {
    try {
      const raw = localStorage.getItem("cordex_recent");
      return raw ? (JSON.parse(raw) as RecentRoom[]) : [];
    } catch {
      return [];
    }
  });
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const toastTimerRef = useRef<number | null>(null);

  const [room, setRoom] = useState<RoomSnapshot | null>(null);
  const roomRef = useRef<RoomSnapshot | null>(null);
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [chatInput, setChatInput] = useState("");
  const [replyTo, setReplyTo] = useState<ChatMessage | null>(null);
  const replyToRef = useRef<ChatMessage | null>(null);
  const [pendingAttachment, setPendingAttachment] = useState<ChatAttachment | null>(null);
  const attachReqIdRef = useRef(0);
  const [dragOver, setDragOver] = useState(false);
  const dragCounterRef = useRef(0);
  const [lightboxSrc, setLightboxSrc] = useState<string | null>(null);

  const [recording, setRecording] = useState(false);
  const [recSec, setRecSec] = useState(0);
  const recReqIdRef = useRef(0);
  const recorderRef = useRef<MediaRecorder | null>(null);
  const recChunksRef = useRef<Blob[]>([]);
  const recStartRef = useRef<number>(0);
  const recIntervalRef = useRef<number | null>(null);

  const [copied, setCopied] = useState(false);
  const copiedTimerRef = useRef<number | null>(null);
  const [showMembers, setShowMembers] = useState(true);
  const [inVoice, setInVoice] = useState(false);
  const voiceBusyRef = useRef(false);
  const voiceOpIdRef = useRef(0);
  const audioSyncingRef = useRef(false);
  const audioDirtyRef = useRef(false);
  const [activeDmPeerId, setActiveDmPeerId] = useState<string | null>(null);
  const activeDmPeerIdRef = useRef<string | null>(null);
  const [unreadDms, setUnreadDms] = useState<Record<string, number>>({});
  const [unreadPublic, setUnreadPublic] = useState(0);
  const [profileOpen, setProfileOpen] = useState(false);
  const [roomModalOpen, setRoomModalOpen] = useState(false);

  const [streams, setStreams] = useState<Record<string, StreamMeta>>({});
  const [watchingId, setWatchingId] = useState<string | null>(null);
  const [isStreaming, setIsStreaming] = useState(false);
  const [startingShare, setStartingShare] = useState(false);
  const startingShareRef = useRef(false);
  const shareOpIdRef = useRef(0);
  const [shareModal, setShareModal] = useState(false);
  const [shareRes, setShareRes] = useState<"1080p" | "1440p" | "4k">("1080p");
  const [shareFps, setShareFps] = useState<30 | 60>(60);
  const [shareBitrate, setShareBitrate] = useState(12000);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [selectedPeer, setSelectedPeer] = useState<string | null>(null);
  const [peerVolumes, setPeerVolumes] = useState<Record<string, number>>({});
  const [micLevel, setMicLevel] = useState(0);

  const chatEndRef = useRef<HTMLDivElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const showToast = (msg: string) => {
    setToast(msg);
    if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
    toastTimerRef.current = window.setTimeout(() => setToast(null), 2400);
  };

  const setReplySynced = (msg: ChatMessage | null) => {
    replyToRef.current = msg;
    setReplyTo(msg);
  };

  const stopRecordingStream = () => {
    recReqIdRef.current++;
    if (recIntervalRef.current) {
      window.clearInterval(recIntervalRef.current);
      recIntervalRef.current = null;
    }
    const mr = recorderRef.current;
    if (mr) {
      mr.onstop = null;
      mr.ondataavailable = null;
      mr.onerror = null;
      if (mr.state !== "inactive") {
        try {
          mr.stop();
        } catch {
          // ignore
        }
      }
      mr.stream.getTracks().forEach((t) => t.stop());
      recorderRef.current = null;
    }
    recChunksRef.current = [];
    setRecording(false);
    setRecSec(0);
  };

  const setActiveDmSynced = (id: string | null) => {
    activeDmPeerIdRef.current = id;
    setActiveDmPeerId(id);
    setReplySynced(null);
    setChatInput("");
    attachReqIdRef.current++;
    setPendingAttachment(null);
    if (id) {
      setUnreadDms((prev) => {
        if (!prev[id]) return prev;
        const copy = { ...prev };
        delete copy[id];
        return copy;
      });
    } else {
      setUnreadPublic(0);
    }
  };

  const resetRoomState = () => {
    stopRecordingStream();
    attachReqIdRef.current++;
    dragCounterRef.current = 0;
    voiceOpIdRef.current++;
    voiceBusyRef.current = false;
    shareOpIdRef.current++;
    startingShareRef.current = false;
    if (copiedTimerRef.current) {
      window.clearTimeout(copiedTimerRef.current);
      copiedTimerRef.current = null;
    }
    roomRef.current = null;
    activeDmPeerIdRef.current = null;
    setRoom(null);
    setPeers([]);
    setMessages([]);
    setChatInput("");
    setCopied(false);
    setReplySynced(null);
    setPendingAttachment(null);
    setLightboxSrc(null);
    setDragOver(false);
    setStreams({});
    setWatchingId(null);
    setIsStreaming(false);
    setStartingShare(false);
    setShareModal(false);
    setRoomModalOpen(false);
    setInVoice(false);
    setActiveDmPeerId(null);
    setUnreadDms({});
    setProfileOpen(false);
    setSelectedPeer(null);
    setPeerVolumes({});
    setUnreadPublic(0);
    setMicLevel(0);
  };

  const saveRecentRoom = (name: string, code: string) => {
    setRecentRooms((prev) => {
      const next = [{ name, code }, ...prev.filter((r) => r.code !== code)].slice(0, 6);
      try {
        localStorage.setItem("cordex_recent", JSON.stringify(next));
      } catch {
        // ignore
      }
      return next;
    });
  };

  useEffect(() => {
    invoke<SystemInfo>("get_system_info")
      .then(setSysInfo)
      .catch(() => {});
    return () => {
      if (copiedTimerRef.current) window.clearTimeout(copiedTimerRef.current);
      if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
      stopRecordingStream();
    };
  }, []);

  useEffect(() => {
    const unsubs: Array<() => void> = [];
    let cancelled = false;

    const bind = async () => {
      const reg = [
        listen<PeerInfo>("cordex://peer-joined", (e) => {
          if (!roomRef.current) return;
          setPeers((prev) =>
            prev.some((p) => p.peer_id === e.payload.peer_id)
              ? prev.map((p) => (p.peer_id === e.payload.peer_id ? e.payload : p))
              : [...prev, e.payload]
          );
        }),
        listen<PeerInfo>("cordex://peer-updated", (e) => {
          if (!roomRef.current) return;
          setPeers((prev) =>
            prev.map((p) => (p.peer_id === e.payload.peer_id ? e.payload : p))
          );
        }),
        listen<string>("cordex://peer-left", (e) => {
          if (!roomRef.current) return;
          setPeers((prev) => prev.filter((p) => p.peer_id !== e.payload));
          setStreams((prev) => {
            const copy = { ...prev };
            delete copy[e.payload];
            return copy;
          });
          setWatchingId((cur) => (cur === e.payload ? null : cur));
          if (activeDmPeerIdRef.current === e.payload) {
            setActiveDmSynced(null);
          }
          setSelectedPeer((cur) => (cur === e.payload ? null : cur));
          setPeerVolumes((prev) => {
            if (!(e.payload in prev)) return prev;
            const copy = { ...prev };
            delete copy[e.payload];
            return copy;
          });
          setUnreadDms((prev) => {
            if (!prev[e.payload]) return prev;
            const copy = { ...prev };
            delete copy[e.payload];
            return copy;
          });
        }),
        listen<ChatMessage>("cordex://chat", (e) => {
          if (!roomRef.current) return;
          setMessages((prev) => capMessageAttachments([...prev.slice(-199), e.payload]));
          const myId = roomRef.current?.my_peer_id;
          if (
            myId &&
            e.payload.target_peer_id === myId &&
            e.payload.sender_id !== myId &&
            e.payload.sender_id !== activeDmPeerIdRef.current
          ) {
            setUnreadDms((prev) => ({
              ...prev,
              [e.payload.sender_id]: (prev[e.payload.sender_id] || 0) + 1,
            }));
          } else if (
            myId &&
            e.payload.target_peer_id === null &&
            e.payload.sender_id !== myId &&
            activeDmPeerIdRef.current !== null
          ) {
            setUnreadPublic((c) => c + 1);
          }
        }),
        listen<{ peer_id: string; meta: StreamMeta | null }>("cordex://stream-announced", (e) => {
          if (!roomRef.current) return;
          setStreams((prev) => {
            const copy = { ...prev };
            if (e.payload.meta) copy[e.payload.peer_id] = e.payload.meta;
            else delete copy[e.payload.peer_id];
            return copy;
          });
          if (!e.payload.meta) {
            setWatchingId((cur) => (cur === e.payload.peer_id ? null : cur));
            if (e.payload.peer_id === roomRef.current?.my_peer_id) {
              setIsStreaming(false);
            }
          }
        }),
        listen<{ speaking: boolean; level: number }>("cordex://mic-telemetry", (e) => {
          if (!roomRef.current) return;
          setMicLevel(e.payload.level);
        }),
        listen<string>("cordex://disconnected", (e) => {
          if (!roomRef.current) return;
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

  const lastVisibleMessageId = (() => {
    if (!room) return 0;
    for (let i = messages.length - 1; i >= 0; i--) {
      const m = messages[i];
      if (!activeDmPeerId) {
        if (m.target_peer_id === null) return m.id;
      } else if (
        (m.sender_id === room.my_peer_id && m.target_peer_id === activeDmPeerId) ||
        (m.sender_id === activeDmPeerId && m.target_peer_id === room.my_peer_id)
      ) {
        return m.id;
      }
    }
    return 0;
  })();

  useEffect(() => {
    chatEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [lastVisibleMessageId, activeDmPeerId]);

  // Global Ctrl+V paste for screenshots/files when inside a room
  useEffect(() => {
    if (!room) return;
    const onGlobalPaste = (e: ClipboardEvent) => {
      if (shareModal || settingsOpen || lightboxSrc || roomModalOpen) return;
      const target = e.target as HTMLElement | null;
      if (target && target.classList.contains("composer-input")) return;
      const items = e.clipboardData?.items;
      if (items) {
        for (let i = 0; i < items.length; i++) {
          if (items[i].kind === "file") {
            const f = items[i].getAsFile();
            if (f) {
              e.preventDefault();
              attachFileBlob(f);
              return;
            }
          }
        }
      }
      const fallbackFile = e.clipboardData?.files?.[0];
      if (fallbackFile) {
        e.preventDefault();
        attachFileBlob(fallbackFile);
      }
    };
    window.addEventListener("paste", onGlobalPaste);
    return () => window.removeEventListener("paste", onGlobalPaste);
  }, [room, shareModal, settingsOpen, lightboxSrc, roomModalOpen]);

  useEffect(() => {
    if (!shareModal && !settingsOpen && !lightboxSrc && !roomModalOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (!startingShareRef.current) setShareModal(false);
        setSettingsOpen(false);
        setLightboxSrc(null);
        if (!busyRef.current) setRoomModalOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [shareModal, settingsOpen, lightboxSrc, roomModalOpen]);

  const applyAudio = async (patch: Partial<AudioSettings>) => {
    const next = { ...audioRef.current, ...patch };
    audioRef.current = next;
    setAudio(next);
    // Coalesce rapid audio updates (VAD slider / PTT) so out-of-order IPC cannot overwrite state
    audioDirtyRef.current = true;
    if (audioSyncingRef.current) return;
    audioSyncingRef.current = true;
    try {
      while (audioDirtyRef.current) {
        audioDirtyRef.current = false;
        await invoke("cmd_update_audio", { settings: audioRef.current }).catch(() => {});
      }
    } finally {
      audioSyncingRef.current = false;
    }
  };

  useEffect(() => {
    if (!audio.ptt_mode || !room || !inVoice) return;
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
      if (e.button === 3) {
        e.preventDefault();
        setPtt(true);
      }
    };
    const onMouseUp = (e: MouseEvent) => {
      if (e.button === 3) {
        e.preventDefault();
        setPtt(false);
      }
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
  }, [audio.ptt_mode, room, inVoice]);

  const joinByCodeDirect = async (code: string) => {
    if (busyRef.current || !code.trim()) return;
    busyRef.current = true;
    setError(null);
    setBusy(true);
    const nick = nickname.trim() || "Guest";
    localStorage.setItem("cordex_nick", nick);
    try {
      const snap = await invoke<RoomSnapshot>("cmd_join_room", {
        inviteCode: code.trim(),
        nickname: nick,
      });
      resetRoomState();
      setRoomModalOpen(false);
      roomRef.current = snap;
      setRoom(snap);
      setPeers(snap.peers);
      setMessages(capMessageAttachments(snap.messages));
      saveRecentRoom(snap.room_name, snap.invite_code);
    } catch (e) {
      setError(String(e));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const handleEnterRoom = async () => {
    if (busyRef.current || (mode === "join" && !joinCode.trim())) return;
    if (mode === "join") {
      await joinByCodeDirect(joinCode);
      return;
    }
    busyRef.current = true;
    setError(null);
    setBusy(true);
    const nick = nickname.trim() || "Guest";
    localStorage.setItem("cordex_nick", nick);
    try {
      const snap = await invoke<RoomSnapshot>("cmd_host_room", {
        roomName: roomName.trim() || "Squad",
        nickname: nick,
      });
      resetRoomState();
      setRoomModalOpen(false);
      roomRef.current = snap;
      setRoom(snap);
      setPeers(snap.peers);
      setMessages(capMessageAttachments(snap.messages));
    } catch (e) {
      setError(String(e));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const handleLeave = async () => {
    await invoke("cmd_leave_room").catch(() => {});
    resetRoomState();
    setError(null);
  };

  const toggleVoiceCall = async () => {
    if (voiceBusyRef.current || !roomRef.current) return;
    voiceBusyRef.current = true;
    const opId = ++voiceOpIdRef.current;
    const startCode = roomRef.current.invite_code;
    setError(null);
    try {
      if (inVoice) {
        await invoke("cmd_leave_voice").catch(() => {});
        if (voiceOpIdRef.current === opId && roomRef.current?.invite_code === startCode) {
          setInVoice(false);
          setMicLevel(0);
        }
      } else {
        await invoke("cmd_join_voice");
        if (voiceOpIdRef.current === opId && roomRef.current?.invite_code === startCode) {
          setInVoice(true);
        }
      }
    } catch (e) {
      if (voiceOpIdRef.current === opId && roomRef.current?.invite_code === startCode) {
        setError(String(e));
      }
    } finally {
      if (voiceOpIdRef.current === opId) {
        voiceBusyRef.current = false;
      }
    }
  };

  const attachFileBlob = async (file: File) => {
    if (file.size > MAX_UPLOAD_BYTES) {
      setError(`Файл слишком большой (лимит ${formatBytes(MAX_UPLOAD_BYTES)})`);
      return;
    }
    const reqId = ++attachReqIdRef.current;
    try {
      const b64 = await fileToBase64(file);
      if (reqId !== attachReqIdRef.current || !roomRef.current) return;
      const mime = inferImageMime(file);
      const isImg = ALLOWED_IMAGE_MIMES.has(mime);
      setPendingAttachment({
        kind: isImg ? "Image" : "File",
        name: file.name || (isImg ? "screenshot.png" : "file.bin"),
        mime,
        size: file.size,
        data_b64: b64,
        duration_ms: null,
      });
      setError(null);
    } catch (e) {
      if (reqId === attachReqIdRef.current) setError(String(e));
    }
  };

  const handlePaste = async (e: React.ClipboardEvent) => {
    const items = e.clipboardData?.items;
    if (items) {
      for (let i = 0; i < items.length; i++) {
        const it = items[i];
        if (it.kind === "file") {
          const f = it.getAsFile();
          if (f) {
            e.preventDefault();
            await attachFileBlob(f);
            return;
          }
        }
      }
    }
    const fallbackFile = e.clipboardData?.files?.[0];
    if (fallbackFile) {
      e.preventDefault();
      await attachFileBlob(fallbackFile);
    }
  };

  const handleDrop = async (e: React.DragEvent) => {
    e.preventDefault();
    dragCounterRef.current = 0;
    setDragOver(false);
    const f = e.dataTransfer?.files?.[0];
    if (f) {
      await attachFileBlob(f);
    }
  };

  const toggleVoiceNoteRecord = async () => {
    if (recording) {
      const mr = recorderRef.current;
      if (mr && mr.state !== "inactive") {
        mr.stop();
      }
      return;
    }
    if (recorderRef.current || !roomRef.current) return;
    const reqId = ++recReqIdRef.current;
    const startRoomCode = roomRef.current.invite_code;
    let stream: MediaStream | null = null;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      if (reqId !== recReqIdRef.current || roomRef.current?.invite_code !== startRoomCode) {
        stream.getTracks().forEach((t) => t.stop());
        return;
      }
      const mime = MediaRecorder.isTypeSupported("audio/webm;codecs=opus")
        ? "audio/webm;codecs=opus"
        : MediaRecorder.isTypeSupported("audio/webm")
        ? "audio/webm"
        : "";
      const mr = mime
        ? new MediaRecorder(stream, { mimeType: mime })
        : new MediaRecorder(stream);
      const actualMime = mr.mimeType || mime || "audio/webm";
      const startTargetPeerId = activeDmPeerIdRef.current;
      const startReplyId = replyToRef.current?.id ?? null;
      recChunksRef.current = [];
      recStartRef.current = Date.now();
      mr.onerror = () => {
        stopRecordingStream();
        setError("Ошибка записи голосового сообщения");
      };
      let recBytes = 0;
      mr.ondataavailable = (ev) => {
        if (ev.data.size > 0) {
          recBytes += ev.data.size;
          recChunksRef.current.push(ev.data);
          if (recBytes > MAX_UPLOAD_BYTES && mr.state !== "inactive") {
            try {
              mr.stop();
            } catch {
              // ignore
            }
          }
        }
      };
      mr.onstop = async () => {
        const durationMs = Math.max(300, Date.now() - recStartRef.current);
        const blob = new Blob(recChunksRef.current, { type: actualMime });
        recChunksRef.current = [];
        stopRecordingStream();
        if (blob.size < 200 || roomRef.current?.invite_code !== startRoomCode) return;
        if (blob.size > MAX_UPLOAD_BYTES) {
          setError("Голосовое сообщение слишком длинное");
          return;
        }
        try {
          const b64 = await fileToBase64(blob);
          if (roomRef.current?.invite_code !== startRoomCode) return;
          await invoke("cmd_send_chat", {
            text: "",
            targetPeerId: startTargetPeerId,
            replyTo: startReplyId,
            attachment: {
              kind: "Voice",
              name: "voice.webm",
              mime: actualMime,
              size: blob.size,
              data_b64: b64,
              duration_ms: durationMs,
            },
          });
          if (replyToRef.current?.id === startReplyId) {
            setReplySynced(null);
          }
        } catch (err) {
          setError(String(err));
        }
      };
      recorderRef.current = mr;
      mr.start(150);
      setRecording(true);
      setRecSec(0);
      recIntervalRef.current = window.setInterval(() => {
        setRecSec(Math.floor((Date.now() - recStartRef.current) / 1000));
      }, 250);
    } catch {
      if (stream) stream.getTracks().forEach((t) => t.stop());
      if (reqId === recReqIdRef.current) {
        setError("Нет доступа к микрофону для записи голосового");
      }
    }
  };

  const handleSendChat = async () => {
    const text = chatInput.trim();
    const att = pendingAttachment;
    if ((!text && !att) || !roomRef.current) return;
    const startRoomCode = roomRef.current.invite_code;
    const startDm = activeDmPeerIdRef.current;
    setChatInput("");
    setPendingAttachment(null);
    const prevReply = replyToRef.current;
    const replyId = prevReply?.id ?? null;
    setReplySynced(null);
    try {
      await invoke("cmd_send_chat", {
        text,
        targetPeerId: startDm,
        replyTo: replyId,
        attachment: att,
      });
    } catch (e) {
      if (
        roomRef.current?.invite_code === startRoomCode &&
        activeDmPeerIdRef.current === startDm
      ) {
        setChatInput((cur) => cur || text);
        setPendingAttachment((cur) => cur ?? att);
        if (!replyToRef.current) setReplySynced(prevReply);
      }
      setError(String(e));
    }
  };

  const saveAttachment = async (att: ChatAttachment) => {
    try {
      const saved = await invoke<string>("cmd_save_attachment", {
        name: att.name,
        dataB64: att.data_b64,
      });
      showToast(`Сохранено: ${saved}`);
    } catch (e) {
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

  const copyText = (txt: string) => {
    navigator.clipboard
      .writeText(txt)
      .then(() => showToast("Скопировано в буфер обмена"))
      .catch(() => {});
  };

  const startShare = async () => {
    if (startingShareRef.current || !roomRef.current) return;
    startingShareRef.current = true;
    const opId = ++shareOpIdRef.current;
    const startRoomCode = roomRef.current.invite_code;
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
      if (!activeRoom || activeRoom.invite_code !== startRoomCode) return;
      setIsStreaming(true);
      setShareModal(false);
      setStreams((prev) => ({ ...prev, [activeRoom.my_peer_id]: meta }));
      setWatchingId(activeRoom.my_peer_id);
    } catch (e) {
      if (shareOpIdRef.current === opId && roomRef.current?.invite_code === startRoomCode) {
        setError(String(e));
      }
    } finally {
      if (shareOpIdRef.current === opId) {
        startingShareRef.current = false;
        setStartingShare(false);
      }
    }
  };

  const stopShare = async () => {
    await invoke("cmd_stop_screen_share").catch(() => {});
    setIsStreaming(false);
    const myId = roomRef.current?.my_peer_id;
    if (myId) {
      setStreams((prev) => {
        const copy = { ...prev };
        delete copy[myId];
        return copy;
      });
      setWatchingId((cur) => (cur === myId ? null : cur));
    }
  };

  const toggleWatch = async (streamerId: string, watch: boolean) => {
    const startRoomCode = roomRef.current?.invite_code;
    if (!startRoomCode) return;
    if (watch && watchingId && watchingId !== streamerId) {
      await invoke("cmd_watch_stream", { streamerId: watchingId, watch: false }).catch(
        () => {}
      );
    }
    await invoke("cmd_watch_stream", { streamerId, watch }).catch(() => {});
    if (roomRef.current?.invite_code !== startRoomCode) return;
    setWatchingId((cur) => (watch ? streamerId : cur === streamerId ? null : cur));
  };

  const activeWatchMeta = watchingId ? streams[watchingId] : null;
  const activeWatchNick =
    peers.find((p) => p.peer_id === watchingId)?.nickname || "Screen";
  const otherLiveStreams = Object.entries(streams).filter(([id]) => id !== watchingId);

  const activeDmPeer = activeDmPeerId
    ? peers.find((p) => p.peer_id === activeDmPeerId) ?? null
    : null;
  const voicePeers = peers.filter((p) => p.in_voice);
  const visibleMessages = messages.filter((m) => {
    if (!room) return false;
    if (!activeDmPeerId) return m.target_peer_id === null;
    return (
      (m.sender_id === room.my_peer_id && m.target_peer_id === activeDmPeerId) ||
      (m.sender_id === activeDmPeerId && m.target_peer_id === room.my_peer_id)
    );
  });

  return (
    <div className="app-root">
      <div className="app-body">
        {/* 1. Leftmost Server / Room Rail */}
        <nav className="server-rail" aria-label="Комнаты">
          <button
            className={`rail-btn ${!room ? "active" : ""}`}
            onClick={() => room && handleLeave()}
            title="Cordex — Главная"
          >
            <svg width="20" height="20" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <path
                d="M11.5 3.5A5.5 5.5 0 1 0 11.5 12.5"
                stroke="#ECEEF2"
                strokeWidth="2.2"
                strokeLinecap="round"
              />
              <circle cx="11.5" cy="8" r="1.8" fill="#A9B8FF" />
            </svg>
          </button>

          <div className="rail-sep" />

          {room && (
            <button className="rail-btn active" title={room.room_name}>
              {initials(room.room_name)}
            </button>
          )}

          {recentRooms
            .filter((r) => !room || r.code !== room.invite_code)
            .map((r) => (
              <button
                key={r.code}
                className="rail-btn"
                disabled={busy}
                title={`Подключиться: ${r.name}`}
                onClick={() => joinByCodeDirect(r.code)}
              >
                {initials(r.name)}
              </button>
            ))}

          <button
            className="rail-btn"
            title="Создать или войти в комнату"
            onClick={() => {
              setError(null);
              if (room) setRoomModalOpen(true);
            }}
          >
            <Plus size={18} />
          </button>

          <div className="rail-spacer" />

          <button
            className="rail-btn"
            title="Настройки голоса"
            onClick={() => setSettingsOpen(true)}
          >
            <Settings size={18} />
          </button>
        </nav>

        {!room ? (
          <main className="lobby-wrap">
            <div className="lobby-card">
              <div className="lobby-head">
                <svg width="24" height="24" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                  <path
                    d="M11.5 3.5A5.5 5.5 0 1 0 11.5 12.5"
                    stroke="#ECEEF2"
                    strokeWidth="2.2"
                    strokeLinecap="round"
                  />
                  <circle cx="11.5" cy="8" r="1.8" fill="#4F67E8" />
                </svg>
                <span className="lobby-title">Cordex</span>
              </div>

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
          <>
            {/* 2. Channel & Voice Sidebar */}
            <aside className="channel-sidebar">
              <div className="room-header">
                <span className="room-header-name">{room.room_name}</span>
                <div className="voice-strip-actions">
                  <button className="btn" onClick={copyInvite} title="Копировать код приглашения">
                    {copied ? <Check size={13} /> : <Copy size={13} />}
                    <span>{copied ? "Скопировано" : "Код"}</span>
                  </button>
                  <button
                    className="icon-btn danger"
                    onClick={handleLeave}
                    title="Выйти из комнаты"
                  >
                    <LogOut size={14} />
                  </button>
                </div>
              </div>

              <div className="channel-list">
                <div className="channel-group">
                  <div className="channel-group-title">Текстовые каналы</div>
                  <button
                    className={`channel-item ${activeDmPeerId === null ? "active" : ""}`}
                    onClick={() => setActiveDmSynced(null)}
                  >
                    <Hash size={15} />
                    <span>общий</span>
                    {unreadPublic > 0 && <span className="live-tag">{unreadPublic}</span>}
                  </button>
                </div>

                {peers.some((p) => p.peer_id !== room.my_peer_id) && (
                  <div className="channel-group">
                    <div className="channel-group-title">Личные чаты</div>
                    {peers
                      .filter((p) => p.peer_id !== room.my_peer_id)
                      .map((p) => {
                        const unread = unreadDms[p.peer_id] || 0;
                        return (
                          <button
                            key={p.peer_id}
                            className={`channel-item ${activeDmPeerId === p.peer_id ? "active" : ""}`}
                            onClick={() => setActiveDmSynced(p.peer_id)}
                          >
                            <span className={`avatar sm ${avatarColorClass(p.nickname)}`}>
                              {initials(p.nickname)}
                            </span>
                            <span className="member-name">{p.nickname}</span>
                            {unread > 0 && <span className="live-tag">{unread}</span>}
                          </button>
                        );
                      })}
                  </div>
                )}

                <div className="channel-group">
                  <div className="channel-group-title">Голосовой канал</div>
                  <button
                    className={`channel-item ${inVoice ? "active" : ""}`}
                    onClick={() => !inVoice && toggleVoiceCall()}
                    title={inVoice ? "Вы в голосовом канале" : "Войти в голосовой канал"}
                  >
                    <Volume2 size={15} />
                    <span>Голосовая ({voicePeers.length})</span>
                  </button>
                  {voicePeers.length > 0 && (
                    <div className="voice-roster">
                      {voicePeers.map((p) => {
                        const hasStream = Boolean(streams[p.peer_id]);
                        return (
                          <div
                            className="voice-member"
                            key={p.peer_id}
                            onClick={() =>
                              hasStream && toggleWatch(p.peer_id, watchingId !== p.peer_id)
                            }
                          >
                            <span
                              className={`avatar sm ${avatarColorClass(p.nickname)} ${
                                p.speaking ? "speaking" : ""
                              }`}
                            >
                              {initials(p.nickname)}
                            </span>
                            <span className="member-name">{p.nickname}</span>
                            {hasStream && <span className="live-tag">LIVE</span>}
                            {p.muted && <MicOff size={12} />}
                            {p.deafened && <HeadphoneOff size={12} />}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              </div>

              {/* Voice Connection Strip (only shown when actually in voice call) */}
              {inVoice && (
                <div className="voice-status-strip">
                  <div className="voice-status-text">
                    <span className="voice-status-ok">Голос подключён</span>
                    <span className="voice-status-sub">Шифрование E2EE</span>
                  </div>
                  <div className="voice-strip-actions">
                    <button
                      className={`icon-btn ${isStreaming ? "active" : ""}`}
                      onClick={() => (isStreaming ? stopShare() : setShareModal(true))}
                      title={isStreaming ? "Остановить демку" : "Демонстрация экрана"}
                    >
                      {isStreaming ? <MonitorOff size={15} /> : <Monitor size={15} />}
                    </button>
                    <button
                      className="icon-btn danger"
                      onClick={toggleVoiceCall}
                      title="Выйти из голосового звонка"
                    >
                      <PhoneOff size={15} />
                    </button>
                  </div>
                </div>
              )}

              {/* User Profile Dock */}
              <div className="user-dock">
                {inVoice && (
                  <div className="mic-meter">
                    <div
                      className="mic-meter-fill"
                      style={{ transform: `scaleX(${Math.min(1, micLevel * 1.4)})` }}
                    />
                  </div>
                )}
                <div className="user-dock-row">
                  <div className="user-dock-id">
                    <span className={`avatar sm ${avatarColorClass(nickname)}`}>
                      {initials(nickname)}
                      <span className="online-dot" />
                    </span>
                    <span className="user-dock-name">{nickname}</span>
                  </div>
                  <div className="user-dock-controls">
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
                      className="icon-btn"
                      onClick={() => setSettingsOpen(true)}
                      title="Настройки"
                    >
                      <Settings size={15} />
                    </button>
                  </div>
                </div>
              </div>
            </aside>

            {/* 3. Center Stage + Chat */}
            <section className="center-col">
              <header className="channel-header">
                <div className="channel-header-left">
                  <button
                    className="header-profile-btn"
                    onClick={() => setProfileOpen((v) => !v)}
                    title="Открыть профиль и историю медиа (фото, файлы, голосовые, ссылки)"
                  >
                    {activeDmPeer ? (
                      <>
                        <span className={`avatar sm ${avatarColorClass(activeDmPeer.nickname)}`}>
                          {initials(activeDmPeer.nickname)}
                        </span>
                        <span className="channel-header-title">{activeDmPeer.nickname}</span>
                        <span className="channel-header-sub">
                          {activeDmPeer.in_voice ? "в звонке" : "в сети"}
                        </span>
                      </>
                    ) : (
                      <>
                        <Hash size={16} />
                        <span className="channel-header-title">общий</span>
                        <span className="channel-header-sub">
                          Профиль, фото, файлы и ссылки
                        </span>
                      </>
                    )}
                  </button>
                </div>
                <div className="channel-header-right">
                  {toast && <span className="mono-stat">{toast}</span>}
                  <button
                    className={`btn ${inVoice ? "btn-danger" : "btn-primary"}`}
                    onClick={toggleVoiceCall}
                    title={inVoice ? "Завершить звонок" : "Позвонить"}
                  >
                    {inVoice ? <PhoneOff size={14} /> : <Phone size={14} />}
                    <span>{inVoice ? "Завершить" : "Позвонить"}</span>
                  </button>
                  <button
                    className={`icon-btn ${showMembers && !profileOpen ? "active" : ""}`}
                    onClick={() => {
                      setProfileOpen(false);
                      setShowMembers((v) => !v);
                    }}
                    title="Список участников"
                  >
                    <Users size={15} />
                  </button>
                </div>
              </header>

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

              <div
                className={`chat-wrap ${dragOver ? "drag-over" : ""}`}
                onDragEnter={(e) => {
                  if (e.dataTransfer?.types.includes("Files")) {
                    dragCounterRef.current++;
                    setDragOver(true);
                  }
                }}
                onDragOver={(e) => {
                  e.preventDefault();
                }}
                onDragLeave={(e) => {
                  if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                    dragCounterRef.current = 0;
                    setDragOver(false);
                  }
                }}
                onDrop={handleDrop}
              >
                <div className="chat-list">
                  {visibleMessages.length === 0 ? (
                    <div className="chat-welcome">
                      <h3>
                        {activeDmPeer
                          ? `Личный чат с ${activeDmPeer.nickname}`
                          : `Добро пожаловать в ${room.room_name}`}
                      </h3>
                      <span>
                        Сквозное шифрование XChaCha20-Poly1305. Перетащи файл, вставь скриншот по
                        Ctrl+V или запиши голосовое.
                      </span>
                    </div>
                  ) : (
                    visibleMessages.map((m) => {
                      const replied =
                        m.reply_to !== null
                          ? visibleMessages.find((x) => x.id === m.reply_to)
                          : null;
                      const showImage = isSafeImage(m.attachment);
                      return (
                        <div className="msg-row" key={m.id}>
                          <span className={`avatar ${avatarColorClass(m.sender_nick)}`}>
                            {initials(m.sender_nick)}
                          </span>
                          <div className="msg-body">
                            {replied && (
                              <div className="msg-reply-ref">
                                {replied.sender_nick}:{" "}
                                {replied.text || replied.attachment?.name || "Вложение"}
                              </div>
                            )}
                            <div className="msg-head">
                              <span className="msg-author">{m.sender_nick}</span>
                              <span className="msg-time">{formatTime(m.timestamp_ms)}</span>
                            </div>
                            {m.text && <div className="msg-text">{m.text}</div>}

                            {showImage && m.attachment && (
                              <div>
                                <img
                                  className="msg-image"
                                  src={`data:${m.attachment.mime};base64,${m.attachment.data_b64}`}
                                  alt={m.attachment.name}
                                  onClick={() =>
                                    setLightboxSrc(
                                      `data:${m.attachment!.mime};base64,${m.attachment!.data_b64}`
                                    )
                                  }
                                />
                              </div>
                            )}

                            {m.attachment?.kind === "Voice" && (
                              <VoiceNotePlayer
                                mime={m.attachment.mime}
                                dataB64={m.attachment.data_b64}
                                durationMs={m.attachment.duration_ms}
                              />
                            )}

                            {m.attachment && !showImage && m.attachment.kind !== "Voice" && (
                              <div className="file-card">
                                <FileText size={20} />
                                <div className="file-meta">
                                  <span className="file-name">{m.attachment.name}</span>
                                  <span className="file-size mono">
                                    {formatBytes(m.attachment.size)}
                                  </span>
                                </div>
                                <button
                                  className="icon-btn"
                                  onClick={() => saveAttachment(m.attachment!)}
                                  title="Сохранить файл"
                                >
                                  <Download size={15} />
                                </button>
                              </div>
                            )}
                          </div>

                          <div className="msg-hover-actions">
                            <button
                              className="icon-btn"
                              onClick={() => setReplySynced(m)}
                              title="Ответить"
                            >
                              <Reply size={13} />
                            </button>
                            {m.text && (
                              <button
                                className="icon-btn"
                                onClick={() => copyText(m.text)}
                                title="Копировать текст"
                              >
                                <Copy size={13} />
                              </button>
                            )}
                            {m.attachment && (
                              <button
                                className="icon-btn"
                                onClick={() => saveAttachment(m.attachment!)}
                                title="Сохранить вложение"
                              >
                                <Download size={13} />
                              </button>
                            )}
                          </div>
                        </div>
                      );
                    })
                  )}
                  <div ref={chatEndRef} />
                </div>

                {/* Composer */}
                <div className="composer-wrap">
                  {replyTo && (
                    <div className="composer-banner">
                      <span>
                        Ответ для {replyTo.sender_nick}:{" "}
                        {(replyTo.text || replyTo.attachment?.name || "Вложение").slice(0, 60)}
                      </span>
                      <button className="icon-btn" onClick={() => setReplySynced(null)}>
                        <X size={13} />
                      </button>
                    </div>
                  )}

                  {pendingAttachment && (
                    <div className="composer-banner">
                      <div className="composer-preview-left">
                        {isSafeImage(pendingAttachment) ? (
                          <img
                            className="composer-thumb"
                            src={`data:${pendingAttachment.mime};base64,${pendingAttachment.data_b64}`}
                            alt={pendingAttachment.name}
                          />
                        ) : (
                          <FileText size={16} />
                        )}
                        <span className="file-name">{pendingAttachment.name}</span>
                        <span className="mono-stat">
                          {formatBytes(pendingAttachment.size)}
                        </span>
                      </div>
                      <button
                        className="icon-btn"
                        onClick={() => {
                          attachReqIdRef.current++;
                          setPendingAttachment(null);
                        }}
                      >
                        <X size={13} />
                      </button>
                    </div>
                  )}

                  <div className="composer-bar">
                    <input
                      ref={fileInputRef}
                      type="file"
                      hidden
                      onChange={async (e) => {
                        const f = e.target.files?.[0];
                        e.target.value = "";
                        if (f) await attachFileBlob(f);
                      }}
                    />
                    <button
                      className="icon-btn"
                      onClick={() => fileInputRef.current?.click()}
                      title="Прикрепить фото или файл"
                    >
                      <Paperclip size={16} />
                    </button>

                    {recording ? (
                      <div className="composer-rec">
                        <span className="live-dot" />
                        <span className="mono">Запись голосового: {recSec}s</span>
                      </div>
                    ) : (
                      <input
                        className="composer-input"
                        value={chatInput}
                        onChange={(e) => setChatInput(e.target.value)}
                        onPaste={handlePaste}
                        onKeyDown={(e) =>
                          e.key === "Enter" && !e.nativeEvent.isComposing && handleSendChat()
                        }
                        placeholder={
                          activeDmPeer
                            ? `Написать ${activeDmPeer.nickname} (Ctrl+V для фото)...`
                            : "Написать в #общий (Ctrl+V для фото)..."
                        }
                      />
                    )}

                    <button
                      className={`icon-btn ${recording ? "danger" : ""}`}
                      onClick={toggleVoiceNoteRecord}
                      title={recording ? "Отправить голосовое" : "Записать голосовое сообщение"}
                    >
                      {recording ? <Square size={15} /> : <Mic size={16} />}
                    </button>

                    {!recording && (
                      <button
                        className="btn btn-primary"
                        disabled={!chatInput.trim() && !pendingAttachment}
                        onClick={handleSendChat}
                        title="Отправить"
                      >
                        <Send size={14} />
                      </button>
                    )}
                  </div>
                </div>
              </div>
            </section>

            {/* 4. Right Panel: Telegram-style Profile & Media History OR Members List */}
            {profileOpen ? (
              <ProfileMediaDrawer
                key={activeDmPeerId ?? "public"}
                title={activeDmPeer ? activeDmPeer.nickname : room.room_name}
                subtitle={
                  activeDmPeer
                    ? activeDmPeer.in_voice
                      ? "В голосовом звонке"
                      : "В сети"
                    : `Участников: ${peers.length}`
                }
                avatarText={initials(activeDmPeer ? activeDmPeer.nickname : room.room_name)}
                avatarClass={avatarColorClass(
                  activeDmPeer ? activeDmPeer.nickname : room.room_name
                )}
                peer={activeDmPeer}
                isSelf={activeDmPeer?.peer_id === room.my_peer_id}
                inVoice={inVoice}
                volume={activeDmPeer ? (peerVolumes[activeDmPeer.peer_id] ?? 100) : 100}
                messages={visibleMessages}
                onClose={() => setProfileOpen(false)}
                onCallToggle={toggleVoiceCall}
                onVolumeChange={(v) => {
                  if (!activeDmPeer) return;
                  setPeerVolumes((prev) => ({ ...prev, [activeDmPeer.peer_id]: v }));
                  invoke("cmd_set_peer_volume", {
                    peerId: activeDmPeer.peer_id,
                    volume: v / 100,
                  }).catch(() => {});
                }}
                onOpenImage={(src) => setLightboxSrc(src)}
                onSaveAttachment={saveAttachment}
                onCopyLink={copyText}
              />
            ) : (
              showMembers && (
                <aside className="members-panel">
                  <div className="channel-group-title">В сети ({peers.length})</div>
                  {peers.map((p) => {
                    const vol = peerVolumes[p.peer_id] ?? 100;
                    const hasStream = Boolean(streams[p.peer_id]);
                    const isSelf = p.peer_id === room.my_peer_id;
                    return (
                      <div className="member-card" key={p.peer_id}>
                        <div
                          className={`member-row ${isSelf ? "is-self" : ""}`}
                          onClick={() => {
                            if (isSelf) return;
                            setActiveDmSynced(p.peer_id);
                            setSelectedPeer((cur) => (cur === p.peer_id ? null : p.peer_id));
                          }}
                          title={isSelf ? undefined : "Открыть личный чат и громкость"}
                        >
                          <span
                            className={`avatar sm ${avatarColorClass(p.nickname)} ${
                              p.speaking ? "speaking" : ""
                            }`}
                          >
                            {initials(p.nickname)}
                            <span className="online-dot" />
                          </span>
                          <span className="member-name">
                            {p.nickname}
                            {isSelf ? " (вы)" : ""}
                          </span>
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
                </aside>
              )
            )}
          </>
        )}
      </div>

      {/* Screen share modal */}
      {shareModal && (
        <div
          className="modal-backdrop"
          onClick={() => !startingShareRef.current && setShareModal(false)}
        >
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h3>Демонстрация экрана</h3>
              <button
                className="icon-btn"
                disabled={startingShare}
                onClick={() => !startingShareRef.current && setShareModal(false)}
              >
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

      {/* Audio settings modal */}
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

      {/* Create / Join Room Modal (opened from '+' without leaving current room or dropping LIVE) */}
      {roomModalOpen && (
        <div
          className="modal-backdrop"
          onClick={() => {
            if (!busy) {
              setRoomModalOpen(false);
              setError(null);
            }
          }}
        >
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h3>Создать или войти в комнату</h3>
              <button
                className="icon-btn"
                disabled={busy}
                onClick={() => {
                  setRoomModalOpen(false);
                  setError(null);
                }}
              >
                <X size={14} />
              </button>
            </div>
            <div className="tabs">
              <button
                className={`tab-btn ${mode === "create" ? "active" : ""}`}
                disabled={busy}
                onClick={() => {
                  setMode("create");
                  setError(null);
                }}
              >
                Создать комнату
              </button>
              <button
                className={`tab-btn ${mode === "join" ? "active" : ""}`}
                disabled={busy}
                onClick={() => {
                  setMode("join");
                  setError(null);
                }}
              >
                Войти по коду
              </button>
            </div>
            {mode === "create" ? (
              <div className="field">
                <label>Название комнаты</label>
                <input
                  className="input"
                  value={roomName}
                  maxLength={40}
                  disabled={busy}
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
                  disabled={busy}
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
                ? "Создать и перейти"
                : "Подключиться"}
            </button>
          </div>
        </div>
      )}

      {/* Image Lightbox */}
      {lightboxSrc && (
        <div className="modal-backdrop" onClick={() => setLightboxSrc(null)}>
          <img className="lightbox-img" src={lightboxSrc} alt="Просмотр изображения" />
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
        <div>v1.2.2 / P2P / w3ritt</div>
      </footer>
    </div>
  );
}
