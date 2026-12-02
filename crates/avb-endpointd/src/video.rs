//! Video inputs: the compressed video formats they offer, and how the
//! daemon takes their streams. The daemon reserves a bound video input's
//! stream and counts its frames, for controllers' counters and the
//! status. An app such as plaa takes the pictures off the port itself,
//! as avb-stream's `cvf::receive` does; where the input is a camera and
//! its stream MJPEG, the daemon also passes each JPEG to a PipeWire
//! camera, at the time it is due.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atdecc::MacAddress;
use atdecc::stream_format::StreamFormat;
use avb_net::stream::FrameReceiver;
use avb_pipewire::VirtualCamera;
use avb_stream::ListenerStats;
use avb_stream::cvf::receive::Receiving;
use avb_stream::cvf::{self, Codec, Coded, Counts as PictureCounts};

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

/// MJPEG's picture sizes a video input offers, in pixels: the common
/// ones, and those Scramble's ESP camera sends.
const SIZES: [(u32, u32); 7] = [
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
/// each size, 4:2:0 then 4:2:2. A controller binds it to a talker in
/// the very format the talker sends, as a video stream suits a listener
/// only in that.
pub fn formats() -> Vec<StreamFormat> {
    let mut formats = vec![cvf::h264_format()];
    for kind in [1, 0] {
        formats.extend(
            SIZES
                .iter()
                .map(|&(width, height)| cvf::mjpeg_format(kind, width, height)),
        );
    }
    formats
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
        let Some(pdu) = cvf::avtpdu(frame).and_then(cvf::parse) else {
            return;
        };
        if pdu.stream_id != self.stream_id {
            return;
        }
        let counts = &self.counts;
        counts.frames.fetch_add(1, Ordering::Relaxed);
        if self
            .sequence
            .is_some_and(|last| pdu.sequence != last.wrapping_add(1))
        {
            counts.mismatches.fetch_add(1, Ordering::Relaxed);
        }
        self.sequence = Some(pdu.sequence);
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

/// A video input's MJPEG stream shown on a PipeWire camera: its frames
/// put back together picture by picture, as avb-stream does for a
/// player, and each JPEG shown when it is due. Dropping it stops both
/// threads and removes the camera.
pub struct CameraFeed {
    receiving: Option<Receiving>,
    counts: Arc<PictureCounts>,
    lock: Arc<Lock>,
    forwarding: Option<JoinHandle<()>>,
}

impl CameraFeed {
    /// Takes the MJPEG frames of `stream_id` sent to `destination` on
    /// `interface`, and shows each picture on `camera`.
    pub fn start(
        interface: &str,
        stream_id: u64,
        destination: MacAddress,
        camera: VirtualCamera,
    ) -> io::Result<Self> {
        // Two pictures waiting at most: a later one is skipped, and the
        // receiving waits for a key picture, which every JPEG is.
        let (sink, pictures) = sync_channel::<Coded>(2);
        let counts = Arc::new(PictureCounts::default());
        let lock = Arc::new(Lock::default());
        let receiving = Receiving::start(interface, stream_id, destination, sink, counts.clone())?;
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
                    let frames = counted.frames.load(Ordering::Relaxed);
                    watch.watch(Instant::now(), frames, &locking);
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
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        ListenerStats {
            frames_received: read(&self.counts.frames),
            sequence_mismatches: read(&self.counts.lost),
            late: read(&self.counts.late),
            media_locked: read(&self.lock.locked_times),
            media_unlocked: read(&self.lock.unlocked_times),
            locked: self.lock.locked.load(Ordering::Relaxed),
            ..ListenerStats::default()
        }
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
        assert_eq!(formats.len(), 15);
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
    fn the_sequence_wraps_without_a_gap() {
        let counts = Arc::new(Counts::default());
        let mut counting = Counting::new(STREAM, counts.clone());
        let now = Instant::now();
        counting.frame(now, &frame(STREAM, 255));
        counting.frame(now, &frame(STREAM, 0));
        assert_eq!(stats_of(&counts).sequence_mismatches, 0);
    }
}
