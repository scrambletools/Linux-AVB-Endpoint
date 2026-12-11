//! Times a talker's AAF stream as it comes off the port, for as long as
//! asked, a slice at a time:
//!
//! `cargo run -p avb-media --example time-audio -- <interface> <entity> [output] [seconds] [slice seconds]`
//!
//! The entity is the talker's ID in hex; the output defaults to 0, the
//! run to 60 s and the slices to 30 s, which start on the clock's whole
//! slices in UTC. The stream is reserved on the port as plaa reserves the
//! video it watches, with no ACMP.
//!
//! For each slice and source address: frames taken, frames lost, frames
//! that came after a later one (reordered) or a second time (duplicated),
//! frames late (off the port after their presentation time), frames with
//! no presentation time, how long before presentation they came, and the
//! longest wait between frames.
//!
//! A frame's place in the talker's count is the one nearest its
//! presentation time that agrees with its sequence number. A place not
//! taken is lost once 128 frames have come after it, and counted in the
//! slice where that happens; a frame that comes before then is reordered.
//!
//! A frame's time is taken as the socket hands it over, in this
//! computer's monotonic time; presentation times go to it through gptpd's
//! gPTP time. The slices are summed up and printed on a thread of their
//! own, so frames keep being read as they come. Each wait of 2 ms or more
//! is printed as it ends, with the places it skipped. At the end, the
//! whole run per source.
//!
//! On Linux its raw sockets come from avb-netraw, as plaa's do.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use avb_media::{Config, Network};
use avb_net::stream::{FrameReceiver, avtp_payload};
use avb_stream::MediaClock;
use avb_stream::aaf;
use avb_stream::cvf::unwrap_timestamp;

/// A wait between frames this long or longer is printed.
const GAP: Duration = Duration::from_millis(2);

/// How many places a frame can come behind the highest one taken and
/// still be placed: half the sequence number's range.
const WINDOW: i64 = 128;

/// One source's frames in a slice, or in the whole run.
#[derive(Default)]
struct Tally {
    frames: u64,
    lost: u64,
    reordered: u64,
    duplicated: u64,
    late: u64,
    untimed: u64,
    /// How long before presentation each timed frame came, in
    /// milliseconds, negative where late.
    leads: Vec<f64>,
    /// The longest wait for a frame, in milliseconds.
    longest: f64,
}

impl Tally {
    fn add(&mut self, other: &mut Tally) {
        self.frames += other.frames;
        self.lost += other.lost;
        self.reordered += other.reordered;
        self.duplicated += other.duplicated;
        self.late += other.late;
        self.untimed += other.untimed;
        self.leads.append(&mut other.leads);
        self.longest = self.longest.max(other.longest);
    }

    fn say(&mut self) -> String {
        format!(
            "{} frames, {} lost, {} reordered, {} duplicated, {} late, {} untimed; \
             lead (ms) {}; longest wait {:.2} ms",
            self.frames,
            self.lost,
            self.reordered,
            self.duplicated,
            self.late,
            self.untimed,
            spread(&mut self.leads),
            self.longest
        )
    }
}

/// A slice's tallies, for the thread that prints them.
struct Slice {
    start: u64,
    end: u64,
    tallies: BTreeMap<[u8; 6], Tally>,
    /// Frames the socket dropped in the slice.
    drops: u64,
}

/// The highest place taken in the talker's count.
struct Head {
    place: i64,
    sequence: u8,
    stamp: Option<u32>,
    at: Duration,
}

/// How long the 32-bit presentation time takes to wrap, in nanoseconds.
const STAMP_WRAP: i64 = 1 << 32;

