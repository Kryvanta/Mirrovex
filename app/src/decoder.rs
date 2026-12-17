//! Engine 3.0 video decoder: pipes Annex-B HEVC or H.264 into `ffmpeg` and reads raw
//! YUV420p planar frames back (1.5 bytes/pixel - 62% less pipe bandwidth than RGBA and zero
//! CPU RGB conversion). Hardware decode (VideoToolbox on macOS, D3D11VA on Windows) feeds
//! the GPU YUV-to-RGB shader in `renderer.rs`.
//!
//! Supports seamless stream resets (e.g. Android rotation or foldable display transitions)
//! by restarting `ffmpeg` while keeping the same [`SharedFrame`] and [`VideoPacket`] channel.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use eframe::egui::{self, Color32, ColorImage};
use mv_device::VideoPacket;

use crate::recorder::{self, SharedRecorder};

/// Planar YUV420p decoded frame in the device's native buffer orientation.
pub struct YuvFrame {
    pub seq: u64,
    pub width: usize,
    pub height: usize,
    /// Contiguous Y, then U (w/2 * h/2), then V (w/2 * h/2) bytes.
    pub data: Vec<u8>,
}

impl YuvFrame {
    pub fn y_plane(&self) -> &[u8] {
        &self.data[..self.width * self.height]
    }

    pub fn u_plane(&self) -> &[u8] {
        let y_len = self.width * self.height;
        let uv_len = (self.width / 2) * (self.height / 2);
        &self.data[y_len..y_len + uv_len]
    }

    pub fn v_plane(&self) -> &[u8] {
        let y_len = self.width * self.height;
        let uv_len = (self.width / 2) * (self.height / 2);
        &self.data[y_len + uv_len..y_len + uv_len * 2]
    }

    /// On-demand CPU BT.709 conversion (used only for PNG screenshots or software fallback).
    pub fn to_color_image(&self) -> ColorImage {
        let w = self.width;
        let h = self.height;
        let cw = w / 2;
        let y_plane = self.y_plane();
        let u_plane = self.u_plane();
        let v_plane = self.v_plane();
        let mut pixels = vec![Color32::BLACK; w * h];
        for row in 0..h {
            let y_row = &y_plane[row * w..(row + 1) * w];
            let uv_row_off = (row / 2) * cw;
            let dst_row = &mut pixels[row * w..(row + 1) * w];
            for col in 0..w {
                let y = (y_row[col] as i32 - 16).max(0);
                let u = u_plane[uv_row_off + (col / 2)] as i32 - 128;
                let v = v_plane[uv_row_off + (col / 2)] as i32 - 128;
                // BT.709 limited-range integer approximation
                let c = y * 298;
                let r = ((c + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                let g = ((c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                let b = ((c + 541 * u + 128) >> 8).clamp(0, 255) as u8;
                dst_row[col] = Color32::from_rgb(r, g, b);
            }
        }
        ColorImage {
            size: [w, h],
            pixels,
        }
    }
}

/// A decoded frame in the device's native buffer orientation.
pub struct Frame {
    pub yuv: Arc<YuvFrame>,
}

/// Newest decoded frame, taken (moved out) by the GUI - never a queue.
pub type SharedFrame = Arc<Mutex<Option<Frame>>>;
/// Latest measured decode+pipe latency in milliseconds.
pub type SharedLatencyMs = Arc<AtomicU32>;

pub struct Decoder {
    stopped: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    H264,
}

impl Codec {
    pub fn ffmpeg_format(self) -> &'static str {
        match self {
            Codec::Hevc => "hevc",
            Codec::H264 => "h264",
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut c) = guard.take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// `ffmpeg` next to our executable wins, followed by bundle Resources, Homebrew/WinGet standard
/// locations (macOS Finder/Launchpad strips `PATH`), and finally `PATH`.
fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(name));
        if cfg!(target_os = "macos")
            && let Some(contents) = dir.parent()
        {
            candidates.push(contents.join("Resources").join(name));
        }
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join(name),
            );
        }
        candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
    } else if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/opt/homebrew/bin/ffmpeg"));
        candidates.push(PathBuf::from("/usr/local/bin/ffmpeg"));
        candidates.push(PathBuf::from("/opt/local/bin/ffmpeg"));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

pub(crate) fn no_window_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        // A GUI app has no console; without this every child start would pop one up.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

pub(crate) fn ffmpeg_command() -> Command {
    no_window_command(ffmpeg_path())
}

fn hwaccel() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["-hwaccel", "videotoolbox"]
    } else if cfg!(target_os = "windows") {
        &["-hwaccel", "d3d11va"]
    } else {
        &[]
    }
}

