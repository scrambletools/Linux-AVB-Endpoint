//! Video plaa sends from this computer's entity, on Linux: pictures as a
//! camera codes them, H.264 access units or JPEGs, each packed in IEEE
//! 1722's compressed video frames as avb-stream's `cvf` packs them, or raw
//! 4:2:2 pictures line by line as `rvf` packs them, and
//! sent on the port by plaa itself, through the helper's socket. The
//! stream is avb-endpointd's video output: the daemon describes it,
//! advertises it and has controllers connect it, and says in its status
//! the stream's ID and address and what it reserved, which plaa keeps to,
//! one frame in each of the reservation's slots.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use atdecc::stream_format::StreamFormat;
use avb_net::MacAddress;
use avb_net::clock::{monotonic_now, precise_sleeps};
use avb_net::stream::FrameSender;
use avb_stream::cvf::{self, Codec, Pdu, h264, jpeg};
use avb_stream::rvf::{self, Packer, RawFormat};
use avb_stream::uncertain;
use avb_stream::{MediaClock, Shaper};

/// AVTP's ethertype, and the VLAN tag's.
const ETHERTYPE_AVTP: u16 = 0x22f0;
const ETHERTYPE_VLAN: u16 = 0x8100;
/// A compressed video frame's header, before its payload, and the H.264
/// timestamp that follows it in H.264's.
const HEADER: usize = 24;
const H264_HEADER: usize = 4;
/// A frame sent this long or less before its picture is due is late: it
/// may not cross the network in time.
const CROSSING: Duration = Duration::from_micros(500);
/// Pictures waiting to be sent; more than this, and the newest are
/// dropped until the thread catches up.
const MOST_WAITING: usize = 4;
/// Whether H.264 carries RFC 6184's 90 kHz capture time as its `h264_timestamp` (BV-12); off until the released apps time pictures by the AVTP time alone (avb-stream 0.7.1), as older ones take `h264_timestamp` for it.
const H264_CAPTURE_TIME: bool = false;
/// The longest the thread waits for a picture or sleeps at once, so that
/// it sees it should stop.
const WAIT: Duration = Duration::from_millis(100);

/// The most pictures a second sent, the output's VIDEO_CLUSTER rate.
pub const MOST_RATE: u32 = 30;

/// From a raw picture's capture to its first frame's going to the MAC: the same for every picture, so each line is due a constant time after it was taken (Basic Video §4.1).
pub const RAW_DELAY: Duration = Duration::from_millis(40);

/// From a raw picture's capture to its first frame's going to the MAC, for an output with this offset.
pub fn raw_offset(offset: Duration) -> Duration {
    RAW_DELAY.max(offset)
}

/// How far a raw picture's start may be put back for the one before to finish: a quarter of a picture at [`MOST_RATE`], so a faster camera has every other picture left out rather than falling behind.
const RAW_LEEWAY: Duration = Duration::from_micros(250_000 / MOST_RATE as u64);
/// NAL unit types: an IDR slice, a sequence parameter set and a picture
/// parameter set.
const IDR: u8 = 5;
const SPS: u8 = 7;
const PPS: u8 = 8;
const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// The video output a picture goes out on, as the daemon says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Talker {
    pub stream_id: u64,
    /// The stream's address, where its frames go.
    pub destination: MacAddress,
    /// The interface's address, the frames' source.
    pub source: MacAddress,
    pub vlan: u16,
    /// The priority code point its frames carry.
    pub pcp: u8,
    /// Its class's interval: 125 microseconds for A, 250 for B.
    pub interval: Duration,
    /// The largest AVTP data unit the reservation takes, header and all.
    pub max_frame_size: u16,
    /// How many frames go out in each interval at most.
    pub interval_frames: u16,
    /// The stream's max transit time.
    pub transit: Duration,
    /// From a picture's capture to its going to the MAC, which the output's VIDEO_CLUSTERs state: a coded picture is due this and the transit time after it was taken, a raw one's first frame goes the larger of this and [`RAW_DELAY`] after.
    pub offset: Duration,
    /// The format a controller chose, or the first the output offers.
    pub format: StreamFormat,
    /// Listeners ready for it, or connected to it by a controller: none,
    /// and nothing is sent.
    pub listeners: usize,
}

