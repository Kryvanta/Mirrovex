//! Screen recording (MP4 via bundled ffmpeg) and PNG screenshot export.

use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use eframe::egui::ColorImage;
use mv_device::has_annexb_nal;
use mv_touch::Orientation;

use crate::decoder;

pub type SharedRecorder = Arc<Mutex<Option<Recorder>>>;

fn rotation_metadata_degrees(orientation: Orientation) -> Option<&'static str> {
    match orientation {
        Orientation::Portrait => None,
        Orientation::Cw90 => Some("90"),
        Orientation::Rot180 => Some("180"),
        Orientation::Ccw90 => Some("270"),
    }
}

pub struct Recorder {
    path: PathBuf,
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    audio_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    writer: Option<JoinHandle<Result<bool>>>,
    audio_writer: Option<JoinHandle<()>>,
    child: Child,
}

impl Recorder {
    pub fn start(
        path: PathBuf,
        codec: decoder::Codec,
        orientation: Orientation,
        audio_format: Option<(u32, u16)>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create capture directory {}", parent.display()))?;
        }
        let started_keyframe_flag = Arc::new(AtomicBool::new(false));
        let mut audio_tx: Option<mpsc::SyncSender<Vec<u8>>> = None;
        let mut audio_writer: Option<JoinHandle<()>> = None;
        let audio_listener = if audio_format.is_some() {
            Some(
                TcpListener::bind("127.0.0.1:0")
                    .context("bind local audio mux socket for recording")?,
            )
        } else {
            None
        };

        let format = codec.ffmpeg_format();
        let mut cmd = decoder::ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-y",
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            format,
            "-i",
            "pipe:0",
        ]);
        if let (Some((sr, ch)), Some(listener)) = (audio_format, audio_listener.as_ref()) {
            let port = listener.local_addr()?.port();
            cmd.args([
                "-thread_queue_size",
                "256",
                "-use_wallclock_as_timestamps",
                "1",
                "-f",
                "s16le",
                "-ar",
                &sr.to_string(),
                "-ac",
                &ch.to_string(),
                "-i",
                &format!("tcp://127.0.0.1:{port}"),
            ]);
        }
        cmd.args(["-c:v", "copy"]);
        if audio_format.is_some() {
            cmd.args(["-c:a", "aac", "-b:a", "192k", "-shortest"]);
        }
        if let Some(rot) = rotation_metadata_degrees(orientation) {
            cmd.args(["-metadata:s:v:0", &format!("rotate={rot}")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&path);

        if let Some(listener) = audio_listener {
            let (atx, arx) = mpsc::sync_channel::<Vec<u8>>(64);
            let kf_flag = started_keyframe_flag.clone();
            let handle = thread::Builder::new()
                .name("record-audio-writer".into())
                .spawn(move || {
                    let _ = listener.set_nonblocking(false);
                    if let Ok((mut stream, _)) = listener.accept() {
                        let _ = stream.set_nodelay(true);
                        while let Ok(chunk) = arx.recv() {
                            if !kf_flag.load(Ordering::Relaxed) {
                                continue;
                            }
                            if stream.write_all(&chunk).is_err() {
                                break;
                            }
                        }
                        let _ = stream.flush();
                    }
                })
                .context("cannot spawn audio recorder writer thread")?;
            audio_tx = Some(atx);
            audio_writer = Some(handle);
        }

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start ffmpeg for recording")?;
        let mut stdin = child.stdin.take().context("missing recorder stdin pipe")?;
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(32);
        let kf_flag = started_keyframe_flag;
        let writer = thread::Builder::new()
            .name("record-writer".into())
            .spawn(move || -> Result<bool> {
                let mut started_keyframe = false;
                let mut cached_params = Vec::new();
                while let Ok(chunk) = rx.recv() {
                    if !started_keyframe {
                        if has_param_sets(codec, &chunk) && !has_keyframe(codec, &chunk) {
                            if cached_params.len() + chunk.len() > 8192 {
                                cached_params.clear();
                            }
                            cached_params.extend_from_slice(&chunk);
                            continue;
                        }
                        if !has_keyframe(codec, &chunk) {
                            continue;
                        }
                        if !has_param_sets(codec, &chunk) && !cached_params.is_empty() {
                            stdin.write_all(&cached_params)?;
                        }
                        started_keyframe = true;
                        kf_flag.store(true, Ordering::Relaxed);
                    }
                    stdin.write_all(&chunk)?;
                }
                let _ = stdin.flush();
                drop(stdin);
                Ok(started_keyframe)
            })
            .context("cannot spawn recorder writer thread")?;
        Ok(Self {
            path,
            tx: Some(tx),
            audio_tx,
            writer: Some(writer),
            audio_writer,
            child,
        })
    }

    /// Non-blocking enqueue so the live decoder thread never stalls on disk or muxer I/O.
    pub fn try_push(&self, chunk: &[u8]) -> Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        match tx.try_send(chunk.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                log::warn!("recorder queue full; dropping video chunk to keep live stream smooth");
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => bail!("recorder writer stopped"),
        }
    }

    /// Non-blocking audio PCM enqueue for recordings with USB audio.
    pub fn try_push_audio(&self, pcm: &[u8]) -> Result<()> {
        let Some(tx) = self.audio_tx.as_ref() else {
            return Ok(());
        };
        match tx.try_send(pcm.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => Ok(()),
        }
    }

    pub fn stop(mut self) -> Result<PathBuf> {
        drop(self.tx.take());
        drop(self.audio_tx.take());
        let started_keyframe = match self.writer.take() {
            Some(handle) => match handle.join() {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    let _ = fs::remove_file(&self.path);
                    return Err(e);
                }
                Err(_) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    let _ = fs::remove_file(&self.path);
                    bail!("recorder writer panicked");
                }
            },
            None => false,
        };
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
        if let Some(handle) = self.audio_writer.take() {
            let _ = handle.join();
        }
        if !started_keyframe {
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
        drop(self.tx.take());
        drop(self.audio_tx.take());
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.audio_writer.take() {
            let _ = handle.join();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_and_hevc_nal_detection() {
        let h264_sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e];
        let h264_idr = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        let h264_non_idr = [0, 0, 0, 1, 0x41, 0x9a];

        assert!(has_param_sets(decoder::Codec::H264, &h264_sps));
        assert!(!has_keyframe(decoder::Codec::H264, &h264_sps));
        assert!(has_keyframe(decoder::Codec::H264, &h264_idr));
        assert!(!has_keyframe(decoder::Codec::H264, &h264_non_idr));

        let hevc_vps = [0, 0, 0, 1, 32 << 1, 0x01];
        let hevc_idr = [0, 0, 0, 1, 19 << 1, 0x01];
        assert!(has_param_sets(decoder::Codec::Hevc, &hevc_vps));
        assert!(has_keyframe(decoder::Codec::Hevc, &hevc_idr));
    }

    #[test]
    fn utc_timestamp_and_rotation_metadata() {
        assert_eq!(utc_ymdhms(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(rotation_metadata_degrees(Orientation::Portrait), None);
        assert_eq!(rotation_metadata_degrees(Orientation::Ccw90), Some("270"));
        assert_eq!(rotation_metadata_degrees(Orientation::Cw90), Some("90"));
    }
}
