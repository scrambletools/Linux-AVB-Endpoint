//! The talkers' video streams plaa watches, on Linux and on a Mac: each
//! stream's ID and address read from its talker's stream output, the
//! stream reserved on the port (`avb_stream::reservation`), and its frames
//! taken as they come (`avb_stream::cvf::receive`, or `rvf::receive` for
//! raw video). One reservation serves
//! them all, made as the first is watched and withdrawn as the last stops.
//! On a Mac it is plaa's own participants' beside the system's, which
//! keeps the port, and the pictures are timed by macOS's gPTP clock; there
//! it also declares plaa's own entity's video and Call outputs during a
//! call, says when a listener is ready for each, and listens to the stream
//! its Call input takes.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, SyncSender, TrySendError};
use std::time::Duration;

use atdecc::aem::StreamInfoFlags;
use atdecc::controller::Controller;
use atdecc::descriptor::DescriptorType;
use atdecc::stream_format::StreamFormat;
use atdecc::{EntityId, Instant};
use avb_mrp::msrp::TalkerDeclaration;
#[cfg(target_os = "macos")]
use avb_mrp::msrp::{Domain, ListenerState};
use avb_mrp::sharing::Notice;
use avb_net::MacAddress;
use avb_stream::cvf::receive::Receiving;
use avb_stream::reservation::{Heard, Reservation};
use avb_stream::rvf;

use crate::runtime::Input;
use crate::video::{Counts, WatchState, Watched as Picture};

/// A stream's end: an entity, and its stream output's index.
type End = (EntityId, u16);

/// How often plaa looks for a program sharing the port's participant,
/// running its own until one does.
const LOOK: Duration = Duration::from_secs(2);

/// How long plaa waits for a program whose participant it shared, gone
/// without saying, before it runs its own.
const BACK: Duration = Duration::from_secs(3);

/// How often a talker's stream output is asked for its stream's ID and
/// address, while they are unknown.
const ASK_EVERY: Duration = Duration::from_secs(2);

/// How long after its last frame a stream still counts as coming.
const FLOWING: Duration = Duration::from_secs(1);

/// How often plaa's own participants declare everything again beside a
/// Mac's, whose frames they may not all see.
#[cfg(target_os = "macos")]
const AGAIN: Duration = Duration::from_millis(200);

struct Watched {
    talker: End,
    sink: SyncSender<Picture>,
    counts: Arc<Counts>,
    raw_counts: Arc<rvf::Counts>,
    /// Its stream's ID, and its address where the talker says it.
    stream: Option<(u64, Option<MacAddress>)>,
    /// The format its talker sends, which says how its frames are taken.
    format: Option<StreamFormat>,
    asked_at: Option<Duration>,
    /// The reservation has been asked to listen to it.
    listening: bool,
    /// The talker's declaration, as the port registers it.
    declared: Option<TalkerDeclaration>,
    receiving: Option<Taking>,
    /// Why its frames cannot be taken.
    blocked: Option<String>,
    /// Its frames counted at the last turn, and when that count last
    /// rose.
    frames: u64,
    frame_at: Option<Duration>,
    /// Its frames come, whatever the port says of its reservation.
    flowing: bool,
}

/// A stream's frames being taken: compressed video, or raw; with the format its talker said, where it said one.
enum Taking {
    Coded(Receiving, Option<StreamFormat>),
    Raw(rvf::receive::Receiving, Option<StreamFormat>),
}

impl Taking {
    fn destination(&self) -> MacAddress {
        match self {
            Taking::Coded(receiving, _) => receiving.destination,
            Taking::Raw(receiving, _) => receiving.destination,
        }
    }

    fn format(&self) -> Option<StreamFormat> {
        match self {
            Taking::Coded(_, format) | Taking::Raw(_, format) => *format,
        }
    }
}

