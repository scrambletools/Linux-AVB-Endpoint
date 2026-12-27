//! The entities to run on an interface, from `<interface>.toml` in the
//! configuration folder: each of this computer's entities there with its
//! model, its streams, their channels and where their audio comes from or
//! goes.
//!
//! One of them is the default entity, this computer on the network for
//! any app: the daemon makes it whenever it runs, from its default values
//! where the file lacks it, and no app can remove it. Any app, or a person
//! by hand, adds and removes the others. The apps and the daemon each
//! change the file with [`edit`], which holds the file's edit lock while
//! it reads, changes and writes it, so none writes over another's change.
//! Reading it takes no lock, as every write replaces the file whole.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use atdecc::descriptor::DescriptorType;
use atdecc::stream_format::StreamFormat;
use atdecc::{EntityId, StreamId};
#[cfg(feature = "daemon")]
use avb_stream::audio::{Sink, Source};
use serde::{Deserialize, Serialize};

use crate::devices::{RemoteStream, Way};
use crate::store::{self, LoadError};

/// The entities on one interface, the file's name: wired, with a PTP
/// hardware clock that gptpd stamps gPTP's messages with; and which
/// streams on other devices get a device of their own here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Whether the endpoints may fall back to AVB Lite.
    pub avb_lite: LiteChoice,
    /// Whether, in AVB Lite, a talker with more listeners than it serves
    /// unicast escalates the stream to multicast rather than refusing
    /// them: only where the media VLAN is confined (AVB Lite profile, 6).
    /// Controllers set it with SET_LITE_CONFIG.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub multicast_escalation: bool,
    /// How many listeners a talker serves a stream to unicast in AVB Lite,
    /// 5 when not given, as the profile recommends; at least 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unicast_fanout: Option<u8>,
    /// The VLAN AVB Lite's streams and CVU SRP go in, 2 when not given,
    /// as in AVB; 0 tags them with their priority only, for switches
    /// whose VLANs cannot be set up (AVB Lite profile, 7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_vlan: Option<u16>,
    /// Whether a talker whose reservation changes moves at once to another of its stream IDs.
    #[serde(skip_serializing_if = "is_true")]
    pub new_stream_id_on_change: bool,
    /// Which listener inputs on other devices get a sink here: every
    /// compatible one but those hidden, the default, or only those pinned.
    #[serde(skip_serializing_if = "Shown::is_all")]
    pub destinations: Shown,
    /// Which talker outputs on other devices get a recording device here:
    /// only those pinned, the default, or every compatible one but those
    /// hidden.
    #[serde(skip_serializing_if = "Shown::is_pinned")]
    pub sources: Shown,
    /// How many talkers the default entity keeps for destinations, 4
    /// when not given: one for each destination an app plays into at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_talkers: Option<u8>,
    /// How many listeners the default entity keeps for sources, 4 when
    /// not given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_listeners: Option<u8>,
    /// Which video talker outputs on other devices that send MJPEG get a
    /// PipeWire camera here: only those pinned, the default, or every one.
    #[serde(skip_serializing_if = "Shown::is_pinned")]
    pub cameras: Shown,
    /// How many video listeners the default entity keeps for cameras while
    /// any is shown, 2 when not given: one for each camera apps show at
    /// once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_listeners: Option<u8>,
    #[serde(rename = "endpoint")]
    pub endpoints: Vec<EndpointConfig>,
    /// Streams on other devices that get no device here in "all" mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hide: Vec<DeviceEntry>,
    /// Streams on other devices that keep their device here, whether on
    /// the network or not: pinned by a person or an app, or remembered
    /// as an app first used them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pin: Vec<DeviceEntry>,
    /// Video talker outputs on other devices that keep a camera here in
    /// "pinned" mode: pinned by a person or an app, or remembered as an
    /// app first showed them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub camera: Vec<DeviceEntry>,
    /// The file's top-level settings this version doesn't know, a newer
    /// version's: written back as they were, so an older daemon or app
    /// editing the file never drops them, as 0.3.4 dropped 0.3.5's
    /// `new_stream_id_on_change`.
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// Settings a file holds that this version doesn't know, kept as they are.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Unknown(pub toml::Table);

// So the whole file stays comparable: a NaN among settings this version
// doesn't know would only have a file read as changed once more, which
// changes nothing this version does.
impl Eq for Unknown {}

impl Default for Config {
    fn default() -> Self {
        Config {
            avb_lite: LiteChoice::default(),
            multicast_escalation: false,
            unicast_fanout: None,
            media_vlan: None,
            new_stream_id_on_change: true,
            destinations: Shown::All,
            sources: Shown::Pinned,
            destination_talkers: None,
            source_listeners: None,
            cameras: Shown::Pinned,
            camera_listeners: None,
            endpoints: Vec::new(),
            hide: Vec::new(),
            pin: Vec::new(),
            camera: Vec::new(),
            unknown: Unknown::default(),
        }
    }
}

/// Which streams on other devices one way gets a device of its own here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shown {
    /// Every compatible one found, but those hidden; and those pinned.
    All,
    /// Only those pinned.
    Pinned,
}

impl Shown {
    fn is_all(&self) -> bool {
        *self == Shown::All
    }

    fn is_pinned(&self) -> bool {
        *self == Shown::Pinned
    }
}

/// The talkers or listeners a pool keeps when the file gives no number.
pub const POOL_SIZE: u8 = 4;

/// The video listeners the default entity keeps for cameras, unless the
/// file says.
pub const CAMERA_POOL_SIZE: u8 = 2;

/// A stream on another device as the file lists it, to pin or to hide:
/// its entity, `input` for a destination or `output` for a source, and
/// its name, for a person reading the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    #[serde(with = "crate::devices::entity_id_text")]
    pub entity: EntityId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u16>,
    /// The device's name and the stream's, as the daemon last read them.
    /// Only for reading: no node name uses it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Its device's channels, as the daemon last found the stream, so
    /// that a pinned one off the network keeps its device as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// Pinned by the daemon as an app first played into or recorded from
    /// it, rather than by a person or an app.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remembered: bool,
}

impl DeviceEntry {
    pub fn new(stream: RemoteStream, name: impl Into<String>) -> Self {
        let (input, output) = match stream.way {
            Way::Destination => (Some(stream.index), None),
            Way::Source => (None, Some(stream.index)),
        };
        DeviceEntry {
            entity: stream.entity,
            input,
            output,
            name: name.into(),
            channels: None,
            remembered: false,
        }
    }

    /// The stream it names: `None` where it names both an input and an
    /// output, or neither.
    pub fn stream(&self) -> Option<RemoteStream> {
        match (self.input, self.output) {
            (Some(input), None) => Some(RemoteStream::destination(self.entity, input)),
            (None, Some(output)) => Some(RemoteStream::source(self.entity, output)),
            _ => None,
        }
    }
}

/// When the endpoints run AVB Lite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiteChoice {
    /// When nothing on the interface answers as an AVB bridge would
    /// (AVB Lite profile, 2.2).
    #[default]
    Auto,
    /// Never.
    Off,
    /// Always, as an operator may set it.
    On,
}

/// The SR class a talker starts its stream in, its formats then leading
/// with that class's own; the format a controller picks decides it after.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SrClass {
    /// 8000 frames a second's reservation on priority 3, 2 ms.
    #[default]
    A,
    /// 4000 a second's reservation on priority 2, 12 ms, as a stream to a
    /// Wi-Fi station must be (AVB Wireless profile, 4).
    B,
}

impl SrClass {
    fn is_a(&self) -> bool {
        *self == SrClass::A
    }
}

/// Which way an entity's stream goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Out,
    In,
}

/// From an app's raw picture's capture to its first frame going to the MAC at least, as avb-media sends it: an app's raw VIDEO_CLUSTER states the larger of this and the output's `video_lag_ns`.
pub const RAW_VIDEO_DELAY_NS: u64 = 40_000_000;

/// One of an entity's streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub direction: Direction,
    /// A media clock stream, CRF, rather than audio: it has no channels
    /// and no audio.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clock: bool,
    /// A stream of compressed video, H.264 or MJPEG, rather than audio: it
    /// has no channels and no audio, and is never a clock source. For an
    /// input, the daemon reserves its stream and counts its frames; an
    /// app such as plaa takes the pictures off the port itself. For an
    /// output, the daemon advertises its stream and the status says how
    /// it is reserved; an app such as plaa sends the pictures itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub video: bool,
    /// For a video input, a PipeWire camera apps show as a webcam's while
    /// the input listens to MJPEG, each JPEG passed on as it came. Off by
    /// default; none for H.264, which apps' cameras don't take.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub camera: bool,
    /// For an input, the entity's clock source: its talkers follow the
    /// clock the input's stream carries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clock_source: bool,
    /// Its name, "Out 1", "In 1", "Media Clock Out 1" and on when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// The name a controller gave it, which its descriptor states over `name`; its audio device keeps `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default = "eight")]
    pub channels: u16,
    /// Where its audio comes from or goes: "virtual", its own virtual
    /// audio device, when left out; "ring", an app's through its ring;
    /// "silence" or "tone" for an output, or "tones", a tone of its own on
    /// each channel; "discard" for an input, or "analyze", checked against
    /// the tones it carries; "default"; or a device's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// The device channel its first channel comes from or goes to, where
    /// its audio is a device.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub first_channel: u16,
    /// The stream format a controller last chose, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// The max transit time a controller set for an output, in
    /// nanoseconds; its class's default when left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transit: Option<u32>,
    /// For an input, the talker's stream output it is bound to, as
    /// `bound` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<String>,
    /// For an input, `bound` again and the ID its stream had, as `"0x...:0 0x..."`; it counts only while it names what `bound` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_stream: Option<String>,
    /// For an output, the last octet of its stream ID, which the daemon keeps as streams come and go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_number: Option<u8>,
    /// For an input, the stream channel each of its audio's channels
    /// plays, as controllers mapped them: a number from 1 for each audio
    /// channel in turn, or - for silence, such as "1 2 2 -"; one to one
    /// when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mappings: Option<String>,
    /// The SR class an output starts in, `"A"` when left out; the format
    /// a controller picks decides it after.
    #[serde(default, skip_serializing_if = "SrClass::is_a")]
    pub class: SrClass,
    /// For a stream whose audio is "ring", the frames its ring holds, a
    /// power of two from 4096 to 262144; 16384 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_frames: Option<u32>,
    /// For an input, the app to wake as it starts listening, bound by any
    /// controller and its talker advertising; for a video output, as a
    /// listener first gets ready for its stream, which its app then
    /// sends: `"dbus:<name>"`, an app owning that D-Bus name, asked for
    /// its "avb-connected" action, or `"unit:<name>.service"`, a user unit
    /// started. None when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    /// For a video output, the stream formats it offers, in hex, the
    /// first current until a controller picks another: those its app can
    /// send, H.264 or MJPEG of a size in multiples of eight up to 2040.
    /// MJPEG at 1280x720 alone when left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<String>,
    /// For a video output, the frames each class B interval its stream
    /// reserves, 1 to 4, each the most an Ethernet frame carries; 1 when
    /// left out, about 49 Mbit/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_frames: Option<u8>,
    /// For a video input, a folder the pictures it takes are written to
    /// as they come: a clip of them each time it starts listening, each
    /// picture at the time it shows, H.264 in an `.mp4` from its first
    /// key picture, MJPEG in an `.mkv`; and a `.csv` beside it of when
    /// each came. Off when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump: Option<String>,
    /// For a video input with a `dump`, the pictures as they came as well,
    /// beside the clip: H.264 as an Annex B `.h264`, MJPEG as the JPEGs
    /// one after another in a `.mjpeg`. Off when left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dump_raw: bool,
    /// For a video input with a `dump`, the most each dump's files of
    /// pictures take together, in megabytes; pictures past it are left
    /// out. 512 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_limit_mb: Option<u32>,
    /// One of the computer's call streams, "Call" out and in, which
    /// [`EndpointConfig::set_call`] adds and takes away, so it is found
    /// whatever its name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub call: bool,
    /// The Mic output, sending a microphone while an app turns it on,
    /// which [`EndpointConfig::set_mic_sharing`] adds and takes away, so
    /// it is found whatever its name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mic_sharing: bool,
    /// For an output, silence in its stream while on, the stream going on
    /// bound and reserved as it was; a change takes effect in place. Off
    /// when left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    /// For an input, the least time after its presentation time each
    /// sample plays, in nanoseconds, later than the daemon would choose
    /// itself where that is sooner, as for an app keeping a call's sound
    /// with its pictures; a change takes effect in place. The daemon's
    /// own choice when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub least_delay: Option<u64>,
    /// For a video output, the V4L2 camera the daemon sends; its app sends where none is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    /// For a video output sending a camera, or the Mic output, the apps that turned it on, or "always".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmuted_by: Vec<String>,
    /// For a video output sending a camera, or the Mic output, the apps holding it off, which mutes it whatever `unmuted_by` says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_off_by: Vec<String>,
    /// For a video output, from a picture's capture to its going to the MAC, in ns, which its VIDEO_CLUSTERs state: its camera's pictures are due this much later, and an app's as the app stamps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_lag_ns: Option<u64>,
    /// Its settings this version doesn't know, written back as they were.
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// What [`EndpointConfig::set_video_unmuted`] keeps a camera on for when no app holds it.
pub const ALWAYS: &str = "always";

