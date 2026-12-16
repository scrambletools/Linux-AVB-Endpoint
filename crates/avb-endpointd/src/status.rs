//! What the daemon on an interface is doing, for the apps:
//! `<interface>.toml` in the runtime folder, written every two seconds
//! while it runs and removed when it stops; and the claims and lock that
//! keep one daemon on each interface.

use std::fs::{File, TryLockError};
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::Direction;
use crate::devices::{DeviceState, RemoteStream, Way};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DaemonStatus {
    pub pid: u32,
    /// The daemon's version, as "0.4.1"; none from a daemon before 0.4.1.
    /// An app writing a setting only newer daemons know checks it first:
    /// an older one reads the file without it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The settings this daemon knows that older ones don't, of
    /// [`FEATURES`]: an app writes one only where the status lists it. None
    /// from a daemon before them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// When it started on the endpoints it runs, in milliseconds since the
    /// Unix epoch.
    #[serde(default)]
    pub started: u64,
    pub interface: String,
    pub gptp: String,
    /// Another program declares MSRP or MVRP on the interface from this
    /// computer's address, which can withdraw what the endpoints need.
    #[serde(default)]
    pub foreign_mrp: bool,
    /// The file it lists its entities in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    /// This computer's clock, as gptpd runs it, when gptpd answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<ClockStatus>,
    /// What it is setting up, or misses, that the entities wait on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<Setup>,
    /// The programs sharing its MRP participant, such as plaa.
    #[serde(rename = "sharer", default, skip_serializing_if = "Vec::is_empty")]
    pub sharers: Vec<SharerStatus>,
    #[serde(rename = "endpoint", default)]
    pub endpoints: Vec<EndpointStatus>,
    /// The streams on other devices the daemon found or the file pins,
    /// in one list whether each has a device here or not, so an app's pin
    /// and hide toggles follow it.
    #[serde(rename = "device", default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceStatus>,
    /// The video talker outputs on other devices that send MJPEG, each
    /// with whether it has a camera here and how it stands; then those
    /// pinned that are not on the network.
    #[serde(rename = "camera", default, skip_serializing_if = "Vec::is_empty")]
    pub cameras: Vec<CameraStatus>,
    /// The V4L2 cameras on this computer, which a video output's `capture` can name.
    #[serde(
        rename = "local_camera",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub local_cameras: Vec<LocalCamera>,
    /// The microphones the Mic output can send, "default" first, then
    /// those PipeWire has while the daemon runs PipeWire.
    #[serde(
        rename = "local_microphone",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub local_microphones: Vec<LocalMicrophone>,
}

/// A microphone on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LocalMicrophone {
    /// What [`EndpointConfig::set_mic_sharing`](crate::config::EndpointConfig::set_mic_sharing) takes: "default", or ALSA's `pipewire:NODE=<node name>`.
    pub device: String,
    /// The name PipeWire shows; empty for "default".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub card: String,
}

/// A V4L2 camera on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LocalCamera {
    /// Its path under /dev/v4l/by-id, which stays the same across plugs and restarts.
    pub device: String,
    /// The name its driver gives.
    pub card: String,
    /// The stream formats a video output sending it offers, in hex, the first current until a controller picks another.
    pub formats: Vec<String>,
    /// How it captures, each such as "mjpeg 1280x720 at 30".
    pub modes: Vec<String>,
    /// It gives only raw pictures, so every picture it sends is coded here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub encoded_only: bool,
    /// A video output here is sending it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_use: bool,
    /// Its H.264's profile and level, such as "Constrained Baseline 4.0", once probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h264_profile: Option<String>,
    /// The `profile_idc`, constraint flags and `level_idc` its H.264's SPS says, once probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h264_profile_idc: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h264_constraints: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h264_level_idc: Option<u8>,
    /// Calls take its H.264: Constrained Baseline at level 4.0 or lower, once probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h264_call_ready: Option<bool>,
}

/// A video output sending a camera, as it goes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CaptureStatus {
    pub device: String,
    /// "off" while muted or no listener is ready, "idle" until the camera gives pictures, then "sending".
    pub state: String,
    /// How the camera captures while it does, such as "mjpeg 1280x720 at 30".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// Its pictures are coded here, not sent as the camera gives them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub encoded: bool,
    pub pictures: u64,
    /// Pictures left out: too big for the reservation, or come while the last was still going.
    pub dropped: u64,
    /// The PipeWire node of the camera showing this computer the MJPEG pictures it sends, while it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_view: Option<String>,
}

