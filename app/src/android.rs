//! Android mirror and input backend (Android Engine 2.0).
//!
//! Pushes an embedded DEX agent (`mirrovex-agent.jar`) to `/data/local/tmp`, forwards an abstract
//! socket via `adb forward`, streams low-latency MediaCodec H.264 with auto-rotation, and
//! injects 5-finger `MotionEvent` reports + nav keys.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use mv_device::{
    AudioPacket, Button, DeviceCapabilities, DeviceControl, DeviceEvent, DeviceIo, VideoPacket,
    coalesce_pending_touch,
};
use mv_touch::Contact;

const AGENT_JAR: &[u8] = include_bytes!("../assets/mirrovex-agent.jar");

const MSG_VIDEO_CONFIG: u8 = 1;
const MSG_VIDEO_DATA: u8 = 2;
const MSG_AUDIO_CONFIG: u8 = 3;
const MSG_AUDIO_DATA: u8 = 4;
const MSG_CLIPBOARD: u8 = 5;
const MSG_ACTIVE_APP: u8 = 6;
const MSG_TELEMETRY: u8 = 7;

const CODEC_H264: u8 = 0;
const CODEC_HEVC: u8 = 1;

const CMD_TOUCH_FRAME: u8 = 1;
const CMD_KEY_EVENT: u8 = 2;
const CMD_SET_SCREEN_POWER: u8 = 3;
const CMD_SET_CLIPBOARD: u8 = 4;
const CMD_SET_AUDIO: u8 = 5;

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn agent_remote_path(jar: &[u8]) -> String {
    format!("/data/local/tmp/mirrovex-agent-{:016x}.jar", fnv1a_64(jar))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidDevice {
    pub serial: String,
    pub model: Option<String>,
    pub is_wifi: bool,
    state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsService {
    pub instance: String,
    pub service_type: String,
    pub address: String,
}

impl MdnsService {
    pub fn is_pairing(&self) -> bool {
        self.service_type.contains("pairing")
    }
}

#[derive(Debug, Clone, Default)]
pub struct AndroidConfig {
    pub max_height: Option<u32>,
    pub include_wifi: bool,
    pub selected_serial: Option<String>,
    pub enable_audio: bool,
    pub prefer_hevc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoConfig {
    logical_width: u32,
    logical_height: u32,
    enc_width: u32,
    enc_height: u32,
    rotation: u8,
    codec: u8,
}

impl VideoConfig {
    fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() != 17 && buf.len() != 18 {
            return None;
        }
        Some(Self {
            logical_width: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
            logical_height: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            enc_width: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            enc_height: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            rotation: buf[16],
            codec: if buf.len() == 18 { buf[17] } else { CODEC_H264 },
        })
    }
}

fn adb_path() -> PathBuf {
    let bin = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(bin));
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = std::env::var_os(var) {
            candidates.push(PathBuf::from(root).join("platform-tools").join(bin));
        }
    }
    if cfg!(windows) {
        for var in ["LOCALAPPDATA", "USERPROFILE"] {
            if let Some(dir) = std::env::var_os(var) {
                let p = if var == "USERPROFILE" {
                    PathBuf::from(dir).join("AppData").join("Local")
                } else {
                    PathBuf::from(dir)
                };
                candidates.push(
                    p.join("Android")
                        .join("Sdk")
                        .join("platform-tools")
                        .join(bin),
                );
            }
        }
        candidates.push(PathBuf::from(r"C:\platform-tools\adb.exe"));
    } else if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(
                PathBuf::from(home)
                    .join("Library")
                    .join("Android")
                    .join("sdk")
                    .join("platform-tools")
                    .join(bin),
            );
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin/adb"));
        candidates.push(PathBuf::from("/usr/local/bin/adb"));
    } else if let Some(home) = std::env::var_os("HOME") {
        candidates.push(
            PathBuf::from(home)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join(bin),
        );
    }

    candidates
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(bin))
}

fn adb() -> Command {
    crate::decoder::no_window_command(adb_path())
}

