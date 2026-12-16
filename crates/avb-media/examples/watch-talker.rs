//! Watches the first talker of video plaa's controller finds, as plaa's
//! Connect menu does, and counts its pictures:
//!
//! `cargo run -p avb-media --example watch-talker -- <interface> [seconds]`
//!
//! Beside plaa's own reading, a second socket times each picture's frames
//! as they come off the port: how long before its presentation time its
//! first and last frames came, and how long it took to come.
//!
//! On Linux its raw sockets come from avb-netraw, as plaa's do.

use std::time::{Duration, Instant};

use avb_media::{Config, Network};
use avb_net::MacAddress;
use avb_net::stream::FrameReceiver;
use avb_stream::MediaClock;
use avb_stream::cvf::{self, unwrap_timestamp};

/// A picture's frames as they came off the port, in this computer's
/// monotonic time, and when it is due, where gPTP time is kept here.
struct Timed {
    first: Duration,
    last: Duration,
    due: Option<Duration>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(interface) = args.first() else {
        eprintln!("usage: watch-talker <interface> [seconds]");
        std::process::exit(2);
    };
    let seconds: u64 = args
        .get(1)
        .map_or(10, |seconds| seconds.parse().expect("seconds"));
    let started = avb_net::clock::monotonic_now();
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
    let start = Instant::now();
    let until = start + Duration::from_secs(seconds);
    let (talker, stream) = loop {
        let found = network.snapshot().entities.iter().find_map(|entity| {
            let output = entity
                .outputs
                .iter()
                .find(|output| avb_media::video_format(output.format).is_some())?;
            let info = output.info.as_ref();
            Some((
                (entity.id, output.index),
                info.map(|info| (info.stream_id.0, info.stream_dest_mac)),
                format!(
                    "{}, format {:016x}, stream info {:?}",
                    entity.name, output.format.0, output.info
                ),
            ))
        });
        if let Some((talker, stream, said)) = found {
            println!(
                "{:.2} s: watching {said} ({}, {})",
                start.elapsed().as_secs_f64(),
                talker.0,
                talker.1
            );
            break (talker, stream);
        }
        assert!(Instant::now() < until, "no talker of video found");
        std::thread::sleep(Duration::from_millis(100));
    };
    let timing = stream.map(|(stream_id, destination)| {
        let interface = interface.clone();
        std::thread::spawn(move || time_frames(&interface, stream_id, destination, until))
    });
    let watching = network.watch_video(talker);
    let counts = watching.counts();
    let (mut pictures, mut keys, mut timed) = (0u64, 0u64, 0u64);
    let (mut first, mut last) = (None, None);
    // How long before its presentation time each timed picture came
    // whole out of plaa's reading, in milliseconds, negative where late.
    let mut margins: Vec<f64> = Vec::new();
    let mut states: Vec<(f64, String)> = Vec::new();
    let mut looked = start;
    while Instant::now() < until {
        if let Some(picture) = watching.next(Duration::from_millis(100)) {
            first.get_or_insert(start.elapsed());
            last = Some(start.elapsed());
            pictures += 1;
            // A raw picture is whole by itself, and shows at its last line's time.
            let (key, at) = match picture {
                avb_media::Watched::Coded(coded) => (coded.key, coded.at),
                avb_media::Watched::Raw(raw) => (true, raw.last_at),
            };
            keys += u64::from(key);
            timed += u64::from(at.is_some());
            if let Some(at) = at {
                let now = Instant::now();
                margins.push(if at >= now {
                    (at - now).as_secs_f64() * 1000.0
                } else {
                    -(now - at).as_secs_f64() * 1000.0
                });
            }
        }
        if looked.elapsed() >= Duration::from_millis(50) {
            looked = Instant::now();
            let state = state(&network, talker);
            if states.last().is_none_or(|(_, last)| *last != state) {
                states.push((start.elapsed().as_secs_f64(), state));
            }
        }
    }
    for (at, state) in &states {
        println!("{at:.2} s: {state}");
    }
    let (coded, raw) = (counts.read(), watching.raw_counts().read());
    let [frames, lost, made, dropped, late, skipped]: [u64; 6] =
        std::array::from_fn(|at| coded[at] + raw[at]);
    println!(
        "came out of plaa's reading before presentation (ms): {}",
        spread(&mut margins)
    );
    println!(
        "{pictures} pictures ({keys} key, {timed} timed), first after {first:?}, last after {last:?}; \
         {frames} frames, {lost} lost, {made} made, {dropped} left out, {late} late, \
         {skipped} skipped; {}",
        state(&network, talker)
    );
    let Some((first_frame, timed)) = timing.and_then(|timing| timing.join().ok()) else {
        return;
    };
    if let Some(first_frame) = first_frame {
        println!(
            "the port's first frame of the stream came {:.2} s after start",
            (first_frame.saturating_sub(started)).as_secs_f64()
        );
    }
    let milliseconds = |later: Duration, earlier: Duration| {
        (later.as_nanos() as f64 - earlier.as_nanos() as f64) / 1e6
    };
    // The first picture may have been joined part way through.
    let timed = timed.get(1..).unwrap_or_default();
    let mut before_first: Vec<f64> = Vec::new();
    let mut before_last: Vec<f64> = Vec::new();
    let mut taking: Vec<f64> = timed
        .iter()
        .map(|picture| milliseconds(picture.last, picture.first))
        .collect();
    for picture in timed {
        if let Some(due) = picture.due {
            before_first.push(milliseconds(due, picture.first));
            before_last.push(milliseconds(due, picture.last));
        }
    }
    println!(
        "on the port, {} pictures ({} timed), before presentation (ms):",
        timed.len(),
        before_first.len()
    );
    println!("  first frame: {}", spread(&mut before_first));
    println!("  last frame:  {}", spread(&mut before_last));
    println!("  first to last frame (ms): {}", spread(&mut taking));
}

