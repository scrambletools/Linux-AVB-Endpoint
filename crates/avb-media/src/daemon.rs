//! plaa's talker and listener on Linux: this computer's default entity,
//! which avb-endpointd runs on the interface, the daemon in the person's
//! session that runs every entity on this computer, whichever app made it.
//! plaa starts and enables the daemon's unit, plays what it plays into the
//! default entity's playback device, as any app can, and plays its
//! recording device while its input takes a stream; the daemon's status
//! file says how the entity and gptpd stand. plaa's controller reaches the
//! entity on the network as it reaches any other.

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use atdecc::controller::Controller;
use atdecc::{EntityId, MacAddress};
use avb_endpointd::config::{self, Direction};
use avb_endpointd::status::{self, Blocked, DaemonStatus, EndpointStatus, Setup, TalkerStatus};
use avb_endpointd::unit::{self, UnitState};
use avb_stream::audio::{SharedBuffer, Sink, Source};
use cpal::traits::{DeviceTrait, HostTrait};

use crate::feed::{Feed, bound_input};
use crate::sound::{CHANNELS, Sound};
use crate::video::send::Talker;
use crate::{
    AudioError, CallOffer, Clock, ListenBlocked, Ptp, StreamFormat, TalkerState, VideoOutput,
};

/// How often it reads the daemon's status, and looks for its devices
/// while they are not open.
const LOOK: Duration = Duration::from_secs(1);
/// How long the daemon may take to save a status that shows what plaa
/// asked of it: it takes a setting at once, but saves its status at each
/// of its looks, every 2 s or a little more.
const STATUS_LAG: Duration = Duration::from_secs(3);

/// Whether a package, or a dev install, put the daemon's unit in.
fn installed() -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let user = home.map(|home| home.join(".config/systemd/user"));
    [
        Some(PathBuf::from("/etc/systemd/user")),
        user,
        Some(PathBuf::from("/usr/local/lib/systemd/user")),
        Some(PathBuf::from("/usr/lib/systemd/user")),
    ]
    .into_iter()
    .flatten()
    .any(|folder| folder.join("avb-endpointd@.service").exists())
}

/// Starts avb-endpointd on `interface` and enables it, so this computer is
/// on the network there from then on, at each login, with or without
/// plaa. Done on a thread of its own, one interface at a time in the order
/// asked, as systemctl can take a while. Turning plaa's sending off leaves
/// it running: its entities may be another app's too.
pub fn enable(interface: &str) {
    static WORKER: OnceLock<Mutex<Sender<String>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (sender, asked) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new()
            .name("plaa-daemon-unit".into())
            .spawn(move || {
                for interface in asked {
                    if !installed() {
                        continue;
                    }
                    if let Err(error) = unit::start(&interface) {
                        eprintln!("plaa: could not start avb-endpointd on {interface}: {error}");
                    }
                }
            });
        Mutex::new(sender)
    });
    let _ = worker
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(interface.to_owned());
}

/// How long plaa waits for the daemon to say it runs, before it gives up
/// on changing its settings until plaa starts again.
const DAEMON_WAIT: Duration = Duration::from_secs(60);

/// What avb-endpointd opens as a controller connects a stream to one of
/// the inputs of this computer's entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    /// What the daemon's settings say already.
    Keep,
    /// The app of this name on the session bus (`dbus:` and its name).
    Open(String),
    /// Nothing.
    Off,
}

