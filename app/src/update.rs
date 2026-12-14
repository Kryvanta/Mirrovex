//! In-app GitHub Releases update checker (reuses `mv_device::http_get_with_accept`).

use std::{
    sync::mpsc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use eframe::egui;
use serde::Deserialize;

const RELEASE_URL_PREFIX: &str = "https://github.com/Kryvanta/Mirrovex/";

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/Kryvanta/Mirrovex/releases/latest";

const LATEST_WEB_URL: &str = "https://github.com/Kryvanta/Mirrovex/releases/latest";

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
    html_url: Option<String>,
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_version_tuple(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim().trim_start_matches(['v', 'V']);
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

fn eval_tag(tag_name: &str, url: String, current_version: &str) -> UpdateState {
    let clean_ver = tag_name.trim_start_matches(['v', 'V']).to_string();
    if is_newer(tag_name, current_version) {
        if !url.starts_with(RELEASE_URL_PREFIX) {
            return UpdateState::Error("unexpected release URL".into());
        }
        UpdateState::Available {
            version: clean_ver,
            url,
        }
    } else {
        UpdateState::UpToDate
    }
}

fn parse_release_json(body: &[u8], current_version: &str) -> UpdateState {
    let Ok(payload) = serde_json::from_slice::<ReleasePayload>(body) else {
        return UpdateState::Error("invalid release metadata".into());
    };
    let url = payload
        .html_url
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| format!("{RELEASE_URL_PREFIX}releases/tag/{}", payload.tag_name));
    eval_tag(&payload.tag_name, url, current_version)
}

fn parse_web_fallback(body: &[u8], current_version: &str) -> Option<UpdateState> {
    if let Ok(payload) = serde_json::from_slice::<ReleasePayload>(body)
        && !payload.tag_name.is_empty()
    {
        return Some(parse_release_json(body, current_version));
    }
    let text = std::str::from_utf8(body).ok()?;
    const NEEDLE: &str = "/Kryvanta/Mirrovex/releases/tag/";
    let after = text.split(NEEDLE).nth(1)?;
    let tag: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if tag.is_empty() {
        return None;
    }
    let url = format!("{RELEASE_URL_PREFIX}releases/tag/{tag}");
    Some(eval_tag(&tag, url, current_version))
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
                Ok(rt) => {
                    let api_res = rt.block_on(mv_device::http_get_with_accept(
                        LATEST_RELEASE_API,
                        &user_agent,
                        "application/vnd.github+json",
                    ));
                    match api_res {
                        Ok((200, body)) => parse_release_json(&body, current),
                        _ => match rt.block_on(mv_device::http_get_with_accept(
                            LATEST_WEB_URL,
                            &user_agent,
                            "application/json",
                        )) {
                            Ok((200, body)) => {
                                parse_web_fallback(&body, current).unwrap_or_else(|| {
                                    UpdateState::Error("invalid release page".into())
                                })
                            }
                            Ok((status, _)) => UpdateState::Error(format!("HTTP {status}")),
                            Err(e) => UpdateState::Error(e),
                        },
                    }
                }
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
    fn version_comparison_and_url_validation() {
        assert!(is_newer("v1.2.0", "1.1.9"));
        assert!(is_newer("V2.0.0", "1.9.9"));
        assert!(!is_newer("v1.0.0", "1.0.0"));
        assert!(!is_newer("v0.9.0", "1.0.0"));

        let good = eval_tag(
            "v1.5.0",
            "https://github.com/Kryvanta/Mirrovex/releases/tag/v1.5.0".into(),
            "1.4.0",
        );
        assert!(matches!(good, UpdateState::Available { version, .. } if version == "1.5.0"));

        let bad_url = eval_tag("v1.5.0", "https://evil.example/mirrovex".into(), "1.4.0");
        assert!(matches!(bad_url, UpdateState::Error(_)));
    }
}
