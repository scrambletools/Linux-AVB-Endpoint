//! The path latencies an extension asks for, from the cluster behind each talker output for its current format: an audio output's through its port's mappings in the controller's model, a video output's through commands whose answers stay out of the model, as its audio logic counts every stream port it holds.

use std::collections::BTreeMap;
use std::time::Duration;

use atdecc::aecp::AemCommandType;
use atdecc::controller::{CommandId, Controller, Outcome};
use atdecc::descriptor::DescriptorType;
use atdecc::{EntityId, Instant};

use crate::extension::{End, Latency};

/// How often a talker asked for is read again.
pub(crate) const EVERY: Duration = Duration::from_secs(5);

/// How soon a read that went unanswered is tried again.
const RETRY: Duration = Duration::from_secs(1);

/// How long a talker is kept read once the extension stops asking.
const KEPT: Duration = Duration::from_secs(30);

/// Where path_latency sits in an AUDIO_CLUSTER or VIDEO_CLUSTER.
const PATH_LATENCY: usize = 76;

/// The path latencies asked for, and the commands reading them.
#[derive(Default)]
pub(crate) struct Latencies {
    talkers: BTreeMap<End, Reading>,
    commands: BTreeMap<CommandId, (End, Step)>,
}

/// A talker output's latency as last read, and the read under way.
struct Reading {
    latency: Latency,
    asked_at: Instant,
    next_read: Instant,
    /// Commands of this read still unanswered.
    waiting: usize,
    /// The latencies of the clusters this read found.
    found: Vec<u32>,
    /// Whether a command of this read went unanswered.
    unanswered: bool,
    /// The clusters this read asked for.
    clusters: Vec<(DescriptorType, u16)>,
}

/// What a command of a read asks.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// VIDEO_UNIT `unit`.
    Unit(u16),
    /// A video unit's STREAM_PORT_OUTPUT.
    Port,
    /// A map of a port whose `clusters` clusters start at `base_cluster`.
    Map {
        base_cluster: u16,
        clusters: u16,
        map: Map,
    },
    /// An AUDIO_CLUSTER or VIDEO_CLUSTER.
    Cluster,
}

/// Which map a [`Step::Map`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Map {
    /// A VIDEO_MAP descriptor.
    Video,
    /// GET_VIDEO_MAP's answer.
    VideoAsked,
    /// GET_AUDIO_MAP's answer.
    AudioAsked,
}

impl Map {
    /// Where a mapping's cluster_offset sits, and the clusters it counts.
    fn cluster(self) -> (usize, DescriptorType) {
        match self {
            Map::Video | Map::VideoAsked => (6, DescriptorType::VIDEO_CLUSTER),
            Map::AudioAsked => (4, DescriptorType::AUDIO_CLUSTER),
        }
    }

    fn command(self) -> AemCommandType {
        match self {
            Map::AudioAsked => AemCommandType::GET_AUDIO_MAP,
            _ => AemCommandType::GET_VIDEO_MAP,
        }
    }
}

impl Latencies {
    /// The latency of `talker` as last read, reading while it is not yet.
    pub(crate) fn get(&self, talker: End) -> Latency {
        self.talkers
            .get(&talker)
            .map_or(Latency::Reading, |reading| reading.latency)
    }

    /// Keeps `talker` read, from now if it was not.
    pub(crate) fn ask(&mut self, now: Instant, talker: End) {
        self.talkers
            .entry(talker)
            .and_modify(|reading| reading.asked_at = now)
            .or_insert(Reading {
                latency: Latency::Reading,
                asked_at: now,
                next_read: now,
                waiting: 0,
                found: Vec::new(),
                unanswered: false,
                clusters: Vec::new(),
            });
    }

    /// Reads `entity`'s talkers again from the start, as it went or restarted.
    pub(crate) fn forget(&mut self, now: Instant, entity: EntityId) {
        for (_, reading) in self
            .talkers
            .iter_mut()
            .filter(|((asked, _), _)| *asked == entity)
        {
            reading.latency = Latency::Reading;
            reading.next_read = now;
        }
    }

    /// Lets go of talkers no longer asked for and starts the reads due.
    pub(crate) fn turn(&mut self, now: Instant, controller: &mut Controller) {
        self.talkers
            .retain(|_, reading| now.saturating_duration_since(reading.asked_at) < KEPT);
        let due: Vec<End> = self
            .talkers
            .iter()
            .filter(|(_, reading)| reading.waiting == 0 && reading.next_read <= now)
            .map(|(talker, _)| *talker)
            .collect();
        for talker in due {
            self.start(now, controller, talker);
        }
    }

