//! Uncaught panic reporter for Mirrovex: writes `last-crash.txt` on panic and offers a one-time
//! GitHub issue prompt on the next launch. Nothing is sent automatically.

use std::{backtrace::Backtrace, fmt::Write as _, fs, panic::PanicHookInfo, path::PathBuf};

use crate::logbuf::LogLines;

const REPO: &str = "Kryvanta/Mirrovex";
const MAX_REPORT_CHARS: usize = 6000;
const MAX_URL_BODY_CHARS: usize = 2800;

fn crash_file_path() -> PathBuf {
    mv_device::app_data_dir("crash").join("last-crash.txt")
}

fn format_panic_report(info: &PanicHookInfo<'_>, logs: &LogLines) -> String {
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "unknown panic payload"
    };
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "unknown location".to_owned());

    let mut out = String::new();
    let _ = writeln!(out, "Exception: panic: {payload}");
    let _ = writeln!(out, "Location: {location}");
    let _ = writeln!(
        out,
        "Mirrovex: {} ({} / {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(out, "\nBacktrace:\n{}", Backtrace::force_capture());
    let snap = logs.snapshot();
    if !snap.is_empty() {
        let _ = writeln!(out, "\nRecent logs:");
        let start = snap.len().saturating_sub(40);
        for (_, line) in &snap[start..] {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

pub fn install(logs: LogLines) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let path = crash_file_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let report = format_panic_report(info, &logs);
        let _ = fs::write(&path, report);
        previous(info);
    }));
}

pub fn take_last_report() -> Option<String> {
    let path = crash_file_path();
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clipped: String = trimmed.chars().take(MAX_REPORT_CHARS).collect();
    if trimmed.chars().count() > MAX_REPORT_CHARS {
        Some(format!("{clipped}\n..."))
    } else {
        Some(clipped)
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

pub fn issue_url(report: &str) -> String {
    let first_exc = report
        .lines()
        .find_map(|l| l.strip_prefix("Exception:"))
        .map(str::trim)
        .unwrap_or("");
    let short_exc: String = first_exc.chars().take(80).collect();
    let title = if short_exc.is_empty() {
        format!("[Crash] Mirrovex {}", env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            "[Crash] Mirrovex {} - {short_exc}",
            env!("CARGO_PKG_VERSION")
        )
    };
    let short_report: String = report.chars().take(MAX_URL_BODY_CHARS).collect();
    let body = format!(
        "**Mirrovex:** {}\n**Platform:** {} / {}\n**What were you doing?**\n\n\n```\n{}\n```",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        short_report
    );
    format!(
        "https://github.com/{REPO}/issues/new?title={}&labels=bug&body={}",
        percent_encode(&title),
        percent_encode(&body)
    )
}

pub fn bug_report_url() -> String {
    let title = format!("[Bug] Mirrovex {}", env!("CARGO_PKG_VERSION"));
    let body = format!(
        "**Mirrovex:** {}\n**Platform:** {} / {}\n**Description:**\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    format!(
        "https://github.com/{REPO}/issues/new?title={}&labels=bug&body={}",
        percent_encode(&title),
        percent_encode(&body)
    )
}
