//! In-app GitHub Releases update checker (reuses `mv_device::http_get`).

use std::{sync::mpsc, thread};

use eframe::egui;
use serde::Deserialize;

const RELEASE_URL_PREFIX: &str = "https://github.com/Kryvanta/Mirrovex/";

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/Kryvanta/Mirrovex/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available { version: String, url: String },
    Error(String),
}

#[derive(Deserialize)]
struct ReleasePayload {
    tag_name: String,
    html_url: String,
}

fn parse_version_tuple(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn is_newer(latest_tag: &str, current_version: &str) -> bool {
    match (
        parse_version_tuple(latest_tag),
        parse_version_tuple(current_version),
    ) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

fn parse_release_json(body: &[u8], current_version: &str) -> UpdateState {
    let Ok(payload) = serde_json::from_slice::<ReleasePayload>(body) else {
        return UpdateState::Error("invalid release metadata".into());
    };
    let clean_ver = payload.tag_name.trim_start_matches('v').to_string();
    if is_newer(&payload.tag_name, current_version) {
        if !payload.html_url.starts_with(RELEASE_URL_PREFIX) {
            return UpdateState::Error("unexpected release URL".into());
        }
        UpdateState::Available {
            version: clean_ver,
            url: payload.html_url,
        }
    } else {
        UpdateState::UpToDate
    }
}

pub fn check_latest(ctx: egui::Context) -> mpsc::Receiver<UpdateState> {
    let (tx, rx) = mpsc::channel();
    let tx_err = tx.clone();
    if let Err(e) = thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let current = env!("CARGO_PKG_VERSION");
            let user_agent = format!("Mirrovex/{current}");
            let state = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => match rt.block_on(mv_device::http_get(LATEST_RELEASE_API, &user_agent)) {
                    Ok((200, body)) => parse_release_json(&body, current),
                    Ok((status, _)) => UpdateState::Error(format!("HTTP {status}")),
                    Err(e) => UpdateState::Error(e),
                },
                Err(e) => UpdateState::Error(format!("runtime error: {e}")),
            };
            let _ = tx.send(state);
            ctx.request_repaint();
        })
    {
        let _ = tx_err.send(UpdateState::Error(format!(
            "cannot start update check: {e}"
        )));
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(is_newer("v0.3.1", "0.3.0"));
        assert!(is_newer("0.4.0", "0.3.9"));
        assert!(!is_newer("v0.3.0", "0.3.0"));
        assert!(!is_newer("v0.2.4", "0.3.0"));
        assert!(!is_newer("v0.3.0-rc1", "0.3.0"));
    }

    #[test]
    fn parses_github_release_response() {
        let json = br#"{"tag_name":"v9.9.9","html_url":"https://github.com/Kryvanta/Mirrovex/releases/tag/v9.9.9"}"#;
        assert_eq!(
            parse_release_json(json, "0.3.0"),
            UpdateState::Available {
                version: "9.9.9".into(),
                url: "https://github.com/Kryvanta/Mirrovex/releases/tag/v9.9.9".into(),
            }
        );
        let same = br#"{"tag_name":"v0.3.0","html_url":"https://example.com"}"#;
        assert_eq!(parse_release_json(same, "0.3.0"), UpdateState::UpToDate);
    }
}
