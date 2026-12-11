//! An app's own entity, and the entities the daemon's controller reads on
//! the network, through the app socket: each packet a kind, the version,
//! then TOML.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::PoisonError;

use serde::{Deserialize, Serialize};

use super::{ANSWER, App, BAD_REQUEST, Error, Remote, StreamRef, VERSION, connect, receive, send};
use crate::config::AppStream;

/// An app's ask, `T`.
pub(crate) const ASK: u8 = b'T';
/// The daemon's answer or event, `S`.
pub(crate) const ANSWERED: u8 = b'S';
/// The longest packet either side reads.
pub(crate) const PACKET_MAX: usize = 1 << 20;

/// The entity an app owns, as [`App::entity`] made or found it, running
/// with its rings made: its streams as the app asked for them, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntity {
    pub instance: u8,
    #[serde(with = "crate::hex::number")]
    pub entity_id: u64,
    #[serde(default, rename = "input")]
    pub inputs: Vec<StreamRef>,
    #[serde(default, rename = "output")]
    pub outputs: Vec<StreamRef>,
}

/// An entity on the network, as the daemon's controller read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetEntity {
    #[serde(with = "crate::hex::number")]
    pub entity_id: u64,
    #[serde(with = "crate::hex::number")]
    pub model_id: u64,
    pub name: String,
    #[serde(default)]
    pub vendor_name: String,
    #[serde(default)]
    pub model_name: String,
    pub mac: [u8; 6],
    /// Advertised from this computer: the daemon's own, or another's on
    /// another of its network cards.
    #[serde(default)]
    pub here: bool,
    #[serde(default, rename = "input")]
    pub inputs: Vec<NetStream>,
    #[serde(default, rename = "output")]
    pub outputs: Vec<NetStream>,
}

/// A stream input or output of an entity on the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetStream {
    pub index: u16,
    pub name: String,
    pub kind: StreamKind,
    #[serde(with = "crate::hex::number")]
    pub current_format: u64,
    #[serde(default, with = "crate::hex::list")]
    pub formats: Vec<u64>,
    /// The current format's channels; none for video or a media clock.
    #[serde(default)]
    pub channels: u16,
    /// For an input, the talker's output it is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_to: Option<Remote>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Audio,
    Video,
    Clock,
}

/// What changed on the network, as [`Watch`] tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetEvent {
    /// Read for the first time, or known as the watch started.
    Arrived(NetEntity),
    /// Its name, a stream's format or an input's binding changed.
    Changed(NetEntity),
    /// Gone from the network, by its entity ID.
    Departed(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub(crate) enum AppAsk {
    Entity {
        app: String,
        name: String,
        #[serde(default, rename = "stream")]
        streams: Vec<AppStream>,
    },
    RemoveEntity {
        app: String,
    },
    Entities,
    Watch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub(crate) enum AppAnswer {
    Entity(AppEntity),
    Done,
    Entities {
        #[serde(default, rename = "entity")]
        entities: Vec<NetEntity>,
    },
    Arrived(NetEntity),
    Changed(NetEntity),
    Departed {
        #[serde(with = "crate::hex::number")]
        entity_id: u64,
    },
    Refused {
        why: String,
    },
}

/// A packet of `kind` carrying `body`.
pub(crate) fn packet(kind: u8, body: &impl Serialize) -> io::Result<Vec<u8>> {
    let text = toml::to_string(body).map_err(io::Error::other)?;
    let mut packet = vec![kind, VERSION as u8];
    packet.extend_from_slice(text.as_bytes());
    Ok(packet)
}

fn body<'a, T: Deserialize<'a>>(kind: u8, packet: &'a [u8]) -> Option<T> {
    let [found, version, text @ ..] = packet else {
        return None;
    };
    if *found != kind || u32::from(*version) != VERSION {
        return None;
    }
    toml::from_str(std::str::from_utf8(text).ok()?).ok()
}

/// An app's ask, where the packet is one this daemon knows.
#[cfg_attr(not(feature = "daemon"), allow(dead_code))]
pub(crate) fn read_ask(packet: &[u8]) -> Option<AppAsk> {
    body(ASK, packet)
}

/// Sends `answer` where it goes at once, as to an app watching that may
/// have stopped reading: whether it went.
#[cfg_attr(not(feature = "daemon"), allow(dead_code))]
pub(crate) fn send_now(socket: BorrowedFd<'_>, answer: &AppAnswer) -> bool {
    let Ok(packet) = packet(ANSWERED, answer) else {
        return false;
    };
    // SAFETY: a live buffer of the length given.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            packet.as_ptr().cast(),
            packet.len(),
            libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
        )
    };
    sent >= 0
}

