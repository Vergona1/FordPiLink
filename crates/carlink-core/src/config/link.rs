//! Configuration of the link to the car: USB, iAP2 and the CarPlay session.
//!
//! Everything the specs mark UNCONFIRMED for Ford SYNC 4 is a knob here, with
//! the best-known value as default, so it can be tuned in the truck without a
//! rebuild.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// `[usb]`: the iPhone-identity gadget, the role switch and the host phase
/// (spec 01).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsbConfig {
    /// Run the USB link at all (off for bench work on the shell and apps).
    pub enabled: bool,
    /// The identity presented to the car.
    pub identity: UsbIdentityConfig,
    /// configfs mount point.
    pub configfs_root: PathBuf,
    /// Directory under which the four FunctionFS instances are mounted.
    pub functionfs_root: PathBuf,
    /// Gadget directory name under `usb_gadget/`.
    pub gadget_name: String,
    /// UDC name; auto-discovered from `/sys/class/udc` when `None`.
    pub udc: Option<String>,
    /// How the controller role is switched.
    pub role_switch: RoleSwitchMethod,
    /// sysfs file to write the role to; auto-discovered when `None`.
    pub role_switch_path: Option<PathBuf>,
    /// Config 2 exposes USB audio through the kernel `f_uac1` function.
    pub uac1_enabled: bool,
    /// Direction of the `f_uac1` streaming endpoint (spec 01 §3.4).
    pub uac1_direction: Uac1Direction,
    /// Answer `C0 53` with zeros to hide CarPlay (diagnostic only).
    pub hide_carplay: bool,
    /// Reply bytes for `C0 45` (usbmux GET_MODE), truncated to wLength.
    pub usbmux_mode_reply: Vec<u8>,
    /// What to do with unknown vendor OUT requests.
    pub unknown_vendor_out: UnknownRequestPolicy,
    /// Also switch roles on `40 51` with wValue 0 (catplay behaviour). Off:
    /// only wValue 1 switches (orangecar behaviour, measured).
    pub role_switch_on_any_value: bool,
    /// How long to wait for `40 51` after the car configured us before
    /// re-presenting the gadget, ms.
    pub role_switch_grace_ms: u64,
    /// How long the gadget stays disconnected when re-presenting, ms.
    pub represent_off_ms: u64,
    /// Delay between ACKing `40 51` and switching the controller to host, ms.
    pub ack_to_host_delay_ms: u64,
    /// How long to wait for the car's device after the switch, ms.
    pub car_enum_timeout_ms: u64,
    /// Poll interval while waiting for the car's device, ms.
    pub car_enum_poll_ms: u64,
    /// Pause between whole attempts, ms.
    pub attempt_spacing_ms: u64,
    /// How the car's CDC-NCM function is driven.
    pub ncm: NcmMode,
    /// Name of the TAP interface for the userspace NCM bridge.
    pub tap_name: String,
    /// Wait for the kernel `cdc_ncm` netdev before starting iAP2
    /// (`ncm = "kernel"` only), ms.
    pub ncm_settle_timeout_ms: u64,
    /// Delay before selecting the NCM data alt setting, ms (the Jaguar needed
    /// about 220 ms; 0 disables).
    pub ncm_alt_setting_delay_ms: u64,
    /// Cap for the NCM receive NTB size, bytes.
    pub ncm_rx_ntb_max: u32,
    /// Cap for the NCM transmit NTB size, bytes.
    pub ncm_tx_ntb_max: u32,
    /// How long a car that dropped off the bus gets to come back before the
    /// host phase ends, ms (spec 01 §5.2).
    pub reattach_wait_ms: u64,
    /// Re-claims allowed in one host phase.
    pub reattach_max: u32,
    /// Failed bulk transfers in a row that end a pump.
    pub transfer_retries: u32,
    /// File listing the cars seen so far, one VID:PID per line; their usbcore
    /// quirk is applied before the next attempt (spec 01 §4.4).
    pub known_cars_path: PathBuf,
    /// Expected VID:PID pairs of the car in the host phase; empty accepts any
    /// device with a vendor `FF/F0/00` interface.
    pub car_device_ids: Vec<(u16, u16)>,
    /// Log every ep0 request and the car's descriptors.
    pub trace: bool,
    /// Power-related knobs.
    pub power: UsbPowerConfig,
}