    /// Starts reading `talker`: its audio clusters where the model maps
    /// its stream to any, else its video unit.
    fn start(&mut self, now: Instant, controller: &mut Controller, talker: End) {
        let (entity, stream) = talker;
        let Some(model) = controller.model(entity) else {
            if let Some(reading) = self.talkers.get_mut(&talker) {
                reading.next_read = now + RETRY;
            }
            return;
        };
        let mut clusters: Vec<u16> = Vec::new();
        let mut unmapped = Vec::new();
        for port in model.stream_ports(false) {
            let mappings: Vec<_> = match model.dynamic_mappings(port.descriptor_type, port.index) {
                Some(mappings) => mappings.collect(),
                None if port.number_of_maps > 0 => model.static_mappings(&port).collect(),
                None => {
                    unmapped.push(port);
                    continue;
                }
            };
            for mapping in mappings {
                let cluster = port.base_cluster.saturating_add(mapping.cluster_offset);
                if mapping.stream_index == stream
                    && mapping.cluster_offset < port.number_of_clusters
                    && !clusters.contains(&cluster)
                {
                    clusters.push(cluster);
                }
            }
        }
        if let Some(reading) = self.talkers.get_mut(&talker) {
            reading.found.clear();
            reading.unanswered = false;
            reading.clusters.clear();
        }
        for cluster in &clusters {
            let kind = DescriptorType::AUDIO_CLUSTER;
            self.read(now, controller, talker, kind, *cluster, Step::Cluster);
        }
        if !clusters.is_empty() {
            return;
        }
        // Not mapped in the model: an audio port mapped as asked, or the video unit.
        for port in unmapped {
            let step = Step::Map {
                base_cluster: port.base_cluster,
                clusters: port.number_of_clusters,
                map: Map::AudioAsked,
            };
            self.ask_map(now, controller, talker, port.index, 0, step);
        }
        self.read(
            now,
            controller,
            talker,
            DescriptorType::VIDEO_UNIT,
            0,
            Step::Unit(0),
        );
    }

    /// Sends GET_AUDIO_MAP or GET_VIDEO_MAP for map `map` of STREAM_PORT_OUTPUT `port`.
    fn ask_map(
        &mut self,
        now: Instant,
        controller: &mut Controller,
        talker: End,
        port: u16,
        map: u16,
        step: Step,
    ) {
        let Step::Map { map: kind, .. } = step else {
            return;
        };
        let mut payload = [0; 8];
        payload[0..2].copy_from_slice(&DescriptorType::STREAM_PORT_OUTPUT.0.to_be_bytes());
        payload[2..4].copy_from_slice(&port.to_be_bytes());
        payload[4..6].copy_from_slice(&map.to_be_bytes());
        self.send(now, controller, talker, kind.command(), &payload, step);
    }

    /// Sends READ_DESCRIPTOR for a descriptor of `talker`'s entity, kept out of the model.
    fn read(
        &mut self,
        now: Instant,
        controller: &mut Controller,
        talker: End,
        kind: DescriptorType,
        index: u16,
        step: Step,
    ) {
        let Some(reading) = self.talkers.get_mut(&talker) else {
            return;
        };
        if matches!(step, Step::Cluster) {
            if reading.clusters.contains(&(kind, index)) {
                return;
            }
            reading.clusters.push((kind, index));
        }
        let configuration = controller
            .model(talker.0)
            .and_then(|model| model.entity())
            .map_or(0, |entity| entity.current_configuration);
        let mut payload = [0; 8];
        payload[0..2].copy_from_slice(&configuration.to_be_bytes());
        payload[4..6].copy_from_slice(&kind.0.to_be_bytes());
        payload[6..8].copy_from_slice(&index.to_be_bytes());
        let command = AemCommandType::READ_DESCRIPTOR;
        self.send(now, controller, talker, command, &payload, step);
    }

    fn send(
        &mut self,
        now: Instant,
        controller: &mut Controller,
        talker: End,
        command_type: AemCommandType,
        payload: &[u8],
        step: Step,
    ) {
        let Some(reading) = self.talkers.get_mut(&talker) else {
            return;
        };
        reading.waiting += 1;
        let command = controller.send_aem(now, talker.0, command_type, payload);
        self.commands.insert(command, (talker, step));
    }

