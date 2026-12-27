//! A video output sending a camera: its pictures captured, coded as the stream's format says, and sent within its reservation.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atdecc::MacAddress;
use atdecc::entity::{VideoCluster, VideoClusterFormat};
use atdecc::stream_format::StreamFormat;
use avb_net::stream::FrameSender;
use avb_pipewire::VirtualCamera;
use avb_stream::cvf::{self, Codec, Pdu, h264, jpeg};
use avb_stream::rvf::{self, Packer};
use avb_stream::uncertain;
use avb_stream::{MediaClock, Shaper};
use serde::{Deserialize, Serialize};

use crate::mjpeg::{self, Encoder, Planes};
use crate::raw;
use crate::v4l2::{self, Mode, Stream};

/// The MJPEG size every camera output offers first, which every call endpoint takes.
pub const MJPEG_SIZE: (u32, u32) = (1280, 720);
/// MJPEG's named sizes a camera output offers (Basic Video §2), 1080p where a mode covers it.
const MJPEG_SIZES: [(u32, u32); 2] = [MJPEG_SIZE, (1920, 1080)];
/// The named sizes H.264 is sent at, largest first (Basic Video §2).
const H264_SIZES: [(u32, u32); 2] = [(1920, 1080), (1280, 720)];
/// The most pictures a second sent.
const MOST_RATE: u32 = 30;
/// Whether H.264 carries RFC 6184's 90 kHz capture time as its `h264_timestamp` (BV-12); off until the released apps time pictures by the AVTP time alone (avb-stream 0.7.1), as older ones take `h264_timestamp` for it.
const H264_CAPTURE_TIME: bool = false;
/// A mode slower than this is used only where no other makes the format.
const SLOW: u32 = 25;
/// One class B interval, in which the reservation carries `interval_frames` frames.
const INTERVAL: Duration = Duration::from_micros(250);
/// The longest a read waits, so the thread sees it should stop.
const WAIT: Duration = Duration::from_millis(100);
/// How long between tries at a camera that wouldn't open.
const RETRY: Duration = Duration::from_secs(2);
/// The pictures waiting to be sent at most; another is dropped.
const QUEUE: usize = 2;
/// The quality coded pictures start at, and the least and most it goes to.
const QUALITY: u8 = 75;
const LEAST_QUALITY: u8 = 30;
const MOST_QUALITY: u8 = 85;
/// The octets of AVTP in a frame, the stream header among them.
const FRAME: usize = crate::video::OUTPUT_FRAME_SIZE as usize;
const HEADER: usize = 24;
const H264_HEADER: usize = 4;
/// How long a probe streams H.264 at most, looking for its sequence parameter set.
const PROBE_LONGEST: Duration = Duration::from_secs(2);
/// From a picture's capture to its being coded, before a run has measured it: past what USB cameras and coding take, as a picture left out costs more than a later one.
pub const CODING_GUESS: Duration = Duration::from_millis(40);

/// A camera as an output sends it: its modes, and the H.264 modes calls take, largest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Camera {
    pub modes: Vec<Mode>,
    pub h264: Vec<Mode>,
}

impl Camera {
    /// The camera at `device`, its H.264 modes those a probe found call ready.
    pub fn at(device: &Path) -> Camera {
        let described = v4l2::describe(device).ok();
        let card = described
            .as_ref()
            .map(|camera| camera.card.clone())
            .unwrap_or_default();
        let modes = described.map(|camera| camera.modes).unwrap_or_default();
        let probes = Probes::path()
            .map(|path| Probes::read(&path))
            .unwrap_or_default();
        Camera::of(modes, &probes, &identity(device, &card))
    }

    /// A camera of `modes`, its H.264 modes those `probes` found call ready.
    pub fn of(modes: Vec<Mode>, probes: &Probes, identity: &str) -> Camera {
        let h264 = h264_modes(&modes)
            .into_iter()
            .filter(|mode| {
                probes
                    .find(identity, *mode)
                    .is_some_and(|probed| call_ready(probed.said()))
            })
            .collect();
        Camera { modes, h264 }
    }
}

/// What says which camera it is across restarts, else its card and path.
pub fn identity(device: &Path, card: &str) -> String {
    v4l2::identity(device).unwrap_or_else(|| format!("{card}:{}", device.display()))
}

/// The formats an output sending `camera` offers: MJPEG in 4:2:0 at 720p, and at 1080p where a mode covers it, then H.264 where calls take the camera's own, then raw video at 240p (BV-44).
pub fn offers(camera: &Camera) -> Vec<StreamFormat> {
    let mut formats: Vec<StreamFormat> = MJPEG_SIZES
        .iter()
        .filter(|&&size| size == MJPEG_SIZE || covered(&camera.modes, size))
        .map(|&(width, height)| cvf::mjpeg_format(1, width, height))
        .collect();
    if !camera.h264.is_empty() {
        formats.push(cvf::h264_format());
    }
    formats.push(raw::format(raw::SIZE));
    formats
}

/// Whether a JPEG or raw mode is at least `size`, so a picture of it is made without enlarging.
fn covered(modes: &[Mode], (width, height): (u32, u32)) -> bool {
    modes.iter().any(|mode| {
        matches!(mode.pixel_format, v4l2::MJPEG | v4l2::JPEG | v4l2::YUYV)
            && mode.width >= width
            && mode.height >= height
    })
}

/// The camera's H.264 modes at the named sizes, largest first.
pub fn h264_modes(modes: &[Mode]) -> Vec<Mode> {
    H264_SIZES
        .iter()
        .filter_map(|&size| {
            modes
                .iter()
                .filter(|mode| mode.pixel_format == v4l2::H264)
                .filter(|mode| (mode.width, mode.height) == size)
                .max_by_key(|mode| mode.rate.min(MOST_RATE))
                .copied()
        })
        .collect()
}

/// The camera's largest H.264 mode at a named size.
pub fn h264_mode(modes: &[Mode]) -> Option<Mode> {
    h264_modes(modes).first().copied()
}

/// A mode asked for at no more than the most pictures a second sent.
fn capped(mode: Mode) -> Mode {
    Mode {
        rate: mode.rate.min(MOST_RATE),
        ..mode
    }
}

/// How long after its capture a coded picture's last frame goes at the latest: `lag` where that's later than `coding` and one picture's time at `rate`, so each picture is coded and sent in time (Basic Video BV-15, BV-40).
pub fn offset(lag: Duration, rate: u32, coding: Duration) -> Duration {
    lag.max(Duration::from_secs(1) / rate.clamp(1, MOST_RATE) + coding)
}

/// Each of `rates` once, highest first.
fn listed(rates: impl Iterator<Item = u32>) -> Vec<u32> {
    let mut rates: Vec<u32> = rates.collect();
    rates.sort_unstable_by(|left, right| right.cmp(left));
    rates.dedup();
    rates
}

/// Has the clusters `stated` say what `now` sends, size, rate and path latency, with the sizes and rates they list as they were: those are the entity model's, which stays the same under its ID (AVB Core §5.1), whatever is chosen or the camera unplugged.
pub fn restate(stated: &mut [VideoCluster], now: &[VideoCluster]) {
    for cluster in stated {
        let Some(now) = now.iter().find(|now| now.format == cluster.format) else {
            continue;
        };
        cluster.path_latency = now.path_latency;
        if cluster.sizes.contains(&now.current_size) {
            cluster.current_size = now.current_size;
        }
        if cluster.rates.contains(&now.current_rate) {
            cluster.current_rate = now.current_rate;
        }
    }
}