impl Default for UsbConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            identity: UsbIdentityConfig::default(),
            configfs_root: PathBuf::from("/sys/kernel/config"),
            functionfs_root: PathBuf::from("/run/carlink/ffs"),
            gadget_name: "carlink".into(),
            udc: None,
            role_switch: RoleSwitchMethod::Auto,
            role_switch_path: None,
            uac1_enabled: true,
            uac1_direction: Uac1Direction::Iphone,
            hide_carplay: false,
            usbmux_mode_reply: vec![0x03, 0x03, 0x03, 0x00],
            unknown_vendor_out: UnknownRequestPolicy::Stall,
            role_switch_on_any_value: false,
            role_switch_grace_ms: 45_000,
            represent_off_ms: 1_000,
            ack_to_host_delay_ms: 10,
            car_enum_timeout_ms: 20_000,
            car_enum_poll_ms: 25,
            attempt_spacing_ms: 20_000,
            ncm: NcmMode::Userspace,
            tap_name: "carlink0".into(),
            ncm_settle_timeout_ms: 1_500,
            ncm_alt_setting_delay_ms: 220,
            ncm_rx_ntb_max: 12_288,
            ncm_tx_ntb_max: 15_224,
            reattach_wait_ms: 1_500,
            reattach_max: 3,
            transfer_retries: 5,
            known_cars_path: PathBuf::from("/var/lib/carlink/known_cars"),
            car_device_ids: Vec::new(),
            trace: true,
            power: UsbPowerConfig::default(),
        }
    }
}

/// `[usb.identity]`: descriptor values (spec 01 §1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsbIdentityConfig {
    /// idVendor.
    pub vendor_id: u16,
    /// idProduct.
    pub product_id: u16,
    /// bcdDevice (`0x1001` orangecar, `0x1602` catplay).
    pub bcd_device: u16,
    /// Manufacturer string.
    pub manufacturer: String,
    /// Product string.
    pub product: String,
    /// Pin the serial; generated and persisted when `None`.
    pub serial: Option<String>,
    /// Shape of a generated serial.
    pub serial_format: SerialFormat,
    /// Where the generated serial is stored.
    pub serial_path: PathBuf,
    /// Generate a new serial after a failed attempt (some cars latch a failed
    /// serial). Off by default.
    pub rotate_serial_on_failure: bool,
    /// Also publish string index 4 = serial + `-R` (catplay).
    pub publish_serial_r_string: bool,
    /// bMaxPower in mA.
    pub max_power_ma: u16,
}

impl Default for UsbIdentityConfig {
    fn default() -> Self {
        Self {
            vendor_id: 0x05AC,
            product_id: 0x12A8,
            bcd_device: 0x1001,
            manufacturer: "Apple Inc.".into(),
            product: "iPhone".into(),
            serial: None,
            serial_format: SerialFormat::Hex40,
            serial_path: PathBuf::from("/var/lib/carlink/usb_serial"),
            rotate_serial_on_failure: false,
            publish_serial_r_string: false,
            max_power_ma: 500,
        }
    }
}

/// Shape of the generated USB serial number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialFormat {
    /// 40 hex characters (classic UDID).
    Hex40,
    /// `00008XXX-` followed by 16 hex characters (24-character modern UDID).
    Modern24,
    /// 17 characters (seen on a commercial dongle).
    Short17,
}

/// Direction of the `f_uac1` streaming endpoint in configuration 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Uac1Direction {
    /// Isochronous IN (`p_*` attributes), like a real iPhone.
    Iphone,
    /// Isochronous OUT (`c_*` attributes), proven on the Jaguar.
    Orangecar,
}

/// Answer to a request the table does not cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownRequestPolicy {
    /// Stall.
    Stall,
    /// Acknowledge.
    Ack,
}

/// How the USB-C controller is switched from device to host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleSwitchMethod {
    /// Try the `usb_role` class device, then the dwc2 debugfs/sysfs mode knob.
    Auto,
    /// `/sys/class/usb_role/*/role` (needs the custom overlay).
    UsbRoleClass,
    /// Write `host` / `device` to `role_switch_path` as given.
    Path,
}

/// How the car's CDC-NCM function is driven in the host phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NcmMode {
    /// Our own NCM framing over nusb bulk pipes, bridged to a TAP interface.
    /// Needs no kernel patches.
    Userspace,
    /// The kernel `cdc_ncm` host driver (fallback).
    Kernel,
}

