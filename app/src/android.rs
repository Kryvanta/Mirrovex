//! Android mirror and input backend.
//!
//! Primary path (Android Engine 2.0): pushes an embedded 10 KB DEX agent (`mirrovex-agent.jar`)
//! to `/data/local/tmp`, forwards an abstract socket via `adb forward`, streams low-latency
//! MediaCodec H.264 with auto-rotation, and injects 5-finger `MotionEvent` reports + nav keys.
//!
//! Fallback path: if the agent fails to start on an unusual ROM, falls back to `adb exec-out
//! screenrecord` and one-finger `adb shell input`.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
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

pub const OLYVEXIS_DEFAULT_PORT: u16 = 8765;

pub fn olyvexis_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Forwards local TCP [port] to an attached Android phone via `adb forward` so Olyvexis Web Client works over USB.
pub fn forward_olyvexis(serial: Option<&str>, port: u16) -> Result<String, String> {
    let target = match serial.filter(|s| !s.trim().is_empty()) {
        Some(s) => s.to_owned(),
        None => {
            let devices = list_devices(true)?;
            devices
                .iter()
                .find(|d| !d.is_wifi)
                .or_else(|| devices.first())
                .map(|d| d.serial.clone())
                .ok_or_else(|| "no Android device found via adb".to_owned())?
        }
    };
    let spec = format!("tcp:{port}");
    output(&["-s", &target, "forward", &spec, &spec])?;
    Ok(olyvexis_url(port))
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
        Err(AgentError::Startup(reason)) => {
            log::warn!("Android Engine 2.0 fallback to legacy screenrecord: {reason}");
            session_legacy_screenrecord(io, &serial)
        }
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

// ------------------------------------------------------------------ legacy fallback

fn display_size(serial: &str) -> Result<(u32, u32), String> {
    let size = output(&["-s", serial, "shell", "wm", "size"])?;
    size.lines()
        .rev()
        .find_map(|line| {
            let part = line.split_whitespace().last()?;
            let (w, h) = part.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .ok_or_else(|| format!("cannot read Android display size: {size}"))
}

fn parse_active_viewport(input: &str) -> Option<(String, (u32, u32))> {
    input.lines().find_map(|line| {
        if !line.contains("Viewport INTERNAL:") || !line.contains("isActive=[1]") {
            return None;
        }
        let id = line.split("uniqueId=local:").nth(1)?.split(',').next()?;
        let frame = line.split("logicalFrame=[").nth(1)?.split(']').next()?;
        let coords: Vec<u32> = frame
            .split(',')
            .map(|n| n.trim().parse::<u32>())
            .collect::<Result<_, _>>()
            .ok()?;
        if coords.len() != 4 || coords[2] <= coords[0] || coords[3] <= coords[1] {
            return None;
        }
        Some((
            id.to_owned(),
            (coords[2] - coords[0], coords[3] - coords[1]),
        ))
    })
}

fn active_viewport(serial: &str) -> Option<(String, (u32, u32))> {
    parse_active_viewport(&output(&["-s", serial, "shell", "dumpsys", "input"]).ok()?)
}

fn point(c: &Contact, size: (u32, u32)) -> (u32, u32) {
    let x = (u32::from(c.pos.x) * size.0.saturating_sub(1)) / 65535;
    let y = (u32::from(c.pos.y) * size.1.saturating_sub(1)) / 65535;
    (x, y)
}

fn gesture(
    serial: &str,
    start: &Contact,
    end: &Contact,
    size: (u32, u32),
    duration: Duration,
) -> Result<(), String> {
    let (x1, y1) = point(start, size);
    let (x2, y2) = point(end, size);
    let args = if (x1, y1) == (x2, y2) {
        vec![
            "-s".into(),
            serial.into(),
            "shell".into(),
            "input".into(),
            "tap".into(),
            x1.to_string(),
            y1.to_string(),
        ]
    } else {
        vec![
            "-s".into(),
            serial.into(),
            "shell".into(),
            "input".into(),
            "swipe".into(),
            x1.to_string(),
            y1.to_string(),
            x2.to_string(),
            y2.to_string(),
            duration.as_millis().clamp(1, 1000).to_string(),
        ]
    };
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    output(&refs).map(|_| ())
}

fn session_legacy_screenrecord(io: &mut DeviceIo, serial: &str) -> Result<(), String> {
    let viewport = active_viewport(serial);
    let size = if let Some((_, size)) = viewport.as_ref() {
        *size
    } else {
        display_size(serial)?
    };
    let mut command = adb();
    command.args([
        "-s",
        serial,
        "exec-out",
        "screenrecord",
        "--time-limit",
        "0",
        "--output-format=h264",
    ]);
    if let Some((id, _)) = &viewport {
        command.args(["--display-id", id]);
    }
    let mut recording = ChildGuard(
        command
            .arg("-")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start screenrecord: {e}"))?,
    );
    let mut stdout = recording.0.stdout.take().ok_or("no screenrecord output")?;
    let video = io.video.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if video.send(VideoPacket::Data(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let _ = io.events.send(DeviceEvent::Ready {
        udid: serial.to_owned(),
        capabilities: DeviceCapabilities {
            multi_touch: false,
            manual_rotate: false,
            android_nav: true,
        },
    });
    let mut down: Option<(Contact, Instant)> = None;
    loop {
        if reader.is_finished() {
            return Err("Android screen stream ended".into());
        }
        if let Ok(button) = io.buttons.try_recv() {
            let key = match button {
                Button::Home => "KEYCODE_HOME",
                Button::Back => "KEYCODE_BACK",
                Button::Recents => "KEYCODE_APP_SWITCH",
            };
            output(&["-s", serial, "shell", "input", "keyevent", key])?;
        }
        match io.touches.try_recv() {
            Ok(frame) => {
                let active = frame.iter().find(|c| c.touching);
                if let Some(c) = active {
                    if down.is_none() {
                        down = Some((*c, Instant::now()));
                    }
                } else if let Some((start, at)) = down.take() {
                    let end = frame
                        .iter()
                        .find(|c| c.identity == start.identity)
                        .copied()
                        .unwrap_or(start);
                    let current_size = active_viewport(serial)
                        .map(|(_, size)| size)
                        .unwrap_or(size);
                    gesture(serial, &start, &end, current_size, at.elapsed())?;
                }
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_touch::DevicePoint;

    #[test]
    fn selects_usb_and_wifi_devices_cleanly() {
        let list = concat!(
            "* daemon not running; starting now at tcp:5037\n",
            "* daemon started successfully\n",
            "List of devices attached\n",
            "R5CW70YRZKZ            device usb:1048576X product:b5qxeea model:SM_F731B device:b5q transport_id:79\n",
            "192.168.1.50:5555      device product:p model:Pixel_9\n",
            "adb-R5C-xyz._adb-tls-connect._tcp\tdevice\n",
            "emulator-5554          device\n",
            "UNTRUSTED              unauthorized usb:2\n",
        );

        let usb_only = AndroidConfig::default();
        assert_eq!(select_device(list, &usb_only).unwrap(), "R5CW70YRZKZ");

        let parsed = parse_devices(list);
        assert_eq!(parsed[0].model.as_deref(), Some("SM F731B"));
        assert!(!parsed[0].is_wifi);
        assert!(parsed[1].is_wifi);
        assert_eq!(parsed[1].model.as_deref(), Some("Pixel 9"));

        let wifi_selected = AndroidConfig {
            include_wifi: true,
            selected_serial: Some("192.168.1.50:5555".into()),
            ..Default::default()
        };
        assert_eq!(
            select_device(list, &wifi_selected).unwrap(),
            "192.168.1.50:5555"
        );
    }

    #[test]
    fn selects_active_foldable_screen() {
        let input = "Viewport INTERNAL: displayId=1, uniqueId=local:11, logicalFrame=[0, 0, 1080, 1920], isActive=[0]\nViewport INTERNAL: displayId=0, uniqueId=local:22, logicalFrame=[0, 0, 748, 654], isActive=[1]";
        assert_eq!(
            parse_active_viewport(input),
            Some(("22".into(), (748, 654)))
        );
    }

    #[test]
    fn encodes_control_frames_and_parses_video_config() {
        let contacts = [
            Contact {
                identity: 0,
                touching: true,
                pos: DevicePoint {
                    x: 0x1234,
                    y: 0xABCD,
                },
            },
            Contact {
                identity: 1,
                touching: false,
                pos: DevicePoint { x: 0, y: 65535 },
            },
        ];
        let encoded = encode_touch_frame(&contacts);
        assert_eq!(
            encoded,
            vec![
                CMD_TOUCH_FRAME,
                2,
                0,
                1,
                0x12,
                0x34,
                0xAB,
                0xCD,
                1,
                0,
                0x00,
                0x00,
                0xFF,
                0xFF
            ]
        );
        assert_eq!(encode_key_event(Button::Back), [CMD_KEY_EVENT, 0, 0, 0, 4]);

        let mut cfg_bytes = Vec::new();
        cfg_bytes.extend_from_slice(&1080u32.to_be_bytes());
        cfg_bytes.extend_from_slice(&2640u32.to_be_bytes());
        cfg_bytes.extend_from_slice(&784u32.to_be_bytes());
        cfg_bytes.extend_from_slice(&1920u32.to_be_bytes());
        cfg_bytes.push(1);
        let cfg = VideoConfig::from_bytes(&cfg_bytes).unwrap();
        assert_eq!(
            cfg,
            VideoConfig {
                logical_width: 1080,
                logical_height: 2640,
                enc_width: 784,
                enc_height: 1920,
                rotation: 1,
            }
        );
    }

    #[test]
    fn reads_framed_agent_packet() {
        let mut raw = Vec::new();
        raw.push(MSG_VIDEO_DATA);
        raw.extend_from_slice(&4u32.to_be_bytes());
        raw.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        let mut cursor = std::io::Cursor::new(raw);
        let (kind, payload) = read_agent_packet(&mut cursor).unwrap();
        assert_eq!(kind, MSG_VIDEO_DATA);
        assert_eq!(payload, vec![0x00, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn olyvexis_forward_url_format() {
        assert_eq!(olyvexis_url(OLYVEXIS_DEFAULT_PORT), "http://127.0.0.1:8765");
        assert_eq!(olyvexis_url(9000), "http://127.0.0.1:9000");
    }

    #[test]
    fn builds_non_root_and_root_agent_commands_and_parses_id() {
        assert!(is_uid_zero_output(
            "uid=0(root) gid=0(root) context=u:r:ksu:s0"
        ));
        assert!(!is_uid_zero_output("uid=2000(shell) gid=2000(shell)"));

        let non_root = build_agent_command("mirrovex_1", 1080, 12_000_000, false);
        assert!(non_root.starts_with("CLASSPATH=/data/local/tmp/mirrovex-agent.jar app_process"));
        assert!(!non_root.starts_with("su -c"));

        let root_cmd = build_agent_command("mirrovex_1", 1080, 12_000_000, true);
        assert!(
            root_cmd.starts_with("su -c 'CLASSPATH=/data/local/tmp/mirrovex-agent.jar app_process")
        );
    }
}
