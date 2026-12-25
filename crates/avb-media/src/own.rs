//! plaa's own entity on a Mac, beside the Mac's own: a Milan entity with
//! a video output, which sends the camera as H.264 during a call, and a
//! video input, which takes the other side's; and a Call output and input,
//! which carry a call's sound as avb-endpointd's do, in SR class B, since
//! a Mac keeps class A's frames from programs. With calls on, it answers
//! Probe and Ring for the computer.
//!
//! atdecc's `Entity` runs ADP, AEM and ACMP, its input probing the talker
//! a controller binds it to, and its `Maap` claims the output's multicast
//! address. Like them this does no I/O: the runtime hands it the AVTP
//! control frames heard on the port and the time, and sends what it
//! gives back. Its streams' reservations and frames come from the program
//! running it, once avb-net and avb-mrp run them on a Mac.
//!
//! Until November 2026 plaa ran an entity of its own on Linux too, with
//! audio streams; it moved into avb-endpointd, which runs it there now.

use std::collections::VecDeque;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::sync::{Arc, Mutex, mpsc::Sender};
#[cfg(target_os = "macos")]
use std::thread::JoinHandle;
use std::time::Duration;

use atdecc::DescriptorType;
use atdecc::avtp::subtype;
use atdecc::call::RingFlags;
use atdecc::entity::{
    CallEvent, CallSettings, ClockQuality, EndpointModel, Entity, EntityEvent, Gptp,
    InputReservation, OutputReservation, ProbedStream, StreamModel, UNADDRESSED, VideoCluster,
    VideoClusterFormat,
};
use atdecc::maap::{Maap, MaapEvent};
use atdecc::stream_format::StreamFormat;
use atdecc::{ClockIdentity, EntityId, EntityModelId, Instant, MacAddress, StreamId};
use avb_mrp::msrp::{Domain, TalkerDeclaration};
use avb_stream::cvf::{self, Codec};
use avb_stream::formats::{CLASS_B_FRAMES, aaf};
use avb_stream::listener::ListenerStats;
use avb_stream::media::Media;
use avb_stream::rvf;
use avb_stream::talker::TalkerStats;

#[cfg(target_os = "macos")]
use crate::runtime::Input;
#[cfg(target_os = "macos")]
use crate::timesync::TimeSync;

/// The middle of plaa's entity ID, after the interface address's first
/// half, as avb-endpointd's default entity has it on Linux: macOS's own
/// entity takes another.
const INSTANCE: u8 = 0x70;

/// plaa's entity model, under Scramble Tools' MA-S block. Its revision,
/// the last octet, goes up as the model changes, so controllers that keep
/// models by their ID read it again: 2 to 5 were the Linux entity's
/// audio, 6 the Mac's video, 7 its call sound beside, 8 its larger MJPEG,
/// raw video and buffer length.
const ENTITY_MODEL: EntityModelId = EntityModelId(0x8c1f_6436_c020_0008);

/// plaa's app icon, which controllers show the entity with.
const LOGO: &[u8] = include_bytes!("../data/run.plaa.png");

/// Scramble Tools' logo, its vendor's.
const VENDOR_LOGO: &[u8] = include_bytes!("../data/scramble-vendor.png");

/// The streams' names, as avb-endpointd names a computer's video streams
/// and its call sound's.
const VIDEO: &str = "Video";
const CALL: &str = "Call";

/// The Call streams' channels, as avb-endpointd's.
const CALL_CHANNELS: u16 = 2;

/// The Call streams' sampling rate, the Basic Audio profile's.
const CALL_RATE: u32 = 48_000;

/// MJPEG's picture sizes the video input offers, in pixels, as
/// avb-endpointd's video inputs offer them: Basic Video's named ones, the
/// common ones, and those Scramble's ESP camera sends.
const SIZES: [(u32, u32); 8] = [
    (320, 240),
    (640, 480),
    (800, 640),
    (800, 800),
    (800, 1280),
    (1280, 720),
    (1280, 960),
    (1920, 1080),
];

/// plaa's entity ID on an interface with address `mac`.
pub(crate) fn entity_id(mac: MacAddress) -> EntityId {
    let [a, b, c, d, e, f] = mac.0;
    EntityId(u64::from_be_bytes([a, b, c, 0xff, INSTANCE, d, e, f]))
}

/// An output's stream ID: the interface's address and the output's
/// unique ID, its index.
fn output_stream_id(mac: MacAddress, stream: OwnStream) -> StreamId {
    let [a, b, c, d, e, f] = mac.0;
    let [high, low] = stream.index().to_be_bytes();
    StreamId(u64::from_be_bytes([a, b, c, d, e, f, high, low]))
}

/// The formats the Call output and input take: AAF at 48 kHz in class B,
/// a frame each 250 µs, in 32-bit samples and in 24 of 32, as
/// avb-endpointd's class B audio. A Mac keeps class A's frames from
/// programs, so neither offers class A.
fn call_formats() -> Vec<StreamFormat> {
    [32, 24]
        .into_iter()
        .map(|bits| aaf(CALL_RATE, CALL_CHANNELS, bits, CLASS_B_FRAMES))
        .collect()
}

/// Raw video's sizes the input takes, at 30 a second: 240p on a 100 Mb/s port, 720p at 1 Gb/s and 1080p at 2.5 Gb/s (BV-54).
const RAW_SIZES: [(u16, u16); 3] = [(320, 240), (1280, 720), (1920, 1080)];

/// Basic Video's raw format at `size` and 30 pictures a second.
fn raw_format((width, height): (u16, u16)) -> StreamFormat {
    rvf::basic_format(width, height, rvf::rate_code(30).unwrap_or_default())
}

/// The formats the video input takes: H.264, then progressive MJPEG at
/// each size, 4:2:0 then 4:2:2, then raw video. A controller binds it in
/// the very format its talker sends.
fn input_formats() -> Vec<StreamFormat> {
    let mut formats = vec![cvf::h264_format()];
    for kind in [1, 0] {
        formats.extend(
            SIZES
                .iter()
                .map(|&(width, height)| cvf::mjpeg_format(kind, width, height)),
        );
    }
    formats.extend(RAW_SIZES.map(raw_format));
    formats
}