/// Whether the app at the other end of `socket` closed it.
#[cfg_attr(not(feature = "daemon"), allow(dead_code))]
pub(crate) fn hung_up(socket: BorrowedFd<'_>) -> bool {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: one live pollfd.
    let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
    ready > 0 && poll.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

fn read_answer(packet: &[u8]) -> Result<AppAnswer, Error> {
    match packet {
        [] => Err(Error::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "the daemon closed the connection",
        ))),
        [ANSWER, BAD_REQUEST, ..] => Err(Error::Unsupported),
        _ if packet.len() >= PACKET_MAX => Err(Error::Unknown),
        _ => match body(ANSWERED, packet).ok_or(Error::Unknown)? {
            AppAnswer::Refused { why } => Err(Error::Refused(why)),
            answer => Ok(answer),
        },
    }
}

impl App {
    /// The entity the app `app` owns on this interface, made named `name`
    /// with `streams`, each a ring, where it has none, as the daemon then
    /// keeps it in its configuration. An entity named `name` that no app
    /// owns becomes the app's. The app's streams of each way are the
    /// entity's first, in order: those it has take the app's name,
    /// channels and ring size, and the rest are added after, which starts
    /// the entity's streams again. A stream's `format` counts only as it
    /// is made. Answers once the entity runs with its rings made, so its
    /// streams attach at once.
    pub fn entity(&self, app: &str, name: &str, streams: &[AppStream]) -> Result<AppEntity, Error> {
        let ask = AppAsk::Entity {
            app: app.into(),
            name: name.into(),
            streams: streams.to_vec(),
        };
        match self.ask_app(&ask)? {
            AppAnswer::Entity(entity) => Ok(entity),
            _ => Err(Error::Unknown),
        }
    }

    /// Takes the entity the app `app` owns out of the daemon's
    /// configuration, as on uninstall.
    pub fn remove_entity(&self, app: &str) -> Result<(), Error> {
        match self.ask_app(&AppAsk::RemoveEntity { app: app.into() })? {
            AppAnswer::Done => Ok(()),
            _ => Err(Error::Unknown),
        }
    }

    /// The entities the daemon's controller has read on the network, by
    /// entity ID. The first ask starts the controller where it is not
    /// running, and waits 3 s for it to read the network.
    pub fn entities(&self) -> Result<Vec<NetEntity>, Error> {
        match self.ask_app(&AppAsk::Entities)? {
            AppAnswer::Entities { entities } => Ok(entities),
            _ => Err(Error::Unknown),
        }
    }

    /// Watches the network on a connection of its own: each entity
    /// already read arrives first, then what changes as it changes.
    pub fn watch(&self) -> Result<Watch, Error> {
        let socket = connect(&self.path)?;
        send(socket.as_fd(), &packet(ASK, &AppAsk::Watch)?, &[])?;
        Ok(Watch {
            socket,
            buffer: vec![0; PACKET_MAX],
        })
    }

