//! Waking an app as one of the daemon's inputs starts listening, or a
//! listener first gets ready for a video output, whose app sends it, so
//! the app needs no start at login (the user, 2026-12-02, "wake plaa on
//! connect"): the stream's `wake` names it, `"dbus:<name>"` or
//! `"unit:<name>.service"`. Once per listening start or first listener,
//! no more than once every [`COOLDOWN`] for a stream, and with a journal
//! line.
//!
//! - **D-Bus:** the app owning the name on the session bus, started by
//!   the bus where it isn't running, is asked for its "avb-connected"
//!   action (`org.freedesktop.Application.ActivateAction`), at the object
//!   path made from the name. An app already following the bindings does
//!   nothing more; one the bus started shows the stream bound.
//! - **A unit:** `systemctl --user start` of it, for an app with no D-Bus
//!   activation.
//!
//! Nothing in the setting reaches a shell: each is checked to be a bus
//! name or a unit name, and passed as one argument.

use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The least time between two wakes from one input.
pub const COOLDOWN: Duration = Duration::from_secs(10);

/// The action a woken app is asked for.
pub const ACTION: &str = "avb-connected";

/// What an input wakes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Wake {
    /// The app owning this name on the session bus.
    DBus(String),
    /// This user unit.
    Unit(String),
}

impl Wake {
    /// `"dbus:<name>"` or `"unit:<name>.service"`, as an input's `wake`
    /// says it; none for anything else, or a name that isn't one.
    pub fn parse(text: &str) -> Option<Wake> {
        if let Some(name) = text.strip_prefix("dbus:") {
            is_bus_name(name).then(|| Wake::DBus(name.to_owned()))
        } else if let Some(unit) = text.strip_prefix("unit:") {
            is_unit_name(unit).then(|| Wake::Unit(unit.to_owned()))
        } else {
            None
        }
    }

    /// The program and arguments that wake it.
    pub fn command(&self) -> (&'static str, Vec<String>) {
        let strings = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect();
        match self {
            Wake::DBus(name) => (
                "busctl",
                strings(&[
                    "--user",
                    "--timeout=5",
                    "call",
                    name,
                    &object_path(name),
                    "org.freedesktop.Application",
                    "ActivateAction",
                    "sava{sv}",
                    ACTION,
                    "0",
                    "0",
                ]),
            ),
            Wake::Unit(unit) => (
                "systemctl",
                strings(&["--user", "start", "--no-block", unit]),
            ),
        }
    }
}

/// The object path the freedesktop Application spec makes from a bus
/// name: a slash, then the name with each dot a slash and each dash an
/// underscore.
pub fn object_path(name: &str) -> String {
    format!("/{}", name.replace('.', "/").replace('-', "_"))
}

/// A well-known D-Bus name: two or more elements joined by dots, each of
/// letters, digits, `_` and `-`, not starting with a digit; 255 octets
/// at most.
fn is_bus_name(name: &str) -> bool {
    let elements: Vec<&str> = name.split('.').collect();
    name.len() <= 255
        && elements.len() >= 2
        && elements.iter().all(|element| {
            element
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == '-')
                && element
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
        && !name.starts_with('-')
}

/// A service unit's name: letters, digits and `:_.@-`, not starting with
/// a dash, ending in `.service`.
fn is_unit_name(unit: &str) -> bool {
    unit.len() > ".service".len()
        && unit.len() <= 255
        && unit.ends_with(".service")
        && !unit.starts_with('-')
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ":_.@-".contains(c))
}

/// When each stream last woke its app, and which apps' wakes are failing,
/// so a failure is said once until a wake works again.
#[derive(Default)]
pub struct Waker {
    last: HashMap<(usize, u16, bool), Instant>,
    failing: Arc<Mutex<HashSet<Wake>>>,
}

