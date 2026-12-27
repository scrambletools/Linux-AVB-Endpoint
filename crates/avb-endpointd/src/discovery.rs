//! The daemon's controller, `FF-FB` in its entity ID's instance octets
//! beside triib's controller (`FF-FE`), triib-cli's (`FF-FD`) and plaa's
//! (`FF-FC`): it finds the other devices on the network and reads their
//! stream inputs and outputs, for the network devices. It advertises no
//! entity of its own, so nothing new shows in controllers' lists, and it
//! lists no entity advertised from one of this computer's network cards,
//! as this computer's own entities get no network device: not the other
//! daemon's on a second card on the same network, either.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use atdecc::controller::{CommandId, Config, Controller, Event, Outcome};
use atdecc::descriptor::DescriptorType;
use atdecc::{EntityId, Instant};
use avb_net::MacAddress;

use atdecc::stream_format::StreamFormat;

use crate::devices::{self, FoundStream, RemoteStream};
use crate::ring::{NetEntity, NetStream, Remote, StreamKind};

/// A video talker output on another device that sends MJPEG, as the
/// controller read it: a camera apps may show here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundCamera {
    pub stream: RemoteStream,
    /// The device's name and the stream's.
    pub name: String,
    /// Each MJPEG format it offers, with its picture size, in the order it
    /// lists them.
    pub formats: Vec<(StreamFormat, (u32, u32))>,
    /// Its current format, MJPEG or not.
    pub current: StreamFormat,
}

/// The instance octet of the daemon's controller.
pub const CONTROLLER_INSTANCE: u8 = 0xfb;

/// Where Linux lists the computer's network interfaces.
const NET: &str = "/sys/class/net";

/// How often the daemon reads this computer's network cards again, for a
/// card plugged in after it started.
const CARDS_EVERY: Duration = Duration::from_secs(10);

/// The controller, and whether what it knows of the network changed since
/// the daemon last asked.
pub struct Discovery {
    controller: Controller,
    mac: MacAddress,
    /// The addresses of this computer's network cards, read from
    /// `/sys/class/net`: entities advertised from any of them, or from
    /// `mac`, are this computer's own.
    cards: Vec<MacAddress>,
    /// When to read the cards again.
    cards_due: Option<Instant>,
    changed: bool,
    /// What it knows of the network changed this many times, for apps
    /// watching it.
    revision: u64,
    /// The entities whose model it read whole since they came.
    enumerated: HashSet<EntityId>,
    buffer: Vec<u8>,
    /// The commands the daemon asked for that finished, and how.
    finished: Vec<(CommandId, Outcome)>,
}

impl Discovery {
    pub fn new(mac: MacAddress) -> Self {
        let mut config = Config::new(crate::entity_id(mac, CONTROLLER_INSTANCE));
        // Only what the network devices need: each entity's descriptors and
        // its notifications, which keep its streams' formats and bindings
        // current.
        config.network_info = false;
        config.read_mappings = false;
        config.media_clock_info = false;
        config.read_counters = false;
        config.read_transit_times = false;
        config.read_configurations = false;
        config.read_talker_state = false;
        config.lite_status = false;
        config.wireless_status = false;
        config.read_logos = false;
        config.own_mac = Some(mac);
        config.advertise = None;
        let mut controller = Controller::new(config);
        // Everything already on the network answers at once, rather than
        // at its next advertisement.
        controller.discover(None);
        Discovery {
            controller,
            mac,
            cards: cards(Path::new(NET)),
            cards_due: None,
            changed: true,
            revision: 0,
            enumerated: HashSet::new(),
            buffer: vec![0; 1500],
            finished: Vec::new(),
        }
    }

    pub fn handle_frame(&mut self, now: Instant, source: MacAddress, bytes: &[u8]) {
        let _ = self.controller.handle_frame(now, source, bytes);
        self.take_events();
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        self.controller.handle_timeout(now);
        self.take_events();
        match self.cards_due {
            None => self.cards_due = Some(now + CARDS_EVERY),
            Some(due) if now >= due => {
                self.cards_due = Some(now + CARDS_EVERY);
                let cards = cards(Path::new(NET));
                if cards != self.cards {
                    self.cards = cards;
                    self.changed = true;
                }
            }
            Some(_) => {}
        }
    }

