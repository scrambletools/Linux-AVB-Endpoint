//! Another crate's code on the network's thread, beside the controller,
//! as calls run (tslan-av-calling): it hears the control frames before
//! the controller, sends its own, binds streams through the controller,
//! and tells this computer's call streams how its call stands, which
//! they follow: silent outside a call or muted, the Mac's entity's
//! talkers declared only in one, and the sound's and pictures' delays.

use std::any::Any;
use std::time::Duration;

use atdecc::call::RingFlags;
use atdecc::controller::Controller;
use atdecc::stream_format::StreamFormat;
use atdecc::{EntityId, MacAddress};

/// A stream's end: an entity, and its stream output's or input's index.
pub type End = (EntityId, u16);

/// A ring this computer's entity answered, on a Mac: who rings, from
/// which address, the call's number, the name it rings as and what its
/// Ring says of the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ringing {
    pub caller: EntityId,
    pub mac: MacAddress,
    pub call: u64,
    pub name: String,
    pub flags: RingFlags,
}

/// A call under way at this end, which this computer's call streams
/// carry: heard unless muted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveCall {
    pub id: u64,
    pub muted: bool,
}

/// Code that runs on the network's thread. Each call takes what it may
/// read and ask through a [`Context`].
pub trait Extension: Send {
    /// Once, as the thread starts.
    fn start(&mut self, cx: &mut Context<'_>);

    /// Whether it supports call preview (AV Calling §4.8), which on a Mac this computer's entity says in its Probe answers; asked once, before [`start`](Self::start).
    fn previews(&self) -> bool {
        false
    }

    /// A control frame heard: whether it was the extension's, which the
    /// controller then does not see.
    fn heard(&mut self, cx: &mut Context<'_>, source: MacAddress, bytes: &[u8]) -> bool;

    /// What the app sent it through [`Sender`].
    fn input(&mut self, cx: &mut Context<'_>, input: Box<dyn Any + Send>);

    /// This computer's entity answered a ring, on a Mac.
    fn rung(&mut self, cx: &mut Context<'_>, ringing: Ringing);

    /// Each turn of the thread: follows the network and runs its timers.
    /// Whether what it shows changed.
    fn turn(&mut self, cx: &mut Context<'_>) -> bool;

    /// The frames to send now.
    fn drain(&mut self) -> Vec<(MacAddress, Vec<u8>)>;

    /// Lays out what it shows for the app, as the network's snapshot is:
    /// whether that changed.
    fn publish(&mut self) -> bool;

    /// As the thread stops.
    fn stop(&mut self, cx: &mut Context<'_>);
}

/// A binding an extension asks for, or asks undone.
pub(crate) enum Bind {
    Connect(End, End, Option<StreamFormat>),
    Disconnect(End),
}

/// What an extension asked of the thread, done once it returns, the
/// bindings in the order asked.
#[derive(Default)]
pub(crate) struct Asked {
    pub(crate) binds: Vec<Bind>,
    pub(crate) call: Option<Option<LiveCall>>,
    pub(crate) sent_lag: Option<Option<Duration>>,
    pub(crate) least_delay: Option<Option<Duration>>,
    pub(crate) video_offset: Option<Option<Duration>>,
    pub(crate) latencies: Vec<End>,
}

/// What a talker output's cluster states of its path latency for its current format (Basic Audio BA-09, Basic Video BV-41): for a sound, from its capture to its going to the MAC; for a picture, the same, its presentation offset less the max transit time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Latency {
    /// Not read yet, or being read again after the talker went or restarted.
    Reading,
    Stated(Duration),
    /// The talker has no cluster for the output, or none that says.
    NotStated,
}

/// What the thread shows an extension, and takes its asks through.
pub struct Context<'a> {
    pub(crate) since: Duration,
    pub(crate) mac: MacAddress,
    pub(crate) interface: &'a str,
    pub(crate) controller: &'a Controller,
    pub(crate) controller_id: EntityId,
    pub(crate) call_entity: Option<EntityId>,
    pub(crate) call_timing: (Option<Duration>, Option<Duration>),
    pub(crate) latencies: &'a crate::latency::Latencies,
    pub(crate) asked: &'a mut Asked,
}

impl Context<'_> {
    /// The time since the thread began.
    pub fn since(&self) -> Duration {
        self.since
    }

    /// The interface's address.
    pub fn mac(&self) -> MacAddress {
        self.mac
    }

    pub fn interface(&self) -> &str {
        self.interface
    }

    /// The controller, as it last read the network.
    pub fn controller(&self) -> &Controller {
        self.controller
    }

    /// The controller's ID, which this end's messages come from.
    pub fn controller_id(&self) -> EntityId {
        self.controller_id
    }

    /// This computer's entity whose streams carry its calls:
    /// avb-endpointd's on Linux, and on a Mac the one this crate runs.
    pub fn call_entity(&self) -> Option<EntityId> {
        self.call_entity
    }

    /// Binds `listener` to `talker`, in `format` or the talker's, each
    /// set to it first where it can take it.
    pub fn connect(&mut self, talker: End, listener: End, format: Option<StreamFormat>) {
        self.asked
            .binds
            .push(Bind::Connect(talker, listener, format));
    }

    /// Unbinds `listener`.
    pub fn disconnect(&mut self, listener: End) {
        self.asked.binds.push(Bind::Disconnect(listener));
    }

    /// The call under way at this end, or none: this computer's call
    /// streams follow it.
    pub fn set_call(&mut self, call: Option<LiveCall>) {
        self.asked.call = Some(call);
    }

    /// This side's call sound, as this computer's Call output stamps it:
    /// how long its capture lags that its stamps leave out, and how long
    /// after it is due the other side's sound plays here, once known.
    pub fn call_sound_timing(&self) -> (Option<Duration>, Option<Duration>) {
        self.call_timing
    }

    /// The least the call's sound plays after it is due here, or none to
    /// clear it.
    pub fn set_call_least_delay(&mut self, least: Option<Duration>) {
        self.asked.least_delay = Some(least);
    }

    /// Has this computer's video output send its pictures due this much later than it says, or as it says, unstated in its clusters; [`set_video_offset`](Self::set_video_offset) replaces it once set.
    pub fn set_sent_video_lag(&mut self, lag: Option<Duration>) {
        self.asked.sent_lag = Some(lag);
    }

    /// Sends this computer's video output's pictures `offset` after their capture, from the next picture: a coded one due that and the max transit time after it, a raw one's first frame the larger of `offset` and [`RAW_DELAY`](crate::video::send::RAW_DELAY) after it. Its VIDEO_CLUSTERs state it at once (Basic Video BV-41), avb-endpointd's through its `video_lag_ns` on Linux, which a camera it sends follows too. None goes back to the sent lag, or to no offset.
    pub fn set_video_offset(&mut self, offset: Option<Duration>) {
        self.asked.video_offset = Some(offset);
    }

    /// The path latency `talker`'s output states for its current format, as last read: read from when first asked, and again every five seconds while asked within the last 30.
    pub fn path_latency(&mut self, talker: End) -> Latency {
        self.asked.latencies.push(talker);
        self.latencies.get(talker)
    }
}

/// What sends an extension input from the app.
#[derive(Clone)]
pub struct Sender {
    pub(crate) inputs: std::sync::mpsc::Sender<crate::runtime::Input>,
}

impl Sender {
    pub fn send(&self, input: impl Any + Send) {
        let _ = self
            .inputs
            .send(crate::runtime::Input::Extension(Box::new(input)));
    }
}