/// A video talker output on another device, as a camera here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CameraStatus {
    /// Its entity, as text: `0x` and sixteen hex digits.
    pub entity_id: String,
    /// Its STREAM_OUTPUT index.
    pub index: u16,
    /// The device's name and the stream's.
    pub name: String,
    /// It has a camera here: in "all" mode, or pinned.
    pub shown: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Its camera's PipeWire node name, while it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The MJPEG picture sizes it offers, as "1280x960".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<String>,
    /// Its current format, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    pub state: CameraState,
    /// Why it shows nothing, where it is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// How a camera stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "kebab-case")]
pub enum CameraState {
    /// No app shows it, so nothing streams.
    #[default]
    Idle,
    /// An app opened it, and the daemon is connecting it.
    Connecting,
    /// Connected to one of the default entity's camera listeners for an
    /// app.
    Connected,
    /// In use, with no camera listener free.
    NoListener,
    /// It shows nothing, as `why` says: its talker refused, is in use in
    /// another format, or the network has no room for it.
    Unavailable,
    /// Pinned, and not on the network.
    Offline,
    /// A state this reader does not know, from a newer daemon.
    #[serde(other)]
    Other,
}

/// A stream on another device: a listener input, a destination apps play
/// into, or a talker output, a source apps record from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DeviceStatus {
    /// Its entity, as text: `0x` and sixteen hex digits.
    pub entity_id: String,
    pub way: Way,
    /// Its STREAM_INPUT or STREAM_OUTPUT descriptor's index.
    pub index: u16,
    /// The device's name and the stream's, as an app shows them.
    pub name: String,
    /// It has a device here: pinned, or found in "all" mode and not
    /// hidden.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// The daemon pinned it as an app first used it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remembered: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Its device's PipeWire node name, while it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Its device's channels, and how many of them its stream's current
    /// format carries: "2 of 8" where a controller set it narrower.
    #[serde(default)]
    pub channels: u16,
    #[serde(default)]
    pub live_channels: u16,
    pub state: DeviceState,
}

impl DeviceStatus {
    /// The stream it is.
    pub fn stream(&self) -> Option<RemoteStream> {
        let entity = crate::devices::parse_entity_id(&self.entity_id).ok()?;
        Some(RemoteStream {
            entity,
            way: self.way,
            index: self.index,
        })
    }
}

impl Default for DeviceStatus {
    fn default() -> Self {
        DeviceStatus {
            entity_id: String::new(),
            way: Way::Destination,
            index: 0,
            name: String::new(),
            shown: false,
            pinned: false,
            remembered: false,
            hidden: false,
            node: None,
            channels: 0,
            live_channels: 0,
            state: DeviceState::Idle,
        }
    }
}

impl DaemonStatus {
    /// The streams the programs sharing its participant lose for a while
    /// as it stops or starts again: those of programs that cannot take
    /// them over.
    pub fn cut_off(&self) -> usize {
        self.sharers.iter().map(SharerStatus::cut_off).sum()
    }
}

/// A program sharing the daemon's MRP participant: what it declares and
/// listens to through it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SharerStatus {
    /// Its talkers' streams.
    pub talkers: usize,
    /// The streams it listens to.
    pub listening: usize,
    /// As the daemon stops, it declares them with a participant of its
    /// own at once, the bridge keeping them meanwhile; else they go until
    /// it runs its own, after a while.
    #[serde(default)]
    pub hands_over: bool,
}

impl SharerStatus {
    /// The streams it loses for a while as the daemon stops or starts
    /// again: all of them, unless it takes them over.
    pub fn cut_off(&self) -> usize {
        if self.hands_over {
            0
        } else {
            self.talkers + self.listening
        }
    }
}

/// What the daemon is setting up, or misses, that its entities wait on
/// to reach controllers or keep the network's time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "kebab-case")]
pub enum Setup {
    /// A link unit runs, which takes the link down for a moment.
    Link,
    /// The link is down.
    NoLink,
    /// gptpd is starting, and does not answer yet.
    Gptpd,
    /// No gptpd answers, and it is not installed.
    NoGptpd,
    /// gptpd will not start on the interface: another PTP daemon, such as
    /// a ptp4l run by hand, holds it.
    Refused,
    /// What a later daemon says, which this app does not know.
    #[serde(other)]
    Other,
}