/// `[usb.power]`: the car powers the Pi through the same cable (spec 01 §9,
/// spec 05 §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsbPowerConfig {
    /// How the Pi is fed.
    pub supply: PowerSupply,
    /// Where `carlink-probe` writes its fsynced log.
    pub probe_log_path: PathBuf,
    /// Sampling interval of the probe after ACKing the role switch, ms.
    pub probe_sample_ms: u64,
    /// How long the probe keeps sampling after the ACK, ms.
    pub probe_window_ms: u64,
    /// Boot-loop guard: when the last boot ended inside the role switch this
    /// many times in a row, show a diagnosis and try only every two minutes.
    pub brownout_loop_limit: u32,
    /// File recording that a role switch is in progress.
    pub switch_marker_path: PathBuf,
    /// Defer the encoder and other heavy work until the host phase is up.
    pub defer_heavy_work: bool,
}

impl Default for UsbPowerConfig {
    fn default() -> Self {
        Self {
            supply: PowerSupply::CarVbus,
            probe_log_path: PathBuf::from("/var/lib/carlink/probe.log"),
            probe_sample_ms: 10,
            probe_window_ms: 2_000,
            brownout_loop_limit: 3,
            switch_marker_path: PathBuf::from("/var/lib/carlink/role_switch.marker"),
            defer_heavy_work: true,
        }
    }
}

/// Where the Pi's 5 V comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSupply {
    /// Directly from the car's VBUS; a VBUS dip at the role flip resets the Pi.
    CarVbus,
    /// Car VBUS through a hold-up stage (UPS / supercapacitor) that bridges
    /// the dip.
    CarVbusHoldup,
    /// A separate fused 12 V to 5 V converter; the cable's VBUS wire is not
    /// connected to the Pi.
    Separate5v,
}

/// `[iap2]`: the iAP2 link and control session (spec 02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Iap2Config {
    /// What to do when the car lists `CarPlayStartSession` (0x4301).
    pub start_strategy: Iap2StartStrategy,
    /// Remember per car which strategy worked.
    pub persist_strategy: bool,
    /// File for the remembered strategy.
    pub strategy_path: PathBuf,
    /// Device name sent in identification.
    pub device_name: String,
    /// Request car GPS (NMEA) when the car declares a location component.
    pub request_location: bool,
    /// NMEA sentence types to request, limited to what the car declared.
    pub location_sentences: Vec<String>,
    /// Request vehicle status (range, temperatures) when declared.
    pub request_vehicle_status: bool,
    /// Announce a battery level so the car shows a charging phone.
    pub fake_battery_percent: u8,
    /// Maximum current we claim to draw, mA.
    pub power_max_current_ma: u16,
    /// Retransmit timeout before negotiation, ms.
    pub initial_retransmit_ms: u64,
    /// Link must be open this long after the transport opened, ms.
    pub link_open_deadline_ms: u64,
    /// Identification must finish in this time, ms.
    pub identification_deadline_ms: u64,
    /// Authentication must finish in this time, ms.
    pub authentication_deadline_ms: u64,
    /// Maximum link negotiation rounds.
    pub max_negotiation_rounds: u8,
    /// Refuse to send messages the car did not list as accepted (spec 02 §4.3).
    pub send_gate: bool,
    /// Authenticate before identification (spec 02 §4.1).
    pub auth_first: bool,
    /// Receive window advertised in the SYN+ACK (spec 02 §12 item 5).
    pub advertised_window: u8,
    /// Longest packet we say we accept in the SYN+ACK (spec 02 §12 item 5).
    pub advertised_max_len: u16,
    /// Session id of ACK-only packets (spec 02 §12 item 6).
    pub ack_session_mode: AckSessionMode,
    /// Echo the car's detect sequence while the link is open (spec 02 §2.1).
    pub echo_detect_when_open: bool,
    /// An EAK asking for packets we no longer hold ends the link (spec 02
    /// §2.8). Off: it is answered with a plain ACK.
    pub eak_without_unacked_is_fatal: bool,
    /// Send DeviceTimeUpdate when the system clock is set (spec 02 §4.6).
    pub send_time_update: bool,
    /// Time zone offset for DeviceTimeUpdate, minutes east of UTC.
    pub tz_offset_minutes: i16,
    /// Daylight saving offset for DeviceTimeUpdate, minutes.
    pub dst_offset_minutes: i8,
    /// USB transport identifier to announce; not sent when unset.
    pub usb_transport_identifier: Option<String>,
    /// Bluetooth address to announce; not sent when unset.
    pub bluetooth_address: Option<String>,
    /// Pin the device UUID; generated once and stored in `device_uuid_path`
    /// when unset.
    pub device_uuid: Option<String>,
    /// Where the generated device UUID is stored.
    pub device_uuid_path: PathBuf,
    /// Challenge lengths tried in turn for certificates other than 607 to 609
    /// bytes (spec 02 §4.5).
    pub challenge_ladder_rsa: Vec<usize>,
    /// Tell the car's own displays the next turn (0x5201 and 0x5202). Not
    /// proven in the truck.
    pub guidance: bool,
    /// Show a made-up route of 60 s on those displays, once after the car asks
    /// for turns and only while it stands still. For a test when parked.
    pub guidance_demo: bool,
    /// Our link parameters offered in the SYN.
    pub link: Iap2LinkParams,
    /// Hex-dump every link packet.
    pub trace_packets: bool,
    /// Log one line per control message.
    pub trace_messages: bool,
}