/// What plaa says of its watch of `talker`.
fn state(network: &Network, talker: (atdecc::EntityId, u16)) -> String {
    network
        .snapshot()
        .watching
        .iter()
        .find(|(end, _)| *end == talker)
        .map(|(_, state)| format!("{state:?}"))
        .unwrap_or_default()
}

/// Times stream `stream_id`'s frames sent to `destination` on
/// `interface` until `until`: when the first came, and each picture.
fn time_frames(
    interface: &str,
    stream_id: u64,
    destination: MacAddress,
    until: Instant,
) -> (Option<Duration>, Vec<Timed>) {
    let receiver = FrameReceiver::open(interface, cvf::SUBTYPE, &[destination])
        .expect("a second receiver opens");
    let clock = MediaClock::gptpd(interface);
    let mut buffer = vec![0u8; 2048];
    let (mut first_frame, mut first, mut timestamp) = (None, None, None);
    let mut timed = Vec::new();
    while Instant::now() < until {
        let Ok(Some(length)) = receiver.receive(&mut buffer, Some(Duration::from_millis(100)))
        else {
            continue;
        };
        let at = avb_net::clock::monotonic_now();
        let Some(pdu) = cvf::avtpdu(&buffer[..length]).and_then(cvf::parse) else {
            continue;
        };
        if pdu.stream_id != stream_id {
            continue;
        }
        first_frame.get_or_insert(at);
        let began = *first.get_or_insert(at);
        if let Some(stamp) = pdu.h264_timestamp.or(pdu.timestamp) {
            timestamp = Some(stamp);
        }
        if pdu.marker {
            let due = timestamp
                .take()
                .filter(|_| clock.locked())
                .map(|stamp| clock.monotonic_at(unwrap_timestamp(stamp, clock.now())));
            timed.push(Timed {
                first: began,
                last: at,
                due,
            });
            first = None;
        }
    }
    (first_frame, timed)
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
        "min {:.1}, 1% {:.1}, median {:.1}, 99% {:.1}, max {:.1}",
        at(0),
        at(1),
        at(50),
        at(99),
        at(100)
    )
}