/// The formats the video output sends, as foon codes the camera: H.264,
/// then MJPEG in 4:2:0 at 720p, which every call endpoint takes, and at
/// 1080p (Basic Video §2), then raw video at 240p (BV-45).
fn output_formats() -> Vec<StreamFormat> {
    vec![
        cvf::h264_format(),
        cvf::mjpeg_format(1, 1280, 720),
        cvf::mjpeg_format(1, 1920, 1080),
        raw_format(RAW_SIZES[0]),
    ]
}

/// The size foon codes H.264 at.
const H264_SIZE: (u16, u16) = (1280, 720);

/// The sizes of H.264 the input takes, largest first (Basic Video §2).
const H264_SIZES: [(u16, u16); 2] = [(1920, 1080), H264_SIZE];

/// The frame rates the input takes, its pictures shown as they're due; 30 preferred.
const INPUT_RATES: [u32; 5] = [30, 24, 25, 50, 60];

/// From a picture's due time to its showing: one 60 Hz refresh, as foon's call sync counts it.
const SHOWING_NS: u32 = 16_666_667;

/// What coded video states before the app gives its offset: one picture's time and 40 ms to code it, as the daemon guesses (BV-41).
const UNSTATED_OFFSET: Duration =
    Duration::from_nanos(1_000_000_000 / crate::video::send::MOST_RATE as u64 + 40_000_000);

/// What an output's cluster of `format` states for pictures sent `offset` after their capture, never 0: [`UNSTATED_OFFSET`] for coded video until given one, and a raw one's first frame at least [`RAW_DELAY`](crate::video::send::RAW_DELAY) after (BV-41, BV-52).
fn output_latency(format: VideoClusterFormat, offset: Duration) -> u32 {
    let offset = if format == VideoClusterFormat::RVF {
        crate::video::send::raw_offset(offset)
    } else if offset.is_zero() {
        UNSTATED_OFFSET
    } else {
        offset
    };
    u32::try_from(offset.as_nanos()).unwrap_or(u32::MAX)
}

/// The VIDEO_CLUSTERs of a video stream offering `formats`: MJPEG's sizes, then H.264's, then raw video's, the output's at 30 a second. A raw picture shows whole as its last line is due, (h - 1)/h of a picture after its first (BV-42).
fn video_clusters(formats: &[StreamFormat], input: bool) -> Vec<VideoCluster> {
    let (rates, latency) = if input {
        (INPUT_RATES.to_vec(), SHOWING_NS)
    } else {
        (
            vec![crate::video::send::MOST_RATE],
            output_latency(VideoClusterFormat::H264, Duration::ZERO),
        )
    };
    let sizes: Vec<(u16, u16)> = formats
        .iter()
        .filter_map(|format| {
            let video = cvf::video_format(*format)?;
            let (width, height) = video.size.filter(|_| video.codec == Codec::Mjpeg)?;
            Some((width as u16, height as u16))
        })
        .fold(Vec::new(), |mut sizes, size| {
            if !sizes.contains(&size) {
                sizes.push(size);
            }
            sizes
        });
    let mut clusters = Vec::new();
    if !sizes.is_empty() {
        clusters.push(VideoCluster::new(
            VideoClusterFormat::MJPEG,
            sizes,
            rates.clone(),
            latency,
        ));
    }
    if formats.contains(&cvf::h264_format()) {
        let sizes = if input {
            H264_SIZES.to_vec()
        } else {
            vec![H264_SIZE]
        };
        clusters.push(VideoCluster::new(
            VideoClusterFormat::H264,
            sizes,
            rates.clone(),
            latency,
        ));
    }
    let raw: Vec<(u16, u16)> = RAW_SIZES
        .into_iter()
        .filter(|&size| formats.contains(&raw_format(size)))
        .collect();
    if let Some(&(_, tallest)) = raw.iter().max_by_key(|(_, height)| *height) {
        let picture = 1_000_000_000 / u64::from(RAW_RATE);
        let lines = u64::from(tallest);
        let last_line = picture * (lines - 1) / lines;
        let latency = if input {
            latency.saturating_add(u32::try_from(last_line).unwrap_or(u32::MAX))
        } else {
            output_latency(VideoClusterFormat::RVF, Duration::ZERO)
        };
        clusters.push(VideoCluster::new(
            VideoClusterFormat::RVF,
            raw,
            vec![RAW_RATE],
            latency,
        ));
    }
    clusters
}

/// Raw video's one frame rate.
const RAW_RATE: u32 = 30;

/// Class B's measurement intervals a second.
const CLASS_B_INTERVALS: u32 = 4000;

/// One of the entity's streams each way, by what it carries: its output
/// and its input have the same index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OwnStream {
    Video,
    Call,
}

impl OwnStream {
    pub(crate) const ALL: [OwnStream; 2] = [OwnStream::Video, OwnStream::Call];

    pub(crate) fn index(self) -> u16 {
        match self {
            OwnStream::Video => 0,
            OwnStream::Call => 1,
        }
    }

    fn of(index: u16) -> Option<OwnStream> {
        OwnStream::ALL
            .into_iter()
            .find(|stream| stream.index() == index)
    }
}

/// An input's talker, as its probe found it, and the format the input
/// was bound in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnInput {
    pub(crate) stream_id: u64,
    pub(crate) destination: MacAddress,
    pub(crate) format: StreamFormat,
}

/// What happened that the program running the entity acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnEvent {
    /// An input's talker, as its probe found it, to listen to; or none, as
    /// it was unbound or its talker went.
    Input(OwnStream, Option<OwnInput>),
    /// A controller asked whether this computer takes calls.
    Probed,
    /// A new call rings, from the controller `controller`, whose frames
    /// come from `source`, with what its Ring says of it.
    Ring {
        controller: EntityId,
        source: MacAddress,
        call_id: u64,
        name: String,
        flags: RingFlags,
    },
    /// An output as a call sends on it, or none while MAAP has given it no
    /// address.
    Output(OwnStream, Option<OwnOutput>),
}

/// One of the entity's outputs: its stream, the address MAAP gave it, how
/// long after a picture or sample is taken it is due at the listeners,
/// its format, the most octets a frame of it takes, and the most frames
/// in a class B interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnOutput {
    pub(crate) stream_id: u64,
    pub(crate) destination: MacAddress,
    pub(crate) transit: Duration,
    pub(crate) format: StreamFormat,
    pub(crate) frame_size: u16,
    pub(crate) interval_frames: u16,
}

