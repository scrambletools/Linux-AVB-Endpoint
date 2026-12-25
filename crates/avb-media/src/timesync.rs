//! gPTP time on a Mac: the AVB domain's time macOS's own gPTP keeps on
//! the port once AVB is on for it in Audio MIDI Setup, read through the
//! TimeSync framework. It is private: plaa loads it as the program runs,
//! and holds no entitlement for it. Its gPTP manager names the AVB
//! domain's clock, which turns this computer's clock, mach_absolute_time,
//! into the domain's nanoseconds and back. plaa asks for it once, as it
//! starts its entity, and gives avb-stream's streams its time as a line
//! against the monotonic clock. While no such clock answers, or it is not
//! locked to a grandmaster, a Mac's pictures show as they come.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use avb_stream::{GptpLine, MediaClock};

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};

/// Where macOS keeps the framework.
const FRAMEWORK: &CStr = c"/System/Library/PrivateFrameworks/TimeSync.framework/TimeSync";
/// dlopen's RTLD_NOW on macOS.
const RTLD_NOW: c_int = 2;
/// How long the managers may take to answer, in nanoseconds.
const MANAGER_WAIT: u64 = 2_000_000_000;
/// A clock's lock state while it follows a grandmaster, as macOS reports
/// it once gPTP settles on the port.
const LOCKED: c_int = 2;
/// How far back the domain's time is read to find how fast it runs.
const RATE_SPAN: Duration = Duration::from_secs(1);

#[repr(C)]
struct TimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut TimebaseInfo) -> c_int;
}

/// The AVB domain's gPTP clock, as macOS keeps it.
pub struct TimeSync {
    clock: Retained<AnyObject>,
    /// mach_absolute_time's ticks to nanoseconds.
    numer: u64,
    denom: u64,
}

// SAFETY: TSgPTPClock's conversions and lock state are its readers' own,
// asked of the framework's shared clock from any thread.
unsafe impl Send for TimeSync {}
// SAFETY: as above; nothing here changes the clock.
unsafe impl Sync for TimeSync {}