/// Changes the default entity avb-endpointd runs on `interface`, as
/// plaa's settings ask: a video input, where `video_input` and it has
/// none, what it opens as a stream is connected to an input, its video
/// output, and whether it takes calls for an app. Done once the daemon
/// says it runs, on a thread of its own, as it may be starting, in one
/// edit of its settings. What the daemon does
/// not know is left out: an older one would take a video input or output
/// for one of sound.
pub fn configure(
    interface: &str,
    video_input: bool,
    wake: Wake,
    video_output: VideoOutput,
    call: CallOffer,
) {
    if !video_input
        && wake == Wake::Keep
        && video_output == VideoOutput::Keep
        && call == CallOffer::Keep
    {
        return;
    }
    let interface = interface.to_owned();
    let _ = std::thread::Builder::new()
        .name("plaa-daemon-settings".into())
        .spawn(move || {
            let Some(status) = running(&interface) else {
                return;
            };
            let video_input = video_input && knows(&status, "video");
            let wake = match wake {
                Wake::Keep => None,
                _ if !knows(&status, "wake") => None,
                Wake::Open(name) => Some(Some(name)),
                Wake::Off => Some(None),
            };
            let video_output = match video_output {
                VideoOutput::Keep => None,
                _ if !knows(&status, "video-output") => None,
                VideoOutput::Offer(formats) => Some(Some(formats)),
                VideoOutput::Off => Some(None),
            };
            let (call, withdraw) = match call {
                CallOffer::Keep => (None, None),
                _ if !knows(&status, "call") => (None, None),
                CallOffer::Offer {
                    name,
                    wake,
                    previews,
                } => (Some(Some((name, wake, previews))), None),
                CallOffer::Off => (Some(None), None),
                CallOffer::Withdraw { wake } => (None, Some(wake)),
            };
            if !video_input
                && wake.is_none()
                && video_output.is_none()
                && call.is_none()
                && withdraw.is_none()
            {
                eprintln!(
                    "plaa: avb-endpointd on {interface} is too old for plaa's settings; update it"
                );
                return;
            }
            let edited = config::edit(&interface, |file| {
                file.ensure_default(config::computer_name);
                let Some(entity) = file.default_entity_mut() else {
                    return;
                };
                if video_input {
                    entity.add_video_input();
                }
                if let Some(wake) = &wake {
                    entity.set_wake(wake.as_deref());
                }
                if let Some(formats) = &video_output {
                    entity.set_video_output(formats.as_deref());
                }
                if let Some(withdraw) = &withdraw
                    && entity
                        .call
                        .as_ref()
                        .is_some_and(|call| call.wake == *withdraw)
                {
                    entity.set_call(None);
                }
                if let Some(offer) = &call {
                    let call = offer
                        .as_ref()
                        .map(|(name, wake, _)| (name.as_str(), wake.as_str()));
                    let had_output = entity
                        .streams
                        .iter()
                        .any(|stream| stream.call && stream.direction == Direction::Out);
                    entity.set_call(call);
                    if let (Some(taken), Some((_, _, previews))) = (entity.call.as_mut(), offer) {
                        taken.previews = *previews;
                    }
                    // A new Call output starts silent: the microphone goes
                    // out only in a call, which unmutes it.
                    if call.is_some() && !had_output {
                        entity.set_call_muted(true);
                    }
                }
            });
            if let Err(error) = edited {
                eprintln!(
                    "plaa: could not change avb-endpointd's settings on {interface}: {error}"
                );
            }
        });
}

/// Whether avb-endpointd's settings on `interface` give this computer's
/// entity a video output already.
pub fn has_video_output(interface: &str) -> bool {
    config::path(interface)
        .and_then(|path| config::load(&path).ok())
        .and_then(|file| {
            file.default_entity().map(|entity| {
                entity
                    .streams
                    .iter()
                    .any(|stream| stream.direction == Direction::Out && stream.video)
            })
        })
        .unwrap_or(false)
}

/// Whether each interface's Call output was last asked to be muted, and
/// the turn its writes take one at a time.
static CALL_MUTES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
static CALL_MUTING: Mutex<()> = Mutex::new(());

/// Mutes this computer's Call sound output in avb-endpointd on
/// `interface`, or lets it be heard again: muted, it sends silence and
/// stays bound. On a thread of its own, as the settings file waits for
/// its lock. Each thread writes what was asked last, one at a time, so
/// a mute asked just after an unmute is never undone by it.
pub fn mute_call(interface: &str, muted: bool) {
    {
        let mut mutes = CALL_MUTES.lock().unwrap_or_else(PoisonError::into_inner);
        match mutes.iter_mut().find(|(asked, _)| asked == interface) {
            Some((_, last)) => *last = muted,
            None => mutes.push((interface.to_owned(), muted)),
        }
    }
    let interface = interface.to_owned();
    let _ = std::thread::Builder::new()
        .name("plaa-call-mute".into())
        .spawn(move || {
            let _turn = CALL_MUTING.lock().unwrap_or_else(PoisonError::into_inner);
            let last = CALL_MUTES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|(asked, _)| *asked == interface)
                .map(|(_, last)| *last);
            if let Some(muted) = last {
                write_call_muted(&interface, muted);
            }
        });
}

/// Mutes the Call output on `interface` and drops its Call input's least delay and its video output's lag, as the app taking calls starts and stops.
pub fn end_call_before_going(interface: &str) {
    let _turn = CALL_MUTING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, last)) = CALL_MUTES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter_mut()
        .find(|(asked, _)| asked == interface)
    {
        *last = true;
    }
    let edited = config::edit(interface, |file| {
        if let Some(entity) = file.default_entity_mut() {
            entity.set_call_muted(true);
            entity.set_call_least_delay(None);
            entity.set_video_lag(None);
        }
    });
    if let Err(error) = edited {
        eprintln!("avb-media: could not end the call on {interface}: {error}");
    }
}

