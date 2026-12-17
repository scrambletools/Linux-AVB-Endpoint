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
//! A call that rings an entity taking calls wakes its app the same way,
//! asking for its "avb-call" action with the call as the action's one
//! string (see [`call_parameter`]).
//!
//! Nothing in the setting, or from the network, reaches a shell: each is
//! checked to be a bus name or a unit name, and passed as one argument
//! after busctl's options have ended.

use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The least time between two wakes from one input.
pub const COOLDOWN: Duration = Duration::from_secs(10);

/// The action a woken app is asked for.
pub const ACTION: &str = "avb-connected";

/// The action an app is asked for as a call rings, with the call.
pub const CALL_ACTION: &str = "avb-call";

/// The platform data key that gives a ring's flags, a byte
/// (`atdecc::call::RingFlags`), which apps that don't know it pass over.
pub const RING_FLAGS: &str = "avb-ring-flags";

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
            Wake::DBus(name) => ("busctl", activate(name, ACTION, None, &[])),
            Wake::Unit(unit) => (
                "systemctl",
                strings(&["--user", "start", "--no-block", unit]),
            ),
        }
    }
}

/// busctl's arguments asking the app owning `name` for `action`, with
/// `parameter` as its one string where given. `--` ends the options, so
/// no argument after it is taken for one.
fn activate(
    name: &str,
    action: &str,
    parameter: Option<&str>,
    platform_data: &[(&str, u8)],
) -> Vec<String> {
    let mut args = [
        "--user",
        "--timeout=5",
        "--",
        "call",
        name,
        &object_path(name),
        "org.freedesktop.Application",
        "ActivateAction",
        "sava{sv}",
        action,
    ]
    .map(str::to_owned)
    .to_vec();
    match parameter {
        Some(parameter) => args.extend(["1".into(), "s".into(), parameter.to_owned()]),
        None => args.push("0".into()),
    }
    args.push(platform_data.len().to_string());
    for (key, value) in platform_data {
        args.extend([(*key).to_owned(), "y".into(), value.to_string()]);
    }
    args
}

/// The string an app's "avb-call" action is given as a call rings:
/// `<interface>:<controller>:<call_id>:<MAC>:<name>`, the caller's
/// controller entity ID and the call's ID each 16 hex digits, the MAC its
/// frames came from 12, and the caller's name last, which may hold `:`
/// as an interface name may not.
pub fn call_parameter(
    interface: &str,
    controller: u64,
    call_id: u64,
    source: [u8; 6],
    name: &str,
) -> String {
    let mac: String = source.iter().map(|octet| format!("{octet:02x}")).collect();
    format!("{interface}:{controller:016x}:{call_id:016x}:{mac}:{name}")
}

/// Whether an app shows calls at once: unknown until asked, or whether
/// its bus name has an owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppOpen {
    Unknown,
    Closed,
    Open,
}

/// Where an app's [`AppOpen`] is kept, as a thread finds it out, with
/// how many answers the bus has given, so a new one can be told, and
/// how many checks were asked, so one not yet answered can be.
#[derive(Debug, Clone)]
pub struct AppWatch {
    open: Arc<AtomicU8>,
    answers: Arc<AtomicU32>,
    asked: Arc<AtomicU32>,
}

/// The longest a check of the session bus runs before it is ended,
/// answering nothing known: past busctl's own two seconds, for a bus
/// that hangs before busctl's timeout begins.
const CHECK_LONGEST: Duration = Duration::from_secs(3);

