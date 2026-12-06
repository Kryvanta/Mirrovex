//! Mirrovex device layer.
//!
//! One USB-connected iPhone on iOS 27+ (Developer Mode on, Developer Disk Image mounted):
//!
//! ```text
//! usbmuxd -> CoreDeviceProxy -> userspace TCP tunnel (no root) -> RSD
//!                                   |-- displayservice: audio+video media stream -> RTP/HEVC -> Annex-B
//!                                   `-- universalhidservice: mainTouchscreen multi-touch reports
//! ```
//!
//! The media stream must stay open for touches to be accepted (backboardd's HID auth gate), so
//! video and touch share one session. [`run`] owns everything and talks to the app over channels.
//!
//! Stream setup follows `idevice/tools/src/coredevice_stream.rs` (MIT, Jackson Coxson).

use std::{future::Future, pin::Pin, time::Duration};

use idevice::{
    Idevice, IdeviceError, IdeviceService, ReadWrite, RsdService,
    core_device::{
        CallInfoBlob, CoreDeviceServiceClient, DisplayServiceClient, HevcDepacketizer, ReportBlock,
        RtpPacket, build_keyframe_request, build_liveness, build_screen_audio_offer,
        build_screen_video_offer, build_start_audio_parameters, build_start_video_parameters,
        hid::{ButtonState, IndigoHidClient, TouchscreenContact, UniversalHidServiceClient},
        is_rtcp,
    },
    core_device_proxy::CoreDeviceProxy,
    http::HttpRequest,
    pairing_file::PairingFile,
    provider::IdeviceProvider,
    rsd::RsdHandshake,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use mv_touch::Contact;
use tokio::sync::mpsc;

mod ddi;

/// What Device Hub sends for screen sharing; the device's own (larger) mask breaks negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
/// backboardd needs a moment to authenticate the HID surfaces against a fresh media stream.
const HID_AUTH_SETTLE: Duration = Duration::from_millis(400);

/// Capabilities supported by the active device connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceCapabilities {
    pub multi_touch: bool,
    pub manual_rotate: bool,
    pub android_nav: bool,
}

/// Chunk or stream boundary sent from a device backend to the video decoder.
#[derive(Debug, Clone)]
pub enum VideoPacket {
    Data(Vec<u8>),
    /// Stream geometry or rotation changed; restart decoder before subsequent chunks.
    Reset,
}

/// Status updates for the UI.
#[derive(Debug, Clone)]
pub enum DeviceEvent {
    Status(String),
    /// Media stream + input are live.
    Ready {
        udid: String,
        capabilities: DeviceCapabilities,
    },
    Error(String),
    /// Stream ended (cable pulled, phone locked/asleep, etc.).
    Disconnected(String),
    /// The device's UI orientation changed: degrees CCW from native portrait (0, 90, 180, -90).
    Rotation(i32),
}

/// Channels the app hands to [`run`].
pub struct DeviceIo {
    /// Annex-B video bytes (plus stream reset markers) for the decoder.
    pub video: std::sync::mpsc::SyncSender<VideoPacket>,
    /// Touch frames from the app: each is the full contact list for one report.
    pub touches: mpsc::UnboundedReceiver<Vec<Contact>>,
    /// Hardware or navigation buttons to press.
    pub buttons: mpsc::UnboundedReceiver<Button>,
    pub events: std::sync::mpsc::Sender<DeviceEvent>,
}

/// A hardware or system navigation button on the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Home,
    Back,
    Recents,
}

impl Button {
    /// (HID usage page, usage, hold time) - Consumer-page Menu is the iPhone Home button.
    fn usage(self) -> Option<(u64, u64, Duration)> {
        match self {
            Button::Home => Some((0x0C, 0x40, Duration::from_millis(80))),
            Button::Back | Button::Recents => None,
        }
    }
}

/// Platform data directory under Mirrovex app support/config (`ddi`, `profiles`, etc.).
pub fn app_data_dir(subdir: &str) -> std::path::PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .map(|p| p.join("Mirrovex"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .map(|p| p.join("Library/Application Support/Mirrovex"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
            })
            .map(|p| p.join("mirrovex"))
    };
    base.unwrap_or_else(std::env::temp_dir).join(subdir)
}

