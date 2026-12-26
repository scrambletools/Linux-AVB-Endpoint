//! What the port's SR classes reserve, told to `avb-shaper@<interface>`,
//! which shapes each class to it in the kernel (AVB Core 3.4). That
//! service is off until someone enables it, and without it the classes go
//! unshaped.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How often the service is looked for, and told again in case something else changed the queues.
const AGAIN: Duration = Duration::from_secs(5);
/// The longest the daemon waits for its answer.
const ANSWER: Duration = Duration::from_millis(250);

/// What an SR class's streams reserve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Class {
    pub priority: u8,
    /// Octets a second, with everything a frame takes on the wire.
    pub octets: u64,
    pub frames: u64,
}

impl Class {
    /// Adds a stream of `frames` a second, each `octets` on the wire.
    pub fn add(&mut self, octets: u64, frames: u64) {
        self.octets += octets * frames;
        self.frames += frames;
    }
}

/// Whether going from `before` to `now` takes a class more bandwidth or another priority.
fn grows(before: [Class; 2], now: [Class; 2]) -> bool {
    before.iter().zip(&now).any(|(before, now)| {
        now.octets > before.octets || (now.octets > 0 && now.priority != before.priority)
    })
}

/// The most of each class in both, on the newer's priority.
fn most(before: [Class; 2], now: [Class; 2]) -> [Class; 2] {
    std::array::from_fn(|at| {
        if before[at].octets > now[at].octets {
            Class {
                priority: now[at].priority,
                ..before[at]
            }
        } else {
            now[at]
        }
    })
}

fn line(classes: [Class; 2]) -> String {
    let [a, b] =
        classes.map(|class| format!("{}:{}:{}", class.priority, class.octets, class.frames));
    format!("{a} {b}\n")
}

/// What to log of the service.
#[derive(Debug, PartialEq, Eq)]
pub enum Said {
    Found,
    Gone,
    Refused(String),
}

pub struct Shaper {
    path: PathBuf,
    service: Option<UnixStream>,
    asked: [Class; 2],
    refused: Option<String>,
    told_at: Option<Instant>,
}

impl Shaper {
    pub fn new(interface: &str) -> Self {
        Self::at(format!("/run/avb-shaper/{interface}/socket").into())
    }

    fn at(path: PathBuf) -> Self {
        Self {
            path,
            service: None,
            asked: Default::default(),
            refused: None,
            told_at: None,
        }
    }

    /// Whether there is a service to tell, or it is time to look for one.
    pub fn listens(&self) -> bool {
        self.service.is_some() || self.due()
    }

    fn due(&self) -> bool {
        self.told_at.is_none_or(|at| at.elapsed() >= AGAIN)
    }

    /// Raises the classes to `now` before a stream starts; what shrinks waits for [`Self::settle`].
    pub fn raise(&mut self, now: [Class; 2]) -> Option<Said> {
        if grows(self.asked, now) {
            self.tell(most(self.asked, now))
        } else {
            None
        }
    }

    /// Tells the service what the classes reserve, where it changed or it is time again.
    pub fn settle(&mut self, now: [Class; 2]) -> Option<Said> {
        if self.asked != now || self.due() {
            self.tell(now)
        } else {
            None
        }
    }

    fn tell(&mut self, classes: [Class; 2]) -> Option<Said> {
        if self.service.is_none() && !self.due() {
            return None;
        }
        self.told_at = Some(Instant::now());
        let found = self.service.is_none();
        if found {
            self.service = Some(UnixStream::connect(&self.path).ok()?);
        }
        match self.ask(&line(classes)) {
            Ok(answer) => {
                self.asked = classes;
                let refused = answer.strip_prefix("refused ").map(str::to_owned);
                let news = refused.is_some() && refused != self.refused;
                self.refused = refused;
                match &self.refused {
                    Some(why) if news => Some(Said::Refused(why.clone())),
                    _ => found.then_some(Said::Found),
                }
            }
            Err(_) => {
                self.service = None;
                self.asked = Default::default();
                self.refused = None;
                (!found).then_some(Said::Gone)
            }
        }
    }

    fn ask(&mut self, line: &str) -> io::Result<String> {
        let service = self.service.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        service.set_write_timeout(Some(ANSWER))?;
        service.set_read_timeout(Some(ANSWER))?;
        service.write_all(line.as_bytes())?;
        let mut answer = Vec::new();
        let mut part = [0; 256];
        while !answer.ends_with(b"\n") {
            match service.read(&mut part)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                read if answer.len() + read <= 4096 => answer.extend_from_slice(&part[..read]),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(String::from_utf8_lossy(&answer).trim_end().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn class(priority: u8, octets: u64, frames: u64) -> Class {
        Class {
            priority,
            octets,
            frames,
        }
    }

    #[test]
    fn a_class_adds_up_its_streams() {
        let mut audio = class(3, 0, 0);
        audio.add(267, 8000);
        audio.add(100, 8000);
        assert_eq!(audio, class(3, 367 * 8000, 16000));
        assert_eq!(line([audio, class(2, 0, 0)]), "3:2936000:16000 2:0:0\n");
    }

    /// One stream starting as another stops keeps both rates until the first settles.
    #[test]
    fn a_raise_never_lowers_a_class() {
        let before = [class(3, 500, 5), class(2, 0, 0)];
        let now = [class(3, 100, 1), class(2, 300, 3)];
        assert!(grows(before, now));
        assert_eq!(most(before, now), [class(3, 500, 5), class(2, 300, 3)]);
        assert!(!grows(before, [class(3, 100, 1), class(2, 0, 0)]));
        assert!(grows(before, [class(4, 500, 5), class(2, 0, 0)]));
        assert!(!grows(before, [class(3, 500, 5), class(5, 0, 0)]));
    }

    #[test]
    fn the_service_is_told_and_its_refusal_said_once() {
        let folder = std::env::temp_dir().join(format!("avb-shaper-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("socket");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let service = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut heard = Vec::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for answer in ["ok\n", "refused too much\n", "refused too much\n"] {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                heard.push(line);
                stream.write_all(answer.as_bytes()).unwrap();
            }
            heard
        });
        let mut shaper = Shaper::at(path);
        let none = [class(3, 0, 0), class(2, 0, 0)];
        let one = [class(3, 800, 8), class(2, 0, 0)];
        let two = [class(3, 1600, 16), class(2, 0, 0)];
        assert_eq!(shaper.settle(none), Some(Said::Found));
        assert_eq!(shaper.settle(none), None);
        assert_eq!(
            shaper.raise(one),
            Some(Said::Refused("too much".to_owned()))
        );
        assert_eq!(shaper.raise(two), None);
        assert_eq!(
            service.join().unwrap(),
            ["3:0:0 2:0:0\n", "3:800:8 2:0:0\n", "3:1600:16 2:0:0\n"]
        );
        assert_eq!(shaper.settle(one), Some(Said::Gone));
        assert_eq!(shaper.raise(two), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn without_a_service_nothing_is_said() {
        let mut shaper = Shaper::at("/nonexistent/avb-shaper/socket".into());
        assert!(shaper.listens());
        assert_eq!(shaper.raise([class(3, 800, 8), class(2, 0, 0)]), None);
        assert!(!shaper.listens());
    }
}
