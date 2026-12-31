//! `timesync` through the helper, which reads the private framework an app in the App Sandbox may not.

use std::time::{Duration, Instant};

use avb_helper::{Line, uptime};
use avb_stream::{GptpLine, MediaClock};

pub struct TimeSync(());

static SHARED: TimeSync = TimeSync(());

fn line() -> Option<Line> {
    crate::helper::found()?.line()
}

fn paired() -> (Instant, u64) {
    (Instant::now(), uptime())
}

impl TimeSync {
    pub fn shared() -> Option<&'static TimeSync> {
        Some(&SHARED)
    }

    pub fn open() -> Option<TimeSync> {
        crate::helper::found().map(|_| TimeSync(()))
    }

    pub fn locked(&self) -> bool {
        line().is_some()
    }

    pub fn grandmaster(&self) -> Option<u64> {
        line().map(|line| line.grandmaster)
    }

    pub fn now(&self) -> Option<u64> {
        line()?.gptp_at(uptime())
    }

    pub fn gptp_at(&self, at: Instant) -> Option<u64> {
        let (now, uptime) = paired();
        let at = if at >= now {
            uptime.checked_add(nanoseconds(at - now)?)?
        } else {
            uptime.checked_sub(nanoseconds(now - at)?)?
        };
        line()?.gptp_at(at)
    }

    pub fn line(&self) -> Option<GptpLine> {
        let (at, uptime) = paired();
        let monotonic = avb_net::clock::monotonic_now().checked_sub(at.elapsed())?;
        let line = line()?;
        Some(GptpLine {
            monotonic: i64::try_from(monotonic.as_nanos()).ok()?,
            gptp: i64::try_from(line.gptp_at(uptime)?).ok()?,
            rate: line.rate,
            grandmaster: line.grandmaster,
        })
    }

    pub fn instant_at(&self, gptp: u64) -> Option<Instant> {
        let (now, uptime) = paired();
        let at = line()?.uptime_at(gptp)?;
        if at >= uptime {
            now.checked_add(Duration::from_nanos(at - uptime))
        } else {
            now.checked_sub(Duration::from_nanos(uptime - at))
        }
    }
}

fn nanoseconds(span: Duration) -> Option<u64> {
    u64::try_from(span.as_nanos()).ok()
}

pub(crate) fn media_clock() -> MediaClock {
    MediaClock::from_line(|| SHARED.line())
}