impl Setup {
    /// What it keeps a stream from.
    pub fn blocks(self) -> Blocked {
        match self {
            Setup::Link => Blocked::Link,
            Setup::NoLink => Blocked::NoLink,
            Setup::Gptpd => Blocked::Gptpd,
            Setup::NoGptpd => Blocked::NoGptpd,
            Setup::Refused => Blocked::Refused,
            Setup::Other => Blocked::Other,
        }
    }
}

/// Why a stream is not sending or listening, where the daemon knows of
/// something in the way: not a stream merely waiting for a listener or
/// a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "kebab-case")]
pub enum Blocked {
    /// A link unit runs, which takes the link down for a moment.
    Link,
    /// The link is down.
    NoLink,
    /// gptpd is starting, and does not answer yet.
    Gptpd,
    /// No gptpd answers, and it is not installed.
    NoGptpd,
    /// gptpd will not start on the interface: another PTP daemon holds it.
    Refused,
    /// The interface has no PTP hardware clock: its streams' presentation
    /// times mean nothing.
    NoClock,
    /// Its own virtual audio device could not be made, as where PipeWire
    /// does not run.
    NoDevice,
    /// What a later daemon says, which this app does not know.
    #[serde(other)]
    Other,
}

/// This computer's clock as gptpd runs it on the interface.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ClockStatus {
    /// The grandmaster it follows, or this computer as grandmaster, as
    /// text, `0x` and sixteen hex digits.
    pub grandmaster: String,
    /// How far the last Sync stood from gptpd's mapping, in nanoseconds:
    /// not a servo's offset, as gptpd moves no clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    /// It runs the AVB Lite PTP profile, end to end, rather than gPTP.
    #[serde(default)]
    pub end_to_end: bool,
    /// Its port is as-capable.
    #[serde(default)]
    pub as_capable: bool,
    /// This computer is the grandmaster.
    #[serde(default)]
    pub grandmaster_is_us: bool,
    /// The priority1 gptpd gives this computer: 255 never grandmaster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority1: Option<u8>,
    /// The neighbor's rate against this computer's clock, in parts per
    /// billion off one, as gptpd measures it peer to peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neighbor_rate_ppb: Option<i64>,
}

impl ClockStatus {
    /// The grandmaster it follows.
    pub fn grandmaster(&self) -> Option<atdecc::ClockIdentity> {
        self.grandmaster.parse().ok()
    }
}

/// One of this computer's entities.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EndpointStatus {
    /// As text, `0x` and sixteen hex digits.
    pub entity_id: String,
    pub name: String,
    /// It is the default entity, this computer on the network for any
    /// app: apps find its devices by it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// Another program on this computer advertises its entity ID, such as
    /// an older plaa running its own entity: it waits, off the network,
    /// until that one departs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// The model its file names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// It shows the generic model, as its own was not found or could not
    /// be used, or it names none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generic_model: bool,
    /// What it is doing: streaming, waiting, listening, bound or unbound.
    pub state: String,
    /// Its streams, in order.
    #[serde(rename = "stream", default, skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<StreamStatus>,
}

/// The settings a daemon lists in its status's `features`: `video` and
/// `camera` on an input, `cameras` and `[[camera]]` in the file, `wake` on
/// an input, `video` with `formats` and `interval_frames` and `wake` on an
/// output (`video-output`), `dump` with `dump_limit_mb` and `dump_raw`
/// on a video input, `call` on an entity, and `capture` with `unmuted_by` and
/// `video_lag_ns` on a video output and `[[local_camera]]` (`video-capture`),
/// the capture's `self_view` camera (`video-self-view`), the Mic output
/// with `[[local_microphone]]` (`mic-sharing`), `held_off_by` on a
/// camera's video output or the Mic output (`held-off`), and the app
/// socket's own entity (`app-entity`) and network (`app-network`) asks.
pub const FEATURES: [&str; 12] = [
    "video",
    "cameras",
    "wake",
    "video-output",
    "dump",
    "call",
    "video-capture",
    "video-self-view",
    "mic-sharing",
    "held-off",
    "app-entity",
    "app-network",
];

