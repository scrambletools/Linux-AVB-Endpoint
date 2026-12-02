//! Cameras: each video talker output on another device that offers MJPEG
//! gets a PipeWire camera here where the file shows it (`cameras`, and the
//! cameras it pins), listed whether or not anything streams. While an app
//! shows one, the daemon binds one of the default entity's camera
//! listeners to the talker, at the size the app took, as its own
//! controller, which other controllers see; 10 s after the last app goes,
//! it lets go, so nothing streams that no one watches (the user,
//! 2026-12-02).
//!
//! - A talker sending another format, H.264 say, is switched to MJPEG of
//!   that size first, which it refuses while its stream runs for another
//!   listener; and set back as it was once the daemon lets go, tried again
//!   while its stream winds down. A talker offering H.264 alone has no
//!   camera: nothing here decodes it.
//! - A camera whose talker refuses, or whose stream fails for want of
//!   bandwidth, shows apps PipeWire's error state with why, and is made
//!   again once no app shows it.
//! - A talker one of the daemon's other video inputs listens to, as a
//!   controller bound it, needs no camera listener: that input shows its
//!   pictures on the camera.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use atdecc::controller::{CommandId, Outcome};
use atdecc::stream_format::StreamFormat;
use atdecc::{AcmpMessageType, EntityId, Instant};
use avb_pipewire::{CameraSpec, VirtualAudio, VirtualCamera};

use super::{In, Listening, Runtime, log};
use crate::connections::{Action, CAMERA_RELEASE, Connections, Seen};
use crate::devices::{DeviceState, RemoteStream};
use crate::discovery::{Discovery, FoundCamera};
use crate::status::{CameraState, CameraStatus};
use crate::video;

/// How long after the daemon lets go of a camera's talker it sets the
/// talker's format back, and again after a refusal: the talker's stream
/// runs on until the listener's withdrawal reaches it, about 2.5 s on the
/// bench's ESP camera (2026-12-02).
const RESTORE_AFTER: Duration = Duration::from_secs(3);

/// How many times it tries to set a talker's format back.
const RESTORE_TRIES: u8 = 5;

/// A camera's PipeWire node name, from its talker output, which never
/// changes, so an app finds the camera it chose again:
/// `avb-cam-<entity id>-out-<output>`.
pub(super) fn node_name(stream: &RemoteStream) -> String {
    format!("avb-cam-{:016x}-out-{}", stream.entity.0, stream.index)
}

/// The sizes a camera offers apps, each with its talker's format: its
/// current format's first where that is MJPEG, as apps take the first
/// they can, then the others in the talker's order.
fn offered(camera: &FoundCamera) -> Vec<(StreamFormat, (u32, u32))> {
    let current = camera
        .formats
        .iter()
        .find(|(format, _)| *format == camera.current)
        .copied();
    current
        .into_iter()
        .chain(
            camera
                .formats
                .iter()
                .copied()
                .filter(|(format, _)| *format != camera.current),
        )
        .collect()
}

/// A camera shown here.
struct Node {
    camera: VirtualCamera,
    offered: Vec<(StreamFormat, (u32, u32))>,
    /// Why it shows nothing, once it failed.
    failed: Option<String>,
}

/// A format command to a camera's talker, on its way.
enum Asked {
    /// Switching it for an app, to bind camera listener `pool` after; the
    /// format it had before.
    Switch {
        stream: RemoteStream,
        pool: u16,
        format: StreamFormat,
        before: StreamFormat,
    },
    /// Setting it back as it was, `tries` left after this.
    Restore {
        stream: RemoteStream,
        format: StreamFormat,
        tries: u8,
    },
}

/// The cameras found on the network, and what the daemon does with them.
pub(super) struct Cameras {
    found: Vec<FoundCamera>,
    nodes: HashMap<RemoteStream, Node>,
    links: Connections,
    pools: u8,
    asked: HashMap<CommandId, Asked>,
    /// Talkers switched to MJPEG for an app: the format each had.
    switched: HashMap<RemoteStream, StreamFormat>,
    /// Formats to set back: each talker's, when, and the tries left.
    restores: Vec<(RemoteStream, StreamFormat, Duration, u8)>,
}