/// Perform an HTTPS GET request using the already-bundled `idevice` HTTP client.
pub async fn http_get(url: &str, user_agent: &str) -> Result<(u16, Vec<u8>), String> {
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        HttpRequest::get(url)
            .header("User-Agent", user_agent)
            .send(),
    )
    .await
    .map_err(|_| "request timed out".to_string())?
    .map_err(|e| format!("request failed: {e:?}"))?;
    Ok((resp.status, resp.body))
}

fn to_hid(c: &Contact) -> TouchscreenContact {
    TouchscreenContact {
        identity: c.identity,
        touching: c.touching,
        x: c.pos.x,
        y: c.pos.y,
    }
}

#[derive(Debug, Clone)]
struct NoDelayUsbmuxdProvider {
    addr: UsbmuxdAddr,
    tag: u32,
    udid: String,
    device_id: u32,
    label: String,
}

async fn connect_mux(addr: &UsbmuxdAddr, tag: u32) -> Result<UsbmuxdConnection, IdeviceError> {
    match addr {
        UsbmuxdAddr::TcpSocket(sock) => {
            let stream = tokio::net::TcpStream::connect(sock).await?;
            // Disable Nagle on Windows/TCP usbmuxd sockets so HID reports go out immediately.
            let _ = stream.set_nodelay(true);
            Ok(UsbmuxdConnection::new(Box::new(stream), tag))
        }
        #[cfg(unix)]
        UsbmuxdAddr::UnixSocket(_) => addr.connect(tag).await,
    }
}

impl IdeviceProvider for NoDelayUsbmuxdProvider {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let addr = self.addr.clone();
        let tag = self.tag;
        let device_id = self.device_id;
        let label = self.label.clone();
        Box::pin(async move {
            let usbmuxd = connect_mux(&addr, tag).await?;
            usbmuxd.connect_to_device(device_id, port, &label).await
        })
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let addr = self.addr.clone();
        let tag = self.tag;
        let udid = self.udid.clone();
        Box::pin(async move {
            let mut usbmuxd = connect_mux(&addr, tag).await?;
            usbmuxd.get_pair_record(&udid).await
        })
    }
}