impl Default for AppWatch {
    fn default() -> Self {
        AppWatch {
            open: Arc::new(AtomicU8::new(AppOpen::Unknown as u8)),
            answers: Arc::new(AtomicU32::new(0)),
            asked: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl AppWatch {
    pub fn get(&self) -> AppOpen {
        match self.open.load(Ordering::Acquire) {
            x if x == AppOpen::Open as u8 => AppOpen::Open,
            x if x == AppOpen::Closed as u8 => AppOpen::Closed,
            _ => AppOpen::Unknown,
        }
    }

    /// How many answers the bus has given: one more as each check ends.
    pub fn answers(&self) -> u32 {
        self.answers.load(Ordering::Acquire)
    }

    /// How many checks were asked: one more as each begins.
    pub fn asked(&self) -> u32 {
        self.asked.load(Ordering::Acquire)
    }

    /// Keeps `said` as the bus's latest answer, counting it.
    fn answer(open: &AtomicU8, answers: &AtomicU32, said: AppOpen) {
        open.store(said as u8, Ordering::Release);
        answers.fetch_add(1, Ordering::Release);
    }

    /// Keeps `said` as though a check was asked and the bus answered so.
    #[cfg(test)]
    pub fn answered(&self, said: AppOpen) {
        self.asked.fetch_add(1, Ordering::Release);
        AppWatch::answer(&self.open, &self.answers, said);
    }

    /// Counts a check as asked, with none run, as though the bus had not
    /// yet answered it.
    #[cfg(test)]
    pub fn ask(&self) {
        self.asked.fetch_add(1, Ordering::Release);
    }

    /// Asks the session bus on a thread of its own whether `name` has an
    /// owner, keeping the answer; unknown where the bus doesn't say, or
    /// not within [`CHECK_LONGEST`]. Whether it asked: not while the last
    /// check is still unanswered, so a bus that hangs gathers no threads.
    pub fn check(&self, name: &str) -> bool {
        if self.asked() > self.answers() {
            return false;
        }
        self.asked.fetch_add(1, Ordering::Release);
        let open = self.open.clone();
        let answers = self.answers.clone();
        let args = [
            "--user",
            "--timeout=2",
            "--",
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            "s",
            name,
        ]
        .map(str::to_owned);
        let spawned = std::thread::Builder::new()
            .name("app-open".into())
            .spawn(move || {
                let answer = Command::new("busctl")
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()
                    .and_then(|child| output_within(child, CHECK_LONGEST));
                let said = match answer.as_deref() {
                    Some("b true") => AppOpen::Open,
                    Some("b false") => AppOpen::Closed,
                    _ => AppOpen::Unknown,
                };
                AppWatch::answer(&open, &answers, said);
            });
        if spawned.is_err() {
            AppWatch::answer(&self.open, &self.answers, AppOpen::Unknown);
        }
        true
    }
}

/// Names that lost their owner, as the session bus's monitor said, until taken.
static NAMES_GONE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static MONITORING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the session bus's monitor of names changing owner, where it isn't running.
pub fn monitor_owners() {
    if MONITORING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("bus-monitor".into())
        .spawn(|| {
            let child = Command::new("busctl")
                .args([
                    "--user",
                    "monitor",
                    "--json=short",
                    "--match",
                    "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                if let Some(out) = child.stdout.take() {
                    use std::io::BufRead;
                    for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                        if let Some(name) = owner_lost(&line)
                            && let Ok(mut names) = NAMES_GONE.lock()
                        {
                            names.push(name);
                        }
                    }
                }
                let _ = child.wait();
            }
            MONITORING.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        MONITORING.store(false, Ordering::Release);
    }
}

/// The names that lost their owner since last taken.
pub fn names_gone() -> Vec<String> {
    NAMES_GONE
        .lock()
        .map(|mut names| std::mem::take(&mut *names))
        .unwrap_or_default()
}

/// The well-known name a NameOwnerChanged signal says lost its owner, from busctl's JSON of it.
fn owner_lost(line: &str) -> Option<String> {
    if !line.contains("\"NameOwnerChanged\"") {
        return None;
    }
    let data = &line[line.find("\"data\":[")? + 8..];
    let mut strings = data.split('"').skip(1).step_by(2);
    let (name, _, new) = (strings.next()?, strings.next()?, strings.next()?);
    (new.is_empty() && !name.starts_with(':')).then(|| name.to_owned())
}

/// What `child` wrote, trimmed, where it ended well within `longest`;
/// ended where it runs longer.
fn output_within(mut child: std::process::Child, longest: Duration) -> Option<String> {
    let until = Instant::now() + longest;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    std::io::Read::read_to_string(&mut stdout, &mut out).ok()?;
                }
                return status.success().then(|| out.trim().to_owned());
            }
            Ok(None) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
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
        let (program, args) = wake.command();
        self.run(wake, program, args, said);
    }