fn is_true(value: &bool) -> bool {
    *value
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

impl StreamConfig {
    /// A new stream of `direction`, with its own virtual audio device.
    pub fn new(direction: Direction) -> Self {
        StreamConfig {
            direction,
            unknown: Unknown::default(),
            clock: false,
            video: false,
            camera: false,
            clock_source: false,
            name: String::new(),
            label: None,
            channels: 8,
            audio: None,
            first_channel: 0,
            format: None,
            transit: None,
            bound: None,
            bound_stream: None,
            stream_number: None,
            mappings: None,
            class: SrClass::A,
            ring_frames: None,
            wake: None,
            formats: Vec::new(),
            interval_frames: None,
            dump: None,
            dump_raw: false,
            dump_limit_mb: None,
            call: false,
            mic_sharing: false,
            muted: false,
            least_delay: None,
            capture: None,
            unmuted_by: Vec::new(),
            held_off_by: Vec::new(),
            video_lag_ns: None,
        }
    }

    /// The Mic output, "Mic", sending `device`'s microphone in two
    /// channels at 48 kHz, class A first, held as a call's is: off until
    /// an app turns it on.
    pub fn mic_stream(device: &str) -> Self {
        StreamConfig {
            name: "Mic".into(),
            channels: 2,
            audio: Some(device.into()),
            mic_sharing: true,
            muted: true,
            ..StreamConfig::new(Direction::Out)
        }
    }

    /// Turns a camera's or the Mic output on or off for app `by`, or for
    /// "always": off takes that one alone away. Whether it changed.
    fn turn_on(&mut self, by: &str, unmuted: bool) -> bool {
        let before = (self.muted, self.unmuted_by.clone());
        if unmuted && !self.unmuted_by.iter().any(|held| held == by) {
            self.unmuted_by.push(by.into());
        } else if !unmuted {
            self.unmuted_by.retain(|held| held != by);
        }
        self.muted = self.unmuted_by.is_empty() || !self.held_off_by.is_empty();
        (self.muted, &self.unmuted_by) != (before.0, &before.1)
    }

    /// Holds a camera's or the Mic output off for app `by`, or lets go.
    /// Whether it changed.
    fn hold_off(&mut self, by: &str, held: bool) -> bool {
        let before = (
            self.muted,
            self.unmuted_by.clone(),
            self.held_off_by.clone(),
        );
        // An output a file has on with no app listed stays on once let go.
        if held && !self.muted && self.unmuted_by.is_empty() {
            self.unmuted_by.push(ALWAYS.into());
        }
        if held && !self.held_off_by.iter().any(|holder| holder == by) {
            self.held_off_by.push(by.into());
        } else if !held {
            self.held_off_by.retain(|holder| holder != by);
        }
        self.muted = self.unmuted_by.is_empty() || !self.held_off_by.is_empty();
        (self.muted, &self.unmuted_by, &self.held_off_by) != (before.0, &before.1, &before.2)
    }

    /// A call stream of `direction`, "Call": two channels at 48 kHz, class
    /// B alone (its formats are class B's), from the default capture
    /// device or to the default playback device, which it holds only while
    /// its stream runs. The output starts muted, so the microphone is
    /// heard only once the app unmutes it for a call it answered.
    pub fn call_stream(direction: Direction) -> Self {
        StreamConfig {
            name: "Call".into(),
            channels: 2,
            audio: Some("default".into()),
            call: true,
            muted: direction == Direction::Out,
            ..StreamConfig::new(direction)
        }
    }

    /// Takes the settings a controller gives a stream from `kept`.
    fn keep_controller_settings(&mut self, kept: &StreamConfig) {
        self.label.clone_from(&kept.label);
        self.format.clone_from(&kept.format);
        match self.direction {
            Direction::Out => {
                self.transit = kept.transit;
                self.stream_number = kept.stream_number;
            }
            Direction::In => {
                self.clock_source = kept.clock_source;
                self.mappings.clone_from(&kept.mappings);
                self.bound.clone_from(&kept.bound);
                self.bound_stream.clone_from(&kept.bound_stream);
            }
        }
    }

    /// A new media clock stream of `direction`.
    pub fn clock(direction: Direction) -> Self {
        StreamConfig {
            clock: true,
            channels: 0,
            ..StreamConfig::new(direction)
        }
    }

    /// A new video input named `name`, taking H.264 or MJPEG.
    pub fn video_input(name: impl Into<String>) -> Self {
        StreamConfig {
            video: true,
            name: name.into(),
            channels: 0,
            ..StreamConfig::new(Direction::In)
        }
    }

    /// A new video output named `name`, offering `formats`, the first
    /// current: MJPEG at 1280x720 alone where none are given.
    pub fn video_output(name: impl Into<String>, formats: &[StreamFormat]) -> Self {
        StreamConfig {
            video: true,
            name: name.into(),
            channels: 0,
            formats: formats
                .iter()
                .map(|format| format!("{:#018x}", format.0))
                .collect(),
            ..StreamConfig::new(Direction::Out)
        }
    }

    /// Whether it carries audio: neither a media clock nor video.
    pub fn has_audio(&self) -> bool {
        !self.clock && !self.video
    }

    /// Whether it is a video output, whose pictures an app sends.
    pub fn is_video_output(&self) -> bool {
        self.video && self.direction == Direction::Out
    }

    /// The camera the daemon sends from it, where it is a video output naming one.
    pub fn capture_device(&self) -> Option<&str> {
        self.capture.as_deref().filter(|_| self.is_video_output())
    }

    /// The formats a video output's `formats` lists, as written: those
    /// that don't read as hex left out.
    pub fn offered_formats(&self) -> Vec<StreamFormat> {
        self.formats
            .iter()
            .filter_map(|text| parse_format(text))
            .collect()
    }

    /// The frames each class B interval a video output reserves, 1 to 4.
    pub fn video_interval_frames(&self) -> u16 {
        u16::from(self.interval_frames.unwrap_or(1).clamp(1, 4))
    }

    /// Where a video input writes its pictures, the most a dump's files
    /// take in bytes, and whether the pictures as they came are written
    /// too; none where it writes none.
    pub fn dump_to(&self) -> Option<(PathBuf, u64, bool)> {
        if !self.video || self.direction != Direction::In {
            return None;
        }
        let folder = self.dump.as_deref().filter(|folder| !folder.is_empty())?;
        let limit = u64::from(self.dump_limit_mb.unwrap_or(512)) * 1_000_000;
        Some((folder.into(), limit, self.dump_raw))
    }

    /// Whether it shows as a PipeWire camera while it listens.
    pub fn is_camera(&self) -> bool {
        self.video && self.camera && self.direction == Direction::In
    }

    /// Whether it takes PipeWire: a virtual audio device's, a camera's, or a camera output's self view.
    pub fn needs_pipewire(&self) -> bool {
        self.is_virtual() || self.is_camera() || self.capture_device().is_some()
    }

    /// The stream format a controller last chose.
    pub fn stream_format(&self) -> Option<StreamFormat> {
        parse_format(self.format.as_deref()?)
    }

    /// The talker and stream output it is bound to.
    pub fn bound_to(&self) -> Option<(EntityId, u16)> {
        parse_binding(self.bound.as_deref()?)
    }

    /// The ID of the stream it is bound to, as last found.
    pub fn bound_stream_id(&self) -> Option<StreamId> {
        let (binding, stream) = self.bound_stream.as_deref()?.split_once(' ')?;
        (Some(binding) == self.bound.as_deref())
            .then(|| stream.parse().ok())
            .flatten()
    }

    /// An input's mappings, as `(stream channel, audio channel)` from 0.
    pub fn mapping_pairs(&self) -> Option<Vec<(u16, u16)>> {
        let text = self.mappings.as_deref()?;
        Some(
            text.split_whitespace()
                .enumerate()
                .filter_map(|(audio, stream)| {
                    let stream: u16 = stream.parse().ok()?;
                    Some((stream.checked_sub(1)?, audio as u16))
                })
                .collect(),
        )
    }
}

/// Mappings as `mappings` keeps them, for `channels` audio channels.
pub fn mappings_text(pairs: impl IntoIterator<Item = (u16, u16)>, channels: u16) -> String {
    let mut played = vec![None; usize::from(channels)];
    for (stream, audio) in pairs {
        if let Some(slot) = played.get_mut(usize::from(audio)) {
            *slot = Some(stream);
        }
    }
    played
        .iter()
        .map(|stream| stream.map_or_else(|| "-".to_owned(), |stream| (stream + 1).to_string()))
        .collect::<Vec<_>>()
        .join(" ")
}

impl StreamConfig {
    /// One of the default entity's pool streams, the `number`th of its
    /// way counted from 1: of 32 channels, its formats taking 2, 8 and 16
    /// as well, and silent until the daemon connects it to a network
    /// device.
    pub fn pool(direction: Direction, number: usize) -> Self {
        let name = match direction {
            Direction::Out => format!("Destination {number}"),
            Direction::In => format!("Source {number}"),
        };
        StreamConfig {
            name,
            channels: 32,
            audio: Some(POOL_STREAM.into()),
            ..StreamConfig::new(direction)
        }
    }

    /// Whether it is one of the default entity's pool streams, which the
    /// daemon adds for the network devices rather than the file listing
    /// it.
    pub fn is_pool(&self) -> bool {
        !self.video && self.audio.as_deref() == Some(POOL_STREAM)
    }

    /// One of the default entity's video listeners for cameras, the
    /// `number`th counted from 1, which the daemon binds to a camera's
    /// talker while an app shows it.
    pub fn camera_pool(number: usize) -> Self {
        StreamConfig {
            name: format!("Camera {number}"),
            audio: Some(POOL_STREAM.into()),
            ..StreamConfig::video_input("")
        }
    }

    /// Whether it is one of the default entity's video listeners for
    /// cameras.
    pub fn is_camera_pool(&self) -> bool {
        self.video && self.audio.as_deref() == Some(POOL_STREAM)
    }

    /// Whether its audio is its own virtual device; never a media
    /// clock's or video's.
    pub fn is_virtual(&self) -> bool {
        self.has_audio() && self.audio.as_deref().is_none_or(|audio| audio == VIRTUAL)
    }

    /// Whether an app takes or gives its audio through its ring; never a
    /// media clock's or video's.
    pub fn is_ring(&self) -> bool {
        self.has_audio() && self.audio.as_deref() == Some(RING)
    }

    /// Whether an output sends a tone of its own on each channel.
    pub fn has_tones(&self) -> bool {
        self.has_audio() && self.audio.as_deref() == Some(TONES)
    }

    /// Whether an input's audio is checked against the tones it carries.
    pub fn is_analyzed(&self) -> bool {
        self.has_audio() && self.audio.as_deref() == Some(ANALYZE)
    }

    /// Where an output's audio comes from, but for a virtual device: a
    /// call's device as a voice, held short.
    #[cfg(feature = "daemon")]
    pub fn source(&self) -> Source {
        match source_of(self.audio.as_deref(), self.first_channel) {
            Source::Device {
                name,
                first_channel,
            } if self.call || self.mic_sharing => Source::Voice {
                name,
                first_channel,
            },
            other => other,
        }
    }

    /// Where an input's audio goes, but for a virtual device.
    #[cfg(feature = "daemon")]
    pub fn sink(&self) -> Sink {
        sink_of(self.audio.as_deref(), self.first_channel)
    }
}

/// The audio of a stream's own virtual device.
pub const VIRTUAL: &str = "virtual";
/// The audio of a stream an app takes or gives through its ring.
pub const RING: &str = "ring";
/// A pool stream's audio: silence, or a network device's while the
/// daemon connects it to one.
pub const POOL_STREAM: &str = "pool";

/// An output's tones, one on each channel, and an input's analysis.
pub const TONES: &str = "tones";
pub const ANALYZE: &str = "analyze";

/// This computer as an entity, with any number of stream outputs and
/// inputs, as hardware presents itself, each set up on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "EndpointEntry")]
pub struct EndpointConfig {
    /// Kept apart from the others' to keep its entity ID stable, from 0 to
    /// 239; its place in the list when left out. [`edit`] writes it down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<u8>,
    /// It is the default entity, written `default = true`: the one no app
    /// can remove, which the daemon makes again where it is removed by
    /// hand.
    #[serde(rename = "default", skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
    /// Its model: the vendor, model name, firmware version and logos
    /// controllers see, from `<model>.toml` in the models folder (see
    /// [`crate::model`]); a generic model when left out or not found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub name: String,
    /// The group name a controller gave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The app that owns it, as [`Config::app_entity`] made or found it:
    /// kept whatever a controller renames it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// How it takes calls between computers, where it does (see
    /// [`CallConfig`]); a change to it takes effect in place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<CallConfig>,
    /// The names controllers gave its other descriptors (see [`DescriptorName`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<DescriptorName>,
    /// Its streams, in order; one output and one input, each with its own
    /// virtual audio device, when there are none.
    #[serde(rename = "stream", skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<StreamConfig>,
    /// Its settings this version doesn't know, written back as they were.
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// How an entity takes calls between computers, written
/// `call = { name = "...", wake = "dbus:<bus name>" }`: it answers a
/// controller's Probe with `name`, whether the app is open and whether
/// it `previews` calls, and for each new call that rings asks the app
/// owning the bus name for its "avb-call" action with the call (see
/// `atdecc::call`). Off when left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallConfig {
    /// The name callers see: at most 64 octets of UTF-8, with no control
    /// characters.
    pub name: String,
    /// The app that shows calls, `"dbus:<bus name>"`, as a stream's
    /// `wake` names one; a unit can't be given the call.
    pub wake: String,
    /// Whether that app supports call preview (AV Calling §4.8), which
    /// Probe answers say; only an app that does sets it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub previews: bool,
    /// Its settings this version doesn't know, written back as they were.
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// An endpoint as files have it: an entity of any streams, or triib
/// 1.0's talker or listener of one stream, whose stream's settings are
/// the entry's own.
#[derive(Deserialize)]
struct EndpointEntry {
    #[serde(default)]
    kind: EntryKind,
    #[serde(default)]
    instance: Option<u8>,
    #[serde(default, rename = "default")]
    is_default: bool,
    #[serde(default)]
    model: Option<String>,
    name: String,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    call: Option<CallConfig>,
    #[serde(default)]
    names: Vec<DescriptorName>,
    #[serde(default = "eight")]
    channels: u16,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    sink: Option<String>,
    #[serde(default)]
    first_channel: u16,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    transit: Option<u32>,
    #[serde(default)]
    bound: Option<String>,
    #[serde(default)]
    class: SrClass,
    #[serde(rename = "stream", default)]
    streams: Vec<StreamConfig>,
    #[serde(flatten)]
    unknown: Unknown,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum EntryKind {
    Talker,
    Listener,
    #[default]
    Device,
}

impl From<EndpointEntry> for EndpointConfig {
    /// A talker or listener is an entity of its one stream, named as the
    /// entity is, with the audio, format, binding and class it had.
    fn from(entry: EndpointEntry) -> Self {
        let one = |direction, audio: Option<String>, otherwise: &str| StreamConfig {
            name: entry.name.clone(),
            channels: entry.channels,
            audio: Some(audio.unwrap_or_else(|| otherwise.into())),
            first_channel: entry.first_channel,
            format: entry.format.clone(),
            ..StreamConfig::new(direction)
        };
        let streams = match entry.kind {
            EntryKind::Talker => vec![StreamConfig {
                transit: entry.transit,
                class: entry.class,
                ..one(Direction::Out, entry.source.clone(), "silence")
            }],
            EntryKind::Listener => vec![StreamConfig {
                bound: entry.bound.clone(),
                ..one(Direction::In, entry.sink.clone(), "discard")
            }],
            EntryKind::Device => entry.streams,
        };
        EndpointConfig {
            instance: entry.instance,
            is_default: entry.is_default,
            model: entry.model,
            name: entry.name,
            group: entry.group,
            app: entry.app,
            call: entry.call,
            names: entry.names,
            streams,
            unknown: entry.unknown,
        }
    }
}

/// One of the default entity's pool streams, which the file doesn't list: which pool, and its place there counted from 0. Its STREAM_OUTPUT or STREAM_INPUT index moves as streams are added before it; this doesn't.
#[cfg(feature = "daemon")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolStream {
    pool: &'static str,
    index: u16,
}

#[cfg(feature = "daemon")]
impl PoolStream {
    /// The pool stream at `place` of an entity's `streams`, where it is one.
    pub(crate) fn at(streams: &[StreamConfig], place: usize) -> Option<Self> {
        let pool = |stream: &StreamConfig| match stream.direction {
            Direction::Out if stream.is_pool() => Some("POOL_TALKER"),
            Direction::In if stream.is_pool() => Some("POOL_LISTENER"),
            Direction::In if stream.is_camera_pool() => Some("POOL_CAMERA"),
            _ => None,
        };
        let own = pool(streams.get(place)?)?;
        let index = streams[..place]
            .iter()
            .filter(|stream| pool(stream) == Some(own))
            .count();
        Some(PoolStream {
            pool: own,
            index: u16::try_from(index).ok()?,
        })
    }
}

/// A name a controller gave one of an entity's descriptors other than the entity and its streams, kept as `names = [{ descriptor = "CLOCK_DOMAIN", index = 0, name = "House clock" }]`. The default entity's pool streams have theirs here too, as `POOL_TALKER`, `POOL_LISTENER` and `POOL_CAMERA`, by their place in the pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptorName {
    pub descriptor: String,
    pub index: u16,
    pub name: String,
}

/// The descriptors besides the entity and its streams that a controller may name, as `names` writes them.
const NAMED_DESCRIPTORS: [(&str, DescriptorType); 10] = [
    ("CONFIGURATION", DescriptorType::CONFIGURATION),
    ("AUDIO_UNIT", DescriptorType::AUDIO_UNIT),
    ("VIDEO_UNIT", DescriptorType::VIDEO_UNIT),
    ("AVB_INTERFACE", DescriptorType::AVB_INTERFACE),
    ("CLOCK_SOURCE", DescriptorType::CLOCK_SOURCE),
    ("MEMORY_OBJECT", DescriptorType::MEMORY_OBJECT),
    ("AUDIO_CLUSTER", DescriptorType::AUDIO_CLUSTER),
    ("VIDEO_CLUSTER", DescriptorType::VIDEO_CLUSTER),
    ("CONTROL", DescriptorType::CONTROL),
    ("CLOCK_DOMAIN", DescriptorType::CLOCK_DOMAIN),
];

impl DescriptorName {
    /// The name `name` of descriptor `index` of `descriptor_type`, or none for a type `names` doesn't keep.
    pub fn new(descriptor_type: DescriptorType, index: u16, name: &str) -> Option<Self> {
        let (descriptor, _) = NAMED_DESCRIPTORS
            .iter()
            .find(|(_, named)| *named == descriptor_type)?;
        Some(DescriptorName {
            descriptor: (*descriptor).into(),
            index,
            name: name.into(),
        })
    }

    /// The name `name` of the pool stream `pool`.
    #[cfg(feature = "daemon")]
    pub(crate) fn for_pool(pool: PoolStream, name: &str) -> Self {
        DescriptorName {
            descriptor: pool.pool.into(),
            index: pool.index,
            name: name.into(),
        }
    }

    /// The name kept in `names` for the pool stream `pool`.
    #[cfg(feature = "daemon")]
    pub(crate) fn of_pool(names: &[DescriptorName], pool: PoolStream) -> Option<&str> {
        names
            .iter()
            .find(|kept| kept.descriptor == pool.pool && kept.index == pool.index)
            .map(|kept| kept.name.as_str())
    }

    /// Its descriptor's type, where `names` knows it: a pool stream's has none.
    pub fn descriptor_type(&self) -> Option<DescriptorType> {
        NAMED_DESCRIPTORS
            .iter()
            .find(|(descriptor, _)| *descriptor == self.descriptor)
            .map(|(_, named)| *named)
    }
}

/// A binding as `bound` keeps it.
pub fn binding_text(talker: EntityId, output: u16) -> String {
    format!("{talker}:{output}")
}

/// A bound stream's ID as `bound_stream` keeps it.
pub fn bound_stream_text(talker: EntityId, output: u16, stream: StreamId) -> String {
    format!("{} {stream}", binding_text(talker, output))
}

fn eight() -> u16 {
    8
}

/// The most streams each way: the outputs' stream IDs take an octet.
pub const MOST_STREAMS: usize = 64;

/// The highest instance an entity takes: 240 and up are the apps'
/// controllers' and others'.
pub const MOST_INSTANCE: u8 = 239;

fn parse_binding(text: &str) -> Option<(EntityId, u16)> {
    let (talker, output) = text.rsplit_once(':')?;
    Some((talker.parse().ok()?, output.parse().ok()?))
}

fn parse_format(text: &str) -> Option<StreamFormat> {
    u64::from_str_radix(text.trim_start_matches("0x"), 16)
        .ok()
        .map(StreamFormat)
}

impl EndpointConfig {
    /// An entity named `name` with a stream each way, each with its own
    /// virtual audio device.
    pub fn new(name: impl Into<String>, instance: Option<u8>) -> Self {
        EndpointConfig {
            instance,
            is_default: false,
            model: None,
            name: name.into(),
            group: None,
            app: None,
            call: None,
            names: Vec::new(),
            unknown: Unknown::default(),
            streams: vec![
                StreamConfig::new(Direction::Out),
                StreamConfig::new(Direction::In),
            ],
        }
    }

    /// Takes controllers' settings from `kept` into its streams of the same direction and name.
    pub fn keep_controller_settings(&mut self, kept: &[StreamConfig], kept_defaults: bool) {
        if self.streams.is_empty() {
            if kept_defaults {
                self.streams = kept.to_vec();
            }
            return;
        }
        self.for_each_alike(kept, StreamConfig::keep_controller_settings);
    }

    /// Calls `each` with every one of its streams that `kept` has too, of the same direction and name.
    fn for_each_alike(
        &mut self,
        kept: &[StreamConfig],
        each: impl Fn(&mut StreamConfig, &StreamConfig),
    ) {
        for (at, stream) in kept.iter().enumerate() {
            let alike = |other: &StreamConfig| {
                other.direction == stream.direction && other.name == stream.name
            };
            let earlier = kept[..at].iter().filter(|other| alike(other)).count();
            if let Some(own) = self
                .streams
                .iter_mut()
                .filter(|own| alike(own))
                .nth(earlier)
            {
                each(own, stream);
            }
        }
    }

    /// Takes the stream numbers its outputs have in `kept`; an entity that lists no streams stays so while each has its place's own.
    pub fn keep_stream_numbers(&mut self, kept: &[StreamConfig]) {
        if self.streams.is_empty() {
            let moved = kept
                .iter()
                .filter(|stream| stream.direction == Direction::Out)
                .enumerate()
                .any(|(at, stream)| {
                    stream
                        .stream_number
                        .is_some_and(|number| usize::from(number) != at)
                });
            if moved {
                self.streams = kept.to_vec();
            }
            return;
        }
        self.for_each_alike(kept, |own, stream| own.stream_number = stream.stream_number);
    }

    /// Gives its outputs without a stream number the one they have in `held`, as where an app wrote the file from an older copy.
    pub fn fill_stream_numbers(&mut self, held: &[StreamConfig]) {
        self.for_each_alike(held, |own, stream| {
            own.stream_number = own.stream_number.or(stream.stream_number);
        });
    }

    /// Its streams as listed, a stream each way when none are, no more
    /// than the most each way.
    pub fn stream_configs(&self) -> Vec<StreamConfig> {
        let streams = match self.streams.is_empty() {
            true => EndpointConfig::new("", None).streams,
            false => self.streams.clone(),
        };
        let (mut outputs, mut inputs) = (0, 0);
        streams
            .into_iter()
            .filter(|stream| {
                let count = match stream.direction {
                    Direction::Out => &mut outputs,
                    Direction::In => &mut inputs,
                };
                *count += 1;
                *count <= MOST_STREAMS
            })
            .collect()
    }

    /// Its instance, as its entity ID takes it, when it is `place` in the
    /// list.
    pub fn instance_at(&self, place: usize) -> u8 {
        self.instance.unwrap_or(place as u8).min(MOST_INSTANCE)
    }

    /// The default entity as the daemon makes it, at `instance`: named
    /// `name`, with avb-endpointd's model, a stream each way of two
    /// channels, "Playback" for apps to play into and "Listen" for them
    /// to record from, each with its own virtual audio device.
    pub fn default_entity(name: impl Into<String>, instance: u8) -> Self {
        let stream = |direction, name: &str| StreamConfig {
            name: name.into(),
            channels: 2,
            audio: Some(VIRTUAL.into()),
            ..StreamConfig::new(direction)
        };
        EndpointConfig {
            instance: Some(instance),
            is_default: true,
            model: Some(DEFAULT_MODEL.into()),
            name: name.into(),
            group: None,
            app: None,
            call: None,
            names: Vec::new(),
            unknown: Unknown::default(),
            streams: vec![
                stream(Direction::Out, "Playback"),
                stream(Direction::In, "Listen"),
            ],
        }
    }

    /// Sets its inputs' and video outputs' wake, not pools' or call streams'; whether it changed.
    pub fn set_wake(&mut self, wake: Option<&str>) -> bool {
        let mut changed = false;
        for stream in &mut self.streams {
            let wakes = stream.direction == Direction::In || stream.is_video_output();
            if !wakes || stream.is_pool() || stream.is_camera_pool() || stream.call {
                continue;
            }
            let wanted = wake.map(str::to_owned);
            if stream.wake != wanted {
                stream.wake = wanted;
                changed = true;
            }
        }
        changed
    }

    /// Sets how the entity takes calls: `(name, wake)` as [`CallConfig`]
    /// takes them, with a call stream each way after its streams where it
    /// has none ([`StreamConfig::call_stream`]), the output muted; or
    /// none, so it takes none, and its call streams go. Whether the file
    /// changed. A change of name or wake alone takes effect in place;
    /// adding or taking away the streams changes the entity's model, its
    /// other streams keeping their places, so controllers' bindings to
    /// them carry over.
    pub fn set_call(&mut self, call: Option<(&str, &str)>) -> bool {
        let wanted = call.map(|(name, wake)| CallConfig {
            name: name.trim().to_owned(),
            wake: wake.to_owned(),
            previews: self.call.as_ref().is_some_and(|kept| kept.previews),
            unknown: self
                .call
                .as_ref()
                .map(|kept| kept.unknown.clone())
                .unwrap_or_default(),
        });
        let mut changed = self.call != wanted;
        self.call = wanted;
        if self.call.is_some() {
            for direction in [Direction::Out, Direction::In] {
                let has = self
                    .streams
                    .iter()
                    .any(|stream| stream.call && stream.direction == direction);
                if !has {
                    // An entity that lists none has a stream each way: they
                    // are written down first, keeping their places.
                    if self.streams.is_empty() {
                        self.streams = self.stream_configs();
                    }
                    self.streams.push(StreamConfig::call_stream(direction));
                    changed = true;
                }
            }
        } else {
            let before = self.streams.len();
            self.streams.retain(|stream| !stream.call);
            changed |= self.streams.len() != before;
        }
        changed
    }

    /// Sends silence on the entity's call output while `muted`, or its
    /// microphone again: in place, the stream going on bound and reserved.
    /// Whether the file changed; nothing changes where it has no call
    /// output.
    pub fn set_call_muted(&mut self, muted: bool) -> bool {
        let mut changed = false;
        for stream in &mut self.streams {
            if stream.call && stream.direction == Direction::Out && stream.muted != muted {
                stream.muted = muted;
                changed = true;
            }
        }
        changed
    }

    /// Plays the call input's sound at least `least` after its
    /// presentation times, as an app keeping it with the call's pictures
    /// asks, or at the daemon's own choice again with none: in place, the
    /// stream going on as it was. Whether the file changed; nothing changes
    /// where it has no call input.
    pub fn set_call_least_delay(&mut self, least: Option<std::time::Duration>) -> bool {
        let least = least
            .filter(|least| !least.is_zero())
            .map(|least| u64::try_from(least.as_nanos()).unwrap_or(u64::MAX));
        let mut changed = false;
        for stream in &mut self.streams {
            if stream.call && stream.direction == Direction::In && stream.least_delay != least {
                stream.least_delay = least;
                changed = true;
            }
        }
        changed
    }

    /// Has its video output send `device`'s camera, adding the output muted, or another camera keeping who has it on or off; whether it changed.
    pub fn set_video_capture(&mut self, device: Option<&str>) -> bool {
        let Some(device) = device else {
            let Some(stream) = self
                .streams
                .iter_mut()
                .find(|stream| stream.is_video_output() && stream.capture.is_some())
            else {
                return false;
            };
            stream.capture = None;
            stream.unmuted_by.clear();
            stream.held_off_by.clear();
            stream.muted = false;
            stream.video_lag_ns = None;
            return true;
        };
        if !self.streams.iter().any(StreamConfig::is_video_output) {
            self.streams.push(StreamConfig::video_output("Video", &[]));
        }
        let Some(stream) = self
            .streams
            .iter_mut()
            .find(|stream| stream.is_video_output())
        else {
            return false;
        };
        if stream.capture.as_deref() == Some(device) {
            return false;
        }
        if stream.capture.is_none() {
            stream.formats.clear();
            stream.format = None;
            stream.muted = true;
            stream.unmuted_by.clear();
            stream.held_off_by.clear();
        }
        stream.capture = Some(device.into());
        true
    }

    /// Turns its camera on or off for app `by` ("dbus:<name>"), or always
    /// with `None`; off for `None` takes "always" away, leaving each app's.
    pub fn set_video_unmuted(&mut self, by: Option<&str>, unmuted: bool) -> bool {
        self.streams
            .iter_mut()
            .find(|stream| stream.is_video_output())
            .is_some_and(|stream| stream.turn_on(by.unwrap_or(ALWAYS), unmuted))
    }

    /// Holds its camera off for app `by` ("dbus:<name>"), whatever turned
    /// it on, or lets go; whether it changed. "always" holds nothing off.
    pub fn set_video_held_off(&mut self, by: &str, held: bool) -> bool {
        by != ALWAYS
            && self
                .streams
                .iter_mut()
                .find(|stream| stream.is_video_output())
                .is_some_and(|stream| stream.hold_off(by, held))
    }

    /// Has its Mic output send `device`'s microphone, "default" or an
    /// ALSA device's name, adding it off where it has none; or, with
    /// `None`, takes it away. A new device keeps who has it on or off.
    /// Adding or taking it away changes the entity's model, its other
    /// streams keeping their places. Whether the file changed.
    pub fn set_mic_sharing(&mut self, device: Option<&str>) -> bool {
        let Some(device) = device else {
            let before = self.streams.len();
            self.streams.retain(|stream| !stream.mic_sharing);
            return self.streams.len() != before;
        };
        if let Some(stream) = self.streams.iter_mut().find(|stream| stream.mic_sharing) {
            if stream.audio.as_deref() == Some(device) {
                return false;
            }
            stream.audio = Some(device.into());
            return true;
        }
        if self.streams.is_empty() {
            self.streams = self.stream_configs();
        }
        self.streams.push(StreamConfig::mic_stream(device));
        true
    }

    /// Turns its Mic output on or off for app `by` ("dbus:<name>"), or
    /// always with `None`; off for `None` takes "always" away, leaving
    /// each app's. Whether it changed.
    pub fn set_mic_unmuted(&mut self, by: Option<&str>, unmuted: bool) -> bool {
        self.streams
            .iter_mut()
            .find(|stream| stream.mic_sharing)
            .is_some_and(|stream| stream.turn_on(by.unwrap_or(ALWAYS), unmuted))
    }

    /// Holds its Mic output off for app `by` ("dbus:<name>"), whatever
    /// turned it on, or lets go; whether it changed. "always" holds
    /// nothing off.
    pub fn set_mic_held_off(&mut self, by: &str, held: bool) -> bool {
        by != ALWAYS
            && self
                .streams
                .iter_mut()
                .find(|stream| stream.mic_sharing)
                .is_some_and(|stream| stream.hold_off(by, held))
    }

    /// Has its video output's pictures go `lag` after their capture, its camera's due that much later than captured and carried, in place.
    pub fn set_video_lag(&mut self, lag: Option<std::time::Duration>) -> bool {
        let lag = lag
            .filter(|lag| !lag.is_zero())
            .map(|lag| u64::try_from(lag.as_nanos()).unwrap_or(u64::MAX));
        let Some(stream) = self
            .streams
            .iter_mut()
            .find(|stream| stream.is_video_output())
        else {
            return false;
        };
        let changed = stream.video_lag_ns != lag;
        stream.video_lag_ns = lag;
        changed
    }

    /// Whether its video output has formats an app offered to send, and no camera.
    pub fn has_video_offer(&self) -> bool {
        self.streams.iter().any(|stream| {
            stream.is_video_output() && stream.capture.is_none() && !stream.formats.is_empty()
        })
    }

    /// Gives the entity a video input, "Video", after its streams, where it
    /// has none: whether it added one. Its other streams keep their
    /// places, so controllers' bindings to them carry over; the entity's
    /// model changes, so they read it again.
    pub fn add_video_input(&mut self) -> bool {
        let has = self
            .streams
            .iter()
            .any(|stream| stream.video && stream.direction == Direction::In);
        if !has {
            self.streams.push(StreamConfig::video_input("Video"));
        }
        !has
    }

    /// Gives the entity a video output, "Video", after its streams,
    /// offering `formats`, the first current; or, where they are already
    /// what it offers, leaves it; or with none, takes its video outputs
    /// away. A new one wakes the app its inputs wake. Whether the file
    /// changed. Its other streams keep their places, so controllers'
    /// bindings to them carry over; the entity's model changes, so they
    /// read it again.
    pub fn set_video_output(&mut self, formats: Option<&[StreamFormat]>) -> bool {
        let Some(formats) = formats else {
            let before = self.streams.len();
            self.streams.retain(|stream| !stream.is_video_output());
            return self.streams.len() != before;
        };
        let wanted = StreamConfig::video_output("Video", formats).formats;
        if let Some(stream) = self
            .streams
            .iter_mut()
            .find(|stream| stream.is_video_output())
        {
            if stream.formats == wanted {
                return false;
            }
            stream.formats = wanted;
            // The format chosen before, where it is still offered, stays.
            if stream
                .stream_format()
                .is_some_and(|chosen| !formats.contains(&chosen))
            {
                stream.format = None;
            }
            return true;
        }
        let wake = self
            .streams
            .iter()
            .filter(|stream| !stream.is_pool() && !stream.is_camera_pool())
            .find_map(|stream| stream.wake.clone());
        self.streams.push(StreamConfig {
            wake,
            ..StreamConfig::video_output("Video", formats)
        });
        true
    }
}

/// The default entity's instance, where no other entity takes it: plaa's
/// own entity's before the default took its place, so the bindings
/// controllers made to plaa's by entity ID and index carry over.
pub const DEFAULT_INSTANCE: u8 = 0x70;

/// The default entity's model, which avb-endpointd's package installs.
pub const DEFAULT_MODEL: &str = "avb-endpointd";

/// This computer's name, which the default entity takes: its host name.
pub fn computer_name() -> String {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .or_else(|_| std::env::var("COMPUTERNAME"))
                .ok()
        })
        .unwrap_or_else(|| "This computer".into())
}