    /// Takes in a finished command, if it was one of these; whether it was.
    pub(crate) fn finished(
        &mut self,
        now: Instant,
        command: CommandId,
        outcome: Outcome,
        controller: &mut Controller,
    ) -> bool {
        let Some((talker, step)) = self.commands.remove(&command) else {
            return false;
        };
        let answer = controller.take_aem_answer(command);
        if !self.talkers.contains_key(&talker) {
            return true;
        }
        match (outcome, answer) {
            (Outcome::Done, Some(answer)) => self.answered(now, controller, talker, step, &answer),
            (Outcome::Refused(_), _) => {}
            _ => {
                if let Some(reading) = self.talkers.get_mut(&talker) {
                    reading.unanswered = true;
                }
            }
        }
        let Some(reading) = self.talkers.get_mut(&talker) else {
            return true;
        };
        reading.waiting -= 1;
        if reading.waiting == 0 {
            let most = reading.found.iter().max().copied();
            match most {
                Some(most) => {
                    reading.latency = Latency::Stated(Duration::from_nanos(u64::from(most)));
                    reading.next_read = now + EVERY;
                }
                None if reading.unanswered => reading.next_read = now + RETRY,
                None => {
                    reading.latency = Latency::NotStated;
                    reading.next_read = now + EVERY;
                }
            }
        }
        true
    }

