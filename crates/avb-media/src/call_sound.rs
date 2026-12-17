//! A call's sound on a Mac, through plaa's own entity's Call streams, as
//! avb-endpointd carries it on Linux: the default microphone, taken in
//! short chunks as a voice and sent on the Call output once a listener
//! behind the port is ready for it, and the stream the Call input takes
//! played on the default speakers. Both run in SR class B, timed by
//! macOS's gPTP clock. What the Call output sends tells whether the
//! microphone is heard at all, as plaa opens no second stream on it.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use atdecc::stream_format::StreamFormat;
use avb_net::MacAddress;
use avb_stream::audio::{Sink, Source};
use avb_stream::media::Media;
use avb_stream::{
    GroupConfig, GroupStream, Listener, ListenerConfig, MediaClock, TalkerGroup, TalkerStats,
};

use crate::AudioError;
use crate::mic_check::Heard;

/// The name the Call streams' errors go by, as avb-endpointd's.
const CALL: &str = "Call";

/// How long after a stream could not start it is tried again, as a
/// device may come back.
const AGAIN: Duration = Duration::from_secs(2);

/// The Call output as it sends: its stream, where to, its VLAN and
/// priority as reserved, its format, and how far ahead of sending the
/// presentation times are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sending {
    pub(crate) stream_id: u64,
    pub(crate) destination: MacAddress,
    pub(crate) vlan_id: u16,
    pub(crate) priority: u8,
    pub(crate) format: StreamFormat,
    pub(crate) transit: Duration,
}

/// The stream the Call input takes: its ID, where it comes to and its
/// format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Taking {
    pub(crate) stream_id: u64,
    pub(crate) destination: MacAddress,
    pub(crate) format: StreamFormat,
}

/// One way of the call's sound: what is wanted, what runs, and why it
/// could not start, if so, with when it is tried again.
struct Way<Wanted, Running> {
    running: Option<(Wanted, Running)>,
    failed: Option<(Wanted, String, Duration)>,
}

impl<Wanted, Running> Default for Way<Wanted, Running> {
    fn default() -> Self {
        Way {
            running: None,
            failed: None,
        }
    }
}

impl<Wanted: Copy + PartialEq, Running> Way<Wanted, Running> {
    /// Runs `wanted`, starting it with `start` where it does not run yet,
    /// and stops what runs that is no longer wanted, with `stopped` told.
    fn turn(
        &mut self,
        since: Duration,
        wanted: Option<Wanted>,
        start: impl FnOnce(Wanted) -> io::Result<Running>,
        stopped: impl FnOnce(Running),
    ) {
        if self
            .running
            .as_ref()
            .is_some_and(|(running, _)| Some(*running) != wanted)
            && let Some((_, running)) = self.running.take()
        {
            stopped(running);
        }
        if self
            .failed
            .as_ref()
            .is_some_and(|(failed, _, _)| Some(*failed) != wanted)
        {
            self.failed = None;
        }
        let due = self
            .failed
            .as_ref()
            .is_none_or(|(_, _, again)| since >= *again);
        if let Some(wanted) = wanted
            && self.running.is_none()
            && due
        {
            match start(wanted) {
                Ok(running) => {
                    self.running = Some((wanted, running));
                    self.failed = None;
                }
                Err(error) => self.failed = Some((wanted, error.to_string(), since + AGAIN)),
            }
        }
    }

    fn error(&self) -> Option<&str> {
        self.failed.as_ref().map(|(_, error, _)| error.as_str())
    }
}

/// The call's sound both ways on the interface.
pub(crate) struct CallSound {
    interface: String,
    mac: MacAddress,
    clock: Option<Arc<MediaClock>>,
    /// The Call output, a talker group of its one stream, whose loudest
    /// samples it keeps.
    sending: Way<Sending, TalkerGroup>,
    taking: Way<Taking, Listener>,
    /// The call's sound from here goes out as silence, the Call output
    /// still sending.
    muted: bool,
    /// When the Call output last sent the microphone's sound, not muted.
    heard: Heard,
    /// How long after its presentation time the stream taken plays has
    /// been told, once its device said.
    told_playout: bool,
    /// How often its device had run dry by then, as it waited for the
    /// stream's first frames and chose its delay: those after count apart.
    dry_settled: Option<u64>,
    /// The least the stream taken plays after its presentation time, as
    /// the call lines its sound up with its pictures.
    least: Duration,
}