    /// Whether `mac` is this computer's: its interface's own, or another
    /// of its network cards'.
    fn is_local(&self, mac: MacAddress) -> bool {
        mac == self.mac || self.cards.contains(&mac)
    }

    pub fn poll_timeout(&self) -> Option<Instant> {
        self.controller.poll_timeout()
    }

    /// The next frame to send: its destination, and the frame from the
    /// AVTP subtype on.
    pub fn poll_transmit(&mut self) -> Option<(MacAddress, Vec<u8>)> {
        let transmit = self.controller.poll_transmit(&mut self.buffer).ok()??;
        Some((
            transmit.destination,
            self.buffer[..transmit.length].to_vec(),
        ))
    }

    /// The controller's entity ID.
    pub fn entity_id(&self) -> EntityId {
        self.controller.entity_id()
    }

    /// Binds a listener's stream input to a talker's output, as its
    /// controller (CONNECT_RX, which Milan calls BIND_RX).
    pub fn connect(
        &mut self,
        now: Instant,
        talker: (EntityId, u16),
        listener: (EntityId, u16),
    ) -> CommandId {
        self.controller.connect(now, talker, listener)
    }

    /// Unbinds a listener's stream input (DISCONNECT_RX).
    pub fn disconnect(&mut self, now: Instant, listener: (EntityId, u16)) -> CommandId {
        self.controller.disconnect(now, listener)
    }

    /// Sets a talker output's format (SET_STREAM_FORMAT), which a talker
    /// refuses while its stream runs.
    pub fn set_output_format(
        &mut self,
        now: Instant,
        talker: (EntityId, u16),
        format: StreamFormat,
    ) -> CommandId {
        self.controller.set_stream_format(
            now,
            talker.0,
            DescriptorType::STREAM_OUTPUT,
            talker.1,
            format,
        )
    }

    /// The commands that finished since the last call, and how.
    pub fn take_finished(&mut self) -> Vec<(CommandId, Outcome)> {
        std::mem::take(&mut self.finished)
    }

    /// Whether the controller knows `entity` to be on the network, so a
    /// command to it goes out rather than failing at once.
    pub fn knows(&self, entity: EntityId) -> bool {
        self.controller
            .entities()
            .any(|known| known.entity_id() == entity)
    }