fn write_call_muted(interface: &str, muted: bool) {
    let edited = config::edit(interface, |file| {
        if let Some(entity) = file.default_entity_mut() {
            entity.set_call_muted(muted);
        }
    });
    if let Err(error) = edited {
        eprintln!("avb-media: could not mute the call on {interface}: {error}");
    }
}

/// Whether a status read a [`STATUS_LAG`] after silence was asked still says it is heard.
pub(crate) fn still_heard(asked_at: Instant, muted_now: Option<(bool, Instant)>) -> bool {
    muted_now.is_some_and(|(muted, read_at)| {
        !muted
            && read_at
                .checked_duration_since(asked_at)
                .is_some_and(|after| after >= STATUS_LAG)
    })
}

/// A delay as avb-endpointd's settings hold it, in nanoseconds, none for none or zero.
fn nanos_in_file(least: Option<Duration>) -> Option<u64> {
    least
        .filter(|least| !least.is_zero())
        .map(|least| u64::try_from(least.as_nanos()).unwrap_or(u64::MAX))
}

/// The default entity's video output lag in `file`, none where it has no video output.
fn video_lag(file: &config::Config) -> Option<Option<u64>> {
    file.default_entity()?
        .streams
        .iter()
        .find(|stream| stream.is_video_output())
        .map(|stream| stream.video_lag_ns)
}

/// The default entity's Call input least delay in `file`, none where it has no Call input.
fn call_least_delay(file: &config::Config) -> Option<Option<u64>> {
    file.default_entity()?
        .streams
        .iter()
        .find(|stream| stream.call && stream.direction == Direction::In)
        .map(|stream| stream.least_delay)
}

/// The streams of this computer's entity avb-endpointd keeps from their
/// sound devices, as its status on the interface says, read at most once
/// a [`LOOK`].
pub(crate) struct AudioErrors {
    interface: String,
    read_at: Option<Instant>,
    errors: Vec<AudioError>,
    pipewire_alsa_missing: bool,
    /// How long after its presentation time the Call input plays, and how
    /// long the Call output's samples wait from capture beyond what its
    /// presentation times take back, as the status says.
    call_playout: Option<Duration>,
    call_unstamped: Option<Duration>,
    /// Whether the Call output sends silence, as the status said when it
    /// was last read.
    call_output_muted: Option<bool>,
    /// The Call input's least delay last asked, and when, until the file is checked for it.
    call_delay_asked: Option<(Option<u64>, Instant)>,
    /// The video output's lag last asked, and when, until the file is checked for it.
    video_lag_asked: Option<(Option<u64>, Instant)>,
}

impl AudioErrors {
    pub(crate) fn new(interface: &str) -> Self {
        AudioErrors {
            interface: interface.to_owned(),
            read_at: None,
            errors: Vec::new(),
            pipewire_alsa_missing: false,
            call_playout: None,
            call_unstamped: None,
            call_output_muted: None,
            call_delay_asked: None,
            video_lag_asked: None,
        }
    }

    /// Reads the status again once it is due; whether the errors changed.
    pub(crate) fn turn(&mut self) -> bool {
        if self.read_at.is_some_and(|at| at.elapsed() < LOOK) {
            return false;
        }
        self.read_at = Some(Instant::now());
        self.check_call_delay();
        self.check_video_lag();
        let status = status::read(&self.interface);
        (self.call_playout, self.call_unstamped) =
            status.as_ref().map(call_timing).unwrap_or_default();
        self.call_output_muted = status.as_ref().and_then(call_output_muted);
        let errors = status
            .map(|status| audio_errors(&status))
            .unwrap_or_default();
        let missing = !errors.is_empty() && pipewire_alsa_missing();
        let changed = errors != self.errors || missing != self.pipewire_alsa_missing;
        self.errors = errors;
        self.pipewire_alsa_missing = missing;
        changed
    }

    pub(crate) fn errors(&self) -> &[AudioError] {
        &self.errors
    }

    pub(crate) fn pipewire_alsa_missing(&self) -> bool {
        self.pipewire_alsa_missing
    }

    pub(crate) fn call_playout(&self) -> Option<Duration> {
        self.call_playout
    }

    pub(crate) fn call_unstamped(&self) -> Option<Duration> {
        self.call_unstamped
    }

    /// Whether the Call output sends silence, as the status said, and
    /// when it was read.
    pub(crate) fn call_output_muted(&self) -> Option<(bool, Instant)> {
        Some((self.call_output_muted?, self.read_at?))
    }