impl CallSound {
    pub(crate) fn new(interface: &str, mac: MacAddress) -> Self {
        CallSound {
            interface: interface.to_owned(),
            mac,
            clock: None,
            sending: Way::default(),
            taking: Way::default(),
            muted: false,
            heard: Heard::default(),
            told_playout: false,
            dry_settled: None,
            least: Duration::ZERO,
        }
    }

    /// The Call output's and input's counters while each runs, by their place in GET_COUNTERS.
    pub(crate) fn counters(&self) -> (Option<[u32; 32]>, Option<[u32; 32]>) {
        let sent = self
            .sending
            .running
            .as_ref()
            .map(|(_, talker)| crate::own::output_counters(&talker.stats(0)));
        let taken = self
            .taking
            .running
            .as_ref()
            .map(|(_, listener)| crate::own::input_counters(&listener.stats()));
        (sent, taken)
    }

    /// How long after its presentation time the stream taken plays, once
    /// its device said.
    pub(crate) fn playout(&self) -> Option<Duration> {
        let (_, listener) = self.taking.running.as_ref()?;
        let (playout, _) = listener.stats().playout?;
        u64::try_from(playout).ok().map(Duration::from_nanos)
    }

    /// How long the Call output's samples waited from capture beyond what
    /// its presentation times take back, once measured.
    pub(crate) fn unstamped(&self) -> Option<Duration> {
        let (_, talker) = self.sending.running.as_ref()?;
        let (lag, stamped) = talker.stats(0).capture?;
        u64::try_from(lag - stamped).ok().map(Duration::from_nanos)
    }

    /// Plays the stream taken at least `least` after its presentation
    /// time, or as soon as it can where none.
    pub(crate) fn set_least_delay(&mut self, least: Option<Duration>) {
        self.least = least.unwrap_or_default();
        if let Some((_, listener)) = &self.taking.running {
            listener.set_least_delay(self.least);
        }
    }

    /// Sends silence on the Call output while `muted`, as avb-endpointd's
    /// does, so the call's other side hears nothing from here.
    pub(crate) fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some((_, talker)) = &self.sending.running {
            talker.set_muted(0, muted);
        }
    }

    /// Whether the microphone the Call output sends, not muted, has sent
    /// only zeros for a while, at `since`.
    pub(crate) fn mic_silent(&self, since: Duration) -> bool {
        self.heard.silent(since)
    }

    /// Sends and takes the Call streams as wanted, starting and stopping
    /// them as that changes. Whether an error changed.
    pub(crate) fn turn(
        &mut self,
        since: Duration,
        sending: Option<Sending>,
        taking: Option<Taking>,
    ) -> bool {
        let before = self.errors();
        let interface = &self.interface;
        let mac = self.mac;
        let muted = self.muted;
        let least = self.least;
        let dry_settled = self.dry_settled;
        let mut sending_anew = false;
        let mut taking_anew = false;
        let kept = &mut self.clock;
        let mut clock = || {
            kept.get_or_insert_with(|| Arc::new(crate::video::media_clock(interface)))
                .clone()
        };
        self.sending.turn(
            since,
            sending,
            |sending| {
                sending_anew = true;
                start_sending(interface, mac, sending, muted, clock())
            },
            |talker| tell_sent(&talker.stats(0)),
        );
        // The microphone's sound as sent, its time started again with a
        // new stream.
        if sending_anew {
            self.heard = Heard::default();
        }
        let peaks = self
            .sending
            .running
            .as_ref()
            .filter(|_| !self.muted)
            .map(|(_, talker)| talker.take_peaks(0));
        self.heard.hear(since, peaks);
        self.taking.turn(
            since,
            taking,
            |taking| {
                taking_anew = true;
                Listener::start(
                    ListenerConfig {
                        interface: interface.clone(),
                        stream_id: taking.stream_id,
                        destinations: vec![taking.destination],
                        format: taking.format,
                        sink: Sink::Device {
                            name: None,
                            first_channel: 0,
                        },
                        recovered: None,
                        channel_map: None,
                    },
                    clock(),
                )
                .inspect(|listener| listener.set_least_delay(least))
            },
            |listener| tell_took(&listener, dry_settled),
        );
        if taking_anew {
            self.told_playout = false;
            self.dry_settled = None;
        }
        if !self.told_playout
            && let Some((_, listener)) = &self.taking.running
            && let stats = listener.stats()
            && let Some((playout, _)) = stats.playout
        {
            eprintln!(
                "plaa: call sound plays {:.1} ms after its presentation time",
                playout as f64 / 1e6
            );
            self.told_playout = true;
            self.dry_settled = Some(stats.device_underruns);
        }
        before != self.errors()
    }

    /// The Call streams kept from their devices: those that could not
    /// start, and those whose device stopped after.
    pub(crate) fn errors(&self) -> Vec<AudioError> {
        let error = |output: bool, error: String| AudioError {
            stream: CALL.into(),
            output,
            call: true,
            error,
        };
        let sending = self
            .sending
            .error()
            .map(str::to_owned)
            .or_else(|| self.sending.running.as_ref()?.1.audio_error(0));
        let taking = self
            .taking
            .error()
            .map(str::to_owned)
            .or_else(|| self.taking.running.as_ref()?.1.audio_error());
        [(true, sending), (false, taking)]
            .into_iter()
            .filter_map(|(output, why)| Some(error(output, why?)))
            .collect()
    }
}