async fn first_usb_provider(label: &str) -> Result<(String, Box<dyn IdeviceProvider>), String> {
    let addr =
        UsbmuxdAddr::from_env_var().map_err(|e| format!("bad USBMUXD_SOCKET_ADDRESS: {e:?}"))?;
    let mut mux = connect_mux(&addr, 1).await.map_err(|e| {
        format!("cannot reach usbmuxd (Apple Devices/iTunes driver installed?): {e:?}")
    })?;
    let devs = mux
        .get_devices()
        .await
        .map_err(|e| format!("usbmuxd list failed: {e:?}"))?;
    let dev = devs
        .iter()
        .find(|d| d.connection_type == Connection::Usb)
        .ok_or_else(|| "no iPhone on USB: plug it in, unlock it and tap Trust".to_string())?;
    Ok((
        dev.udid.clone(),
        Box::new(NoDelayUsbmuxdProvider {
            addr,
            tag: dev.device_id,
            udid: dev.udid.clone(),
            device_id: dev.device_id,
            label: label.to_string(),
        }),
    ))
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
    send(DeviceEvent::Status("looking for iPhone on USB...".into()));
    let (udid, provider) = first_usb_provider("mirrovex").await?;

    send(DeviceEvent::Status("opening CoreDevice tunnel...".into()));
    let proxy = CoreDeviceProxy::connect(&*provider)
        .await
        .map_err(|e| format!("CoreDevice proxy failed (iOS 17+, Developer Mode on?): {e:?}"))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy
        .create_software_tunnel()
        .map_err(|e| format!("software tunnel failed: {e:?}"))?
        .to_async_handle();
    let rsd_stream = adapter
        .connect(rsd_port)
        .await
        .map_err(|e| format!("RSD connect failed: {e:?}"))?;
    let mut handshake = RsdHandshake::new(rsd_stream)
        .await
        .map_err(|e| format!("RSD handshake failed: {e:?}"))?;

    send(DeviceEvent::Status("starting screen stream...".into()));
    let mut display = match DisplayServiceClient::connect_rsd(&mut adapter, &mut handshake).await {
        Ok(d) => d,
        Err(e) => {
            log::warn!("displayservice unavailable ({e:?}); attempting DDI mount...");
            let rsd_res =
                ddi::mount_over_rsd(&mut adapter, &mut handshake, &*provider, &io.events).await;
            match rsd_res {
                Ok(true) => {
                    log::info!("Personalized Developer Disk Image mounted via RSD");
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    return Ok("Developer Disk Image mounted, reconnecting".into());
                }
                Ok(false) => {
                    return Err(format!(
                        "no displayservice (iOS 27+ and Developer Mode on?): {e:?}"
                    ));
                }
                Err(rsd_err) => {
                    log::warn!("RSD DDI mount failed ({rsd_err}); trying lockdown mounter...");
                    match ddi::mount_over_lockdown(&*provider, &io.events).await {
                        Ok(true) => {
                            log::info!("Personalized Developer Disk Image mounted via lockdown");
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            return Ok("Developer Disk Image mounted, reconnecting".into());
                        }
                        Ok(false) => {
                            return Err(format!(
                                "no displayservice (iOS 27+ and Developer Mode on?): {e:?}"
                            ));
                        }
                        Err(lock_err) => {
                            log::error!(
                                "DDI mount failed on both paths: rsd=({rsd_err}), lockdown=({lock_err})"
                            );
                            return Err(lock_err);
                        }
                    }
                }
            }
        }
    };
    let audio_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| format!("bind audio udp: {e:?}"))?;
    let video_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| format!("bind video udp: {e:?}"))?;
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
    let audio_offer = build_screen_audio_offer(&audio_call, &call_info)
        .map_err(|e| format!("audio offer: {e:?}"))?;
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
    let video_offer = build_screen_video_offer(&video_call, &call_info, ssrc)
        .map_err(|e| format!("video offer: {e:?}"))?;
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
            format!("video stream failed (camera/mic in use, or the media daemon is stuck: reboot phone): {e:?}")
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
    let _orientation_task = match DeviceInfoClient::connect_rsd(&mut adapter, &mut handshake).await
    {
        Ok(info) => Some(AbortOnDrop(tokio::spawn(poll_orientation(
            info,
            io.events.clone(),
        )))),
        Err(e) => {
            log::warn!("no deviceinfo service, orientation will not follow the phone: {e:?}");
            None
        }
    };

    send(DeviceEvent::Ready {
        udid,
        capabilities: DeviceCapabilities {
            multi_touch: true,
            manual_rotate: true,
            android_nav: false,
        },
    });
    log::info!(
        "streaming; receiver {receiver_ip}:{}",
        video_udp.local_port()
    );

    let mut depack = HevcDepacketizer::new();
    let mut au_framer = AuFramer::default();
    // HID writes can stall on USB. Keep them off the packet receiver so a slow touch report
    // cannot hold up video depacketization or the RTCP keep-alive.
    let (hid_tx, mut hid_rx) = mpsc::unbounded_channel::<Vec<Contact>>();
    let hid_task = tokio::spawn(async move {
        let mut touch_errors = 0u32;
        while let Some(mut frame) = hid_rx.recv().await {
            loop {
                let (to_send, stashed) = coalesce_pending_touch(frame, &mut hid_rx);
                let contacts: Vec<TouchscreenContact> = to_send.iter().map(to_hid).collect();
                log::debug!("hid {:?}", to_send);
                let t0 = std::time::Instant::now();
                if let Err(e) = hid.send_multitouch(&contacts, None).await {
                    touch_errors += 1;
                    log::warn!("touch send failed ({touch_errors}): {e:?}");
                    if touch_errors > 20 {
                        return Err(format!("touch channel broken: {e:?}"));
                    }
                } else if t0.elapsed() > Duration::from_millis(15) {
                    log::warn!("slow hid send: {} ms", t0.elapsed().as_millis());
                }
                match stashed {
                    Some(next) => frame = next,
                    None => break,
                }
            }
        }
        Ok::<(), String>(())
    });
    let (button_tx, mut button_rx) = mpsc::unbounded_channel::<Button>();
    let button_task = tokio::spawn(async move {
        while let Some(button) = button_rx.recv().await {
            let Some((page, usage, hold)) = button.usage() else {
                continue;
            };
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
    });
    let mut hid_task = AbortOnDrop(hid_task);
    let mut button_task = AbortOnDrop(button_task);
    let mut video_stats = RtpStats::default();
    let mut audio_stats = RtpStats::default();
    let mut saw_key = false;
    let mut params: Vec<u8> = Vec::new();
    let mut fir_seq = 0u8;
    // RTCP: receiver reports keep the session alive (the device times out after ~20 s without
    // them); keyframe requests until the first IDR arrives (the device does not repeat it).
    let mut rtcp_tick = tokio::time::interval(Duration::from_millis(500));
    let mut ticks = 0u32;
    let reason = 'session: loop {
        tokio::select! {
            frame = io.touches.recv() => {
                let Some(frame) = frame else { break APP_CLOSED.to_string() };
                if hid_tx.send(frame).is_err() { break "touch worker stopped".to_string(); }
            }
            button = io.buttons.recv() => {
                let Some(button) = button else { break APP_CLOSED.to_string() };
                if button_tx.send(button).is_err() { break "button worker stopped".to_string(); }
            }
            result = &mut hid_task.0 => {
                break match result {
                    Ok(Err(e)) => e,
                    Ok(Ok(())) => "touch worker stopped".to_string(),
                    Err(e) => format!("touch worker failed: {e}"),
                };
            }
            result = &mut button_task.0 => {
                break format!("button worker stopped: {result:?}");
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
                            for mut au in au_framer.push(pkt.timestamp, &out, pkt.marker) {
                                if has_nal(&au, |t| t == 32) {
                                    params.clear();
                                }
                                if !saw_key {
                                    // Deltas without their reference only make the decoder spew errors,
                                    // but the parameter sets (often in their own chunk) must be kept.
                                    if has_nal(&au, |t| (32..=34).contains(&t)) && params.len() < 4096 {
                                        params.extend_from_slice(&au);
                                    }
                                    if !has_nal(&au, |t| (16..=21).contains(&t)) {
                                        continue;
                                    }
                                    saw_key = true;
                                    log::info!("first keyframe received ({} B of parameter sets)", params.len());
                                    if !has_nal(&au, |t| t == 34) && !params.is_empty() {
                                        let mut with_params = params.clone();
                                        with_params.extend_from_slice(&au);
                                        au = with_params;
                                    }
                                }
                                match io.video.try_send(VideoPacket::Data(au)) {
                                    Ok(()) => {}
                                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                        log::warn!("video decoder behind; resyncing to next keyframe");
                                        saw_key = false;
                                        if let Some(p) = &video_rtcp {
                                            fir_seq = fir_seq.wrapping_add(1);
                                            let blocks = [video_stats.block(p.device_ssrc)];
                                            let pkt = build_keyframe_request(
                                                p.our_ssrc,
                                                RTCP_CNAME,
                                                p.device_ssrc,
                                                &blocks,
                                                fir_seq,
                                            );
                                            let _ = video_udp.send_to(p.port, pkt).await;
                                        }
                                    }
                                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                                        break 'session APP_CLOSED.to_string();
                                    }
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => break format!("video receive failed: {e:?}"),
                    // A static screen still produces packets; 8 s of silence means the phone is gone.
                    Err(_) => break "no video for 8 s (cable unplugged or phone locked?)".to_string(),
                }
            }
            adg = audio_udp.recv() => {
                // Audio is not played yet; only track sequence numbers for the receiver report.
                if let Ok(adg) = adg
                    && !is_rtcp(&adg.data)
                    && let Some(pkt) = RtpPacket::parse(&adg.data)
                {
                    audio_stats.on_packet(pkt.sequence_number);
                }
            }
            _ = rtcp_tick.tick() => {
                ticks += 1;
                if let Some(p) = &video_rtcp {
                    let blocks = [video_stats.block(p.device_ssrc)];
                    let pkt = if !saw_key {
                        fir_seq = fir_seq.wrapping_add(1);
                        log::debug!("requesting keyframe");
                        build_keyframe_request(p.our_ssrc, RTCP_CNAME, p.device_ssrc, &blocks, fir_seq)
                    } else if ticks.is_multiple_of(2) {
                        build_liveness(p.our_ssrc, RTCP_CNAME, &blocks)
                    } else {
                        Vec::new()
                    };
                    if !pkt.is_empty() {
                        let _ = video_udp.send_to(p.port, pkt).await;
                    }
                }
                if let (Some(p), true) = (&audio_rtcp, ticks.is_multiple_of(2)) {
                    let blocks = [audio_stats.block(p.device_ssrc)];
                    let _ = audio_udp.send_to(p.port, build_liveness(p.our_ssrc, RTCP_CNAME, &blocks)).await;
                }
            }
        }
    };

    hid_task.0.abort();
    button_task.0.abort();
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

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const ORIENTATION_POLL: Duration = Duration::from_millis(700);

