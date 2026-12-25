//! The MRP the daemon declares on its port for every endpoint at once.
//! MRP runs per port, not per entity, so the endpoints share one MSRP and
//! one MVRP participant: two participants on one point-to-point port do
//! not hear each other's Leave, and one withdrawing VLAN 2 would take it
//! from the bridge while the other still needs it. The SR classes' domains
//! and VLANs are declared once for the port; each talker's stream and each
//! listener's declaration is an attribute of its own.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use atdecc::StreamId;
use avb_mrp::msrp::{self, Domain};
use avb_mrp::{Participant, mvrp};

/// The SR classes' VLAN until the network says another.
pub const VLAN: u16 = 2;

pub struct Port {
    /// A stream's Talker Advertise and Talker Failed displace each other
    /// in it, as a bridge turns a talker failed and back with Joins alone.
    pub msrp: Participant,
    pub mvrp: Participant,
    /// The SR classes the endpoints take part in: both, since a listener
    /// may hear a talker in either. A bridge passes a talker on only to a
    /// port whose neighbour declares the talker's class; elsewhere the
    /// port is the edge of that class's domain. Class A then B, on their
    /// defaults until the neighbour declares others (AVB Core CORE-13).
    domains: [Domain; 2],
    /// Whether the port declares them: not in AVB Lite.
    joined: bool,
    /// Each stream's VLAN, sent (CORE-15) and listened to (CORE-21).
    talking: HashMap<u64, u16>,
    listening: HashMap<u64, u16>,
    /// The VLANs declared through MVRP.
    vlans: BTreeSet<u16>,
}

impl Port {
    pub fn new(seed: u64) -> Self {
        Self {
            msrp: Participant::new(msrp::FORMAT, Duration::ZERO, seed).with_twins(msrp::twin),
            mvrp: Participant::new(mvrp::FORMAT, Duration::ZERO, seed ^ 0x5555),
            domains: [Domain::CLASS_A, Domain::CLASS_B],
            joined: false,
            talking: HashMap::new(),
            listening: HashMap::new(),
            vlans: BTreeSet::new(),
        }
    }

    /// Class A and B's domains, as the port declares them.
    pub fn domains(&self) -> [Domain; 2] {
        self.domains
    }

    /// Whether a program's stream on `priority` is in class B.
    pub fn is_class_b(&self, priority: u8) -> bool {
        let [a, b] = self.domains;
        priority == b.priority || (priority != a.priority && priority == Domain::CLASS_B.priority)
    }

    /// Declares through MVRP the VLANs of the classes and the streams, and no others.
    fn settle_vlans(&mut self, since: Duration) {
        let wanted: BTreeSet<u16> = if self.joined {
            self.domains
                .iter()
                .map(|domain| domain.vlan_id)
                .chain(self.talking.values().copied())
                .chain(self.listening.values().copied())
                .collect()
        } else {
            BTreeSet::new()
        };
        for &vlan in wanted.difference(&self.vlans) {
            self.mvrp.declare(since, mvrp::VID, mvrp::value(vlan), None);
            self.mvrp.hurry(since);
        }
        for &vlan in self.vlans.difference(&wanted) {
            self.mvrp.withdraw(since, mvrp::VID, &mvrp::value(vlan));
        }
        self.vlans = wanted;
    }

    /// Declares `vlan` while an endpoint or a program sends `stream` on it; `None` stops.
    pub fn talk_on(&mut self, since: Duration, stream: u64, vlan: Option<u16>) {
        keep(&mut self.talking, stream, vlan);
        self.settle_vlans(since);
    }

    /// Declares `vlan` while the endpoints listen to `stream` on it; `None` stops.
    pub fn listen_on(&mut self, since: Duration, stream: u64, vlan: Option<u16>) {
        keep(&mut self.listening, stream, vlan);
        self.settle_vlans(since);
    }

    /// Takes the priority and VLAN the neighbour declares for class A or B
    /// and declares them too, saying which domain it took, if it changed.
    pub fn adopt(&mut self, since: Duration, value: &[u8]) -> Option<Domain> {
        let heard = Domain::decode(value)?;
        let at = self
            .domains
            .iter()
            .position(|domain| domain.adopting(heard).is_some())?;
        self.domains[at] = heard;
        if self.joined {
            self.msrp
                .declare(since, msrp::attribute::DOMAIN, heard.value(), None);
            self.settle_vlans(since);
        }
        Some(heard)
    }

    /// Declares what every endpoint takes part in: its SR classes and
    /// their VLANs.
    pub fn join(&mut self, since: Duration) {
        self.joined = true;
        for domain in &self.domains {
            self.msrp
                .declare(since, msrp::attribute::DOMAIN, domain.value(), None);
        }
        self.settle_vlans(since);
    }

