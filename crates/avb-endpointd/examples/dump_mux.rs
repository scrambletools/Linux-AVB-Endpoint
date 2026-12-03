//! A video dump's pictures as they came, put in the clip a dump now
//! writes: H.264 in MP4, MJPEG in Matroska, each picture at the time it
//! shows, from the dump's `.csv`. For dumps made before the daemon wrote
//! clips, which a player shows at a pace it guesses.
//!
//!   dump_mux <dump.h264 | dump.mjpeg> [times.csv] [clip.mp4 | clip.mkv]
//!
//! The times are the dump's `.csv` beside it where none is given, and the
//! clip goes beside it, `.mp4` or `.mkv`, where none is given; an existing
//! clip is never written over. Each picture is as many octets as its line
//! says, and shows at its presentation time, its arrival plus `due_in_ms`,
//! or at its arrival where the line has none.

use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};

use avb_endpointd::mux::Container;
use avb_endpointd::mux::mkv::Mkv;
use avb_endpointd::mux::mp4::Mp4;

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let Some(raw) = args.first() else {
        eprintln!("usage: dump_mux <dump.h264 | dump.mjpeg> [times.csv] [clip.mp4 | clip.mkv]");
        std::process::exit(2);
    };
    match run(raw, args.get(1), args.get(2)) {
        Ok(said) => println!("{said}"),
        Err(message) => {
            eprintln!("dump_mux: {message}");
            std::process::exit(1);
        }
    }
}

/// A picture's line: its size, whether it is a key picture, and when it
/// shows, in nanoseconds since the Unix epoch.
struct Line {
    bytes: usize,
    key: bool,
    shows: i128,
}

fn lines(csv: &str) -> Result<Vec<Line>, String> {
    let mut rows = csv.lines();
    let header: Vec<&str> = rows.next().ok_or("an empty .csv")?.split(',').collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|column| *column == name)
            .ok_or(format!("no {name} column"))
    };
    let (arrival, due_in, bytes, key) = (
        column("arrival_utc_ns")?,
        column("due_in_ms")?,
        column("bytes")?,
        column("key")?,
    );
    rows.enumerate()
        .filter(|(_, row)| !row.trim().is_empty())
        .map(|(at, row)| {
            let fields: Vec<&str> = row.split(',').collect();
            let field = |index: usize| fields.get(index).copied().unwrap_or("");
            let bad = |what: &str| format!("line {}: {what}", at + 2);
            let arrived: i128 = field(arrival).parse().map_err(|_| bad("arrival"))?;
            let shows = match field(due_in) {
                "" => arrived,
                due => {
                    let due: f64 = due.parse().map_err(|_| bad("due_in_ms"))?;
                    arrived + (due * 1_000_000.0).round() as i128
                }
            };
            Ok(Line {
                bytes: field(bytes).parse().map_err(|_| bad("bytes"))?,
                key: field(key) == "1",
                shows,
            })
        })
        .collect()
}

fn run(raw: &Path, csv: Option<&PathBuf>, clip: Option<&PathBuf>) -> Result<String, String> {
    let h264 = match raw.extension().and_then(|extension| extension.to_str()) {
        Some("h264") => true,
        Some("mjpeg") => false,
        _ => return Err(format!("{}: neither .h264 nor .mjpeg", raw.display())),
    };
    let csv = csv.cloned().unwrap_or_else(|| raw.with_extension("csv"));
    let clip = clip
        .cloned()
        .unwrap_or_else(|| raw.with_extension(if h264 { "mp4" } else { "mkv" }));
    let read =
        |path: &Path| std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()));
    let times =
        String::from_utf8(read(&csv)?).map_err(|_| format!("{}: not text", csv.display()))?;
    let lines = lines(&times)?;
    let mut data = Vec::new();
    File::open(raw)
        .and_then(|mut file| file.read_to_end(&mut data))
        .map_err(|error| format!("{}: {error}", raw.display()))?;
    let total: usize = lines.iter().map(|line| line.bytes).sum();
    if total != data.len() {
        return Err(format!(
            "{} has {} octets, but its .csv says {total}",
            raw.display(),
            data.len()
        ));
    }
    let out = File::options()
        .write(true)
        .read(true)
        .create_new(true)
        .open(&clip)
        .map_err(|error| format!("{}: {error}", clip.display()))?;
    let out = BufWriter::new(out);
    let mut container: Box<dyn Container> = if h264 {
        Box::new(Mp4::new(out))
    } else {
        Box::new(Mkv::new(out))
    };
    let origin = lines.first().map_or(0, |line| line.shows);
    let (mut at, mut taken) = (0, 0);
    for line in &lines {
        let picture = &data[at..at + line.bytes];
        at += line.bytes;
        let shows = (line.shows - origin) as i64;
        if container
            .picture(picture, line.key, shows)
            .map_err(|error| format!("{}: {error}", clip.display()))?
        {
            taken += 1;
        }
    }
    container
        .finish()
        .map_err(|error| format!("{}: {error}", clip.display()))?;
    let length = lines.last().map_or(0, |line| line.shows - origin) as f64 / 1e9;
    Ok(format!(
        "{}: {taken} of {} pictures over {length:.2} s",
        clip.display(),
        lines.len()
    ))
}
