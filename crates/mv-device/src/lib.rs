//! Mirrovex device layer.
//!
//! One USB-connected iPhone on iOS 27+ (Developer Mode on, Developer Disk Image mounted):
//!
//! ```text
//! usbmuxd ─► CoreDeviceProxy ─► userspace TCP tunnel (no root) ─► RSD
//!                                   ├─ displayservice: audio+video media stream ─► RTP/HEVC ─► Annex-B
//!                                   └─ universalhidservice: mainTouchscreen multi-touch reports
//! ```
//!
//! The media stream must stay open for touches to be accepted (backboardd's HID auth gate), so
//! video and touch share one session. [`run`] owns everything and talks to the app over channels.
//!
//! Stream setup follows `idevice/tools/src/coredevice_stream.rs` (MIT, Jackson Coxson).

use std::time::Duration;

use idevice::{
    IdeviceService, RsdService,
    ReadWrite,
    core_device::{
        CallInfoBlob, CoreDeviceServiceClient, DisplayServiceClient, HevcDepacketizer, ReportBlock, RtpPacket, build_keyframe_request,
        build_liveness, build_screen_audio_offer, is_rtcp,
        build_screen_video_offer, build_start_audio_parameters, build_start_video_parameters,
        hid::{ButtonState, IndigoHidClient, TouchscreenContact, UniversalHidServiceClient},
    },
    core_device_proxy::CoreDeviceProxy,
    provider::IdeviceProvider,
    rsd::RsdHandshake,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use mv_touch::Contact;
use tokio::sync::mpsc;

/// What Device Hub sends for screen sharing; the device's own (larger) mask breaks negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
/// backboardd needs a moment to authenticate the HID surfaces against a fresh media stream.
const HID_AUTH_SETTLE: Duration = Duration::from_millis(400);

/// Status updates for the UI.
#[derive(Debug, Clone)]
pub enum DeviceEvent {
    Status(String),
    /// Media stream + HID are live.
    Ready { udid: String },
    Error(String),
    /// Stream ended (cable pulled, phone locked/asleep, etc.).
    Disconnected(String),
    /// The device's UI orientation changed: degrees CCW from native portrait (0, 90, 180, -90).
    Rotation(i32),
}

/// Channels the app hands to [`run`].
pub struct DeviceIo {
    /// Annex-B HEVC bytes (VPS/SPS/PPS + slices) for the decoder.
    pub video: std::sync::mpsc::Sender<Vec<u8>>,
    /// Touch frames from the app: each is the full contact list for one report.
    pub touches: mpsc::UnboundedReceiver<Vec<Contact>>,
    /// Hardware buttons to press.
    pub buttons: mpsc::UnboundedReceiver<Button>,
    pub events: std::sync::mpsc::Sender<DeviceEvent>,
}

/// A hardware button on the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Home,
}

impl Button {
    /// (HID usage page, usage, hold time) - Consumer-page Menu is the Home button.
    fn usage(self) -> (u64, u64, Duration) {
        match self {
            Button::Home => (0x0C, 0x40, Duration::from_millis(80)),
        }
    }
}

fn to_hid(c: &Contact) -> TouchscreenContact {
    TouchscreenContact { identity: c.identity, touching: c.touching, x: c.pos.x, y: c.pos.y }
}

async fn first_usb_provider(label: &str) -> Result<(String, Box<dyn IdeviceProvider>), String> {
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| format!("cannot reach usbmuxd (Apple Devices/iTunes driver installed?): {e:?}"))?;
    let devs = mux.get_devices().await.map_err(|e| format!("usbmuxd list failed: {e:?}"))?;
    let dev = devs
        .iter()
        .find(|d| d.connection_type == Connection::Usb)
        .ok_or_else(|| "no iPhone on USB — plug it in, unlock it and tap Trust".to_string())?;
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| format!("bad USBMUXD_SOCKET_ADDRESS: {e:?}"))?;
    Ok((dev.udid.clone(), Box::new(dev.to_provider(addr, label))))
}

