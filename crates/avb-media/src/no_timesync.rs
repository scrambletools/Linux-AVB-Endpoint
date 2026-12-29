//! `timesync` without the private framework: there is never a clock.

use std::time::Instant;

use avb_stream::{GptpLine, MediaClock};

pub enum TimeSync {}

impl TimeSync {
    pub fn shared() -> Option<&'static TimeSync> {
        None
    }

    pub fn open() -> Option<TimeSync> {
        None
    }

    pub fn locked(&self) -> bool {
        match *self {}
    }

    pub fn grandmaster(&self) -> Option<u64> {
        match *self {}
    }

    pub fn now(&self) -> Option<u64> {
        match *self {}
    }

    pub fn gptp_at(&self, _at: Instant) -> Option<u64> {
        match *self {}
    }

    pub fn line(&self) -> Option<GptpLine> {
        match *self {}
    }

    pub fn instant_at(&self, _gptp: u64) -> Option<Instant> {
        match *self {}
    }
}

pub(crate) fn media_clock() -> MediaClock {
    MediaClock::from_line(|| None)
}
