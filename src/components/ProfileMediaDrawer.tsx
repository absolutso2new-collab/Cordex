import { useMemo, useState } from "react";
import { Copy, Download, FileText, Link2, Phone, PhoneOff, X } from "lucide-react";
import type { ChatAttachment, ChatMessage, PeerInfo } from "../types";
import { VoiceNotePlayer } from "./VoiceNotePlayer";

const ALLOWED_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
  "image/avif",
]);
const URL_RE = /https?:\/\/[^\s<>"{}|\\^`[\]]+/gi;

interface Props {
  title: string;
  subtitle: string;
  avatarText: string;
  avatarClass: string;
  peer: PeerInfo | null;
  isSelf: boolean;
  inVoice: boolean;
  volume: number;
  messages: ChatMessage[];
  onClose: () => void;
  onCallToggle: () => void;
  onVolumeChange: (v: number) => void;
  onOpenImage: (src: string) => void;
  onSaveAttachment: (att: ChatAttachment) => void;
  onCopyLink: (url: string) => void;
}

type MediaTab = "photos" | "files" | "voice" | "links";

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

export function ProfileMediaDrawer({
  title,
  subtitle,
  avatarText,
  avatarClass,
  peer,
  isSelf,
  inVoice,
  volume,
  messages,
  onClose,
  onCallToggle,
  onVolumeChange,
  onOpenImage,
  onSaveAttachment,
  onCopyLink,
}: Props) {
  const [tab, setTab] = useState<MediaTab>("photos");

  const { photos, files, voices, links } = useMemo(() => {
    const p: Array<{ id: number; att: ChatAttachment }> = [];
    const f: Array<{ id: number; att: ChatAttachment }> = [];
    const v: Array<{ id: number; att: ChatAttachment }> = [];
    const l: Array<{ id: number; url: string; author: string }> = [];

    for (const m of messages) {
      if (m.attachment) {
        if (m.attachment.kind === "Image" && ALLOWED_IMAGE_MIMES.has(m.attachment.mime)) {
          p.push({ id: m.id, att: m.attachment });
        } else if (m.attachment.kind === "Voice") {
          v.push({ id: m.id, att: m.attachment });
        } else {
          f.push({ id: m.id, att: m.attachment });
        }
      }
      if (m.text) {
        const matches = m.text.match(URL_RE);
        if (matches) {
          for (const rawUrl of matches) {
            let url = rawUrl;
            let prev = "";
            while (url !== prev) {
              prev = url;
              url = url.replace(/[.,!?;:'»’”]+$/, "");
              while (url.endsWith(")")) {
                const opens = (url.match(/\(/g) || []).length;
                const closes = (url.match(/\)/g) || []).length;
                if (closes > opens) url = url.slice(0, -1);
                else break;
              }
            }
            try {
              const parsed = new URL(url);
              if (parsed.protocol === "http:" || parsed.protocol === "https:") {
                l.push({ id: m.id, url: parsed.href, author: m.sender_nick });
              }
            } catch {
              // ignore invalid URL
            }
          }
        }
      }
    }
    return {
      photos: p.reverse(),
      files: f.reverse(),
      voices: v.reverse(),
      links: l.reverse(),
    };
  }, [messages]);

  return (
    <aside className="profile-drawer" aria-label="Профиль и медиа">
      <div className="profile-drawer-head">
        <span>Профиль</span>
        <button className="icon-btn" onClick={onClose} title="Закрыть">
          <X size={15} />
        </button>
      </div>

      <div className="profile-hero">
        <span className={`avatar lg ${avatarClass}`}>{avatarText}</span>
        <div className="profile-name">{title}</div>
        <div className="profile-sub">{subtitle}</div>

        <div className="profile-actions">
          <button
            className={`btn ${inVoice ? "btn-danger" : "btn-primary"}`}
            onClick={onCallToggle}
          >
            {inVoice ? <PhoneOff size={14} /> : <Phone size={14} />}
            <span>{inVoice ? "Завершить звонок" : "Позвонить"}</span>
          </button>
        </div>

        {peer && !isSelf && (
          <div className="profile-vol-box">
            <div className="profile-vol-label">
              <span>Громкость участника</span>
              <span className="mono">{volume}%</span>
            </div>
            <input
              className="range"
              type="range"
              min={0}
              max={200}
              value={volume}
              onChange={(e) => onVolumeChange(Number(e.target.value))}
            />
          </div>
        )}
      </div>

      <div className="media-tabs">
        <button
          className={`media-tab ${tab === "photos" ? "active" : ""}`}
          onClick={() => setTab("photos")}
        >
          Фото ({photos.length})
        </button>
        <button
          className={`media-tab ${tab === "files" ? "active" : ""}`}
          onClick={() => setTab("files")}
        >
          Файлы ({files.length})
        </button>
        <button
          className={`media-tab ${tab === "voice" ? "active" : ""}`}
          onClick={() => setTab("voice")}
        >
          Голос ({voices.length})
        </button>
        <button
          className={`media-tab ${tab === "links" ? "active" : ""}`}
          onClick={() => setTab("links")}
        >
          Ссылки ({links.length})
        </button>
      </div>

      <div className="media-content">
        {tab === "photos" &&
          (photos.length === 0 ? (
            <div className="media-empty">Нет фотографий</div>
          ) : (
            <div className="photo-grid">
              {photos.map((item) => {
                const src = `data:${item.att.mime};base64,${item.att.data_b64}`;
                return (
                  <img
                    key={item.id}
                    src={src}
                    alt={item.att.name}
                    className="photo-tile"
                    loading="lazy"
                    decoding="async"
                    onClick={() => onOpenImage(src)}
                  />
                );
              })}
            </div>
          ))}

        {tab === "files" &&
          (files.length === 0 ? (
            <div className="media-empty">Нет файлов</div>
          ) : (
            <div className="media-list">
              {files.map((item) => (
                <div className="media-item" key={item.id}>
                  <FileText size={16} />
                  <div className="file-meta">
                    <span className="file-name">{item.att.name}</span>
                    <span className="file-size mono">{formatBytes(item.att.size)}</span>
                  </div>
                  <button
                    className="icon-btn"
                    onClick={() => onSaveAttachment(item.att)}
                    title="Сохранить"
                  >
                    <Download size={14} />
                  </button>
                </div>
              ))}
            </div>
          ))}

        {tab === "voice" &&
          (voices.length === 0 ? (
            <div className="media-empty">Нет голосовых сообщений</div>
          ) : (
            <div className="media-list">
              {voices.map((item) => (
                <VoiceNotePlayer
                  key={item.id}
                  mime={item.att.mime}
                  dataB64={item.att.data_b64}
                  durationMs={item.att.duration_ms}
                />
              ))}
            </div>
          ))}

        {tab === "links" &&
          (links.length === 0 ? (
            <div className="media-empty">Нет ссылок</div>
          ) : (
            <div className="media-list">
              {links.map((item, idx) => (
                <div className="media-item" key={`${item.id}-${idx}`}>
                  <Link2 size={15} />
                  <div className="file-meta">
                    <span className="file-name">{item.url}</span>
                    <span className="file-size">{item.author}</span>
                  </div>
                  <button
                    className="icon-btn"
                    onClick={() => onCopyLink(item.url)}
                    title="Копировать ссылку"
                  >
                    <Copy size={14} />
                  </button>
                </div>
              ))}
            </div>
          ))}
      </div>
    </aside>
  );
}