impl TimeSync {
    /// The clock the whole program shares, asked for once: the first ask
    /// waits for the framework to answer, and if it gives none, none is
    /// asked for again.
    pub fn shared() -> Option<&'static TimeSync> {
        static SHARED: OnceLock<Option<TimeSync>> = OnceLock::new();
        SHARED.get_or_init(TimeSync::open).as_ref()
    }

    /// The first AVB domain's clock, where the framework and macOS's gPTP
    /// answer: none on a Mac with AVB off on every port, or none of it.
    pub fn open() -> Option<TimeSync> {
        // SAFETY: the path is a C string; the framework is Apple's, loaded
        // once and never closed.
        if unsafe { dlopen(FRAMEWORK.as_ptr(), RTLD_NOW) }.is_null() {
            return None;
        }
        let gptp = AnyClass::get(c"TSgPTPManager")?;
        let clocks = AnyClass::get(c"TSClockManager")?;
        // SAFETY: the messages and their types are the framework's own,
        // as its classes list them.
        let clock = unsafe {
            let manager: Option<Retained<AnyObject>> =
                msg_send![gptp, sharedgPTPManagerSyncWithTimeout: MANAGER_WAIT];
            let identifier: u64 = msg_send![&*manager?, avbPTPInstance0ClockIdentifier];
            if identifier == 0 {
                return None;
            }
            let manager: Option<Retained<AnyObject>> =
                msg_send![clocks, sharedClockManagerSyncWithTimeout: MANAGER_WAIT];
            let clock: Option<Retained<AnyObject>> =
                msg_send![&*manager?, clockWithClockIdentifier: identifier];
            clock?
        };
        let mut timebase = TimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: it fills the struct it is given.
        if unsafe { mach_timebase_info(&mut timebase) } != 0 || timebase.denom == 0 {
            return None;
        }
        Some(TimeSync {
            clock,
            numer: timebase.numer.into(),
            denom: timebase.denom.into(),
        })
    }

    /// Whether the clock follows a grandmaster, so its times mean the same
    /// to every entity on the network.
    pub fn locked(&self) -> bool {
        // SAFETY: TSClock's lockState, an int.
        let state: c_int = unsafe { msg_send![&*self.clock, lockState] };
        state == LOCKED
    }

    /// The grandmaster the clock follows, none while it follows none.
    pub fn grandmaster(&self) -> Option<u64> {
        // SAFETY: TSgPTPClock's grandmasterIdentity, an unsigned 64 bits.
        let identity: u64 = unsafe { msg_send![&*self.clock, grandmasterIdentity] };
        (identity != 0).then_some(identity)
    }

    /// gPTP time now, in nanoseconds, while locked.
    pub fn now(&self) -> Option<u64> {
        // SAFETY: it reads the clock.
        self.gptp_at_ticks(unsafe { mach_absolute_time() })
    }

    /// gPTP time at `at` on this computer's clock, while locked.
    pub fn gptp_at(&self, at: Instant) -> Option<u64> {
        let (now, ticks) = self.paired();
        let ticks = if at >= now {
            ticks.checked_add(self.ticks(at - now))?
        } else {
            ticks.checked_sub(self.ticks(now - at))?
        };
        self.gptp_at_ticks(ticks)
    }

    /// gPTP time against avb-net's monotonic clock, as avb-stream's
    /// MediaClock takes it from an app: where it stood a moment ago and
    /// how fast it runs, as the domain's clock turns this computer's,
    /// while locked.
    pub fn line(&self) -> Option<GptpLine> {
        let (at, ticks) = self.paired();
        let monotonic = avb_net::clock::monotonic_now().checked_sub(at.elapsed())?;
        let gptp = self.gptp_at_ticks(ticks)?;
        let span = self.ticks(RATE_SPAN);
        let before = self.gptp_at_ticks(ticks.checked_sub(span)?)?;
        let rate = gptp.checked_sub(before)? as f64 / self.duration(span).as_nanos() as f64;
        Some(GptpLine {
            monotonic: i64::try_from(monotonic.as_nanos()).ok()?,
            gptp: i64::try_from(gptp).ok()?,
            rate,
            grandmaster: self.grandmaster().unwrap_or(0),
        })
    }

    /// When gPTP time `gptp` comes on this computer's clock, while locked.
    pub fn instant_at(&self, gptp: u64) -> Option<Instant> {
        if !self.locked() {
            return None;
        }
        // SAFETY: TSClock's conversion, domain nanoseconds to ticks.
        let ticks: u64 =
            unsafe { msg_send![&*self.clock, convertFromDomainToMachAbsoluteTime: gptp] };
        if ticks == 0 {
            return None;
        }
        let (now, now_ticks) = self.paired();
        Some(if ticks >= now_ticks {
            now + self.duration(ticks - now_ticks)
        } else {
            now.checked_sub(self.duration(now_ticks - ticks))?
        })
    }

    fn gptp_at_ticks(&self, ticks: u64) -> Option<u64> {
        if !self.locked() {
            return None;
        }
        let mut grandmaster = 0u64;
        let mut port = 0u16;
        // SAFETY: TSgPTPClock's conversion, which also gives the
        // grandmaster and port it used.
        let gptp: u64 = unsafe {
            msg_send![
                &*self.clock,
                convertFromMachAbsoluteToDomainTime: ticks,
                grandmasterUsed: &mut grandmaster,
                portNumber: &mut port
            ]
        };
        (gptp != 0 && grandmaster != 0).then_some(gptp)
    }

    /// This computer's clock now, as an Instant and in ticks, read
    /// together: Rust's Instant on a Mac counts mach_absolute_time.
    fn paired(&self) -> (Instant, u64) {
        let now = Instant::now();
        // SAFETY: it reads the clock.
        (now, unsafe { mach_absolute_time() })
    }

    fn ticks(&self, span: Duration) -> u64 {
        let nanos = u64::try_from(span.as_nanos()).unwrap_or(u64::MAX);
        u64::try_from(u128::from(nanos) * u128::from(self.denom) / u128::from(self.numer))
            .unwrap_or(u64::MAX)
    }

    fn duration(&self, ticks: u64) -> Duration {
        let nanos = u128::from(ticks) * u128::from(self.numer) / u128::from(self.denom);
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }
}

/// gPTP time as macOS keeps it on the port, for avb-stream's streams to
/// time their pictures by: the monotonic clock alone while it follows no
/// grandmaster.
pub(crate) fn media_clock() -> MediaClock {
    MediaClock::from_line(|| TimeSync::shared()?.line())
}