impl Drop for CallSound {
    /// Tells the counters of the streams still running as plaa closes,
    /// as a call's end does.
    fn drop(&mut self) {
        if let Some((_, talker)) = self.sending.running.take() {
            tell_sent(&talker.stats(0));
        }
        if let Some((_, listener)) = self.taking.running.take() {
            tell_took(&listener, self.dry_settled);
        }
    }
}

/// Starts the Call output: the default microphone, taken in short chunks
/// as a voice, sent as `sending` says, as silence while `muted`. It runs
/// as a group of one stream, as a plain talker does, as the group keeps
/// the loudest samples it sends.
fn start_sending(
    interface: &str,
    mac: MacAddress,
    sending: Sending,
    muted: bool,
    clock: Arc<MediaClock>,
) -> io::Result<TalkerGroup> {
    let media = Media::of(sending.format).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "not an AAF, AM824 or CRF format this talker sends",
        )
    })?;
    let group = TalkerGroup::start(
        GroupConfig {
            interface: interface.to_owned(),
            mac,
            rate: media.sample_rate(),
        },
        1,
        clock,
    )?;
    // Before its first frame.
    group.set_muted(0, muted);
    group.set_stream(
        0,
        Some(GroupStream {
            stream_id: sending.stream_id,
            destinations: vec![sending.destination],
            vlan_id: sending.vlan_id,
            priority: sending.priority,
            format: sending.format,
            max_transit_time: sending.transit,
            source: Source::Voice {
                name: None,
                first_channel: 0,
            },
            channels: media.channels(),
        }),
    )?;
    Ok(group)
}

/// What the Call output sent, as it stops.
fn tell_sent(stats: &TalkerStats) {
    eprintln!(
        "plaa: call sound sent {} frames, {} late, {} send errors, {} underruns, \
         device {} ppm, real time {}",
        stats.frames_sent,
        stats.frames_late,
        stats.send_errors,
        stats.underruns,
        stats.drift_ppm,
        stats.realtime,
    );
}

/// What the Call input took and how it played, as it stops: how often its
/// device ran dry, and how often of that after it settled, `dry_settled`
/// times before.
fn tell_took(listener: &Listener, dry_settled: Option<u64>) {
    let stats = listener.stats();
    let playout = stats.playout.map_or_else(
        || "unknown".to_owned(),
        |(playout, off)| {
            format!(
                "{:.1} ms (last {:+.2} ms)",
                playout as f64 / 1e6,
                off as f64 / 1e6
            )
        },
    );
    let after = dry_settled.map_or_else(String::new, |settled| {
        format!(
            " ({} after it settled)",
            stats.device_underruns.saturating_sub(settled)
        )
    });
    eprintln!(
        "plaa: call sound took {} frames, {} late, {} early, {} out of sequence, \
         {} interrupted, {} dropped here, device ran dry {} times{after}, {} ppm, \
         plays {} after its presentation time",
        stats.frames_received,
        stats.late,
        stats.early,
        stats.sequence_mismatches,
        stats.interrupted,
        stats.socket_drops,
        stats.device_underruns,
        stats.drift_ppm,
        playout,
    );
}