async fn poll_orientation(
    mut info: DeviceInfoClient,
    events: std::sync::mpsc::Sender<DeviceEvent>,
) {
    let mut last: Option<i32> = None;
    let mut failures = 0;
    loop {
        match info
            .0
            .invoke_with_plist(
                "com.apple.coredevice.feature.getdisplayinfo",
                plist::Dictionary::new(),
            )
            .await
        {
            Ok(v) => {
                failures = 0;
                if let Some(deg) = main_display_rotation(&v)
                    && last != Some(deg)
                {
                    log::info!("device orientation {deg}°");
                    last = Some(deg);
                    if events.send(DeviceEvent::Rotation(deg)).is_err() {
                        return;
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
        .find(|d| {
            d.get("displayId").and_then(|i| {
                i.as_signed_integer()
                    .or(i.as_unsigned_integer().map(|u| u as i64))
            }) == Some(1)
        })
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
        let cfg = answer
            .as_dictionary()?
            .get("connection")?
            .as_dictionary()?
            .get("streamConfig")?
            .as_dictionary()?;
        let num = |k: &str| -> Option<u64> {
            let v = cfg.get(k)?;
            v.as_unsigned_integer()
                .or_else(|| v.as_signed_integer().map(|i| i as u64))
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
        let expected = self
            .base
            .map(|b| highest.wrapping_sub(b as u32) + 1)
            .unwrap_or(0);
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

const HEVC_AUD_ANNEXB: [u8; 7] = [0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50];

/// Groups depacketized HEVC NAL chunks by RTP timestamp and appends a trailing AUD as soon as the
/// RTP marker bit arrives, so ffmpeg outputs the finished picture without waiting for the next frame.
#[derive(Default)]
struct AuFramer {
    buf: Vec<u8>,
    ts: Option<u32>,
    sent_trailing_aud: bool,
}

impl AuFramer {
    fn push(&mut self, ts: u32, chunk: &[u8], marker: bool) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        if self.ts.is_some_and(|prev| prev != ts) && !self.buf.is_empty() {
            let mut finished = std::mem::take(&mut self.buf);
            finished.extend_from_slice(&HEVC_AUD_ANNEXB);
            self.sent_trailing_aud = true;
            ready.push(finished);
        }
        if !chunk.is_empty() {
            let slice = if self.sent_trailing_aud && chunk.starts_with(&HEVC_AUD_ANNEXB) {
                self.sent_trailing_aud = false;
                &chunk[HEVC_AUD_ANNEXB.len()..]
            } else {
                chunk
            };
            if !slice.is_empty() {
                self.sent_trailing_aud = false;
                self.buf.extend_from_slice(slice);
            }
        }
        self.ts = Some(ts);
        if marker && !self.buf.is_empty() {
            let mut finished = std::mem::take(&mut self.buf);
            finished.extend_from_slice(&HEVC_AUD_ANNEXB);
            self.sent_trailing_aud = true;
            ready.push(finished);
        }
        ready
    }
}

/// True if an Annex-B chunk contains a NAL unit whose first header byte matches `pred`.
pub fn has_annexb_nal(data: &[u8], pred: impl Fn(u8) -> bool) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if pred(data[i + 3]) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// True if an Annex-B chunk contains a NAL unit whose HEVC type matches `pred`
/// (IRAP pictures are 16..=21, VPS/SPS/PPS are 32/33/34).
fn has_nal(annexb: &[u8], pred: impl Fn(u8) -> bool) -> bool {
    has_annexb_nal(annexb, |h| pred((h >> 1) & 0x3F))
}

/// Returns true when both frames carry the exact same set of pressed finger identities,
/// meaning intermediate move positions can safely be collapsed into the newer frame.
fn same_move_topology(a: &[Contact], b: &[Contact]) -> bool {
    a.len() == b.len()
        && a.iter().all(|c| c.touching)
        && b.iter().all(|c| c.touching)
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.identity == y.identity)
}

/// Collapses any back-to-back move-only frames queued in `rx` into `current`.
/// Returns the frame to send plus an optional state-transition frame to send immediately after.
pub fn coalesce_pending_touch(
    mut current: Vec<Contact>,
    rx: &mut mpsc::UnboundedReceiver<Vec<Contact>>,
) -> (Vec<Contact>, Option<Vec<Contact>>) {
    while let Ok(next) = rx.try_recv() {
        if same_move_topology(&current, &next) {
            current = next;
        } else {
            return (current, Some(next));
        }
    }
    (current, None)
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
        assert_eq!(
            mv_touch::Orientation::from_degrees(-90),
            mv_touch::Orientation::Ccw90
        );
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

    #[test]
    fn coalesces_move_frames_without_dropping_press_or_release() {
        use mv_touch::DevicePoint;
        let c = |id: u8, touching: bool, x: u16| Contact {
            identity: id,
            touching,
            pos: DevicePoint { x, y: 100 },
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        // Three queued move-only frames on slot 1 followed by a release frame.
        tx.send(vec![c(1, true, 20)]).unwrap();
        tx.send(vec![c(1, true, 30)]).unwrap();
        tx.send(vec![c(1, true, 40)]).unwrap();
        tx.send(vec![c(1, false, 40)]).unwrap();

        let first = rx.try_recv().unwrap();
        let (send_now, stashed) = coalesce_pending_touch(first, &mut rx);
        assert_eq!(send_now, vec![c(1, true, 40)]);
        let release = stashed.expect("release transition must not be dropped");
        let (send_release, none_left) = coalesce_pending_touch(release, &mut rx);
        assert_eq!(send_release, vec![c(1, false, 40)]);
        assert!(none_left.is_none());
    }

    #[test]
    fn au_framer_flushes_with_trailing_aud_on_marker_and_timestamp_change() {
        let mut framer = AuFramer::default();
        // Multi-packet frame 1 ending with RTP marker.
        assert!(framer.push(1000, &[0, 0, 0, 1, 2, 1], false).is_empty());
        let out = framer.push(1000, &[3, 4], true);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0],
            [0, 0, 0, 1, 2, 1, 3, 4, 0, 0, 0, 1, 0x46, 0x01, 0x50]
        );

        // Depacketizer emits leading AUD on next frame -> stripped because we already appended it.
        let mut frame2_chunk = HEVC_AUD_ANNEXB.to_vec();
        frame2_chunk.extend_from_slice(&[0, 0, 0, 1, 2, 2]);
        assert!(framer.push(2500, &frame2_chunk, false).is_empty());

        // Marker packet lost on frame 2 -> timestamp jump to 4000 flushes frame 2 with trailing AUD.
        let out2 = framer.push(4000, &[0, 0, 0, 1, 2, 3], true);
        assert_eq!(out2.len(), 2);
        assert_eq!(out2[0], [0, 0, 0, 1, 2, 2, 0, 0, 0, 1, 0x46, 0x01, 0x50]);
        assert_eq!(out2[1], [0, 0, 0, 1, 2, 3, 0, 0, 0, 1, 0x46, 0x01, 0x50]);
    }
}
