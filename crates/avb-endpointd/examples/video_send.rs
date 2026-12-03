//! A video output's stream end to end, for scripts/smoke/video.sh, as an
//! app such as plaa sends one: through the second daemon's app socket,
//! binds its dump input to the first's video output; waits until the
//! first's status says a listener is ready, and reads there how the
//! stream is reserved; sends H.264 pictures as the status says, packed
//! by avb-stream; unbinds; then checks that the dump holds every picture
//! from the first key picture, byte for byte, with a line of times each,
//! and that the output's state follows its listener; and with ffprobe
//! there, that the dump's MP4 has them all, 320 by 240, over the time
//! they were sent.
//!
//!   video_send <sockets' folder> <the first's entity ID> <dump folder>
//!
//! On v0, instance 1 has an audio output, "Out", then a video output,
//! "Video"; on v1, instance 1 has a video input, "Video", then a video
//! input that dumps, "Dump".

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use avb_endpointd::ring::{App, Remote, StreamRef};
use avb_endpointd::status::{self, TalkerStatus};
use avb_net::stream::FrameSender;
use avb_stream::cvf::{self, Codec, Pdu, h264};

const DUMP: StreamRef = StreamRef {
    instance: 1,
    index: 1,
};

/// Pictures sent, one each 1/30 s, a key picture every tenth.
const PICTURES: usize = 24;

fn main() {
    let mut args = std::env::args().skip(1);
    let folder = PathBuf::from(args.next().expect("the sockets' folder"));
    let talker = args.next().expect("the first's entity ID");
    let talker = u64::from_str_radix(talker.trim_start_matches("0x"), 16).expect("an entity ID");
    let dump = PathBuf::from(args.next().expect("the dump folder"));
    if let Err(message) = check(&folder, talker, &dump) {
        println!("FAIL: {message}");
        std::process::exit(1);
    }
}