/// The VIDEO_CLUSTERs of an output sending `camera` in `current`, H.264 at `h264_size`: MJPEG's sizes offered and H.264's, with every rate their modes make, each at the rate its own mode makes, its [`offset`] after the transit time; and raw video's, which goes to the MAC [`raw::SEND_DELAY`] and `lag` after its capture.
pub fn clusters(
    camera: &Camera,
    offered: &[StreamFormat],
    current: StreamFormat,
    h264_size: Option<(u32, u32)>,
    lag: Duration,
    coding: Duration,
) -> Vec<VideoCluster> {
    let latency = |rate| u32::try_from(offset(lag, rate, coding).as_nanos()).unwrap_or(u32::MAX);
    let rate_of = |format: StreamFormat, size| {
        plan(format, camera, size).map_or(MOST_RATE, |plan| plan.mode().rate)
    };
    let pixels = |(width, height): (u32, u32)| (width as u16, height as u16);
    let mut clusters = Vec::new();
    let mjpeg: Vec<StreamFormat> = offered
        .iter()
        .copied()
        .filter(|format| crate::video::mjpeg_size(*format).is_some())
        .collect();
    if let Some(&first) = mjpeg.first() {
        let sent = if mjpeg.contains(&current) {
            current
        } else {
            first
        };
        let sizes: Vec<(u16, u16)> = mjpeg
            .iter()
            .filter_map(|format| crate::video::mjpeg_size(*format).map(pixels))
            .collect();
        let rates = listed(mjpeg.iter().map(|&format| rate_of(format, None)));
        let rate = rate_of(sent, None);
        let size = sizes[0];
        clusters.push(
            VideoCluster::new(VideoClusterFormat::MJPEG, sizes, rates, latency(rate))
                .at(size, rate),
        );
    }
    if offered.contains(&cvf::h264_format()) && !camera.h264.is_empty() {
        let sizes: Vec<(u32, u32)> = camera
            .h264
            .iter()
            .map(|mode| (mode.width, mode.height))
            .collect();
        let size = h264_size
            .filter(|size| sizes.contains(size))
            .unwrap_or(sizes[0]);
        let rates = listed(
            sizes
                .iter()
                .map(|&size| rate_of(cvf::h264_format(), Some(size))),
        );
        let rate = rate_of(cvf::h264_format(), Some(size));
        clusters.push(
            VideoCluster::new(
                VideoClusterFormat::H264,
                sizes.into_iter().map(pixels).collect(),
                rates,
                latency(rate),
            )
            .at(pixels(size), rate),
        );
    }
    if offered.contains(&raw::format(raw::SIZE)) {
        let sending = u32::try_from((lag + raw::SEND_DELAY).as_nanos()).unwrap_or(u32::MAX);
        clusters.push(VideoCluster::new(
            VideoClusterFormat::RVF,
            vec![raw::SIZE],
            vec![u32::from(raw::RATE)],
            sending,
        ));
    }
    clusters
}

/// How a format's pictures are made from a camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// The camera's H.264 as it comes.
    H264(Mode),
    /// The camera's JPEGs as they come, each coded again where it doesn't pass.
    Jpeg(Mode),
    /// Each of the camera's JPEGs decoded, fitted and coded.
    Decode(Mode),
    /// Each raw picture fitted and coded.
    Raw(Mode),
}

impl Plan {
    pub fn mode(&self) -> Mode {
        match *self {
            Plan::H264(mode) | Plan::Jpeg(mode) | Plan::Decode(mode) | Plan::Raw(mode) => mode,
        }
    }

    /// The same, its mode asked for at no more than 30 pictures a second.
    fn capped(self) -> Plan {
        match self {
            Plan::H264(mode) => Plan::H264(capped(mode)),
            Plan::Jpeg(mode) => Plan::Jpeg(capped(mode)),
            Plan::Decode(mode) => Plan::Decode(capped(mode)),
            Plan::Raw(mode) => Plan::Raw(capped(mode)),
        }
    }
}

/// How to make `format`'s pictures from `camera`, H.264 at `h264_size` or its largest, where it can; at 30 pictures a second at most.
pub fn plan(format: StreamFormat, camera: &Camera, h264_size: Option<(u32, u32)>) -> Option<Plan> {
    planned(format, camera, h264_size).map(Plan::capped)
}

fn planned(format: StreamFormat, camera: &Camera, h264_size: Option<(u32, u32)>) -> Option<Plan> {
    let video = cvf::video_format(format);
    if video.is_some_and(|video| video.codec == Codec::H264) {
        return camera
            .h264
            .iter()
            .find(|mode| h264_size.is_none_or(|size| (mode.width, mode.height) == size))
            .copied()
            .map(Plan::H264);
    }
    let modes = &camera.modes;
    // Raw video's pictures are made as MJPEG's at its size would be, then converted.
    let (width, height) = video
        .and_then(|video| video.size)
        .or_else(|| raw::size(format))?;
    let jpeg = |mode: &&Mode| matches!(mode.pixel_format, v4l2::MJPEG | v4l2::JPEG);
    let raw = |mode: &&Mode| mode.pixel_format == v4l2::YUYV;
    let covers = |mode: &&Mode| mode.width >= width && mode.height >= height;
    let smallest = |found: Vec<&Mode>| {
        found
            .into_iter()
            .min_by_key(|mode| mode.width * mode.height)
            .copied()
    };
    let largest = |found: Vec<&Mode>| {
        found
            .into_iter()
            .max_by_key(|mode| mode.width * mode.height)
            .copied()
    };
    for fast in [true, false] {
        let quick = |mode: &&Mode| !fast || mode.rate >= SLOW;
        let exact = modes
            .iter()
            .filter(jpeg)
            .filter(quick)
            .filter(|mode| (mode.width, mode.height) == (width, height))
            .max_by_key(|mode| mode.rate);
        if let Some(mode) = exact {
            return Some(Plan::Jpeg(*mode));
        }
        let found = smallest(
            modes
                .iter()
                .filter(raw)
                .filter(quick)
                .filter(covers)
                .collect(),
        )
        .map(Plan::Raw)
        .or_else(|| {
            smallest(
                modes
                    .iter()
                    .filter(jpeg)
                    .filter(quick)
                    .filter(covers)
                    .collect(),
            )
            .map(Plan::Decode)
        })
        .or_else(|| largest(modes.iter().filter(raw).filter(quick).collect()).map(Plan::Raw))
        .or_else(|| largest(modes.iter().filter(jpeg).filter(quick).collect()).map(Plan::Decode));
        if found.is_some() {
            return found;
        }
    }
    None
}

/// The parameter sets that go ahead of H.264's key pictures, and whether one has come since a start or a loss.
#[derive(Debug, Default)]
struct Parameters {
    sequence: Option<Vec<u8>>,
    picture: Option<Vec<u8>>,
    keyed: bool,
}

impl Parameters {
    /// The access unit to send for one the camera gave, the parameter sets ahead of a key picture; none before the first.
    fn unit(&mut self, unit: &[u8]) -> Option<Vec<u8>> {
        let (mut has_sequence, mut has_picture, mut key) = (false, false, false);
        for nal in h264::nal_units(unit) {
            match nal[0] & 0x1f {
                7 => {
                    self.sequence = Some(nal.to_vec());
                    has_sequence = true;
                }
                8 => {
                    self.picture = Some(nal.to_vec());
                    has_picture = true;
                }
                5 => key = true,
                _ => {}
            }
        }
        if key {
            self.keyed = true;
        }
        if !self.keyed {
            return None;
        }
        if !key || (has_sequence && has_picture) {
            return Some(unit.to_vec());
        }
        let (Some(sequence), Some(picture)) = (&self.sequence, &self.picture) else {
            self.keyed = false;
            return None;
        };
        let mut out = Vec::with_capacity(unit.len() + sequence.len() + picture.len() + 8);
        for nal in [sequence, picture] {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out.extend_from_slice(unit);
        Some(out)
    }
}

/// The profile, constraint flags and level an H.264 sequence parameter set says.
pub fn profile(nal: &[u8]) -> Option<[u8; 3]> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    Some([*nal.get(1)?, *nal.get(2)?, *nal.get(3)?])
}

