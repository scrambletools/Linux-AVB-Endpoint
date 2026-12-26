//! What a program asks for: the bandwidth each SR class reserves.

/// The octets a frame takes on the wire that the kernel doesn't count: its preamble, check sequence and gap.
const UNCOUNTED: u64 = 24;
/// What the kernel loses of a frame's credit, which it counts in whole octets.
const ROUNDED_OFF: u64 = 1;
/// The largest frame on the wire, tag and all.
const LARGEST_FRAME: i64 = 1542;

/// The least time a class may save credit for, in us, as the kernel's timer may release a frame late: what the largest frame takes at 100 Mb/s.
const LEAST_CREDIT_US: i64 = 125;

/// What one SR class reserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Class {
    pub priority: u8,
    pub octets: u64,
    pub frames: u64,
}

/// Class A then class B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Request {
    pub classes: [Class; 2],
}

/// A class's credit-based shaper, in the units `tc` takes: kbit/s and octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slopes {
    pub idle: i64,
    pub send: i64,
    pub high: i64,
    pub low: i64,
}

impl Class {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split(':');
        let class = Class {
            priority: parts
                .next()?
                .parse()
                .ok()
                .filter(|&priority| priority < 8)?,
            octets: parts.next()?.parse().ok()?,
            frames: parts.next()?.parse().ok()?,
        };
        (parts.next().is_none() && (class.octets == 0) == (class.frames == 0)).then_some(class)
    }

    pub fn reserves(self) -> bool {
        self.octets > 0
    }

    /// The rate the kernel holds the class to, in kbit/s, as it counts frames.
    fn counted_kbit(self) -> i64 {
        let counted = self
            .octets
            .saturating_sub(self.frames.saturating_mul(UNCOUNTED - ROUNDED_OFF));
        i64::try_from(counted.saturating_mul(8).div_ceil(1000)).unwrap_or(i64::MAX)
    }
}

impl Request {
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_ascii_whitespace();
        let classes = [Class::parse(words.next()?)?, Class::parse(words.next()?)?];
        words.next().is_none().then_some(Request { classes })
    }

    pub fn reserves(self) -> bool {
        self.classes.iter().any(|class| class.reserves())
    }

    /// Why the classes can't be shaped on a link of `speed` Mb/s, if they can't.
    pub fn refusal(self, speed: u64) -> Option<String> {
        let [a, b] = self.classes;
        if a.reserves() && b.reserves() && a.priority == b.priority {
            return Some(format!("both classes are on priority {}", a.priority));
        }
        let asked = a.octets.saturating_add(b.octets).saturating_mul(8);
        // SR classes may reserve 75% of a link (802.1Q 34.3.1).
        let most = speed * 750_000;
        (asked > most).then(|| {
            format!(
                "{} kbit/s is more than 75% of the link's {speed} Mb/s",
                asked.div_ceil(1000)
            )
        })
    }

    /// Each class's shaper on a link of `speed` Mb/s (802.1Q Annex L).
    pub fn slopes(self, speed: u64) -> [Slopes; 2] {
        let port = i64::try_from(speed.saturating_mul(1000)).unwrap_or(i64::MAX);
        let [a, b] = self.classes.map(Class::counted_kbit);
        let slopes = |idle: i64, waits: i64| Slopes {
            idle,
            send: idle - port,
            high: ceil(waits * idle, port).max(ceil(idle * LEAST_CREDIT_US, 8000)),
            low: -ceil(LARGEST_FRAME * (port - idle), port),
        };
        // Class B may wait for a frame below it, and for class A to use up its credit.
        let waits_b = ceil(LARGEST_FRAME * port, (port - a).max(1)) + LARGEST_FRAME;
        [slopes(a, LARGEST_FRAME), slopes(b, waits_b)]
    }
}

fn ceil(value: i64, by: i64) -> i64 {
    (value + by - 1) / by
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2 channels of class A audio: 224 octets a frame, 267 with all a bridge counts, 8000 a second.
    const AUDIO: Class = Class {
        priority: 3,
        octets: 267 * 8000,
        frames: 8000,
    };

    #[test]
    fn a_line_gives_both_classes() {
        let request = Request::parse("3:2136000:8000 2:0:0\n").unwrap();
        assert_eq!(request.classes[0], AUDIO);
        assert!(!request.classes[1].reserves());
        assert!(request.reserves());
    }

    #[test]
    fn a_line_of_anything_else_is_none() {
        for line in [
            "",
            "3:1:1",
            "3:1:1 2:0:0 1:0:0",
            "8:1:1 2:0:0",
            "3:1 2:0:0",
            "3:1:1:1 2:0:0",
            "3:-1:1 2:0:0",
            "3:1:0 2:0:0",
            "3:0:1 2:0:0",
            "a;reboot 2:0:0",
        ] {
            assert_eq!(Request::parse(line), None, "{line}");
        }
    }

    #[test]
    fn more_than_three_quarters_of_the_link_is_refused() {
        let asks = |a: u64, b: u64| Request {
            classes: [
                Class {
                    octets: a,
                    frames: 1,
                    priority: 3,
                },
                Class {
                    octets: b,
                    frames: 1,
                    priority: 2,
                },
            ],
        };
        assert_eq!(asks(5_000_000, 4_375_000).refusal(100), None);
        assert!(asks(5_000_000, 4_375_001).refusal(100).is_some());
        assert!(asks(u64::MAX, u64::MAX).refusal(100_000).is_some());
    }

    #[test]
    fn classes_on_one_priority_are_refused() {
        let both = Request {
            classes: [AUDIO, AUDIO],
        };
        assert!(both.refusal(1000).is_some());
        let one = Request {
            classes: [
                AUDIO,
                Class {
                    priority: 3,
                    ..Class::default()
                },
            ],
        };
        assert_eq!(one.refusal(1000), None);
    }

    #[test]
    fn a_classs_rate_leaves_out_what_the_kernel_does_not_count() {
        let request = Request {
            classes: [AUDIO, Class::default()],
        };
        let [a, b] = request.slopes(1000);
        assert_eq!(a.idle, (267 - 24 + 1) * 8 * 8);
        assert_eq!(a.send, a.idle - 1_000_000);
        assert_eq!((a.high, a.low), (244, -1518));
        assert_eq!(b.idle, 0);
    }

    #[test]
    fn class_b_may_save_credit_while_class_a_sends() {
        let half = Class {
            priority: 3,
            octets: 6_250_000,
            frames: 1,
        };
        let quarter = Class {
            priority: 2,
            octets: 3_125_000,
            frames: 1,
        };
        let [_, b] = Request {
            classes: [half, quarter],
        }
        .slopes(100);
        assert_eq!(b.idle, 25_000);
        assert!((1156..=1157).contains(&b.high), "{b:?}");
    }
}