/// Tries `connect` until it works, 20 s at most, as the daemons start.
fn connected(path: &Path) -> Result<App, String> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match App::connect_at(path) {
            Ok(app) => return Ok(app),
            Err(error) if Instant::now() > until => return Err(error.to_string()),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// The state `interface`'s daemon gives the stream named `name`, and its
/// talker as a video output's.
fn stream(interface: &str, name: &str) -> Option<(String, Option<TalkerStatus>)> {
    let status = status::read(interface)?;
    status
        .endpoints
        .iter()
        .flat_map(|endpoint| &endpoint.streams)
        .find(|stream| stream.name == name)
        .map(|stream| (stream.state.clone(), stream.talker.clone()))
}

/// Waits up to `seconds` for the stream's state to be `wanted`, as the
/// status is written every 2 s; its talker then.
fn becomes(
    interface: &str,
    name: &str,
    wanted: &str,
    seconds: u64,
) -> Result<Option<TalkerStatus>, String> {
    let until = Instant::now() + Duration::from_secs(seconds);
    loop {
        let now = stream(interface, name);
        if let Some((state, talker)) = &now
            && state == wanted
        {
            return Ok(talker.clone());
        }
        if Instant::now() > until {
            return Err(format!("{interface}'s {name} is {now:?}, not {wanted}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Picture `n`: an access unit in Annex B, as a camera gives it, each NAL
/// unit after a four-octet start code; every tenth an IDR with its
/// parameter sets, large enough to take several frames.
fn picture(n: usize) -> Vec<u8> {
    let mut unit = Vec::new();
    let mut nal = |header: u8, body: Vec<u8>| {
        unit.extend_from_slice(&[0, 0, 0, 1, header]);
        unit.extend_from_slice(&body);
    };
    let body = |length: usize| -> Vec<u8> {
        (0..length)
            .map(|at| ((at * 7 + n * 13) % 251) as u8 + 1)
            .collect()
    };
    if n.is_multiple_of(10) {
        // A baseline sequence parameter set of 320 by 240, which the
        // dump's MP4 says the size of.
        nal(0x67, vec![0x42, 0xc0, 0x1e, 0xf4, 0x0a, 0x0f, 0xc8]);
        nal(0x68, vec![0xee, 0x3c, 0x80]);
        nal(0x65, body(4000 + n));
    } else {
        nal(0x41, body(900 + n * 11));
    }
    unit
}

fn mac(text: &str) -> Result<[u8; 6], String> {
    let octets: Vec<u8> = text
        .split(':')
        .filter_map(|octet| u8::from_str_radix(octet, 16).ok())
        .collect();
    octets
        .try_into()
        .map_err(|_| format!("{text:?} is no MAC address"))
}

fn check(folder: &Path, talker: u64, dump: &Path) -> Result<(), String> {
    let app = connected(&folder.join("v1.app"))?;
    let waiting = becomes("v0", "Video", "waiting", 20)?
        .ok_or("v0's Video says no talker: it is no video output")?;
    println!(
        "v0's Video waits: {} in class {}, {} octets x {}, {} ns, format {}",
        waiting.stream_id,
        waiting.class,
        waiting.max_frame_size,
        waiting.interval_frames,
        waiting.transit_ns,
        waiting.format
    );
    if waiting.format != format!("{:#018x}", cvf::h264_format().0) {
        return Err(format!("v0's Video is in {}, not H.264", waiting.format));
    }
    let remote = Remote {
        entity: talker,
        index: 1,
    };
    app.bind(false, DUMP, remote, None)
        .map_err(|error| format!("binding the dump input: {error:?}"))?;
    println!("bound v1's Dump to {talker:#018x} output 1");
    becomes("v1", "Dump", "listening", 10)?;
    let ready = becomes("v0", "Video", "streaming", 10)?.ok_or("no talker")?;
    if ready.ready == 0 || ready.destination.is_empty() {
        return Err(format!("v0's Video streams, but its talker says {ready:?}"));
    }
    println!(
        "a listener is ready for {}: sending to {}",
        ready.stream_id, ready.destination
    );

    // Sent as the status says: tagged, each frame at most its size, one
    // each class B interval.
    let sender = FrameSender::open("v0").map_err(|error| format!("v0: {error}"))?;
    let destination = mac(&ready.destination)?;
    let source = mac(std::fs::read_to_string("/sys/class/net/v0/address")
        .map_err(|error| error.to_string())?
        .trim())?;
    let stream_id = u64::from_str_radix(ready.stream_id.trim_start_matches("0x"), 16)
        .map_err(|error| error.to_string())?;
    let room = usize::from(ready.max_frame_size) - 24 - 4;
    let interval = Duration::from_micros(250) / u32::from(ready.interval_frames.max(1));
    let tag = (u16::from(ready.pcp) << 13) | ready.vlan;
    let mut sequence = 0u8;
    let mut sent = Vec::new();
    let mut avtpdu = Vec::new();
    for n in 0..PICTURES {
        let unit = picture(n);
        let payloads = h264::packetize(&unit, room);
        let last = payloads.len() - 1;
        for (at, payload) in payloads.iter().enumerate() {
            cvf::build(
                &mut avtpdu,
                &Pdu {
                    stream_id,
                    sequence,
                    timestamp: None,
                    h264_timestamp: None,
                    codec: Codec::H264,
                    marker: at == last,
                    payload,
                },
            );
            if avtpdu.len() > usize::from(ready.max_frame_size) {
                return Err(format!("a frame of {} octets", avtpdu.len()));
            }
            let mut frame = Vec::with_capacity(18 + avtpdu.len());
            frame.extend_from_slice(&destination);
            frame.extend_from_slice(&source);
            frame.extend_from_slice(&0x8100u16.to_be_bytes());
            frame.extend_from_slice(&tag.to_be_bytes());
            frame.extend_from_slice(&0x22f0u16.to_be_bytes());
            frame.extend_from_slice(&avtpdu);
            sender
                .send(&frame)
                .map_err(|error| format!("sending: {error}"))?;
            sequence = sequence.wrapping_add(1);
            std::thread::sleep(interval);
        }
        sent.extend_from_slice(&unit);
        std::thread::sleep(Duration::from_millis(33));
    }
    println!("sent {PICTURES} pictures, {} octets", sent.len());
    std::thread::sleep(Duration::from_secs(1));

    app.unbind(false, DUMP, remote)
        .map_err(|error| format!("unbinding: {error:?}"))?;
    becomes("v1", "Dump", "unbound", 10)?;
    becomes("v0", "Video", "waiting", 10)?;
    println!("unbound: the dump stopped, and v0's Video waits again");

    // The dump: every picture, byte for byte, and a line of times each.
    let entries: Vec<PathBuf> = std::fs::read_dir(dump)
        .map_err(|error| format!("{}: {error}", dump.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    let file = entries
        .iter()
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "h264")
        })
        .ok_or_else(|| format!("no .h264 in {}: {entries:?}", dump.display()))?;
    let written = std::fs::read(file).map_err(|error| error.to_string())?;
    if written != sent {
        return Err(format!(
            "{} holds {} octets, not the {} sent",
            file.display(),
            written.len(),
            sent.len()
        ));
    }
    let times =
        std::fs::read_to_string(file.with_extension("csv")).map_err(|error| error.to_string())?;
    let lines = times.lines().count();
    if lines != PICTURES + 1 {
        return Err(format!(
            "the times have {lines} lines, not {}",
            PICTURES + 1
        ));
    }
    println!(
        "{} holds the {PICTURES} pictures byte for byte, with their times",
        file.display()
    );
    check_clip(&file.with_extension("mp4"))
}

/// The dump's MP4, as ffprobe reads it: H.264 of 320 by 240, each
/// picture sent, over about the time they took. Unchecked, and said so,
/// where ffprobe isn't installed.
fn check_clip(clip: &Path) -> Result<(), String> {
    if !clip.exists() {
        return Err(format!("no {}", clip.display()));
    }
    let probed = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_packets"])
        .args([
            "-show_entries",
            "stream=codec_name,width,height,nb_read_packets",
        ])
        .args(["-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(clip)
        .output();
    let probed = match probed {
        Ok(probed) => probed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("ffprobe isn't installed: {} unchecked", clip.display());
            return Ok(());
        }
        Err(error) => return Err(format!("ffprobe: {error}")),
    };
    let said = String::from_utf8_lossy(&probed.stdout).into_owned();
    let value = |key: &str| {
        said.lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or("")
            .to_owned()
    };
    let duration: f64 = value("duration").parse().unwrap_or(0.0);
    let wanted = [
        ("codec_name", "h264".to_owned()),
        ("width", "320".to_owned()),
        ("height", "240".to_owned()),
        ("nb_read_packets", PICTURES.to_string()),
    ];
    for (key, expected) in wanted {
        if value(key) != expected {
            return Err(format!(
                "ffprobe reads {} as {key}={}, not {expected}:\n{said}{}",
                clip.display(),
                value(key),
                String::from_utf8_lossy(&probed.stderr)
            ));
        }
    }
    // Sent over about 24 thirtieths of a second, and some for the frames.
    if !(0.6..3.0).contains(&duration) {
        return Err(format!(
            "{} lasts {duration} s, not the time its pictures took",
            clip.display()
        ));
    }
    println!(
        "{}: H.264 320x240, {PICTURES} pictures over {duration:.2} s, as ffprobe reads it",
        clip.display()
    );
    Ok(())
}
