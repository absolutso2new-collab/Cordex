#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use mousiki::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use nnnoiseless::DenoiseState;
use rc_protocol::{short_peer_id, DatagramKind, VoicePacketHeader};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub const VOICE_SAMPLE_RATE: u32 = 48_000;
pub const RNNOISE_FRAME: usize = DenoiseState::FRAME_SIZE; // 480 samples = 10ms @ 48kHz
pub const OPUS_FRAME: usize = 960; // 20ms @ 48kHz

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
    pub is_input: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSettings {
    pub muted: bool,
    pub deafened: bool,
    pub noise_suppression: bool,
    pub ptt_mode: bool,
    pub ptt_active: bool,
    pub vad_threshold: f32, // 0.0..=1.0
    pub input_gain: f32,    // 0.0..=2.0
    pub output_gain: f32,   // 0.0..=2.0
    pub loopback_test: bool,
    pub priority_speaker: bool,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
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
            input_device: None,
            output_device: None,
        }
    }
}

/// Enumerate WASAPI/host audio input and output devices.
pub fn list_audio_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let mut list = Vec::new();

    let default_in = host
        .default_input_device()
        .and_then(|d| d.description().ok().map(|x| x.name().to_string()));
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(desc) = d.description() {
                let name = desc.name().to_string();
                let is_default = default_in.as_deref() == Some(name.as_str());
                list.push(AudioDeviceInfo {
                    name,
                    is_default,
                    is_input: true,
                });
            }
        }
    }

    let default_out = host
        .default_output_device()
        .and_then(|d| d.description().ok().map(|x| x.name().to_string()));
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(desc) = d.description() {
                let name = desc.name().to_string();
                let is_default = default_out.as_deref() == Some(name.as_str());
                list.push(AudioDeviceInfo {
                    name,
                    is_default,
                    is_input: false,
                });
            }
        }
    }
    list
}

/// Continuous C1 soft limiter starting at knee = 0.95 (NaN/Inf safe).
#[inline]
fn soft_limit(s: f32) -> f32 {
    if !s.is_finite() {
        return if s.is_nan() { 0.0 } else { s.signum() };
    }
    let a = s.abs();
    if a <= 0.95 {
        s
    } else {
        s.signum() * (0.95 + 0.05 * ((a - 0.95) / 0.05).tanh())
    }
}

struct PeerAudioStream {
    decoder: Decoder,
    pcm_queue: VecDeque<f32>,
    last_seq: Option<u32>,
    last_packet_at: Instant,
    last_priority_at: Option<Instant>,
    is_priority: bool,
    volume: f32,
}

impl PeerAudioStream {
    fn new() -> Result<Self> {
        let decoder = Decoder::new(VOICE_SAMPLE_RATE, Channels::Mono)
            .map_err(|e| anyhow!("Opus decoder init failed: {e:?}"))?;
        Ok(Self {
            decoder,
            pcm_queue: VecDeque::with_capacity(VOICE_SAMPLE_RATE as usize / 4),
            last_seq: None,
            last_packet_at: Instant::now(),
            last_priority_at: None,
            is_priority: false,
            volume: 1.0,
        })
    }
}

struct MixerState {
    /// Keyed by `(sender_short, kind_u8)` so VoiceOpus and ScreenAudioOpus never collide.
    peers: HashMap<(u32, u8), PeerAudioStream>,
    peer_volumes: HashMap<u32, f32>,
    loopback_queue: VecDeque<f32>,
    duck_gain: f32,
    last_gc: Instant,
}

impl MixerState {
    fn new() -> Self {
        Self {
            peers: HashMap::new(),
            peer_volumes: HashMap::new(),
            loopback_queue: VecDeque::with_capacity(VOICE_SAMPLE_RATE as usize / 4),
            duck_gain: 1.0,
            last_gc: Instant::now(),
        }
    }

    fn push_opus(&mut self, hdr: VoicePacketHeader, payload: &[u8]) {
        let now = Instant::now();
        // Periodically evict stale peer decoders (>30s inactive) to prevent memory growth
        if now.duration_since(self.last_gc) > Duration::from_secs(10) {
            self.peers
                .retain(|_, p| now.duration_since(p.last_packet_at) < Duration::from_secs(30));
            self.last_gc = now;
        }

        let key = (hdr.sender_short, hdr.kind as u8);
        let vol = self
            .peer_volumes
            .get(&hdr.sender_short)
            .copied()
            .unwrap_or(1.0);
        if !self.peers.contains_key(&key) && self.peers.len() >= 64 {
            return;
        }
        let entry = match self.peers.entry(key) {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let Ok(mut s) = PeerAudioStream::new() else {
                    return;
                };
                s.volume = vol;
                v.insert(s)
            }
        };
        entry.volume = vol;