impl Cameras {
    /// With `pools` camera listeners on the default entity.
    pub(super) fn new(pools: u8) -> Self {
        Cameras {
            found: Vec::new(),
            nodes: HashMap::new(),
            links: Connections::new(0, u16::from(pools)).with_release(CAMERA_RELEASE),
            pools,
            asked: HashMap::new(),
            switched: HashMap::new(),
            restores: Vec::new(),
        }
    }

    /// The camera talker output `stream` has here, where it has one.
    pub(super) fn node(&self, stream: &RemoteStream) -> Option<VirtualCamera> {
        self.nodes.get(stream).map(|node| node.camera.clone())
    }

    fn name(&self, stream: &RemoteStream) -> String {
        self.found
            .iter()
            .find(|found| found.stream == *stream)
            .map_or_else(|| stream.to_string(), |found| found.name.clone())
    }
}

impl Runtime {
    /// Takes the cameras the controller found, and gives each the file
    /// shows a PipeWire camera, taking it from one no longer shown, or
    /// whose talker now offers other sizes; one that failed it makes
    /// again once no app shows it. An input already listening to a
    /// camera's talker shows its pictures on it.
    pub(super) fn sync_cameras(&mut self) {
        self.cameras.found = self
            .discovery
            .as_ref()
            .map(Discovery::cameras)
            .unwrap_or_default();
        let pools = self.config.camera_pool();
        if pools != self.cameras.pools {
            self.cameras.links = Connections::new(0, u16::from(pools)).with_release(CAMERA_RELEASE);
            self.cameras.pools = pools;
        }
        let wanted: Vec<FoundCamera> = self
            .cameras
            .found
            .iter()
            .filter(|camera| self.config.shows_camera(&camera.stream))
            .cloned()
            .collect();
        let gone: Vec<RemoteStream> = self
            .cameras
            .nodes
            .iter()
            .filter(
                |(stream, node)| match wanted.iter().find(|camera| camera.stream == **stream) {
                    None => true,
                    Some(camera) => {
                        let mut now: Vec<(u32, u32)> =
                            camera.formats.iter().map(|(_, size)| *size).collect();
                        let mut had: Vec<(u32, u32)> =
                            node.offered.iter().map(|(_, size)| *size).collect();
                        now.sort_unstable();
                        had.sort_unstable();
                        now != had || (node.failed.is_some() && !node.camera.in_use())
                    }
                },
            )
            .map(|(stream, _)| *stream)
            .collect();
        for stream in gone {
            self.cameras.nodes.remove(&stream);
            log(format!("{}: camera removed", node_name(&stream)));
        }
        if wanted.is_empty() {
            return;
        }
        if self.audio.is_none() {
            match VirtualAudio::start() {
                Ok(audio) => self.audio = Some(audio),
                Err(error) => log(format!("no cameras: {error}")),
            }
        }
        let Some(audio) = &self.audio else {
            return;
        };
        let mut made = Vec::new();
        for camera in &wanted {
            if self.cameras.nodes.contains_key(&camera.stream) {
                continue;
            }
            let offered = offered(camera);
            let spec = CameraSpec {
                name: node_name(&camera.stream),
                description: camera.name.clone(),
                sizes: offered.iter().map(|(_, size)| *size).collect(),
                frame_rate: video::CAMERA_RATE,
            };
            match audio.add_camera(spec) {
                Ok(node) => {
                    log(format!(
                        "{}: camera {}, MJPEG at {} sizes",
                        camera.name,
                        node_name(&camera.stream),
                        offered.len()
                    ));
                    self.cameras.nodes.insert(
                        camera.stream,
                        Node {
                            camera: node,
                            offered,
                            failed: None,
                        },
                    );
                    made.push(camera.stream);
                }
                Err(error) => log(format!("{}: no camera: {error}", camera.name)),
            }
        }
        for stream in made {
            self.refeed(stream);
        }
    }

