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
    Button, DeviceCapabilities, DeviceEvent, DeviceIo, VideoPacket, coalesce_pending_touch,
};
use mv_touch::Contact;

const AGENT_JAR: &[u8] = include_bytes!("../assets/mirrovex-agent.jar");
const AGENT_REMOTE_PATH: &str = "/data/local/tmp/mirrovex-agent.jar";

const MSG_VIDEO_CONFIG: u8 = 1;
const MSG_VIDEO_DATA: u8 = 2;

const CMD_TOUCH_FRAME: u8 = 1;
const CMD_KEY_EVENT: u8 = 2;

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
static SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidDevice {
    pub serial: String,
    pub model: Option<String>,
    pub is_wifi: bool,
    state: String,
}

#[derive(Debug, Clone, Default)]
pub struct AndroidConfig {
    pub max_height: Option<u32>,
    pub include_wifi: bool,
    pub selected_serial: Option<String>,
    pub use_root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoConfig {
    logical_width: u32,
    logical_height: u32,
    enc_width: u32,
    enc_height: u32,
    rotation: u8,
}

impl VideoConfig {
    fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() != 17 {
            return None;
        }
        Some(Self {
            logical_width: u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
            logical_height: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            enc_width: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            enc_height: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            rotation: buf[16],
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

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum KryvantaService {
    Olyvexis,
    Virexon,
    Lunixis,
    LunixisCode,
}

impl KryvantaService {
    pub const ALL: [KryvantaService; 4] = [
        KryvantaService::Olyvexis,
        KryvantaService::Virexon,
        KryvantaService::Lunixis,
        KryvantaService::LunixisCode,
    ];

    pub const fn port(self) -> u16 {
        match self {
            KryvantaService::Olyvexis => 8765,
            KryvantaService::Virexon => 8767,
            KryvantaService::Lunixis => 8768,
            KryvantaService::LunixisCode => 8080,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            KryvantaService::Olyvexis => "Olyvexis",
            KryvantaService::Virexon => "Virexon VM",
            KryvantaService::Lunixis => "Lunixis Hub",
            KryvantaService::LunixisCode => "Lunixis VS Code",
        }
    }

    pub fn url(self) -> String {
        format!("http://127.0.0.1:{}", self.port())
    }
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

/// Forwards local TCP port for a [KryvantaService] to the attached Android phone via `adb forward`.
pub fn forward_kryvanta_service(
    serial: Option<&str>,
    service: KryvantaService,
) -> Result<(KryvantaService, String), String> {
    let target = resolve_adb_target(serial)?;
    let port = service.port();
    let spec = format!("tcp:{port}");
    output(&["-s", &target, "forward", &spec, &spec])?;
    Ok((service, service.url()))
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

pub(crate) fn encode_adb_input_text(text: &str) -> Result<String, String> {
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

fn parse_listening_ports(proc_net_tcp: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in proc_net_tcp.lines() {
        let mut cols = line.split_whitespace();
        let Some(_sl) = cols.next() else { continue };
        let Some(local_addr) = cols.next() else {
            continue;
        };
        let Some(_rem_addr) = cols.next() else {
            continue;
        };
        let Some(state) = cols.next() else { continue };
        if !state.eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((_, port_hex)) = local_addr.rsplit_once(':') else {
            continue;
        };
        if let Ok(port) = u16::from_str_radix(port_hex, 16)
            && port > 0
            && !ports.contains(&port)
        {
            ports.push(port);
        }
    }
    ports
}

/// Probes `/proc/net/tcp` and `/proc/net/tcp6` on the phone to detect active Kryvanta services.
pub fn probe_kryvanta_services(serial: Option<&str>) -> Result<Vec<KryvantaService>, String> {
    let target = resolve_adb_target(serial)?;
    let raw = output(&[
        "-s",
        &target,
        "shell",
        "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null",
    ])?;
    let listening = parse_listening_ports(&raw);
    let active = KryvantaService::ALL
        .into_iter()
        .filter(|svc| listening.contains(&svc.port()))
        .collect();
    Ok(active)
}

fn is_uid_zero_output(out: &str) -> bool {
    out.contains("uid=0")
}

/// Checks whether the connected device exposes `su` root shell (`uid=0`) for this ADB session.
fn probe_root(serial: &str) -> bool {
    output(&["-s", serial, "shell", "su", "-c", "id"])
        .map(|s| is_uid_zero_output(&s))
        .unwrap_or(false)
}

/// Enables ADB over TCP/IP on [port], preferring `su` setprop/adbd restart when Root is enabled
/// and falling back to standard `adb tcpip <port>` otherwise.
pub fn enable_wifi_adb(serial: &str, port: u16, use_root: bool) -> Result<String, String> {
    if use_root && probe_root(serial) {
        let su_cmd =
            format!("su -c 'setprop service.adb.tcp.port {port} && stop adbd && start adbd'");
        if output(&["-s", serial, "shell", &su_cmd]).is_ok() {
            return Ok(format!("ADB TCP enabled on port {port} via Root"));
        }
    }
    let port_str = port.to_string();
    output(&["-s", serial, "tcpip", &port_str])?;
    Ok(format!("ADB TCP enabled on port {port}"))
}

fn build_agent_command(socket_name: &str, max_size: u32, bitrate: u32, use_root: bool) -> String {
    let base = format!(
        "CLASSPATH={AGENT_REMOTE_PATH} app_process / dev.kryvanta.mirrovex.Agent {socket_name} {max_size} {bitrate} 60"
    );
    if use_root {
        format!("su -c '{base}'")
    } else {
        base
    }
}

pub fn list_devices(include_wifi: bool) -> Result<Vec<AndroidDevice>, String> {
    let list = output(&["devices", "-l"])?;
    Ok(parse_devices(&list)
        .into_iter()
        .filter(|d| d.state == "device" && (include_wifi || !d.is_wifi))
        .collect())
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

fn bitrate_for_max_height(max_height: Option<u32>) -> u32 {
    match max_height {
        Some(h) if h <= 960 => 6_000_000,
        Some(h) if h <= 1280 => 8_000_000,
        Some(h) if h <= 1920 => 12_000_000,
        _ => 16_000_000,
    }
}

fn ensure_agent_pushed(serial: &str) -> Result<(), String> {
    let expected = AGENT_JAR.len().to_string();
    if let Ok(wc) = output(&["-s", serial, "shell", "wc", "-c", AGENT_REMOTE_PATH])
        && wc.split_whitespace().next() == Some(expected.as_str())
    {
        return Ok(());
    }

    let tmp_path = std::env::temp_dir().join(format!("mirrovex-agent-{}.jar", std::process::id()));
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
    output(&["-s", serial, "push", &tmp_str, AGENT_REMOTE_PATH])?;
    Ok(())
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
        Button::Home => 3,      // KEYCODE_HOME
        Button::Back => 4,      // KEYCODE_BACK
        Button::Recents => 187, // KEYCODE_APP_SWITCH
    }
}

fn encode_key_event(button: Button) -> [u8; 5] {
    let code = android_keycode(button).to_be_bytes();
    [CMD_KEY_EVENT, code[0], code[1], code[2], code[3]]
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
        match session(&mut io, &cfg) {
            Ok(()) => return,
            Err(e) => {
                let _ = io.events.send(DeviceEvent::Error(e));
            }
        }
        if io.touches.is_closed() {
            return;
        }
        while io.touches.try_recv().is_ok() {}
        while io.buttons.try_recv().is_ok() {}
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

    match session_agent(io, &serial, cfg) {
        Ok(res) => Ok(res),
        Err(AgentError::Fatal(msg)) => Err(msg),
        Err(AgentError::Startup(reason)) => Err(format!("Android Engine 2.0 failed: {reason}")),
    }
}

enum AgentError {
    Startup(String),
    Fatal(String),
}

fn session_agent(io: &mut DeviceIo, serial: &str, cfg: &AndroidConfig) -> Result<(), AgentError> {
    if cfg.use_root && probe_root(serial) {
        match session_agent_inner(io, serial, cfg, true) {
            Ok(res) => return Ok(res),
            Err(AgentError::Fatal(msg)) => return Err(AgentError::Fatal(msg)),
            Err(AgentError::Startup(reason)) => {
                log::warn!(
                    "Root android-agent startup failed ({reason}); falling back to non-root shell agent"
                );
            }
        }
    }
    session_agent_inner(io, serial, cfg, false)
}

fn session_agent_inner(
    io: &mut DeviceIo,
    serial: &str,
    cfg: &AndroidConfig,
    use_root: bool,
) -> Result<(), AgentError> {
    ensure_agent_pushed(serial).map_err(AgentError::Startup)?;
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
    let bitrate = bitrate_for_max_height(cfg.max_height);
    let agent_cmd = build_agent_command(&socket_name, max_size, bitrate, use_root);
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

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if ready_rx.recv_timeout(Duration::from_millis(50)).is_ok() {
            break;
        }
        if let Ok(Some(status)) = child.0.try_wait() {
            return Err(AgentError::Startup(format!(
                "android agent exited early ({status})"
            )));
        }
    }

    let (mut video_stream, mut control_stream, initial_cfg) = loop {
        let mut video_stream =
            connect_with_retry(port, &mut child.0, deadline).map_err(AgentError::Startup)?;
        let control_stream =
            connect_with_retry(port, &mut child.0, deadline).map_err(AgentError::Startup)?;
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
                if e.kind() == std::io::ErrorKind::UnexpectedEof && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => {
                return Err(AgentError::Startup(format!("agent handshake failed: {e}")));
            }
        }
    };
    log::info!(
        "android-agent ready: logical {}x{}, enc {}x{}, rot {}",
        initial_cfg.logical_width,
        initial_cfg.logical_height,
        initial_cfg.enc_width,
        initial_cfg.enc_height,
        initial_cfg.rotation
    );

    let video_tx = io.video.clone();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("android-video".into())
        .spawn(move || {
            let mut last_cfg = Some(initial_cfg);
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
                            if video_tx.send(VideoPacket::Reset).is_err() {
                                break;
                            }
                        }
                    }
                    MSG_VIDEO_DATA if video_tx.send(VideoPacket::Data(payload)).is_err() => break,
                    _ => {}
                }
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| AgentError::Startup(format!("cannot spawn video reader: {e}")))?;

    let _ = io.events.send(DeviceEvent::Ready {
        udid: serial.to_owned(),
        capabilities: DeviceCapabilities {
            multi_touch: true,
            manual_rotate: false,
            android_nav: true,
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