struct ActiveProcess {
    stdin: ChildStdin,
    timestamps: Arc<Mutex<VecDeque<Instant>>>,
}

fn spawn_ffmpeg_process(
    max_height: Option<u32>,
    codec: Codec,
    hw_decode: bool,
    slot: SharedFrame,
    latency_ms: SharedLatencyMs,
    repaint: egui::Context,
    shared_child: Arc<Mutex<Option<Child>>>,
) -> Result<ActiveProcess> {
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "info", "-nostats"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if hw_decode {
        args.extend(hwaccel().iter().map(|s| s.to_string()));
    }
    let format = codec.ffmpeg_format();
    args.extend(
        [
            "-flags",
            "low_delay",
            "-flags2",
            "fast",
            "-thread_type",
            "slice",
            "-probesize",
            "4096",
            "-analyzeduration",
            "0",
            "-f",
            format,
            "-i",
            "pipe:0",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    if let Some(h) = max_height {
        let scaler = if h <= 960 { "fast_bilinear" } else { "bicubic" };
        args.extend([
            "-vf".to_string(),
            format!("scale=-2:'min({h},ih)':flags={scaler}"),
        ]);
    }
    args.extend(
        [
            "-flush_packets",
            "1",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );

    let mut child = ffmpeg_command()
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start ffmpeg")?;

    let stdin = child.stdin.take().context("missing ffmpeg stdin pipe")?;
    let mut stdout = child.stdout.take().context("missing ffmpeg stdout pipe")?;
    let stderr = child.stderr.take().context("missing ffmpeg stderr pipe")?;
    {
        let mut guard = shared_child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = guard.replace(child) {
            let _ = old.kill();
            let _ = old.wait();
        }
    }

    let timestamps: Arc<Mutex<VecDeque<Instant>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(8)));

    // Output size is only known once ffmpeg has seen the SPS: read it from the log.
    let (size_tx, size_rx) = mpsc::channel::<(usize, usize)>();
    thread::Builder::new()
        .name("ffmpeg-log".into())
        .spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if !sent
                    && line.contains("Video: rawvideo")
                    && let Some(sz) = parse_size(&line)
                {
                    let _ = size_tx.send(sz);
                    sent = true;
                    continue;
                }
                if line.contains("rror") {
                    log::warn!("ffmpeg: {line}");
                } else if line.contains("hwaccel") || line.contains("Using device") {
                    log::info!("ffmpeg: {line}");
                } else {
                    log::debug!("ffmpeg: {line}");
                }
            }
        })?;

    let ts_out = timestamps.clone();
    thread::Builder::new()
        .name("ffmpeg-out".into())
        .spawn(move || {
            let Ok((w, h)) = size_rx.recv() else { return };
            // YUV420p requires even dimensions; ffmpeg guarantees this for H.264/HEVC.
            let y_len = w * h;
            let uv_len = (w / 2) * (h / 2);
            let frame_len = y_len + uv_len * 2;
            log::info!("Engine 3.0 decoder output {w}x{h} yuv420p ({frame_len} B/frame)");
            let mut seq = 0u64;
            loop {
                let mut bytes = vec![0u8; frame_len];
                if stdout.read_exact(&mut bytes).is_err() {
                    break;
                }
                seq += 1;
                if let Some(sent_at) = ts_out.lock().unwrap_or_else(|e| e.into_inner()).pop_front()
                {
                    latency_ms.store(
                        sent_at.elapsed().as_millis().min(9999) as u32,
                        Ordering::Relaxed,
                    );
                }
                let yuv = Arc::new(YuvFrame {
                    seq,
                    width: w,
                    height: h,
                    data: bytes,
                });
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Frame { yuv });
                repaint.request_repaint();
            }
            log::info!("decoder stopped after {seq} frames");
        })?;

    Ok(ActiveProcess { stdin, timestamps })
}