    /// Has the daemon play the Call input at least `least` after its
    /// presentation time, or as soon as it can where none.
    pub(crate) fn set_call_least_delay(&mut self, least: Option<Duration>) {
        self.call_delay_asked = Some((nanos_in_file(least), Instant::now()));
        self.write_call_least_delay(least);
    }

    fn write_call_least_delay(&self, least: Option<Duration>) {
        let interface = self.interface.clone();
        let _ = std::thread::Builder::new()
            .name("plaa-call-delay".into())
            .spawn(move || {
                let edited = config::edit(&interface, |file| {
                    if let Some(entity) = file.default_entity_mut() {
                        entity.set_call_least_delay(least);
                    }
                });
                if let Err(error) = edited {
                    eprintln!(
                        "avb-media: could not delay the call's sound on {interface}: {error}"
                    );
                }
            });
    }

    /// Has the daemon state, and its camera follow, the video output's pictures going `lag` after their capture.
    pub(crate) fn set_video_lag(&mut self, lag: Option<Duration>) {
        self.video_lag_asked = Some((nanos_in_file(lag), Instant::now()));
        self.write_video_lag(lag);
    }

    fn write_video_lag(&self, lag: Option<Duration>) {
        let interface = self.interface.clone();
        let _ = std::thread::Builder::new()
            .name("plaa-video-lag".into())
            .spawn(move || {
                let edited = config::edit(&interface, |file| {
                    if let Some(entity) = file.default_entity_mut() {
                        entity.set_video_lag(lag);
                    }
                });
                if let Err(error) = edited {
                    eprintln!(
                        "avb-media: could not state the video offset on {interface}: {error}"
                    );
                }
            });
    }

    /// Asks again for the last video lag where, a [`STATUS_LAG`] on, the file lacks it.
    fn check_video_lag(&mut self) {
        let Some((asked, asked_at)) = self.video_lag_asked else {
            return;
        };
        if asked_at.elapsed() < STATUS_LAG {
            return;
        }
        self.video_lag_asked = None;
        let held = config::path(&self.interface)
            .and_then(|path| config::load(&path).ok())
            .and_then(|file| video_lag(&file));
        if held.is_some_and(|held| held != asked) {
            self.write_video_lag(asked.map(Duration::from_nanos));
        }
    }

    /// Asks again for the last least delay where, a [`STATUS_LAG`] on, the file lacks it.
    fn check_call_delay(&mut self) {
        let Some((asked, asked_at)) = self.call_delay_asked else {
            return;
        };
        if asked_at.elapsed() < STATUS_LAG {
            return;
        }
        self.call_delay_asked = None;
        let held = config::path(&self.interface)
            .and_then(|path| config::load(&path).ok())
            .and_then(|file| call_least_delay(&file));
        if held.is_some_and(|held| held != asked) {
            self.write_call_least_delay(asked.map(Duration::from_nanos));
        }
    }
}

/// How long after its presentation time the default entity's Call input
/// plays, and how long its Call output's samples wait from capture beyond
/// what their presentation times take back, as `status` says.
fn call_timing(status: &DaemonStatus) -> (Option<Duration>, Option<Duration>) {
    let calls = || {
        status
            .endpoints
            .iter()
            .filter(|entity| entity.default)
            .flat_map(|entity| &entity.streams)
            .filter(|stream| stream.call)
    };
    let nanos = |nanos: i64| u64::try_from(nanos).ok().map(Duration::from_nanos);
    let playout = calls()
        .filter(|stream| stream.direction == Direction::In)
        .find_map(|stream| stream.playout_ns)
        .and_then(nanos);
    let unstamped = calls()
        .filter(|stream| stream.direction == Direction::Out)
        .find_map(|stream| Some(stream.capture_lag_ns? - stream.capture_stamped_ns.unwrap_or(0)))
        .and_then(nanos);
    (playout, unstamped)
}

/// Whether this computer's Call output sends silence, as `status` says.
fn call_output_muted(status: &DaemonStatus) -> Option<bool> {
    status
        .endpoints
        .iter()
        .filter(|entity| entity.default)
        .flat_map(|entity| &entity.streams)
        .find(|stream| stream.call && stream.direction == Direction::Out)
        .map(|stream| stream.muted)
}

/// Whether to ask again for the Call output to be heard in call `call`:
/// plaa last asked for it at `asked_at`, and `muted_now`, what the status
/// said and when it was read, says the daemon still sends silence a
/// [`STATUS_LAG`] after, too late to be a status saved before it took the
/// ask. The daemon mutes the output by itself once nobody holds
/// plaa's name on the bus, or the bus does not say, and does not undo
/// that. plaa, back with the call still under way, does: while it holds
/// the name (`holds_name`), and once a call, `heard_again` being the call
/// it last did so in, so that a bus that still does not answer leaves the
/// call silent rather than heard by turns.
pub(crate) fn unmute_again(
    asked_at: Instant,
    muted_now: Option<(bool, Instant)>,
    holds_name: bool,
    call: u64,
    heard_again: Option<u64>,
) -> bool {
    holds_name
        && heard_again != Some(call)
        && muted_now.is_some_and(|(muted, read_at)| {
            muted
                && read_at
                    .checked_duration_since(asked_at)
                    .is_some_and(|after| after >= STATUS_LAG)
        })
}