/// A source as the file names it.
#[cfg(feature = "daemon")]
fn source_of(audio: Option<&str>, first_channel: u16) -> Source {
    match audio {
        None | Some("silence" | VIRTUAL | TONES | POOL_STREAM | RING) => Source::Silence,
        Some("tone") => Source::Tone {
            hertz: 1000.0,
            level: 0.1,
        },
        Some("default") => Source::Device {
            name: None,
            first_channel,
        },
        Some(name) => Source::Device {
            name: Some(name.to_owned()),
            first_channel,
        },
    }
}

/// A sink as the file names it.
#[cfg(feature = "daemon")]
fn sink_of(audio: Option<&str>, first_channel: u16) -> Sink {
    match audio {
        None | Some("discard" | VIRTUAL | ANALYZE | POOL_STREAM | RING) => Sink::Discard,
        Some("default") => Sink::Device {
            name: None,
            first_channel,
        },
        Some(name) => Sink::Device {
            name: Some(name.to_owned()),
            first_channel,
        },
    }
}

/// A stream an app asks its entity to have, a ring: its name, channels
/// and ring size follow the app at each ask, its format only as it is
/// made, so a controller's change stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppStream {
    pub out: bool,
    pub name: String,
    pub channels: u16,
    #[serde(
        default,
        with = "crate::hex::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub format: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_frames: Option<u32>,
}

