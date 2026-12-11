//! An app's own entity and the network, end to end, for
//! scripts/smoke/app.sh: through the first daemon's app socket, asks for
//! lanears' entity of four rooms, attaches its rings, asks again, finds
//! the second daemon's entity listed and watched, and removes its own.
//!
//!   app_entity <sockets' folder> <the second's entity ID> <configurations' folder>

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use avb_endpointd::ring::{App, AppStream, Error, NetEvent, StreamKind};

fn main() {
    let mut args = std::env::args().skip(1);
    let folder = PathBuf::from(args.next().expect("the sockets' folder"));
    let room = args.next().expect("the second's entity ID");
    let room = u64::from_str_radix(room.trim_start_matches("0x"), 16).expect("an entity ID");
    let config = PathBuf::from(args.next().expect("the configurations' folder"));
    if let Err(message) = check(&folder, room, &config.join("v0.toml")) {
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

fn rooms() -> Vec<AppStream> {
    (1..=4)
        .flat_map(|room| {
            [false, true].map(|out| AppStream {
                out,
                name: format!("Room {room} {}", if out { "speaker" } else { "mic" }),
                channels: 2,
                format: None,
                ring_frames: out.then_some(65536),
            })
        })
        .collect()
}

fn check(folder: &Path, room: u64, config: &Path) -> Result<(), String> {
    let app = connected(&folder.join("v0.app"))?;
    let asked = Instant::now();
    let entity = app
        .entity("lanears", "lanears", &rooms())
        .map_err(|error| format!("the entity: {error}"))?;
    println!("entity {entity:?} in {:?}", asked.elapsed());
    if entity.inputs.len() != 4 || entity.outputs.len() != 4 {
        return Err(format!("4 inputs and 4 outputs asked, got {entity:?}"));
    }
    if (entity.entity_id >> 24) & 0xff != u64::from(entity.instance) {
        return Err(format!(
            "entity ID {:#018x} for instance {}",
            entity.entity_id, entity.instance
        ));
    }
    let _speaker = app
        .outbound(entity.outputs[3])
        .map_err(|error| format!("Room 4 speaker's ring: {error}"))?;
    let _mic = app
        .inbound(entity.inputs[0])
        .map_err(|error| format!("Room 1 mic's ring: {error}"))?;
    let file = std::fs::read_to_string(config).map_err(|error| error.to_string())?;
    if !file.contains("app = \"lanears\"") || !file.contains("Room 4 speaker") {
        return Err(format!("the file has no lanears entity:\n{file}"));
    }
    let again = app
        .entity("lanears", "lanears", &rooms())
        .map_err(|error| format!("the entity again: {error}"))?;
    if again != entity {
        return Err(format!("asked again, {again:?}"));
    }
    if std::fs::read_to_string(config).ok().as_deref() != Some(file.as_str()) {
        return Err("asking again changed the file".into());
    }
    let listed = app
        .entities()
        .map_err(|error| format!("the network: {error}"))?;
    let found = listed.iter().find(|entity| entity.entity_id == room);
    let Some(found) = found else {
        return Err(format!("{room:#018x} not listed: {listed:?}"));
    };
    let speaker = found.inputs.iter().find(|stream| stream.name == "Speaker");
    if found.here
        || found.name != "Room"
        || speaker.is_none_or(|stream| stream.kind != StreamKind::Audio || stream.channels != 2)
    {
        return Err(format!("the second's entity as listed: {found:?}"));
    }
    println!(
        "listed {} entities, the second's {:?}",
        listed.len(),
        found.name
    );
    let mut watch = app.watch().map_err(|error| format!("the watch: {error}"))?;
    let until = Instant::now() + Duration::from_secs(5);
    let mut heard = false;
    while !heard && Instant::now() < until {
        match watch.try_event() {
            Ok(Some(NetEvent::Arrived(arrived))) => heard = arrived.entity_id == room,
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(format!("the watch: {error}")),
        }
    }
    if !heard {
        return Err("the watch told no arrival of the second's entity".into());
    }
    app.remove_entity("lanears")
        .map_err(|error| format!("removing it: {error}"))?;
    match app.remove_entity("lanears") {
        Err(Error::Refused(_)) => {}
        other => return Err(format!("removing it again: {other:?}")),
    }
    std::thread::sleep(Duration::from_millis(500));
    let file = std::fs::read_to_string(config).map_err(|error| error.to_string())?;
    if file.contains("lanears") {
        return Err(format!("the file still has lanears:\n{file}"));
    }
    println!("ok");
    Ok(())
}
