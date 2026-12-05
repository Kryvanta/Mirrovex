//! Automatic Personalized Developer Disk Image (DDI) lookup, download, caching and mounting.
//!
//! iOS 17+ / 27+ exposes developer services (including `displayservice` and
//! `universalhidservice`) only after a Personalized Developer Disk Image is mounted.
//! By downloading the personalized payload once and signing via Apple TSS over pure Rust,
//! Mirrovex works standalone on Windows without a Mac or external tools.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::Duration,
};

use idevice::{
    IdeviceService, RsdService,
    http::HttpRequest,
    lockdown::LockdownClient,
    mobile_image_mounter::ImageMounter,
    provider::{IdeviceProvider, RsdProvider},
    rsd::RsdHandshake,
};

use crate::DeviceEvent;

const DDI_BASE_URL: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main/PersonalizedImages/Xcode_iOS_DDI_Personalized";
const MANIFEST_FILE: &str = "BuildManifest.plist";
const TRUSTCACHE_FILE: &str = "Image.dmg.trustcache";
const IMAGE_FILE: &str = "Image.dmg";

const USB_STEP_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const MOUNT_TIMEOUT: Duration = Duration::from_secs(45);

struct PersonalizedDdi {
    image: Vec<u8>,
    manifest: Vec<u8>,
    trust_cache: Vec<u8>,
}

#[derive(Clone)]
struct ProgressState {
    events: mpsc::Sender<DeviceEvent>,
    last_bucket: Arc<AtomicU8>,
}

async fn with_timeout<T>(
    dur: Duration,
    label: &str,
    fut: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(dur, fut)
        .await
        .map_err(|_| format!("{label} timed out after {}s", dur.as_secs()))?
}

/// Platform cache folder for the Personalized DDI:
/// `%APPDATA%\Mirrovex\ddi` (Windows), `~/Library/Application Support/Mirrovex/ddi` (macOS),
/// or `$XDG_CONFIG_HOME/mirrovex/ddi` (Linux).
pub fn cache_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("Mirrovex"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join("Library/Application Support/Mirrovex"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|p| p.join("mirrovex"))
    };
    base.unwrap_or_else(std::env::temp_dir).join("ddi")
}

fn local_ddi_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(env_dir) = std::env::var_os("MIRROVEX_DDI_DIR")
        && !env_dir.is_empty()
    {
        dirs.push(PathBuf::from(env_dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.join("ddi"));
    }
    dirs.push(cache_dir());
    dirs
}

fn try_load_from_dir(dir: &Path) -> Option<PersonalizedDdi> {
    let manifest = std::fs::read(dir.join(MANIFEST_FILE)).ok()?;
    let trust_cache = std::fs::read(dir.join(TRUSTCACHE_FILE)).ok()?;
    let image = std::fs::read(dir.join(IMAGE_FILE)).ok()?;
    if manifest.is_empty() || trust_cache.is_empty() || image.is_empty() {
        return None;
    }
    if plist::from_bytes::<plist::Dictionary>(&manifest).is_err() {
        return None;
    }
    Some(PersonalizedDdi {
        image,
        manifest,
        trust_cache,
    })
}

async fn download_file(url: &str, dest: &Path) -> Result<Vec<u8>, String> {
    let resp = with_timeout(DOWNLOAD_TIMEOUT, "ddi download failed: request", async {
        HttpRequest::get(url)
            .header("User-Agent", "Mirrovex")
            .send()
            .await
            .map_err(|e| format!("ddi download failed: {e:?}"))
    })
    .await?;

    if resp.status != 200 {
        return Err(format!(
            "ddi download failed: HTTP {} for {url}",
            resp.status
        ));
    }

    if let Some(expected) = resp
        .header("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        && resp.body.len() != expected
    {
        return Err(format!(
            "ddi download failed: truncated response ({} of {expected} bytes)",
            resp.body.len()
        ));
    }

    if resp.body.is_empty() {
        return Err(format!("ddi download failed: empty response for {url}"));
    }

    let tmp_name = dest
        .file_name()
        .map(|n| format!("{}.tmp", n.to_string_lossy()))
        .unwrap_or_else(|| "download.tmp".into());
    let tmp_path = dest.with_file_name(tmp_name);
    std::fs::write(&tmp_path, &resp.body).map_err(|e| {
        format!(
            "ddi download failed: cannot write {}: {e}",
            tmp_path.display()
        )
    })?;
    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    std::fs::rename(&tmp_path, dest)
        .map_err(|e| format!("ddi download failed: cannot save {}: {e}", dest.display()))?;

    Ok(resp.body)
}

async fn load_or_download(events: &mpsc::Sender<DeviceEvent>) -> Result<PersonalizedDdi, String> {
    for dir in local_ddi_dirs() {
        if let Some(ddi) = try_load_from_dir(&dir) {
            log::info!("Using cached Developer Disk Image from {}", dir.display());
            return Ok(ddi);
        }
    }

    let dir = cache_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("ddi download failed: cannot create {}: {e}", dir.display()))?;

    let _ = events.send(DeviceEvent::Status(
        "downloading Developer Disk Image...".into(),
    ));
    log::info!(
        "Downloading Personalized Developer Disk Image to {}",
        dir.display()
    );

    let manifest = download_file(
        &format!("{DDI_BASE_URL}/{MANIFEST_FILE}"),
        &dir.join(MANIFEST_FILE),
    )
    .await?;
    if plist::from_bytes::<plist::Dictionary>(&manifest).is_err() {
        let _ = std::fs::remove_file(dir.join(MANIFEST_FILE));
        return Err("ddi download failed: downloaded BuildManifest.plist is invalid".into());
    }

    let trust_cache = download_file(
        &format!("{DDI_BASE_URL}/{TRUSTCACHE_FILE}"),
        &dir.join(TRUSTCACHE_FILE),
    )
    .await?;
    let image = download_file(
        &format!("{DDI_BASE_URL}/{IMAGE_FILE}"),
        &dir.join(IMAGE_FILE),
    )
    .await?;

    Ok(PersonalizedDdi {
        image,
        manifest,
        trust_cache,
    })
}

