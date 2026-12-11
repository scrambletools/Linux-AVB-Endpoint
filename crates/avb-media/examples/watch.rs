//! Takes a compressed video stream's frames from an interface, puts its
//! pictures back together and counts them, writing them out where asked:
//!
//! `cargo run -p avb-media --example watch -- <interface> <stream ID>
//! <destination> [seconds] [out]`
//!
//! H.264 goes to `out.h264` in Annex B, and MJPEG to `out-<n>.jpg`. It
//! opens its raw socket itself, so it needs CAP_NET_RAW, as in a network
//! namespace of its own (`unshare -rn`), with nothing reserved.

use std::io::Write;
use std::time::{Duration, Instant};

use avb_net::MacAddress;
use avb_net::stream::FrameReceiver;
use avb_stream::cvf::{self, Codec, h264, jpeg};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [interface, stream, destination, rest @ ..] = args.as_slice() else {
        eprintln!("usage: watch <interface> <stream ID> <destination> [seconds] [out]");
        std::process::exit(2);
    };
    let stream_id =
        u64::from_str_radix(stream.trim_start_matches("0x"), 16).expect("a stream ID in hex");
    let destination: MacAddress = destination.parse().expect("a MAC address");
    let seconds: u64 = rest
        .first()
        .map_or(10, |seconds| seconds.parse().expect("seconds"));
    let out = rest.get(1);
    let receiver =
        FrameReceiver::open(interface, cvf::SUBTYPE, &[destination]).expect("the socket opens");
    let mut h264 = h264::Depacketizer::new();
    let mut jpeg = jpeg::Depacketizer::new();
    let mut h264_file =
        out.map(|out| std::fs::File::create(format!("{out}.h264")).expect("the file opens"));
    let (mut frames, mut pictures, mut keys, mut lost) = (0u64, 0u64, 0u64, 0u64);
    let mut last: Option<u8> = None;
    let mut buffer = vec![0u8; 2048];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        let Ok(Some(length)) = receiver.receive(&mut buffer, Some(Duration::from_millis(200)))
        else {
            continue;
        };
        let Some(pdu) = cvf::avtpdu(&buffer[..length]).and_then(cvf::parse) else {
            continue;
        };
        if pdu.stream_id != stream_id {
            continue;
        }
        frames += 1;
        if let Some(last) = last {
            lost += u64::from(pdu.sequence.wrapping_sub(last).wrapping_sub(1)).min(127);
        }
        last = Some(pdu.sequence);
        match pdu.codec {
            Codec::H264 => {
                if let Some(unit) = h264.push(pdu.sequence, pdu.payload, pdu.marker) {
                    pictures += 1;
                    keys += u64::from(unit.key);
                    if let Some(file) = &mut h264_file {
                        file.write_all(&unit.data).expect("the file writes");
                    }
                }
            }
            Codec::Mjpeg => {
                if let Some(picture) = jpeg.push(pdu.sequence, pdu.payload, pdu.marker) {
                    pictures += 1;
                    keys += 1;
                    if let Some(out) = out {
                        std::fs::write(format!("{out}-{pictures:05}.jpg"), picture)
                            .expect("the file writes");
                    }
                }
            }
        }
    }
    println!(
        "{frames} frames, {lost} lost, {pictures} pictures ({keys} key), {} left out",
        h264.dropped + jpeg.dropped
    );
}
