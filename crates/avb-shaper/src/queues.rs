//! The interface's queue as the shaper lays it out, through `tc`: three
//! bands in strict order, class A and class B each held to a rate, and
//! everything else through fq_codel.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::request::{Rate, Request, UNCOUNTED};

/// The bands' handle, by which avb-link@ knows to keep them.
pub const BANDS: &str = "a0b0:";
const CLASS_BANDS: [&str; 2] = ["a0b0:1", "a0b0:2"];
// htb counts credit in time. cbs counts whole octets and loses a part of one each time any frame passes, so other traffic starves the classes.
const CLASS_SHAPERS: [&str; 2] = ["a0b1:", "a0b2:"];
/// The one class in each shaper, which takes every frame it's given.
const CLASS_RATES: [&str; 2] = ["a0b1:1", "a0b2:1"];
const REST_BAND: &str = "a0b0:3";
const REST_QUEUE: &str = "a0b3:";

/// The queue the bands go on, as `tc` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Root,
    FirstOfSeveral,
}

impl Place {
    fn words(self) -> &'static [&'static str] {
        match self {
            Place::Root => &["root"],
            Place::FirstOfSeveral => &["parent", "1:1"],
        }
    }

    /// Whether `line` of `tc qdisc show` is the queue here.
    fn holds(self, line: &str) -> bool {
        let mut words = line.split_ascii_whitespace().skip(3);
        match self {
            Place::Root => words.next() == Some("root"),
            Place::FirstOfSeveral => words.next() == Some("parent") && words.next() == Some("1:1"),
        }
    }
}

pub struct Queues {
    interface: String,
    /// The class filters and shapers as last set, for the link's speed.
    set: Option<(Request, u64)>,
    /// Whether both classes already go with everything else.
    released: bool,
}

impl Queues {
    pub fn new(interface: String) -> Self {
        Self {
            interface,
            set: None,
            released: false,
        }
    }

    /// The link's speed in Mb/s, where it says one.
    pub fn speed(&self) -> Option<u64> {
        let path = format!("/sys/class/net/{}/speed", self.interface);
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|&speed| speed > 0)
    }

    fn place(&self, shown: &str) -> Result<Place, String> {
        let queues = std::fs::read_dir(format!("/sys/class/net/{}/queues", self.interface))
            .map_err(|error| format!("no interface {}: {error}", self.interface))?
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("tx-"))
            .count();
        if queues <= 1 {
            return Ok(Place::Root);
        }
        if shown
            .lines()
            .any(|line| line.starts_with("qdisc mq 1: root"))
        {
            return Ok(Place::FirstOfSeveral);
        }
        Err(format!(
            "{} has {queues} transmit queues, not one for streams as avb-link@ sets",
            self.interface
        ))
    }

    fn shown(&self) -> Result<String, String> {
        tc(&["qdisc", "show", "dev", &self.interface])
    }

    /// Shapes the classes as `request` asks, building the bands where they
    /// aren't there; one that reserves nothing goes with everything else.
    pub fn apply(&mut self, request: Request, speed: u64) -> Result<(), String> {
        let shown = self.shown()?;
        let place = self.place(&shown)?;
        if !whole(&shown, place) {
            self.set = None;
            self.build(place)?;
        } else if self.set == Some((request, speed)) {
            return Ok(());
        }
        self.released = false;
        let rates = request.rates(speed);
        let before = self.set.take().map(|(before, _)| before);
        for (at, class) in request.classes.iter().enumerate() {
            let was = before.map(|before| before.classes[at]);
            let moved = was.is_none_or(|was| {
                was.priority != class.priority || was.reserves() != class.reserves()
            });
            if class.reserves() {
                self.shape(at, rates[at])?;
            }
            if moved {
                self.unfilter(at);
                if class.reserves() {
                    self.filter(at, class.priority)?;
                } else {
                    self.empty(at)?;
                }
            }
        }
        self.set = Some((request, speed));
        Ok(())
    }

    /// Lets both classes go with everything else.
    pub fn release(&mut self) {
        self.set = None;
        if self.released {
            return;
        }
        self.released = (0..CLASS_BANDS.len()).all(|at| {
            self.unfilter(at);
            self.empty(at).is_ok()
        });
    }

    /// Puts fq_codel in the bands' place, as avb-link@ leaves it.
    pub fn remove(&mut self) -> Result<(), String> {
        self.set = None;
        let shown = self.shown()?;
        let place = self.place(&shown)?;
        if !shown.lines().any(|line| is_bands(line, place)) {
            return Ok(());
        }
        self.on(&["qdisc", "replace"], place.words(), &["fq_codel"])
    }

    fn build(&self, place: Place) -> Result<(), String> {
        // Every priority goes to the last band; only the filters lift frames out of it.
        let map = ["2"; 16];
        let mut bands = vec!["handle", BANDS, "prio", "bands", "3", "priomap"];
        bands.extend(map);
        // Replacing bands half there with the same handle would keep them.
        self.on(&["qdisc", "replace"], place.words(), &["fq_codel"])?;
        self.on(&["qdisc", "replace"], place.words(), &bands)?;
        for at in 0..CLASS_BANDS.len() {
            self.hold(at)?;
        }
        let rest = ["parent", REST_BAND, "handle", REST_QUEUE, "fq_codel"];
        self.on(&["qdisc", "replace"], &rest, &[])
    }

    /// Puts a class's shaper in its band, with no rate yet.
    fn hold(&self, at: usize) -> Result<(), String> {
        let place = ["parent", CLASS_BANDS[at], "handle", CLASS_SHAPERS[at]];
        self.on(&["qdisc", "replace"], &place, &["htb", "default", "1"])
    }

    /// Sets a class's rate; the frames it holds stay.
    fn shape(&self, at: usize, rate: Rate) -> Result<(), String> {
        let place = ["parent", CLASS_SHAPERS[at], "classid", CLASS_RATES[at]];
        let bits = format!("{}bit", rate.bits);
        let credit = rate.credit.to_string();
        let uncounted = UNCOUNTED.to_string();
        let words = ["htb", "rate", &bits, "ceil", &bits, "burst", &credit];
        // The quantum shares a rate between classes, and only silences a warning here.
        let more = ["cburst", &credit, "overhead", &uncounted, "quantum", "1542"];
        self.on(
            &["class", "replace"],
            &place,
            &[words.as_slice(), &more].concat(),
        )
    }

    /// Drops the frames a class still holds, which would go out stale after the link was down.
    fn empty(&self, at: usize) -> Result<(), String> {
        let place = ["parent", CLASS_BANDS[at], "handle", CLASS_SHAPERS[at]];
        // Refused where the bands aren't there, which hold nothing then.
        if self.on(&["qdisc", "del"], &place, &[]).is_err() {
            return Ok(());
        }
        self.hold(at)
    }

    /// Sends AVTP frames tagged with `priority` to the class's band. The tag
    /// is where the network header would be, as our senders name AVTP as
    /// their frames' protocol.
    fn filter(&self, at: usize, priority: u8) -> Result<(), String> {
        let order = (at + 1).to_string();
        let tag = format!("0x{:08x}", u32::from(priority) << 29 | 0x22f0);
        self.on(
            &["filter", "add"],
            &["parent", BANDS, "protocol", "0x22f0", "prio", &order],
            &[
                "u32",
                "match",
                "u32",
                &tag,
                "0xe000ffff",
                "at",
                "0",
                "flowid",
                CLASS_BANDS[at],
            ],
        )
    }

    fn unfilter(&self, at: usize) {
        let order = (at + 1).to_string();
        let which = ["parent", BANDS, "protocol", "0x22f0", "prio", &order];
        // Refused where there is none.
        let _ = self.on(&["filter", "del"], &which, &[]);
    }

    fn on(&self, verb: &[&str], place: &[&str], rest: &[&str]) -> Result<(), String> {
        let device = ["dev", self.interface.as_str()];
        tc(&[verb, &device, place, rest].concat()).map(|_| ())
    }
}

