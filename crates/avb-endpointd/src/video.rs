//! Video streams: the compressed and raw video formats they offer, and
//! how the daemon takes them.
//!
//! The daemon reserves a bound video input's stream and counts its
//! frames, for controllers' counters and the status. An app such as plaa
//! takes the pictures off the port itself, as avb-stream's `cvf::receive`
//! and `rvf::receive` do. Where the input is a camera and its stream MJPEG
//! or raw video, the daemon also passes each JPEG, raw pictures coded so,
//! to a PipeWire camera, at the time it is due; where it has a `dump`, the
//! daemon writes the pictures to a file.
//!
//! A video output's stream the daemon advertises, in class B, and an app
//! such as plaa sends its pictures, as the status says it is reserved.

use std::fs::File;
use std::io::{self, BufWriter, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use atdecc::MacAddress;
use atdecc::entity::{VideoCluster, VideoClusterFormat};
use atdecc::stream_format::StreamFormat;
use avb_net::stream::FrameReceiver;
use avb_pipewire::VirtualCamera;
use avb_stream::cvf::receive::Receiving;
use avb_stream::cvf::{self, Codec, Coded, Counts as PictureCounts};
use avb_stream::rvf;
use avb_stream::{ListenerStats, MediaClock};

use crate::mux::Container;
use crate::mux::mkv::Mkv;
use crate::mux::mp4::Mp4;
use crate::raw::{self, AsJpeg};
use crate::status::DumpStatus;

/// A video output's max transit time when no controller set one: class
/// B's, as its pictures take class B's way. Its app presents each picture
/// this long after its capture.
pub const OUTPUT_TRANSIT: u32 = 50_000_000;

/// The most octets of AVTP in a video output's frame, the whole payload
/// of an Ethernet frame: its reservation's frame size.
pub const OUTPUT_FRAME_SIZE: u16 = 1500;

/// The pictures waiting to be written at most; a later one is skipped.
const DUMP_QUEUE: usize = 64;

/// A dump's times are flushed to their file every this many pictures.
const TIMES_FLUSH: u64 = 30;

/// Whether a listener here reads `format`: H.264, progressive MJPEG of
/// a size, a multiple of eight up to 2040 as its format says it, or raw
/// video of a size in 8-bit 4:2:2 or 4:2:0.
pub fn readable(format: StreamFormat) -> bool {
    raw::readable(format)
        || cvf::video_format(format).is_some_and(|video| match video.codec {
            Codec::H264 => true,
            Codec::Mjpeg => video.progressive && video.size.is_some(),
        })
}

/// A video output's formats from those its file lists, each once in
/// their order, and those refused, which a listener here wouldn't read,
/// or raw video an app here can't send; MJPEG at 720p alone where none is
/// offered, as every talker offers it (Basic Video §2).
pub fn output_formats(listed: &[StreamFormat]) -> (Vec<StreamFormat>, Vec<StreamFormat>) {
    let mut offered = Vec::new();
    let mut refused = Vec::new();
    for &format in listed {
        let unsendable = rvf::raw_format(format).is_some() && !raw::sendable(format);
        if !readable(format) || unsendable {
            refused.push(format);
        } else if !offered.contains(&format) {
            offered.push(format);
        }
    }
    if offered.is_empty() {
        offered.push(cvf::mjpeg_format(1, 1280, 720));
    }
    (offered, refused)
}

/// The pictures a second a camera tells apps of: MJPEG over AVB names no
/// rate, and the pictures come as they come.
pub const CAMERA_RATE: u32 = 30;

/// The furthest ahead of its time a picture waits to be shown; one due
/// later than this shows at once, as its time can't be right.
const MOST_AHEAD: Duration = Duration::from_millis(500);

/// The size of an MJPEG format's pictures, in pixels; none for another
/// format, or one that names no size.
pub fn mjpeg_size(format: StreamFormat) -> Option<(u32, u32)> {
    let video = cvf::video_format(format)?;
    (video.codec == Codec::Mjpeg)
        .then_some(video.size)
        .flatten()
}

/// The size of a raw video format's pictures, in pixels, where a listener here takes it.
pub fn raw_size(format: StreamFormat) -> Option<(u32, u32)> {
    raw::readable(format).then(|| raw::size(format)).flatten()
}

/// MJPEG's picture sizes a video input offers, in pixels: Basic Video's
/// named ones, the common ones, and those Scramble's ESP camera sends.
const SIZES: [(u32, u32); 8] = [
    (320, 240),
    (640, 480),
    (800, 640),
    (800, 800),
    (800, 1280),
    (1280, 720),
    (1280, 960),
    (1920, 1080),
];

/// A stream that sent nothing for this long has unlocked.
const UNLOCKED_AFTER: Duration = Duration::from_secs(1);

/// The longest a read waits, so the thread sees it should stop.
const WAIT: Duration = Duration::from_millis(100);

/// The formats a video input offers: H.264, then progressive MJPEG at
/// each size, 4:2:0 then 4:2:2, then Basic Video's raw video. A
/// controller binds it to a talker in the very format the talker sends,
/// as a video stream suits a listener only in that.
pub fn formats() -> Vec<StreamFormat> {
    let mut formats = vec![cvf::h264_format()];
    for kind in [1, 0] {
        formats.extend(
            SIZES
                .iter()
                .map(|&(width, height)| cvf::mjpeg_format(kind, width, height)),
        );
    }
    formats.extend(raw::INPUT_SIZES.map(raw::format));
    formats
}

/// The sizes H.264 is sent at that a listener here takes, largest first (Basic Video §2).
const H264_SIZES: [(u16, u16); 2] = [(1920, 1080), (1280, 720)];

/// The frame rates a video input takes, its pictures shown as they're due whatever the rate; 30 preferred.
const INPUT_RATES: [u32; 5] = [30, 24, 25, 50, 60];

/// The VIDEO_CLUSTERs of a video stream offering `formats` that an app sends or a listener takes: MJPEG's sizes, H.264's named ones and raw video's, an output's at 30 a second. A raw picture shows whole as its last line is due, which an input's raw cluster states (BV-42).
pub fn clusters(formats: &[StreamFormat], input: bool) -> Vec<VideoCluster> {
    let rates = if input {
        INPUT_RATES.to_vec()
    } else {
        vec![CAMERA_RATE]
    };
    let mut clusters = Vec::new();
    let sizes: Vec<(u16, u16)> = formats
        .iter()
        .filter_map(|format| mjpeg_size(*format))
        .map(|(width, height)| (width as u16, height as u16))
        .fold(Vec::new(), |mut sizes, size| {
            if !sizes.contains(&size) {
                sizes.push(size);
            }
            sizes
        });
    if !sizes.is_empty() {
        clusters.push(VideoCluster::new(
            VideoClusterFormat::MJPEG,
            sizes,
            rates.clone(),
            0,
        ));
    }
    if formats.contains(&cvf::h264_format()) {
        clusters.push(VideoCluster::new(
            VideoClusterFormat::H264,
            H264_SIZES.to_vec(),
            rates,
            0,
        ));
    }
    let raw: Vec<(u16, u16)> = formats
        .iter()
        .filter_map(|format| raw::size(*format))
        .map(|(width, height)| (width as u16, height as u16))
        .fold(Vec::new(), |mut sizes, size| {
            if !sizes.contains(&size) {
                sizes.push(size);
            }
            sizes
        });
    if let Some(tallest) = raw.iter().map(|(_, height)| *height).max() {
        let rate = u32::from(raw::RATE);
        let latency = if input {
            raw::last_line_ns(tallest, rate)
        } else {
            0
        };
        clusters.push(VideoCluster::new(
            VideoClusterFormat::RVF,
            raw,
            vec![rate],
            latency,
        ));
    }
    clusters
}

/// Has an app output's clusters state `lag`, from a picture's capture to its going to the MAC, never 0 (BV-41): until the app gives one, coded video's is one picture's time and [`CODING_GUESS`](crate::capture::CODING_GUESS), and raw video's is at least [`RAW_VIDEO_DELAY_NS`](crate::config::RAW_VIDEO_DELAY_NS) (BV-52).
pub fn state_lag(clusters: &mut [VideoCluster], lag: Option<Duration>) {
    let lag = lag.filter(|lag| !lag.is_zero());
    for cluster in clusters {
        let lag = match lag {
            _ if cluster.format == VideoClusterFormat::RVF => lag
                .unwrap_or_default()
                .max(Duration::from_nanos(crate::config::RAW_VIDEO_DELAY_NS)),
            Some(lag) => lag,
            None => crate::capture::offset(
                Duration::ZERO,
                cluster.current_rate,
                crate::capture::CODING_GUESS,
            ),
        };
        cluster.path_latency = u32::try_from(lag.as_nanos()).unwrap_or(u32::MAX);
    }
}

/// The most frames each class B interval Basic Video lets a video stream reserve (BV-13): 1 for a stream at 720p or smaller at up to 30 a second, or on a link under 1 Gb/s; 4 at 1 Gb/s; 8 at 2.5 Gb/s or faster. A link of unknown speed, 0, sets no limit of its own.
pub fn most_interval_frames(link_mbps: u32, size: Option<(u32, u32)>, rate: u32) -> u16 {
    let small = size.is_some_and(|(width, height)| width * height <= 1280 * 720) && rate <= 30;
    match link_mbps {
        _ if small => 1,
        0 => u16::MAX,
        1..1000 => 1,
        1000..2500 => 4,
        _ => 8,
    }
}

/// A video stream's counters, as its thread keeps them.
#[derive(Debug, Default)]
struct Counts {
    frames: AtomicU64,
    mismatches: AtomicU64,
    locked_times: AtomicU64,
    unlocked_times: AtomicU64,
    locked: AtomicBool,
}

/// What the thread keeps of the stream as it counts its frames.
struct Counting {
    stream_id: u64,
    counts: Arc<Counts>,
    sequence: Option<u8>,
    last_frame: Option<Instant>,
}

impl Counting {
    fn new(stream_id: u64, counts: Arc<Counts>) -> Self {
        Self {
            stream_id,
            counts,
            sequence: None,
            last_frame: None,
        }
    }

    /// Counts one Ethernet frame that came at `now`, where it is the
    /// stream's.
    fn frame(&mut self, now: Instant, frame: &[u8]) {
        let Some(avtpdu) = cvf::avtpdu(frame) else {
            return;
        };
        let Some((stream_id, sequence)) = cvf::parse(avtpdu)
            .map(|pdu| (pdu.stream_id, pdu.sequence))
            .or_else(|| rvf::parse(avtpdu).map(|pdu| (pdu.stream_id, pdu.sequence)))
        else {
            return;
        };
        if stream_id != self.stream_id {
            return;
        }
        let counts = &self.counts;
        counts.frames.fetch_add(1, Ordering::Relaxed);
        if self
            .sequence
            .is_some_and(|last| sequence != last.wrapping_add(1))
        {
            counts.mismatches.fetch_add(1, Ordering::Relaxed);
        }
        self.sequence = Some(sequence);
        self.last_frame = Some(now);
        if !counts.locked.swap(true, Ordering::Relaxed) {
            counts.locked_times.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Unlocks the stream where it has sent nothing for a while, as of
    /// `now`; frames after count afresh.
    fn tick(&mut self, now: Instant) {
        let quiet = self
            .last_frame
            .is_some_and(|last| now.duration_since(last) >= UNLOCKED_AFTER);
        if quiet && self.counts.locked.swap(false, Ordering::Relaxed) {
            self.counts.unlocked_times.fetch_add(1, Ordering::Relaxed);
            self.sequence = None;
        }
    }
}

/// A video input's stream being counted. Dropping it stops the thread.
pub struct VideoCount {
    counts: Arc<Counts>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VideoCount {
    /// Counts the frames of `stream_id` sent to any of `destinations`
    /// (one or two) on `interface`.
    pub fn start(interface: &str, stream_id: u64, destinations: &[MacAddress]) -> io::Result<Self> {
        let receiver = FrameReceiver::open(interface, cvf::SUBTYPE, destinations)?;
        let counts = Arc::new(Counts::default());
        let stop = Arc::new(AtomicBool::new(false));
        let mut counting = Counting::new(stream_id, counts.clone());
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("avb-video-in".into())
            .spawn(move || {
                let mut buffer = vec![0u8; 2048];
                while !stopping.load(Ordering::Relaxed) {
                    match receiver.receive(&mut buffer, Some(WAIT)) {
                        Ok(Some(length)) => counting.frame(Instant::now(), &buffer[..length]),
                        Ok(None) => {}
                        Err(_) => std::thread::sleep(WAIT),
                    }
                    counting.tick(Instant::now());
                }
            })?;
        Ok(Self {
            counts,
            stop,
            thread: Some(thread),
        })
    }

    /// The stream's counters as a listener's: frames received, sequence
    /// numbers out of order, and locked and unlocked as frames come and
    /// stop. Its pictures aren't assembled here, so none are late.
    pub fn stats(&self) -> ListenerStats {
        stats_of(&self.counts)
    }
}

fn stats_of(counts: &Counts) -> ListenerStats {
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    ListenerStats {
        frames_received: read(&counts.frames),
        sequence_mismatches: read(&counts.mismatches),
        media_locked: read(&counts.locked_times),
        media_unlocked: read(&counts.unlocked_times),
        locked: counts.locked.load(Ordering::Relaxed),
        ..ListenerStats::default()
    }
}

impl Drop for VideoCount {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether a stream's frames still come, by their count: locked while it
/// grows, unlocked a second after it stops.
#[derive(Debug, Default)]
struct Lock {
    locked: AtomicBool,
    locked_times: AtomicU64,
    unlocked_times: AtomicU64,
}

/// What a camera's thread keeps to tell [`Lock`]: the frames it last
/// saw counted, and when they last grew.
#[derive(Debug, Default)]
struct LockWatch {
    frames: u64,
    grew: Option<Instant>,
}

impl LockWatch {
    fn watch(&mut self, now: Instant, frames: u64, lock: &Lock) {
        if frames != self.frames {
            self.frames = frames;
            self.grew = Some(now);
            if !lock.locked.swap(true, Ordering::Relaxed) {
                lock.locked_times.fetch_add(1, Ordering::Relaxed);
            }
        } else if self
            .grew
            .is_some_and(|grew| now.duration_since(grew) >= UNLOCKED_AFTER)
            && lock.locked.swap(false, Ordering::Relaxed)
        {
            lock.unlocked_times.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A stream's pictures taken off the port: compressed video as it comes, or raw video coded as JPEGs. It is held only to keep taking them; dropping it stops.
#[allow(dead_code)]
enum Taking {
    Coded(Receiving),
    Raw(AsJpeg),
}

/// Either kind's counts, read as compressed video's six: frames, lost, pictures, dropped, late and skipped.
#[derive(Clone)]
enum Tally {
    Coded(Arc<PictureCounts>),
    Raw(Arc<rvf::Counts>),
}

impl Tally {
    fn read(&self) -> [u64; 6] {
        match self {
            Tally::Coded(counts) => counts.read(),
            Tally::Raw(counts) => counts.read(),
        }
    }

    fn frames(&self) -> u64 {
        self.read()[0]
    }

    /// As a listener's counters: frames received, frames lost by their sequence numbers, and pictures that came whole after they were due.
    fn stats(&self, lock: &Lock) -> ListenerStats {
        let [frames, lost, _, _, late, _] = self.read();
        ListenerStats {
            frames_received: frames,
            sequence_mismatches: lost,
            late,
            media_locked: lock.locked_times.load(Ordering::Relaxed),
            media_unlocked: lock.unlocked_times.load(Ordering::Relaxed),
            locked: lock.locked.load(Ordering::Relaxed),
            ..ListenerStats::default()
        }
    }
}

/// Takes the frames of `stream_id` sent to `destination` on `interface` in `format`, each picture to `sink`: raw video's coded as JPEGs.
fn take(
    interface: &str,
    stream_id: u64,
    destination: MacAddress,
    format: StreamFormat,
    sink: std::sync::mpsc::SyncSender<Coded>,
) -> io::Result<(Taking, Tally)> {
    let clock = MediaClock::gptpd(interface);
    if let Some(raw) = rvf::raw_format(format) {
        let taking = AsJpeg::start(interface, stream_id, destination, raw, sink, clock)?;
        let tally = Tally::Raw(taking.counts().clone());
        return Ok((Taking::Raw(taking), tally));
    }
    let counts = Arc::new(PictureCounts::default());
    let receiving = Receiving::start_with_format(
        interface,
        stream_id,
        destination,
        format,
        sink,
        counts.clone(),
        clock,
    )?;
    Ok((Taking::Coded(receiving), Tally::Coded(counts)))
}

/// A video input's MJPEG stream shown on a PipeWire camera: its frames
/// put back together picture by picture, as avb-stream does for a
/// player, and each JPEG shown when it is due. Dropping it stops both
/// threads and removes the camera.
pub struct CameraFeed {
    receiving: Option<Taking>,
    counts: Tally,
    lock: Arc<Lock>,
    forwarding: Option<JoinHandle<()>>,
}

impl CameraFeed {
    /// Takes the MJPEG or raw video frames of `stream_id` sent to
    /// `destination` on `interface`, and shows each picture on `camera`.
    pub fn start(
        interface: &str,
        stream_id: u64,
        destination: MacAddress,
        format: StreamFormat,
        camera: VirtualCamera,
    ) -> io::Result<Self> {
        // Two pictures waiting at most: a later one is skipped, and the
        // receiving waits for a key picture, which every JPEG is.
        let (sink, pictures) = sync_channel::<Coded>(2);
        let lock = Arc::new(Lock::default());
        let (receiving, counts) = take(interface, stream_id, destination, format, sink)?;
        let (counted, locking) = (counts.clone(), lock.clone());
        let forwarding = std::thread::Builder::new()
            .name("avb-camera".into())
            .spawn(move || {
                let mut watch = LockWatch::default();
                loop {
                    match pictures.recv_timeout(WAIT) {
                        Ok(picture) => {
                            if let Some(at) = picture.at {
                                let ahead = at.saturating_duration_since(Instant::now());
                                if ahead <= MOST_AHEAD {
                                    std::thread::sleep(ahead);
                                }
                            }
                            camera.show(picture.data);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        // The receiving stopped.
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                    watch.watch(Instant::now(), counted.frames(), &locking);
                }
            })?;
        Ok(Self {
            receiving: Some(receiving),
            counts,
            lock,
            forwarding: Some(forwarding),
        })
    }

    /// The stream's counters as a listener's: frames received, frames
    /// lost by their sequence numbers, pictures that came whole after
    /// they were due, and locked and unlocked as frames come and stop.
    pub fn stats(&self) -> ListenerStats {
        self.counts.stats(&self.lock)
    }
}

impl Drop for CameraFeed {
    fn drop(&mut self) {
        // The receiving stops first, which ends the pictures, and the
        // forwarding with them, the camera going with it.
        self.receiving.take();
        if let Some(thread) = self.forwarding.take() {
            let _ = thread.join();
        }
    }
}

/// What a dump's thread says of its file.
#[derive(Debug, Default)]
struct Written {
    pictures: AtomicU64,
    bytes: AtomicU64,
    full: AtomicBool,
}

/// The pictures' file, in the container for their codec: H.264 in MP4,
/// MJPEG in Matroska.
enum Clip<W: Write + Seek> {
    Mp4(Mp4<W>),
    Mkv(Mkv<W>),
}

impl<W: Write + Seek> Clip<W> {
    fn of(codec: Codec, out: W) -> Self {
        match codec {
            Codec::H264 => Clip::Mp4(Mp4::new(out)),
            Codec::Mjpeg => Clip::Mkv(Mkv::new(out)),
        }
    }
}

impl<W: Write + Seek> Container for Clip<W> {
    fn picture(&mut self, data: &[u8], key: bool, at: i64) -> io::Result<bool> {
        match self {
            Clip::Mp4(mp4) => mp4.picture(data, key, at),
            Clip::Mkv(mkv) => mkv.picture(data, key, at),
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        match self {
            Clip::Mp4(mp4) => mp4.finish(),
            Clip::Mkv(mkv) => mkv.finish(),
        }
    }
}

/// What a dump's thread keeps as it writes: the pictures to their
/// container, and as they came where asked, and a line of when each came.
struct Dumping<C: Container, R: Write, T: Write> {
    clip: C,
    raw: Option<R>,
    times: T,
    /// The most octets of pictures its files take.
    limit: u64,
    written: Arc<Written>,
    counts: Tally,
    /// Whether a key picture came, which the files start with.
    keyed: bool,
    /// When the first picture shows, from which the clip's times count.
    origin: Option<Instant>,
}

/// The first line of a dump's times.
const TIMES_HEADER: &str = "picture,arrival_utc_ns,due_in_ms,bytes,key,frames,lost,dropped";

impl<C: Container, R: Write, T: Write> Dumping<C, R, T> {
    fn new(
        clip: C,
        raw: Option<R>,
        mut times: T,
        limit: u64,
        counts: Tally,
        written: Arc<Written>,
    ) -> io::Result<Self> {
        writeln!(times, "{TIMES_HEADER}")?;
        Ok(Self {
            clip,
            raw,
            times,
            limit,
            written,
            counts,
            keyed: false,
            origin: None,
        })
    }

    /// Writes `picture`, which came at `now`, `arrival` on the wall
    /// clock: none before the first key picture, nor past the limit,
    /// where the clip is finished. Whether it reached the limit just now.
    fn picture(&mut self, picture: &Coded, now: Instant, arrival: SystemTime) -> io::Result<bool> {
        if !self.keyed && !picture.key {
            return Ok(false);
        }
        self.keyed = true;
        if self.written.full.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let size = picture.data.len() as u64;
        let cost = size * (1 + u64::from(self.raw.is_some()));
        let bytes = self.written.bytes.load(Ordering::Relaxed);
        if bytes + cost > self.limit {
            self.written.full.store(true, Ordering::Relaxed);
            self.finish()?;
            return Ok(true);
        }
        // The clip shows it at its presentation time, or as it came where
        // gPTP gives none, counted from the first picture's.
        let shows = picture.at.unwrap_or(now);
        let origin = *self.origin.get_or_insert(shows);
        let at = if shows >= origin {
            shows.duration_since(origin).as_nanos() as i64
        } else {
            -(origin.duration_since(shows).as_nanos() as i64)
        };
        self.clip.picture(&picture.data, picture.key, at)?;
        if let Some(raw) = &mut self.raw {
            raw.write_all(&picture.data)?;
        }
        self.written.bytes.fetch_add(cost, Ordering::Relaxed);
        let number = self.written.pictures.fetch_add(1, Ordering::Relaxed) + 1;
        // Before it's due is ahead, positive; after, late, negative.
        let due_in = picture.at.map_or_else(String::new, |at| {
            let ms = if at >= now {
                at.duration_since(now).as_secs_f64() * 1000.0
            } else {
                -(now.duration_since(at).as_secs_f64() * 1000.0)
            };
            format!("{ms:.3}")
        });
        let arrival = arrival
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let [frames, lost, _, dropped, _, _] = self.counts.read();
        writeln!(
            self.times,
            "{number},{arrival},{due_in},{size},{},{frames},{lost},{dropped}",
            u8::from(picture.key)
        )?;
        if number.is_multiple_of(TIMES_FLUSH) {
            self.times.flush()?;
        }
        Ok(false)
    }

    /// Finishes the clip, saying its length, and writes out the rest.
    fn finish(&mut self) -> io::Result<()> {
        self.clip.finish()?;
        if let Some(raw) = &mut self.raw {
            raw.flush()?;
        }
        self.times.flush()
    }
}

/// A video input's stream written to a file, its pictures put back
/// together as avb-stream does for a player, and written as they come,
/// each with the time it shows: H.264 in a fragmented MP4 from its first
/// key picture, MJPEG in Matroska. Beside it, a `.csv` of when each
/// picture came, and where asked, the pictures as they came: an Annex B
/// `.h264`, or the JPEGs one after another in a `.mjpeg`. Raw video is
/// written as MJPEG, each picture coded as it comes. The files are
/// made as the first key picture comes, by its codec, as the talker may
/// send another format than the input's. Dropping it stops both threads
/// and finishes the files.
pub struct VideoDump {
    receiving: Option<Taking>,
    counts: Tally,
    lock: Arc<Lock>,
    written: Arc<Written>,
    file: Arc<std::sync::Mutex<Option<PathBuf>>>,
    writing: Option<JoinHandle<()>>,
}

/// A dump's files as its thread writes them.
type FileDumping = Dumping<Clip<BufWriter<File>>, BufWriter<File>, BufWriter<File>>;

impl VideoDump {
    /// Takes the frames of `stream_id`, sent to `destination` on
    /// `interface`, and writes them to new files in `folder`, made if it
    /// isn't there, named after the input, `name`, and the time; `raw`,
    /// the pictures as they came too; up to `limit` octets of pictures in
    /// all. Anyone may read the files. Its journal lines start with
    /// `said`. Only frames of `format` are taken.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        interface: &str,
        stream_id: u64,
        destination: MacAddress,
        format: StreamFormat,
        folder: &Path,
        name: &str,
        said: String,
        limit: u64,
        raw: bool,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(folder)?;
        let (sink, pictures) = sync_channel::<Coded>(DUMP_QUEUE);
        let (receiving, counts) = take(interface, stream_id, destination, format, sink)?;
        let written = Arc::new(Written::default());
        let file = Arc::new(std::sync::Mutex::new(None));
        let lock = Arc::new(Lock::default());
        let (counted, locking, writes, named) =
            (counts.clone(), lock.clone(), written.clone(), file.clone());
        let (folder, name) = (folder.to_path_buf(), name.to_owned());
        let writing = std::thread::Builder::new()
            .name("avb-dump".into())
            .spawn(move || {
                let mut watch = LockWatch::default();
                let mut dumping: Option<FileDumping> = None;
                loop {
                    match pictures.recv_timeout(WAIT) {
                        Ok(picture) => {
                            let full = writes.full.load(Ordering::Relaxed);
                            if dumping.is_none() && picture.key && !full {
                                let made = dump_files(
                                    &folder,
                                    &name,
                                    picture.codec,
                                    raw,
                                    SystemTime::now(),
                                )
                                .and_then(|files| {
                                    let made = Dumping::new(
                                        Clip::of(picture.codec, BufWriter::new(files.clip)),
                                        files.raw.map(BufWriter::new),
                                        BufWriter::new(files.times),
                                        limit,
                                        counted.clone(),
                                        writes.clone(),
                                    )?;
                                    Ok((files.path, made))
                                });
                                match made {
                                    Ok((path, made)) => {
                                        println!("{said}: writing {}", path.display());
                                        *named.lock().unwrap_or_else(PoisonError::into_inner) =
                                            Some(path);
                                        dumping = Some(made);
                                    }
                                    Err(error) => {
                                        println!(
                                            "{said}: can't write to {}: {error}",
                                            folder.display()
                                        );
                                        writes.full.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                            if let Some(dumping) = dumping.as_mut() {
                                match dumping.picture(&picture, Instant::now(), SystemTime::now()) {
                                    Ok(true) => println!(
                                        "{said}: the files reached their limit, {limit} bytes; later pictures are left out"
                                    ),
                                    Ok(false) => {}
                                    Err(error) => {
                                        println!(
                                            "{said}: can't write: {error}; later pictures are left out"
                                        );
                                        writes.full.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        // The receiving stopped.
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    watch.watch(Instant::now(), counted.frames(), &locking);
                }
                if let Some(Err(error)) = dumping.as_mut().map(Dumping::finish) {
                    println!("{said}: can't write: {error}");
                }
            })?;
        Ok(Self {
            receiving: Some(receiving),
            counts,
            lock,
            written,
            file,
            writing: Some(writing),
        })
    }

    /// The clip it writes the pictures to, once the first key picture
    /// came.
    pub fn file(&self) -> Option<PathBuf> {
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The clip, as the status says it: none named until it is made.
    pub fn status(&self) -> DumpStatus {
        DumpStatus {
            file: self
                .file()
                .map(|file| file.display().to_string())
                .unwrap_or_default(),
            pictures: self.written.pictures.load(Ordering::Relaxed),
            bytes: self.written.bytes.load(Ordering::Relaxed),
            full: self.written.full.load(Ordering::Relaxed),
        }
    }

    /// The stream's counters as a listener's, as a camera's are.
    pub fn stats(&self) -> ListenerStats {
        self.counts.stats(&self.lock)
    }
}

impl Drop for VideoDump {
    fn drop(&mut self) {
        // The receiving stops first, which ends the pictures, and the
        // writing with them, which finishes the files.
        self.receiving.take();
        if let Some(thread) = self.writing.take() {
            let _ = thread.join();
        }
    }
}

/// A dump's new files.
struct DumpFiles {
    path: PathBuf,
    clip: File,
    raw: Option<File>,
    times: File,
}

/// The extensions of a codec's clip and of its pictures as they came.
fn extensions(codec: Codec) -> (&'static str, &'static str) {
    match codec {
        Codec::H264 => ("mp4", "h264"),
        Codec::Mjpeg => ("mkv", "mjpeg"),
    }
}

/// A dump's new files in `folder`, made if it isn't there, named after
/// the input, `name`, and `time` in UTC: the clip, in its codec's
/// container; the times, `.csv`; and with `raw`, the pictures as they
/// came, with its codec's extension. Anyone may read them.
fn dump_files(
    folder: &Path,
    name: &str,
    codec: Codec,
    raw: bool,
    time: SystemTime,
) -> io::Result<DumpFiles> {
    std::fs::create_dir_all(folder)?;
    let (clip_extension, raw_extension) = extensions(codec);
    let base = dump_base(name, time);
    let open = |path: &Path| {
        File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(path)
    };
    // Two starts in one second take a number after the second.
    for attempt in 1..=99u32 {
        let stem = if attempt == 1 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let path = folder.join(format!("{stem}.{clip_extension}"));
        let clip = match open(&path) {
            Ok(clip) => clip,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let mut made = vec![path.clone()];
        let mut open_beside = |extension: &str| {
            let beside = folder.join(format!("{stem}.{extension}"));
            let opened = open(&beside);
            if opened.is_ok() {
                made.push(beside);
            }
            opened
        };
        let others = open_beside("csv").and_then(|times| {
            let raw = raw.then(|| open_beside(raw_extension)).transpose()?;
            Ok((times, raw))
        });
        match others {
            Ok((times, raw)) => {
                return Ok(DumpFiles {
                    path,
                    clip,
                    raw,
                    times,
                });
            }
            Err(error) => {
                for file in made {
                    let _ = std::fs::remove_file(file);
                }
                // A file beside it of that name already: the next name.
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{base}: 99 files of that name already"),
    ))
}

/// A dump's file name, without its extension: the input's name, its
/// letters, digits, dashes and underscores, others as underscores, then
/// the time in UTC, as "Video-20261203T081500Z".
fn dump_base(name: &str, time: SystemTime) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if name.is_empty() {
        "video".into()
    } else {
        name
    };
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (year, month, day) = civil_date(seconds / 86_400);
    let of_day = seconds % 86_400;
    format!(
        "{name}-{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

/// The year, month and day of the `days`th day since 1970-01-01, in the
/// proleptic Gregorian calendar.
fn civil_date(days: u64) -> (u64, u64, u64) {
    // Counted from 0000-03-01, in eras of 400 years.
    let days = days + 719_468;
    let era = days / 146_097;
    let of_era = days % 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use avb_stream::cvf::{Codec, Pdu};

    const STREAM: u64 = 0x8c1f_6436_c030_0002;

    /// An Ethernet frame of compressed video: `stream_id`'s frame
    /// `sequence`.
    fn frame(stream_id: u64, sequence: u8) -> Vec<u8> {
        let mut avtpdu = Vec::new();
        cvf::build(
            &mut avtpdu,
            &Pdu {
                stream_id,
                sequence,
                timestamp: Some(1000),
                h264_timestamp: None,
                codec: Codec::Mjpeg,
                marker: true,
                payload: &[0u8; 64],
            },
        );
        let mut frame = vec![0x91, 0xe0, 0xf0, 0, 0x12, 0x34, 2, 0, 0, 0, 0, 1];
        frame.extend_from_slice(&0x22f0u16.to_be_bytes());
        frame.extend_from_slice(&avtpdu);
        frame
    }

    #[test]
    fn the_formats_are_video_and_offer_esp_cams() {
        let formats = formats();
        assert_eq!(formats.len(), 20);
        assert!(formats.iter().all(|format| format.is_video()));
        assert_eq!(formats[0], StreamFormat(0x0302_0100_0000_0000));
        // esp-cam's 1920x1080 4:2:0, as its model lists it.
        assert!(formats.contains(&StreamFormat(0x0302_0080_0001_f087)));
        let unique: std::collections::HashSet<_> = formats.iter().collect();
        assert_eq!(unique.len(), formats.len());
    }

    #[test]
    fn frames_lock_count_gaps_and_unlock_when_they_stop() {
        let counts = Arc::new(Counts::default());
        let mut counting = Counting::new(STREAM, counts.clone());
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        counting.frame(at(0), &frame(STREAM, 7));
        counting.frame(at(1), &frame(STREAM, 8));
        // Another stream's frames, and a frame lost.
        counting.frame(at(2), &frame(STREAM + 1, 30));
        counting.frame(at(3), &frame(STREAM, 10));
        counting.tick(at(500));
        let stats = stats_of(&counts);
        assert_eq!((stats.frames_received, stats.sequence_mismatches), (3, 1));
        assert_eq!(
            (stats.media_locked, stats.media_unlocked, stats.locked),
            (1, 0, true)
        );

        // Quiet for a second: unlocked; then the stream comes back at
        // another sequence number, which is no gap.
        counting.tick(at(1003));
        assert!(!stats_of(&counts).locked);
        counting.frame(at(2000), &frame(STREAM, 99));
        let stats = stats_of(&counts);
        assert_eq!(
            (stats.media_locked, stats.media_unlocked, stats.locked),
            (2, 1, true)
        );
        assert_eq!(stats.sequence_mismatches, 1);
    }

    #[test]
    fn mjpeg_formats_say_their_size_and_h264_none() {
        let formats = formats();
        assert_eq!(
            mjpeg_size(formats[0]),
            None,
            "H.264 carries its size in its pictures"
        );
        assert_eq!(
            mjpeg_size(StreamFormat(0x0302_0080_0001_f087)),
            Some((1920, 1080))
        );
        assert_eq!(
            mjpeg_size(StreamFormat(0x0205_0220_0080_6000)),
            None,
            "audio"
        );
    }

    #[test]
    fn a_camera_locks_while_frames_grow() {
        let lock = Lock::default();
        let mut watch = LockWatch::default();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        watch.watch(at(0), 0, &lock);
        assert!(!lock.locked.load(Ordering::Relaxed), "no frames yet");
        watch.watch(at(100), 12, &lock);
        watch.watch(at(600), 12, &lock);
        assert!(lock.locked.load(Ordering::Relaxed));
        watch.watch(at(1100), 12, &lock);
        assert!(
            !lock.locked.load(Ordering::Relaxed),
            "a second with no frame"
        );
        watch.watch(at(1200), 20, &lock);
        assert_eq!(
            (
                lock.locked_times.load(Ordering::Relaxed),
                lock.unlocked_times.load(Ordering::Relaxed)
            ),
            (2, 1)
        );
    }

    #[test]
    fn an_output_offers_what_a_listener_here_reads() {
        let h264 = cvf::h264_format();
        let mjpeg = cvf::mjpeg_format(0, 1280, 720);
        let interlaced = StreamFormat(mjpeg.0 & !0x0000_0080_0000_0000);
        let sizeless = cvf::mjpeg_format(1, 0, 0);
        let audio = StreamFormat(0x0205_0220_0080_6000);
        assert!(readable(h264) && readable(mjpeg));
        assert!(!readable(interlaced) && !readable(sizeless) && !readable(audio));
        let (offered, refused) = output_formats(&[mjpeg, audio, h264, mjpeg, sizeless]);
        assert_eq!(offered, [mjpeg, h264], "in order, each once");
        assert_eq!(refused, [audio, sizeless]);
        let default = cvf::mjpeg_format(1, 1280, 720);
        assert_eq!(output_formats(&[]).0, [default], "MJPEG at 720p alone");
        assert_eq!(output_formats(&[audio]), (vec![default], vec![audio]));
    }

    #[test]
    fn an_input_takes_basic_videos_sizes_at_any_rate() {
        let formats = formats();
        assert!(formats.contains(&cvf::mjpeg_format(0, 320, 240)));
        assert!(formats.contains(&cvf::mjpeg_format(1, 320, 240)));
        assert!(formats.contains(&raw::format((320, 240))));
        let clusters = clusters(&formats, true);
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].format, VideoClusterFormat::MJPEG);
        assert_eq!(clusters[0].sizes.len(), SIZES.len(), "each size once");
        assert_eq!(clusters[0].current_rate, 30);
        assert_eq!(clusters[1].sizes, H264_SIZES);
        // Raw video shows whole as its last line is due, 1079/1080 of a picture after its first.
        assert_eq!(clusters[2].sizes, raw::INPUT_SIZES);
        assert_eq!(clusters[2].path_latency, 33_302_468);
        let output = clusters_for_output();
        assert_eq!(output[0].rates, [30]);
    }

    #[test]
    fn reservations_keep_to_basic_videos_limits() {
        let (hd, full_hd) = (Some((1280, 720)), Some((1920, 1080)));
        assert_eq!(
            most_interval_frames(1000, hd, 30),
            1,
            "720p at 30 fits 100 Mb/s"
        );
        assert_eq!(most_interval_frames(100, full_hd, 30), 1);
        assert_eq!(most_interval_frames(1000, full_hd, 30), 4);
        assert_eq!(most_interval_frames(1000, hd, 60), 4);
        assert_eq!(most_interval_frames(2500, full_hd, 30), 8);
        assert_eq!(
            most_interval_frames(10000, None, 30),
            8,
            "H.264 of no known size"
        );
        assert_eq!(most_interval_frames(0, full_hd, 30), u16::MAX);
    }

    fn clusters_for_output() -> Vec<VideoCluster> {
        clusters(&[cvf::mjpeg_format(1, 1280, 720)], false)
    }

    #[test]
    fn a_dump_is_named_after_its_input_and_the_time() {
        let at = UNIX_EPOCH + Duration::from_secs(1_796_199_300);
        assert_eq!(dump_base("Video", at), "Video-20261202T081500Z");
        assert_eq!(dump_base("Cam 1/2", at), "Cam_1_2-20261202T081500Z");
        assert_eq!(dump_base("", UNIX_EPOCH), "video-19700101T000000Z");
        // A leap day, and the end of a year.
        assert_eq!(civil_date(19_782), (2024, 2, 29));
        assert_eq!(civil_date(20_818), (2026, 12, 31));
    }

    fn coded(data: &[u8], key: bool, at: Option<Instant>) -> Coded {
        Coded {
            codec: Codec::H264,
            data: data.to_vec(),
            key,
            at,
        }
    }

    /// A container that keeps what it was given.
    #[derive(Default)]
    struct Recorder {
        pictures: Vec<(Vec<u8>, bool, i64)>,
        finished: usize,
    }

    impl Container for Recorder {
        fn picture(&mut self, data: &[u8], key: bool, at: i64) -> io::Result<bool> {
            self.pictures.push((data.to_vec(), key, at));
            Ok(true)
        }

        fn finish(&mut self) -> io::Result<()> {
            self.finished += 1;
            Ok(())
        }
    }

    #[test]
    fn a_dump_starts_at_a_key_picture_and_stops_at_its_limit() {
        let counts = Arc::new(PictureCounts::default());
        counts.frames.store(40, Ordering::Relaxed);
        let mut dumping = Dumping::new(
            Recorder::default(),
            Some(Vec::new()),
            Vec::new(),
            10,
            Tally::Coded(counts),
            Arc::default(),
        )
        .unwrap();
        let now = Instant::now();
        let arrival = UNIX_EPOCH + Duration::from_secs(2);
        let picture = |dumping: &mut Dumping<Recorder, Vec<u8>, Vec<u8>>, coded: Coded| {
            dumping.picture(&coded, now, arrival).unwrap()
        };
        // Before the first key picture: left out.
        assert!(!picture(&mut dumping, coded(b"xx", false, None)));
        let ahead = Some(now + Duration::from_micros(1500));
        assert!(!picture(&mut dumping, coded(b"KEY", true, ahead)));
        let late = now.checked_sub(Duration::from_millis(2));
        assert!(!picture(&mut dumping, coded(b"pp", false, late)));
        // Past 10 octets, each counted twice, in the clip and as it came:
        // full, said once, and the clip finished.
        assert!(picture(&mut dumping, coded(b"KEY2KEY2", true, None)));
        assert_eq!(dumping.clip.finished, 1);
        assert!(!picture(&mut dumping, coded(b"p", false, None)));
        dumping.finish().unwrap();
        // The clip has each picture at its presentation time from the
        // first's, the late one before it.
        assert_eq!(
            dumping.clip.pictures,
            [
                (b"KEY".to_vec(), true, 0),
                (b"pp".to_vec(), false, -3_500_000)
            ]
        );
        assert_eq!(dumping.raw.as_deref(), Some(&b"KEYpp"[..]));
        let written = &dumping.written;
        assert_eq!(written.pictures.load(Ordering::Relaxed), 2);
        assert_eq!(written.bytes.load(Ordering::Relaxed), 10);
        assert!(written.full.load(Ordering::Relaxed));
        let times = String::from_utf8(dumping.times.clone()).unwrap();
        let lines: Vec<&str> = times.lines().collect();
        assert_eq!(lines[0], TIMES_HEADER);
        assert_eq!(lines[1], "1,2000000000,1.500,3,1,40,0,0");
        assert!(lines[2].starts_with("2,2000000000,-2.000,2,0,"));
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn a_picture_without_its_time_shows_as_it_came() {
        let mut dumping = Dumping::new(
            Recorder::default(),
            None::<Vec<u8>>,
            Vec::new(),
            1000,
            Tally::Coded(Arc::default()),
            Arc::default(),
        )
        .unwrap();
        let start = Instant::now();
        let arrival = UNIX_EPOCH;
        for (n, ms) in [0u64, 40, 70].into_iter().enumerate() {
            let came = start + Duration::from_millis(ms);
            dumping
                .picture(&coded(b"jpeg", n == 0, None), came, arrival)
                .unwrap();
        }
        let times: Vec<i64> = dumping
            .clip
            .pictures
            .iter()
            .map(|picture| picture.2)
            .collect();
        assert_eq!(times, [0, 40_000_000, 70_000_000]);
        assert_eq!(
            dumping.written.bytes.load(Ordering::Relaxed),
            12,
            "no raw file"
        );
    }

    #[test]
    fn a_dumps_files_are_new_and_readable_by_anyone() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("avb-dump-test-{}", std::process::id()));
        let at = UNIX_EPOCH + Duration::from_secs(1_796_199_300);
        let new = folder.join("new");
        let files = dump_files(&new, "Video", Codec::Mjpeg, true, at).unwrap();
        assert_eq!(files.path, new.join("Video-20261202T081500Z.mkv"));
        assert!(files.raw.is_some());
        for extension in ["mkv", "csv", "mjpeg"] {
            let file = new.join(format!("Video-20261202T081500Z.{extension}"));
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o044, 0o044, "group and others read {extension}");
        }
        // The same second again: another name, as its times' would be
        // taken; H.264 in MP4, and no raw file unless asked.
        let again = dump_files(&new, "Video", Codec::H264, false, at).unwrap();
        assert_eq!(
            again.path.file_name().unwrap(),
            "Video-20261202T081500Z-2.mp4"
        );
        assert!(again.raw.is_none());
        assert!(
            !new.join("Video-20261202T081500Z.mp4").exists(),
            "taken back"
        );
        assert!(!new.join("Video-20261202T081500Z-2.h264").exists());
        let third = dump_files(&new, "Video", Codec::Mjpeg, false, at).unwrap();
        assert_eq!(
            third.path.file_name().unwrap(),
            "Video-20261202T081500Z-3.mkv"
        );
        assert!(new.join("Video-20261202T081500Z-3.csv").exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_sequence_wraps_without_a_gap() {
        let counts = Arc::new(Counts::default());
        let mut counting = Counting::new(STREAM, counts.clone());
        let now = Instant::now();
        counting.frame(now, &frame(STREAM, 255));
        counting.frame(now, &frame(STREAM, 0));
        assert_eq!(stats_of(&counts).sequence_mismatches, 0);
    }
}
