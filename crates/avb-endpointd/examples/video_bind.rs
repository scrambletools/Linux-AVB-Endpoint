//! A video input's bind end to end, for scripts/smoke/video.sh: through
//! the second daemon's app socket, binds its video input to the first's
//! talker, as any controller's CONNECT_RX would, and checks that the
//! input listens and its Listener declaration starts the talker; that
//! the binding reads back and is kept in the configuration; then unbinds
//! it, and checks that the talker stops and no binding stays.
//!
//!   video_bind <sockets' folder> <the first's entity ID> <configurations' folder>
//!
//! On v0, instance 1 has an audio output, "Out", the talker; on v1,
//! instance 1 a video input, "Video", its only input. The talker's
//! frames are audio, which the video input's counting leaves out: the
//! reservation is what is tried here.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use avb_endpointd::ring::{App, Remote, StreamRef};
use avb_endpointd::status;

const VIDEO: StreamRef = StreamRef {
    instance: 1,
    index: 0,
};

fn main() {
    let mut args = std::env::args().skip(1);
    let folder = PathBuf::from(args.next().expect("the sockets' folder"));
    let talker = args.next().expect("the first's entity ID");
    let talker = u64::from_str_radix(talker.trim_start_matches("0x"), 16).expect("an entity ID");
    let config = PathBuf::from(args.next().expect("the configurations' folder"));
    if let Err(message) = check(&folder, talker, &config.join("v1.toml")) {
        println!("FAIL: {message}");
        std::process::exit(1);
    }
}

/// Tries `connect` until it works, 20 s at most, as the daemons start.
fn connected(path: &Path) -> Result<App, String> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match App::connect_at(path) {
            Ok(app) => return Ok(app),
            Err(error) if Instant::now() > until => return Err(error.to_string()),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// The state `interface`'s daemon gives the stream named `name`, and
/// whether it says it is video.
fn state(interface: &str, name: &str) -> Option<(String, bool)> {
    let status = status::read(interface)?;
    status
        .endpoints
        .iter()
        .flat_map(|endpoint| &endpoint.streams)
        .find(|stream| stream.name == name)
        .map(|stream| (stream.state.clone(), stream.video))
}

/// Waits up to `seconds` for the stream's state to be `wanted`, as the
/// status is written every 2 s.
fn becomes(interface: &str, name: &str, wanted: &str, seconds: u64) -> Result<(), String> {
    let until = Instant::now() + Duration::from_secs(seconds);
    loop {
        let now = state(interface, name);
        if now.as_ref().is_some_and(|(state, _)| state == wanted) {
            return Ok(());
        }
        if Instant::now() > until {
            return Err(format!("{interface}'s {name} is {now:?}, not {wanted}"));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn check(folder: &Path, talker: u64, config: &Path) -> Result<(), String> {
    let app = connected(&folder.join("v1.app"))?;
    becomes("v0", "Out", "waiting", 20)?;
    match state("v1", "Video") {
        Some((_, true)) => {}
        other => return Err(format!("v1's Video is no video input: {other:?}")),
    }
    let remote = Remote {
        entity: talker,
        index: 0,
    };
    app.bind(false, VIDEO, remote, None)
        .map_err(|error| format!("binding the video input: {error:?}"))?;
    println!("bound v1's Video to {talker:#018x} output 0");
    let bound = app
        .bound(false, VIDEO)
        .map_err(|error| format!("reading the binding: {error:?}"))?;
    if bound != Some(remote) {
        return Err(format!("the binding reads back as {bound:?}"));
    }
    // The talker's advertisement starts the input listening, and its
    // Listener Ready the talker streaming.
    becomes("v1", "Video", "listening", 10)?;
    becomes("v0", "Out", "streaming", 10)?;
    println!("the video input listens, and its Listener Ready started the talker");
    let text = std::fs::read_to_string(config).map_err(|error| error.to_string())?;
    if !text.lines().any(|line| line.starts_with("bound = ")) {
        return Err(format!("v1's configuration keeps no binding:\n{text}"));
    }
    if !text.contains("video = true") {
        return Err(format!("v1's configuration lost its video input:\n{text}"));
    }

    app.unbind(false, VIDEO, remote)
        .map_err(|error| format!("unbinding: {error:?}"))?;
    becomes("v1", "Video", "unbound", 10)?;
    becomes("v0", "Out", "waiting", 10)?;
    println!("unbound: the input stopped, and its Listener withdrawn stopped the talker");
    Ok(())
}