impl Default for Iap2Config {
    fn default() -> Self {
        Self {
            start_strategy: Iap2StartStrategy::RejectStartSession,
            persist_strategy: true,
            strategy_path: PathBuf::from("/var/lib/carlink/iap2_strategy.json"),
            device_name: crate::PRODUCT_NAME.into(),
            request_location: true,
            location_sentences: vec![
                "GPGGA".into(),
                "GPRMC".into(),
                "PASCD".into(),
                "GPHDT".into(),
            ],
            request_vehicle_status: true,
            fake_battery_percent: 98,
            power_max_current_ma: 1_000,
            initial_retransmit_ms: 1_500,
            link_open_deadline_ms: 8_000,
            identification_deadline_ms: 5_000,
            authentication_deadline_ms: 15_000,
            max_negotiation_rounds: 10,
            send_gate: true,
            auth_first: false,
            advertised_window: 0x7F,
            advertised_max_len: 0xFFFF,
            ack_session_mode: AckSessionMode::Zero,
            echo_detect_when_open: true,
            eak_without_unacked_is_fatal: true,
            send_time_update: false,
            tz_offset_minutes: 0,
            dst_offset_minutes: 0,
            usb_transport_identifier: None,
            bluetooth_address: None,
            device_uuid: None,
            device_uuid_path: PathBuf::from("/var/lib/carlink/iap2_device_uuid"),
            challenge_ladder_rsa: vec![20, 32, 16],
            guidance: false,
            guidance_demo: false,
            link: Iap2LinkParams::default(),
            trace_packets: false,
            trace_messages: true,
        }
    }
}

/// Reaction to a car that lists `CarPlayStartSession` in identification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Iap2StartStrategy {
    /// Reject 0x4301/0x4300 in `IdentificationRejected` and use the legacy start.
    RejectStartSession,
    /// Accept, send `CarPlayAvailability` and wait for `CarPlayStartSession`.
    Modern,
}

/// Session id carried by ACK-only link packets (spec 02 §12 item 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AckSessionMode {
    /// Session 0.
    Zero,
    /// The session of the packet being acknowledged.
    AckedSession,
}

/// Link synchronisation payload we offer (spec 02 §2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Iap2LinkParams {
    /// Maximum outstanding packets.
    pub max_outstanding: u8,
    /// Maximum received packet length.
    pub max_packet_len: u16,
    /// Retransmission timeout, ms.
    pub retransmit_ms: u16,
    /// Cumulative acknowledgement timeout, ms.
    pub cumulative_ack_ms: u16,
    /// Maximum retransmissions.
    pub max_retransmits: u8,
    /// Maximum cumulative acknowledgements.
    pub max_cumulative_acks: u8,
}

impl Default for Iap2LinkParams {
    fn default() -> Self {
        Self {
            max_outstanding: 5,
            max_packet_len: 4096,
            retransmit_ms: 2000,
            cumulative_ack_ms: 22,
            max_retransmits: 30,
            max_cumulative_acks: 3,
        }
    }
}