impl Config {
    /// The entity the app `app` owns, made named `name` where none is
    /// its, or one named so that no app owns, the default aside, taken
    /// as its: its instance, and whether anything changed. The app's
    /// streams of each way are the entity's first, in order: those it
    /// has take the app's name, channels and ring size, and the rest are
    /// added after them, so no stream moves. `None` where no instance is
    /// free.
    pub fn app_entity(
        &mut self,
        app: &str,
        name: &str,
        streams: &[AppStream],
    ) -> Option<(u8, bool)> {
        let before = self.clone();
        let owned = |endpoint: &EndpointConfig| endpoint.app.as_deref() == Some(app);
        let unowned = |endpoint: &EndpointConfig| {
            endpoint.app.is_none() && !endpoint.is_default && endpoint.name == name
        };
        let place = match self.endpoints.iter().position(owned) {
            Some(place) => place,
            None => match self.endpoints.iter().position(unowned) {
                Some(place) => place,
                None => {
                    let instance = self.free_instance()?;
                    self.endpoints.push(EndpointConfig {
                        model: Some(DEFAULT_MODEL.into()),
                        streams: Vec::new(),
                        ..EndpointConfig::new(name, Some(instance))
                    });
                    self.endpoints.len() - 1
                }
            },
        };
        let entity = &mut self.endpoints[place];
        entity.app = Some(app.into());
        entity.instance = Some(entity.instance_at(place));
        for (out, direction) in [(true, Direction::Out), (false, Direction::In)] {
            let mut places: Vec<usize> = (0..entity.streams.len())
                .filter(|&at| entity.streams[at].direction == direction)
                .collect();
            places.reverse();
            for asked in streams.iter().filter(|stream| stream.out == out) {
                let Some(at) = places.pop() else {
                    entity.streams.push(StreamConfig {
                        name: asked.name.clone(),
                        channels: asked.channels,
                        audio: Some(RING.into()),
                        format: asked.format.map(|format| format!("{format:#018x}")),
                        ring_frames: asked.ring_frames,
                        ..StreamConfig::new(direction)
                    });
                    continue;
                };
                let kept = &mut entity.streams[at];
                kept.name.clone_from(&asked.name);
                kept.channels = asked.channels;
                kept.audio = Some(RING.into());
                kept.ring_frames = asked.ring_frames;
            }
        }
        let instance = entity.instance_at(place);
        Some((instance, *self != before))
    }

    /// Takes the entity the app `app` owns away: whether it had one.
    pub fn remove_app_entity(&mut self, app: &str) -> bool {
        let before = self.endpoints.len();
        self.endpoints
            .retain(|endpoint| endpoint.is_default || endpoint.app.as_deref() != Some(app));
        self.endpoints.len() != before
    }

    /// Writes down each entity's instance, which its place in the list
    /// gives one without, so removing an entry above it leaves its entity
    /// ID as it is.
    pub fn pin_instances(&mut self) {
        for (place, endpoint) in self.endpoints.iter_mut().enumerate() {
            endpoint.instance = Some(endpoint.instance_at(place));
        }
    }

    /// The lowest instance no entity takes, for one an app adds: `None`
    /// when all are taken.
    pub fn free_instance(&self) -> Option<u8> {
        let taken: Vec<u8> = self
            .endpoints
            .iter()
            .enumerate()
            .map(|(place, endpoint)| endpoint.instance_at(place))
            .collect();
        (0..=MOST_INSTANCE).find(|instance| !taken.contains(instance))
    }

    /// The entity with `instance`, as its entity ID takes it.
    pub fn entity(&self, instance: u8) -> Option<&EndpointConfig> {
        self.endpoints
            .iter()
            .enumerate()
            .find(|(place, endpoint)| endpoint.instance_at(*place) == instance)
            .map(|(_, endpoint)| endpoint)
    }

    /// The entity with `instance`, to change.
    pub fn entity_mut(&mut self, instance: u8) -> Option<&mut EndpointConfig> {
        self.endpoints
            .iter_mut()
            .enumerate()
            .find(|(place, endpoint)| endpoint.instance_at(*place) == instance)
            .map(|(_, endpoint)| endpoint)
    }

    /// The default entity, where the file has it.
    pub fn default_entity(&self) -> Option<&EndpointConfig> {
        self.endpoints.iter().find(|endpoint| endpoint.is_default)
    }

    /// The default entity, to change, as a controller renames it.
    pub fn default_entity_mut(&mut self) -> Option<&mut EndpointConfig> {
        self.endpoints
            .iter_mut()
            .find(|endpoint| endpoint.is_default)
    }

    /// Makes the default entity from its default values where the file
    /// has none, named what `name` gives, at [`DEFAULT_INSTANCE`] or,
    /// where another entity takes that, the lowest free instance; and
    /// keeps only the first entity marked default as the default. Whether
    /// it made one.
    pub fn ensure_default(&mut self, name: impl FnOnce() -> String) -> bool {
        self.keep_one_default();
        if self.default_entity().is_some() {
            return false;
        }
        let instance = match self.entity(DEFAULT_INSTANCE) {
            None => DEFAULT_INSTANCE,
            Some(_) => match self.free_instance() {
                Some(free) => free,
                None => return false,
            },
        };
        // The others' instances written down first, as the default goes
        // ahead of them.
        self.pin_instances();
        self.endpoints
            .insert(0, EndpointConfig::default_entity(name(), instance));
        true
    }

    /// Which streams one way gets a device here.
    pub fn shown(&self, way: Way) -> Shown {
        match way {
            Way::Destination => self.destinations,
            Way::Source => self.sources,
        }
    }

    /// Sets which streams one way gets a device here; whether that
    /// changed it.
    pub fn set_shown(&mut self, way: Way, shown: Shown) -> bool {
        let mode = match way {
            Way::Destination => &mut self.destinations,
            Way::Source => &mut self.sources,
        };
        let changed = *mode != shown;
        *mode = shown;
        changed
    }

    /// The talkers the default entity keeps for destinations.
    pub fn talker_pool(&self) -> u8 {
        self.destination_talkers.unwrap_or(POOL_SIZE)
    }

    /// The listeners the default entity keeps for sources.
    pub fn listener_pool(&self) -> u8 {
        self.source_listeners.unwrap_or(POOL_SIZE)
    }

    /// The video listeners the default entity keeps for cameras: none
    /// while no camera may show, so the entity takes no video inputs of
    /// its own for them.
    pub fn camera_pool(&self) -> u8 {
        if self.wants_cameras() {
            self.camera_listeners.unwrap_or(CAMERA_POOL_SIZE)
        } else {
            0
        }
    }

    /// Whether any video talker on another device may get a camera here.
    pub fn wants_cameras(&self) -> bool {
        self.cameras == Shown::All || !self.camera.is_empty()
    }

    /// Whether video talker output `stream`, found on the network and
    /// sending MJPEG, gets a camera here: pinned, or in "all" mode.
    pub fn shows_camera(&self, stream: &RemoteStream) -> bool {
        self.cameras == Shown::All || self.is_camera_pinned(stream)
    }

    pub fn is_camera_pinned(&self, stream: &RemoteStream) -> bool {
        listed(&self.camera, stream).is_some()
    }

    /// Pins camera `stream`, named `name`, by a person or an app, or
    /// `remembered` as an app first showed it; whether the file changed.
    pub fn pin_camera(&mut self, stream: RemoteStream, name: &str, remembered: bool) -> bool {
        match self
            .camera
            .iter_mut()
            .find(|entry| entry.stream() == Some(stream))
        {
            Some(entry) => {
                let mut changed = false;
                if entry.remembered && !remembered {
                    entry.remembered = false;
                    changed = true;
                }
                if entry.name.is_empty() && !name.is_empty() {
                    entry.name = name.into();
                    changed = true;
                }
                changed
            }
            None => {
                self.camera.push(DeviceEntry {
                    remembered,
                    ..DeviceEntry::new(stream, name)
                });
                true
            }
        }
    }

    /// Whether any stream on another device may get a device here, so
    /// the daemon looks for them: in "all" mode either way, or pinned.
    pub fn wants_devices(&self) -> bool {
        self.destinations == Shown::All
            || self.sources == Shown::All
            || !self.pin.is_empty()
            || self.wants_cameras()
    }

    /// Whether `stream`, found on the network, gets a device here: pinned,
    /// or in "all" mode and not hidden. A pinned one keeps its device off
    /// the network too.
    pub fn shows(&self, stream: &RemoteStream) -> bool {
        self.is_pinned(stream) || (self.shown(stream.way) == Shown::All && !self.is_hidden(stream))
    }

    pub fn is_pinned(&self, stream: &RemoteStream) -> bool {
        listed(&self.pin, stream).is_some()
    }

    pub fn is_hidden(&self, stream: &RemoteStream) -> bool {
        listed(&self.hide, stream).is_some()
    }

    /// Pins `stream`, named `name`, so its device stays whether it is on
    /// the network or not, and shows it where it was hidden. A person's or
    /// an app's pin, not `remembered`, makes a remembered one their own.
    /// Whether that changed anything.
    pub fn pin(&mut self, stream: RemoteStream, name: &str, remembered: bool) -> bool {
        let mut changed = unlist(&mut self.hide, &stream);
        match self
            .pin
            .iter_mut()
            .find(|entry| entry.stream() == Some(stream))
        {
            Some(entry) => {
                if entry.remembered && !remembered {
                    entry.remembered = false;
                    changed = true;
                }
                if entry.name.is_empty() && !name.is_empty() {
                    entry.name = name.into();
                    changed = true;
                }
            }
            None => {
                self.pin.push(DeviceEntry {
                    remembered,
                    ..DeviceEntry::new(stream, name)
                });
                changed = true;
            }
        }
        changed
    }

