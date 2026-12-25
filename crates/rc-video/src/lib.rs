#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use rc_protocol::{short_peer_id, StreamMeta, VideoCodec, VideoFrameHeader};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;
use tracing::{info, warn};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Cpu,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoCapabilities {
    pub ffmpeg_path: Option<String>,
    pub vendor: GpuVendor,
    pub encoder_h264: String,
    pub has_ddagrab: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub monitor_index: u32,
    pub window_title: Option<String>,
    pub capture_audio: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            monitor_index: 0,
            window_title: None,
            capture_audio: false,
        }
    }
}

/// Safely locate `ffmpeg.exe` without spawning `where.exe` (prevents CWD/PATH hijacking).
pub fn find_ffmpeg() -> Option<PathBuf> {
    // 1. Bundled next to current executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in ["ffmpeg.exe", "ffmpeg\\ffmpeg.exe"] {
                let p = dir.join(rel);
                if p.is_file() {
                    return std::fs::canonicalize(p).ok();
                }
            }
        }
    }
    // 2. Local AppData Cordex directory
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let bundled = PathBuf::from(&local)
            .join("Cordex")
            .join("ffmpeg")
            .join("ffmpeg.exe");
        if bundled.is_file() {
            return std::fs::canonicalize(bundled).ok();
        }
    }
    // 3. Absolute directories in PATH only (skip empty/relative entries like ".")
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join("ffmpeg.exe");
            if cand.is_file() {
                return std::fs::canonicalize(cand).ok();
            }
        }
    }
    None
}

/// Probe hardware GPU encoders and DXGI capture support.
pub fn detect_capabilities() -> VideoCapabilities {
    let Some(ffmpeg) = find_ffmpeg() else {
        return VideoCapabilities {
            ffmpeg_path: None,
            vendor: GpuVendor::Cpu,
            encoder_h264: "libx264".into(),
            has_ddagrab: false,
        };
    };

    let encoders_out = run_hidden_sync(&ffmpeg, &["-hide_banner", "-encoders"]).unwrap_or_default();
    let filters_out = run_hidden_sync(&ffmpeg, &["-hide_banner", "-filters"]).unwrap_or_default();
    let has_ddagrab = filters_out.contains("ddagrab");

    let candidates = [
        (GpuVendor::Nvidia, "h264_nvenc"),
        (GpuVendor::Amd, "h264_amf"),
        (GpuVendor::Intel, "h264_qsv"),
    ];

    for (vendor, enc) in candidates {
        if encoders_out.contains(enc) && probe_encoder(&ffmpeg, enc) {
            return VideoCapabilities {
                ffmpeg_path: Some(ffmpeg.to_string_lossy().into_owned()),
                vendor,
                encoder_h264: enc.into(),
                has_ddagrab,
            };
        }
    }

    VideoCapabilities {
        ffmpeg_path: Some(ffmpeg.to_string_lossy().into_owned()),
        vendor: GpuVendor::Cpu,
        encoder_h264: "libx264".into(),
        has_ddagrab,
    }
}