impl OwnOutput {
    /// How long after a picture is taken it is due at the listeners, as
    /// avb-endpointd's video outputs have it (class B's way, with room for
    /// the coding): VideoToolbox gives each picture back some pictures
    /// after it is taken, longer than class B's default 12 ms. The Call
    /// output keeps class B's default.
    pub(crate) const TRANSIT: Duration = Duration::from_millis(50);

    /// A video stream's frames: whole Ethernet payloads, as avb-endpointd's
    /// video outputs reserve. An audio stream's are its format's.
    pub(crate) const VIDEO_FRAME_SIZE: u16 = 1500;
    /// One frame in each class measurement interval, but for raw video's lines.
    pub(crate) const INTERVAL_FRAMES: u16 = 1;
    /// The latency the talker declares for itself, as avb-endpointd's.
    pub(crate) const LATENCY: u32 = 125_000;

    /// Its MSRP Talker Advertise in `domain`, class B's as the bridge
    /// declares it.
    pub(crate) fn declaration(&self, domain: Domain) -> TalkerDeclaration {
        TalkerDeclaration {
            stream_id: self.stream_id,
            destination: self.destination,
            vlan_id: domain.vlan_id,
            max_frame_size: self.frame_size,
            max_interval_frames: self.interval_frames,
            priority: domain.priority,
            rank: true,
            accumulated_latency: Self::LATENCY,
            failure: None,
            event: avb_mrp::Event::New,
        }
    }
}

/// What the program running the entity has it report of its streams, by their index: each output's and input's reservation, and the counters of those running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Reported {
    pub(crate) outputs: [OutputReservation; 2],
    pub(crate) inputs: [InputReservation; 2],
    pub(crate) output_counters: [Option<[u32; 32]>; 2],
    pub(crate) input_counters: [Option<[u32; 32]>; 2],
}

/// A talker's counters by their place in GET_COUNTERS, as avb-endpointd's outputs give them (Milan 1.3, 5.4.2.25).
pub(crate) fn output_counters(stats: &TalkerStats) -> [u32; 32] {
    let mut counters = [0; 32];
    counters[0] = 1; // stream_start
    counters[3] = stats.media_resets as u32;
    counters[4] = stats.timestamps_uncertain as u32;
    counters[5] = stats.frames_sent as u32;
    counters[7] = stats.frames_sent as u32;
    counters
}

/// A listener's counters by their place in GET_COUNTERS, as avb-endpointd's inputs give them.
pub(crate) fn input_counters(stats: &ListenerStats) -> [u32; 32] {
    let mut counters = [0; 32];
    counters[0] = stats.media_locked as u32;
    counters[1] = stats.media_unlocked as u32;
    counters[2] = stats.interrupted as u32;
    counters[3] = stats.sequence_mismatches as u32;
    counters[5] = stats.timestamps_uncertain as u32;
    counters[6] = stats.frames_received as u32;
    counters[8] = stats.unsupported_formats as u32;
    counters[9] = stats.late as u32;
    counters[10] = stats.early as u32;
    counters[11] = stats.frames_received as u32;
    counters
}

/// plaa's entity on the interface.
pub(crate) struct Own {
    entity: Entity,
    maap: Maap,
    events: VecDeque<OwnEvent>,
    /// Each output as last told, by its index.
    outputs_told: [Option<OwnOutput>; 2],
    /// Each input's counters as last reported, by its index.
    input_counters: [[u32; 32]; 2],
}

impl Own {
    /// The entity of the interface `interface`, of address `mac`, named
    /// `name` as controllers show it.
    pub(crate) fn new(interface: &str, mac: MacAddress, name: &str) -> Own {
        let model = EndpointModel {
            entity_id: entity_id(mac),
            entity_model_id: ENTITY_MODEL,
            entity_name: name.into(),
            group_name: String::new(),
            vendor_name: "Scramble Tools".into(),
            model_name: "plaa".into(),
            firmware_version: env!("CARGO_PKG_VERSION").into(),
            serial_number: String::new(),
            mac,
            interface_name: interface.into(),
            clock_identity: ClockIdentity(0),
            clock_quality: ClockQuality::NOT_GRANDMASTER_CAPABLE,
            sampling_rates: vec![48_000],
            current_sampling_rate: 48_000,
            outputs: vec![
                StreamModel {
                    name: VIDEO.into(),
                    formats: output_formats(),
                    current_format: cvf::h264_format(),
                    channels: 0,
                    unit: 0,
                },
                call_stream(),
            ],
            inputs: vec![
                StreamModel {
                    name: VIDEO.into(),
                    formats: input_formats(),
                    current_format: cvf::h264_format(),
                    channels: 0,
                    unit: 0,
                },
                call_stream(),
            ],
            clock_source: 0,
            clock_source_inputs: Vec::new(),
            logo: Some(LOGO.to_vec()),
            vendor_logo: Some(VENDOR_LOGO.to_vec()),
        };
        let streams = OwnStream::ALL.map(|stream| (output_stream_id(mac, stream), UNADDRESSED));
        let mut entity = Entity::new(model, &streams);
        let video = OwnStream::Video.index();
        entity.set_video_clusters(false, video, video_clusters(&output_formats(), false));
        entity.set_video_clusters(true, video, video_clusters(&input_formats(), true));
        let transit = u32::try_from(OwnOutput::TRANSIT.as_nanos()).unwrap_or(u32::MAX);
        entity.restore_max_transit_time(OwnStream::Video.index(), transit);
        Own {
            entity,
            maap: Maap::new(mac, OwnStream::ALL.len() as u16),
            events: VecDeque::new(),
            outputs_told: [None; 2],
            input_counters: [[0; 32]; 2],
        }
    }

    pub(crate) fn entity_id(&self) -> EntityId {
        self.entity.entity_id()
    }

    /// Advertises the entity and claims the output's address.
    pub(crate) fn start(&mut self, now: Instant) {
        self.entity.start(now);
        self.maap.start(now);
    }

    /// Takes calls as `settings` say, or none.
    pub(crate) fn set_call(&mut self, settings: Option<CallSettings>) {
        self.entity.set_call(settings);
    }