    /// Unpins `stream`, remembered or not; whether it was pinned.
    pub fn unpin(&mut self, stream: &RemoteStream) -> bool {
        unlist(&mut self.pin, stream)
    }

    /// Hides `stream`, named `name`, and unpins it, so it gets no device
    /// here in either mode; whether that changed anything.
    pub fn hide(&mut self, stream: RemoteStream, name: &str) -> bool {
        let unpinned = unlist(&mut self.pin, &stream);
        if listed(&self.hide, &stream).is_some() {
            return unpinned;
        }
        self.hide.push(DeviceEntry::new(stream, name));
        true
    }

    /// Shows `stream` again where it was hidden; whether it was.
    pub fn show(&mut self, stream: &RemoteStream) -> bool {
        unlist(&mut self.hide, stream)
    }

    /// Keeps `stream`'s name and its device's channels current wherever
    /// the file lists it, as the daemon found it; whether that changed
    /// anything.
    pub fn note_stream(&mut self, stream: &RemoteStream, name: &str, channels: u16) -> bool {
        let mut changed = false;
        for entry in self.pin.iter_mut().chain(self.hide.iter_mut()) {
            if entry.stream().as_ref() != Some(stream) {
                continue;
            }
            if !name.is_empty() && entry.name != name {
                entry.name = name.into();
                changed = true;
            }
            if channels > 0 && entry.channels != Some(channels) {
                entry.channels = Some(channels);
                changed = true;
            }
        }
        changed
    }

    /// The settings of the port itself and of the default entity's pools,
    /// as against the entities and the network devices: a change to them
    /// starts the daemon again.
    pub fn port_settings(&self) -> (LiteChoice, bool, Option<u8>, Option<u16>, u8, u8) {
        (
            self.avb_lite,
            self.multicast_escalation,
            self.unicast_fanout,
            self.media_vlan,
            self.talker_pool(),
            self.listener_pool(),
        )
    }

    /// Keeps the first entity marked default as the default, the others
    /// ordinary.
    fn keep_one_default(&mut self) {
        let mut seen = false;
        for endpoint in &mut self.endpoints {
            if endpoint.is_default {
                endpoint.is_default = !seen;
                seen = true;
            }
        }
    }
}

fn listed<'a>(entries: &'a [DeviceEntry], stream: &RemoteStream) -> Option<&'a DeviceEntry> {
    entries
        .iter()
        .find(|entry| entry.stream().as_ref() == Some(stream))
}

fn unlist(entries: &mut Vec<DeviceEntry>, stream: &RemoteStream) -> bool {
    let before = entries.len();
    entries.retain(|entry| entry.stream().as_ref() != Some(stream));
    entries.len() != before
}

/// Where the entities on `interface` are listed: `<interface>.toml` in the
/// configuration folder.
pub fn path(interface: &str) -> Option<PathBuf> {
    store::config_dir().map(|dir| dir.join(format!("{interface}.toml")))
}

/// The entities listed at `path`, without the edit lock: as some write
/// left the file, whole.
pub fn load(path: &Path) -> Result<Config, LoadError> {
    store::load(path)
}

/// Changes the entities on `interface`, as [`edit_at`] does with its file.
pub fn edit<R>(interface: &str, change: impl FnOnce(&mut Config) -> R) -> io::Result<R> {
    let path = path(interface).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no configuration folder: neither XDG_CONFIG_HOME nor HOME is set",
        )
    })?;
    edit_at(&path, change)
}

/// Reads the entities at `path`, none where there is no file, lets
/// `change` change them, and writes them back where it changed anything,
/// with every entity's instance written down, all under the file's edit
/// lock, so no other app's or the daemon's change in between is lost. A
/// file that does not parse is an `InvalidData` error and stays as it is.
///
/// The default entity stays, whatever `change` does to the list, even
/// replacing it whole: an app may rename it or change its streams'
/// settings, but not remove it, nor make another the default.
pub fn edit_at<R>(path: &Path, change: impl FnOnce(&mut Config) -> R) -> io::Result<R> {
    let _lock = edit_lock(path)?;
    let before = match store::load::<Config>(path) {
        Ok(config) => config,
        Err(error) if error.is_missing() => Config::default(),
        Err(LoadError::Io(error)) => return Err(error),
        Err(LoadError::Parse(error)) => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
    };
    let mut config = before.clone();
    let default = before
        .endpoints
        .iter()
        .enumerate()
        .find(|(_, endpoint)| endpoint.is_default)
        .map(|(place, endpoint)| (place, endpoint.instance_at(place), endpoint.clone()));
    let result = change(&mut config);
    if let Some((place, instance, entity)) = default {
        config.keep_one_default();
        let ours = config.default_entity().map(|kept| kept.instance) == Some(entity.instance);
        if !ours {
            // Put back as it was: marked again where only its mark went,
            // else the entry itself, where it stood.
            for endpoint in &mut config.endpoints {
                endpoint.is_default = false;
            }
            match config.entity_mut(instance) {
                Some(kept) => kept.is_default = true,
                None => {
                    let place = place.min(config.endpoints.len());
                    config.endpoints.insert(place, entity);
                }
            }
        }
    } else {
        // Only the daemon makes the default.
        for endpoint in &mut config.endpoints {
            endpoint.is_default = false;
        }
    }
    config.pin_instances();
    if config != before {
        store::save(path, &config)?;
    }
    Ok(result)
}

/// Holds the edit lock of the file at `path`, `<file>.lock` beside it,
/// until dropped: a file of its own, as each write replaces the file
/// itself. It is not the daemon's lock, which it holds while it runs.
pub(crate) fn edit_lock(path: &Path) -> io::Result<File> {
    let mut name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
        .to_os_string();
    name.push(".lock");
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_file_name(name))?;
    file.lock()?;
    Ok(file)
}

/// triib's list of entities from before the daemon was its own, for one
/// interface, as `entities.toml` in triib's data folder held it, or
/// triib 1.0's `endpoints.toml`.
#[derive(Deserialize)]
struct TriibInterface {
    #[serde(default)]
    interface: String,
}

/// triib's entities for `interface`, from its data folder, their
/// instances written down: `None` when triib listed none there, or for
/// another interface.
pub fn triib_entities(interface: &str) -> Option<Config> {
    triib_entities_in(&store::triib_data_dir()?, interface)
}

fn triib_entities_in(dir: &Path, interface: &str) -> Option<Config> {
    let path = ["entities.toml", "endpoints.toml"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.exists())?;
    triib_entities_at(&path, interface)
}

/// triib's entities for `interface` from the file at `path`, as triib
/// kept them where a person chose another file for them: each with
/// triib's model, and its instance written down.
pub fn triib_entities_at(path: &Path, interface: &str) -> Option<Config> {
    let named: TriibInterface = store::load(path).ok()?;
    let mut config: Config = store::load(path).ok()?;
    if named.interface != interface || config.endpoints.is_empty() {
        return None;
    }
    // triib's own keys, its interface among them, are no settings of the
    // daemon's file.
    config.unknown = Unknown::default();
    config.pin_instances();
    for endpoint in &mut config.endpoints {
        endpoint.model.get_or_insert_with(|| "triib".into());
        endpoint.unknown = Unknown::default();
        if let Some(call) = &mut endpoint.call {
            call.unknown = Unknown::default();
        }
        for stream in &mut endpoint.streams {
            stream.unknown = Unknown::default();
        }
    }
    Some(config)
}

/// The entities to run from the file at `path`, as the daemon first reads
/// it, under the edit lock: with no file, triib's for `interface`; with
/// the default entity, made from its default values where there is none,
/// named `name`; each entity's instance written down; written back where
/// any of that changed it.
#[cfg(feature = "daemon")]
pub fn first_read(path: &Path, interface: &str, name: &str) -> Result<Config, LoadError> {
    let _lock = edit_lock(path).map_err(LoadError::Io)?;
    let (mut config, before) = match store::load::<Config>(path) {
        Ok(config) => (config.clone(), Some(config)),
        Err(error) if error.is_missing() => (triib_entities(interface).unwrap_or_default(), None),
        Err(error) => return Err(error),
    };
    config.ensure_default(|| name.to_owned());
    config.pin_instances();
    if before.as_ref() != Some(&config) {
        store::save(path, &config).map_err(LoadError::Io)?;
    }
    Ok(config)
}

