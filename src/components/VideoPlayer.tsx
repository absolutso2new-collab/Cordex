import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { Maximize2, Pin, X } from "lucide-react";
import type { StreamMeta, VideoFramePayload } from "../types";

interface Props {
  streamerId: string;
  streamerNick: string;
  meta: StreamMeta;
  onClose: () => void;
}

function base64ToUint8(b64: string): Uint8Array {
  const bin = atob(b64);
  const len = bin.length;
  const out = new Uint8Array(len);
  for (let i = 0; i < len; i++) {
    out[i] = bin.charCodeAt(i);
  }
  return out;
}

/** Extract `avc1.PPCCLL` codec string from Annex-B SPS NAL unit inside a keyframe. */
function parseAvcCodecFromAnnexB(data: Uint8Array): string {
  for (let i = 0; i + 7 < data.length; i++) {
    let scLen = 0;
    if (data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1) scLen = 3;
    else if (
      data[i] === 0 &&
      data[i + 1] === 0 &&
      data[i + 2] === 0 &&
      data[i + 3] === 1
    )
      scLen = 4;

    if (scLen > 0) {
      const nalType = data[i + scLen] & 0x1f;
      if (nalType === 7 && i + scLen + 3 < data.length) {
        const profile = data[i + scLen + 1].toString(16).padStart(2, "0").toUpperCase();
        const compat = data[i + scLen + 2].toString(16).padStart(2, "0").toUpperCase();
        const level = data[i + scLen + 3].toString(16).padStart(2, "0").toUpperCase();
        return `avc1.${profile}${compat}${level}`;
      }
      i += scLen;
    }
  }
  return "avc1.4D4033"; // Main Profile Level 5.1 fallback (up to 4K60)
}

export function VideoPlayer({ streamerId, streamerNick, meta, onClose }: Props) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const pinnedRef = useRef(false);
  const [fps, setFps] = useState(0);
  const [pinned, setPinned] = useState(false);
  const [decoderErr, setDecoderErr] = useState<string | null>(null);

  useEffect(() => {
    setDecoderErr(null);
    if (typeof VideoDecoder === "undefined") {
      setDecoderErr("WebCodecs VideoDecoder недоступен");
      return;
    }

    let disposed = false;
    let decoder: VideoDecoder | null = null;
    let waitingForKey = true;
    let framesInWindow = 0;
    let lastFpsTick = performance.now();

    const makeDecoder = () =>
      new VideoDecoder({
        output: (frame) => {
          try {
            if (disposed) return;
            const canvas = canvasRef.current;
            if (canvas) {
              if (
                canvas.width !== frame.displayWidth ||
                canvas.height !== frame.displayHeight
              ) {
                canvas.width = frame.displayWidth;
                canvas.height = frame.displayHeight;
              }
              const ctx = canvas.getContext("2d");
              if (ctx) {
                ctx.drawImage(frame, 0, 0);
              }
            }
            framesInWindow++;
            const now = performance.now();
            if (now - lastFpsTick >= 1000) {
              setFps(Math.round((framesInWindow * 1000) / (now - lastFpsTick)));
              framesInWindow = 0;
              lastFpsTick = now;
            }
          } finally {
            frame.close();
          }
        },
        error: () => {
          // Recover cleanly on next keyframe instead of staying stuck in closed state
          waitingForKey = true;
          decoder = null;
        },
      });

    const configureForKeyframe = (data: Uint8Array) => {
      const codec = parseAvcCodecFromAnnexB(data);
      const dec = makeDecoder();
      try {
        dec.configure({
          codec,
          hardwareAcceleration: "prefer-hardware",
          optimizeForLatency: true,
        });
        decoder = dec;
        setDecoderErr(null);
      } catch {
        try {
          dec.configure({
            codec,
            hardwareAcceleration: "prefer-software",
            optimizeForLatency: true,
          });
          decoder = dec;
          setDecoderErr(null);
        } catch (e) {
          setDecoderErr(String(e));
        }
      }
    };

    let unlisten: (() => void) | null = null;
    listen<VideoFramePayload>("cordex://video-frame", (ev) => {
      if (disposed) return;
      const p = ev.payload;
      if (p.sender_id !== streamerId && p.sender_id !== "remote") return;
      if (waitingForKey && !p.is_keyframe) return;

      const data = base64ToUint8(p.data_b64);

      if (!decoder || decoder.state !== "configured") {
        if (!p.is_keyframe) {
          waitingForKey = true;
          return;
        }
        configureForKeyframe(data);
      }
      if (!decoder || decoder.state !== "configured") return;

      // Never drop keyframes; if delta queue backs up, drop and wait for next keyframe
      if (!p.is_keyframe && decoder.decodeQueueSize > 3) {
        waitingForKey = true;
        return;
      }

      waitingForKey = false;
      try {
        const chunk = new EncodedVideoChunk({
          type: p.is_keyframe ? "key" : "delta",
          timestamp: p.timestamp_us,
          data,
        });
        decoder.decode(chunk);
      } catch {
        waitingForKey = true;
      }
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });

    return () => {
      disposed = true;
      if (unlisten) unlisten();
      if (decoder && decoder.state !== "closed") {
        try {
          decoder.close();
        } catch {
          // ignore
        }
      }
      if (pinnedRef.current) {
        pinnedRef.current = false;
        invoke("cmd_set_always_on_top", { enabled: false }).catch(() => {});
      }
    };
  }, [streamerId]);

  const togglePin = async () => {
    const next = !pinned;
    setPinned(next);
    pinnedRef.current = next;
    try {
      await invoke("cmd_set_always_on_top", { enabled: next });
    } catch {
      // ignore
    }
  };

  const toggleFullscreen = () => {
    if (!containerRef.current) return;
    if (document.fullscreenElement) {
      document.exitFullscreen().catch(() => {});
    } else {
      containerRef.current.requestFullscreen().catch(() => {});
    }
  };

  return (
    <div className="video-stage" ref={containerRef}>
      <div className="video-toolbar">
        <div className="video-meta">
          <span className="live-dot" />
          <span className="video-author">{streamerNick}</span>
          <span className="mono-stat">
            {meta.width}x{meta.height}
          </span>
          <span className="mono-stat">{fps || meta.fps} FPS</span>
          <span className="mono-stat">{(meta.bitrate_kbps / 1000).toFixed(1)} Mbps</span>
        </div>
        <div className="video-actions">
          <button
            className={`icon-btn ${pinned ? "active" : ""}`}
            onClick={togglePin}
            title="Поверх всех окон (PiP)"
          >
            <Pin size={14} />
          </button>
          <button className="icon-btn" onClick={toggleFullscreen} title="На весь экран">
            <Maximize2 size={14} />
          </button>
          <button className="icon-btn" onClick={onClose} title="Закрыть просмотр">
            <X size={14} />
          </button>
        </div>
      </div>

      <div className="video-canvas-wrap">
        {decoderErr ? (
          <div className="video-placeholder">{decoderErr}</div>
        ) : (
          <canvas ref={canvasRef} className="video-canvas" aria-label="Трансляция экрана" />
        )}
      </div>
    </div>
  );
}