    /// Has the video output's clusters state its pictures going `offset` after their capture, in place.
    pub(crate) fn state_video_offset(&mut self, offset: Duration) {
        let video = OwnStream::Video.index();
        let mut clusters = self.entity.video_clusters(false, video).to_vec();
        for cluster in &mut clusters {
            cluster.path_latency = output_latency(cluster.format, offset);
        }
        self.entity.set_video_clusters(false, video, clusters);
    }

    /// Has the Call output's cluster state the capture lag its sound's presentation times leave out (BA-09).
    pub(crate) fn state_call_lag(&mut self, lag: Duration) {
        let lag = u32::try_from(lag.as_nanos()).unwrap_or(u32::MAX);
        self.entity
            .set_audio_latency(false, OwnStream::Call.index(), lag);
    }

    /// Reports its streams' reservations as `reported` has them, which controllers hear as they change; and with `counters`, no more than once a second, their counters.
    pub(crate) fn report(&mut self, reported: &Reported, counters: bool) {
        for stream in OwnStream::ALL {
            let index = stream.index();
            let at = usize::from(index);
            self.entity
                .set_output_reservation(index, reported.outputs[at]);
            self.entity
                .set_input_reservation(index, reported.inputs[at]);
            if !counters {
                continue;
            }
            if let Some(sent) = reported.output_counters[at] {
                self.entity
                    .set_counters(DescriptorType::STREAM_OUTPUT, index, sent);
            }
            let kept = &mut self.input_counters[at];
            match reported.input_counters[at] {
                Some(taken) => *kept = taken,
                // A listener that stopped while locked unlocked as it stopped, so a controller reading the counters sees the stream gone.
                None if kept[0] > kept[1] => kept[1] += 1,
                None => continue,
            }
            self.entity
                .set_counters(DescriptorType::STREAM_INPUT, index, *kept);
        }
    }

    /// The grandmaster the port's gPTP follows, as macOS's gPTP says, or
    /// none while it follows none.
    pub(crate) fn set_grandmaster(&mut self, now: Instant, grandmaster: Option<u64>) {
        self.entity.set_gptp(
            now,
            Gptp {
                grandmaster: ClockIdentity(grandmaster.unwrap_or(0)),
                as_capable: grandmaster.is_some(),
                ..Gptp::default()
            },
        );
    }

    /// An ATDECC or MAAP frame from the network, or from plaa's own
    /// controller.
    pub(crate) fn handle_frame(&mut self, now: Instant, source: MacAddress, bytes: &[u8]) {
        if bytes.first() == Some(&subtype::MAAP) {
            self.maap.handle_frame(now, source, bytes);
        } else {
            self.entity.handle_frame(now, source, bytes);
        }
        self.take_events();
    }

    /// Runs the timers, then acts on what MAAP and the entity say.
    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        self.entity.handle_timeout(now);
        self.maap.handle_timeout(now);
        while let Some(event) = self.maap.poll_event() {
            for stream in OwnStream::ALL {
                let index = stream.index();
                let address = match event {
                    MaapEvent::Acquired(_) => self.maap.address(index).unwrap_or(UNADDRESSED),
                    // Another device holds the block: the streams stop
                    // until MAAP claims another.
                    MaapEvent::Lost => UNADDRESSED,
                };
                self.entity.set_output_destination(index, address);
            }
        }
        self.take_events();
    }

    /// When the entity or MAAP next need their timers run.
    pub(crate) fn poll_timeout(&self) -> Option<Instant> {
        [self.entity.poll_timeout(), self.maap.poll_timeout()]
            .into_iter()
            .flatten()
            .min()
    }

    /// The next ATDECC or MAAP frame to send, and where.
    pub(crate) fn poll_transmit(&mut self) -> Option<(MacAddress, Vec<u8>)> {
        self.entity.poll_transmit().or_else(|| {
            self.maap
                .poll_transmit()
                .map(|(destination, pdu)| (destination, pdu.to_vec()))
        })
    }

    pub(crate) fn poll_event(&mut self) -> Option<OwnEvent> {
        self.events.pop_front()
    }

    /// An output as a call sends on it, once MAAP has given it an address.
    pub(crate) fn output(&self, stream: OwnStream) -> Option<OwnOutput> {
        let index = stream.index();
        let (stream_id, destination) = self.entity.output_stream(index)?;
        if destination == UNADDRESSED {
            return None;
        }
        let format = self
            .entity
            .model()
            .outputs
            .get(usize::from(index))?
            .current_format;
        let transit = self.entity.max_transit_time(index)?;
        let (frame_size, interval_frames) = match stream {
            OwnStream::Video => match rvf::raw_format(format) {
                Some(raw) => {
                    let packer = rvf::Packer::new(stream_id.0, raw, transit)?;
                    (
                        packer.max_frame_size(),
                        packer.max_interval_frames(CLASS_B_INTERVALS),
                    )
                }
                None => (OwnOutput::VIDEO_FRAME_SIZE, OwnOutput::INTERVAL_FRAMES),
            },
            OwnStream::Call => (
                u16::try_from(Media::of(format)?.pdu_length()).ok()?,
                OwnOutput::INTERVAL_FRAMES,
            ),
        };
        Some(OwnOutput {
            stream_id: stream_id.0,
            destination,
            transit: Duration::from_nanos(u64::from(transit)),
            format,
            frame_size,
            interval_frames,
        })
    }

    /// An input's talker, as its probe found it, with the format the input
    /// is bound in.
    fn input(&self, stream: OwnStream, probed: ProbedStream) -> Option<OwnInput> {
        let format = self
            .entity
            .model()
            .inputs
            .get(usize::from(stream.index()))?
            .current_format;
        Some(OwnInput {
            stream_id: probed.stream_id.0,
            destination: probed.destination,
            format,
        })
    }

    /// Says the entity goes, as plaa quits or calls go off.
    pub(crate) fn depart(&mut self) {
        self.entity.depart();
    }

    fn take_events(&mut self) {
        // Each cluster has one size and rate foon sends, so a controller can set only those.
        while self.entity.take_video_change().is_some() {}
        while let Some(event) = self.entity.poll_event() {
            match event {
                EntityEvent::InputSettled { index, stream } => {
                    if let Some(own) = OwnStream::of(index) {
                        let input = self.input(own, stream);
                        self.events.push_back(OwnEvent::Input(own, input));
                    }
                }
                EntityEvent::InputUnsettled { index } | EntityEvent::InputUnbound { index } => {
                    if let Some(own) = OwnStream::of(index) {
                        self.events.push_back(OwnEvent::Input(own, None));
                    }
                }
                _ => {}
            }
        }
        while let Some(event) = self.entity.poll_call_event() {
            match event {
                CallEvent::Probed => self.events.push_back(OwnEvent::Probed),
                CallEvent::Ring {
                    controller,
                    source,
                    call_id,
                    name,
                    flags,
                } => self.events.push_back(OwnEvent::Ring {
                    controller,
                    source,
                    call_id,
                    name,
                    flags,
                }),
                _ => {}
            }
        }
        for stream in OwnStream::ALL {
            let output = self.output(stream);
            let told = &mut self.outputs_told[usize::from(stream.index())];
            if output != *told {
                *told = output;
                self.events.push_back(OwnEvent::Output(stream, output));
            }
        }
    }
}

