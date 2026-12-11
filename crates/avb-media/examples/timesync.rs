//! Reads a Mac's gPTP time through TimeSync as plaa does, ten times a
//! tenth of a second apart: whether it is locked, the grandmaster, gPTP
//! time now, and how far a time taken there and back lands from where it
//! started:
//!
//! `cargo run -p avb-media --example timesync`
//!
//! Elsewhere than on a Mac it says there is nothing to read.

fn main() {
    #[cfg(target_os = "macos")]
    {
        use std::time::{Duration, Instant};

        let Some(clock) = avb_media::timesync::TimeSync::open() else {
            println!("no AVB domain clock: AVB is off on every port, or TimeSync is not there");
            return;
        };
        for _ in 0..10 {
            let at = Instant::now();
            let gptp = clock.gptp_at(at);
            let back = gptp.and_then(|gptp| clock.instant_at(gptp));
            let error = back.map(|back| {
                if back >= at {
                    (back - at).as_nanos() as i128
                } else {
                    -((at - back).as_nanos() as i128)
                }
            });
            println!(
                "locked {}, grandmaster {}, gPTP {}, there and back {} ns",
                clock.locked(),
                clock
                    .grandmaster()
                    .map_or("none".into(), |identity| format!("{identity:016x}")),
                gptp.map_or("none".into(), |gptp| format!(
                    "{}.{:09}",
                    gptp / 1_000_000_000,
                    gptp % 1_000_000_000
                )),
                error.map_or("none".into(), |error| error.to_string()),
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(not(target_os = "macos"))]
    println!("TimeSync is a Mac's: nothing to read here");
}