    /// The link came up, maybe to another neighbour: what the last one
    /// declared is gone, the classes are on their defaults again, and all
    /// the port declares goes out anew.
    pub fn link_up(&mut self, since: Duration) {
        self.domains = [Domain::CLASS_A, Domain::CLASS_B];
        self.msrp.restart(since);
        self.mvrp.restart(since);
        if self.joined {
            self.join(since);
        }
    }

    /// Withdraws the VLANs and the SR classes as the port moves to AVB Lite.
    pub fn leave(&mut self, since: Duration) {
        self.joined = false;
        self.talking.clear();
        self.listening.clear();
        for domain in &self.domains {
            self.msrp
                .withdraw(since, msrp::attribute::DOMAIN, &domain.value()[..1]);
        }
        self.settle_vlans(since);
    }

    /// Withdraws talkers' streams, as the daemon stops or starts again on
    /// a changed file. VLAN 2 and the domain stay declared: the endpoints
    /// that remain, or the daemon after it, still need them, and a new
    /// participant declares them again at once.
    pub fn withdraw_streams(
        &mut self,
        since: Duration,
        streams: impl IntoIterator<Item = StreamId>,
    ) {
        for stream in streams {
            self.msrp.withdraw(
                since,
                msrp::attribute::TALKER_ADVERTISE,
                &stream.0.to_be_bytes(),
            );
        }
    }

    /// Runs both participants' timers to `now`.
    pub fn handle_timeout(&mut self, now: Duration) {
        self.msrp.handle_timeout(now);
        self.mvrp.handle_timeout(now);
    }
}