/// Whether PipeWire runs in this session while ALSA's default devices,
/// which avb-endpointd opens, don't reach it: pipewire-alsa puts the file
/// that makes them PipeWire's among ALSA's settings.
fn pipewire_alsa_missing() -> bool {
    let running = std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|folder| PathBuf::from(folder).join("pipewire-0").exists());
    running && !std::path::Path::new("/etc/alsa/conf.d/99-pipewire-default.conf").exists()
}

/// The streams of this computer's entity, the daemon's default one, that
/// `status` says are kept from their sound devices.
fn audio_errors(status: &DaemonStatus) -> Vec<AudioError> {
    status
        .endpoints
        .iter()
        .filter(|entity| entity.default)
        .flat_map(|entity| &entity.streams)
        .filter_map(|stream| {
            Some(AudioError {
                stream: stream.name.clone(),
                output: stream.direction == Direction::Out,
                call: stream.call,
                error: stream.audio_error.clone()?,
            })
        })
        .collect()
}

/// What the daemon on `interface` says, once it says it runs, waiting up
/// to [`DAEMON_WAIT`] for it.
fn running(interface: &str) -> Option<DaemonStatus> {
    let since = Instant::now();
    loop {
        if let Some(status) = status::read(interface) {
            return Some(status);
        }
        if since.elapsed() > DAEMON_WAIT {
            return None;
        }
        std::thread::sleep(LOOK);
    }
}

/// Whether the daemon knows a setting, by the features it lists: video
/// inputs came with the version it tells, before the list.
fn knows(status: &DaemonStatus, feature: &str) -> bool {
    status.features.iter().any(|known| known == feature)
        || (feature == "video" && !status.version.is_empty())
}

/// The default entity's video output on `interface`, as the daemon
/// says it, read again each second: what plaa sends a camera on.
pub(crate) struct VideoOutputWatch {
    interface: String,
    /// The interface's address, its frames' source.
    mac: MacAddress,
    talker: Option<Talker>,
    looked: Option<Instant>,
}

impl VideoOutputWatch {
    pub(crate) fn new(interface: &str, mac: MacAddress) -> Self {
        Self {
            interface: interface.to_owned(),
            mac,
            talker: None,
            looked: None,
        }
    }

    pub(crate) fn turn(&mut self) {
        if self.looked.is_some_and(|looked| looked.elapsed() < LOOK) {
            return;
        }
        self.looked = Some(Instant::now());
        self.talker =
            status::read(&self.interface).and_then(|status| video_talker(&status, self.mac));
    }

    pub(crate) fn talker(&self) -> Option<Talker> {
        self.talker.clone()
    }
}

/// The default entity's video output in `status`, while the daemon
/// advertises its stream: none before MAAP gives it an address.
fn video_talker(status: &DaemonStatus, mac: MacAddress) -> Option<Talker> {
    let entity = status
        .endpoints
        .iter()
        .find(|entity| entity.default && !entity.held)?;
    let talker = entity
        .streams
        .iter()
        .filter(|stream| stream.direction == Direction::Out && stream.video)
        .find_map(|stream| stream.talker.as_ref())?;
    talker_of(talker, mac)
}

/// A video output's stream as the daemon says it, read.
fn talker_of(talker: &TalkerStatus, mac: MacAddress) -> Option<Talker> {
    let hex = |text: &str| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok();
    Some(Talker {
        stream_id: hex(&talker.stream_id)?,
        destination: talker.destination.parse().ok()?,
        source: mac,
        vlan: talker.vlan,
        pcp: talker.pcp,
        interval: match talker.class.as_str() {
            "A" => Duration::from_micros(125),
            _ => Duration::from_micros(250),
        },
        max_frame_size: talker.max_frame_size,
        interval_frames: talker.interval_frames.max(1),
        transit: Duration::from_nanos(u64::from(talker.transit_ns)),
        offset: Duration::ZERO,
        format: StreamFormat(hex(&talker.format)?),
        listeners: usize::from(talker.ready),
    })
}