/// The last frame taken.
struct Last {
    at: Duration,
    source: [u8; 6],
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(interface), Some(entity)) = (args.first(), args.get(1)) else {
        eprintln!("usage: time-audio <interface> <entity> [output] [seconds] [slice seconds]");
        std::process::exit(2);
    };
    let entity = u64::from_str_radix(entity.trim_start_matches("0x"), 16).expect("entity in hex");
    let output: u16 = args
        .get(2)
        .map_or(0, |output| output.parse().expect("output"));
    let seconds: u64 = args
        .get(3)
        .map_or(60, |seconds| seconds.parse().expect("seconds"));
    let slice: u64 = args
        .get(4)
        .map_or(30, |slice| slice.parse().expect("slice seconds"));
    let network = Network::start(
        Config {
            interface: interface.clone(),
            controller_instance: 0xfc,
            talker: false,
            video_input: false,
            video_output: false,
            call_name: None,
            holds_wake_name: false,
        },
        || {},
    )
    .expect("plaa's side of the network starts");
    network.watch(true, Vec::new());
    let until = Instant::now() + Duration::from_secs(seconds);
    let (talker, stream_id, destination) = loop {
        let found = network
            .snapshot()
            .entities
            .iter()
            .find(|found| found.id.0 == entity)
            .and_then(|found| {
                let stream = found.outputs.iter().find(|stream| stream.index == output)?;
                let info = stream.info.as_ref()?;
                (info.stream_id.0 != 0).then(|| {
                    (
                        (found.id, stream.index),
                        info.stream_id.0,
                        info.stream_dest_mac,
                        format!("{}, format {:016x}", found.name, stream.format.0),
                    )
                })
            });
        if let Some((talker, stream_id, destination, said)) = found {
            println!(
                "{} watching {said}, stream {stream_id:016x} to {destination:?}",
                utc(wall_nanos())
            );
            break (talker, stream_id, destination);
        }
        assert!(
            Instant::now() < until,
            "no stream info for {entity:016x} output {output}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    // Reserves the stream on the port; its own reading takes only video,
    // so none of these frames.
    let _reserved = network.watch_video(talker);
    let receiver =
        FrameReceiver::open(interface, aaf::SUBTYPE, &[destination]).expect("the receiver opens");
    let clock = MediaClock::gptpd(interface);
    if !clock.locked() {
        println!("{} gPTP time is not locked yet", utc(wall_nanos()));
    }
    let (reports, reported) = mpsc::channel::<Slice>();
    let reporter = std::thread::spawn(move || report(reported));
    let slice_nanos = slice.max(1) * 1_000_000_000;
    let mut slice_start = wall_nanos() / slice_nanos * slice_nanos;
    let mut slices: BTreeMap<[u8; 6], Tally> = BTreeMap::new();
    let mut head: Option<Head> = None;
    let mut missing: BTreeSet<i64> = BTreeSet::new();
    let mut last: Option<Last> = None;
    let mut said_state = String::new();
    let mut looked = Instant::now();
    let mut buffer = vec![0u8; 2048];
    loop {
        let received = receiver.receive(&mut buffer, Some(Duration::from_millis(50)));
        let at = avb_net::clock::monotonic_now();
        let wall = wall_nanos();
        let done = Instant::now() >= until;
        if done && let Some(last) = &last {
            // Places still waited for at the end are lost.
            slices.entry(last.source).or_default().lost += missing.len() as u64;
            missing.clear();
        }
        if wall >= slice_start + slice_nanos || done {
            let _ = reports.send(Slice {
                start: slice_start,
                end: wall.min(slice_start + slice_nanos),
                tallies: std::mem::take(&mut slices),
                drops: receiver.dropped(),
            });
            slice_start = wall / slice_nanos * slice_nanos;
        }
        if done {
            break;
        }
        if looked.elapsed() >= Duration::from_millis(200) {
            looked = Instant::now();
            let state = state(&network, talker);
            if state != said_state {
                println!("{} reservation: {state}", utc(wall));
                said_state = state;
            }
        }
        let Ok(Some(length)) = received else {
            continue;
        };
        let frame = &buffer[..length];
        let Some((header, _)) = avtp_payload(frame).and_then(aaf::Header::decode) else {
            continue;
        };
        if header.stream_id != stream_id {
            continue;
        }
        let mut source = [0u8; 6];
        source.copy_from_slice(&frame[6..12]);
        let tally = slices.entry(source).or_default();
        tally.frames += 1;
        let waited = last.as_ref().map(|last| at.saturating_sub(last.at));
        if let Some(waited) = waited {
            tally.longest = tally.longest.max(waited.as_secs_f64() * 1000.0);
        }
        match &head {
            None => {
                head = Some(Head {
                    place: 0,
                    sequence: header.sequence,
                    stamp: header.timestamp,
                    at,
                });
            }
            Some(highest) => {
                // Past 128 places the sequence number can't say which way
                // or how many times it wrapped: how far presentation time
                // moved says it. That wraps in turn every 4.29 s, so over
                // a longer stop the arrival times say how many times.
                let by_sequence = i64::from(header.sequence.wrapping_sub(highest.sequence));
                let elapsed = at.saturating_sub(highest.at).as_nanos() as i64;
                let step = match (header.timestamp, highest.stamp) {
                    (Some(now), Some(then)) => {
                        let step = i64::from(now.wrapping_sub(then) as i32);
                        let wraps = ((elapsed - step) as f64 / STAMP_WRAP as f64).round() as i64;
                        Some(step + wraps * STAMP_WRAP)
                    }
                    _ => None,
                };
                let moved = step.unwrap_or(elapsed);
                let ahead = match frame_nanos(&header) {
                    Some(interval) if interval > 0 => {
                        let estimate = (moved as f64 / interval as f64).round() as i64;
                        let off = (by_sequence - estimate).rem_euclid(256);
                        estimate + if off >= 128 { off - 256 } else { off }
                    }
                    _ => by_sequence,
                };
                let place = highest.place + ahead;
                if waited.is_some_and(|waited| waited >= GAP) {
                    println!(
                        "{} gap {:.2} ms, sequence {} to {} ({}), presentation moved {}, \
                         from {} to {}",
                        utc(wall),
                        waited.unwrap_or_default().as_secs_f64() * 1000.0,
                        highest.sequence,
                        header.sequence,
                        if ahead > 0 {
                            format!("{} skipped", ahead - 1)
                        } else {
                            format!("{} behind", -ahead)
                        },
                        step.map_or("untimed".into(), |step| format!(
                            "{:.2} ms",
                            step as f64 / 1e6
                        )),
                        last.as_ref().map_or("-".into(), |last| mac(&last.source)),
                        mac(&source)
                    );
                }
                if ahead > 0 {
                    // Skipped places further back than a frame can come
                    // are lost now; the rest are waited for.
                    let skipped = ahead - 1;
                    let lost_now = (skipped - WINDOW).max(0);
                    tally.lost += lost_now as u64;
                    missing.extend(highest.place + 1 + lost_now..place);
                    head = Some(Head {
                        place,
                        sequence: header.sequence,
                        stamp: header.timestamp,
                        at,
                    });
                    while missing.first().is_some_and(|first| *first < place - WINDOW) {
                        missing.pop_first();
                        tally.lost += 1;
                    }
                } else if missing.remove(&place) {
                    tally.reordered += 1;
                } else {
                    tally.duplicated += 1;
                }
            }
        }
        match header.timestamp.filter(|_| clock.locked()) {
            Some(stamp) => {
                let due = clock.monotonic_at(unwrap_timestamp(stamp, clock.now()));
                let lead = (due.as_nanos() as f64 - at.as_nanos() as f64) / 1e6;
                tally.late += u64::from(lead < 0.0);
                tally.leads.push(lead);
            }
            None => tally.untimed += 1,
        }
        last = Some(Last { at, source });
    }
    drop(reports);
    let _ = reporter.join();
}

/// Prints each slice as it comes, then the whole run per source.
fn report(slices: mpsc::Receiver<Slice>) {
    let mut run: BTreeMap<[u8; 6], Tally> = BTreeMap::new();
    let mut dropped = 0u64;
    for mut slice in slices {
        if slice.tallies.is_empty() {
            println!("{}-{} no frames", utc(slice.start), utc(slice.end));
        }
        for (source, tally) in &mut slice.tallies {
            println!(
                "{}-{} {}: {}",
                utc(slice.start),
                utc(slice.end),
                mac(source),
                tally.say()
            );
            run.entry(*source).or_default().add(tally);
        }
        if slice.drops > 0 {
            println!("  the socket dropped {}", slice.drops);
        }
        dropped += slice.drops;
    }
    println!("the whole run:");
    for (source, tally) in &mut run {
        println!("  {}: {}", mac(source), tally.say());
    }
    if dropped > 0 {
        println!("  the socket dropped {dropped}");
    }
}

/// How long a frame of `header`'s lasts, in nanoseconds, from its sample
/// rate and how many samples it carries.
fn frame_nanos(header: &aaf::Header) -> Option<u64> {
    let rate = atdecc::stream_format::nsr_hertz(header.nsr)?;
    let octets = match header.sample_format {
        aaf::sample_format::INT_24 => 3,
        aaf::sample_format::INT_16 => 2,
        _ => 4,
    };
    let samples = u64::from(header.data_length) / (u64::from(header.channels.max(1)) * octets);
    Some(samples * 1_000_000_000 / u64::from(rate))
}

/// What plaa says of its reservation of `talker`'s stream.
fn state(network: &Network, talker: (atdecc::EntityId, u16)) -> String {
    network
        .snapshot()
        .watching
        .iter()
        .find(|(end, _)| *end == talker)
        .map(|(_, state)| format!("{state:?}"))
        .unwrap_or_default()
}

fn wall_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64)
}

/// The time of day in UTC of `nanos` since 1970, to the millisecond.
fn utc(nanos: u64) -> String {
    let millis = nanos / 1_000_000;
    let seconds = millis / 1000 % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1000
    )
}

fn mac(address: &[u8; 6]) -> String {
    address
        .iter()
        .map(|octet| format!("{octet:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The least, 1st percentile, median, 99th percentile and most of
/// `values`.
fn spread(values: &mut [f64]) -> String {
    if values.is_empty() {
        return "none".into();
    }
    values.sort_by(f64::total_cmp);
    let at = |share: usize| values[(values.len() - 1) * share / 100];
    format!(
        "min {:.2}, 1% {:.2}, median {:.2}, 99% {:.2}, max {:.2}",
        at(0),
        at(1),
        at(50),
        at(99),
        at(100)
    )
}
