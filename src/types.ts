export interface AudioDeviceInfo {
  name: string;
  is_default: boolean;
  is_input: boolean;
}

export interface VideoCapabilities {
  ffmpeg_path: string | null;
  vendor: "Nvidia" | "Amd" | "Intel" | "Cpu";
  encoder_h264: string;
  has_ddagrab: boolean;
}

export interface SystemInfo {
  audio_devices: AudioDeviceInfo[];
  video: VideoCapabilities;
}

export interface AudioSettings {
  muted: boolean;
  deafened: boolean;
  noise_suppression: boolean;
  ptt_mode: boolean;
  ptt_active: boolean;
  vad_threshold: number;
  input_gain: number;
  output_gain: number;
  loopback_test: boolean;
  priority_speaker: boolean;
  input_device: string | null;
  output_device: string | null;
}

export interface PeerInfo {
  peer_id: string;
  nickname: string;
  in_voice: boolean;
  muted: boolean;
  deafened: boolean;
  speaking: boolean;
  streaming: boolean;
  priority: number;
  rtt_ms: number;
}

export interface StreamMeta {
  width: number;
  height: number;
  fps: number;
  codec: "H264" | "Hevc" | "Av1";
  has_audio: boolean;
  bitrate_kbps: number;
}

export type AttachmentKind = "Image" | "Voice" | "File";

export interface ChatAttachment {
  kind: AttachmentKind;
  name: string;
  mime: string;
  size: number;
  data_b64: string;
  duration_ms: number | null;
}

export interface ChatMessage {
  id: number;
  sender_id: string;
  sender_nick: string;
  target_peer_id: string | null;
  text: string;
  reply_to: number | null;
  attachment: ChatAttachment | null;
  timestamp_ms: number;
}

export interface RoomSnapshot {
  room_name: string;
  my_peer_id: string;
  invite_code: string;
  is_host: boolean;
  peers: PeerInfo[];
  messages: ChatMessage[];
}

export interface VideoFramePayload {
  sender_id: string;
  frame_id: number;
  timestamp_us: number;
  is_keyframe: boolean;
  data_b64: string;
}

export interface RecentRoom {
  name: string;
  code: string;
}

export const DEFAULT_AUDIO_SETTINGS: AudioSettings = {
  muted: false,
  deafened: false,
  noise_suppression: true,
  ptt_mode: false,
  ptt_active: false,
  vad_threshold: 0.45,
  input_gain: 1.0,
  output_gain: 1.0,
  loopback_test: false,
  priority_speaker: false,
  input_device: null,
  output_device: null,
};
