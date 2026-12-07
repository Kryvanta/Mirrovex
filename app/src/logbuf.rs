//! Logger for a GUI app: keeps the last lines for the in-app log panel, appends everything to a
//! file (`mirrovex.log` in the temp folder) for bug reports, and still prints to stderr.

use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

const KEEP: usize = 400;

#[derive(Clone)]
pub struct LogLines(Arc<Mutex<VecDeque<(log::Level, String)>>>);

impl Default for LogLines {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(VecDeque::with_capacity(KEEP))))
    }
}

impl LogLines {
    pub fn snapshot(&self) -> Vec<(log::Level, String)> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

struct Logger {
    lines: LogLines,
    file: Option<Mutex<File>>,
    max: log::LevelFilter,
}

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= self.max
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
        let line = format!("{h:02}:{m:02}:{s:02} {:<5} {}", r.level(), r.args());
        eprintln!("{line}");
        if let Some(f) = &self.file {
            let _ = writeln!(f.lock().unwrap_or_else(|e| e.into_inner()), "{line}");
        }
        // Per-frame debug noise stays out of the panel.
        if r.level() <= log::Level::Info {
            let mut q = self.lines.0.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() == KEEP {
                q.pop_front();
            }
            q.push_back((r.level(), line));
        }
    }

    fn flush(&self) {}
}

pub fn log_path() -> PathBuf {
    std::env::temp_dir().join("mirrovex.log")
}

/// Install the logger. `RUST_LOG=debug` raises the level (file + stderr).
pub fn init() -> LogLines {
    let lines = LogLines::default();
    let max = match std::env::var("RUST_LOG").ok().as_deref() {
        Some(v) if v.contains("trace") => log::LevelFilter::Trace,
        Some(v) if v.contains("debug") => log::LevelFilter::Debug,
        _ => log::LevelFilter::Info,
    };
    let file = File::create(log_path()).ok().map(Mutex::new);
    let logger = Logger {
        lines: lines.clone(),
        file,
        max,
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(max);
    }
    lines
}
