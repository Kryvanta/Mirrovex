//! USB Android mirror using the ADB screenrecord stream and shell input commands.
//! ADB input has one pointer, so a gesture is sent when its contact is released.

use std::{
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use mv_device::{Button, DeviceEvent, DeviceIo};
use mv_touch::Contact;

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
    #[allow(unused_mut)]
    let mut cmd = Command::new(adb_path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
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

fn is_usb_serial(serial: &str) -> bool {
    !serial.contains(':') && !serial.contains("._adb") && !serial.starts_with("emulator-")
}

fn parsed_usb_entries(list: &str) -> impl Iterator<Item = (&str, &str)> {
    list.lines().filter_map(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*')
        {
            return None;
        }
        let mut parts = trimmed.split_whitespace();
        let serial = parts.next()?;
        let state = parts.next()?;
        is_usb_serial(serial).then_some((serial, state))
    })
}

fn usb_devices(list: &str) -> Vec<&str> {
    parsed_usb_entries(list)
        .filter_map(|(serial, state)| (state == "device").then_some(serial))
        .collect()
}

fn has_unauthorized_usb(list: &str) -> bool {
    parsed_usb_entries(list).any(|(_, state)| state == "unauthorized")
}

fn device() -> Result<String, String> {
    let list = output(&["devices", "-l"])?;
    let mut devices = usb_devices(&list).into_iter();
    let Some(first) = devices.next() else {
        if has_unauthorized_usb(&list) {
            return Err(
                "Android device unauthorized; unlock phone and tap Allow USB debugging".into(),
            );
        }
        return Err(
            "no authorized Android device on USB; enable USB debugging and accept the prompt"
                .into(),
        );
    };
    if devices.next().is_some() {
        return Err("multiple Android devices connected; disconnect the others".into());
    }
    Ok(first.to_owned())
}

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

struct Recording(Child);
impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn run(mut io: DeviceIo) {
    loop {
        match session(&mut io) {
            Ok(()) => return,
            Err(e) => {
                let _ = io.events.send(DeviceEvent::Error(e));
            }
        }
        if io.touches.is_closed() {
            return;
        }
        while io.touches.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn session(io: &mut DeviceIo) -> Result<(), String> {
    let _ = io
        .events
        .send(DeviceEvent::Status("looking for Android on USB...".into()));
    let serial = device()?;
    let viewport = active_viewport(&serial);
    let size = if let Some((_, size)) = viewport.as_ref() {
        *size
    } else {
        display_size(&serial)?
    };
    let _ = io.events.send(DeviceEvent::Status(
        "starting Android screen stream...".into(),
    ));
    let mut command = adb();
    command.args([
        "-s",
        &serial,
        "exec-out",
        "screenrecord",
        "--time-limit",
        "0",
        "--output-format=h264",
    ]);
    if let Some((id, _)) = &viewport {
        command.args(["--display-id", id]);
    }
    let mut recording = Recording(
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
                    if video.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let _ = io.events.send(DeviceEvent::Ready {
        udid: serial.clone(),
    });
    let mut down: Option<(Contact, std::time::Instant)> = None;
    loop {
        if reader.is_finished() {
            return Err("Android screen stream ended".into());
        }
        if let Ok(button) = io.buttons.try_recv()
            && button == Button::Home
        {
            output(&["-s", &serial, "shell", "input", "keyevent", "KEYCODE_HOME"])?;
        }
        match io.touches.try_recv() {
            Ok(frame) => {
                let active = frame.iter().find(|c| c.touching);
                if let Some(c) = active {
                    if down.is_none() {
                        down = Some((*c, std::time::Instant::now()));
                    }
                } else if let Some((start, at)) = down.take() {
                    let end = frame
                        .iter()
                        .find(|c| c.identity == start.identity)
                        .copied()
                        .unwrap_or(start);
                    let current_size = active_viewport(&serial)
                        .map(|(_, size)| size)
                        .unwrap_or(size);
                    gesture(&serial, &start, &end, current_size, at.elapsed())?;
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
    #[test]
    fn selects_only_usb_devices() {
        let list = concat!(
            "* daemon not running; starting now at tcp:5037\n",
            "* daemon started successfully\n",
            "List of devices attached\n",
            "R5CW70YRZKZ            device usb:1048576X product:b5qxeea model:SM_F731B device:b5q transport_id:79\n",
            "R5CT1234ABC            device product:p model:m transport_id:2\n",
            "192.168.1.50:5555      device product:p model:m\n",
            "adb-R5C-xyz._adb-tls-connect._tcp\tdevice\n",
            "emulator-5554          device\n",
            "UNTRUSTED              unauthorized usb:2\n",
        );
        assert_eq!(super::usb_devices(list), ["R5CW70YRZKZ", "R5CT1234ABC"]);
        assert!(super::has_unauthorized_usb(list));
    }

    #[test]
    fn selects_active_foldable_screen() {
        let input = "Viewport INTERNAL: displayId=1, uniqueId=local:11, logicalFrame=[0, 0, 1080, 1920], isActive=[0]\nViewport INTERNAL: displayId=0, uniqueId=local:22, logicalFrame=[0, 0, 748, 654], isActive=[1]";
        assert_eq!(
            super::parse_active_viewport(input),
            Some(("22".into(), (748, 654)))
        );
    }
}
