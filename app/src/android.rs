//! USB Android mirror using the ADB screenrecord stream and shell input commands.
//! ADB input has one pointer, so a gesture is sent when its contact is released.

use std::{
    io::Read,
    process::{Child, Command, Stdio},
    time::Duration,
};

use mv_device::{Button, DeviceEvent, DeviceIo};
use mv_touch::Contact;

fn adb() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new("adb");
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

fn usb_devices(list: &str) -> Vec<&str> {
    list.lines()
        .skip(1)
        .filter_map(|line| {
            let (serial, state) = line.split_once('\t')?;
            (state.split_whitespace().next() == Some("device") && state.contains("usb:"))
                .then_some(serial)
        })
        .collect()
}

fn device() -> Result<String, String> {
    let list = output(&["devices", "-l"])?;
    let mut devices = usb_devices(&list).into_iter();
    let first = devices
        .next()
        .ok_or("no authorized Android device on USB; enable USB debugging and accept the prompt")?;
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
        if let Ok(button) = io.buttons.try_recv() {
            if button == Button::Home {
                output(&["-s", &serial, "shell", "input", "keyevent", "KEYCODE_HOME"])?;
            }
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
        let list = "List of devices attached\nUSB123\tdevice usb:1 product:p model:m\n192.0.2.1:5555\tdevice product:p model:m\nUNTRUSTED\tunauthorized usb:2\n";
        assert_eq!(super::usb_devices(list), ["USB123"]);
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