fn run_hidden_sync(bin: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(512 * 1024).read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        match child.try_wait() {
            Ok(Some(_)) => {
                let bytes = reader.join().unwrap_or_default();
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn probe_encoder(ffmpeg: &Path, encoder: &str) -> bool {
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:r=30:d=0.05",
        "-pix_fmt",
        "nv12",
        "-frames:v",
        "1",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// Active screen capture + hardware H.264 Annex-B streamer with Watch-on-Demand support.
pub struct ScreenStreamer {
    stop_flag: Arc<AtomicBool>,
    viewer_count: Arc<AtomicU32>,
    wake: Arc<Notify>,
    active_child: Arc<std::sync::Mutex<Option<tokio::process::Child>>>,
    meta: StreamMeta,
}

impl Drop for ScreenStreamer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl ScreenStreamer {
    pub fn meta(&self) -> StreamMeta {
        self.meta.clone()
    }

    pub fn set_viewer_count(&self, count: u32) {
        self.viewer_count.store(count, Ordering::Relaxed);
        self.wake.notify_one();
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.wake.notify_one();
        // Keep Child in slot so background loop awaits exit cleanly (prevents DXGI/NVENC lock race)
        if let Ok(mut g) = self.active_child.lock() {
            if let Some(c) = g.as_mut() {
                let _ = c.start_kill();
            }
        }
    }

    pub fn start<F>(
        caps: VideoCapabilities,
        cfg: StreamConfig,
        my_peer_id: String,
        mut on_frame: F,
    ) -> Result<Self>
    where
        F: FnMut(VideoFrameHeader, Bytes) + Send + 'static,
    {
        let ffmpeg_path = caps
            .ffmpeg_path
            .clone()
            .ok_or_else(|| anyhow!("FFmpeg не найден. Установите FFmpeg для захвата экрана."))?;

        let fps = cfg.fps.clamp(15, 60);
        let bitrate = cfg.bitrate_kbps.clamp(1000, 30000);
        let width = cfg.width.clamp(640, 3840) & !1;
        let height = cfg.height.clamp(360, 2160) & !1;
        let monitor_index = cfg.monitor_index.min(16);
        let safe_window_title = cfg.window_title.and_then(|t| {
            let clean: String = t.chars().filter(|c| !c.is_control()).take(256).collect();
            if clean.is_empty() { None } else { Some(clean) }
        });

        let meta = StreamMeta {
            width,
            height,
            fps,
            codec: VideoCodec::H264,
            has_audio: false,
            bitrate_kbps: bitrate,
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let viewer_count = Arc::new(AtomicU32::new(1));
        let wake = Arc::new(Notify::new());
        let active_child: Arc<std::sync::Mutex<Option<tokio::process::Child>>> =
            Arc::new(std::sync::Mutex::new(None));
        let stop_clone = stop_flag.clone();
        let viewers_clone = viewer_count.clone();
        let wake_clone = wake.clone();
        let child_slot = active_child.clone();
        let streamer_short = short_peer_id(&my_peer_id);

        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow!("Tokio runtime is required to start screen capture"))?;

        rt.spawn(async move {
            let mut frame_id: u32 = 0;
            let start_ts = Instant::now();
            let mut fast_failures: u32 = 0;
            let mut use_ddagrab = caps.has_ddagrab;
            let mut active_vendor = caps.vendor;

            while !stop_clone.load(Ordering::SeqCst) {
                if viewers_clone.load(Ordering::Relaxed) == 0 {
                    tokio::select! {
                        _ = wake_clone.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                    continue;
                }

                let launch_ts = Instant::now();
                let mut cmd = Command::new(&ffmpeg_path);
                cmd.kill_on_drop(true)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                #[cfg(windows)]
                {
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }

                let mut args: Vec<String> = vec![
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "error".into(),
                    "-fflags".into(),
                    "nobuffer".into(),
                    "-flags".into(),
                    "low_delay".into(),
                ];

                if let Some(ref title) = safe_window_title {
                    args.extend([
                        "-f".into(),
                        "gdigrab".into(),
                        "-framerate".into(),
                        fps.to_string(),
                        "-i".into(),
                        format!("title={title}"),
                        "-vf".into(),
                        format!("scale={width}:{height}:flags=fast_bilinear,format=nv12"),
                    ]);
                } else if use_ddagrab {
                    args.extend([
                        "-f".into(),
                        "lavfi".into(),
                        "-i".into(),
                        format!(
                            "ddagrab=framerate={fps}:output_idx={monitor_index}:draw_mouse=1:output_fmt=bgra,hwdownload,format=bgra,scale={width}:{height}:flags=fast_bilinear,format=nv12"
                        ),
                    ]);
                } else {
                    args.extend([
                        "-f".into(),
                        "gdigrab".into(),
                        "-framerate".into(),
                        fps.to_string(),
                        "-i".into(),
                        "desktop".into(),
                        "-vf".into(),
                        format!("scale={width}:{height}:flags=fast_bilinear,format=nv12"),
                    ]);
                }

                let gop = fps.to_string();
                let br = format!("{bitrate}k");
                let buf = format!("{}k", bitrate / 2);

                match active_vendor {
                    GpuVendor::Nvidia => {
                        args.extend([
                            "-c:v".into(),
                            "h264_nvenc".into(),
                            "-profile:v".into(),
                            "main".into(),
                            "-preset".into(),
                            "p4".into(),
                            "-tune".into(),
                            "ull".into(),
                            "-rc".into(),
                            "cbr".into(),
                            "-b:v".into(),
                            br.clone(),
                            "-maxrate".into(),
                            br,
                            "-bufsize".into(),
                            buf,
                            "-bf".into(),
                            "0".into(),
                            "-g".into(),
                            gop,
                        ]);
                    }
                    GpuVendor::Amd => {
                        // In ultralowlatency usage AMF disables B-frames natively; passing -bf 0 fails on some drivers
                        args.extend([
                            "-c:v".into(),
                            "h264_amf".into(),
                            "-profile:v".into(),
                            "main".into(),
                            "-usage".into(),
                            "ultralowlatency".into(),
                            "-quality".into(),
                            "speed".into(),
                            "-rc".into(),
                            "cbr".into(),
                            "-b:v".into(),
                            br.clone(),
                            "-maxrate".into(),
                            br,
                            "-bufsize".into(),
                            buf,
                            "-g".into(),
                            gop,
                        ]);
                    }
                    GpuVendor::Intel => {
                        args.extend([
                            "-c:v".into(),
                            "h264_qsv".into(),
                            "-profile:v".into(),
                            "main".into(),
                            "-preset".into(),
                            "veryfast".into(),
                            "-async_depth".into(),
                            "1".into(),
                            "-look_ahead".into(),
                            "0".into(),
                            "-b:v".into(),
                            br.clone(),
                            "-maxrate".into(),
                            br,
                            "-bufsize".into(),
                            buf,
                            "-bf".into(),
                            "0".into(),
                            "-idr_interval".into(),
                            "0".into(),
                            "-g".into(),
                            gop,
                        ]);
                    }
                    GpuVendor::Cpu => {
                        args.extend([
                            "-c:v".into(),
                            "libx264".into(),
                            "-profile:v".into(),
                            "main".into(),
                            "-preset".into(),
                            "ultrafast".into(),
                            "-tune".into(),
                            "zerolatency".into(),
                            "-slices".into(),
                            "1".into(),
                            "-b:v".into(),
                            br.clone(),
                            "-maxrate".into(),
                            br,
                            "-bufsize".into(),
                            buf,
                            "-bf".into(),
                            "0".into(),
                            "-g".into(),
                            gop,
                        ]);
                    }
                }

                args.extend(["-f".into(), "h264".into(), "pipe:1".into()]);
                cmd.args(&args);

                let Ok(mut child) = cmd.spawn().context("spawn ffmpeg capture") else {
                    warn!("Failed to spawn ffmpeg screen capture");
                    break;
                };
                info!("Screen capture started via {}", caps.encoder_h264);

                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill().await;
                    break;
                };
                if let Ok(mut g) = child_slot.lock() {
                    if let Some(mut old) = g.replace(child) {
                        let _ = old.start_kill();
                    }
                }
                if stop_clone.load(Ordering::SeqCst) {
                    let old_c = child_slot.lock().ok().and_then(|mut g| g.take());
                    if let Some(mut c) = old_c {
                        let _ = c.kill().await;
                    }
                    break;
                }

                let mut read_buf = vec![0u8; 64 * 1024];
                let mut acc = Vec::with_capacity(256 * 1024);
                let mut last_sps: Option<Vec<u8>> = None;
                let mut last_pps: Option<Vec<u8>> = None;
                let mut au_buf: Vec<u8> = Vec::with_capacity(128 * 1024);
                let mut au_is_idr = false;
                let mut au_has_vcl = false;

                let mut flush_au = |au_buf: &mut Vec<u8>,
                                    au_is_idr: &mut bool,
                                    au_has_vcl: &mut bool,
                                    last_sps: &Option<Vec<u8>>,
                                    last_pps: &Option<Vec<u8>>| {
                    if !*au_has_vcl || au_buf.is_empty() {
                        au_buf.clear();
                        *au_is_idr = false;
                        *au_has_vcl = false;
                        return;
                    }
                    if *au_is_idr && (last_sps.is_none() || last_pps.is_none()) {
                        au_buf.clear();
                        *au_is_idr = false;
                        *au_has_vcl = false;
                        return;
                    }
                    let payload = if *au_is_idr {
                        let sps = last_sps.as_ref().unwrap();
                        let pps = last_pps.as_ref().unwrap();
                        let mut full = Vec::with_capacity(sps.len() + pps.len() + au_buf.len());
                        full.extend_from_slice(sps);
                        full.extend_from_slice(pps);
                        full.extend_from_slice(au_buf);
                        Bytes::from(full)
                    } else {
                        Bytes::copy_from_slice(au_buf)
                    };
                    let is_idr = *au_is_idr;
                    au_buf.clear();
                    *au_is_idr = false;
                    *au_has_vcl = false;

                    frame_id = frame_id.wrapping_add(1);
                    let header = VideoFrameHeader {
                        streamer_short,
                        frame_id,
                        timestamp_us: start_ts.elapsed().as_micros() as u64,
                        is_keyframe: is_idr,
                        codec: VideoCodec::H264,
                        payload_len: payload.len() as u32,
                    };
                    on_frame(header, payload);
                };

                while !stop_clone.load(Ordering::SeqCst)
                    && viewers_clone.load(Ordering::Relaxed) > 0
                {
                    let n = tokio::select! {
                        _ = wake_clone.notified() => {
                            if stop_clone.load(Ordering::SeqCst) || viewers_clone.load(Ordering::Relaxed) == 0 {
                                break;
                            }
                            continue;
                        }
                        res = stdout.read(&mut read_buf) => match res {
                            Ok(0) => {
                                // Drain trailing NAL unit remaining in accumulator on EOF
                                if let Some((pos, sc_len)) = find_start_code(&acc, 0) {
                                    let nal = acc[pos..].to_vec();
                                    let nal_type = nal.get(sc_len).copied().unwrap_or(0) & 0x1F;
                                    if matches!(nal_type, 1 | 5) {
                                        let new_pic = nal.get(sc_len + 1).map(|b| (b & 0x80) != 0).unwrap_or(true);
                                        if au_has_vcl && new_pic {
                                            flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                        }
                                        au_buf.extend_from_slice(&nal);
                                        au_has_vcl = true;
                                        if nal_type == 5 {
                                            au_is_idr = true;
                                        }
                                    }
                                    flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                }
                                break;
                            }
                            Ok(n) => n,
                            Err(_) => break,
                        }
                    };

                    if acc.len() + n > 8 * 1024 * 1024 {
                        acc.clear();
                        au_buf.clear();
                        au_has_vcl = false;
                        au_is_idr = false;
                    }
                    acc.extend_from_slice(&read_buf[..n]);

                    while let Some((nal, nal_type, sc_len)) = pop_next_nal(&mut acc) {
                        match nal_type {
                            6 | 9 => {
                                if au_has_vcl {
                                    flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                }
                                continue;
                            }
                            7 => {
                                if au_has_vcl {
                                    flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                }
                                last_sps = Some(nal);
                                continue;
                            }
                            8 => {
                                if au_has_vcl {
                                    flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                }
                                last_pps = Some(nal);
                                continue;
                            }
                            // Group multi-slice VCL NALs into a single Access Unit for WebCodecs
                            1 | 5 => {
                                let first_mb_zero = nal
                                    .get(sc_len + 1)
                                    .map(|b| (b & 0x80) != 0)
                                    .unwrap_or(true);
                                if au_has_vcl && first_mb_zero {
                                    flush_au(&mut au_buf, &mut au_is_idr, &mut au_has_vcl, &last_sps, &last_pps);
                                }
                                if au_buf.len() + nal.len() <= 4 * 1024 * 1024 {
                                    au_buf.extend_from_slice(&nal);
                                    au_has_vcl = true;
                                    if nal_type == 5 {
                                        au_is_idr = true;
                                    }
                                }
                            }
                            _ => continue,
                        }
                    }
                }

                let old_child = child_slot.lock().ok().and_then(|mut g| g.take());
                if let Some(mut c) = old_child {
                    let _ = c.kill().await;
                }

                // Protect against tight respawn spin-loop with ddagrab -> gdigrab -> libx264 fallback
                if !stop_clone.load(Ordering::SeqCst)
                    && viewers_clone.load(Ordering::Relaxed) > 0
                {
                    if launch_ts.elapsed() < Duration::from_secs(2) {
                        fast_failures += 1;
                        if use_ddagrab && safe_window_title.is_none() {
                            warn!("ddagrab exited immediately, falling back to gdigrab");
                            use_ddagrab = false;
                            continue;
                        }
                        if active_vendor != GpuVendor::Cpu {
                            warn!("HW encoder failed, falling back to CPU libx264");
                            active_vendor = GpuVendor::Cpu;
                            continue;
                        }
                        if fast_failures >= 5 {
                            warn!("FFmpeg failed 5 times quickly, stopping screen capture");
                            break;
                        }
                        let backoff = Duration::from_millis(500 * (1 << fast_failures.min(3)));
                        tokio::select! {
                            _ = wake_clone.notified() => {}
                            _ = tokio::time::sleep(backoff) => {}
                        }
                    } else {
                        fast_failures = 0;
                    }
                }
            }
            info!("Screen capture stopped");
        });

        Ok(Self {
            stop_flag,
            viewer_count,
            wake,
            active_child,
            meta,
        })
    }
}

/// Extract one complete Annex-B NAL unit when the following start code is present.
/// Returns `(nal_with_start_code, nal_unit_type, start_code_len)`.
fn pop_next_nal(buf: &mut Vec<u8>) -> Option<(Vec<u8>, u8, usize)> {
    let first = find_start_code(buf, 0)?;
    if first.0 > 0 {
        buf.drain(..first.0);
    }
    let second = find_start_code(buf, first.1)?;
    let nal: Vec<u8> = buf.drain(..second.0).collect();
    let header_byte = nal.get(first.1).copied().unwrap_or(0);
    let nal_type = header_byte & 0x1F;
    Some((nal, nal_type, first.1))
}

fn find_start_code(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    if buf.len() < from + 3 {
        return None;
    }
    let mut i = from;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}