    /// The inputs listening to talker output `stream`, with whether each
    /// is a camera listener.
    fn listening_to(&self, stream: RemoteStream) -> Vec<(In, bool)> {
        let mut found = Vec::new();
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            for at in 0..endpoint.inputs.len() as u16 {
                let bound = endpoint.entity.input_binding(at).is_some_and(|binding| {
                    binding.talker == stream.entity && binding.talker_unique_id == stream.index
                });
                if bound && endpoint.inputs[usize::from(at)].listener.is_some() {
                    found.push((In(index, at), endpoint.in_config(at).is_camera_pool()));
                }
            }
        }
        found
    }

    /// Starts again each video input listening to talker output `stream`,
    /// whose camera just came, so its pictures go to the camera.
    fn refeed(&mut self, stream: RemoteStream) {
        for (input, _) in self.listening_to(stream) {
            let state = self.input(input);
            let video = matches!(
                state.listener,
                Some(Listening::Video(_) | Listening::Camera(_))
            );
            let Some(probed) = state.listening_to.filter(|_| video) else {
                continue;
            };
            self.input_mut(input).listener = None;
            self.start_video(input, probed, &[probed.destination]);
        }
    }

    /// Connects the cameras apps show to the camera listeners, and lets go
    /// of those no app shows, as [`Connections`] decides; then sets back
    /// the formats of the talkers let go of.
    pub(super) fn drive_cameras(&mut self) {
        if self.discovery.is_none() {
            return;
        }
        let now = self.now();
        let since = self.elapsed();
        self.check_camera_listeners();
        // A talker an input of the daemon's other than a camera listener
        // listens to, as a controller bound it, needs none.
        let elsewhere: BTreeSet<RemoteStream> = self
            .cameras
            .nodes
            .keys()
            .copied()
            .filter(|stream| {
                self.listening_to(*stream)
                    .iter()
                    .any(|(_, camera_pool)| !camera_pool)
            })
            .collect();
        // One shown in another size or format than that input takes, as
        // H.264, shows nothing: said so.
        let mismatched: Vec<(RemoteStream, String)> = elsewhere
            .iter()
            .filter_map(|stream| {
                let node = self.cameras.nodes.get(stream)?;
                let chosen = node.camera.chosen()?;
                let found = self
                    .cameras
                    .found
                    .iter()
                    .find(|found| found.stream == *stream)?;
                (node.failed.is_none()
                    && node.camera.in_use()
                    && video::mjpeg_size(found.current) != Some(chosen))
                .then(|| {
                    let why = format!(
                        "{} streams {:#018x} to another of this computer's inputs, not MJPEG \
                         at {}x{}",
                        found.name, found.current.0, chosen.0, chosen.1
                    );
                    (*stream, why)
                })
            })
            .collect();
        for (stream, why) in mismatched {
            self.fail_camera(stream, &why);
        }
        let seen: Vec<Seen> = self
            .cameras
            .nodes
            .iter()
            .map(|(stream, node)| Seen {
                stream: *stream,
                // Shown, once the app's size is settled, and not failed.
                in_use: node.camera.in_use()
                    && node.camera.chosen().is_some()
                    && node.failed.is_none(),
                remote: if elsewhere.contains(stream) {
                    DeviceState::Busy
                } else {
                    DeviceState::Idle
                },
            })
            .collect();
        for action in self.cameras.links.update(since, &seen) {
            match action {
                Action::Connect { stream, pool } => self.connect_camera(now, stream, pool),
                Action::Disconnect { stream, pool } => self.disconnect_camera(stream, pool),
            }
        }
        self.send_restores(now, since);
    }

    /// Lets go of each camera whose listener another controller bound
    /// elsewhere, or unbound, since the daemon bound it; then says which
    /// camera listeners other controllers hold, which no camera takes.
    fn check_camera_listeners(&mut self) {
        let Some(index) = self.default_index() else {
            return;
        };
        let links = self.cameras.links.links();
        for (stream, pool) in &links {
            let Some(input) = self.endpoints[index].camera_input(*pool) else {
                continue;
            };
            // Asked for: its format switch, then its bind, are on the way.
            let switching = self.cameras.asked.values().any(|asked| {
                matches!(asked, Asked::Switch { stream: switched, .. } if switched == stream)
            });
            if !switching
                && self.cameras.links.state(stream) == Some(DeviceState::Connected)
                && !self.binds_own(index, input, *stream)
            {
                log(format!(
                    "{}: another controller took its camera listener",
                    self.cameras.name(stream)
                ));
                self.cameras.links.connected(stream, false);
            }
        }
        let ours: Vec<u16> = links.iter().map(|(_, pool)| *pool).collect();
        let endpoint = &self.endpoints[index];
        let held: Vec<u16> = (0u16..)
            .map_while(|pool| endpoint.camera_input(pool).map(|input| (pool, input)))
            .filter(|(pool, input)| {
                !ours.contains(pool) && endpoint.entity.input_binding(*input).is_some()
            })
            .map(|(pool, _)| pool)
            .collect();
        self.cameras.links.set_held_listeners(held);
    }

    /// Connects camera `stream` to camera listener `pool`, at the size the
    /// app took: its talker switched to that size first, where it sends
    /// another.
    fn connect_camera(&mut self, now: Instant, stream: RemoteStream, pool: u16) {
        let name = self.cameras.name(&stream);
        // Its talker stays as it is now: shown again before it was set back.
        self.cameras
            .restores
            .retain(|(restoring, ..)| *restoring != stream);
        let chosen = self
            .cameras
            .nodes
            .get(&stream)
            .and_then(|node| node.camera.chosen());
        let found = self
            .cameras
            .found
            .iter()
            .find(|found| found.stream == stream)
            .cloned();
        let (Some(size), Some(found)) = (chosen, found) else {
            self.cameras.links.connected(&stream, false);
            return;
        };
        let wanted = if video::mjpeg_size(found.current) == Some(size) {
            Some(found.current)
        } else {
            found
                .formats
                .iter()
                .find(|(_, offered)| *offered == size)
                .map(|(format, _)| *format)
        };
        let Some(wanted) = wanted else {
            let why = format!("{name} offers no MJPEG at {}x{}", size.0, size.1);
            self.fail_camera(stream, &why);
            self.cameras.links.connected(&stream, false);
            return;
        };
        if wanted == found.current {
            self.bind_camera(stream, pool, wanted);
            return;
        }
        let Some(discovery) = self.discovery.as_mut() else {
            self.cameras.links.connected(&stream, false);
            return;
        };
        let command = discovery.set_output_format(now, (stream.entity, stream.index), wanted);
        self.cameras.asked.insert(
            command,
            Asked::Switch {
                stream,
                pool,
                format: wanted,
                before: found.current,
            },
        );
        log(format!(
            "{name}: switching it from {:#018x} to MJPEG {}x{} for an app",
            found.current.0, size.0, size.1
        ));
    }

    /// Binds camera listener `pool` to camera `stream`'s talker at
    /// `format`, as the daemon's controller would, given to the entity
    /// here: its probe of the talker, listening and pictures go on as any
    /// bound video input's.
    fn bind_camera(&mut self, stream: RemoteStream, pool: u16, format: StreamFormat) {
        let name = self.cameras.name(&stream);
        let index = self.default_index();
        let input = index.and_then(|index| self.endpoints[index].camera_input(pool));
        let (Some(index), Some(input)) = (index, input) else {
            log(format!("{name}: no camera listener to connect it with"));
            self.cameras.links.connected(&stream, false);
            return;
        };
        // Bound since this turn began, by another controller: theirs.
        if self.endpoints[index].entity.input_binding(input).is_some() {
            log(format!(
                "{name}: camera listener {} is another controller's",
                pool + 1
            ));
            self.cameras.links.connected(&stream, false);
            return;
        }
        self.set_own_format(index, atdecc::DescriptorType::STREAM_INPUT, input, format);
        self.own_acmp(
            index,
            AcmpMessageType::BIND_RX_COMMAND,
            (stream.entity, stream.index),
            input,
        );
        self.cameras.links.connected(&stream, true);
        log(format!("{name}: connected to camera listener {}", pool + 1));
        // Used once, a camera stays in "pinned" mode too.
        if !self.config.is_camera_pinned(&stream) {
            self.write_back(|config| {
                config.pin_camera(stream, &name, true);
            });
        }
    }

    /// Lets go of camera `stream`: camera listener `pool` is unbound, where
    /// it is still bound as the daemon bound it, and its talker set back
    /// to the format it had, where the daemon switched it.
    fn disconnect_camera(&mut self, stream: RemoteStream, pool: u16) {
        if let Some(index) = self.default_index()
            && let Some(input) = self.endpoints[index].camera_input(pool)
            && self.binds_own(index, input, stream)
        {
            self.own_acmp(
                index,
                AcmpMessageType::UNBIND_RX_COMMAND,
                (stream.entity, stream.index),
                input,
            );
        }
        if let Some(before) = self.cameras.switched.get(&stream).copied() {
            let at = self.elapsed() + RESTORE_AFTER;
            self.cameras
                .restores
                .push((stream, before, at, RESTORE_TRIES));
        }
        log(format!("{}: released", self.cameras.name(&stream)));
    }

    /// Sends the format restores that are due.
    fn send_restores(&mut self, now: Instant, since: Duration) {
        let due: Vec<(RemoteStream, StreamFormat, u8)> = self
            .cameras
            .restores
            .iter()
            .filter(|(.., at, _)| *at <= since)
            .map(|(stream, format, _, tries)| (*stream, *format, *tries))
            .collect();
        self.cameras.restores.retain(|(.., at, _)| *at > since);
        let Some(discovery) = self.discovery.as_mut() else {
            return;
        };
        for (stream, format, tries) in due {
            let command = discovery.set_output_format(now, (stream.entity, stream.index), format);
            self.cameras.asked.insert(
                command,
                Asked::Restore {
                    stream,
                    format,
                    tries: tries.saturating_sub(1),
                },
            );
        }
    }

    /// Takes in how a format command to a camera's talker went; whether
    /// `command` was one.
    pub(super) fn camera_finished(&mut self, command: CommandId, outcome: Outcome) -> bool {
        let Some(asked) = self.cameras.asked.remove(&command) else {
            return false;
        };
        let done = outcome == Outcome::Done;
        match asked {
            Asked::Switch {
                stream,
                pool,
                format,
                before,
            } => {
                // Let go of while its switch was on the way.
                if self.cameras.links.pool(&stream) != Some(pool) {
                    if done {
                        self.cameras.switched.entry(stream).or_insert(before);
                        let at = self.elapsed() + RESTORE_AFTER;
                        self.cameras
                            .restores
                            .push((stream, before, at, RESTORE_TRIES));
                    }
                    return true;
                }
                if done {
                    self.cameras.switched.entry(stream).or_insert(before);
                    self.bind_camera(stream, pool, format);
                } else {
                    let why = format!(
                        "{} refused MJPEG, its stream running for another listener in \
                         another format",
                        self.cameras.name(&stream)
                    );
                    self.fail_camera(stream, &why);
                    self.cameras.links.connected(&stream, false);
                }
            }
            Asked::Restore {
                stream,
                format,
                tries,
            } => {
                let name = self.cameras.name(&stream);
                if done {
                    self.cameras.switched.remove(&stream);
                    log(format!("{name}: set back to {:#018x}", format.0));
                } else if tries > 0 {
                    let at = self.elapsed() + RESTORE_AFTER;
                    self.cameras.restores.push((stream, format, at, tries));
                } else {
                    self.cameras.switched.remove(&stream);
                    log(format!(
                        "{name}: could not set it back to {:#018x}; it stays MJPEG",
                        format.0
                    ));
                }
            }
        }
        true
    }

    /// Camera `stream` shows nothing, for `why`: its node says so to the
    /// apps showing it, until made again.
    fn fail_camera(&mut self, stream: RemoteStream, why: &str) {
        log(format!("{}: unavailable: {why}", node_name(&stream)));
        if let Some(node) = self.cameras.nodes.get_mut(&stream)
            && node.failed.is_none()
        {
            node.camera.fail(why);
            node.failed = Some(why.to_owned());
        }
    }

    /// A camera listener whose talker failed, for `why`: its camera shows
    /// nothing.
    pub(super) fn camera_talker_failed(&mut self, input: In, why: &str) {
        if !self.endpoints[input.0].in_config(input.1).is_camera_pool() {
            return;
        }
        let Some(binding) = self.endpoints[input.0].entity.input_binding(input.1) else {
            return;
        };
        let stream = RemoteStream::source(binding.talker, binding.talker_unique_id);
        let why = format!("{}: {why}", self.cameras.name(&stream));
        self.fail_camera(stream, &why);
    }

    /// At a stop, sets back the formats of the talkers switched for apps,
    /// once, which a talker still streaming refuses.
    pub(super) fn restore_cameras_at_stop(&mut self) {
        let now = self.now();
        let switched: Vec<(RemoteStream, StreamFormat)> = self
            .cameras
            .switched
            .iter()
            .map(|(stream, format)| (*stream, *format))
            .collect();
        if let Some(discovery) = self.discovery.as_mut() {
            for (stream, format) in switched {
                discovery.set_output_format(now, (stream.entity, stream.index), format);
            }
        }
    }

    /// The cameras as the status lists them: each found, whether it has a
    /// camera here and how it stands; then each pinned that is not on the
    /// network.
    pub(super) fn camera_statuses(&self) -> Vec<CameraStatus> {
        let cameras = &self.cameras;
        let mut statuses: Vec<CameraStatus> = cameras
            .found
            .iter()
            .map(|found| {
                let stream = found.stream;
                let node = cameras.nodes.get(&stream);
                let in_use = node.is_some_and(|node| node.camera.in_use());
                let failed = node.and_then(|node| node.failed.clone());
                let state = if failed.is_some() {
                    CameraState::Unavailable
                } else {
                    match cameras.links.state(&stream) {
                        Some(DeviceState::Connected) => CameraState::Connected,
                        Some(DeviceState::NoTalker) => CameraState::NoListener,
                        _ if in_use => CameraState::Connecting,
                        _ => CameraState::Idle,
                    }
                };
                CameraStatus {
                    entity_id: format!("0x{:016x}", stream.entity.0),
                    index: stream.index,
                    name: found.name.clone(),
                    shown: self.config.shows_camera(&stream),
                    pinned: self.config.is_camera_pinned(&stream),
                    node: node.map(|_| node_name(&stream)),
                    sizes: found
                        .formats
                        .iter()
                        .map(|(_, (width, height))| format!("{width}x{height}"))
                        .collect(),
                    format: Some(format!("{:#018x}", found.current.0)),
                    state,
                    why: failed,
                }
            })
            .collect();
        for entry in &self.config.camera {
            let Some(stream) = entry.stream() else {
                continue;
            };
            if cameras.found.iter().any(|found| found.stream == stream) {
                continue;
            }
            statuses.push(CameraStatus {
                entity_id: format!("0x{:016x}", stream.entity.0),
                index: stream.index,
                name: entry.name.clone(),
                pinned: true,
                state: CameraState::Offline,
                ..CameraStatus::default()
            });
        }
        statuses.sort_by(|one, other| {
            (&one.name, &one.entity_id, one.index).cmp(&(
                &other.name,
                &other.entity_id,
                other.index,
            ))
        });
        statuses
    }

    /// A camera listener's talker, as a camera's node shows it: the node
    /// of talker output `talker`, where it has one.
    pub(super) fn camera_of(&self, talker: (EntityId, u16)) -> Option<VirtualCamera> {
        self.cameras.node(&RemoteStream::source(talker.0, talker.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera offers its talker's current MJPEG size first, then the
    /// others as the talker lists them; one sending H.264 offers them in
    /// its own order.
    #[test]
    fn the_current_size_comes_first() {
        let formats: Vec<(StreamFormat, (u32, u32))> = [(800, 640), (1280, 960), (1920, 1080)]
            .into_iter()
            .map(|(width, height)| {
                (
                    avb_stream::cvf::mjpeg_format(1, width, height),
                    (width, height),
                )
            })
            .collect();
        let mut camera = FoundCamera {
            stream: RemoteStream::source(EntityId(0x8c1f_6436_c180_0000), 2),
            name: "esp-cam Video Stream Out".into(),
            formats: formats.clone(),
            current: formats[1].0,
        };
        let sizes = |camera: &FoundCamera| -> Vec<(u32, u32)> {
            offered(camera).iter().map(|(_, size)| *size).collect()
        };
        assert_eq!(sizes(&camera), [(1280, 960), (800, 640), (1920, 1080)]);
        camera.current = avb_stream::cvf::h264_format();
        assert_eq!(sizes(&camera), [(800, 640), (1280, 960), (1920, 1080)]);
        assert_eq!(node_name(&camera.stream), "avb-cam-8c1f6436c1800000-out-2");
    }
}