fn output(args: &[&str]) -> Result<String, String> {
    let out = adb()
        .args(args)
        .output()
        .map_err(|e| format!("cannot start adb: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "adb {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn is_wifi_serial(serial: &str) -> bool {
    serial.contains(':') || serial.contains("._adb")
}

fn parse_devices(list: &str) -> Vec<AndroidDevice> {
    list.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("List of devices")
                || trimmed.starts_with('*')
            {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let serial = parts.next()?;
            if serial.starts_with("emulator-") {
                return None;
            }
            let state = parts.next()?;
            let model =
                parts.find_map(|tok| tok.strip_prefix("model:").map(|m| m.replace('_', " ")));
            Some(AndroidDevice {
                serial: serial.to_owned(),
                model,
                is_wifi: is_wifi_serial(serial),
                state: state.to_owned(),
            })
        })
        .collect()
}

fn resolve_adb_target(serial: Option<&str>) -> Result<String, String> {
    match serial.filter(|s| !s.trim().is_empty()) {
        Some(s) => Ok(s.to_owned()),
        None => {
            let devices = list_devices(true)?;
            devices
                .iter()
                .find(|d| !d.is_wifi)
                .or_else(|| devices.first())
                .map(|d| d.serial.clone())
                .ok_or_else(|| "no Android device found via adb".to_owned())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DroppedAction {
    ApkInstall,
    FilePush,
}

pub(crate) fn classify_dropped_path(path: &Path) -> DroppedAction {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("apk"))
    {
        DroppedAction::ApkInstall
    } else {
        DroppedAction::FilePush
    }
}

/// Installs a dropped `.apk` or pushes any other dropped file to `/sdcard/Download/` over ADB.
pub fn transfer_dropped_file(
    serial: Option<&str>,
    path: &Path,
) -> Result<(DroppedAction, String), String> {
    if !path.is_file() {
        return Err("dropped item is not a regular file".to_owned());
    }
    let path_str = path
        .to_str()
        .ok_or_else(|| "invalid UTF-8 file path".to_owned())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_owned();
    let target = resolve_adb_target(serial)?;
    let action = classify_dropped_path(path);
    match action {
        DroppedAction::ApkInstall => {
            output(&["-s", &target, "install", "-r", path_str])?;
        }
        DroppedAction::FilePush => {
            output(&["-s", &target, "push", path_str, "/sdcard/Download/"])?;
        }
    }
    Ok((action, name))
}

fn encode_adb_input_text(text: &str) -> Result<String, String> {
    let normalized = text.replace("\r\n", "\n").replace(['\r', '\n'], " ");
    let trimmed = normalized.trim_end();
    if trimmed.is_empty() {
        return Err("clipboard text is empty".to_owned());
    }
    if !trimmed.is_ascii() {
        return Err("ADB text paste supports ASCII characters only".to_owned());
    }
    let with_spaces = trimmed.replace(' ', "%s");
    let escaped = with_spaces.replace('\'', "'\\''");
    Ok(format!("'{escaped}'"))
}

/// Sends a clipboard text snippet to the active Android device via `adb shell input text`.
pub fn send_text(serial: Option<&str>, text: &str) -> Result<usize, String> {
    let count = text.chars().count();
    if count > 512 {
        return Err("paste text exceeds 512 characters".to_owned());
    }
    let encoded = encode_adb_input_text(text)?;
    let target = resolve_adb_target(serial)?;
    let cmd = format!("input text {encoded}");
    output(&["-s", &target, "shell", &cmd])?;
    Ok(count)
}

fn build_agent_command(
    remote_path: &str,
    socket_name: &str,
    max_size: u32,
    bitrate: u32,
    prefer_hevc: bool,
) -> String {
    let codec_arg = if prefer_hevc { "hevc" } else { "h264" };
    format!(
        "CLASSPATH={remote_path} app_process / dev.kryvanta.mirrovex.Agent {socket_name} {max_size} {bitrate} 60 {codec_arg}"
    )
}

pub fn list_devices(include_wifi: bool) -> Result<Vec<AndroidDevice>, String> {
    let list = output(&["devices", "-l"])?;
    Ok(parse_devices(&list)
        .into_iter()
        .filter(|d| d.state == "device" && (include_wifi || !d.is_wifi))
        .collect())
}

fn validate_host_port(raw: &str) -> Result<String, String> {
    let addr = raw.trim();
    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return Err("expected IP:Port (for example 192.168.1.20:37421)".into());
    };
    if host.trim().is_empty() {
        return Err("missing host before ':'".into());
    }
    let port: u16 = port_str
        .trim()
        .parse()
        .map_err(|_| "invalid port number".to_string())?;
    if port == 0 {
        return Err("port must be greater than 0".into());
    }
    Ok(format!("{}:{port}", host.trim()))
}

pub(crate) fn parse_mdns_services(raw: &str) -> Vec<MdnsService> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("List of") || trimmed.starts_with('*') {
                return None;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 3 {
                return None;
            }
            let service_type = parts[1];
            if !service_type.contains("_adb") {
                return None;
            }
            let address = parts[2];
            if !address.contains(':') {
                return None;
            }
            Some(MdnsService {
                instance: parts[0].to_owned(),
                service_type: service_type.to_owned(),
                address: address.to_owned(),
            })
        })
        .collect()
}

/// Discovers nearby Android 11+ Wireless Debugging devices advertised via mDNS on the LAN.
pub fn discover_wifi_services() -> Result<Vec<MdnsService>, String> {
    let raw = output(&["mdns", "services"])?;
    Ok(parse_mdns_services(&raw))
}

/// Pairs an Android 11+ Wireless Debugging endpoint using its 6-digit pairing code.
pub fn pair_wifi(addr: &str, code: &str) -> Result<String, String> {
    let endpoint = validate_host_port(addr)?;
    let digits: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != 6 {
        return Err("pairing code must be 6 digits".into());
    }
    let out = output(&["pair", &endpoint, &digits])?;
    let trimmed = out.trim();
    if trimmed.to_lowercase().contains("failed") || trimmed.to_lowercase().contains("error") {
        return Err(trimmed.to_owned());
    }
    Ok(if trimmed.is_empty() {
        format!("Paired {endpoint}")
    } else {
        trimmed.to_owned()
    })
}

/// Connects ADB to an Android Wireless Debugging or TCP/IP `IP:Port` endpoint.
pub fn connect_wifi(addr: &str) -> Result<String, String> {
    let endpoint = validate_host_port(addr)?;
    let out = output(&["connect", &endpoint])?;
    let trimmed = out.trim();
    let lower = trimmed.to_lowercase();
    if lower.contains("failed") || lower.contains("unable") || lower.contains("cannot") {
        return Err(trimmed.to_owned());
    }
    Ok(if trimmed.is_empty() {
        format!("Connected {endpoint}")
    } else {
        trimmed.to_owned()
    })
}

fn parse_device_wlan_ip(route_output: &str) -> Option<String> {
    for line in route_output.lines() {
        let mut iter = line.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "src"
                && let Some(ip) = iter.next()
                && ip.contains('.')
                && !ip.starts_with("127.")
            {
                return Some(ip.to_owned());
            }
        }
    }
    None
}

/// Switches a USB-connected Android phone into ADB TCP/IP mode on port 5555 and connects to it.
pub fn enable_tcpip_over_usb(serial: Option<&str>) -> Result<String, String> {
    let target = resolve_adb_target(serial)?;
    if is_wifi_serial(&target) {
        return Ok(format!("Already connected over Wi-Fi ({target})"));
    }
    let route = output(&["-s", &target, "shell", "ip", "route"])?;
    let ip = parse_device_wlan_ip(&route)
        .ok_or_else(|| "could not detect phone Wi-Fi IP (join the same Wi-Fi first)".to_string())?;
    output(&["-s", &target, "tcpip", "5555"])?;
    std::thread::sleep(Duration::from_millis(600));
    connect_wifi(&format!("{ip}:5555"))
}

fn select_device(list: &str, cfg: &AndroidConfig) -> Result<String, String> {
    let all = parse_devices(list);
    if let Some(target) = cfg.selected_serial.as_deref() {
        if let Some(found) = all.iter().find(|d| d.serial == target) {
            if found.state == "unauthorized" {
                return Err(
                    "Android device unauthorized; unlock phone and tap Allow USB debugging".into(),
                );
            }
            if found.state == "device" {
                return Ok(found.serial.clone());
            }
        }
        return Err(format!("selected Android device {target} is not connected"));
    }

    let eligible: Vec<&AndroidDevice> = all
        .iter()
        .filter(|d| d.state == "device" && (cfg.include_wifi || !d.is_wifi))
        .collect();

    if let Some(usb) = eligible.iter().find(|d| !d.is_wifi) {
        return Ok(usb.serial.clone());
    }
    if let Some(first) = eligible.first() {
        return Ok(first.serial.clone());
    }
    if all
        .iter()
        .any(|d| d.state == "unauthorized" && (cfg.include_wifi || !d.is_wifi))
    {
        return Err("Android device unauthorized; unlock phone and tap Allow USB debugging".into());
    }
    Err("no authorized Android device on USB; enable USB debugging and accept the prompt".into())
}

fn resolve_device(cfg: &AndroidConfig) -> Result<String, String> {
    let list = output(&["devices", "-l"])?;
    select_device(&list, cfg)
}

fn bitrate_for_max_height(max_height: Option<u32>, hevc: bool) -> u32 {
    let base = match max_height {
        Some(h) if h <= 960 => 6_000_000,
        Some(h) if h <= 1280 => 8_000_000,
        Some(h) if h <= 1920 => 12_000_000,
        _ => 16_000_000,
    };
    if hevc { (base * 65) / 100 } else { base }
}

fn ensure_agent_pushed(serial: &str) -> Result<String, String> {
    let remote_path = agent_remote_path(AGENT_JAR);
    let expected = AGENT_JAR.len().to_string();
    if let Ok(wc) = output(&["-s", serial, "shell", "wc", "-c", &remote_path])
        && wc.split_whitespace().next() == Some(expected.as_str())
    {
        return Ok(remote_path);
    }

    let _ = output(&[
        "-s",
        serial,
        "shell",
        "rm -f /data/local/tmp/mirrovex-agent*.jar",
    ]);
    let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        std::env::temp_dir().join(format!("mirrovex-agent-{}-{seq}.jar", std::process::id()));
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    std::fs::write(&tmp_path, AGENT_JAR)
        .map_err(|e| format!("cannot write temporary agent jar: {e}"))?;
    let _guard = TempGuard(tmp_path.clone());
    let tmp_str = tmp_path.to_string_lossy();
    output(&["-s", serial, "push", &tmp_str, &remote_path])?;
    Ok(remote_path)
}

struct ForwardGuard {
    serial: String,
    port: u16,
}

impl Drop for ForwardGuard {
    fn drop(&mut self) {
        let spec = format!("tcp:{}", self.port);
        let _ = output(&["-s", &self.serial, "forward", "--remove", &spec]);
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pick_unused_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot bind local port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("cannot inspect local port: {e}"))?
        .port();
    Ok(port)
}

fn read_agent_packet<R: Read>(reader: &mut R) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("agent frame too large: {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((kind, payload))
}

fn encode_touch_frame(contacts: &[Contact]) -> Vec<u8> {
    let count = contacts.len().min(u8::MAX as usize);
    let mut buf = Vec::with_capacity(2 + count * 6);
    buf.push(CMD_TOUCH_FRAME);
    buf.push(count as u8);
    for c in contacts.iter().take(count) {
        buf.push(c.identity);
        buf.push(u8::from(c.touching));
        buf.extend_from_slice(&c.pos.x.to_be_bytes());
        buf.extend_from_slice(&c.pos.y.to_be_bytes());
    }
    buf
}

fn android_keycode(button: Button) -> i32 {
    match button {
        Button::Home => 3,        // KEYCODE_HOME
        Button::Lock => 26,       // KEYCODE_POWER
        Button::VolumeUp => 24,   // KEYCODE_VOLUME_UP
        Button::VolumeDown => 25, // KEYCODE_VOLUME_DOWN
        Button::Back => 4,        // KEYCODE_BACK
        Button::Recents => 187,   // KEYCODE_APP_SWITCH
    }
}

fn encode_key_event(button: Button) -> [u8; 5] {
    let code = android_keycode(button).to_be_bytes();
    [CMD_KEY_EVENT, code[0], code[1], code[2], code[3]]
}

fn encode_screen_power(on: bool) -> [u8; 2] {
    [CMD_SET_SCREEN_POWER, u8::from(on)]
}

fn encode_set_audio(enable: bool) -> [u8; 2] {
    [CMD_SET_AUDIO, u8::from(enable)]
}

fn encode_set_clipboard(text: &str, paste: bool) -> Vec<u8> {
    let bytes = text.as_bytes();
    let len = bytes.len().min(64 * 1024);
    let mut out = Vec::with_capacity(1 + 4 + len + 1);
    out.push(CMD_SET_CLIPBOARD);
    out.extend_from_slice(&(len as u32).to_be_bytes());
    out.extend_from_slice(&bytes[..len]);
    out.push(u8::from(paste));
    out
}

fn connect_with_retry(
    port: u16,
    child: &mut Child,
    deadline: Instant,
) -> Result<TcpStream, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("android agent exited early ({status})"));
        }
        match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!("timed out connecting to android agent: {e}"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub fn run(mut io: DeviceIo, cfg: AndroidConfig) {
    loop {
        if io.cancelled.load(Ordering::Relaxed) || io.touches.is_closed() {
            return;
        }
        match session(&mut io, &cfg) {
            Ok(()) => return,
            Err(e) => {
                if io.cancelled.load(Ordering::Relaxed) || io.touches.is_closed() {
                    return;
                }
                let _ = io.events.send(DeviceEvent::Error(e));
            }
        }
        if io.cancelled.load(Ordering::Relaxed) || io.touches.is_closed() {
            return;
        }
        while io.touches.try_recv().is_ok() {}
        while io.buttons.try_recv().is_ok() {}
        while io.controls.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn session(io: &mut DeviceIo, cfg: &AndroidConfig) -> Result<(), String> {
    let _ = io
        .events
        .send(DeviceEvent::Status("looking for Android on USB...".into()));
    let serial = resolve_device(cfg)?;
    let _ = io.events.send(DeviceEvent::Status(
        "starting Android screen stream...".into(),
    ));

    match session_agent_inner(io, &serial, cfg) {
        Ok(res) => Ok(res),
        Err(AgentError::Fatal(msg)) => Err(msg),
        Err(AgentError::Startup(reason)) => Err(format!("Android Engine 2.0 failed: {reason}")),
    }
}

enum AgentError {
    Startup(String),
    Fatal(String),
}

fn session_agent_inner(
    io: &mut DeviceIo,
    serial: &str,
    cfg: &AndroidConfig,
) -> Result<(), AgentError> {
    let remote_path = ensure_agent_pushed(serial).map_err(AgentError::Startup)?;
    let port = pick_unused_port().map_err(AgentError::Startup)?;
    let seq = SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let socket_name = format!("mirrovex_{}_{}", std::process::id(), seq);
    let tcp_spec = format!("tcp:{port}");
    let abs_spec = format!("localabstract:{socket_name}");
    output(&["-s", serial, "forward", &tcp_spec, &abs_spec]).map_err(AgentError::Startup)?;
    let _forward_guard = ForwardGuard {
        serial: serial.to_owned(),
        port,
    };

    let max_size = cfg.max_height.unwrap_or(0);
    let bitrate = bitrate_for_max_height(cfg.max_height, cfg.prefer_hevc);
    let agent_cmd = build_agent_command(
        &remote_path,
        &socket_name,
        max_size,
        bitrate,
        cfg.prefer_hevc,
    );
    let mut child = ChildGuard(
        adb()
            .args(["-s", serial, "shell", &agent_cmd])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| AgentError::Startup(format!("cannot spawn android agent: {e}")))?,
    );

    if let Some(stderr) = child.0.stderr.take() {
        std::thread::Builder::new()
            .name("android-agent-log".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    log::info!("android-agent: {line}");
                }
            })
            .ok();
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    if let Some(stdout) = child.0.stdout.take() {
        std::thread::Builder::new()
            .name("android-agent-stdout".into())
            .spawn(move || {
                let mut signalled = false;
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if !signalled && line.trim() == "MIRROVEX_LISTENING" {
                        let _ = ready_tx.send(());
                        signalled = true;
                    } else {
                        log::debug!("android-agent stdout: {line}");
                    }
                }
            })
            .ok();
    }

    let startup_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < startup_deadline {
        if ready_rx.recv_timeout(Duration::from_millis(50)).is_ok() {
            break;
        }
        if let Ok(Some(status)) = child.0.try_wait() {
            return Err(AgentError::Startup(format!(
                "android agent exited early ({status})"
            )));
        }
    }

    let connect_deadline = Instant::now() + Duration::from_secs(4);
    let (mut video_stream, mut control_stream, initial_cfg) = loop {
        let mut video_stream = connect_with_retry(port, &mut child.0, connect_deadline)
            .map_err(AgentError::Startup)?;
        let control_stream = connect_with_retry(port, &mut child.0, connect_deadline)
            .map_err(AgentError::Startup)?;
        let _ = video_stream.set_read_timeout(Some(Duration::from_secs(4)));
        match read_agent_packet(&mut video_stream) {
            Ok((first_kind, first_payload)) => {
                let _ = video_stream.set_read_timeout(None);
                if first_kind != MSG_VIDEO_CONFIG {
                    return Err(AgentError::Startup(format!(
                        "unexpected initial packet type {first_kind}"
                    )));
                }
                let cfg = VideoConfig::from_bytes(&first_payload)
                    .ok_or_else(|| AgentError::Startup("invalid initial video config".into()))?;
                break (video_stream, control_stream, cfg);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::UnexpectedEof
                    && Instant::now() < connect_deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => {
                return Err(AgentError::Startup(format!("agent handshake failed: {e}")));
            }
        }
    };
    if cfg.prefer_hevc && initial_cfg.codec != CODEC_HEVC {
        return Err(AgentError::Fatal(
            "Android device does not support H.265 encoding; disable H.265 in Settings".into(),
        ));
    }
    let active_codec = if initial_cfg.codec == CODEC_HEVC {
        crate::decoder::Codec::Hevc
    } else {
        crate::decoder::Codec::H264
    };
    log::info!(
        "android-agent ready: logical {}x{}, enc {}x{}, rot {}, codec {:?}",
        initial_cfg.logical_width,
        initial_cfg.logical_height,
        initial_cfg.enc_width,
        initial_cfg.enc_height,
        initial_cfg.rotation,
        active_codec
    );

    let video_tx = io.video.clone();
    let audio_tx = io.audio.clone();
    let event_tx = io.events.clone();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("android-video".into())
        .spawn(move || {
            let mut last_cfg = Some(initial_cfg);
            let mut awaiting_keyframe = false;
            let mut cached_params: Vec<u8> = Vec::new();
            while let Ok((kind, payload)) = read_agent_packet(&mut video_stream) {
                match kind {
                    MSG_VIDEO_CONFIG => {
                        if let Some(next_cfg) = VideoConfig::from_bytes(&payload)
                            && last_cfg != Some(next_cfg)
                        {
                            log::info!(
                                "android-agent display changed: logical {}x{}, enc {}x{}, rot {}",
                                next_cfg.logical_width,
                                next_cfg.logical_height,
                                next_cfg.enc_width,
                                next_cfg.enc_height,
                                next_cfg.rotation
                            );
                            last_cfg = Some(next_cfg);
                            awaiting_keyframe = false;
                            cached_params.clear();
                            if video_tx.send(VideoPacket::Reset).is_err() {
                                break;
                            }
                        }
                    }
                    MSG_VIDEO_DATA => {
                        let is_params = crate::recorder::has_param_sets(active_codec, &payload);
                        let is_key = crate::recorder::has_keyframe(active_codec, &payload);
                        if is_params && !is_key {
                            cached_params = payload.clone();
                        }
                        if awaiting_keyframe {
                            if !is_key {
                                continue;
                            }
                            awaiting_keyframe = false;
                        }
                        let packet = if is_key && !is_params && !cached_params.is_empty() {
                            let mut combined =
                                Vec::with_capacity(cached_params.len() + payload.len());
                            combined.extend_from_slice(&cached_params);
                            combined.extend_from_slice(&payload);
                            combined
                        } else {
                            payload
                        };
                        match video_tx.try_send(VideoPacket::Data(packet)) {
                            Ok(()) => {}
                            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                log::warn!(
                                    "android decoder behind; dropping frames until next keyframe"
                                );
                                awaiting_keyframe = true;
                            }
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                        }
                    }
                    MSG_AUDIO_CONFIG if payload.len() == 6 => {
                        let sample_rate =
                            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        let channels = u16::from_be_bytes([payload[4], payload[5]]);
                        if let Some(tx) = audio_tx.as_ref() {
                            let _ = tx.try_send(AudioPacket::Config {
                                sample_rate,
                                channels,
                            });
                        }
                    }
                    MSG_AUDIO_DATA => {
                        if let Some(tx) = audio_tx.as_ref() {
                            let _ = tx.try_send(AudioPacket::Pcm(payload));
                        }
                    }
                    MSG_CLIPBOARD => {
                        if let Ok(text) = String::from_utf8(payload)
                            && !text.is_empty()
                        {
                            let _ = event_tx.send(DeviceEvent::Clipboard(text));
                        }
                    }
                    MSG_ACTIVE_APP => {
                        if let Ok(pkg) = String::from_utf8(payload)
                            && !pkg.is_empty()
                        {
                            let _ = event_tx.send(DeviceEvent::ActiveApp(pkg));
                        }
                    }
                    MSG_TELEMETRY if payload.len() == 4 => {
                        let delay_us =
                            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        let delay_ms = (delay_us / 1000).min(u16::MAX as u32) as u16;
                        let _ = event_tx.send(DeviceEvent::EncodeLatencyMs(delay_ms));
                    }
                    _ => {}
                }
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| AgentError::Startup(format!("cannot spawn video reader: {e}")))?;

    if cfg.enable_audio {
        let bytes = encode_set_audio(true);
        let _ = control_stream
            .write_all(&bytes)
            .and_then(|_| control_stream.flush());
    }

    let _ = io.events.send(DeviceEvent::Ready {
        udid: serial.to_owned(),
        capabilities: DeviceCapabilities {
            multi_touch: true,
            manual_rotate: false,
            android_nav: true,
            hardware_buttons: true,
            audio: true,
            screen_power: true,
            clipboard: true,
            wifi: is_wifi_serial(serial),
        },
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| AgentError::Fatal(format!("control loop runtime failed: {e}")))?;
    rt.block_on(async {
        loop {
            tokio::select! {
                biased;
                _ = &mut done_rx => {
                    return Err(AgentError::Fatal("Android screen stream ended".into()));
                }
                ctrl = io.controls.recv() => {
                    let Some(cmd) = ctrl else { return Ok(()) };
                    let bytes: Vec<u8> = match cmd {
                        DeviceControl::SetScreenPower(on) => encode_screen_power(on).to_vec(),
                        DeviceControl::SetClipboard { text, paste } => encode_set_clipboard(&text, paste),
                        DeviceControl::SetAudio(enable) => encode_set_audio(enable).to_vec(),
                    };
                    control_stream
                        .write_all(&bytes)
                        .and_then(|_| control_stream.flush())
                        .map_err(|e| AgentError::Fatal(format!("android control write failed: {e}")))?;
                }
                btn = io.buttons.recv() => {
                    let Some(button) = btn else { return Ok(()) };
                    let bytes = encode_key_event(button);
                    control_stream
                        .write_all(&bytes)
                        .and_then(|_| control_stream.flush())
                        .map_err(|e| AgentError::Fatal(format!("android control write failed: {e}")))?;
                }
                touch = io.touches.recv() => {
                    let Some(mut frame) = touch else { return Ok(()) };
                    loop {
                        let (to_send, stashed) = coalesce_pending_touch(frame, &mut io.touches);
                        let bytes = encode_touch_frame(&to_send);
                        control_stream
                            .write_all(&bytes)
                            .and_then(|_| control_stream.flush())
                            .map_err(|e| AgentError::Fatal(format!("android touch write failed: {e}")))?;
                        match stashed {
                            Some(next) => frame = next,
                            None => break,
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_select_prefers_usb_over_wifi() {
        let raw = "\
List of devices attached
192.168.1.20:5555      device product:kalama model:SM_F731B
R5CW70YRZKZ            device usb:1-1 model:SM_F731B
emulator-5554          device model:sdk
";
        let devs = parse_devices(raw);
        assert_eq!(devs.len(), 2);
        let cfg = AndroidConfig {
            include_wifi: true,
            ..Default::default()
        };
        assert_eq!(select_device(raw, &cfg).unwrap(), "R5CW70YRZKZ");
    }

    #[test]
    fn encode_touch_and_key_packets() {
        let key_pkt = encode_key_event(Button::Back);
        assert_eq!(key_pkt, [CMD_KEY_EVENT, 0, 0, 0, 4]);

        let c = Contact {
            identity: 1,
            touching: true,
            pos: mv_touch::DevicePoint { x: 1000, y: 2000 },
        };
        let pkt = encode_touch_frame(&[c]);
        assert_eq!(pkt.len(), 8);
        assert_eq!(pkt[0], CMD_TOUCH_FRAME);
        assert_eq!(pkt[1], 1);
        assert_eq!(pkt[2], 1);
        assert_eq!(pkt[3], 1);
    }

    #[test]
    fn agent_remote_path_changes_when_bytes_change() {
        let p1 = agent_remote_path(b"agent-v1");
        let p2 = agent_remote_path(b"agent-v2");
        assert_ne!(p1, p2);
        assert!(p1.starts_with("/data/local/tmp/mirrovex-agent-"));
        assert!(p1.ends_with(".jar"));
    }

    #[test]
    fn dropped_path_classification_and_adb_text() {
        assert_eq!(
            classify_dropped_path(Path::new("/tmp/app.APK")),
            DroppedAction::ApkInstall
        );
        assert_eq!(
            classify_dropped_path(Path::new("/tmp/photo.png")),
            DroppedAction::FilePush
        );
        assert_eq!(
            encode_adb_input_text("hello world").unwrap(),
            "'hello%sworld'"
        );
        assert!(encode_adb_input_text("tiếng việt").is_err());
    }

    #[test]
    fn encode_audio_screen_power_and_clipboard_packets() {
        assert_eq!(encode_screen_power(false), [CMD_SET_SCREEN_POWER, 0]);
        assert_eq!(encode_screen_power(true), [CMD_SET_SCREEN_POWER, 1]);
        assert_eq!(encode_set_audio(true), [CMD_SET_AUDIO, 1]);

        let pkt = encode_set_clipboard("Xin chào", true);
        let utf8 = "Xin chào".as_bytes();
        assert_eq!(pkt[0], CMD_SET_CLIPBOARD);
        assert_eq!(
            u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]) as usize,
            utf8.len()
        );
        assert_eq!(&pkt[5..5 + utf8.len()], utf8);
        assert_eq!(pkt[5 + utf8.len()], 1);
    }

    #[test]
    fn parse_mdns_services_and_wlan_ip() {
        let raw = "\
List of discovered mdns services
adb-R5CW70YRZKZ-abc123\t_adb-tls-connect._tcp\t192.168.1.44:39125
studio-pair-99\t_adb-tls-pairing._tcp\t192.168.1.44:41203
other-service\t_http._tcp\t192.168.1.1:80
";
        let services = parse_mdns_services(raw);
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].address, "192.168.1.44:39125");
        assert!(!services[0].is_pairing());
        assert_eq!(services[1].address, "192.168.1.44:41203");
        assert!(services[1].is_pairing());

        let route = "192.168.1.0/24 dev wlan0 proto kernel scope link src 192.168.1.44\n";
        assert_eq!(parse_device_wlan_ip(route).as_deref(), Some("192.168.1.44"));
        assert_eq!(
            validate_host_port(" 192.168.1.44:5555 ").unwrap(),
            "192.168.1.44:5555"
        );
        assert!(validate_host_port("192.168.1.44").is_err());
    }
}