/// One of a device's streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StreamStatus {
    pub direction: Direction,
    /// A media clock stream rather than audio.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clock: bool,
    /// A video stream rather than audio.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub video: bool,
    pub name: String,
    pub channels: u16,
    /// Where its audio comes from or goes, as the configuration says it:
    /// "virtual" for its own virtual audio device, "none" for a media
    /// clock or video stream.
    pub audio: String,
    /// What it is doing: streaming, waiting, listening, bound or unbound.
    /// A video output is "streaming" while a listener is ready for it,
    /// when its app sends.
    pub state: String,
    /// What keeps it from streaming or listening, where something does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocked>,
    /// While it streams or listens, what keeps it from its audio device,
    /// where something does: the device not opening as it started, as
    /// one without a microphone, or its stream stopping after, as the
    /// device unplugged. An output sends silence meanwhile and an input
    /// plays nowhere, until it starts again. The device's own words, to
    /// show, not to match: its direction says which device it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_error: Option<String>,
    /// For a video output, its stream as the daemon advertises it, for the
    /// app that sends its pictures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talker: Option<TalkerStatus>,
    /// For a video input with a `dump`, the file it writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump: Option<DumpStatus>,
    /// One of the computer's call streams (`call` in the file).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub call: bool,
    /// The Mic output (`mic_sharing` in the file).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mic_sharing: bool,
    /// An output sending silence (`muted` in the file).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    /// For an input playing audio, how long after its presentation time
    /// each sample plays, in nanoseconds, once its device has settled,
    /// about two seconds into its stream: the later of the daemon's own
    /// choice and `least_delay` in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playout_ns: Option<i64>,
    /// For an output sending an audio device's sound, how long its samples
    /// wait from their capture until sent, in nanoseconds, once measured,
    /// about half a second into its stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_lag_ns: Option<i64>,
    /// Of that, how much its presentation times take back toward the
    /// capture: a call's as far as its max transit time leaves room, any
    /// other's none. The rest, `capture_lag_ns` less this, the sound
    /// plays later than its presentation time says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_stamped_ns: Option<i64>,
    /// For a video output sending a camera, how it goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureStatus>,
    /// For a video output sending a camera, why the camera can't be sent, where it can't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_error: Option<String>,
    /// For a video output sending a camera, or the Mic output, the apps that turned it on, or "always".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmuted_by: Vec<String>,
    /// For a video output sending a camera, or the Mic output, the apps holding it off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_off_by: Vec<String>,
    /// For a video output sending a camera, how much later its pictures are due, in ns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_lag_ns: Option<u64>,
}

impl Default for StreamStatus {
    fn default() -> Self {
        StreamStatus {
            direction: Direction::Out,
            clock: false,
            video: false,
            name: String::new(),
            channels: 0,
            audio: String::new(),
            state: String::new(),
            blocked: None,
            audio_error: None,
            talker: None,
            dump: None,
            call: false,
            mic_sharing: false,
            muted: false,
            playout_ns: None,
            capture_lag_ns: None,
            capture_stamped_ns: None,
            capture: None,
            capture_error: None,
            unmuted_by: Vec::new(),
            held_off_by: Vec::new(),
            video_lag_ns: None,
        }
    }
}

/// A video output's stream, as the daemon advertises it and its app
/// sends it: each frame to `destination`, tagged with `vlan` and `pcp`,
/// at most `interval_frames` each interval of `class` and each at most
/// `max_frame_size` octets of AVTP, the bridges dropping any beyond;
/// presentation times `transit_ns` after each picture's capture.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TalkerStatus {
    /// As "0x" and 16 hex digits.
    pub stream_id: String,
    /// As "91:e0:f0:00:fe:00"; empty until MAAP gives one.
    pub destination: String,
    pub vlan: u16,
    pub pcp: u8,
    /// "A", 125 us intervals, or "B", 250 us.
    pub class: String,
    /// The most octets of a frame's AVTP data unit, its stream header
    /// included: 24 octets, then 4 more of H.264's timestamp, then the
    /// payload.
    pub max_frame_size: u16,
    pub interval_frames: u16,
    pub transit_ns: u32,
    /// The current stream format, as "0x" and 16 hex digits.
    pub format: String,
    /// Where it offers H.264, the picture size to send it at, as "1920x1080": a controller may set 1280x720 instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub h264_size: String,
    /// Listeners ready for the stream, here and through the bridges: the
    /// app sends while there is one.
    pub ready: u16,
    /// Whether a bridge said it can't carry the stream to a listener,
    /// such as for its bandwidth.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

/// The file a video input writes its pictures to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DumpStatus {
    pub file: String,
    pub pictures: u64,
    pub bytes: u64,
    /// Whether it reached its limit, leaving pictures out since.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
}