/// A channel for one kind of picture, each handed on to `sink` as a watched picture, `skipped` called for one it has no room for; it ends as the receiving sending on it stops.
fn forward<T: Send + 'static>(
    sink: SyncSender<Picture>,
    skipped: impl Fn() + Send + 'static,
    wrap: fn(T) -> Picture,
) -> io::Result<SyncSender<T>> {
    let (sender, taken) = std::sync::mpsc::sync_channel::<T>(2);
    std::thread::Builder::new()
        .name("avb-watch".into())
        .spawn(move || {
            while let Ok(picture) = taken.recv() {
                match sink.try_send(wrap(picture)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => skipped(),
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
        })?;
    Ok(sender)
}

/// Takes a stream's frames as its `format` says: raw video through `rvf`, else compressed video through `cvf`, as it was before its format was known.
fn take(
    interface: &str,
    stream_id: u64,
    destination: MacAddress,
    format: Option<StreamFormat>,
    watched: &Watched,
) -> io::Result<Taking> {
    let clock = crate::video::media_clock(interface);
    if let Some((format, raw)) = format.and_then(|format| Some((format, rvf::raw_format(format)?)))
    {
        let counts = watched.raw_counts.clone();
        let skipped = counts.clone();
        let sink = forward(
            watched.sink.clone(),
            move || {
                skipped.skipped.fetch_add(1, Ordering::Relaxed);
            },
            Picture::Raw,
        )?;
        let receiving = rvf::receive::Receiving::start_with_clock(
            interface,
            stream_id,
            destination,
            raw,
            sink,
            counts,
            clock,
        )?;
        return Ok(Taking::Raw(receiving, Some(format)));
    }
    let counts = watched.counts.clone();
    let skipped = counts.clone();
    let sink = forward(
        watched.sink.clone(),
        move || {
            skipped.skipped.fetch_add(1, Ordering::Relaxed);
        },
        Picture::Coded,
    )?;
    let receiving =
        Receiving::start_with_clock(interface, stream_id, destination, sink, counts, clock)?;
    Ok(Taking::Coded(receiving, format))
}

impl Watched {
    /// Notes whether its frames still come.
    fn follow(&mut self, since: Duration) {
        let frames = self.counts.frames.load(Ordering::Relaxed)
            + self.raw_counts.frames.load(Ordering::Relaxed);
        if frames != self.frames {
            self.frames = frames;
            self.frame_at = Some(since);
        }
        self.flowing = self.frame_at.is_some_and(|at| since < at + FLOWING);
    }

    fn state(&self, unavailable: bool) -> WatchState {
        // Pictures that come show, however the reservation stands.
        if self.flowing {
            return WatchState::Receiving;
        }
        if let Some(why) = &self.blocked {
            return WatchState::Blocked(why.clone());
        }
        if unavailable {
            return WatchState::Blocked(
                "the program sharing the port's reservations cannot listen for plaa now".into(),
            );
        }
        match (&self.stream, &self.declared) {
            (None, _) => WatchState::Finding,
            (Some(_), Some(declared)) => match declared.failure {
                Some(failure) => WatchState::Failed(failure.code),
                None => WatchState::Receiving,
            },
            (Some(_), None) => WatchState::Reserving,
        }
    }

    /// Where its frames come to: the talker's declaration's address, else
    /// the one its stream output gives.
    fn destination(&self) -> Option<MacAddress> {
        self.declared
            .as_ref()
            .map(|declared| declared.destination)
            .or(self.stream.and_then(|(_, destination)| destination))
            .filter(|mac| mac.0 != [0; 6])
    }
}

/// A stream's reservation as the entity taking it reports it: the talker's
/// declaration, as the port registers it, and whether plaa listens.
#[cfg(target_os = "macos")]
fn reported(
    declared: Option<&TalkerDeclaration>,
    listening: bool,
) -> atdecc::entity::InputReservation {
    let failure = declared.and_then(|declared| declared.failure);
    atdecc::entity::InputReservation {
        talker_registered: declared.is_some() && failure.is_none(),
        failure: failure.map(|failure| (failure.code, failure.bridge_id)),
        accumulated_latency: declared.map_or(0, |declared| declared.accumulated_latency),
        registering: listening,
    }
}

/// plaa's own talkers on a Mac: the declarations wanted and those the
/// reservation holds, the listeners the port registered for each, and the
/// SR classes' domains the bridge declares.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Talking {
    wanted: Vec<TalkerDeclaration>,
    declared: Vec<TalkerDeclaration>,
    listeners: HashMap<u64, ListenerState>,
    domains: Vec<Domain>,
}

/// A stream plaa's own entity on a Mac takes, as its Call input: plaa
/// listens to it on the port, and something else takes its frames.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hearing {
    stream_id: u64,
    /// The reservation has been asked to listen to it.
    listening: bool,
    /// Its talker's declaration, as the port registers it.
    declared: Option<TalkerDeclaration>,
}

