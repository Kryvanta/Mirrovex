//! Video decoder: pipes Annex-B HEVC or H.264 into `ffmpeg` and reads raw RGBA frames
//! back. Hardware decode (VideoToolbox on macOS, D3D11VA on Windows) keeps it cheap. iPhone frames
//! stay in portrait orientation and the GUI rotates them on the GPU; Android frames are upright.
//!
//! P4 replaces this with in-process VideoToolbox / Media Foundation decoding.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use eframe::egui::{self, ColorImage};

/// A decoded frame in the device's native buffer orientation.
pub struct Frame {
    pub image: ColorImage,
}

/// Newest decoded frame, taken (moved out) by the GUI - never a queue.
pub type SharedFrame = Arc<Mutex<Option<Frame>>>;
/// Latest measured decode+pipe latency in milliseconds (HEVC AU in -> RGB frame out).
pub type SharedLatencyMs = Arc<AtomicU32>;

pub struct Decoder {
    child: Child,
}

#[derive(Clone, Copy)]
pub enum Codec {
    Hevc,
    H264,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

fn command() -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg_path());
    #[cfg(windows)]
    {
        // A GUI app has no console; without this every ffmpeg start would pop one up.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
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

/// Start ffmpeg. `video` yields Annex-B chunks. `max_height` scales the picture down
/// to at most that many rows; `None` keeps the stream's own size. The fast preset
/// favors decode speed; higher presets preserve detail when downscaling.
pub fn spawn(
    video: mpsc::Receiver<Vec<u8>>,
    max_height: Option<u32>,
    codec: Codec,
    hw_decode: bool,
    repaint: egui::Context,
) -> Result<(Decoder, SharedFrame, SharedLatencyMs)> {
    log::info!("decoder mode: hwaccel={hw_decode}, max_height={max_height:?}");
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "info", "-nostats"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if hw_decode {
        args.extend(hwaccel().iter().map(|s| s.to_string()));
    }
    let format = match codec {
        Codec::Hevc => "hevc",
        Codec::H264 => "h264",
    };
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
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );

    let mut child = command()
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start ffmpeg")?;

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let timestamps: Arc<Mutex<VecDeque<Instant>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(8)));
    let ts_in = timestamps.clone();

    // MV_DUMP=path.h265 tees the exact Annex-B stream fed to the decoder (debugging).
    let mut dump = std::env::var("MV_DUMP")
        .ok()
        .and_then(|p| std::fs::File::create(p).ok());
    thread::Builder::new()
        .name("ffmpeg-in".into())
        .spawn(move || {
            while let Ok(buf) = video.recv() {
                if let Some(f) = dump.as_mut() {
                    let _ = f.write_all(&buf);
                }
                if stdin.write_all(&buf).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
                if matches!(codec, Codec::Hevc) {
                    let mut q = ts_in.lock().unwrap();
                    if q.len() >= 8 {
                        q.pop_front();
                    }
                    q.push_back(Instant::now());
                }
            }
        })?;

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

    let slot: SharedFrame = Arc::new(Mutex::new(None));
    let out = slot.clone();
    let latency_ms: SharedLatencyMs = Arc::new(AtomicU32::new(0));
    let latency_out = latency_ms.clone();
    let ts_out = timestamps;
    thread::Builder::new()
        .name("ffmpeg-out".into())
        .spawn(move || {
            let Ok((w, h)) = size_rx.recv() else { return };
            log::info!("decoder output {w}x{h}");
            let mut bytes = vec![0u8; w * h * 3];
            let mut seq = 0u64;
            while stdout.read_exact(&mut bytes).is_ok() {
                seq += 1;
                if matches!(codec, Codec::Hevc)
                    && let Some(sent_at) = ts_out.lock().unwrap().pop_front()
                {
                    latency_out.store(
                        sent_at.elapsed().as_millis().min(9999) as u32,
                        Ordering::Relaxed,
                    );
                }
                let image = ColorImage::from_rgb([w, h], &bytes);
                *out.lock().unwrap() = Some(Frame { image });
                repaint.request_repaint();
            }
            log::info!("decoder stopped after {seq} frames");
        })?;

    Ok((Decoder { child }, slot, latency_ms))
}

fn parse_size(line: &str) -> Option<(usize, usize)> {
    line.split(|c: char| c == ',' || c.is_whitespace())
        .find_map(|tok| {
            let (w, h) = tok.split_once('x')?;
            let (w, h) = (w.parse::<usize>().ok()?, h.parse::<usize>().ok()?);
            (w >= 16 && h >= 16).then_some((w, h))
        })
}

pub fn check_ffmpeg() -> Result<()> {
    match command()
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) if s.success() => Ok(()),
        _ => bail!(if cfg!(windows) {
            "Không tìm thấy ffmpeg. Cài bằng lệnh `winget install ffmpeg` (rồi mở lại Mirrovex), hoặc chép ffmpeg.exe vào cùng thư mục với mirrovex.exe."
        } else {
            "Không tìm thấy ffmpeg. Cài bằng `brew install ffmpeg` rồi mở lại Mirrovex."
        }),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_ffmpeg_output_line() {
        let l = "  Stream #0:0: Video: rawvideo (RGBA / 0x41424752), rgba(pc, gbr/unknown/unknown, progressive), 880x1920, q=2-31, 220800 kb/s, 60 fps";
        assert_eq!(super::parse_size(l), Some((880, 1920)));
    }
}