/// A Call stream, output or input: two channels, avb-endpointd's Call
/// streams' count, in class B.
fn call_stream() -> StreamModel {
    let formats = call_formats();
    StreamModel {
        name: CALL.into(),
        current_format: formats[0],
        formats,
        channels: CALL_CHANNELS,
        unit: 0,
    }
}

/// The entity on a thread of its own, with a socket of its own: plaa's
/// controller hears it, and it hears the controller, as any other entity
/// on the network, since a socket leaves out only its own frames.
#[cfg(target_os = "macos")]
pub(crate) struct Running {
    entity_id: EntityId,
    stop: Arc<AtomicBool>,
    stated: Arc<Stated>,
    thread: Option<JoinHandle<()>>,
}

/// What the runtime has the entity state, in ns, for its thread to take up: the Call output's lag [`UNKNOWN`](Stated::UNKNOWN) until measured.
#[cfg(target_os = "macos")]
struct Stated {
    video_offset: AtomicU64,
    call_lag: AtomicU64,
    reported: Mutex<Reported>,
}

#[cfg(target_os = "macos")]
impl Stated {
    const UNKNOWN: u64 = u64::MAX;

    fn new() -> Stated {
        Stated {
            video_offset: AtomicU64::new(0),
            call_lag: AtomicU64::new(Self::UNKNOWN),
            reported: Mutex::new(Reported::default()),
        }
    }

    fn take(&self) -> (u64, u64) {
        (
            self.video_offset.load(Ordering::Relaxed),
            self.call_lag.load(Ordering::Relaxed),
        )
    }
}

#[cfg(target_os = "macos")]
impl Running {
    /// The longest the thread waits for a frame, so it sees it should stop
    /// and reads the grandmaster again.
    const MOST_WAIT: Duration = Duration::from_millis(100);
    /// How often macOS's gPTP is asked which grandmaster it follows, and the streams' counters reported.
    const GRANDMASTER_EVERY: Duration = Duration::from_secs(1);

    /// The entity on `interface`, named `name`, taking calls by
    /// `call_name`, with preview where `previews`; what it says goes to
    /// `sender`.
    pub(crate) fn start(
        interface: &str,
        name: &str,
        call_name: &str,
        previews: bool,
        sender: Sender<Input>,
    ) -> std::io::Result<Running> {
        let socket = avb_net::Socket::open(interface, atdecc::ETHERTYPE_AVTP)?;
        socket.join_multicast(atdecc::ADP_ACMP_MULTICAST)?;
        socket.join_multicast(atdecc::maap::DESTINATION)?;
        let mut own = Own::new(interface, socket.mac(), name);
        own.set_call(Some(CallSettings {
            name: call_name.into(),
            // It runs in plaa, so a ring shows at once.
            app_open: true,
            previews,
        }));
        let entity_id = own.entity_id();
        let stop = Arc::new(AtomicBool::new(false));
        let stated = Arc::new(Stated::new());
        let thread = {
            let (stop, stated) = (stop.clone(), stated.clone());
            std::thread::Builder::new()
                .name("plaa-entity".into())
                .spawn(move || run(&socket, own, &sender, &stop, &stated))?
        };
        Ok(Running {
            entity_id,
            stop,
            stated,
            thread: Some(thread),
        })
    }

    pub(crate) fn entity_id(&self) -> EntityId {
        self.entity_id
    }

