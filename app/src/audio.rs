//! Low-latency USB audio playback (cpal) and recorder audio forwarding for Android streams.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

use cpal::{
    SampleFormat, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use mv_device::AudioPacket;

use crate::recorder::SharedRecorder;

/// Shared active audio format `(sample_rate, channels)` announced by the device.
pub type SharedAudioFormat = Arc<Mutex<Option<(u32, u16)>>>;

struct RingState {
    buf: VecDeque<f32>,
    max_samples: usize,
    src_rate: u32,
    src_channels: usize,
    frac_pos: f64,
    last_frame: [f32; 2],
}

impl RingState {
    fn new(src_rate: u32, src_channels: usize) -> Self {
        let ch = src_channels.clamp(1, 2);
        // Cap ring buffer at ~140 ms so live playback latency stays tight.
        let max_samples = ((src_rate as usize) * ch * 140) / 1000;
        Self {
            buf: VecDeque::with_capacity(max_samples),
            max_samples: max_samples.max(ch * 512),
            src_rate: src_rate.max(8000),
            src_channels: ch,
            frac_pos: 0.0,
            last_frame: [0.0, 0.0],
        }
    }

    fn push_s16le(&mut self, bytes: &[u8]) {
        for &chunk in bytes.as_chunks::<2>().0 {
            let s = i16::from_le_bytes(chunk) as f32 / 32768.0;
            self.buf.push_back(s);
        }
        if self.buf.len() > self.max_samples {
            let excess = self.buf.len() - self.max_samples;
            // Keep frame alignment when dropping stale samples.
            let drop_count = (excess / self.src_channels) * self.src_channels;
            self.buf.drain(..drop_count);
        }
    }

    fn pop_src_frame(&mut self) -> Option<[f32; 2]> {
        if self.buf.len() < self.src_channels {
            return None;
        }
        if self.src_channels == 1 {
            let s = self.buf.pop_front()?;
            Some([s, s])
        } else {
            let l = self.buf.pop_front()?;
            let r = self.buf.pop_front()?;
            Some([l, r])
        }
    }

    fn fill_output(&mut self, out_rate: u32, out_channels: usize, out: &mut [f32]) {
        let step = (self.src_rate as f64) / (out_rate.max(8000) as f64);
        let ch = out_channels.max(1);
        for frame in out.chunks_mut(ch) {
            while self.frac_pos >= 1.0 {
                if let Some(f) = self.pop_src_frame() {
                    self.last_frame = f;
                } else {
                    self.last_frame = [0.0, 0.0];
                    self.frac_pos = 0.0;
                    break;
                }
                self.frac_pos -= 1.0;
            }
            let next = if self.buf.len() >= self.src_channels {
                if self.src_channels == 1 {
                    [self.buf[0], self.buf[0]]
                } else {
                    [self.buf[0], self.buf[1]]
                }
            } else {
                self.last_frame
            };
            let t = self.frac_pos as f32;
            let l = self.last_frame[0] + (next[0] - self.last_frame[0]) * t;
            let r = self.last_frame[1] + (next[1] - self.last_frame[1]) * t;
            if ch == 1 {
                frame[0] = (l + r) * 0.5;
            } else {
                frame[0] = l;
                frame[1] = r;
                for extra in &mut frame[2..] {
                    *extra = 0.0;
                }
            }
            self.frac_pos += step;
        }
    }
}

pub struct AudioPlayer {
    muted: Arc<AtomicBool>,
    format: SharedAudioFormat,
    _thread: Option<JoinHandle<()>>,
}

impl AudioPlayer {
    pub fn spawn(
        rx: mpsc::Receiver<AudioPacket>,
        recorder: SharedRecorder,
        initial_muted: bool,
    ) -> Self {
        let muted = Arc::new(AtomicBool::new(initial_muted));
        let format: SharedAudioFormat = Arc::new(Mutex::new(None));
        let muted_bg = muted.clone();
        let format_bg = format.clone();
        let handle = thread::Builder::new()
            .name("audio-player".into())
            .spawn(move || run_audio_loop(rx, recorder, muted_bg, format_bg))
            .ok();
        Self {
            muted,
            format,
            _thread: handle,
        }
    }

    pub fn set_muted(&self, mute: bool) {
        self.muted.store(mute, Ordering::Relaxed);
    }

    pub fn active_format(&self) -> Option<(u32, u16)> {
        *self.format.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn run_audio_loop(
    rx: mpsc::Receiver<AudioPacket>,
    recorder: SharedRecorder,
    muted: Arc<AtomicBool>,
    format_out: SharedAudioFormat,
) {
    let mut ring: Option<Arc<Mutex<RingState>>> = None;
    let mut _stream: Option<Stream> = None;

    while let Ok(pkt) = rx.recv() {
        match pkt {
            AudioPacket::Config {
                sample_rate,
                channels,
            } => {
                log::info!("android audio active: {sample_rate} Hz, {channels} ch");
                *format_out.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((sample_rate, channels));
                let state = Arc::new(Mutex::new(RingState::new(sample_rate, channels as usize)));
                _stream = open_output_stream(state.clone(), muted.clone());
                ring = Some(state);
            }
            AudioPacket::Pcm(bytes) => {
                if let Ok(guard) = recorder.lock()
                    && let Some(rec) = guard.as_ref()
                {
                    let _ = rec.try_push_audio(&bytes);
                }
                if !muted.load(Ordering::Relaxed)
                    && let Some(r) = ring.as_ref()
                    && let Ok(mut guard) = r.lock()
                {
                    guard.push_s16le(&bytes);
                }
            }
        }
    }
    *format_out.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn open_output_stream(ring: Arc<Mutex<RingState>>, muted: Arc<AtomicBool>) -> Option<Stream> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let out_rate = config.sample_rate.0;
    let out_channels = config.channels as usize;

    let err_fn = |err| log::warn!("audio output stream error: {err}");
    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if muted.load(Ordering::Relaxed) {
                    data.fill(0.0);
                    return;
                }
                if let Ok(mut guard) = ring.lock() {
                    guard.fill_output(out_rate, out_channels, data);
                } else {
                    data.fill(0.0);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                if muted.load(Ordering::Relaxed) {
                    data.fill(0);
                    return;
                }
                let mut tmp = vec![0.0f32; data.len()];
                if let Ok(mut guard) = ring.lock() {
                    guard.fill_output(out_rate, out_channels, &mut tmp);
                }
                for (dst, &src) in data.iter_mut().zip(&tmp) {
                    *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            &config,
            move |data: &mut [u16], _| {
                if muted.load(Ordering::Relaxed) {
                    data.fill(u16::MAX / 2);
                    return;
                }
                let mut tmp = vec![0.0f32; data.len()];
                if let Ok(mut guard) = ring.lock() {
                    guard.fill_output(out_rate, out_channels, &mut tmp);
                }
                for (dst, &src) in data.iter_mut().zip(&tmp) {
                    *dst = ((src.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16;
                }
            },
            err_fn,
            None,
        ),
        other => {
            log::warn!("unsupported audio sample format: {other:?}");
            return None;
        }
    };
    match stream {
        Ok(s) => {
            if let Err(e) = s.play() {
                log::warn!("cannot start audio output playback: {e}");
                return None;
            }
            Some(s)
        }
        Err(e) => {
            log::warn!("cannot open audio output stream: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_state_resamples_and_caps_latency() {
        let mut ring = RingState::new(48_000, 2);
        // Push 1 second of audio (way above 140ms cap)
        let mut pcm = Vec::with_capacity(48_000 * 4);
        for _ in 0..48_000 {
            pcm.extend_from_slice(&16_384i16.to_le_bytes());
            pcm.extend_from_slice(&(-16_384i16).to_le_bytes());
        }
        ring.push_s16le(&pcm);
        assert!(ring.buf.len() <= ring.max_samples);

        let mut out = vec![0.0f32; 64];
        ring.fill_output(44_100, 2, &mut out);
        assert!(out.iter().any(|&v| v.abs() > 0.1));
    }
}