/// A profile and level as people say them, such as "Constrained Baseline 4.0".
pub fn profile_name([profile, flags, level]: [u8; 3]) -> String {
    let name = if constrained_baseline([profile, flags, level]) {
        "Constrained Baseline".to_owned()
    } else {
        match profile {
            66 => "Baseline".to_owned(),
            77 => "Main".to_owned(),
            88 => "Extended".to_owned(),
            100 => "High".to_owned(),
            110 => "High 10".to_owned(),
            122 => "High 4:2:2".to_owned(),
            244 => "High 4:4:4".to_owned(),
            other => format!("profile {other}"),
        }
    };
    if level == 11 && flags & 0x10 != 0 && matches!(profile, 66 | 77 | 88) {
        return format!("{name} 1b");
    }
    format!("{name} {}.{}", level / 10, level % 10)
}

fn constrained_baseline([profile, flags, _]: [u8; 3]) -> bool {
    (profile == 66 && flags & 0x40 != 0)
        || (profile == 77 && flags & 0x80 != 0)
        || (profile == 88 && flags & 0xc0 == 0xc0)
}

/// Whether calls take it: Constrained Baseline at level 4.0 or lower.
pub fn call_ready(said: [u8; 3]) -> bool {
    constrained_baseline(said) && said[2] <= 40
}

/// Streams the camera's H.264 `mode` until its sequence parameter set says its profile and level.
pub fn probe(device: &Path, mode: Mode) -> io::Result<Option<[u8; 3]>> {
    let mut stream = Stream::open(device, mode)?;
    let until = Instant::now() + PROBE_LONGEST;
    while Instant::now() < until {
        let found = stream.next(WAIT, |frame| {
            h264::nal_units(frame.data).into_iter().find_map(profile)
        })?;
        if let Some(Some(said)) = found {
            return Ok(Some(said));
        }
    }
    Ok(None)
}

/// Where and how a camera output's stream goes, as it's advertised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub interface: String,
    pub source: MacAddress,
    pub destination: MacAddress,
    pub stream_id: u64,
    pub vlan: u16,
    pub pcp: u8,
    pub interval_frames: u8,
    pub transit_ns: u32,
    pub format: StreamFormat,
    /// H.264's picture size, as its VIDEO_CLUSTER says.
    pub h264_size: Option<(u32, u32)>,
    /// How much later than captured and carried its pictures go at the least, `video_lag_ns`: a change starts the stream again.
    pub lag: Duration,
}

impl Target {
    /// The frames the reservation carries in a picture's time at `rate` pictures a second.
    fn frames_per_picture(&self, rate: u32) -> usize {
        let picture = Duration::from_secs(1) / rate.clamp(1, MOST_RATE);
        (picture.as_micros() / INTERVAL.as_micros()) as usize
            * usize::from(self.interval_frames.max(1))
    }

    /// The time between frames that keeps within the reservation.
    fn spacing(&self) -> Duration {
        INTERVAL / u32::from(self.interval_frames.max(1))
    }
}

const OFF: u8 = 0;
const OPENING: u8 = 1;
const SENDING: u8 = 2;

/// What a capture says of itself as it runs, for the status.
#[derive(Debug, Default)]
pub struct Shared {
    state: AtomicU8,
    pictures: AtomicU64,
    dropped: AtomicU64,
    encoded: AtomicBool,
    /// The capture-to-coded time the running stream allows, from the last run's measure; and the most this run has taken.
    coding_ns: AtomicU64,
    measured_ns: AtomicU64,
    mode: Mutex<String>,
    error: Mutex<Option<String>>,
    profile: Mutex<Option<[u8; 3]>>,
}

impl Shared {
    /// The capture-to-coded time its stream allows, which [`offset`] adds to a picture's time; a guess before any run measures it.
    pub fn coding(&self) -> Duration {
        match self.coding_ns.load(Ordering::Relaxed) {
            0 => CODING_GUESS,
            nanos => Duration::from_nanos(nanos),
        }
    }

    /// A stream starting allows the most the last run measured, keeping it for the stream.
    fn start_run(&self) -> Duration {
        let measured = self.measured_ns.swap(0, Ordering::Relaxed);
        if measured > 0 {
            self.coding_ns.store(measured, Ordering::Relaxed);
        }
        self.coding()
    }

    pub fn state(&self) -> &'static str {
        match self.state.load(Ordering::Relaxed) {
            OPENING => "idle",
            SENDING => "sending",
            _ => "off",
        }
    }

    pub fn pictures(&self) -> u64 {
        self.pictures.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn encoded(&self) -> bool {
        self.encoded.load(Ordering::Relaxed)
    }

    pub fn mode(&self) -> String {
        self.mode
            .lock()
            .map(|mode| mode.clone())
            .unwrap_or_default()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|error| error.clone())
    }

    /// The H.264 profile its camera's stream said, once it has sent H.264.
    pub fn profile(&self) -> Option<[u8; 3]> {
        self.profile.lock().ok().and_then(|profile| *profile)
    }

    pub fn set_error(&self, error: Option<String>) {
        if let Ok(mut held) = self.error.lock() {
            *held = error;
        }
    }

    fn set_mode(&self, mode: String) {
        if let Ok(mut held) = self.mode.lock() {
            *held = mode;
        }
    }
}

/// A picture ready to go: its payloads, when it's due, and whether it's a key picture.
struct Picture {
    payloads: Vec<Vec<u8>>,
    due: u32,
    /// When its last frame goes at the latest on the monotonic clock, its presentation time less the transit time (BV-40); and RFC 6184's timestamp of its capture.
    deadline: Duration,
    h264_timestamp: u32,
    key: bool,
    codec: Codec,
    /// Raw video's lines, and when its first frame goes on the monotonic clock: it has no payloads.
    raw: Option<(Vec<u8>, Duration)>,
}