pub(crate) struct Watcher {
    interface: String,
    mac: MacAddress,
    sender: Sender<Input>,
    reservation: Option<Reservation>,
    #[cfg(target_os = "linux")]
    generation: u64,
    look_at: Duration,
    /// When a shared participant went without saying.
    gone_at: Option<Duration>,
    /// The program sharing its participant cannot listen for plaa now.
    unavailable: bool,
    watched: HashMap<u64, Watched>,
    #[cfg(target_os = "macos")]
    talking: Talking,
    #[cfg(target_os = "macos")]
    hearing: Option<Hearing>,
    /// The stream a controller holds at plaa's own entity's video input.
    #[cfg(target_os = "macos")]
    held: Option<u64>,
}

impl Watcher {
    pub(crate) fn new(interface: &str, mac: MacAddress, sender: Sender<Input>) -> Self {
        Self {
            interface: interface.to_owned(),
            mac,
            sender,
            reservation: None,
            #[cfg(target_os = "linux")]
            generation: 0,
            look_at: Duration::ZERO,
            gone_at: None,
            unavailable: false,
            watched: HashMap::new(),
            #[cfg(target_os = "macos")]
            talking: Talking::default(),
            #[cfg(target_os = "macos")]
            hearing: None,
            #[cfg(target_os = "macos")]
            held: None,
        }
    }

    pub(crate) fn watch(
        &mut self,
        id: u64,
        talker: End,
        sink: SyncSender<Picture>,
        counts: (Arc<Counts>, Arc<rvf::Counts>),
    ) {
        let (counts, raw_counts) = counts;
        self.watched.insert(
            id,
            Watched {
                talker,
                sink,
                counts,
                raw_counts,
                stream: None,
                format: None,
                asked_at: None,
                listening: false,
                declared: None,
                receiving: None,
                blocked: None,
                frames: 0,
                frame_at: None,
                flowing: false,
            },
        );
    }

    pub(crate) fn unwatch(&mut self, since: Duration, id: u64) {
        let Some(watched) = self.watched.remove(&id) else {
            return;
        };
        let Some((stream_id, _)) = watched.stream else {
            return;
        };
        // Another watching the same stream keeps it reserved.
        if self.streams().contains(&stream_id) {
            return;
        }
        if let Some(reservation) = &mut self.reservation
            && watched.listening
        {
            reservation.unlisten(since, stream_id);
        }
    }

    /// The streams watched, by ID.
    fn streams(&self) -> HashSet<u64> {
        self.watched
            .values()
            .filter_map(|watched| watched.stream.map(|(stream_id, _)| stream_id))
            .collect()
    }

    /// The streams the reservation listens to: those watched, and on a
    /// Mac the one plaa's own entity hears.
    fn listened(&self) -> HashSet<u64> {
        #[allow(unused_mut)]
        let mut streams = self.streams();
        #[cfg(target_os = "macos")]
        streams.extend(self.hearing.map(|hearing| hearing.stream_id));
        streams
    }

    /// How each talker's video watched stands.
    pub(crate) fn states(&self) -> Vec<(End, WatchState)> {
        let mut states: Vec<(End, WatchState)> = self
            .watched
            .values()
            .map(|watched| (watched.talker, watched.state(self.unavailable)))
            .collect();
        states.sort_by_key(|(end, _)| *end);
        states.dedup_by_key(|(end, _)| *end);
        states
    }

    pub(crate) fn poll_timeout(&self) -> Option<Duration> {
        self.reservation
            .as_ref()
            .and_then(Reservation::poll_timeout)
    }

    pub(crate) fn handle_msrp(&mut self, since: Duration, bytes: &[u8]) {
        if let Some(reservation) = &mut self.reservation {
            reservation.handle_msrp(since, bytes);
        }
    }

    pub(crate) fn handle_mvrp(&mut self, since: Duration, bytes: &[u8]) {
        if let Some(reservation) = &mut self.reservation {
            reservation.handle_mvrp(since, bytes);
        }
    }

    /// What the program sharing its participant said.
    pub(crate) fn handle_shared(&mut self, since: Duration, notice: Notice) {
        let streams = self.listened();
        let heard = self
            .reservation
            .as_mut()
            .and_then(|reservation| reservation.handle_notice(notice, &streams));
        if let Some(heard) = heard {
            self.heard(since, heard);
        }
    }

    /// The connection `generation` to the program sharing its participant
    /// closed: plaa listens again through another, or its own after a
    /// moment.
    pub(crate) fn shared_closed(&mut self, since: Duration, generation: u64) {
        let ours = self.reservation.as_ref().and_then(Reservation::generation) == Some(generation);
        if ours {
            self.reservation = None;
            self.gone_at = Some(since);
            self.look_at = since;
            self.lost_participant();
        }
    }