/// Notes a stream's VLAN, 0 being its SR class's, declared already.
fn keep(streams: &mut HashMap<u64, u16>, stream: u64, vlan: Option<u16>) {
    match vlan.filter(|&vlan| vlan != 0) {
        Some(vlan) => streams.insert(stream, vlan),
        None => streams.remove(&stream),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use avb_mrp::mrpdu::{self, Event, Value};

    const ONE: StreamId = StreamId(0xf0a7_31f4_0f14_0000);
    const TWO: StreamId = StreamId(0xf0a7_31f4_0f14_0100);

    /// A talker advertise for `stream`, to 91:e0:f0:00:xx:00 on VLAN 2.
    fn advertise(stream: StreamId) -> Vec<u8> {
        let mut value = stream.0.to_be_bytes().to_vec();
        value.extend_from_slice(&[0x91, 0xe0, 0xf0, 0x00, stream.0 as u8, 0x00]);
        value.extend_from_slice(&VLAN.to_be_bytes());
        value.extend_from_slice(&224u16.to_be_bytes());
        value.extend_from_slice(&1u16.to_be_bytes());
        value.push(0x60);
        value.extend_from_slice(&500_000u32.to_be_bytes());
        value
    }

    /// What the port sends from `from` to `to`, by participant, decoded.
    fn sent(port: &mut Port, from: Duration, to: Duration) -> (Vec<Value>, Vec<Value>) {
        let (mut msrp, mut mvrp) = (Vec::new(), Vec::new());
        let mut now = from;
        while now <= to {
            port.handle_timeout(now);
            while let Some(pdu) = port.msrp.poll_transmit() {
                msrp.extend(mrpdu::decode(&pdu, &msrp::FORMAT).values);
            }
            while let Some(pdu) = port.mvrp.poll_transmit() {
                mvrp.extend(mrpdu::decode(&pdu, &mvrp::FORMAT).values);
            }
            now += Duration::from_millis(50);
        }
        (msrp, mvrp)
    }

    fn withdrawn(values: &[Value], attribute_type: u8) -> Vec<Vec<u8>> {
        values
            .iter()
            .filter(|value| value.attribute_type == attribute_type && value.event == Event::Lv)
            .map(|value| value.value.clone())
            .collect()
    }

    /// Two talkers on the port, declared and sent until the declarations
    /// are past their New phase, as a running talker's are: MRP drops a
    /// declaration still new without a Leave.
    fn two_talkers() -> Port {
        let mut port = Port::new(7);
        port.join(Duration::ZERO);
        for stream in [ONE, TWO] {
            port.msrp.declare(
                Duration::ZERO,
                msrp::attribute::TALKER_ADVERTISE,
                advertise(stream),
                None,
            );
        }
        let (msrp, mvrp) = sent(&mut port, Duration::ZERO, Duration::from_secs(3));
        let vlans: Vec<&Value> = mvrp.iter().filter(|value| value.event.declares()).collect();
        assert!(!vlans.is_empty());
        assert!(
            vlans
                .iter()
                .all(|value| value.attribute_type == mvrp::VID && value.value == mvrp::value(VLAN))
        );
        assert!(msrp.iter().any(|value| {
            value.attribute_type == msrp::attribute::DOMAIN && value.event.declares()
        }));
        port
    }

    #[test]
    fn one_talker_stopping_leaves_the_vlan_and_domain() {
        let mut port = two_talkers();
        let since = Duration::from_secs(4);
        port.withdraw_streams(since, [ONE]);
        let (msrp, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        let streams = withdrawn(&msrp, msrp::attribute::TALKER_ADVERTISE);
        assert!(!streams.is_empty());
        assert!(
            streams
                .iter()
                .all(|value| value[..8] == ONE.0.to_be_bytes())
        );
        assert!(withdrawn(&msrp, msrp::attribute::DOMAIN).is_empty());
        assert!(withdrawn(&mvrp, mvrp::VID).is_empty());
    }

    /// Starting again on a changed file: the old port withdraws every
    /// stream but not the VLAN or domain, and the new one declares them at
    /// once, so the bridge never sees VLAN 2 withdrawn.
    #[test]
    fn starting_again_keeps_the_vlan_declared() {
        let mut old = two_talkers();
        let since = Duration::from_secs(4);
        old.withdraw_streams(since, [ONE, TWO]);
        let (msrp, mvrp) = sent(&mut old, since, since + Duration::from_millis(400));
        assert!(withdrawn(&msrp, msrp::attribute::TALKER_ADVERTISE).len() >= 2);
        assert!(withdrawn(&msrp, msrp::attribute::DOMAIN).is_empty());
        assert!(withdrawn(&mvrp, mvrp::VID).is_empty());

        let mut new = Port::new(8);
        new.join(Duration::ZERO);
        let (_, mvrp) = sent(&mut new, Duration::ZERO, Duration::from_millis(500));
        assert!(mvrp.iter().any(|value| {
            value.attribute_type == mvrp::VID
                && value.value == mvrp::value(VLAN)
                && value.event.declares()
        }));
    }

    /// The port declares class B's domain beside class A's, with no
    /// class B talker of its own, so its listeners hear class B talkers.
    #[test]
    fn both_classes_are_declared() {
        let mut port = Port::new(9);
        port.join(Duration::ZERO);
        let (msrp, _) = sent(&mut port, Duration::ZERO, Duration::from_millis(500));
        let mut classes: Vec<u8> = msrp
            .iter()
            .filter(|value| value.attribute_type == msrp::attribute::DOMAIN)
            .map(|value| value.value[0])
            .collect();
        classes.sort_unstable();
        classes.dedup();
        assert_eq!(
            classes,
            [Domain::CLASS_B.class_id, Domain::CLASS_A.class_id]
        );
    }

    /// One declaration per VLAN until its last stream stops; VLAN 2 and 0 add nothing.
    #[test]
    fn a_listened_streams_vlan_is_declared_while_it_is_listened_to() {
        let mut port = Port::new(11);
        port.join(Duration::ZERO);
        let declared = |values: &[Value]| -> Vec<Vec<u8>> {
            let mut vids: Vec<Vec<u8>> = values
                .iter()
                .filter(|value| value.attribute_type == mvrp::VID && value.event.declares())
                .map(|value| value.value.clone())
                .collect();
            vids.sort();
            vids.dedup();
            vids
        };
        port.listen_on(Duration::ZERO, ONE.0, Some(7));
        port.listen_on(Duration::ZERO, TWO.0, Some(7));
        port.listen_on(Duration::ZERO, 3, Some(VLAN));
        port.listen_on(Duration::ZERO, 4, Some(0));
        let (_, mvrp) = sent(&mut port, Duration::ZERO, Duration::from_secs(2));
        assert_eq!(declared(&mvrp), [mvrp::value(VLAN), mvrp::value(7)]);
        let since = Duration::from_secs(3);
        port.listen_on(since, ONE.0, None);
        port.listen_on(since, 3, None);
        port.listen_on(since, 4, None);
        let (_, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        assert!(withdrawn(&mvrp, mvrp::VID).is_empty());
        let since = Duration::from_secs(5);
        port.listen_on(since, TWO.0, None);
        let (_, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        let mut gone = withdrawn(&mvrp, mvrp::VID);
        gone.dedup();
        assert_eq!(gone, [mvrp::value(7)]);
    }

    #[test]
    fn only_leaving_for_avb_lite_withdraws_the_vlan() {
        let mut port = two_talkers();
        let since = Duration::from_secs(4);
        port.leave(since);
        let (msrp, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        assert!(!withdrawn(&mvrp, mvrp::VID).is_empty());
        assert!(!withdrawn(&msrp, msrp::attribute::DOMAIN).is_empty());
    }

    const A_ON_4: Domain = Domain {
        class_id: 6,
        priority: 4,
        vlan_id: 5,
    };

    /// The neighbour's other priority and VLAN for class A are the port's
    /// from then on: declared, with their VLAN joined; class B keeps VLAN
    /// 2. As the link comes up again the port starts from the defaults.
    #[test]
    fn a_neighbours_domain_is_taken_until_the_link_comes_up_again() {
        let mut port = Port::new(12);
        port.join(Duration::ZERO);
        sent(&mut port, Duration::ZERO, Duration::from_secs(2));
        let since = Duration::from_secs(3);
        assert_eq!(port.adopt(since, &Domain::CLASS_A.value()), None);
        assert_eq!(port.adopt(since, &A_ON_4.value()), Some(A_ON_4));
        assert_eq!(port.adopt(since, &A_ON_4.value()), None);
        assert_eq!(port.domains(), [A_ON_4, Domain::CLASS_B]);
        assert!(!port.is_class_b(4) && port.is_class_b(2));
        let (msrp, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        let declares = |values: &[Value], value: Vec<u8>| {
            values
                .iter()
                .any(|sent| sent.event.declares() && sent.value == value)
        };
        assert!(declares(&msrp, A_ON_4.value()));
        assert!(!declares(&msrp, Domain::CLASS_A.value()));
        assert!(declares(&mvrp, mvrp::value(5)));
        assert!(withdrawn(&mvrp, mvrp::VID).is_empty());

        let since = Duration::from_secs(5);
        port.link_up(since);
        assert_eq!(port.domains(), [Domain::CLASS_A, Domain::CLASS_B]);
        let (msrp, mvrp) = sent(&mut port, since, since);
        assert!(declares(&msrp, Domain::CLASS_A.value()));
        assert!(declares(&mvrp, mvrp::value(VLAN)));
        let (msrp, _) = sent(&mut port, since, since + Duration::from_secs(1));
        assert!(!declares(&msrp, A_ON_4.value()));
    }

    /// A VLAN both classes left stays joined while a stream is on it.
    #[test]
    fn a_vlan_goes_with_the_last_class_and_stream_on_it() {
        let mut port = Port::new(13);
        port.join(Duration::ZERO);
        port.talk_on(Duration::ZERO, ONE.0, Some(VLAN));
        sent(&mut port, Duration::ZERO, Duration::from_secs(2));
        let since = Duration::from_secs(3);
        let b = Domain {
            vlan_id: 5,
            ..Domain::CLASS_B
        };
        port.adopt(since, &A_ON_4.value());
        port.adopt(since, &b.value());
        let (_, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        assert!(withdrawn(&mvrp, mvrp::VID).is_empty());
        let since = Duration::from_secs(5);
        port.talk_on(since, ONE.0, None);
        let (_, mvrp) = sent(&mut port, since, since + Duration::from_secs(1));
        assert_eq!(withdrawn(&mvrp, mvrp::VID), [mvrp::value(VLAN)]);
    }

    /// A stream's VLAN is joined with no wait for JoinTime.
    #[test]
    fn a_talkers_vlan_is_joined_at_once() {
        let mut port = Port::new(14);
        port.join(Duration::ZERO);
        sent(&mut port, Duration::ZERO, Duration::from_secs(2));
        let since = Duration::from_secs(3);
        port.talk_on(since, ONE.0, Some(9));
        let (_, mvrp) = sent(&mut port, since, since);
        assert!(mvrp.iter().any(|sent| sent.value == mvrp::value(9)));
    }

    /// In AVB Lite nothing is declared, and what the neighbour says is
    /// kept for when the port declares again.
    #[test]
    fn a_domain_heard_in_avb_lite_waits_for_the_port_to_join() {
        let mut port = two_talkers();
        let since = Duration::from_secs(4);
        port.leave(since);
        sent(&mut port, since, since + Duration::from_secs(1));
        let since = Duration::from_secs(6);
        port.adopt(since, &A_ON_4.value());
        let (msrp, mvrp) = sent(&mut port, since, since);
        let domains = |values: &[Value]| {
            values
                .iter()
                .filter(|value| value.attribute_type == msrp::attribute::DOMAIN)
                .count()
        };
        assert_eq!((domains(&msrp), mvrp.len()), (0, 0));
        port.join(since);
        let (_, mvrp) = sent(&mut port, since, since);
        assert!(mvrp.iter().any(|sent| sent.value == mvrp::value(5)));
    }
}