/// A camera output sending, its threads stopping as it's dropped.
pub struct Capture {
    pub target: Target,
    pub device: PathBuf,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl Capture {
    /// Starts sending the camera at `device` as `target` says, counting in `shared`, each MJPEG picture also shown on `self_view`.
    pub fn start(
        device: PathBuf,
        target: Target,
        clock: Arc<MediaClock>,
        shared: Arc<Shared>,
        self_view: Option<VirtualCamera>,
    ) -> io::Result<Capture> {
        let sender = FrameSender::open(&target.interface)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (queue, pictures) = mpsc::sync_channel(QUEUE);
        shared.state.store(OPENING, Ordering::Relaxed);
        let sending = {
            let (target, stop, shared) = (target.clone(), stop.clone(), shared.clone());
            std::thread::Builder::new()
                .name("camera-send".into())
                .spawn(move || send(&sender, &target, &pictures, &stop, &shared))?
        };
        let capturing = {
            let (device, target, stop, shared) =
                (device.clone(), target.clone(), stop.clone(), shared.clone());
            std::thread::Builder::new()
                .name("camera".into())
                .spawn(move || {
                    capture(
                        &device,
                        &target,
                        &clock,
                        &queue,
                        &stop,
                        &shared,
                        self_view.as_ref(),
                    )
                })
        };
        let capturing = match capturing {
            Ok(thread) => thread,
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                let _ = sending.join();
                return Err(error);
            }
        };
        Ok(Capture {
            target,
            device,
            stop,
            threads: vec![capturing, sending],
            shared,
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.shared.state.store(OFF, Ordering::Relaxed);
        self.shared.set_mode(String::new());
        self.shared.set_error(None);
    }
}

/// Waits `wait` in short steps; false where told to stop meanwhile.
fn pause(wait: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(WAIT.min(until.saturating_duration_since(Instant::now())));
    }
    !stop.load(Ordering::Relaxed)
}

/// Opens the camera and makes pictures of the target's format until told to stop, opening it again where it fails.
fn capture(
    device: &Path,
    target: &Target,
    clock: &MediaClock,
    queue: &SyncSender<Picture>,
    stop: &AtomicBool,
    shared: &Shared,
    self_view: Option<&VirtualCamera>,
) {
    while !stop.load(Ordering::Relaxed) {
        shared.state.store(OPENING, Ordering::Relaxed);
        let camera = Camera::at(device);
        let opened = plan(target.format, &camera, target.h264_size)
            .ok_or_else(|| io::Error::other("it has no mode that makes the stream's format"))
            .and_then(|plan| Ok((plan, Stream::open(device, plan.mode())?)));
        let (plan, mut stream) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                shared.set_error(Some(format!("{}: {error}", device.display())));
                if !pause(RETRY, stop) {
                    break;
                }
                continue;
            }
        };
        shared.set_error(None);
        shared.set_mode(plan.mode().to_string());
        let allowed = shared.start_run();
        let mut coding = Coding::new(plan, target, stream.bytes_per_line as usize, allowed);
        shared.encoded.store(
            coding.raw || !matches!(plan, Plan::H264(_) | Plan::Jpeg(_)),
            Ordering::Relaxed,
        );
        while !stop.load(Ordering::Relaxed) {
            let taken = stream.next(WAIT, |frame| {
                if frame.damaged {
                    return None;
                }
                let captured = frame.captured.unwrap_or_else(avb_net::clock::monotonic_now);
                coding.picture(frame.data, captured, clock, shared)
            });
            let picture = match taken {
                Ok(Some(Some(picture))) => picture,
                Ok(_) => continue,
                Err(error) => {
                    shared.set_error(Some(format!("{}: {error}", device.display())));
                    break;
                }
            };
            shared.state.store(SENDING, Ordering::Relaxed);
            show_here(self_view, &picture);
            match queue.try_send(picture) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    shared.dropped.fetch_add(1, Ordering::Relaxed);
                    coding.lost();
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
        drop(stream);
        if !stop.load(Ordering::Relaxed) && !pause(RETRY, stop) {
            break;
        }
    }
}

/// Shows an MJPEG picture on the camera showing this computer what it sends, while an app shows that camera.
fn show_here(self_view: Option<&VirtualCamera>, picture: &Picture) {
    let Some(camera) = self_view.filter(|camera| camera.in_use()) else {
        return;
    };
    if picture.codec != Codec::Mjpeg {
        return;
    }
    if let Some(jpeg) = reassembled(&picture.payloads) {
        camera.show(jpeg);
    }
}

/// A picture's JPEG as a listener puts it back together from its frames' payloads.
fn reassembled(payloads: &[Vec<u8>]) -> Option<Vec<u8>> {
    let last = payloads.len().checked_sub(1)?;
    let mut depacketizer = jpeg::Depacketizer::new();
    payloads
        .iter()
        .enumerate()
        .find_map(|(at, payload)| depacketizer.push(at as u8, payload, at == last))
}

/// Turns the camera's pictures into the target's, each within what the reservation carries.
struct Coding {
    plan: Plan,
    size: (usize, usize),
    stride: usize,
    room: usize,
    budget: usize,
    transit: Duration,
    lag: Duration,
    offset: Duration,
    parameters: Parameters,
    encoder: Encoder,
    passes: Option<bool>,
    coded: Vec<u8>,
    /// The least time between pictures sent, and when the last one sent was captured.
    gap: Duration,
    last: Option<Duration>,
    /// The target's raw video: pictures go out as lines, not coded.
    raw: bool,
}

impl Coding {
    fn new(plan: Plan, target: &Target, stride: usize, coding: Duration) -> Self {
        let size = cvf::video_format(target.format)
            .and_then(|video| video.size)
            .or_else(|| raw::size(target.format))
            .map_or((0, 0), |(width, height)| (width as usize, height as usize));
        let header = if matches!(plan, Plan::H264(_)) {
            HEADER + H264_HEADER
        } else {
            HEADER
        };
        Coding {
            plan,
            size,
            stride,
            room: FRAME - header,
            budget: target.frames_per_picture(plan.mode().rate),
            transit: Duration::from_nanos(u64::from(target.transit_ns)),
            lag: target.lag,
            offset: offset(target.lag, plan.mode().rate, coding),
            parameters: Parameters::default(),
            encoder: Encoder::new(QUALITY),
            passes: None,
            coded: Vec::new(),
            gap: picture_gap(plan.mode().rate),
            last: None,
            raw: rvf::raw_format(target.format).is_some(),
        }
    }

    /// A picture was lost on its way: H.264 waits for its next key picture.
    fn lost(&mut self) {
        self.parameters.keyed = false;
    }

    fn picture(
        &mut self,
        data: &[u8],
        captured: Duration,
        clock: &MediaClock,
        shared: &Shared,
    ) -> Option<Picture> {
        // MJPEG from a camera faster than its mode's rate skips pictures, keeping to its cluster's rate; H.264 can't.
        let mjpeg = !matches!(self.plan, Plan::H264(_));
        if mjpeg && self.last.is_some_and(|last| captured < last + self.gap) {
            return None;
        }
        self.last = Some(captured);
        if self.raw {
            let planes = match self.plan {
                Plan::H264(_) => return None,
                Plan::Jpeg(_) | Plan::Decode(_) => mjpeg::decode(data)?,
                Plan::Raw(mode) => {
                    let stride = self.stride.max(mode.width as usize * 2);
                    mjpeg::from_yuyv(data, mode.width as usize, mode.height as usize, stride)?
                }
            };
            let lines = raw::uyvy(&planes.fit(self.size.0, self.size.1));
            return Some(Picture {
                payloads: Vec::new(),
                due: 0,
                deadline: Duration::ZERO,
                h264_timestamp: 0,
                key: true,
                codec: Codec::Mjpeg,
                raw: Some((lines, captured + raw::SEND_DELAY + self.lag)),
            });
        }
        let due = captured.as_nanos() as i64
            + clock.offset()
            + (self.transit + self.offset).as_nanos() as i64;
        let mut key = true;
        let (codec, payloads) = match self.plan {
            Plan::H264(_) => {
                let unit = self.parameters.unit(data)?;
                let units = h264::nal_units(&unit);
                if let Some(said) = units.iter().copied().find_map(profile)
                    && let Ok(mut held) = shared.profile.lock()
                {
                    *held = Some(said);
                }
                key = units.iter().any(|nal| nal[0] & 0x1f == 5);
                (Codec::H264, h264::packetize(&unit, self.room))
            }
            Plan::Jpeg(mode) => {
                let passes = *self
                    .passes
                    .get_or_insert_with(|| mjpeg::passes(data, mode.width, mode.height));
                shared.encoded.store(!passes, Ordering::Relaxed);
                if passes {
                    (Codec::Mjpeg, jpeg::packetize(data, self.room)?)
                } else {
                    let planes = mjpeg::decode(data)?;
                    (Codec::Mjpeg, self.code(&planes)?)
                }
            }
            Plan::Decode(_) => {
                let planes = mjpeg::decode(data)?;
                (Codec::Mjpeg, self.code(&planes)?)
            }
            Plan::Raw(mode) => {
                let stride = self.stride.max(mode.width as usize * 2);
                let planes =
                    mjpeg::from_yuyv(data, mode.width as usize, mode.height as usize, stride)?;
                (Codec::Mjpeg, self.code(&planes)?)
            }
        };
        if payloads.len() > self.budget {
            shared.dropped.fetch_add(1, Ordering::Relaxed);
            self.lost();
            return None;
        }
        let coded = avb_net::clock::monotonic_now().saturating_sub(captured);
        let coded = u64::try_from(coded.as_nanos()).unwrap_or(u64::MAX);
        shared.measured_ns.fetch_max(coded, Ordering::Relaxed);
        Some(Picture {
            payloads,
            due: due as u32,
            deadline: captured + self.offset,
            h264_timestamp: cvf::h264_timestamp(u64::try_from(captured.as_nanos()).unwrap_or(0)),
            key,
            codec,
            raw: None,
        })
    }