/// The daemon's exit statuses that are not crashes, which its unit does
/// not restart it after: the interface is held by another daemon, this
/// person's or another's or root's.
pub const EXIT_REFUSED: u8 = 69;
/// No such interface, or one no unit can be named for.
pub const EXIT_NO_INTERFACE: u8 = 68;
/// The configuration file does not parse.
pub const EXIT_BAD_CONFIG: u8 = 65;
/// The command line is not the daemon's.
pub const EXIT_USAGE: u8 = 2;

/// Where the daemon on `interface` says what it is doing.
pub fn status_path(interface: &str) -> Option<PathBuf> {
    crate::store::runtime_dir().map(|dir| dir.join(format!("{interface}.toml")))
}

/// Holds the lock only one of a person's daemons on `interface` may take,
/// for as long as it lives: `None` when another holds it. This is not the
/// configuration file's edit lock.
pub fn take_lock(interface: &str) -> io::Result<Option<File>> {
    let dir = crate::store::runtime_dir().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&dir)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{interface}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// A daemon's hold on an interface, against daemons of every person: two
/// on one port would each run MSRP and MVRP there, and the one withdrawing
/// what the other still declares takes it from the bridge, as a
/// point-to-point port's participants do not hear each other's Leave.
/// Released when the daemon ends, however it ends.
pub struct Claim {
    #[cfg(target_os = "linux")]
    _sockets: Vec<std::os::unix::net::UnixListener>,
}

/// The names a claim takes, in Linux's abstract socket names, which every
/// person shares: the daemon's, then triib-endpointd's, which held the
/// interface before the daemon was its own, so that neither starts beside
/// the other while both can be installed.
pub const CLAIM_NAMES: [&str; 2] = ["avb-endpointd", "triib-endpointd"];

#[cfg(target_os = "linux")]
fn claim_name(name: &str, interface: &str) -> io::Result<std::os::unix::net::SocketAddr> {
    use std::os::linux::net::SocketAddrExt;
    std::os::unix::net::SocketAddr::from_abstract_name(format!("{name}/{interface}"))
}

/// Claims `interface` for this daemon, under every name: `None` when a
/// daemon of this or another person, or root's, holds any of them.
pub fn claim_interface(interface: &str) -> io::Result<Option<Claim>> {
    #[cfg(target_os = "linux")]
    {
        let mut sockets = Vec::new();
        for name in CLAIM_NAMES {
            match std::os::unix::net::UnixListener::bind_addr(&claim_name(name, interface)?) {
                Ok(socket) => sockets.push(socket),
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Claim { _sockets: sockets }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        Ok(Some(Claim {}))
    }
}

/// Whether a daemon holds `interface`, this person's or another's, under
/// either name, from the socket names Linux lists, without connecting to
/// the claim, which no daemon accepts.
pub fn interface_claimed(interface: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        let names: Vec<String> = CLAIM_NAMES
            .iter()
            .map(|name| format!(" @{name}/{interface}"))
            .collect();
        std::fs::read_to_string("/proc/net/unix").is_ok_and(|sockets| {
            sockets
                .lines()
                .any(|line| names.iter().any(|name| line.ends_with(name.as_str())))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        false
    }
}

/// What the daemon on `interface` says, while it runs: its file is there
/// and its process too.
pub fn read(interface: &str) -> Option<DaemonStatus> {
    let status: DaemonStatus = crate::store::load(&status_path(interface)?).ok()?;
    running(status.pid).then_some(status)
}

/// Whether process `pid` runs: there, and not a zombie, which ended
/// with its parent yet to collect it, as the app is the parent of a
/// daemon it started until the app ends.
#[cfg(target_os = "linux")]
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        // The state follows the command's name, in parentheses that can
        // hold parentheses of its own.
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| !matches!(state, "Z" | "X"))
    })
}

