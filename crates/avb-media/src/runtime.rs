//! The thread plaa's network side runs on: frames from the socket's
//! reader thread and commands from the app come in on one channel; the
//! controller runs its timers and sends what it queues; and what it has
//! read is laid out for the app. plaa's talker is an entity another
//! program runs: avb-endpointd on Linux (`daemon`), and on a Mac the Mac's
//! own entity, whose commands go through Apple's AVB framework, which
//! answers them (`host`). An app's extension, as calls are, runs here
//! too (`extension`).

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use atdecc::controller::{self, CommandId, Controller, Event, Outcome, Refusal};
use atdecc::descriptor::{DescriptorType, SamplingRate};
use atdecc::model::EntityModel;
use atdecc::pdu::{self, Pdu};
use atdecc::stream_format::StreamFormat;
use atdecc::{ADP_ACMP_MULTICAST, AcmpStatus, AecpMessageType, EntityId, Instant, MacAddress};
use avb_net::Socket;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use avb_stream::reservation;

#[cfg(target_os = "linux")]
use crate::daemon::{AudioErrors, Daemon, VideoOutputWatch};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::extension::LiveCall;
use crate::extension::{Asked, Bind, Context, Extension};
#[cfg(target_os = "macos")]
use crate::host::Host;
use crate::sound::Sound;
use crate::video::{Counts, WatchState, Watched};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::watch::Watcher;
use crate::{AudioError, Config, Found, Ptp, Snapshot, Stream, TalkerState};

use crate::extension::End;

/// A step in connecting: the talker's rate and format, the listener's
/// following what it then sends, then the binding.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// An entity's audio unit at a rate, before a format at that rate.
    Rate(EntityId, u32),
    Format(EntityId, DescriptorType, u16, StreamFormat),
    /// The listener changes, where it must, to its format that takes the
    /// talker's stream as the talker sends it now, whatever it was asked.
    Follow(End, End),
    /// The listener lets go of the talker it takes, as one outside Milan,
    /// the Mac's among them, takes no other until it does.
    Unbind(End),
    Bind(End, End),
}

/// The listeners other than `listener` that a talker bound to those
/// `bound` unbinds to take another format and binds again after; none,
/// where it streams to others and the bind isn't a call's, which wins.
fn moving(bound: &[End], listener: Option<End>, call: bool) -> Option<Vec<End>> {
    let others: Vec<End> = bound
        .iter()
        .copied()
        .filter(|other| Some(*other) != listener)
        .collect();
    (others.is_empty() || call).then_some(others)
}

/// Why a command did not do what it asked, as Network Audio says it.
fn failure(outcome: Outcome) -> String {
    match outcome {
        Outcome::Refused(refusal) => format!("refused: {refusal:?}"),
        Outcome::NoResponse => "no response".into(),
        Outcome::NotPossible | Outcome::Done => "not possible".into(),
    }
}

/// The longest the thread waits without looking at its timers.
const MOST_WAIT: Duration = Duration::from_millis(250);

/// How often the inputs the windows detail are asked how they stand.
const CHOSEN_EVERY: Duration = Duration::from_secs(1);

/// How often each entity that sends no notifications is read again at
/// most, while the windows list the network, one in turn.
const LISTED_EVERY: Duration = Duration::from_secs(3);

/// The shortest wait between two entities read in turn, so many take
/// longer each.
const LISTED_STEP: Duration = Duration::from_millis(500);

/// The longest wait while the Mac's own entity owes answers, which come
/// through the framework, not the socket.
#[cfg(target_os = "macos")]
const LOCAL_WAIT: Duration = Duration::from_millis(2);

/// Apple's framework on the interface, opened and used on the runtime's
/// thread alone.
#[cfg(target_os = "macos")]
struct OnThread(Option<atdecc::blocking::Local>);

// SAFETY: it holds nothing while the runtime moves to its thread, which
// alone opens the framework and uses it.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
unsafe impl Send for OnThread {}