impl Talker {
    /// The space a frame has for its RFC payload, past its headers.
    fn room(&self, codec: Codec) -> usize {
        let header = HEADER
            + match codec {
                Codec::H264 => H264_HEADER,
                Codec::Mjpeg => 0,
            };
        usize::from(self.max_frame_size).saturating_sub(header)
    }

    /// How long after a coded picture is taken it is due at the listeners.
    fn due_after(&self) -> Duration {
        self.offset + self.transit
    }

    /// When a coded picture taken at `taken` must have its last frame sent: its offset after, its presentation time less the transit time (Basic Video BV-40); with no offset, as close to its presentation time as still crosses the network.
    fn deadline(&self, taken: Duration) -> Duration {
        if self.offset.is_zero() {
            (taken + self.due_after()).saturating_sub(CROSSING)
        } else {
            taken + self.offset
        }
    }

    /// The time between two frames, the reservation's slots.
    fn slot(&self) -> Duration {
        self.interval / u32::from(self.interval_frames.max(1))
    }

    /// What keeps its frames to the reservation.
    fn shaper(&self) -> Shaper {
        Shaper::new(self.interval, self.interval_frames, self.max_frame_size)
    }

    /// The frames the reservation carries in one picture's time at [`MOST_RATE`]: a picture of more is left out (Basic Video §4).
    fn frames_per_picture(&self) -> usize {
        let picture = Duration::from_secs(1) / MOST_RATE;
        (picture.as_nanos() / self.slot().as_nanos().max(1)) as usize
    }
}

/// A picture to send: an H.264 access unit in Annex B, a whole JPEG, or
/// for raw video its lines in UYVY order, with when it was taken on the monotonic clock, as
/// [`avb_net::clock::monotonic_now`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub data: Vec<u8>,
    pub taken: Duration,
}

impl Picture {
    /// A picture taken at `at`, as `std::time::Instant` reads it.
    pub fn new(data: Vec<u8>, at: std::time::Instant) -> Self {
        Self {
            data,
            taken: monotonic_now().saturating_sub(at.elapsed()),
        }
    }
}

/// How the sending goes, counted from its start.
#[derive(Debug, Default)]
pub struct SendCounts {
    /// Pictures sent whole.
    pub pictures: AtomicU64,
    /// Frames sent.
    pub frames: AtomicU64,
    /// Pictures left out: no listener, a format the output does not
    /// send, a JPEG RFC 2435 cannot carry, more than the reservation
    /// carries in a picture's time, or the thread too far behind; H.264
    /// then waits for its next key picture.
    pub dropped: AtomicU64,
    /// Pictures whose last frame went out too close to when it was due.
    pub late: AtomicU64,
    /// Frames the socket would not send.
    pub failed: AtomicU64,
}

impl SendCounts {
    /// Pictures, frames, dropped, late and failed, as they are now.
    pub fn read(&self) -> [u64; 5] {
        [
            &self.pictures,
            &self.frames,
            &self.dropped,
            &self.late,
            &self.failed,
        ]
        .map(|count| count.load(Ordering::Relaxed))
    }
}