    fn heard(&mut self, since: Duration, heard: Heard) {
        match heard {
            Heard::Talker(stream_id, declared) => {
                for watched in self.watched.values_mut() {
                    if watched.stream.map(|(id, _)| id) == Some(stream_id) {
                        watched.declared = declared;
                    }
                }
                #[cfg(target_os = "macos")]
                if let Some(hearing) = &mut self.hearing
                    && hearing.stream_id == stream_id
                {
                    hearing.declared = declared;
                }
                if let Some(reservation) = &mut self.reservation {
                    reservation.follow(since, stream_id, declared.as_ref());
                }
            }
            Heard::Unavailable => {
                self.unavailable = true;
                for watched in self.watched.values_mut() {
                    watched.listening = false;
                    watched.declared = None;
                }
                #[cfg(target_os = "macos")]
                if let Some(hearing) = &mut self.hearing {
                    hearing.listening = false;
                    hearing.declared = None;
                }
            }
            Heard::Available => self.unavailable = false,
            Heard::Leaving => self.take_over(since),
        }
    }

    /// The program sharing its participant stops, saying so, and leaves
    /// plaa's listeners registered: plaa runs its own participants at
    /// once, declares them again, and has the bridge declare again what
    /// they have yet to hear.
    fn take_over(&mut self, since: Duration) {
        self.reservation = None;
        self.lost_participant();
        if let Ok(own) = self.own_participants(since) {
            self.reservation = Some(own);
        }
        self.look_at = since + LOOK;
    }

    /// plaa's own participants on the port, VLAN 2 and the classes'
    /// domains declared. On Linux a LeaveAll has the bridge declare again
    /// what they have yet to hear. On a Mac they run beside the system's
    /// own, which keeps the port: never with a LeaveAll, which would have
    /// the bridge take the system's declarations off, and declaring
    /// everything again every `AGAIN`.
    fn own_participants(&self, since: Duration) -> io::Result<Reservation> {
        #[cfg(target_os = "linux")]
        let mut own = Reservation::own(&self.interface, self.mac, &self.sender)?;
        #[cfg(target_os = "macos")]
        let mut own =
            Reservation::own_beside_host(&self.interface, self.mac, &self.sender, Some(AGAIN))?;
        own.begin(since);
        #[cfg(target_os = "linux")]
        own.leave_all(since);
        Ok(own)
    }

    /// Declares plaa's own talkers, withdrawing those no longer wanted.
    /// The reservation stays while one is wanted, as while a stream is
    /// watched.
    #[cfg(target_os = "macos")]
    pub(crate) fn talk(&mut self, talkers: Vec<TalkerDeclaration>) {
        self.talking.wanted = talkers;
    }

    /// The talker plaa declares for the stream `stream_id`, and whether a
    /// listener behind the port is ready for it.
    #[cfg(target_os = "macos")]
    pub(crate) fn talker(&self, stream_id: u64) -> Option<(TalkerDeclaration, bool)> {
        let declared = *self
            .talking
            .declared
            .iter()
            .find(|declared| declared.stream_id == stream_id)?;
        let ready = self
            .talking
            .listeners
            .get(&stream_id)
            .is_some_and(|listener| listener.ready());
        Some((declared, ready))
    }

    /// Listens on the port to the stream plaa's own entity takes, or to
    /// none, for the bridge to send it here; its frames are taken
    /// elsewhere. The reservation stays while one is heard.
    #[cfg(target_os = "macos")]
    pub(crate) fn hear(&mut self, since: Duration, stream_id: Option<u64>) {
        if self.hearing.map(|hearing| hearing.stream_id) == stream_id {
            return;
        }
        if let Some(old) = self.hearing.take()
            && old.listening
            && !self.streams().contains(&old.stream_id)
            && let Some(reservation) = &mut self.reservation
        {
            reservation.unlisten(since, old.stream_id);
        }
        self.hearing = stream_id.map(|stream_id| Hearing {
            stream_id,
            listening: false,
            declared: None,
        });
    }

    /// The reservation of the stream plaa's own entity hears, as its entity reports it.
    #[cfg(target_os = "macos")]
    pub(crate) fn hearing(&self) -> atdecc::entity::InputReservation {
        self.hearing.map_or_else(Default::default, |hearing| {
            reported(hearing.declared.as_ref(), hearing.listening)
        })
    }