async fn query_unique_chip_id(
    provider: &dyn IdeviceProvider,
) -> Result<(LockdownClient, u64), String> {
    with_timeout(
        USB_STEP_TIMEOUT,
        "ddi mount failed: lockdown query",
        async {
            let mut lockdown = LockdownClient::connect(provider)
                .await
                .map_err(|e| format!("ddi mount failed: lockdown connect error: {e:?}"))?;

            let val = match lockdown.get_value(Some("UniqueChipID"), None).await {
                Ok(v) => v,
                Err(_) => {
                    let pairing = provider
                        .get_pairing_file()
                        .await
                        .map_err(|e| format!("ddi mount failed: pairing file error: {e:?}"))?;
                    lockdown
                        .start_session(&pairing)
                        .await
                        .map_err(|e| format!("ddi mount failed: lockdown session error: {e:?}"))?;
                    lockdown
                        .get_value(Some("UniqueChipID"), None)
                        .await
                        .map_err(|e| format!("ddi mount failed: UniqueChipID unavailable: {e:?}"))?
                }
            };

            let ecid = val
                .as_unsigned_integer()
                .ok_or_else(|| "ddi mount failed: invalid UniqueChipID format".to_string())?;
            Ok((lockdown, ecid))
        },
    )
    .await
}

fn progress_state(events: &mpsc::Sender<DeviceEvent>) -> ProgressState {
    ProgressState {
        events: events.clone(),
        last_bucket: Arc::new(AtomicU8::new(u8::MAX)),
    }
}

async fn report_progress(((n, d), st): ((usize, usize), ProgressState)) {
    if d == 0 {
        return;
    }
    let pct = ((n as u128 * 100) / d as u128).min(100) as u8;
    let bucket = (pct / 10) * 10;
    let prev = st.last_bucket.swap(bucket, Ordering::Relaxed);
    if bucket != prev || pct == 100 {
        let _ = st.events.send(DeviceEvent::Status(format!(
            "mounting Developer Disk Image ({pct}%)..."
        )));
    }
}

/// Mounts Personalized DDI over RSD (`ImageMounter::connect_rsd`) with a keepalive `LockdownClient`.
/// Returns `Ok(true)` if freshly mounted, `Ok(false)` if already mounted.
pub async fn mount_over_rsd(
    adapter: &mut impl RsdProvider,
    handshake: &mut RsdHandshake,
    provider: &dyn IdeviceProvider,
    events: &mpsc::Sender<DeviceEvent>,
) -> Result<bool, String> {
    log::info!("DDI (RSD): querying device ECID via lockdown...");
    let (_lockdown, ecid) = query_unique_chip_id(provider).await?;

    log::info!("DDI (RSD): connecting RSD image mounter...");
    let mut mounter = with_timeout(
        USB_STEP_TIMEOUT,
        "ddi mount failed: connect RSD mounter",
        async {
            ImageMounter::connect_rsd(adapter, handshake)
                .await
                .map_err(|e| format!("ddi mount failed: cannot connect RSD image mounter: {e:?}"))
        },
    )
    .await?;

    let mounted = with_timeout(USB_STEP_TIMEOUT, "ddi mount failed: RSD lookup", async {
        Ok(matches!(mounter.lookup_image("Personalized").await, Ok(sig) if !sig.is_empty()))
    })
    .await?;
    if mounted {
        log::info!("DDI (RSD): Personalized image already mounted.");
        return Ok(false);
    }

    let ddi = load_or_download(events).await?;
    let _ = events.send(DeviceEvent::Status(
        "mounting Developer Disk Image...".into(),
    ));
    log::info!(
        "DDI (RSD): signing via Apple TSS and uploading ({} bytes)...",
        ddi.image.len()
    );
    let st = progress_state(events);

    with_timeout(MOUNT_TIMEOUT, "ddi mount failed: RSD upload/mount", async {
        mounter
            .mount_personalized_with_callback_rsd(
                adapter,
                handshake,
                ddi.image,
                ddi.trust_cache,
                &ddi.manifest,
                None,
                ecid,
                report_progress,
                st,
            )
            .await
            .map_err(|e| format!("ddi mount failed: {e:?}"))
    })
    .await?;

    Ok(true)
}

