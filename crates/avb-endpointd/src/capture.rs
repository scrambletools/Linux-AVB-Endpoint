//! A video output sending a camera: its pictures captured, coded as the stream's format says, and sent within its reservation.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atdecc::MacAddress;
use atdecc::stream_format::StreamFormat;
use avb_net::stream::FrameSender;
use avb_pipewire::VirtualCamera;
use avb_stream::MediaClock;
use avb_stream::cvf::{self, Codec, Pdu, h264, jpeg};
use serde::{Deserialize, Serialize};

use crate::mjpeg::{self, Encoder, Planes};
use crate::v4l2::{self, Mode, Stream};

/// The MJPEG size every camera output offers first, which every call endpoint takes.
pub const MJPEG_SIZE: (u32, u32) = (1280, 720);
/// The largest H.264 picture sent.
const H264_MOST: (u32, u32) = (1920, 1080);
/// The most pictures a second sent.
const MOST_RATE: u32 = 30;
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

/// The formats an output sending a camera of `modes` offers: 1280x720 MJPEG in 4:2:0, then H.264 where it has it.
pub fn offers(modes: &[Mode]) -> Vec<StreamFormat> {
    let mut formats = vec![cvf::mjpeg_format(1, MJPEG_SIZE.0, MJPEG_SIZE.1)];
    if h264_mode(modes).is_some() {
        formats.push(cvf::h264_format());
    }
    formats
}

/// The camera's H.264 mode sent: the largest up to 1920x1080.
pub fn h264_mode(modes: &[Mode]) -> Option<Mode> {
    modes
        .iter()
        .filter(|mode| mode.pixel_format == v4l2::H264)
        .filter(|mode| mode.width <= H264_MOST.0 && mode.height <= H264_MOST.1)
        .max_by_key(|mode| {
            (
                mode.rate.min(MOST_RATE) >= SLOW,
                mode.width * mode.height,
                mode.rate,
            )
        })
        .copied()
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
}

/// How to make `format`'s pictures from a camera of `modes`, where it can.
pub fn plan(format: StreamFormat, modes: &[Mode]) -> Option<Plan> {
    let video = cvf::video_format(format)?;
    if video.codec == Codec::H264 {
        return h264_mode(modes).map(Plan::H264);
    }
    let (width, height) = video.size?;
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
    lag_ns: AtomicU64,
    mode: Mutex<String>,
    error: Mutex<Option<String>>,
    profile: Mutex<Option<[u8; 3]>>,
}