        // Sequence check BEFORE updating priority/timestamps (prevents replay/stale mutation)
        if let Some(prev) = entry.last_seq {
            let stale = now.duration_since(entry.last_packet_at) > Duration::from_secs(2);
            if !stale {
                let delta = hdr.seq.wrapping_sub(prev);
                if delta == 0 || delta > 1000 {
                    return;
                }
                if delta == 2 {
                    let mut plc = [0f32; OPUS_FRAME];
                    // Use Opus in-band FEC when payload is available, fallback to blind PLC
                    let fec_res = if !payload.is_empty() {
                        entry.decoder.decode_float(payload, &mut plc, true)
                    } else {
                        entry.decoder.decode_float(&[], &mut plc, false)
                    };
                    if let Ok(samples) = fec_res {
                        entry.pcm_queue.extend(&plc[..samples]);
                    }
                }
            }
        }
        entry.is_priority = (hdr.flags & 1) != 0;
        if entry.is_priority {
            entry.last_priority_at = Some(now);
        }
        entry.last_packet_at = now;
        entry.last_seq = Some(hdr.seq);

        let mut decoded = [0f32; OPUS_FRAME];
        let res = if payload.is_empty() {
            entry.decoder.decode_float(&[], &mut decoded, false)
        } else {
            entry.decoder.decode_float(payload, &mut decoded, false)
        };
        if let Ok(samples) = res {
            let max_queued = (VOICE_SAMPLE_RATE as usize * 160) / 1000;
            if entry.pcm_queue.len() > max_queued {
                let drop_n = entry.pcm_queue.len() - max_queued / 2;
                entry.pcm_queue.drain(..drop_n);
            }
            entry.pcm_queue.extend(&decoded[..samples]);
        }
    }

    fn mix_frame(&mut self, out_48k: &mut [f32], deafened: bool, master_gain: f32) {
        out_48k.fill(0.0);
        if deafened {
            for p in self.peers.values_mut() {
                p.pcm_queue.clear();
            }
            self.loopback_queue.clear();
            return;
        }

        let now = Instant::now();
        let priority_active = self.peers.values().any(|p| {
            p.is_priority
                && p.last_priority_at
                    .map(|t| now.duration_since(t).as_millis() < 280)
                    .unwrap_or(false)
        });
        let target_duck = if priority_active { 0.25 } else { 1.0 };
        let alpha = if target_duck < self.duck_gain { 0.25 } else { 0.08 };
        self.duck_gain += (target_duck - self.duck_gain) * alpha;
        let current_duck = self.duck_gain;

        for p in self.peers.values_mut() {
            if p.pcm_queue.is_empty() {
                continue;
            }
            let duck = if p.is_priority { 1.0 } else { current_duck };
            let gain = p.volume * duck * master_gain;
            for sample in out_48k.iter_mut() {
                if let Some(v) = p.pcm_queue.pop_front() {
                    *sample += v * gain;
                } else {
                    break;
                }
            }
        }

        if !self.loopback_queue.is_empty() {
            for sample in out_48k.iter_mut() {
                if let Some(v) = self.loopback_queue.pop_front() {
                    *sample += v * master_gain;
                } else {
                    break;
                }
            }
        }

        for s in out_48k.iter_mut() {
            *s = soft_limit(*s);
        }
    }
}

/// Active native WASAPI voice engine with hot-swappable devices.
pub struct VoiceEngine {
    my_peer_id: String,
    on_tx: Arc<dyn Fn(Bytes) + Send + Sync + 'static>,
    settings: Arc<Mutex<AudioSettings>>,
    mixer: Arc<Mutex<MixerState>>,
    speaking: Arc<AtomicBool>,
    mic_level_bits: Arc<AtomicU32>,
    tx_seq: Arc<AtomicU32>,
    in_stream: Mutex<Option<cpal::Stream>>,
    out_stream: Mutex<Option<cpal::Stream>>,
}