/// Connect, stream and accept touches. Reconnects (every 2 s) after the device goes away, until
/// the app drops its channels.
pub async fn run(mut io: DeviceIo) {
    let ev = io.events.clone();
    let send = |e: DeviceEvent| {
        let _ = ev.send(e);
    };
    loop {
        match session(&mut io, &send).await {
            Ok(reason) if reason == APP_CLOSED => return,
            Ok(reason) => send(DeviceEvent::Disconnected(reason)),
            Err(e) => send(DeviceEvent::Error(e)),
        }
        if io.touches.is_closed() {
            return;
        }
        // Drop touches queued while we were down: replaying them later would be wrong.
        while io.touches.try_recv().is_ok() {}
        while io.buttons.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

const APP_CLOSED: &str = "app closed";

async fn session(io: &mut DeviceIo, send: &impl Fn(DeviceEvent)) -> Result<String, String> {
    send(DeviceEvent::Status("looking for iPhone on USB…".into()));
    let (udid, provider) = first_usb_provider("mirrovex").await?;

    send(DeviceEvent::Status("opening CoreDevice tunnel…".into()));
    let proxy = CoreDeviceProxy::connect(&*provider)
        .await
        .map_err(|e| format!("CoreDevice proxy failed (iOS 17+, Developer Mode on?): {e:?}"))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy
        .create_software_tunnel()
        .map_err(|e| format!("software tunnel failed: {e:?}"))?
        .to_async_handle();
    let rsd_stream = adapter.connect(rsd_port).await.map_err(|e| format!("RSD connect failed: {e:?}"))?;
    let mut handshake = RsdHandshake::new(rsd_stream).await.map_err(|e| format!("RSD handshake failed: {e:?}"))?;

    send(DeviceEvent::Status("starting screen stream…".into()));
    let mut display = DisplayServiceClient::connect_rsd(&mut adapter, &mut handshake).await.map_err(|e| {
        format!("no displayservice (iOS 27+ and Developer Disk Image mounted?): {e:?}")
    })?;
    let audio_udp = adapter.bind_udp(0).await.map_err(|e| format!("bind audio udp: {e:?}"))?;
    let video_udp = adapter.bind_udp(0).await.map_err(|e| format!("bind video udp: {e:?}"))?;
    let receiver_ip = adapter.host_ip().to_string();
    let sender_ip = adapter.peer_ip().to_string();

    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let session_id = uuid::Uuid::new_v4();

    // Audio first establishes the screen-sharing session; video joins it.
    let audio_call = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call, &call_info).map_err(|e| format!("audio offer: {e:?}"))?;
    let audio_answer = display
        .start_media_stream(build_start_audio_parameters(
            &receiver_ip,
            audio_udp.local_port(),
            &sender_ip,
            50000,
            audio_offer,
            CLIENT_SUPPORTED_FEATURES,
            session_id,
        ))
        .await
        .map_err(|e| format!("audio stream failed: {e:?}"))?;

    let audio_rtcp = RtcpPeer::from_answer(&audio_answer);

    let video_call = uuid::Uuid::new_v4().to_string().to_uppercase();
    let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let video_offer =
        build_screen_video_offer(&video_call, &call_info, ssrc).map_err(|e| format!("video offer: {e:?}"))?;
    let video_answer = display
        .start_media_stream(build_start_video_parameters(
            &receiver_ip,
            video_udp.local_port(),
            &sender_ip,
            50001,
            video_offer,
            CLIENT_SUPPORTED_FEATURES,
            1,
            session_id,
        ))
        .await
        .map_err(|e| {
            format!("video stream failed (camera/mic in use, or the media daemon is stuck — reboot phone): {e:?}")
        })?;
    let video_rtcp = RtcpPeer::from_answer(&video_answer);
    log::info!("rtcp video {video_rtcp:?}, audio {audio_rtcp:?}");

    tokio::time::sleep(HID_AUTH_SETTLE).await;
    let mut hid = UniversalHidServiceClient::connect_rsd(&mut adapter, &mut handshake)
        .await
        .map_err(|e| format!("no universalhidservice: {e:?}"))?;
    // Hardware buttons (Home) go through the Indigo HID service; optional.
    let mut indigo = match IndigoHidClient::connect_rsd(&mut adapter, &mut handshake).await {
        Ok(c) => Some(c),
        Err(e) => {
            log::warn!("no hid.indigo service, Home button unavailable: {e:?}");
            None
        }
    };

    // Orientation is optional: without the deviceinfo service the user can still rotate with R.
    let _orientation_task = match DeviceInfoClient::connect_rsd(&mut adapter, &mut handshake).await {
        Ok(info) => Some(AbortOnDrop(tokio::spawn(poll_orientation(info, io.events.clone())))),
        Err(e) => {
            log::warn!("no deviceinfo service, orientation will not follow the phone: {e:?}");
            None
        }
    };

    send(DeviceEvent::Ready { udid });
    log::info!("streaming; receiver {receiver_ip}:{}", video_udp.local_port());

    let mut depack = HevcDepacketizer::new();
    let mut touch_errors = 0u32;
    let mut video_stats = RtpStats::default();
    let mut audio_stats = RtpStats::default();
    let mut saw_key = false;
    let mut params: Vec<u8> = Vec::new();
    let mut fir_seq = 0u8;
    // RTCP: receiver reports keep the session alive (the device times out after ~20 s without
    // them); keyframe requests until the first IDR arrives (the device does not repeat it).
    let mut rtcp_tick = tokio::time::interval(Duration::from_millis(500));
    let mut ticks = 0u32;
    let reason = loop {
        tokio::select! {
            _ = rtcp_tick.tick() => {
                ticks += 1;
                if let Some(p) = &video_rtcp {
                    let blocks = [video_stats.block(p.device_ssrc)];
                    let pkt = if !saw_key {
                        fir_seq = fir_seq.wrapping_add(1);
                        log::debug!("requesting keyframe");
                        build_keyframe_request(p.our_ssrc, RTCP_CNAME, p.device_ssrc, &blocks, fir_seq)
                    } else if ticks % 2 == 0 {
                        build_liveness(p.our_ssrc, RTCP_CNAME, &blocks)
                    } else {
                        Vec::new()
                    };
                    if !pkt.is_empty() {
                        let _ = video_udp.send_to(p.port, pkt).await;
                    }
                }
                if let (Some(p), true) = (&audio_rtcp, ticks % 2 == 0) {
                    let blocks = [audio_stats.block(p.device_ssrc)];
                    let _ = audio_udp.send_to(p.port, build_liveness(p.our_ssrc, RTCP_CNAME, &blocks)).await;
                }
            }
            adg = audio_udp.recv() => {
                // Audio is not played in P1; only track sequence numbers for the receiver report.
                if let Ok(adg) = adg {
                    if !is_rtcp(&adg.data) {
                        if let Some(pkt) = RtpPacket::parse(&adg.data) {
                            audio_stats.on_packet(pkt.sequence_number);
                        }
                    }
                }
            }
            dg = tokio::time::timeout(Duration::from_secs(8), video_udp.recv()) => {
                match dg {
                    Ok(Ok(dg)) => {
                        if is_rtcp(&dg.data) {
                            continue;
                        }
                        if let Some(pkt) = RtpPacket::parse(&dg.data) {
                            video_stats.on_packet(pkt.sequence_number);
                            depack.push(pkt.sequence_number, pkt.timestamp, pkt.payload);
                            let out = depack.take_output();
                            if out.is_empty() {
                                continue;
                            }
                            let mut out = out;
                            if !saw_key {
                                // Deltas without their reference only make the decoder spew errors,
                                // but the parameter sets (often in their own chunk) must be kept.
                                if has_nal(&out, |t| (32..=34).contains(&t)) {
                                    params.extend_from_slice(&out);
                                }
                                if !has_nal(&out, |t| (16..=21).contains(&t)) {
                                    continue;
                                }
                                saw_key = true;
                                log::info!("first keyframe received ({} B of parameter sets)", params.len());
                                if !has_nal(&out, |t| t == 34) {
                                    let mut with_params = std::mem::take(&mut params);
                                    with_params.extend_from_slice(&out);
                                    out = with_params;
                                }
                            }
                            if io.video.send(out).is_err() {
                                break APP_CLOSED.to_string();
                            }
                        }
                    }
                    Ok(Err(e)) => break format!("video receive failed: {e:?}"),
                    // A static screen still produces packets; 8 s of silence means the phone is gone.
                    Err(_) => break "no video for 8 s (cable unplugged or phone locked?)".to_string(),
                }
            }
            button = io.buttons.recv() => {
                let Some(button) = button else { break APP_CLOSED.to_string() };
                let (page, usage, hold) = button.usage();
                log::info!("button {button:?}");
                let Some(indigo) = indigo.as_mut() else {
                    log::warn!("button {button:?}: no hid.indigo service on this device");
                    continue;
                };
                let pressed = indigo.send_button(page, usage, ButtonState::Down).await;
                tokio::time::sleep(hold).await;
                let released = indigo.send_button(page, usage, ButtonState::Up).await;
                if let Err(e) = pressed.and(released) {
                    log::warn!("button {button:?} failed: {e:?}");
                }
            }
            frame = io.touches.recv() => {
                let Some(frame) = frame else { break APP_CLOSED.to_string() };
                let contacts: Vec<TouchscreenContact> = frame.iter().map(to_hid).collect();
                log::debug!("hid {:?}", frame);
                if let Err(e) = hid.send_multitouch(&contacts, None).await {
                    touch_errors += 1;
                    log::warn!("touch send failed ({touch_errors}): {e:?}");
                    if touch_errors > 20 {
                        break format!("touch channel broken: {e:?}");
                    }
                }
            }
        }
    };

    let _ = tokio::time::timeout(Duration::from_secs(2), display.stop_media_stream()).await;
    drop(audio_udp);
    Ok(reason)
}

const RTCP_CNAME: &str = "mirrovex";

/// `com.apple.coredevice.deviceinfo`: the generic CoreDevice feature client, used here only for
/// `getdisplayinfo` (which carries the UI orientation of the main display).
struct DeviceInfoClient(CoreDeviceServiceClient<Box<dyn ReadWrite>>);

impl RsdService for DeviceInfoClient {
    fn rsd_service_name() -> std::borrow::Cow<'static, str> {
        "com.apple.coredevice.deviceinfo".into()
    }

    async fn from_stream(stream: Box<dyn ReadWrite>) -> Result<Self, idevice::IdeviceError> {
        Ok(Self(CoreDeviceServiceClient::new(stream).await?))
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const ORIENTATION_POLL: Duration = Duration::from_millis(700);

async fn poll_orientation(mut info: DeviceInfoClient, events: std::sync::mpsc::Sender<DeviceEvent>) {
    let mut last: Option<i32> = None;
    let mut failures = 0;
    loop {
        match info
            .0
            .invoke_with_plist("com.apple.coredevice.feature.getdisplayinfo", plist::Dictionary::new())
            .await
        {
            Ok(v) => {
                failures = 0;
                if let Some(deg) = main_display_rotation(&v) {
                    if last != Some(deg) {
                        log::info!("device orientation {deg}°");
                        last = Some(deg);
                        if events.send(DeviceEvent::Rotation(deg)).is_err() {
                            return;
                        }
                    }
                }
            }
            Err(e) => {
                failures += 1;
                log::debug!("getdisplayinfo failed: {e:?}");
                if failures >= 5 {
                    log::warn!("giving up on orientation polling: {e:?}");
                    return;
                }
            }
        }
        tokio::time::sleep(ORIENTATION_POLL).await;
    }
}

/// `displays[displayId == 1].currentOrientation` ("rot0" | "rot90" | "rot180" | "rot270") as
/// degrees; rot270 is -90 (the landscape Free Fire uses, calibrated in R0).
fn main_display_rotation(v: &plist::Value) -> Option<i32> {
    let displays = v.as_dictionary()?.get("displays")?.as_array()?;
    let main = displays
        .iter()
        .filter_map(|d| d.as_dictionary())
        .find(|d| d.get("displayId").and_then(|i| i.as_signed_integer().or(i.as_unsigned_integer().map(|u| u as i64))) == Some(1))
        .or_else(|| displays.first()?.as_dictionary())?;
    match main.get("currentOrientation")?.as_string()? {
        "rot0" => Some(0),
        "rot90" => Some(90),
        "rot180" => Some(180),
        "rot270" => Some(-90),
        _ => None,
    }
}

/// Where and as whom to send RTCP for one media stream, from the device's `startMediaStream`
/// answer. The names in `streamConfig` are from the device's point of view: `LocalSSRC` is the
/// device's, `RemoteSSRC` is ours, `SourcePort` is the device port that takes RTCP.
#[derive(Debug, Clone, Copy)]
struct RtcpPeer {
    port: u16,
    our_ssrc: u32,
    device_ssrc: u32,
}

impl RtcpPeer {
    fn from_answer(answer: &plist::Value) -> Option<Self> {
        let cfg = answer.as_dictionary()?.get("connection")?.as_dictionary()?.get("streamConfig")?.as_dictionary()?;
        let num = |k: &str| -> Option<u64> {
            let v = cfg.get(k)?;
            v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|i| i as u64))
        };
        let peer = Self {
            port: num("SourcePort")? as u16,
            our_ssrc: num("RemoteSSRC")? as u32,
            device_ssrc: num("LocalSSRC")? as u32,
        };
        (peer.port != 0 && peer.our_ssrc != 0 && peer.device_ssrc != 0).then_some(peer)
    }
}