/// plaa sending pictures on the video output. Dropping it stops.
pub struct Sending {
    sink: Sink,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Where a camera's thread hands its pictures to a [`Sending`].
#[derive(Clone)]
pub struct Sink {
    pictures: SyncSender<Picture>,
    counts: Arc<SendCounts>,
}

impl Sink {
    /// Hands a picture over to be sent; dropped, and counted so, where
    /// the sending thread has no room for it.
    pub fn send(&self, picture: Picture) {
        if self.pictures.try_send(picture).is_err() {
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Sending {
    /// Sends on `interface` the pictures handed to [`Sending::send`], on
    /// the output `talker` says, read again for each picture.
    pub fn start(
        interface: &str,
        talker: impl Fn() -> Option<Talker> + Send + 'static,
    ) -> io::Result<Self> {
        let sender = FrameSender::open(interface)?;
        let clock = super::media_clock(interface);
        let (pictures, taken) = sync_channel(MOST_WAITING);
        let counts = Arc::new(SendCounts::default());
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (counts, stop) = (counts.clone(), stop.clone());
            std::thread::Builder::new()
                .name("plaa-video-send".into())
                .spawn(move || {
                    precise_sleeps();
                    let mut packing = Packing::default();
                    run(
                        &sender,
                        &clock,
                        &talker,
                        &taken,
                        &mut packing,
                        &counts,
                        &stop,
                    );
                })?
        };
        Ok(Self {
            sink: Sink { pictures, counts },
            stop,
            thread: Some(thread),
        })
    }

    /// Where pictures are handed over to be sent.
    pub fn sink(&self) -> Sink {
        self.sink.clone()
    }

    pub fn counts(&self) -> Arc<SendCounts> {
        self.sink.counts.clone()
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A stream and its reservation: its ID, class interval, frames an interval and frame size.
type Reserved = (u64, Duration, u16, u16);

/// What the thread keeps from picture to picture.
#[derive(Default)]
struct Packing {
    sequence: u8,
    /// The stream's shaper, for the reservation it was made for.
    shaper: Option<(Reserved, Shaper)>,
    /// When the next raw picture may start, on the monotonic clock.
    next: Duration,
    /// The last parameter sets H.264 sent, put before a key picture that
    /// comes without them, so a listener can start on any.
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// H.264 dropped a picture: those after it wait for a key picture.
    broken: bool,
    /// Raw video's packer, for the stream, format and transit time it was made for.
    raw: Option<((u64, StreamFormat, Duration), Packer)>,
    /// The frame being built, and its AVTP data unit.
    frame: Vec<u8>,
    avtpdu: Vec<u8>,
}

impl Packing {
    /// `talker`'s shaper, a new one where its stream or reservation is another.
    fn shaper(&mut self, talker: &Talker) -> &mut Shaper {
        let reserved = (
            talker.stream_id,
            talker.interval,
            talker.interval_frames,
            talker.max_frame_size,
        );
        let (made_for, shaper) = self
            .shaper
            .get_or_insert_with(|| (reserved, talker.shaper()));
        if *made_for != reserved {
            (*made_for, *shaper) = (reserved, talker.shaper());
        }
        shaper
    }
}

fn run(
    sender: &FrameSender,
    clock: &MediaClock,
    talker: &dyn Fn() -> Option<Talker>,
    taken: &Receiver<Picture>,
    packing: &mut Packing,
    counts: &SendCounts,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Relaxed) {
        let picture = match taken.recv_timeout(WAIT) {
            Ok(picture) => picture,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(talker) = talker().filter(|talker| talker.listeners > 0) else {
            packing.broken = true;
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if let Some(raw) = rvf::raw_format(talker.format) {
            if !send_raw(sender, clock, &talker, raw, &picture, packing, counts, stop) {
                return;
            }
            continue;
        }
        let Some(payloads) = pack(&talker, &picture.data, packing) else {
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        // A picture bigger than the reservation carries in its time would run into the next one's.
        if payloads.len() > talker.frames_per_picture() {
            packing.broken = true;
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let now = monotonic_now();
        let mut goes = packing.shaper(&talker).ready(now);
        // With an offset, a picture whose last frame would go after its deadline is left out whole, and with H.264 those after it until a key picture; with none, one whose frames before it would take longer than its time ahead.
        let last_goes = goes + talker.slot() * (payloads.len().saturating_sub(1) as u32);
        let missed = if talker.offset.is_zero() {
            goes > now + talker.due_after()
        } else {
            last_goes > talker.deadline(picture.taken)
        };
        if missed {
            packing.broken = true;
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let codec = cvf::video_format(talker.format).map(|video| video.codec);
        let Some(codec) = codec else {
            continue;
        };
        // Due the offset and transit time after it was taken, on gPTP
        // time; without gPTP time it carries none, and shows as it comes.
        let due = clock.locked().then(|| {
            let taken = i64::try_from(picture.taken.as_nanos()).unwrap_or(i64::MAX);
            taken + clock.offset() + i64::try_from(talker.due_after().as_nanos()).unwrap_or(0)
        });
        let timestamp = due.map(|due| due as u32);
        let h264_timestamp = if H264_CAPTURE_TIME {
            let taken = u64::try_from(picture.taken.as_nanos()).unwrap_or(0);
            (codec == Codec::H264).then(|| cvf::h264_timestamp(taken))
        } else {
            timestamp.filter(|_| codec == Codec::H264)
        };
        let mut sent_all = true;
        for (index, payload) in payloads.iter().enumerate() {
            let marker = index + 1 == payloads.len();
            let pdu = Pdu {
                stream_id: talker.stream_id,
                sequence: packing.sequence,
                timestamp: timestamp.filter(|_| cvf::carries_time(codec, payload, marker)),
                h264_timestamp,
                codec,
                marker,
                payload,
            };
            cvf::build(&mut packing.avtpdu, &pdu);
            uncertain::mark(&mut packing.avtpdu, clock.uncertain());
            ethernet(&mut packing.frame, &talker, &packing.avtpdu);
            if !wait_until(goes, stop) {
                return;
            }
            let shaper = packing.shaper(&talker);
            shaper.sent(goes, monotonic_now());
            goes = shaper.ready(goes);
            match sender.send(&packing.frame) {
                Ok(()) => {
                    counts.frames.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    sent_all = false;
                    counts.failed.fetch_add(1, Ordering::Relaxed);
                }
            }
            packing.sequence = packing.sequence.wrapping_add(1);
        }
        if sent_all {
            counts.pictures.fetch_add(1, Ordering::Relaxed);
        }
        if monotonic_now() > talker.deadline(picture.taken) {
            counts.late.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Sends a raw picture line by line across its frame period, the first frame [`RAW_DELAY`] or the talker's offset after it was taken, whichever is later, each line due the transit time after it goes; its start is put back past the last picture's end by up to [`RAW_LEEWAY`], and one put back further, too far behind its times, or of another size than the format's, is left out. False where told to stop meanwhile.
#[allow(clippy::too_many_arguments)]
fn send_raw(
    sender: &FrameSender,
    clock: &MediaClock,
    talker: &Talker,
    raw: RawFormat,
    picture: &Picture,
    packing: &mut Packing,
    counts: &SendCounts,
    stop: &AtomicBool,
) -> bool {
    let transit = talker.transit;
    let made_for = (talker.stream_id, talker.format, transit);
    if packing.raw.as_ref().is_none_or(|(key, _)| *key != made_for) {
        let transit_ns = u32::try_from(transit.as_nanos()).unwrap_or(u32::MAX);
        packing.raw =
            Packer::new(talker.stream_id, raw, transit_ns).map(|packer| (made_for, packer));
    }
    packing.shaper(talker);
    let Packing {
        raw,
        frame,
        next,
        shaper: Some((_, shaper)),
        ..
    } = packing
    else {
        return true;
    };
    let Some((_, packer)) = raw else {
        counts.dropped.fetch_add(1, Ordering::Relaxed);
        return true;
    };
    let due = picture.taken + raw_offset(talker.offset);
    let first = due.max(*next);
    // Behind its own times by this much, its lines still come in time.
    let goes = shaper.ready(first).max(monotonic_now());
    if first > due + RAW_LEEWAY || goes > first + RAW_LEEWAY.min(transit / 2) {
        counts.dropped.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let first_send = i64::try_from(first.as_nanos()).unwrap_or(i64::MAX);
    let offset = clock.locked().then(|| clock.offset());
    let (mut sent_all, mut stopped, mut last) = (true, false, first);
    let fitted = packer.picture(&picture.data, first_send, offset, |send_at, avtpdu| {
        if stopped {
            return;
        }
        ethernet(frame, talker, avtpdu);
        uncertain::mark(&mut frame[ETHERNET_LEN..], clock.uncertain());
        last = Duration::from_nanos(u64::try_from(send_at).unwrap_or(0));
        let goes = shaper.ready(last);
        if !wait_until(goes, stop) {
            stopped = true;
            return;
        }
        shaper.sent(goes, monotonic_now());
        match sender.send(frame) {
            Ok(()) => {
                counts.frames.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                sent_all = false;
                counts.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    if !fitted {
        counts.dropped.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    *next = last + talker.slot();
    if sent_all && !stopped {
        counts.pictures.fetch_add(1, Ordering::Relaxed);
    }
    !stopped
}

/// A picture's payloads in the output's format, at most as large as its
/// frames take; none where it cannot be sent: a picture of another
/// codec, a JPEG RFC 2435 cannot carry or of another kind or size than
/// the format's, or H.264 waiting for a key picture.
fn pack(talker: &Talker, data: &[u8], packing: &mut Packing) -> Option<Vec<Vec<u8>>> {
    let video = cvf::video_format(talker.format)?;
    let room = talker.room(video.codec);
    match video.codec {
        Codec::H264 => {
            let unit = complete(data, packing)?;
            Some(h264::packetize(&unit, room))
        }
        Codec::Mjpeg => {
            let parts = jpeg::parts(data)?;
            let size = (u32::from(parts.width), u32::from(parts.height));
            let format = cvf::mjpeg_format(parts.kind, size.0, size.1);
            if format != talker.format {
                return None;
            }
            jpeg::packetize(data, room)
        }
    }
}

/// An access unit ready to send: with the parameter sets last seen put
/// before a key picture that comes without them, and none for a picture
/// that follows one dropped, until a key picture.
fn complete(unit: &[u8], packing: &mut Packing) -> Option<Vec<u8>> {
    let nals = h264::nal_units(unit);
    let kind = |nal: &&[u8]| nal.first().map(|header| header & 0x1f);
    let key = nals.iter().any(|nal| kind(nal) == Some(IDR));
    for nal in &nals {
        match kind(nal) {
            Some(SPS) => packing.sps = Some(nal.to_vec()),
            Some(PPS) => packing.pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    if !key && packing.broken {
        return None;
    }
    packing.broken = false;
    let has = |wanted: u8| nals.iter().any(|nal| kind(nal) == Some(wanted));
    let mut out = Vec::with_capacity(unit.len() + 64);
    if key {
        for (wanted, set) in [(SPS, &packing.sps), (PPS, &packing.pps)] {
            if !has(wanted)
                && let Some(set) = set
            {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(set);
            }
        }
    }
    out.extend_from_slice(unit);
    Some(out)
}

/// The MJPEG format a camera's JPEG goes out in as it is, where RFC
/// 2435 can carry it: baseline, three components as its types have them,
/// a size in blocks of eight up to 2040, and JPEG's suggested Huffman
/// tables or none, as a listener puts those back. None otherwise, when
/// the camera's MJPEG cannot be sent untouched.
pub fn mjpeg_format_of(jpeg: &[u8]) -> Option<StreamFormat> {
    let parts = jpeg::parts(jpeg)?;
    let (width, height) = (u32::from(parts.width), u32::from(parts.height));
    let fits = |pixels: u32| pixels > 0 && pixels.is_multiple_of(8) && pixels <= 2040;
    if !fits(width) || !fits(height) {
        return None;
    }
    // A listener makes the JPEG again with the suggested tables: the
    // camera's own, where it gives them, must be those.
    let mut depacketizer = jpeg::Depacketizer::new();
    let payloads = jpeg::packetize(jpeg, 1400)?;
    let mut made = None;
    for (index, payload) in payloads.iter().enumerate() {
        made = depacketizer.push(index as u8, payload, index + 1 == payloads.len());
    }
    let made = made?;
    let own = huffman_tables(jpeg)?;
    let suggested = huffman_tables(&made)?;
    own.iter()
        .all(|(id, table)| suggested.get(id) == Some(table))
        .then(|| cvf::mjpeg_format(parts.kind, width, height))
}

/// A JPEG's Huffman tables before its scan, by class and destination;
/// none where its markers cannot be read.
fn huffman_tables(jpeg: &[u8]) -> Option<std::collections::HashMap<u8, Vec<u8>>> {
    const DHT: u8 = 0xc4;
    const SOS: u8 = 0xda;
    let mut tables = std::collections::HashMap::new();
    let mut at = 2;
    loop {
        if *jpeg.get(at)? != 0xff {
            return None;
        }
        let code = *jpeg.get(at + 1)?;
        if code == SOS {
            return Some(tables);
        }
        let length = usize::from(u16::from_be_bytes([*jpeg.get(at + 2)?, *jpeg.get(at + 3)?]));
        let mut body = jpeg.get(at + 4..at + 2 + length)?;
        if code == DHT {
            while let Some((&id, rest)) = body.split_first() {
                let counts = rest.get(..16)?;
                let used: usize = counts.iter().map(|&count| usize::from(count)).sum();
                let table = rest.get(..16 + used)?;
                tables.insert(id, table.to_vec());
                body = &rest[16 + used..];
            }
        }
        at += 2 + length;
    }
}

/// The octets [`ethernet`] writes before the AVTP data unit.
const ETHERNET_LEN: usize = 18;

/// Writes the Ethernet frame that carries `avtpdu` on `talker`'s stream:
/// its addresses, and its VLAN tag with the stream's priority.
fn ethernet(frame: &mut Vec<u8>, talker: &Talker, avtpdu: &[u8]) {
    frame.clear();
    frame.extend_from_slice(&talker.destination.0);
    frame.extend_from_slice(&talker.source.0);
    frame.extend_from_slice(&ETHERTYPE_VLAN.to_be_bytes());
    let tag = (u16::from(talker.pcp & 0x7) << 13) | (talker.vlan & 0x0fff);
    frame.extend_from_slice(&tag.to_be_bytes());
    frame.extend_from_slice(&ETHERTYPE_AVTP.to_be_bytes());
    frame.extend_from_slice(avtpdu);
}

/// Sleeps until `at` on the monotonic clock: false where it should stop
/// first.
fn wait_until(at: Duration, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = monotonic_now();
        if now >= at {
            return true;
        }
        std::thread::sleep((at - now).min(WAIT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talker(format: StreamFormat) -> Talker {
        Talker {
            stream_id: 0x0011_2233_4455_0001,
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0xfe, 1]),
            source: MacAddress([0, 0x11, 0x22, 0x33, 0x44, 0x55]),
            vlan: 2,
            pcp: 2,
            interval: Duration::from_micros(250),
            max_frame_size: 1500,
            interval_frames: 1,
            transit: Duration::from_millis(50),
            offset: Duration::ZERO,
            format,
            listeners: 1,
        }
    }

    #[test]
    fn a_coded_picture_is_due_its_offset_and_transit_after_capture_and_raw_goes_at_least_its_delay_after()
     {
        let mut sent = talker(cvf::h264_format());
        assert_eq!(sent.due_after(), Duration::from_millis(50));
        sent.offset = Duration::from_millis(30);
        assert_eq!(sent.due_after(), Duration::from_millis(80));
        assert_eq!(raw_offset(Duration::from_millis(30)), RAW_DELAY);
        assert_eq!(
            raw_offset(Duration::from_millis(55)),
            Duration::from_millis(55)
        );
    }

    /// With an offset, a coded picture's last frame goes by it (BV-40); without one, by its presentation time less what crossing takes.
    #[test]
    fn a_coded_pictures_last_frame_goes_by_its_offset() {
        let taken = Duration::from_secs(5);
        let mut sent = talker(cvf::h264_format());
        assert_eq!(
            sent.deadline(taken),
            taken + Duration::from_millis(50) - CROSSING
        );
        sent.offset = Duration::from_millis(30);
        assert_eq!(sent.deadline(taken), taken + Duration::from_millis(30));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn avb_endpointd_states_an_apps_raw_video_at_the_same_delay() {
        assert_eq!(
            RAW_DELAY,
            Duration::from_nanos(avb_endpointd::config::RAW_VIDEO_DELAY_NS)
        );
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| START_CODE.iter().chain(nal.iter()).copied())
            .collect()
    }

    #[test]
    fn key_pictures_carry_the_parameter_sets() {
        let sps: &[u8] = &[0x67, 0x42, 0, 0x1f];
        let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
        let idr: &[u8] = &[0x65, 1, 2, 3];
        let slice: &[u8] = &[0x41, 4, 5, 6];
        let mut packing = Packing::default();
        let first = complete(&annex_b(&[sps, pps, idr]), &mut packing).unwrap();
        assert_eq!(h264::nal_units(&first), vec![sps, pps, idr]);
        // A key picture without its sets gets the last ones seen.
        let again = complete(&annex_b(&[idr]), &mut packing).unwrap();
        assert_eq!(h264::nal_units(&again), vec![sps, pps, idr]);
        let other = complete(&annex_b(&[slice]), &mut packing).unwrap();
        assert_eq!(h264::nal_units(&other), vec![slice]);
    }

    #[test]
    fn after_a_drop_h264_waits_for_a_key_picture() {
        let idr: &[u8] = &[0x65, 1, 2, 3];
        let slice: &[u8] = &[0x41, 4, 5, 6];
        let mut packing = Packing {
            broken: true,
            ..Packing::default()
        };
        assert_eq!(complete(&annex_b(&[slice]), &mut packing), None);
        assert!(complete(&annex_b(&[idr]), &mut packing).is_some());
        assert!(complete(&annex_b(&[slice]), &mut packing).is_some());
    }

    #[test]
    fn frames_fit_the_reservation_and_come_back_whole() {
        let sps: &[u8] = &[0x67, 0x42, 0, 0x1f];
        let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
        let idr: Vec<u8> = std::iter::once(0x65)
            .chain((0..20_000).map(|i| (i % 251) as u8 + 1))
            .collect();
        let unit = annex_b(&[sps, pps, &idr]);
        let talker = talker(cvf::h264_format());
        let mut packing = Packing::default();
        let payloads = pack(&talker, &unit, &mut packing).unwrap();
        let mut depacketizer = h264::Depacketizer::new();
        let mut whole = None;
        for (index, payload) in payloads.iter().enumerate() {
            let pdu = Pdu {
                stream_id: talker.stream_id,
                sequence: index as u8,
                timestamp: Some(1234),
                h264_timestamp: Some(1234),
                codec: Codec::H264,
                marker: index + 1 == payloads.len(),
                payload,
            };
            cvf::build(&mut packing.avtpdu, &pdu);
            assert!(packing.avtpdu.len() <= usize::from(talker.max_frame_size));
            ethernet(&mut packing.frame, &talker, &packing.avtpdu);
            let read = cvf::parse(cvf::avtpdu(&packing.frame).unwrap()).unwrap();
            assert_eq!(read.stream_id, talker.stream_id);
            assert_eq!(read.timestamp, Some(1234));
            whole = depacketizer
                .push(read.sequence, read.payload, read.marker)
                .or(whole);
        }
        let whole = whole.expect("the picture comes back");
        assert_eq!(h264::nal_units(&whole.data), vec![sps, pps, &idr[..]]);
    }

    #[test]
    fn the_shaper_stays_until_the_reservation_changes() {
        let mut talker = talker(cvf::h264_format());
        let mut packing = Packing::default();
        let at = Duration::from_secs(1);
        packing.shaper(&talker).sent(at, at);
        assert!(packing.shaper(&talker).ready(at) > at);
        talker.interval_frames = 2;
        assert_eq!(packing.shaper(&talker).ready(at), at);
    }

    #[test]
    fn a_picture_keeps_to_what_the_reservation_carries_in_its_time() {
        let talker = talker(cvf::mjpeg_format(1, 1280, 720));
        assert_eq!(talker.frames_per_picture(), 133);
        let doubled = Talker {
            interval_frames: 2,
            ..talker
        };
        assert_eq!(doubled.frames_per_picture(), 266);
    }

    #[test]
    fn jpegs_rfc_2435_cannot_carry_are_left_out() {
        let talker = talker(cvf::mjpeg_format(1, 640, 480));
        let mut packing = Packing::default();
        assert_eq!(pack(&talker, &[0xff, 0xd8, 0xff, 0xd9], &mut packing), None);
        assert_eq!(pack(&talker, b"not a jpeg", &mut packing), None);
    }

    #[test]
    fn the_vlan_tag_carries_the_priority() {
        let talker = talker(cvf::h264_format());
        let mut frame = Vec::new();
        ethernet(&mut frame, &talker, &[0x03]);
        assert_eq!(&frame[..6], &talker.destination.0);
        assert_eq!(&frame[6..12], &talker.source.0);
        assert_eq!(&frame[12..14], &[0x81, 0x00]);
        assert_eq!(u16::from_be_bytes([frame[14], frame[15]]), (2 << 13) | 2);
        assert_eq!(&frame[16..18], &[0x22, 0xf0]);
    }
}