impl VoiceEngine {
    pub fn start<F>(
        my_peer_id: String,
        initial: AudioSettings,
        on_tx_packet: F,
    ) -> Result<Self>
    where
        F: Fn(Bytes) + Send + Sync + 'static,
    {
        let settings = Arc::new(Mutex::new(initial));
        let mixer = Arc::new(Mutex::new(MixerState::new()));
        let speaking = Arc::new(AtomicBool::new(false));
        let mic_level_bits = Arc::new(AtomicU32::new(0));
        let tx_seq = Arc::new(AtomicU32::new(1));
        let on_tx: Arc<dyn Fn(Bytes) + Send + Sync + 'static> = Arc::new(on_tx_packet);

        let engine = Self {
            my_peer_id,
            on_tx,
            settings,
            mixer,
            speaking,
            mic_level_bits,
            tx_seq,
            in_stream: Mutex::new(None),
            out_stream: Mutex::new(None),
        };

        if let Err(e) = engine.rebuild_input() {
            warn!("Input audio stream unavailable: {e:#}");
        }
        if let Err(e) = engine.rebuild_output() {
            warn!("Output audio stream unavailable: {e:#}");
        }
        Ok(engine)
    }

    pub fn update_settings(&self, next: AudioSettings) {
        let (in_changed, out_changed) = {
            let Ok(mut g) = self.settings.lock() else {
                return;
            };
            let ic = g.input_device != next.input_device;
            let oc = g.output_device != next.output_device;
            *g = next;
            (ic, oc)
        };
        if in_changed {
            if let Err(e) = self.rebuild_input() {
                warn!("Failed to hot-swap input device: {e:#}");
            }
        }
        if out_changed {
            if let Err(e) = self.rebuild_output() {
                warn!("Failed to hot-swap output device: {e:#}");
            }
        }
    }

    pub fn set_peer_volume(&self, peer_id: &str, volume: f32) {
        let short = short_peer_id(peer_id);
        let clamped = volume.clamp(0.0, 2.0);
        if let Ok(mut m) = self.mixer.lock() {
            m.peer_volumes.insert(short, clamped);
            for ((sid, _), p) in m.peers.iter_mut() {
                if *sid == short {
                    p.volume = clamped;
                }
            }
        }
    }

    pub fn remove_peer(&self, peer_id: &str) {
        let short = short_peer_id(peer_id);
        if let Ok(mut m) = self.mixer.lock() {
            m.peers.retain(|(sid, _), _| *sid != short);
            m.peer_volumes.remove(&short);
        }
    }