pub(crate) enum Input {
    /// An AVTP frame, and who sent it.
    Avtp(MacAddress, Vec<u8>),
    /// Binds a listener's input to a talker's output, both in a format
    /// given, or the talker's.
    Connect(End, End, Option<StreamFormat>),
    /// Sets a talker's output to a format it offers, as watching it in
    /// that format asks: those it sends to let go first.
    TalkerFormat(End, StreamFormat),
    Disconnect((EntityId, u16)),
    /// What the windows show: the talkers and listeners, and the inputs
    /// detailed.
    Watch {
        listed: bool,
        chosen: Vec<End>,
    },
    /// What plays arrives at another rate.
    SoundRate,
    /// The stream plaa's input takes plays into this buffer, which a
    /// player drains, or on the sound output where none.
    ListenInto(Option<avb_stream::audio::SharedBuffer>),
    /// Watch a talker's video stream, by a number of plaa's own, its
    /// pictures into the sink, counted.
    See {
        id: u64,
        talker: End,
        sink: SyncSender<Watched>,
        counts: Arc<Counts>,
        raw_counts: Arc<avb_stream::rvf::Counts>,
    },
    /// Stop watching the one of this number.
    Unwatch(u64),
    /// From a picture's capture to its going to the MAC on this computer's video output, or none.
    VideoOffset(Option<Duration>),
    /// What the app sends its extension.
    Extension(Box<dyn Any + Send>),
    /// What this computer's own entity on a Mac says: a ring among them.
    #[cfg(target_os = "macos")]
    Own(crate::own::OwnEvent),
    /// What the app sends on this computer's video output, counted.
    #[cfg(target_os = "macos")]
    VideoSending(Arc<crate::video::send::SendCounts>),
    /// An MSRP or MVRP frame for plaa's own participants, or what the
    /// program sharing the port's participant said, as avb-stream's
    /// reservation reads them for the streams plaa watches.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Reservation(reservation::Input),
    Stop,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<reservation::Input> for Input {
    fn from(input: reservation::Input) -> Self {
        Input::Reservation(input)
    }
}

/// Reads `socket`'s frames into `sender` on a thread of its own, until
/// `stop`, each with its source, as `input` makes them.
fn read_into(
    socket: Arc<Socket>,
    stop: Arc<AtomicBool>,
    sender: Sender<Input>,
    name: &str,
    input: fn(MacAddress, Vec<u8>) -> Input,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut buffer = vec![0u8; 1522];
            while !stop.load(Ordering::Relaxed) {
                match socket.receive(&mut buffer, Some(Duration::from_millis(200))) {
                    Ok(Some(received)) => {
                        // Only ATDECC's own frames: the streams' come here
                        // too wherever the interface takes them for another
                        // program, as the daemon's listeners, thousands a
                        // second, which the controller has no use for.
                        let control = buffer.first().is_some_and(|subtype| {
                            matches!(
                                *subtype,
                                atdecc::avtp::subtype::ADP
                                    | atdecc::avtp::subtype::AECP
                                    | atdecc::avtp::subtype::ACMP
                            )
                        });
                        if !control {
                            continue;
                        }
                        let bytes = buffer[..received.length].to_vec();
                        if sender.send(input(received.source, bytes)).is_err() {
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

/// Opens the sockets and starts the thread.
pub(crate) fn start(
    config: Config,
    snapshot: Arc<Mutex<Snapshot>>,
    sound: Arc<Sound>,
    stop: Arc<AtomicBool>,
    extension: Option<Box<dyn Extension>>,
    changed: Box<dyn Fn() + Send>,
) -> io::Result<(Sender<Input>, JoinHandle<()>)> {
    let avtp = Arc::new(Socket::open(&config.interface, atdecc::ETHERTYPE_AVTP)?);
    avtp.join_multicast(ADP_ACMP_MULTICAST)?;
    let (sender, inputs) = mpsc::channel();
    sound.tell(sender.clone());
    read_into(
        avtp.clone(),
        stop.clone(),
        sender.clone(),
        "plaa-avtp",
        Input::Avtp,
    )?;
    let mac = avtp.mac();
    let [a, b, c, d, e, f] = mac.0;
    let controller_id = EntityId(u64::from_be_bytes([
        a,
        b,
        c,
        0xff,
        config.controller_instance,
        d,
        e,
        f,
    ]));
    let mut controller_config = controller::Config::new(controller_id);
    // Names, streams, formats, bindings and how the streams fare, by
    // their info and counters, are all plaa shows.
    controller_config.network_info = false;
    controller_config.read_mappings = false;
    controller_config.media_clock_info = false;
    controller_config.read_transit_times = false;
    controller_config.read_configurations = false;
    controller_config.read_talker_state = false;
    controller_config.lite_status = false;
    controller_config.wireless_status = false;
    controller_config.read_logos = false;
    // Without Apple's framework the Mac's own entity is out of reach, so
    // the controller leaves what is advertised from this address alone,
    // until AVB is on and the runtime's thread opens the framework; but
    // not while plaa runs its own entity here, for calls, which it
    // reaches over the network.
    #[cfg(target_os = "macos")]
    if config.call_name.is_none() && atdecc::blocking::avb_enabled(&config.interface) != Some(true)
    {
        controller_config.own_mac = Some(mac);
    }
    let mut runtime = Runtime {
        start: std::time::Instant::now(),
        mac,
        avtp,
        controller: Controller::new(controller_config),
        pending: HashMap::new(),
        unbinds: HashSet::new(),
        #[cfg(target_os = "linux")]
        daemon: None,
        #[cfg(target_os = "linux")]
        audio_errors: AudioErrors::new(&config.interface),
        #[cfg(target_os = "linux")]
        video_entity: (config.video_input || config.video_output || config.call_name.is_some())
            .then(|| avb_endpointd::entity_id(mac, avb_endpointd::config::DEFAULT_INSTANCE)),
        #[cfg(target_os = "linux")]
        video_output: config
            .video_output
            .then(|| VideoOutputWatch::new(&config.interface, mac)),
        interface: config.interface.clone(),
        #[cfg(target_os = "macos")]
        controller_config,
        #[cfg(target_os = "macos")]
        local: OnThread(None),
        #[cfg(target_os = "macos")]
        host: None,
        #[cfg(target_os = "macos")]
        own: None,
        #[cfg(target_os = "macos")]
        own_outputs: HashMap::new(),
        #[cfg(target_os = "macos")]
        own_call_input: None,
        #[cfg(target_os = "macos")]
        own_video_input: None,
        #[cfg(target_os = "macos")]
        video_sent: std::sync::Weak::new(),
        #[cfg(target_os = "macos")]
        call_sound: crate::call_sound::CallSound::new(&config.interface, mac),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        watcher: Watcher::new(&config.interface, mac, sender.clone()),
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        unwatchable: HashMap::new(),
        talker: TalkerState::Off,
        failure: None,
        watch: Watch::default(),
        extension,
        #[cfg(target_os = "linux")]
        takes_calls: config.call_name.is_some(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        call: None,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        sent_lag: None,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        video_offset: None,
        latencies: crate::latency::Latencies::default(),
        #[cfg(target_os = "linux")]
        call_silent: None,
        #[cfg(target_os = "linux")]
        call_silenced_again: false,
        #[cfg(target_os = "linux")]
        mic_check: None,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        mic_silent: false,
        #[cfg(target_os = "linux")]
        holds_wake_name: config.holds_wake_name,
        #[cfg(target_os = "linux")]
        call_heard_again: None,
        inputs,
        snapshot,
        changed,
        stop: stop.clone(),
    };
    #[cfg(target_os = "linux")]
    if config.talker {
        runtime.daemon = Some(Daemon::new(&config.interface, mac, sound));
    }
    #[cfg(target_os = "macos")]
    if config.talker {
        runtime.host = Some(Host::new(&config.interface, mac, sound));
    }
    // With calls on, plaa runs an entity of its own on a Mac, whose own
    // carries sound only.
    #[cfg(target_os = "macos")]
    if let Some(call_name) = &config.call_name {
        let name = crate::computer_name();
        let previews = runtime
            .extension
            .as_ref()
            .is_some_and(|extension| extension.previews());
        match crate::own::Running::start(
            &config.interface,
            &name,
            call_name,
            previews,
            sender.clone(),
        ) {
            Ok(own) => runtime.own = Some(own),
            Err(error) => eprintln!("plaa: no entity of plaa's on {}: {error}", config.interface),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if config.talker {
        let _ = sound;
        runtime.talker =
            TalkerState::Blocked("plaa sends streams on Linux and macOS only, for now".into());
    }
    let thread = std::thread::Builder::new()
        .name("avb-media".into())
        .spawn(move || runtime.run())?;
    Ok((sender, thread))
}

/// What the windows show of the network, asked for again as it can
/// change unannounced: some entities send no notifications, and changes
/// other controllers make then reach plaa no other way. Those that sent
/// plaa's controller one are asked nothing again.
#[derive(Default)]
struct Watch {
    listed: bool,
    chosen: Vec<End>,
    /// The entities that sent the controller notifications, until they
    /// go or restart and must be registered with again.
    notifying: HashSet<EntityId>,
    /// When the chosen inputs, and the last entity in turn, were asked.
    chosen_at: Option<Duration>,
    listed_at: Option<Duration>,
    /// Counts the entities asked, to take the next in turn.
    turn: usize,
}

struct Runtime {
    start: std::time::Instant,
    mac: MacAddress,
    avtp: Arc<Socket>,
    controller: Controller,
    /// What is left of connections waiting for a format to be set.
    pending: HashMap<CommandId, VecDeque<Step>>,
    /// The unbinds sent, not yet answered.
    unbinds: HashSet<CommandId>,
    /// avb-endpointd, running plaa's entity, as plaa's talker.
    #[cfg(target_os = "linux")]
    daemon: Option<Daemon>,
    /// This computer's streams the daemon keeps from their sound devices.
    #[cfg(target_os = "linux")]
    audio_errors: AudioErrors,
    /// The entity avb-endpointd runs for this computer, at its usual
    /// instance, counted as plaa's own while not sending, where the video
    /// sent to it is shown.
    #[cfg(target_os = "linux")]
    video_entity: Option<EntityId>,
    /// That entity's video output, which plaa sends a camera on.
    #[cfg(target_os = "linux")]
    video_output: Option<VideoOutputWatch>,
    /// The interface, for the daemon's settings on Linux, Apple's
    /// framework on a Mac, and the extension.
    interface: String,
    /// The controller's, to start it again once the framework opens.
    #[cfg(target_os = "macos")]
    controller_config: controller::Config,
    /// The Mac's own entities, through Apple's framework, opened on the
    /// runtime's thread, which alone uses it.
    #[cfg(target_os = "macos")]
    local: OnThread,
    /// The Mac's own entity, as plaa's talker.
    #[cfg(target_os = "macos")]
    host: Option<Host>,
    /// plaa's own entity on a Mac, with calls on: its video and Call
    /// streams carry calls, and it answers their Probe and Ring.
    #[cfg(target_os = "macos")]
    own: Option<crate::own::Running>,
    /// That entity's outputs, as it last said them, which a call sends the
    /// camera and the microphone on.
    #[cfg(target_os = "macos")]
    own_outputs: HashMap<crate::own::OwnStream, crate::own::OwnOutput>,
    /// The stream its Call input takes, as it last said, once bound.
    #[cfg(target_os = "macos")]
    own_call_input: Option<crate::own::OwnInput>,
    /// The stream its video input is bound to, whose pictures plaa takes
    /// as it watches them.
    #[cfg(target_os = "macos")]
    own_video_input: Option<crate::own::OwnInput>,
    /// What the app sends on its video output, while it does.
    #[cfg(target_os = "macos")]
    video_sent: std::sync::Weak<crate::video::send::SendCounts>,
    /// A call's sound through those Call streams.
    #[cfg(target_os = "macos")]
    call_sound: crate::call_sound::CallSound,
    /// The talkers' video streams plaa watches.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    watcher: Watcher,
    /// Those asked for where plaa cannot watch them.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    unwatchable: HashMap<u64, End>,
    /// The talker's state where there is no entity to ask.
    talker: TalkerState,
    failure: Option<String>,
    watch: Watch,
    /// The app's extension, as calls are.
    extension: Option<Box<dyn Extension>>,
    /// Whether this computer takes calls, its call streams following
    /// the call under way at this end, as the extension says it.
    #[cfg(target_os = "linux")]
    takes_calls: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    call: Option<LiveCall>,
    /// How much later than it says this computer's video output sends
    /// its pictures due, as the extension asks.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    sent_lag: Option<Duration>,
    /// From a picture's capture to its going to the MAC on this computer's video output, as the extension asks, which its clusters state.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    video_offset: Option<Duration>,
    /// The path latencies the extension asks for, read from the talkers.
    latencies: crate::latency::Latencies,
    /// Whether the daemon's Call output was last made silent, and when:
    /// it is silent but in a call, not muted.
    #[cfg(target_os = "linux")]
    call_silent: Option<(bool, std::time::Instant)>,
    /// Whether the Call output's last silence was already asked twice.
    #[cfg(target_os = "linux")]
    call_silenced_again: bool,
    /// The microphone listened to in a call, not muted, for whether it
    /// sends only silence: none where its thread could not start, until
    /// the call or the mute changes. And whether it was last found silent,
    /// on a Mac from the call's own stream.
    #[cfg(target_os = "linux")]
    mic_check: Option<Option<crate::mic_check::MicCheck>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mic_silent: bool,
    /// Whether plaa holds the name the daemon wakes it by, and the call
    /// it last had the daemon's silence undone in.
    #[cfg(target_os = "linux")]
    holds_wake_name: bool,
    #[cfg(target_os = "linux")]
    call_heard_again: Option<u64>,
    inputs: Receiver<Input>,
    snapshot: Arc<Mutex<Snapshot>>,
    changed: Box<dyn Fn() + Send>,
    stop: Arc<AtomicBool>,
}

impl Runtime {
    fn since(&self) -> Duration {
        self.start.elapsed()
    }

    fn now(&self) -> Instant {
        Instant::from_nanos(self.since().as_nanos() as u64)
    }

    fn run(mut self) {
        #[cfg(target_os = "macos")]
        self.open_local();
        self.controller.discover(None);
        // A call an app killed mid-call left ends before this one takes calls.
        #[cfg(target_os = "linux")]
        if self.takes_calls {
            crate::daemon::end_call_before_going(&self.interface);
        }
        self.with_extension(|extension, cx| extension.start(cx));
        self.publish();
        while !self.stop.load(Ordering::Relaxed) {
            let wait = self.next_wait();
            match self.inputs.recv_timeout(wait) {
                Ok(Input::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(input) => self.handle(input),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.turn();
        }
        // A call under way ends as the app stops, its streams' settings left as between calls.
        self.with_extension(|extension, cx| extension.stop(cx));
        #[cfg(target_os = "linux")]
        if self.takes_calls {
            crate::daemon::end_call_before_going(&self.interface);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.watcher.close(self.since());
        self.controller.depart();
        self.flush();
    }

    fn next_wait(&self) -> Duration {
        let now = self.now();
        let controller = self
            .controller
            .poll_timeout()
            .map(|at| at.saturating_duration_since(now));
        #[cfg(target_os = "macos")]
        let local = self
            .local
            .0
            .as_ref()
            .is_some_and(atdecc::blocking::Local::waiting)
            .then_some(LOCAL_WAIT);
        #[cfg(not(target_os = "macos"))]
        let local = None;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let watching = self
            .watcher
            .poll_timeout()
            .map(|at| at.saturating_sub(self.since()));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let watching = None;
        [controller, local, watching, Some(MOST_WAIT)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(MOST_WAIT)
    }

    fn handle(&mut self, input: Input) {
        let now = self.now();
        match input {
            Input::Avtp(source, bytes) => self.heard(now, source, &bytes),
            Input::Connect(talker, listener, format) => {
                self.connect(now, talker, listener, format, false);
            }
            Input::TalkerFormat(talker, format) => {
                self.failure = None;
                let (steps, _) = self.talker_steps(talker, Some(format), None, false);
                if steps.is_empty() && self.keeps_format(talker, format) {
                    self.failure = Some("it streams to others, so its format stays".into());
                }
                self.next_step(now, steps);
            }
            Input::Disconnect(listener) => {
                self.failure = None;
                self.unbinds
                    .insert(self.controller.disconnect(now, listener));
            }
            Input::Watch { listed, chosen } => {
                // Newly chosen inputs are asked at once.
                if chosen != self.watch.chosen {
                    self.watch.chosen_at = None;
                }
                self.watch.listed = listed;
                self.watch.chosen = chosen;
            }
            Input::ListenInto(buffer) => {
                #[cfg(target_os = "linux")]
                if let Some(daemon) = &mut self.daemon {
                    daemon.listen_into(buffer);
                }
                #[cfg(target_os = "macos")]
                if let Some(host) = &mut self.host {
                    host.listen_into(buffer);
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let _ = buffer;
            }
            Input::SoundRate => {
                #[cfg(target_os = "linux")]
                if let Some(daemon) = &mut self.daemon {
                    daemon.sound_changed();
                }
                #[cfg(target_os = "macos")]
                if let Some(host) = &mut self.host {
                    host.sound_changed();
                }
            }
            Input::See {
                id,
                talker,
                sink,
                counts,
                raw_counts,
            } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                self.watcher.watch(id, talker, sink, (counts, raw_counts));
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = (sink, counts, raw_counts);
                    self.unwatchable.insert(id, talker);
                }
            }
            Input::Unwatch(id) => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                self.watcher.unwatch(self.since(), id);
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                self.unwatchable.remove(&id);
            }
            Input::Extension(input) => {
                self.with_extension(|extension, cx| extension.input(cx, input));
            }
            Input::VideoOffset(offset) => self.set_video_offset(offset),
            #[cfg(target_os = "macos")]
            Input::Own(crate::own::OwnEvent::Ring {
                controller,
                source,
                call_id,
                name,
                flags,
            }) => {
                let ringing = crate::extension::Ringing {
                    caller: controller,
                    mac: source,
                    call: call_id,
                    name,
                    flags,
                };
                self.with_extension(|extension, cx| extension.rung(cx, ringing));
            }
            #[cfg(target_os = "macos")]
            Input::Own(crate::own::OwnEvent::Output(stream, output)) => match output {
                Some(output) => {
                    self.own_outputs.insert(stream, output);
                }
                None => {
                    self.own_outputs.remove(&stream);
                }
            },
            #[cfg(target_os = "macos")]
            Input::Own(crate::own::OwnEvent::Input(crate::own::OwnStream::Call, input)) => {
                self.own_call_input = input;
            }
            #[cfg(target_os = "macos")]
            Input::Own(crate::own::OwnEvent::Input(crate::own::OwnStream::Video, input)) => {
                self.own_video_input = input;
                // Held by a controller, its pictures stop, whoever watches.
                self.watcher.hold(
                    input
                        .filter(|input| !input.streaming)
                        .map(|input| input.stream_id),
                );
            }
            #[cfg(target_os = "macos")]
            Input::Own(crate::own::OwnEvent::Probed) => {}
            #[cfg(target_os = "macos")]
            Input::VideoSending(counts) => self.video_sent = Arc::downgrade(&counts),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Input::Reservation(input) => {
                let since = self.since();
                match input {
                    reservation::Input::Msrp(bytes) => self.watcher.handle_msrp(since, &bytes),
                    reservation::Input::Mvrp(bytes) => self.watcher.handle_mvrp(since, &bytes),
                    reservation::Input::Shared(notice) => {
                        self.watcher.handle_shared(since, notice);
                    }
                    reservation::Input::SharedClosed(generation) => {
                        self.watcher.shared_closed(since, generation);
                    }
                }
            }
            Input::Stop => {}
        }
    }

    /// A frame from the network, or from an entity on this computer, as
    /// another program's frames come back to plaa's socket.
    fn heard(&mut self, now: Instant, source: MacAddress, bytes: &[u8]) {
        if bytes.first() == Some(&atdecc::avtp::subtype::MAAP) {
            return;
        }
        if self
            .with_extension(|extension, cx| extension.heard(cx, source, bytes))
            .unwrap_or(false)
        {
            return;
        }
        if let Some(entity) = notifier(bytes, self.controller.entity_id()) {
            self.watch.notifying.insert(entity);
        }
        let _ = self.controller.handle_frame(now, source, bytes);
    }

    /// Binds `listener` to `talker` in `format`, or in the talker's: the
    /// talker's output, then the listener's input, set to it first where
    /// they are in another and can take it, as Milan listeners take a
    /// stream only in their own format. A talker streaming to others
    /// keeps its format, the listener following it, unless the bind is a
    /// call's (`call`): then the others take the new format after it.
    fn connect(
        &mut self,
        now: Instant,
        talker: End,
        listener: End,
        format: Option<StreamFormat>,
        call: bool,
    ) {
        self.failure = None;
        let (mut steps, moved) = self.talker_steps(talker, format, Some(listener), call);
        let bound = self
            .controller
            .model(listener.0)
            .and_then(|model| model.binding(listener.1)?.talker_stream());
        if bound.is_some_and(|bound| bound != talker) {
            steps.push_back(Step::Unbind(listener));
        }
        // The listener follows once the talker has answered, as it may
        // send in another format than it was asked.
        steps.push_back(Step::Follow(talker, listener));
        steps.push_back(Step::Bind(talker, listener));
        for other in moved {
            steps.push_back(Step::Follow(talker, other));
            steps.push_back(Step::Bind(talker, other));
        }
        self.next_step(now, steps);
    }

    /// Whether `talker` sends in another format than `format`, which it
    /// offers, and so keeps its own as it streams to others.
    fn keeps_format(&self, talker: End, format: StreamFormat) -> bool {
        self.controller
            .model(talker.0)
            .and_then(|model| model.streams(false).find(|stream| stream.index == talker.1))
            .is_some_and(|stream| {
                stream.current_format != format && stream.formats().any(|offered| offered == format)
            })
    }

    /// The steps that set `talker`'s output to `format`, where it sends
    /// in another and offers it: none where it sends in it already, or
    /// none is given, or it streams to others than `listener` and the
    /// bind isn't a call's. With them, the others it unbinds, to be bound
    /// again.
    fn talker_steps(
        &self,
        talker: End,
        format: Option<StreamFormat>,
        listener: Option<End>,
        call: bool,
    ) -> (VecDeque<Step>, Vec<End>) {
        let mut steps = VecDeque::new();
        let mut moved = Vec::new();
        let sent = self.controller.model(talker.0).and_then(|model| {
            model
                .streams(false)
                .find(|stream| stream.index == talker.1)
                .map(|stream| (stream.current_format, stream.formats().collect::<Vec<_>>()))
        });
        let wanted = format.or(sent.as_ref().map(|(current, _)| *current));
        if let (Some(wanted), Some((current, formats))) = (wanted, &sent)
            && wanted != *current
            && formats.contains(&wanted)
        {
            let bound = self.bound_to(talker);
            let Some(others) = moving(&bound, listener, call) else {
                return (steps, moved);
            };
            // A talker takes another format only while it streams to none,
            // and a listener only unbound (Milan, 5.4.2.7): those it sends
            // to let go first, as Connect says.
            for bound in bound {
                steps.push_back(Step::Unbind(bound));
            }
            moved = others;
            // At another rate than the talker runs at, its audio unit
            // goes there first, as controllers change rates.
            if let Some(rate) = wanted.sample_rate()
                && let Some(unit) = self
                    .controller
                    .model(talker.0)
                    .and_then(|model| model.audio_units().next())
                && unit.current_sampling_rate.base_frequency() != rate
                && unit
                    .sampling_rates()
                    .any(|offered| offered.base_frequency() == rate)
            {
                steps.push_back(Step::Rate(talker.0, rate));
            }
            steps.push_back(Step::Format(
                talker.0,
                DescriptorType::STREAM_OUTPUT,
                talker.1,
                wanted,
            ));
        }
        (steps, moved)
    }

    /// The stream inputs bound to `talker`'s output, as the controller
    /// last read them.
    fn bound_to(&self, talker: End) -> Vec<End> {
        self.controller
            .entities()
            .filter_map(|entity| {
                let id = entity.entity_id();
                Some((id, self.controller.model(id)?))
            })
            .flat_map(|(id, model)| {
                model
                    .streams(true)
                    .filter(|stream| {
                        model
                            .binding(stream.index)
                            .and_then(|binding| binding.talker_stream())
                            == Some(talker)
                    })
                    .map(|stream| (id, stream.index))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// The listener's format that takes the talker's stream as the talker
    /// sends it now, the talker's own where it has it, where the listener
    /// must change to it.
    fn follow(&self, talker: End, listener: End) -> Option<Step> {
        let format = |entity: EntityId, input: bool, index: u16| {
            let model = self.controller.model(entity)?;
            let stream = model.streams(input).find(|stream| stream.index == index)?;
            Some((stream.current_format, stream.formats().collect::<Vec<_>>()))
        };
        let (sent, _) = format(talker.0, false, talker.1)?;
        let (current, formats) = format(listener.0, true, listener.1)?;
        if sent.suits(current) {
            return None;
        }
        let taking = formats
            .iter()
            .copied()
            .find(|format| *format == sent)
            .or_else(|| formats.iter().copied().find(|format| sent.suits(*format)))?;
        Some(Step::Format(
            listener.0,
            DescriptorType::STREAM_INPUT,
            listener.1,
            taking,
        ))
    }

    /// Sends the first of `steps`, keeping the rest for when it is done.
    fn next_step(&mut self, now: Instant, mut steps: VecDeque<Step>) {
        // Following the talker asks nothing where the listener takes its
        // stream already.
        while let Some(Step::Follow(talker, listener)) = steps.front().copied() {
            steps.pop_front();
            if let Some(step) = self.follow(talker, listener) {
                steps.push_front(step);
            }
        }
        let Some(step) = steps.pop_front() else {
            return;
        };
        let command = match step {
            Step::Rate(entity, rate) => self.controller.set_sampling_rate(
                now,
                entity,
                DescriptorType::AUDIO_UNIT,
                0,
                SamplingRate(rate),
            ),
            Step::Format(entity, descriptor_type, index, format) => self
                .controller
                .set_stream_format(now, entity, descriptor_type, index, format),
            Step::Unbind(listener) => {
                let command = self.controller.disconnect(now, listener);
                self.unbinds.insert(command);
                command
            }
            Step::Bind(talker, listener) => self.controller.connect(now, talker, listener),
            Step::Follow(..) => return,
        };
        if !steps.is_empty() {
            self.pending.insert(command, steps);
        }
    }

    /// Runs the timers, acts on what happened, sends what is queued, and
    /// lays the network out again when it changed.
    fn turn(&mut self) {
        let now = self.now();
        let since = self.since();
        #[cfg(target_os = "macos")]
        self.take_local();
        self.controller.handle_timeout(now);
        self.refresh(now, since);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let talker_before = (self.talker_state(), self.ptp(), self.listen_blocked());
        let output_before = self.video_output();
        #[cfg(target_os = "linux")]
        if let Some(daemon) = &mut self.daemon {
            daemon.turn(&self.controller);
        }
        #[cfg(target_os = "linux")]
        if let Some(output) = &mut self.video_output {
            output.turn();
        }
        #[cfg(target_os = "macos")]
        if let Some(host) = &mut self.host {
            host.turn(&mut self.controller, now);
            if host.avb_on() && self.local.0.is_none() {
                self.open_local();
            }
        }
        let _ = since;
        let mut changed = false;
        // On a Mac, plaa's own entity's video and Call outputs go out
        // during a call, declared on the port beside what plaa watches,
        // and the stream its Call input takes is listened to.
        #[cfg(target_os = "macos")]
        {
            let talkers = self.own_talkers();
            self.watcher.talk(talkers);
            // Held by a controller, it stays reserved.
            let taking = self.call_input().map(|input| input.stream_id);
            self.watcher.hear(since, taking);
            if let Some(own) = &self.own {
                let offset = self.video_offset.unwrap_or_default();
                own.state(offset, self.call_sound.unstamped());
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            changed |= self.watcher.turn(now, since, &mut self.controller);
        }
        // The call's sound goes out once a listener is ready for it, and
        // what comes plays.
        #[cfg(target_os = "macos")]
        {
            let sending = self.call_sending();
            let taking = self.call_taking();
            changed |= self.call_sound.turn(since, sending, taking);
            if let Some(own) = &self.own {
                own.report(self.own_reported());
            }
        }
        // The daemon runs this computer's streams while plaa sends or takes
        // calls.
        #[cfg(target_os = "linux")]
        if self.daemon.is_some() || self.takes_calls {
            changed |= self.audio_errors.turn();
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            changed |= self.follow_mic(since);
        }
        while let Some(event) = self.controller.poll_event() {
            changed |= self.controller_event(now, event);
        }
        changed |= self
            .with_extension(|extension, cx| extension.turn(cx))
            .unwrap_or(false);
        self.latencies.turn(now, &mut self.controller);
        #[cfg(target_os = "linux")]
        if self.takes_calls {
            self.follow_call_silence();
        }
        self.flush();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            changed |= (self.talker_state(), self.ptp(), self.listen_blocked()) != talker_before;
        }
        changed |= self.video_output() != output_before;
        if changed {
            self.publish();
        }
    }

    /// This computer's streams kept from their sound devices.
    fn audio_errors(&self) -> Vec<AudioError> {
        #[cfg(target_os = "linux")]
        {
            self.audio_errors.errors().to_vec()
        }
        #[cfg(target_os = "macos")]
        {
            self.call_sound.errors()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Vec::new()
        }
    }

    /// Whether pipewire-alsa is what keeps this computer's streams from
    /// their sound devices.
    fn pipewire_alsa_missing(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.audio_errors.pipewire_alsa_missing()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Acts on what the controller says; whether the network changed.
    fn controller_event(&mut self, now: Instant, event: Event) -> bool {
        if let Event::EntityRestarted(entity) | Event::EntityOffline(entity, _) = event {
            self.watch.notifying.remove(&entity);
            self.latencies.forget(now, entity);
        }
        match event {
            Event::CommandFinished(command, outcome) => {
                if self
                    .latencies
                    .finished(now, command, outcome, &mut self.controller)
                {
                    return false;
                }
                // A listener that answers an unbind NOT_CONNECTED takes no
                // stream already, as asked.
                let not_connected = Outcome::Refused(Refusal::Acmp(AcmpStatus::NOT_CONNECTED));
                let outcome = if self.unbinds.remove(&command) && outcome == not_connected {
                    Outcome::Done
                } else {
                    outcome
                };
                if let Some(steps) = self.pending.remove(&command) {
                    // A rate or format is set, or could not be: said where
                    // not, and on either way, as the listener follows what
                    // the talker sends.
                    if outcome != Outcome::Done {
                        self.failure = Some(failure(outcome));
                    }
                    self.next_step(now, steps);
                    return outcome != Outcome::Done;
                }
                if outcome != Outcome::Done {
                    self.failure = Some(failure(outcome));
                }
                true
            }
            Event::EnumerationStarted(_) => false,
            _ => true,
        }
    }

    /// This computer's entity, whose streams carry its calls.
    fn call_entity(&self) -> Option<EntityId> {
        #[cfg(target_os = "linux")]
        {
            self.video_entity
        }
        #[cfg(target_os = "macos")]
        {
            self.own.as_ref().map(crate::own::Running::entity_id)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    /// Whether this computer's Call input is bound, as read.
    fn call_bound(&self) -> bool {
        let Some(own) = self.call_entity() else {
            return false;
        };
        let Some(model) = self.controller.model(own) else {
            return false;
        };
        model
            .streams(true)
            .filter(|stream| !stream.is_media_clock())
            .find(|stream| {
                model.name_of(DescriptorType::STREAM_INPUT, stream.index)
                    == Some(crate::CALL_STREAM)
            })
            .and_then(|stream| model.binding(stream.index))
            .and_then(atdecc::model::Binding::talker_stream)
            .is_some()
    }

    /// Keeps this computer's Call output silent but in a call that is
    /// under way here and not muted. avb-endpointd sends the microphone to
    /// whoever binds the output, and any controller can bind it, so
    /// between calls, and once a call ends here though the other side may
    /// still listen, it sends silence. The daemon also silences it by
    /// itself while plaa is not on the bus to answer for it; plaa, back
    /// with the call still under way and not muted, has it heard again.
    #[cfg(target_os = "linux")]
    fn follow_call_silence(&mut self) {
        let silent = self.call.is_none_or(|call| call.muted);
        let call = self.call.map(|call| call.id);
        let again = match (self.call_silent, call) {
            (Some((false, asked_at)), Some(call)) if !silent => {
                let again = crate::daemon::unmute_again(
                    asked_at,
                    self.audio_errors.call_output_muted(),
                    self.holds_wake_name,
                    call,
                    self.call_heard_again,
                );
                if again {
                    self.call_heard_again = Some(call);
                }
                again
            }
            (Some((true, asked_at)), _) if silent => {
                !self.call_silenced_again
                    && crate::daemon::still_heard(asked_at, self.audio_errors.call_output_muted())
            }
            (Some((was, _)), _) => was != silent,
            (None, _) => true,
        };
        if again {
            self.call_silenced_again = silent && self.call_silent.is_some_and(|(was, _)| was);
            self.call_silent = Some((silent, std::time::Instant::now()));
            crate::daemon::mute_call(&self.interface, silent);
        }
    }

    /// Sends what the controller and the extension queued: on a Mac,
    /// commands to the Mac's own entity through the framework.
    fn flush(&mut self) {
        let queued = self
            .extension
            .as_mut()
            .map(|extension| extension.drain())
            .unwrap_or_default();
        for (to, bytes) in queued {
            let _ = self.avtp.send(to, &bytes);
        }
        let mut out = [0u8; 1500];
        while let Ok(Some(transmit)) = self.controller.poll_transmit(&mut out) {
            let bytes = &out[..transmit.length];
            #[cfg(target_os = "macos")]
            if self.send_local(bytes) {
                continue;
            }
            let _ = self.avtp.send(transmit.destination, bytes);
        }
    }

    /// Opens Apple's framework on the interface once AVB is on for it: a
    /// controller that left the Mac's own entity alone starts again,
    /// reaching it.
    #[cfg(target_os = "macos")]
    fn open_local(&mut self) {
        if self.local.0.is_some() {
            return;
        }
        let entity_id = self.controller_config.entity_id;
        let Some(local) = atdecc::blocking::Local::open(&self.interface, entity_id) else {
            return;
        };
        self.local.0 = Some(local);
        if self.controller_config.own_mac.take().is_some() {
            self.controller = Controller::new(self.controller_config);
            self.controller.discover(None);
        }
    }

    /// Hands the controller what the Mac's own entity answered through
    /// the framework, as frames from it.
    #[cfg(target_os = "macos")]
    fn take_local(&mut self) {
        let now = self.now();
        while let Some(bytes) = self
            .local
            .0
            .as_ref()
            .and_then(atdecc::blocking::Local::poll)
        {
            let _ = self.controller.handle_frame(now, self.mac, &bytes);
        }
    }

    /// Sends a command to the Mac's own entity through the framework,
    /// returning whether it did.
    #[cfg(target_os = "macos")]
    fn send_local(&self, bytes: &[u8]) -> bool {
        let Some(local) = &self.local.0 else {
            return false;
        };
        // plaa's own entity shares the address, and is reached over the
        // network as any other.
        let own = self.call_entity();
        local.send(bytes, |entity_id| {
            Some(entity_id) != own
                && self
                    .controller
                    .entity(entity_id)
                    .is_some_and(|entity| entity.mac == self.mac)
        })
    }

    /// How gptpd stands on the interface, where plaa keeps the stream's
    /// time.
    fn ptp(&self) -> Ptp {
        #[cfg(target_os = "linux")]
        if let Some(daemon) = &self.daemon {
            return daemon.ptp();
        }
        Ptp::Unknown
    }

    /// Why plaa's input cannot reserve its stream, where it cannot.
    fn listen_blocked(&self) -> Option<crate::ListenBlocked> {
        #[cfg(target_os = "linux")]
        if let Some(daemon) = &self.daemon {
            return daemon.listen_blocked();
        }
        None
    }

    fn talker_state(&self) -> TalkerState {
        #[cfg(target_os = "linux")]
        if let Some(daemon) = &self.daemon {
            return daemon.state();
        }
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.host {
            return host.state();
        }
        self.talker.clone()
    }

    /// Asks again for what the windows show, of the entities that send
    /// no notifications: every second how the chosen inputs take their
    /// streams, and in turn one listener's name and its inputs' formats.
    fn refresh(&mut self, now: Instant, since: Duration) {
        let due = |at: Option<Duration>, every: Duration| at.is_none_or(|at| since >= at + every);
        if !self.watch.chosen.is_empty() && due(self.watch.chosen_at, CHOSEN_EVERY) {
            self.watch.chosen_at = Some(since);
            let notifying = &self.watch.notifying;
            let chosen = self.watch.chosen.iter();
            for &(entity, input) in chosen.filter(|(entity, _)| !notifying.contains(entity)) {
                let stream = (entity, DescriptorType::STREAM_INPUT, input);
                self.controller
                    .refresh_stream(now, stream.0, stream.1, stream.2);
                self.controller
                    .refresh_descriptor(now, stream.0, stream.1, stream.2);
            }
        }
        if !self.watch.listed || !due(self.watch.listed_at, LISTED_STEP) {
            return;
        }
        let own = self.own_entity();
        // Their inputs, for the formats they take and what they listen to,
        // and their outputs, for the formats they send in.
        let entities: Vec<(EntityId, Vec<(DescriptorType, u16)>)> = self
            .controller
            .entities()
            .map(|discovered| discovered.entity_id())
            .filter(|&id| Some(id) != own && !self.watch.notifying.contains(&id))
            .filter_map(|id| {
                let model = self.controller.model(id)?;
                let streams: Vec<(DescriptorType, u16)> = [
                    (true, DescriptorType::STREAM_INPUT),
                    (false, DescriptorType::STREAM_OUTPUT),
                ]
                .into_iter()
                .flat_map(|(input, kind)| {
                    model
                        .streams(input)
                        .filter(|stream| !stream.is_media_clock())
                        .map(move |stream| (kind, stream.index))
                })
                .collect();
                (!streams.is_empty()).then_some((id, streams))
            })
            .collect();
        // However few, each is read again only so often.
        let count = u32::try_from(entities.len()).unwrap_or(u32::MAX);
        if count == 0
            || !due(
                self.watch.listed_at,
                (LISTED_EVERY / count).max(LISTED_STEP),
            )
        {
            return;
        }
        self.watch.listed_at = Some(since);
        let (entity, streams) = &entities[self.watch.turn % entities.len()];
        self.watch.turn = self.watch.turn.wrapping_add(1);
        self.controller
            .refresh_descriptor(now, *entity, DescriptorType::ENTITY, 0);
        for &(kind, index) in streams {
            self.controller
                .refresh_descriptor(now, *entity, kind, index);
        }
    }

    /// How each talker's video plaa watches stands.
    fn watching(&self) -> Vec<(End, WatchState)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let states = self.watcher.states();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let states = {
            let why = "plaa watches video from the network on Linux and on a Mac only, for now";
            let mut states: Vec<(End, WatchState)> = self
                .unwatchable
                .values()
                .map(|talker| (*talker, WatchState::Blocked(why.into())))
                .collect();
            states.sort_by_key(|(end, _)| *end);
            states.dedup_by_key(|(end, _)| *end);
            states
        };
        states
    }

    /// plaa's own entity, where it has one.
    fn own_entity(&self) -> Option<EntityId> {
        #[cfg(target_os = "linux")]
        let own = self
            .daemon
            .as_ref()
            .map(Daemon::entity_id)
            .or(self.video_entity);
        #[cfg(target_os = "macos")]
        let own = self.host.as_ref().and_then(Host::entity_id);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let own: Option<EntityId> = None;
        own
    }

    /// This computer's call sound as its Call output stamps it: the lag
    /// its stamps leave out, and how long after it is due the other
    /// side's sound plays here.
    fn call_timing(&self) -> (Option<Duration>, Option<Duration>) {
        #[cfg(target_os = "linux")]
        {
            (
                self.audio_errors.call_unstamped(),
                self.audio_errors.call_playout(),
            )
        }
        #[cfg(target_os = "macos")]
        {
            (self.call_sound.unstamped(), self.call_sound.playout())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            (None, None)
        }
    }

    /// Runs `act` on the extension, where there is one, and then does what
    /// it asked.
    fn with_extension<R>(
        &mut self,
        act: impl FnOnce(&mut dyn Extension, &mut Context<'_>) -> R,
    ) -> Option<R> {
        let mut extension = self.extension.take()?;
        let mut asked = Asked::default();
        let result = {
            let mut cx = Context {
                since: self.since(),
                mac: self.mac,
                interface: &self.interface,
                controller: &self.controller,
                controller_id: self.controller.entity_id(),
                call_entity: self.call_entity(),
                call_timing: self.call_timing(),
                latencies: &self.latencies,
                asked: &mut asked,
            };
            act(extension.as_mut(), &mut cx)
        };
        self.extension = Some(extension);
        self.do_asked(asked);
        Some(result)
    }

    /// Sends this computer's video output's pictures `offset` after their capture, its clusters stating it: on Linux through the daemon's file, on a Mac by its own entity as it turns.
    fn set_video_offset(&mut self, offset: Option<Duration>) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if offset != self.video_offset {
            self.video_offset = offset;
            #[cfg(target_os = "linux")]
            self.audio_errors.set_video_lag(offset);
            self.publish();
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = offset;
    }

    /// Does what the extension asked: its bindings in turn, and how this
    /// computer's call streams follow its call.
    fn do_asked(&mut self, asked: Asked) {
        let Asked {
            binds,
            call,
            sent_lag,
            least_delay,
            video_offset,
            latencies,
        } = asked;
        let now = self.now();
        for talker in latencies {
            self.latencies.ask(now, talker);
        }
        self.latencies.turn(now, &mut self.controller);
        if let Some(offset) = video_offset {
            self.set_video_offset(offset);
        }
        for bind in binds {
            match bind {
                Bind::Connect(talker, listener, format) => {
                    self.connect(now, talker, listener, format, true);
                }
                Bind::Disconnect(listener) => {
                    self.unbinds
                        .insert(self.controller.disconnect(now, listener));
                }
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if let Some(call) = call {
                #[cfg(target_os = "macos")]
                if call.map(|call| call.muted) != self.call.map(|call| call.muted) {
                    self.call_sound
                        .set_muted(call.is_some_and(|call| call.muted));
                }
                self.call = call;
            }
            if let Some(lag) = sent_lag {
                self.sent_lag = lag;
            }
            if let Some(least) = least_delay {
                #[cfg(target_os = "linux")]
                self.audio_errors.set_call_least_delay(least);
                #[cfg(target_os = "macos")]
                self.call_sound.set_least_delay(least);
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (call, sent_lag, least_delay);
    }

    /// Finds whether the microphone in a call, not muted, sends only
    /// silence, at `since`. On Linux it listens to the microphone, and
    /// lets it go otherwise; on a Mac it hears the call's own stream from
    /// it, as a second stream there can deadlock CoreAudio as the call's
    /// starts. Whether that changed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn follow_mic(&mut self, since: Duration) -> bool {
        #[cfg(target_os = "linux")]
        let silent = {
            let _ = since;
            if self.call.is_some_and(|call| !call.muted) {
                if self.mic_check.is_none() {
                    self.mic_check = Some(crate::mic_check::MicCheck::open());
                }
            } else {
                self.mic_check = None;
            }
            self.mic_check
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(crate::mic_check::MicCheck::silent)
        };
        #[cfg(target_os = "macos")]
        let silent = self.in_call() && self.call_sound.mic_silent(since);
        std::mem::replace(&mut self.mic_silent, silent) != silent
    }

    /// Whether a call is under way.
    #[cfg(target_os = "macos")]
    fn in_call(&self) -> bool {
        self.call.is_some()
    }

    /// The talkers plaa's own entity on a Mac declares for its video and
    /// Call outputs, while a call is under way, each once MAAP has
    /// addressed it.
    #[cfg(target_os = "macos")]
    fn own_talkers(&self) -> Vec<avb_mrp::msrp::TalkerDeclaration> {
        if !self.in_call() {
            return Vec::new();
        }
        let domain = self.watcher.class_b();
        crate::own::OwnStream::ALL
            .into_iter()
            .filter_map(|stream| self.own_outputs.get(&stream))
            .map(|output| output.declaration(domain))
            .collect()
    }

    /// What plaa's own entity on a Mac reports of its streams: its outputs' reservations as declared, its inputs' as heard, and the counters of those running.
    #[cfg(target_os = "macos")]
    fn own_reported(&self) -> crate::own::Reported {
        use crate::own::OwnStream;
        let mut reported = crate::own::Reported::default();
        for stream in OwnStream::ALL {
            let declared = self
                .own_outputs
                .get(&stream)
                .filter(|_| self.in_call())
                .and_then(|output| self.watcher.talker(output.stream_id));
            if let Some((_, ready)) = declared {
                reported.outputs[usize::from(stream.index())] = atdecc::entity::OutputReservation {
                    ready_listeners: u16::from(ready),
                    registering: true,
                };
            }
        }
        let call = usize::from(OwnStream::Call.index());
        reported.inputs[call] = self.watcher.hearing();
        (
            reported.output_counters[call],
            reported.input_counters[call],
        ) = self.call_sound.counters();
        let video = usize::from(OwnStream::Video.index());
        reported.output_counters[video] = self
            .video_sent
            .upgrade()
            .map(|counts| crate::own::video_output_counters(counts.read()[1]));
        if let Some(input) = self.own_video_input
            && let Some((reservation, counters)) = self.watcher.watching(input.stream_id)
        {
            reported.inputs[video] = reservation;
            reported.input_counters[video] = counters;
        }
        reported
    }

    /// The Call output as a call sends on it, once a listener behind the
    /// port is ready for it.
    #[cfg(target_os = "macos")]
    fn call_sending(&self) -> Option<crate::call_sound::Sending> {
        let output = self
            .own_outputs
            .get(&crate::own::OwnStream::Call)
            .filter(|_| self.in_call())?;
        let (declared, ready) = self.watcher.talker(output.stream_id)?;
        ready.then_some(crate::call_sound::Sending {
            stream_id: declared.stream_id,
            destination: declared.destination,
            vlan_id: declared.vlan_id,
            priority: declared.priority,
            format: output.format,
            transit: output.transit,
        })
    }

    /// The Call input during a call, once bound and its talker found.
    #[cfg(target_os = "macos")]
    fn call_input(&self) -> Option<crate::own::OwnInput> {
        self.own_call_input.filter(|_| self.in_call())
    }

    /// The stream the Call input plays: its own, but while a controller
    /// holds it (AVB Core §5.4).
    #[cfg(target_os = "macos")]
    fn call_taking(&self) -> Option<crate::call_sound::Taking> {
        let input = self.call_input().filter(|input| input.streaming)?;
        Some(crate::call_sound::Taking {
            stream_id: input.stream_id,
            destination: input.destination,
            format: input.format,
        })
    }

    /// This computer's video output, where plaa follows it: as
    /// avb-endpointd says it on Linux, and as plaa's own entity declares
    /// it on a Mac.
    fn video_output(&self) -> Option<crate::video::send::Talker> {
        #[cfg(target_os = "linux")]
        {
            self.video_output
                .as_ref()
                .and_then(VideoOutputWatch::talker)
                .map(|talker| self.lagged(talker))
        }
        #[cfg(target_os = "macos")]
        {
            let output = *self.own_outputs.get(&crate::own::OwnStream::Video)?;
            let (declared, ready) = self.watcher.talker(output.stream_id)?;
            Some(crate::video::send::Talker {
                stream_id: declared.stream_id,
                destination: declared.destination,
                source: self.mac,
                vlan: declared.vlan_id,
                pcp: declared.priority,
                // Class B's measurement interval.
                interval: Duration::from_micros(250),
                max_frame_size: declared.max_frame_size,
                interval_frames: declared.max_interval_frames,
                transit: output.transit,
                offset: Duration::ZERO,
                format: output.format,
                listeners: usize::from(ready),
            })
            .map(|talker| self.lagged(talker))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    /// `talker`, this computer's video output, its pictures sent the offset the extension asks after capture, or else due its sent lag later.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn lagged(&self, mut talker: crate::video::send::Talker) -> crate::video::send::Talker {
        match self.video_offset {
            Some(offset) => talker.offset = offset,
            None => talker.transit += self.sent_lag.unwrap_or_default(),
        }
        talker
    }

    /// Lays out what the controller read for the app, and tells it.
    fn publish(&mut self) {
        let own = self.own_entity();
        // The grandmaster and gPTP domain each entity advertises, where it
        // has one: an entity under another keeps another time than plaa's,
        // and no stream passes between them.
        let clock = |id: EntityId| {
            let adp = self.controller.entity(id)?.adp;
            (adp.gptp_grandmaster_id.0 != 0)
                .then_some((adp.gptp_grandmaster_id, adp.gptp_domain_number))
        };
        let ours = own.and_then(clock);
        let mut entities: Vec<Found> = self
            .controller
            .entities()
            .map(|discovered| discovered.entity_id())
            .filter_map(|id| {
                let model = self.controller.model(id)?;
                let entity = self.controller.entity(id);
                let here = entity.is_some_and(|entity| entity.mac == self.mac);
                let video_in_calls = entity.is_some_and(|entity| {
                    crate::models::video_in_calls_only(entity.adp.entity_model_id)
                });
                let apart = ours.is_some_and(|ours| clock(id).is_some_and(|theirs| theirs != ours));
                Some(found(
                    id,
                    model,
                    own == Some(id),
                    here,
                    apart,
                    video_in_calls,
                ))
            })
            .collect();
        entities.sort_by(|left, right| {
            (!left.own, left.name.to_lowercase()).cmp(&(!right.own, right.name.to_lowercase()))
        });
        let snapshot = Snapshot {
            entities,
            talker: self.talker_state(),
            failure: self.failure.clone(),
            ptp: self.ptp(),
            listen_blocked: self.listen_blocked(),
            watching: self.watching(),
            video_output: self.video_output(),
            audio_errors: self.audio_errors(),
            pipewire_alsa_missing: self.pipewire_alsa_missing(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            call_mic_silent: self.mic_silent,
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            call_mic_silent: false,
            call_bound: self.call_bound(),
        };
        let extended = self
            .extension
            .as_mut()
            .is_some_and(|extension| extension.publish());
        let mut shared = self.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = *shared != snapshot;
        if changed {
            *shared = snapshot;
        }
        drop(shared);
        if changed || extended {
            (self.changed)();
        }
    }
}

/// The entity that sent `bytes` to `controller` as a notification, which
/// tells the controller what changes on it from then on.
fn notifier(bytes: &[u8], controller: EntityId) -> Option<EntityId> {
    let Ok(Pdu::Aem(aem)) = pdu::decode(bytes) else {
        return None;
    };
    (aem.unsolicited
        && aem.header.message_type == AecpMessageType::AEM_RESPONSE
        && aem.header.controller_entity_id == controller)
        .then_some(aem.header.target_entity_id)
}

/// An entity as the app shows it, from what the controller read: its
/// audio streams, media clocks left out.
fn found(
    id: EntityId,
    model: &EntityModel,
    own: bool,
    here: bool,
    apart: bool,
    video_in_calls: bool,
) -> Found {
    let streams = |input: bool| {
        model
            .streams(input)
            .filter(|stream| !stream.is_media_clock())
            .map(|stream| {
                let descriptor_type = if input {
                    DescriptorType::STREAM_INPUT
                } else {
                    DescriptorType::STREAM_OUTPUT
                };
                let name = model
                    .name_of(descriptor_type, stream.index)
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| format!("{}", stream.index + 1), str::to_owned);
                Stream {
                    index: stream.index,
                    name,
                    format: stream.current_format,
                    formats: stream.formats().collect(),
                    bound: input
                        .then(|| model.binding(stream.index)?.talker_stream())
                        .flatten(),
                    info: model.stream_info(descriptor_type, stream.index).copied(),
                    counters: input
                        .then(|| model.stream_input_counters(stream.index))
                        .flatten(),
                }
            })
            .collect::<Vec<_>>()
    };
    Found {
        id,
        name: model
            .entity_name()
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("{id}"), str::to_owned),
        own,
        here,
        apart,
        video_in_calls,
        outputs: streams(false),
        inputs: streams(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use atdecc::aecp::AemPdu;
    use atdecc::{AecpHeader, AemCommandType, AemStatus};

    const CONTROLLER: EntityId = EntityId(0xa010_a3ff_fca5_1726);
    const AMP: EntityId = EntityId(0xe8f6_0ae0_9721_0000);

    fn frame(message_type: AecpMessageType, unsolicited: bool, to: EntityId) -> Vec<u8> {
        let pdu = AemPdu {
            header: AecpHeader {
                message_type,
                status: AemStatus::SUCCESS.0,
                target_entity_id: AMP,
                controller_entity_id: to,
                sequence_id: 7,
            },
            unsolicited,
            controller_request: false,
            command_type: AemCommandType::GET_COUNTERS,
            payload: &[0, 5, 0, 0],
        };
        let mut out = [0; 128];
        let length = pdu.encode(&mut out).unwrap();
        out[..length].to_vec()
    }

    /// Only a notification an entity sends plaa's controller shows that it
    /// tells it what changes.
    #[test]
    fn a_notification_to_plaa_shows_an_entity_notifies() {
        let response = AecpMessageType::AEM_RESPONSE;
        assert_eq!(
            notifier(&frame(response, true, CONTROLLER), CONTROLLER),
            Some(AMP)
        );
        // A response to a command, plaa's or overheard.
        assert_eq!(
            notifier(&frame(response, false, CONTROLLER), CONTROLLER),
            None
        );
        // A notification to another controller.
        assert_eq!(
            notifier(&frame(response, true, EntityId(1)), CONTROLLER),
            None
        );
        let command = AecpMessageType::AEM_COMMAND;
        assert_eq!(
            notifier(&frame(command, true, CONTROLLER), CONTROLLER),
            None
        );
        assert_eq!(notifier(&[0xfa, 0], CONTROLLER), None);
    }

    /// A talker streaming to others keeps its format for a viewer's bind,
    /// but a call's takes it, the others bound again after; one streaming
    /// to none, or only to the listener binding, takes any.
    #[test]
    fn a_call_moves_a_talker_others_listen_to() {
        let call = (EntityId(0xd011_e5ff_7097_f544), 1);
        let viewer = (EntityId(0x0011_22ff_fe33_4455), 0);
        assert_eq!(moving(&[], Some(call), false), Some(Vec::new()));
        assert_eq!(moving(&[call], Some(call), false), Some(Vec::new()));
        assert_eq!(
            moving(&[viewer], Some(call), false),
            None,
            "the viewer keeps it"
        );
        assert_eq!(
            moving(&[call], Some(viewer), false),
            None,
            "a viewer cuts no call"
        );
        assert_eq!(
            moving(&[viewer, call], Some(call), true),
            Some(vec![viewer])
        );
        assert_eq!(
            moving(&[viewer], None, false),
            None,
            "nor does a format asked alone"
        );
    }
}
