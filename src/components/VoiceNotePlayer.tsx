import { useEffect, useRef, useState } from "react";
import { Pause, Play } from "lucide-react";

interface Props {
  mime: string;
  dataB64: string;
  durationMs: number | null;
}

const BARS = [35, 62, 48, 84, 70, 42, 90, 56, 76, 38, 66, 82, 50, 74, 44, 60, 88, 52, 40, 68];
const SAFE_AUDIO_MIME = /^audio\/(webm|ogg|mp4|mpeg|wav|aac)(;\s*codecs=[a-z0-9._-]+)?$/i;

function fmtSec(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return `${m}:${r.toString().padStart(2, "0")}`;
}

const MAX_VOICE_B64 = 4 * 1024 * 1024;

function base64ToBlobUrl(b64: string, mime: string): string {
  if (!b64 || b64.length > MAX_VOICE_B64) return "";
  try {
    const safeMime = SAFE_AUDIO_MIME.test(mime) ? mime : "audio/webm";
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) {
      bytes[i] = bin.charCodeAt(i);
    }
    return URL.createObjectURL(new Blob([bytes], { type: safeMime }));
  } catch {
    return "";
  }
}

export function VoiceNotePlayer({ mime, dataB64, durationMs }: Props) {
  const audioRef = useRef<HTMLAudioElement | null>(null);
  const blobUrlRef = useRef<string>("");
  const totalRef = useRef((durationMs ?? 0) / 1000);
  const [blobUrl, setBlobUrl] = useState<string>("");
  const [playing, setPlaying] = useState(false);
  const [progress, setProgress] = useState(0);
  const [current, setCurrent] = useState(0);
  const [total, setTotal] = useState((durationMs ?? 0) / 1000);

  // Reset state & revoke previous blob when message props change; decode lazily on Play
  useEffect(() => {
    totalRef.current = (durationMs ?? 0) / 1000;
    setTotal((durationMs ?? 0) / 1000);
    setCurrent(0);
    setProgress(0);
    setPlaying(false);
    setBlobUrl("");
    return () => {
      if (blobUrlRef.current) {
        URL.revokeObjectURL(blobUrlRef.current);
        blobUrlRef.current = "";
      }
    };
  }, [dataB64, mime, durationMs]);

  useEffect(() => {
    const el = audioRef.current;
    if (!el) return;
    const onTime = () => {
      setCurrent(el.currentTime);
      const dur = Number.isFinite(el.duration) && el.duration > 0 ? el.duration : totalRef.current;
      if (dur > 0) {
        totalRef.current = dur;
        setTotal(dur);
        setProgress(Math.min(1, el.currentTime / dur));
      }
    };
    const onPlay = () => setPlaying(true);
    const onPause = () => setPlaying(false);
    const onEnded = () => {
      setPlaying(false);
      setProgress(0);
      setCurrent(0);
    };
    el.addEventListener("timeupdate", onTime);
    el.addEventListener("play", onPlay);
    el.addEventListener("pause", onPause);
    el.addEventListener("ended", onEnded);
    el.addEventListener("loadedmetadata", onTime);
    return () => {
      el.pause();
      el.removeEventListener("timeupdate", onTime);
      el.removeEventListener("play", onPlay);
      el.removeEventListener("pause", onPause);
      el.removeEventListener("ended", onEnded);
      el.removeEventListener("loadedmetadata", onTime);
    };
  }, [blobUrl]);

  const toggle = () => {
    const el = audioRef.current;
    if (!el) return;
    if (playing) {
      el.pause();
      return;
    }
    let url = blobUrlRef.current;
    if (!url) {
      url = base64ToBlobUrl(dataB64, mime);
      if (!url) return;
      blobUrlRef.current = url;
      setBlobUrl(url);
      el.src = url;
    }
    el.play().catch(() => {});
  };

  return (
    <div className="voice-note">
      <audio ref={audioRef} src={blobUrl || undefined} preload="metadata" />
      <button
        className="voice-play-btn"
        onClick={toggle}
        title={playing ? "Пауза" : "Воспроизвести"}
      >
        {playing ? <Pause size={14} /> : <Play size={14} />}
      </button>
      <div className="voice-bars" aria-hidden="true">
        {BARS.map((h, i) => {
          const filled = progress > 0 && i / BARS.length <= progress;
          return (
            <span
              key={i}
              className={`voice-bar ${filled ? "filled" : ""}`}
              style={{ height: `${Math.round((h / 100) * 20)}px` }}
            />
          );
        })}
      </div>
      <span className="voice-dur mono">{fmtSec(playing ? current : total)}</span>
    </div>
  );
}
