//! Video from a talker on the network, IEEE 1722's Compressed Video
//! Format, H.264 and MJPEG, as avb-stream's `cvf` puts it back together
//! picture by picture, each with the moment it is due, for a player to
//! decode and show. On Linux and on a Mac plaa listens to the stream
//! itself: it reserves it on the port and takes its frames from a socket
//! of its own, with no entity of its own to bind (`crate::watch`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use avb_stream::MediaClock;
pub use avb_stream::cvf::{
    self, Codec, Coded, Counts, VideoFormat, h264, jpeg, unwrap_timestamp, video_format,
};

use crate::runtime::Input;

pub mod send;

/// gPTP time for a stream's pictures on `interface`: gptpd's on Linux,
/// macOS's own on a Mac, the monotonic clock elsewhere.
pub(crate) fn media_clock(interface: &str) -> MediaClock {
    #[cfg(target_os = "macos")]
    {
        let _ = interface;
        crate::timesync::media_clock()
    }
    #[cfg(not(target_os = "macos"))]
    {
        MediaClock::gptpd(interface)
    }
}

/// How plaa's watching of a talker's video stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchState {
    /// Looking for the stream's ID and address.
    Finding,
    /// Reserving the stream on the port, its talker yet to declare it.
    Reserving,
    /// Its frames come, as the talker declared it or not, and are taken
    /// as they come.
    Receiving,
    /// The stream cannot be reserved, as MSRP says why, with its failure
    /// code: plaa takes what comes to the port anyway.
    Failed(u8),
    /// It cannot be watched: why not.
    Blocked(String),
}

/// A talker's video stream plaa watches. Dropping it, or what [`open`]
/// gave, stops watching.
///
/// [`open`]: Watching::open
pub struct Watching {
    pub(crate) id: u64,
    pub(crate) pictures: Receiver<Coded>,
    pub(crate) counts: Arc<Counts>,
    pub(crate) inputs: Sender<Input>,
    /// How much later than due its pictures show, in nanoseconds, where
    /// a call lines them up with its sound.
    pub(crate) hold: Option<Arc<AtomicU64>>,
}

impl Watching {
    /// How the stream comes.
    pub fn counts(&self) -> Arc<Counts> {
        self.counts.clone()
    }

    /// Waits up to `timeout` for the next picture.
    pub fn next(&self, timeout: Duration) -> Option<Coded> {
        let mut coded = self.pictures.recv_timeout(timeout).ok()?;
        if let Some(hold) = &self.hold {
            let held = Duration::from_nanos(hold.load(Ordering::Relaxed));
            coded.at = coded.at.map(|at| at + held);
        }
        Some(coded)
    }

    /// The pictures one at a time, as a player pulls them: the next, or
    /// none in `timeout`.
    pub fn open(self) -> Box<dyn FnMut(Duration) -> Option<Coded> + Send> {
        Box::new(move |timeout| self.next(timeout))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.inputs.send(Input::Unwatch(self.id));
    }
}