    fn ask_app(&self, ask: &AppAsk) -> Result<AppAnswer, Error> {
        let mut buffer = vec![0u8; PACKET_MAX];
        let _asking = self.asking.lock().unwrap_or_else(PoisonError::into_inner);
        send(self.socket.as_fd(), &packet(ASK, ask)?, &[])?;
        let (len, _) = receive(self.socket.as_fd(), &mut buffer)?;
        read_answer(&buffer[..len])
    }
}

/// The network as it changes, from [`App::watch`]. The daemon closes a
/// watch that falls far behind, which then ends in an error: watch again.
pub struct Watch {
    socket: OwnedFd,
    buffer: Vec<u8>,
}

impl Watch {
    /// Readable while an event waits, to poll with others.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// The next event, waiting for it.
    pub fn event(&mut self) -> Result<NetEvent, Error> {
        let (len, _) = receive(self.socket.as_fd(), &mut self.buffer)?;
        match read_answer(&self.buffer[..len])? {
            AppAnswer::Arrived(entity) => Ok(NetEvent::Arrived(entity)),
            AppAnswer::Changed(entity) => Ok(NetEvent::Changed(entity)),
            AppAnswer::Departed { entity_id } => Ok(NetEvent::Departed(entity_id)),
            _ => Err(Error::Unknown),
        }
    }

    /// The next event where one waits.
    pub fn try_event(&mut self) -> Result<Option<NetEvent>, Error> {
        let mut poll = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live pollfd.
        let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
        if ready < 0 {
            return Err(Error::Io(io::Error::last_os_error()));
        }
        if ready == 0 {
            return Ok(None);
        }
        self.event().map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entity IDs past 63 bits, formats and bindings go through TOML and
    /// back, as hex.
    #[test]
    fn asks_and_answers_go_as_toml() {
        let entity = NetEntity {
            entity_id: 0xe8f6_0ae0_9721_0000,
            model_id: 0x001b_92ff_fe00_0001,
            name: "esp-mic".into(),
            vendor_name: "Scramble Tools".into(),
            model_name: "ESP32-P4 Endpoint".into(),
            mac: [0xe8, 0xf6, 0x0a, 0xe0, 0x97, 0x21],
            here: false,
            inputs: vec![NetStream {
                index: 0,
                name: "Speaker".into(),
                kind: StreamKind::Audio,
                current_format: 0x0205_0220_0080_6000,
                formats: vec![0x0205_0220_0080_6000, 0x0205_0220_0080_c000],
                channels: 2,
                bound_to: Some(Remote {
                    entity: 0xa010_a3ff_72a8_1140,
                    index: 0,
                }),
            }],
            outputs: Vec::new(),
        };
        let answers = [
            AppAnswer::Entities {
                entities: vec![entity.clone()],
            },
            AppAnswer::Changed(entity),
            AppAnswer::Departed {
                entity_id: u64::MAX,
            },
            AppAnswer::Entity(AppEntity {
                instance: 114,
                entity_id: 0xa010_a3ff_72a8_1140,
                inputs: vec![StreamRef {
                    instance: 114,
                    index: 0,
                }],
                outputs: Vec::new(),
            }),
            AppAnswer::Done,
            AppAnswer::Refused { why: "no".into() },
        ];
        for answer in answers {
            let sent = packet(ANSWERED, &answer).unwrap();
            assert_eq!(body::<AppAnswer>(ANSWERED, &sent), Some(answer));
        }
        let ask = AppAsk::Entity {
            app: "lanears".into(),
            name: "lanears".into(),
            streams: vec![AppStream {
                out: true,
                name: "Room 1 speaker".into(),
                channels: 2,
                format: None,
                ring_frames: Some(65536),
            }],
        };
        let sent = packet(ASK, &ask).unwrap();
        assert_eq!(read_ask(&sent), Some(ask));
        assert_eq!(
            read_ask(&packet(ASK, &AppAsk::Watch).unwrap()),
            Some(AppAsk::Watch)
        );
        assert_eq!(read_ask(&[b'A', 1, 0, 0]), None);
    }
}