    /// Follows an answer to the next step of the read.
    fn answered(
        &mut self,
        now: Instant,
        controller: &mut Controller,
        talker: End,
        step: Step,
        answer: &[u8],
    ) {
        // A READ_DESCRIPTOR answer's descriptor, past its configuration.
        let descriptor = answer.get(4..).unwrap_or_default();
        let u16_at = |bytes: &[u8], at: usize| {
            bytes
                .get(at..at + 2)
                .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
        };
        match step {
            Step::Unit(unit) => {
                let (Some(ports), Some(base)) = (u16_at(descriptor, 76), u16_at(descriptor, 78))
                else {
                    return;
                };
                for port in base..base.saturating_add(ports) {
                    let kind = DescriptorType::STREAM_PORT_OUTPUT;
                    self.read(now, controller, talker, kind, port, Step::Port);
                }
                if let Some(next) = unit.checked_add(1) {
                    let kind = DescriptorType::VIDEO_UNIT;
                    self.read(now, controller, talker, kind, next, Step::Unit(next));
                }
            }
            Step::Port => {
                let fields = [12, 14, 16, 18].map(|at| u16_at(descriptor, at));
                let [
                    Some(clusters),
                    Some(base_cluster),
                    Some(maps),
                    Some(base_map),
                ] = fields
                else {
                    return;
                };
                let Some(port) = u16_at(descriptor, 2) else {
                    return;
                };
                if maps == 0 {
                    let step = Step::Map {
                        base_cluster,
                        clusters,
                        map: Map::VideoAsked,
                    };
                    self.ask_map(now, controller, talker, port, 0, step);
                }
                for map in base_map..base_map.saturating_add(maps) {
                    let step = Step::Map {
                        base_cluster,
                        clusters,
                        map: Map::Video,
                    };
                    self.read(
                        now,
                        controller,
                        talker,
                        DescriptorType::VIDEO_MAP,
                        map,
                        step,
                    );
                }
            }
            Step::Map {
                base_cluster,
                clusters,
                map,
            } => {
                // An asked map's mappings follow its port, map index, counts and a reserved field; a VIDEO_MAP's are where it says.
                let (mappings, count) = if map == Map::Video {
                    let start = u16_at(descriptor, 4).map(usize::from);
                    (
                        start.and_then(|start| descriptor.get(start..)),
                        u16_at(descriptor, 6),
                    )
                } else {
                    (answer.get(12..), u16_at(answer, 8))
                };
                let (Some(mappings), Some(count)) = (mappings, count) else {
                    return;
                };
                // The first of several asked maps asks for the rest.
                if map != Map::Video
                    && u16_at(answer, 4) == Some(0)
                    && let (Some(port), Some(maps)) = (u16_at(answer, 2), u16_at(answer, 6))
                {
                    for next in 1..maps {
                        self.ask_map(now, controller, talker, port, next, step);
                    }
                }
                let (at, kind) = map.cluster();
                for mapping in mappings.as_chunks::<8>().0.iter().take(usize::from(count)) {
                    let (Some(stream), Some(offset)) = (u16_at(mapping, 0), u16_at(mapping, at))
                    else {
                        continue;
                    };
                    let cluster = base_cluster.saturating_add(offset);
                    if stream == talker.1 && offset < clusters {
                        self.read(now, controller, talker, kind, cluster, Step::Cluster);
                    }
                }
            }
            Step::Cluster => {
                let latency = descriptor
                    .get(PATH_LATENCY..PATH_LATENCY + 4)
                    .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                if let (Some(latency), Some(reading)) = (latency, self.talkers.get_mut(&talker)) {
                    reading.found.push(latency);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use atdecc::controller::{self, Event};
    use atdecc::{EntityId, MacAddress};

    use super::*;
    use crate::own::{Own, OwnStream};

    const MAC: MacAddress = MacAddress([0xd0, 0x11, 0xe5, 0x97, 0xf5, 0x44]);
    const CONTROLLER_MAC: MacAddress = MacAddress([0xa0, 0x10, 0xa3, 0xa8, 0x11, 0x40]);

    /// A controller as plaa's: no dynamic maps read.
    fn controller() -> Controller {
        let mut config = controller::Config::new(EntityId(0xa010_a3ff_fea8_1140));
        config.read_mappings = false;
        Controller::new(config)
    }

    /// Passes frames both ways at `now` until none are left, taking in the reads' answers.
    fn pump(now: Instant, controller: &mut Controller, own: &mut Own, latencies: &mut Latencies) {
        let mut out = [0u8; 1600];
        loop {
            controller.handle_timeout(now);
            own.handle_timeout(now);
            let mut moved = false;
            while let Ok(Some(transmit)) = controller.poll_transmit(&mut out) {
                own.handle_frame(now, CONTROLLER_MAC, &out[..transmit.length]);
                moved = true;
            }
            while let Some((_, bytes)) = own.poll_transmit() {
                let _ = controller.handle_frame(now, MAC, &bytes);
                moved = true;
            }
            while own.poll_event().is_some() {}
            while let Some(event) = controller.poll_event() {
                if let Event::CommandFinished(command, outcome) = event {
                    latencies.finished(now, command, outcome, controller);
                }
            }
            if !moved {
                return;
            }
        }
    }

    /// Runs the network from `from` for `seconds`, the latencies asked for and read as due.
    fn run(
        from: Instant,
        seconds: u64,
        asked: &[End],
        controller: &mut Controller,
        own: &mut Own,
        latencies: &mut Latencies,
    ) -> Instant {
        let mut now = from;
        for _ in 0..seconds * 10 {
            now += Duration::from_millis(100);
            for talker in asked {
                latencies.ask(now, *talker);
            }
            latencies.turn(now, controller);
            pump(now, controller, own, latencies);
        }
        now
    }

    #[test]
    fn a_talkers_clusters_say_its_path_latencies_as_they_change() {
        let (mut controller, mut latencies) = (controller(), Latencies::default());
        let mut own = Own::new("en0", MAC, "Mac mini", &crate::names::Names::default());
        let start = Instant::from_nanos(0);
        own.start(start);
        controller.discover(None);
        let now = run(start, 8, &[], &mut controller, &mut own, &mut latencies);
        let entity = own.entity_id();
        assert!(controller.model(entity).is_some(), "the entity is read");
        let video = (entity, OwnStream::Video.index());
        let call = (entity, OwnStream::Call.index());
        let missing = (entity, 9);
        assert_eq!(latencies.get(video), Latency::Reading);
        let asked = [video, call, missing];
        let now = run(now, 1, &asked, &mut controller, &mut own, &mut latencies);
        // Video states a picture's time and the coding guess before an offset is set (BV-41).
        let unstated = Latency::Stated(Duration::from_nanos(73_333_333));
        assert_eq!(latencies.get(video), unstated);
        assert_eq!(latencies.get(call), Latency::Stated(Duration::ZERO));
        assert_eq!(latencies.get(missing), Latency::NotStated);
        own.state_video_offset(Duration::from_millis(30));
        own.state_call_lag(Duration::from_micros(5_250));
        let now = run(now, 1, &asked, &mut controller, &mut own, &mut latencies);
        assert_eq!(
            latencies.get(video),
            unstated,
            "read again only every five seconds"
        );
        let now = run(now, 5, &asked, &mut controller, &mut own, &mut latencies);
        assert_eq!(
            latencies.get(video),
            Latency::Stated(Duration::from_millis(30))
        );
        assert_eq!(
            latencies.get(call),
            Latency::Stated(Duration::from_micros(5_250))
        );
        latencies.forget(now, entity);
        assert_eq!(latencies.get(call), Latency::Reading);
        let now = run(now, 1, &asked, &mut controller, &mut own, &mut latencies);
        assert_eq!(
            latencies.get(call),
            Latency::Stated(Duration::from_micros(5_250))
        );
        run(now, 31, &[], &mut controller, &mut own, &mut latencies);
        assert_eq!(
            latencies.get(video),
            Latency::Reading,
            "let go once not asked"
        );
        assert!(latencies.commands.is_empty());
    }
}