impl Shared {
    /// How much later than captured and carried its pictures are due.
    pub fn set_lag(&self, lag: Duration) {
        let nanos = u64::try_from(lag.as_nanos()).unwrap_or(u64::MAX);
        self.lag_ns.store(nanos, Ordering::Relaxed);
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
    codec: Codec,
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
        let opened = v4l2::describe(device).and_then(|camera| {
            let plan = plan(target.format, &camera.modes)
                .ok_or_else(|| io::Error::other("it has no mode that makes the stream's format"))?;
            Ok((plan, Stream::open(device, plan.mode())?))
        });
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
        let mut coding = Coding::new(plan, target, stream.bytes_per_line as usize);
        shared.encoded.store(
            !matches!(plan, Plan::H264(_) | Plan::Jpeg(_)),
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
    parameters: Parameters,
    encoder: Encoder,
    passes: Option<bool>,
    coded: Vec<u8>,
}

impl Coding {
    fn new(plan: Plan, target: &Target, stride: usize) -> Self {
        let size = cvf::video_format(target.format)
            .and_then(|video| video.size)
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
            parameters: Parameters::default(),
            encoder: Encoder::new(QUALITY),
            passes: None,
            coded: Vec::new(),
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
        let lag = Duration::from_nanos(shared.lag_ns.load(Ordering::Relaxed));
        let due =
            captured.as_nanos() as i64 + clock.offset() + (self.transit + lag).as_nanos() as i64;
        let (codec, payloads) = match self.plan {
            Plan::H264(_) => {
                let unit = self.parameters.unit(data)?;
                if let Some(said) = h264::nal_units(&unit).into_iter().find_map(profile)
                    && let Ok(mut held) = shared.profile.lock()
                {
                    *held = Some(said);
                }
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
        Some(Picture {
            payloads,
            due: due as u32,
            codec,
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
    let mut next = Instant::now();
    let spacing = target.spacing();
    while !stop.load(Ordering::Relaxed) {
        let picture = match pictures.recv_timeout(WAIT) {
            Ok(picture) => picture,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let last = picture.payloads.len().saturating_sub(1);
        for (at, payload) in picture.payloads.iter().enumerate() {
            cvf::build(
                &mut avtpdu,
                &Pdu {
                    stream_id: target.stream_id,
                    sequence,
                    timestamp: Some(picture.due),
                    h264_timestamp: None,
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
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            next = next.max(now) + spacing;
            if sender.send(&frame).is_err() {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            sequence = sequence.wrapping_add(1);
        }
        shared.pictures.fetch_add(1, Ordering::Relaxed);
    }
}

/// The formats a video output sending `device` offers: only those `listed`, where it lists any it can make.
pub fn output_offers(device: &Path, listed: &[String]) -> Vec<StreamFormat> {
    let modes = v4l2::describe(device)
        .map(|camera| camera.modes)
        .unwrap_or_default();
    let offered = offers(&modes);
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
    fn a_camera_offers_720p_mjpeg_then_h264() {
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        assert_eq!(offers(&c200()), [mjpeg, cvf::h264_format()]);
        let raw_only = [mode(v4l2::YUYV, 640, 480, 30)];
        assert_eq!(offers(&raw_only), [mjpeg]);
        assert_eq!(offers(&[]), [mjpeg]);
    }

    #[test]
    fn each_format_finds_its_way_from_the_camera() {
        let c200 = c200();
        let mjpeg = cvf::mjpeg_format(1, 1280, 720);
        assert_eq!(
            plan(mjpeg, &c200),
            Some(Plan::Jpeg(mode(v4l2::MJPEG, 1280, 720, 30)))
        );
        assert_eq!(
            plan(cvf::h264_format(), &c200),
            Some(Plan::H264(mode(v4l2::H264, 1920, 1080, 30)))
        );
        let raw = [
            mode(v4l2::YUYV, 640, 480, 30),
            mode(v4l2::YUYV, 1280, 720, 10),
        ];
        assert_eq!(
            plan(mjpeg, &raw),
            Some(Plan::Raw(mode(v4l2::YUYV, 640, 480, 30))),
            "fast first"
        );
        let big = [
            mode(v4l2::MJPEG, 1920, 1080, 30),
            mode(v4l2::YUYV, 640, 480, 30),
        ];
        assert_eq!(
            plan(mjpeg, &big),
            Some(Plan::Decode(mode(v4l2::MJPEG, 1920, 1080, 30)))
        );
        let large_raw = [
            mode(v4l2::YUYV, 1920, 1080, 30),
            mode(v4l2::YUYV, 1280, 800, 30),
        ];
        assert_eq!(
            plan(mjpeg, &large_raw),
            Some(Plan::Raw(mode(v4l2::YUYV, 1280, 800, 30)))
        );
        assert_eq!(plan(cvf::h264_format(), &raw), None);
        assert_eq!(plan(mjpeg, &[]), None);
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
        };
        assert_eq!(target.frames_per_picture(30), 133);
        assert_eq!(target.spacing(), Duration::from_micros(250));
        let doubled = Target {
            interval_frames: 2,
            ..target.clone()
        };
        assert_eq!(doubled.frames_per_picture(15), 532);
        let mut coding = Coding::new(Plan::Raw(mode(v4l2::YUYV, 640, 480, 30)), &target, 1280);
        let planes = Planes::black(640, 480);
        let payloads = coding.code(&planes).expect("codes");
        assert!(payloads.len() <= 133);
        assert!(
            payloads
                .iter()
                .all(|payload| payload.len() <= FRAME - HEADER)
        );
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