/// A device's name as audio programs show it, by PipeWire's node name,
/// which the daemon makes of the entity's ID: its playback device's for
/// an output, its recording device's for an input.
fn device_named(node: &str, input: bool) -> Option<String> {
    let host = cpal::default_host();
    let devices = match input {
        true => host.input_devices().ok()?,
        false => host.output_devices().ok()?,
    };
    devices
        .into_iter()
        .find(|device| device.id().is_ok_and(|id| id.id() == node))
        .and_then(|device| Some(device.description().ok()?.name().to_owned()))
}

pub(crate) struct Daemon {
    interface: String,
    /// The default entity: at its usual instance until the daemon says
    /// where.
    entity: EntityId,
    sound: Arc<Sound>,
    /// What the daemon said last, while it runs.
    status: Option<DaemonStatus>,
    /// Why the daemon does not run, where it cannot.
    blocked: Option<String>,
    /// The entity's playback and recording devices, while the daemon
    /// gives them.
    playback: Option<String>,
    recording: Option<String>,
    feed: Option<Feed>,
    /// Plays the stream the entity's input takes, while it takes one,
    /// into `into`.
    listen: Option<Feed>,
    /// Where that stream plays: a player's buffer, or the sound output
    /// where none.
    into: Option<SharedBuffer>,
    /// The device the listening feed would not open on, not tried again
    /// until it changes.
    listen_failed: Option<String>,
    looked: Option<Instant>,
}

impl Daemon {
    pub(crate) fn new(interface: &str, mac: MacAddress, sound: Arc<Sound>) -> Self {
        Self {
            interface: interface.to_owned(),
            entity: avb_endpointd::entity_id(mac, config::DEFAULT_INSTANCE),
            sound,
            status: None,
            blocked: None,
            playback: None,
            recording: None,
            feed: None,
            listen: None,
            into: None,
            listen_failed: None,
            looked: None,
        }
    }

    pub(crate) fn entity_id(&self) -> EntityId {
        self.entity
    }

    /// What the daemon says of its default entity, while it runs.
    fn listed(&self) -> Option<&EndpointStatus> {
        self.status
            .as_ref()?
            .endpoints
            .iter()
            .find(|entity| entity.default)
    }

    pub(crate) fn state(&self) -> TalkerState {
        if let Some(why) = &self.blocked {
            return TalkerState::Blocked(why.clone());
        }
        let Some(entity) = self.listed() else {
            return TalkerState::Waiting;
        };
        let interface = &self.interface;
        if entity.held {
            return TalkerState::Blocked(format!(
                "another program, such as an older plaa, runs an entity with this computer's ID on {interface}"
            ));
        }
        let output = entity
            .streams
            .iter()
            .find(|stream| stream.direction == Direction::Out && !stream.clock);
        let Some(output) = output else {
            return TalkerState::Waiting;
        };
        match output.blocked {
            _ if output.state == "streaming" => TalkerState::Streaming,
            Some(Blocked::NoClock) => TalkerState::Blocked(format!(
                "{interface} has no PTP hardware clock to time a stream by"
            )),
            Some(Blocked::NoDevice) => TalkerState::Blocked(
                "avb-endpointd could not make the entity's playback device: PipeWire may not run"
                    .to_owned(),
            ),
            _ => TalkerState::Waiting,
        }
    }

    /// How gptpd stands on the interface, as the daemon says.
    pub(crate) fn ptp(&self) -> Ptp {
        let Some(status) = &self.status else {
            return Ptp::Unknown;
        };
        match (status.setup, &status.clock) {
            (Some(Setup::Gptpd), _) => Ptp::Starting,
            (Some(Setup::NoGptpd), _) => Ptp::Missing(None),
            (Some(Setup::Refused), _) => {
                Ptp::Missing(Some(format!("another PTP daemon holds {}", self.interface)))
            }
            (_, Some(clock)) => Ptp::Running(Clock {
                priority1: clock.priority1.unwrap_or(u8::MAX),
                grandmaster: clock.grandmaster_is_us,
                config: format!("/etc/gptpd/{}.conf", self.interface),
            }),
            _ => Ptp::Unknown,
        }
    }

    /// Why plaa's input takes only what comes to the port: AVB Lite
    /// reserves no streams.
    pub(crate) fn listen_blocked(&self) -> Option<ListenBlocked> {
        let clock = self.status.as_ref()?.clock.as_ref()?;
        clock.end_to_end.then_some(ListenBlocked::AvbLite)
    }

