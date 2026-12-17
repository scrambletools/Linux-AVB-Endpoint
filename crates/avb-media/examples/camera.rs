//! A stand-in camera for tests: an ATDECC entity whose one stream output
//! is video of the stream ID and address given, as esp-cam's will be,
//! for plaa's controller to find. Of H.264 it sends no video itself, as
//! GStreamer's avtpsink sends the stream. Given a folder of baseline
//! JPEG pictures, its output is MJPEG of their type and size, and it
//! sends them itself, in turn and over again, at `rate` pictures a
//! second, each picture's frames spread over its time as a talker's
//! shaper spreads them:
//!
//! `cargo run -p avb-media --example camera -- <interface> <stream ID>
//! <destination> [seconds] [JPEG folder] [rate]`
//!
//! It opens its raw sockets itself, so it needs CAP_NET_RAW, as in a
//! network namespace of its own (`unshare -rnm`).

use std::path::Path;
use std::time::{Duration, Instant};

use atdecc::entity::{ClockQuality, EndpointModel, Entity, StreamModel};
use atdecc::{ADP_ACMP_MULTICAST, ClockIdentity, EntityId, EntityModelId, MacAddress, StreamId};
use avb_net::Socket;
use avb_stream::cvf::{self, Codec, Pdu, jpeg};

/// Room for a frame's RFC payload: an Ethernet payload of 1500 octets,
/// less CVF's header.
const ROOM: usize = 1500 - 24;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [interface, stream, destination, rest @ ..] = args.as_slice() else {
        eprintln!(
            "usage: camera <interface> <stream ID> <destination> [seconds] [JPEG folder] [rate]"
        );
        std::process::exit(2);
    };
    let stream_id =
        u64::from_str_radix(stream.trim_start_matches("0x"), 16).expect("a stream ID in hex");
    let destination: MacAddress = destination.parse().expect("a MAC address");
    let seconds: u64 = rest
        .first()
        .map_or(30, |seconds| seconds.parse().expect("seconds"));
    let pictures = rest.get(1).map(|folder| pictures(Path::new(folder)));
    let rate: f64 = rest
        .get(2)
        .map_or(32.4, |rate| rate.parse().expect("a rate"));
    let socket = Socket::open(interface, atdecc::ETHERTYPE_AVTP).expect("the socket opens");
    socket
        .join_multicast(ADP_ACMP_MULTICAST)
        .expect("the socket joins ADP's group");
    let mac = socket.mac();
    let [a, b, c, d, e, f] = mac.0;
    let format = match &pictures {
        Some((format, _)) => *format,
        None => cvf::h264_format(),
    };
    let model = EndpointModel {
        entity_id: EntityId(u64::from_be_bytes([a, b, c, 0xff, 0xfe, d, e, f])),
        entity_model_id: EntityModelId(0x8c1f_6436_c1ff_0001),
        entity_name: "test-cam".into(),
        group_name: String::new(),
        vendor_name: "Scramble Tools".into(),
        model_name: "stand-in camera".into(),
        firmware_version: env!("CARGO_PKG_VERSION").into(),
        serial_number: String::new(),
        mac,
        interface_name: interface.clone(),
        clock_identity: ClockIdentity(0),
        clock_quality: ClockQuality::NOT_GRANDMASTER_CAPABLE,
        sampling_rates: vec![48_000],
        current_sampling_rate: 48_000,
        outputs: vec![StreamModel {
            name: "Camera".into(),
            formats: vec![format],
            current_format: format,
            channels: 0,
            unit: 0,
        }],
        inputs: Vec::new(),
        clock_source: 0,
        clock_source_inputs: Vec::new(),
        logo: None,
        vendor_logo: None,
    };
    let mut entity = Entity::new(model, &[(StreamId(stream_id), destination)]);
    let start = Instant::now();
    let until = start + Duration::from_secs(seconds);
    let sending = pictures.map(|(_, pictures)| {
        let interface = interface.clone();
        std::thread::spawn(move || send(&interface, stream_id, destination, &pictures, rate, until))
    });
    let now = || atdecc::Instant::from_nanos(start.elapsed().as_nanos() as u64);
    entity.start(now());
    let mut buffer = vec![0u8; 1522];
    while Instant::now() < until {
        if let Ok(Some(received)) = socket.receive(&mut buffer, Some(Duration::from_millis(20))) {
            entity.handle_frame(now(), received.source, &buffer[..received.length]);
        }
        entity.handle_timeout(now());
        while let Some((to, bytes)) = entity.poll_transmit() {
            let _ = socket.send(to, &bytes);
        }
    }
    entity.depart();
    while let Some((to, bytes)) = entity.poll_transmit() {
        let _ = socket.send(to, &bytes);
    }
    if let Some(sending) = sending {
        let _ = sending.join();
    }
}