#[cfg(not(target_os = "linux"))]
fn running(_pid: u32) -> bool {
    true
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The clock's table goes between the daemon's values and its entities,
    /// and names its grandmaster as it reads back; the programs sharing
    /// its participant come back too.
    #[test]
    fn the_status_carries_this_computers_clock() {
        let grandmaster = atdecc::ClockIdentity(0xe8f6_0aff_fee0_9220);
        let status = DaemonStatus {
            pid: 1,
            version: "0.4.1".into(),
            features: vec!["video".into(), "wake".into()],
            started: 0,
            interface: "enp2s0".into(),
            gptp: String::new(),
            foreign_mrp: false,
            config: None,
            clock: Some(ClockStatus {
                grandmaster: grandmaster.to_string(),
                offset: Some(-120),
                end_to_end: true,
                as_capable: true,
                grandmaster_is_us: false,
                priority1: Some(248),
                neighbor_rate_ppb: Some(9_500),
            }),
            setup: Some(Setup::Gptpd),
            sharers: vec![
                SharerStatus {
                    talkers: 1,
                    listening: 1,
                    hands_over: false,
                },
                SharerStatus {
                    talkers: 1,
                    listening: 0,
                    hands_over: true,
                },
            ],
            endpoints: vec![EndpointStatus {
                entity_id: "0xa010a3ff00a51726".into(),
                name: "Host entity 1".into(),
                default: true,
                held: true,
                model: Some("avb-endpointd".into()),
                generic_model: true,
                state: "waiting".into(),
                streams: vec![
                    StreamStatus {
                        direction: Direction::Out,
                        clock: false,
                        video: false,
                        name: "Out 1".into(),
                        channels: 8,
                        audio: "virtual".into(),
                        state: "waiting".into(),
                        blocked: Some(Blocked::NoDevice),
                        ..StreamStatus::default()
                    },
                    StreamStatus {
                        name: "Mic".into(),
                        channels: 2,
                        audio: "default".into(),
                        state: "waiting".into(),
                        mic_sharing: true,
                        muted: true,
                        unmuted_by: vec!["always".into()],
                        held_off_by: vec!["dbus:run.foon".into()],
                        ..StreamStatus::default()
                    },
                ],
            }],
            devices: vec![DeviceStatus {
                entity_id: "0x001b92fffe0123ab".into(),
                way: Way::Destination,
                index: 0,
                name: "Living room Input 1".into(),
                shown: true,
                pinned: true,
                remembered: true,
                hidden: false,
                node: Some("avb-dest-001b92fffe0123ab-in-0".into()),
                channels: 8,
                live_channels: 2,
                state: DeviceState::Connected,
            }],
            cameras: vec![CameraStatus {
                entity_id: "0x8c1f6436c1800000".into(),
                index: 2,
                name: "esp-cam Video Stream Out".into(),
                shown: true,
                sizes: vec!["1280x960".into()],
                state: CameraState::Connected,
                ..CameraStatus::default()
            }],
            local_cameras: vec![LocalCamera {
                device: "/dev/v4l/by-id/usb-Anker_PowerConf_C200-video-index0".into(),
                card: "Anker PowerConf C200".into(),
                formats: vec!["0x030200800001a05a".into(), "0x0302010000000000".into()],
                modes: vec!["mjpeg 1280x720 at 30".into(), "h264 1920x1080 at 30".into()],
                in_use: true,
                h264_profile: Some("Constrained Baseline 4.0".into()),
                h264_profile_idc: Some(66),
                h264_constraints: Some(0xc0),
                h264_level_idc: Some(40),
                h264_call_ready: Some(true),
                ..LocalCamera::default()
            }],
            local_microphones: vec![
                LocalMicrophone {
                    device: "default".into(),
                    card: String::new(),
                },
                LocalMicrophone {
                    device: "pipewire:NODE=alsa_input.usb-Anker_PowerConf_C200-02.analog-stereo"
                        .into(),
                    card: "Anker PowerConf C200 Analog Stereo".into(),
                },
            ],
        };
        let text = toml::to_string(&status).unwrap();
        let read: DaemonStatus = toml::from_str(&text).unwrap();
        assert_eq!(read, status);
        assert_eq!(
            read.devices[0].stream(),
            Some(RemoteStream::destination(
                atdecc::EntityId(0x001b_92ff_fe01_23ab),
                0
            ))
        );
        assert!(text.contains("[[device]]"), "{text}");
        // A status from before the network devices has none.
        let before: String = text
            .split("[[device]]")
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(
            toml::from_str::<DaemonStatus>(&before)
                .unwrap()
                .devices
                .is_empty()
        );
        // Only the program that cannot take its streams over loses them.
        assert_eq!(read.cut_off(), 2);
        assert_eq!(read.clock.unwrap().grandmaster(), Some(grandmaster));
        assert!(text.contains("setup = \"gptpd\""), "{text}");
        // A step a later daemon names is one this app does not know,
        // rather than no status at all, as is one an earlier daemon named.
        let later: DaemonStatus =
            toml::from_str(&text.replace("\"gptpd\"", "\"later-step\"")).unwrap();
        assert_eq!(later.setup, Some(Setup::Other));
        let earlier: DaemonStatus =
            toml::from_str(&text.replace("\"gptpd\"", "\"ptp4l\"")).unwrap();
        assert_eq!(earlier.setup, Some(Setup::Other));
        // So is a block a later daemon names.
        assert!(text.contains("blocked = \"no-device\""), "{text}");
        let later: DaemonStatus =
            toml::from_str(&text.replace("\"no-device\"", "\"later-block\"")).unwrap();
        assert_eq!(later.endpoints[0].streams[0].blocked, Some(Blocked::Other));
        // A status from before the default entity and models has neither.
        let old = text
            .lines()
            .filter(|line| {
                ["default", "held", "model", "generic_model", "blocked"]
                    .iter()
                    .all(|key| !line.starts_with(key))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let old: DaemonStatus = toml::from_str(&old).unwrap();
        let entity = &old.endpoints[0];
        assert_eq!(
            (
                &entity.model,
                entity.default,
                entity.held,
                entity.generic_model
            ),
            (&None, false, false, false)
        );
        assert_eq!(old.endpoints[0].streams[0].blocked, None);
        // A status from before gptpd lacks this computer's PTP Instance.
        let old = text
            .lines()
            .filter(|line| !line.starts_with("priority1") && !line.starts_with("neighbor_rate"))
            .collect::<Vec<_>>()
            .join("\n");
        let old: DaemonStatus = toml::from_str(&old).unwrap();
        assert_eq!(old.clock.unwrap().priority1, None);
    }

    #[test]
    fn one_daemon_claims_an_interface() {
        let interface = format!("test{}", std::process::id());
        assert!(!interface_claimed(&interface));
        let claim = claim_interface(&interface).unwrap();
        assert!(claim.is_some());
        assert!(interface_claimed(&interface));
        // A second daemon, of any person, is turned away while it is held.
        assert!(claim_interface(&interface).unwrap().is_none());
        drop(claim);
        assert!(!interface_claimed(&interface));
        assert!(claim_interface(&interface).unwrap().is_some());
    }

    /// triib-endpointd's claim alone, as an older triib holds it, keeps
    /// the daemon off the interface, and counts as held; the daemon's
    /// claim holds triib-endpointd's name too.
    #[test]
    fn the_older_name_is_claimed_too() {
        use std::os::unix::net::UnixListener;
        let interface = format!("old{}", std::process::id());
        let old =
            UnixListener::bind_addr(&claim_name("triib-endpointd", &interface).unwrap()).unwrap();
        assert!(interface_claimed(&interface));
        assert!(claim_interface(&interface).unwrap().is_none());
        drop(old);
        let claim = claim_interface(&interface).unwrap().expect("claimed");
        assert!(
            UnixListener::bind_addr(&claim_name("triib-endpointd", &interface).unwrap()).is_err()
        );
        drop(claim);
    }

    /// A person's daemons on two interfaces each take their own lock.
    #[test]
    fn each_interface_has_its_own_lock() {
        let one = format!("lockone{}", std::process::id());
        let other = format!("locktwo{}", std::process::id());
        let held = take_lock(&one).unwrap();
        assert!(held.is_some());
        assert!(take_lock(&one).unwrap().is_none());
        assert!(take_lock(&other).unwrap().is_some());
        drop(held);
        // A child another test starts holds a copy of the lock until it
        // runs its program, so the lock comes free a moment after.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut again = take_lock(&one).unwrap();
        while again.is_none() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
            again = take_lock(&one).unwrap();
        }
        assert!(again.is_some());
        drop(again);
        // The runtime folder is the person's own: the test leaves nothing
        // in it.
        let dir = crate::store::runtime_dir().unwrap_or_else(std::env::temp_dir);
        for name in [&one, &other] {
            let _ = std::fs::remove_file(dir.join(format!("{name}.lock")));
        }
    }

    /// A process that ended but was not yet collected, a zombie, runs no
    /// longer; one gone altogether neither.
    #[test]
    fn a_zombie_does_not_run() {
        assert!(running(std::process::id()));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while running(pid) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!running(pid));
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        child.wait().unwrap();
        assert!(!running(pid));
    }
}