    /// Whether an entity came, went or changed since the last call.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    fn take_events(&mut self) {
        while let Some(event) = self.controller.poll_event() {
            match event {
                Event::EntityOffline(entity, _) | Event::EntityRestarted(entity) => {
                    self.enumerated.remove(&entity);
                    self.changed = true;
                    self.revision += 1;
                }
                Event::EntityEnumerated(entity) => {
                    self.enumerated.insert(entity);
                    self.changed = true;
                    self.revision += 1;
                }
                Event::EntityOnline(_)
                | Event::EntityModelChanged(_)
                | Event::EnumerationFailed(..) => {
                    self.changed = true;
                    self.revision += 1;
                }
                Event::CommandFinished(command, outcome) => {
                    self.finished.push((command, outcome));
                }
                _ => {}
            }
        }
    }

    /// The stream inputs and outputs of the entities read so far, other
    /// than those advertised from this computer. A stream input bound to
    /// any talker output but one of `pool`, the default entity's pool
    /// talkers, is busy.
    pub fn found(&self, pool: &[(EntityId, u16)]) -> Vec<FoundStream> {
        let mut found = Vec::new();
        for entity in self.controller.entities() {
            if self.is_local(entity.mac) {
                continue;
            }
            let id = entity.entity_id();
            let Some(model) = self.controller.model(id) else {
                continue;
            };
            // Another computer's daemon: its pool streams are no speaker
            // or microphone, only its default entity's own are.
            let daemon = crate::is_device_model(entity.adp.entity_model_id);
            let device = model
                .entity_name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("0x{:016x}", id.0));
            for input in [true, false] {
                let several = model
                    .streams(input)
                    .filter(|descriptor| !descriptor.is_media_clock())
                    .count()
                    > 1;
                for descriptor in model.streams(input) {
                    if descriptor.is_media_clock()
                        || (daemon && is_pool(descriptor.object_name, descriptor.formats()))
                    {
                        continue;
                    }
                    let index = descriptor.index;
                    let stream = if input {
                        RemoteStream::destination(id, index)
                    } else {
                        RemoteStream::source(id, index)
                    };
                    let descriptor_type = if input {
                        DescriptorType::STREAM_INPUT
                    } else {
                        DescriptorType::STREAM_OUTPUT
                    };
                    let format = model
                        .stream_info(descriptor_type, index)
                        .map(|info| info.stream_format)
                        .unwrap_or(descriptor.current_format);
                    let current = format.channels();
                    let mut accepted: Vec<u16> = descriptor
                        .formats()
                        .filter_map(|format| format.channels())
                        .collect();
                    accepted.sort_unstable();
                    accepted.dedup();
                    let bound_to = if input {
                        model
                            .binding(index)
                            .and_then(|binding| binding.talker_stream())
                    } else {
                        None
                    };
                    let busy = is_busy(bound_to, pool);
                    let name =
                        stream_name(&device, descriptor.object_name, (input, index), several);
                    found.push(FoundStream {
                        stream,
                        name,
                        accepted,
                        current,
                        format: Some(format),
                        busy,
                        bound_to,
                    });
                }
            }
        }
        found
    }
}

impl Discovery {
    /// How many times what it knows of the network changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The entities whose model it read whole, this computer's among
    /// them, by entity ID.
    pub fn net_entities(&self) -> Vec<NetEntity> {
        let mut listed = Vec::new();
        for entity in self.controller.entities() {
            let id = entity.entity_id();
            if !self.enumerated.contains(&id) {
                continue;
            }
            let Some(model) = self.controller.model(id) else {
                continue;
            };
            let descriptor = model.entity();
            let localized = |reference| model.localized(reference).unwrap_or_default().to_owned();
            let streams = |input: bool| -> Vec<NetStream> {
                let descriptor_type = if input {
                    DescriptorType::STREAM_INPUT
                } else {
                    DescriptorType::STREAM_OUTPUT
                };
                model
                    .streams(input)
                    .map(|stream| {
                        let format = model
                            .stream_info(descriptor_type, stream.index)
                            .map(|info| info.stream_format)
                            .unwrap_or(stream.current_format);
                        let kind = if stream.is_media_clock() {
                            StreamKind::Clock
                        } else if format.is_video() {
                            StreamKind::Video
                        } else {
                            StreamKind::Audio
                        };
                        let bound_to = input
                            .then(|| model.binding(stream.index)?.talker_stream())
                            .flatten()
                            .map(|(talker, index)| Remote {
                                entity: talker.0,
                                index,
                            });
                        NetStream {
                            index: stream.index,
                            name: stream.object_name.to_owned(),
                            kind,
                            current_format: format.0,
                            formats: stream.formats().map(|offered| offered.0).collect(),
                            channels: format.channels().unwrap_or_default(),
                            bound_to,
                        }
                    })
                    .collect()
            };
            listed.push(NetEntity {
                entity_id: id.0,
                model_id: entity.adp.entity_model_id.0,
                name: model.entity_name().unwrap_or_default().to_owned(),
                vendor_name: descriptor
                    .as_ref()
                    .map(|descriptor| localized(descriptor.vendor_name))
                    .unwrap_or_default(),
                model_name: descriptor
                    .as_ref()
                    .map(|descriptor| localized(descriptor.model_name))
                    .unwrap_or_default(),
                mac: entity.mac.0,
                here: self.is_local(entity.mac),
                inputs: streams(true),
                outputs: streams(false),
            });
        }
        listed.sort_by_key(|entity| entity.entity_id);
        listed
    }