    /// Asks the app owning the bus name `name` for its "avb-call" action
    /// with `parameter`, and the Ring's `ring_flags` as the platform
    /// data's [`RING_FLAGS`], on a thread of its own, which only says a
    /// failure.
    pub fn ring(&self, name: &str, parameter: &str, ring_flags: u8, said: String) {
        let args = activate(
            name,
            CALL_ACTION,
            Some(parameter),
            &[(RING_FLAGS, ring_flags)],
        );
        self.run(Wake::DBus(name.to_owned()), "busctl", args, said);
    }

    fn run(&self, wake: Wake, program: &'static str, args: Vec<String>, said: String) {
        let failing = self.failing.clone();
        let unspawned = said.clone();
        let spawned = std::thread::Builder::new()
            .name("wake".into())
            .spawn(move || {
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

    /// A check's busctl is ended where it runs too long, answering
    /// nothing; only what one that ended well wrote is its answer.
    #[test]
    fn a_check_that_hangs_is_ended() {
        let run = |script: &str| {
            Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .spawn()
                .expect("sh")
        };
        let longest = Duration::from_secs(5);
        assert_eq!(
            output_within(run("echo ' b true '"), longest).as_deref(),
            Some("b true")
        );
        assert_eq!(output_within(run("echo b true; exit 1"), longest), None);
        let began = Instant::now();
        assert_eq!(
            output_within(run("exec sleep 10"), Duration::from_millis(100)),
            None
        );
        assert!(began.elapsed() < longest);
    }

    /// No check is asked while the last is unanswered.
    #[test]
    fn a_check_waits_for_the_last_answer() {
        let watch = AppWatch::default();
        watch.ask();
        assert!(!watch.check("run.plaa"));
        assert_eq!(watch.asked(), 1);
        AppWatch::answer(&watch.open, &watch.answers, AppOpen::Open);
        assert_eq!((watch.asked(), watch.answers()), (1, 1));
    }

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

    /// busctl's JSON of a name losing its owner says it; one gaining one, or a unique name, doesn't.
    #[test]
    fn the_monitor_reads_names_losing_their_owner() {
        let lost = r#"{"type":"signal","member":"NameOwnerChanged","payload":{"type":"sss","data":["run.foon",":1.42",""]}}"#;
        assert_eq!(owner_lost(lost).as_deref(), Some("run.foon"));
        let gained = r#"{"type":"signal","member":"NameOwnerChanged","payload":{"type":"sss","data":["run.foon","",":1.43"]}}"#;
        assert_eq!(owner_lost(gained), None);
        let unique = r#"{"type":"signal","member":"NameOwnerChanged","payload":{"type":"sss","data":[":1.42",":1.42",""]}}"#;
        assert_eq!(owner_lost(unique), None);
        assert_eq!(owner_lost(r#"{"member":"NameAcquired"}"#), None);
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
                "--",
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
    fn a_ring_passes_the_call_as_the_actions_one_string() {
        let parameter = call_parameter(
            "enp5s0",
            0x2ccf_67ff_fe00_01fc,
            0x0123_4567_89ab_cdef,
            [0x2c, 0xcf, 0x67, 0x00, 0x00, 0x01],
            "Kitchen: Pi",
        );
        assert_eq!(
            parameter,
            "enp5s0:2ccf67fffe0001fc:0123456789abcdef:2ccf67000001:Kitchen: Pi"
        );
        assert_eq!(
            activate("run.plaa", CALL_ACTION, Some("-x:y"), &[(RING_FLAGS, 2)]),
            [
                "--user",
                "--timeout=5",
                "--",
                "call",
                "run.plaa",
                "/run/plaa",
                "org.freedesktop.Application",
                "ActivateAction",
                "sava{sv}",
                "avb-call",
                "1",
                "s",
                "-x:y",
                "1",
                "avb-ring-flags",
                "y",
                "2"
            ]
        );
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