/// `[carplay]`: the AirPlay session in the phone role (spec 03, spec 07).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarPlayConfig {
    /// Identity strings sent to the car.
    pub identity: CarPlayIdentityConfig,
    /// Security profiles to try, in order.
    pub security_order: Vec<SecurityProfile>,
    /// Pair-setup PIN.
    pub pairing_pin: String,
    /// Where the pairing keys per car are stored (mode 0600).
    pub pairing_store_path: PathBuf,
    /// How the session starts.
    pub start_trigger: StartTrigger,
    /// Self-start after this long without an invite, ms.
    pub self_start_after_ms: u64,
    /// Fallback AirPlay port when discovery gives none.
    pub fallback_port: u16,
    /// Request path of the first SETUP (`/setup` or `/`).
    pub setup_path: String,
    /// Send RECORD before the stream SETUPs (true) or after the screen SETUP.
    pub record_before_streams: bool,
    /// Send the 2/2-then-1/1 screen sync trick at start.
    pub initial_screen_sync: bool,
    /// Send audio sync (0xD4) packets.
    pub audio_sync_packets: bool,
    /// Tell the car that we can follow its view areas, so that it gives us its
    /// wide layout too. Left out after two failed sessions in a row.
    pub view_areas: bool,
    /// Send `Content-Length: 0` on requests without a body (spec 03 §4.1
    /// allows both forms).
    pub always_content_length: bool,
    /// Screen stream.
    pub video: CarPlayVideoConfig,
    /// Audio streams.
    pub audio: CarPlayAudioConfig,
    /// Voice button and speech session timers.
    pub voice: VoiceButtonConfig,
    /// RTSP request timeout, ms.
    pub request_timeout_ms: u64,
    /// `/feedback` interval, ms.
    pub feedback_interval_ms: u64,
    /// UDP keepalive interval, ms.
    pub keepalive_interval_ms: u64,
    /// Declare the session dead after this long without any reply, ms.
    pub liveness_timeout_ms: u64,
    /// Wait this long before reconnecting after a failure, ms.
    pub backoff_ms: u64,
    /// Sysctl and interface setup of the network link is done by us (needs
    /// CAP_NET_ADMIN) rather than by deploy-time configuration.
    pub configure_netif: bool,
    /// Dump `/info`, HID descriptors and first commands of a new car.
    pub first_contact_dump: bool,
}

impl Default for CarPlayConfig {
    fn default() -> Self {
        Self {
            identity: CarPlayIdentityConfig::default(),
            security_order: vec![SecurityProfile::None, SecurityProfile::HomeKit],
            pairing_pin: "3939".into(),
            pairing_store_path: PathBuf::from("/var/lib/carlink/pairings.json"),
            start_trigger: StartTrigger::Auto,
            self_start_after_ms: 3_000,
            fallback_port: 7000,
            setup_path: "/setup".into(),
            record_before_streams: true,
            initial_screen_sync: true,
            audio_sync_packets: false,
            view_areas: true,
            always_content_length: false,
            video: CarPlayVideoConfig::default(),
            audio: CarPlayAudioConfig::default(),
            voice: VoiceButtonConfig::default(),
            request_timeout_ms: 1_500,
            feedback_interval_ms: 1_000,
            keepalive_interval_ms: 1_000,
            liveness_timeout_ms: 5_000,
            backoff_ms: 1_000,
            configure_netif: true,
            first_contact_dump: true,
        }
    }
}

/// `[carplay.identity]` (spec 03 §13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarPlayIdentityConfig {
    /// `User-Agent` header.
    pub user_agent: String,
    /// `sourceVersion` and mDNS `srcvers`; must match the User-Agent.
    pub source_version: String,
    /// `osVersion`.
    pub os_version: String,
    /// `osBuildVersion`.
    pub os_build: String,
    /// `model`.
    pub model: String,
    /// mDNS `_device-info` model.
    pub device_info_model: String,
    /// Name shown by the car.
    pub name: String,
    /// Where the generated device id / keys are stored.
    pub identity_path: PathBuf,
}

impl Default for CarPlayIdentityConfig {
    fn default() -> Self {
        Self {
            user_agent: "AirPlay/566.25.21".into(),
            source_version: "566.25.21".into(),
            os_version: "15.0.2".into(),
            os_build: "19A404".into(),
            model: "iPhone8.1".into(),
            device_info_model: "D84AP".into(),
            name: crate::PRODUCT_NAME.into(),
            identity_path: PathBuf::from("/var/lib/carlink/carplay_identity.json"),
        }
    }
}

/// Channel security of the session (spec 03 §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityProfile {
    /// Profile A: no pairing.
    None,
    /// Profile B: HomeKit pair-setup / pair-verify, encrypted channels.
    #[serde(alias = "homekit")]
    HomeKit,
}

