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
  for (let i = 0; i + 6 < data.length; i++) {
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
      i += scLen - 1;
    }
  }
  return "avc1.4D4034"; // Main Profile Level 5.2 fallback (up to 4K60)
}

export function VideoPlayer({ streamerId, streamerNick, meta, onClose }: Props) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const mountedRef = useRef(true);
  const pinnedRef = useRef(false);
  const [fps, setFps] = useState(0);
  const [hasFrame, setHasFrame] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [decoderErr, setDecoderErr] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (pinnedRef.current) {
        pinnedRef.current = false;
        invoke("cmd_set_always_on_top", { enabled: false }).catch(() => {});
      }
    };
  }, []);

  useEffect(() => {
    setDecoderErr(null);
    setHasFrame(false);
    setFps(0);
    if (typeof VideoDecoder === "undefined") {
      setDecoderErr("WebCodecs VideoDecoder недоступен");
      return;
    }

    let disposed = { current: false };
    let decoder: VideoDecoder | null = null;
    let activeCodec = "";
    let forceSoftware = false;
    let gotOutput = false;
    let consecutiveErrors = 0;
    let lastFrameId: number | null = null;
    let lastConfigureAt = 0;
    let waitingForKey = true;
    let framesInWindow = 0;
    let lastFpsTick = performance.now();

    const closeDecoder = () => {
      if (decoder && decoder.state !== "closed") {
        try {
          decoder.close();
        } catch {
          // ignore
        }
      }
      decoder = null;
      activeCodec = "";
    };

    const makeDecoder = () => {
      let selfDec: VideoDecoder | null = null;
      selfDec = new VideoDecoder({
        output: (frame) => {
          try {
            if (disposed.current || decoder !== selfDec) return;
            consecutiveErrors = 0;
            if (!gotOutput) {
              gotOutput = true;
              setHasFrame(true);
            }
            const canvas = canvasRef.current;
            if (canvas) {
              const w = Math.min(frame.displayWidth, 4096);
              const h = Math.min(frame.displayHeight, 4096);
              if (canvas.width !== w || canvas.height !== h) {
                canvas.width = w;
                canvas.height = h;
              }
              const ctx = canvas.getContext("2d");
              if (ctx) {
                ctx.drawImage(frame, 0, 0, w, h);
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
        error: (err) => {
          if (disposed.current || decoder !== selfDec) return;
          consecutiveErrors++;
          if (!forceSoftware && (!gotOutput || consecutiveErrors >= 3)) {
            forceSoftware = true;
            consecutiveErrors = 0;
          } else if (forceSoftware && (!gotOutput || consecutiveErrors >= 3)) {
            setDecoderErr(err.message || "Ошибка декодирования видеопотока");
          }
          waitingForKey = true;
          closeDecoder();
        },
      });
      return selfDec;
    };

    const configureForKeyframe = (data: Uint8Array) => {
      const codec = parseAvcCodecFromAnnexB(data);
      closeDecoder();
      const firstAccel = forceSoftware ? "prefer-software" : "prefer-hardware";
      const dec1 = makeDecoder();
      try {
        dec1.configure({
          codec,
          hardwareAcceleration: firstAccel,
          optimizeForLatency: true,
        });
        decoder = dec1;
        activeCodec = codec;
        setDecoderErr(null);
      } catch {
        try {
          if (dec1.state !== "closed") dec1.close();
        } catch {
          // ignore
        }
        forceSoftware = true;
        const dec2 = makeDecoder();
        try {
          dec2.configure({
            codec,
            hardwareAcceleration: "prefer-software",
            optimizeForLatency: true,
          });
          decoder = dec2;
          activeCodec = codec;
          setDecoderErr(null);
        } catch (e) {
          try {
            if (dec2.state !== "closed") dec2.close();
          } catch {
            // ignore
          }
          setDecoderErr(String(e));
        }
      }
    };

    let unlisten: (() => void) | null = null;
    listen<VideoFramePayload>("cordex://video-frame", (ev) => {
      if (disposed.current) return;
      const p = ev.payload;
      if (p.sender_id !== streamerId) return;
      if (waitingForKey && !p.is_keyframe) return;

      let data: Uint8Array;
      try {
        data = base64ToUint8(p.data_b64);
      } catch {
        return;
      }

      if (p.is_keyframe) {
        const nextCodec = parseAvcCodecFromAnnexB(data);
        const congested = decoder && decoder.decodeQueueSize > 3;
        if (congested) {
          if (!gotOutput) forceSoftware = true;
          closeDecoder();
        }
        if (!decoder || decoder.state !== "configured" || nextCodec !== activeCodec) {
          const now = performance.now();
          if (decoder && decoder.state === "configured" && now - lastConfigureAt < 400) {
            return;
          }
          lastConfigureAt = now;
          configureForKeyframe(data);
        }
      } else if (!decoder || decoder.state !== "configured") {
        waitingForKey = true;
        return;
      }
      if (!decoder || decoder.state !== "configured") return;

      if (!p.is_keyframe && lastFrameId !== null && ((lastFrameId + 1) >>> 0) !== p.frame_id) {
        waitingForKey = true;
        return;
      }

      if (decoder.decodeQueueSize > 6) {
        if (!gotOutput) forceSoftware = true;
        closeDecoder();
        waitingForKey = true;
        return;
      }

      waitingForKey = false;
      lastFrameId = p.frame_id;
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
      if (disposed.current) fn();
      else unlisten = fn;
    });

    return () => {
      disposed.current = true;
      if (unlisten) unlisten();
      closeDecoder();
    };
  }, [streamerId]);

  const togglePin = async () => {
    const next = !pinnedRef.current;
    pinnedRef.current = next;
    setPinned(next);
    try {
      await invoke("cmd_set_always_on_top", { enabled: next });
    } catch {
      if (mountedRef.current) {
        pinnedRef.current = !next;
        setPinned(!next);
      }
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
          !hasFrame && (
            <div className="video-placeholder">Подключение к видеопотоку…</div>
          )
        )}
        <canvas
          ref={canvasRef}
          className="video-canvas"
          style={{ display: hasFrame && !decoderErr ? "block" : "none" }}
          aria-label="Трансляция экрана"
        />
      </div>
    </div>
  );
}