    /// Looks again, each second, how the daemon stands, and for the
    /// entity's devices: feeds the playback device what plaa plays while
    /// it is there, and plays the recording device while the entity's
    /// input takes a stream.
    pub(crate) fn turn(&mut self, controller: &Controller) {
        if self.looked.is_some_and(|looked| looked.elapsed() < LOOK) {
            return;
        }
        self.looked = Some(Instant::now());
        self.status = status::read(&self.interface);
        self.blocked = match self.status {
            Some(_) => None,
            None => self.why_not_running(),
        };
        let listed = self.listed().filter(|entity| !entity.held).map(|entity| {
            u64::from_str_radix(entity.entity_id.trim_start_matches("0x"), 16).map(EntityId)
        });
        let Some(Ok(entity)) = listed else {
            self.playback = None;
            self.recording = None;
            self.stop();
            return;
        };
        if entity != self.entity {
            self.entity = entity;
            self.playback = None;
            self.recording = None;
            self.stop();
        }
        let id = entity.0;
        if self.feed.is_none() {
            self.playback = device_named(&format!("avb-{id:016x}-out-1"), false);
        }
        if self.feed.is_none()
            && let Some(device) = &self.playback
        {
            self.sound.set_channels(CHANNELS);
            let source = Source::Shared(self.sound.buffer());
            let sink = Sink::Device {
                name: Some(device.clone()),
                first_channel: 0,
            };
            match Feed::start("plaa-daemon", source, sink) {
                Ok(feed) => self.feed = Some(feed),
                Err(error) => eprintln!("plaa: could not play into {device}: {error}"),
            }
        }
        if bound_input(controller, entity).is_none() {
            self.listen = None;
            self.listen_failed = None;
            return;
        }
        if self.listen.is_none() {
            self.recording = device_named(&format!("avb-{id:016x}-in-1"), true);
        }
        if self.listen.is_none()
            && let Some(device) = &self.recording
            && self.listen_failed.as_ref() != Some(device)
        {
            let source = Source::Device {
                name: Some(device.clone()),
                first_channel: 0,
            };
            let sink = match &self.into {
                Some(buffer) => Sink::Shared(buffer.clone()),
                None => Sink::Device {
                    name: None,
                    first_channel: 0,
                },
            };
            match Feed::start("plaa-daemon-listen", source, sink) {
                Ok(feed) => {
                    self.listen = Some(feed);
                    self.listen_failed = None;
                }
                Err(error) => {
                    eprintln!("plaa: could not listen to {device}: {error}");
                    self.listen_failed = Some(device.clone());
                }
            }
        }
    }

    /// Why the daemon does not run on the interface, where it cannot, as
    /// its unit says; none while it starts.
    fn why_not_running(&self) -> Option<String> {
        if !installed() {
            return Some(
                "avb-endpointd, which runs this computer's entity, is not installed".to_owned(),
            );
        }
        let interface = &self.interface;
        match unit::state(interface).ok()? {
            UnitState::Active | UnitState::Inactive => None,
            UnitState::Refused => Some(format!(
                "another person's avb-endpointd runs the entities on {interface}"
            )),
            UnitState::NoInterface => Some(format!("avb-endpointd finds no interface {interface}")),
            UnitState::BadConfig => {
                let path = config::path(interface).unwrap_or_default();
                Some(format!("avb-endpointd cannot read {}", path.display()))
            }
            UnitState::Failed => Some(format!(
                "avb-endpointd stopped on {interface}: see journalctl --user -u {}",
                unit::name(interface).unwrap_or_default()
            )),
        }
    }

    /// Plays the stream the entity's input takes into `buffer` from now
    /// on, or on the sound output where none, starting again where it
    /// plays already.
    pub(crate) fn listen_into(&mut self, buffer: Option<SharedBuffer>) {
        if self.into == buffer {
            return;
        }
        self.into = buffer;
        self.listen = None;
        self.listen_failed = None;
        self.looked = None;
    }

    /// What plays arrives at another rate: the feed takes the new buffer.
    pub(crate) fn sound_changed(&mut self) {
        if self.feed.is_some() {
            self.feed = None;
            self.looked = None;
        }
    }

    fn stop(&mut self) {
        self.feed = None;
        self.listen = None;
        self.listen_failed = None;
    }
}

#[cfg(test)]
mod tests {
    use avb_endpointd::status::StreamStatus;

    use super::*;

    fn stream(name: &str, direction: Direction, call: bool, error: Option<&str>) -> StreamStatus {
        let mut stream = StreamStatus::default();
        stream.name = name.into();
        stream.direction = direction;
        stream.call = call;
        stream.audio_error = error.map(Into::into);
        stream
    }