    /// The video talker outputs of the entities read so far that offer
    /// MJPEG of a size, other than those advertised from this computer:
    /// a talker offering H.264 alone is no camera here.
    pub fn cameras(&self) -> Vec<FoundCamera> {
        let mut cameras = Vec::new();
        for entity in self.controller.entities() {
            if self.is_local(entity.mac) {
                continue;
            }
            let id = entity.entity_id();
            let Some(model) = self.controller.model(id) else {
                continue;
            };
            let device = model
                .entity_name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("0x{:016x}", id.0));
            for descriptor in model.streams(false) {
                let formats: Vec<(StreamFormat, (u32, u32))> = descriptor
                    .formats()
                    .filter_map(|format| Some((format, crate::video::mjpeg_size(format)?)))
                    .collect();
                if formats.is_empty() {
                    continue;
                }
                let index = descriptor.index;
                let current = model
                    .stream_info(DescriptorType::STREAM_OUTPUT, index)
                    .map(|info| info.stream_format)
                    .unwrap_or(descriptor.current_format);
                // Its own name, else its localized description, as many
                // devices name their streams only there.
                let stream_name = Some(descriptor.object_name)
                    .filter(|name| !name.is_empty())
                    .or_else(|| model.localized(descriptor.localized_description));
                let name = match stream_name {
                    Some(stream_name) => format!("{device} {stream_name}"),
                    None => device.clone(),
                };
                cameras.push(FoundCamera {
                    stream: RemoteStream::source(id, index),
                    name,
                    formats,
                    current,
                });
            }
        }
        cameras
    }
}

/// The addresses of the network cards `net` lists, as `/sys/class/net`
/// does: each interface with a device behind it. A veth, a bridge or a
/// tunnel has none, and what is at a veth's other end or behind a VM's
/// tap is another computer on the network. None where there is no such
/// folder, as off Linux.
fn cards(net: &Path) -> Vec<MacAddress> {
    let Ok(interfaces) = std::fs::read_dir(net) else {
        return Vec::new();
    };
    let mut cards: Vec<MacAddress> = interfaces
        .flatten()
        .map(|interface| interface.path())
        .filter(|path| path.join("device").exists())
        .filter_map(|path| std::fs::read_to_string(path.join("address")).ok())
        .filter_map(|address| address.trim().parse().ok())
        .collect();
    cards.sort_unstable();
    cards.dedup();
    cards
}

/// What a stream's device is called: the device's name and the stream's
/// own. A stream without one takes its number where the device has
/// `several` that way, so its devices don't all read alike (a MOTU 8D's
/// four inputs), and the device's name alone where it is the only one.
/// `stream` is whether it is an input, and its index.
///
/// Not the localized description, as cameras take: a device's strings
/// come after its streams, and a PipeWire device keeps the name it was
/// made with, so it would depend on which came first, and a speaker of
/// one stream would read "<device> Audio Stream In" (2026-12-08).
fn stream_name(device: &str, own: &str, stream: (bool, u16), several: bool) -> String {
    let (input, index) = stream;
    if !own.is_empty() {
        format!("{device} {own}")
    } else if several {
        let way = if input { "Input" } else { "Output" };
        format!("{device} {way} {}", u32::from(index) + 1)
    } else {
        device.to_owned()
    }
}

/// Whether a listener bound to `bound_to` is someone else's: bound to any
/// talker output but the daemon's pool talkers, `pool`. That includes
/// this computer's other talkers, plaa's, triib's and the default
/// entity's own outputs, whose bindings are their controllers' to make.
fn is_busy(bound_to: Option<(EntityId, u16)>, pool: &[(EntityId, u16)]) -> bool {
    bound_to.is_some_and(|talker| !pool.contains(&talker))
}

