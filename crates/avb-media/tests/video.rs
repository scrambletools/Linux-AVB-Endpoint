//! Pictures FFmpeg codes, sent as compressed video frames and taken back
//! whole, decode as they did before they were sent.

#![cfg(target_os = "linux")]
use avb_stream::cvf::{self, Codec, Pdu, h264, jpeg};
use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const STREAM: u64 = 0x8c1f_6436_c180_0000;

/// Room for a frame's RFC payload: an Ethernet payload of 1500 octets,
/// less the AVTP header and H.264's timestamp.
const ROOM: usize = 1500 - 24 - 4;

/// A moving test picture, numbered `index`.
fn picture(index: u32, format: Pixel) -> ffmpeg::frame::Video {
    let mut frame = ffmpeg::frame::Video::new(format, WIDTH, HEIGHT);
    for plane in 0..frame.planes() {
        let stride = frame.stride(plane);
        let (width, height) = (
            frame.plane_width(plane) as usize,
            frame.plane_height(plane) as usize,
        );
        let data = frame.data_mut(plane);
        for y in 0..height {
            for x in 0..width {
                data[y * stride + x] = if plane == 0 {
                    ((x + y + index as usize * 4) % 220 + 16) as u8
                } else {
                    (128 + (x as i32 - y as i32 + index as i32) % 40) as u8
                };
            }
        }
    }
    frame.set_pts(Some(i64::from(index)));
    frame
}

fn encoder(name: &str, format: Pixel, options: &[(&str, &str)]) -> Option<ffmpeg::encoder::Video> {
    ffmpeg::init().ok()?;
    let codec = ffmpeg::encoder::find_by_name(name)?;
    let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
        .encoder()
        .video()
        .ok()?;
    encoder.set_width(WIDTH);
    encoder.set_height(HEIGHT);
    encoder.set_format(format);
    encoder.set_time_base(ffmpeg::Rational::new(1, 30));
    let mut dictionary = ffmpeg::Dictionary::new();
    for (key, value) in options {
        dictionary.set(key, value);
    }
    encoder.open_as_with(codec, dictionary).ok()
}

fn coded(encoder: &mut ffmpeg::encoder::Video, count: u32, format: Pixel) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut packet = ffmpeg::Packet::empty();
    for index in 0..count {
        encoder.send_frame(&picture(index, format)).unwrap();
        while encoder.receive_packet(&mut packet).is_ok() {
            out.push(packet.data().unwrap().to_vec());
        }
    }
    encoder.send_eof().unwrap();
    while encoder.receive_packet(&mut packet).is_ok() {
        out.push(packet.data().unwrap().to_vec());
    }
    out
}