    /// Takes no frames of the stream `stream_id`, as a controller holds
    /// the video input bound to it, or of none: it stays reserved.
    #[cfg(target_os = "macos")]
    pub(crate) fn hold(&mut self, stream_id: Option<u64>) {
        self.held = stream_id;
    }

    /// The reservation of the stream `stream_id` where it is watched, and
    /// its counters while its frames are taken, as plaa's own entity
    /// reports them for its video input.
    #[cfg(target_os = "macos")]
    pub(crate) fn watching(
        &self,
        stream_id: u64,
    ) -> Option<(atdecc::entity::InputReservation, Option<[u32; 32]>)> {
        let watched = self
            .watched
            .values()
            .find(|watched| watched.stream.is_some_and(|(id, _)| id == stream_id))?;
        let counters = watched.receiving.is_some().then(|| {
            let [frames, lost, ..] = watched.counts.read();
            let [raw_frames, raw_lost, ..] = watched.raw_counts.read();
            crate::own::video_input_counters(frames + raw_frames, lost + raw_lost)
        });
        let reservation = reported(watched.declared.as_ref(), watched.listening);
        Some((reservation, counters))
    }

    /// Class B's domain as the bridge declares it, else its default.
    #[cfg(target_os = "macos")]
    pub(crate) fn class_b(&self) -> Domain {
        Domain::CLASS_B.registered(self.talking.domains.iter().copied())
    }

    /// Whether plaa wants its own talkers declared, or hears a stream of
    /// its own entity's.
    fn talks(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            !self.talking.wanted.is_empty() || self.hearing.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Declares the talkers wanted in the reservation, withdrawing those
    /// no longer wanted, and reads their listeners and the domains.
    #[cfg(target_os = "macos")]
    fn declare(&mut self, since: Duration) {
        let talking = &mut self.talking;
        let Some(reservation) = &mut self.reservation else {
            talking.declared.clear();
            talking.listeners.clear();
            return;
        };
        if talking.declared != talking.wanted {
            for old in &talking.declared {
                let kept = talking
                    .wanted
                    .iter()
                    .any(|wanted| wanted.stream_id == old.stream_id);
                if !kept {
                    reservation.withdraw_talker(since, old.stream_id);
                }
            }
            for wanted in &talking.wanted {
                if !talking.declared.contains(wanted) {
                    reservation.declare_talker(since, wanted);
                }
            }
            talking.declared.clone_from(&talking.wanted);
        }
        talking.listeners = talking
            .declared
            .iter()
            .filter_map(|declared| {
                let listener = reservation.listener_of(declared.stream_id)?;
                Some((declared.stream_id, listener))
            })
            .collect();
        talking.domains = reservation.registered_domains();
    }

    /// The participant plaa listened through went: plaa asks again in the
    /// next, and the talkers are as it says.
    fn lost_participant(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.talking.declared.clear();
            self.talking.listeners.clear();
            if let Some(hearing) = &mut self.hearing {
                hearing.listening = false;
                hearing.declared = None;
            }
        }
        self.unavailable = false;
        for watched in self.watched.values_mut() {
            watched.listening = false;
            watched.declared = None;
        }
    }