/// Minimal receiver-side bookkeeping for RTCP receiver reports.
#[derive(Default)]
struct RtpStats {
    base: Option<u16>,
    cycles: u32,
    last: u16,
    received: u32,
}

impl RtpStats {
    fn on_packet(&mut self, seq: u16) {
        self.received += 1;
        match self.base {
            None => {
                self.base = Some(seq);
                self.last = seq;
            }
            Some(_) => {
                // Forward progress (allowing for wrap); ignore reordered older packets.
                let delta = seq.wrapping_sub(self.last);
                if delta != 0 && delta < 0x8000 {
                    if seq < self.last {
                        self.cycles += 1 << 16;
                    }
                    self.last = seq;
                }
            }
        }
    }

    fn block(&self, ssrc: u32) -> ReportBlock {
        let highest = self.cycles | self.last as u32;
        let expected = self.base.map(|b| highest.wrapping_sub(b as u32) + 1).unwrap_or(0);
        ReportBlock {
            source_ssrc: ssrc,
            fraction_lost: 0,
            cumulative_lost: expected.saturating_sub(self.received),
            highest_seq: highest,
            jitter: 0,
            lsr: 0,
            dlsr: 0,
        }
    }
}

/// True if an Annex-B chunk contains a NAL unit whose HEVC type matches `pred`
/// (IRAP pictures are 16..=21, VPS/SPS/PPS are 32/33/34).
fn has_nal(annexb: &[u8], pred: impl Fn(u8) -> bool) -> bool {
    let mut i = 0;
    while i + 3 < annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            let nal_type = (annexb[i + 3] >> 1) & 0x3F;
            if pred(nal_type) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_main_display_orientation() {
        let mut d = plist::Dictionary::new();
        d.insert("displayId".into(), 1i64.into());
        d.insert("currentOrientation".into(), "rot270".into());
        let mut root = plist::Dictionary::new();
        root.insert("displays".into(), plist::Value::Array(vec![d.into()]));
        let deg = main_display_rotation(&root.into());
        assert_eq!(deg, Some(-90));
        assert_eq!(mv_touch::Orientation::from_degrees(-90), mv_touch::Orientation::Ccw90);
    }

    #[test]
    fn detects_idr_after_parameter_sets() {
        // VPS(32) SPS(33) PPS(34) then IDR_W_RADL(19).
        let mut s = Vec::new();
        for t in [32u8, 33, 34, 19] {
            s.extend_from_slice(&[0, 0, 0, 1, t << 1, 1, 0xAA]);
        }
        assert!(has_nal(&s, |t| (16..=21).contains(&t)));
        assert!(has_nal(&s, |t| t == 34));
        assert!(!has_nal(&[0, 0, 0, 1, 1 << 1, 1, 0xAA], |t| (16..=21).contains(&t))); // TRAIL_R
    }

    #[test]
    fn rtp_stats_wraps() {
        let mut s = RtpStats::default();
        for seq in [65534u16, 65535, 0, 1] {
            s.on_packet(seq);
        }
        let b = s.block(7);
        assert_eq!(b.highest_seq, (1 << 16) | 1);
        assert_eq!(b.cumulative_lost, 0);
    }
}