    pub fn push_remote_datagram(&self, raw: &[u8]) {
        if let Ok((hdr, payload)) = VoicePacketHeader::decode(raw) {
            if matches!(
                hdr.kind,
                DatagramKind::VoiceOpus | DatagramKind::ScreenAudioOpus
            ) {
                if let Ok(mut m) = self.mixer.lock() {
                    m.push_opus(hdr, payload);
                }
            }
        }
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::Relaxed)
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }

    fn rebuild_input(&self) -> Result<()> {
        // Drop previous WASAPI input stream BEFORE opening a new one to avoid DEVICE_IN_USE
        let mut guard = self.in_stream.lock().map_err(|_| anyhow!("lock poisoned"))?;
        guard.take();
        self.speaking.store(false, Ordering::Relaxed);
        self.mic_level_bits.store(0, Ordering::Relaxed);

        let host = cpal::default_host();
        let wanted = self.settings.lock().ok().and_then(|s| s.input_device.clone());
        let device = if let Some(ref name) = wanted {
            host.input_devices()
                .ok()
                .and_then(|mut it| {
                    it.find(|d| {
                        d.description().ok().map(|x| x.name().to_string()) == Some(name.clone())
                    })
                })
                .or_else(|| host.default_input_device())
        } else {
            host.default_input_device()
        }
        .ok_or_else(|| anyhow!("Микрофон не найден"))?;

        let cfg = device.default_input_config().context("input config")?;
        let sample_format = cfg.sample_format();
        let in_rate = cfg.sample_rate();
        let in_channels = cfg.channels() as usize;
        if in_rate == 0 || in_channels == 0 {
            return Err(anyhow!("Invalid input audio config"));
        }

        let mut denoiser = DenoiseState::new();
        let mut encoder = Encoder::builder(VOICE_SAMPLE_RATE, Channels::Mono, Application::Voip)
            .bitrate(Bitrate::Bits(96_000))
            .inband_fec(true)
            .packet_loss_perc(10)
            .signal(Signal::Voice)
            .build()
            .map_err(|e| anyhow!("Opus encoder init failed: {e:?}"))?;

        let settings = self.settings.clone();
        let mixer = self.mixer.clone();
        let speaking = self.speaking.clone();
        let mic_level_bits = self.mic_level_bits.clone();
        let on_tx = self.on_tx.clone();
        let tx_seq = self.tx_seq.clone();
        let sender_short = short_peer_id(&self.my_peer_id);

        let mut resample_accum: Vec<f32> = Vec::with_capacity(2048);
        let mut rn_buf: Vec<f32> = Vec::with_capacity(RNNOISE_FRAME * 2);
        let mut opus_buf: Vec<f32> = Vec::with_capacity(OPUS_FRAME * 2);
        let mut opus_out = vec![0u8; 1024];
        let mut ts_samples: u32 = 0;
        let mut hang_frames: u32 = 0;
        let mut resample_pos: f64 = 0.0;
        let step = in_rate as f64 / VOICE_SAMPLE_RATE as f64;

        let mut cached_settings = settings
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut process_mono_f32 = move |mono: &[f32]| {
            if let Ok(g) = settings.try_lock() {
                cached_settings = g.clone();
            }
            let s = &cached_settings;

            if in_rate == VOICE_SAMPLE_RATE {
                for &v in mono {
                    rn_buf.push(v * s.input_gain);
                }
            } else {
                for &v in mono {
                    resample_accum.push(v * s.input_gain);
                }
                while (resample_pos as usize) + 1 < resample_accum.len() {
                    let i = resample_pos as usize;
                    let frac = (resample_pos - i as f64) as f32;
                    let v = resample_accum[i] * (1.0 - frac) + resample_accum[i + 1] * frac;
                    rn_buf.push(v);
                    resample_pos += step;
                }
                let consumed = (resample_pos.floor() as usize).min(resample_accum.len().saturating_sub(1));
                if consumed > 0 {
                    resample_accum.drain(..consumed);
                    resample_pos -= consumed as f64;
                }
            }

            while rn_buf.len() >= RNNOISE_FRAME {
                let chunk: Vec<f32> = rn_buf.drain(..RNNOISE_FRAME).collect();
                // Always advance timestamp to stay aligned with real time during silence/DTX
                ts_samples = ts_samples.wrapping_add(RNNOISE_FRAME as u32);

                let mut peak = 0f32;
                for &v in &chunk {
                    let a = v.abs();
                    if a > peak {
                        peak = a;
                    }
                }
                mic_level_bits.store(peak.min(1.0).to_bits(), Ordering::Relaxed);

                let (processed, vad_prob) = if s.noise_suppression {
                    let mut input_i16_scale = [0f32; RNNOISE_FRAME];
                    let mut output_i16_scale = [0f32; RNNOISE_FRAME];
                    for (dst, &src) in input_i16_scale.iter_mut().zip(&chunk) {
                        *dst = (src * 32767.0).clamp(-32768.0, 32767.0);
                    }
                    let vad = denoiser.process_frame(&mut output_i16_scale, &input_i16_scale);
                    let mut out_norm = [0f32; RNNOISE_FRAME];
                    for (dst, &src) in out_norm.iter_mut().zip(&output_i16_scale) {
                        *dst = (src / 32767.0).clamp(-1.0, 1.0);
                    }
                    (out_norm, vad)
                } else {
                    let mut out_norm = [0f32; RNNOISE_FRAME];
                    out_norm.copy_from_slice(&chunk);
                    let vad = (peak / 0.12).min(1.0);
                    (out_norm, vad)
                };

                let voice_open = if s.muted || s.deafened {
                    false
                } else if s.ptt_mode {
                    s.ptt_active
                } else if vad_prob >= s.vad_threshold {
                    hang_frames = 24;
                    true
                } else if hang_frames > 0 {
                    hang_frames -= 1;
                    true
                } else {
                    false
                };

                speaking.store(voice_open, Ordering::Relaxed);

                if voice_open {
                    if s.loopback_test {
                        if let Ok(mut m) = mixer.try_lock() {
                            if m.loopback_queue.len() < VOICE_SAMPLE_RATE as usize / 8 {
                                m.loopback_queue.extend(&processed);
                            }
                        }
                    }
                    opus_buf.extend_from_slice(&processed);
                } else {
                    opus_buf.clear();
                }

                while opus_buf.len() >= OPUS_FRAME {
                    let frame: Vec<f32> = opus_buf.drain(..OPUS_FRAME).collect();
                    if let Ok(len) = encoder.encode_float(&frame, &mut opus_out) {
                        let hdr = VoicePacketHeader {
                            kind: DatagramKind::VoiceOpus,
                            sender_short,
                            seq: tx_seq.fetch_add(1, Ordering::Relaxed),
                            timestamp_samples: ts_samples,
                            flags: if s.priority_speaker { 1 } else { 0 },
                        };
                        let mut pkt = Vec::with_capacity(VoicePacketHeader::SIZE + len);
                        hdr.encode(&mut pkt);
                        pkt.extend_from_slice(&opus_out[..len]);
                        on_tx(Bytes::from(pkt));
                    }
                }
            }
        };

        let mut mono_tmp: Vec<f32> = Vec::with_capacity(2048);
        let stream_cfg = cfg.into();
        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                stream_cfg,
                move |data: &[f32], _| {
                    mono_tmp.clear();
                    for frame in data.chunks(in_channels) {
                        let sum: f32 = frame.iter().copied().sum();
                        mono_tmp.push(sum / in_channels as f32);
                    }
                    process_mono_f32(&mono_tmp);
                },
                |err| warn!("Audio input error: {err}"),
                None,
            )?,
            SampleFormat::I16 => device.build_input_stream(
                stream_cfg,
                move |data: &[i16], _| {
                    mono_tmp.clear();
                    for frame in data.chunks(in_channels) {
                        let sum: f32 = frame.iter().map(|&v| v as f32 / 32768.0).sum();
                        mono_tmp.push(sum / in_channels as f32);
                    }
                    process_mono_f32(&mono_tmp);
                },
                |err| warn!("Audio input error: {err}"),
                None,
            )?,
            other => return Err(anyhow!("Unsupported input sample format: {other:?}")),
        };
        stream.play()?;
        info!("Voice input started ({in_rate} Hz, {in_channels} ch, {sample_format:?})");
        *guard = Some(stream);
        Ok(())
    }

    fn rebuild_output(&self) -> Result<()> {
        let mut guard = self.out_stream.lock().map_err(|_| anyhow!("lock poisoned"))?;
        guard.take();
        let host = cpal::default_host();
        let wanted = self.settings.lock().ok().and_then(|s| s.output_device.clone());
        let device = if let Some(ref name) = wanted {
            host.output_devices()
                .ok()
                .and_then(|mut it| {
                    it.find(|d| {
                        d.description().ok().map(|x| x.name().to_string()) == Some(name.clone())
                    })
                })
                .or_else(|| host.default_output_device())
        } else {
            host.default_output_device()
        }
        .ok_or_else(|| anyhow!("Устройство вывода не найдено"))?;

        let cfg = device.default_output_config().context("output config")?;
        let sample_format = cfg.sample_format();
        let out_rate = cfg.sample_rate();
        let out_channels = cfg.channels() as usize;
        if out_rate == 0 || out_channels == 0 {
            return Err(anyhow!("Invalid output audio config"));
        }

        let settings = self.settings.clone();
        let mixer = self.mixer.clone();
        let mut scratch_48k = vec![0f32; 4096];
        let mut phase: f64 = 0.0;
        let mut prev_sample: f32 = 0.0;
        let mut curr_sample: f32 = 0.0;
        let step = VOICE_SAMPLE_RATE as f64 / out_rate as f64;
        let (mut cached_deafened, mut cached_gain) = settings
            .lock()
            .map(|s| (s.deafened, s.output_gain))
            .unwrap_or((false, 1.0));

        let mut render_mono = move |frames: usize, out_mono: &mut Vec<f32>| {
            out_mono.clear();
            if frames == 0 {
                return;
            }
            if let Ok(s) = settings.try_lock() {
                cached_deafened = s.deafened;
                cached_gain = s.output_gain;
            }
            let (deafened, gain) = (cached_deafened, cached_gain);

            if out_rate == VOICE_SAMPLE_RATE {
                if scratch_48k.len() < frames {
                    scratch_48k.resize(frames, 0.0);
                }
                if let Ok(mut m) = mixer.try_lock() {
                    m.mix_frame(&mut scratch_48k[..frames], deafened, gain);
                } else {
                    scratch_48k[..frames].fill(0.0);
                }
                out_mono.extend_from_slice(&scratch_48k[..frames]);
            } else {
                // Exact 2-sample lookahead phase-continuous linear resampler (safe for 44.1/96/192 kHz)
                let needed = (phase + frames as f64 * step).floor() as usize;
                if needed > 0 {
                    if scratch_48k.len() < needed {
                        scratch_48k.resize(needed, 0.0);
                    }
                    if let Ok(mut m) = mixer.try_lock() {
                        m.mix_frame(&mut scratch_48k[..needed], deafened, gain);
                    } else {
                        scratch_48k[..needed].fill(0.0);
                    }
                }
                for _ in 0..frames {
                    let idx = phase.floor() as usize;
                    let frac = (phase - idx as f64) as f32;
                    let (s0, s1) = if idx == 0 {
                        (prev_sample, curr_sample)
                    } else if idx == 1 {
                        (curr_sample, scratch_48k[0])
                    } else {
                        let hi = (idx - 1).min(needed.saturating_sub(1));
                        let lo = hi.saturating_sub(1);
                        (scratch_48k[lo], scratch_48k[hi])
                    };
                    out_mono.push(s0 * (1.0 - frac) + s1 * frac);
                    phase += step;
                }
                if needed == 1 {
                    prev_sample = curr_sample;
                    curr_sample = scratch_48k[0];
                } else if needed >= 2 {
                    prev_sample = scratch_48k[needed - 2];
                    curr_sample = scratch_48k[needed - 1];
                }
                phase -= needed as f64;
            }
        };

        let mut mono_out: Vec<f32> = Vec::with_capacity(2048);
        let stream_cfg = cfg.into();
        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                stream_cfg,
                move |data: &mut [f32], _| {
                    let frames = data.len() / out_channels;
                    render_mono(frames, &mut mono_out);
                    for (f, &s) in mono_out.iter().enumerate() {
                        for ch in 0..out_channels {
                            data[f * out_channels + ch] = s;
                        }
                    }
                },
                |err| warn!("Audio output error: {err}"),
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                stream_cfg,
                move |data: &mut [i16], _| {
                    let frames = data.len() / out_channels;
                    render_mono(frames, &mut mono_out);
                    for (f, &s) in mono_out.iter().enumerate() {
                        let q = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                        for ch in 0..out_channels {
                            data[f * out_channels + ch] = q;
                        }
                    }
                },
                |err| warn!("Audio output error: {err}"),
                None,
            )?,
            other => return Err(anyhow!("Unsupported output sample format: {other:?}")),
        };
        stream.play()?;
        info!("Voice output started ({out_rate} Hz, {out_channels} ch, {sample_format:?})");
        *guard = Some(stream);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_limiter_is_continuous() {
        let a = soft_limit(0.95);
        let b = soft_limit(0.9501);
        assert!((a - b).abs() < 0.001);
        assert!(soft_limit(5.0) <= 1.0);
        assert!(soft_limit(-5.0) >= -1.0);
    }

    #[test]
    fn opus_and_rnnoise_roundtrip() {
        let mut denoiser = DenoiseState::new();
        let mut enc = Encoder::builder(VOICE_SAMPLE_RATE, Channels::Mono, Application::Voip)
            .bitrate(Bitrate::Bits(96_000))
            .inband_fec(true)
            .build()
            .unwrap();
        let mut dec = Decoder::new(VOICE_SAMPLE_RATE, Channels::Mono).unwrap();

        let mut pcm = [0f32; OPUS_FRAME];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = (i as f32 * 0.05).sin() * 0.3;
        }

        let mut clean = [0f32; OPUS_FRAME];
        for half in 0..2 {
            let mut in_s = [0f32; RNNOISE_FRAME];
            let mut out_s = [0f32; RNNOISE_FRAME];
            for i in 0..RNNOISE_FRAME {
                in_s[i] = pcm[half * RNNOISE_FRAME + i] * 32767.0;
            }
            let _vad = denoiser.process_frame(&mut out_s, &in_s);
            for i in 0..RNNOISE_FRAME {
                clean[half * RNNOISE_FRAME + i] = out_s[i] / 32767.0;
            }
        }

        let mut pkt = [0u8; 512];
        let n = enc.encode_float(&clean, &mut pkt).unwrap();
        assert!(n > 0 && n < 400);

        let mut decoded = [0f32; OPUS_FRAME];
        let dn = dec.decode_float(&pkt[..n], &mut decoded, false).unwrap();
        assert_eq!(dn, OPUS_FRAME);
    }
}
