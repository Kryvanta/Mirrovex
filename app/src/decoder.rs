//! Video decoder: pipes Annex-B HEVC or H.264 into `ffmpeg` and reads raw RGBA frames
//! back. Hardware decode (VideoToolbox on macOS, D3D11VA on Windows) keeps it cheap. iPhone frames
//! stay in portrait orientation and the GUI rotates them on the GPU; Android frames are upright.
//!
//! P4 replaces this with in-process VideoToolbox / Media Foundation decoding.

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use anyhow::{Context, Result, bail};
use eframe::egui::Color32;

/// A decoded frame in the device's native buffer orientation.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<Color32>,
}

/// Newest decoded frame, taken (moved out) by the GUI - never a queue.
pub type SharedFrame = Arc<Mutex<Option<Frame>>>;

pub struct Decoder {
    child: Child,
}

#[derive(Clone, Copy)]
pub enum Codec { Hevc, H264 }

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `ffmpeg` next to our executable wins (drop `ffmpeg.exe` beside `mirrovex.exe` on Windows),
/// otherwise whatever is on PATH.
fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| name.into())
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
/// to at most that many rows; `None` keeps the stream's own size.
pub fn spawn(video: mpsc::Receiver<Vec<u8>>, max_height: Option<u32>, codec: Codec) -> Result<(Decoder, SharedFrame)> {
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "info", "-nostats"].iter().map(|s| s.to_string()).collect();
    args.extend(hwaccel().iter().map(|s| s.to_string()));
    let format = match codec { Codec::Hevc => "hevc", Codec::H264 => "h264" };
    args.extend(
        ["-flags", "low_delay", "-probesize", "65536", "-analyzeduration", "0", "-f", format, "-i", "pipe:0"]
            .iter()
            .map(|s| s.to_string()),
    );
    if let Some(h) = max_height {
        args.extend(["-vf".to_string(), format!("scale=-2:'min({h},ih)':flags=bicubic")]);
    }
    args.extend(
        ["-fps_mode", "passthrough", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"].iter().map(|s| s.to_string()),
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

    // MV_DUMP=path.h265 tees the exact Annex-B stream fed to the decoder (debugging).
    let mut dump = std::env::var("MV_DUMP").ok().and_then(|p| std::fs::File::create(p).ok());
    thread::Builder::new().name("ffmpeg-in".into()).spawn(move || {
        while let Ok(buf) = video.recv() {
            if let Some(f) = dump.as_mut() {
                let _ = f.write_all(&buf);
            }
            if stdin.write_all(&buf).and_then(|_| stdin.flush()).is_err() {
                break;
            }
        }
    })?;

    // Output size is only known once ffmpeg has seen the SPS: read it from the log.
    let (size_tx, size_rx) = mpsc::channel::<(usize, usize)>();
    thread::Builder::new().name("ffmpeg-log".into()).spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !sent && line.contains("Video: rawvideo") {
                if let Some(sz) = parse_size(&line) {
                    let _ = size_tx.send(sz);
                    sent = true;
                    continue;
                }
            }
            if line.contains("rror") {
                log::warn!("ffmpeg: {line}");
            } else {
                log::debug!("ffmpeg: {line}");
            }
        }
    })?;

    let slot: SharedFrame = Arc::new(Mutex::new(None));
    let out = slot.clone();
    thread::Builder::new().name("ffmpeg-out".into()).spawn(move || {
        let Ok((w, h)) = size_rx.recv() else { return };
        log::info!("decoder output {w}x{h}");
        let mut bytes = vec![0u8; w * h * 4];
        let mut seq = 0u64;
        while stdout.read_exact(&mut bytes).is_ok() {
            seq += 1;
            let pixels = bytes.chunks_exact(4).map(|p| Color32::from_rgb(p[0], p[1], p[2])).collect();
            *out.lock().unwrap() = Some(Frame { width: w, height: h, pixels });
        }
        log::info!("decoder stopped after {seq} frames");
    })?;

    Ok((Decoder { child }, slot))
}

fn parse_size(line: &str) -> Option<(usize, usize)> {
    line.split(|c: char| c == ',' || c.is_whitespace()).find_map(|tok| {
        let (w, h) = tok.split_once('x')?;
        let (w, h) = (w.parse::<usize>().ok()?, h.parse::<usize>().ok()?);
        (w >= 16 && h >= 16).then_some((w, h))
    })
}

pub fn check_ffmpeg() -> Result<()> {
    match command().arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status() {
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
