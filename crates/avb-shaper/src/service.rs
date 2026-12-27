//! The service: takes programs' lines on a socket and shapes as the last
//! program to send one asks.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};

use crate::queues::Queues;
use crate::request::Request;

const MOST_PROGRAMS: usize = 8;
const LONGEST_LINE: u64 = 128;

enum Event {
    Asked(u64, String, UnixStream),
    Closed(u64),
}

pub fn socket_path(interface: &str) -> String {
    format!("/run/avb-shaper/{interface}/socket")
}

pub fn run(interface: &str) -> Result<(), String> {
    let path = socket_path(interface);
    let failed = |error: std::io::Error| format!("{path}: {error}");
    if let Some(folder) = Path::new(&path).parent() {
        std::fs::create_dir_all(folder).map_err(failed)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(failed)?;
    // Any program here may ask, as any may open raw sockets through avb-netraw.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).map_err(failed)?;
    let (events, heard) = mpsc::channel();
    std::thread::spawn(move || accept(&listener, &events));

    let mut queues = Queues::new(interface.to_owned());
    let mut follows: Option<u64> = None;
    let mut said = String::new();
    println!("{interface}: ready to shape its SR classes");
    for event in heard {
        match event {
            Event::Asked(program, line, mut writer) => {
                follows = Some(program);
                let answer = match shape(&mut queues, &line) {
                    Ok(what) => {
                        tell(interface, &mut said, what);
                        "ok\n".to_owned()
                    }
                    Err(why) => {
                        queues.release();
                        tell(interface, &mut said, format!("unshaped: {why}"));
                        format!("refused {}\n", why.replace('\n', " "))
                    }
                };
                let _ = writer.write_all(answer.as_bytes());
            }
            Event::Closed(program) if follows == Some(program) => {
                follows = None;
                queues.release();
                tell(interface, &mut said, "nothing reserved".to_owned());
            }
            Event::Closed(_) => {}
        }
    }
    Err("no longer takes programs".to_owned())
}

/// Logs what the classes are at, where it changed.
fn tell(interface: &str, said: &mut String, what: String) {
    if *said != what {
        println!("{interface}: {what}");
        *said = what;
    }
}

fn shape(queues: &mut Queues, line: &str) -> Result<String, String> {
    let request = Request::parse(line).ok_or("not a line it knows")?;
    if !request.reserves() {
        // The bands stay for the next stream, and need no speed.
        queues.release();
        return Ok("nothing reserved".to_owned());
    }
    let speed = queues.speed().ok_or("the link says no speed")?;
    if let Some(why) = request.refusal(speed) {
        return Err(why);
    }
    queues.apply(request, speed)?;
    let rates = request.rates(speed);
    let what: Vec<String> = request
        .classes
        .iter()
        .zip(rates)
        .zip(["A", "B"])
        .filter(|((class, _), _)| class.reserves())
        .map(|((class, rate), name)| {
            format!(
                "class {name} at {} kbit/s on priority {}",
                rate.bits.div_ceil(1000),
                class.priority
            )
        })
        .collect();
    Ok(what.join(", "))
}

fn accept(listener: &UnixListener, events: &Sender<Event>) {
    let programs = Arc::new(AtomicUsize::new(0));
    for (program, stream) in (0..).zip(listener.incoming()) {
        let Ok(stream) = stream else {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        };
        if programs.fetch_add(1, Ordering::Relaxed) >= MOST_PROGRAMS {
            programs.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let (events, programs) = (events.clone(), programs.clone());
        std::thread::spawn(move || {
            hear(program, stream, &events);
            programs.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// Passes on a program's lines until it closes, or sends one too long.
fn hear(program: u64, stream: UnixStream, events: &Sender<Event>) {
    let mut reader = BufReader::new(&stream);
    loop {
        let mut line = String::new();
        let read = reader.by_ref().take(LONGEST_LINE).read_line(&mut line);
        if !matches!(read, Ok(1..)) || !line.ends_with('\n') {
            break;
        }
        let Ok(writer) = stream.try_clone() else {
            break;
        };
        // A program that never reads its answers must not hold the service up.
        let _ = writer.set_write_timeout(Some(std::time::Duration::from_millis(100)));
        if events.send(Event::Asked(program, line, writer)).is_err() {
            return;
        }
    }
    let _ = events.send(Event::Closed(program));
}