    /// Has the entity state the video output's `offset` and the Call output's capture `lag` its stamps leave out, once known.
    pub(crate) fn state(&self, offset: Duration, lag: Option<Duration>) {
        let nanos = |duration: Duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX - 1);
        self.stated
            .video_offset
            .store(nanos(offset), Ordering::Relaxed);
        if let Some(lag) = lag {
            self.stated.call_lag.store(nanos(lag), Ordering::Relaxed);
        }
    }

    /// Has the entity report its streams' reservations and counters as `reported` has them.
    pub(crate) fn report(&self, reported: Reported) {
        if let Ok(mut kept) = self.stated.reported.lock() {
            *kept = reported;
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The entity's loop: frames in, timers, frames out, and its events to
/// the runtime, until told to stop; then it departs.
#[cfg(target_os = "macos")]
fn run(
    socket: &avb_net::Socket,
    mut own: Own,
    sender: &Sender<Input>,
    stop: &AtomicBool,
    stated: &Stated,
) {
    // The program's gPTP clock is asked for here, as the entity starts,
    // before any stream needs it.
    let clock = TimeSync::shared();
    let start = std::time::Instant::now();
    let now = || Instant::from_nanos(start.elapsed().as_nanos() as u64);
    let send = |own: &mut Own| {
        while let Some((to, bytes)) = own.poll_transmit() {
            let _ = socket.send(to, &bytes);
        }
    };
    own.start(now());
    let mut buffer = vec![0u8; 1522];
    let mut grandmaster_at: Option<std::time::Instant> = None;
    let mut taken = Stated::new().take();
    while !stop.load(Ordering::Relaxed) {
        let wanted = stated.take();
        if wanted.0 != taken.0 {
            own.state_video_offset(Duration::from_nanos(wanted.0));
        }
        if wanted.1 != taken.1 && wanted.1 != Stated::UNKNOWN {
            own.state_call_lag(Duration::from_nanos(wanted.1));
        }
        taken = wanted;
        let wait = own
            .poll_timeout()
            .map_or(Running::MOST_WAIT, |at| at.saturating_duration_since(now()))
            .min(Running::MOST_WAIT);
        if let Ok(Some(received)) = socket.receive(&mut buffer, Some(wait)) {
            own.handle_frame(now(), received.source, &buffer[..received.length]);
        }
        let every_second =
            grandmaster_at.is_none_or(|at| at.elapsed() >= Running::GRANDMASTER_EVERY);
        if every_second {
            grandmaster_at = Some(std::time::Instant::now());
            let grandmaster = clock
                .filter(|clock| clock.locked())
                .and_then(TimeSync::grandmaster);
            own.set_grandmaster(now(), grandmaster);
        }
        let reported = stated.reported.lock().map(|reported| *reported);
        if let Ok(reported) = reported {
            own.report(&reported, every_second);
        }
        own.handle_timeout(now());
        send(&mut own);
        while let Some(event) = own.poll_event() {
            if sender.send(Input::Own(event)).is_err() {
                return;
            }
        }
    }
    own.depart();
    send(&mut own);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use atdecc::call::{CallMessage, CallMessageType, Ring, encode_command};

    use super::*;

    const CALLER: MacAddress = MacAddress([0xa0, 0x10, 0xa3, 0xa8, 0x11, 0x40]);

    const MAC: MacAddress = MacAddress([0xd0, 0x11, 0xe5, 0x97, 0xf5, 0x44]);

    fn run(own: &mut Own, from: Instant, seconds: u64) -> (Instant, Vec<(MacAddress, Vec<u8>)>) {
        let mut now = from;
        let until = from + Duration::from_secs(seconds);
        let mut sent = Vec::new();
        while let Some(at) = own.poll_timeout() {
            if at > until {
                break;
            }
            now = now.max(at);
            own.handle_timeout(now);
            while let Some(frame) = own.poll_transmit() {
                sent.push(frame);
            }
        }
        (now, sent)
    }

    /// A call command from the controller 0x1234 to `own`, as plaa's
    /// controller sends one.
    fn call_command(own: &Own, message: CallMessageType, call: u64, data: &[u8]) -> Vec<u8> {
        let mut out = [0u8; 256];
        let length = encode_command(
            own.entity_id(),
            EntityId(0x1234),
            1,
            &CallMessage {
                data,
                ..CallMessage::new(message, call)
            },
            &mut out,
        )
        .expect("the command encodes");
        out[..length].to_vec()
    }

    #[test]
    fn the_entity_id_is_the_addresss_with_plaas_instance() {
        assert_eq!(entity_id(MAC), EntityId(0xd011_e5ff_7097_f544));
        assert_eq!(
            output_stream_id(MAC, OwnStream::Video),
            StreamId(0xd011_e597_f544_0000)
        );
        assert_eq!(
            output_stream_id(MAC, OwnStream::Call),
            StreamId(0xd011_e597_f544_0001)
        );
    }

    #[test]
    fn the_call_streams_are_avb_endpointds_stereo_in_class_b_only() {
        let own = Own::new("en0", MAC, "Mac mini");
        let model = own.entity.model();
        for stream in [&model.outputs[1], &model.inputs[1]] {
            assert_eq!(stream.name, "Call", "as avb-endpointd names them");
            assert_eq!(stream.channels, 2);
            assert_eq!(
                stream.current_format,
                StreamFormat(0x0205_0220_0080_c000),
                "AAF, 48 kHz, 32-bit, 2 channels, 4,000 frames a second"
            );
            assert!(stream.class_b());
            assert!(
                stream.formats.iter().all(|format| format.is_class_b()),
                "a Mac keeps class A's frames from programs"
            );
            assert!(
                stream
                    .formats
                    .contains(&StreamFormat(0x0205_0218_0080_c000))
            );
        }
        assert_eq!(model.outputs[0].name, "Video");
        assert_eq!(model.inputs[0].name, "Video");
    }

    #[test]
    fn other_plaas_list_it_as_taking_calls() {
        assert!(crate::models::may_take_calls(ENTITY_MODEL));
        assert!(
            !crate::models::may_take_calls(EntityModelId(0x8c1f_6436_c020_0005)),
            "not the Linux entity's audio model of before"
        );
    }

    #[test]
    fn the_output_sends_h264_first_then_mjpeg_at_720p_and_1080p_then_raw_240p() {
        assert_eq!(
            output_formats(),
            [
                cvf::h264_format(),
                cvf::mjpeg_format(1, 1280, 720),
                cvf::mjpeg_format(1, 1920, 1080),
                raw_format((320, 240)),
            ]
        );
        assert_eq!(
            rvf::raw_format(output_formats()[3]).map(|raw| (raw.width, raw.height)),
            Some((320, 240))
        );
        let clusters = video_clusters(&output_formats(), false);
        assert_eq!(clusters[0].sizes, [(1280, 720), (1920, 1080)]);
        // Coded video states a picture's time and the coding guess until the app gives its offset (BV-41).
        assert_eq!(
            (clusters[0].path_latency, clusters[1].path_latency),
            (73_333_333, 73_333_333)
        );
        assert_eq!(
            (clusters[1].sizes.as_slice(), clusters[1].rates.as_slice()),
            (&[H264_SIZE][..], &[30][..])
        );
        assert_eq!(
            (
                clusters[2].format,
                clusters[2].sizes.as_slice(),
                clusters[2].path_latency
            ),
            (VideoClusterFormat::RVF, &[(320, 240)][..], 40_000_000)
        );
        let input = video_clusters(&input_formats(), true);
        assert_eq!(
            (input[0].sizes.len(), input[0].path_latency),
            (SIZES.len(), SHOWING_NS)
        );
        // A raw picture shows as its last line, 1079/1080 of a picture after its first, is due.
        assert_eq!(
            (input[2].sizes.as_slice(), input[2].path_latency),
            (&RAW_SIZES[..], SHOWING_NS + 33_302_468)
        );
        // The input takes all it sends.
        assert!(
            output_formats()
                .iter()
                .all(|format| input_formats().contains(format))
        );
    }

    #[test]
    fn the_video_output_states_its_offset_and_never_0() {
        let mut own = Own::new("en0", MAC, "Mac mini");
        let latencies = |own: &Own| -> Vec<u32> {
            own.entity
                .video_clusters(false, OwnStream::Video.index())
                .iter()
                .map(|cluster| cluster.path_latency)
                .collect()
        };
        assert_eq!(latencies(&own), [73_333_333, 73_333_333, 40_000_000]);
        own.state_video_offset(Duration::from_millis(55));
        assert_eq!(latencies(&own), [55_000_000, 55_000_000, 55_000_000]);
        own.state_video_offset(Duration::ZERO);
        assert_eq!(latencies(&own), [73_333_333, 73_333_333, 40_000_000]);
    }

    /// GET_COUNTERS for `descriptor_type` `index`, from the controller 0x1234: the 32 counters it answers.
    fn counters(own: &mut Own, descriptor_type: DescriptorType, index: u16) -> Vec<u32> {
        let mut payload = Vec::from(descriptor_type.0.to_be_bytes());
        payload.extend_from_slice(&index.to_be_bytes());
        let addressing = atdecc::aem::Addressing {
            target: own.entity_id(),
            controller: EntityId(0x1234),
            sequence_id: 3,
        };
        let mut out = [0; 64];
        let length = atdecc::aem::encode_command(
            addressing,
            atdecc::AemCommandType::GET_COUNTERS,
            &payload,
            &mut out,
        )
        .expect("the command encodes");
        own.handle_frame(Instant::from_nanos(0), CALLER, &out[..length]);
        let answer = std::iter::from_fn(|| own.poll_transmit())
            .find_map(|(_, bytes)| {
                let pdu = atdecc::AemPdu::decode(&bytes).ok()?;
                (pdu.command_type == atdecc::AemCommandType::GET_COUNTERS && !pdu.unsolicited)
                    .then(|| pdu.payload.to_vec())
            })
            .expect("answered");
        answer[8..]
            .chunks(4)
            .map(|counter| u32::from_be_bytes(counter.try_into().unwrap()))
            .collect()
    }

    /// The Call streams' counters reach controllers once a second, at avb-endpointd's places; a Call input that stops while locked counts as unlocked.
    #[test]
    fn it_reports_the_call_streams_counters_once_a_second() {
        let mut own = Own::new("en0", MAC, "Mac mini");
        let call = OwnStream::Call.index();
        let sent = TalkerStats {
            frames_sent: 8000,
            ..TalkerStats::default()
        };
        let taken = ListenerStats {
            media_locked: 1,
            frames_received: 7990,
            late: 2,
            ..ListenerStats::default()
        };
        let mut reported = Reported::default();
        reported.output_counters[usize::from(call)] = Some(output_counters(&sent));
        reported.input_counters[usize::from(call)] = Some(input_counters(&taken));
        own.report(&reported, false);
        assert_eq!(
            counters(&mut own, DescriptorType::STREAM_OUTPUT, call)[5],
            0
        );
        own.report(&reported, true);
        let output = counters(&mut own, DescriptorType::STREAM_OUTPUT, call);
        assert_eq!((output[0], output[5], output[7]), (1, 8000, 8000));
        let input = counters(&mut own, DescriptorType::STREAM_INPUT, call);
        assert_eq!((input[0], input[1], input[6], input[9]), (1, 0, 7990, 2));
        // The call ends: the input stops, unlocked once.
        own.report(&Reported::default(), true);
        own.report(&Reported::default(), true);
        let input = counters(&mut own, DescriptorType::STREAM_INPUT, call);
        assert_eq!((input[0], input[1], input[6]), (1, 1, 7990));
    }

    /// GET_STREAM_INFO for `descriptor_type` `index`, from the controller 0x1234.
    fn stream_info(
        own: &mut Own,
        descriptor_type: DescriptorType,
        index: u16,
    ) -> atdecc::aem::StreamInfo {
        let mut payload = Vec::from(descriptor_type.0.to_be_bytes());
        payload.extend_from_slice(&index.to_be_bytes());
        let addressing = atdecc::aem::Addressing {
            target: own.entity_id(),
            controller: EntityId(0x1234),
            sequence_id: 4,
        };
        let mut out = [0; 64];
        let length = atdecc::aem::encode_command(
            addressing,
            atdecc::AemCommandType::GET_STREAM_INFO,
            &payload,
            &mut out,
        )
        .expect("the command encodes");
        own.handle_frame(Instant::from_nanos(0), CALLER, &out[..length]);
        std::iter::from_fn(|| own.poll_transmit())
            .find_map(|(_, bytes)| {
                let pdu = atdecc::AemPdu::decode(&bytes).ok()?;
                (pdu.command_type == atdecc::AemCommandType::GET_STREAM_INFO && !pdu.unsolicited)
                    .then(|| atdecc::aem::StreamInfo::decode(pdu.payload).ok())
                    .flatten()
            })
            .expect("answered")
    }

    /// Its Call output shows connected to controllers while the program running it reports a listener ready, and not once the call ends.
    #[test]
    fn it_reports_its_reservations() {
        use atdecc::aem::StreamInfoFlags;
        let mut own = Own::new("en0", MAC, "Mac mini");
        let call = OwnStream::Call.index();
        let connected = |own: &mut Own| {
            stream_info(own, DescriptorType::STREAM_OUTPUT, call)
                .flags
                .contains(StreamInfoFlags::CONNECTED)
        };
        assert!(!connected(&mut own));
        let mut reported = Reported::default();
        reported.outputs[usize::from(call)] = OutputReservation {
            ready_listeners: 1,
            registering: true,
        };
        own.report(&reported, false);
        assert!(connected(&mut own));
        own.report(&Reported::default(), false);
        assert!(!connected(&mut own));
    }

    #[test]
    fn the_input_takes_h264_first_then_mjpeg_then_raw() {
        let formats = input_formats();
        assert_eq!(formats.first(), Some(&cvf::h264_format()));
        assert_eq!(formats.len(), 1 + 2 * SIZES.len() + RAW_SIZES.len());
        assert!(formats.contains(&cvf::mjpeg_format(1, 1280, 720)));
    }

    #[test]
    fn it_advertises_and_its_outputs_are_addressed_once_maap_claims() {
        let mut own = Own::new("en0", MAC, "Mac mini");
        let start = Instant::from_nanos(0);
        own.start(start);
        assert_eq!(
            own.output(OwnStream::Video),
            None,
            "no address before MAAP claims one"
        );
        assert_eq!(own.output(OwnStream::Call), None);
        let (_, sent) = run(&mut own, start, 5);
        assert!(
            sent.iter()
                .any(|(_, bytes)| bytes.first() == Some(&subtype::ADP)),
            "it advertises"
        );
        assert!(
            sent.iter()
                .any(|(_, bytes)| bytes.first() == Some(&subtype::MAAP)),
            "MAAP probes"
        );
        let video = own
            .output(OwnStream::Video)
            .expect("MAAP claimed an address");
        assert_eq!(
            StreamId(video.stream_id),
            output_stream_id(MAC, OwnStream::Video)
        );
        assert_eq!(&video.destination.0[..3], &[0x91, 0xe0, 0xf0]);
        assert_eq!(video.format, cvf::h264_format());
        assert_eq!(
            video.transit,
            Duration::from_millis(50),
            "as avb-endpointd's video outputs"
        );
        assert_eq!(video.frame_size, 1500);
        let call = own
            .output(OwnStream::Call)
            .expect("MAAP claimed a second address");
        assert_eq!(
            StreamId(call.stream_id),
            output_stream_id(MAC, OwnStream::Call)
        );
        assert_eq!(&call.destination.0[..3], &[0x91, 0xe0, 0xf0]);
        assert_ne!(call.destination, video.destination);
        assert_eq!(call.format, StreamFormat(0x0205_0220_0080_c000));
        assert_eq!(
            call.transit,
            Duration::from_millis(12),
            "class B's default, as avb-endpointd's class B audio"
        );
        assert_eq!(
            call.frame_size, 120,
            "12 samples of 2 channels in 32 bits, and AVTP's 24 octets"
        );
        let told: Vec<OwnEvent> = std::iter::from_fn(|| own.poll_event()).collect();
        assert_eq!(
            told,
            vec![
                OwnEvent::Output(OwnStream::Video, Some(video)),
                OwnEvent::Output(OwnStream::Call, Some(call)),
            ],
            "each output is told once, as MAAP addresses it"
        );
    }

    #[test]
    fn the_output_is_declared_as_avb_endpointds_video_in_the_bridges_class_b() {
        let output = OwnOutput {
            stream_id: 0xd011_e597_f544_0000,
            destination: MacAddress([0x91, 0xe0, 0xf0, 0x00, 0x12, 0x34]),
            transit: Duration::from_millis(2),
            format: cvf::h264_format(),
            frame_size: OwnOutput::VIDEO_FRAME_SIZE,
            interval_frames: OwnOutput::INTERVAL_FRAMES,
        };
        let domain = Domain {
            class_id: 5,
            priority: 4,
            vlan_id: 3,
        };
        let declaration = output.declaration(domain);
        assert_eq!(declaration.stream_id, output.stream_id);
        assert_eq!(declaration.destination, output.destination);
        assert_eq!((declaration.vlan_id, declaration.priority), (3, 4));
        assert_eq!(
            (declaration.max_frame_size, declaration.max_interval_frames),
            (1500, 1)
        );
        assert!(declaration.rank, "not an emergency stream");
        assert_eq!(declaration.accumulated_latency, 125_000);
        assert_eq!(declaration.failure, None);
    }

    #[test]
    fn a_ring_is_answered_and_told_once_with_the_callers_name() {
        let mut own = Own::new("en0", MAC, "Mac mini");
        own.set_call(Some(CallSettings {
            name: "Mac mini".into(),
            app_open: true,
            previews: true,
        }));
        let start = Instant::from_nanos(0);
        own.start(start);
        let (now, _) = run(&mut own, start, 1);
        let probe = call_command(&own, CallMessageType::PROBE, 0, &[]);
        own.handle_frame(now, CALLER, &probe);
        assert_eq!(own.poll_event(), Some(OwnEvent::Probed));
        let mut name = [0u8; Ring::MAX_LEN];
        let length = Ring {
            name: "Desk",
            flags: RingFlags::PREVIEW_OK,
        }
        .encode(&mut name)
        .expect("the name encodes");
        let ring = call_command(&own, CallMessageType::RING, 7, &name[..length]);
        own.handle_frame(now, CALLER, &ring);
        let answered: Vec<_> = std::iter::from_fn(|| own.poll_transmit())
            .filter(|(to, bytes)| *to == CALLER && bytes.first() == Some(&subtype::AECP))
            .collect();
        assert_eq!(answered.len(), 2, "Probe and Ring are answered");
        let pdu = atdecc::aecp::VendorUniquePdu::decode(&answered[0].1).expect("a response");
        let probed = atdecc::call::CallMessage::from_pdu(&pdu).expect("a call message");
        let flags = atdecc::call::ProbeAnswer::decode(probed.data)
            .expect("an answer")
            .flags;
        assert!(flags.contains(atdecc::call::CallFlags::PREVIEW));
        assert_eq!(
            own.poll_event(),
            Some(OwnEvent::Ring {
                controller: EntityId(0x1234),
                source: CALLER,
                call_id: 7,
                name: "Desk".into(),
                flags: RingFlags::PREVIEW_OK,
            })
        );
        // The same Ring sent again, its answer lost, rings once.
        own.handle_frame(now, CALLER, &ring);
        assert_eq!(own.poll_event(), None);
    }

    #[test]
    fn its_advertisement_names_the_grandmaster_and_it_says_it_goes() {
        const GRANDMASTER: u64 = 0x8c1f_64ff_fe36_c110;
        let mut own = Own::new("en0", MAC, "Mac mini");
        let start = Instant::from_nanos(0);
        own.start(start);
        let (now, _) = run(&mut own, start, 1);
        own.set_grandmaster(now, Some(GRANDMASTER));
        let (_, sent) = run(&mut own, now, 1);
        let named = sent.iter().any(|(_, bytes)| {
            bytes.first() == Some(&subtype::ADP)
                && bytes
                    .windows(8)
                    .any(|octets| octets == GRANDMASTER.to_be_bytes())
        });
        assert!(named, "ADP carries the grandmaster");
        own.depart();
        let departing = std::iter::from_fn(|| own.poll_transmit())
            .any(|(_, bytes)| bytes.first() == Some(&subtype::ADP));
        assert!(departing, "it says it departs");
    }
}