/// Whether `line` of `tc qdisc show` is our bands, on the queue `place` names.
fn is_bands(line: &str, place: Place) -> bool {
    line.starts_with(&format!("qdisc prio {BANDS} ")) && place.holds(line)
}

/// Whether `tc qdisc show` lists the bands and what each holds.
fn whole(shown: &str, place: Place) -> bool {
    let has = |kind: &str, handle: &str, parent: &str| {
        let start = format!("qdisc {kind} {handle} parent {parent} ");
        shown.lines().any(|line| line.starts_with(&start))
    };
    shown.lines().any(|line| is_bands(line, place))
        && has("htb", CLASS_SHAPERS[0], CLASS_BANDS[0])
        && has("htb", CLASS_SHAPERS[1], CLASS_BANDS[1])
        && has("fq_codel", REST_QUEUE, REST_BAND)
}

fn tc(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("tc")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run tc: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let why = String::from_utf8_lossy(&output.stderr);
    Err(format!("tc {}: {}", arguments.join(" "), why.trim()))
}

pub fn exists(interface: &str) -> bool {
    Path::new("/sys/class/net").join(interface).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOWN: &str = "\
qdisc mq 1: root 
qdisc fq_codel 0: parent 1:2 limit 10240p flows 1024 
qdisc prio a0b0: parent 1:1 bands 3 priomap 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2
qdisc htb a0b1: parent a0b0:1 r2q 10 default 0x1 direct_packets_stat 0 direct_qlen 1000
qdisc htb a0b2: parent a0b0:2 r2q 10 default 0x1 direct_packets_stat 0 direct_qlen 1000
qdisc fq_codel a0b3: parent a0b0:3 limit 10240p flows 1024 
";

    #[test]
    fn the_bands_are_known_on_their_own_queue() {
        assert!(whole(SHOWN, Place::FirstOfSeveral));
        assert!(!whole(SHOWN, Place::Root));
        let alone = SHOWN.replace("a0b0: parent 1:1", "a0b0: root refcnt 2");
        assert!(whole(&alone, Place::Root));
    }

    #[test]
    fn bands_missing_a_part_are_not_whole() {
        for part in ["htb a0b1:", "htb a0b2:", "fq_codel a0b3:", "prio a0b0:"] {
            let shown = SHOWN.replace(part, "pfifo 0:");
            assert!(!whole(&shown, Place::FirstOfSeveral), "{part}");
        }
    }
}