/// Fallback mounter over USB lockdown (`ImageMounter::connect`), keeping a queried `LockdownClient`
/// alive after establishing the mounter socket as required by iOS `mobile_image_mounter`.
pub async fn mount_over_lockdown(
    provider: &dyn IdeviceProvider,
    events: &mpsc::Sender<DeviceEvent>,
) -> Result<bool, String> {
    log::info!("DDI (lockdown): connecting image mounter...");
    let mut mounter = with_timeout(
        USB_STEP_TIMEOUT,
        "ddi mount failed: connect lockdown mounter",
        async {
            ImageMounter::connect(provider)
                .await
                .map_err(|e| format!("ddi mount failed: cannot connect image mounter: {e:?}"))
        },
    )
    .await?;

    // Per mobile_image_mounter docs, keep a queried LockdownClient alive after connecting mounter.
    let (_lockdown, _) = query_unique_chip_id(provider).await?;

    let mounted = with_timeout(
        USB_STEP_TIMEOUT,
        "ddi mount failed: lockdown lookup",
        async {
            Ok(matches!(mounter.lookup_image("Personalized").await, Ok(sig) if !sig.is_empty()))
        },
    )
    .await?;
    if mounted {
        log::info!("DDI (lockdown): Personalized image already mounted.");
        return Ok(false);
    }

    let ddi = load_or_download(events).await?;

    // Reconnect after any slow download while keeping a fresh LockdownClient alive.
    mounter = with_timeout(
        USB_STEP_TIMEOUT,
        "ddi mount failed: reconnect mounter",
        async {
            ImageMounter::connect(provider)
                .await
                .map_err(|e| format!("ddi mount failed: reconnect image mounter: {e:?}"))
        },
    )
    .await?;
    let (_lockdown, ecid) = query_unique_chip_id(provider).await?;

    let _ = events.send(DeviceEvent::Status(
        "mounting Developer Disk Image...".into(),
    ));
    log::info!(
        "DDI (lockdown): signing via Apple TSS and uploading ({} bytes)...",
        ddi.image.len()
    );
    let st = progress_state(events);

    with_timeout(
        MOUNT_TIMEOUT,
        "ddi mount failed: lockdown upload/mount",
        async {
            mounter
                .mount_personalized_with_callback(
                    provider,
                    ddi.image,
                    ddi.trust_cache,
                    &ddi.manifest,
                    None,
                    ecid,
                    report_progress,
                    st,
                )
                .await
                .map_err(|e| format!("ddi mount failed: {e:?}"))
        },
    )
    .await?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mirrovex-ddi-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cache_dir_ends_with_ddi() {
        let p = cache_dir();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("ddi"));
    }

    #[test]
    fn try_load_from_dir_validates_files_and_manifest() {
        let dir = temp_test_dir("validate");

        assert!(try_load_from_dir(&dir).is_none());

        std::fs::write(dir.join(IMAGE_FILE), b"dmg-bytes").unwrap();
        std::fs::write(dir.join(TRUSTCACHE_FILE), b"tc-bytes").unwrap();
        std::fs::write(dir.join(MANIFEST_FILE), b"not a valid plist").unwrap();
        assert!(try_load_from_dir(&dir).is_none());

        let valid_manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>BuildIdentities</key>
    <array/>
</dict>
</plist>"#;
        std::fs::write(dir.join(MANIFEST_FILE), valid_manifest).unwrap();
        let loaded = try_load_from_dir(&dir).expect("valid DDI directory should load");
        assert_eq!(loaded.image, b"dmg-bytes");
        assert_eq!(loaded.trust_cache, b"tc-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