    #[test]
    fn the_call_outputs_silence_is_read_from_this_computers_entity() {
        let mut call = stream("Call", Direction::Out, true, None);
        call.muted = true;
        let mut own = EndpointStatus::default();
        own.default = true;
        own.streams = vec![
            stream("Playback", Direction::Out, false, None),
            stream("Call", Direction::In, true, None),
            call,
        ];
        let mut other = EndpointStatus::default();
        let mut others = stream("Call", Direction::Out, true, None);
        others.muted = false;
        other.streams = vec![others];
        let mut status = DaemonStatus::default();
        status.endpoints = vec![other, own];
        assert_eq!(call_output_muted(&status), Some(true));
        status.endpoints.pop();
        assert_eq!(call_output_muted(&status), None);
    }

    #[test]
    fn a_call_the_daemon_muted_by_itself_is_heard_again_once() {
        let asked = Instant::now();
        let later = |by: Duration| asked + by;
        let again = |asked_at, muted_now| unmute_again(asked_at, muted_now, true, 7, None);
        // Muted well after plaa asked for it to be heard: the daemon muted
        // it, so plaa asks again.
        assert!(again(asked, Some((true, later(STATUS_LAG)))));
        // Read too soon after the ask for the daemon to have saved what it
        // took: 2 s after, its status may be the one saved before.
        assert!(!again(asked, Some((true, later(Duration::from_secs(2))))));
        // Read before the ask.
        assert!(!again(later(STATUS_LAG), Some((true, asked))));
        assert!(!again(asked, Some((false, later(STATUS_LAG * 2)))));
        assert!(!again(asked, None));
        // Not while plaa does not hold its name, nor twice in a call.
        let muted = Some((true, later(STATUS_LAG)));
        assert!(!unmute_again(asked, muted, false, 7, None));
        assert!(!unmute_again(asked, muted, true, 7, Some(7)));
        assert!(unmute_again(asked, muted, true, 8, Some(7)));
    }

    #[test]
    fn a_silence_the_daemon_wrote_over_is_asked_again() {
        let asked = Instant::now();
        let later = |by: Duration| asked + by;
        assert!(still_heard(asked, Some((false, later(STATUS_LAG)))));
        // A status saved before the daemon took the ask.
        assert!(!still_heard(
            asked,
            Some((false, later(Duration::from_secs(2))))
        ));
        assert!(!still_heard(later(STATUS_LAG), Some((false, asked))));
        assert!(!still_heard(asked, Some((true, later(STATUS_LAG)))));
        assert!(!still_heard(asked, None));
    }

    #[test]
    fn the_call_inputs_least_delay_is_read_as_the_file_holds_it() {
        assert_eq!(nanos_in_file(None), None);
        assert_eq!(nanos_in_file(Some(Duration::ZERO)), None);
        assert_eq!(
            nanos_in_file(Some(Duration::from_nanos(54_667_000))),
            Some(54_667_000)
        );
        let call = |direction, least_delay| config::StreamConfig {
            call: true,
            least_delay: Some(least_delay),
            ..config::StreamConfig::new(direction)
        };
        let mut entity = config::EndpointConfig::default_entity("here", 112);
        entity.streams.push(call(Direction::Out, 1));
        entity.streams.push(call(Direction::In, 54_667_000));
        let mut file = config::Config::default();
        file.endpoints.push(entity);
        assert_eq!(call_least_delay(&file), Some(Some(54_667_000)));
        let mut cleared = file.clone();
        if let Some(entity) = cleared.default_entity_mut() {
            entity.set_call_least_delay(None);
        }
        assert_eq!(call_least_delay(&cleared), Some(None));
        let mut none = file;
        if let Some(entity) = none.default_entity_mut() {
            entity
                .streams
                .retain(|stream| !(stream.call && stream.direction == Direction::In));
        }
        assert_eq!(call_least_delay(&none), None);
    }

    #[test]
    fn only_this_computers_streams_kept_from_their_devices_are_told() {
        let mut own = EndpointStatus::default();
        own.default = true;
        own.streams = vec![
            stream("Playback", Direction::Out, false, None),
            stream(
                "Call",
                Direction::Out,
                true,
                Some("no audio device named No such microphone"),
            ),
            stream(
                "Call",
                Direction::In,
                true,
                Some("The requested audio device is not available."),
            ),
        ];
        let mut other = EndpointStatus::default();
        other.streams = vec![stream("Out", Direction::Out, false, Some("not ours"))];
        let mut status = DaemonStatus::default();
        status.endpoints = vec![other, own];
        assert_eq!(
            audio_errors(&status),
            vec![
                AudioError {
                    stream: "Call".into(),
                    output: true,
                    call: true,
                    error: "no audio device named No such microphone".into(),
                },
                AudioError {
                    stream: "Call".into(),
                    output: false,
                    call: true,
                    error: "The requested audio device is not available.".into(),
                },
            ]
        );
    }
}
