//! Screen recording (MP4 via bundled ffmpeg) and PNG screenshot export.

use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use eframe::egui::ColorImage;
use mv_device::has_annexb_nal;
use mv_touch::Orientation;

use crate::decoder;

pub type SharedRecorder = Arc<Mutex<Option<Recorder>>>;

pub struct Recorder {
    path: PathBuf,
    codec: decoder::Codec,
    child: Child,
    stdin: Option<ChildStdin>,
    started_keyframe: bool,
    cached_params: Vec<u8>,
}

impl Recorder {
    pub fn start(path: PathBuf, codec: decoder::Codec) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create capture directory {}", parent.display()))?;
        }
        let format = match codec {
            decoder::Codec::Hevc => "hevc",
            decoder::Codec::H264 => "h264",
        };
        let mut child = decoder::ffmpeg_command()
            .args([
                "-hide_banner",
                "-loglevel",
                "warning",
                "-y",
                "-f",
                format,
                "-i",
                "pipe:0",
                "-c:v",
                "copy",
                "-movflags",
                "+faststart",
            ])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start ffmpeg for recording")?;
        let stdin = child.stdin.take();
        Ok(Self {
            path,
            codec,
            child,
            stdin,
            started_keyframe: false,
            cached_params: Vec::new(),
        })
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Ok(());
        };
        if !self.started_keyframe {
            if has_param_sets(self.codec, chunk) && !has_keyframe(self.codec, chunk) {
                if self.cached_params.len() + chunk.len() > 8192 {
                    self.cached_params.clear();
                }
                self.cached_params.extend_from_slice(chunk);
                return Ok(());
            }
            if !has_keyframe(self.codec, chunk) {
                return Ok(());
            }
            if !has_param_sets(self.codec, chunk) && !self.cached_params.is_empty() {
                stdin.write_all(&self.cached_params)?;
            }
            self.started_keyframe = true;
        }
        stdin.write_all(chunk)?;
        Ok(())
    }

    pub fn stop(mut self) -> Result<PathBuf> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(st) = self.child.try_wait()? {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                bail!("recording finalize timed out");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        if !self.started_keyframe {
            let _ = fs::remove_file(&self.path);
            bail!("no keyframe received before recording stopped");
        }
        if !status.success() {
            bail!("ffmpeg recording exited with {status}");
        }
        Ok(self.path.clone())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn save_screenshot_png(
    image: &ColorImage,
    orientation: Orientation,
    path: &Path,
) -> Result<()> {
    let rotated = rotate_color_image(image, orientation);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create capture directory {}", parent.display()))?;
    }
    let file =
        File::create(path).with_context(|| format!("create screenshot file {}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, rotated.size[0] as u32, rotated.size[1] as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().context("write PNG header")?;
    let mut rgba = Vec::with_capacity(rotated.pixels.len() * 4);
    for px in &rotated.pixels {
        rgba.extend_from_slice(&px.to_srgba_unmultiplied());
    }
    png_writer
        .write_image_data(&rgba)
        .context("write PNG image data")?;
    Ok(())
}

fn rotate_color_image(image: &ColorImage, orientation: Orientation) -> ColorImage {
    let [w, h] = image.size;
    if w == 0 || h == 0 || orientation == Orientation::Portrait {
        return image.clone();
    }
    let (out_w, out_h) = if orientation.is_landscape() {
        (h, w)
    } else {
        (w, h)
    };
    let mut pixels = vec![eframe::egui::Color32::TRANSPARENT; out_w * out_h];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match orientation {
                Orientation::Portrait => (x, y),
                // view_to_native for Ccw90: (1 - v, u) -> screen top-left (u=0,v=0) is native (1,0)
                Orientation::Ccw90 => (y, w - 1 - x),
                // view_to_native for Cw90: (v, 1 - u) -> screen top-left (u=0,v=0) is native (0,1)
                Orientation::Cw90 => (h - 1 - y, x),
                Orientation::Rot180 => (w - 1 - x, h - 1 - y),
            };
            pixels[ny * out_w + nx] = image.pixels[y * w + x];
        }
    }
    ColorImage {
        size: [out_w, out_h],
        pixels,
    }
}

pub fn default_capture_dir() -> PathBuf {
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    };
    home.unwrap_or_else(std::env::temp_dir)
        .join("Pictures")
        .join("Mirrovex")
}

pub fn capture_filename(prefix: &str, ext: &str) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (y, m, d, hh, mm, ss) = utc_ymdhms(secs);
    format!("{prefix}-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}.{ext}")
}

fn utc_ymdhms(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d, hh, mm, ss)
}

pub(crate) fn has_keyframe(codec: decoder::Codec, data: &[u8]) -> bool {
    match codec {
        decoder::Codec::Hevc => has_annexb_nal(data, |h| (16..=21).contains(&((h >> 1) & 0x3F))),
        decoder::Codec::H264 => has_annexb_nal(data, |h| (h & 0x1F) == 5),
    }
}

pub(crate) fn has_param_sets(codec: decoder::Codec, data: &[u8]) -> bool {
    match codec {
        decoder::Codec::Hevc => has_annexb_nal(data, |h| (32..=34).contains(&((h >> 1) & 0x3F))),
        decoder::Codec::H264 => has_annexb_nal(data, |h| matches!(h & 0x1F, 7 | 8)),
    }
}