fn close_active_process(
    active: &mut Option<ActiveProcess>,
    shared_child: &Arc<Mutex<Option<Child>>>,
) {
    drop(active.take());
    if let Ok(mut guard) = shared_child.lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Start the decoder supervisor. `video` yields Annex-B chunks or reset markers.
pub fn spawn(
    video: mpsc::Receiver<VideoPacket>,
    max_height: Option<u32>,
    codec: Codec,
    hw_decode: bool,
    recorder: SharedRecorder,
    on_record_auto_stop: Arc<dyn Fn(Result<PathBuf>) + Send + Sync>,
    repaint: egui::Context,
) -> Result<(Decoder, SharedFrame, SharedLatencyMs)> {
    log::info!("decoder mode: hwaccel={hw_decode}, max_height={max_height:?}");

    let slot: SharedFrame = Arc::new(Mutex::new(None));
    let latency_ms: SharedLatencyMs = Arc::new(AtomicU32::new(0));
    let stopped = Arc::new(AtomicBool::new(false));
    let shared_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

    let slot_sup = slot.clone();
    let lat_sup = latency_ms.clone();
    let stopped_sup = stopped.clone();
    let child_sup = shared_child.clone();

    thread::Builder::new()
        .name("ffmpeg-supervisor".into())
        .spawn(move || {
            let mut active: Option<ActiveProcess> = None;
            while let Ok(pkt) = video.recv() {
                if stopped_sup.load(Ordering::Relaxed) {
                    break;
                }
                match pkt {
                    VideoPacket::Reset => {
                        log::info!("decoder resetting for stream geometry change");
                        let stopped_rec = recorder.lock().unwrap_or_else(|e| e.into_inner()).take();
                        if let Some(rec) = stopped_rec {
                            log::warn!("stopping active recording due to stream geometry change");
                            let repaint_rec = repaint.clone();
                            let cb = on_record_auto_stop.clone();
                            let _ = thread::Builder::new().name("record-stop".into()).spawn(
                                move || {
                                    let res = rec.stop();
                                    if let Err(ref e) = res {
                                        log::warn!("recording stop on stream reset failed: {e:#}");
                                    }
                                    cb(res);
                                    repaint_rec.request_repaint();
                                },
                            );
                            repaint.request_repaint();
                        }
                        close_active_process(&mut active, &child_sup);
                    }
                    VideoPacket::Data(buf) => {
                        if let Ok(mut rec_guard) = recorder.lock()
                            && let Some(rec) = rec_guard.as_ref()
                            && let Err(e) = rec.try_push(&buf)
                        {
                            log::warn!("recording write error: {e}");
                            *rec_guard = None;
                            repaint.request_repaint();
                        }
                        if active.is_none() {
                            match spawn_ffmpeg_process(
                                max_height,
                                codec,
                                hw_decode,
                                slot_sup.clone(),
                                lat_sup.clone(),
                                repaint.clone(),
                                child_sup.clone(),
                            ) {
                                Ok(proc) => active = Some(proc),
                                Err(e) => {
                                    log::error!("failed to spawn ffmpeg: {e:#}");
                                    break;
                                }
                            }
                        }
                        if let Some(proc) = active.as_mut() {
                            if proc
                                .stdin
                                .write_all(&buf)
                                .and_then(|_| proc.stdin.flush())
                                .is_err()
                            {
                                close_active_process(&mut active, &child_sup);
                                continue;
                            }
                            let is_config_only = recorder::has_param_sets(codec, &buf)
                                && !recorder::has_keyframe(codec, &buf);
                            if !is_config_only {
                                let mut q =
                                    proc.timestamps.lock().unwrap_or_else(|e| e.into_inner());
                                if q.len() >= 8 {
                                    q.pop_front();
                                }
                                q.push_back(Instant::now());
                            }
                        }
                    }
                }
            }
            close_active_process(&mut active, &child_sup);
        })?;

    Ok((
        Decoder {
            stopped,
            child: shared_child,
        },
        slot,
        latency_ms,
    ))
}

fn parse_size(line: &str) -> Option<(usize, usize)> {
    line.split(|c: char| c == ',' || c.is_whitespace())
        .find_map(|tok| {
            let (w, h) = tok.split_once('x')?;
            let (w, h) = (w.parse::<usize>().ok()?, h.parse::<usize>().ok()?);
            (w >= 16 && h >= 16).then_some((w, h))
        })
}

pub fn check_ffmpeg(language: crate::app::Language) -> Result<()> {
    match ffmpeg_command()
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) if s.success() => Ok(()),
        _ => bail!(if cfg!(windows) {
            crate::app::tr(
                language,
                "ffmpeg not found. Run `winget install ffmpeg` (then reopen Mirrovex), or place ffmpeg.exe next to mirrovex.exe.",
                "Không tìm thấy ffmpeg. Cài bằng lệnh `winget install ffmpeg` (rồi mở lại Mirrovex), hoặc chép ffmpeg.exe vào cùng thư mục với mirrovex.exe.",
            )
        } else {
            crate::app::tr(
                language,
                "ffmpeg not found. Run `brew install ffmpeg` then reopen Mirrovex.",
                "Không tìm thấy ffmpeg. Cài bằng `brew install ffmpeg` rồi mở lại Mirrovex.",
            )
        }),
    }
}