/// Sends each picture's payloads as compressed video frames, and takes
/// them back through `take`.
fn sent(
    codec: Codec,
    pictures: &[Vec<Vec<u8>>],
    mut take: impl FnMut(&Pdu<'_>) -> Option<Vec<u8>>,
) -> Vec<Vec<u8>> {
    let mut sequence = 0u8;
    let mut back = Vec::new();
    let mut avtpdu = Vec::new();
    for (index, payloads) in pictures.iter().enumerate() {
        for (part, payload) in payloads.iter().enumerate() {
            let last = part + 1 == payloads.len();
            let time = index as u32 * 33_333_333;
            cvf::build(
                &mut avtpdu,
                &Pdu {
                    stream_id: STREAM,
                    sequence,
                    timestamp: last.then_some(time),
                    h264_timestamp: (codec == Codec::H264).then_some(time),
                    codec,
                    marker: last,
                    payload,
                },
            );
            sequence = sequence.wrapping_add(1);
            let pdu = cvf::parse(&avtpdu).expect("a frame reads back");
            back.extend(take(&pdu));
        }
    }
    back
}

/// A plane's visible rows, without the padding after each.
fn rows(frame: &ffmpeg::frame::Video, plane: usize) -> Vec<u8> {
    let stride = frame.stride(plane);
    let width = frame.plane_width(plane) as usize;
    frame
        .data(plane)
        .chunks(stride)
        .take(frame.plane_height(plane) as usize)
        .flat_map(|row| row[..width].iter().copied())
        .collect()
}

fn decoded(id: ffmpeg::codec::Id, units: &[Vec<u8>]) -> Vec<ffmpeg::frame::Video> {
    let codec = ffmpeg::decoder::find(id).unwrap();
    let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
        .decoder()
        .video()
        .unwrap();
    let mut frames = Vec::new();
    let mut frame = ffmpeg::frame::Video::empty();
    for unit in units {
        decoder.send_packet(&ffmpeg::Packet::copy(unit)).unwrap();
        while decoder.receive_frame(&mut frame).is_ok() {
            frames.push(frame.clone());
        }
    }
    decoder.send_eof().unwrap();
    while decoder.receive_frame(&mut frame).is_ok() {
        frames.push(frame.clone());
    }
    frames
}

#[test]
fn h264_pictures_decode_after_the_network() {
    let Some(mut encoder) = encoder(
        "libx264",
        Pixel::YUV420P,
        &[
            ("profile", "baseline"),
            ("g", "10"),
            ("bf", "0"),
            ("tune", "zerolatency"),
        ],
    ) else {
        eprintln!("no libx264 here");
        return;
    };
    let units = coded(&mut encoder, 30, Pixel::YUV420P);
    assert!(units.len() >= 30);
    let packed: Vec<Vec<Vec<u8>>> = units
        .iter()
        .map(|unit| h264::packetize(unit, ROOM))
        .collect();
    // Pictures of more than one frame came in FU-A fragments.
    assert!(packed.iter().any(|payloads| payloads.len() > 1));
    let mut depacketizer = h264::Depacketizer::new();
    let back = sent(Codec::H264, &packed, |pdu| {
        depacketizer
            .push(pdu.sequence, pdu.payload, pdu.marker)
            .map(|unit| unit.data)
    });
    assert_eq!(back.len(), units.len());
    let frames = decoded(ffmpeg::codec::Id::H264, &back);
    assert_eq!(frames.len(), 30);
    assert!(
        frames
            .iter()
            .all(|frame| (frame.width(), frame.height()) == (WIDTH, HEIGHT))
    );
    // The same pictures as the units decode to unsent.
    let direct = decoded(ffmpeg::codec::Id::H264, &units);
    for (sent, direct) in frames.iter().zip(&direct) {
        assert_eq!(rows(sent, 0), rows(direct, 0));
    }
}

#[test]
fn jpeg_pictures_decode_after_the_network() {
    // RFC 2435 carries pictures coded with JPEG's own Huffman tables.
    let Some(mut encoder) = encoder("mjpeg", Pixel::YUVJ420P, &[("huffman", "default")]) else {
        eprintln!("no JPEG encoder here");
        return;
    };
    let pictures = coded(&mut encoder, 5, Pixel::YUVJ420P);
    assert_eq!(pictures.len(), 5);
    let packed: Vec<Vec<Vec<u8>>> = pictures
        .iter()
        .map(|jpeg| jpeg::packetize(jpeg, ROOM + 4).expect("a baseline JPEG"))
        .collect();
    let mut depacketizer = jpeg::Depacketizer::new();
    let back = sent(Codec::Mjpeg, &packed, |pdu| {
        depacketizer.push(pdu.sequence, pdu.payload, pdu.marker)
    });
    assert_eq!(back.len(), 5);
    let frames = decoded(ffmpeg::codec::Id::MJPEG, &back);
    let direct = decoded(ffmpeg::codec::Id::MJPEG, &pictures);
    assert_eq!(frames.len(), 5);
    for (sent, direct) in frames.iter().zip(&direct) {
        assert_eq!((sent.width(), sent.height()), (WIDTH, HEIGHT));
        for plane in 0..3 {
            assert_eq!(rows(sent, plane), rows(direct, plane), "plane {plane}");
        }
    }
}

/// GStreamer's payloader's frames, which multifilesink writes one to a
/// file, decode as plaa takes them back: where PLAA_CVF_FRAMES names
/// their folder, as made by
/// `gst-launch-1.0 filesrc location=test.mp4 ! qtdemux ! h264parse !
/// video/x-h264,stream-format=avc,alignment=au ! avtpcvfpay mtu=1500
/// streamid=0x8c1f6436c1800000 ! multifilesink location=pdu-%05d.bin`.
#[test]
fn gstreamers_frames_decode() {
    let Some(folder) = std::env::var_os("PLAA_CVF_FRAMES") else {
        return;
    };
    let mut paths: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    let mut depacketizer = h264::Depacketizer::new();
    let mut units = Vec::new();
    for path in &paths {
        let bytes = std::fs::read(path).unwrap();
        let pdu = cvf::parse(&bytes).expect("GStreamer's frame reads");
        assert_eq!((pdu.stream_id, pdu.codec), (STREAM, Codec::H264));
        units.extend(
            depacketizer
                .push(pdu.sequence, pdu.payload, pdu.marker)
                .map(|unit| unit.data),
        );
    }
    let frames = decoded(ffmpeg::codec::Id::H264, &units);
    println!(
        "{} frames, {} pictures, {} decoded",
        paths.len(),
        units.len(),
        frames.len()
    );
    assert!(!frames.is_empty());
    assert_eq!(frames.len(), units.len());
    assert_eq!(depacketizer.dropped, 0);
}

#[test]
fn only_jpegs_with_the_suggested_tables_go_out_as_they_are() {
    use avb_media::video::send::mjpeg_format_of;
    let suggested = encoder("mjpeg", Pixel::YUVJ420P, &[("huffman", "default")]);
    let optimal = encoder("mjpeg", Pixel::YUVJ420P, &[("huffman", "optimal")]);
    let (Some(mut suggested), Some(mut optimal)) = (suggested, optimal) else {
        eprintln!("no JPEG encoder here");
        return;
    };
    let jpeg = &coded(&mut suggested, 1, Pixel::YUVJ420P)[0];
    assert_eq!(
        mjpeg_format_of(jpeg),
        Some(cvf::mjpeg_format(1, WIDTH, HEIGHT))
    );
    // Tables of its own, which a listener would not have.
    let jpeg = &coded(&mut optimal, 1, Pixel::YUVJ420P)[0];
    assert_eq!(mjpeg_format_of(jpeg), None);
}

/// A camera's own JPEGs, where PLAA_CAMERA_JPEGS names their folder, as
/// FFmpeg copies them untouched: `ffmpeg -f v4l2 -input_format mjpeg
/// -video_size 1920x1080 -i /dev/video0 -frames:v 10 -c copy jpeg-%02d.jpg`.
/// Each is one RFC 2435 carries as it is, of one type and size.
#[test]
fn a_cameras_jpegs_go_out_as_they_are() {
    use avb_media::video::send::mjpeg_format_of;
    let Some(folder) = std::env::var_os("PLAA_CAMERA_JPEGS") else {
        return;
    };
    let mut paths: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jpg"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no JPEGs");
    let formats: Vec<_> = paths
        .iter()
        .map(|path| mjpeg_format_of(&std::fs::read(path).unwrap()))
        .collect();
    eprintln!("{} JPEGs: {:x?}", paths.len(), formats[0]);
    assert!(
        formats
            .iter()
            .all(|format| format.is_some() && *format == formats[0])
    );
}