/// Whether a stream of another computer's daemon is one of its default
/// entity's pool streams, by the names the daemon gives them, or where a
/// controller gave one another, by its formats: only a pool stream's are
/// all up-to formats.
fn is_pool(name: &str, formats: impl Iterator<Item = StreamFormat>) -> bool {
    let mut formats = formats.peekable();
    if formats.peek().is_some() && formats.all(|format| devices::exact(format) != format) {
        return true;
    }
    ["Destination ", "Source ", "Camera "].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|number| number.parse::<u16>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_computers_cards_are_the_interfaces_with_a_device() {
        let net = std::env::temp_dir().join(format!("avb-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&net);
        let interface = |name: &str, address: &str, card: bool| {
            let path = net.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("address"), format!("{address}\n")).unwrap();
            if card {
                std::fs::create_dir(path.join("device")).unwrap();
            }
        };
        // Two cards on one network, as a desktop with two daemons has.
        interface("enp6s0", "a0:10:a3:a8:11:40", true);
        interface("enp5s0", "a0:10:a3:a8:11:3f", true);
        // Neither a veth, whose other end is another computer, nor the
        // loopback, nor a tunnel without an address.
        interface("v0", "2a:b1:f8:2b:bd:f7", false);
        interface("lo", "00:00:00:00:00:00", false);
        interface("tailscale0", "", false);
        assert_eq!(
            cards(&net),
            [
                MacAddress([0xa0, 0x10, 0xa3, 0xa8, 0x11, 0x3f]),
                MacAddress([0xa0, 0x10, 0xa3, 0xa8, 0x11, 0x40]),
            ]
        );
        std::fs::remove_dir_all(&net).unwrap();
        assert!(cards(&net).is_empty());
    }

    #[test]
    fn unnamed_streams_of_one_device_read_apart() {
        // A stream's own name, as before.
        assert_eq!(
            stream_name("brain", "Listen", (true, 0), false),
            "brain Listen"
        );
        // A MOTU 8D's four inputs have none: numbered from 1, as a person
        // counts, where there are several that way.
        assert_eq!(stream_name("8D", "", (true, 3), true), "8D Input 4");
        assert_eq!(stream_name("8D", "", (false, 0), true), "8D Output 1");
        // The only one that way: the device's name alone, as before.
        assert_eq!(stream_name("Synthia", "", (true, 0), false), "Synthia");
    }

    fn none() -> impl Iterator<Item = StreamFormat> {
        std::iter::empty()
    }

    #[test]
    fn another_daemons_pool_streams_are_told_apart() {
        // One a controller renamed, by its up-to formats.
        let formats = avb_stream::formats::offered(8, false);
        let pool = formats.iter().copied().map(devices::up_to);
        assert!(is_pool("Lobby", pool));
        assert!(!is_pool("Lobby", formats.into_iter()));
        assert!(is_pool("Destination 1", none()) && is_pool("Source 4", none()));
        assert!(
            !is_pool("Playback", none())
                && !is_pool("Source", none())
                && !is_pool("Source A", none())
        );
    }

    #[test]
    fn a_listener_bound_to_another_of_this_computers_talkers_is_busy() {
        let mac = MacAddress([0xa0, 0x10, 0xa3, 0xa5, 0x17, 0x26]);
        let default = crate::entity_id(mac, 0x70);
        // The default entity's pool talkers, after its own output 0.
        let pool = [(default, 1), (default, 2)];
        assert!(!is_busy(None, &pool));
        assert!(!is_busy(Some((default, 2)), &pool));
        // The default entity's own stream, as plaa's bench talker is, and
        // another entity of this computer's, as triib's would be.
        assert!(is_busy(Some((default, 0)), &pool));
        assert!(is_busy(Some((crate::entity_id(mac, 0x71), 1)), &pool));
        assert!(is_busy(Some((EntityId(0x001b_92ff_fe01_23ab), 0)), &pool));
        // With no pool, every binding is someone else's.
        assert!(is_busy(Some((default, 1)), &[]));
    }
}