impl Waker {
    /// Whether a stream may wake its app at `now`, as its endpoint, index
    /// and whether it is an output say it: not within [`COOLDOWN`] of its
    /// last; noted as its last if so.
    pub fn due(&mut self, stream: (usize, u16, bool), now: Instant) -> bool {
        let due = self
            .last
            .get(&stream)
            .is_none_or(|last| now.duration_since(*last) >= COOLDOWN);
        if due {
            self.last.insert(stream, now);
        }
        due
    }

    /// Wakes `wake` on a thread of its own, which only says a failure.
    pub fn wake(&self, wake: Wake, said: String) {
        let failing = self.failing.clone();
        let unspawned = said.clone();
        let spawned = std::thread::Builder::new()
            .name("wake".into())
            .spawn(move || {
                let (program, args) = wake.command();
                let result = Command::new(program)
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .output();
                let failure = match result {
                    Ok(output) if output.status.success() => None,
                    Ok(output) => Some(
                        String::from_utf8_lossy(&output.stderr)
                            .lines()
                            .next()
                            .unwrap_or("no reason")
                            .trim()
                            .to_owned(),
                    ),
                    Err(error) => Some(format!("{program}: {error}")),
                };
                let mut failing = failing.lock().unwrap_or_else(PoisonError::into_inner);
                match failure {
                    None => {
                        failing.remove(&wake);
                    }
                    Some(reason) => {
                        if failing.insert(wake) {
                            println!("{said}: could not wake it: {reason}");
                        }
                    }
                }
            });
        if let Err(error) = spawned {
            println!("{unspawned}: could not wake it: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_is_a_bus_name_or_a_service() {
        assert_eq!(
            Wake::parse("dbus:run.plaa"),
            Some(Wake::DBus("run.plaa".into()))
        );
        assert_eq!(
            Wake::parse("dbus:run.plaa.Devel"),
            Some(Wake::DBus("run.plaa.Devel".into()))
        );
        assert_eq!(
            Wake::parse("unit:plaa@enp5s0.service"),
            Some(Wake::Unit("plaa@enp5s0.service".into()))
        );
        for bad in [
            "run.plaa",
            "dbus:plaa",
            "dbus:run..plaa",
            "dbus:-run.plaa",
            "dbus:run.9plaa",
            "dbus:run.plaa; rm -rf /",
            "unit:plaa",
            "unit:--now.service",
            "unit:plaa service.service",
            "",
        ] {
            assert_eq!(Wake::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_bus_name_makes_its_object_path() {
        assert_eq!(object_path("run.plaa"), "/run/plaa");
        assert_eq!(object_path("org.example.my-app"), "/org/example/my_app");
    }

    #[test]
    fn the_commands_ask_for_the_action_or_start_the_unit() {
        let (program, args) = Wake::DBus("run.plaa".into()).command();
        assert_eq!(program, "busctl");
        assert_eq!(
            args,
            [
                "--user",
                "--timeout=5",
                "call",
                "run.plaa",
                "/run/plaa",
                "org.freedesktop.Application",
                "ActivateAction",
                "sava{sv}",
                "avb-connected",
                "0",
                "0"
            ]
        );
        let (program, args) = Wake::Unit("plaa.service".into()).command();
        assert_eq!(program, "systemctl");
        assert_eq!(args, ["--user", "start", "--no-block", "plaa.service"]);
    }

    #[test]
    fn a_stream_wakes_no_more_than_once_a_cooldown() {
        let mut waker = Waker::default();
        let start = Instant::now();
        assert!(waker.due((0, 5, false), start));
        assert!(!waker.due((0, 5, false), start + Duration::from_secs(9)));
        assert!(
            waker.due((0, 1, false), start + Duration::from_secs(9)),
            "another input"
        );
        assert!(
            waker.due((0, 5, true), start + Duration::from_secs(9)),
            "the output of the same index"
        );
        assert!(waker.due((0, 5, false), start + COOLDOWN));
    }
}