/// Makes the default entity again from its default values, named `name`,
/// where the file at `path` lacks it, as when a person removed it by
/// hand, under the edit lock: the entities then, and whether it made it.
#[cfg(feature = "daemon")]
pub fn restore_default(path: &Path, name: &str) -> io::Result<(Config, bool)> {
    let _lock = edit_lock(path)?;
    let mut config = match store::load::<Config>(path) {
        Ok(config) => config,
        Err(error) if error.is_missing() => Config::default(),
        Err(LoadError::Io(error)) => return Err(error),
        Err(LoadError::Parse(error)) => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
    };
    let made = config.ensure_default(|| name.to_owned());
    if made {
        config.pin_instances();
        store::save(path, &config)?;
    }
    Ok((config, made))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> EndpointConfig {
        let config: Config = toml::from_str(text).expect("parses");
        config.endpoints.into_iter().next().expect("an endpoint")
    }

    /// It's on unless the file says otherwise, and a file's `false` stays through a write.
    /// A bound stream's ID counts only with the binding it was found for, and older files have none.
    #[test]
    fn a_bound_streams_id_goes_with_its_binding() {
        let (talker, stream) = (
            EntityId(0xd011_e5ff_7097_f544),
            StreamId(0xd011_e597_f544_0001),
        );
        let mut input = StreamConfig {
            bound: Some(binding_text(talker, 1)),
            ..StreamConfig::new(Direction::In)
        };
        assert_eq!(input.bound_stream_id(), None);
        input.bound_stream = Some(bound_stream_text(talker, 1, stream));
        assert_eq!(input.bound_stream_id(), Some(stream));
        let text = toml::to_string(&input).expect("writes");
        let read: StreamConfig = toml::from_str(&text).expect("reads");
        assert_eq!(read, input);
        // Bound elsewhere by hand, as the file may be.
        input.bound = Some(binding_text(talker, 0));
        assert_eq!(input.bound_stream_id(), None);
    }

    /// Outputs keep their stream numbers by name, one an app's older copy left out comes back, and an entity that lists no streams isn't written out for its default ones.
    #[test]
    fn outputs_keep_their_stream_numbers() {
        let output = |name: &str, stream_number| StreamConfig {
            name: name.into(),
            stream_number,
            ..StreamConfig::new(Direction::Out)
        };
        let mut entry = EndpointConfig::new("Studio", Some(4));
        entry.streams = vec![output("B", None), output("C", None)];
        let held = [
            output("A", Some(0)),
            output("B", Some(0x41)),
            output("C", Some(2)),
        ];
        entry.fill_stream_numbers(&held);
        assert_eq!(entry.streams[0].stream_number, Some(0x41));
        assert_eq!(entry.streams[1].stream_number, Some(2));
        entry.keep_stream_numbers(&[output("B", Some(0x81))]);
        assert_eq!(entry.streams[0].stream_number, Some(0x81));

        let mut unlisted = EndpointConfig::new("Studio", Some(4));
        unlisted.streams.clear();
        unlisted.keep_stream_numbers(&[output("A", Some(0)), output("B", Some(1))]);
        assert!(unlisted.streams.is_empty());
        unlisted.keep_stream_numbers(&[output("A", Some(0x40)), output("B", Some(1))]);
        assert_eq!(unlisted.streams.len(), 2);
    }

    #[test]
    fn a_new_stream_id_on_change_is_the_default() {
        let none: Config = toml::from_str("").expect("parses");
        assert!(none.new_stream_id_on_change);
        let text = toml::to_string(&none).expect("writes");
        assert!(!text.contains("new_stream_id_on_change"), "{text}");
        let off: Config = toml::from_str("new_stream_id_on_change = false\n").expect("parses");
        assert!(!off.new_stream_id_on_change);
        let text = toml::to_string(&off).expect("writes");
        let again: Config = toml::from_str(&text).expect("reads");
        assert!(!again.new_stream_id_on_change, "{text}");
    }

    /// Keeping a binding leaves what an app changed in the file since the daemon read it.
    #[test]
    fn a_kept_binding_leaves_an_apps_changes() {
        let unnamed = StreamConfig::new(Direction::In);
        let video = StreamConfig::video_input("Video");
        let mut delayed = StreamConfig::call_stream(Direction::In);
        delayed.least_delay = Some(54_667_000);
        let read = vec![
            StreamConfig::call_stream(Direction::Out),
            delayed,
            unnamed.clone(),
            unnamed.clone(),
            video.clone(),
        ];
        let mut kept = read.clone();
        kept[0].format = Some("0x0205021800806000".into());
        kept[3].bound = Some("0xd011e5ff7097f544:1".into());
        kept[4].bound = Some("0xd011e5ff7097f544:0".into());
        let mut unmuted = StreamConfig::call_stream(Direction::Out);
        unmuted.muted = false;
        let mut fewer = unnamed.clone();
        fewer.channels = 4;
        let added = StreamConfig {
            name: "Share".into(),
            ..StreamConfig::new(Direction::Out)
        };
        let mut file = EndpointConfig::new("Desk", Some(0));
        file.streams = vec![
            added.clone(),
            unmuted,
            StreamConfig::call_stream(Direction::In),
            fewer,
            unnamed,
            video,
        ];
        file.keep_controller_settings(&kept, false);
        assert_eq!(file.streams[0], added);
        assert!(!file.streams[1].muted);
        assert_eq!(file.streams[1].format, kept[0].format);
        assert_eq!(file.streams[2].least_delay, None);
        assert_eq!(
            (file.streams[3].channels, &file.streams[3].bound),
            (4, &None)
        );
        assert_eq!(file.streams[4].bound, kept[3].bound);
        assert_eq!(file.streams[5].bound, kept[4].bound);
        let mut defaults = EndpointConfig::new("Desk", Some(0));
        defaults.streams.clear();
        defaults.keep_controller_settings(&kept, false);
        assert!(defaults.streams.is_empty());
        defaults.keep_controller_settings(&kept, true);
        assert_eq!(defaults.streams, kept);
    }

    /// A camera is set once, starts muted, and stays on while any app holds it.
    #[test]
    fn a_camera_is_on_while_an_app_holds_it() {
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        let offer = [StreamFormat(0x0302_0100_0000_0000)];
        assert!(entity.set_video_output(Some(&offer)));
        assert!(entity.has_video_offer());
        let camera = "/dev/v4l/by-id/usb-Anker_PowerConf_C200-video-index0";
        assert!(entity.set_video_capture(Some(camera)));
        assert!(!entity.has_video_offer());
        let video = |entity: &EndpointConfig| -> StreamConfig {
            entity
                .streams
                .iter()
                .find(|stream| stream.is_video_output())
                .cloned()
                .expect("a video output")
        };
        let output = video(&entity);
        assert_eq!(output.capture_device(), Some(camera));
        assert!(output.muted && output.formats.is_empty());
        assert!(entity.set_video_unmuted(Some("dbus:run.foon"), true));
        assert!(!entity.set_video_capture(Some(camera)), "set already");
        assert!(!video(&entity).muted, "setting it again keeps it on");
        assert!(entity.set_video_unmuted(Some("dbus:run.plaa"), true));
        assert!(!entity.set_video_unmuted(Some("dbus:run.plaa"), true));
        assert!(entity.set_video_unmuted(Some("dbus:run.foon"), false));
        assert!(!video(&entity).muted, "plaa still holds it");
        assert!(entity.set_video_unmuted(Some("dbus:run.plaa"), false));
        assert!(video(&entity).muted);
        assert!(entity.set_video_unmuted(None, true));
        assert_eq!(video(&entity).unmuted_by, [ALWAYS]);
        assert!(entity.set_video_unmuted(Some("dbus:run.foon"), true));
        assert!(entity.set_video_unmuted(Some("dbus:run.foon"), false));
        assert!(!video(&entity).muted, "always on");
        assert!(entity.set_video_lag(Some(std::time::Duration::from_millis(12))));
        assert!(!entity.set_video_lag(Some(std::time::Duration::from_millis(12))));
        assert_eq!(video(&entity).video_lag_ns, Some(12_000_000));
        let text = toml::to_string(&entity).expect("writes");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_video_unmuted(None, false));
        assert!(video(&entity).muted && video(&entity).unmuted_by.is_empty());
        assert!(entity.set_video_capture(None));
        assert!(!entity.set_video_capture(None));
        assert_eq!(video(&entity).capture_device(), None);
        let mut bare = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        assert!(bare.set_video_capture(Some(camera)), "adds a video output");
        assert_eq!(video(&bare).name, "Video");
    }

    /// An app holding a camera off mutes it whatever has it on; turning
    /// "always" off leaves each app's hold, and another camera keeps both,
    /// as a file's on with no app listed stays on once let go.
    #[test]
    fn a_camera_held_off_stays_off_until_let_go() {
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        let camera = "/dev/v4l/by-id/usb-Anker_PowerConf_C200-video-index0";
        assert!(entity.set_video_capture(Some(camera)));
        let video = |entity: &EndpointConfig| -> StreamConfig {
            entity
                .streams
                .iter()
                .find(|stream| stream.is_video_output())
                .cloned()
                .expect("a video output")
        };
        assert!(entity.set_video_unmuted(None, true));
        assert!(entity.set_video_unmuted(Some("dbus:run.foon"), true));
        assert!(
            !entity.set_video_held_off(ALWAYS, true),
            "always holds nothing off"
        );
        assert!(entity.set_video_held_off("dbus:run.foon", true));
        assert!(!entity.set_video_held_off("dbus:run.foon", true));
        assert!(video(&entity).muted, "held off");
        assert!(entity.set_video_unmuted(None, false));
        assert_eq!(
            video(&entity).unmuted_by,
            ["dbus:run.foon"],
            "always alone goes"
        );
        assert!(entity.set_video_capture(Some("/dev/v4l/by-id/usb-Other-video-index0")));
        let moved = video(&entity);
        assert_eq!(moved.unmuted_by, ["dbus:run.foon"]);
        assert_eq!(moved.held_off_by, ["dbus:run.foon"]);
        assert!(moved.muted);
        let text = toml::to_string(&entity).expect("writes");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_video_held_off("dbus:run.foon", false));
        assert!(!video(&entity).muted, "on again for foon");
        let mut legacy = entry(
            "[[endpoint]]\nname = \"Desk\"\n[[endpoint.stream]]\ndirection = \"out\"\n\
             video = true\nchannels = 0\ncapture = \"/dev/video0\"\n",
        );
        assert!(legacy.set_video_held_off("dbus:run.foon", true));
        assert!(video(&legacy).muted);
        assert!(legacy.set_video_held_off("dbus:run.foon", false));
        assert!(!video(&legacy).muted, "on as the file had it");
        assert!(entity.set_video_capture(None));
        assert!(video(&entity).held_off_by.is_empty());
    }

    /// The Mic output is added off, turned on and held off as a camera
    /// is, sends its microphone as a voice, keeps both on another
    /// microphone, and goes.
    #[cfg(feature = "daemon")]
    #[test]
    fn the_mic_output_is_off_until_an_app_turns_it_on() {
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        let before = entity.stream_configs().len();
        assert!(!entity.set_mic_unmuted(None, true), "no Mic output yet");
        assert!(entity.set_mic_sharing(Some("default")));
        assert!(!entity.set_mic_sharing(Some("default")));
        let mic = |entity: &EndpointConfig| -> StreamConfig {
            entity
                .streams
                .iter()
                .find(|stream| stream.mic_sharing)
                .cloned()
                .expect("a Mic output")
        };
        let added = mic(&entity);
        assert_eq!(added.name, "Mic");
        assert_eq!((added.channels, added.direction), (2, Direction::Out));
        assert!(added.muted && added.class == SrClass::A);
        assert_eq!(
            entity.streams.len(),
            before + 1,
            "the others written down first"
        );
        assert!(entity.set_mic_unmuted(None, true));
        assert!(!mic(&entity).muted);
        assert!(entity.set_mic_held_off("dbus:run.foon", true));
        assert!(mic(&entity).muted);
        assert!(entity.set_mic_sharing(Some("pipewire:NODE=alsa_input.usb-C200")));
        let moved = mic(&entity);
        assert_eq!(moved.held_off_by, ["dbus:run.foon"]);
        assert_eq!(moved.unmuted_by, [ALWAYS]);
        assert!(matches!(moved.source(), Source::Voice { .. }));
        assert!(entity.set_mic_held_off("dbus:run.foon", false));
        assert!(!mic(&entity).muted);
        let text = toml::to_string(&entity).expect("writes");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_mic_sharing(None));
        assert!(!entity.streams.iter().any(|stream| stream.mic_sharing));
        assert!(!entity.set_mic_sharing(None));
    }

    /// triib 1.0's talkers and listeners read as entities of their one
    /// stream, named as they are, with their audio, format, binding,
    /// transit time and class; written again as such. An entity without
    /// streams has one each way, virtual.
    #[test]
    fn talkers_and_listeners_read_as_devices() {
        let talker = entry(
            "[[endpoint]]\nkind = \"talker\"\ninstance = 3\nname = \"T\"\nsource = \"tone\"\n\
             channels = 2\nformat = \"0x0205022002006000\"\ntransit = 5000000\nclass = \"B\"\n",
        );
        assert_eq!((talker.instance, talker.name.as_str()), (Some(3), "T"));
        let [stream] = talker.streams.as_slice() else {
            panic!("{talker:?}");
        };
        assert_eq!(
            (stream.direction, stream.name.as_str(), stream.channels),
            (Direction::Out, "T", 2)
        );
        assert_eq!(stream.audio.as_deref(), Some("tone"));
        assert_eq!(
            stream.stream_format(),
            Some(StreamFormat(0x0205_0220_0200_6000))
        );
        assert_eq!(
            (stream.transit, stream.class),
            (Some(5_000_000), SrClass::B)
        );
        let listener = entry(
            "[[endpoint]]\nkind = \"listener\"\nname = \"L\"\nbound = \"0xf0a731ff00f40f14:0\"\n",
        );
        let [stream] = listener.streams.as_slice() else {
            panic!("{listener:?}");
        };
        assert_eq!(stream.direction, Direction::In);
        #[cfg(feature = "daemon")]
        assert_eq!(stream.sink(), Sink::Discard);
        assert_eq!(
            stream.bound_to(),
            Some((EntityId(0xf0a7_31ff_00f4_0f14), 0))
        );
        let text = toml::to_string(&Config {
            endpoints: vec![talker.clone()],
            ..Config::default()
        })
        .expect("writes");
        assert!(!text.contains("kind"), "{text}");
        assert_eq!(entry(&text), talker);
        let device = entry("[[endpoint]]\nname = \"D\"\n");
        let streams = device.stream_configs();
        assert_eq!(
            streams
                .iter()
                .map(|stream| stream.direction)
                .collect::<Vec<_>>(),
            [Direction::Out, Direction::In]
        );
        assert!(streams.iter().all(StreamConfig::is_virtual));
    }

    /// An entity's streams each keep their own settings.
    #[test]
    fn a_devices_streams_keep_their_own_settings() {
        let device = entry(
            "[[endpoint]]\nkind = \"device\"\nname = \"D\"\n\
             [[endpoint.stream]]\ndirection = \"out\"\nchannels = 2\nname = \"Mix\"\n\
             [[endpoint.stream]]\ndirection = \"in\"\naudio = \"default\"\nfirst_channel = 4\n\
             format = \"0x0205022002006000\"\nbound = \"0xf0a731ff00f40f14:0\"\n",
        );
        let streams = device.stream_configs();
        assert_eq!((streams[0].channels, streams[0].name.as_str()), (2, "Mix"));
        assert!(streams[0].is_virtual());
        assert_eq!(
            streams[1].stream_format(),
            Some(StreamFormat(0x0205_0220_0200_6000))
        );
        assert_eq!(
            streams[1].bound_to(),
            Some((EntityId(0xf0a7_31ff_00f4_0f14), 0))
        );
        #[cfg(feature = "daemon")]
        assert_eq!(
            streams[1].sink(),
            Sink::Device {
                name: None,
                first_channel: 4
            }
        );
        let text = toml::to_string(&Config {
            endpoints: vec![device.clone()],
            ..Config::default()
        })
        .expect("writes");
        assert_eq!(entry(&text), device);
    }

    /// Test tones and analysis are neither virtual nor a device, and send
    /// silence or play nowhere where their threads can't start.
    #[test]
    fn tones_and_analysis_are_their_own() {
        let device = entry(
            "[[endpoint]]\nkind = \"device\"\nname = \"Test\"\n\
             [[endpoint.stream]]\ndirection = \"out\"\naudio = \"tones\"\n\
             [[endpoint.stream]]\ndirection = \"in\"\naudio = \"analyze\"\n",
        );
        let streams = device.stream_configs();
        assert!(streams[0].has_tones() && !streams[0].is_virtual());
        assert!(streams[1].is_analyzed() && !streams[1].is_virtual());
        #[cfg(feature = "daemon")]
        {
            assert_eq!(streams[0].source(), Source::Silence);
            assert_eq!(streams[1].sink(), Sink::Discard);
        }
        assert!(!streams[1].has_tones() && !streams[0].is_analyzed());
    }

    /// Cameras are off unless the file shows them: in "pinned" mode only
    /// those pinned, and the default entity keeps camera listeners only
    /// while any may show. Pinning keeps the name, and writing the file
    /// keeps the settings.
    #[test]
    fn cameras_show_as_the_file_says() {
        let esp_cam = RemoteStream::source(EntityId(0x8c1f_6436_c180_0000), 2);
        let mut config = Config::default();
        assert!(!config.wants_cameras() && !config.shows_camera(&esp_cam));
        assert_eq!(config.camera_pool(), 0);
        assert!(config.pin_camera(esp_cam, "esp-cam Video Stream Out", true));
        assert!(!config.pin_camera(esp_cam, "", true), "pinned already");
        assert!(config.shows_camera(&esp_cam) && config.wants_devices());
        assert_eq!(config.camera_pool(), CAMERA_POOL_SIZE);
        let other = RemoteStream::source(EntityId(0x8c1f_6436_c190_0000), 2);
        assert!(!config.shows_camera(&other));

        let mut all: Config =
            toml::from_str("cameras = \"all\"\ncamera_listeners = 3\n").expect("parses");
        assert!(all.shows_camera(&other) && all.wants_cameras());
        assert_eq!(all.camera_pool(), 3);
        all.pin_camera(esp_cam, "esp-cam Video Stream Out", true);
        let text = toml::to_string(&all).expect("writes");
        let again: Config = toml::from_str(&text).expect("reads");
        assert_eq!(again, all, "{text}");
        assert!(text.contains("[[camera]]"), "{text}");
    }

    /// An app's switch sets what its entity's inputs wake, never an output's or a call stream's.
    #[test]
    fn inputs_wake_what_the_file_names() {
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        entity.add_video_input();
        entity.set_call(Some(("Desktop", "dbus:run.plaa")));
        assert!(entity.set_wake(Some("dbus:run.plaa")));
        assert!(!entity.set_wake(Some("dbus:run.plaa")), "already so");
        let wakes: Vec<(&str, Option<&str>)> = entity
            .streams
            .iter()
            .map(|stream| (stream.name.as_str(), stream.wake.as_deref()))
            .collect();
        assert_eq!(
            wakes,
            [
                ("Playback", None),
                ("Listen", Some("dbus:run.plaa")),
                ("Video", Some("dbus:run.plaa")),
                ("Call", None),
                ("Call", None)
            ]
        );
        let text = toml::to_string(&entity).expect("writes");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_wake(None));
        assert!(entity.streams.iter().all(|stream| stream.wake.is_none()));
    }

    /// `previews` is read where an app wrote it, false where it didn't, written only when true, and kept as the name or wake change.
    #[test]
    fn previews_come_from_the_file_and_stay_through_set_call() {
        let older: CallConfig =
            toml::from_str("name = \"Desk\"\nwake = \"dbus:run.foon\"").expect("reads");
        assert!(!older.previews);
        assert!(
            !toml::to_string(&older)
                .expect("writes")
                .contains("previews")
        );
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        entity.set_call(Some(("Desk", "dbus:run.foon")));
        entity.call.as_mut().expect("takes calls").previews = true;
        let text = toml::to_string(&entity).expect("writes");
        assert!(text.contains("previews = true"), "{text}");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity);
        assert!(entity.set_call(Some(("Studio", "dbus:run.foon"))));
        assert!(entity.call.as_ref().is_some_and(|call| call.previews));
    }

    /// An entity takes calls as `call` says, written and read again the
    /// same; setting the same again changes nothing.
    #[test]
    fn an_entity_takes_calls_as_the_file_says() {
        let mut entity = EndpointConfig::default_entity("Desktop", DEFAULT_INSTANCE);
        assert!(entity.call.is_none());
        assert!(entity.set_call(Some((" Studio desk ", "dbus:run.plaa"))));
        assert!(
            !entity.set_call(Some(("Studio desk", "dbus:run.plaa"))),
            "already so"
        );
        assert_eq!(
            entity.call,
            Some(CallConfig {
                name: "Studio desk".into(),
                wake: "dbus:run.plaa".into(),
                previews: false,
                unknown: Unknown::default(),
            })
        );
        // A call stream each way, after Playback and Listen.
        let streams: Vec<(&str, Direction, bool, Option<&str>)> = entity
            .streams
            .iter()
            .map(|stream| {
                let audio = stream.audio.as_deref();
                (stream.name.as_str(), stream.direction, stream.call, audio)
            })
            .collect();
        assert_eq!(
            streams,
            [
                ("Playback", Direction::Out, false, Some(VIRTUAL)),
                ("Listen", Direction::In, false, Some(VIRTUAL)),
                ("Call", Direction::Out, true, Some("default")),
                ("Call", Direction::In, true, Some("default")),
            ]
        );
        assert!(
            entity.streams[2..]
                .iter()
                .all(|stream| stream.channels == 2)
        );
        // The call output starts muted, in the file; muting is the call
        // output's alone.
        let muted: Vec<bool> = entity.streams.iter().map(|stream| stream.muted).collect();
        assert_eq!(muted, [false, false, true, false]);
        assert!(!entity.set_call_muted(true), "already so");
        let text = toml::to_string(&entity).expect("writes");
        assert!(text.contains("muted = true"), "{text}");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_call_muted(false));
        assert!(entity.set_call_muted(true));
        assert!(entity.set_call_muted(false));
        // A least delay is the call input's alone, in the file; none, or
        // zero, is the daemon's own choice.
        let least = Some(std::time::Duration::from_millis(38));
        assert!(entity.set_call_least_delay(least));
        assert!(!entity.set_call_least_delay(least), "already so");
        let delays: Vec<Option<u64>> = entity
            .streams
            .iter()
            .map(|stream| stream.least_delay)
            .collect();
        assert_eq!(delays, [None, None, None, Some(38_000_000)]);
        let text = toml::to_string(&entity).expect("writes");
        assert!(text.contains("least_delay = 38000000"), "{text}");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again, entity, "{text}");
        assert!(entity.set_call_least_delay(Some(std::time::Duration::ZERO)));
        assert!(
            entity
                .streams
                .iter()
                .all(|stream| stream.least_delay.is_none())
        );
        assert!(!entity.set_call_least_delay(None));
        let read = entry(
            "[[endpoint]]\nname = \"E\"\ncall = { name = \"Pi\", wake = \"dbus:run.plaa\" }\n",
        );
        assert_eq!(read.call.map(|call| call.name), Some("Pi".into()));
        // A new name keeps the streams as they are.
        assert!(entity.set_call(Some(("Desk", "dbus:run.plaa"))));
        assert_eq!(entity.streams.len(), 4);
        assert!(entity.set_call(None));
        assert!(entity.call.is_none());
        let names: Vec<&str> = entity
            .streams
            .iter()
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(names, ["Playback", "Listen"]);
        // An entity listing no streams keeps its stream each way.
        let mut bare = EndpointConfig {
            streams: Vec::new(),
            ..EndpointConfig::new("Bare", Some(3))
        };
        assert!(bare.set_call(Some(("Bare", "dbus:run.plaa"))));
        let ways: Vec<(Direction, bool)> = bare
            .streams
            .iter()
            .map(|stream| (stream.direction, stream.call))
            .collect();
        assert_eq!(
            ways,
            [
                (Direction::Out, false),
                (Direction::In, false),
                (Direction::Out, true),
                (Direction::In, true)
            ]
        );
    }

    /// A camera listener is the default entity's own video pool stream,
    /// no audio pool stream.
    #[test]
    fn camera_listeners_are_video_pools() {
        let pool = StreamConfig::camera_pool(1);
        assert_eq!(pool.name, "Camera 1");
        assert!(pool.is_camera_pool() && !pool.is_pool() && pool.video);
        assert!(!pool.is_virtual() && !pool.is_camera());
        let audio = StreamConfig::pool(Direction::In, 1);
        assert!(audio.is_pool() && !audio.is_camera_pool());
    }

    /// A video input is neither audio nor a device, ring or tones, and
    /// writing the file keeps it as it was read.
    #[test]
    fn a_video_input_is_its_own() {
        let device = entry(
            "[[endpoint]]\nkind = \"device\"\nname = \"Test\"\n\
             [[endpoint.stream]]\ndirection = \"in\"\nname = \"Video\"\nchannels = 0\nvideo = true\n",
        );
        let streams = device.stream_configs();
        assert_eq!(streams[0], StreamConfig::video_input("Video"));
        let video = &streams[0];
        assert!(!video.has_audio() && !video.is_virtual() && !video.is_ring());
        assert!(!video.has_tones() && !video.is_analyzed());
        let text = toml::to_string(&device).expect("writes");
        assert!(text.contains("video = true"), "{text}");
        let again: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(again.streams, device.streams);
    }

    /// triib's entities come over for the interface triib listed them
    /// on, with their instances written down so their entity IDs stay;
    /// none for another interface. triib 1.0's endpoints.toml counts
    /// where entities.toml is not there. triib's file stays as it is.
    #[test]
    fn triibs_entities_come_over_for_their_interface() {
        let dir = std::env::temp_dir().join(format!("avb-triib-entities-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(triib_entities_in(&dir, "enp2s0").is_none());
        let text = "interface = \"enp2s0\"\navb_lite = \"off\"\n\
                    [[endpoint]]\nname = \"A\"\n[[endpoint]]\ninstance = 7\nname = \"B\"\n\
                    [[endpoint]]\nname = \"C\"\n";
        std::fs::write(dir.join("endpoints.toml"), text).unwrap();
        let config = triib_entities_in(&dir, "enp2s0").expect("imported");
        assert_eq!(config.avb_lite, LiteChoice::Off);
        let instances: Vec<Option<u8>> = config
            .endpoints
            .iter()
            .map(|entry| entry.instance)
            .collect();
        assert_eq!(instances, [Some(0), Some(7), Some(2)]);
        assert!(triib_entities_in(&dir, "enp6s0").is_none());
        std::fs::write(
            dir.join("entities.toml"),
            "interface = \"enp6s0\"\n[[endpoint]]\nname = \"D\"\n",
        )
        .unwrap();
        assert!(triib_entities_in(&dir, "enp2s0").is_none());
        assert_eq!(
            triib_entities_in(&dir, "enp6s0")
                .expect("imported")
                .endpoints[0]
                .name,
            "D"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("endpoints.toml")).unwrap(),
            text
        );
        // Written again, the interface is the file's name, not a setting.
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("interface"), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("avb-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The default entity is marked as such, with its model, and comes
    /// back; the others are not.
    #[test]
    fn the_default_entity_comes_back() {
        let default = EndpointConfig::default_entity("desk", DEFAULT_INSTANCE);
        let by_hand = entry("[[endpoint]]\ninstance = 3\nname = \"Mine\"\n");
        let config = Config {
            endpoints: vec![default.clone(), by_hand.clone()],
            ..Config::default()
        };
        let text = toml::to_string(&config).unwrap();
        assert_eq!(text.matches("default = true").count(), 1, "{text}");
        assert!(text.find("default = true").unwrap() < text.find("name").unwrap());
        let read: Config = toml::from_str(&text).unwrap();
        assert_eq!(read, config);
        let found = read.default_entity().expect("a default");
        assert_eq!(found.instance, Some(0x70));
        assert_eq!(found.model.as_deref(), Some(DEFAULT_MODEL));
        let streams: Vec<_> = found
            .streams
            .iter()
            .map(|stream| (stream.direction, stream.name.as_str(), stream.channels))
            .collect();
        assert_eq!(
            streams,
            [
                (Direction::Out, "Playback", 2),
                (Direction::In, "Listen", 2)
            ]
        );
        assert!(found.streams.iter().all(StreamConfig::is_virtual));
        assert!(!read.endpoints[1].is_default);
        assert_eq!(
            read.entity(3).map(|entry| entry.name.as_str()),
            Some("Mine")
        );
        assert_eq!(read.free_instance(), Some(0));
        assert!(!computer_name().is_empty());
    }

    /// The default is made at 0x70 where no other takes it, else at the
    /// lowest free instance, ahead of the others, whose instances stay;
    /// where the file has one, nothing is made, and only the first marked
    /// stays the default.
    #[test]
    fn the_default_is_made_where_there_is_none() {
        let mut config = Config {
            endpoints: vec![EndpointConfig::new("A", None)],
            ..Config::default()
        };
        assert!(config.ensure_default(|| "desk".into()));
        assert_eq!(config.endpoints[0].instance, Some(DEFAULT_INSTANCE));
        assert_eq!(config.endpoints[0].name, "desk");
        assert_eq!(config.endpoints[1].instance, Some(0));
        assert!(!config.ensure_default(|| unreachable!()));
        let mut taken = Config {
            endpoints: vec![EndpointConfig::new("A", Some(DEFAULT_INSTANCE))],
            ..Config::default()
        };
        assert!(taken.ensure_default(|| "desk".into()));
        assert_eq!(taken.default_entity().unwrap().instance, Some(0));
        let mut twice = Config {
            endpoints: vec![
                EndpointConfig::default_entity("one", 0x70),
                EndpointConfig::default_entity("two", 0x71),
            ],
            ..Config::default()
        };
        assert!(!twice.ensure_default(|| unreachable!()));
        assert_eq!(twice.default_entity().unwrap().name, "one");
        assert!(!twice.endpoints[1].is_default);
    }

    /// No edit removes the default entity, whether it removes its entry,
    /// replaces the whole list, as a preset does, or takes its mark; nor
    /// makes another the default. It may rename it.
    #[test]
    fn an_edit_keeps_the_default_entity() {
        let dir = scratch("keep-default");
        let path = dir.join("enp2s0.toml");
        let start = Config {
            endpoints: vec![
                EndpointConfig::new("A", Some(0)),
                EndpointConfig::default_entity("desk", DEFAULT_INSTANCE),
            ],
            ..Config::default()
        };
        crate::store::save(&path, &start).unwrap();
        edit_at(&path, |config| {
            config.default_entity_mut().unwrap().name = "studio".into();
        })
        .unwrap();
        edit_at(&path, |config| config.endpoints.clear()).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.endpoints[0].name, "studio");
        assert!(config.endpoints[0].is_default);
        edit_at(&path, |config| {
            config.endpoints = vec![EndpointConfig::new("Preset", Some(4))];
        })
        .unwrap();
        let names: Vec<_> = load(&path)
            .unwrap()
            .endpoints
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(names, ["studio", "Preset"]);
        edit_at(&path, |config| {
            for entry in &mut config.endpoints {
                entry.is_default = !entry.is_default;
            }
        })
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.endpoints.len(), 2);
        assert_eq!(config.default_entity().unwrap().name, "studio");
        assert!(!config.endpoints[1].is_default);
        // Where there is no default, as before the daemon first ran, an
        // app can't make one.
        let fresh = dir.join("enp6s0.toml");
        edit_at(&fresh, |config| {
            config
                .endpoints
                .push(EndpointConfig::default_entity("mine", 0x70));
        })
        .unwrap();
        assert!(load(&fresh).unwrap().default_entity().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Apps and the daemon each changing their own entities at once lose
    /// none of the others' changes, as each holds the edit lock from
    /// reading the file to writing it; every instance ends up written
    /// down.
    #[test]
    fn edits_at_once_keep_each_others_changes() {
        let dir = scratch("edits");
        let path = dir.join("enp2s0.toml");
        // The file as triib wrote it before instances were written down.
        std::fs::write(&path, "[[endpoint]]\nname = \"T\"\n").unwrap();
        let editors: Vec<_> = (0..4u8)
            .map(|editor| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for count in 1..=20 {
                        edit_at(&path, |config| {
                            let instance = 100 + editor;
                            let name = format!("{editor} {count}");
                            match config.entity_mut(instance) {
                                Some(entry) => entry.name = name,
                                None => config
                                    .endpoints
                                    .push(EndpointConfig::new(name, Some(instance))),
                            }
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for editor in editors {
            editor.join().unwrap();
        }
        let config = load(&path).unwrap();
        assert_eq!(config.endpoints.len(), 5);
        for editor in 0..4u8 {
            let entry = config.entity(100 + editor).expect("kept");
            assert_eq!(entry.name, format!("{editor} 20"));
        }
        assert_eq!(config.endpoints[0].instance, Some(0));
        assert!(
            config
                .endpoints
                .iter()
                .all(|entry| entry.instance.is_some())
        );
        // An edit that changes nothing leaves the file alone.
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        edit_at(&path, |_| ()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Settings a newer version wrote, top-level values and tables alike,
    /// come back as they were after an edit by this one, before and after
    /// the entities; what this version knows reads as ever.
    #[test]
    fn an_edit_keeps_settings_it_does_not_know() {
        let dir = scratch("unknown");
        let path = dir.join("enp6s0.toml");
        std::fs::write(
            &path,
            "future_switch = true\navb_lite = \"off\"\nfuture_count = 3\n\
             [future_table]\nwhat = \"kept\"\n\
             [[endpoint]]\ninstance = 112\ndefault = true\nname = \"desk\"\n",
        )
        .unwrap();
        let read = load(&path).unwrap();
        assert_eq!(read.avb_lite, LiteChoice::Off);
        assert_eq!(read.endpoints.len(), 1);
        assert_eq!(read.unknown.0.len(), 3, "{:?}", read.unknown);
        edit_at(&path, |config| {
            config.endpoints[0].name = "renamed".into();
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let after = load(&path).unwrap();
        assert_eq!(after.endpoints[0].name, "renamed");
        assert_eq!(after.unknown, read.unknown, "{text}");
        assert_eq!(after.avb_lite, LiteChoice::Off);
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table["future_switch"], toml::Value::Boolean(true));
        assert_eq!(table["future_count"], toml::Value::Integer(3));
        assert_eq!(table["future_table"]["what"].as_str(), Some("kept"));
        // A setting this version knows, now at its default, is no
        // unknown one brought back.
        edit_at(&path, |config| config.avb_lite = LiteChoice::default()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("avb_lite = \"off\""), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entity's, a call's and a stream's settings a newer version wrote come back after an edit by this one.
    #[test]
    fn an_edit_keeps_each_entry_settings_it_does_not_know() {
        let dir = scratch("unknown-entries");
        let path = dir.join("enp5s0.toml");
        std::fs::write(
            &path,
            "[[endpoint]]\ninstance = 112\ndefault = true\nname = \"desk\"\nfuture_entity = \"kept\"\n\
             call = { name = \"Desk\", wake = \"dbus:run.plaa\", future_call = 1 }\n\
             [endpoint.future_entity_table]\nwhat = \"kept\"\n\
             [[endpoint.stream]]\ndirection = \"out\"\nvideo = true\nname = \"Video\"\nchannels = 0\n\
             future_stream = [\"kept\"]\n\
             [endpoint.stream.future_stream_table]\nwhat = \"kept\"\n\
             [[endpoint.stream]]\ndirection = \"in\"\nname = \"Listen\"\n",
        )
        .unwrap();
        let read = load(&path).unwrap();
        let entity = &read.endpoints[0];
        assert_eq!(entity.unknown.0.len(), 2, "{:?}", entity.unknown);
        assert_eq!(entity.call.as_ref().unwrap().unknown.0.len(), 1);
        assert_eq!(
            entity.streams[0].unknown.0.len(),
            2,
            "{:?}",
            entity.streams[0].unknown
        );
        assert!(entity.streams[1].unknown.0.is_empty());
        assert!(read.unknown.0.is_empty(), "{:?}", read.unknown);
        edit_at(&path, |config| {
            let entity = config.default_entity_mut().unwrap();
            entity.name = "renamed".into();
            entity.set_call(Some(("Desk 2", "dbus:run.plaa")));
            entity.streams[0].muted = true;
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let after = load(&path).unwrap();
        let kept = &after.endpoints[0];
        assert_eq!(kept.name, "renamed");
        assert_eq!(kept.call.as_ref().unwrap().name, "Desk 2");
        assert!(kept.streams[0].muted);
        assert_eq!(kept.unknown, entity.unknown, "{text}");
        assert_eq!(
            kept.call.as_ref().unwrap().unknown,
            entity.call.as_ref().unwrap().unknown,
            "{text}"
        );
        assert_eq!(kept.streams[0].unknown, entity.streams[0].unknown, "{text}");
        let table: toml::Table = toml::from_str(&text).unwrap();
        let written = &table["endpoint"][0];
        assert_eq!(written["future_entity"].as_str(), Some("kept"));
        assert_eq!(
            written["future_entity_table"]["what"].as_str(),
            Some("kept")
        );
        assert_eq!(written["call"]["future_call"].as_integer(), Some(1));
        assert_eq!(
            written["stream"][0]["future_stream"][0].as_str(),
            Some("kept")
        );
        assert_eq!(
            written["stream"][0]["future_stream_table"]["what"].as_str(),
            Some("kept")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An edit makes the file where there was none, and leaves one that
    /// doesn't parse as it is, saying so.
    #[test]
    fn an_edit_makes_the_file_and_spares_a_broken_one() {
        let dir = scratch("make");
        let path = dir.join("sub").join("enp2s0.toml");
        edit_at(&path, |config| {
            config.endpoints.push(EndpointConfig::new("New", None));
        })
        .unwrap();
        assert_eq!(load(&path).unwrap().endpoints[0].instance, Some(0));
        std::fs::write(&path, "[[endpoint]\n").unwrap();
        let error = edit_at(&path, |config| config.endpoints.clear()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[[endpoint]\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// triib's entities come over with triib's model, where its file
    /// names none.
    #[test]
    fn triibs_entities_come_over_with_triibs_model() {
        let dir = scratch("triib-model");
        std::fs::write(
            dir.join("entities.toml"),
            "interface = \"enp2s0\"\n[[endpoint]]\nname = \"A\"\n\
             [[endpoint]]\nmodel = \"other\"\nname = \"B\"\n",
        )
        .unwrap();
        let config = triib_entities_in(&dir, "enp2s0").expect("imported");
        let models: Vec<_> = config
            .endpoints
            .iter()
            .map(|entry| entry.model.as_deref())
            .collect();
        assert_eq!(models, [Some("triib"), Some("other")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The daemon's first read adds the default entity and writes down the
    /// instances a file left to the entities' places, and leaves a file
    /// that has both alone; with no file, it holds the default alone where
    /// triib listed nothing. A default removed by hand is made again from
    /// its default values.
    #[cfg(feature = "daemon")]
    #[test]
    fn the_first_read_adds_the_default_and_pins_instances() {
        let dir = scratch("first-read");
        let path = dir.join("enp2s0.toml");
        std::fs::write(
            &path,
            "[[endpoint]]\nname = \"A\"\n[[endpoint]]\ninstance = 7\nname = \"B\"\n",
        )
        .unwrap();
        let config = first_read(&path, "test-none", "desk").unwrap();
        let instances: Vec<_> = config
            .endpoints
            .iter()
            .map(|entry| (entry.instance, entry.is_default))
            .collect();
        assert_eq!(
            instances,
            [(Some(0x70), true), (Some(0), false), (Some(7), false)]
        );
        assert_eq!(load(&path).unwrap(), config);
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(first_read(&path, "test-none", "desk").unwrap(), config);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        // Renamed, then removed by hand: made again as it first was.
        edit_at(&path, |config| {
            config.default_entity_mut().unwrap().name = "studio".into();
        })
        .unwrap();
        let mut by_hand = load(&path).unwrap();
        by_hand.endpoints.retain(|entry| !entry.is_default);
        crate::store::save(&path, &by_hand).unwrap();
        let (restored, made) = restore_default(&path, "desk").unwrap();
        assert!(made);
        assert_eq!(restored, config);
        assert!(!restore_default(&path, "desk").unwrap().1);
        let fresh = dir.join("enp6s0.toml");
        let alone = first_read(&fresh, "test-none", "desk").unwrap();
        assert_eq!(alone.endpoints.len(), 1);
        assert!(alone.endpoints[0].is_default);
        std::fs::write(&path, "[[endpoint]\n").unwrap();
        assert!(matches!(
            first_read(&path, "test-none", "desk"),
            Err(LoadError::Parse(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A media clock stream says so, and an audio stream says nothing of
    /// it.
    #[test]
    fn a_media_clock_stream_is_marked() {
        let device = entry(
            "[[endpoint]]\nkind = \"device\"\nname = \"D\"\n\
             [[endpoint.stream]]\ndirection = \"out\"\nclock = true\n\
             [[endpoint.stream]]\ndirection = \"in\"\n",
        );
        let streams = device.stream_configs();
        assert!(streams[0].clock && !streams[0].is_virtual());
        assert!(!streams[1].clock && streams[1].is_virtual());
        let text = toml::to_string(&Config {
            endpoints: vec![device.clone()],
            ..Config::default()
        })
        .expect("writes");
        assert_eq!(text.matches("clock = true").count(), 1, "{text}");
        assert_eq!(entry(&text), device);
    }

    const SPEAKER: EntityId = EntityId(0x001b_92ff_fe01_23ab);

    /// With nothing set, destinations show in "all" mode and sources only
    /// pinned, and the file says neither.
    #[test]
    fn network_devices_default_to_all_destinations_and_pinned_sources() {
        let config = Config::default();
        let input = RemoteStream::destination(SPEAKER, 0);
        let output = RemoteStream::source(SPEAKER, 0);
        assert!(config.shows(&input));
        assert!(!config.shows(&output));
        assert_eq!(
            (config.talker_pool(), config.listener_pool()),
            (POOL_SIZE, POOL_SIZE)
        );
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("destinations"), "{written}");
        assert!(!written.contains("sources"), "{written}");
        // A file that says nothing of them reads the same.
        let read: Config = toml::from_str("avb_lite = \"auto\"\n").unwrap();
        assert_eq!(read, config);
    }

    /// Hiding takes a stream out of "all" mode and unpins it; pinning
    /// shows it in either mode and takes it off the hidden list; a
    /// person's pin makes a remembered one theirs.
    #[test]
    fn pins_and_hides_keep_each_other_straight() {
        let mut config = Config::default();
        let input = RemoteStream::destination(SPEAKER, 1);
        assert!(config.hide(input, "Sub"));
        assert!(!config.shows(&input));
        assert!(!config.hide(input, "Sub"), "hidden already");
        assert!(config.pin(input, "Sub", true));
        assert!(config.shows(&input) && !config.is_hidden(&input));
        assert!(config.pin[0].remembered);
        assert!(config.pin(input, "Sub", false), "a person's pin");
        assert!(!config.pin[0].remembered);
        assert!(!config.pin(input, "Sub", false), "pinned already");
        config.set_shown(Way::Destination, Shown::Pinned);
        assert!(config.shows(&input));
        assert!(config.unpin(&input));
        assert!(!config.shows(&input));
        config.set_shown(Way::Destination, Shown::All);
        assert!(config.shows(&input));
        assert!(config.hide(input, "Sub"));
        assert!(config.pin(input, "", false));
        assert!(config.hide.is_empty() && config.pin.len() == 1);
        assert!(config.hide(input, "Sub"));
        assert!(config.pin.is_empty(), "hiding unpins");
        assert!(config.show(&input));
        assert!(config.shows(&input));
    }

    /// Pins and hidden streams read back as written, as tables naming
    /// their entity in hex, an input or an output, and a name; one naming
    /// both an input and an output names no stream and shows nothing.
    #[test]
    fn device_entries_read_back_as_written() {
        let mut config = Config::default();
        config.set_shown(Way::Source, Shown::All);
        config.pin(RemoteStream::destination(SPEAKER, 0), "Living room", true);
        config.hide(RemoteStream::source(SPEAKER, 2), "Mic 3");
        config.endpoints = vec![EndpointConfig::default_entity("desk", DEFAULT_INSTANCE)];
        let written = toml::to_string(&config).expect("writes");
        assert!(written.contains("sources = \"all\""), "{written}");
        assert!(written.contains("[[pin]]"), "{written}");
        assert!(
            written.contains("entity = \"0x001b92fffe0123ab\""),
            "{written}"
        );
        assert!(written.contains("remembered = true"), "{written}");
        let read: Config = toml::from_str(&written).expect("reads");
        assert_eq!(read, config);
        let both: Config =
            toml::from_str("[[pin]]\nentity = \"0x1\"\ninput = 0\noutput = 0\n").unwrap();
        assert_eq!(both.pin[0].stream(), None);
        assert!(!both.shows(&RemoteStream::source(EntityId(1), 0)));
    }

    /// The daemon starts again for the port's settings, not for pins or
    /// modes, which it takes in place.
    #[test]
    fn only_the_ports_settings_start_the_daemon_again() {
        let before = Config::default();
        let mut pinned = before.clone();
        pinned.pin(RemoteStream::destination(SPEAKER, 0), "Living room", false);
        pinned.set_shown(Way::Destination, Shown::Pinned);
        assert_eq!(pinned.port_settings(), before.port_settings());
        let lite = Config {
            avb_lite: LiteChoice::Off,
            ..before.clone()
        };
        assert_ne!(lite.port_settings(), before.port_settings());
    }

    /// An app's pin goes through the edit lock and keeps the default
    /// entity, as any edit does.
    #[test]
    fn an_edit_pins_and_keeps_the_default() {
        let dir = scratch("pin");
        let path = dir.join("d0.toml");
        let mut config = Config::default();
        config.ensure_default(|| "desk".into());
        store::save(&path, &config).unwrap();
        let stream = RemoteStream::destination(SPEAKER, 0);
        let pinned = edit_at(&path, |config| {
            config.endpoints.clear();
            config.pin(stream, "Living room", false)
        })
        .unwrap();
        assert!(pinned);
        let read = load(&path).unwrap();
        assert!(read.is_pinned(&stream));
        assert!(read.default_entity().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn room(out: bool, name: &str) -> AppStream {
        AppStream {
            out,
            name: name.into(),
            channels: 2,
            format: Some(0x0205_0220_0080_6000),
            ring_frames: out.then_some(65536),
        }
    }

    /// An app's entity is made at the lowest free instance, found again by
    /// the app, and changes nothing when asked for again as it is.
    #[test]
    fn an_app_entity_is_made_once_and_found_again() {
        let mut config = Config {
            endpoints: vec![EndpointConfig::default_entity("Desk", DEFAULT_INSTANCE)],
            ..Config::default()
        };
        let streams = [room(false, "Room 1 mic"), room(true, "Room 1 speaker")];
        assert_eq!(
            config.app_entity("lanears", "lanears", &streams),
            Some((0, true))
        );
        let made = &config.endpoints[1];
        assert_eq!(made.app.as_deref(), Some("lanears"));
        assert_eq!(made.model.as_deref(), Some(DEFAULT_MODEL));
        let speaker = made
            .streams
            .iter()
            .find(|stream| stream.direction == Direction::Out);
        let speaker = speaker.unwrap();
        assert!(speaker.is_ring());
        assert_eq!(speaker.ring_frames, Some(65536));
        assert_eq!(speaker.format.as_deref(), Some("0x0205022000806000"));
        // A controller renames it and changes a format: both stand.
        config.endpoints[1].name = "Kitchen".into();
        config.endpoints[1].streams[0].format = Some("0x020502200080c000".into());
        assert_eq!(
            config.app_entity("lanears", "lanears", &streams),
            Some((0, false))
        );
        assert_eq!(config.endpoints[1].name, "Kitchen");
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("app = \"lanears\""), "{text}");
        assert!(config.remove_app_entity("lanears"));
        assert!(!config.remove_app_entity("lanears"));
        assert_eq!(config.endpoints.len(), 1);
    }

    /// An entity named as the app asks that no app owns becomes the app's,
    /// keeping its instance; its streams take the app's names in place and
    /// those it lacks are added after, so none moves.
    #[test]
    fn an_app_takes_its_entity_named_as_before() {
        let mut config: Config = toml::from_str(
            r#"
            [[endpoint]]
            instance = 114
            model = "avb-endpointd"
            name = "lanears"

            [[endpoint.stream]]
            direction = "in"
            name = "Room mic"
            channels = 2
            audio = "ring"
            format = "0x020502200080c000"
            bound = "0x8c1f6436c1300000:0"

            [[endpoint.stream]]
            direction = "out"
            name = "Room speaker"
            channels = 2
            audio = "ring"
            ring_frames = 65536
            "#,
        )
        .unwrap();
        let streams: Vec<AppStream> = (1..=4)
            .flat_map(|at| {
                [
                    room(false, &format!("Room {at} mic")),
                    room(true, &format!("Room {at} speaker")),
                ]
            })
            .collect();
        assert_eq!(
            config.app_entity("lanears", "lanears", &streams),
            Some((114, true))
        );
        let entity = &config.endpoints[0];
        let names = |direction: Direction| -> Vec<&str> {
            let streams = entity
                .streams
                .iter()
                .filter(|stream| stream.direction == direction);
            streams.map(|stream| stream.name.as_str()).collect()
        };
        assert_eq!(
            names(Direction::In),
            ["Room 1 mic", "Room 2 mic", "Room 3 mic", "Room 4 mic"]
        );
        assert_eq!(names(Direction::Out)[0], "Room 1 speaker");
        // The first mic keeps its format and binding; those added take the app's.
        assert_eq!(
            entity.streams[0].format.as_deref(),
            Some("0x020502200080c000")
        );
        assert_eq!(
            entity.streams[0].bound.as_deref(),
            Some("0x8c1f6436c1300000:0")
        );
        assert_eq!(
            entity.streams[2].format.as_deref(),
            Some("0x0205022000806000")
        );
        // The default entity is never taken, whatever its name.
        let mut config = Config {
            endpoints: vec![EndpointConfig::default_entity("lanears", DEFAULT_INSTANCE)],
            ..Config::default()
        };
        assert_eq!(
            config.app_entity("lanears", "lanears", &streams),
            Some((0, true))
        );
        assert_eq!(config.endpoints.len(), 2);
        assert!(!config.remove_app_entity("nobody"));
    }
}
