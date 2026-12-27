//! The running endpoints: one thread taking frames from the sockets and
//! gptpd's state, driving each entity and the MSRP and MVRP participants,
//! and starting and stopping the streams as reservations come and go.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, PoisonError, Weak};
use std::time::SystemTime;
use std::time::{Duration, Instant as Clock};

use atdecc::acmp::{AcmpFlags, AcmpMessageType, AcmpStatus, Acmpdu};
use atdecc::controller::{CommandId, Outcome, Refusal as CommandRefusal};
use atdecc::entity::{
    ClockQuality, EndpointModel, Entity, EntityEvent, InputBinding, InputReservation,
    OutputReservation, StreamModel, UNADDRESSED,
};
use atdecc::lite::{FallbackReason, LiteFlags, LiteStatus, PtpProfile};
use atdecc::maap::{self, Maap, MaapEvent};
use atdecc::stream_format::{FormatKind, StreamFormat};
use atdecc::{
    ADP_ACMP_MULTICAST, ClockIdentity, EntityId, EntityModelId, Instant, MacAddress, StreamId,
};
use avb_mrp::Registration;
use avb_mrp::msrp::{self, Domain, ListenerState, TalkerDeclaration, TalkerFailure};
use avb_mrp::sharing::{self as sharing_protocol, Hello, Mode, Notice, Refusal, Request};
use avb_net::Socket;
use avb_net::stream::FrameSender;
use avb_stream::audio::{Blocks, SharedBuffer, Sink, Source};
use avb_stream::formats;
use avb_stream::{
    GroupConfig, GroupListener, GroupStream, GroupTalker, ListenerConfig, ListenerGroup,
    ListenerStats, MediaClock, RecoveredClock, TalkerGroup, TalkerStats,
};

use avb_pipewire::{CameraSpec, DeviceSpec, VirtualAudio, VirtualDevice};

use crate::config::{
    Config, DescriptorName, Direction, EndpointConfig, LiteChoice, MOST_STREAMS, PoolStream,
    SrClass, StreamConfig, binding_text, bound_stream_text,
};
use crate::connections::{Action, Connections, RELEASE, Seen};
use crate::devices::{self, FoundStream, RemoteStream, Way};
use crate::discovery::Discovery;
use crate::gptp;
use crate::lite::{self, Declared};
use crate::meters::{self, Meters, StreamMeter};
use crate::model::Identity;
use crate::port::{Port, VLAN};
use crate::profile;
use crate::ring::serve::{Answer, Binds, Request as AppRequest, Ring, Rings, Server as RingServer};
use crate::ring::{
    AppAnswer, AppAsk, AppEntity, AppStream, Asked, NetEntity, Remote, Settled, StreamRef,
};
use crate::shaper::{self, Shaper};
use crate::sharing::{self, Server, Sharers};
use crate::signal;
use crate::status::{
    Blocked, ClockStatus, DaemonStatus, EndpointStatus, Setup, SharerStatus, StreamStatus,
    TalkerStatus, status_path,
};
use crate::video::{self, CameraFeed, VideoCount, VideoDump};

mod cameras;
use crate::watch::{self, Watch};
use crate::{DEVICE_MODELS, entity_id};

/// The revision of every device's model, in its hash.
const MODEL_REVISION: u8 = 9;
/// The generic model's vendor logo, for an entity whose own model is not
/// found: Scramble Tools' square white logo on a black circle, at 128
/// pixels, as the entity model IDs are in Scramble Tools' block.
pub const VENDOR_LOGO: &[u8] = include_bytes!("../data/scramble-vendor.png");

/// The identity of an entity that names no model, or whose model is not
/// found or cannot be used.
fn generic_identity() -> Identity {
    Identity {
        vendor_name: "Scramble Tools".into(),
        model_name: "avb-endpointd entity".into(),
        firmware_version: env!("CARGO_PKG_VERSION").into(),
        logo: None,
        vendor_logo: Some(VENDOR_LOGO.to_vec()),
    }
}

/// The identity an entity shows, and whether it is the generic one: its
/// model's, with the daemon's version where the model gives none.
fn identity_of(entity: &str, model: Option<&str>) -> (Identity, bool) {
    let Some(model) = model else {
        return (generic_identity(), true);
    };
    match Identity::find(model) {
        Ok(mut identity) => {
            if identity.firmware_version.is_empty() {
                identity.firmware_version = env!("CARGO_PKG_VERSION").into();
            }
            (identity, false)
        }
        Err(error) => {
            log(format!(
                "{entity}: model {model}: {error}; it shows the generic model"
            ));
            (generic_identity(), true)
        }
    }
}
/// How long after the last MRP from another participant on the port it
/// is still reported.
const FOREIGN_MRP_QUIET: Duration = Duration::from_secs(30);
/// How long after starting the participant sends LeaveAll: by then a
/// program that ran its own participant on the port has handed its
/// declarations back, which go out with it, and the bridge declares its
/// own again within a JoinTime, where this participant would otherwise
/// hear of no talker until the bridge's next LeaveAll, up to 10 s later.
const TAKE_OVER: Duration = Duration::from_millis(2500);
/// How long after starting, and after a program that takes its
/// declarations over says hello, MRP from this computer's address is
/// taken for that program's own participant, which stops as it hands the
/// port back, rather than warned of as another's.
const HANDING_BACK: Duration = Duration::from_secs(3);
/// The latency a talker declares for itself, in nanoseconds.
const TALKER_LATENCY: u32 = 125_000;
/// How often the streams' counters are logged, and an analyzed input's
/// findings so far.
const REPORT: Duration = Duration::from_secs(30);
const RUN_SAID: Duration = Duration::from_secs(10);
/// How long an analyzed input's run goes on once its listener stopped,
/// for its last frames to be analyzed.
const RUN_TAIL: Duration = Duration::from_millis(50);
/// How long a talker whose format changed waits with its declaration
/// withdrawn before declaring again on the same stream ID.
const REDECLARE: Duration = Duration::from_secs(2);
/// A talker whose stream grew, or with `new_stream_id_on_change` whose
/// reservation changed at all, and that can't take another stream ID,
/// waits longer: a bridge keeps the old value while any registration of
/// the stream lasts, such as the listeners' it let go only moments ago,
/// and polices or queues the new stream by it. The MOTU switch kept a
/// stream that went from class A to B in class A for over an hour, under
/// a declaration made again 2 s after the Leave. A program's talker that
/// grew waits the same. It declares the new once the bridge has sent two
/// LeaveAlls since, and the longest LeaveTime a bridge takes more, or
/// after the longest this takes where the bridge sends none.
const GROWN_LEAVE_ALLS: u32 = 2;
/// The stream IDs each output takes turns with as it grows, or as its
/// reservation changes, a bridge holding nothing of a stream new to it;
/// one given up within [`GROWN_MOST`] is taken again only after the wait.
const GENERATIONS: u8 = 4;
const GROWN_AFTER: Duration = Duration::from_secs(1);
const GROWN_MOST: Duration = Duration::from_secs(32);

/// The fewest stream addresses MAAP claims, so talkers added while the
/// daemon runs take theirs from the same block.
const MAAP_BLOCK: u16 = 32;
/// AVB Lite's media priority (profile 7), the unicast copies a talker
/// sends before it falls back to multicast, how often CVU SRP declarations
/// AVB Lite's priority for streams and CVU SRP, and the broadcast
/// address talkers declare to.
const LITE_PRIORITY: u8 = 5;
const BROADCAST: MacAddress = MacAddress([0xff; 6]);
/// The unicast fan-out the profile recommends.
const FANOUT: u8 = 5;
/// CVU SRP's timing, MRP's (IEEE 802.1Q-2022, Table 10-7) as the AVB Lite
/// profile carries it over: a declaration goes out twice, JoinTime
/// apart; a withdrawn one lasts LeaveTime more; all are sent again every
/// LeaveAllTime and up to half as much again; and one not sent again
/// within 1.5 LeaveAllTime and LeaveTime is gone.
const JOIN_TIME: Duration = Duration::from_millis(200);
const LEAVE_TIME: Duration = Duration::from_millis(800);
const LEAVE_ALL_TIME: Duration = Duration::from_secs(10);
const AGE_OUT: Duration = Duration::from_secs(16);
/// MSRP failure codes a talker refuses a listener with (IEEE 802.1Q-2022,
/// Table 46-15): its link is full, or it serves as many listeners as it
/// can.
const FAILURE_BANDWIDTH: u8 = 1;
const FAILURE_RESOURCES: u8 = 2;
/// An AVB_INTERFACE's counters by their place in GET_COUNTERS (Milan
/// 1.3, 5.4.2.25): the link coming up and going down, and the grandmaster
/// changing.
const LINK_UP: usize = 0;
const LINK_DOWN: usize = 1;
const GPTP_GM_CHANGED: usize = 5;
/// The least time between runs of the link unit, which renegotiates the
/// link each time.
const LINK_AGAIN: Duration = Duration::from_secs(600);
/// How long after the link unit was refused it is tried again.
const LINK_RETRY: Duration = Duration::from_secs(120);
/// How long the link unit has before the daemon looks again, the link
/// having gone down and up.
const LINK_SETTLE: Duration = Duration::from_secs(15);
/// How many PTP frames in a row from others carrying the driver's time
/// stamp make the daemon restart the interface: 2 s of Sync and Follow_Up.
const STAMPED_RUN: u32 = 16;
/// How long gptpd has to answer for the interface before the daemon
/// starts its unit: a few of the gPTP watch's turns.
const GPTPD_WAIT: Duration = Duration::from_secs(8);
/// The least time between tries at starting gptpd's unit where none
/// answers.
const GPTPD_AGAIN: Duration = Duration::from_secs(120);
/// How long after starting gptpd's unit the status says gptpd is
/// starting, should it not answer before.
const GPTPD_ANSWER: Duration = Duration::from_secs(10);
/// How long the entities wait, having asked for their IDs with ADP, for
/// another program here to answer before they advertise: an entity
/// answers ENTITY_DISCOVER within half a second.
const ASK_FIRST: Duration = Duration::from_millis(1500);
/// How far the last Sync may stand from gptpd's mapping, in nanoseconds,
/// before the daemon holds the time out of sync: far past what a clock's
/// wander gives, well short of what a stream's presentation times bear.
const OFF_SYNC: u64 = 1_000_000;
/// How often the daemon looks whether an app asks for the meters.
const METERS_LOOK: Duration = Duration::from_millis(500);
/// How long an app's bind of an output waits for the daemon's controller
/// to find the listener, as it does when the bind started it: an entity
/// answers ENTITY_DISCOVER within half a second, its descriptors read
/// after.
const FIND_LISTENER: Duration = Duration::from_secs(3);

/// What the sockets and gptpd hand the runtime.
enum Input {
    /// From where, whether sent to a group address rather than to this
    /// computer, and the frame.
    Avtp(MacAddress, bool, Vec<u8>),
    Ptp(MacAddress, Vec<u8>),
    /// From where, and the frame.
    Msrp(MacAddress, Vec<u8>),
    Mvrp(MacAddress, Vec<u8>),
    Gptp(Option<gptp::Status>),
    Link(profile::Link),
    /// Another program on this computer came to share the port's MRP
    /// participant, by its connection; asked it something; or went.
    SharerOpened(u64, sharing::Writer),
    SharerAsked(u64, Request),
    SharerClosed(u64),
    /// The configuration file was written, replaced, made or removed.
    ConfigTouched,
    /// An app asked on the app socket to bind or unbind one of the
    /// entities' streams, or what one is bound to, with its answer.
    AppAsked(Asked, Answer),
    /// An app asked on the app socket for its own entity, or to remove
    /// it, or for the network's entities, or to watch them.
    AppAsk(AppAsk, Answer),
}

/// An app's ask for its entity, answered once the entity runs with the
/// streams asked and their rings.
struct EntityWaiting {
    until: Duration,
    app: String,
    asked: Vec<AppStream>,
    answer: Answer,
}

/// How long an app's entity has to start before its ask is refused.
const ENTITY_WAIT: Duration = Duration::from_secs(10);

/// How often apps watching the network are told what changed, at most.
const TELL_NETWORK_EVERY: Duration = Duration::from_millis(100);

/// What apps watching the network are told, from what they were told
/// to what was read since: those new, changed and gone.
fn net_events(told: &BTreeMap<u64, NetEntity>, read: &BTreeMap<u64, NetEntity>) -> Vec<AppAnswer> {
    let mut events: Vec<AppAnswer> = read
        .iter()
        .filter_map(|(id, entity)| match told.get(id) {
            None => Some(AppAnswer::Arrived(entity.clone())),
            Some(before) if before != entity => Some(AppAnswer::Changed(entity.clone())),
            Some(_) => None,
        })
        .collect();
    events.extend(
        told.keys()
            .filter(|id| !read.contains_key(id))
            .map(|&entity_id| AppAnswer::Departed { entity_id }),
    );
    events
}

/// Milan's media clock stream format: CRF, an audio sample clock at
/// 48 kHz, a timestamp each 96 samples, one a frame.
const MEDIA_CLOCK: StreamFormat = StreamFormat(0x0410_6001_0000_bb80);

/// Whether two formats pack samples alike, whatever their channels.
fn same_packing(one: StreamFormat, other: StreamFormat) -> bool {
    match (one.kind(), other.kind()) {
        (FormatKind::Aaf(one), FormatKind::Aaf(other)) => {
            (
                one.nsr,
                one.sample_format,
                one.bit_depth,
                one.samples_per_frame,
            ) == (
                other.nsr,
                other.sample_format,
                other.bit_depth,
                other.samples_per_frame,
            )
        }
        (FormatKind::Iec61883_6(one), FormatKind::Iec61883_6(other)) => {
            (one.packing, one.sfc) == (other.packing, other.sfc)
        }
        _ => false,
    }
}

/// The stream a talker's output sends.
fn output_stream(mac: MacAddress, instance: u8, index: u16) -> StreamId {
    StreamId::new(mac, (u16::from(instance) << 8) | index)
}

/// A stream an output that grew, or whose reservation changed, goes on
/// as: its ID in another of four generations, in the two bits its index,
/// under 64, leaves.
fn stream_generation(stream: StreamId, generation: u8) -> StreamId {
    StreamId((stream.0 & !0xc0) | (u64::from(generation % GENERATIONS) << 6))
}

/// An output's place among its entity's stream IDs, whatever its generation.
fn stream_place(stream: StreamId) -> u8 {
    stream.0 as u8 & !0xc0
}

/// The last octet of each output's stream ID, from the ones kept: an output without one, or with another's, takes its index or the first place free.
fn stream_numbers(kept: &[Option<u8>]) -> Vec<u8> {
    let mut taken = [false; MOST_STREAMS];
    let mut numbers: Vec<Option<u8>> = kept
        .iter()
        .map(|kept| {
            kept.filter(|number| !std::mem::replace(&mut taken[usize::from(number & !0xc0)], true))
        })
        .collect();
    for (index, number) in numbers.iter_mut().enumerate() {
        if number.is_some() {
            continue;
        }
        let place = Some(index)
            .filter(|&index| taken.get(index) == Some(&false))
            .or_else(|| taken.iter().position(|taken| !taken))
            .unwrap_or(index);
        if let Some(taken) = taken.get_mut(place) {
            *taken = true;
        }
        *number = Some(place as u8);
    }
    numbers.into_iter().flatten().collect()
}

/// What a bridge reserves for a stream from its Talker Advertise: its
/// frame size, its frames each interval and its class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reservation {
    max_frame_size: u16,
    max_interval_frames: u16,
    class_b: bool,
    priority: u8,
    vlan_id: u16,
}

impl Reservation {
    fn of(declaration: &TalkerDeclaration, class_b: bool) -> Self {
        Reservation {
            max_frame_size: declaration.max_frame_size,
            max_interval_frames: declaration.max_interval_frames,
            class_b,
            priority: declaration.priority,
            vlan_id: declaration.vlan_id,
        }
    }

    /// The bandwidth it asks for, in octets a second: its frames on the
    /// wire each interval of its class.
    fn bandwidth(self) -> u64 {
        msrp::wire_octets(self.max_frame_size) * self.frames()
    }

    /// The frames it asks for each second.
    fn frames(self) -> u64 {
        let intervals = if self.class_b { 4000 } else { 8000 };
        u64::from(self.max_interval_frames) * intervals
    }

    /// Whether a talker that declared this and now declares `now`
    /// goes on under another stream ID: where its stream grew, which a
    /// bridge polices to the old frame size; or, `any_change`, where it
    /// asks a bridge for anything else, smaller or in another class too,
    /// which a bridge may keep for the stream ID as it was.
    fn moves_for(self, now: Reservation, any_change: bool) -> bool {
        if any_change {
            now != self
        } else {
            now.bandwidth() > self.bandwidth()
        }
    }

    /// What the log says moved a talker on.
    fn why(any_change: bool) -> &'static str {
        if any_change {
            "the stream's reservation changed"
        } else {
            "the stream grew"
        }
    }
}

/// What a bridge may still hold of an output that went away.
#[derive(Debug, Clone, Copy)]
struct Retired {
    generation: u8,
    given_up: [Option<Duration>; GENERATIONS as usize],
    declared: TalkerDeclaration,
    class_b: bool,
}

impl Retired {
    /// Whether `declaration` asks a bridge for what this declared, its stream ID aside.
    fn declared_as(&self, declaration: &TalkerDeclaration) -> bool {
        let first_value = |declared: &TalkerDeclaration| {
            (
                declared.destination,
                declared.vlan_id,
                declared.max_frame_size,
                declared.max_interval_frames,
                declared.priority,
                declared.rank,
                declared.accumulated_latency,
            )
        };
        first_value(&self.declared) == first_value(declaration)
    }

    /// The generation for a stream new at its index, and whether it waits for the bridge.
    fn next_for(&self, declaration: &TalkerDeclaration, since: Duration) -> (u8, bool) {
        if self.declared_as(declaration) {
            return (self.generation, false);
        }
        (1..GENERATIONS)
            .map(|step| (self.generation + step) % GENERATIONS)
            .find(|&generation| {
                self.given_up[usize::from(generation)].is_none_or(|at| since >= at + GROWN_MOST)
            })
            .map_or((self.generation, true), |generation| (generation, false))
    }

    /// When a stream going on under `generation` here may declare, or `None` for at once.
    fn declare_after(&self, generation: u8, since: Duration) -> Option<Duration> {
        (generation != self.generation)
            .then(|| self.given_up[usize::from(self.generation)].unwrap_or(since) + REDECLARE)
    }

    /// Whether a bridge may still hold anything of it.
    fn lasts(&self, since: Duration) -> bool {
        self.given_up
            .iter()
            .flatten()
            .any(|&at| since < at + GROWN_MOST)
    }
}

/// When an output declares after a change to the file: now, or later if it was already waiting.
fn declare_now_or_later(waiting: Option<Duration>, since: Duration) -> Option<Duration> {
    Some(waiting.map_or(since, |at| at.max(since)))
}

/// A talker output: its endpoint, and its index there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Out(usize, u16);

/// A listener input: its endpoint, and its index there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct In(usize, u16);

/// A stream whose `wake` names an app to wake.
#[derive(Debug, Clone, Copy)]
enum Waking {
    Input(In),
    Output(Out),
}

impl Waking {
    fn key(self) -> (usize, u16, bool) {
        match self {
            Self::Input(input) => (input.0, input.1, false),
            Self::Output(out) => (out.0, out.1, true),
        }
    }
}

/// What runs for one of an endpoint's stream outputs.
#[derive(Default)]
struct OutputState {
    /// Its stream in the endpoint's group, while it sends.
    talker: Option<GroupTalker>,
    /// What keeps its talker from its audio device, while it sends: the
    /// device not opening as it started, or its stream stopping after, as
    /// the device going away. It sends silence meanwhile.
    audio_error: Option<String>,
    /// The virtual audio device apps play into for it, where it has one.
    device: Option<VirtualDevice>,
    /// For a pool talker, the network device whose audio it sends while
    /// the daemon connects it to that device's listener.
    pool_source: Option<SharedBuffer>,
    /// Its test tones, where it sends them.
    tones: Option<signal::Tones>,
    /// The ring an app gives its audio through, where its audio is an
    /// app's.
    ring: Option<Arc<Ring>>,
    /// Its place in the MAAP block, kept while it runs, so endpoints
    /// coming and going leave its stream's address as it is.
    slot: u16,
    /// When a talker whose stream changed declares it again.
    redeclare_at: Option<Duration>,
    /// When it last withdrew its declaration.
    withdrawn_at: Option<Duration>,
    /// The reservation it last declared, as a bridge may still keep it;
    /// and while a stream whose reservation changed waits, the bridge's
    /// Talker LeaveAlls heard by when it withdrew.
    declared: Option<Reservation>,
    changed_from: Option<u32>,
    /// Which of its stream IDs it sends, and when it last gave up each.
    generation: u8,
    given_up: [Option<Duration>; GENERATIONS as usize],
    /// In AVB Lite, where its copies go and whom it refuses.
    lite: LiteTalker,
    /// The capture lag its AUDIO_CLUSTER last stated, in ns; and the capture-to-coded time its camera's VIDEO_CLUSTERs last allowed.
    stated_latency: Option<u32>,
    stated_coding: Option<Duration>,
    /// For a video output, the listeners ready for its stream, which its
    /// app sends while there are any; and whether a bridge said it can't
    /// carry the stream to one.
    app_ready: u16,
    app_failed: bool,
    /// For a video output sending a camera, its capture while it sends, and what it says of itself.
    capture: Option<crate::capture::Capture>,
    capture_shared: Arc<crate::capture::Shared>,
    /// The camera showing this computer what it sends, with its PipeWire node name, while it has a capture.
    self_view: Option<(String, avb_pipewire::VirtualCamera)>,
    /// Whether that camera was tried since it had a capture, so a failure is said once.
    self_view_tried: bool,
    /// For the Mic output, whether its running talker reads the microphone, as it does only while on.
    mic_open: bool,
    /// For a coded video output, whether it went on at one frame each interval, as a listener's reservation failed with more (BV-60).
    one_frame: bool,
}

/// A camera on this computer as last listed.
struct LocalCameraSeen {
    path: PathBuf,
    camera: crate::v4l2::Camera,
    identity: String,
}

/// The bus check of an app holding a camera on: the answers read, and how many in a row said it's gone.
#[derive(Default)]
struct HolderWatch {
    watch: crate::wake::AppWatch,
    answers: u32,
    gone_in_a_row: u8,
}

/// A talker here in AVB Lite, ours or a program's: where its copies go,
/// whether its stream went multicast, when its frames move there, and the
/// listeners it refuses, with the failure code each has.
#[derive(Default)]
struct LiteTalker {
    copies: Vec<MacAddress>,
    escalated: bool,
    escalate_at: Option<Duration>,
    refused: HashMap<MacAddress, u8>,
}

impl LiteTalker {
    /// Moves its copies to `ready`, or for them to `multicast` where it
    /// escalates: the declaration first and the frames JoinTime later to
    /// escalate, the frames first and the declaration after to go back
    /// (profile 6). The copies to send now, and whether its declaration
    /// changed.
    fn step(
        &mut self,
        since: Duration,
        escalate: bool,
        ready: &[MacAddress],
        multicast: MacAddress,
    ) -> (Vec<MacAddress>, bool) {
        let mut announce = false;
        let copies = if escalate {
            if !self.escalated {
                self.escalated = true;
                self.escalate_at = Some(since + JOIN_TIME);
                announce = true;
            }
            match self.escalate_at {
                Some(at) if since < at => self.copies.clone(),
                _ => {
                    self.escalate_at = None;
                    if ready.is_empty() {
                        Vec::new()
                    } else {
                        vec![multicast]
                    }
                }
            }
        } else {
            if self.escalated {
                self.escalated = false;
                self.escalate_at = None;
                announce = true;
            }
            ready.to_vec()
        };
        (copies, announce)
    }
}

/// What takes an input's stream while it listens.
enum Listening {
    /// An audio or media clock stream, on the endpoint's listening thread.
    Audio(GroupListener),
    /// A video stream's frames, counted on a thread of its own.
    Video(VideoCount),
    /// A video stream's MJPEG pictures, shown on a PipeWire camera.
    Camera(CameraFeed),
    /// A video stream's pictures, written to a file.
    Dump(VideoDump),
}

impl Listening {
    fn stats(&self) -> ListenerStats {
        match self {
            Listening::Audio(listener) => listener.stats(),
            Listening::Video(counting) => counting.stats(),
            Listening::Camera(feed) => feed.stats(),
            Listening::Dump(dump) => dump.stats(),
        }
    }

    /// The loudest sample since last asked; video has none.
    fn take_peak(&self) -> f32 {
        match self {
            Listening::Audio(listener) => listener.take_peak(),
            Listening::Video(_) | Listening::Camera(_) | Listening::Dump(_) => 0.0,
        }
    }

    fn take_peaks(&self) -> [f32; 2] {
        match self {
            Listening::Audio(listener) => listener.take_peaks(),
            Listening::Video(_) | Listening::Camera(_) | Listening::Dump(_) => [0.0; 2],
        }
    }
}

/// What runs for one of an endpoint's stream inputs.
#[derive(Default)]
struct InputState {
    /// What takes its stream, while it listens.
    listener: Option<Listening>,
    /// What keeps its listener from its audio device, while it listens:
    /// the device not opening as it started, or its stream stopping after,
    /// as the device going away. It plays nowhere meanwhile.
    audio_error: Option<String>,
    /// The virtual audio device apps record it from, where it has one.
    device: Option<VirtualDevice>,
    /// For a pool listener, the network device it fills while the daemon
    /// binds it to that device's talker, as wide as the device.
    pool_sink: Option<SharedBuffer>,
    /// The ring an app takes its audio through, where its audio is an
    /// app's.
    ring: Option<Arc<Ring>>,
    /// Its listening while its audio is analyzed.
    run: Option<signal::Run>,
    /// The stream it was last counted among the listeners of.
    counted: Option<u64>,
    /// The stream its listener's thread takes.
    listening_to: Option<atdecc::entity::ProbedStream>,
    /// The clock its stream carries, which the entity's talkers follow
    /// while it is the clock source.
    recovered: RecoveredClock,
    /// The counters its entity was last given.
    counters: [u32; 32],
}

/// One of this computer's entities: a talker, a listener, or a device
/// with any number of stream outputs and inputs.
struct Endpoint {
    config: EndpointConfig,
    entity: Entity,
    /// It shows the generic model.
    generic_model: bool,
    /// Its streams as configured, then the default entity's pool streams,
    /// which the file does not list, and where each output's and input's
    /// is among them.
    streams: Vec<StreamConfig>,
    /// How many of the streams the file lists, ahead of the pool's.
    configured: usize,
    out_streams: Vec<usize>,
    in_streams: Vec<usize>,
    /// The thread every output sends from, and the one every input takes
    /// its stream on, while one does: their streams hold them.
    group: Weak<TalkerGroup>,
    listening: Weak<ListenerGroup>,
    outputs: Vec<OutputState>,
    inputs: Vec<InputState>,
    /// Its place in the configuration's list.
    place: usize,
    /// Whether its clock domain is locked to its clock source, and how
    /// often it locked and unlocked, as its counters say.
    clock_locked: bool,
    clock_locks: u32,
    clock_unlocks: u32,
    /// Whether the app that shows its calls is open, as the session bus
    /// last said, and when the bus was last asked.
    call_app: crate::wake::AppWatch,
    call_checked: Option<std::time::Instant>,
    /// Whether that app has left the bus while its call output is unmuted.
    call_gone: CallAppGone,
}

/// The least time between two askings of the session bus whether an
/// entity's call app is open.
const CALL_APP_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a video input of an entity that takes calls waits before it wakes its app, for a call to bind Call too.
const VIDEO_WAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the app taking an entity's calls has left the session bus
/// while its call output is unmuted, as the bus's answers since say, so
/// the daemon mutes the output where the app died mid-call (plaa,
/// 2026-12-06): no microphone is heard but in a call the app answered.
/// A check the bus doesn't answer counts as an answer saying the app is
/// gone (John, 2026-12-07, "Mute it").
#[derive(Debug, Default)]
struct CallAppGone {
    /// Whether the output was unmuted at the last look.
    watching: bool,
    /// The bus's answers counted, so only a new one counts.
    seen: u32,
    /// Looks in a row at which the bus said the app's name has no owner,
    /// or didn't answer.
    missed: u8,
    /// Whether an answer since the daemon started said it has one.
    owned: bool,
}

/// Why an entity's call app counts as gone from the session bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppGone {
    /// The bus said its name has no owner.
    NoOwner,
    /// The bus gave no answer: none it could give, or none in the time
    /// between two looks.
    NoAnswer,
}

impl CallAppGone {
    /// Takes the bus's latest answer `open`, its `answers` so far, and
    /// whether a check asked a look or more ago is `overdue`, at a look
    /// while the call output is `unmuted` or not: why to mute it, if it
    /// is to be. Only looks since the output was last seen unmuted count:
    /// one with a new answer saying the name has no owner, or with none
    /// where one is overdue, or with one the bus couldn't give, is a
    /// miss; one with a new answer saying it has one starts the count
    /// again. Two misses in a row mute it, or the first where no answer
    /// since the daemon started said the name had an owner.
    fn look(
        &mut self,
        unmuted: bool,
        open: crate::wake::AppOpen,
        answers: u32,
        overdue: bool,
    ) -> Option<AppGone> {
        use crate::wake::AppOpen;
        if open == AppOpen::Open {
            self.owned = true;
        }
        if !unmuted {
            self.watching = false;
            return None;
        }
        if !self.watching {
            self.watching = true;
            self.seen = answers;
            self.missed = 0;
            return None;
        }
        let miss = if answers != self.seen {
            self.seen = answers;
            match open {
                AppOpen::Open => {
                    self.missed = 0;
                    return None;
                }
                AppOpen::Closed => AppGone::NoOwner,
                AppOpen::Unknown => AppGone::NoAnswer,
            }
        } else if overdue {
            AppGone::NoAnswer
        } else {
            return None;
        };
        self.missed = self.missed.saturating_add(1);
        (self.missed >= if self.owned { 2 } else { 1 }).then_some(miss)
    }
}

/// How an entity's `call` has it take calls, if it does: none, said why,
/// where its name or wake isn't one.
fn call_settings(config: &EndpointConfig) -> Option<atdecc::entity::CallSettings> {
    let call = config.call.as_ref()?;
    if let Err(error) = atdecc::call::check_name(&call.name) {
        log(format!("{}: takes no calls: {error}", config.name));
        return None;
    }
    if !matches!(
        crate::wake::Wake::parse(&call.wake),
        Some(crate::wake::Wake::DBus(_))
    ) {
        log(format!(
            "{}: takes no calls: wake = \"{}\" is no dbus:<bus name>",
            config.name, call.wake
        ));
        return None;
    }
    Some(atdecc::entity::CallSettings {
        name: call.name.clone(),
        app_open: false,
        previews: call.previews,
    })
}

/// The PipeWire node name of an entity's stream output or input `index`,
/// counted from 0 among those of its way: `avb-<entity ID>-out-<n>` or
/// `-in-<n>`, numbered from 1. It never changes, so WirePlumber puts an
/// app's stream back on its device after the daemon or PipeWire restarts,
/// and apps find the device by it.
/// The pool streams the default entity carries after its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Pools {
    /// Talkers for destinations.
    talkers: u8,
    /// Listeners for sources.
    listeners: u8,
    /// Video listeners for cameras.
    cameras: u8,
}

impl Pools {
    fn of(config: &Config) -> Self {
        Pools {
            talkers: config.talker_pool(),
            listeners: config.listener_pool(),
            cameras: config.camera_pool(),
        }
    }
}

impl From<(u8, u8)> for Pools {
    /// Talkers and listeners, and no cameras.
    fn from((talkers, listeners): (u8, u8)) -> Self {
        Pools {
            talkers,
            listeners,
            cameras: 0,
        }
    }
}

fn node_name(entity: u64, input: bool, index: usize) -> String {
    let way = if input { "in" } else { "out" };
    format!("avb-{entity:016x}-{way}-{}", index + 1)
}

/// A camera's PipeWire node name: its entity's ID and its input, counted
/// from 1.
fn camera_name(entity: u64, index: usize) -> String {
    format!("avb-{entity:016x}-camera-{}", index + 1)
}

/// The PipeWire node name of the camera showing what a camera output sends: its entity's ID and its output, counted from 1.
fn self_view_name(entity: u64, index: usize) -> String {
    format!("avb-{entity:016x}-self-{}", index + 1)
}

/// A device's entity model, one for its model's and its streams' every
/// static detail, as controllers keep a model's descriptors by its ID:
/// FNV-1a of the model's names and logos and of each stream's way,
/// channels and formats, in the low 24 bits. The firmware version stays
/// out, as controllers read it again at each enumeration, so a new
/// version of an app takes no new model.
/// A stream's name as its file gives it, or "Out 1", "In 1", "Media Clock Out 1" and on, numbered among the streams of its way and kind, where it gives none.
fn configured_name(streams: &[StreamConfig], place: usize) -> String {
    let stream = &streams[place];
    if !stream.name.is_empty() {
        return stream.name.clone();
    }
    let number = streams[..place]
        .iter()
        .filter(|other| {
            other.direction == stream.direction
                && other.clock == stream.clock
                && other.video == stream.video
        })
        .count()
        + 1;
    let way = if stream.direction == Direction::Out {
        "Out"
    } else {
        "In"
    };
    if stream.clock {
        format!("Media Clock {way} {number}")
    } else if stream.video {
        format!("Video {way} {number}")
    } else {
        format!("{way} {number}")
    }
}

/// The in-place settings an entity held back from a change takes from `wanted`: each of its streams `held` takes those of the stream at its place in `wanted` where that is the same stream, and keeps its own where not.
fn aligned(held: &[StreamConfig], wanted: &[StreamConfig]) -> Vec<StreamConfig> {
    held.iter()
        .enumerate()
        .map(|(at, held)| match wanted.get(at) {
            Some(wanted)
                if wanted.direction == held.direction
                    && wanted.name == held.name
                    && wanted.video == held.video
                    && wanted.clock == held.clock
                    && wanted.call == held.call
                    && wanted.mic_sharing == held.mic_sharing =>
            {
                wanted.clone()
            }
            _ => held.clone(),
        })
        .collect()
}

/// Whether a video output declared as `declared` goes on at one frame each interval, its listener's reservation having failed with none receiving it (BV-60): ready elsewhere, it keeps what it has.
fn falls_back(declared: Option<Reservation>, state: Option<ListenerState>) -> bool {
    state == Some(ListenerState::AskingFailed)
        && declared.is_some_and(|declared| declared.max_interval_frames > 1)
}

/// The AUDIO_UNIT an audio stream sits on: beside an entity's video, on
/// unit 0 with it, its Call sound and the Mic, which go with its pictures,
/// and every other stream on unit 1 (Basic Video BV-62).
fn audio_unit(stream: &StreamConfig, has_video: bool) -> u16 {
    u16::from(has_video && !stream.call && !stream.mic_sharing)
}

fn model_id(
    identity: &Identity,
    outputs: &[StreamModel],
    inputs: &[StreamModel],
    clusters: &[&[atdecc::entity::VideoCluster]],
) -> EntityModelId {
    let mut hash: u32 = 0x811c_9dc5;
    let mut take = |bytes: &[u8]| {
        for byte in bytes {
            hash = (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
        }
    };
    // The model's revision, for what the streams leave the same: 1 since
    // the inputs stopped being clock sources, 2 since the model name is
    // "triib entity" and media clock inputs are clock sources, 3 since
    // every input is, 4 since inputs' mappings are dynamic, 5 since
    // streams' classes follow their formats, 6 since it has a logo, 7
    // since its vendor has one too, 8 since its names and logos come from
    // its model, 9 since its inputs state their buffer length and its
    // class flags follow its formats. A class B output's formats come in
    // another order.
    take(&[MODEL_REVISION]);
    // Each with its length, so no two models' fields run together alike.
    for field in [
        identity.vendor_name.as_bytes(),
        identity.model_name.as_bytes(),
        identity.logo.as_deref().unwrap_or_default(),
        identity.vendor_logo.as_deref().unwrap_or_default(),
    ] {
        take(&(field.len() as u32).to_be_bytes());
        take(field);
    }
    for (way, streams) in [(0u8, outputs), (1, inputs)] {
        for stream in streams {
            take(&[way]);
            take(&stream.channels.to_be_bytes());
            for format in &stream.formats {
                take(&format.0.to_be_bytes());
            }
            if stream.unit != 0 {
                take(&[0xff]);
                take(&stream.unit.to_be_bytes());
            }
        }
    }
    // A camera's picture sizes and rates, which its modes give.
    for cluster in clusters.iter().copied().flatten() {
        take(&[cluster.format.0]);
        for (width, height) in &cluster.sizes {
            take(&width.to_be_bytes());
            take(&height.to_be_bytes());
        }
        for rate in &cluster.rates {
            take(&rate.to_be_bytes());
        }
    }
    EntityModelId(DEVICE_MODELS | u64::from(hash & 0x00ff_ffff))
}

impl Endpoint {
    /// Gives its streams back the max transit times and mappings
    /// controllers set before.
    fn restore_settings(&mut self) {
        for (at, place) in self.out_streams.iter().enumerate() {
            let stream = &self.streams[*place];
            // A video output's pictures take class B's longer way, and
            // its format no class of its own.
            let transit = stream
                .transit
                .or_else(|| stream.is_video_output().then_some(video::OUTPUT_TRANSIT));
            if let Some(nanoseconds) = transit {
                self.entity.restore_max_transit_time(at as u16, nanoseconds);
            }
        }
        for (at, place) in self.in_streams.iter().enumerate() {
            if let Some(mappings) = self.streams[*place].mapping_pairs() {
                self.entity.restore_input_mappings(at as u16, &mappings);
            }
        }
    }

    /// Goes on as `earlier`, the same entity whose streams changed: its
    /// `outputs` and `inputs` that run as before keep what they have, and
    /// controllers hear what changed, once it holds the settings they gave
    /// it (AVB Core §5.3).
    fn go_on_as(&mut self, now: Instant, earlier: &Entity, outputs: &[u16], inputs: &[u16]) {
        self.entity.take_over(now, earlier);
        self.entity.carry_streams(earlier, outputs, inputs);
        // Carried talkers keep their stream IDs.
        for &at in outputs {
            if let Some((stream_id, _)) = earlier.output_stream(at) {
                self.entity.set_output_stream_id(at, stream_id);
            }
        }
        self.restore_settings();
        self.entity.notify_changes(earlier);
    }

    /// Starts advertising, and binds its inputs again to what they were
    /// bound to.
    fn begin(&mut self, now: Instant) {
        self.restore_settings();
        self.entity.start(now);
        // Inputs bind again to what they were bound to, but those carried
        // over bound as they were.
        for input in 0..self.inputs.len() as u16 {
            if self.entity.input_binding(input).is_some() {
                continue;
            }
            if let Some((talker, output)) = self.in_config(input).bound_to() {
                self.entity.restore_binding(
                    now,
                    input,
                    InputBinding {
                        talker,
                        talker_unique_id: output,
                        controller: EntityId(0),
                        flags: AcmpFlags::empty(),
                    },
                );
                if let Some(stream) = self.in_config(input).bound_stream_id() {
                    self.entity.restore_bound_stream(input, stream);
                }
            }
        }
        log(format!(
            "entity {} as {}, {} out and {} in",
            self.config.name,
            self.entity.entity_id(),
            self.outputs.len(),
            self.inputs.len()
        ));
    }

    /// The entity `config` lists, with its model's identity.
    fn new(
        config: EndpointConfig,
        instance: u8,
        mac: MacAddress,
        interface: &str,
        clock: ClockIdentity,
        pools: impl Into<Pools>,
    ) -> Self {
        let (identity, generic) = identity_of(&config.name, config.model.as_deref());
        Self::with_identity(
            config,
            identity,
            generic,
            instance,
            mac,
            interface,
            clock,
            pools.into(),
        )
    }

    // The entry, its identity, where it runs, and the default's pools.
    #[allow(clippy::too_many_arguments)]
    fn with_identity(
        config: EndpointConfig,
        identity: Identity,
        generic_model: bool,
        instance: u8,
        mac: MacAddress,
        interface: &str,
        clock: ClockIdentity,
        pools: Pools,
    ) -> Self {
        let mut streams = config.stream_configs();
        // A video output offers the formats its app can send that a
        // listener here would read; MJPEG at 720p alone where it lists none.
        let cameras: Vec<Option<crate::capture::Camera>> = streams
            .iter()
            .map(|stream| {
                let device = stream
                    .capture_device()
                    .filter(|_| stream.is_video_output())?;
                Some(crate::capture::Camera::at(std::path::Path::new(device)))
            })
            .collect();
        let video_outputs: Vec<Vec<StreamFormat>> = streams
            .iter()
            .zip(&cameras)
            .map(|(stream, camera)| {
                if !stream.is_video_output() {
                    return Vec::new();
                }
                if let Some(camera) = camera {
                    return crate::capture::output_offers(camera, &stream.formats);
                }
                let (offered, refused) = video::output_formats(&stream.offered_formats());
                for format in refused {
                    log(format!(
                        "{}: {} doesn't offer {:#018x}: no H.264, nor MJPEG of a size",
                        config.name, stream.name, format.0
                    ));
                }
                offered
            })
            .collect();
        let configured = streams.len();
        // The default entity carries the pools after its own streams: a
        // talker for each destination an app plays into at once, a
        // listener for each source an app records from, and a video
        // listener for each camera an app shows.
        if config.is_default {
            streams.extend(
                (1..=usize::from(pools.talkers))
                    .map(|number| StreamConfig::pool(Direction::Out, number)),
            );
            streams.extend(
                (1..=usize::from(pools.listeners))
                    .map(|number| StreamConfig::pool(Direction::In, number)),
            );
            streams.extend((1..=usize::from(pools.cameras)).map(StreamConfig::camera_pool));
            // The names controllers gave them, which no stream in the file
            // holds.
            for place in configured..streams.len() {
                streams[place].label = PoolStream::at(&streams, place)
                    .and_then(|pool| DescriptorName::of_pool(&config.names, pool))
                    .map(str::to_owned);
            }
        }
        // Each direction's streams in the file's order, video after the
        // rest, the pools included, and the Mic output last: a video input
        // or the Mic output added to the default entity moves no stream
        // that controllers may have bound by index.
        let place_of = |direction| {
            let mut places = streams
                .iter()
                .enumerate()
                .filter(|(_, stream)| stream.direction == direction)
                .map(|(place, _)| place)
                .collect::<Vec<usize>>();
            places.sort_by_key(|&place| (streams[place].mic_sharing, streams[place].video));
            places
        };
        let (out_streams, in_streams) = (place_of(Direction::Out), place_of(Direction::In));
        let has_video = streams.iter().any(|stream| stream.video);
        // Stream k of a direction: its name, and the format chosen last,
        // with the channels it has now; a media clock's one format.
        let model = |direction: Direction, place: usize| {
            let stream = &streams[place];
            let output = direction == Direction::Out;
            let name = stream
                .label
                .clone()
                .unwrap_or_else(|| configured_name(&streams, place));
            if stream.clock {
                return StreamModel {
                    name,
                    formats: vec![MEDIA_CLOCK],
                    current_format: MEDIA_CLOCK,
                    channels: 0,
                    unit: 0,
                };
            }
            if stream.video {
                let formats = match video_outputs.get(place) {
                    Some(offered) if output => offered.clone(),
                    _ => video::formats(),
                };
                let current_format = stream
                    .stream_format()
                    .filter(|wanted| formats.contains(wanted))
                    .unwrap_or(formats[0]);
                return StreamModel {
                    name,
                    formats,
                    current_format,
                    channels: 0,
                    unit: 0,
                };
            }
            // As many as six samples of each fit in one Ethernet frame,
            // at 48 kHz; the higher rates take the profiles' smaller
            // sizes. A class B output starts in class B's own formats,
            // as the format decides the class.
            let channels = stream.channels.clamp(1, 60);
            let class_b = output && stream.class == SrClass::B;
            // A call's streams go in class B alone, both ways: a Mac's own
            // AVB takes class A AAF to itself, where no app hears it. A
            // call stream that kept a class A format comes back in class
            // B's of its size.
            // A pool stream's formats are up-to formats, so it takes a
            // remote stream's current format at any count of channels up
            // to its own, rather than the remote stream being set to one.
            let pool = stream.is_pool();
            let formats: Vec<StreamFormat> = if pool {
                formats::offered(channels, class_b)
                    .into_iter()
                    .map(devices::up_to)
                    .collect()
            } else if stream.call {
                formats::offered(channels, true)
                    .into_iter()
                    .filter(|format| format.is_class_b())
                    .collect()
            } else {
                formats::offered(channels, class_b)
            };
            // A pool stream's current format is never an up-to one.
            let settle = |format| if pool { devices::exact(format) } else { format };
            // The format chosen last, as offered or adapted from an up-to
            // format offered, or, where the stream's channels changed
            // since, its packing at the channels it has now.
            let current_format = stream
                .stream_format()
                .and_then(|wanted| {
                    let admitted = formats.iter().any(|entry| entry.admits(wanted));
                    admitted.then_some(wanted).or_else(|| {
                        formats
                            .iter()
                            .copied()
                            .find(|offered| same_packing(*offered, wanted))
                            .map(settle)
                    })
                })
                .unwrap_or_else(|| settle(formats[0]));
            StreamModel {
                name,
                current_format,
                formats,
                channels,
                unit: audio_unit(stream, has_video),
            }
        };
        let outputs: Vec<StreamModel> = out_streams
            .iter()
            .map(|place| model(Direction::Out, *place))
            .collect();
        let inputs: Vec<StreamModel> = in_streams
            .iter()
            .map(|place| model(Direction::In, *place))
            .collect();
        // The audio streams share the audio unit's rate: the first one's.
        let first = outputs.iter().chain(&inputs).find(|stream| {
            let format = stream.current_format;
            !format.is_clock() && !format.is_video()
        });
        let mut sampling_rates: Vec<u32> = first
            .map(|stream| {
                stream
                    .formats
                    .iter()
                    .filter_map(|format| format.sample_rate())
                    .collect()
            })
            .unwrap_or_default();
        // Each rate once, as the class B formats offer them again.
        sampling_rates.sort_unstable();
        sampling_rates.dedup();
        let current_sampling_rate = first
            .and_then(|stream| stream.current_format.sample_rate())
            .unwrap_or(48_000);
        // Its inputs are clock sources after the internal clock, media
        // clock and audio alike, the one kept as the source chosen; video
        // carries no media clock.
        let clock_source_inputs: Vec<u16> = (0..in_streams.len() as u16)
            .filter(|&at| !streams[in_streams[usize::from(at)]].video)
            .collect();
        let clock_source = clock_source_inputs
            .iter()
            .position(|&at| streams[in_streams[usize::from(at)]].clock_source)
            .map_or(0, |position| position as u16 + 1);
        // Media clocks alone run at the rate they count.
        if sampling_rates.is_empty() {
            sampling_rates.push(current_sampling_rate);
        }
        // Every audio stream at the entity's rate, as one added to an
        // entity at another rate than its formats' first starts.
        let mut outputs = outputs;
        let mut inputs = inputs;
        for stream in outputs.iter_mut().chain(inputs.iter_mut()) {
            let current = stream.current_format;
            if current.is_clock()
                || current.is_video()
                || current.sample_rate() == Some(current_sampling_rate)
            {
                continue;
            }
            // Its own channels, or where they take more than a frame at
            // the rate, the most of its packing that fit, as a change of
            // rate moves a stream.
            let at_rate = || {
                stream
                    .formats
                    .iter()
                    .copied()
                    .filter(|format| format.sample_rate() == Some(current_sampling_rate))
            };
            let same = at_rate().find(|format| format.same_but_rate(current));
            let fewer = || {
                at_rate()
                    .filter(|format| format.same_but_rate_and_channels(current))
                    .max_by_key(|format| format.channels())
            };
            if let Some(format) = same.or_else(fewer) {
                stream.current_format = format;
            }
        }
        // Each video stream's VIDEO_CLUSTERs: a camera's from its modes, an app's or a listener's from its formats.
        let output_clusters: Vec<Option<Vec<atdecc::entity::VideoCluster>>> = out_streams
            .iter()
            .enumerate()
            .map(|(at, &place)| {
                let stream = &streams[place];
                if !stream.video {
                    return None;
                }
                let model = &outputs[at];
                let lag = stream.video_lag_ns.map(std::time::Duration::from_nanos);
                Some(match &cameras[place] {
                    Some(camera) => crate::capture::clusters(
                        camera,
                        &model.formats,
                        model.current_format,
                        None,
                        lag.unwrap_or_default(),
                        crate::capture::CODING_GUESS,
                    ),
                    None => {
                        let mut clusters = video::clusters(&model.formats, false);
                        video::state_lag(&mut clusters, lag);
                        clusters
                    }
                })
            })
            .collect();
        let input_clusters: Vec<Option<Vec<atdecc::entity::VideoCluster>>> = in_streams
            .iter()
            .enumerate()
            .map(|(at, &place)| {
                streams[place]
                    .video
                    .then(|| video::clusters(&inputs[at].formats, true))
            })
            .collect();
        let clusters: Vec<&[atdecc::entity::VideoCluster]> = output_clusters
            .iter()
            .chain(&input_clusters)
            .flatten()
            .map(Vec::as_slice)
            .collect();
        let model = EndpointModel {
            entity_id: entity_id(mac, instance),
            entity_model_id: model_id(&identity, &outputs, &inputs, &clusters),
            entity_name: config.name.clone(),
            group_name: config.group.clone().unwrap_or_default(),
            vendor_name: identity.vendor_name,
            model_name: identity.model_name,
            firmware_version: identity.firmware_version,
            serial_number: String::new(),
            mac,
            interface_name: interface.into(),
            clock_identity: clock,
            // Until gptpd says what it runs.
            clock_quality: ClockQuality::NOT_GRANDMASTER_CAPABLE,
            sampling_rates,
            current_sampling_rate,
            outputs,
            inputs,
            clock_source,
            clock_source_inputs,
            logo: identity.logo,
            vendor_logo: identity.vendor_logo,
        };
        // A talker's streams have no destination until MAAP gives them
        // one.
        let kept: Vec<Option<u8>> = out_streams
            .iter()
            .map(|&place| streams[place].stream_number)
            .collect();
        let numbers = stream_numbers(&kept);
        let addressed: Vec<(StreamId, MacAddress)> = numbers
            .iter()
            .map(|&number| {
                let stream = output_stream(mac, instance, u16::from(number));
                (stream, UNADDRESSED)
            })
            .collect();
        let mut entity = Entity::new(model, &addressed);
        for kept in &config.names {
            if let Some(descriptor_type) = kept.descriptor_type() {
                entity.restore_name(descriptor_type, kept.index, &kept.name);
            }
        }
        entity.set_call(call_settings(&config));
        for (input, all) in [(false, output_clusters), (true, input_clusters)] {
            for (at, clusters) in all.into_iter().enumerate() {
                if let Some(clusters) = clusters {
                    entity.set_video_clusters(input, at as u16, clusters);
                }
            }
        }
        Endpoint {
            config,
            entity,
            generic_model,
            outputs: numbers
                .iter()
                .map(|number| OutputState {
                    generation: number >> 6,
                    ..OutputState::default()
                })
                .collect(),
            inputs: in_streams.iter().map(|_| InputState::default()).collect(),
            streams,
            configured,
            out_streams,
            in_streams,
            group: Weak::new(),
            listening: Weak::new(),
            place: 0,
            clock_locked: true,
            clock_locks: 1,
            clock_unlocks: 0,
            call_app: crate::wake::AppWatch::default(),
            call_checked: None,
            call_gone: CallAppGone::default(),
        }
    }

    /// Each output's place among the entity's stream IDs.
    fn stream_places(&self) -> Vec<u8> {
        (0..self.outputs.len() as u16)
            .filter_map(|at| self.entity.output_stream(at))
            .map(|(stream, _)| stream_place(stream))
            .collect()
    }

    /// Its streams, each output with the last octet of its stream ID.
    fn numbered_streams(&self) -> Vec<StreamConfig> {
        let mut streams = self.streams.clone();
        for (at, place) in self.out_streams.iter().enumerate() {
            let stream = self.entity.output_stream(at as u16);
            streams[*place].stream_number = stream.map(|(stream, _)| stream.0 as u8);
        }
        streams
    }

    /// The bus name of the app taking its calls, where calls wake it by
    /// D-Bus and its call output is unmuted: what the daemon watches.
    fn call_watch(&self) -> Option<String> {
        let bus = self.call_bus()?;
        self.streams
            .iter()
            .take(self.configured)
            .any(|stream| stream.call && stream.direction == Direction::Out && !stream.muted)
            .then_some(bus)
    }

    /// The bus name of the app taking its calls, where a D-Bus app takes them.
    fn call_bus(&self) -> Option<String> {
        let call = self.config.call.as_ref()?;
        match crate::wake::Wake::parse(&call.wake)? {
            crate::wake::Wake::DBus(bus) => Some(bus),
            _ => None,
        }
    }

    /// Why its call output is to be muted at once: the bus said the name of the app taking its calls lost its owner while it was unmuted.
    fn call_app_lost(&self, names_gone: &[String]) -> Option<String> {
        let bus = self.call_watch()?;
        names_gone
            .contains(&bus)
            .then(|| format!("dbus:{bus} lost its owner"))
    }

    /// Whether its call input is bound and frames are arriving, as in a call still under way.
    fn call_receiving(&self) -> bool {
        (0..self.in_streams.len()).any(|at| {
            let Ok(index) = u16::try_from(at) else {
                return false;
            };
            self.in_config(index).call
                && self.entity.input_binding(index).is_some()
                && matches!(
                    self.inputs.get(at).and_then(|input| input.listener.as_ref()),
                    Some(Listening::Audio(listener)) if listener.stats().locked
                )
        })
    }

    /// Whether its call input is bound and listening, as in a call.
    fn call_listening(&self) -> bool {
        (0..self.in_streams.len()).any(|at| {
            let Ok(index) = u16::try_from(at) else {
                return false;
            };
            self.in_config(index).call
                && self.entity.input_binding(index).is_some()
                && self
                    .inputs
                    .get(at)
                    .is_some_and(|input| input.listening_to.is_some())
        })
    }

    /// Whether input `index` waits [`VIDEO_WAKE_WAIT`] before it wakes its app, for a call binding Call after it.
    fn wake_waits(&self, index: u16) -> bool {
        self.config.call.is_some() && self.in_config(index).video
    }

    /// Whether output `index` waits [`VIDEO_WAKE_WAIT`] before it wakes its app, for a call binding Call after it.
    fn output_wake_waits(&self, index: u16) -> bool {
        self.config.call.is_some() && self.out_config(index).video
    }

    /// Why output `index` wakes no app as its first listener gets ready, where it doesn't.
    fn output_wake_skipped(&self, index: u16) -> Option<&'static str> {
        let config = self.out_config(index);
        if config.call {
            Some("call streams wake nothing")
        } else if config.video && self.call_listening() {
            Some("a call is listening on Call")
        } else {
            None
        }
    }

    /// Why input `index` wakes no app as it starts listening, where it doesn't.
    fn wake_skipped(&self, index: u16) -> Option<&'static str> {
        let config = self.in_config(index);
        if config.call {
            Some("call streams wake nothing")
        } else if config.video && self.call_listening() {
            Some("a call is listening on Call")
        } else {
            None
        }
    }

    /// At a look at `now`: where the app taking its calls has left the
    /// bus while the call output is unmuted, or the bus doesn't answer,
    /// why the output is to be muted.
    fn call_app_gone(&mut self, now: std::time::Instant) -> Option<String> {
        let bus = self.call_watch();
        // The count first: an answer counted is then at least as new as
        // the one read, as the check keeps it before counting it.
        let answers = self.call_app.answers();
        let open = self.call_app.get();
        let overdue = self.call_app.asked() > answers
            && self
                .call_checked
                .is_some_and(|at| now.duration_since(at) >= CALL_APP_CHECK);
        let gone = self.call_gone.look(bus.is_some(), open, answers, overdue)?;
        let bus = bus?;
        Some(match gone {
            AppGone::NoOwner => format!("dbus:{bus} has no owner"),
            AppGone::NoAnswer => {
                format!("the session bus didn't answer whether dbus:{bus} has an owner")
            }
        })
    }

    /// Mutes its call output in place, the journal saying `because`.
    fn mute_call(&mut self, because: &str) {
        let mut wanted = self.streams.clone();
        for stream in &mut wanted {
            if stream.call && stream.direction == Direction::Out {
                stream.muted = true;
            }
        }
        self.set_muted(&wanted, Some(because));
    }

    /// Gives its inputs the least delays `wanted`, its configured streams
    /// as the file now has them, says: in place, each running listener
    /// playing its sound that much after its presentation times at least,
    /// from its next frames.
    fn set_least_delays(&mut self, wanted: &[StreamConfig]) {
        for (at, wanted) in wanted.iter().enumerate().take(self.configured) {
            let Some(held) = self.streams.get_mut(at) else {
                continue;
            };
            if held.least_delay == wanted.least_delay || held.direction != Direction::In {
                continue;
            }
            held.least_delay = wanted.least_delay;
            if let Some(kept) = self.config.streams.get_mut(at) {
                kept.least_delay = wanted.least_delay;
            }
            let said = wanted.least_delay.map_or("its own".into(), |least| {
                format!("at least {:.1} ms", least as f64 / 1e6)
            });
            log(format!(
                "{} {}: plays {said} after presentation",
                self.config.name, held.name
            ));
            if let Some(input) = self.in_streams.iter().position(|&place| place == at)
                && let Some(Listening::Audio(listener)) = &self.inputs[input].listener
            {
                listener.set_least_delay(Duration::from_nanos(wanted.least_delay.unwrap_or(0)));
            }
        }
    }

    /// Gives its camera and Mic outputs the holders and lag `wanted` says, in place.
    fn set_camera_settings(&mut self, wanted: &[StreamConfig]) {
        let mut lagged = Vec::new();
        for (at, wanted) in wanted.iter().enumerate().take(self.configured) {
            let Some(held) = self.streams.get_mut(at) else {
                continue;
            };
            if !held.is_video_output() && !held.mic_sharing {
                continue;
            }
            for holder in &wanted.held_off_by {
                if !held.held_off_by.contains(holder) {
                    log(format!(
                        "{} {}: held off by {holder}",
                        self.config.name, held.name
                    ));
                }
            }
            for holder in &held.held_off_by {
                if !wanted.held_off_by.contains(holder) {
                    log(format!(
                        "{} {}: no longer held off by {holder}",
                        self.config.name, held.name
                    ));
                }
            }
            held.unmuted_by.clone_from(&wanted.unmuted_by);
            held.held_off_by.clone_from(&wanted.held_off_by);
            if held.video_lag_ns != wanted.video_lag_ns && held.is_video_output() {
                log(format!(
                    "{} {}: pictures go {:.1} ms after capture",
                    self.config.name,
                    held.name,
                    wanted.video_lag_ns.unwrap_or(0) as f64 / 1e6
                ));
                lagged.push(at);
            }
            held.video_lag_ns = wanted.video_lag_ns;
            if let Some(kept) = self.config.streams.get_mut(at) {
                kept.unmuted_by.clone_from(&wanted.unmuted_by);
                kept.held_off_by.clone_from(&wanted.held_off_by);
                kept.video_lag_ns = wanted.video_lag_ns;
            }
        }
        for place in lagged {
            self.restate_video_lag(place);
        }
    }

    /// Its video output's VIDEO_CLUSTERs again for the lag it has now: a camera's from the camera, an app's in place.
    fn restate_video_lag(&mut self, place: usize) {
        let Some(at) = self.out_streams.iter().position(|&held| held == place) else {
            return;
        };
        let at = at as u16;
        if self.out_config(at).capture_device().is_some() {
            self.refresh_camera_clusters(at);
            return;
        }
        let lag = self.out_config(at).video_lag_ns.map(Duration::from_nanos);
        let mut clusters = self.entity.video_clusters(false, at).to_vec();
        video::state_lag(&mut clusters, lag);
        self.entity.set_video_clusters(false, at, clusters);
    }

    /// Has its Call output's AUDIO_CLUSTER state the capture lag its presentation times leave out, once measured (Basic Audio BA-09).
    fn state_call_latency(&mut self) {
        for (at, &place) in self.out_streams.iter().enumerate() {
            let stream = &self.streams[place];
            if !stream.call || stream.video || stream.direction != Direction::Out {
                continue;
            }
            let output = &mut self.outputs[at];
            let capture = output
                .talker
                .as_ref()
                .and_then(|talker| talker.stats().capture);
            let Some((lag, stamped)) = capture else {
                continue;
            };
            let unstamped = u32::try_from(lag.saturating_sub(stamped).max(0)).unwrap_or(u32::MAX);
            if output.stated_latency != Some(unstamped) {
                output.stated_latency = Some(unstamped);
                self.entity.set_audio_latency(false, at as u16, unstamped);
            }
        }
    }

    /// Mutes or unmutes its outputs as `wanted`, its configured streams
    /// as the file now has them, says: in place, each running talker
    /// sending silence or its source again from its next frame. The
    /// journal says so, and `because` where given.
    fn set_muted(&mut self, wanted: &[StreamConfig], because: Option<&str>) {
        for (at, wanted) in wanted.iter().enumerate().take(self.configured) {
            let Some(held) = self.streams.get_mut(at) else {
                continue;
            };
            if held.muted == wanted.muted || held.direction != Direction::Out {
                continue;
            }
            held.muted = wanted.muted;
            if let Some(kept) = self.config.streams.get_mut(at) {
                kept.muted = wanted.muted;
            }
            let said = if wanted.muted { "muted" } else { "unmuted" };
            let because = because.map(|because| format!(", {because}"));
            log(format!(
                "{} {}: {said}{}",
                self.config.name,
                held.name,
                because.unwrap_or_default()
            ));
            if let Some(out) = self.out_streams.iter().position(|&place| place == at)
                && let Some(talker) = &self.outputs[out].talker
            {
                talker.set_muted(wanted.muted);
            }
        }
    }

    /// Its output index of pool talker `pool`, counted from 0.
    fn pool_output(&self, pool: u16) -> Option<u16> {
        self.out_streams
            .iter()
            .enumerate()
            .filter(|(_, place)| self.streams[**place].is_pool())
            .nth(usize::from(pool))
            .map(|(at, _)| at as u16)
    }

    /// Its input index of pool listener `pool`, counted from 0.
    fn pool_input(&self, pool: u16) -> Option<u16> {
        self.in_streams
            .iter()
            .enumerate()
            .filter(|(_, place)| self.streams[**place].is_pool())
            .nth(usize::from(pool))
            .map(|(at, _)| at as u16)
    }

    /// Its input index of camera listener `pool`, counted from 0.
    fn camera_input(&self, pool: u16) -> Option<u16> {
        self.in_streams
            .iter()
            .enumerate()
            .filter(|(_, place)| self.streams[**place].is_camera_pool())
            .nth(usize::from(pool))
            .map(|(at, _)| at as u16)
    }

    /// The media clock its talkers follow: its clock source's, none for
    /// the internal clock.
    fn followed(&self) -> Option<RecoveredClock> {
        let model = self.entity.model();
        let input = model.clock_source_input(model.clock_source)?;
        Some(self.inputs.get(usize::from(input))?.recovered.clone())
    }

    /// The name its log lines give its clock source.
    fn clock_source_name(&self) -> String {
        let model = self.entity.model();
        match model.clock_source_input(model.clock_source) {
            Some(input) => self.stream_name(true, input),
            None => "the internal clock".into(),
        }
    }

    /// Its camera output's VIDEO_CLUSTERs again, from the camera as it is and the format and H.264 size chosen now: what each sends, never the sizes and rates listed, which its model ID counts (AVB Core §5.1).
    fn refresh_camera_clusters(&mut self, at: u16) {
        let config = self.out_config(at);
        let Some(device) = config.capture_device().map(PathBuf::from) else {
            return;
        };
        let lag = Duration::from_nanos(config.video_lag_ns.unwrap_or(0));
        let camera = crate::capture::Camera::at(&device);
        let Some(model) = self.entity.model().outputs.get(usize::from(at)) else {
            return;
        };
        let coding = self.outputs[usize::from(at)].capture_shared.coding();
        let clusters = crate::capture::clusters(
            &camera,
            &model.formats,
            model.current_format,
            self.h264_size(at),
            lag,
            coding,
        );
        let mut stated = self.entity.video_clusters(false, at).to_vec();
        crate::capture::restate(&mut stated, &clusters);
        self.entity.set_video_clusters(false, at, stated);
        self.outputs[usize::from(at)].stated_coding = Some(coding);
    }

    /// Restates a camera output's clusters where its stream started allowing another capture-to-coded time.
    fn state_camera_offsets(&mut self) {
        for at in 0..self.outputs.len() {
            let output = &self.outputs[at];
            if output.capture.is_some()
                && output.stated_coding != Some(output.capture_shared.coding())
            {
                self.refresh_camera_clusters(at as u16);
            }
        }
    }

    /// The size its video output sends H.264 at, as its cluster says.
    fn h264_size(&self, at: u16) -> Option<(u32, u32)> {
        self.entity
            .video_clusters(false, at)
            .iter()
            .find(|cluster| cluster.format == atdecc::entity::VideoClusterFormat::H264)
            .map(|cluster| {
                (
                    u32::from(cluster.current_size.0),
                    u32::from(cluster.current_size.1),
                )
            })
    }

    /// The frames each class B interval its video output reserves: as configured, within Basic Video's limit for a link of `link_speed` Mb/s and the stream's picture size and rate (BV-13).
    fn video_interval_frames(&self, at: u16, link_speed: u32) -> u16 {
        if self
            .outputs
            .get(usize::from(at))
            .is_some_and(|output| output.one_frame)
        {
            return 1;
        }
        let asked = self.out_config(at).video_interval_frames();
        let Some(model) = self.entity.model().outputs.get(usize::from(at)) else {
            return asked;
        };
        let format = model.current_format;
        let cluster = atdecc::entity::VideoClusterFormat::of(format).and_then(|wanted| {
            self.entity
                .video_clusters(false, at)
                .iter()
                .find(|cluster| cluster.format == wanted)
        });
        let size = video::mjpeg_size(format).or_else(|| {
            cluster.map(|cluster| {
                (
                    u32::from(cluster.current_size.0),
                    u32::from(cluster.current_size.1),
                )
            })
        });
        let rate = cluster.map_or(video::CAMERA_RATE, |cluster| cluster.current_rate);
        asked.min(video::most_interval_frames(link_speed, size, rate))
    }

    /// What its video output reserves: raw video's frames as they're packed, a line or part of one each, else whole Ethernet payloads as [`Self::video_interval_frames`] allows.
    fn video_reservation(&self, at: u16, link_speed: u32) -> (u16, u16) {
        self.entity
            .model()
            .outputs
            .get(usize::from(at))
            .and_then(|model| crate::raw::reservation(model.current_format))
            .unwrap_or_else(|| {
                (
                    video::OUTPUT_FRAME_SIZE,
                    self.video_interval_frames(at, link_speed),
                )
            })
    }

    /// An output's stream as configured.
    fn out_config(&self, index: u16) -> &StreamConfig {
        &self.streams[self.out_streams[usize::from(index)]]
    }

    /// An input's stream as configured.
    fn in_config(&self, index: u16) -> &StreamConfig {
        &self.streams[self.in_streams[usize::from(index)]]
    }

    /// The name its log lines give a stream: the device's and the
    /// stream's, once where they are the same, as a stream of 1.0's
    /// talkers and listeners is named.
    fn stream_name(&self, input: bool, index: u16) -> String {
        let streams = &self.entity.model();
        let stream = if input {
            streams.inputs.get(usize::from(index))
        } else {
            streams.outputs.get(usize::from(index))
        };
        match stream.map(|stream| stream.name.as_str()) {
            Some(name) if name != self.config.name => format!("{} {name}", self.config.name),
            _ => self.config.name.clone(),
        }
    }

    /// The virtual devices its streams use, made anew; none where `audio`
    /// cannot make them.
    fn make_devices(&mut self, audio: Option<&VirtualAudio>) {
        for state in &mut self.outputs {
            state.device = None;
        }
        for state in &mut self.inputs {
            state.device = None;
        }
        self.make_missing_devices(audio);
    }

    /// The rings of its streams whose audio is an app's, for those that
    /// have none: kept while the stream is, so an app stays attached as
    /// its talker or listener starts and stops.
    fn make_missing_rings(&mut self) {
        let made = |out: bool, stream: &StreamConfig| {
            let frames = stream.ring_frames.unwrap_or(crate::ring::DEFAULT_FRAMES);
            match Ring::new(out, stream.channels, frames) {
                Ok(ring) => Some(ring),
                Err(error) => {
                    log(format!(
                        "{} {}: no ring: {error}",
                        self.config.name, stream.name
                    ));
                    None
                }
            }
        };
        for (index, state) in self.outputs.iter_mut().enumerate() {
            let stream = &self.streams[self.out_streams[index]];
            if state.ring.is_none() && stream.is_ring() {
                state.ring = made(true, stream);
            }
        }
        for (index, state) in self.inputs.iter_mut().enumerate() {
            let stream = &self.streams[self.in_streams[index]];
            if state.ring.is_none() && stream.is_ring() {
                state.ring = made(false, stream);
            }
        }
    }

    /// The virtual devices its streams that have none use, as those
    /// added while the others go on with theirs. Each runs at PipeWire's
    /// graph rate, whatever the entity's: its stream converts, so a
    /// controller changing the entity's rate leaves apps playing into it
    /// or recording from it connected.
    fn make_missing_devices(&mut self, audio: Option<&VirtualAudio>) {
        let Some(audio) = audio else {
            return;
        };
        let model = self.entity.model();
        let rate = audio.rate();
        let entity = model.entity_id.0;
        let name = |input: bool, index: usize| {
            let streams = if input { &model.inputs } else { &model.outputs };
            let stream = &streams[index];
            (
                node_name(entity, input, index),
                format!("{} {}", model.entity_name, stream.name),
                stream.channels,
            )
        };
        let made = |input: bool, index: usize| {
            let (node, description, channels) = name(input, index);
            match audio.add(DeviceSpec {
                name: node,
                description: description.clone(),
                channels,
                rate,
                playback: !input,
            }) {
                Ok(device) => Some(device),
                Err(error) => {
                    log(format!("{description}: no virtual audio device: {error}"));
                    None
                }
            }
        };
        let outputs: Vec<Option<VirtualDevice>> = (0..self.outputs.len())
            .map(|index| {
                (self.outputs[index].device.is_none()
                    && self.streams[self.out_streams[index]].is_virtual())
                .then(|| made(false, index))
                .flatten()
            })
            .collect();
        let inputs: Vec<Option<VirtualDevice>> = (0..self.inputs.len())
            .map(|index| {
                (self.inputs[index].device.is_none()
                    && self.streams[self.in_streams[index]].is_virtual())
                .then(|| made(true, index))
                .flatten()
            })
            .collect();
        for (state, device) in self.outputs.iter_mut().zip(outputs) {
            if device.is_some() {
                state.device = device;
            }
        }
        for (state, device) in self.inputs.iter_mut().zip(inputs) {
            if device.is_some() {
                state.device = device;
            }
        }
    }

    /// Whether its stream output or input `index` runs as `earlier`'s
    /// does: the same audio, channels, class and format at the same rate,
    /// so it can go on as it is when `earlier` hands over to it.
    fn runs_as(&self, earlier: &Endpoint, input: bool, index: u16) -> bool {
        let at = usize::from(index);
        let (count, before) = if input {
            (self.inputs.len(), earlier.inputs.len())
        } else {
            (self.outputs.len(), earlier.outputs.len())
        };
        if at >= count || at >= before {
            return false;
        }
        let (this, that) = if input {
            (self.in_config(index), earlier.in_config(index))
        } else {
            (self.out_config(index), earlier.out_config(index))
        };
        let model = |endpoint: &Endpoint| {
            let model = endpoint.entity.model();
            let streams = if input { &model.inputs } else { &model.outputs };
            streams.get(at).map(|stream| {
                (
                    stream.current_format,
                    stream.channels,
                    model.current_sampling_rate,
                )
            })
        };
        let place = |endpoint: &Endpoint| {
            let stream = endpoint.entity.output_stream(index).filter(|_| !input);
            stream.map(|(stream, _)| stream_place(stream))
        };
        model(self) == model(earlier)
            && place(self) == place(earlier)
            && (
                this.clock,
                this.video,
                this.camera,
                this.channels,
                &this.audio,
                this.first_channel,
                this.class,
                this.ring_frames,
            ) == (
                that.clock,
                that.video,
                that.camera,
                that.channels,
                &that.audio,
                that.first_channel,
                that.class,
                that.ring_frames,
            )
    }
}

pub struct Runtime {
    interface: String,
    mac: MacAddress,
    start: Clock,
    avtp: Arc<Socket>,
    msrp: Arc<Socket>,
    mvrp: Arc<Socket>,
    endpoints: Vec<Endpoint>,
    /// The virtual audio devices of the streams that have them, while any
    /// do.
    audio: Option<VirtualAudio>,
    /// The streams' rings apps may attach, and the socket they do it
    /// through.
    rings: Rings,
    _ring_server: Option<RingServer>,
    /// The port's one MSRP and one MVRP participant, for every endpoint.
    port: Port,
    /// When MRP from this computer's address that this daemon did not send
    /// was last heard: another participant on the port.
    foreign_mrp: Option<Clock>,
    /// When a program that takes its declarations over last said hello.
    handed_back: Option<Clock>,
    /// The claim on the talkers' destination addresses, one each.
    maap: Option<Maap>,
    /// Sends whole frames, VLAN tag and all: AVB Lite's declarations.
    tagged: FrameSender,
    /// AVB Lite, once gptpd fell back to it.
    lite: Option<LiteMode>,
    /// Whether the interface has a PTP hardware clock, which AVB Lite
    /// needs: without one its endpoints stay off it, falling back to it
    /// for nothing and running it for no one.
    hardware_clock: bool,
    /// This interface's clock identity, its link speed in Mb/s, and what
    /// gptpd says of the grandmaster there.
    own_clock: ClockIdentity,
    link_speed: u32,
    ptp_status: Option<gptp::Status>,
    /// CVU SRP messages this computer sent its own endpoints, whether to a
    /// group address, taken once the update that sent them is done.
    local_cvu: VecDeque<(bool, Vec<u8>)>,
    /// The link and whether gptpd's unit runs there, and when the daemon
    /// last started it.
    link: Option<profile::Link>,
    gptpd_started_at: Option<Duration>,
    /// PTP frames from others in a row that carried the driver's time
    /// stamp, and when the daemon last restarted the interface for them.
    stamped_run: u32,
    link_reset_at: Option<Duration>,
    /// When the daemon last ran the link unit again.
    link_fixed_at: Option<Duration>,
    /// The link unit was refused, as polkit does before the person's
    /// session is there, and is to be tried again.
    link_refused: Arc<AtomicBool>,
    /// When the daemon last started gptpd's unit, or found it could not,
    /// where no gptpd answered for the interface.
    gptpd_tried_at: Option<Duration>,
    clock: Arc<MediaClock>,
    /// The talker declarations registered, by stream ID.
    talkers: HashMap<u64, TalkerDeclaration>,
    /// Our talkers' streams a listener on the network is ready for.
    ready_remotely: HashMap<u64, bool>,
    /// The listener declarations registered, by stream ID.
    listener_states: HashMap<u64, ListenerState>,
    /// The Listener declarations made on the port by MSRP, one for each
    /// stream for all its listeners here, ours and the programs'.
    port_listeners: HashMap<u64, ListenerState>,
    /// Serves the port's MRP participant to other programs here, and the
    /// programs sharing it.
    sharing: Option<Server>,
    sharers: Sharers,
    /// The service that shapes the port's SR classes, where it runs.
    shaper: Shaper,
    stop: Arc<AtomicBool>,
    inputs: Receiver<Input>,
    last_report: Clock,
    last_counters: Clock,
    /// The LeaveAlls the bridge sent for Talker Advertises.
    talker_leave_alls: u32,
    /// The bandwidth last declared for each program's talker, and those
    /// grown past it that wait for the bridge as an output's do: the
    /// Talker LeaveAlls heard by when each was held, and when it is
    /// declared at the latest.
    shared_bandwidth: HashMap<u64, u64>,
    shared_held: HashMap<u64, (u32, Duration)>,
    /// Outputs that went away, by entity and place among its stream IDs, while a bridge may still hold their streams.
    retired: HashMap<(EntityId, u8), Retired>,
    /// The interface's counters, as every endpoint on it reports them for
    /// its AVB_INTERFACE: how often the link came up and went down, and
    /// the grandmaster changed; and the grandmaster gptpd last named.
    interface_counters: [u32; 32],
    grandmaster: Option<ClockIdentity>,
    /// The configuration running, its file, and when that last changed.
    config: Config,
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    last_look: Clock,
    /// The cameras on this computer as last listed.
    local_cameras: Vec<LocalCameraSeen>,
    /// What probing cameras' H.264 found, as the shared file has it; the probes tried this run, and the one running.
    probes: crate::capture::Probes,
    probes_tried: HashSet<String>,
    probing: Option<std::thread::JoinHandle<()>>,
    /// The apps holding cameras on, each with its bus check.
    holders: HashMap<String, HolderWatch>,
    /// Apps gone from the bus whose hold off stays while a call is under way, said once each.
    held_through_call: HashSet<String>,
    /// The watch on the file's folder, and whether it heard the file
    /// change since the daemon last read it.
    _watch: Option<Watch>,
    touched: bool,
    /// The entities held off the network, by entity ID, as another program
    /// on this computer advertises the same ID, and until when, unless
    /// heard again: an older plaa running its own entity at the default's
    /// instance.
    held: HashMap<EntityId, Duration>,
    /// A changed file the entities a controller locked were held back from, and those entities: it applies once none of them is locked (AVB Core §5.2).
    locked_config: Option<(Config, Vec<EntityId>)>,
    /// When the entities begin advertising, having asked first whether
    /// another program here advertises their IDs; `None` once they have.
    begin_at: Option<Duration>,
    /// The daemon's controller, finding the streams on other devices
    /// for the network devices, while the file wants any.
    discovery: Option<Discovery>,
    /// The streams on other devices it found, and the devices of those
    /// shown, each with its channels.
    found: Vec<FoundStream>,
    network_devices: HashMap<RemoteStream, (u16, VirtualDevice)>,
    /// The cameras found on the network and what the daemon does with
    /// them: their PipeWire cameras, connections and format commands.
    cameras: cameras::Cameras,
    /// The apps inputs wake as they start listening.
    waker: crate::wake::Waker,
    /// Video streams that started listening or got a listener, each waking its app when due unless a call bound Call meanwhile.
    video_wakes: Vec<(Waking, std::time::Instant)>,
    /// Which network devices are connected to the pool, the controller's
    /// connects still to answer, and the sequence of the AEM commands
    /// the daemon gives its own entity.
    connections: Connections,
    connecting: HashMap<CommandId, (RemoteStream, Out)>,
    /// Apps' binds and unbinds of outputs: those waiting for the
    /// controller to find their listener, until when, and those it is
    /// carrying out, by its command.
    app_waiting: Vec<(Duration, Asked, Answer)>,
    entity_waiting: Vec<EntityWaiting>,
    /// Apps' looks at the network, answered once the controller has had
    /// time to read it.
    entities_waiting: Vec<(Duration, Answer)>,
    /// When the controller started.
    controller_since: Option<Duration>,
    /// The apps watching the network, what they were told of it, as of
    /// the controller's revision, and when.
    watchers: Vec<std::os::fd::OwnedFd>,
    net_told: BTreeMap<u64, NetEntity>,
    net_revision: Option<u64>,
    net_told_at: Duration,
    app_commands: HashMap<CommandId, (Asked, Answer)>,
    /// The listeners apps had bound to their outputs, each to which,
    /// before the controller reads them so.
    app_listeners: HashMap<(EntityId, u16), (EntityId, u16)>,
    /// Whether an app's bind started the controller, which then runs
    /// whatever the configuration wants.
    app_controller: bool,
    /// Listeners on other devices the daemon asked to let go of one of
    /// its pool talkers, until the controller reads them unbound.
    releasing: HashSet<RemoteStream>,
    own_sequence: u16,
    /// Whether an app asked for the meters when the daemon last looked,
    /// when that was, when it last wrote them and how many times, and each
    /// running stream's peaks in that write.
    meters_wanted: bool,
    meters_looked: Clock,
    meters_written: Clock,
    meters_sequence: u64,
    meter_peaks: HashMap<(EntityId, bool, u16), [f32; 2]>,
    gptp_text: String,
    /// When it started on this configuration, in milliseconds since the
    /// Unix epoch.
    started: u64,
}

/// AVB Lite's state: CVU SRP declarations in place of MSRP's.
struct LiteMode {
    reason: FallbackReason,
    sequence: u16,
    /// Talker declarations heard, by stream: what, from where, and when
    /// last.
    talkers: HashMap<u64, (TalkerDeclaration, MacAddress, Duration)>,
    /// Listener declarations heard for our streams, by stream and by the
    /// listener's address.
    listeners: HashMap<u64, HashMap<MacAddress, (ListenerState, Duration)>>,
    next_refresh: Duration,
    /// Declarations to send a second time, JoinTime after the first: when,
    /// in which entity's name, where to, and what.
    repeats: Vec<(Duration, EntityId, MacAddress, avb_mrp::mrpdu::Message)>,
    /// The Listener declarations this computer sends, one for each stream
    /// for all its listeners here, ours and the programs': the talker
    /// told, what, and in which entity's name.
    listening: HashMap<u64, (MacAddress, ListenerState, EntityId)>,
    /// The talkers of the programs sharing the port, by stream.
    shared: HashMap<u64, LiteTalker>,
    /// Declarations withdrawn, kept until LeaveTime after their Lv unless
    /// declared again first.
    leaving_talkers: HashMap<u64, Duration>,
    leaving_listeners: HashMap<(u64, MacAddress), Duration>,
    /// Talker declarations sent to this computer alone, refusing one of
    /// its listeners (profile 6, item 10): by stream, what, from where and
    /// when last; and those withdrawn.
    refusals: HashMap<u64, (TalkerDeclaration, MacAddress, Duration)>,
    leaving_refusals: HashMap<u64, Duration>,
    /// Draws the refresh interval.
    random: u64,
}

impl LiteMode {
    /// When to send every declaration again: from LeaveAllTime to half as
    /// much again from `since`.
    fn refresh_after(&mut self, since: Duration) -> Duration {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        since + LEAVE_ALL_TIME + Duration::from_millis(self.random % 5000)
    }
}

/// Whether two CVU SRP messages are about the same declaration: the same
/// kind, talker or listener, and the same stream.
fn same_declaration(one: &avb_mrp::mrpdu::Message, other: &avb_mrp::mrpdu::Message) -> bool {
    let listener =
        |message: &avb_mrp::mrpdu::Message| message.attribute_type == msrp::attribute::LISTENER;
    let stream = |message: &avb_mrp::mrpdu::Message| {
        message
            .values
            .first()
            .and_then(|(value, _, _)| value.get(..8))
            .map(<[u8]>::to_vec)
    };
    listener(one) == listener(other) && stream(one) == stream(other)
}

/// Why the runtime ended.
pub enum Exit {
    Stop,
    /// The configuration changed; start again with this one.
    Reload(Config),
}

/// The modification time of `path`.
fn modified(path: Option<&PathBuf>) -> Option<SystemTime> {
    std::fs::metadata(path?).ok()?.modified().ok()
}

fn log(message: impl AsRef<str>) {
    println!("{}", message.as_ref());
}

/// The bandwidth a Talker Advertise asks for, in octets a second: its
/// frames on the wire each interval of its class.
fn bandwidth(declaration: &TalkerDeclaration, class_b: bool) -> u64 {
    Reservation::of(declaration, class_b).bandwidth()
}

/// What a talker sent, for the log.
fn sent(stats: &TalkerStats) -> String {
    format!(
        "sent {} frames, {} left out late, {} media resets ({} gPTP time), {} send errors, device {:+} ppm, {} short",
        stats.frames_sent,
        stats.frames_late,
        stats.media_resets,
        stats.clock_resets,
        stats.send_errors,
        stats.drift_ppm,
        stats.underruns
    )
}

/// Hands every frame `socket` receives to the runtime as `wrap` makes it.
fn read_into(
    socket: Arc<Socket>,
    stop: Arc<AtomicBool>,
    sender: Sender<Input>,
    name: &str,
    wrap: fn(MacAddress, bool, Vec<u8>) -> Input,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut buffer = vec![0u8; 1522];
            while !stop.load(Ordering::Relaxed) {
                match socket.receive(&mut buffer, Some(Duration::from_millis(200))) {
                    Ok(Some(received)) => {
                        let bytes = buffer[..received.length].to_vec();
                        if sender
                            .send(wrap(received.source, received.group, bytes))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        })?;
    Ok(())
}

impl Runtime {
    pub fn new(
        interface: &str,
        config: Config,
        path: Option<PathBuf>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let interface = interface.to_owned();
        let found = avb_net::interfaces()
            .into_iter()
            .find(|found| found.name == interface)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no interface named {interface}"),
                )
            })?;
        let clock = Arc::new(MediaClock::gptpd(&interface));
        let hardware_clock = found.hardware_clock.is_some();
        if !hardware_clock {
            log(format!(
                "{interface} has no PTP hardware clock: presentation times will mean nothing, \
                 and its endpoints stay off AVB Lite, which needs one"
            ));
        }
        let avtp = Arc::new(Socket::open(&interface, atdecc::ETHERTYPE_AVTP)?);
        avtp.join_multicast(ADP_ACMP_MULTICAST)?;
        avtp.join_multicast(maap::DESTINATION)?;
        let _ =
            avtp.keep_payloads_starting(atdecc::avtp::subtype::ADP..=atdecc::avtp::subtype::MAAP);
        let msrp = Arc::new(Socket::open(&interface, avb_mrp::ETHERTYPE_MSRP)?);
        msrp.join_multicast(avb_mrp::MSRP_DESTINATION)?;
        let mvrp = Arc::new(Socket::open(&interface, avb_mrp::ETHERTYPE_MVRP)?);
        mvrp.join_multicast(avb_mrp::MVRP_DESTINATION)?;
        let ptp = Arc::new(Socket::open(&interface, lite::PTP_ETHERTYPE)?);
        ptp.join_multicast(lite::PDELAY_DESTINATION)?;
        ptp.join_multicast(lite::PTP_DESTINATION)?;

        let (sender, inputs) = mpsc::channel();
        read_into(
            avtp.clone(),
            stop.clone(),
            sender.clone(),
            "avtp",
            Input::Avtp,
        )?;
        read_into(
            msrp.clone(),
            stop.clone(),
            sender.clone(),
            "msrp",
            |source, _, bytes| Input::Msrp(source, bytes),
        )?;
        read_into(
            mvrp.clone(),
            stop.clone(),
            sender.clone(),
            "mvrp",
            |source, _, bytes| Input::Mvrp(source, bytes),
        )?;
        // PTP frames, watched for a driver's time stamps left on them.
        read_into(
            ptp,
            stop.clone(),
            sender.clone(),
            "ptp",
            |source, _, bytes| Input::Ptp(source, bytes),
        )?;
        gptp::watch(interface.clone(), stop.clone(), sender.clone(), Input::Gptp);
        let config_watch = path
            .as_ref()
            .and_then(|path| watch::watch(path, sender.clone(), || Input::ConfigTouched));
        let sharing = Server::start(
            &interface,
            sender.clone(),
            Input::SharerOpened,
            Input::SharerAsked,
            Input::SharerClosed,
        );
        let app_sender = sender.clone();
        profile::watch(interface.clone(), stop.clone(), sender, Input::Link);

        let mac = avtp.mac();
        let own_clock = ClockIdentity(u64::from_be_bytes([
            mac.0[0], mac.0[1], mac.0[2], 0xff, 0xfe, mac.0[3], mac.0[4], mac.0[5],
        ]));
        let mut used = Vec::new();
        let pools = Pools::of(&config);
        let mut config = config;
        let migrated = crate::capture::migrate(&mut config);
        let endpoints: Vec<Endpoint> = config
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(place, endpoint)| {
                let instance = endpoint.instance_at(place);
                if used.contains(&instance) {
                    log(format!(
                        "instance {instance} is taken; leaving out {}",
                        endpoint.name
                    ));
                    return None;
                }
                used.push(instance);
                let mut made = Endpoint::new(
                    endpoint.clone(),
                    instance,
                    mac,
                    &interface,
                    own_clock,
                    pools,
                );
                made.place = place;
                Some(made)
            })
            .collect();
        let seed = mac
            .0
            .iter()
            .fold(0u64, |seed, octet| (seed << 8) | u64::from(*octet));
        let talkers: usize = endpoints
            .iter()
            .map(|endpoint| endpoint.outputs.len())
            .sum();
        // PipeWire, for the streams with virtual audio devices.
        let mut endpoints = endpoints;
        let wanted = endpoints
            .iter()
            .any(|endpoint| endpoint.streams.iter().any(StreamConfig::needs_pipewire));
        let audio = if wanted {
            match VirtualAudio::start() {
                Ok(audio) => Some(audio),
                Err(error) => {
                    log(format!("no virtual audio devices: {error}"));
                    None
                }
            }
        } else {
            None
        };
        for endpoint in &mut endpoints {
            endpoint.make_devices(audio.as_ref());
            endpoint.make_missing_rings();
        }
        let rings = Rings::default();
        let binds: Binds = Box::new(move |request: AppRequest, answer: Answer| {
            let input = match request {
                AppRequest::Bind(asked) => Input::AppAsked(asked, answer),
                AppRequest::App(ask) => Input::AppAsk(ask, answer),
            };
            let _ = app_sender.send(input);
        });
        let ring_server = crate::ring::socket_path(&interface)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no XDG_RUNTIME_DIR"))
            .and_then(|path| RingServer::start_binding(path, rings.clone(), Some(binds)));
        let ring_server = match ring_server {
            Ok(server) => Some(server),
            Err(error) => {
                log(format!("no socket for apps' rings: {error}"));
                None
            }
        };
        for (slot, output) in endpoints
            .iter_mut()
            .flat_map(|endpoint| endpoint.outputs.iter_mut())
            .enumerate()
        {
            output.slot = slot as u16;
        }
        let maap = (talkers > 0).then(|| Maap::new(mac, (talkers as u16).max(MAAP_BLOCK)));
        let link_speed = found.speed.unwrap_or(0);
        let runtime = Runtime {
            interface: interface.clone(),
            mac,
            start: Clock::now(),
            avtp,
            msrp,
            mvrp,
            endpoints,
            audio,
            port: Port::new(seed),
            foreign_mrp: None,
            handed_back: None,
            maap,
            tagged: FrameSender::open(&interface)?,
            lite: None,
            hardware_clock,
            own_clock,
            link_speed,
            ptp_status: None,
            local_cvu: VecDeque::new(),
            link: None,
            gptpd_started_at: None,
            stamped_run: 0,
            link_reset_at: None,
            link_fixed_at: None,
            link_refused: Arc::new(AtomicBool::new(false)),
            gptpd_tried_at: None,
            clock,
            talkers: HashMap::new(),
            ready_remotely: HashMap::new(),
            listener_states: HashMap::new(),
            port_listeners: HashMap::new(),
            sharing,
            sharers: Sharers::default(),
            shaper: Shaper::new(&interface),
            stop,
            inputs,
            last_report: Clock::now(),
            last_counters: Clock::now(),
            talker_leave_alls: 0,
            shared_bandwidth: HashMap::new(),
            shared_held: HashMap::new(),
            retired: HashMap::new(),
            interface_counters: [0; 32],
            grandmaster: None,
            modified: modified(path.as_ref()),
            path,
            config,
            last_look: Clock::now(),
            local_cameras: Vec::new(),
            probes: crate::capture::Probes::default(),
            probes_tried: HashSet::new(),
            probing: None,
            holders: HashMap::new(),
            held_through_call: HashSet::new(),
            _watch: config_watch,
            touched: false,
            held: HashMap::new(),
            locked_config: None,
            begin_at: None,
            discovery: None,
            found: Vec::new(),
            network_devices: HashMap::new(),
            cameras: cameras::Cameras::new(pools.cameras),
            waker: crate::wake::Waker::default(),
            video_wakes: Vec::new(),
            connections: Connections::new(u16::from(pools.talkers), u16::from(pools.listeners)),
            connecting: HashMap::new(),
            app_waiting: Vec::new(),
            entity_waiting: Vec::new(),
            entities_waiting: Vec::new(),
            controller_since: None,
            watchers: Vec::new(),
            net_told: BTreeMap::new(),
            net_revision: None,
            net_told_at: Duration::ZERO,
            app_commands: HashMap::new(),
            app_listeners: HashMap::new(),
            app_controller: false,
            releasing: HashSet::new(),
            own_sequence: 0,
            meters_wanted: false,
            meters_looked: Clock::now(),
            meters_written: Clock::now(),
            meters_sequence: 0,
            meter_peaks: HashMap::new(),
            gptp_text: "gptpd not asked yet".into(),
            started: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64),
            rings,
            _ring_server: ring_server,
        };
        runtime.publish_rings();
        if !migrated.is_empty() {
            for (instance, device) in &migrated {
                log(format!(
                    "{}: instance {instance}'s video output, which an app sent, sends {device} now, muted",
                    runtime.file_name()
                ));
            }
            runtime.write_back(|file| crate::capture::migrate_named(file, &migrated));
        }
        Ok(runtime)
    }

    /// Lists the streams' rings for apps to attach, by their entity's
    /// instance and their place among its outputs or inputs.
    fn publish_rings(&self) {
        let mut listed = BTreeMap::new();
        for endpoint in &self.endpoints {
            let instance = endpoint.config.instance_at(endpoint.place);
            let stream = |index: usize| StreamRef {
                instance,
                index: index as u16,
            };
            for (index, state) in endpoint.outputs.iter().enumerate() {
                if let Some(ring) = &state.ring {
                    listed.insert((true, stream(index)), ring.clone());
                }
            }
            for (index, state) in endpoint.inputs.iter().enumerate() {
                if let Some(ring) = &state.ring {
                    listed.insert((false, stream(index)), ring.clone());
                }
            }
        }
        *self.rings.lock().unwrap_or_else(PoisonError::into_inner) = listed;
    }

    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn now(&self) -> Instant {
        Instant::from_nanos(self.elapsed().as_nanos() as u64)
    }

    /// Runs until told to stop or the configuration changes, then says
    /// goodbye.
    pub fn run(mut self) -> io::Result<Exit> {
        let now = self.now();
        let since = self.elapsed();
        self.ask_before_advertising(since);
        self.update_discovery();
        // Every endpoint takes part in classes A and B, declared once for
        // the port; talkers declare their streams once MAAP gives them
        // addresses.
        self.port.join(since);
        self.join_vlans();
        if self.lite.is_none() {
            self.port.msrp.leave_all_at(since + TAKE_OVER);
        }
        if let Some(maap) = &mut self.maap {
            maap.start(now);
        }
        while !self.stop.load(Ordering::Relaxed) {
            let wait = self.next_wait();
            match self.inputs.recv_timeout(wait) {
                Ok(input) => self.handle(input),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.turn();
            self.settle_classes();
            self.update_runs();
            self.write_meters();
            self.wake_waiting_videos();
            self.take_names_gone();
            self.update_mic_talkers();
            self.answer_apps();
            let look = self.last_look.elapsed() >= Duration::from_secs(2);
            if look {
                self.last_look = Clock::now();
                self.note_audio_errors();
                self.watch_call_apps();
                self.drop_gone_watchers();
                self.watch_cameras();
                self.watch_camera_holders();
                self.update_captures();
                self.write_status();
                self.retry_link();
                self.release_held();
            }
            let changed = if (look || self.touched) && self.begin_at.is_none() {
                self.changed_config()
            } else {
                None
            };
            if let Some(config) = changed.or_else(|| self.unlocked_config()) {
                let file = self.file_name();
                if self.apply(&config) {
                    log(format!("{file} changed, applied"));
                    self.update_captures();
                    self.update_discovery();
                } else if let Some(ids) = self.locked_entities() {
                    // Starting again would let go of the locks (AVB Core
                    // §5.2).
                    if self.locked_config.is_none() {
                        log(format!(
                            "{file} changed; starting again waits for a controller's lock"
                        ));
                    }
                    self.locked_config = Some((config, ids));
                } else {
                    log(format!("{file} changed, starting again"));
                    self.shut_down();
                    return Ok(Exit::Reload(config));
                }
            }
        }
        self.shut_down();
        self.remove_status();
        Ok(Exit::Stop)
    }

    fn remove_status(&self) {
        if let Some(path) = status_path(&self.interface) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The configuration file's name, for the log.
    fn file_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|path| path.file_name())
            .map_or_else(
                || format!("{}.toml", self.interface),
                |name| name.to_string_lossy().into_owned(),
            )
    }

    /// Takes a changed configuration in place where only its endpoints
    /// changed: those it no longer has, or has set up otherwise, stop,
    /// and those new to it start, while the rest go on as they are.
    /// `false` when the daemon must start again, as for another interface
    /// or more talkers than the MAAP block holds.
    fn apply(&mut self, config: &Config) -> bool {
        if config.port_settings() != self.config.port_settings() {
            return false;
        }
        let instances: Vec<u8> = config
            .endpoints
            .iter()
            .enumerate()
            .map(|(place, entry)| entry.instance_at(place))
            .collect();
        if (1..instances.len()).any(|at| instances[..at].contains(&instances[at])) {
            return false;
        }
        // An entry as it stands, with its instance written down, so one
        // left implicit compares equal to the same one made explicit.
        // Calls' names and wakes, outputs muted and inputs' least delays
        // change in place, so they don't count.
        let settled = |entry: &EndpointConfig, instance: u8| EndpointConfig {
            instance: Some(instance),
            app: None,
            call: None,
            unknown: crate::config::Unknown::default(),
            streams: entry
                .streams
                .iter()
                .map(|stream| StreamConfig {
                    muted: false,
                    least_delay: None,
                    unmuted_by: Vec::new(),
                    held_off_by: Vec::new(),
                    video_lag_ns: None,
                    bound_stream: None,
                    stream_number: None,
                    unknown: crate::config::Unknown::default(),
                    ..stream.clone()
                })
                .collect(),
            ..entry.clone()
        };
        let mac = self.mac;
        // Where each endpoint goes on, by its place in the new entries, and
        // whether a controller's lock holds it back from the change.
        let places: Vec<(Option<usize>, bool)> = self
            .endpoints
            .iter()
            .map(|endpoint| {
                let id = endpoint.entity.entity_id();
                let (Some(held), Some(place)) = (
                    self.config.endpoints.get(endpoint.place),
                    instances
                        .iter()
                        .position(|&instance| entity_id(mac, instance) == id),
                ) else {
                    return (None, false);
                };
                let instance = instances[place];
                // The default entity's pools change with the file's
                // settings, as when cameras are turned on: it takes over
                // from itself with the new ones.
                let pools_same = !held.is_default || Pools::of(config) == Pools::of(&self.config);
                let same = settled(&config.endpoints[place], instance) == settled(held, instance)
                    && pools_same;
                let locked = endpoint.entity.locked_by().is_some();
                ((same || locked).then_some(place), !same && locked)
            })
            .collect();
        let goes_on: Vec<Option<usize>> = places.iter().map(|(place, _)| *place).collect();
        // A locked entity keeps the entry it has until let go.
        let held_back: Vec<(usize, EndpointConfig, EntityId)> = self
            .endpoints
            .iter()
            .zip(&places)
            .filter_map(|(endpoint, (place, back))| {
                let entry = self.config.endpoints.get(endpoint.place)?;
                back.then_some(((*place)?, entry.clone(), endpoint.entity.entity_id()))
            })
            .collect();
        let held = &self.held;
        let started: Vec<Endpoint> = config
            .endpoints
            .iter()
            .enumerate()
            .filter(|(place, _)| !goes_on.contains(&Some(*place)))
            .filter(|(place, _)| !held.contains_key(&entity_id(mac, instances[*place])))
            .map(|(place, entry)| {
                let mut entry = entry.clone();
                let id = entity_id(mac, instances[place]);
                let before = self
                    .endpoints
                    .iter()
                    .find(|endpoint| endpoint.entity.entity_id() == id);
                if let Some(before) = before {
                    entry.fill_stream_numbers(&before.numbered_streams());
                }
                let mut made = Endpoint::new(
                    entry,
                    instances[place],
                    mac,
                    &self.interface,
                    self.own_clock,
                    Pools::of(config),
                );
                made.place = place;
                made
            })
            .collect();
        // A device whose entry changed, as when a stream was added, takes
        // over from itself rather than leaving: its outputs keep their
        // places in the MAAP block, by their stream IDs, so their streams'
        // addresses stay where listeners take them.
        let kept: HashMap<EntityId, Vec<(u8, u16)>> = self
            .endpoints
            .iter()
            .zip(&goes_on)
            .filter(|(endpoint, place)| {
                let id = endpoint.entity.entity_id();
                place.is_none() && started.iter().any(|made| made.entity.entity_id() == id)
            })
            .map(|(endpoint, _)| {
                let slots = endpoint.outputs.iter().map(|output| output.slot);
                let slots = endpoint.stream_places().into_iter().zip(slots);
                (endpoint.entity.entity_id(), slots.collect())
            })
            .collect();
        // The other new talkers' places, from those free.
        let taken: Vec<u16> = self
            .endpoints
            .iter()
            .zip(&goes_on)
            .filter(|(_, place)| place.is_some())
            .flat_map(|(endpoint, _)| endpoint.outputs.iter().map(|output| output.slot))
            .chain(kept.values().flatten().map(|(_, slot)| *slot))
            .collect();
        let reused = |endpoint: &Endpoint| {
            kept.get(&endpoint.entity.entity_id())
                .map_or(0, |slots| slots.len().min(endpoint.outputs.len()))
        };
        let wanted: usize = started
            .iter()
            .map(|endpoint| endpoint.outputs.len() - reused(endpoint))
            .sum();
        let block = self
            .maap
            .as_ref()
            .map_or(wanted.max(usize::from(MAAP_BLOCK)), |maap| {
                usize::from(maap.count())
            });
        let free: Vec<u16> = (0..block as u16)
            .filter(|slot| !taken.contains(slot))
            .take(wanted)
            .collect();
        if free.len() < wanted {
            return false;
        }

        let now = self.now();
        let mut started = started;
        for index in (0..self.endpoints.len()).rev() {
            if goes_on[index].is_none() {
                let id = self.endpoints[index].entity.entity_id();
                match started
                    .iter_mut()
                    .find(|made| made.entity.entity_id() == id)
                {
                    Some(made) => self.hand_over(now, index, made),
                    None => self.stop_endpoint(index),
                }
            }
        }
        for (endpoint, place) in self.endpoints.iter_mut().zip(goes_on.into_iter().flatten()) {
            endpoint.place = place;
            let call = &config.endpoints[place].call;
            if endpoint.config.call != *call {
                endpoint.config.call = call.clone();
                let open = endpoint.call_app.get() == crate::wake::AppOpen::Open;
                let settings =
                    call_settings(&endpoint.config).map(|settings| atdecc::entity::CallSettings {
                        app_open: open,
                        ..settings
                    });
                let takes = if settings.is_some() {
                    "takes"
                } else {
                    "takes no"
                };
                log(format!("{}: {takes} calls", endpoint.config.name));
                endpoint.entity.set_call(settings);
            }
            let mut wanted = config.endpoints[place].stream_configs();
            if held_back.iter().any(|(back, _, _)| *back == place) {
                wanted = aligned(&endpoint.streams, &wanted);
            }
            endpoint.set_muted(&wanted, None);
            endpoint.set_least_delays(&wanted);
            endpoint.set_camera_settings(&wanted);
        }
        if self.audio.is_none()
            && started
                .iter()
                .any(|endpoint| endpoint.streams.iter().any(StreamConfig::needs_pipewire))
        {
            match VirtualAudio::start() {
                Ok(audio) => self.audio = Some(audio),
                Err(error) => log(format!("no virtual audio devices: {error}")),
            }
        }
        let since = self.elapsed();
        let mut free = free.into_iter();
        // What gptpd last said, so a new endpoint advertises the network's
        // grandmaster from the start rather than at its next status.
        let gptp = self
            .ptp_status
            .as_ref()
            .map(|status| status.gptp.clone())
            .unwrap_or_default();
        for mut endpoint in started {
            let id = endpoint.entity.entity_id();
            endpoint.entity.set_gptp(now, gptp.clone());
            endpoint.make_missing_devices(self.audio.as_ref());
            endpoint.make_missing_rings();
            let places = endpoint.stream_places();
            let (own, left): (Vec<_>, Vec<_>) = kept
                .get(&id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .partition(|(place, _)| places.contains(place));
            let mut left = left.into_iter().map(|(_, slot)| slot);
            for (index, output) in endpoint.outputs.iter_mut().enumerate() {
                output.slot = own
                    .iter()
                    .find(|(place, _)| *place == places[index])
                    .map(|(_, slot)| *slot)
                    .or_else(|| left.next())
                    .or_else(|| free.next())
                    .unwrap_or_default();
                if let Some(address) = self
                    .maap
                    .as_ref()
                    .and_then(|maap| maap.address(output.slot))
                {
                    endpoint
                        .entity
                        .set_output_destination(index as u16, address);
                    output.redeclare_at = declare_now_or_later(output.redeclare_at, since);
                }
            }
            endpoint.begin(now);
            endpoint.entity.set_sr_classes(self.port.domains());
            self.endpoints.push(endpoint);
        }
        self.endpoints.sort_by_key(|endpoint| endpoint.place);
        self.renumber_retired(since);
        if self.maap.is_none() && wanted > 0 {
            let mut maap = Maap::new(mac, block as u16);
            maap.start(now);
            self.maap = Some(maap);
        }
        self.config = config.clone();
        self.keep_stream_numbers();
        self.locked_config = None;
        if !held_back.is_empty() {
            let mut ids = Vec::new();
            for (place, entry, id) in held_back {
                log(format!(
                    "{}: locked by a controller; the file's change to it waits",
                    entry.name
                ));
                self.config.endpoints[place] = entry;
                ids.push(id);
            }
            self.locked_config = Some((config.clone(), ids));
        }
        self.publish_rings();
        true
    }

    /// The entities a controller holds locked, where any is.
    fn locked_entities(&self) -> Option<Vec<EntityId>> {
        let ids: Vec<EntityId> = self
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.entity.locked_by().is_some())
            .map(|endpoint| endpoint.entity.entity_id())
            .collect();
        (!ids.is_empty()).then_some(ids)
    }

    /// The changed file the entities a controller locked were held back from, once none of them is locked.
    fn unlocked_config(&mut self) -> Option<Config> {
        let (_, ids) = self.locked_config.as_ref()?;
        let locked = self.endpoints.iter().any(|endpoint| {
            ids.contains(&endpoint.entity.entity_id()) && endpoint.entity.locked_by().is_some()
        });
        if locked {
            return None;
        }
        self.locked_config.take().map(|(config, _)| config)
    }

    /// ADP from this computer's address that this daemon did not send, as
    /// the socket never brings its own frames back: another program
    /// advertising an entity here. One with the ID of an entity of the
    /// daemon's holds that entity off the network until it departs or its
    /// advertisement runs out, as two entities with one ID would confuse
    /// every controller.
    fn adp_from_here(&mut self, bytes: &[u8]) {
        if bytes.first() != Some(&atdecc::avtp::subtype::ADP) {
            return;
        }
        let Ok(adpdu) = atdecc::adp::Adpdu::decode(bytes) else {
            return;
        };
        let id = adpdu.entity_id;
        let ours = self
            .config
            .endpoints
            .iter()
            .enumerate()
            .any(|(place, entry)| entity_id(self.mac, entry.instance_at(place)) == id);
        if !ours {
            return;
        }
        let since = self.elapsed();
        match adpdu.message_type {
            atdecc::adp::AdpMessageType::ENTITY_AVAILABLE => {
                let valid = Duration::from_secs(u64::from(adpdu.valid_seconds().max(2)));
                if self.held.insert(id, since + valid).is_none()
                    && let Some(index) = self
                        .endpoints
                        .iter()
                        .position(|endpoint| endpoint.entity.entity_id() == id)
                {
                    self.hold_endpoint(index);
                }
            }
            atdecc::adp::AdpMessageType::ENTITY_DEPARTING => {
                if let Some(until) = self.held.get_mut(&id) {
                    *until = since;
                }
            }
            _ => {}
        }
    }

    /// Asks, before any entity advertises, whether another program on this
    /// computer already advertises one of their IDs, as an older plaa
    /// does at the default's instance: an ENTITY_DISCOVER for each, which
    /// an entity answers within half a second. Each answer from this
    /// computer's address holds that entity off the network, and the rest
    /// begin once the wait is over, so no controller or listener sees two
    /// entities with one ID, nor the other's talker seem to restart.
    fn ask_before_advertising(&mut self, since: Duration) {
        let mut frame = [0u8; atdecc::adp::Adpdu::LEN];
        for endpoint in &self.endpoints {
            let discover = atdecc::adp::Adpdu::discover(endpoint.entity.entity_id());
            if let Ok(length) = discover.encode(&mut frame) {
                let _ = self.avtp.send(ADP_ACMP_MULTICAST, &frame[..length]);
            }
        }
        self.begin_at = Some(since + ASK_FIRST);
    }

    /// Starts the daemon's controller where the file wants any network
    /// device, and stops it where it wants none.
    fn update_discovery(&mut self) {
        let wanted = self.config.wants_devices() || self.app_controller;
        if wanted && self.discovery.is_none() {
            self.discovery = Some(Discovery::new(self.mac));
            self.controller_since = Some(self.elapsed());
        } else if !wanted {
            self.discovery = None;
        }
        self.sync_network_devices();
    }

    /// Connects the network devices apps use to the pool's streams, the
    /// destinations apps play into to its talkers and the sources apps
    /// record from to its listeners, and lets go of those they stopped
    /// using, as [`Connections`] decides; then takes in how the
    /// controller's connects went.
    fn drive_connections(&mut self) {
        if self.discovery.is_none() {
            return;
        }
        let now = self.now();
        let since = self.elapsed();
        self.check_pool_listeners();
        self.check_destinations();
        // A controller only apps' binds started looks after no device's
        // listeners.
        if self.config.wants_devices() {
            self.release_stale(now);
        }
        let seen: Vec<Seen> = devices::statuses(&self.config, &self.found)
            .into_iter()
            .filter(|status| status.shown)
            .filter_map(|status| {
                let stream = status.stream()?;
                let in_use = self
                    .network_devices
                    .get(&stream)
                    .is_some_and(|(_, device)| device.in_use());
                Some(Seen {
                    stream,
                    in_use,
                    remote: status.state,
                })
            })
            .collect();
        self.drive_cameras();
        for action in self.connections.update(since, &seen) {
            match action {
                Action::Connect { stream, pool } => match stream.way {
                    Way::Destination => self.connect_destination(now, stream, pool),
                    Way::Source => self.connect_source(stream, pool),
                },
                Action::Disconnect { stream, pool } => match stream.way {
                    Way::Destination => self.disconnect_destination(now, stream, pool),
                    Way::Source => self.disconnect_source(stream, pool),
                },
            }
        }
        let finished = self
            .discovery
            .as_mut()
            .map(Discovery::take_finished)
            .unwrap_or_default();
        for (command, outcome) in finished {
            if self.camera_finished(command, outcome) {
                continue;
            }
            if let Some((asked, answer)) = self.app_commands.remove(&command) {
                let settled = self.app_settled(asked, outcome);
                answer.send(settled);
                continue;
            }
            let done = outcome == Outcome::Done;
            let Some((stream, out)) = self.connecting.remove(&command) else {
                continue;
            };
            // Let go of while its connect was on the way, as when hidden:
            // there is nothing to take in, nor to remember.
            if self.connections.pool(&stream).is_none() {
                continue;
            }
            self.connections.connected(&stream, done);
            let name = self.stream_name(&stream);
            if done {
                log(format!("{name}: connected"));
                self.remember(stream, &name);
            } else {
                log(format!("{name}: could not connect"));
                if out.0 < self.endpoints.len() {
                    self.output_mut(out).pool_source = None;
                }
            }
        }
    }

    /// Used once, a network device stays: remembered, it keeps its device
    /// off the network.
    fn remember(&self, stream: RemoteStream, name: &str) {
        if !self.config.is_pinned(&stream) {
            self.write_back(|config| {
                config.pin(stream, name, true);
            });
        }
    }

    /// The default entity's place among the endpoints, which carries the
    /// pools.
    fn default_index(&self) -> Option<usize> {
        self.endpoints
            .iter()
            .position(|endpoint| endpoint.config.is_default)
    }

    /// The default entity's pool talkers as a listener's binding names
    /// them: its entity ID and each pool output's index. A listener bound
    /// to any other talker, this computer's included, is someone else's.
    fn pool_talkers(&self) -> Vec<(EntityId, u16)> {
        let Some(index) = self.default_index() else {
            return Vec::new();
        };
        let endpoint = &self.endpoints[index];
        let own = endpoint.entity.entity_id();
        (0u16..)
            .map_while(|pool| endpoint.pool_output(pool))
            .map(|output| (own, output))
            .collect()
    }

    /// Lets go of each source whose pool listener another controller bound
    /// elsewhere, or unbound, since the daemon bound it: it is theirs now,
    /// and its device stays unconnected until apps stop recording from it
    /// and start again, rather than the daemon taking it back. Then says
    /// which pool listeners other controllers hold, which no source takes.
    fn check_pool_listeners(&mut self) {
        let Some(index) = self.default_index() else {
            return;
        };
        let taken: Vec<(RemoteStream, u16)> = self
            .connections
            .links()
            .into_iter()
            .filter(|(stream, _)| stream.way == Way::Source)
            .filter_map(|(stream, pool)| {
                let input = self.endpoints[index].pool_input(pool)?;
                (!self.binds_own(index, input, stream)).then_some((stream, input))
            })
            .collect();
        for (stream, input) in taken {
            log(format!(
                "{}: another controller took its source listener",
                self.stream_name(&stream)
            ));
            self.connections.connected(&stream, false);
            self.input_mut(In(index, input)).pool_sink = None;
        }
        let ours: Vec<u16> = self
            .connections
            .links()
            .into_iter()
            .filter(|(stream, _)| stream.way == Way::Source)
            .map(|(_, pool)| pool)
            .collect();
        let endpoint = &self.endpoints[index];
        let held: Vec<u16> = (0u16..)
            .map_while(|pool| endpoint.pool_input(pool).map(|input| (pool, input)))
            .filter(|(pool, input)| {
                !ours.contains(pool) && endpoint.entity.input_binding(*input).is_some()
            })
            .map(|(pool, _)| pool)
            .collect();
        self.connections.set_held_listeners(held);
    }

    /// Takes up each destination the daemon connected whose listener the
    /// controller now reads unbound, as another controller's disconnect or
    /// the device's own word leaves it: its device no longer says
    /// connected, and while apps play into it the connections connect it
    /// again this turn, once, until apps stop playing into it and start
    /// again. One that restarts instead is read afresh, going off the list
    /// while it is, and is connected again as it comes back. One bound to
    /// another talker is busy, which the connections forget.
    fn check_destinations(&mut self) {
        let Some(index) = self.default_index() else {
            return;
        };
        let unbound: Vec<(RemoteStream, u16)> = self
            .connections
            .links()
            .into_iter()
            .filter(|(stream, _)| {
                stream.way == Way::Destination
                    && self.connections.state(stream) == Some(devices::DeviceState::Connected)
                    && self
                        .found
                        .iter()
                        .any(|found| found.stream == *stream && found.bound_to.is_none())
            })
            .collect();
        for (stream, pool) in unbound {
            if let Some(output) = self.endpoints[index].pool_output(pool) {
                self.output_mut(Out(index, output)).pool_source = None;
            }
            let name = self.stream_name(&stream);
            if self.connections.unbound(&stream) {
                log(format!(
                    "{name}: its listener was unbound, connecting it again"
                ));
            } else {
                log(format!(
                    "{name}: its listener was unbound again, so it stays unconnected until apps stop playing into it and start again"
                ));
            }
        }
    }

    /// Lets go of each listener on another device bound to one of the
    /// default entity's pool talkers that the daemon has no connection
    /// for, as a crash, a power cut or a stop that couldn't reach it left
    /// it: the stream it waits for no longer comes. Once each, until the
    /// controller reads it unbound. Only the daemon's own pool talkers
    /// count: a binding to another of this computer's talkers, plaa's or
    /// triib's, is theirs.
    fn release_stale(&mut self, now: Instant) {
        let pool = self.pool_talkers();
        let bound: Vec<RemoteStream> = self
            .found
            .iter()
            .filter(|found| found.bound_to.is_some_and(|talker| pool.contains(&talker)))
            .map(|found| found.stream)
            .collect();
        // Read unbound, or bound elsewhere: done with.
        self.releasing.retain(|stream| bound.contains(stream));
        let stale: Vec<RemoteStream> = bound
            .into_iter()
            .filter(|stream| {
                self.connections.pool(stream).is_none() && !self.releasing.contains(stream)
            })
            .collect();
        for stream in stale {
            self.releasing.insert(stream);
            if let Some(discovery) = &mut self.discovery {
                discovery.disconnect(now, (stream.entity, stream.index));
            }
            log(format!(
                "{}: bound to a pool talker with no connection here, released",
                self.stream_name(&stream)
            ));
        }
    }

    /// Whether input `input` of entity `index` is bound to `stream`, the
    /// talker output the daemon bound it to.
    fn binds_own(&self, index: usize, input: u16, stream: RemoteStream) -> bool {
        self.endpoints[index]
            .entity
            .input_binding(input)
            .is_some_and(|binding| {
                binding.talker == stream.entity && binding.talker_unique_id == stream.index
            })
    }

    /// A stream on another device's name, as found.
    fn stream_name(&self, stream: &RemoteStream) -> String {
        self.found
            .iter()
            .find(|found| found.stream == *stream)
            .map_or_else(|| stream.to_string(), |found| found.name.clone())
    }

    /// Connects destination `stream` to pool talker `pool`: the talker
    /// takes the listener's current format and sends what apps play into
    /// the device, and the controller binds the listener to it.
    fn connect_destination(&mut self, now: Instant, stream: RemoteStream, pool: u16) {
        let name = self.stream_name(&stream);
        let format = self
            .found
            .iter()
            .find(|found| found.stream == stream)
            .and_then(|found| found.format);
        let index = self.default_index();
        let output = index.and_then(|index| self.endpoints[index].pool_output(pool));
        let shared = self
            .network_devices
            .get(&stream)
            .map(|(_, device)| device.shared());
        let (Some(index), Some(output), Some(format), Some(shared)) =
            (index, output, format, shared)
        else {
            log(format!(
                "{name}: no pool talker or format to connect it with"
            ));
            self.connections.connected(&stream, false);
            return;
        };
        let offered = self.endpoints[index]
            .entity
            .model()
            .outputs
            .get(usize::from(output))
            .is_some_and(|model| model.formats.iter().any(|offered| offered.admits(format)));
        if !offered {
            log(format!(
                "{name}: its format {:#018x} is not one the pool sends",
                format.0
            ));
            self.connections.connected(&stream, false);
            return;
        }
        self.set_own_format(index, atdecc::DescriptorType::STREAM_OUTPUT, output, format);
        let out = Out(index, output);
        self.output_mut(out).pool_source = Some(shared);
        if self.output(out).talker.is_some() {
            self.start_talker(out);
        }
        let talker = (self.endpoints[index].entity.entity_id(), output);
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        let command = discovery.connect(now, talker, (stream.entity, stream.index));
        self.connecting.insert(command, (stream, out));
        log(format!(
            "{name}: connecting to destination talker {}",
            pool + 1
        ));
    }

    /// Lets go of destination `stream`: the controller unbinds its
    /// listener, and pool talker `pool` goes back to silence.
    fn disconnect_destination(&mut self, now: Instant, stream: RemoteStream, pool: u16) {
        if let Some(index) = self.default_index()
            && let Some(output) = self.endpoints[index].pool_output(pool)
        {
            self.output_mut(Out(index, output)).pool_source = None;
        }
        if let Some(discovery) = &mut self.discovery {
            discovery.disconnect(now, (stream.entity, stream.index));
        }
        // Asked once: no stale binding until the controller reads it.
        self.releasing.insert(stream);
        self.log_released(stream);
    }

    /// That a network device was let go of: off the network, no longer
    /// shown, or unused for [`RELEASE`].
    fn log_released(&self, stream: RemoteStream) {
        let why = if !self.found.iter().any(|found| found.stream == stream) {
            "off the network".into()
        } else if !self.network_devices.contains_key(&stream) {
            "no longer shown".into()
        } else {
            format!("unused for {} s", RELEASE.as_secs())
        };
        log(format!("{}: released, {why}", self.stream_name(&stream)));
    }

    /// Connects source `stream` to pool listener `pool`: the listener takes
    /// the talker's current format, fills the device apps record from, and
    /// is bound to the talker as the daemon's controller would bind it. A
    /// talker's stream is multicast, so this takes it from no one.
    fn connect_source(&mut self, stream: RemoteStream, pool: u16) {
        let name = self.stream_name(&stream);
        let format = self
            .found
            .iter()
            .find(|found| found.stream == stream)
            .and_then(|found| found.format);
        let index = self.default_index();
        let input = index.and_then(|index| self.endpoints[index].pool_input(pool));
        let shared = self
            .network_devices
            .get(&stream)
            .map(|(_, device)| device.shared());
        let (Some(index), Some(input), Some(format), Some(shared)) = (index, input, format, shared)
        else {
            log(format!(
                "{name}: no pool listener or format to connect it with"
            ));
            self.connections.connected(&stream, false);
            return;
        };
        let taken = self.endpoints[index]
            .entity
            .model()
            .inputs
            .get(usize::from(input))
            .is_some_and(|model| model.formats.iter().any(|offered| offered.admits(format)));
        if !taken {
            log(format!(
                "{name}: its format {:#018x} is not one the pool takes",
                format.0
            ));
            self.connections.connected(&stream, false);
            return;
        }
        // Bound since this turn began, by another controller: theirs.
        if self.endpoints[index].entity.input_binding(input).is_some() {
            log(format!(
                "{name}: source listener {} is another controller's",
                pool + 1
            ));
            self.connections.connected(&stream, false);
            return;
        }
        self.set_own_format(index, atdecc::DescriptorType::STREAM_INPUT, input, format);
        self.input_mut(In(index, input)).pool_sink = Some(shared);
        self.own_acmp(
            index,
            AcmpMessageType::BIND_RX_COMMAND,
            (stream.entity, stream.index),
            input,
        );
        // Bound at once, here: its probe of the talker goes on as any bound
        // input's does.
        self.connections.connected(&stream, true);
        log(format!("{name}: connected to source listener {}", pool + 1));
        self.remember(stream, &name);
    }

    /// Lets go of source `stream`: pool listener `pool` is unbound, where it
    /// is still bound as the daemon bound it, and stops filling the device.
    fn disconnect_source(&mut self, stream: RemoteStream, pool: u16) {
        if let Some(index) = self.default_index()
            && let Some(input) = self.endpoints[index].pool_input(pool)
        {
            self.input_mut(In(index, input)).pool_sink = None;
            if self.binds_own(index, input, stream) {
                self.own_acmp(
                    index,
                    AcmpMessageType::UNBIND_RX_COMMAND,
                    (stream.entity, stream.index),
                    input,
                );
            }
        }
        self.log_released(stream);
    }

    /// An app's ask for its own entity, to remove it, or for the network:
    /// the entity's in the file, answered once it runs; the network's
    /// once the controller has read it.
    fn app_ask(&mut self, ask: AppAsk, answer: Answer) {
        let refuse = |answer: Answer, why: String| answer.send_app(&AppAnswer::Refused { why });
        let path = self.path.clone();
        match ask {
            AppAsk::Entity { app, name, streams } => {
                if streams.is_empty() {
                    refuse(answer, "no streams asked for".into());
                    return;
                }
                let Some(path) = path else {
                    refuse(answer, "the daemon runs without a file".into());
                    return;
                };
                let edited = crate::config::edit_at(&path, |config| {
                    config.app_entity(&app, &name, &streams)
                });
                match edited {
                    Ok(Some((instance, changed))) => {
                        if changed {
                            self.touched = true;
                            log(format!(
                                "{}: {app}'s entity, instance {instance}, as {app} asked",
                                self.file_name()
                            ));
                        }
                        self.entity_waiting.push(EntityWaiting {
                            until: self.elapsed() + ENTITY_WAIT,
                            app,
                            asked: streams,
                            answer,
                        });
                    }
                    Ok(None) => refuse(answer, "no instance is free".into()),
                    Err(error) => refuse(answer, error.to_string()),
                }
            }
            AppAsk::RemoveEntity { app } => {
                let Some(path) = path else {
                    refuse(answer, "the daemon runs without a file".into());
                    return;
                };
                match crate::config::edit_at(&path, |config| config.remove_app_entity(&app)) {
                    Ok(true) => {
                        self.touched = true;
                        log(format!(
                            "{}: {app}'s entity removed, as {app} asked",
                            self.file_name()
                        ));
                        answer.send_app(&AppAnswer::Done);
                    }
                    Ok(false) => refuse(answer, format!("{app} has no entity")),
                    Err(error) => refuse(answer, error.to_string()),
                }
            }
            AppAsk::Entities => {
                self.start_app_controller("an app's look at the network");
                let due = self.controller_since.unwrap_or_default() + FIND_LISTENER;
                self.entities_waiting.push((due, answer));
            }
            AppAsk::Watch => {
                self.start_app_controller("an app watching the network");
                if self.watchers.is_empty() {
                    self.net_told.clear();
                    self.net_revision = None;
                }
                self.tell_network(true);
                let watcher = answer.into_socket();
                let told = self.net_told.values().all(|entity| {
                    crate::ring::send_now(watcher.as_fd(), &AppAnswer::Arrived(entity.clone()))
                });
                if told {
                    self.watchers.push(watcher);
                }
            }
        }
    }

    fn start_app_controller(&mut self, why: &str) {
        if self.discovery.is_none() {
            self.app_controller = true;
            self.update_discovery();
            log(format!("controller started, for {why}"));
        }
    }

    /// Answers apps' asks for their entities as they run, or refuses
    /// those that took too long, and their looks at the network as it is
    /// read; then tells those watching it what changed.
    fn answer_apps(&mut self) {
        let now = self.elapsed();
        for waiting in std::mem::take(&mut self.entity_waiting) {
            match self.app_entity(&waiting.app, &waiting.asked) {
                Some(entity) => waiting.answer.send_app(&AppAnswer::Entity(entity)),
                None if now >= waiting.until => {
                    let why = format!("its entity did not start in {} s", ENTITY_WAIT.as_secs());
                    waiting.answer.send_app(&AppAnswer::Refused { why });
                }
                None => self.entity_waiting.push(waiting),
            }
        }
        if self.entities_waiting.iter().any(|(due, _)| *due <= now) {
            let entities = self
                .discovery
                .as_ref()
                .map(Discovery::net_entities)
                .unwrap_or_default();
            let (due, later) = std::mem::take(&mut self.entities_waiting)
                .into_iter()
                .partition(|(due, _)| *due <= now);
            self.entities_waiting = later;
            for (_, answer) in due {
                answer.send_app(&AppAnswer::Entities {
                    entities: entities.clone(),
                });
            }
        }
        self.tell_network(false);
    }

    /// The entity `app` owns as it runs with the streams `asked`, each with
    /// its ring: none while it doesn't, as before the file is read again.
    fn app_entity(&self, app: &str, asked: &[AppStream]) -> Option<AppEntity> {
        let endpoint = self
            .endpoints
            .iter()
            .find(|endpoint| endpoint.config.app.as_deref() == Some(app))?;
        let instance = endpoint.config.instance_at(endpoint.place);
        let rings = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        let mut refs = (Vec::new(), Vec::new());
        for (out, direction) in [(false, Direction::In), (true, Direction::Out)] {
            let places = (0..endpoint.streams.len())
                .filter(|&place| endpoint.streams[place].direction == direction);
            let order = if out {
                &endpoint.out_streams
            } else {
                &endpoint.in_streams
            };
            let wanted: Vec<&AppStream> = asked.iter().filter(|stream| stream.out == out).collect();
            let found: Vec<usize> = places.take(wanted.len()).collect();
            if found.len() < wanted.len() {
                return None;
            }
            for (wanted, place) in wanted.into_iter().zip(found) {
                let stream = &endpoint.streams[place];
                let alike = stream.name == wanted.name
                    && stream.channels == wanted.channels
                    && stream.ring_frames == wanted.ring_frames
                    && stream.is_ring();
                let index = order.iter().position(|&at| at == place)?;
                let stream = StreamRef {
                    instance,
                    index: u16::try_from(index).ok()?,
                };
                if !alike || !rings.contains_key(&(out, stream)) {
                    return None;
                }
                if out { &mut refs.1 } else { &mut refs.0 }.push(stream);
            }
        }
        Some(AppEntity {
            instance,
            entity_id: endpoint.entity.entity_id().0,
            inputs: refs.0,
            outputs: refs.1,
        })
    }

    /// Tells the apps watching the network what changed since they were
    /// last told, as the controller read it, at most each 100 ms unless
    /// `now`. An app that can't take it is dropped, to watch again.
    fn tell_network(&mut self, now: bool) {
        let since = self.elapsed();
        if self.watchers.is_empty() && !now || !now && since < self.net_told_at + TELL_NETWORK_EVERY
        {
            return;
        }
        let Some(discovery) = &self.discovery else {
            return;
        };
        let revision = discovery.revision();
        if self.net_revision == Some(revision) {
            return;
        }
        self.net_revision = Some(revision);
        self.net_told_at = since;
        let read: BTreeMap<u64, NetEntity> = discovery
            .net_entities()
            .into_iter()
            .map(|entity| (entity.entity_id, entity))
            .collect();
        let events = net_events(&self.net_told, &read);
        self.net_told = read;
        self.watchers.retain(|watcher| {
            events
                .iter()
                .all(|event| crate::ring::send_now(watcher.as_fd(), event))
        });
    }

    /// Lets go of the watches of apps that went.
    fn drop_gone_watchers(&mut self) {
        self.watchers
            .retain(|watcher| !crate::ring::hung_up(watcher.as_fd()));
    }

    /// Takes an app's bind, unbind or look from the app socket: an
    /// input's at once, with the entity here; an output's once the
    /// controller, started for it where it is not running, has found the
    /// listener, and the listener answered.
    fn app_asked(&mut self, asked: Asked, answer: Answer) {
        match asked {
            Asked::Bound { out, stream } => answer.send(self.app_bound(out, stream)),
            Asked::Bind {
                out: false,
                stream,
                remote,
                format,
            } => answer.send(self.bind_input(stream, Some((remote, format)))),
            Asked::Unbind {
                out: false, stream, ..
            } => answer.send(self.bind_input(stream, None)),
            Asked::Bind { stream, format, .. } => {
                self.ask_controller(asked, answer, stream, format)
            }
            Asked::Unbind { stream, .. } => self.ask_controller(asked, answer, stream, None),
        }
    }

    /// Queues an app's bind or unbind of an output for the controller,
    /// starting the controller where it is not running, with the output
    /// set to `format` first where one is given.
    fn ask_controller(
        &mut self,
        asked: Asked,
        answer: Answer,
        stream: StreamRef,
        format: Option<u64>,
    ) {
        let Some((index, output)) = self.app_stream(true, stream) else {
            answer.send(Settled::NoStream);
            return;
        };
        if let Some(format) = format
            && !self.set_app_format(index, true, output, StreamFormat(format))
        {
            answer.send(Settled::Format);
            return;
        }
        if self.discovery.is_none() {
            self.app_controller = true;
            self.update_discovery();
            log("controller started, for an app's bind");
        }
        self.app_waiting
            .push((self.elapsed() + FIND_LISTENER, asked, answer));
        self.drive_app_binds();
    }

    /// Gives the controller each app's bind or unbind of an output whose
    /// listener it has found, and answers those it did not find in time.
    /// A listener the controller read bound to another talker is left be,
    /// as another controller's, unless an app bound it to this one since;
    /// one it read bound to the output already is bound at once.
    fn drive_app_binds(&mut self) {
        if self.app_waiting.is_empty() {
            return;
        }
        let since = self.elapsed();
        let now = self.now();
        for (until, asked, answer) in std::mem::take(&mut self.app_waiting) {
            let (stream, remote, bind) = match asked {
                Asked::Bind { stream, remote, .. } => (stream, remote, true),
                Asked::Unbind { stream, remote, .. } => (stream, remote, false),
                Asked::Bound { .. } => continue,
            };
            let listener = (EntityId(remote.entity), remote.index);
            let known = self
                .discovery
                .as_ref()
                .is_some_and(|discovery| discovery.knows(listener.0));
            if !known {
                if since < until && self.discovery.is_some() {
                    self.app_waiting.push((until, asked, answer));
                } else {
                    answer.send(Settled::NoAnswer);
                }
                continue;
            }
            let Some((index, output)) = self.app_stream(true, stream) else {
                answer.send(Settled::NoStream);
                continue;
            };
            let talker = (self.endpoints[index].entity.entity_id(), output);
            let bound_to = self
                .found
                .iter()
                .find(|found| found.stream == RemoteStream::destination(listener.0, listener.1))
                .and_then(|found| found.bound_to);
            let ours = self.app_listeners.get(&listener) == Some(&talker);
            if let Some(other) = bound_to.filter(|other| *other != talker)
                && !ours
            {
                answer.send(Settled::Elsewhere(Remote {
                    entity: other.0.0,
                    index: other.1,
                }));
                continue;
            }
            if bind && bound_to == Some(talker) {
                answer.send(Settled::Done(Some(remote)));
                continue;
            }
            let Some(discovery) = &mut self.discovery else {
                answer.send(Settled::NoAnswer);
                continue;
            };
            let command = if bind {
                discovery.connect(now, talker, listener)
            } else {
                discovery.disconnect(now, listener)
            };
            self.app_commands.insert(command, (asked, answer));
        }
    }

    /// What an app's bind or unbind of an output came to, as the
    /// controller's command finished, remembered until the controller
    /// reads the listener so.
    fn app_settled(&mut self, asked: Asked, outcome: Outcome) -> Settled {
        let (bind, stream, remote) = match asked {
            Asked::Bind { stream, remote, .. } => (true, stream, remote),
            Asked::Unbind { stream, remote, .. } => (false, stream, remote),
            Asked::Bound { .. } => return Settled::NoAnswer,
        };
        let listener = (EntityId(remote.entity), remote.index);
        if outcome == Outcome::Done {
            let talker = self
                .app_stream(true, stream)
                .map(|(index, output)| (self.endpoints[index].entity.entity_id(), output));
            match talker {
                Some(talker) if bind => {
                    self.app_listeners.insert(listener, talker);
                }
                _ => {
                    self.app_listeners.remove(&listener);
                }
            }
        }
        let name = self.stream_name(&RemoteStream::destination(
            EntityId(remote.entity),
            remote.index,
        ));
        let what = if bind { "bind" } else { "unbind" };
        match outcome {
            Outcome::Done => {
                log(format!("{name}: an app's {what} done"));
                Settled::Done(bind.then_some(remote))
            }
            Outcome::Refused(refusal) => {
                log(format!("{name}: an app's {what} refused, {refusal:?}"));
                Settled::Refused(match refusal {
                    CommandRefusal::Acmp(status) => status.0,
                    CommandRefusal::Aem(_) => AcmpStatus::NOT_SUPPORTED.0,
                })
            }
            Outcome::NoResponse | Outcome::NotPossible => {
                log(format!("{name}: an app's {what} had no answer"));
                Settled::NoAnswer
            }
        }
    }

    /// The talker an app's input is bound to, or the listener the
    /// controller read bound to an app's output, the lowest entity ID's
    /// where several are.
    fn app_bound(&self, out: bool, stream: StreamRef) -> Settled {
        let Some((index, at)) = self.app_stream(out, stream) else {
            return Settled::NoStream;
        };
        let entity = &self.endpoints[index].entity;
        if !out {
            return Settled::Done(entity.input_binding(at).map(|binding| Remote {
                entity: binding.talker.0,
                index: binding.talker_unique_id,
            }));
        }
        let talker = (entity.entity_id(), at);
        let listener = self
            .found
            .iter()
            .filter(|found| found.stream.way == Way::Destination && found.bound_to == Some(talker))
            .map(|found| Remote {
                entity: found.stream.entity.0,
                index: found.stream.index,
            })
            .min();
        Settled::Done(listener)
    }

    /// Binds an app's input to its talker, or unbinds it from whatever
    /// talker it is bound to, as BIND_RX or UNBIND_RX from the daemon's
    /// controller given to the entity here: done at once, with nothing
    /// sent but the entity's answer, and kept in the configuration as any
    /// controller's binding is.
    fn bind_input(&mut self, stream: StreamRef, bind: Option<(Remote, Option<u64>)>) -> Settled {
        let Some((index, input)) = self.app_stream(false, stream) else {
            return Settled::NoStream;
        };
        let binding = |runtime: &Self| {
            runtime.endpoints[index]
                .entity
                .input_binding(input)
                .map(|binding| Remote {
                    entity: binding.talker.0,
                    index: binding.talker_unique_id,
                })
        };
        let name = format!("{} input {}", self.endpoints[index].config.name, input + 1);
        let Some((remote, format)) = bind else {
            let Some(talker) = binding(self) else {
                return Settled::Done(None);
            };
            self.own_acmp(
                index,
                AcmpMessageType::UNBIND_RX_COMMAND,
                (EntityId(talker.entity), talker.index),
                input,
            );
            if binding(self).is_some() {
                return Settled::Refused(AcmpStatus::NOT_SUPPORTED.0);
            }
            log(format!("{name}: unbound, for an app"));
            return Settled::Done(None);
        };
        if let Some(format) = format
            && !self.set_app_format(index, false, input, StreamFormat(format))
        {
            return Settled::Format;
        }
        if binding(self) == Some(remote) {
            return Settled::Done(Some(remote));
        }
        self.own_acmp(
            index,
            AcmpMessageType::BIND_RX_COMMAND,
            (EntityId(remote.entity), remote.index),
            input,
        );
        if binding(self) != Some(remote) {
            return Settled::Refused(AcmpStatus::NOT_SUPPORTED.0);
        }
        log(format!(
            "{name}: bound to 0x{:016x} output {}, for an app",
            remote.entity, remote.index
        ));
        Settled::Done(Some(remote))
    }

    /// Sets an app's stream to `format` where the stream offers it, as a
    /// controller's SET_STREAM_FORMAT would: whether it has it now. A
    /// talker sending starts again in it.
    fn set_app_format(&mut self, index: usize, out: bool, at: u16, format: StreamFormat) -> bool {
        let stream = |runtime: &Self| {
            let model = runtime.endpoints[index].entity.model();
            let streams = if out { &model.outputs } else { &model.inputs };
            streams
                .get(usize::from(at))
                .map(|stream| (stream.current_format, stream.formats.clone()))
        };
        let Some((current, offered)) = stream(self) else {
            return false;
        };
        if current == format {
            return true;
        }
        if !offered.iter().any(|offered| offered.admits(format)) {
            return false;
        }
        let descriptor_type = if out {
            atdecc::DescriptorType::STREAM_OUTPUT
        } else {
            atdecc::DescriptorType::STREAM_INPUT
        };
        self.set_own_format(index, descriptor_type, at, format);
        if stream(self).map(|(current, _)| current) != Some(format) {
            return false;
        }
        if out && self.output(Out(index, at)).talker.is_some() {
            self.start_talker(Out(index, at));
        }
        true
    }

    /// The endpoint and stream an app names by its entity's instance and
    /// its place, unless it is one of the default entity's pool streams,
    /// which the daemon connects itself.
    fn app_stream(&self, out: bool, stream: StreamRef) -> Option<(usize, u16)> {
        let index = self
            .endpoints
            .iter()
            .position(|endpoint| endpoint.config.instance_at(endpoint.place) == stream.instance)?;
        let endpoint = &self.endpoints[index];
        let count = if out {
            endpoint.outputs.len()
        } else {
            endpoint.inputs.len()
        };
        let pool = (0u16..)
            .map_while(|pool| {
                if out {
                    endpoint.pool_output(pool)
                } else {
                    endpoint.pool_input(pool)
                }
            })
            .any(|at| at == stream.index);
        (usize::from(stream.index) < count && !pool).then_some((index, stream.index))
    }

    /// Gives input `input` of entity `index` an ACMP command from the
    /// daemon's controller about `talker`, as a controller's over the
    /// network would come: the socket never brings back the daemon's own
    /// frames, and the entity answers it as it would any controller's.
    fn own_acmp(
        &mut self,
        index: usize,
        message_type: AcmpMessageType,
        talker: (EntityId, u16),
        input: u16,
    ) {
        let controller = self
            .discovery
            .as_ref()
            .map_or(EntityId(0), Discovery::entity_id);
        let listener = (self.endpoints[index].entity.entity_id(), input);
        self.own_sequence = self.own_sequence.wrapping_add(1);
        let command = Acmpdu::command(
            message_type,
            controller,
            talker,
            listener,
            self.own_sequence,
        );
        let mut frame = [0u8; Acmpdu::FULL_LEN];
        if let Ok(length) = command.encode(&mut frame) {
            let now = self.now();
            self.endpoints[index]
                .entity
                .handle_frame(now, self.mac, &frame[..length]);
        }
    }

    /// Sets stream `at` of entity `index`, an output or an input as
    /// `descriptor_type` says, to `format`, as a controller's
    /// SET_STREAM_FORMAT would, given to the entity here.
    fn set_own_format(
        &mut self,
        index: usize,
        descriptor_type: atdecc::DescriptorType,
        at: u16,
        format: StreamFormat,
    ) {
        let target = self.endpoints[index].entity.entity_id();
        let controller = self
            .discovery
            .as_ref()
            .map_or(EntityId(0), Discovery::entity_id);
        self.own_sequence = self.own_sequence.wrapping_add(1);
        let set = atdecc::aem::SetStreamFormat {
            descriptor_type,
            index: at,
            format,
        };
        let addressing = atdecc::aem::Addressing {
            target,
            controller,
            sequence_id: self.own_sequence,
        };
        let mut frame = [0u8; 128];
        if let Ok(length) = set.encode(addressing, &mut frame) {
            let now = self.now();
            self.endpoints[index]
                .entity
                .handle_frame(now, self.mac, &frame[..length]);
        }
    }

    /// Gives each stream on another device the file shows a device of its
    /// own, as wide as its stream takes, and takes the device from one
    /// no longer shown; and keeps the names and channels the file lists
    /// for pinned and hidden streams current.
    fn sync_network_devices(&mut self) {
        let pool = self.pool_talkers();
        self.found = self
            .discovery
            .as_ref()
            .map(|discovery| discovery.found(&pool))
            .unwrap_or_default();
        let wanted: HashMap<RemoteStream, (u16, String)> =
            devices::statuses(&self.config, &self.found)
                .into_iter()
                .filter(|status| status.shown && status.channels > 0)
                .filter_map(|status| Some((status.stream()?, (status.channels, status.name))))
                .collect();
        let gone: Vec<RemoteStream> = self
            .network_devices
            .iter()
            .filter(|(stream, (channels, _))| {
                wanted.get(stream).is_none_or(|(wide, _)| wide != channels)
            })
            .map(|(stream, _)| *stream)
            .collect();
        for stream in gone {
            self.network_devices.remove(&stream);
            log(format!("{}: device removed", stream.node_name()));
        }
        if self.audio.is_none() && !wanted.is_empty() {
            match VirtualAudio::start() {
                Ok(audio) => self.audio = Some(audio),
                Err(error) => log(format!("no virtual audio devices: {error}")),
            }
        }
        if let Some(audio) = &self.audio {
            for (stream, (channels, name)) in &wanted {
                if self.network_devices.contains_key(stream) {
                    continue;
                }
                let spec = DeviceSpec {
                    name: stream.node_name(),
                    description: name.clone(),
                    channels: *channels,
                    rate: audio.rate(),
                    playback: stream.way == Way::Destination,
                };
                match audio.add(spec) {
                    Ok(device) => {
                        log(format!(
                            "{name}: device {}, {channels} channels",
                            stream.node_name()
                        ));
                        self.network_devices.insert(*stream, (*channels, device));
                    }
                    Err(error) => log(format!("{name}: no virtual audio device: {error}")),
                }
            }
        }
        let noted: Vec<(RemoteStream, String, u16)> = self
            .found
            .iter()
            .filter(|found| {
                self.config.is_pinned(&found.stream) || self.config.is_hidden(&found.stream)
            })
            .map(|found| {
                let channels = devices::device_channels(found.accepted.iter().copied());
                (found.stream, found.name.clone(), channels.unwrap_or(0))
            })
            .filter(|(stream, name, channels)| {
                self.config.clone().note_stream(stream, name, *channels)
            })
            .collect();
        if !noted.is_empty() {
            self.write_back(|config| {
                for (stream, name, channels) in &noted {
                    config.note_stream(stream, name, *channels);
                }
            });
        }
        self.sync_cameras();
    }

    /// Begins the entities no other program here answered for, once the
    /// wait [`Self::ask_before_advertising`] started is over.
    fn begin_unheld(&mut self, now: Instant, since: Duration) {
        if self.begin_at.is_none_or(|at| at > since) {
            return;
        }
        self.begin_at = None;
        for endpoint in &mut self.endpoints {
            endpoint.begin(now);
        }
        self.keep_stream_numbers();
    }

    /// Takes one endpoint off the network while another program advertises
    /// its entity ID: its streams withdrawn, its threads and devices
    /// ended, without a departure, which would take the other program's
    /// entity from controllers too.
    fn hold_endpoint(&mut self, index: usize) {
        self.retire_outputs(index, &[]);
        for out in self.outs().into_iter().filter(|out| out.0 == index) {
            self.output_mut(out).talker = None;
            self.withdraw_talker(out);
        }
        for input in self.ins().into_iter().filter(|input| input.0 == index) {
            self.stop_listener(input);
        }
        let endpoint = self.endpoints.remove(index);
        log(format!(
            "{}: another program here advertises {} as its own entity, such as an older plaa; \
             off the network until it departs",
            endpoint.config.name,
            endpoint.entity.entity_id()
        ));
    }

    /// Starts the entities held off the network whose other program
    /// departed, or was not heard for as long as it said its advertisement
    /// stays valid.
    fn release_held(&mut self) {
        let since = self.elapsed();
        let before = self.held.len();
        self.held.retain(|_, until| *until > since);
        if self.held.len() < before {
            log("another program's entity left; starting ours again");
            let config = self.config.clone();
            if !self.apply(&config) {
                log("could not start it in place; it starts with the next change");
            }
        }
    }

    /// Stops one endpoint while the others go on: its streams'
    /// declarations withdrawn, its threads and virtual audio devices
    /// ended, and its departure said.
    fn stop_endpoint(&mut self, index: usize) {
        self.retire_outputs(index, &[]);
        for out in self.outs().into_iter().filter(|out| out.0 == index) {
            self.output_mut(out).talker = None;
            self.withdraw_talker(out);
        }
        for input in self.ins().into_iter().filter(|input| input.0 == index) {
            self.stop_listener(input);
        }
        let mut endpoint = self.endpoints.remove(index);
        endpoint.entity.depart();
        let now = self.now();
        while let Some((destination, bytes)) = endpoint.entity.poll_transmit() {
            let _ = self.avtp.send(destination, &bytes);
            // Our other entities hear it too, as the socket never brings
            // our own frames back.
            if destination == ADP_ACMP_MULTICAST || destination == self.mac {
                for other in &mut self.endpoints {
                    other.entity.handle_frame(now, self.mac, &bytes);
                }
            }
        }
        log(format!("{} stopped", endpoint.config.name));
    }

    /// Hands endpoint `index` over to `made`, the same entity whose
    /// streams changed, in place of stopping it: its streams that run as
    /// before go on in `made`, with their threads, virtual devices,
    /// reservations, bindings and probes; the others stop. The entity
    /// takes over without leaving, as `Entity::take_over` has it.
    fn hand_over(&mut self, now: Instant, index: usize, made: &mut Endpoint) {
        let earlier = &self.endpoints[index];
        let kept = |input: bool, count: usize| -> Vec<u16> {
            (0..count as u16)
                .filter(|&at| made.runs_as(earlier, input, at))
                .collect()
        };
        let outputs = kept(false, earlier.outputs.len());
        let inputs = kept(true, earlier.inputs.len());
        self.retire_outputs(index, &outputs);
        for out in self.outs().into_iter().filter(|out| out.0 == index) {
            if !outputs.contains(&out.1) {
                self.output_mut(out).talker = None;
                self.withdraw_talker(out);
            }
        }
        for input in self.ins().into_iter().filter(|input| input.0 == index) {
            if !inputs.contains(&input.1) {
                self.stop_listener(input);
            }
        }
        let mut earlier = self.endpoints.remove(index);
        // The talkers of the inputs not carried on, at the same index, are
        // let go, as a talker outside Milan keeps a connection until told.
        earlier.entity.release_inputs(&inputs);
        while let Some((destination, bytes)) = earlier.entity.poll_transmit() {
            let _ = self.avtp.send(destination, &bytes);
        }
        for &at in &outputs {
            made.outputs[usize::from(at)] = std::mem::take(&mut earlier.outputs[usize::from(at)]);
        }
        for &at in &inputs {
            made.inputs[usize::from(at)] = std::mem::take(&mut earlier.inputs[usize::from(at)]);
        }
        made.group = earlier.group.clone();
        made.listening = earlier.listening.clone();
        made.clock_locked = earlier.clock_locked;
        made.clock_locks = earlier.clock_locks;
        made.clock_unlocks = earlier.clock_unlocks;
        made.go_on_as(now, &earlier.entity, &outputs, &inputs);
        if outputs.len() + inputs.len() > 0 {
            log(format!(
                "{}: {} streams go on as they were",
                made.config.name,
                outputs.len() + inputs.len()
            ));
        }
    }

    /// The configuration file, when it changed into something else: read
    /// where the watch heard it written, or its modification time moved.
    fn changed_config(&mut self) -> Option<Config> {
        let now = modified(self.path.as_ref());
        if now == self.modified && !std::mem::take(&mut self.touched) {
            return None;
        }
        self.touched = false;
        self.modified = now;
        let path = self.path.clone()?;
        match crate::store::load::<Config>(&path) {
            Ok(mut config) => {
                // The default entity, removed by hand, made again from its
                // default values.
                if config.default_entity().is_none() {
                    let name = crate::config::computer_name();
                    match crate::config::restore_default(&path, &name) {
                        Ok((restored, made)) => {
                            if made {
                                log(format!(
                                    "{}: the default entity was removed; made again as it first was",
                                    self.file_name()
                                ));
                            }
                            config = restored;
                        }
                        Err(error) => {
                            log(format!("{}: {error}", self.file_name()));
                            // Runs it unsaved, so the computer stays on
                            // the network.
                            config.ensure_default(|| name);
                        }
                    }
                }
                if config == self.config {
                    // A change that waited for a lock was taken back.
                    self.locked_config = None;
                    return None;
                }
                Some(config)
            }
            Err(error) => {
                log(format!("{}: {error}", self.file_name()));
                None
            }
        }
    }

    /// Keeps the name, stream format and binding a controller gave in
    /// the configuration.
    fn keep_settings(&mut self, index: usize) {
        let endpoint = &self.endpoints[index];
        let model = endpoint.entity.model();
        let name = model.entity_name.clone();
        let group = Some(model.group_name.clone()).filter(|group| !group.is_empty());
        let mut names: Vec<DescriptorName> = endpoint
            .entity
            .descriptor_names()
            .filter_map(|(descriptor_type, at, name)| {
                DescriptorName::new(descriptor_type, at, name)
            })
            .collect();
        // Each stream's name, format and binding, in the configured
        // streams' order: a name controllers gave it as its label.
        let mut streams = endpoint.numbered_streams();
        let label = |place: usize, given: Option<&StreamModel>| {
            given
                .map(|stream| stream.name.clone())
                .filter(|given| *given != configured_name(&endpoint.streams, place))
        };
        for (at, place) in endpoint.out_streams.iter().enumerate() {
            streams[*place].label = label(*place, model.outputs.get(at));
            streams[*place].format = model
                .outputs
                .get(at)
                .map(|stream| format!("{:#018x}", stream.current_format.0));
            let video_output = streams[*place].is_video_output();
            streams[*place].transit = (!endpoint.entity.max_transit_time_is_default(at as u16))
                .then(|| endpoint.entity.max_transit_time(at as u16))
                .flatten()
                .filter(|&nanoseconds| !(video_output && nanoseconds == video::OUTPUT_TRANSIT));
        }
        let source = model.clock_source_input(model.clock_source);
        for (at, place) in endpoint.in_streams.iter().enumerate() {
            streams[*place].label = label(*place, model.inputs.get(at));
            streams[*place].format = model
                .inputs
                .get(at)
                .map(|stream| format!("{:#018x}", stream.current_format.0));
            streams[*place].clock_source = source == Some(at as u16);
            let channels = model.inputs.get(at).map_or(0, |stream| stream.channels);
            streams[*place].mappings = (!endpoint.entity.input_mappings_are_default(at as u16))
                .then(|| endpoint.entity.input_mappings(at as u16))
                .flatten()
                .map(|mappings| {
                    let pairs = mappings
                        .iter()
                        .map(|mapping| (mapping.stream_channel, mapping.cluster_offset));
                    crate::config::mappings_text(pairs, channels)
                });
            streams[*place].bound = endpoint
                .entity
                .input_binding(at as u16)
                .map(|binding| binding_text(binding.talker, binding.talker_unique_id));
            streams[*place].bound_stream = endpoint
                .entity
                .input_binding(at as u16)
                .zip(endpoint.entity.bound_stream(at as u16))
                .map(|(binding, stream)| {
                    bound_stream_text(binding.talker, binding.talker_unique_id, stream)
                });
        }
        // The pool's streams are the daemon's, not the file's, which keeps
        // only their names.
        names.extend((endpoint.configured..streams.len()).filter_map(|place| {
            let pool = PoolStream::at(&streams, place)?;
            Some(DescriptorName::for_pool(
                pool,
                streams[place].label.as_deref()?,
            ))
        }));
        streams.truncate(endpoint.configured);
        let instance = endpoint.config.instance_at(endpoint.place);
        let place = endpoint.place;
        let defaults = self
            .config
            .endpoints
            .get(place)
            .is_some_and(|entry| entry.streams.is_empty());
        let keep = |entry: &mut EndpointConfig| {
            let before = entry.clone();
            entry.name.clone_from(&name);
            entry.group.clone_from(&group);
            entry.names.clone_from(&names);
            entry.keep_controller_settings(&streams, defaults);
            *entry != before
        };
        let Some(entry) = self.config.endpoints.get_mut(place) else {
            return;
        };
        if !keep(entry) {
            return;
        }
        // Into what the file holds now, by the entity's instance, so an
        // app's change since the daemon read it stays; the daemon reads
        // that change as it reads any.
        self.write_back(|now| {
            if let Some(entry) = now.entity_mut(instance) {
                keep(entry);
            }
        });
    }

    /// Keeps the stream IDs of every entity's outputs in the configuration, for the next start.
    fn keep_stream_numbers(&mut self) {
        for index in 0..self.endpoints.len() {
            let endpoint = &self.endpoints[index];
            let mut streams = endpoint.numbered_streams();
            streams.truncate(endpoint.configured);
            let instance = endpoint.config.instance_at(endpoint.place);
            let Some(entry) = self.config.endpoints.get_mut(endpoint.place) else {
                continue;
            };
            let before = entry.clone();
            entry.keep_stream_numbers(&streams);
            if *entry != before {
                self.write_back(|now| {
                    if let Some(entry) = now.entity_mut(instance) {
                        entry.keep_stream_numbers(&streams);
                    }
                });
            }
        }
    }

    /// Mutes an entity's call output, in place and in the file, once the
    /// app taking its calls has left the session bus while it was unmuted,
    /// or the bus doesn't answer ([`CallAppGone`]), asking the bus at each
    /// look while it is, where the last check has been answered.
    fn watch_call_apps(&mut self) {
        let now = std::time::Instant::now();
        if self
            .endpoints
            .iter()
            .any(|endpoint| endpoint.call_bus().is_some())
        {
            crate::wake::monitor_owners();
        }
        for index in 0..self.endpoints.len() {
            let endpoint = &mut self.endpoints[index];
            if let Some(because) = endpoint.call_app_gone(now) {
                self.mute_call_output(index, &because);
            } else if let Some(bus) = endpoint.call_watch()
                && endpoint.call_app.check(&bus)
            {
                endpoint.call_checked = Some(now);
            }
        }
    }

    /// Mutes endpoint `index`'s call output, in place and in the file, the journal saying `because`.
    fn mute_call_output(&mut self, index: usize, because: &str) {
        let endpoint = &mut self.endpoints[index];
        endpoint.mute_call(because);
        let instance = endpoint.config.instance_at(endpoint.place);
        if let Some(entry) = self.config.endpoints.get_mut(endpoint.place) {
            entry.set_call_muted(true);
        }
        self.write_back(|file| {
            if let Some(entry) = file.entity_mut(instance) {
                entry.set_call_muted(true);
            }
        });
    }

    /// Starts or stops every camera output's capture as its listeners, mute and stream say.
    fn update_captures(&mut self) {
        for index in 0..self.endpoints.len() {
            for at in 0..self.endpoints[index].outputs.len() {
                let Ok(at) = u16::try_from(at) else {
                    continue;
                };
                if self.endpoints[index]
                    .out_config(at)
                    .capture_device()
                    .is_some()
                    || self.output(Out(index, at)).self_view.is_some()
                {
                    self.update_capture(Out(index, at));
                }
            }
        }
    }

    /// Sends a video output's camera while a listener is ready and it's unmuted, starting again where its stream changed.
    fn update_capture(&mut self, out: Out) {
        let config = self.endpoints[out.0].out_config(out.1);
        let Some(device) = config.capture_device().map(PathBuf::from) else {
            let name = self.out_name(out);
            let output = self.output_mut(out);
            output.self_view_tried = false;
            if let Some((node, _)) = output.self_view.take() {
                log(format!("{name}: camera {node} removed"));
            }
            return;
        };
        self.make_self_view(out);
        let config = self.endpoints[out.0].out_config(out.1);
        let on = !config.muted && self.output(out).app_ready > 0;
        let wanted = if on { self.capture_target(out) } else { None };
        let name = self.out_name(out);
        let output = self.output_mut(out);
        let running = output
            .capture
            .as_ref()
            .map(|capture| (&capture.device, &capture.target));
        if running == wanted.as_ref().map(|target| (&device, target)) {
            return;
        }
        let shared = output.capture_shared.clone();
        if let Some(capture) = output.capture.take() {
            drop(capture);
            log(format!(
                "{name}: the camera stops, {} pictures sent, {} dropped",
                shared.pictures(),
                shared.dropped()
            ));
        }
        let Some(target) = wanted else {
            return;
        };
        let clock = self.clock.clone();
        let self_view = self
            .output(out)
            .self_view
            .as_ref()
            .map(|(_, camera)| camera.clone());
        match crate::capture::Capture::start(
            device.clone(),
            target,
            clock,
            shared.clone(),
            self_view,
        ) {
            Ok(capture) => {
                log(format!(
                    "{name}: a listener is ready, sending {}",
                    device.display()
                ));
                self.output_mut(out).capture = Some(capture);
            }
            Err(error) => {
                log(format!("{name}: can't send {}: {error}", device.display()));
                shared.set_error(Some(format!("{}: {error}", device.display())));
            }
        }
    }

    /// Lists a camera output's self view in PipeWire, once PipeWire runs: a camera of its own showing what it sends.
    fn make_self_view(&mut self, out: Out) {
        if self.output(out).self_view_tried {
            return;
        }
        let Some(audio) = &self.audio else {
            return;
        };
        let name = self.out_name(out);
        let node = self_view_name(
            self.endpoints[out.0].entity.entity_id().0,
            usize::from(out.1),
        );
        let made = audio.add_camera(CameraSpec {
            name: node.clone(),
            description: format!("{name} (self)"),
            sizes: vec![crate::capture::MJPEG_SIZE],
            frame_rate: video::CAMERA_RATE,
        });
        let output = self.output_mut(out);
        output.self_view_tried = true;
        match made {
            Ok(camera) => {
                log(format!("{name}: camera {node} shows what it sends"));
                output.self_view = Some((node, camera));
            }
            Err(error) => log(format!("{name}: no camera showing what it sends: {error}")),
        }
    }

    /// Where a camera output's stream goes, once MAAP has given it an address.
    fn capture_target(&self, out: Out) -> Option<crate::capture::Target> {
        let endpoint = &self.endpoints[out.0];
        let (stream_id, destination) = endpoint.entity.output_stream(out.1)?;
        if destination == UNADDRESSED {
            return None;
        }
        let format = endpoint
            .entity
            .model()
            .outputs
            .get(usize::from(out.1))?
            .current_format;
        let (_, frames) = endpoint.video_reservation(out.1, self.link_speed);
        let [_, class_b] = endpoint.entity.sr_classes();
        Some(crate::capture::Target {
            interface: self.interface.clone(),
            source: self.mac,
            destination,
            stream_id: stream_id.0,
            vlan: class_b.vlan_id,
            pcp: class_b.priority,
            interval_frames: u8::try_from(frames).unwrap_or(u8::MAX),
            transit_ns: endpoint
                .entity
                .max_transit_time(out.1)
                .unwrap_or(video::OUTPUT_TRANSIT),
            format,
            h264_size: endpoint.h264_size(out.1),
            lag: Duration::from_nanos(endpoint.out_config(out.1).video_lag_ns.unwrap_or(0)),
        })
    }

    /// Drops each app holding a camera or the Mic output on or off once two checks in a row find it gone from the session bus.
    fn watch_camera_holders(&mut self) {
        let held: HashSet<String> = self
            .endpoints
            .iter()
            .flat_map(|endpoint| endpoint.streams.iter().take(endpoint.configured))
            .filter(|stream| stream.capture_device().is_some() || stream.mic_sharing)
            .flat_map(|stream| stream.unmuted_by.iter().chain(&stream.held_off_by).cloned())
            .filter(|holder| {
                matches!(
                    crate::wake::Wake::parse(holder),
                    Some(crate::wake::Wake::DBus(_))
                )
            })
            .collect();
        self.holders.retain(|holder, _| held.contains(holder));
        if !held.is_empty() {
            crate::wake::monitor_owners();
        }
        let mut gone = Vec::new();
        for holder in held {
            let Some(crate::wake::Wake::DBus(bus)) = crate::wake::Wake::parse(&holder) else {
                continue;
            };
            let watch = self.holders.entry(holder.clone()).or_default();
            let answers = watch.watch.answers();
            if answers > watch.answers {
                watch.answers = answers;
                watch.gone_in_a_row = if watch.watch.get() == crate::wake::AppOpen::Closed {
                    watch.gone_in_a_row.saturating_add(1)
                } else {
                    0
                };
            }
            if watch.gone_in_a_row >= 2 {
                gone.push(holder);
            } else {
                watch.watch.check(&bus);
            }
        }
        for holder in gone {
            self.holder_gone(&holder, "it has left the session bus");
        }
    }

    /// Mutes the call outputs and drops the camera holders whose apps' bus names the bus monitor said lost their owner.
    fn take_names_gone(&mut self) {
        let names = crate::wake::names_gone();
        if names.is_empty() {
            return;
        }
        for index in 0..self.endpoints.len() {
            if let Some(because) = self.endpoints[index].call_app_lost(&names) {
                self.mute_call_output(index, &because);
            }
        }
        for name in names {
            let holder = format!("dbus:{name}");
            if self.holders.contains_key(&holder) {
                self.holder_gone(&holder, "its bus name lost its owner");
            }
        }
    }

    /// Takes `holder` off every camera and Mic output it held on, in
    /// place and in the file, one muting where none is left; and off those
    /// it held off, but not while the entity's call is under way, so they
    /// stay off to the caller until it ends.
    fn holder_gone(&mut self, holder: &str, because: &str) {
        self.holders.remove(holder);
        let mut changed = false;
        for index in 0..self.endpoints.len() {
            let place = self.endpoints[index].place;
            let in_call = self.endpoints[index].call_receiving();
            let name = self.endpoints[index].config.name.clone();
            let Some(entry) = self.config.endpoints.get_mut(place) else {
                continue;
            };
            let holds = |pick: fn(&StreamConfig) -> bool, list: fn(&StreamConfig) -> &[String]| {
                entry
                    .streams
                    .iter()
                    .any(|stream| pick(stream) && list(stream).iter().any(|held| held == holder))
            };
            let camera = |stream: &StreamConfig| stream.capture_device().is_some();
            let mic = |stream: &StreamConfig| stream.mic_sharing;
            fn on(stream: &StreamConfig) -> &[String] {
                &stream.unmuted_by
            }
            fn off(stream: &StreamConfig) -> &[String] {
                &stream.held_off_by
            }
            let held = [
                (holds(camera, on), "its camera on", false),
                (holds(mic, on), "its microphone on", false),
                (holds(camera, off), "its camera off", true),
                (holds(mic, off), "its microphone off", true),
            ];
            if in_call
                && held.iter().any(|(holds, _, off)| *holds && *off)
                && self.held_through_call.insert(holder.to_owned())
            {
                log(format!(
                    "{name}: {holder} is gone, its hold off kept until the call ends"
                ));
            }
            let let_go: Vec<&str> = held
                .iter()
                .filter(|(holds, _, off)| *holds && !(*off && in_call))
                .map(|(_, what, _)| *what)
                .collect();
            if let_go.is_empty() {
                continue;
            }
            let lets_off = !in_call;
            let edit = move |entry: &mut EndpointConfig| {
                entry.set_video_unmuted(Some(holder), false);
                entry.set_mic_unmuted(Some(holder), false);
                if lets_off {
                    entry.set_video_held_off(holder, false);
                    entry.set_mic_held_off(holder, false);
                }
            };
            edit(entry);
            let wanted = entry.stream_configs();
            let instance = entry.instance_at(place);
            if lets_off {
                self.held_through_call.remove(holder);
            }
            let endpoint = &mut self.endpoints[index];
            log(format!(
                "{name}: {holder} no longer holds {}, as {because}",
                let_go.join(" and ")
            ));
            endpoint.set_camera_settings(&wanted);
            endpoint.set_muted(&wanted, Some(&format!("as {holder} is gone")));
            self.write_back(|file| {
                if let Some(entry) = file.entity_mut(instance) {
                    edit(entry);
                }
            });
            changed = true;
        }
        if changed {
            self.update_captures();
        }
    }

    /// Starts each Mic output's talker again where it reads the
    /// microphone while off or silence while on, so the microphone is
    /// open only while it is heard.
    fn update_mic_talkers(&mut self) {
        let has_mic =
            |endpoint: &Endpoint| endpoint.streams.iter().any(|stream| stream.mic_sharing);
        if !self.endpoints.iter().any(has_mic) {
            return;
        }
        for out in self.outs() {
            let config = self.endpoints[out.0].out_config(out.1);
            let open = !config.muted;
            if !config.mic_sharing
                || self.output(out).talker.is_none()
                || self.output(out).mic_open == open
            {
                continue;
            }
            let said = if open { "opens" } else { "closes" };
            log(format!("{}: {said} the microphone", self.out_name(out)));
            self.start_talker(out);
        }
    }

    /// Lists the computer's cameras again where they changed, keeps the H.264 profiles sending found, and probes one an output names once where nothing has.
    fn watch_cameras(&mut self) {
        let listed = crate::v4l2::by_id();
        if !listed
            .iter()
            .eq(self.local_cameras.iter().map(|seen| &seen.path))
        {
            self.local_cameras = listed
                .into_iter()
                .map(|path| {
                    let camera = crate::v4l2::describe(&path).unwrap_or(crate::v4l2::Camera {
                        card: String::new(),
                        bus: String::new(),
                        modes: Vec::new(),
                    });
                    let identity = crate::v4l2::identity(&path)
                        .unwrap_or_else(|| format!("{}:{}", camera.card, path.display()));
                    LocalCameraSeen {
                        path,
                        camera,
                        identity,
                    }
                })
                .collect();
        }
        let Some(file) = crate::capture::Probes::path() else {
            return;
        };
        self.probes = crate::capture::Probes::read(&file);
        let sending: Vec<(PathBuf, Option<[u8; 3]>)> = self
            .endpoints
            .iter()
            .flat_map(|endpoint| &endpoint.outputs)
            .filter_map(|output| {
                let capture = output.capture.as_ref()?;
                Some((capture.device.clone(), output.capture_shared.profile()))
            })
            .collect();
        for (device, said) in &sending {
            let Some(said) = said else {
                continue;
            };
            let Some(seen) = self.local_cameras.iter().find(|seen| &seen.path == device) else {
                continue;
            };
            let Some(mode) = crate::capture::h264_mode(&seen.camera.modes) else {
                continue;
            };
            if self.probes.find(&seen.identity, mode).is_none() {
                let probed = probed(&seen.identity, mode, *said);
                if crate::capture::Probes::add(&file, probed).is_ok() {
                    log(format!(
                        "{}: H.264 {}, as sent",
                        device.display(),
                        crate::capture::profile_name(*said)
                    ));
                }
            }
        }
        if self
            .probing
            .as_ref()
            .is_some_and(|probing| !probing.is_finished())
        {
            return;
        }
        self.probing = None;
        let named: Vec<PathBuf> = self
            .endpoints
            .iter()
            .flat_map(|endpoint| endpoint.streams.iter().take(endpoint.configured))
            .filter_map(|stream| stream.capture_device().map(PathBuf::from))
            .collect();
        for seen in &self.local_cameras {
            // Each H.264 mode at a named size is probed once, as each is offered only where calls take it.
            let unprobed = crate::capture::h264_modes(&seen.camera.modes)
                .into_iter()
                .find(|mode| {
                    self.probes.find(&seen.identity, *mode).is_none()
                        && !self
                            .probes_tried
                            .contains(&format!("{} {mode}", seen.identity))
                });
            let Some(mode) = unprobed else {
                continue;
            };
            if !named.contains(&seen.path)
                || sending.iter().any(|(device, _)| device == &seen.path)
                || !self
                    .probes_tried
                    .insert(format!("{} {mode}", seen.identity))
            {
                continue;
            }
            let (path, identity, file) = (seen.path.clone(), seen.identity.clone(), file.clone());
            log(format!("{}: probing its H.264, {mode}", path.display()));
            let spawned = std::thread::Builder::new()
                .name("camera-probe".into())
                .spawn(move || match crate::capture::probe(&path, mode) {
                    Ok(Some(said)) => {
                        let name = crate::capture::profile_name(said);
                        match crate::capture::Probes::add(&file, probed(&identity, mode, said)) {
                            Ok(()) => log(format!("{}: H.264 {name}, kept", path.display())),
                            Err(error) => log(format!(
                                "{}: H.264 {name}, not kept: {error}",
                                path.display()
                            )),
                        }
                    }
                    Ok(None) => log(format!("{}: its H.264 gave no SPS", path.display())),
                    Err(error) => log(format!(
                        "{}: can't probe its H.264: {error}",
                        path.display()
                    )),
                });
            self.probing = spawned.ok();
            break;
        }
    }

    /// The computer's cameras, for the status.
    /// The microphones the Mic output can send: "default", then PipeWire's while the daemon runs PipeWire.
    fn local_microphones(&self) -> Vec<crate::status::LocalMicrophone> {
        let default = crate::status::LocalMicrophone {
            device: "default".into(),
            card: String::new(),
        };
        let found = self.audio.iter().flat_map(VirtualAudio::microphones);
        std::iter::once(default)
            .chain(found.map(|microphone| crate::status::LocalMicrophone {
                device: format!("pipewire:NODE={}", microphone.node),
                card: microphone.description,
            }))
            .collect()
    }

    fn local_camera_statuses(&self) -> Vec<crate::status::LocalCamera> {
        self.local_cameras
            .iter()
            .map(|seen| {
                let modes = &seen.camera.modes;
                let said = crate::capture::h264_mode(modes)
                    .and_then(|mode| self.probes.find(&seen.identity, mode))
                    .map(crate::capture::Probed::said);
                let in_use = self.endpoints.iter().any(|endpoint| {
                    endpoint.outputs.iter().any(|output| {
                        output
                            .capture
                            .as_ref()
                            .is_some_and(|capture| capture.device == seen.path)
                    })
                });
                crate::status::LocalCamera {
                    device: seen.path.display().to_string(),
                    card: seen.camera.card.clone(),
                    formats: crate::capture::offers(&crate::capture::Camera::of(
                        modes.clone(),
                        &self.probes,
                        &seen.identity,
                    ))
                    .iter()
                    .map(|format| format!("{:#018x}", format.0))
                    .collect(),
                    modes: modes.iter().map(ToString::to_string).collect(),
                    encoded_only: !modes.iter().any(|mode| {
                        matches!(
                            mode.pixel_format,
                            crate::v4l2::MJPEG | crate::v4l2::JPEG | crate::v4l2::H264
                        )
                    }),
                    in_use,
                    h264_profile: said.map(crate::capture::profile_name),
                    h264_profile_idc: said.map(|said| said[0]),
                    h264_constraints: said.map(|said| said[1]),
                    h264_level_idc: said.map(|said| said[2]),
                    h264_call_ready: said.map(crate::capture::call_ready),
                }
            })
            .collect()
    }

    /// Changes the configuration file under its edit lock, as an app
    /// does, into what the file holds then.
    fn write_back(&self, change: impl FnOnce(&mut Config)) {
        let Some(path) = &self.path else {
            return;
        };
        if let Err(error) = crate::config::edit_at(path, change) {
            log(format!("{}: {error}", self.file_name()));
        }
    }

    /// Keeps a setting of the whole configuration that a controller gave
    /// in the configuration file.
    fn keep_config(&mut self) {
        let escalation = self.config.multicast_escalation;
        self.write_back(|now| now.multicast_escalation = escalation);
    }

    fn write_status(&self) {
        for endpoint in &self.endpoints {
            for state in &endpoint.outputs {
                if let Some(ring) = &state.ring {
                    ring.set_running(state.talker.is_some());
                }
            }
            for state in &endpoint.inputs {
                if let Some(ring) = &state.ring {
                    ring.set_running(state.listener.is_some());
                }
            }
        }
        let Some(path) = status_path(&self.interface) else {
            return;
        };
        // What keeps every stream of every entity from running, where
        // something does.
        let setup = self.setup();
        let blocked = setup
            .map(Setup::blocks)
            .or((!self.hardware_clock).then_some(Blocked::NoClock));
        let endpoints = self
            .endpoints
            .iter()
            .map(|endpoint| {
                let streaming = endpoint
                    .outputs
                    .iter()
                    .any(|output| output.talker.is_some());
                let listening = endpoint.inputs.iter().any(|input| input.listener.is_some());
                let bound = (0..endpoint.inputs.len() as u16)
                    .any(|input| endpoint.entity.input_binding(input).is_some());
                EndpointStatus {
                    entity_id: endpoint.entity.entity_id().to_string(),
                    name: endpoint.entity.model().entity_name.clone(),
                    default: endpoint.config.is_default,
                    held: false,
                    model: endpoint.config.model.clone(),
                    generic_model: endpoint.generic_model,
                    streams: stream_statuses(endpoint, blocked, self.link_speed),
                    state: if streaming {
                        "streaming"
                    } else if listening {
                        "listening"
                    } else if bound {
                        "bound"
                    } else if endpoint.inputs.is_empty() {
                        "waiting"
                    } else {
                        "unbound"
                    }
                    .into(),
                }
            })
            .chain(self.held_statuses())
            .collect();
        let status = DaemonStatus {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            features: crate::status::FEATURES
                .iter()
                .map(|&feature| feature.into())
                .collect(),
            started: self.started,
            interface: self.interface.clone(),
            gptp: self.gptp_text.clone(),
            foreign_mrp: self.foreign_mrp_heard(),
            config: self.path.as_ref().map(|file| file.display().to_string()),
            clock: self.ptp_status.as_ref().map(|status| ClockStatus {
                grandmaster: status.gptp.grandmaster.to_string(),
                offset: status.residual,
                end_to_end: status.lite.is_some(),
                as_capable: status.gptp.as_capable,
                grandmaster_is_us: status.grandmaster_is_us,
                priority1: Some(status.priority1),
                neighbor_rate_ppb: status.neighbor_rate_ppb,
            }),
            setup,
            sharers: self.sharers.statuses(),
            endpoints,
            devices: devices::statuses(&self.config, &self.found)
                .into_iter()
                .map(|mut status| {
                    if let Some(state) = status
                        .stream()
                        .and_then(|stream| self.connections.state(&stream))
                    {
                        status.state = state;
                    }
                    status
                })
                .collect(),
            cameras: self.camera_statuses(),
            local_cameras: self.local_camera_statuses(),
            local_microphones: self.local_microphones(),
        };
        let _ = crate::store::save(&path, &status);
    }

    /// The entities held off the network, as their file lists them.
    fn held_statuses(&self) -> Vec<EndpointStatus> {
        self.config
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(place, entry)| {
                let id = entity_id(self.mac, entry.instance_at(place));
                self.held.contains_key(&id).then(|| EndpointStatus {
                    entity_id: id.to_string(),
                    name: entry.name.clone(),
                    default: entry.is_default,
                    held: true,
                    model: entry.model.clone(),
                    generic_model: false,
                    state: "held".into(),
                    streams: Vec::new(),
                })
            })
            .collect()
    }

    /// What it is setting up, or misses, that the entities wait on: the
    /// link while a link unit runs or it is down, then gptpd until it
    /// answers.
    fn setup(&self) -> Option<Setup> {
        let link = self.link?;
        let since = self.elapsed();
        let unit_runs = [self.link_fixed_at, self.link_reset_at]
            .into_iter()
            .flatten()
            .any(|at| since < at + LINK_SETTLE);
        let power_on = link.power.is_some_and(|power| power.eee || power.pause);
        if unit_runs && (link.carrier != Some(true) || power_on) {
            return Some(Setup::Link);
        }
        if link.carrier == Some(false) {
            return Some(Setup::NoLink);
        }
        if self.ptp_status.is_some() {
            return None;
        }
        if !profile::gptpd_installed() {
            return Some(Setup::NoGptpd);
        }
        if gptp::refused(&self.interface).is_some() || profile::ptp4l_on(&self.interface) {
            return Some(Setup::Refused);
        }
        // While it waits to see whether gptpd answers before starting it,
        // and for a moment after it starts it.
        let starting = since < GPTPD_WAIT
            || self
                .gptpd_started_at
                .is_some_and(|at| since < at + GPTPD_ANSWER);
        starting.then_some(Setup::Gptpd)
    }

    /// Writes how loud each running audio stream is each
    /// [`meters::EVERY`] while an app asks, and removes the meters once
    /// none does.
    fn write_meters(&mut self) {
        if self.meters_looked.elapsed() >= METERS_LOOK {
            self.meters_looked = Clock::now();
            let wanted = meters::wanted(&self.interface);
            if self.meters_wanted && !wanted {
                meters::remove(&self.interface);
                self.meter_peaks.clear();
            }
            self.meters_wanted = wanted;
        }
        if !self.meters_wanted || self.meters_written.elapsed() < meters::EVERY {
            return;
        }
        self.meters_written = Clock::now();
        let mut peaks = HashMap::new();
        let mut streams = Vec::new();
        for endpoint in &self.endpoints {
            let entity_id = endpoint.entity.entity_id();
            let audio = |place: Option<&usize>| {
                place
                    .and_then(|&place| endpoint.streams.get(place))
                    .is_some_and(StreamConfig::has_audio)
            };
            let outputs = endpoint
                .outputs
                .iter()
                .enumerate()
                .filter(|(at, _)| audio(endpoint.out_streams.get(*at)))
                .filter_map(|(at, output)| Some((false, at, output.talker.as_ref()?.take_peaks())));
            let inputs = endpoint
                .inputs
                .iter()
                .enumerate()
                .filter(|(at, _)| audio(endpoint.in_streams.get(*at)))
                .filter_map(|(at, input)| Some((true, at, input.listener.as_ref()?.take_peaks())));
            for (input, at, now) in outputs.chain(inputs) {
                let key = (entity_id, input, at as u16);
                let before = self.meter_peaks.get(&key).copied().unwrap_or_default();
                peaks.insert(key, now);
                streams.push(StreamMeter {
                    entity_id: entity_id.to_string(),
                    input,
                    index: at as u16,
                    peaks: [now[0].max(before[0]), now[1].max(before[1])],
                });
            }
        }
        self.meter_peaks = peaks;
        self.meters_sequence += 1;
        let _ = meters::write(
            &self.interface,
            &Meters {
                sequence: self.meters_sequence,
                streams,
            },
        );
    }

    fn next_wait(&self) -> Duration {
        let now = self.now();
        let since = self.elapsed();
        let entity = self
            .endpoints
            .iter()
            .filter_map(|endpoint| endpoint.entity.poll_timeout())
            .min()
            .map(|at| at.saturating_duration_since(now));
        let mrp = [self.port.msrp.poll_timeout(), self.port.mvrp.poll_timeout()]
            .into_iter()
            .min()
            .map(|at| at.saturating_sub(since));
        let maap = self
            .maap
            .as_ref()
            .and_then(Maap::poll_timeout)
            .map(|at| at.saturating_duration_since(now));
        let lite = [
            self.lite.as_ref().map(|lite| lite.next_refresh),
            self.lite
                .as_ref()
                .and_then(|lite| lite.repeats.iter().map(|(at, ..)| *at).min()),
            self.lite.as_ref().and_then(|lite| {
                lite.leaving_talkers
                    .values()
                    .chain(lite.leaving_listeners.values())
                    .chain(lite.leaving_refusals.values())
                    .min()
                    .copied()
            }),
            self.endpoints
                .iter()
                .flat_map(|endpoint| &endpoint.outputs)
                .filter_map(|output| output.lite.escalate_at)
                .chain(
                    self.lite
                        .iter()
                        .flat_map(|lite| lite.shared.values())
                        .filter_map(|talker| talker.escalate_at),
                )
                .min(),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| at.saturating_sub(since));
        let meters = self
            .meters_wanted
            .then(|| meters::EVERY.saturating_sub(self.meters_written.elapsed()));
        let begin = self.begin_at.map(|at| at.saturating_sub(since));
        let discovery = self
            .discovery
            .as_ref()
            .and_then(Discovery::poll_timeout)
            .map(|at| at.saturating_duration_since(now));
        [
            entity,
            mrp,
            maap,
            lite,
            meters,
            begin,
            discovery,
            Some(Duration::from_millis(250)),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(Duration::from_millis(250))
    }

    fn handle(&mut self, input: Input) {
        let now = self.now();
        let since = self.elapsed();
        match input {
            Input::ConfigTouched => self.touched = true,
            Input::Avtp(source, _, bytes)
                if bytes.first() == Some(&atdecc::avtp::subtype::MAAP) =>
            {
                if let Some(maap) = &mut self.maap {
                    maap.handle_frame(now, source, &bytes);
                }
            }
            Input::Avtp(source, group, bytes) => {
                if self.lite.is_some() && source != self.mac {
                    self.cvu_heard(source, group, &bytes);
                }
                if source == self.mac {
                    self.adp_from_here(&bytes);
                }
                for endpoint in &mut self.endpoints {
                    endpoint.entity.handle_frame(now, source, &bytes);
                }
                if let Some(discovery) = &mut self.discovery {
                    discovery.handle_frame(now, source, &bytes);
                }
            }
            Input::Ptp(source, bytes) => {
                if source != self.mac {
                    self.watch_stamps(&bytes);
                }
            }
            // MRP from this computer's own address that the socket did not
            // send is another participant on the port, which this one must
            // not take for a peer's.
            Input::Msrp(source, _) | Input::Mvrp(source, _) if source == self.mac => {
                self.foreign_participant();
            }
            Input::Msrp(_, bytes) => {
                let decoded = avb_mrp::mrpdu::decode(&bytes, &msrp::FORMAT);
                if decoded
                    .leave_all
                    .contains(&msrp::attribute::TALKER_ADVERTISE)
                {
                    self.talker_leave_all(since);
                }
                self.port.msrp.handle_pdu(since, &bytes);
            }
            Input::Mvrp(_, bytes) => self.port.mvrp.handle_pdu(since, &bytes),
            Input::Gptp(status) => {
                if status.is_none() && self.ptp_status.is_none() && !self.gptp_text.ends_with("yet")
                {
                    return;
                }
                let before = self.ptp_status.take();
                self.ptp_status.clone_from(&status);
                if let Some(status) = &status {
                    let grandmaster = status.gptp.grandmaster;
                    if self.grandmaster.is_some_and(|known| known != grandmaster) {
                        self.interface_counters[GPTP_GM_CHANGED] += 1;
                    }
                    self.grandmaster = Some(grandmaster);
                    // The entities' AVB_INTERFACE reports this computer's
                    // PTP Instance as gptpd runs it.
                    let clock = (status.own_clock, status.priority1);
                    if before
                        .as_ref()
                        .is_none_or(|before| (before.own_clock, before.priority1) != clock)
                    {
                        if status.own_clock != self.own_clock {
                            log(format!(
                                "gPTP: gptpd's clock is {}, not {} from the interface's address",
                                status.own_clock, self.own_clock
                            ));
                        }
                        for endpoint in &mut self.endpoints {
                            endpoint
                                .entity
                                .set_clock(clock.0, ClockQuality::of_priority1(clock.1));
                        }
                    }
                }
                // Time that far off the last Sync keeps no gPTP time for the
                // streams, whatever the link: the entities say so, as not
                // asCapable, so controllers show them out of sync.
                let off = status
                    .as_ref()
                    .and_then(|status| status.residual)
                    .filter(|offset| offset.unsigned_abs() > OFF_SYNC);
                let state = |status: &gptp::Status| match off {
                    Some(offset) => format!("{offset} ns off it, not in sync"),
                    None if status.grandmaster_is_us => "this computer".into(),
                    None if status.gptp.as_capable => "asCapable".into(),
                    None => "not asCapable".into(),
                };
                let text = match &status {
                    Some(status) => {
                        format!("grandmaster {}, {}", status.gptp.grandmaster, state(status))
                    }
                    None => "gptpd does not answer for this interface".into(),
                };
                // gptpd's status comes every 2 s, its residual and rates
                // moving each time: only what the entities report is told.
                if text != self.gptp_text {
                    match &status {
                        Some(status) => log(format!(
                            "gPTP: grandmaster {}, peer delay {} ns, {}",
                            status.gptp.grandmaster,
                            status.gptp.propagation_delay,
                            state(status)
                        )),
                        None => log("gPTP: gptpd does not answer for this interface"),
                    }
                }
                self.gptp_text = text;
                let mut gptp = status.map(|status| status.gptp).unwrap_or_default();
                if off.is_some() {
                    gptp.as_capable = false;
                }
                for endpoint in &mut self.endpoints {
                    endpoint.entity.set_gptp(now, gptp.clone());
                }
                self.follow_profile();
            }
            Input::SharerOpened(id, writer) => {
                self.sharers.open(id, writer);
                self.sharers.tell(
                    id,
                    Notice::Hello(Hello {
                        version: sharing_protocol::VERSION,
                        features: sharing_protocol::feature::LOCAL_LISTENERS
                            | sharing_protocol::feature::LISTENERS
                            | sharing_protocol::feature::AVB_LITE
                            | sharing_protocol::feature::HANDOFF,
                    }),
                );
                // Whether it runs AVB Lite with the port comes after, with
                // its hello and entity.
                if self.lite.is_some() {
                    self.sharers.tell(id, Notice::Unavailable);
                }
            }
            Input::SharerAsked(id, request) => self.sharer_asked(id, request),
            Input::AppAsked(asked, answer) => self.app_asked(asked, answer),
            Input::AppAsk(ask, answer) => self.app_ask(ask, answer),
            Input::SharerClosed(id) => {
                let closed = self.sharers.close(id);
                for declaration in closed.streams {
                    self.withdraw_shared(closed.entity.map(EntityId), declaration);
                    self.talker_heard(declaration.stream_id);
                }
                for stream_id in closed.listens {
                    self.talker_heard(stream_id);
                }
            }
            Input::Link(link) => {
                let last = self.link.replace(link);
                if last.map(|last| last.gptpd) != Some(link.gptpd) {
                    let unit = profile::gptpd_unit(&self.interface);
                    match link.gptpd {
                        true => log(format!("gPTP: {unit} runs")),
                        false if last.is_some() => log(format!("gPTP: {unit} stopped")),
                        false => {}
                    }
                }
                let before = last.and_then(|last| last.carrier);
                // Down and up again between two looks counts too.
                let flapped = before == Some(true)
                    && link.carrier == before
                    && last.is_some_and(|last| last.changes != link.changes);
                if flapped {
                    self.interface_counters[LINK_DOWN] += 1;
                    self.interface_counters[LINK_UP] += 1;
                }
                if let Some(carrier) = link.carrier
                    && before != Some(carrier)
                {
                    let counter = if carrier { LINK_UP } else { LINK_DOWN };
                    // Down from not known yet is no change.
                    if carrier || before.is_some() {
                        self.interface_counters[counter] += 1;
                    }
                }
                // What the entities advertised while it was down reached no
                // controller, this computer's own among them.
                if flapped || (link.carrier == Some(true) && before == Some(false)) {
                    for endpoint in &mut self.endpoints {
                        endpoint.entity.link_up(now);
                    }
                    self.port_up();
                } else if self.link_down() && before == Some(true) && self.lite.is_none() {
                    for out in self.outs() {
                        self.update_talker(out);
                    }
                }
                if last.is_none() {
                    self.start_link();
                }
                self.keep_link_power(last.and_then(|last| last.power));
            }
        }
    }

    /// Runs the timers, then acts on what the entities and participants
    /// report and sends what they queued.
    fn turn(&mut self) {
        let now = self.now();
        let since = self.elapsed();
        self.begin_unheld(now, since);
        if let Some(discovery) = &mut self.discovery {
            discovery.handle_timeout(now);
        }
        if self.discovery.as_mut().is_some_and(Discovery::take_changed) {
            self.sync_network_devices();
        }
        self.drive_connections();
        self.drive_app_binds();
        for endpoint in &mut self.endpoints {
            endpoint.entity.handle_timeout(now);
        }
        self.port.handle_timeout(since);
        if let Some(maap) = &mut self.maap {
            maap.handle_timeout(now);
        }
        self.start_gptpd();
        self.lite_turn();
        while let Some((group, pdu)) = self.local_cvu.pop_front() {
            self.cvu_heard(self.mac, group, &pdu);
        }
        while let Some(event) = self.maap.as_mut().and_then(Maap::poll_event) {
            self.maap_event(event);
        }
        self.release_shared(since);
        let addressed = self.addressed();
        for out in self.outs() {
            if addressed && self.output(out).redeclare_at.is_some_and(|at| at <= since) {
                let output = self.output_mut(out);
                output.redeclare_at = None;
                output.changed_from = None;
                self.declare_talker(out);
                self.update_talker(out);
            }
        }
        loop {
            for index in 0..self.endpoints.len() {
                while let Some(event) = self.endpoints[index].entity.poll_event() {
                    self.entity_event(index, event);
                }
                while let Some(change) = self.endpoints[index].entity.take_video_change() {
                    self.video_changed(index, change);
                }
                while let Some(event) = self.endpoints[index].entity.poll_call_event() {
                    self.call_event(index, event);
                }
            }
            while let Some(registration) = self.port.msrp.poll_event() {
                self.registration(registration);
            }
            while self.port.mvrp.poll_event().is_some() {}
            let settled = self.settle_awaited();
            if !self.flush() && !settled {
                break;
            }
        }
        if self.last_counters.elapsed() >= Duration::from_secs(1) {
            self.last_counters = Clock::now();
            self.update_counters();
            for index in 0..self.endpoints.len() {
                self.update_clock_lock(index);
            }
            for endpoint in &mut self.endpoints {
                endpoint.state_call_latency();
                endpoint.state_camera_offsets();
            }
            self.update_lite_status();
        }
        if self.last_report.elapsed() >= REPORT {
            self.last_report = Clock::now();
            self.report();
        }
    }

    /// Sends what the entities and participants queued, saying whether an
    /// entity had a frame from another of ours to handle.
    fn flush(&mut self) -> bool {
        let now = self.now();
        let mut handed = false;
        // The socket never brings back its own frames, so our entities'
        // frames go to them here as well as on the wire, the sender's own
        // among them: an input bound to its own entity's output probes it.
        loop {
            let mut sent = Vec::new();
            for endpoint in &mut self.endpoints {
                while let Some((destination, bytes)) = endpoint.entity.poll_transmit() {
                    let _ = self.avtp.send(destination, &bytes);
                    if destination == ADP_ACMP_MULTICAST || destination == self.mac {
                        sent.push(bytes);
                    }
                }
            }
            if sent.is_empty() {
                break;
            }
            for bytes in sent {
                for endpoint in &mut self.endpoints {
                    endpoint.entity.handle_frame(now, self.mac, &bytes);
                }
            }
            handed = true;
        }
        // The daemon's controller, for the network devices: it reads only
        // other computers' entities, so none of ours need hear it.
        while let Some((destination, bytes)) =
            self.discovery.as_mut().and_then(Discovery::poll_transmit)
        {
            let _ = self.avtp.send(destination, &bytes);
        }
        while let Some((destination, pdu)) = self.maap.as_mut().and_then(Maap::poll_transmit) {
            let _ = self.avtp.send(destination, &pdu);
        }
        self.join_vlans();
        while let Some(pdu) = self.port.msrp.poll_transmit() {
            let _ = self.msrp.send(avb_mrp::MSRP_DESTINATION, &pdu);
        }
        handed
    }

    /// Every endpoint's stream outputs, in order.
    fn outs(&self) -> Vec<Out> {
        self.endpoints
            .iter()
            .enumerate()
            .flat_map(|(index, endpoint)| {
                (0..endpoint.outputs.len() as u16).map(move |output| Out(index, output))
            })
            .collect()
    }

    /// Every endpoint's stream inputs, in order.
    fn ins(&self) -> Vec<In> {
        self.endpoints
            .iter()
            .enumerate()
            .flat_map(|(index, endpoint)| {
                (0..endpoint.inputs.len() as u16).map(move |input| In(index, input))
            })
            .collect()
    }

    fn output(&self, out: Out) -> &OutputState {
        &self.endpoints[out.0].outputs[usize::from(out.1)]
    }

    fn output_mut(&mut self, out: Out) -> &mut OutputState {
        &mut self.endpoints[out.0].outputs[usize::from(out.1)]
    }

    fn input(&self, input: In) -> &InputState {
        &self.endpoints[input.0].inputs[usize::from(input.1)]
    }

    fn input_mut(&mut self, input: In) -> &mut InputState {
        &mut self.endpoints[input.0].inputs[usize::from(input.1)]
    }

    /// Notes each running stream whose audio device stopped since it
    /// started, as unplugged, saying so once: the stream goes on, an
    /// output sending silence and an input playing nowhere, until it
    /// starts again, and the status says why.
    fn note_audio_errors(&mut self) {
        let mut stopped = Vec::new();
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            for (at, output) in endpoint.outputs.iter().enumerate() {
                if output.audio_error.is_none()
                    && let Some(error) = output.talker.as_ref().and_then(GroupTalker::audio_error)
                {
                    stopped.push((false, index, at as u16, error));
                }
            }
            for (at, input) in endpoint.inputs.iter().enumerate() {
                if input.audio_error.is_none()
                    && let Some(Listening::Audio(listener)) = &input.listener
                    && let Some(error) = listener.audio_error()
                {
                    stopped.push((true, index, at as u16, error));
                }
            }
        }
        for (input, index, at, error) in stopped {
            if input {
                let name = self.in_name(In(index, at));
                log(format!("{name}: {error}, playing nowhere"));
                self.input_mut(In(index, at)).audio_error = Some(error);
            } else {
                let name = self.out_name(Out(index, at));
                log(format!("{name}: {error}, sending silence"));
                self.output_mut(Out(index, at)).audio_error = Some(error);
            }
        }
    }

    /// The name log lines give an output.
    fn out_name(&self, out: Out) -> String {
        self.endpoints[out.0].stream_name(false, out.1)
    }

    /// The name log lines give an input.
    fn in_name(&self, input: In) -> String {
        self.endpoints[input.0].stream_name(true, input.1)
    }

    /// Whether an output's stream is in class B, as its format decides,
    /// and video whatever its format.
    fn class_b(&self, out: Out) -> bool {
        self.endpoints[out.0]
            .entity
            .model()
            .outputs
            .get(usize::from(out.1))
            .is_some_and(|stream| stream.class_b() || stream.current_format.is_video())
    }

    /// The VLAN and priority an output's frames go out on: AVB Lite's,
    /// else its SR class's as the port declares it.
    fn tag(&self, out: Out) -> (u16, u8) {
        if self.lite.is_some() {
            return (self.media_vlan(), LITE_PRIORITY);
        }
        let domain = self.port.domains()[usize::from(self.class_b(out))];
        (domain.vlan_id, domain.priority)
    }

    /// Sends the VLAN joins that wait, before any declaration or frame of
    /// a stream on them (AVB Core 3.3).
    fn join_vlans(&mut self) {
        self.port.mvrp.handle_timeout(self.elapsed());
        while let Some(pdu) = self.port.mvrp.poll_transmit() {
            let _ = self.mvrp.send(avb_mrp::MVRP_DESTINATION, &pdu);
        }
    }

    /// Puts the endpoints and their streams on the port's SR classes as
    /// they are now (AVB Core 3.2): a talker on another priority or VLAN
    /// declares again, `at_once` where no bridge holds the old values.
    fn follow_domains(&mut self, at_once: bool) {
        let classes = self.port.domains();
        for endpoint in &mut self.endpoints {
            endpoint.entity.set_sr_classes(classes);
        }
        if self.lite.is_some() {
            return;
        }
        self.join_vlans();
        for out in self.outs() {
            let (vlan_id, priority) = self.tag(out);
            let output = self.output(out);
            let moved = output
                .declared
                .is_some_and(|before| (before.vlan_id, before.priority) != (vlan_id, priority));
            // One yet to declare declares the new values.
            if !moved || output.redeclare_at.is_some() || !self.addressed() {
                continue;
            }
            self.output_mut(out).talker = None;
            if at_once {
                self.declare_talker(out);
            } else {
                self.withdraw_talker(out);
                self.redeclare_changed(out);
            }
            if self.endpoints[out.0]
                .out_config(out.1)
                .capture_device()
                .is_some()
            {
                self.update_capture(out);
            }
        }
    }

    /// The link came up again: the port declares anew, on the classes'
    /// defaults, each VLAN before a stream on it, and the streams with a
    /// listener here start again.
    fn port_up(&mut self) {
        let since = self.elapsed();
        self.port.link_up(since);
        while let Some(registration) = self.port.msrp.poll_event() {
            self.registration(registration);
        }
        self.follow_domains(true);
        if self.lite.is_some() {
            return;
        }
        self.port.msrp.leave_all_at(since + TAKE_OVER);
        for out in self.outs() {
            self.update_talker(out);
        }
    }

    /// Whether the system says the link is down.
    fn link_down(&self) -> bool {
        self.link.and_then(|link| link.carrier) == Some(false)
    }

    /// The Talker Advertise for an output's stream, from its current
    /// format.
    fn declaration(&self, out: Out) -> Option<TalkerDeclaration> {
        let endpoint = &self.endpoints[out.0];
        let (stream_id, destination) = endpoint.entity.output_stream(out.1)?;
        let format = endpoint
            .entity
            .model()
            .outputs
            .get(usize::from(out.1))?
            .current_format;
        // Video, sent by its app or camera: the whole of an Ethernet
        // frame, as many each class B interval as the output asks, or raw
        // video's lines; audio one frame each interval of its class, which
        // its format decides, of the size the format makes.
        let (max_frame_size, max_interval_frames) = if format.is_video() {
            endpoint.video_reservation(out.1, self.link_speed)
        } else {
            let media = avb_stream::media::Media::of(format)?;
            (media.pdu_length() as u16, 1)
        };
        let (vlan_id, priority) = self.tag(out);
        Some(TalkerDeclaration {
            stream_id: stream_id.0,
            destination,
            vlan_id,
            max_frame_size,
            max_interval_frames,
            priority,
            rank: true,
            accumulated_latency: TALKER_LATENCY,
            failure: None,
            event: avb_mrp::Event::New,
        })
    }

    /// What each SR class's streams with a listener reserve: ours, and the programs' sharing the port.
    fn reserved_classes(&self) -> [shaper::Class; 2] {
        let mut classes = self.port.domains().map(|domain| shaper::Class {
            priority: domain.priority,
            ..Default::default()
        });
        if self.lite.is_some() || self.link_down() {
            return classes;
        }
        let ours = self.outs().into_iter().filter_map(|out| {
            let output = self.output(out);
            let (stream_id, _) = self.endpoints[out.0].entity.output_stream(out.1)?;
            let ready = output.redeclare_at.is_none()
                && (self.ready_remotely.get(&stream_id.0) == Some(&true)
                    || self.local_listeners(stream_id.0) > 0);
            output.declared.filter(|_| ready)
        });
        let programs = self.sharers.streams().into_iter().filter_map(|stream_id| {
            let ready = self
                .listener_states
                .get(&stream_id)
                .is_some_and(|state| state.ready())
                || self.local_listeners(stream_id) > 0;
            let declaration = self.sharers.declaration(stream_id).filter(|_| ready)?;
            let class_b = self.port.is_class_b(declaration.priority);
            Some(Reservation::of(&declaration, class_b))
        });
        for reservation in ours.chain(programs) {
            classes[usize::from(reservation.class_b)].add(
                msrp::wire_octets(reservation.max_frame_size),
                reservation.frames(),
            );
        }
        classes
    }

    /// Has the classes shaped for a stream about to start, before its first frame.
    fn raise_classes(&mut self) {
        if self.shaper.listens() {
            let said = self.shaper.raise(self.reserved_classes());
            self.shaper_said(said);
        }
    }

    /// Has the classes shaped to what they reserve now.
    fn settle_classes(&mut self) {
        if self.shaper.listens() {
            let said = self.shaper.settle(self.reserved_classes());
            self.shaper_said(said);
        }
    }

    fn shaper_said(&self, said: Option<shaper::Said>) {
        let unit = format!("avb-shaper@{}", self.interface);
        match said {
            Some(shaper::Said::Found) => log(format!("{unit} shapes the SR classes")),
            Some(shaper::Said::Gone) => log(format!("{unit} went, so the SR classes go unshaped")),
            Some(shaper::Said::Refused(why)) => {
                log(format!("{unit} leaves the SR classes unshaped: {why}"));
            }
            None => {}
        }
    }

    fn declare_talker(&mut self, out: Out) {
        let Some(declaration) = self.declaration(out) else {
            return;
        };
        self.endpoints[out.0]
            .entity
            .set_output_vlan(out.1, declaration.vlan_id);
        if self.lite.is_some()
            && let Some(declaration) = self.lite_declaration(out)
        {
            self.declare_cvu(
                self.entity_of(out.0),
                BROADCAST,
                lite::talker_message(&declaration, avb_mrp::Event::New),
            );
            self.endpoints[out.0].entity.set_output_reservation(
                out.1,
                OutputReservation {
                    ready_listeners: 0,
                    registering: true,
                },
            );
            return;
        }
        let since = self.elapsed();
        self.port
            .talk_on(since, declaration.stream_id, Some(declaration.vlan_id));
        self.join_vlans();
        self.output_mut(out).declared = Some(Reservation::of(&declaration, self.class_b(out)));
        self.port.msrp.declare(
            since,
            msrp::attribute::TALKER_ADVERTISE,
            msrp::talker_value(&declaration),
            None,
        );
        self.endpoints[out.0].entity.set_output_reservation(
            out.1,
            OutputReservation {
                ready_listeners: 0,
                registering: true,
            },
        );
    }

    /// Whether the talkers have their destination addresses.
    fn addressed(&self) -> bool {
        self.maap
            .as_ref()
            .is_some_and(|maap| maap.address(0).is_some())
    }

    /// Talkers take the addresses MAAP gave them, or stop when it lost
    /// them, and our listeners of them follow.
    fn maap_event(&mut self, event: MaapEvent) {
        let since = self.elapsed();
        let now = self.now();
        let talkers = self.outs();
        match event {
            MaapEvent::Acquired(first) => {
                log(format!("MAAP: streams go to {first} on"));
                for out in talkers {
                    let slot = self.output(out).slot;
                    let Some(address) = self.maap.as_ref().and_then(|maap| maap.address(slot))
                    else {
                        continue;
                    };
                    self.endpoints[out.0]
                        .entity
                        .set_output_destination(out.1, address);
                    // Declared again only once a bridge has let the old
                    // declaration go.
                    let at = self
                        .output(out)
                        .withdrawn_at
                        .map_or(since, |withdrawn| withdrawn + REDECLARE)
                        .max(since);
                    self.output_mut(out).redeclare_at = Some(at);
                }
                // Our inputs of our talkers find where they went.
                for input in self.ins() {
                    self.endpoints[input.0].entity.probe_again(now, input.1);
                }
            }
            MaapEvent::Lost => {
                log("MAAP: another device took the streams' addresses, claiming others");
                for out in talkers {
                    let output = self.output_mut(out);
                    output.talker = None;
                    // Declared again once MAAP gives it an address.
                    output.redeclare_at = None;
                    self.withdraw_talker(out);
                }
            }
        }
    }

    /// Notes what a bridge may hold of endpoint `index`'s outputs going away, all but `kept`.
    fn retire_outputs(&mut self, index: usize, kept: &[u16]) {
        if self.lite.is_some() {
            return;
        }
        let since = self.elapsed();
        let entity = self.entity_of(index);
        for out in self.outs().into_iter().filter(|out| out.0 == index) {
            let output = self.output(out);
            let history = output.declared.is_some() || output.given_up.iter().any(Option::is_some);
            if kept.contains(&out.1) || !history {
                continue;
            }
            let Some(declared) = self.declaration(out) else {
                continue;
            };
            let output = self.output(out);
            let mut given_up = output.given_up;
            given_up[usize::from(output.generation)] = Some(since);
            self.retired.insert(
                (entity, self.place_of(out)),
                Retired {
                    generation: output.generation,
                    given_up,
                    declared,
                    class_b: self.class_b(out),
                },
            );
        }
    }

    /// Gives outputs new where another went away lately the stream ID [`Retired::next_for`] picks.
    fn renumber_retired(&mut self, since: Duration) {
        self.retired.retain(|_, retired| retired.lasts(since));
        if self.lite.is_some() || self.retired.is_empty() {
            return;
        }
        let leave_alls = self.talker_leave_alls;
        let mut moved = false;
        for out in self.outs() {
            // An output carried on keeps its own history.
            let output = self.output(out);
            if output.declared.is_some() || output.given_up.iter().any(Option::is_some) {
                continue;
            }
            let key = (self.entity_of(out.0), self.place_of(out));
            let Some(retired) = self.retired.remove(&key) else {
                continue;
            };
            let (Some(declaration), Some((stream_id, _))) = (
                self.declaration(out),
                self.endpoints[out.0].entity.output_stream(out.1),
            ) else {
                self.retired.insert(key, retired);
                continue;
            };
            let (generation, waits) = retired.next_for(&declaration, since);
            let name = self.out_name(out);
            let output = self.output_mut(out);
            output.generation = generation;
            output.given_up = retired.given_up;
            output.given_up[usize::from(generation)] = None;
            // Only under the old stream ID may a bridge still hold the old reservation.
            output.declared = (generation == retired.generation)
                .then(|| Reservation::of(&retired.declared, retired.class_b));
            if waits {
                output.changed_from = Some(leave_alls);
                output.redeclare_at = output.redeclare_at.map(|_| since + GROWN_MOST);
                log(format!(
                    "{name}: another stream went away from its place lately, \
                     so it waits for the bridge to let that one go"
                ));
            } else if let Some(after) = retired.declare_after(generation, since) {
                output.redeclare_at = output.redeclare_at.map(|at| at.max(after));
            }
            let id = stream_generation(stream_id, generation);
            if id != stream_id {
                self.endpoints[out.0].entity.set_output_stream_id(out.1, id);
            }
            if generation != retired.generation {
                moved = true;
                log(format!(
                    "{name}: another stream went away from its place lately, \
                     so it goes on as stream {id} once the bridge lets that one go"
                ));
            }
        }
        if moved {
            self.keep_stream_numbers();
            let now = self.now();
            for input in self.ins() {
                self.endpoints[input.0].entity.probe_again(now, input.1);
            }
        }
    }

    /// An output's place among its entity's stream IDs.
    fn place_of(&self, out: Out) -> u8 {
        let stream = self.endpoints[out.0].entity.output_stream(out.1);
        stream.map_or(out.1 as u8, |(stream, _)| stream_place(stream))
    }

    /// When a talker whose format changed declares again: soon, unless its
    /// stream grew past what it declared before, through a bridge; or,
    /// with `new_stream_id_on_change`, unless its reservation changed at
    /// all.
    fn redeclare_changed(&mut self, out: Out) {
        let since = self.elapsed();
        let any_change = self.config.new_stream_id_on_change;
        let changed = self.lite.is_none()
            && self.declaration(out).is_some_and(|declaration| {
                let now = Reservation::of(&declaration, self.class_b(out));
                self.output(out)
                    .declared
                    .is_some_and(|before| before.moves_for(now, any_change))
            });
        let leave_alls = self.talker_leave_alls;
        let name = self.out_name(out);
        if changed && self.next_generation(out, since) {
            return;
        }
        let output = self.output_mut(out);
        if !changed {
            output.redeclare_at = Some(since + REDECLARE);
            output.changed_from = None;
        } else if output.changed_from.is_none() {
            output.changed_from = Some(leave_alls);
            output.redeclare_at = Some(since + GROWN_MOST);
            log(format!(
                "{name}: {}, so it waits for the bridge to let the old reservation go",
                Reservation::why(any_change)
            ));
        }
    }

    /// Moves an output whose reservation changed to its next stream ID,
    /// which a bridge holds nothing of, to declare it at once; not where
    /// that ID was given up too lately, which waits for the bridge instead.
    /// Our inputs of it find where it went.
    fn next_generation(&mut self, out: Out, since: Duration) -> bool {
        let Some((stream_id, _)) = self.endpoints[out.0].entity.output_stream(out.1) else {
            return false;
        };
        let output = self.output_mut(out);
        let next = (output.generation + 1) % GENERATIONS;
        if output.given_up[usize::from(next)].is_some_and(|at| since < at + GROWN_MOST) {
            return false;
        }
        output.given_up[usize::from(output.generation)] = Some(since);
        output.generation = next;
        // A stream new to the bridge has no old value to wait out.
        output.redeclare_at = Some(since);
        output.changed_from = None;
        let moved = stream_generation(stream_id, next);
        self.endpoints[out.0]
            .entity
            .set_output_stream_id(out.1, moved);
        log(format!(
            "{}: {}, so it goes on as stream {moved}",
            self.out_name(out),
            Reservation::why(self.config.new_stream_id_on_change)
        ));
        self.keep_stream_numbers();
        let now = self.now();
        for input in self.ins() {
            self.endpoints[input.0].entity.probe_again(now, input.1);
        }
        true
    }

    /// The bridge sent a LeaveAll for Talker Advertises: a stream whose
    /// reservation changed that heard enough since it withdrew declares a
    /// LeaveTime later.
    fn talker_leave_all(&mut self, since: Duration) {
        self.talker_leave_alls += 1;
        let heard = self.talker_leave_alls;
        for (from, until) in self.shared_held.values_mut() {
            if heard - *from >= GROWN_LEAVE_ALLS {
                *until = (*until).min(since + GROWN_AFTER);
            }
        }
        for out in self.outs() {
            let output = self.output_mut(out);
            if let Some(from) = output.changed_from
                && heard - from >= GROWN_LEAVE_ALLS
            {
                output.changed_from = None;
                output.redeclare_at = output.redeclare_at.map(|at| at.min(since + GROWN_AFTER));
            }
        }
    }

    /// Declares the programs' grown talkers whose wait for the bridge is
    /// over, as they declare them still.
    fn release_shared(&mut self, since: Duration) {
        let due: Vec<u64> = self
            .shared_held
            .iter()
            .filter(|(_, (_, until))| *until <= since)
            .map(|(stream_id, _)| *stream_id)
            .collect();
        for stream_id in due {
            self.shared_held.remove(&stream_id);
            if let Some(declaration) = self.sharers.declaration(stream_id) {
                let class_b = self.port.is_class_b(declaration.priority);
                self.shared_bandwidth
                    .insert(stream_id, bandwidth(&declaration, class_b));
                self.declare_shared(stream_id);
            }
        }
    }

    /// Withdraws a talker's declaration, which a stream needs to stop.
    fn withdraw_talker(&mut self, out: Out) {
        let Some((stream_id, _)) = self.endpoints[out.0].entity.output_stream(out.1) else {
            return;
        };
        if self.lite.is_some()
            && let Some(declaration) = self.lite_declaration(out)
        {
            let entity = self.entity_of(out.0);
            self.send_cvu(
                entity,
                BROADCAST,
                &lite::talker_message(&declaration, avb_mrp::Event::Lv),
            );
            let talker = std::mem::take(&mut self.output_mut(out).lite);
            for (listener, code) in talker.refused {
                let refusal = self.refused(declaration, code);
                self.send_cvu(
                    entity,
                    listener,
                    &lite::talker_message(&refusal, avb_mrp::Event::Lv),
                );
            }
        }
        let since = self.elapsed();
        self.port.msrp.withdraw(
            since,
            msrp::attribute::TALKER_ADVERTISE,
            &stream_id.0.to_be_bytes(),
        );
        self.port.talk_on(since, stream_id.0, None);
        self.output_mut(out).withdrawn_at = Some(since);
        self.endpoints[out.0].entity.set_output_reservation(
            out.1,
            OutputReservation {
                ready_listeners: 0,
                registering: false,
            },
        );
    }

    fn registration(&mut self, registration: Registration) {
        match registration {
            Registration::Joined {
                attribute_type: msrp::attribute::LISTENER,
                value,
                four_packed,
            } => {
                let state = ListenerState::from_number(four_packed.unwrap_or(0));
                self.listener_heard(stream_of(&value), Some(state));
            }
            Registration::Left {
                attribute_type: msrp::attribute::LISTENER,
                value,
            } => self.listener_heard(stream_of(&value), None),
            Registration::Joined {
                attribute_type: msrp::attribute::DOMAIN,
                value,
                ..
            } => {
                if let Some(domain) = self.port.adopt(self.elapsed(), &value) {
                    log(format!(
                        "MSRP: the network has class {} on priority {} and VLAN {}, and so do the streams here",
                        if domain.class_id == Domain::CLASS_A.class_id {
                            "A"
                        } else {
                            "B"
                        },
                        domain.priority,
                        domain.vlan_id,
                    ));
                    self.follow_domains(false);
                }
            }
            Registration::Joined {
                attribute_type,
                value,
                ..
            } if is_talker(attribute_type) => {
                if let Some(declaration) =
                    msrp::decode_talker(attribute_type, &value, avb_mrp::Event::JoinIn)
                {
                    self.talkers.insert(declaration.stream_id, declaration);
                    self.talker_heard(declaration.stream_id);
                }
            }
            Registration::Left {
                attribute_type,
                value,
            } if is_talker(attribute_type) => {
                let stream_id = stream_of(&value);
                if talker_left(&mut self.talkers, attribute_type, stream_id) {
                    self.talker_heard(stream_id);
                }
            }
            _ => {}
        }
    }

    /// Which of our outputs sends `stream_id`.
    fn own_talker(&self, stream_id: u64) -> Option<Out> {
        self.outs().into_iter().find(|out| {
            self.endpoints[out.0]
                .entity
                .output_stream(out.1)
                .is_some_and(|(id, _)| id.0 == stream_id)
        })
    }

    /// The stream an input settled on, its probe having found it.
    fn input_stream(&self, input: In) -> Option<atdecc::entity::ProbedStream> {
        self.endpoints[input.0].entity.input_stream(input.1)
    }

    /// A listener's declaration for one of our talkers' streams, or of a
    /// program sharing the port, changed.
    fn listener_heard(&mut self, stream_id: u64, state: Option<ListenerState>) {
        match state {
            Some(state) => self.listener_states.insert(stream_id, state),
            None => self.listener_states.remove(&stream_id),
        };
        if self.sharers.owner(stream_id).is_some() {
            self.tell_sharer(stream_id);
            return;
        }
        let ready = state.is_some_and(ListenerState::ready);
        self.ready_remotely.insert(stream_id, ready);
        if let Some(out) = self.own_talker(stream_id) {
            self.fall_back_to_one_frame(out, state);
            self.update_talker(out);
        }
    }

    /// A coded video output declared with more than one frame each interval, whose listener's reservation failed with none receiving it, as for lack of bandwidth, declares again at one (BV-60).
    fn fall_back_to_one_frame(&mut self, out: Out, state: Option<ListenerState>) {
        let endpoint = &self.endpoints[out.0];
        let coded = endpoint.out_config(out.1).is_video_output()
            && endpoint
                .entity
                .model()
                .outputs
                .get(usize::from(out.1))
                .is_some_and(|model| crate::raw::reservation(model.current_format).is_none());
        let output = self.output(out);
        if self.lite.is_some() || !coded || output.one_frame || !falls_back(output.declared, state)
        {
            return;
        }
        log(format!(
            "{}: a listener's reservation failed, so it declares again at one frame each interval",
            self.out_name(out)
        ));
        let output = self.output_mut(out);
        output.one_frame = true;
        output.talker = None;
        self.withdraw_talker(out);
        self.redeclare_changed(out);
        self.update_capture(out);
    }

    /// A program sharing the port's participant asks it to declare or
    /// withdraw one of its talkers, or to listen to a stream or stop: not
    /// while the port runs AVB Lite where the program does not run it too,
    /// nor a stream another talker here declares. It hears whether its
    /// stream was declared, and of the talker of one it listens to.
    fn sharer_asked(&mut self, id: u64, request: Request) {
        let refuse = |sharers: &mut Sharers, stream_id, refusal| {
            sharers.tell(id, Notice::Refused { stream_id, refusal });
        };
        let unable = self.lite.is_some() && !self.sharers.lite(id);
        match request {
            Request::Hello(hello) => {
                if hello.has(sharing_protocol::feature::HANDOFF) {
                    self.handed_back = Some(Clock::now());
                }
                let was = self.sharers.lite(id);
                self.sharers.said_hello(id, hello);
                self.sharer_runs_lite(id, was);
            }
            Request::Entity(entity) => {
                let was = self.sharers.lite(id);
                self.sharers.named(id, entity);
                self.sharer_runs_lite(id, was);
            }
            Request::Escalation(allowed) => self.set_escalation(allowed),
            Request::Declare(declaration) => {
                let stream_id = declaration.stream_id;
                if unable {
                    // A program of version 0 knows only this.
                    self.sharers.tell(id, Notice::Unavailable);
                    refuse(&mut self.sharers, stream_id, Refusal::Unavailable);
                    return;
                }
                let taken = self.own_talker(stream_id).is_some()
                    || self
                        .sharers
                        .owner(stream_id)
                        .is_some_and(|owner| owner != id);
                if taken {
                    refuse(&mut self.sharers, stream_id, Refusal::Taken);
                    return;
                }
                self.sharers.declared(id, declaration);
                self.sharers.tell(id, Notice::Declared(stream_id));
                self.declare_shared(stream_id);
                // Our inputs settled on it listen, and it hears of them and
                // of listeners already there for it.
                self.talker_heard(stream_id);
                self.tell_sharer(stream_id);
            }
            Request::Withdraw(stream_id) => {
                if self.sharers.owner(stream_id) != Some(id) {
                    return;
                }
                let entity = self.sharers.owner_entity(stream_id).map(EntityId);
                if let Some(declaration) = self.sharers.withdrawn(id, stream_id) {
                    self.withdraw_shared(entity, declaration);
                    self.talker_heard(stream_id);
                }
            }
            Request::Listen(stream_id) => {
                if unable {
                    refuse(&mut self.sharers, stream_id, Refusal::Unavailable);
                    return;
                }
                // Asking twice is asking once.
                if self.sharers.listen(id, stream_id) {
                    self.talker_heard(stream_id);
                }
            }
            Request::Unlisten(stream_id) => {
                if self.sharers.unlisten(id, stream_id) {
                    self.talker_heard(stream_id);
                }
            }
            Request::Unreadable(stream_id) => {
                refuse(
                    &mut self.sharers,
                    stream_id.unwrap_or(0),
                    Refusal::Unreadable,
                );
            }
            // Kinds a later version gives, which the reader skips.
            _ => {}
        }
    }

    /// A program now runs AVB Lite with the port, its hello saying so and
    /// its entity named: it hears the port's mode and, while the port runs
    /// AVB Lite, that it can declare and listen after all.
    fn sharer_runs_lite(&mut self, id: u64, was: bool) {
        if was || !self.sharers.lite(id) {
            return;
        }
        let mode = self.mode();
        self.sharers.tell_mode(mode);
        if self.lite.is_some() {
            self.sharers.tell(id, Notice::Available);
        }
    }

    /// The port's mode and AVB Lite settings, which the programs sharing
    /// it report for their entities.
    fn mode(&self) -> Mode {
        Mode {
            lite: self.lite.as_ref().map(|lite| lite.reason.0),
            media_vlan: self.media_vlan(),
            unicast_fanout: u8::try_from(self.fanout()).unwrap_or(u8::MAX),
            escalation: self.config.multicast_escalation,
        }
    }

    /// Whether streams may escalate to multicast beyond their unicast
    /// fan-out, as a controller set it on one of this computer's entities
    /// or a program's: for every talker here, which are admitted again,
    /// and every program hears of it.
    fn set_escalation(&mut self, allowed: bool) {
        log(format!(
            "AVB Lite: escalating to multicast {}",
            if allowed { "allowed" } else { "not allowed" }
        ));
        self.config.multicast_escalation = allowed;
        self.keep_config();
        self.update_lite_status();
        if self.lite.is_some() {
            self.update_own_talkers();
        }
        let mode = self.mode();
        self.sharers.tell_mode(mode);
    }

    /// Declares a program's talker on the port: by MSRP, or in AVB Lite by
    /// CVU SRP in its entity's name, sent to the listeners it admits.
    fn declare_shared(&mut self, stream_id: u64) {
        let Some(declaration) = self.sharers.declaration(stream_id) else {
            return;
        };
        let since = self.elapsed();
        let Some(lite) = &self.lite else {
            let wanted = bandwidth(&declaration, self.port.is_class_b(declaration.priority));
            let grown = self
                .shared_bandwidth
                .get(&stream_id)
                .is_some_and(|before| wanted > *before);
            if grown {
                if !self.shared_held.contains_key(&stream_id) {
                    log(format!(
                        "stream {stream_id:#018x} of a program sharing the port grew, so it waits for the bridge to let the old reservation go"
                    ));
                    self.shared_held
                        .insert(stream_id, (self.talker_leave_alls, since + GROWN_MOST));
                }
                return;
            }
            self.shared_bandwidth.insert(stream_id, wanted);
            self.port
                .talk_on(since, stream_id, Some(declaration.vlan_id));
            self.join_vlans();
            self.port.msrp.declare(
                since,
                msrp::attribute::TALKER_ADVERTISE,
                msrp::talker_value(&declaration),
                None,
            );
            return;
        };
        let escalated = lite
            .shared
            .get(&stream_id)
            .is_some_and(|talker| talker.escalated);
        let Some(entity) = self.sharers.owner_entity(stream_id).map(EntityId) else {
            return;
        };
        let declared = self.shared_lite_declaration(declaration, escalated);
        self.declare_cvu(
            entity,
            BROADCAST,
            lite::talker_message(&declared, avb_mrp::Event::New),
        );
        self.lite_update_shared(stream_id);
    }

    /// Withdraws a program's talker declaration: by MSRP, or in AVB Lite by
    /// CVU SRP in its entity's name, with the refusals it sent.
    fn withdraw_shared(&mut self, entity: Option<EntityId>, declaration: TalkerDeclaration) {
        let since = self.elapsed();
        let stream_id = declaration.stream_id;
        let Some(lite) = &mut self.lite else {
            self.shared_held.remove(&stream_id);
            self.port.msrp.withdraw(
                since,
                msrp::attribute::TALKER_ADVERTISE,
                &stream_id.to_be_bytes(),
            );
            self.port.talk_on(since, stream_id, None);
            return;
        };
        let talker = lite.shared.remove(&stream_id).unwrap_or_default();
        let Some(entity) = entity else {
            return;
        };
        let declared = self.shared_lite_declaration(declaration, talker.escalated);
        self.send_cvu(
            entity,
            BROADCAST,
            &lite::talker_message(&declared, avb_mrp::Event::Lv),
        );
        for (listener, code) in talker.refused {
            let refusal = self.refused(declared, code);
            self.send_cvu(
                entity,
                listener,
                &lite::talker_message(&refusal, avb_mrp::Event::Lv),
            );
        }
    }

    /// Tells the program sharing the port that declared `stream_id` of its
    /// listeners: those on the network as the port registers them, merged
    /// with those here, ours and the programs', which are ready as its
    /// frames reach them as they leave (35.2.4.4.1); in AVB Lite, as its
    /// copies serve them.
    fn tell_sharer(&mut self, stream_id: u64) {
        if self.lite.is_some() {
            self.lite_update_shared(stream_id);
            return;
        }
        let remote = self.listener_states.get(&stream_id).copied();
        let state = if self.local_listeners(stream_id) == 0 {
            remote
        } else {
            Some(match remote {
                Some(ListenerState::AskingFailed | ListenerState::ReadyFailed) => {
                    ListenerState::ReadyFailed
                }
                _ => ListenerState::Ready,
            })
        };
        self.raise_classes();
        self.sharers.tell_listener(stream_id, state);
    }

    /// How many listeners here take `stream_id` as it leaves: our inputs
    /// listening to it, and the programs.
    fn local_listeners(&self, stream_id: u64) -> usize {
        let ours = self
            .ins()
            .into_iter()
            .filter(|input| {
                self.input(*input).listener.is_some()
                    && self
                        .input_stream(*input)
                        .is_some_and(|stream| stream.stream_id.0 == stream_id)
            })
            .count();
        ours + self.sharers.listening(stream_id)
    }

    /// Starts an output's stream when a listener is ready for it, on the
    /// network or here, and stops it when none is.
    fn update_talker(&mut self, out: Out) {
        if self.lite.is_some() {
            self.lite_update_talker(out);
            return;
        }
        let Some((stream_id, _)) = self.endpoints[out.0].entity.output_stream(out.1) else {
            return;
        };
        let remote = self
            .ready_remotely
            .get(&stream_id.0)
            .copied()
            .unwrap_or(false);
        let local = self.local_listeners(stream_id.0);
        let listeners = usize::from(remote) + local;
        // Nothing is sent before the VLAN is joined again (AVB Core 3.3).
        let down = self.link_down();
        let ready = listeners > 0 && !down;
        let why = if down {
            "the link is down"
        } else {
            "no listener ready"
        };
        self.endpoints[out.0].entity.set_output_reservation(
            out.1,
            OutputReservation {
                ready_listeners: listeners.min(usize::from(u16::MAX)) as u16,
                registering: true,
            },
        );
        if ready {
            self.raise_classes();
        }
        let addressed = self.addressed();
        let name = self.out_name(out);
        // A video output's app sends its pictures while a listener is
        // ready, and is woken as the first gets ready.
        if self.endpoints[out.0].out_config(out.1).is_video_output() {
            let failed = self.listener_states.get(&stream_id.0).is_some_and(|state| {
                matches!(
                    state,
                    ListenerState::AskingFailed | ListenerState::ReadyFailed
                )
            });
            let sending = ready && addressed;
            let output = self.output_mut(out);
            let was = output.app_ready > 0;
            output.app_ready = if sending {
                listeners.min(usize::from(u16::MAX)) as u16
            } else {
                0
            };
            output.app_failed = failed;
            if self.endpoints[out.0]
                .out_config(out.1)
                .capture_device()
                .is_some()
            {
                self.update_capture(out);
                return;
            }
            if sending && !was {
                log(format!("{name}: a listener is ready; its app sends"));
                self.wake_app(Waking::Output(out));
            } else if !sending && was {
                log(format!("{name}: {why}; its app stops"));
            }
            return;
        }
        let output = self.output_mut(out);
        if ready && output.talker.is_none() && output.redeclare_at.is_none() && addressed {
            log(format!("{name}: a listener is ready, streaming"));
            self.start_talker(out);
        } else if !ready && let Some(talker) = output.talker.take() {
            log(format!(
                "{name}: {why}, stopping, {}",
                sent(&talker.stats())
            ));
        }
    }

    fn start_talker(&mut self, out: Out) {
        // What it sent before stops first: its place in the group is the
        // new stream's, which dropping the old one later would stop.
        self.output_mut(out).talker = None;
        let endpoint = &self.endpoints[out.0];
        let Some((stream_id, destination)) = endpoint.entity.output_stream(out.1) else {
            return;
        };
        let Some(stream) = endpoint.entity.model().outputs.get(usize::from(out.1)) else {
            return;
        };
        let transit = endpoint.entity.max_transit_time(out.1).unwrap_or(2_000_000);
        let lite = self.lite.is_some();
        let name = self.out_name(out);
        let format = stream.current_format;
        // A video output's app sends its pictures, not the daemon.
        if format.is_video() {
            return;
        }
        let ring = self.output(out).ring.clone();
        let config = endpoint.out_config(out.1);
        let mic_open = config.mic_sharing && !config.muted;
        let source = match (&self.output(out).device, &self.output(out).pool_source) {
            (Some(device), _) => Source::Shared(device.shared()),
            (None, Some(buffer)) => Source::Shared(buffer.clone()),
            (None, None) if config.clock => Source::Silence,
            (None, None) if config.mic_sharing && !mic_open => Source::Silence,
            (None, None) => match &ring {
                Some(ring) => Source::Blocks(Blocks(ring.clone())),
                None => endpoint.out_config(out.1).source(),
            },
        };
        let Some(media) = avb_stream::media::Media::of(format) else {
            log(format!(
                "{name}: could not start the stream: not a format it sends"
            ));
            return;
        };
        // A media clock goes out on the entity's audio clock, from its
        // group.
        let rate = if media.is_clock() {
            endpoint.entity.model().current_sampling_rate
        } else {
            media.sample_rate()
        };
        if let Some(ring) = &ring {
            ring.start(rate);
        }
        let mut tones = None;
        let source = if endpoint.out_config(out.1).has_tones() && !media.is_clock() {
            match signal::Tones::start(stream.channels, rate) {
                Ok((made, buffer)) => {
                    tones = Some(made);
                    Source::Shared(buffer)
                }
                Err(error) => {
                    log(format!("{name}: no tones: {error}, sending silence"));
                    source
                }
            }
        } else {
            source
        };
        let (vlan_id, priority) = self.tag(out);
        let wanted = GroupStream {
            stream_id: stream_id.0,
            destinations: if lite {
                self.output(out).lite.copies.clone()
            } else {
                vec![destination]
            },
            vlan_id,
            priority,
            format,
            max_transit_time: Duration::from_nanos(u64::from(transit)),
            source,
            channels: stream.channels,
        };
        // Every output sends from the endpoint's one group; one at another
        // rate, as the entity's moved, starts a new group.
        let group = match endpoint.group.upgrade() {
            Some(group) if group.rate() == rate => Ok(group),
            _ => TalkerGroup::start(
                GroupConfig {
                    interface: self.interface.clone(),
                    mac: self.mac,
                    rate,
                },
                MOST_STREAMS,
                self.clock.clone(),
            )
            .map(Arc::new),
        };
        // An audio device that isn't there, as on another computer than
        // the one its name came from, leaves the stream running silent.
        let followed = endpoint.followed();
        let mut audio_error = None;
        let started = group.and_then(|group| {
            self.endpoints[out.0].group = Arc::downgrade(&group);
            group.follow(followed);
            let place = usize::from(out.1);
            GroupTalker::start(&group, place, wanted.clone()).or_else(|error| {
                if wanted.source == Source::Silence {
                    return Err(error);
                }
                log(format!("{name}: {error}, sending silence"));
                audio_error = Some(error.to_string());
                let silent = GroupStream {
                    source: Source::Silence,
                    ..wanted
                };
                GroupTalker::start(&group, place, silent)
            })
        });
        match started {
            Ok(talker) => {
                talker.set_muted(self.endpoints[out.0].out_config(out.1).muted);
                let output = self.output_mut(out);
                output.talker = Some(talker);
                output.mic_open = mic_open;
                output.audio_error = audio_error;
                output.tones = tones;
            }
            Err(error) => log(format!("{name}: could not start the stream: {error}")),
        }
    }

    /// A stream's talker or listeners here changed: one Listener declaration
    /// on the port for all our inputs settled on it and the programs
    /// listening to it, as its talker declares it; then each input listens
    /// or stops, and each program hears of the talker.
    fn talker_heard(&mut self, stream_id: u64) {
        let declaration = if self.lite.is_some() {
            self.lite_listen(stream_id)
        } else {
            self.listen(stream_id)
        };
        for input in self.settled_on(stream_id) {
            self.input_heard(input, declaration);
        }
        self.sharers.tell_talker(stream_id, declaration);
        self.update_own_talkers();
    }

    /// Settles each bound input whose talker answers no probe on its stream as the talker declares it (AVB Core 4.3); whether any did.
    fn settle_awaited(&mut self) -> bool {
        let mut settled = false;
        for input in self.ins() {
            let Some(stream_id) = self.endpoints[input.0].entity.awaited_stream(input.1) else {
                continue;
            };
            let declaration = match &self.lite {
                Some(lite) => lite.talkers.get(&stream_id.0).map(|heard| heard.0),
                None => self
                    .sharers
                    .declaration(stream_id.0)
                    .or_else(|| self.talkers.get(&stream_id.0).copied()),
            };
            let Some(declaration) = declaration else {
                continue;
            };
            // AVB Lite's unicast declares no address: its copies come here.
            let destination = if declaration.destination.0 == [0; 6] {
                self.mac
            } else {
                declaration.destination
            };
            let stream = atdecc::entity::ProbedStream {
                stream_id,
                destination,
                vlan_id: declaration.vlan_id,
            };
            settled |= self.endpoints[input.0].entity.settle_input(input.1, stream);
        }
        settled
    }

    /// An input settled on a stream, moved to another, or stopped: the
    /// listeners of each, as their talkers declare them.
    fn update_listener(&mut self, input: In) {
        let stream = self.input_stream(input).map(|stream| stream.stream_id.0);
        let before = std::mem::replace(&mut self.input_mut(input).counted, stream);
        if let Some(before) = before.filter(|before| Some(*before) != stream) {
            self.talker_heard(before);
        }
        if let Some(stream) = stream {
            self.talker_heard(stream);
        }
    }

    /// Our inputs settled on `stream_id`.
    fn settled_on(&self, stream_id: u64) -> Vec<In> {
        self.ins()
            .into_iter()
            .filter(|input| {
                self.input_stream(*input)
                    .is_some_and(|stream| stream.stream_id.0 == stream_id)
            })
            .collect()
    }

    /// How many listeners here `stream_id` has: our inputs settled on it,
    /// and the programs listening to it.
    fn listeners_here(&self, stream_id: u64) -> usize {
        self.settled_on(stream_id).len() + self.sharers.listening(stream_id)
    }

    /// A stream's talker declaration: ours, a program's sharing the port,
    /// or one the port registered. Its listeners here make one Listener
    /// declaration on the port for it, unless its talker is here too: the
    /// bridge never sends our own declarations back to us, and its frames
    /// reach them as they leave.
    fn listen(&mut self, stream_id: u64) -> Option<TalkerDeclaration> {
        let since = self.elapsed();
        let own = self.own_talker(stream_id);
        let shared = self.sharers.declaration(stream_id);
        let here = own.is_some() || shared.is_some();
        let declaration = match own {
            Some(talker) if self.addressed() => self.declaration(talker),
            Some(_) => None,
            None => shared.or_else(|| self.talkers.get(&stream_id).copied()),
        };
        let wanted = declaration
            .filter(|_| !here && self.listeners_here(stream_id) > 0)
            .map(|declaration| {
                if declaration.failure.is_some() {
                    ListenerState::AskingFailed
                } else {
                    ListenerState::Ready
                }
            });
        let key = stream_id.to_be_bytes();
        match wanted {
            Some(state) => {
                if self.port_listeners.insert(stream_id, state) != Some(state) {
                    self.port.msrp.declare(
                        since,
                        msrp::attribute::LISTENER,
                        key.to_vec(),
                        Some(state.number()),
                    );
                }
            }
            None => {
                if self.port_listeners.remove(&stream_id).is_some() {
                    self.port
                        .msrp
                        .withdraw(since, msrp::attribute::LISTENER, &key);
                }
            }
        }
        if self.lite.is_none() {
            let vlan = (!here)
                .then(|| self.listened_vlan(stream_id, declaration))
                .flatten();
            self.port.listen_on(since, stream_id, vlan);
        }
        declaration
    }

    /// The VLAN of a stream listened to here: as its talker declares it,
    /// or until then as the talker answered an input's probe, joined at
    /// once so the bridge can send it here (AVB Core 3.3).
    fn listened_vlan(&self, stream_id: u64, declaration: Option<TalkerDeclaration>) -> Option<u16> {
        if let Some(declaration) = declaration {
            return (self.listeners_here(stream_id) > 0).then_some(declaration.vlan_id);
        }
        let input = *self.settled_on(stream_id).first()?;
        Some(self.input_stream(input)?.vlan_id)
    }

    /// An input settled on a stream takes its talker's declaration: its
    /// reservation as its entity reports it, and it listens while the
    /// stream is advertised, at the address its talker declares, and in
    /// AVB Lite at this computer's own, where its copies come.
    fn input_heard(&mut self, input: In, declaration: Option<TalkerDeclaration>) {
        let Some(stream) = self.input_stream(input) else {
            return;
        };
        let reservation = match declaration {
            Some(declaration) => InputReservation {
                talker_registered: declaration.failure.is_none(),
                failure: declaration
                    .failure
                    .map(|failure| (failure.code, failure.bridge_id)),
                accumulated_latency: declaration.accumulated_latency,
                registering: true,
            },
            None => InputReservation::default(),
        };
        self.endpoints[input.0]
            .entity
            .set_input_reservation(input.1, reservation);
        let advertised = declaration.filter(|declaration| declaration.failure.is_none());
        // Where the stream goes, as its talker declares it now: a probe
        // can have answered before the talker had its address, or before
        // it moved. AVB Lite's unicast declares none, and the stream keeps
        // the one probing found, so escalating moves nothing.
        let declared = advertised
            .map(|declaration| declaration.destination)
            .filter(|destination| destination.0 != [0; 6]);
        let stream = atdecc::entity::ProbedStream {
            destination: declared.unwrap_or(stream.destination),
            ..stream
        };
        let lite = self.lite.is_some();
        let mac = self.mac;
        let own = self.own_bridge_id();
        let name = self.in_name(input);
        let stopped = self.input_stopped(input);
        let state = self.input_mut(input);
        if state.listener.is_some() && (stopped || state.listening_to != Some(stream)) {
            state.listener = None;
        }
        if advertised.is_some() && !stopped && state.listener.is_none() {
            let mut destinations = vec![stream.destination];
            if lite && stream.destination != mac {
                destinations.insert(0, mac);
            }
            self.start_listener(input, stream, destinations);
        } else if advertised.is_none() && state.listener.take().is_some() {
            let why = match declaration.and_then(|declaration| declaration.failure) {
                Some(failure)
                    if lite && failure.code == FAILURE_BANDWIDTH && failure.bridge_id == own =>
                {
                    "the link has no room".to_owned()
                }
                Some(failure) => format!("the talker failed, code {}", failure.code),
                None => "the talker is gone".to_owned(),
            };
            log(format!("{name}: {why}, not listening"));
            if declaration.is_some() {
                self.camera_talker_failed(input, &why);
            }
        }
    }

    /// Whether a controller stopped `input`'s stream (STOP_STREAMING): it stays bound and reserved, and plays nothing until started again (AVB Core §5.4).
    fn input_stopped(&self, input: In) -> bool {
        self.endpoints[input.0]
            .entity
            .input_binding(input.1)
            .is_some_and(|binding| binding.flags.contains(AcmpFlags::STREAMING_WAIT))
    }

    /// Starts a listener's thread on `stream`, taking frames sent to any
    /// of `destinations`.
    fn start_listener(
        &mut self,
        input: In,
        stream: atdecc::entity::ProbedStream,
        destinations: Vec<MacAddress>,
    ) {
        // What it took before stops first, as for a talker.
        self.input_mut(input).listener = None;
        self.end_run(input);
        if self.endpoints[input.0].in_config(input.1).video {
            self.start_video(input, stream, &destinations);
            return;
        }
        let endpoint = &self.endpoints[input.0];
        let Some(model) = endpoint.entity.model().inputs.get(usize::from(input.1)) else {
            return;
        };
        let name = self.in_name(input);
        let state = self.input(input);
        // A pool listener filling a network device fills each of the
        // device's channels with the stream's own, silence past the
        // stream's: the device is as wide as the widest format its talker
        // takes, the stream only as its current one.
        let pool_channels = state.pool_sink.as_ref().map(|buffer| buffer.channels);
        let mut config = ListenerConfig {
            interface: self.interface.clone(),
            stream_id: stream.stream_id.0,
            destinations,
            format: model.current_format,
            sink: match (&state.device, &state.pool_sink, &state.ring) {
                (Some(device), ..) => Sink::Shared(device.shared()),
                (None, Some(buffer), _) => Sink::Shared(buffer.clone()),
                (None, None, _) if endpoint.in_config(input.1).clock => Sink::Discard,
                (None, None, Some(ring)) => {
                    if let Some(media) = avb_stream::media::Media::of(model.current_format) {
                        ring.start(media.sample_rate());
                    }
                    Sink::Blocks(Blocks(ring.clone()))
                }
                (None, None, None) => endpoint.in_config(input.1).sink(),
            },
            recovered: Some(state.recovered.clone()),
            // Each of its audio's channels the stream channel its cluster
            // is mapped from, where a controller mapped them otherwise, or
            // its own where the stream has other channels than its audio,
            // silence past the stream's.
            channel_map: pool_channels
                .map(|channels| (0..channels).map(Some).collect())
                .or_else(|| {
                    (!endpoint.entity.input_mappings_are_default(input.1))
                        .then(|| endpoint.entity.input_mappings(input.1))
                        .flatten()
                        .map(|mappings| {
                            let mut map = vec![None; usize::from(model.channels)];
                            for mapping in mappings {
                                if let Some(slot) = map.get_mut(usize::from(mapping.cluster_offset))
                                {
                                    *slot = Some(mapping.stream_channel);
                                }
                            }
                            map
                        })
                })
                .or_else(|| {
                    model
                        .current_format
                        .channels()
                        .is_some_and(|channels| channels != model.channels)
                        .then(|| (0..model.channels).map(Some).collect())
                }),
        };
        // An analyzed input's audio goes to its analysis, of the channels
        // the listener gives: its map's, where it has one.
        let format = model.current_format;
        let mut analysis = None;
        if endpoint.in_config(input.1).is_analyzed()
            && let Some(media) = avb_stream::media::Media::of(format)
            && !media.is_clock()
        {
            let channels = config
                .channel_map
                .as_ref()
                .map_or(media.channels(), |map| map.len() as u16);
            match signal::Analysis::start(channels, media.sample_rate()) {
                Ok((started, buffer)) => {
                    analysis = Some(started);
                    config.sink = Sink::Shared(buffer);
                }
                Err(error) => log(format!("{name}: no analysis: {error}")),
            }
        }
        // Every input takes its stream on the endpoint's one listening
        // thread, which the first to listen starts, with room for as many
        // as an entity may have, so streams added go on it too.
        let group = match endpoint.listening.upgrade() {
            Some(group) => Ok(group),
            None => ListenerGroup::start(MOST_STREAMS, self.clock.clone()).map(Arc::new),
        };
        // An audio device that isn't there, as on another computer than
        // the one its name came from, leaves the stream playing nowhere.
        let mut audio_error = None;
        let started = group.and_then(|group| {
            self.endpoints[input.0].listening = Arc::downgrade(&group);
            let place = usize::from(input.1);
            GroupListener::start(&group, place, config.clone()).or_else(|error| {
                if config.sink == Sink::Discard {
                    return Err(error);
                }
                log(format!("{name}: {error}, playing nowhere"));
                audio_error = Some(error.to_string());
                let discarding = ListenerConfig {
                    sink: Sink::Discard,
                    ..config
                };
                GroupListener::start(&group, place, discarding)
            })
        });
        match started {
            Ok(listener) => {
                log(format!("{name}: listening to {}", stream.stream_id));
                // Its place keeps a least delay from the stream before.
                let least = self.endpoints[input.0].in_config(input.1).least_delay;
                listener.set_least_delay(Duration::from_nanos(least.unwrap_or(0)));
                let state = self.input_mut(input);
                state.listener = Some(Listening::Audio(listener));
                state.audio_error = audio_error;
                state.listening_to = Some(stream);
                state.run = analysis.map(|analysis| signal::Run::new(analysis, format));
                self.wake_app(Waking::Input(input));
            }
            Err(error) => log(format!("{name}: could not listen: {error}")),
        }
    }

    /// Starts taking a video input's `stream`, sent to any of
    /// `destinations`: its reservation is the input's, as an audio
    /// input's is, and an app takes its pictures off the port. A camera
    /// input of an MJPEG stream shows them on its PipeWire camera too;
    /// any other only counts its frames.
    fn start_video(
        &mut self,
        input: In,
        stream: atdecc::entity::ProbedStream,
        destinations: &[MacAddress],
    ) {
        let name = self.in_name(input);
        // Written to a file, where the input says where.
        let endpoint = &self.endpoints[input.0];
        if let Some((folder, limit, raw)) = endpoint.in_config(input.1).dump_to() {
            let model = endpoint.entity.model();
            let Some(stream_model) = model.inputs.get(usize::from(input.1)) else {
                return;
            };
            let started = destinations
                .first()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no destination"));
            let started = started.and_then(|destination| {
                VideoDump::start(
                    &self.interface,
                    stream.stream_id.0,
                    *destination,
                    stream_model.current_format,
                    &folder,
                    &stream_model.name,
                    name.clone(),
                    limit,
                    raw,
                )
            });
            match started {
                Ok(dump) => {
                    log(format!(
                        "{name}: listening to {}, dumping to {}",
                        stream.stream_id,
                        folder.display()
                    ));
                    let state = self.input_mut(input);
                    state.listener = Some(Listening::Dump(dump));
                    state.listening_to = Some(stream);
                    self.wake_app(Waking::Input(input));
                    return;
                }
                Err(error) => log(format!(
                    "{name}: can't write to {}: {error}; counting its frames",
                    folder.display()
                )),
            }
        }
        // Its talker's camera, where the file shows it; else a camera of
        // its own while it listens, where the input is a camera.
        let talker = self.endpoints[input.0]
            .entity
            .input_binding(input.1)
            .map(|binding| (binding.talker, binding.talker_unique_id));
        let shown = talker.and_then(|talker| self.camera_of(talker));
        if (shown.is_some() || self.endpoints[input.0].in_config(input.1).is_camera())
            && let Some(feed) = self.start_camera(input, stream, destinations, shown, talker)
        {
            log(format!(
                "{name}: listening to {}, as a camera",
                stream.stream_id
            ));
            let state = self.input_mut(input);
            state.listener = Some(Listening::Camera(feed));
            state.listening_to = Some(stream);
            self.wake_app(Waking::Input(input));
            return;
        }
        match VideoCount::start(&self.interface, stream.stream_id.0, destinations) {
            Ok(counting) => {
                log(format!("{name}: listening to {}", stream.stream_id));
                let state = self.input_mut(input);
                state.listener = Some(Listening::Video(counting));
                state.listening_to = Some(stream);
                self.wake_app(Waking::Input(input));
            }
            Err(error) => log(format!("{name}: could not listen: {error}")),
        }
    }

    /// Wakes the app a stream names in its `wake`, as an input starts
    /// listening or a video output's first listener gets ready: no more
    /// than once a cooldown, said in the journal, and said once where the
    /// setting names no app.
    fn wake_app(&mut self, stream: Waking) {
        let Some((name, text)) = self.wake_named(stream) else {
            return;
        };
        if let Some(why) = self.stream_wake_skipped(stream) {
            log(format!("{name}: not waking {text}, as {why}"));
            return;
        }
        let waits = match stream {
            Waking::Input(input) => self.endpoints[input.0].wake_waits(input.1),
            Waking::Output(out) => self.endpoints[out.0].output_wake_waits(out.1),
        };
        if waits {
            self.video_wakes
                .retain(|(waiting, _)| waiting.key() != stream.key());
            self.video_wakes
                .push((stream, std::time::Instant::now() + VIDEO_WAKE_WAIT));
            return;
        }
        self.wake_now(stream.key(), &name, &text);
    }

    /// A stream's name and the app its `wake` names, where it names one.
    fn wake_named(&self, stream: Waking) -> Option<(String, String)> {
        match stream {
            Waking::Input(input) => {
                let wake = self.endpoints[input.0].in_config(input.1).wake.clone()?;
                Some((self.in_name(input), wake))
            }
            Waking::Output(out) => {
                let wake = self.endpoints[out.0].out_config(out.1).wake.clone()?;
                Some((self.out_name(out), wake))
            }
        }
    }

    /// Why a stream wakes no app, where it doesn't.
    fn stream_wake_skipped(&self, stream: Waking) -> Option<&'static str> {
        match stream {
            Waking::Input(input) => self.endpoints[input.0].wake_skipped(input.1),
            Waking::Output(out) => self.endpoints[out.0].output_wake_skipped(out.1),
        }
    }

    /// Wakes each video stream's app whose wait is over, unless it stopped or a call bound Call meanwhile.
    fn wake_waiting_videos(&mut self) {
        let now = std::time::Instant::now();
        let due: Vec<Waking> = self
            .video_wakes
            .iter()
            .filter(|(_, at)| *at <= now)
            .map(|(stream, _)| *stream)
            .collect();
        if due.is_empty() {
            return;
        }
        self.video_wakes.retain(|(_, at)| *at > now);
        for stream in due {
            let Some((name, text)) = self.wake_named(stream) else {
                continue;
            };
            let going = match stream {
                Waking::Input(input) => self.endpoints[input.0]
                    .inputs
                    .get(usize::from(input.1))
                    .is_some_and(|state| state.listening_to.is_some()),
                Waking::Output(out) => self.endpoints[out.0]
                    .outputs
                    .get(usize::from(out.1))
                    .is_some_and(|state| state.app_ready > 0),
            };
            if !going {
                log(format!("{name}: not waking {text}, as it stopped"));
            } else if let Some(why) = self.stream_wake_skipped(stream) {
                log(format!("{name}: not waking {text}, as {why}"));
            } else {
                self.wake_now(stream.key(), &name, &text);
            }
        }
    }

    /// Wakes the app `text` names for a stream, no more than once a cooldown.
    fn wake_now(&mut self, key: (usize, u16, bool), name: &str, text: &str) {
        if !self.waker.due(key, std::time::Instant::now()) {
            return;
        }
        match crate::wake::Wake::parse(text) {
            Some(wake) => {
                log(format!("{name}: waking {text}"));
                self.waker.wake(wake, format!("{name}: {text}"));
            }
            None => log(format!(
                "{name}: wake = \"{text}\" is neither dbus:<bus name> nor unit:<name>.service"
            )),
        }
    }

    /// A call event of endpoint `index`'s entity: a Probe has the session
    /// bus asked whether the app that shows calls is open, no more than
    /// every [`CALL_APP_CHECK`], and the next Probe answered so; a new
    /// call wakes the app with it.
    fn call_event(&mut self, index: usize, event: atdecc::entity::CallEvent) {
        let endpoint = &mut self.endpoints[index];
        let Some(call) = endpoint.config.call.clone() else {
            return;
        };
        let Some(crate::wake::Wake::DBus(bus)) = crate::wake::Wake::parse(&call.wake) else {
            return;
        };
        match event {
            atdecc::entity::CallEvent::Probed => {
                let open = endpoint.call_app.get() == crate::wake::AppOpen::Open;
                if let Some(settings) = endpoint.entity.call().cloned()
                    && settings.app_open != open
                {
                    endpoint.entity.set_call(Some(atdecc::entity::CallSettings {
                        app_open: open,
                        ..settings
                    }));
                }
                let now = std::time::Instant::now();
                if endpoint
                    .call_checked
                    .is_none_or(|at| now.duration_since(at) >= CALL_APP_CHECK)
                    && endpoint.call_app.check(&bus)
                {
                    endpoint.call_checked = Some(now);
                }
            }
            atdecc::entity::CallEvent::Ring {
                controller,
                source,
                call_id,
                name,
                flags,
            } => {
                let entity = endpoint.config.name.clone();
                let parameter = crate::wake::call_parameter(
                    &self.interface,
                    controller.0,
                    call_id,
                    source.0,
                    &name,
                );
                log(format!(
                    "{entity}: call {call_id:016x} rings from {name:?}, controller {:016x}, ring flags {:#04x}; waking {}",
                    controller.0,
                    flags.bits(),
                    call.wake
                ));
                self.waker.ring(
                    &bus,
                    &parameter,
                    flags.bits(),
                    format!("{entity}: {}", call.wake),
                );
            }
            _ => {}
        }
    }

    /// A video input's MJPEG or raw video `stream`, taken at the first of
    /// `destinations`, shown on its talker's camera, `shown`, or else on
    /// a camera of its own while it listens; none, said why, where its
    /// format is no MJPEG or raw video or PipeWire doesn't run.
    fn start_camera(
        &self,
        input: In,
        stream: atdecc::entity::ProbedStream,
        destinations: &[MacAddress],
        shown: Option<avb_pipewire::VirtualCamera>,
        talker: Option<(EntityId, u16)>,
    ) -> Option<CameraFeed> {
        let name = self.in_name(input);
        let model = self.endpoints[input.0].entity.model();
        let format = model.inputs.get(usize::from(input.1))?.current_format;
        let Some((width, height)) = video::mjpeg_size(format).or_else(|| video::raw_size(format))
        else {
            log(format!(
                "{name}: {:#018x} is no MJPEG or raw video of a size, which a camera takes; counting its frames",
                format.0
            ));
            return None;
        };
        let camera = match shown {
            Some(camera) => Ok(camera),
            None => {
                let Some(audio) = &self.audio else {
                    log(format!(
                        "{name}: no camera, as PipeWire doesn't run; counting its frames"
                    ));
                    return None;
                };
                let node = match talker {
                    Some((entity, output)) => {
                        cameras::node_name(&RemoteStream::source(entity, output))
                    }
                    None => camera_name(model.entity_id.0, usize::from(input.1)),
                };
                audio.add_camera(CameraSpec {
                    name: node,
                    description: name.clone(),
                    sizes: vec![(width, height)],
                    frame_rate: video::CAMERA_RATE,
                })
            }
        };
        let destination = *destinations.first()?;
        let started = camera.and_then(|camera| {
            CameraFeed::start(
                &self.interface,
                stream.stream_id.0,
                destination,
                format,
                camera,
            )
        });
        match started {
            Ok(feed) => Some(feed),
            Err(error) => {
                log(format!("{name}: no camera: {error}; counting its frames"));
                None
            }
        }
    }

    /// Our talkers, again, after one of our listeners started or stopped,
    /// and the programs sharing the port hear of it.
    fn update_own_talkers(&mut self) {
        for out in self.outs() {
            self.update_talker(out);
        }
        for stream_id in self.sharers.streams() {
            self.tell_sharer(stream_id);
        }
    }

    fn stop_listener(&mut self, input: In) {
        let name = self.in_name(input);
        if self.input_mut(input).listener.take().is_some() {
            log(format!("{name}: not listening"));
        }
        self.endpoints[input.0]
            .entity
            .set_input_reservation(input.1, InputReservation::default());
        // The stream it was settled on has a listener fewer here.
        self.update_listener(input);
        self.update_own_talkers();
    }

    /// A controller set the picture size or rate a video stream's cluster sends: a camera output's capture starts again at it, and its reservation is declared again.
    fn video_changed(&mut self, index: usize, change: atdecc::entity::VideoChange) {
        let codec = if change.format == atdecc::entity::VideoClusterFormat::H264 {
            "H.264"
        } else {
            "MJPEG"
        };
        log(format!(
            "{}: {codec} at {}x{}, {} a second",
            self.endpoints[index].stream_name(change.input, change.stream),
            change.size.0,
            change.size.1,
            change.rate
        ));
        if change.input {
            return;
        }
        let out = Out(index, change.stream);
        self.endpoints[index].refresh_camera_clusters(change.stream);
        let output = self.output_mut(out);
        output.talker = None;
        output.one_frame = false;
        self.withdraw_talker(out);
        self.redeclare_changed(out);
        self.update_capture(out);
    }

    fn entity_event(&mut self, index: usize, event: EntityEvent) {
        let name = self.endpoints[index].config.name.clone();
        match event {
            EntityEvent::Identify(on) => log(format!(
                "{name}: identify {}",
                if on { "on" } else { "off" }
            )),
            EntityEvent::InputBound { index: at, binding } => {
                let name = self.in_name(In(index, at));
                log(format!(
                    "{name}: bound to {} output {}",
                    binding.talker, binding.talker_unique_id
                ));
                self.keep_settings(index);
            }
            EntityEvent::InputSettled { index: at, stream } => {
                let input = In(index, at);
                log(format!(
                    "{}: found stream {} to {}",
                    self.in_name(input),
                    stream.stream_id,
                    stream.destination
                ));
                // A stream that moved is taken from where it went.
                let state = self.input_mut(input);
                if state.listener.is_some() && state.listening_to != Some(stream) {
                    state.listener = None;
                }
                self.update_listener(input);
                self.keep_settings(index);
            }
            EntityEvent::InputUnsettled { index: at } => self.stop_listener(In(index, at)),
            EntityEvent::InputStreaming {
                index: at,
                streaming,
            } => {
                let input = In(index, at);
                let how = if streaming { "started" } else { "stopped" };
                log(format!("{}: {how} by a controller", self.in_name(input)));
                self.update_listener(input);
            }
            EntityEvent::InputUnbound { index: at } => {
                log(format!("{}: unbound", self.in_name(In(index, at))));
                self.stop_listener(In(index, at));
                self.keep_settings(index);
            }
            EntityEvent::StreamFormatChanged {
                descriptor_type,
                index: at,
                format,
            } => {
                let input = descriptor_type == atdecc::DescriptorType::STREAM_INPUT;
                log(format!(
                    "{}: format {format}",
                    self.endpoints[index].stream_name(input, at)
                ));
                self.keep_settings(index);
                if input {
                    let input = In(index, at);
                    if self.input_mut(input).listener.take().is_some() {
                        self.update_listener(input);
                    }
                } else {
                    let out = Out(index, at);
                    self.endpoints[index].refresh_camera_clusters(at);
                    let output = self.output_mut(out);
                    output.talker = None;
                    output.one_frame = false;
                    self.withdraw_talker(out);
                    self.redeclare_changed(out);
                }
            }
            EntityEvent::MaxTransitTimeChanged {
                index: at,
                nanoseconds,
            } => {
                let out = Out(index, at);
                log(format!(
                    "{}: max transit time {nanoseconds} ns",
                    self.out_name(out)
                ));
                if self.output_mut(out).talker.take().is_some() {
                    self.start_talker(out);
                }
                self.keep_settings(index);
            }
            EntityEvent::SamplingRateChanged(rate) => {
                log(format!("{name}: sampling rate {rate}"));
                // The streams start again at the new rate, converting to
                // and from their virtual devices, which stay at the
                // graph's rate with the apps on them connected.
                for at in 0..self.endpoints[index].outputs.len() as u16 {
                    if self.output_mut(Out(index, at)).talker.take().is_some() {
                        self.start_talker(Out(index, at));
                    }
                }
                for at in 0..self.endpoints[index].inputs.len() as u16 {
                    if self.input_mut(In(index, at)).listener.take().is_some() {
                        self.update_listener(In(index, at));
                    }
                }
            }
            EntityEvent::ClockSourceChanged(_) => {
                let endpoint = &self.endpoints[index];
                log(format!(
                    "{name}: clock source {}",
                    endpoint.clock_source_name()
                ));
                if let Some(group) = endpoint.group.upgrade() {
                    group.follow(endpoint.followed());
                }
                self.update_clock_lock(index);
                self.keep_settings(index);
            }
            EntityEvent::LiteConfigChanged { escalation_allowed } => {
                self.set_escalation(escalation_allowed);
            }
            EntityEvent::MappingsChanged { index: at } => {
                let input = In(index, at);
                log(format!("{}: mappings changed", self.in_name(input)));
                self.keep_settings(index);
                // Its audio takes the stream's channels anew.
                if self.input_mut(input).listener.take().is_some() {
                    self.update_listener(input);
                }
            }
            EntityEvent::NameChanged => {
                log(format!(
                    "{name}: renamed {}",
                    self.endpoints[index].entity.model().entity_name
                ));
                self.keep_settings(index);
            }
        }
    }

    /// Notes whether an endpoint's clock domain is locked to its clock
    /// source: always to the internal clock, to a media clock input while
    /// its clock is recovered, its talkers on gPTP time until then. Its
    /// counters count each lock and loss.
    fn update_clock_lock(&mut self, index: usize) {
        let endpoint = &mut self.endpoints[index];
        let locked = endpoint.followed().is_none_or(|clock| clock.locked());
        let changed = locked != endpoint.clock_locked;
        if changed {
            endpoint.clock_locked = locked;
            if locked {
                endpoint.clock_locks += 1;
            } else {
                endpoint.clock_unlocks += 1;
            }
        }
        let mut counters = [0; 32];
        counters[0] = endpoint.clock_locks;
        counters[1] = endpoint.clock_unlocks;
        endpoint
            .entity
            .set_counters(atdecc::DescriptorType::CLOCK_DOMAIN, 0, counters);
        if changed {
            let name = endpoint.config.name.clone();
            let source = endpoint.clock_source_name();
            log(if locked {
                format!("{name}: locked to {source}")
            } else {
                format!("{name}: waiting for {source}, on gPTP time")
            });
        }
    }

    /// Hands each running stream's counters to its entity, in Milan's
    /// places for them.
    fn update_counters(&mut self) {
        let low = |value: u64| value as u32;
        for endpoint in &mut self.endpoints {
            endpoint.entity.set_counters(
                atdecc::DescriptorType::AVB_INTERFACE,
                0,
                self.interface_counters,
            );
            for (at, output) in endpoint.outputs.iter().enumerate() {
                let Some(talker) = &output.talker else {
                    continue;
                };
                let stats = talker.stats();
                let mut counters = [0; 32];
                counters[0] = 1; // stream_start
                counters[3] = low(stats.media_resets);
                counters[4] = low(stats.timestamps_uncertain);
                counters[5] = low(stats.frames_sent);
                counters[7] = low(stats.frames_sent);
                endpoint.entity.set_counters(
                    atdecc::DescriptorType::STREAM_OUTPUT,
                    at as u16,
                    counters,
                );
            }
            for (at, input) in endpoint.inputs.iter_mut().enumerate() {
                match &input.listener {
                    Some(listener) => {
                        let stats = listener.stats();
                        let counters = &mut input.counters;
                        *counters = [0; 32];
                        counters[0] = low(stats.media_locked);
                        counters[1] = low(stats.media_unlocked);
                        counters[2] = low(stats.interrupted);
                        counters[3] = low(stats.sequence_mismatches);
                        counters[5] = low(stats.timestamps_uncertain);
                        counters[6] = low(stats.frames_received);
                        counters[8] = low(stats.unsupported_formats);
                        counters[9] = low(stats.late);
                        counters[10] = low(stats.early);
                        counters[11] = low(stats.frames_received);
                    }
                    // A listener that stopped while locked unlocked as it
                    // stopped, so a controller reading the counters sees
                    // the stream gone.
                    None if input.counters[0] > input.counters[1] => input.counters[1] += 1,
                    None => continue,
                }
                endpoint.entity.set_counters(
                    atdecc::DescriptorType::STREAM_INPUT,
                    at as u16,
                    input.counters,
                );
            }
        }
    }

    /// Each analyzed input's run: its stream's counters and clock noted
    /// each turn, so they are as near as can be to its last frames once
    /// it stops; what it found said every so often, and all of it once it
    /// stopped listening.
    fn update_runs(&mut self) {
        let running = |endpoint: &Endpoint| endpoint.inputs.iter().any(|input| input.run.is_some());
        if !self.endpoints.iter().any(running) {
            return;
        }
        for input in self.ins() {
            let state = self.input_mut(input);
            let Some(run) = &mut state.run else {
                continue;
            };
            let Some(listener) = &state.listener else {
                // Its last frames analyzed first.
                let stopped = *run.stopped.get_or_insert_with(Clock::now);
                if stopped.elapsed() >= RUN_TAIL {
                    self.end_run(input);
                }
                continue;
            };
            run.stats = listener.stats();
            run.clock_ppm = state.recovered.fit().map(|fit| fit.ppm());
            if run.said_at.elapsed() >= RUN_SAID {
                run.said_at = Clock::now();
                let name = self.in_name(input);
                if let Some(run) = &self.input(input).run {
                    log(run.line(&name, false));
                }
            }
        }
    }

    /// Says all an input's run found, and ends it.
    fn end_run(&mut self, input: In) {
        if let Some(run) = self.input_mut(input).run.take() {
            log(run.line(&self.in_name(input), true));
        }
    }

    fn report(&self) {
        for endpoint in &self.endpoints {
            for (at, output) in endpoint.outputs.iter().enumerate() {
                let Some(talker) = &output.talker else {
                    continue;
                };
                let stats = talker.stats();
                log(format!(
                    "{}: {}{}",
                    endpoint.stream_name(false, at as u16),
                    sent(&stats),
                    if stats.realtime { ", real time" } else { "" }
                ));
            }
            for (at, input) in endpoint.inputs.iter().enumerate() {
                let Some(listener) = &input.listener else {
                    continue;
                };
                let stats = listener.stats();
                if let Listening::Video(_) | Listening::Camera(_) | Listening::Dump(_) = listener {
                    log(format!(
                        "{}: received {} frames, {} out of sequence, {}",
                        endpoint.stream_name(true, at as u16),
                        stats.frames_received,
                        stats.sequence_mismatches,
                        if stats.locked { "locked" } else { "unlocked" },
                    ));
                    continue;
                }
                // The stream's clock, as recovered: a media clock's always
                // said, an audio stream's once it is.
                let clock = match (input.recovered.fit(), endpoint.in_config(at as u16).clock) {
                    (Some(fit), _) => format!(", clock {:+.2} ppm", fit.ppm()),
                    (None, true) => ", clock not recovered".into(),
                    (None, false) => String::new(),
                };
                log(format!(
                    "{}: received {} frames, {} out of sequence, {} dropped here, {} late, {} early, peak {:.3}, device {:+} ppm, {} short{}{}{clock}",
                    endpoint.stream_name(true, at as u16),
                    stats.frames_received,
                    stats.sequence_mismatches,
                    stats.socket_drops,
                    stats.late,
                    stats.early,
                    listener.take_peak(),
                    stats.drift_ppm,
                    stats.device_underruns,
                    match stats.playout {
                        Some((0, error)) =>
                            format!(", plays on time {:+.2} ms", error as f64 / 1e6),
                        Some((delay, error)) => format!(
                            ", plays {:.0} ms after presentation {:+.2} ms",
                            delay as f64 / 1e6,
                            error as f64 / 1e6
                        ),
                        None => String::new(),
                    },
                    if stats.realtime { ", real time" } else { "" }
                ));
            }
        }
    }

    /// Stops the streams, withdraws the declarations and says the entities
    /// are leaving.
    /// Notes another MRP participant on the port, and says so when it is
    /// first heard after a quiet spell.
    fn foreign_participant(&mut self) {
        let handing_back = self.elapsed() < HANDING_BACK
            || self
                .handed_back
                .is_some_and(|at| at.elapsed() < HANDING_BACK);
        if handing_back {
            return;
        }
        if !self.foreign_mrp_heard() {
            log(format!(
                "another program declares MSRP or MVRP on {} from this computer's address; \
                 two participants on one port can withdraw what these endpoints need",
                self.interface
            ));
        }
        self.foreign_mrp = Some(Clock::now());
    }

    /// Whether another participant was heard on the port lately.
    fn foreign_mrp_heard(&self) -> bool {
        self.foreign_mrp
            .is_some_and(|heard| heard.elapsed() < FOREIGN_MRP_QUIET)
    }

    fn shut_down(&mut self) {
        let since = self.elapsed();
        meters::remove(&self.interface);
        // The listeners on other devices the daemon connected to its pool
        // talkers let go of them, rather than staying bound to streams
        // that end now. Its controller's disconnects go out below.
        self.disconnect_destinations();
        self.restore_cameras_at_stop();
        if self.lite.is_some() {
            // AVB Lite's declarations go too, as no bridge withdraws them.
            for out in self.outs() {
                self.withdraw_talker(out);
            }
            self.withdraw_lite_listening();
            self.withdraw_lite_shared();
        }
        for endpoint in &mut self.endpoints {
            for output in &mut endpoint.outputs {
                output.talker = None;
            }
            for input in &mut endpoint.inputs {
                input.listener = None;
            }
            endpoint.entity.depart();
        }
        let mut streams: Vec<StreamId> = self
            .outs()
            .into_iter()
            .filter_map(|out| self.endpoints[out.0].entity.output_stream(out.1))
            .map(|(stream_id, _)| stream_id)
            .collect();
        if self.lite.is_none() {
            // Its own declarations leave before the programs sharing the
            // port take its participant over, so they carry only theirs:
            // its talkers' streams, and each Listener declaration only its
            // own inputs make. They go out first.
            let own_listening: Vec<u64> = self
                .port_listeners
                .keys()
                .copied()
                .filter(|stream_id| self.sharers.listening(*stream_id) == 0)
                .collect();
            for stream_id in own_listening {
                self.port_listeners.remove(&stream_id);
                self.port
                    .msrp
                    .withdraw(since, msrp::attribute::LISTENER, &stream_id.to_be_bytes());
                self.port.listen_on(since, stream_id, None);
            }
            self.port
                .withdraw_streams(since, std::mem::take(&mut streams));
            self.send_for(Duration::from_millis(200));
        }
        // No program connects from now on, and those that just did are
        // told with the others.
        self.sharing = None;
        while let Ok(input) = self.inputs.try_recv() {
            if let Input::SharerOpened(id, writer) = input {
                self.sharers.open(id, writer);
            }
        }
        // The programs sharing the port hear first. While it runs AVB,
        // those that take their declarations over keep them: the bridge's
        // registrations stand until their own participants declare them
        // again, so nothing of theirs leaves, nor the port's SR classes
        // and VLAN, which this participant never withdraws. The others'
        // streams go, as in AVB Lite everyone's do.
        self.sharers.tell_all(&Notice::Leaving);
        let stranded = if self.lite.is_none() {
            let handing_over = self.sharers.handing_over();
            if handing_over > 0 {
                log(format!(
                    "programs sharing the port that take its declarations over: {handing_over}"
                ));
            }
            let cut_off: usize = self
                .sharers
                .statuses()
                .iter()
                .map(SharerStatus::cut_off)
                .sum();
            if cut_off > 0 {
                log(format!(
                    "streams of programs sharing the port that cannot take them over, which go until they run their own participant: {cut_off}"
                ));
            }
            self.sharers.stranded()
        } else {
            self.sharers.streams()
        };
        streams.extend(stranded.into_iter().map(StreamId));
        self.sharers.close_all();
        self.port.withdraw_streams(since, streams);
        // Long enough for the withdrawals to go out.
        self.send_for(Duration::from_millis(400));
        log("stopped");
    }

    /// Runs the participants' timers, and sends what they, the entities
    /// and the controller queued, for `time`.
    fn send_for(&mut self, time: Duration) {
        let until = self.elapsed() + time;
        while self.elapsed() < until {
            let now = self.elapsed();
            self.port.handle_timeout(now);
            let _ = self.flush();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Disconnects each listener on another device the daemon connected
    /// to one of its pool talkers, as it stops.
    fn disconnect_destinations(&mut self) {
        let now = self.now();
        let linked: Vec<RemoteStream> = self
            .connections
            .links()
            .into_iter()
            .filter(|(stream, _)| stream.way == Way::Destination)
            .map(|(stream, _)| stream)
            .collect();
        for stream in linked {
            if let Some(discovery) = &mut self.discovery {
                discovery.disconnect(now, (stream.entity, stream.index));
            }
            log(format!("{}: released, stopping", self.stream_name(&stream)));
        }
    }
}

// AVB Lite: CVU SRP in place of MSRP, and streams unicast to each
// listener (AVB Lite profile, 6).
impl Runtime {
    /// Falls back to AVB Lite: MSRP and MVRP give way to CVU SRP, and the
    /// streams start again as its declarations come.
    fn enter_lite(&mut self, reason: FallbackReason) {
        log(format!(
            "AVB Lite: {}, declaring with CVU SRP",
            match reason {
                FallbackReason::ENDPOINT_TLV => "another endpoint answers peer delay",
                FallbackReason::PDELAY_UNANSWERED => "no gPTP peer answers",
                FallbackReason::MULTIPLE_RESPONDERS => "more than one peer answers",
                _ => "configured",
            }
        ));
        let since = self.elapsed();
        // Programs sharing the port declare by MSRP, which AVB Lite does
        // without: those running AVB Lite with it keep their streams and
        // listening, declared by CVU SRP from now on, and the others' go
        // until it leaves.
        for stream_id in self.sharers.streams() {
            self.port.msrp.withdraw(
                since,
                msrp::attribute::TALKER_ADVERTISE,
                &stream_id.to_be_bytes(),
            );
        }
        self.sharers.forget_unable();
        self.sharers.tell_unable(&Notice::Unavailable);
        for out in self.outs() {
            self.output_mut(out).talker = None;
            if let Some((stream_id, _)) = self.endpoints[out.0].entity.output_stream(out.1) {
                self.port.msrp.withdraw(
                    since,
                    msrp::attribute::TALKER_ADVERTISE,
                    &stream_id.0.to_be_bytes(),
                );
            }
        }
        for input in self.ins() {
            self.input_mut(input).listener = None;
        }
        for stream_id in std::mem::take(&mut self.port_listeners).into_keys() {
            self.port
                .msrp
                .withdraw(since, msrp::attribute::LISTENER, &stream_id.to_be_bytes());
        }
        self.port.leave(since);
        self.talkers.clear();
        self.ready_remotely.clear();
        self.listener_states.clear();
        let mut lite = LiteMode {
            reason,
            sequence: 0,
            talkers: HashMap::new(),
            listeners: HashMap::new(),
            next_refresh: since,
            repeats: Vec::new(),
            leaving_talkers: HashMap::new(),
            leaving_listeners: HashMap::new(),
            refusals: HashMap::new(),
            leaving_refusals: HashMap::new(),
            listening: HashMap::new(),
            shared: HashMap::new(),
            random: u64::from_be_bytes([
                0,
                0,
                self.mac.0[0],
                self.mac.0[1],
                self.mac.0[2],
                self.mac.0[3],
                self.mac.0[4],
                self.mac.0[5],
            ]) | 1,
        };
        lite.next_refresh = lite.refresh_after(since);
        self.lite = Some(lite);
        // Other computers' CVU SRP comes tagged in the media VLAN, which an
        // interface filtering VLANs drops unless it is promiscuous.
        if profile::filters_vlans(&self.interface)
            && let Err(error) = self.avtp.set_promiscuous(true)
        {
            log(format!(
                "{}: cannot hear other computers' CVU SRP, not promiscuous: {error}",
                self.interface
            ));
        }
        // Programs running AVB Lite with the port hear it does, before
        // where their copies go.
        let mode = self.mode();
        self.sharers.tell_mode(mode);
        self.declare_all();
        self.update_lite_status();
    }

    /// Declares every output's stream, once MAAP gave them addresses, and
    /// the programs' streams; and the listeners here of every stream, ours
    /// and the programs', as its talker allows.
    fn declare_all(&mut self) {
        if self.addressed() {
            for out in self.outs() {
                self.declare_talker(out);
            }
        }
        for stream_id in self.sharers.streams() {
            self.declare_shared(stream_id);
        }
        for input in self.ins() {
            self.update_listener(input);
        }
        for stream_id in self.sharers.listened() {
            self.talker_heard(stream_id);
        }
    }

    /// Withdraws AVB Lite's Listener declarations, one for each stream.
    fn withdraw_lite_listening(&mut self) {
        let listening = self
            .lite
            .as_mut()
            .map(|lite| std::mem::take(&mut lite.listening))
            .unwrap_or_default();
        for (stream_id, (talker, state, entity)) in listening {
            self.send_cvu(
                entity,
                talker,
                &lite::listener_message(stream_id, state, avb_mrp::Event::Lv),
            );
        }
    }

    /// Withdraws the programs' talkers' AVB Lite declarations, which they
    /// keep declared.
    fn withdraw_lite_shared(&mut self) {
        for stream_id in self.sharers.streams() {
            if let Some(declaration) = self.sharers.declaration(stream_id) {
                let entity = self.sharers.owner_entity(stream_id).map(EntityId);
                self.withdraw_shared(entity, declaration);
            }
        }
    }

    /// Leaves AVB Lite as gptpd weighs afresh in gPTP, as the link comes up
    /// again (profile 2.2): CVU SRP's declarations go, and the endpoints
    /// declare with MSRP and MVRP as at the start.
    fn leave_lite(&mut self) {
        let since = self.elapsed();
        for out in self.outs() {
            self.withdraw_talker(out);
            let output = self.output_mut(out);
            output.talker = None;
            output.lite = LiteTalker::default();
        }
        for input in self.ins() {
            self.input_mut(input).listener = None;
        }
        self.withdraw_lite_listening();
        self.withdraw_lite_shared();
        self.lite = None;
        let _ = self.avtp.set_promiscuous(false);
        self.talkers.clear();
        self.ready_remotely.clear();
        self.listener_states.clear();
        self.port.join(since);
        self.follow_domains(true);
        // Programs running AVB Lite with the port hear it runs AVB, their
        // streams and listening declared by MSRP again; the others, that
        // they can declare and listen again.
        let mode = self.mode();
        self.sharers.tell_mode(mode);
        self.declare_all();
        for stream_id in self.sharers.streams() {
            self.tell_sharer(stream_id);
        }
        self.sharers.tell_unable(&Notice::Available);
        self.update_lite_status();
    }

    /// Runs the link unit once as the daemon starts, where it has not run
    /// since boot: gptpd's unit no longer brings it along, as ptp4l's did,
    /// and the talkers need its one transmit queue. Refused, as before the
    /// person's session is there for polkit, it is tried again every
    /// [`LINK_RETRY`].
    fn start_link(&mut self) {
        let interface = self.interface.clone();
        if profile::link_ran(&interface) {
            return;
        }
        self.link_fixed_at = Some(self.elapsed());
        let refused = self.link_refused.clone();
        let _ = std::thread::Builder::new()
            .name("link unit".into())
            .spawn(move || {
                let unit = profile::link_unit(&interface);
                log(format!("{interface}: running {unit}"));
                if let Err(error) = profile::start_link(&interface) {
                    log(format!("{interface}: cannot run {unit}: {error}"));
                    refused.store(true, Ordering::Relaxed);
                }
            });
    }

    /// Runs the link unit again once [`LINK_RETRY`] has passed since it was
    /// refused.
    fn retry_link(&mut self) {
        let since = self.elapsed();
        if !self.link_refused.load(Ordering::Relaxed)
            || self.link_fixed_at.is_some_and(|at| since < at + LINK_RETRY)
        {
            return;
        }
        self.link_refused.store(false, Ordering::Relaxed);
        self.start_link();
    }

    /// Keeps EEE and PAUSE off the link, as the AVB Lite profile asks (6):
    /// should the interface have them on, as after its driver starts
    /// again, runs the link unit once more, at most every ten minutes;
    /// and says so when they go off.
    fn keep_link_power(&mut self, before: Option<avb_net::LinkPower>) {
        let Some(power) = self.link.and_then(|link| link.power) else {
            return;
        };
        let on = power.eee || power.pause;
        let was_on = before.is_some_and(|before| before.eee || before.pause);
        if !on {
            if was_on {
                log(format!("{}: EEE and PAUSE are off", self.interface));
            }
            return;
        }
        // Not where AVB Lite is off, nor runs for want of a hardware clock.
        if self.config.avb_lite == LiteChoice::Off || !self.hardware_clock {
            return;
        }
        let since = self.elapsed();
        if self.link_fixed_at.is_some_and(|at| since < at + LINK_AGAIN) {
            return;
        }
        self.link_fixed_at = Some(since);
        let what = match (power.eee, power.pause) {
            (true, true) => "EEE and PAUSE are",
            (true, false) => "EEE is",
            _ => "PAUSE is",
        };
        let interface = self.interface.clone();
        let _ = std::thread::Builder::new()
            .name("link unit".into())
            .spawn(move || {
                let unit = profile::link_unit(&interface);
                log(format!(
                    "{interface}: {what} on, which AVB Lite asks to be off; running {unit}"
                ));
                if let Err(error) = profile::apply_link(&interface) {
                    log(format!(
                        "{interface}: cannot run {unit} ({error}); install avb-endpointd's units and ethtool, or turn EEE and PAUSE off with ethtool"
                    ));
                    return;
                }
                std::thread::sleep(LINK_SETTLE);
                if profile::power(&interface).is_some_and(|power| power.eee || power.pause) {
                    log(format!(
                        "{interface}: EEE or PAUSE is still on after {unit}; is ethtool installed, and does the interface let them go off?"
                    ));
                }
            });
    }

    /// Restarts the interface when the PTP frames others send keep the
    /// driver's receive time stamp, as atlantic's do after the link
    /// renegotiates, until the interface goes down and up: gptpd cannot use
    /// any of them. At most every ten minutes, should a restart not
    /// help.
    fn watch_stamps(&mut self, message: &[u8]) {
        if !lite::stamped(message) {
            self.stamped_run = 0;
            return;
        }
        self.stamped_run += 1;
        if self.stamped_run != STAMPED_RUN {
            return;
        }
        let since = self.elapsed();
        if self.link_reset_at.is_some_and(|at| since < at + LINK_AGAIN) {
            return;
        }
        self.link_reset_at = Some(since);
        let interface = self.interface.clone();
        let _ = std::thread::Builder::new()
            .name("link reset".into())
            .spawn(move || {
                let unit = profile::reset_unit(&interface);
                log(format!(
                    "{interface}: PTP frames arrive with the driver's time stamps on them, which gptpd cannot use; running {unit}"
                ));
                if let Err(error) = profile::reset_link(&interface) {
                    log(format!(
                        "{interface}: cannot run {unit} ({error}); install avb-endpointd's units, or take {interface} down and up"
                    ));
                }
            });
    }

    /// Follows gptpd into AVB Lite as it falls back, and out again as it
    /// weighs afresh in gPTP once the link comes up (profile 2.2). Where
    /// the configuration turns AVB Lite off the endpoints stay in AVB, and
    /// where it turns it on they run it whatever gptpd says. Without a
    /// hardware clock AVB Lite is not for them.
    fn follow_profile(&mut self) {
        let gptpd = self.ptp_status.as_ref().map(|status| status.lite);
        let wanted = match self.config.avb_lite {
            _ if !self.hardware_clock => None,
            LiteChoice::Off => None,
            LiteChoice::On => Some(FallbackReason::CONFIGURED),
            LiteChoice::Auto => match gptpd {
                Some(lite) => lite,
                // While gptpd does not answer, the mode stays as it was.
                None => self.lite.as_ref().map(|lite| lite.reason),
            },
        };
        match (&self.lite, wanted) {
            (None, Some(reason)) => self.enter_lite(reason),
            (Some(_), None) => {
                log("AVB Lite: gptpd runs gPTP again, declaring with MSRP");
                self.leave_lite();
            }
            _ => {}
        }
    }

    /// Starts gptpd's unit on the interface where no gptpd answers for it
    /// and the unit does not run, once gptpd has had time to answer, so
    /// installing the daemon and gptpd is all the network's time takes. gptpd
    /// does not start where another PTP daemon holds the interface.
    fn start_gptpd(&mut self) {
        let since = self.elapsed();
        if self.ptp_status.is_some()
            || since < GPTPD_WAIT
            || self
                .gptpd_tried_at
                .is_some_and(|at| since < at + GPTPD_AGAIN)
        {
            return;
        }
        let Some(link) = self.link else {
            return;
        };
        if link.gptpd || link.carrier == Some(false) {
            return;
        }
        self.gptpd_tried_at = Some(since);
        let interface = self.interface.clone();
        if !profile::gptpd_installed() {
            log(format!(
                "gPTP: gptpd is not installed; install it for {interface} to keep the network's time"
            ));
            return;
        }
        if let Some(reason) = gptp::refused(&interface) {
            log(format!(
                "gPTP: gptpd will not start on {interface}: {reason}"
            ));
            return;
        }
        if profile::ptp4l_on(&interface) {
            log(format!(
                "gPTP: a ptp4l runs on {interface}, which gptpd will not start beside; stop it for gptpd"
            ));
            return;
        }
        let unit = profile::gptpd_unit(&interface);
        log(format!(
            "gPTP: gptpd does not answer for {interface}; starting {unit}"
        ));
        self.gptpd_started_at = Some(since);
        let _ = std::thread::Builder::new()
            .name("gptpd unit".into())
            .spawn(move || {
                if let Err(error) = profile::start_gptpd(&interface) {
                    log(format!("gPTP: cannot start {unit}: {error}"));
                }
            });
    }

    /// Ages out declarations not refreshed, and refreshes ours.
    fn lite_turn(&mut self) {
        let since = self.elapsed();
        let Some(lite) = &mut self.lite else {
            return;
        };
        let stale = |at: &Duration| since.saturating_sub(*at) > AGE_OUT;
        let mut gone_talkers: Vec<u64> = lite
            .talkers
            .iter()
            .filter(|(_, (_, _, at))| stale(at))
            .map(|(stream_id, _)| *stream_id)
            .collect();
        for stream_id in &gone_talkers {
            lite.talkers.remove(stream_id);
        }
        let mut gone_listeners = Vec::new();
        for (stream_id, listeners) in &mut lite.listeners {
            let before = listeners.len();
            listeners.retain(|_, (_, at)| !stale(at));
            if listeners.len() != before {
                gone_listeners.push(*stream_id);
            }
        }
        // Withdrawn declarations not declared again within LeaveTime.
        let left: Vec<u64> = lite
            .leaving_talkers
            .iter()
            .filter(|(_, at)| **at <= since)
            .map(|(stream_id, _)| *stream_id)
            .collect();
        for stream_id in left {
            lite.leaving_talkers.remove(&stream_id);
            if lite.talkers.remove(&stream_id).is_some() {
                gone_talkers.push(stream_id);
            }
        }
        let left: Vec<(u64, MacAddress)> = lite
            .leaving_listeners
            .iter()
            .filter(|(_, at)| **at <= since)
            .map(|(key, _)| *key)
            .collect();
        for (stream_id, listener) in left {
            lite.leaving_listeners.remove(&(stream_id, listener));
            let removed = lite
                .listeners
                .get_mut(&stream_id)
                .and_then(|listeners| listeners.remove(&listener))
                .is_some();
            if removed && !gone_listeners.contains(&stream_id) {
                gone_listeners.push(stream_id);
            }
        }
        let stale_refusals: Vec<u64> = lite
            .refusals
            .iter()
            .filter(|(stream_id, (_, _, at))| {
                stale(at)
                    || lite
                        .leaving_refusals
                        .get(*stream_id)
                        .is_some_and(|at| *at <= since)
            })
            .map(|(stream_id, _)| *stream_id)
            .collect();
        for stream_id in &stale_refusals {
            lite.refusals.remove(stream_id);
            lite.leaving_refusals.remove(stream_id);
        }
        let repeats = std::mem::take(&mut lite.repeats);
        let (due, later): (Vec<_>, Vec<_>) = repeats.into_iter().partition(|(at, ..)| *at <= since);
        lite.repeats = later;
        let refresh = since >= lite.next_refresh;
        if refresh {
            lite.next_refresh = lite.refresh_after(since);
        }
        for (_, entity, destination, message) in due {
            self.send_cvu(entity, destination, &message);
        }
        for stream_id in gone_talkers {
            log(format!("AVB Lite: talker of {stream_id:#018x} is gone"));
            self.lite_talker_changed(stream_id);
        }
        for stream_id in stale_refusals {
            self.lite_talker_changed(stream_id);
        }
        for out in self.outs() {
            if self
                .output(out)
                .lite
                .escalate_at
                .is_some_and(|at| at <= since)
            {
                self.update_talker(out);
            }
        }
        let escalating: Vec<u64> = self.lite.as_ref().map_or_else(Vec::new, |lite| {
            lite.shared
                .iter()
                .filter(|(_, talker)| talker.escalate_at.is_some_and(|at| at <= since))
                .map(|(stream_id, _)| *stream_id)
                .collect()
        });
        for stream_id in escalating {
            self.lite_update_shared(stream_id);
        }
        for stream_id in gone_listeners {
            if let Some(out) = self.own_talker(stream_id) {
                self.update_talker(out);
            } else if self.sharers.owner(stream_id).is_some() {
                self.lite_update_shared(stream_id);
            }
        }
        if refresh {
            for out in self.outs() {
                let entity = self.entity_of(out.0);
                if self.addressed()
                    && let Some(declaration) = self.lite_declaration(out)
                {
                    self.declare_cvu(
                        entity,
                        BROADCAST,
                        lite::talker_message(&declaration, avb_mrp::Event::JoinIn),
                    );
                }
                let refused: Vec<(MacAddress, u8)> = self
                    .output(out)
                    .lite
                    .refused
                    .iter()
                    .map(|(listener, code)| (*listener, *code))
                    .collect();
                for (listener, code) in refused {
                    if let Some(refusal) = self.refusal(out, code) {
                        self.declare_cvu(
                            entity,
                            listener,
                            lite::talker_message(&refusal, avb_mrp::Event::JoinIn),
                        );
                    }
                }
            }
            for stream_id in self.sharers.streams() {
                let Some(declaration) = self.sharers.declaration(stream_id) else {
                    continue;
                };
                let Some(entity) = self.sharers.owner_entity(stream_id).map(EntityId) else {
                    continue;
                };
                let (escalated, refused) = self
                    .lite
                    .as_ref()
                    .and_then(|lite| lite.shared.get(&stream_id))
                    .map_or((false, Vec::new()), |talker| {
                        (
                            talker.escalated,
                            talker
                                .refused
                                .iter()
                                .map(|(listener, code)| (*listener, *code))
                                .collect(),
                        )
                    });
                let declared = self.shared_lite_declaration(declaration, escalated);
                self.declare_cvu(
                    entity,
                    BROADCAST,
                    lite::talker_message(&declared, avb_mrp::Event::JoinIn),
                );
                for (listener, code) in refused {
                    let refusal = self.refused(declared, code);
                    self.declare_cvu(
                        entity,
                        listener,
                        lite::talker_message(&refusal, avb_mrp::Event::JoinIn),
                    );
                }
            }
            let listening: Vec<(u64, (MacAddress, ListenerState, EntityId))> = self
                .lite
                .as_ref()
                .map(|lite| {
                    lite.listening
                        .iter()
                        .map(|(id, sent)| (*id, *sent))
                        .collect()
                })
                .unwrap_or_default();
            for (stream_id, (talker, state, entity)) in listening {
                self.declare_cvu(
                    entity,
                    talker,
                    lite::listener_message(stream_id, state, avb_mrp::Event::JoinIn),
                );
            }
        }
    }

    /// Sends a CVU SRP declaration in entity `sender`'s name to
    /// `destination`, VLAN-tagged in the media VLAN (profile 6, item 5);
    /// our own endpoints take it here, as the computer never hears what it
    /// sends.
    fn send_cvu(
        &mut self,
        sender: EntityId,
        destination: MacAddress,
        message: &avb_mrp::mrpdu::Message,
    ) {
        let Some(lite) = &mut self.lite else {
            return;
        };
        // What goes now supersedes a repeat still to go.
        lite.repeats.retain(|(_, from, to, pending)| {
            !(*from == sender && *to == destination && same_declaration(pending, message))
        });
        lite.sequence = lite.sequence.wrapping_add(1);
        let Some(pdu) = lite::cvu_command(sender, lite.sequence, message) else {
            return;
        };
        let mut frame = Vec::with_capacity(18 + pdu.len());
        frame.extend_from_slice(&destination.0);
        frame.extend_from_slice(&self.mac.0);
        frame.extend_from_slice(&0x8100u16.to_be_bytes());
        frame.extend_from_slice(
            &((u16::from(LITE_PRIORITY) << 13) | self.media_vlan()).to_be_bytes(),
        );
        frame.extend_from_slice(&atdecc::ETHERTYPE_AVTP.to_be_bytes());
        frame.extend_from_slice(&pdu);
        frame.resize(frame.len().max(64), 0);
        let _ = self.tagged.send(&frame);
        // Our own endpoints take it too, as the computer never hears what
        // it sends, but only after the update that sent it.
        if destination == BROADCAST || destination == self.mac {
            self.local_cvu.push_back((destination == BROADCAST, pdu));
        }
    }

    /// Sends a new, changed or refreshed declaration, and the same again
    /// JoinTime later, as an MRP applicant makes sure two go out.
    fn declare_cvu(
        &mut self,
        sender: EntityId,
        destination: MacAddress,
        message: avb_mrp::mrpdu::Message,
    ) {
        self.send_cvu(sender, destination, &message);
        let at = self.elapsed() + JOIN_TIME;
        if let Some(lite) = &mut self.lite {
            lite.repeats.push((at, sender, destination, message));
        }
    }

    /// The entity ID of endpoint `index`, which AVB Lite's declarations
    /// name.
    fn entity_of(&self, index: usize) -> EntityId {
        self.endpoints[index].entity.entity_id()
    }

    /// Takes the declarations of a CVU SRP command `source` sent, to a
    /// group address or to this computer alone. CVU SRP commands are not
    /// answered (profile 6).
    fn cvu_heard(&mut self, source: MacAddress, group: bool, pdu: &[u8]) {
        let Some(declared) = lite::cvu_declarations(pdu) else {
            return;
        };
        let since = self.elapsed();
        for declaration in declared {
            let Some(lite) = &mut self.lite else {
                return;
            };
            match declaration {
                // A talker's declaration to this computer alone refuses
                // one of its listeners, and outranks its broadcast one.
                Declared::Talker(talker) if !group => {
                    lite.leaving_refusals.remove(&talker.stream_id);
                    let changed =
                        lite.refusals
                            .get(&talker.stream_id)
                            .is_none_or(|(known, from, _)| {
                                known.failure != talker.failure || *from != source
                            });
                    lite.refusals
                        .insert(talker.stream_id, (talker, source, since));
                    if changed {
                        self.lite_talker_changed(talker.stream_id);
                    }
                }
                Declared::TalkerGone(stream_id) if !group => {
                    if lite.refusals.contains_key(&stream_id) {
                        lite.leaving_refusals
                            .entry(stream_id)
                            .or_insert(since + LEAVE_TIME);
                    }
                }
                Declared::Talker(talker) => {
                    lite.leaving_talkers.remove(&talker.stream_id);
                    let changed =
                        lite.talkers
                            .get(&talker.stream_id)
                            .is_none_or(|(known, from, _)| {
                                known.destination != talker.destination
                                    || known.failure != talker.failure
                                    || *from != source
                            });
                    lite.talkers
                        .insert(talker.stream_id, (talker, source, since));
                    if changed {
                        self.lite_talker_changed(talker.stream_id);
                    }
                }
                Declared::TalkerGone(stream_id) => {
                    if lite.talkers.contains_key(&stream_id) {
                        lite.leaving_talkers
                            .entry(stream_id)
                            .or_insert(since + LEAVE_TIME);
                    }
                }
                Declared::Listener(stream_id, state) => {
                    lite.leaving_listeners.remove(&(stream_id, source));
                    let listeners = lite.listeners.entry(stream_id).or_default();
                    let changed = listeners
                        .get(&source)
                        .is_none_or(|(known, _)| *known != state);
                    listeners.insert(source, (state, since));
                    if changed {
                        if let Some(out) = self.own_talker(stream_id) {
                            self.update_talker(out);
                        } else if self.sharers.owner(stream_id).is_some() {
                            self.lite_update_shared(stream_id);
                        }
                    }
                }
                Declared::ListenerGone(stream_id) => {
                    let known = lite
                        .listeners
                        .get(&stream_id)
                        .is_some_and(|listeners| listeners.contains_key(&source));
                    if known {
                        lite.leaving_listeners
                            .entry((stream_id, source))
                            .or_insert(since + LEAVE_TIME);
                    }
                }
            }
        }
    }

    /// A talker's declaration came, changed or went: our listeners
    /// settled on its stream follow.
    fn lite_talker_changed(&mut self, stream_id: u64) {
        self.talker_heard(stream_id);
    }

    /// The VLAN of AVB Lite's streams and CVU SRP: the configured one, 2
    /// when none is, or 0 for a priority tag only.
    fn media_vlan(&self) -> u16 {
        self.config.media_vlan.unwrap_or(VLAN) & 0x0fff
    }

    /// How many listeners a talker serves unicast.
    fn fanout(&self) -> usize {
        usize::from(self.config.unicast_fanout.unwrap_or(FANOUT).max(1))
    }

    /// The bandwidth the copies of the talkers here take, ours and the
    /// programs', but for stream `except`'s, in bits per second.
    fn committed(&self, except: u64) -> u64 {
        let ours: u64 = self
            .outs()
            .into_iter()
            .filter(|out| {
                self.endpoints[out.0]
                    .entity
                    .output_stream(out.1)
                    .is_some_and(|(stream_id, _)| stream_id.0 != except)
            })
            .filter_map(|out| {
                let copies = self.output(out).lite.copies.len() as u64;
                self.declaration(out)
                    .map(|declaration| copies * declaration.bandwidth(8000))
            })
            .sum();
        let programs: u64 = self.lite.as_ref().map_or(0, |lite| {
            lite.shared
                .iter()
                .filter(|(stream_id, _)| **stream_id != except)
                .filter_map(|(stream_id, talker)| {
                    self.sharers
                        .declaration(*stream_id)
                        .map(|declaration| talker.copies.len() as u64 * declaration.bandwidth(8000))
                })
                .sum()
        });
        ours + programs
    }

    /// A talker's declaration in AVB Lite, its destination where the
    /// stream's frames go now: `00:00:00:00:00:00` while unicast, the
    /// multicast address once escalated (profile 6).
    fn lite_declaration(&self, out: Out) -> Option<TalkerDeclaration> {
        let declaration = self.declaration(out)?;
        Some(TalkerDeclaration {
            destination: if self.output(out).lite.escalated {
                declaration.destination
            } else {
                MacAddress([0; 6])
            },
            ..declaration
        })
    }

    /// A program's talker's declaration in AVB Lite, as ours: where its
    /// frames go now, `00:00:00:00:00:00` while unicast, the multicast
    /// address it declared once escalated; in the media VLAN, at AVB
    /// Lite's priority (profile 6).
    fn shared_lite_declaration(
        &self,
        declaration: TalkerDeclaration,
        escalated: bool,
    ) -> TalkerDeclaration {
        TalkerDeclaration {
            destination: if escalated {
                declaration.destination
            } else {
                MacAddress([0; 6])
            },
            vlan_id: self.media_vlan(),
            priority: LITE_PRIORITY,
            ..declaration
        }
    }

    /// This computer's address as a Talker Failed's Bridge ID, preceded by
    /// a priority of 0 (profile 6, Declaration content).
    fn own_bridge_id(&self) -> u64 {
        let [a, b, c, d, e, f] = self.mac.0;
        u64::from_be_bytes([0, 0, a, b, c, d, e, f])
    }

    /// The Talker Failed of `declaration` with failure `code`, naming this
    /// computer as the system that failed: what a talker here sends a
    /// listener it refuses (profile 6, item 10), and what a stream this
    /// computer's link has no room for comes to (item 6).
    fn refused(&self, declaration: TalkerDeclaration, code: u8) -> TalkerDeclaration {
        TalkerDeclaration {
            failure: Some(TalkerFailure {
                bridge_id: self.own_bridge_id(),
                code,
            }),
            ..declaration
        }
    }

    /// The Talker Failed one of our talkers sends a listener it refuses.
    fn refusal(&self, out: Out, code: u8) -> Option<TalkerDeclaration> {
        Some(self.refused(self.lite_declaration(out)?, code))
    }

    /// Whom a talker here serves in AVB Lite among the listeners that
    /// declared for its stream, within its unicast fan-out and 75% of the
    /// link (profile 6): those it serves keep their place, then those it
    /// refuses, who ask and fail because of it, then newcomers ready for
    /// it. Those it sends to, those it refuses with the failure code each
    /// has, and whether it escalates to multicast for them.
    fn lite_admit(
        &self,
        stream_id: u64,
        declaration: &TalkerDeclaration,
        talker: &LiteTalker,
    ) -> (Vec<MacAddress>, HashMap<MacAddress, u8>, bool) {
        let declared: Vec<(MacAddress, ListenerState)> = self
            .lite
            .as_ref()
            .and_then(|lite| lite.listeners.get(&stream_id))
            .map(|listeners| {
                listeners
                    .iter()
                    .map(|(mac, (state, _))| (*mac, *state))
                    .collect()
            })
            .unwrap_or_default();
        let rank = |mac: &MacAddress| {
            if talker.copies.contains(mac) {
                0
            } else if talker.refused.contains_key(mac) {
                1
            } else {
                2
            }
        };
        let mut wanting: Vec<(MacAddress, ListenerState)> = declared
            .into_iter()
            .filter(|(mac, state)| state.ready() || talker.refused.contains_key(mac))
            .collect();
        wanting.sort_by_key(|(mac, _)| (rank(mac), mac.0));
        let per_copy = declaration.bandwidth(8000).max(1);
        let room = if self.link_speed == 0 {
            usize::MAX
        } else {
            let budget = u64::from(self.link_speed) * 750_000;
            (budget.saturating_sub(self.committed(stream_id)) / per_copy) as usize
        };
        let fanout = self.fanout();
        let escalate = self.config.multicast_escalation && wanting.len() > fanout && room >= 1;
        let limit = if escalate {
            wanting.len()
        } else {
            fanout.min(room)
        };
        let ready: Vec<MacAddress> = wanting
            .iter()
            .take(limit)
            .filter(|(_, state)| state.ready())
            .map(|(mac, _)| *mac)
            .collect();
        let refused: HashMap<MacAddress, u8> = wanting
            .iter()
            .enumerate()
            .skip(limit)
            .map(|(place, (mac, _))| {
                let code = if place < fanout {
                    FAILURE_BANDWIDTH
                } else {
                    FAILURE_RESOURCES
                };
                (*mac, code)
            })
            .collect();
        (ready, refused, escalate)
    }

    /// Sends a talker's stream to the listeners that want it, within its
    /// unicast fan-out and 75% of the link (profile 6): a unicast copy
    /// each, or, where escalation is allowed and they are more, its
    /// multicast address. A listener it cannot serve it refuses alone.
    fn lite_update_talker(&mut self, out: Out) {
        let Some((stream_id, multicast)) = self.endpoints[out.0].entity.output_stream(out.1) else {
            return;
        };
        let Some(declaration) = self.declaration(out) else {
            return;
        };
        let since = self.elapsed();
        let (ready, refused, escalate) =
            self.lite_admit(stream_id.0, &declaration, &self.output(out).lite);
        let (copies, announce) = self
            .output_mut(out)
            .lite
            .step(since, escalate, &ready, multicast);
        let name = self.out_name(out);
        self.endpoints[out.0].entity.set_output_reservation(
            out.1,
            OutputReservation {
                ready_listeners: ready.len().min(usize::from(u16::MAX)) as u16,
                registering: true,
            },
        );
        if copies != self.output(out).lite.copies && !copies.is_empty() {
            log(format!(
                "{name}: AVB Lite, {}",
                if copies == [multicast] {
                    format!("to {multicast} for {} listeners", ready.len())
                } else {
                    let to: Vec<String> = copies.iter().map(ToString::to_string).collect();
                    format!("unicast to {}", to.join(", "))
                }
            ));
        }
        self.output_mut(out).lite.copies.clone_from(&copies);
        let addressed = self.addressed();
        let output = self.output_mut(out);
        if copies.is_empty() {
            if let Some(talker) = output.talker.take() {
                log(format!(
                    "{name}: no listener ready, stopping, {}",
                    sent(&talker.stats())
                ));
            }
        } else if let Some(talker) = &output.talker {
            talker.set_destinations(copies);
        } else if output.redeclare_at.is_none() && addressed {
            log(format!("{name}: a listener is ready, streaming"));
            self.start_talker(out);
        }
        let entity = self.entity_of(out.0);
        let Some(declared) = self.lite_declaration(out) else {
            return;
        };
        if announce {
            self.declare_cvu(
                entity,
                BROADCAST,
                lite::talker_message(&declared, avb_mrp::Event::New),
            );
        }
        let before = std::mem::replace(&mut self.output_mut(out).lite.refused, refused.clone());
        self.lite_refusals(entity, &name, declared, before, &refused);
    }

    /// Sends the listeners a talker here newly refuses, or refuses for
    /// another reason, its Talker Failed, and withdraws it from those it
    /// serves again (profile 6, item 10).
    fn lite_refusals(
        &mut self,
        sender: EntityId,
        name: &str,
        declared: TalkerDeclaration,
        before: HashMap<MacAddress, u8>,
        refused: &HashMap<MacAddress, u8>,
    ) {
        for (listener, code) in refused {
            if before.get(listener) != Some(code) {
                log(format!(
                    "{name}: AVB Lite refuses {listener}, failure code {code}"
                ));
                let refusal = self.refused(declared, *code);
                self.declare_cvu(
                    sender,
                    *listener,
                    lite::talker_message(&refusal, avb_mrp::Event::New),
                );
            }
        }
        for (listener, code) in before {
            if !refused.contains_key(&listener) {
                let refusal = self.refused(declared, code);
                self.send_cvu(
                    sender,
                    listener,
                    &lite::talker_message(&refusal, avb_mrp::Event::Lv),
                );
            }
        }
    }

    /// Sends a program's stream to the listeners that want it in AVB Lite,
    /// admitted with ours: the program hears where to send its copies, and
    /// with which tag, and how its listeners stand, refused or not.
    fn lite_update_shared(&mut self, stream_id: u64) {
        let Some(declaration) = self.sharers.declaration(stream_id) else {
            return;
        };
        let Some(entity) = self.sharers.owner_entity(stream_id).map(EntityId) else {
            return;
        };
        let Some(mut talker) = self
            .lite
            .as_mut()
            .map(|lite| lite.shared.remove(&stream_id).unwrap_or_default())
        else {
            return;
        };
        let since = self.elapsed();
        let (ready, refused, escalate) = self.lite_admit(stream_id, &declaration, &talker);
        let (copies, announce) = talker.step(since, escalate, &ready, declaration.destination);
        talker.copies.clone_from(&copies);
        let before = std::mem::replace(&mut talker.refused, refused.clone());
        let escalated = talker.escalated;
        if let Some(lite) = &mut self.lite {
            lite.shared.insert(stream_id, talker);
        }
        let tag = (u16::from(LITE_PRIORITY) << 13) | self.media_vlan();
        self.sharers.tell_copies(stream_id, tag, copies);
        let state = match (ready.is_empty(), refused.is_empty()) {
            (false, true) => Some(ListenerState::Ready),
            (false, false) => Some(ListenerState::ReadyFailed),
            (true, false) => Some(ListenerState::AskingFailed),
            (true, true) => None,
        };
        self.sharers.tell_listener(stream_id, state);
        let declared = self.shared_lite_declaration(declaration, escalated);
        if announce {
            self.declare_cvu(
                entity,
                BROADCAST,
                lite::talker_message(&declared, avb_mrp::Event::New),
            );
        }
        let name = format!("Stream {stream_id:#018x} of a program here");
        self.lite_refusals(entity, &name, declared, before, &refused);
    }

    /// Whether this computer's link takes a stream of `declaration` on
    /// top of the streams from other computers its listeners are ready
    /// for, within 75% (profile 6, item 6).
    fn ingress_fits(&self, stream_id: u64, declaration: &TalkerDeclaration) -> bool {
        if self.link_speed == 0 {
            return true;
        }
        let Some(lite) = &self.lite else {
            return true;
        };
        let taken: u64 = lite
            .listening
            .iter()
            .filter(|(other, (talker, state, _))| {
                **other != stream_id && *talker != self.mac && state.ready()
            })
            .filter_map(|(other, _)| lite.talkers.get(other))
            .map(|(declaration, _, _)| declaration.bandwidth(8000))
            .sum();
        taken + declaration.bandwidth(8000) <= u64::from(self.link_speed) * 750_000
    }

    /// In whose name to declare a stream's listeners here in AVB Lite:
    /// one of our entities settled on it, else a program's listening to
    /// it.
    fn listening_entity(&self, stream_id: u64) -> Option<EntityId> {
        self.settled_on(stream_id)
            .first()
            .map(|input| self.entity_of(input.0))
            .or_else(|| self.sharers.listening_entity(stream_id).map(EntityId))
    }

    /// A stream's talker declaration in AVB Lite: its CVU SRP one, a
    /// Talker Failed sent to this computer alone outranking its broadcast
    /// one (profile 6, item 10), and failed where this computer's link has
    /// no room for the stream (item 6). Its listeners here, ours and the
    /// programs', make one Listener declaration to the talker for it,
    /// unicast, in the name of one of their entities.
    fn lite_listen(&mut self, stream_id: u64) -> Option<TalkerDeclaration> {
        let lite = self.lite.as_ref()?;
        let heard = lite
            .refusals
            .get(&stream_id)
            .or_else(|| lite.talkers.get(&stream_id))
            .map(|(declaration, from, _)| (*declaration, *from));
        let before = lite.listening.get(&stream_id).copied();
        let full = heard.is_some_and(|(declaration, from)| {
            declaration.failure.is_none()
                && from != self.mac
                && !self.ingress_fits(stream_id, &declaration)
        });
        let wanted =
            heard
                .zip(self.listening_entity(stream_id))
                .map(|((declaration, from), entity)| {
                    let state = if declaration.failure.is_some() || full {
                        ListenerState::AskingFailed
                    } else {
                        ListenerState::Ready
                    };
                    (from, state, entity)
                });
        let state = |sent: Option<(MacAddress, ListenerState, EntityId)>| {
            sent.map(|(talker, state, _)| (talker, state))
        };
        if full && state(wanted) != state(before) {
            log(format!(
                "AVB Lite: the link has no room for {stream_id:#018x}"
            ));
        }
        if let Some((talker, known, entity)) = before
            && wanted.map(|(to, ..)| to) != Some(talker)
        {
            self.send_cvu(
                entity,
                talker,
                &lite::listener_message(stream_id, known, avb_mrp::Event::Lv),
            );
        }
        // Another entity of ours declaring alone sends nothing new: the
        // talker knows this computer by its address.
        if let Some(lite) = &mut self.lite {
            match wanted {
                Some(sent) => lite.listening.insert(stream_id, sent),
                None => lite.listening.remove(&stream_id),
            };
        }
        if let Some((talker, known, entity)) = wanted
            && state(wanted) != state(before)
        {
            self.declare_cvu(
                entity,
                talker,
                lite::listener_message(stream_id, known, avb_mrp::Event::New),
            );
        }
        heard.map(|(declaration, _)| {
            if full {
                self.refused(declaration, FAILURE_BANDWIDTH)
            } else {
                declaration
            }
        })
    }

    /// What each entity's GET_LITE_STATUS answers.
    fn update_lite_status(&mut self) {
        let ptp = self.ptp_status.as_ref();
        let offset = ptp.and_then(|status| status.residual);
        let gptp_runs = ptp.is_some_and(|status| status.lite.is_none());
        // AVB Lite needs a hardware clock: without one an interface is not
        // capable of it.
        let mut flags = if self.hardware_clock {
            LiteFlags::CAPABLE | LiteFlags::EGRESS_VALID
        } else {
            LiteFlags::empty()
        };
        if self.lite.is_some() {
            flags |= LiteFlags::ACTIVE;
        }
        if self.config.multicast_escalation {
            flags |= LiteFlags::ESCALATION_ALLOWED;
        }
        if offset.is_some() {
            flags |= LiteFlags::OFFSET_VALID;
        }
        for index in 0..self.endpoints.len() {
            let talker = !self.endpoints[index].outputs.is_empty();
            let egress: u64 = (0..self.endpoints[index].outputs.len() as u16)
                .map(|at| {
                    let out = Out(index, at);
                    let copies = self.output(out).lite.copies.len() as u64;
                    self.declaration(out)
                        .map_or(0, |declaration| copies * declaration.bandwidth(8000) / 1000)
                })
                .sum();
            let status = LiteStatus {
                interface: 0,
                flags,
                fallback_reason: self
                    .lite
                    .as_ref()
                    .map_or(FallbackReason::NONE, |lite| lite.reason),
                // gptpd still in gPTP keeps the profile gPTP, as where
                // the configuration turns AVB Lite on.
                ptp_profile: if self.lite.is_some() && !gptp_runs {
                    PtpProfile::AVB_LITE_PTP
                } else {
                    PtpProfile::GPTP
                },
                ptp_domain: ptp.map_or(0, |status| status.gptp.domain),
                media_vlan_id: self.media_vlan(),
                unicast_fanout_limit: if talker { self.fanout() as u8 } else { 0 },
                link_speed: self.link_speed,
                committed_egress: egress.min(u64::from(u32::MAX)) as u32,
                grandmaster: ptp.map_or(ClockIdentity(0), |status| status.gptp.grandmaster),
                offset_from_grandmaster: offset
                    .unwrap_or(0)
                    .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                    as i32,
            };
            self.endpoints[index].entity.set_lite_status(status);
        }
    }
}

/// What each of a device's streams is doing, in the configured order.
/// Each of an entity's streams as the status has it: what it does, and,
/// while it does not run, what keeps it from running, `blocked` where
/// that is the same for every stream.
fn stream_statuses(
    endpoint: &Endpoint,
    blocked: Option<Blocked>,
    link_speed: u32,
) -> Vec<StreamStatus> {
    let model = endpoint.entity.model();
    endpoint
        .streams
        .iter()
        .enumerate()
        .map(|(place, stream)| {
            let output = endpoint.out_streams.iter().position(|at| *at == place);
            let input = endpoint.in_streams.iter().position(|at| *at == place);
            let (name, state, running, device) = match (output, input) {
                (Some(at), _) => {
                    // A video output streams while its app sends.
                    let output = &endpoint.outputs[at];
                    let sending = output.talker.is_some() || output.app_ready > 0;
                    (
                        model.outputs.get(at).map(|stream| stream.name.clone()),
                        if sending { "streaming" } else { "waiting" },
                        sending,
                        output.device.is_some(),
                    )
                }
                (_, Some(at)) => (
                    model.inputs.get(at).map(|stream| stream.name.clone()),
                    if endpoint.inputs[at].listener.is_some() {
                        "listening"
                    } else if endpoint.entity.input_binding(at as u16).is_some() {
                        "bound"
                    } else {
                        "unbound"
                    },
                    endpoint.inputs[at].listener.is_some(),
                    endpoint.inputs[at].device.is_some(),
                ),
                _ => (None, "waiting", false, false),
            };
            let blocked = if running {
                None
            } else if stream.is_virtual() && !device {
                Some(Blocked::NoDevice)
            } else {
                blocked
            };
            let talker = output
                .filter(|_| stream.is_video_output())
                .and_then(|at| talker_status(endpoint, at as u16, link_speed));
            let dump = input.and_then(|at| match &endpoint.inputs[at].listener {
                Some(Listening::Dump(dump)) => Some(dump.status()),
                _ => None,
            });
            // Only while it runs: one stopped starts again with its device.
            let audio_error = match (output, input) {
                (Some(at), _) => endpoint.outputs[at]
                    .talker
                    .as_ref()
                    .and(endpoint.outputs[at].audio_error.clone()),
                (_, Some(at)) => endpoint.inputs[at]
                    .listener
                    .as_ref()
                    .and(endpoint.inputs[at].audio_error.clone()),
                _ => None,
            };
            // How a stream's sound is timed: an input's playout once its
            // device settles, an output's wait from capture once measured.
            let playout_ns = input.and_then(|at| match &endpoint.inputs[at].listener {
                Some(Listening::Audio(listener)) => {
                    listener.stats().playout.map(|(delay, _)| delay)
                }
                _ => None,
            });
            let capture = output.and_then(|at| {
                endpoint.outputs[at]
                    .talker
                    .as_ref()
                    .and_then(|talker| talker.stats().capture)
            });
            StreamStatus {
                talker,
                dump,
                audio_error,
                playout_ns,
                capture_lag_ns: capture.map(|(lag, _)| lag),
                capture_stamped_ns: capture.map(|(_, stamped)| stamped),
                capture: output.and_then(|at| capture_status(stream, &endpoint.outputs[at])),
                capture_error: output.and_then(|at| {
                    stream
                        .capture_device()
                        .and(endpoint.outputs[at].capture_shared.error())
                }),
                unmuted_by: stream.unmuted_by.clone(),
                held_off_by: stream.held_off_by.clone(),
                video_lag_ns: stream.video_lag_ns,
                call: stream.call,
                mic_sharing: stream.mic_sharing,
                muted: stream.muted && stream.direction == Direction::Out,
                direction: stream.direction,
                clock: stream.clock,
                video: stream.video,
                name: name.unwrap_or_default(),
                channels: stream.channels,
                // A media clock or video stream has no audio to say.
                audio: if stream.has_audio() {
                    stream
                        .audio
                        .clone()
                        .unwrap_or_else(|| crate::config::VIRTUAL.into())
                } else {
                    "none".into()
                },
                state: state.into(),
                blocked,
            }
        })
        .collect()
}

/// How a video output sending a camera goes.
fn capture_status(
    stream: &StreamConfig,
    output: &OutputState,
) -> Option<crate::status::CaptureStatus> {
    let device = stream.capture_device()?;
    let shared = &output.capture_shared;
    Some(crate::status::CaptureStatus {
        device: device.into(),
        state: shared.state().into(),
        mode: shared.mode(),
        encoded: shared.encoded(),
        pictures: shared.pictures(),
        dropped: shared.dropped(),
        self_view: output.self_view.as_ref().map(|(node, _)| node.clone()),
    })
}

/// What a probe of `camera`'s H.264 `mode` found.
fn probed(camera: &str, mode: crate::v4l2::Mode, said: [u8; 3]) -> crate::capture::Probed {
    crate::capture::Probed {
        camera: camera.into(),
        mode: mode.to_string(),
        profile_idc: said[0],
        constraints: said[1],
        level_idc: said[2],
    }
}

/// A video output's stream as the daemon advertises it, for the app that
/// sends it; none until the entity runs.
fn talker_status(endpoint: &Endpoint, at: u16, link_speed: u32) -> Option<TalkerStatus> {
    let (stream_id, destination) = endpoint.entity.output_stream(at)?;
    let format = endpoint
        .entity
        .model()
        .outputs
        .get(usize::from(at))?
        .current_format;
    let output = endpoint.outputs.get(usize::from(at))?;
    let (max_frame_size, interval_frames) = endpoint.video_reservation(at, link_speed);
    let [_, class_b] = endpoint.entity.sr_classes();
    Some(TalkerStatus {
        stream_id: format!("0x{:016x}", stream_id.0),
        destination: if destination == UNADDRESSED {
            String::new()
        } else {
            destination.to_string()
        },
        vlan: class_b.vlan_id,
        pcp: class_b.priority,
        class: "B".into(),
        max_frame_size,
        interval_frames,
        transit_ns: endpoint
            .entity
            .max_transit_time(at)
            .unwrap_or(video::OUTPUT_TRANSIT),
        format: format!("{:#018x}", format.0),
        h264_size: endpoint
            .h264_size(at)
            .map(|(width, height)| format!("{width}x{height}"))
            .unwrap_or_default(),
        ready: output.app_ready,
        failed: output.app_failed,
    })
}

fn is_talker(attribute_type: u8) -> bool {
    matches!(
        attribute_type,
        msrp::attribute::TALKER_ADVERTISE | msrp::attribute::TALKER_FAILED
    )
}

/// Takes `stream_id`'s talker off as its registration of `attribute_type`
/// leaves, saying whether it did. A stream's Talker Advertise and Talker
/// Failed displace each other, the old type's Left after the new type's
/// Joined, so a Left takes off only a talker of its own type.
fn talker_left(
    talkers: &mut HashMap<u64, TalkerDeclaration>,
    attribute_type: u8,
    stream_id: u64,
) -> bool {
    let failed = attribute_type == msrp::attribute::TALKER_FAILED;
    let its_own = talkers
        .get(&stream_id)
        .is_some_and(|talker| talker.failure.is_some() == failed);
    if its_own {
        talkers.remove(&stream_id);
    }
    its_own
}

/// The stream ID a talker or listener value starts with.
fn stream_of(value: &[u8]) -> u64 {
    let mut octets = [0; 8];
    let length = value.len().min(8);
    octets[..length].copy_from_slice(&value[..length]);
    u64::from_be_bytes(octets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::is_device_model;

    const PRIORITY: u8 = Domain::CLASS_A.priority;
    const CLASS_B_PRIORITY: u8 = Domain::CLASS_B.priority;

    /// A format chosen at some channels carries over to others in its
    /// packing, AM824 with "or fewer" set or not, but not to another
    /// rate, bit depth or frame rate.
    #[test]
    fn a_format_carries_over_to_other_channels() {
        let milan =
            |rate, channels, bits| formats::aaf(rate, channels, bits, formats::CLASS_A_FRAMES);
        let wireless = formats::aaf(48_000, 8, 32, formats::CLASS_B_FRAMES);
        // AM824 as triib offered it before, "or fewer" clear.
        let exact_am824 = StreamFormat(0x00a0_0208_4000_0800);
        assert!(same_packing(
            formats::am824(48_000, 2),
            formats::am824(48_000, 8)
        ));
        assert!(same_packing(exact_am824, formats::am824(48_000, 2)));
        assert!(!same_packing(exact_am824, formats::am824(96_000, 8)));
        assert!(same_packing(milan(48_000, 2, 24), milan(48_000, 8, 24)));
        assert!(!same_packing(milan(48_000, 2, 32), milan(48_000, 2, 24)));
        assert!(!same_packing(
            milan(48_000, 8, 32),
            formats::am824(48_000, 8)
        ));
        assert!(!same_packing(milan(48_000, 8, 32), milan(96_000, 8, 32)));
        assert!(!same_packing(milan(48_000, 8, 32), wireless));
    }

    /// A stream offers the formats every program on avb's crates offers,
    /// each size at every rate where it fits, so an entity of many
    /// channels offers the higher rates too, at the smaller sizes.
    #[test]
    fn many_channels_still_offer_every_rate() {
        let device = endpoint(vec![stream(Direction::Out, 60), stream(Direction::In, 60)]);
        let model = device.entity.model();
        assert_eq!(model.outputs[0].formats, formats::offered(60, false));
        assert_eq!(model.inputs[0].formats, formats::offered(60, false));
        assert_eq!(model.sampling_rates, [48_000, 96_000, 192_000]);
        assert_eq!(model.current_sampling_rate, 48_000);
    }

    /// A stream joining an entity at a rate where its own channels take
    /// more than a frame starts at the most channels of its packing that
    /// fit there, as a change of rate would move it.
    #[test]
    fn a_stream_too_large_for_the_rate_takes_fewer_channels() {
        let at_192 = formats::aaf(192_000, 8, 32, formats::CLASS_A_FRAMES);
        let device = endpoint(vec![
            StreamConfig {
                format: Some(format!("{:#018x}", at_192.0)),
                ..stream(Direction::Out, 8)
            },
            stream(Direction::In, 60),
        ]);
        let model = device.entity.model();
        assert_eq!(model.current_sampling_rate, 192_000);
        assert_eq!(model.outputs[0].current_format, at_192);
        assert_eq!(model.inputs[0].current_format, at_192);
    }

    /// A stream keeps the format a controller chose of the profile's other
    /// sizes, or adapted from an up-to format, as AM824 at its exact
    /// channels; one chosen at other channels than its own, as when they
    /// changed, comes back as its packing at its own.
    #[test]
    fn a_chosen_format_comes_back() {
        let milan = |channels, bits| formats::aaf(48_000, channels, bits, formats::CLASS_A_FRAMES);
        let chosen = |channels, format: StreamFormat| {
            let device = endpoint(vec![StreamConfig {
                format: Some(format!("{:#018x}", format.0)),
                ..stream(Direction::In, channels)
            }]);
            device.entity.model().inputs[0].current_format
        };
        assert_eq!(chosen(8, milan(2, 24)), milan(2, 24));
        assert_eq!(chosen(2, milan(8, 32)), milan(8, 32));
        assert_eq!(chosen(6, milan(4, 24)), milan(6, 24));
        let exact_am824 = StreamFormat(0x00a0_0208_4000_0800);
        assert_eq!(chosen(8, exact_am824), exact_am824);
        let exact_two = StreamFormat(0x00a0_0202_4000_0200);
        assert_eq!(chosen(8, exact_two), exact_two);
    }

    /// A stream's bandwidth is its frames on the wire each interval of its
    /// class: cell 7 of the ESP bench, 96 kHz 2 ch in class B, needs more
    /// than the 48 kHz stream before it, so it waits for the bridge; the
    /// same frames in class B take half class A's.
    #[test]
    fn a_streams_bandwidth_follows_its_frames_and_class() {
        let declared = |format: StreamFormat, priority| {
            let media = avb_stream::media::Media::of(format).unwrap();
            let declaration = TalkerDeclaration {
                stream_id: 1,
                destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0x40]),
                vlan_id: VLAN,
                max_frame_size: media.pdu_length() as u16,
                max_interval_frames: 1,
                priority,
                rank: true,
                accumulated_latency: TALKER_LATENCY,
                failure: None,
                event: avb_mrp::Event::New,
            };
            bandwidth(&declaration, priority == CLASS_B_PRIORITY)
        };
        let cell_6 = declared(StreamFormat(0x0205_0220_0080_c000), CLASS_B_PRIORITY);
        let cell_7 = declared(StreamFormat(0x0207_0220_0081_8000), CLASS_B_PRIORITY);
        assert_eq!(cell_6, (120 + 43) * 4000);
        assert_eq!(cell_7, (216 + 43) * 4000);
        assert!(cell_7 > cell_6);
        let class_a = declared(StreamFormat(0x0205_0220_0200_6000), PRIORITY);
        let as_class_b = declared(StreamFormat(0x0205_0220_0200_6000), CLASS_B_PRIORITY);
        assert_eq!(class_a, 2 * as_class_b);
    }

    /// With `new_stream_id_on_change`, a talker goes on under another
    /// stream ID whenever what a bridge reserves for it changes, smaller or
    /// in another class as well as larger: a pool talker that declared 32
    /// channels in class A and connects to esp-amp's 2 in class B, which
    /// the MOTU switch went on reserving as the 32 in class A. A format
    /// whose frames and class stay as they were keeps its ID. Without it,
    /// only a stream that grew moves, as before.
    #[test]
    fn a_changed_reservation_takes_another_stream_id() {
        let declared = |format: StreamFormat| {
            let media = avb_stream::media::Media::of(format).unwrap();
            let priority = if format.is_class_b() {
                CLASS_B_PRIORITY
            } else {
                PRIORITY
            };
            TalkerDeclaration {
                stream_id: 1,
                destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x78, 0xb9]),
                vlan_id: VLAN,
                max_frame_size: media.pdu_length() as u16,
                max_interval_frames: 1,
                priority,
                rank: true,
                accumulated_latency: TALKER_LATENCY,
                failure: None,
                event: avb_mrp::Event::New,
            }
        };
        let pool = declared(formats::aaf(48_000, 32, 32, formats::CLASS_A_FRAMES));
        let esp_amp = declared(StreamFormat(0x0205_0220_0080_c000));
        assert_eq!(pool.max_frame_size, 792);
        assert_eq!(pool.priority, PRIORITY);
        assert_eq!(esp_amp.max_frame_size, 120);
        assert_eq!(esp_amp.priority, CLASS_B_PRIORITY);
        let moves = |before: &TalkerDeclaration, now: &TalkerDeclaration, any_change| {
            let of = |declared: &TalkerDeclaration| {
                Reservation::of(declared, declared.priority == CLASS_B_PRIORITY)
            };
            of(before).moves_for(of(now), any_change)
        };
        // Smaller, in another class: the MOTU's case, which moves only
        // with the option.
        assert!(moves(&pool, &esp_amp, true));
        assert!(!moves(&pool, &esp_amp, false));
        // Larger: moves either way.
        assert!(moves(&esp_amp, &pool, true));
        assert!(moves(&esp_amp, &pool, false));
        // Smaller in the same class.
        let two_a = declared(formats::aaf(48_000, 2, 32, formats::CLASS_A_FRAMES));
        assert!(moves(&pool, &two_a, true));
        assert!(!moves(&pool, &two_a, false));
        // The same frames in the other class.
        let mut two_b = two_a;
        two_b.priority = CLASS_B_PRIORITY;
        assert!(moves(&two_a, &two_b, true));
        assert!(!moves(&two_a, &two_b, false));
        // Unchanged, whatever else the declaration carries.
        let mut moved = esp_amp;
        moved.stream_id = 2;
        moved.accumulated_latency = 2 * TALKER_LATENCY;
        assert!(!moves(&esp_amp, &moved, true));
        assert!(!moves(&esp_amp, &moved, false));
    }

    #[test]
    fn a_new_stream_in_a_lately_retired_place_takes_another_stream_id() {
        let declared = |max_frame_size: u16, priority: u8| TalkerDeclaration {
            stream_id: 0xa010_a3a8_113f_7001,
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb7]),
            vlan_id: VLAN,
            max_frame_size,
            max_interval_frames: 1,
            priority,
            rank: true,
            accumulated_latency: TALKER_LATENCY,
            failure: None,
            event: avb_mrp::Event::New,
        };
        let pool = declared(792, PRIORITY);
        let call = declared(120, CLASS_B_PRIORITY);
        let since = Duration::from_secs(100);
        let retired = Retired {
            generation: 0,
            given_up: [Some(since), None, None, None],
            declared: pool,
            class_b: false,
        };
        // The call output, in the pool output's place: the next ID.
        assert_eq!(retired.next_for(&call, since), (1, false));
        // The same stream back in its place gets its old ID, whatever stream ID it brings.
        let mut back = pool;
        back.stream_id = 0xa010_a3a8_113f_7041;
        assert_eq!(retired.next_for(&back, since), (0, false));
        // A destination or VLAN of its own is another value as well.
        let mut elsewhere = pool;
        elsewhere.destination = MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb8]);
        assert_eq!(retired.next_for(&elsewhere, since), (1, false));
        // Generations given up within GROWN_MOST are passed over; older ones are free again.
        let churned = Retired {
            generation: 1,
            given_up: [
                Some(since - GROWN_MOST),
                Some(since),
                Some(since - Duration::from_secs(1)),
                None,
            ],
            declared: pool,
            class_b: false,
        };
        assert_eq!(churned.next_for(&call, since), (3, false));
        let all_lately = Retired {
            given_up: [
                Some(since - GROWN_MOST + Duration::from_secs(1)),
                Some(since),
                Some(since),
                Some(since),
            ],
            ..churned
        };
        assert_eq!(all_lately.next_for(&call, since), (1, true));
        let after = Retired {
            given_up: [
                Some(since - GROWN_MOST),
                Some(since),
                Some(since),
                Some(since),
            ],
            ..churned
        };
        assert_eq!(after.next_for(&call, since), (0, false));
        // At once under the place's last ID; under any other, REDECLARE after it was given up.
        assert_eq!(retired.declare_after(0, since), None);
        assert_eq!(
            retired.declare_after(1, since + Duration::from_secs(1)),
            Some(since + REDECLARE)
        );
        assert_eq!(after.declare_after(0, since), Some(since + REDECLARE));
        assert_eq!(after.declare_after(1, since), None);
        // Another change to the file meanwhile keeps the wait.
        let waiting = Some(since + REDECLARE);
        assert_eq!(
            declare_now_or_later(waiting, since + Duration::from_secs(1)),
            waiting
        );
        assert_eq!(
            declare_now_or_later(waiting, since + GROWN_MOST),
            Some(since + GROWN_MOST)
        );
        assert_eq!(declare_now_or_later(None, since), Some(since));
        // Kept only while a bridge may hold it.
        assert!(retired.lasts(since + GROWN_MOST - Duration::from_millis(1)));
        assert!(!retired.lasts(since + GROWN_MOST));
    }

    /// A class B talker offers class B's formats first, so a frame each
    /// class B interval is its default; others start in class A's.
    #[test]
    fn a_class_b_talker_defaults_to_half_the_frames() {
        let device = endpoint(vec![
            StreamConfig {
                class: SrClass::B,
                ..stream(Direction::Out, 8)
            },
            stream(Direction::Out, 8),
        ]);
        let model = device.entity.model();
        assert_eq!(model.outputs[0].formats, formats::offered(8, true));
        assert_eq!(
            model.outputs[0].current_format,
            formats::aaf(48_000, 8, 32, formats::CLASS_B_FRAMES)
        );
        assert_eq!(
            model.outputs[1].current_format,
            formats::aaf(48_000, 8, 32, formats::CLASS_A_FRAMES)
        );
    }

    /// A call's output takes its device as a voice, held short; any other
    /// output its device as it is.
    #[test]
    fn a_call_output_takes_its_device_as_a_voice() {
        let call = StreamConfig::call_stream(Direction::Out);
        assert_eq!(
            call.source(),
            Source::Voice {
                name: None,
                first_channel: 0,
            }
        );
        let other = StreamConfig {
            call: false,
            ..call
        };
        assert_eq!(
            other.source(),
            Source::Device {
                name: None,
                first_channel: 0,
            }
        );
    }

    /// A call's streams offer class B's formats alone, both ways, starting
    /// at 48 kHz in 32 bits; one kept in a class A format comes back in
    /// class B, and its output is reserved in class B.
    #[test]
    fn call_streams_go_in_class_b_both_ways() {
        let class_a = formats::aaf(48_000, 2, 32, formats::CLASS_A_FRAMES);
        let kept = |direction| StreamConfig {
            format: Some(format!("{:#018x}", class_a.0)),
            ..StreamConfig::call_stream(direction)
        };
        let device = endpoint(vec![
            StreamConfig::call_stream(Direction::Out),
            StreamConfig::call_stream(Direction::In),
            kept(Direction::Out),
            kept(Direction::In),
        ]);
        let model = device.entity.model();
        let class_b = formats::aaf(48_000, 2, 32, formats::CLASS_B_FRAMES);
        assert_eq!(class_b.0, 0x0205_0220_0080_c000);
        for stream in model.outputs.iter().chain(&model.inputs) {
            assert!(!stream.formats.is_empty());
            assert!(stream.formats.iter().all(|format| format.is_class_b()));
            assert_eq!(stream.current_format, class_b);
            assert!(stream.class_b());
        }
    }

    /// Every declaration goes out again from LeaveAllTime to half as much
    /// again later, at a different point each time.
    #[test]
    fn declarations_refresh_every_10_to_15_s() {
        let mut lite = LiteMode {
            reason: FallbackReason::CONFIGURED,
            sequence: 0,
            talkers: HashMap::new(),
            listeners: HashMap::new(),
            next_refresh: Duration::ZERO,
            repeats: Vec::new(),
            leaving_talkers: HashMap::new(),
            leaving_listeners: HashMap::new(),
            refusals: HashMap::new(),
            leaving_refusals: HashMap::new(),
            listening: HashMap::new(),
            shared: HashMap::new(),
            random: 0xf0a7_31f4_0f14 | 1,
        };
        let since = Duration::from_secs(100);
        let intervals: Vec<Duration> = (0..50).map(|_| lite.refresh_after(since) - since).collect();
        for interval in &intervals {
            assert!(*interval >= LEAVE_ALL_TIME && *interval < LEAVE_ALL_TIME * 3 / 2);
        }
        assert!(intervals.windows(2).any(|pair| pair[0] != pair[1]));
    }

    /// A talker here escalating declares its multicast address first and
    /// moves its frames there JoinTime later; going back, its frames move
    /// first, and its declaration with them (profile 6).
    #[test]
    fn escalating_declares_before_the_frames_move() {
        let one = MacAddress([0xe8, 0xf6, 0x0a, 0xe0, 0x92, 0x20]);
        let two = MacAddress([0xe8, 0xf6, 0x0a, 0xe0, 0x97, 0x21]);
        let multicast = MacAddress([0x91, 0xe0, 0xf0, 0x00, 0x63, 0x26]);
        let mut talker = LiteTalker::default();
        let start = Duration::from_secs(10);
        assert_eq!(
            talker.step(start, false, &[one], multicast),
            (vec![one], false)
        );
        talker.copies = vec![one];
        assert_eq!(
            talker.step(start, true, &[one, two], multicast),
            (vec![one], true)
        );
        assert_eq!(
            talker.step(start + JOIN_TIME / 2, true, &[one, two], multicast),
            (vec![one], false)
        );
        assert_eq!(
            talker.step(start + JOIN_TIME, true, &[one, two], multicast),
            (vec![multicast], false)
        );
        talker.copies = vec![multicast];
        assert_eq!(
            talker.step(start + JOIN_TIME * 2, false, &[one], multicast),
            (vec![one], true)
        );
        assert!(!talker.escalated);
    }

    /// A repeat still to go is superseded by what goes for the same
    /// stream's declaration of the same kind, not by another's.
    #[test]
    fn a_new_declaration_supersedes_its_repeat() {
        let ready = lite::listener_message(7, ListenerState::Ready, avb_mrp::Event::New);
        let gone = lite::listener_message(7, ListenerState::Ready, avb_mrp::Event::Lv);
        let other = lite::listener_message(8, ListenerState::Ready, avb_mrp::Event::New);
        assert!(same_declaration(&ready, &gone));
        assert!(!same_declaration(&ready, &other));
    }

    /// A bridge turning a talker failed and back with Joins alone, its
    /// Talker Advertise never withdrawn, leaves the talker registered
    /// throughout: failed for a while, then advertised again.
    #[test]
    fn a_talker_turning_failed_and_back_stays_registered() {
        fn run(
            bridge: &mut avb_mrp::Participant,
            port: &mut Port,
            talkers: &mut HashMap<u64, TalkerDeclaration>,
            from: u64,
            to: u64,
        ) {
            for now in (from..=to).step_by(10).map(Duration::from_millis) {
                bridge.handle_timeout(now);
                port.msrp.handle_timeout(now);
                while let Some(pdu) = bridge.poll_transmit() {
                    port.msrp.handle_pdu(now, &pdu);
                }
                while let Some(pdu) = port.msrp.poll_transmit() {
                    bridge.handle_pdu(now, &pdu);
                }
                while let Some(registration) = port.msrp.poll_event() {
                    match registration {
                        Registration::Joined {
                            attribute_type,
                            value,
                            ..
                        } if is_talker(attribute_type) => {
                            let declaration =
                                msrp::decode_talker(attribute_type, &value, avb_mrp::Event::JoinIn)
                                    .unwrap();
                            talkers.insert(declaration.stream_id, declaration);
                        }
                        Registration::Left {
                            attribute_type,
                            value,
                        } if is_talker(attribute_type) => {
                            talker_left(talkers, attribute_type, stream_of(&value));
                        }
                        _ => {}
                    }
                }
            }
        }
        let advertised = TalkerDeclaration {
            stream_id: 0x0001_f201_62e5_0000,
            destination: MacAddress([0x91, 0xe0, 0xf0, 0x00, 0xfe, 0x01]),
            vlan_id: VLAN,
            max_frame_size: 224,
            max_interval_frames: 1,
            priority: 3,
            rank: true,
            accumulated_latency: 0,
            failure: None,
            event: avb_mrp::Event::New,
        };
        let failure = TalkerFailure {
            bridge_id: 0x8000_0001_f2ff_fe01,
            code: 8,
        };
        let failed = TalkerDeclaration {
            failure: Some(failure),
            ..advertised
        };
        let stream_id = advertised.stream_id;
        let mut bridge = avb_mrp::Participant::new(msrp::FORMAT, Duration::ZERO, 2);
        let mut port = Port::new(1);
        let mut talkers = HashMap::new();
        bridge.declare(
            Duration::ZERO,
            msrp::attribute::TALKER_ADVERTISE,
            msrp::talker_value(&advertised),
            None,
        );
        run(&mut bridge, &mut port, &mut talkers, 0, 500);
        assert_eq!(
            talkers.get(&stream_id).map(|talker| talker.failure),
            Some(None)
        );
        bridge.declare(
            Duration::from_millis(500),
            msrp::attribute::TALKER_FAILED,
            msrp::talker_value(&failed),
            None,
        );
        run(&mut bridge, &mut port, &mut talkers, 500, 1000);
        assert_eq!(
            talkers.get(&stream_id).map(|talker| talker.failure),
            Some(Some(failure))
        );
        bridge.withdraw(
            Duration::from_millis(1000),
            msrp::attribute::TALKER_FAILED,
            &stream_id.to_be_bytes(),
        );
        run(&mut bridge, &mut port, &mut talkers, 1000, 3000);
        assert_eq!(
            talkers.get(&stream_id).map(|talker| talker.failure),
            Some(None)
        );
    }

    #[test]
    fn ids_stay_apart_from_the_apps() {
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        assert_eq!(entity_id(mac, 0), EntityId(0xf0a7_31ff_00f4_0f14));
        assert_eq!(output_stream(mac, 2, 0), StreamId(0xf0a7_31f4_0f14_0200));
    }

    /// An output that grew goes on in another generation of its stream
    /// ID, keeping its entity's instance and its own index, the first
    /// generation the ID it always had.
    #[test]
    fn a_grown_stream_takes_another_generation() {
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let first = output_stream(mac, 2, 0);
        assert_eq!(stream_generation(first, 0), first);
        assert_eq!(stream_generation(first, 1), StreamId(0xf0a7_31f4_0f14_0240));
        let last = output_stream(mac, 2, 63);
        assert_eq!(stream_generation(last, 3), StreamId(0xf0a7_31f4_0f14_02ff));
        assert_eq!(stream_generation(stream_generation(last, 3), 0), last);
        // Four generations, round again.
        assert_eq!(stream_generation(first, 4), first);
    }

    #[test]
    fn stream_numbers_stay_with_their_outputs() {
        assert_eq!(stream_numbers(&[None, None, None]), [0, 1, 2]);
        // The first output is gone, and one was added: the others stay.
        assert_eq!(stream_numbers(&[Some(1), Some(0x42), None]), [1, 0x42, 0]);
        // Two of one place, whatever their generations: the second takes another.
        assert_eq!(stream_numbers(&[Some(0), Some(0x40)]), [0, 1]);
        assert_eq!(stream_numbers(&[None, Some(0)]), [1, 0]);
        let all = stream_numbers(&[None; MOST_STREAMS]);
        assert!(all.iter().copied().eq(0..MOST_STREAMS as u8));
    }

    /// An output keeps its stream ID over a restart, moved to another generation or with an earlier output gone, and none takes on another's.
    #[test]
    fn an_output_keeps_its_stream_id_over_a_restart() {
        let named = |name: &str| StreamConfig {
            name: name.into(),
            ..stream(Direction::Out, 2)
        };
        let ids = |endpoint: &Endpoint| -> Vec<u64> {
            (0..endpoint.outputs.len() as u16)
                .filter_map(|at| endpoint.entity.output_stream(at))
                .map(|(stream, _)| stream.0)
                .collect()
        };
        let mut before = endpoint(vec![named("A"), named("B")]);
        let (moved, _) = before.entity.output_stream(1).expect("an output");
        before
            .entity
            .set_output_stream_id(1, stream_generation(moved, 2));
        let kept = before.numbered_streams();
        let again = endpoint(kept.clone());
        assert_eq!(ids(&again), ids(&before));
        assert_eq!(again.outputs[1].generation, 2);
        // Without A, B is first and still itself, so A's talker isn't carried on as B's.
        let alone = endpoint(vec![kept[1].clone()]);
        assert_eq!(ids(&alone), ids(&before)[1..]);
        assert!(!alone.runs_as(&before, false, 0));
        assert!(again.runs_as(&before, false, 0) && again.runs_as(&before, false, 1));
    }

    fn endpoint(streams: Vec<StreamConfig>) -> Endpoint {
        let config = EndpointConfig {
            streams,
            ..EndpointConfig::new("Studio", Some(4))
        };
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        Endpoint::new(config, 4, mac, "enp2s0", ClockIdentity(1), (0, 0))
    }

    /// A call output starts muted; unmuting and muting it change its
    /// stream and the configuration it keeps in place, and nothing else;
    /// the status says so.
    #[test]
    fn a_call_output_is_muted_in_place() {
        let streams = vec![
            stream(Direction::Out, 2),
            StreamConfig::call_stream(Direction::Out),
            StreamConfig::call_stream(Direction::In),
        ];
        let mut endpoint = endpoint(streams.clone());
        let muted = |endpoint: &Endpoint| -> Vec<bool> {
            endpoint.streams[..3]
                .iter()
                .map(|stream| stream.muted)
                .collect()
        };
        assert_eq!(muted(&endpoint), [false, true, false]);
        let mut wanted = streams;
        wanted[1].muted = false;
        endpoint.set_muted(&wanted, None);
        assert_eq!(muted(&endpoint), [false, false, false]);
        assert!(!endpoint.config.streams[1].muted);
        wanted[1].muted = true;
        // An input's muted means nothing.
        wanted[2].muted = true;
        endpoint.set_muted(&wanted, None);
        assert_eq!(muted(&endpoint), [false, true, false]);
        assert!(endpoint.config.streams[1].muted);
        let statuses = stream_statuses(&endpoint, None, 0);
        let said: Vec<(bool, bool)> = statuses[..3]
            .iter()
            .map(|status| (status.call, status.muted))
            .collect();
        assert_eq!(said, [(false, false), (true, true), (true, false)]);
    }

    /// Only looks since the call output was unmuted count: two misses in
    /// a row mute it, or the first where no answer since the start said
    /// the app's name had an owner. A miss is a new answer saying it has
    /// none, or one the bus couldn't give, or none where a check is
    /// overdue; a new answer saying it has one starts the count again.
    #[test]
    fn a_call_app_has_gone_after_answers_say_so() {
        use crate::wake::AppOpen::{Closed, Open, Unknown};
        use AppGone::{NoAnswer, NoOwner};
        // Never seen owned: the first miss mutes, but not an answer from
        // before the output was unmuted.
        let mut gone = CallAppGone::default();
        assert_eq!(gone.look(false, Closed, 1, false), None);
        assert_eq!(gone.look(true, Closed, 1, true), None, "begins watching");
        assert_eq!(gone.look(true, Closed, 1, false), None, "nothing new");
        assert_eq!(gone.look(true, Closed, 2, false), Some(NoOwner));
        let mut gone = CallAppGone::default();
        assert_eq!(gone.look(true, Unknown, 0, false), None);
        assert_eq!(gone.look(true, Unknown, 1, false), Some(NoAnswer));
        let mut gone = CallAppGone::default();
        assert_eq!(gone.look(true, Unknown, 0, false), None);
        assert_eq!(gone.look(true, Unknown, 0, true), Some(NoAnswer), "overdue");
        // Owned once: two misses in a row, of either kind.
        let mut gone = CallAppGone::default();
        assert_eq!(gone.look(false, Open, 4, false), None);
        assert_eq!(gone.look(true, Open, 4, false), None);
        assert_eq!(gone.look(true, Closed, 5, false), None);
        assert_eq!(gone.look(true, Open, 6, false), None, "back: counts again");
        assert_eq!(gone.look(true, Open, 6, true), None, "overdue once");
        assert_eq!(gone.look(true, Open, 7, false), None, "answered late");
        assert_eq!(gone.look(true, Closed, 8, false), None);
        assert_eq!(gone.look(true, Closed, 8, false), None, "nothing new");
        assert_eq!(gone.look(true, Closed, 8, true), Some(NoAnswer));
        // Muted, it stops watching; unmuted again, it starts afresh.
        assert_eq!(gone.look(false, Closed, 8, true), None);
        assert_eq!(gone.look(true, Closed, 8, true), None);
        assert_eq!(gone.look(true, Unknown, 9, false), None);
        assert_eq!(gone.look(true, Closed, 10, false), Some(NoOwner));
    }

    /// Probe answers say the call app previews only where its `call` says so.
    #[test]
    fn previews_go_to_the_entity_as_the_file_says() {
        let mut desk = endpoint(vec![StreamConfig::call_stream(Direction::In)]);
        let mut call = crate::config::CallConfig {
            name: "Desk".into(),
            wake: "dbus:run.foon".into(),
            previews: false,
            unknown: crate::config::Unknown::default(),
        };
        desk.config.call = Some(call.clone());
        assert!(call_settings(&desk.config).is_some_and(|settings| !settings.previews));
        call.previews = true;
        desk.config.call = Some(call);
        assert!(call_settings(&desk.config).is_some_and(|settings| settings.previews));
    }

    /// The call output mutes at once as the bus says the call app's name lost its owner, and for no other name.
    #[test]
    fn a_call_output_mutes_as_its_app_name_loses_its_owner() {
        let mut unmuted = StreamConfig::call_stream(Direction::Out);
        unmuted.muted = false;
        let streams = vec![unmuted, StreamConfig::call_stream(Direction::In)];
        let mut desk = endpoint(streams);
        let gone = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(
            desk.call_app_lost(&gone(&["run.foon"])),
            None,
            "takes no calls"
        );
        desk.config.call = Some(crate::config::CallConfig {
            name: "Desk".into(),
            wake: "dbus:run.foon".into(),
            previews: false,
            unknown: crate::config::Unknown::default(),
        });
        assert_eq!(
            desk.call_app_lost(&gone(&["run.plaa", "org.example"])),
            None
        );
        let because = desk
            .call_app_lost(&gone(&["run.plaa", "run.foon"]))
            .expect("lost");
        assert_eq!(because, "dbus:run.foon lost its owner");
        desk.mute_call(&because);
        assert!(desk.streams[0].muted);
        assert_eq!(
            desk.call_app_lost(&gone(&["run.foon"])),
            None,
            "muted already"
        );
        desk.config.call.as_mut().unwrap().wake = "unit:foon.service".into();
        assert_eq!(desk.call_bus(), None, "a unit has no bus name");
    }

    /// An entity whose call app leaves the bus mid-call has its call
    /// output muted, saying why, its other outputs as they were, and so
    /// where the bus leaves a check unanswered past the next look;
    /// nothing is watched while it is muted, or where calls wake no D-Bus
    /// app.
    #[test]
    fn a_call_output_is_muted_as_its_app_leaves_the_bus() {
        use crate::wake::AppOpen::{Closed, Open};
        let mut unmuted = StreamConfig::call_stream(Direction::Out);
        unmuted.muted = false;
        let streams = vec![
            stream(Direction::Out, 2),
            unmuted,
            StreamConfig::call_stream(Direction::In),
        ];
        let now = std::time::Instant::now();
        let mut desk = endpoint(streams.clone());
        assert_eq!(desk.call_watch(), None, "takes no calls");
        desk.config.call = Some(crate::config::CallConfig {
            name: "Desk".into(),
            wake: "dbus:run.plaa".into(),
            previews: false,
            unknown: crate::config::Unknown::default(),
        });
        assert_eq!(desk.call_watch().as_deref(), Some("run.plaa"));
        desk.call_app.answered(Open);
        assert_eq!(desk.call_app_gone(now), None, "begins watching");
        desk.call_app.answered(Open);
        assert_eq!(desk.call_app_gone(now), None);
        desk.call_app.answered(Closed);
        assert_eq!(desk.call_app_gone(now), None, "once");
        desk.call_app.answered(Closed);
        let because = desk.call_app_gone(now).expect("gone");
        assert_eq!(because, "dbus:run.plaa has no owner");
        desk.mute_call(&because);
        let muted: Vec<bool> = desk.streams[..3]
            .iter()
            .map(|stream| stream.muted)
            .collect();
        assert_eq!(muted, [false, true, false]);
        assert!(desk.config.streams[1].muted);
        assert_eq!(desk.call_watch(), None, "muted");
        assert_eq!(desk.call_app_gone(now), None);
        // Unmuted again, with the bus hanging on a check.
        desk.set_muted(&streams, None);
        assert!(!desk.streams[1].muted);
        assert_eq!(desk.call_app_gone(now), None, "watches again");
        desk.call_app.ask();
        desk.call_checked = Some(now);
        let later = |seconds| now + std::time::Duration::from_secs(seconds);
        assert_eq!(desk.call_app_gone(later(1)), None, "not yet overdue");
        assert_eq!(desk.call_app_gone(later(2)), None, "overdue once");
        assert_eq!(
            desk.call_app_gone(later(4)).as_deref(),
            Some("the session bus didn't answer whether dbus:run.plaa has an owner")
        );
        // A wake by unit can't be watched.
        let mut endpoint = endpoint(streams);
        endpoint.config.call = Some(crate::config::CallConfig {
            name: "Desk".into(),
            wake: "unit:plaa.service".into(),
            previews: false,
            unknown: crate::config::Unknown::default(),
        });
        assert_eq!(endpoint.call_watch(), None);
    }

    /// A call never wakes the app that shows video, but a stale Call binding doesn't stop it.
    #[test]
    fn a_call_wakes_no_video_app() {
        let mut video = StreamConfig::video_input("Video");
        video.wake = Some("dbus:run.plaa".into());
        let mut call = StreamConfig::call_stream(Direction::In);
        call.wake = Some("dbus:run.plaa".into());
        let mut sent = StreamConfig::video_output("Video", &[avb_stream::cvf::h264_format()]);
        sent.wake = Some("dbus:run.plaa".into());
        let streams = vec![
            stream(Direction::In, 2),
            video,
            StreamConfig::call_stream(Direction::Out),
            call,
            sent,
        ];
        let mut desk = endpoint(streams);
        let skipped = |desk: &Endpoint| -> Vec<Option<&'static str>> {
            (0..3).map(|index| desk.wake_skipped(index)).collect()
        };
        let sent_at = (0..desk.out_streams.len())
            .map(|at| u16::try_from(at).unwrap())
            .find(|index| desk.out_config(*index).video)
            .expect("the video output");
        // The video input comes after the call input.
        let names: Vec<&str> = (0..3)
            .map(|index| desk.in_config(index).name.as_str())
            .collect();
        assert_eq!(names, ["", "Call", "Video"]);
        let calls = Some("call streams wake nothing");
        assert_eq!(skipped(&desk), [None, calls, None]);
        let waits =
            |desk: &Endpoint| -> Vec<bool> { (0..3).map(|index| desk.wake_waits(index)).collect() };
        assert_eq!(waits(&desk), [false, false, false], "takes no calls");
        desk.config.call = Some(crate::config::CallConfig {
            name: "Desktop".into(),
            wake: "dbus:run.plaa".into(),
            previews: false,
            unknown: crate::config::Unknown::default(),
        });
        assert_eq!(
            waits(&desk),
            [false, false, true],
            "video waits for a call to bind Call"
        );
        assert!(desk.output_wake_waits(sent_at), "so does the video output");
        assert_eq!(desk.output_wake_skipped(sent_at), None);
        desk.entity.restore_binding(
            Instant::from_nanos(0),
            1,
            InputBinding {
                talker: EntityId(0xa010_a3ff_70a8_1140),
                talker_unique_id: 1,
                controller: EntityId(0),
                flags: AcmpFlags::empty(),
            },
        );
        assert_eq!(skipped(&desk), [None, calls, None], "bound, not listening");
        desk.inputs[1].listening_to = Some(atdecc::entity::ProbedStream {
            stream_id: StreamId(0xa010_a3ff_70a8_1140),
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb6]),
            vlan_id: 0,
        });
        let in_a_call = Some("a call is listening on Call");
        assert_eq!(skipped(&desk), [None, calls, in_a_call]);
        assert_eq!(desk.output_wake_skipped(sent_at), in_a_call);
    }

    /// A call input's least delay changes its stream and the configuration
    /// it keeps in place; an output's means nothing.
    #[test]
    fn a_call_input_takes_its_least_delay_in_place() {
        let streams = vec![
            StreamConfig::call_stream(Direction::Out),
            StreamConfig::call_stream(Direction::In),
        ];
        let mut endpoint = endpoint(streams.clone());
        let mut wanted = streams;
        wanted[0].least_delay = Some(10_000_000);
        wanted[1].least_delay = Some(38_000_000);
        endpoint.set_least_delays(&wanted);
        let delays: Vec<Option<u64>> = endpoint.streams[..2]
            .iter()
            .map(|stream| stream.least_delay)
            .collect();
        assert_eq!(delays, [None, Some(38_000_000)]);
        assert_eq!(endpoint.config.streams[1].least_delay, Some(38_000_000));
        // Not listening, it says no playout yet.
        let statuses = stream_statuses(&endpoint, None, 0);
        assert_eq!(statuses[1].playout_ns, None);
        wanted[1].least_delay = None;
        endpoint.set_least_delays(&wanted);
        assert_eq!(endpoint.streams[1].least_delay, None);
    }

    fn stream(direction: Direction, channels: u16) -> StreamConfig {
        StreamConfig {
            channels,
            ..StreamConfig::new(direction)
        }
    }

    /// A device has its streams in the order listed, each with its own
    /// channels: streams named by number where they have no name, an
    /// output's stream ID from its index among the outputs, and a model of
    /// its own for its streams.
    #[test]
    fn a_device_has_streams_of_its_own() {
        let device = endpoint(vec![
            stream(Direction::Out, 8),
            stream(Direction::In, 2),
            StreamConfig {
                name: "Mix".into(),
                ..stream(Direction::Out, 2)
            },
        ]);
        let model = device.entity.model();
        assert_eq!(model.model_name, "avb-endpointd entity");
        let names: Vec<&str> = model
            .outputs
            .iter()
            .chain(&model.inputs)
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(names, ["Out 1", "Mix", "In 1"]);
        let channels: Vec<u16> = model.outputs.iter().map(|stream| stream.channels).collect();
        assert_eq!(channels, [8, 2]);
        assert_eq!((device.outputs.len(), device.inputs.len()), (2, 1));
        assert_eq!(device.out_config(1).name, "Mix");
        assert_eq!(
            device.entity.output_stream(1).map(|(stream, _)| stream),
            Some(StreamId(0xf0a7_31f4_0f14_0401))
        );
        assert_eq!(device.stream_name(false, 1), "Studio Mix");
        // Its model is its streams': other channels, another model; the
        // same streams, the same.
        let id = model.entity_model_id;
        assert_eq!(id.0 >> 24, DEVICE_MODELS >> 24);
        let other = endpoint(vec![stream(Direction::Out, 8), stream(Direction::In, 8)]);
        assert_ne!(other.entity.model().entity_model_id, id);
        let again = endpoint(vec![
            stream(Direction::Out, 8),
            stream(Direction::In, 2),
            stream(Direction::Out, 2),
        ]);
        assert_eq!(again.entity.model().entity_model_id, id);
    }

    /// A device's media clock streams are CRF, named apart from its audio
    /// streams, without channels or a virtual device, and leave the
    /// rates to the audio.
    #[test]
    fn media_clock_streams_carry_crf_alone() {
        let device = endpoint(vec![
            StreamConfig::clock(Direction::Out),
            stream(Direction::Out, 2),
            StreamConfig::clock(Direction::In),
        ]);
        let model = device.entity.model();
        let names: Vec<&str> = model
            .outputs
            .iter()
            .chain(&model.inputs)
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(names, ["Media Clock Out 1", "Out 1", "Media Clock In 1"]);
        assert_eq!(model.outputs[0].current_format, MEDIA_CLOCK);
        assert_eq!(model.outputs[0].formats, [MEDIA_CLOCK]);
        assert_eq!(model.outputs[0].channels, 0);
        assert_eq!(model.inputs[0].current_format, MEDIA_CLOCK);
        assert_eq!(model.sampling_rates, [48_000, 96_000, 192_000]);
        assert!(!device.out_config(0).is_virtual());
        assert!(device.out_config(1).is_virtual());
        // Its talker takes no more than its frames' share.
        let media = avb_stream::media::Media::of(MEDIA_CLOCK).unwrap();
        assert_eq!(media.pdu_length(), 28);
        // Media clocks alone run at the rate they count.
        let clocks = endpoint(vec![StreamConfig::clock(Direction::Out)]);
        assert_eq!(clocks.entity.model().sampling_rates, [48_000]);
    }

    /// An entity's inputs are its clock sources after the internal clock,
    /// media clock and audio alike; the one kept as its source is the
    /// source it starts on, and its talkers follow that input's clock.
    #[test]
    fn its_inputs_are_clock_sources() {
        let device = endpoint(vec![
            stream(Direction::In, 2),
            StreamConfig::clock(Direction::In),
            stream(Direction::Out, 2),
            StreamConfig {
                clock_source: true,
                ..StreamConfig::clock(Direction::In)
            },
        ]);
        let model = device.entity.model();
        assert_eq!(model.clock_source_inputs, [0, 1, 2]);
        assert_eq!(model.clock_source, 3, "the second media clock input");
        assert_eq!(model.clock_source_input(3), Some(2));
        assert_eq!(model.clock_source_input(0), None);
        assert_eq!(device.clock_source_name(), "Studio Media Clock In 2");
        assert_eq!(device.followed(), Some(device.inputs[2].recovered.clone()));
        // An audio input, kept as the source.
        let audio = endpoint(vec![
            stream(Direction::Out, 2),
            StreamConfig {
                clock_source: true,
                ..stream(Direction::In, 2)
            },
        ]);
        assert_eq!(audio.entity.model().clock_source, 1);
        assert_eq!(audio.clock_source_name(), "Studio In 1");
        assert_eq!(audio.followed(), Some(audio.inputs[0].recovered.clone()));
        // Without one kept, the internal clock, which nothing follows.
        let plain = endpoint(vec![
            StreamConfig::clock(Direction::In),
            stream(Direction::Out, 2),
        ]);
        assert_eq!(plain.entity.model().clock_source, 0);
        assert_eq!(plain.followed(), None);
        assert_eq!(plain.clock_source_name(), "the internal clock");
    }
    /// With cameras on, the default entity keeps its camera listeners last,
    /// video after the rest: its other inputs keep their places.
    #[test]
    fn camera_listeners_come_last() {
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        config.add_video_input();
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let pools = Pools {
            talkers: 4,
            listeners: 2,
            cameras: 2,
        };
        let device = Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), pools);
        let names: Vec<&str> = device
            .entity
            .model()
            .inputs
            .iter()
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Listen", "Source 1", "Source 2", "Video", "Camera 1", "Camera 2"
            ]
        );
        assert_eq!(device.pool_input(1), Some(2));
        assert_eq!(device.camera_input(0), Some(4));
        assert_eq!(device.camera_input(2), None);
        assert_eq!(device.entity.model().inputs[4].formats, video::formats());
    }

    /// A video input added to the default entity comes after its pools,
    /// so no input bound by index moves: it offers compressed video, has
    /// no audio, no device and no port, is no clock source, and leaves
    /// the audio unit's rate to the audio streams.
    #[test]
    fn a_video_input_comes_after_the_pools() {
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(config.add_video_input());
        assert!(!config.add_video_input(), "one is enough");
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let device = Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), (4, 2));
        let model = device.entity.model();
        let names: Vec<&str> = model
            .inputs
            .iter()
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(names, ["Listen", "Source 1", "Source 2", "Video"]);
        let video = &model.inputs[3];
        assert_eq!(video.formats, video::formats());
        assert_eq!(video.current_format, video::formats()[0]);
        assert_eq!(video.channels, 0);
        assert!(device.in_config(3).video && !device.in_config(3).is_virtual());
        assert_eq!(model.clock_source_inputs, [0, 1, 2]);
        assert_eq!(model.current_sampling_rate, 48_000);

        // A format a controller chose is kept, where the input offers it.
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        let mjpeg = video::formats()[4];
        config.streams.push(StreamConfig {
            format: Some(format!("{:#018x}", mjpeg.0)),
            ..StreamConfig::video_input("Camera")
        });
        let device = Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), (0, 0));
        assert_eq!(device.entity.model().inputs[1].current_format, mjpeg);
    }

    /// A video output comes after the pools too, offering the formats its
    /// app sends that a listener here reads, in class B: the whole of an
    /// Ethernet frame each interval, about 49 Mbit/s, presented 50 ms on.
    #[test]
    fn a_video_output_offers_what_its_app_sends() {
        let mjpeg = avb_stream::cvf::mjpeg_format(0, 1280, 720);
        let h264 = avb_stream::cvf::h264_format();
        let audio = StreamFormat(0x0205_0220_0080_6000);
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        config.set_wake(Some("dbus:run.plaa"));
        assert!(config.set_video_output(Some(&[mjpeg, audio, h264])));
        assert!(
            !config.set_video_output(Some(&[mjpeg, audio, h264])),
            "as it was"
        );
        let output = config.streams.last().unwrap();
        assert_eq!(
            output.wake.as_deref(),
            Some("dbus:run.plaa"),
            "its inputs' app"
        );
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let mut device = Endpoint::new(
            config.clone(),
            0x70,
            mac,
            "enp2s0",
            ClockIdentity(1),
            (2, 0),
        );
        let model = device.entity.model();
        let names: Vec<&str> = model
            .outputs
            .iter()
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["Playback", "Destination 1", "Destination 2", "Video"]
        );
        let video = &model.outputs[3];
        assert_eq!(video.formats, [mjpeg, h264], "the audio format left out");
        assert_eq!(video.current_format, mjpeg);
        assert_eq!(video.channels, 0);
        assert!(device.out_config(3).is_video_output());
        assert_eq!(model.current_sampling_rate, 48_000);

        device.begin(Instant::from_millis(0));
        assert_eq!(
            device.entity.max_transit_time(3),
            Some(video::OUTPUT_TRANSIT)
        );
        let status = talker_status(&device, 3, 0).unwrap();
        assert_eq!(
            status.stream_id,
            format!("0x{:016x}", output_stream(mac, 0x70, 3).0)
        );
        assert_eq!(status.destination, "", "no address yet");
        assert_eq!(
            (status.vlan, status.pcp, status.class.as_str()),
            (VLAN, 2, "B")
        );
        // As the network has class B, once it says so.
        let class_b = Domain {
            priority: 4,
            vlan_id: 5,
            ..Domain::CLASS_B
        };
        device.entity.set_sr_classes([Domain::CLASS_A, class_b]);
        let there = talker_status(&device, 3, 0).unwrap();
        assert_eq!((there.vlan, there.pcp, there.class.as_str()), (5, 4, "B"));
        assert_eq!((status.max_frame_size, status.interval_frames), (1500, 1));
        assert_eq!(status.transit_ns, 50_000_000);
        assert_eq!(status.format, "0x030200800000a05a");
        assert_eq!((status.ready, status.failed), (0, false));
        assert!(talker_status(&device, 0, 0).is_some(), "any output has one");
        let statuses = stream_statuses(&device, None, 0);
        let row = statuses.iter().find(|row| row.name == "Video").unwrap();
        assert!(row.talker.is_some() && row.video && row.audio == "none");
        assert!(statuses.iter().filter(|row| row.talker.is_some()).count() == 1);
        // Its reservation: 1500 octets and the frame's overhead, 4000 times
        // a second.
        let reservation = Reservation {
            max_frame_size: video::OUTPUT_FRAME_SIZE,
            max_interval_frames: 1,
            class_b: true,
            priority: CLASS_B_PRIORITY,
            vlan_id: VLAN,
        };
        assert_eq!(reservation.bandwidth() * 8, 49_376_000);

        // Other formats: the one chosen goes where it isn't offered.
        config.streams.last_mut().unwrap().format = Some(format!("{:#018x}", mjpeg.0));
        assert!(config.set_video_output(Some(&[h264])));
        assert_eq!(config.streams.last().unwrap().format, None);
        assert_eq!(config.streams.last().unwrap().video_interval_frames(), 1);
        config.streams.last_mut().unwrap().interval_frames = Some(9);
        assert_eq!(config.streams.last().unwrap().video_interval_frames(), 4);
        assert!(config.set_video_output(None));
        assert!(!config.streams.iter().any(StreamConfig::is_video_output));
    }

    /// Apps watching the network hear of each entity new, changed or gone since they were last told, and of nothing else.
    #[test]
    fn watchers_hear_what_changed() {
        let entity = |id: u64, name: &str| NetEntity {
            entity_id: id,
            model_id: 1,
            name: name.into(),
            vendor_name: String::new(),
            model_name: String::new(),
            mac: [0; 6],
            here: false,
            inputs: Vec::new(),
            outputs: Vec::new(),
        };
        let list = |entities: &[NetEntity]| -> BTreeMap<u64, NetEntity> {
            entities
                .iter()
                .map(|entity| (entity.entity_id, entity.clone()))
                .collect()
        };
        let told = list(&[entity(1, "amp"), entity(2, "mic"), entity(3, "desk")]);
        let read = list(&[entity(1, "amp"), entity(2, "kitchen mic"), entity(4, "new")]);
        assert_eq!(
            net_events(&told, &read),
            [
                AppAnswer::Changed(entity(2, "kitchen mic")),
                AppAnswer::Arrived(entity(4, "new")),
                AppAnswer::Departed { entity_id: 3 },
            ]
        );
        assert!(net_events(&read, &read).is_empty());
    }

    /// An app's video output states the lag its file gives as its pictures' path latency, in place, and before it gives one a picture's time and the coding guess, never 0; its raw video at least the delay avb-media sends it at (BV-41, BV-52).
    #[test]
    fn an_apps_video_output_states_its_lag_in_place() {
        use atdecc::entity::VideoClusterFormat;
        let raw = crate::raw::format((320, 240));
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        let formats = [avb_stream::cvf::h264_format(), raw];
        assert!(config.set_video_output(Some(&formats)));
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let make = |config: &EndpointConfig| {
            Endpoint::new(
                config.clone(),
                0x70,
                mac,
                "enp2s0",
                ClockIdentity(1),
                (0, 0),
            )
        };
        let latencies = |device: &Endpoint| -> Vec<(VideoClusterFormat, u32)> {
            let at = (0..device.out_streams.len() as u16)
                .find(|&at| device.out_config(at).is_video_output())
                .expect("a video output");
            let clusters = device.entity.video_clusters(false, at);
            clusters
                .iter()
                .map(|cluster| (cluster.format, cluster.path_latency))
                .collect()
        };
        let mut device = make(&config);
        assert_eq!(
            latencies(&device),
            [
                (VideoClusterFormat::H264, 73_333_333),
                (VideoClusterFormat::RVF, 40_000_000)
            ]
        );
        assert!(config.set_video_lag(Some(Duration::from_millis(55))));
        device.set_camera_settings(&config.stream_configs());
        assert_eq!(
            latencies(&device),
            [
                (VideoClusterFormat::H264, 55_000_000),
                (VideoClusterFormat::RVF, 55_000_000)
            ]
        );
        assert!(config.set_video_lag(Some(Duration::from_millis(12))));
        device.set_camera_settings(&config.stream_configs());
        assert_eq!(
            latencies(&device),
            [
                (VideoClusterFormat::H264, 12_000_000),
                (VideoClusterFormat::RVF, 40_000_000)
            ]
        );
        assert_eq!(
            latencies(&make(&config)),
            latencies(&device),
            "as a new start states it"
        );
        assert!(config.set_video_lag(None));
        device.set_camera_settings(&config.stream_configs());
        assert_eq!(
            latencies(&device)[0],
            (VideoClusterFormat::H264, 73_333_333),
            "never 0"
        );
    }

    /// A coded video output declared with more than one frame each interval goes on at one once its listener's reservation fails with none receiving it, not while one does (BV-60).
    #[test]
    fn a_video_output_falls_back_to_one_frame_when_its_listener_fails() {
        let at = |frames: u16| {
            Some(Reservation {
                max_frame_size: video::OUTPUT_FRAME_SIZE,
                max_interval_frames: frames,
                class_b: true,
                priority: CLASS_B_PRIORITY,
                vlan_id: VLAN,
            })
        };
        assert!(falls_back(at(4), Some(ListenerState::AskingFailed)));
        assert!(!falls_back(at(4), Some(ListenerState::ReadyFailed)));
        assert!(!falls_back(at(4), Some(ListenerState::Ready)));
        assert!(!falls_back(at(4), None));
        assert!(!falls_back(at(1), Some(ListenerState::AskingFailed)));
        assert!(!falls_back(None, Some(ListenerState::AskingFailed)));
        // It then reserves one, whatever its file asks.
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(config.set_video_output(Some(&[avb_stream::cvf::h264_format()])));
        config.streams.last_mut().unwrap().interval_frames = Some(4);
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let mut device = Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), (0, 0));
        let video = device.out_streams.len() as u16 - 1;
        assert_eq!(device.video_reservation(video, 1000).1, 4);
        device.outputs[usize::from(video)].one_frame = true;
        assert_eq!(
            device.video_reservation(video, 1000),
            (video::OUTPUT_FRAME_SIZE, 1)
        );
    }

    /// Cameras with other picture sizes or rates make other models, so a controller keeping models by ID reads each one's (AVB Core §5.1).
    #[test]
    fn a_cameras_modes_are_part_of_the_model_id() {
        use atdecc::entity::{VideoCluster, VideoClusterFormat};
        let identity = crate::model::Identity {
            vendor_name: "Scramble Tools".into(),
            model_name: "triib entity".into(),
            firmware_version: String::new(),
            logo: None,
            vendor_logo: None,
        };
        let camera = |sizes: Vec<(u16, u16)>, rate: u32| {
            vec![VideoCluster::new(
                VideoClusterFormat::MJPEG,
                sizes,
                vec![rate],
                0,
            )]
        };
        let id = |clusters: &[VideoCluster]| model_id(&identity, &[], &[], &[clusters]);
        let hd = camera(vec![(1280, 720)], 30);
        assert_eq!(id(&hd), id(&camera(vec![(1280, 720)], 30)));
        assert_ne!(id(&hd), id(&camera(vec![(1280, 720), (1920, 1080)], 30)));
        assert_ne!(id(&hd), id(&camera(vec![(1280, 720)], 25)));
        // What it states as path latency changes as it runs, not the model.
        let mut later = hd.clone();
        later[0].path_latency = 50_000_000;
        assert_eq!(id(&hd), id(&later));
    }

    /// An entity a controller locks, held back from a change to its streams, still takes the file's mutes for the streams it has at the same places, and no stream takes another's (AVB Core §5.2).
    #[test]
    fn a_locked_entity_takes_mutes_only_for_the_streams_it_has() {
        let mut held = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(held.set_call(Some(("Desktop", "dbus:run.foon"))));
        let held = held.stream_configs();
        let call_out = held
            .iter()
            .position(|stream| stream.call && stream.direction == Direction::Out)
            .unwrap();
        assert!(held[call_out].muted);
        // The file unmutes the Call output for a call.
        let mut wanted = held.clone();
        wanted[call_out].muted = false;
        assert!(!aligned(&held, &wanted)[call_out].muted);
        // Another stream comes before it, with the Call output muted again at its new place.
        let mut moved = held.clone();
        moved.insert(0, StreamConfig::new(Direction::Out));
        moved[call_out + 1].muted = true;
        moved[call_out].muted = false;
        let taken = aligned(&held, &moved);
        assert!(taken[call_out].muted, "not another stream's mute");
        assert_eq!(taken.len(), held.len());
    }

    /// The names controllers gave it come back from its file as it starts: its group's, a stream's label over the name its audio device keeps, and another descriptor's (AVB Core §5.1).
    #[test]
    fn names_controllers_gave_come_back_from_the_file() {
        use crate::config::DescriptorName;
        use atdecc::DescriptorType;
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        config.group = Some("Studio".into());
        config.streams[0].label = Some("Speakers".into());
        config.names =
            vec![DescriptorName::new(DescriptorType::CLOCK_DOMAIN, 0, "House clock").unwrap()];
        let text = toml::to_string(&config).expect("writes");
        let config: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(config.streams[0].name, "Playback");
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let device = Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), (0, 0));
        let model = device.entity.model();
        assert_eq!(model.group_name, "Studio");
        assert_eq!(model.outputs[0].name, "Speakers");
        assert_eq!(
            device.entity.descriptor_names().collect::<Vec<_>>(),
            [(DescriptorType::CLOCK_DOMAIN, 0, "House clock")]
        );
        assert_eq!(
            configured_name(&device.streams, device.out_streams[0]),
            "Playback"
        );
    }

    /// The names controllers gave the pool's streams, which the file doesn't list, come back too, on the same pool stream where the entity's own streams grew; an empty name stays empty (AVB Core §5.1).
    #[test]
    fn names_controllers_gave_pool_streams_come_back() {
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let pools = Pools {
            talkers: 2,
            listeners: 2,
            cameras: 1,
        };
        let make = |config: &EndpointConfig| {
            let config = config.clone();
            Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), pools)
        };
        let named = |device: &Endpoint| -> (Vec<String>, Vec<String>) {
            let names = |streams: &[StreamModel]| {
                let names = streams.iter().map(|stream| stream.name.clone());
                names.collect()
            };
            let model = device.entity.model();
            (names(&model.outputs), names(&model.inputs))
        };
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        let device = make(&config);
        let place = |name: &str| {
            let place = device.streams.iter().position(|stream| stream.name == name);
            PoolStream::at(&device.streams, place.unwrap()).unwrap()
        };
        config.names = vec![
            DescriptorName::for_pool(place("Destination 2"), "Lobby"),
            DescriptorName::for_pool(place("Source 1"), ""),
            DescriptorName::for_pool(place("Camera 1"), "Door"),
        ];
        assert_eq!(PoolStream::at(&device.streams, 0), None, "the file's own");
        config.streams[0].label = Some(String::new());
        let text = toml::to_string(&config).expect("writes");
        let mut config: EndpointConfig = toml::from_str(&text).expect("reads");
        assert_eq!(
            named(&make(&config)),
            (
                ["", "Destination 1", "Lobby"].map(String::from).to_vec(),
                ["Listen", "", "Source 2", "Door"]
                    .map(String::from)
                    .to_vec()
            )
        );
        config.streams.push(StreamConfig {
            name: "Extra".into(),
            ..StreamConfig::new(Direction::Out)
        });
        assert_eq!(
            named(&make(&config)).0,
            ["", "Extra", "Destination 1", "Lobby"]
        );
        // Their other state stays the model's: a name moves no model ID.
        config.names.clear();
        let unnamed = make(&config).entity.model().entity_model_id;
        config.names = vec![DescriptorName::for_pool(place("Source 1"), "Hall")];
        assert_eq!(make(&config).entity.model().entity_model_id, unnamed);
    }

    /// An entity going on with other streams tells controllers of no max transit time but the one its output has, a controller's from before included (AVB Core §5.3).
    #[test]
    fn a_rebuilt_entity_tells_the_transit_time_it_keeps() {
        use atdecc::aecp::AemCommandType;
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let make = |config: &EndpointConfig| {
            let config = config.clone();
            Endpoint::new(config, 0x70, mac, "enp2s0", ClockIdentity(1), (0, 0))
        };
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        config.streams[0].transit = Some(1_000_000);
        let now = Instant::from_nanos(0);
        let mut before = make(&config);
        before.begin(now);
        // A controller registers for notifications.
        let addressing = atdecc::aem::Addressing {
            target: before.entity.entity_id(),
            controller: EntityId(0x1234),
            sequence_id: 1,
        };
        let mut frame = [0u8; 128];
        let register = AemCommandType::REGISTER_UNSOLICITED_NOTIFICATION;
        let length = atdecc::aem::encode_command(addressing, register, &[], &mut frame)
            .expect("the command encodes");
        let controller = MacAddress([2, 0, 0, 0, 0, 1]);
        before
            .entity
            .handle_frame(now, controller, &frame[..length]);
        while before.entity.poll_transmit().is_some() {}

        config.streams.push(StreamConfig {
            name: "Extra".into(),
            ..StreamConfig::new(Direction::Out)
        });
        config.streams[0].transit = Some(1_500_000);
        let mut made = make(&config);
        made.go_on_as(now, &before.entity, &[0], &[0]);
        let mut told = Vec::new();
        while let Some((_, bytes)) = made.entity.poll_transmit() {
            if let Ok(pdu) = atdecc::aecp::AemPdu::decode(&bytes)
                && pdu.command_type == AemCommandType::SET_MAX_TRANSIT_TIME
            {
                told.push(u64::from_be_bytes(pdu.payload[4..12].try_into().unwrap()));
            }
        }
        assert_eq!(told, [1_500_000]);
        assert_eq!(made.entity.max_transit_time(0), Some(1_500_000));
        // The same again is no change.
        let mut again = make(&config);
        again.go_on_as(now, &made.entity, &[0], &[0]);
        while let Some((_, bytes)) = again.entity.poll_transmit() {
            let pdu = atdecc::aecp::AemPdu::decode(&bytes);
            assert!(pdu.is_ok_and(|pdu| pdu.command_type != AemCommandType::SET_MAX_TRANSIT_TIME));
        }
    }

    /// Beside video, the Call and Mic streams share unit 0 with it and every other audio stream sits on AUDIO_UNIT 1; with no video, all audio stays on unit 0 (BV-62).
    #[test]
    fn audio_beside_video_takes_the_unit_of_what_it_goes_with() {
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        type Units = Vec<(String, u16)>;
        let units = |config: &EndpointConfig| -> (Units, Units) {
            let device = Endpoint::new(
                config.clone(),
                0x70,
                mac,
                "enp2s0",
                ClockIdentity(1),
                (0, 0),
            );
            let units = |streams: &[StreamModel]| {
                streams
                    .iter()
                    .map(|stream| (stream.name.clone(), stream.unit))
                    .collect()
            };
            let model = device.entity.model();
            (units(&model.outputs), units(&model.inputs))
        };
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(config.set_call(Some(("Desktop", "dbus:run.foon"))));
        assert!(config.set_mic_sharing(Some("default")));
        let all_zero = |streams: &[(String, u16)]| streams.iter().all(|(_, unit)| *unit == 0);
        let (outputs, inputs) = units(&config);
        assert!(
            all_zero(&outputs) && all_zero(&inputs),
            "{outputs:?} {inputs:?}"
        );
        assert!(config.set_video_output(Some(&[avb_stream::cvf::h264_format()])));
        let (outputs, inputs) = units(&config);
        let unit_of = |streams: &[(String, u16)], name: &str| {
            streams
                .iter()
                .find(|(named, _)| named == name)
                .map(|(_, unit)| *unit)
        };
        assert_eq!(unit_of(&outputs, "Playback"), Some(1));
        assert_eq!(unit_of(&inputs, "Listen"), Some(1));
        assert_eq!(unit_of(&outputs, "Call"), Some(0));
        assert_eq!(unit_of(&inputs, "Call"), Some(0));
        assert_eq!(unit_of(&outputs, "Mic"), Some(0));
        let device = Endpoint::new(
            config.clone(),
            0x70,
            mac,
            "enp2s0",
            ClockIdentity(1),
            (0, 0),
        );
        assert_eq!(device.entity.model().audio_units(), 2);
    }

    /// The Mic output comes after every other output, so adding it moves none, and takes holds in place, muted while one is held.
    #[test]
    fn the_mic_output_comes_last_and_holds_in_place() {
        let camera = "/dev/v4l/by-id/usb-none-video-index0";
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(config.set_video_capture(Some(camera)));
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let make = |config: &EndpointConfig| {
            Endpoint::new(
                config.clone(),
                0x70,
                mac,
                "enp2s0",
                ClockIdentity(1),
                (0, 0),
            )
        };
        let names = |device: &Endpoint| -> Vec<String> {
            let outputs = &device.entity.model().outputs;
            outputs.iter().map(|stream| stream.name.clone()).collect()
        };
        let before = names(&make(&config));
        assert!(config.set_mic_sharing(Some("default")));
        assert!(config.set_mic_unmuted(None, true));
        let mut device = make(&config);
        let after = names(&device);
        assert_eq!(after[..before.len()], before[..], "no output moves");
        assert_eq!(after.last().map(String::as_str), Some("Mic"));
        let index = u16::try_from(after.len() - 1).unwrap();
        assert!(device.out_config(index).mic_sharing && !device.out_config(index).muted);
        assert!(config.set_mic_held_off("dbus:run.foon", true));
        let wanted = config.stream_configs();
        device.set_camera_settings(&wanted);
        device.set_muted(&wanted, None);
        let held = device.out_config(index);
        assert_eq!(held.held_off_by, ["dbus:run.foon"]);
        assert!(held.muted);
        assert!(!device.call_receiving(), "no call");
    }

    /// A video output sending a camera offers 1280x720 MJPEG in 4:2:0, then raw video at 240p, where the camera isn't there to say more, is off until a listener is ready, and takes holders and lag in place.
    #[test]
    fn a_camera_output_offers_720p_mjpeg_and_raw_240p() {
        let camera = "/dev/v4l/by-id/usb-none-video-index0";
        let mut config = EndpointConfig::default_entity("Desktop", crate::config::DEFAULT_INSTANCE);
        assert!(config.set_video_capture(Some(camera)));
        assert!(config.set_video_unmuted(Some("dbus:run.foon"), true));
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let mut device = Endpoint::new(
            config.clone(),
            0x70,
            mac,
            "enp2s0",
            ClockIdentity(1),
            (0, 0),
        );
        let mjpeg = avb_stream::cvf::mjpeg_format(1, 1280, 720);
        let at = device
            .entity
            .model()
            .outputs
            .iter()
            .position(|stream| stream.name == "Video")
            .expect("a video output");
        let video = &device.entity.model().outputs[at];
        let raw = crate::raw::format(crate::raw::SIZE);
        assert_eq!(
            (video.formats.as_slice(), video.current_format),
            ([mjpeg, raw].as_slice(), mjpeg)
        );
        // Raw video reserves its lines as they're packed, two in each class B interval.
        assert_eq!(crate::raw::reservation(raw), Some((672, 2)));
        let index = u16::try_from(at).unwrap();
        let stream = device.out_config(index).clone();
        assert!(!stream.muted);
        let status = capture_status(&stream, &device.outputs[at]).expect("a camera's status");
        assert_eq!(
            (status.device.as_str(), status.state.as_str()),
            (camera, "off")
        );
        assert_eq!((status.pictures, status.dropped), (0, 0));
        config.set_video_lag(Some(Duration::from_millis(20)));
        config.set_video_unmuted(Some("dbus:run.foon"), false);
        let wanted = config.stream_configs();
        device.set_camera_settings(&wanted);
        device.set_muted(&wanted, None);
        let held = device.out_config(index);
        assert_eq!(held.video_lag_ns, Some(20_000_000));
        assert!(held.unmuted_by.is_empty() && held.muted);
        assert_eq!(
            capture_status(device.out_config(0), &device.outputs[0]),
            None,
            "Playback"
        );
    }

    /// A stream added to an entity leaves the others running as before,
    /// so they go on through the handover; one whose channels changed
    /// does not. A stream added runs at the entity's rate.
    #[test]
    fn streams_that_run_as_before_carry_over() {
        let at_192k = |stream: StreamConfig| StreamConfig {
            format: Some("0x0209021802018000".into()),
            ..stream
        };
        let before = endpoint(vec![
            at_192k(stream(Direction::Out, 8)),
            stream(Direction::In, 8),
        ]);
        assert_eq!(before.entity.model().current_sampling_rate, 192_000);
        assert_eq!(
            before.entity.model().inputs[0].current_format.sample_rate(),
            Some(192_000),
            "the input follows the entity's rate"
        );
        let added = endpoint(vec![
            at_192k(stream(Direction::Out, 8)),
            stream(Direction::In, 8),
            stream(Direction::Out, 2),
        ]);
        assert!(added.runs_as(&before, false, 0));
        assert!(added.runs_as(&before, true, 0));
        assert!(!added.runs_as(&before, false, 1), "the new one");
        assert_eq!(
            added.entity.model().outputs[1].current_format.sample_rate(),
            Some(192_000)
        );
        let changed = endpoint(vec![
            at_192k(stream(Direction::Out, 4)),
            stream(Direction::In, 8),
        ]);
        assert!(!changed.runs_as(&before, false, 0));
        assert!(changed.runs_as(&before, true, 0));
    }

    /// Mappings a controller gave an input, kept in the configuration,
    /// come back as the entity starts; written and read again, they stay.
    #[test]
    fn kept_mappings_come_back() {
        let config = EndpointConfig {
            streams: vec![
                stream(Direction::Out, 2),
                StreamConfig {
                    mappings: Some(crate::config::mappings_text([(1, 0), (0, 1)], 2)),
                    ..stream(Direction::In, 2)
                },
            ],
            ..EndpointConfig::new("Studio", Some(4))
        };
        let text = toml::to_string_pretty(&Config {
            endpoints: vec![config.clone()],
            ..Config::default()
        })
        .expect("writes");
        assert!(text.contains("mappings = \"2 1\""), "{text}");
        let read: Config = toml::from_str(&text).expect("reads");
        assert_eq!(read.endpoints[0], config);
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let mut entity = Endpoint::new(config, 4, mac, "enp2s0", ClockIdentity(1), (0, 0));
        assert!(entity.entity.input_mappings_are_default(0));
        entity.begin(Instant::from_nanos(0));
        assert!(!entity.entity.input_mappings_are_default(0));
        let restored: Vec<(u16, u16)> = entity
            .entity
            .input_mappings(0)
            .unwrap()
            .iter()
            .map(|mapping| (mapping.stream_channel, mapping.cluster_offset))
            .collect();
        assert_eq!(restored, [(0, 1), (1, 0)]);
    }

    /// A max transit time a controller set, kept in the configuration,
    /// comes back as the endpoint starts: a talker's in its entry, a
    /// device's in its stream's. Without one, the class's default stays.
    #[test]
    fn a_kept_max_transit_time_comes_back() {
        let mut device = endpoint(vec![
            stream(Direction::Out, 8),
            StreamConfig {
                transit: Some(1_000_000),
                ..stream(Direction::Out, 2)
            },
        ]);
        device.begin(Instant::from_nanos(0));
        assert_eq!(device.entity.max_transit_time(0), Some(2_000_000));
        assert!(device.entity.max_transit_time_is_default(0));
        assert_eq!(device.entity.max_transit_time(1), Some(1_000_000));
    }

    /// Its models tell this daemon's devices from the app's controller and
    /// anyone else's.
    #[test]
    fn its_models_tell_its_devices() {
        assert!(is_device_model(EntityModelId(DEVICE_MODELS | 0x6d_5b25)));
        assert!(!is_device_model(EntityModelId(0x8c1f_6436_c000_0001)));
        assert!(!is_device_model(EntityModelId(0x0000_0074_6869_6e67)));
        // triib 1.0's talkers' and listeners'.
        assert!(!is_device_model(EntityModelId(0x8c1f_6436_c000_0002)));
    }

    /// The model ID follows the model's names and logos and the entity's
    /// streams, but not the firmware version, which controllers read
    /// again at each enumeration.
    #[test]
    fn a_model_id_follows_the_model_and_the_streams() {
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let made = |identity: &Identity, streams: Vec<StreamConfig>| {
            let config = EndpointConfig {
                streams,
                ..EndpointConfig::new("Studio", Some(4))
            };
            Endpoint::with_identity(
                config,
                identity.clone(),
                false,
                4,
                mac,
                "enp2s0",
                ClockIdentity(1),
                (0, 0).into(),
            )
            .entity
            .model()
            .entity_model_id
        };
        let two = || vec![stream(Direction::Out, 2), stream(Direction::In, 2)];
        let plaa = Identity {
            vendor_name: "Scramble Tools".into(),
            model_name: "plaa".into(),
            firmware_version: "0.6.0".into(),
            logo: Some(b"\x89PNG plaa".to_vec()),
            vendor_logo: None,
        };
        let id = made(&plaa, two());
        assert!(is_device_model(id));
        let triib = Identity {
            model_name: "triib".into(),
            ..plaa.clone()
        };
        assert_ne!(id, made(&triib, two()));
        let no_logo = Identity {
            logo: None,
            ..plaa.clone()
        };
        assert_ne!(id, made(&no_logo, two()));
        let more = vec![stream(Direction::Out, 2), stream(Direction::In, 4)];
        assert_ne!(id, made(&plaa, more));
        let newer = Identity {
            firmware_version: "0.7.0".into(),
            ..plaa.clone()
        };
        assert_eq!(id, made(&newer, two()));
    }

    /// An entity naming no model, or one that is not found, shows the
    /// generic model with the daemon's version, and says so.
    #[test]
    fn a_missing_model_shows_the_generic_one() {
        assert_eq!(identity_of("Studio", None), (generic_identity(), true));
        let (identity, generic) = identity_of("Studio", Some("no-such-model-anywhere"));
        assert!(generic);
        assert_eq!(identity, generic_identity());
        assert_eq!(identity.firmware_version, env!("CARGO_PKG_VERSION"));
        let device = endpoint(vec![stream(Direction::Out, 2)]);
        assert!(device.generic_model);
        assert_eq!(device.entity.model().model_name, "avb-endpointd entity");
        assert_eq!(device.entity.model().logo, None);
    }

    /// A stream's device is named for its entity, its way and its place
    /// among that way's streams, from 1, as apps look it up.
    #[test]
    fn device_names_stay_put() {
        let entity = 0xf0a7_31ff_70f4_0f14;
        assert_eq!(node_name(entity, false, 0), "avb-f0a731ff70f40f14-out-1");
        assert_eq!(node_name(entity, true, 1), "avb-f0a731ff70f40f14-in-2");
    }

    /// A stream of 1.0's talker, read as a device's, keeps its name, its
    /// audio and its class, which its declaration takes.
    #[test]
    fn a_talker_of_old_is_a_device_of_one_stream() {
        let config: Config = toml::from_str(
            "[[endpoint]]\nkind = \"talker\"\nname = \"Studio\"\nsource = \"tone\"\nclass = \"B\"\n",
        )
        .expect("parses");
        let mac = MacAddress([0xf0, 0xa7, 0x31, 0xf4, 0x0f, 0x14]);
        let talker = Endpoint::new(
            config.endpoints[0].clone(),
            4,
            mac,
            "enp2s0",
            ClockIdentity(1),
            (0, 0),
        );
        let model = talker.entity.model();
        assert!(is_device_model(model.entity_model_id));
        assert_eq!((model.outputs.len(), model.inputs.len()), (1, 0));
        assert_eq!(model.outputs[0].name, "Studio");
        assert!(model.outputs[0].class_b());
        assert_eq!(talker.stream_name(false, 0), "Studio");
        assert_eq!(
            talker.out_config(0).source(),
            Source::Tone {
                hertz: 1000.0,
                level: 0.1
            }
        );
    }
}