    /// Fits and codes a picture, its quality going down where it takes too many frames and slowly up where it has room.
    fn code(&mut self, planes: &Planes) -> Option<Vec<Vec<u8>>> {
        let fitted = planes.fit(self.size.0, self.size.1);
        loop {
            self.encoder.encode(&fitted, &mut self.coded);
            let payloads = jpeg::packetize(&self.coded, self.room)?;
            let quality = self.encoder.quality();
            if payloads.len() * 10 > self.budget * 8 && quality > LEAST_QUALITY {
                self.encoder
                    .set_quality(quality.saturating_sub(10).max(LEAST_QUALITY));
                if payloads.len() > self.budget {
                    continue;
                }
            } else if payloads.len() * 2 < self.budget && quality < MOST_QUALITY {
                self.encoder.set_quality(quality + 1);
            }
            return Some(payloads);
        }
    }
}

/// The least time between pictures at `rate` a second: three quarters of a picture's time, for the camera's jitter.
fn picture_gap(rate: u32) -> Duration {
    Duration::from_micros(750_000 / u64::from(rate.clamp(1, MOST_RATE)))
}

/// Sends each picture's frames as they come, spaced to keep within the reservation.
fn send(
    sender: &FrameSender,
    target: &Target,
    pictures: &Receiver<Picture>,
    stop: &AtomicBool,
    shared: &Shared,
) {
    avb_stream::realtime::raise();
    let tag = (u16::from(target.pcp) << 13) | target.vlan;
    let mut frame = Vec::with_capacity(18 + FRAME);
    let mut avtpdu = Vec::with_capacity(FRAME);
    let mut sequence = 0u8;
    // After an H.264 picture is left out, those that follow wait for a key picture.
    let mut keyless = false;
    let mut packer = rvf::raw_format(target.format)
        .and_then(|format| Packer::new(target.stream_id, format, target.transit_ns));
    let largest = packer.as_ref().map_or(FRAME as u16, Packer::max_frame_size);
    let mut shaper = Shaper::new(INTERVAL, u16::from(target.interval_frames), largest);
    let spacing = target.spacing();
    let clock = MediaClock::gptpd(&target.interface);
    let mut raw_next = Duration::ZERO;
    while !stop.load(Ordering::Relaxed) {
        let picture = match pictures.recv_timeout(WAIT) {
            Ok(picture) => picture,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if let Some((lines, first)) = &picture.raw {
            let Some(packer) = packer.as_mut() else {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let sending = RawSending {
                sender,
                target,
                tag,
                stop,
            };
            match sending.picture(packer, lines, *first, raw_next, &clock, &mut shaper) {
                Some(end) => {
                    raw_next = end + spacing;
                    shared.pictures.fetch_add(1, Ordering::Relaxed);
                }
                None => {
                    shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            continue;
        }
        let last = picture.payloads.len().saturating_sub(1);
        let mut goes = shaper.ready(avb_net::clock::monotonic_now());
        // A picture whose last frame would go after its deadline is left out whole (BV-40).
        if (keyless && !picture.key) || goes + spacing * last as u32 > picture.deadline {
            keyless = picture.codec == Codec::H264;
            shared.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        keyless = false;
        let h264_timestamp =
            (H264_CAPTURE_TIME && picture.codec == Codec::H264).then_some(picture.h264_timestamp);
        for (at, payload) in picture.payloads.iter().enumerate() {
            cvf::build(
                &mut avtpdu,
                &Pdu {
                    stream_id: target.stream_id,
                    sequence,
                    timestamp: cvf::carries_time(picture.codec, payload, at == last)
                        .then_some(picture.due),
                    h264_timestamp,
                    codec: picture.codec,
                    marker: at == last,
                    payload,
                },
            );
            frame.clear();
            frame.extend_from_slice(&target.destination.0);
            frame.extend_from_slice(&target.source.0);
            frame.extend_from_slice(&0x8100u16.to_be_bytes());
            frame.extend_from_slice(&tag.to_be_bytes());
            frame.extend_from_slice(&0x22f0u16.to_be_bytes());
            frame.extend_from_slice(&avtpdu);
            uncertain::mark(&mut frame[18..], clock.uncertain());
            std::thread::sleep(goes.saturating_sub(avb_net::clock::monotonic_now()));
            shaper.sent(goes, avb_net::clock::monotonic_now());
            goes = shaper.ready(goes);
            if sender.send(&frame).is_err() {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            sequence = sequence.wrapping_add(1);
        }
        shared.pictures.fetch_add(1, Ordering::Relaxed);
    }
}

/// What sends a camera output's raw pictures.
struct RawSending<'a> {
    sender: &'a FrameSender,
    target: &'a Target,
    tag: u16,
    stop: &'a AtomicBool,
}

impl RawSending<'_> {
    /// Sends a picture's `lines` frame by frame at the times `packer` gives, the first at `first` on the monotonic clock, put back past `after` by up to [`raw::LEEWAY`], its frames going later where `shaper` holds them; the time its last frame was due to go, or none where it was left out: put back further, too far behind, or of another size.
    fn picture(
        &self,
        packer: &mut Packer,
        lines: &[u8],
        first: Duration,
        after: Duration,
        clock: &MediaClock,
        shaper: &mut Shaper,
    ) -> Option<Duration> {
        let start = first.max(after);
        // Behind its own times by this much, its lines still come in time.
        let goes = shaper.ready(start).max(avb_net::clock::monotonic_now());
        let room = raw::LEEWAY.min(Duration::from_nanos(u64::from(self.target.transit_ns) / 2));
        if start > first + raw::LEEWAY || goes > start + room {
            return None;
        }
        let offset = clock.locked().then(|| clock.offset());
        let mut frame = Vec::with_capacity(18 + usize::from(packer.max_frame_size()));
        let mut last = start;
        let start_ns = i64::try_from(start.as_nanos()).unwrap_or(i64::MAX);
        let fitted = packer.picture(lines, start_ns, offset, |send_at, avtpdu| {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            frame.clear();
            frame.extend_from_slice(&self.target.destination.0);
            frame.extend_from_slice(&self.target.source.0);
            frame.extend_from_slice(&0x8100u16.to_be_bytes());
            frame.extend_from_slice(&self.tag.to_be_bytes());
            frame.extend_from_slice(&0x22f0u16.to_be_bytes());
            frame.extend_from_slice(avtpdu);
            uncertain::mark(&mut frame[18..], clock.uncertain());
            last = Duration::from_nanos(u64::try_from(send_at).unwrap_or(0));
            let goes = shaper.ready(last);
            std::thread::sleep(goes.saturating_sub(avb_net::clock::monotonic_now()));
            shaper.sent(goes, avb_net::clock::monotonic_now());
            let _ = self.sender.send(&frame);
        });
        fitted.then_some(last)
    }
}

/// The formats a video output sending `camera` offers: only those `listed`, where it lists any it can make.
pub fn output_offers(camera: &Camera, listed: &[String]) -> Vec<StreamFormat> {
    let offered = offers(camera);
    let listed: Vec<StreamFormat> = listed
        .iter()
        .filter_map(|text| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok())
        .map(StreamFormat)
        .collect();
    let kept: Vec<StreamFormat> = offered
        .iter()
        .copied()
        .filter(|format| listed.contains(format))
        .collect();
    if kept.is_empty() { offered } else { kept }
}

/// The camera plaa sent, from its settings' `camera` by its by-id name, or else the only camera here.
fn plaa_camera() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    let named = std::fs::read_to_string(config.join("plaa.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| table.get("camera")?.as_str().map(PathBuf::from));
    if let Some(named) = named {
        if named.starts_with(v4l2::BY_ID) && named.exists() {
            return Some(named);
        }
        if let Some(found) = v4l2::resolve(&named) {
            return Some(found);
        }
    }
    let cameras = v4l2::by_id();
    match cameras.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// Has each entity whose video output an app offered to send, as plaa's Send a camera did, send that camera, muted: which, by instance.
pub fn migrate(config: &mut crate::config::Config) -> Vec<(u8, String)> {
    let mut migrated = Vec::new();
    let mut camera = None;
    for (place, entry) in config.endpoints.iter_mut().enumerate() {
        if !entry.has_video_offer() {
            continue;
        }
        let Some(device) = camera.get_or_insert_with(plaa_camera).clone() else {
            continue;
        };
        let device = device.display().to_string();
        entry.set_video_capture(Some(&device));
        migrated.push((entry.instance_at(place), device));
    }
    migrated
}

/// The same migration in the file as it stands.
pub fn migrate_named(config: &mut crate::config::Config, migrated: &[(u8, String)]) {
    for (instance, device) in migrated {
        if let Some(entry) = config.entity_mut(*instance)
            && entry.has_video_offer()
        {
            entry.set_video_capture(Some(device));
        }
    }
}

/// What probing a camera's H.264 found, keyed by the camera and the mode probed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probed {
    pub camera: String,
    pub mode: String,
    pub profile_idc: u8,
    pub constraints: u8,
    pub level_idc: u8,
}

impl Probed {
    pub fn said(&self) -> [u8; 3] {
        [self.profile_idc, self.constraints, self.level_idc]
    }
}

/// The probes kept across restarts, in one file every daemon of the user shares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probes {
    #[serde(default)]
    pub probed: Vec<Probed>,
}

impl Probes {
    /// The file, in the user's state folder.
    pub fn path() -> Option<PathBuf> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })?;
        Some(state.join("avb-endpointd/cameras.toml"))
    }

    pub fn read(path: &Path) -> Probes {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn find(&self, camera: &str, mode: Mode) -> Option<&Probed> {
        let mode = mode.to_string();
        self.probed
            .iter()
            .find(|probed| probed.camera == camera && probed.mode == mode)
    }

    /// Adds a probe to the file under its lock, written whole and renamed into place.
    #[allow(unsafe_code)]
    pub fn add(path: &Path, probed: Probed) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let folder = path.parent().ok_or_else(|| io::Error::other("no folder"))?;
        std::fs::create_dir_all(folder)?;
        let lock = std::fs::File::create(folder.join("cameras.lock"))?;
        // SAFETY: flock on a descriptor open for the call; the lock goes as the file closes.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut probes = Probes::read(path);
        probes.probed.retain(|held| {
            (held.camera.as_str(), held.mode.as_str()) != (&probed.camera, &probed.mode)
        });
        probes.probed.push(probed);
        let text = toml::to_string(&probes).map_err(io::Error::other)?;
        let temporary = folder.join(format!(".cameras.toml.{}", std::process::id()));
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(pixel_format: u32, width: u32, height: u32, rate: u32) -> Mode {
        Mode {
            pixel_format,
            width,
            height,
            rate,
        }
    }

    /// A camera whose every H.264 mode calls take.
    fn ready(modes: Vec<Mode>) -> Camera {
        Camera {
            h264: h264_modes(&modes),
            modes,
        }
    }

    /// The desk's Anker PowerConf C200, as V4L2 lists it.
    fn c200() -> Vec<Mode> {
        let mut modes = Vec::new();
        for coding in [v4l2::MJPEG, v4l2::H264] {
            for (width, height) in [
                (2560, 1440),
                (1920, 1080),
                (1280, 720),
                (640, 480),
                (640, 360),
                (320, 240),
            ] {
                modes.push(mode(coding, width, height, 30));
            }
        }
        for (width, height) in [(640, 480), (640, 360), (320, 240)] {
            modes.push(mode(v4l2::YUYV, width, height, 30));
        }
        modes
    }

    #[test]
    fn a_camera_offers_720p_mjpeg_then_1080p_then_h264_then_raw_240p() {
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        let full_hd = cvf::mjpeg_format(1, 1920, 1080);
        let raw = raw::format(raw::SIZE);
        assert_eq!(
            offers(&ready(c200())),
            [mjpeg, full_hd, cvf::h264_format(), raw]
        );
        let raw_only = ready(vec![mode(v4l2::YUYV, 640, 480, 30)]);
        assert_eq!(offers(&raw_only), [mjpeg, raw], "720p, enlarged");
        assert_eq!(offers(&Camera::default()), [mjpeg, raw]);
    }

    /// Raw video at 240p is made as MJPEG would be, from the smallest mode that covers it, then sent as lines.
    #[test]
    fn raw_240p_is_made_from_the_smallest_mode_that_covers_it() {
        let raw = raw::format(raw::SIZE);
        assert_eq!(
            plan(raw, &ready(c200()), None),
            Some(Plan::Jpeg(mode(v4l2::MJPEG, 320, 240, 30)))
        );
        let raw_only = ready(vec![mode(v4l2::YUYV, 640, 480, 30)]);
        let target = Target {
            interface: "enp5s0".into(),
            source: MacAddress([2, 0, 0, 0, 0, 1]),
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb6]),
            stream_id: 1,
            vlan: 2,
            pcp: 2,
            interval_frames: 2,
            transit_ns: 50_000_000,
            format: raw,
            h264_size: None,
            lag: Duration::ZERO,
        };
        let mut coding = Coding::new(
            Plan::Raw(mode(v4l2::YUYV, 640, 480, 30)),
            &target,
            1280,
            CODING_GUESS,
        );
        assert!(coding.raw);
        let yuyv = [16u8, 128].repeat(640 * 480);
        let clock = MediaClock::monotonic();
        let picture = coding
            .picture(&yuyv, Duration::from_secs(1), &clock, &Shared::default())
            .expect("a picture");
        let (lines, first) = picture.raw.expect("raw lines");
        assert_eq!(lines.len(), 320 * 2 * 240);
        assert_eq!(&lines[..4], &[128, 16, 128, 16], "black stays black");
        assert_eq!(first, Duration::from_secs(1) + raw::SEND_DELAY);
        assert!(plan(raw, &raw_only, None).is_some());
    }

    /// The C200's own H.264 is Main 5.1, which no call takes, so it offers MJPEG alone.
    #[test]
    fn only_h264_calls_take_is_offered() {
        let desk = "usb:291a:3369:ACNV9P1D43346732:0105";
        let probe = |mode: Mode, said: [u8; 3]| Probed {
            camera: desk.into(),
            mode: mode.to_string(),
            profile_idc: said[0],
            constraints: said[1],
            level_idc: said[2],
        };
        let (large, small) = (
            mode(v4l2::H264, 1920, 1080, 30),
            mode(v4l2::H264, 1280, 720, 30),
        );
        let mut probes = Probes::default();
        assert_eq!(Camera::of(c200(), &probes, desk).h264, []);
        probes.probed.push(probe(large, [77, 0, 51]));
        assert_eq!(Camera::of(c200(), &probes, desk).h264, [], "Main 5.1");
        probes.probed.push(probe(small, [66, 0xc0, 31]));
        let camera = Camera::of(c200(), &probes, desk);
        assert_eq!(camera.h264, [small]);
        assert!(offers(&camera).contains(&cvf::h264_format()));
        assert_eq!(h264_modes(&c200()), [large, small]);
    }

    /// Each cluster lists its sizes and the rate its mode makes, H.264 at the size a controller set.
    #[test]
    fn clusters_describe_what_the_camera_sends() {
        let camera = ready(c200());
        let offered = offers(&camera);
        let lag = Duration::from_millis(12);
        let coding = Duration::from_millis(20);
        let clusters = clusters(
            &camera,
            &offered,
            offered[0],
            Some((1280, 720)),
            lag,
            coding,
        );
        assert_eq!(clusters.len(), 3);
        assert_eq!(
            (clusters[2].format, clusters[2].sizes.as_slice()),
            (VideoClusterFormat::RVF, &[raw::SIZE][..])
        );
        assert_eq!(clusters[2].path_latency, 52_000_000, "capture to the MAC");
        assert_eq!(clusters[0].format, VideoClusterFormat::MJPEG);
        assert_eq!(clusters[0].sizes, [(1280, 720), (1920, 1080)]);
        assert_eq!(
            (clusters[0].current_rate, clusters[0].path_latency),
            (30, 53_333_333),
            "a picture's time and its coding, being later than the lag"
        );
        let late = Duration::from_millis(100);
        let later = super::clusters(
            &camera,
            &offered,
            offered[0],
            Some((1280, 720)),
            late,
            coding,
        );
        assert_eq!(later[0].path_latency, 100_000_000);
        assert_eq!(clusters[1].format, VideoClusterFormat::H264);
        assert_eq!(clusters[1].sizes, [(1920, 1080), (1280, 720)]);
        assert_eq!(clusters[1].current_size, (1280, 720));
        let slow = ready(vec![mode(v4l2::YUYV, 640, 480, 10)]);
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        let clusters = clusters_of(&slow, mjpeg);
        assert_eq!((clusters.len(), clusters[0].current_rate), (1, 10));
    }

    /// A camera whose sizes run at different rates lists them all, and whichever size or format is chosen, or the camera unplugged, its model stays as its ID has it (AVB Core §5.1).
    #[test]
    fn what_is_chosen_changes_no_cluster_list() {
        let camera = ready(vec![
            mode(v4l2::H264, 1920, 1080, 25),
            mode(v4l2::H264, 1280, 720, 30),
            mode(v4l2::MJPEG, 1920, 1080, 25),
            mode(v4l2::MJPEG, 1280, 720, 30),
        ]);
        let offered = offers(&camera);
        let of = |camera: &Camera, current, size| {
            let lag = Duration::ZERO;
            clusters(camera, &offered, current, size, lag, CODING_GUESS)
        };
        let lists = |clusters: &[VideoCluster]| {
            let lists = clusters
                .iter()
                .map(|cluster| (cluster.format, cluster.sizes.clone(), cluster.rates.clone()));
            lists.collect::<Vec<_>>()
        };
        let mut stated = of(&camera, offered[0], None);
        let model = lists(&stated);
        assert_eq!(
            (&stated[0].rates, &stated[1].rates),
            (&vec![30, 25], &vec![30, 25])
        );
        assert_eq!((stated[0].current_rate, stated[1].current_rate), (30, 25));
        restate(&mut stated, &of(&camera, offered[1], Some((1280, 720))));
        assert_eq!((stated[0].current_rate, stated[1].current_rate), (25, 30));
        assert_eq!(stated[1].current_size, (1280, 720));
        assert_eq!(lists(&stated), model);
        restate(&mut stated, &of(&Camera::default(), offered[0], None));
        assert_eq!(lists(&stated), model);
    }

    fn clusters_of(camera: &Camera, format: StreamFormat) -> Vec<VideoCluster> {
        clusters(
            camera,
            &[format],
            format,
            None,
            Duration::ZERO,
            CODING_GUESS,
        )
    }

    /// A camera that sends faster than 30 a second is asked for 30, and MJPEG skips pictures that come too soon.
    #[test]
    fn mjpeg_keeps_to_30_pictures_a_second() {
        let fast = ready(vec![mode(v4l2::MJPEG, 1280, 720, 60)]);
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        assert_eq!(
            plan(mjpeg, &fast, None),
            Some(Plan::Jpeg(mode(v4l2::MJPEG, 1280, 720, 30)))
        );
        assert_eq!(picture_gap(30), Duration::from_micros(25_000));
        assert_eq!(picture_gap(60), picture_gap(30));
    }

    #[test]
    fn each_format_finds_its_way_from_the_camera() {
        let c200 = ready(c200());
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        assert_eq!(
            plan(mjpeg, &c200, None),
            Some(Plan::Jpeg(mode(v4l2::MJPEG, 1280, 720, 30)))
        );
        assert_eq!(
            plan(cvf::h264_format(), &c200, None),
            Some(Plan::H264(mode(v4l2::H264, 1920, 1080, 30)))
        );
        assert_eq!(
            plan(cvf::h264_format(), &c200, Some((1280, 720))),
            Some(Plan::H264(mode(v4l2::H264, 1280, 720, 30)))
        );
        let raw = [
            mode(v4l2::YUYV, 640, 480, 30),
            mode(v4l2::YUYV, 1280, 720, 10),
        ];
        let raw = ready(raw.to_vec());
        assert_eq!(
            plan(mjpeg, &raw, None),
            Some(Plan::Raw(mode(v4l2::YUYV, 640, 480, 30))),
            "fast first"
        );
        let big = [
            mode(v4l2::MJPEG, 1920, 1080, 30),
            mode(v4l2::YUYV, 640, 480, 30),
        ];
        assert_eq!(
            plan(mjpeg, &ready(big.to_vec()), None),
            Some(Plan::Decode(mode(v4l2::MJPEG, 1920, 1080, 30)))
        );
        let large_raw = [
            mode(v4l2::YUYV, 1920, 1080, 30),
            mode(v4l2::YUYV, 1280, 800, 30),
        ];
        assert_eq!(
            plan(mjpeg, &ready(large_raw.to_vec()), None),
            Some(Plan::Raw(mode(v4l2::YUYV, 1280, 800, 30)))
        );
        assert_eq!(plan(cvf::h264_format(), &raw, None), None);
        assert_eq!(plan(mjpeg, &Camera::default(), None), None);
    }

    #[test]
    fn key_pictures_carry_the_parameter_sets() {
        let sps = [0x67, 66, 0xc0, 31, 0xaa];
        let pps = [0x68, 0xce, 0x3c];
        let idr = [0x65, 0x88, 0x84];
        let slice = [0x41, 0x9a, 0x02];
        let unit = |nals: &[&[u8]]| -> Vec<u8> {
            nals.iter()
                .flat_map(|nal| [&[0u8, 0, 0, 1][..], nal].concat())
                .collect()
        };
        let mut parameters = Parameters::default();
        assert_eq!(
            parameters.unit(&unit(&[&slice])),
            None,
            "waits for a key picture"
        );
        let first = unit(&[&sps, &pps, &idr]);
        assert_eq!(parameters.unit(&first), Some(first.clone()));
        assert_eq!(parameters.unit(&unit(&[&slice])), Some(unit(&[&slice])));
        assert_eq!(
            parameters.unit(&unit(&[&idr])),
            Some(unit(&[&sps, &pps, &idr])),
            "sets added"
        );
        parameters.keyed = false;
        assert_eq!(parameters.unit(&unit(&[&slice])), None, "after a loss");
        assert_eq!(profile(&sps), Some([66, 0xc0, 31]));
        assert_eq!(profile(&pps), None);
    }

    #[test]
    fn profiles_read_as_people_say_them() {
        assert_eq!(profile_name([66, 0xc0, 40]), "Constrained Baseline 4.0");
        assert_eq!(profile_name([100, 0, 41]), "High 4.1");
        assert_eq!(profile_name([77, 0x10, 11]), "Main 1b");
        assert!(call_ready([66, 0x40, 40]));
        assert!(call_ready([77, 0x80, 31]));
        assert!(!call_ready([66, 0x40, 41]), "level 4.1");
        assert!(!call_ready([66, 0, 30]), "baseline, not constrained");
        assert!(!call_ready([100, 0, 40]));
    }

    #[test]
    fn a_picture_keeps_within_the_reservation() {
        let target = Target {
            interface: "enp5s0".into(),
            source: MacAddress([2, 0, 0, 0, 0, 1]),
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb6]),
            stream_id: 1,
            vlan: 2,
            pcp: 2,
            interval_frames: 1,
            transit_ns: 50_000_000,
            format: cvf::mjpeg_format(1, 1280, 720),
            h264_size: None,
            lag: Duration::ZERO,
        };
        assert_eq!(target.frames_per_picture(30), 133);
        assert_eq!(target.spacing(), Duration::from_micros(250));
        let doubled = Target {
            interval_frames: 2,
            ..target.clone()
        };
        assert_eq!(doubled.frames_per_picture(15), 532);
        let mut coding = Coding::new(
            Plan::Raw(mode(v4l2::YUYV, 640, 480, 30)),
            &target,
            1280,
            CODING_GUESS,
        );
        let planes = Planes::black(640, 480);
        let payloads = coding.code(&planes).expect("codes");
        assert!(payloads.len() <= 133);
        assert!(
            payloads
                .iter()
                .all(|payload| payload.len() <= FRAME - HEADER)
        );
    }

    /// A coded picture's last frame goes by one picture's time and the coding time after its capture, or `video_lag_ns` where later, and it's due the transit time after that; a run allows the most coding time the run before took (BV-15, BV-40).
    #[test]
    fn a_picture_goes_by_its_offset() {
        let target = Target {
            interface: "enp5s0".into(),
            source: MacAddress([2, 0, 0, 0, 0, 1]),
            destination: MacAddress([0x91, 0xe0, 0xf0, 0, 0x77, 0xb6]),
            stream_id: 1,
            vlan: 2,
            pcp: 2,
            interval_frames: 1,
            transit_ns: 50_000_000,
            format: cvf::mjpeg_format(1, 640, 480),
            h264_size: None,
            lag: Duration::ZERO,
        };
        let shared = Shared::default();
        assert_eq!(shared.start_run(), CODING_GUESS, "nothing measured yet");
        let plan = Plan::Raw(mode(v4l2::YUYV, 640, 480, 30));
        let mut coding = Coding::new(plan, &target, 1280, shared.coding());
        let yuyv = [16u8, 128].repeat(640 * 480);
        let clock = MediaClock::monotonic();
        let captured = avb_net::clock::monotonic_now();
        let picture = coding
            .picture(&yuyv, captured, &clock, &shared)
            .expect("a picture");
        let offset = Duration::from_secs(1) / 30 + CODING_GUESS;
        assert_eq!(picture.deadline, captured + offset);
        let due = captured + offset + Duration::from_millis(50);
        assert_eq!(picture.due, due.as_nanos() as u32);
        assert!(shared.measured_ns.load(Ordering::Relaxed) > 0);
        let measured = Duration::from_nanos(shared.measured_ns.load(Ordering::Relaxed));
        assert_eq!(
            shared.start_run(),
            measured,
            "the next run allows what this one took"
        );
        let later = Target {
            lag: Duration::from_millis(200),
            ..target
        };
        let coding = Coding::new(plan, &later, 1280, Duration::from_millis(20));
        assert_eq!(
            coding.offset,
            Duration::from_millis(200),
            "video_lag_ns, being later"
        );
        assert_eq!(cvf::h264_timestamp(1_000_000_000), 90_000);
    }

    /// The self view shows each picture as a listener decodes it, and none that lost a frame.
    #[test]
    fn the_self_view_shows_what_a_listener_sees() {
        let mut planes = Planes::black(1280, 720);
        for (at, luma) in planes.luma.iter_mut().enumerate() {
            *luma = ((at % 1280) / 5 + (at / 1280) / 3) as u8;
        }
        let mut coded = Vec::new();
        Encoder::new(QUALITY).encode(&planes, &mut coded);
        let payloads = jpeg::packetize(&coded, FRAME - HEADER).expect("packetizes");
        assert!(payloads.len() > 2, "{} payloads", payloads.len());
        let shown = reassembled(&payloads).expect("goes back together");
        assert_eq!(mjpeg::decode(&shown), mjpeg::decode(&coded));
        let parts = jpeg::parts(&shown).expect("a JPEG listeners read");
        assert_eq!((parts.width, parts.height), (1280, 720));
        let mut lost = payloads.clone();
        lost.remove(1);
        assert_eq!(reassembled(&lost), None);
        assert_eq!(reassembled(&[]), None);
    }

    /// plaa's leftover Offer becomes its camera, muted with no holder; once only.
    #[test]
    fn an_app_offer_becomes_the_camera_muted() {
        let mut config: crate::config::Config = toml::from_str("").expect("parses");
        let mut entity = crate::config::EndpointConfig::default_entity(
            "Desktop",
            crate::config::DEFAULT_INSTANCE,
        );
        assert!(entity.set_video_output(Some(&[cvf::h264_format()])));
        config.endpoints.push(entity);
        let camera = "/dev/v4l/by-id/usb-Anker_PowerConf_C200-video-index0".to_owned();
        let migrated = [(crate::config::DEFAULT_INSTANCE, camera.clone())];
        migrate_named(&mut config, &migrated);
        let entity = &config.endpoints[0];
        assert!(!entity.has_video_offer());
        let video = entity
            .streams
            .iter()
            .find(|stream| stream.is_video_output())
            .expect("its output");
        assert_eq!(video.capture_device(), Some(camera.as_str()));
        assert!(video.muted && video.unmuted_by.is_empty() && video.formats.is_empty());
        let before = config.clone();
        migrate_named(
            &mut config,
            &[(
                crate::config::DEFAULT_INSTANCE,
                "/dev/v4l/by-id/other".into(),
            )],
        );
        assert_eq!(config, before, "a camera already set stays");
    }

    #[test]
    fn probes_keep_one_answer_per_camera_and_mode() {
        let folder = std::env::temp_dir().join(format!("avb-probes-{}", std::process::id()));
        let path = folder.join("cameras.toml");
        let c200 = "usb:291a:3369:ACNV9P1D43346732:0105";
        let h264 = mode(v4l2::H264, 1920, 1080, 30);
        let probed = Probed {
            camera: c200.into(),
            mode: h264.to_string(),
            profile_idc: 100,
            constraints: 0,
            level_idc: 40,
        };
        Probes::add(&path, probed.clone()).expect("adds");
        Probes::add(
            &path,
            Probed {
                level_idc: 41,
                ..probed.clone()
            },
        )
        .expect("replaces");
        let probes = Probes::read(&path);
        assert_eq!(probes.probed.len(), 1);
        assert_eq!(
            probes.find(c200, h264).map(Probed::said),
            Some([100, 0, 41])
        );
        assert_eq!(probes.find(c200, mode(v4l2::H264, 1280, 720, 30)), None);
        let _ = std::fs::remove_dir_all(folder);
    }
}