/// What starts the session (spec 03 §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartTrigger {
    /// Whichever comes first: iAP2 start session, the car's connect invite, or
    /// self-start after `self_start_after_ms`.
    Auto,
    /// Only the iAP2 `CarPlayStartSession`.
    Iap2,
    /// Only the car's `GET /ctrl-int/1/connect`.
    Invite,
    /// Connect as soon as the car's service is discovered.
    SelfStart,
}

/// `[carplay.video]` (spec 03 §8, spec 05 §3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarPlayVideoConfig {
    /// Force a stream size instead of the car's `/info.displays[0]`.
    pub force_width: Option<u32>,
    /// See `force_width`.
    pub force_height: Option<u32>,
    /// Frame rate cap.
    pub max_fps: u32,
    /// Target bitrate for 1280x720, kbit/s. A larger picture gets more by its size, up
    /// to 5.5 Mbit/s.
    pub bitrate_kbps: u32,
    /// Keyframe interval in frames (0: only on request).
    pub keyframe_interval: u32,
    /// `latencyMs` in the screen SETUP.
    pub latency_ms: u32,
    /// Send the VideoConfig header variant with the extra fields (paired
    /// sessions only). Off: the minimal form spec 03 §8.1 says to start with.
    pub extended_video_config: bool,
    /// Frames the encoder-to-sender queue holds before dropping to the next IDR.
    pub queue_frames: usize,
    /// Screen keepalive interval when no frame changed, ms.
    pub idle_frame_interval_ms: u64,
}

impl Default for CarPlayVideoConfig {
    fn default() -> Self {
        Self {
            force_width: None,
            force_height: None,
            max_fps: 30,
            bitrate_kbps: 4_000,
            keyframe_interval: 0,
            latency_ms: 25,
            extended_video_config: false,
            queue_frames: 4,
            idle_frame_interval_ms: 1_000,
        }
    }
}

/// `[carplay.audio]` (spec 03 §7, §11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarPlayAudioConfig {
    /// Open the media stream at session start.
    pub media_enabled: bool,
    /// Open the AltAudio stream for navigation prompts when the car offers it.
    pub alt_audio_enabled: bool,
    /// PCM frames per RTP packet.
    pub frames_per_packet: u32,
    /// Preferred speech sample rates, first match with the car wins.
    pub speech_rate_preference: Vec<u32>,
    /// Preferred telephony sample rates.
    pub telephony_rate_preference: Vec<u32>,
    /// Playout jitter-buffer target, ms.
    pub jitter_target_ms: u32,
    /// Playout jitter-buffer limit, ms.
    pub jitter_max_ms: u32,
    /// `audioLatencyMs` we report for output.
    pub latency_ms: u32,
}

impl Default for CarPlayAudioConfig {
    fn default() -> Self {
        Self {
            media_enabled: true,
            alt_audio_enabled: true,
            frames_per_packet: 352,
            speech_rate_preference: vec![24_000, 16_000, 32_000, 48_000],
            telephony_rate_preference: vec![16_000, 8_000, 24_000],
            jitter_target_ms: 60,
            jitter_max_ms: 500,
            latency_ms: 50,
        }
    }
}

/// `[carplay.voice]`: gesture decoder and speech-session timers (spec 07 §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceButtonConfig {
    /// Prewarm not followed by a press expires after this, ms.
    pub arm_timeout_ms: u64,
    /// A press without release is released after this, ms.
    pub down_timeout_ms: u64,
    /// Hold at least this long for push-to-talk, ms.
    pub push_to_talk_ms: u64,
    /// Ignore a second activation inside this window, ms.
    pub debounce_ms: u64,
    /// Extra time a slow head unit gets to answer the speech SETUP, ms.
    pub late_setup_window_ms: u64,
    /// Close when no microphone packet arrived after this, ms.
    pub first_mic_timeout_ms: u64,
    /// Send only `speechMode` 2 and never switch to 1 while speaking.
    pub single_speech_mode: bool,
    /// Also treat a HID voice usage as the voice button.
    pub accept_hid_voice_usage: bool,
}

impl Default for VoiceButtonConfig {
    fn default() -> Self {
        Self {
            arm_timeout_ms: 3_000,
            down_timeout_ms: 15_000,
            push_to_talk_ms: 600,
            debounce_ms: 300,
            late_setup_window_ms: 10_000,
            first_mic_timeout_ms: 2_000,
            single_speech_mode: false,
            accept_hid_voice_usage: true,
        }
    }
}