/// The JPEG pictures in `folder`, by name, each as its frames' payloads,
/// and the stream format of their type and size.
fn pictures(folder: &Path) -> (atdecc::StreamFormat, Vec<Vec<Vec<u8>>>) {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .expect("the folder reads")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("jpg"))
        })
        .collect();
    names.sort();
    let mut format = None;
    let pictures: Vec<_> = names
        .iter()
        .map(|name| {
            let data = std::fs::read(name).expect("the picture reads");
            let parts = jpeg::parts(&data).expect("a baseline JPEG RFC 2435 can send");
            format.get_or_insert_with(|| {
                cvf::mjpeg_format(parts.kind, parts.width.into(), parts.height.into())
            });
            jpeg::packetize(&data, ROOM).expect("the picture packs")
        })
        .collect();
    let format = format.expect("a JPEG picture in the folder");
    let frames: usize = pictures.iter().map(Vec::len).sum();
    let octets: usize = pictures.iter().flatten().map(Vec::len).sum();
    println!(
        "{} pictures, {:.1} frames and {:.0} kB each, format {:016x}",
        pictures.len(),
        frames as f64 / pictures.len() as f64,
        octets as f64 / pictures.len() as f64 / 1000.0,
        format.0
    );
    (format, pictures)
}

/// Sends `pictures` over and over as stream `stream_id` to `destination`
/// until `until`, `rate` a second.
fn send(
    interface: &str,
    stream_id: u64,
    destination: MacAddress,
    pictures: &[Vec<Vec<u8>>],
    rate: f64,
    until: Instant,
) {
    let socket = Socket::open(interface, atdecc::ETHERTYPE_AVTP).expect("the socket opens");
    let interval = Duration::from_secs_f64(1.0 / rate);
    let began = Instant::now();
    let mut due = began;
    let (mut sequence, mut sent, mut frames, mut octets, mut failed) =
        (0u8, 0u64, 0u64, 0u64, 0u64);
    let mut out = Vec::with_capacity(1500);
    for payloads in pictures.iter().cycle() {
        if due >= until {
            break;
        }
        let gap = interval / u32::try_from(payloads.len()).unwrap_or(u32::MAX);
        for (index, payload) in payloads.iter().enumerate() {
            let at = due + gap * index as u32;
            let now = Instant::now();
            if at > now {
                std::thread::sleep(at - now);
            }
            cvf::build(
                &mut out,
                &Pdu {
                    stream_id,
                    sequence,
                    timestamp: Some(began.elapsed().as_nanos() as u32),
                    h264_timestamp: None,
                    codec: Codec::Mjpeg,
                    marker: index + 1 == payloads.len(),
                    payload,
                },
            );
            match socket.send(destination, &out) {
                Ok(_) => {
                    frames += 1;
                    octets += out.len() as u64;
                }
                Err(_) => failed += 1,
            }
            sequence = sequence.wrapping_add(1);
        }
        sent += 1;
        due += interval;
    }
    let seconds = began.elapsed().as_secs_f64();
    println!(
        "sent {sent} pictures, {frames} frames ({failed} failed) in {seconds:.1} s: \
         {:.1} pictures a second, {:.1} Mbit/s of AVTP",
        sent as f64 / seconds,
        octets as f64 * 8.0 / seconds / 1e6
    );
}