    /// Runs on the runtime's thread at each turn: finds the streams, keeps
    /// a reservation while any is watched, listens to them, and takes
    /// their frames. Whether how they stand changed.
    pub(crate) fn turn(
        &mut self,
        now: Instant,
        since: Duration,
        controller: &mut Controller,
    ) -> bool {
        let before = self.states();
        if self.watched.is_empty() && !self.talks() {
            if let Some(mut reservation) = self.reservation.take() {
                reservation.close(since);
            }
            self.gone_at = None;
            self.lost_participant();
            return before != self.states();
        }
        self.find(now, since, controller);
        self.reserve(since);
        if let Some(reservation) = &mut self.reservation {
            reservation.handle_timeout(since);
        }
        let streams = self.listened();
        let mut heard = Vec::new();
        let listens = self
            .reservation
            .as_ref()
            .and_then(Reservation::listens)
            .unwrap_or(false);
        if let Some(reservation) = &mut self.reservation {
            if listens && !self.unavailable {
                let mut asked = HashSet::new();
                for watched in self.watched.values_mut() {
                    if let (false, Some((stream_id, _))) = (watched.listening, watched.stream) {
                        watched.listening = true;
                        if asked.insert(stream_id)
                            && let Some(answer) = reservation.listen(stream_id)
                        {
                            heard.push(answer);
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                if let Some(hearing) = &mut self.hearing
                    && !hearing.listening
                {
                    hearing.listening = true;
                    if asked.insert(hearing.stream_id)
                        && let Some(answer) = reservation.listen(hearing.stream_id)
                    {
                        heard.push(answer);
                    }
                }
            }
            heard.extend(reservation.poll_heard(&streams));
        }
        for heard in heard {
            self.heard(since, heard);
        }
        self.receive();
        for watched in self.watched.values_mut() {
            watched.follow(since);
        }
        #[cfg(target_os = "macos")]
        self.declare(since);
        if let Some(reservation) = &mut self.reservation {
            reservation.send();
        }
        before != self.states()
    }

    /// Reads each watched talker's stream output for its stream's ID and
    /// address, asking again while they are unknown.
    fn find(&mut self, now: Instant, since: Duration, controller: &mut Controller) {
        for watched in self.watched.values_mut() {
            let (entity, index) = watched.talker;
            let info = controller
                .model(entity)
                .and_then(|model| model.stream_info(DescriptorType::STREAM_OUTPUT, index))
                .copied();
            // Some talkers give the ID without saying it is valid.
            let found = info.and_then(|info| {
                let destination = info
                    .flags
                    .contains(StreamInfoFlags::STREAM_DEST_MAC_VALID)
                    .then_some(info.stream_dest_mac);
                (info.stream_id.0 != 0).then_some((info.stream_id.0, destination))
            });
            watched.format = info.map(|info| info.stream_format).or(watched.format);
            match found {
                Some(stream) => {
                    if watched.stream.map(|(id, _)| id) != Some(stream.0) {
                        // Another stream than it listened to.
                        watched.listening = false;
                        watched.declared = None;
                        watched.receiving = None;
                    }
                    watched.stream = Some(stream);
                }
                None if watched
                    .asked_at
                    .is_none_or(|asked| since >= asked + ASK_EVERY) =>
                {
                    watched.asked_at = Some(since);
                    controller.refresh_stream(now, entity, DescriptorType::STREAM_OUTPUT, index);
                }
                None => {}
            }
        }
    }

    /// Shares the participant of a program serving the port's where one
    /// does, on Linux, else runs plaa's own; and leaves its own for one
    /// that starts. On a Mac no program shares the port's.
    fn reserve(&mut self, since: Duration) {
        let shared = self
            .reservation
            .as_ref()
            .is_some_and(Reservation::is_shared);
        if shared || since < self.look_at {
            return;
        }
        self.look_at = since + LOOK;
        #[cfg(target_os = "linux")]
        {
            let generation = self.generation + 1;
            if let Some(shared) =
                Reservation::share(&self.interface, &self.sender, generation, since)
            {
                self.generation = generation;
                // plaa's own go without a word: the bridge holds what they
                // declared until the shared one declares it.
                self.reservation = Some(shared);
                self.gone_at = None;
                self.lost_participant();
                return;
            }
        }
        if self.reservation.is_some() || self.gone_at.is_some_and(|gone| since < gone + BACK) {
            return;
        }
        match self.own_participants(since) {
            Ok(own) => {
                self.reservation = Some(own);
                self.gone_at = None;
                self.lost_participant();
            }
            Err(error) => {
                for watched in self.watched.values_mut() {
                    watched.blocked = Some(format!("cannot reserve the stream: {error}"));
                }
            }
        }
    }

    /// Takes each stream's frames once its address is known, from where
    /// it comes now.
    fn receive(&mut self) {
        for watched in self.watched.values_mut() {
            let (Some((stream_id, _)), Some(destination)) = (watched.stream, watched.destination())
            else {
                continue;
            };
            #[cfg(target_os = "macos")]
            if self.held == Some(stream_id) {
                watched.receiving = None;
                continue;
            }
            let format = watched.format;
            if watched.receiving.as_ref().is_some_and(|receiving| {
                receiving.destination() == destination && receiving.format() == format
            }) {
                continue;
            }
            watched.receiving = None;
            let receiving = take(&self.interface, stream_id, destination, format, watched);
            match receiving {
                Ok(receiving) => {
                    watched.receiving = Some(receiving);
                    watched.blocked = None;
                }
                Err(error) => {
                    watched.blocked = Some(format!("cannot take the stream's frames: {error}"));
                }
            }
        }
    }

    /// plaa goes: its own participants withdraw what they declared.
    pub(crate) fn close(&mut self, since: Duration) {
        self.watched.clear();
        if let Some(mut reservation) = self.reservation.take() {
            reservation.close(since);
        }
    }
}
