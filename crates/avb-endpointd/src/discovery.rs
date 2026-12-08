//! The daemon's controller, `FF-FB` in its entity ID's instance octets
//! beside triib's controller (`FF-FE`), triib-cli's (`FF-FD`) and plaa's
//! (`FF-FC`): it finds the other devices on the network and reads their
//! stream inputs and outputs, for the network devices. It advertises no
//! entity of its own, so nothing new shows in controllers' lists, and it
//! lists no entity advertised from one of this computer's network cards,
//! as this computer's own entities get no network device: not the other
//! daemon's on a second card on the same network, either.

use std::path::Path;
use std::time::Duration;

use atdecc::controller::{CommandId, Config, Controller, Event, Outcome};
use atdecc::descriptor::DescriptorType;
use atdecc::{EntityId, Instant};
use avb_net::MacAddress;

use atdecc::stream_format::StreamFormat;

use crate::devices::{FoundStream, RemoteStream};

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
                Event::EntityOnline(_)
                | Event::EntityOffline(..)
                | Event::EntityRestarted(_)
                | Event::EntityEnumerated(_)
                | Event::EntityModelChanged(_)
                | Event::EnumerationFailed(..) => self.changed = true,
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
                    if descriptor.is_media_clock() || (daemon && is_pool(descriptor.object_name)) {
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
                    let name = stream_name(
                        &device,
                        descriptor.object_name,
                        model.localized(descriptor.localized_description),
                        (input, index),
                        several,
                    );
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
                let name = stream_name(
                    &device,
                    descriptor.object_name,
                    model.localized(descriptor.localized_description),
                    (false, index),
                    false,
                );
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
/// own, else the stream's localized description, as many devices name
/// their streams only there (a MOTU 8D's "Input Stream 1"). A stream with
/// neither takes its number where the device has `several` that way, so
/// its devices don't all read alike, and the device's name alone where
/// it is the only one. `stream` is whether it is an input, and its index.
fn stream_name(
    device: &str,
    own: &str,
    localized: Option<&str>,
    stream: (bool, u16),
    several: bool,
) -> String {
    let (input, index) = stream;
    match Some(own).filter(|name| !name.is_empty()).or(localized) {
        Some(name) => format!("{device} {name}"),
        None if several => {
            let way = if input { "Input" } else { "Output" };
            format!("{device} {way} {}", u32::from(index) + 1)
        }
        None => device.to_owned(),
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
/// entity's pool streams, by the names the daemon gives them.
fn is_pool(name: &str) -> bool {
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
    fn streams_named_only_in_their_localized_strings_read_apart() {
        // A MOTU 8D names its four inputs only in localized strings.
        assert_eq!(
            stream_name("8D", "", Some("Input Stream 3"), (true, 2), true),
            "8D Input Stream 3"
        );
        assert_eq!(
            stream_name("brain", "Listen", Some("Other"), (true, 0), false),
            "brain Listen"
        );
        // With no name at all, numbered where there are several that way,
        // from 1 as a person counts.
        assert_eq!(stream_name("8D", "", None, (true, 3), true), "8D Input 4");
        assert_eq!(stream_name("8D", "", None, (false, 0), true), "8D Output 1");
        assert_eq!(
            stream_name("Mac mini", "", None, (true, 0), false),
            "Mac mini"
        );
    }

    #[test]
    fn another_daemons_pool_streams_are_told_apart() {
        assert!(is_pool("Destination 1") && is_pool("Source 4"));
        assert!(!is_pool("Playback") && !is_pool("Source") && !is_pool("Source A"));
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
