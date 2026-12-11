//! Whether the microphone a call sends is heard at all. In a call, not
//! muted, plaa finds whether the microphone sends nothing but zeros, as
//! one turned all the way down, or muted by the system, does: no
//! microphone that is on sends exact zeros for long, as its own noise
//! comes through. On Linux plaa listens to the default input itself, as
//! avb-endpointd takes it for the call. On a Mac it hears the call's own
//! stream from the microphone ([`Heard`]): a second stream on the
//! microphone there can deadlock CoreAudio as the call's starts.

#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc::{self, Sender};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// How long the microphone sends only zeros before the call says so.
const SILENT_FOR: Duration = Duration::from_secs(3);

/// When the call's own stream from the microphone was last heard, as a
/// Mac's call sends it: its loudest samples, taken each turn.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Default)]
pub(crate) struct Heard {
    /// When the microphone last sent anything but zeros, or its stream
    /// began to be heard: none while it is not.
    at: Option<Duration>,
}

#[cfg(any(target_os = "macos", test))]
impl Heard {
    /// Hears the stream's loudest samples since the last turn, at
    /// `since`, or none while no stream sends from the microphone, or it
    /// is muted, which starts the time again.
    pub(crate) fn hear(&mut self, since: Duration, peaks: Option<[f32; 2]>) {
        self.at = match peaks {
            Some(peaks) if self.at.is_none() || peaks.iter().any(|peak| *peak > 0.0) => Some(since),
            Some(_) => self.at,
            None => None,
        };
    }

    /// Whether the microphone has sent only zeros for a while since its
    /// stream began to be heard: never while none is.
    pub(crate) fn silent(&self, since: Duration) -> bool {
        self.at
            .is_some_and(|at| since.saturating_sub(at) >= SILENT_FOR)
    }
}

/// The default input, listened to on a thread of its own, as a stream
/// stays on the thread that opened it, until dropped.
#[cfg(target_os = "linux")]
pub(crate) struct MicCheck {
    _stop: Sender<()>,
    opened: Instant,
    /// When the stream started, in nanoseconds after `opened` and one
    /// more, so not yet, or never, is 0.
    listening_at: Arc<AtomicU64>,
    /// When the microphone last sent anything but zeros, in nanoseconds
    /// after `opened` and one more, so none yet is 0.
    sound_at: Arc<AtomicU64>,
}

#[cfg(target_os = "linux")]
impl MicCheck {
    /// Listens to the default input, where there is one, from a thread
    /// of its own. It returns at once: a device can take seconds to open,
    /// and the call's messages, answered on the caller's thread, may not
    /// wait for it.
    pub(crate) fn open() -> Option<MicCheck> {
        let opened = Instant::now();
        let listening_at = Arc::new(AtomicU64::new(0));
        let sound_at = Arc::new(AtomicU64::new(0));
        let (listening, heard) = (listening_at.clone(), sound_at.clone());
        let (stop, stopped) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("plaa-mic-check".into())
            .spawn(move || {
                let Some(stream) = listen(opened, heard) else {
                    return;
                };
                let at = u64::try_from(opened.elapsed().as_nanos()).unwrap_or(u64::MAX);
                listening.store(at.saturating_add(1), Ordering::Relaxed);
                // Until the check is dropped.
                let _ = stopped.recv();
                drop(stream);
            })
            .ok()?;
        Some(MicCheck {
            _stop: stop,
            opened,
            listening_at,
            sound_at,
        })
    }

    /// Whether the microphone has sent only zeros for a while since its
    /// stream started: never while it opens, or where it could not.
    pub(crate) fn silent(&self) -> bool {
        let listening = self.listening_at.load(Ordering::Relaxed);
        if listening == 0 {
            return false;
        }
        let last = self.sound_at.load(Ordering::Relaxed).max(listening);
        let since = self
            .opened
            .elapsed()
            .saturating_sub(Duration::from_nanos(last - 1));
        since >= SILENT_FOR
    }
}

/// The default input's stream, telling `heard` when it last sent other
/// than zeros. A format whose silence is not zero, as unsigned samples',
/// counts as heard, so it never says the microphone is silent.
#[cfg(target_os = "linux")]
fn listen(opened: Instant, heard: Arc<AtomicU64>) -> Option<cpal::Stream> {
    let device = cpal::default_host().default_input_device()?;
    let config = device.default_input_config().ok()?;
    let format = config.sample_format();
    let zero_is_silence = format.is_float() || format.is_int();
    let stream = device
        .build_input_stream_raw(
            config.config(),
            format,
            move |data: &cpal::Data, _: &cpal::InputCallbackInfo| {
                if !zero_is_silence || data.bytes().iter().any(|byte| *byte != 0) {
                    let at = u64::try_from(opened.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    heard.store(at.saturating_add(1), Ordering::Relaxed);
                }
            },
            |_| {},
            Some(Duration::from_secs(2)),
        )
        .ok()?;
    stream.play().ok()?;
    Some(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn check(listening_at: u64, sound_at: u64, opened: Instant) -> MicCheck {
        let (stop, _) = mpsc::channel();
        MicCheck {
            _stop: stop,
            opened,
            listening_at: Arc::new(AtomicU64::new(listening_at)),
            sound_at: Arc::new(AtomicU64::new(sound_at)),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_microphone_unheard_a_while_is_silent() {
        let long_ago = Instant::now() - SILENT_FOR - Duration::from_secs(1);
        assert!(check(1, 0, long_ago).silent());
        // Heard just now.
        let now = u64::try_from(long_ago.elapsed().as_nanos()).unwrap();
        assert!(!check(1, now + 1, long_ago).silent());
        // Just opened, not yet long enough.
        assert!(!check(1, 0, Instant::now()).silent());
    }

    /// A device slow to open, or one that never does, says nothing of the
    /// microphone: the time counts from when its stream started.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_microphone_not_yet_listened_to_is_not_silent() {
        let long_ago = Instant::now() - SILENT_FOR - Duration::from_secs(1);
        assert!(!check(0, 0, long_ago).silent());
        let now = u64::try_from(long_ago.elapsed().as_nanos()).unwrap();
        assert!(!check(now + 1, 0, long_ago).silent());
    }

    const SILENCE: Option<[f32; 2]> = Some([0.0; 2]);

    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// A call's stream of only zeros is silent once it has sent them a
    /// while, counted from when it began to be heard.
    #[test]
    fn a_stream_of_zeros_a_while_is_silent() {
        let mut heard = Heard::default();
        assert!(!heard.silent(at(100)));
        heard.hear(at(100), SILENCE);
        heard.hear(at(102), SILENCE);
        assert!(!heard.silent(at(102)));
        heard.hear(at(103), SILENCE);
        assert!(heard.silent(at(103)));
    }

    /// Any sound at all, in either channel, starts the time again.
    #[test]
    fn a_stream_heard_is_not_silent() {
        let mut heard = Heard::default();
        heard.hear(at(0), SILENCE);
        heard.hear(at(2), Some([0.0, 0.000_03]));
        heard.hear(at(4), SILENCE);
        assert!(!heard.silent(at(4)));
        heard.hear(at(5), SILENCE);
        assert!(heard.silent(at(5)));
    }

    /// A stream stopped, or muted, is not silent, and its time starts
    /// again once it is heard again.
    #[test]
    fn a_stream_muted_is_not_silent() {
        let mut heard = Heard::default();
        heard.hear(at(0), SILENCE);
        heard.hear(at(5), None);
        assert!(!heard.silent(at(5)));
        heard.hear(at(6), SILENCE);
        assert!(!heard.silent(at(8)));
        assert!(heard.silent(at(9)));
    }
}
