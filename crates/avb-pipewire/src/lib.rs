//! Virtual audio devices on PipeWire for this computer's streams: for a
//! stream output, a playback device apps play into; for a stream input, a
//! recording device apps record from. Each fills or drains a buffer the
//! stream reads or writes as it would a device's, on PipeWire's clock.
//!
//! One thread runs PipeWire's loop and owns the devices; [`VirtualAudio`]
//! asks it to add them, and dropping a [`VirtualDevice`] removes it. Each
//! is a network device to the desktop (`node.network`), and runs at the
//! rate PipeWire's graph runs at by default ([`VirtualAudio::rate`]),
//! whatever rate its stream runs at, which the stream's side converts to.
//! Elsewhere than Linux, starting says it is not supported.
//!
//! The same thread runs virtual cameras for video stream inputs: a
//! Video/Source node of the camera role, which passes a stream's MJPEG
//! pictures to apps as they come ([`VirtualAudio::add_camera`]).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use avb_stream::audio::{FrameBuffer, SharedBuffer};

/// A microphone PipeWire has: a source node of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Microphone {
    /// Its `node.name`, as ALSA's `pipewire:NODE=` takes it.
    pub node: String,
    /// Its `node.description`, as PipeWire's mixers show it.
    pub description: String,
}

/// A virtual device to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSpec {
    /// PipeWire's node name, unique among the computer's: letters, digits
    /// and dashes.
    pub name: String,
    /// What apps and the desktop show.
    pub description: String,
    pub channels: u16,
    pub rate: u32,
    /// A device apps play into, for a stream output; else one apps record
    /// from, for a stream input.
    pub playback: bool,
}

/// A virtual device, there while it lives.
pub struct VirtualDevice {
    shared: SharedBuffer,
    in_use: Arc<AtomicBool>,
    _remove: imp::Remover,
}

impl VirtualDevice {
    /// The buffer the device fills, apps having played into it, or drains
    /// for apps to record.
    pub fn shared(&self) -> SharedBuffer {
        self.shared.clone()
    }

    /// Whether an app plays into it or records from it: whether a link
    /// ends at its node on the apps' side. Not whether PipeWire runs it,
    /// as its node runs, with no link, whenever its driver runs for
    /// another app's sound.
    pub fn in_use(&self) -> bool {
        self.in_use.load(Ordering::Relaxed)
    }
}

/// A virtual camera to add: a video stream's MJPEG pictures, which apps
/// show as they would a webcam's, each JPEG as it came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraSpec {
    /// PipeWire's node name, unique among the computer's: letters, digits
    /// and dashes.
    pub name: String,
    /// What apps and the desktop show.
    pub description: String,
    /// The picture sizes it offers, in pixels, each one fixed MJPEG format,
    /// the one apps should take first first. The app takes one, which
    /// [`VirtualCamera::chosen`] says.
    pub sizes: Vec<(u32, u32)>,
    /// The pictures a second apps are told of. The pictures come as they
    /// come, whatever it says; MJPEG over AVB names no rate.
    pub frame_rate: u32,
}

/// The most octets a camera's JPEG may take: twice its pixels, which no
/// JPEG of them nears, and a little over for its tables. A larger one
/// is left out.
pub fn picture_room(width: u32, height: u32) -> u32 {
    width
        .saturating_mul(height)
        .saturating_mul(2)
        .saturating_add(64 * 1024)
}

/// What a camera and PipeWire's thread share: the picture to show next,
/// whether an app shows it, and the size that app took.
#[derive(Debug, Default)]
struct CameraShared {
    picture: Mutex<Option<Vec<u8>>>,
    /// Kept by PipeWire's thread as apps' links come and go.
    in_use: Arc<AtomicBool>,
    chosen: Mutex<Option<(u32, u32)>>,
}

/// A virtual camera, there while any clone of it lives.
#[derive(Clone)]
pub struct VirtualCamera {
    inner: Arc<CameraInner>,
}

struct CameraInner {
    shared: Arc<CameraShared>,
    room: usize,
    remove: imp::Remover,
}

impl VirtualCamera {
    /// Shows `jpeg` next, in place of a picture not taken yet; whether it
    /// fits the camera's buffers, as a larger one is left out.
    pub fn show(&self, jpeg: Vec<u8>) -> bool {
        let inner = &self.inner;
        if jpeg.len() > inner.room {
            return false;
        }
        *inner
            .shared
            .picture
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(jpeg);
        inner.remove.wake();
        true
    }

    /// Whether an app shows it: whether a link starts at its node.
    pub fn in_use(&self) -> bool {
        self.inner.shared.in_use.load(Ordering::Relaxed)
    }

    /// The picture size the app showing it took, once PipeWire settled
    /// its format; none before, or after the app let it go.
    pub fn chosen(&self) -> Option<(u32, u32)> {
        *self
            .inner
            .shared
            .chosen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the apps showing it that it shows nothing, and why: its node
    /// goes into PipeWire's error state, where it stays until removed.
    pub fn fail(&self, reason: &str) {
        self.inner.remove.fail(reason);
    }
}

/// Whether a device's `node` has an app's link among `links`, each a
/// link's output and input nodes: one into a playback device's input,
/// or out of a recording device's output. A node PipeWire has yet to
/// give, `u32::MAX`, has none.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linked(links: impl IntoIterator<Item = (u32, u32)>, node: u32, playback: bool) -> bool {
    node != u32::MAX
        && links.into_iter().any(|(output, input)| {
            if playback {
                input == node
            } else {
                output == node
            }
        })
}

/// The thread that runs PipeWire and its devices. Dropping it removes
/// them all.
pub struct VirtualAudio {
    inner: imp::Audio,
}

impl VirtualAudio {
    /// Connects to PipeWire, failing where it does not run.
    pub fn start() -> io::Result<Self> {
        Ok(VirtualAudio {
            inner: imp::Audio::start()?,
        })
    }

    /// The rate PipeWire's graph runs at by default, `default.clock.rate`,
    /// normally 48 kHz: the rate to give devices, as one at another rate
    /// has PipeWire convert, and the stream's side converts too.
    pub fn rate(&self) -> u32 {
        self.inner.rate()
    }

    /// The microphones PipeWire has now, by description.
    pub fn microphones(&self) -> Vec<Microphone> {
        let mut found = self.inner.microphones();
        found.sort_by(|one, other| {
            (&one.description, &one.node).cmp(&(&other.description, &other.node))
        });
        found
    }

    /// Adds a virtual device.
    pub fn add(&self, spec: DeviceSpec) -> io::Result<VirtualDevice> {
        let channels = spec.channels.max(1);
        let rate = spec.rate.max(1);
        // 10 ms kept beyond PipeWire's chunks, as for an audio device.
        let buffer = Arc::new(FrameBuffer::new(channels, rate as usize / 100));
        let in_use = Arc::new(AtomicBool::new(false));
        let remove = self.inner.add(&spec, buffer.clone(), in_use.clone())?;
        Ok(VirtualDevice {
            shared: SharedBuffer {
                buffer,
                channels,
                rate,
            },
            in_use,
            _remove: remove,
        })
    }

    /// Adds a virtual camera, a Video/Source node of the camera role
    /// taking MJPEG at each of the spec's sizes.
    pub fn add_camera(&self, spec: CameraSpec) -> io::Result<VirtualCamera> {
        if spec.sizes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a camera needs a picture size",
            ));
        }
        let shared = Arc::new(CameraShared::default());
        let remove = self.inner.add_camera(&spec, shared.clone())?;
        let room = spec
            .sizes
            .iter()
            .map(|&(width, height)| picture_room(width, height))
            .max()
            .unwrap_or(0);
        Ok(VirtualCamera {
            inner: Arc::new(CameraInner {
                shared,
                room: room as usize,
                remove,
            }),
        })
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap};
    use std::io;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread::JoinHandle;

    use avb_stream::audio::FrameBuffer;
    use pipewire as pw;
    use pw::properties::properties;
    use pw::spa;

    use super::{CameraShared, CameraSpec, DeviceSpec, Microphone};

    /// PipeWire's links, by ID: each one's output and input nodes.
    type Links = Rc<RefCell<HashMap<u32, (u32, u32)>>>;

    /// What tells whether a device is in use: its node, once PipeWire
    /// gives it one, and the way apps' links reach it.
    struct Usage {
        node: Cell<u32>,
        playback: bool,
        in_use: Arc<AtomicBool>,
    }

    impl Usage {
        fn update(&self, links: &HashMap<u32, (u32, u32)>) {
            let linked = super::linked(links.values().copied(), self.node.get(), self.playback);
            self.in_use.store(linked, Ordering::Relaxed);
        }
    }

    /// What the loop's thread is asked to do.
    enum Command {
        Add {
            id: u64,
            spec: DeviceSpec,
            buffer: Arc<FrameBuffer>,
            in_use: Arc<AtomicBool>,
            done: mpsc::Sender<io::Result<()>>,
        },
        AddCamera {
            id: u64,
            spec: CameraSpec,
            shared: Arc<CameraShared>,
            done: mpsc::Sender<io::Result<()>>,
        },
        /// A camera has a picture to show.
        Show(u64),
        /// A camera shows nothing, for this reason.
        Fail(u64, String),
        Remove(u64),
        Quit,
    }

    pub struct Audio {
        sender: pw::channel::Sender<Command>,
        thread: Option<JoinHandle<()>>,
        next: AtomicU64,
        rate: u32,
        microphones: Microphones,
    }

    /// The microphones the registry lists, by global ID.
    type Microphones = Arc<Mutex<BTreeMap<u32, Microphone>>>;

    /// Removes its device when dropped.
    pub struct Remover {
        id: u64,
        sender: pw::channel::Sender<Command>,
    }

    impl Remover {
        /// Tells its camera it has a picture to show.
        pub fn wake(&self) {
            let _ = self.sender.send(Command::Show(self.id));
        }

        /// Puts its camera's node in PipeWire's error state.
        pub fn fail(&self, reason: &str) {
            let _ = self.sender.send(Command::Fail(self.id, reason.to_owned()));
        }
    }

    impl Drop for Remover {
        fn drop(&mut self) {
            let _ = self.sender.send(Command::Remove(self.id));
        }
    }

    fn error(error: impl std::fmt::Display) -> io::Error {
        io::Error::other(format!("PipeWire: {error}"))
    }

    impl Audio {
        pub fn start() -> io::Result<Self> {
            let (sender, receiver) = pw::channel::channel::<Command>();
            let (started, ready) = mpsc::channel::<io::Result<u32>>();
            let microphones = Microphones::default();
            let listed = microphones.clone();
            let thread = std::thread::Builder::new()
                .name("pipewire".into())
                .spawn(move || run(receiver, &started, listed))?;
            match ready.recv() {
                Ok(Ok(rate)) => Ok(Audio {
                    sender,
                    thread: Some(thread),
                    next: AtomicU64::new(1),
                    rate,
                    microphones,
                }),
                Ok(Err(failure)) => {
                    let _ = thread.join();
                    Err(failure)
                }
                Err(_) => Err(error("its thread ended")),
            }
        }

        pub fn rate(&self) -> u32 {
            self.rate
        }

        pub fn microphones(&self) -> Vec<Microphone> {
            self.microphones
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect()
        }

        pub fn add(
            &self,
            spec: &DeviceSpec,
            buffer: Arc<FrameBuffer>,
            in_use: Arc<AtomicBool>,
        ) -> io::Result<Remover> {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (done, result) = mpsc::channel();
            self.sender
                .send(Command::Add {
                    id,
                    spec: spec.clone(),
                    buffer,
                    in_use,
                    done,
                })
                .map_err(|_| error("its thread ended"))?;
            result
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| error("no answer"))??;
            Ok(Remover {
                id,
                sender: self.sender.clone(),
            })
        }

        pub fn add_camera(
            &self,
            spec: &CameraSpec,
            shared: Arc<CameraShared>,
        ) -> io::Result<Remover> {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (done, result) = mpsc::channel();
            self.sender
                .send(Command::AddCamera {
                    id,
                    spec: spec.clone(),
                    shared,
                    done,
                })
                .map_err(|_| error("its thread ended"))?;
            result
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| error("no answer"))??;
            Ok(Remover {
                id,
                sender: self.sender.clone(),
            })
        }
    }

    impl Drop for Audio {
        fn drop(&mut self) {
            let _ = self.sender.send(Command::Quit);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A device or camera the loop owns: its stream, the listener its
    /// callbacks live in, and what tells whether it is in use.
    struct Device {
        stream: pw::stream::StreamRc,
        _listener: pw::stream::StreamListener<()>,
        usage: Rc<Usage>,
    }

    /// The rate when PipeWire names none.
    const RATE: u32 = 48_000;

    /// The graph's default rate, from the core's properties, which come
    /// in its info event: waited for with a round trip.
    fn graph_rate(
        mainloop: &pw::main_loop::MainLoopRc,
        core: &pw::core::CoreRc,
    ) -> io::Result<u32> {
        let rate = std::rc::Rc::new(std::cell::Cell::new(None));
        let pending = core.sync(0).map_err(error)?;
        let seen = rate.clone();
        let done = mainloop.clone();
        let _listener = core
            .add_listener_local()
            .info(move |info| {
                if let Some(value) = info
                    .props()
                    .and_then(|props| props.get("default.clock.rate"))
                {
                    seen.set(value.trim().parse::<u32>().ok().filter(|rate| *rate > 0));
                }
            })
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.quit();
                }
            })
            .register();
        mainloop.run();
        Ok(rate.get().unwrap_or(RATE))
    }

    fn run(
        receiver: pw::channel::Receiver<Command>,
        started: &mpsc::Sender<io::Result<u32>>,
        microphones: Microphones,
    ) {
        pw::init();
        let made = (|| {
            let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(error)?;
            let context = pw::context::ContextRc::new(&mainloop, None).map_err(error)?;
            let core = context.connect_rc(None).map_err(error)?;
            let rate = graph_rate(&mainloop, &core)?;
            // After the round trip, so the listener below hears every global.
            let registry = core.get_registry_rc().map_err(error)?;
            Ok::<_, io::Error>((mainloop, context, core, registry, rate))
        })();
        let (mainloop, _context, core, registry, rate) = match made {
            Ok(made) => made,
            Err(failure) => {
                let _ = started.send(Err(failure));
                return;
            }
        };
        let _ = started.send(Ok(rate));
        let devices: Rc<RefCell<HashMap<u64, Device>>> = Default::default();
        // Every device's usage, apart from the devices, so the registry's
        // callbacks never borrow them as they come and go.
        let usages: Rc<RefCell<HashMap<u64, Rc<Usage>>>> = Default::default();
        let links: Links = Default::default();
        let update_all = {
            let usages = usages.clone();
            let links = links.clone();
            move || {
                let links = links.borrow();
                for usage in usages.borrow().values() {
                    usage.update(&links);
                }
            }
        };
        let _registry_listener = {
            let added = links.clone();
            let removed = links.clone();
            let after_add = update_all.clone();
            let after_remove = update_all;
            let found = microphones.clone();
            let lost = microphones;
            registry
                .add_listener_local()
                .global(move |global| {
                    if global.type_ == pw::types::ObjectType::Node {
                        let prop = |key: &str| global.props.and_then(|props| props.get(key));
                        // A device's source, not an app's or one of ours.
                        if prop(*pw::keys::MEDIA_CLASS) == Some("Audio/Source")
                            && prop("device.id").is_some()
                            && let Some(node) = prop(*pw::keys::NODE_NAME)
                        {
                            let description = prop(*pw::keys::NODE_DESCRIPTION)
                                .or(prop(*pw::keys::NODE_NICK))
                                .unwrap_or(node);
                            found.lock().unwrap_or_else(PoisonError::into_inner).insert(
                                global.id,
                                Microphone {
                                    node: node.to_owned(),
                                    description: description.to_owned(),
                                },
                            );
                        }
                        return;
                    }
                    if global.type_ != pw::types::ObjectType::Link {
                        return;
                    }
                    let node = |key: &str| {
                        global
                            .props
                            .and_then(|props| props.get(key))
                            .and_then(|value| value.parse::<u32>().ok())
                    };
                    let (Some(output), Some(input)) = (
                        node(*pw::keys::LINK_OUTPUT_NODE),
                        node(*pw::keys::LINK_INPUT_NODE),
                    ) else {
                        return;
                    };
                    added.borrow_mut().insert(global.id, (output, input));
                    after_add();
                })
                .global_remove(move |id| {
                    lost.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    let gone = removed.borrow_mut().remove(&id).is_some();
                    if gone {
                        after_remove();
                    }
                })
                .register()
        };
        let quit = mainloop.clone();
        let owned = devices.clone();
        let _attached = receiver.attach(mainloop.loop_(), move |command| match command {
            Command::Add {
                id,
                spec,
                buffer,
                in_use,
                done,
            } => {
                let result = add(&core, &spec, buffer, in_use, links.clone()).map(|device| {
                    usages.borrow_mut().insert(id, device.usage.clone());
                    owned.borrow_mut().insert(id, device);
                });
                let _ = done.send(result);
            }
            Command::AddCamera {
                id,
                spec,
                shared,
                done,
            } => {
                let result = add_camera(&core, &spec, shared, links.clone()).map(|device| {
                    usages.borrow_mut().insert(id, device.usage.clone());
                    owned.borrow_mut().insert(id, device);
                });
                let _ = done.send(result);
            }
            Command::Show(id) => {
                // A camera drives its own node: each picture runs it once.
                if let Some(device) = owned.borrow().get(&id) {
                    let _ = device.stream.trigger_process();
                }
            }
            Command::Fail(id, reason) => {
                if let Some(device) = owned.borrow().get(&id) {
                    set_error(&device.stream, &reason);
                }
            }
            Command::Remove(id) => {
                usages.borrow_mut().remove(&id);
                owned.borrow_mut().remove(&id);
            }
            Command::Quit => quit.quit(),
        });
        mainloop.run();
        devices.borrow_mut().clear();
    }

    /// The format a device takes: 32-bit float at its rate and channels,
    /// each channel auxiliary, as an interface's are.
    fn format(spec: &DeviceSpec) -> Vec<u8> {
        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::F32LE);
        info.set_rate(spec.rate);
        info.set_channels(u32::from(spec.channels));
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        for (index, slot) in position
            .iter_mut()
            .take(usize::from(spec.channels))
            .enumerate()
        {
            *slot = spa::sys::SPA_AUDIO_CHANNEL_AUX0 + index as u32;
        }
        info.set_position(position);
        spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::sys::SPA_TYPE_OBJECT_Format,
                id: spa::sys::SPA_PARAM_EnumFormat,
                properties: info.into(),
            }),
        )
        .map(|(cursor, _)| cursor.into_inner())
        .unwrap_or_default()
    }

    /// The frames of a cycle of PipeWire's graph, at the device's rate,
    /// as its driver's clock says; 10 ms before it says.
    #[allow(unsafe_code)]
    fn cycle_frames(position: &AtomicPtr<spa::sys::spa_io_position>, rate: u32) -> usize {
        let position = position.load(Ordering::Acquire);
        if position.is_null() {
            return rate as usize / 100;
        }
        // SAFETY: PipeWire gives the stream this area for as long as the
        // stream is connected, and the callbacks reading it run only
        // while it is; it changes the area only between cycles.
        let clock = unsafe { (*position).clock };
        let graph = clock.rate.denom.max(1);
        (clock.duration as u128 * u128::from(rate) / u128::from(graph)) as usize
    }

    fn add(
        core: &pw::core::CoreRc,
        spec: &DeviceSpec,
        buffer: Arc<FrameBuffer>,
        in_use: Arc<AtomicBool>,
        links: Links,
    ) -> io::Result<Device> {
        let usage = Rc::new(Usage {
            node: Cell::new(u32::MAX),
            playback: spec.playback,
            in_use,
        });
        let channels = usize::from(spec.channels.max(1));
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            &spec.name,
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => if spec.playback { "Capture" } else { "Playback" },
                *pw::keys::MEDIA_CLASS => if spec.playback { "Audio/Sink" } else { "Audio/Source" },
                *pw::keys::NODE_NAME => spec.name.as_str(),
                *pw::keys::NODE_DESCRIPTION => spec.description.as_str(),
                "node.virtual" => "true",
                // Its audio goes over the network, PipeWire's
                // PW_KEY_NODE_NETWORK.
                "node.network" => "true",
                // The lowest, so WirePlumber never makes one the default
                // and the desktop's own sounds never go out on the network.
                *pw::keys::PRIORITY_SESSION => "0",
            },
        )
        .map_err(error)?;
        let position = Arc::new(AtomicPtr::new(std::ptr::null_mut()));
        let watching = position.clone();
        let rate = spec.rate;
        let playback = spec.playback;
        let mut samples: Vec<f32> = Vec::new();
        let watched = usage.clone();
        let listener = stream
            .add_local_listener_with_user_data(())
            // Its node, once PipeWire gives it one: the links counted
            // against it are those ending there.
            .state_changed(move |stream, _, _, _| {
                watched.node.set(stream.node_id());
                watched.update(&links.borrow());
            })
            .io_changed(move |_, _, id, area, _| {
                if id == spa::sys::SPA_IO_Position {
                    watching.store(area.cast(), Ordering::Release);
                }
            })
            .process(move |stream, _| {
                let Some(mut taken) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = taken.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let stride = 4 * channels;
                if playback {
                    // Apps played into it: their frames to the stream.
                    let size = data.chunk().size() as usize;
                    let Some(bytes) = data.data() else {
                        return;
                    };
                    let bytes = &bytes[..size.min(bytes.len())];
                    samples.clear();
                    samples.extend(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|sample| f32::from_le_bytes(*sample)),
                    );
                    samples.truncate(samples.len() - samples.len() % channels);
                    buffer.device_push(&samples);
                } else {
                    // Apps record from it: a cycle of the stream's frames.
                    let wanted = cycle_frames(&position, rate);
                    let written = {
                        let Some(bytes) = data.data() else {
                            return;
                        };
                        let frames = wanted.min(bytes.len() / stride);
                        samples.resize(frames * channels, 0.0);
                        buffer.device_pull(&mut samples, None);
                        for (slot, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&samples)
                        {
                            slot.copy_from_slice(&sample.to_le_bytes());
                        }
                        frames
                    };
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = stride as i32;
                    *chunk.size_mut() = (stride * written) as u32;
                }
            })
            .register()
            .map_err(error)?;
        let values = format(spec);
        let pod = spa::pod::Pod::from_bytes(&values).ok_or_else(|| error("no format"))?;
        let mut params = [pod];
        stream
            .connect(
                if spec.playback {
                    spa::utils::Direction::Input
                } else {
                    spa::utils::Direction::Output
                },
                None,
                pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
                &mut params,
            )
            .map_err(error)?;
        Ok(Device {
            stream,
            _listener: listener,
            usage,
        })
    }

    /// A format a camera offers: MJPEG at one size and rate, one fixed
    /// format, as browsers' PipeWire cameras want.
    fn camera_format(width: u32, height: u32, frame_rate: u32) -> Vec<u8> {
        use spa::pod::{Object, Property, Value};
        use spa::utils::{Fraction, Id, Rectangle};
        let properties = vec![
            Property::new(
                spa::sys::SPA_FORMAT_mediaType,
                Value::Id(Id(spa::sys::SPA_MEDIA_TYPE_video)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_mediaSubtype,
                Value::Id(Id(spa::sys::SPA_MEDIA_SUBTYPE_mjpg)),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle { width, height }),
            ),
            Property::new(
                spa::sys::SPA_FORMAT_VIDEO_framerate,
                Value::Fraction(Fraction {
                    num: frame_rate.max(1),
                    denom: 1,
                }),
            ),
        ];
        serialize(Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties,
        }))
    }

    /// The picture size of a camera's format as PipeWire settled it with
    /// an app.
    fn settled_size(format: &spa::pod::Pod) -> Option<(u32, u32)> {
        use spa::pod::Value;
        use spa::pod::deserialize::PodDeserializer;
        let Ok((_, Value::Object(object))) =
            PodDeserializer::deserialize_any_from(format.as_bytes())
        else {
            return None;
        };
        use spa::pod::ChoiceValue;
        use spa::utils::{Choice, ChoiceEnum};
        object
            .properties
            .iter()
            .find(|property| property.key == spa::sys::SPA_FORMAT_VIDEO_size)
            .and_then(|property| match &property.value {
                Value::Rectangle(size)
                // Settled, but still written as a choice of one, or of its
                // default first.
                | Value::Choice(ChoiceValue::Rectangle(Choice(
                    _,
                    ChoiceEnum::None(size)
                    | ChoiceEnum::Range { default: size, .. }
                    | ChoiceEnum::Step { default: size, .. }
                    | ChoiceEnum::Enum { default: size, .. },
                ))) => Some((size.width, size.height)),
                _ => None,
            })
    }

    /// The buffers a camera asks for once its format is settled: a few,
    /// each of one block room enough for its largest picture, in memory
    /// PipeWire allocates.
    fn camera_buffers(room: u32) -> Vec<u8> {
        use spa::pod::{ChoiceValue, Object, Property, Value};
        use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};
        let properties = vec![
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_size,
                Value::Int(i32::try_from(room).unwrap_or(i32::MAX)),
            ),
            Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(0)),
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                Value::Int(1 << spa::sys::SPA_DATA_MemPtr),
            ),
        ];
        serialize(Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
            id: spa::sys::SPA_PARAM_Buffers,
            properties,
        }))
    }

    fn serialize(value: spa::pod::Value) -> Vec<u8> {
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
            .map(|(cursor, _)| cursor.into_inner())
            .unwrap_or_default()
    }

    /// Puts `stream`'s node in PipeWire's error state, with `reason`.
    #[allow(unsafe_code)]
    fn set_error(stream: &pw::stream::StreamRc, reason: &str) {
        let Ok(reason) = std::ffi::CString::new(reason.replace('\0', " ")) else {
            return;
        };
        // SAFETY: the stream lives through the call; the format is a
        // literal "%s", and its one argument a string that lives through
        // the call too.
        unsafe {
            pw::sys::pw_stream_set_error(stream.as_raw_ptr(), -5, c"%s".as_ptr(), reason.as_ptr());
        }
    }

    fn add_camera(
        core: &pw::core::CoreRc,
        spec: &CameraSpec,
        shared: Arc<CameraShared>,
        links: Links,
    ) -> io::Result<Device> {
        let usage = Rc::new(Usage {
            node: Cell::new(u32::MAX),
            playback: false,
            in_use: shared.in_use.clone(),
        });
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            &spec.name,
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Camera",
                *pw::keys::MEDIA_CLASS => "Video/Source",
                *pw::keys::NODE_NAME => spec.name.as_str(),
                *pw::keys::NODE_DESCRIPTION => spec.description.as_str(),
                "node.virtual" => "true",
                "node.network" => "true",
                // The lowest, so WirePlumber never makes it the default
                // camera over the computer's own.
                *pw::keys::PRIORITY_SESSION => "0",
            },
        )
        .map_err(error)?;
        let largest = spec
            .sizes
            .iter()
            .map(|&(width, height)| super::picture_room(width, height))
            .max()
            .unwrap_or(0);
        let watched = usage.clone();
        let settled = shared.clone();
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |stream, _, _, _| {
                watched.node.set(stream.node_id());
                watched.update(&links.borrow());
            })
            .param_changed(move |stream, _, id, param| {
                if id != spa::sys::SPA_PARAM_Format {
                    return;
                }
                let Some(format) = param else {
                    *settled
                        .chosen
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = None;
                    return;
                };
                let size = settled_size(format);
                *settled
                    .chosen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = size;
                // Room for the size settled, else for the largest.
                let room = size.map_or(largest, |(width, height)| {
                    super::picture_room(width, height).min(largest)
                });
                let values = camera_buffers(room);
                if let Some(pod) = spa::pod::Pod::from_bytes(&values) {
                    let _ = stream.update_params(&mut [pod]);
                }
            })
            .process(move |stream, _| {
                let Some(jpeg) = shared
                    .picture
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                else {
                    return;
                };
                let Some(mut taken) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = taken.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let written = match data.data() {
                    Some(bytes) if jpeg.len() <= bytes.len() => {
                        bytes[..jpeg.len()].copy_from_slice(&jpeg);
                        jpeg.len()
                    }
                    _ => 0,
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 0;
                *chunk.size_mut() = written as u32;
            })
            .register()
            .map_err(error)?;
        let values: Vec<Vec<u8>> = spec
            .sizes
            .iter()
            .map(|&(width, height)| camera_format(width, height, spec.frame_rate))
            .collect();
        let mut params: Vec<&spa::pod::Pod> = values
            .iter()
            .filter_map(|bytes| spa::pod::Pod::from_bytes(bytes))
            .collect();
        if params.is_empty() {
            return Err(error("no format"));
        }
        stream
            .connect(
                spa::utils::Direction::Output,
                None,
                pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(error)?;
        Ok(Device {
            stream,
            _listener: listener,
            usage,
        })
    }

    #[cfg(test)]
    mod camera_tests {
        use super::*;
        use spa::pod::deserialize::PodDeserializer;
        use spa::pod::{Object, Value};

        fn object(bytes: &[u8]) -> Object {
            match PodDeserializer::deserialize_any_from(bytes) {
                Ok((_, Value::Object(object))) => object,
                other => panic!("no object: {other:?}"),
            }
        }

        fn value(object: &Object, key: u32) -> &Value {
            &object
                .properties
                .iter()
                .find(|property| property.key == key)
                .unwrap_or_else(|| panic!("no property {key}"))
                .value
        }

        /// A camera offers MJPEG at fixed sizes and rate, each a format
        /// browsers' PipeWire cameras take as it is; the size an app
        /// settles reads back.
        #[test]
        fn a_camera_offers_fixed_mjpeg_formats() {
            let bytes = camera_format(1920, 1080, 30);
            let format = object(&bytes);
            assert_eq!(format.type_, spa::sys::SPA_TYPE_OBJECT_Format);
            assert_eq!(format.id, spa::sys::SPA_PARAM_EnumFormat);
            assert_eq!(
                value(&format, spa::sys::SPA_FORMAT_mediaType),
                &Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_TYPE_video))
            );
            assert_eq!(
                value(&format, spa::sys::SPA_FORMAT_mediaSubtype),
                &Value::Id(spa::utils::Id(spa::sys::SPA_MEDIA_SUBTYPE_mjpg))
            );
            assert!(matches!(
                value(&format, spa::sys::SPA_FORMAT_VIDEO_size),
                Value::Rectangle(size) if (size.width, size.height) == (1920, 1080)
            ));
            assert!(matches!(
                value(&format, spa::sys::SPA_FORMAT_VIDEO_framerate),
                Value::Fraction(rate) if (rate.num, rate.denom) == (30, 1)
            ));
        }

        #[test]
        fn the_size_an_app_settles_reads_back() {
            let bytes = camera_format(800, 640, 30);
            let pod = spa::pod::Pod::from_bytes(&bytes).expect("a pod");
            assert_eq!(settled_size(pod), Some((800, 640)));
            // As PipeWire may write it settled: a choice of one.
            use spa::pod::{ChoiceValue, Property};
            use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Rectangle};
            let settled = serialize(Value::Object(Object {
                type_: spa::sys::SPA_TYPE_OBJECT_Format,
                id: spa::sys::SPA_PARAM_Format,
                properties: vec![Property::new(
                    spa::sys::SPA_FORMAT_VIDEO_size,
                    Value::Choice(ChoiceValue::Rectangle(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::None(Rectangle {
                            width: 320,
                            height: 240,
                        }),
                    ))),
                )],
            }));
            let pod = spa::pod::Pod::from_bytes(&settled).expect("a pod");
            assert_eq!(settled_size(pod), Some((320, 240)));
        }

        /// The buffers it asks for hold its largest picture, in one block.
        #[test]
        fn its_buffers_hold_its_largest_picture() {
            let room = super::super::picture_room(800, 1280);
            assert_eq!(room, 800 * 1280 * 2 + 65536);
            let buffers = object(&camera_buffers(room));
            assert_eq!(buffers.id, spa::sys::SPA_PARAM_Buffers);
            assert_eq!(
                value(&buffers, spa::sys::SPA_PARAM_BUFFERS_size),
                &Value::Int(room as i32)
            );
            assert_eq!(
                value(&buffers, spa::sys::SPA_PARAM_BUFFERS_blocks),
                &Value::Int(1)
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;
    use std::sync::Arc;

    use std::sync::atomic::AtomicBool;

    use avb_stream::audio::FrameBuffer;

    use super::{CameraShared, CameraSpec, DeviceSpec, Microphone};

    pub struct Audio;

    pub struct Remover;

    impl Remover {
        pub fn wake(&self) {}

        pub fn fail(&self, _: &str) {}
    }

    impl Audio {
        pub fn start() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "virtual audio devices need PipeWire",
            ))
        }

        pub fn rate(&self) -> u32 {
            48_000
        }

        pub fn microphones(&self) -> Vec<Microphone> {
            Vec::new()
        }

        pub fn add(
            &self,
            _: &DeviceSpec,
            _: Arc<FrameBuffer>,
            _: Arc<AtomicBool>,
        ) -> io::Result<Remover> {
            Ok(Remover)
        }

        pub fn add_camera(&self, _: &CameraSpec, _: Arc<CameraShared>) -> io::Result<Remover> {
            Ok(Remover)
        }
    }
}

#[cfg(test)]
mod usage_tests {
    use super::linked;

    /// A playback device is in use by links into it, a recording device by
    /// links out of it; a node not given yet by none, and other nodes'
    /// links never count.
    #[test]
    fn a_device_is_in_use_by_the_links_ending_at_it() {
        // An app (40) plays into the sink (70); the source (71) feeds a
        // recorder (41); another app plays to the speakers (42 to 50).
        let links = [(40, 70), (71, 41), (42, 50)];
        assert!(linked(links, 70, true));
        assert!(!linked(links, 70, false), "nothing records from the sink");
        assert!(linked(links, 71, false));
        assert!(!linked(links, 71, true), "nothing plays into the source");
        assert!(!linked(links, 72, true), "its driver runs, but no link");
        assert!(!linked([], 70, true));
        assert!(!linked([(40, u32::MAX)], u32::MAX, true), "no node yet");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// The loudest of `samples`.
    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0, |most, sample| most.max(sample.abs()))
    }

    /// On a computer running PipeWire: what an app plays into the playback
    /// device reaches its buffer, and what the buffer holds for the
    /// recording device reaches an app recording it.
    #[test]
    #[ignore = "needs PipeWire, pw-play and pw-record"]
    fn apps_play_into_and_record_from_virtual_devices() {
        let audio = VirtualAudio::start().expect("PipeWire runs");
        assert!(audio.rate() >= 8_000, "graph rate {}", audio.rate());
        let spec = |name: &str, playback| DeviceSpec {
            name: name.into(),
            description: name.into(),
            channels: 2,
            rate: 48_000,
            playback,
        };
        let playback = audio.add(spec("avb-test-out", true)).expect("added");
        let recording = audio.add(spec("avb-test-in", false)).expect("added");
        let dir = std::env::temp_dir();
        // A second of 440 Hz at half scale, 16-bit stereo.
        let tone = dir.join("avb-test-tone.wav");
        let frames = 48_000u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + frames * 4).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(frames * 4).to_le_bytes());
        for frame in 0..frames {
            let value =
                (16_384.0 * (std::f32::consts::TAU * 440.0 * frame as f32 / 48_000.0).sin()) as i16;
            wav.extend_from_slice(&value.to_le_bytes());
            wav.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(&tone, wav).expect("written");
        let shared = playback.shared();
        assert!(!playback.in_use(), "nothing linked yet");
        let mut player = Command::new("pw-play")
            .args(["--target", "avb-test-out"])
            .arg(&tone)
            .spawn()
            .expect("pw-play");
        let mut loudest = 0.0f32;
        let mut used = false;
        let mut taken = vec![0.0f32; 2 * 480];
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            shared.buffer.pull(&mut taken);
            loudest = loudest.max(peak(&taken));
            used |= playback.in_use();
        }
        let _ = player.wait();
        assert!(loudest > 0.4, "played at half scale, heard {loudest}");
        assert!(used, "in use while pw-play's link lasted");
        // The link goes with pw-play, whatever else keeps the graph running.
        let until = Instant::now() + Duration::from_secs(2);
        while playback.in_use() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!playback.in_use(), "no longer in use once its link went");
        // The recording device gives what the stream writes.
        let recorded = dir.join("avb-test-recorded.raw");
        let feeding = recording.shared();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feeder = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let chunk = vec![0.25f32; 2 * 480];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if feeding.buffer.level() < 2_000 {
                        feeding.buffer.push(&chunk);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let _ = Command::new("timeout")
            .args(["1.5", "pw-record", "--target", "avb-test-in"])
            .args([
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "f32",
                "--raw",
            ])
            .arg(&recorded)
            .status();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = feeder.join();
        let bytes = std::fs::read(&recorded).unwrap_or_default();
        let samples: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| f32::from_le_bytes(*sample))
            .collect();
        assert!(samples.len() > 48_000, "recorded {} samples", samples.len());
        assert!(
            (peak(&samples) - 0.25).abs() < 0.01,
            "peak {}",
            peak(&samples)
        );
        let _ = std::fs::remove_file(tone);
        let _ = std::fs::remove_file(recorded);
    }
    /// On a computer running PipeWire: an app reading the camera, here
    /// GStreamer's pipewiresrc, takes its JPEGs and decodes them. The
    /// JPEG comes from FFmpeg's test pattern.
    #[test]
    #[ignore = "needs PipeWire, ffmpeg, and gst-launch-1.0 with pipewiresrc"]
    fn apps_take_a_cameras_jpegs() {
        let dir = std::env::temp_dir();
        let picture = dir.join("avb-test-camera.jpg");
        let made = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240",
            ])
            .args(["-frames:v", "1", "-pix_fmt", "yuvj420p"])
            .arg(&picture)
            .status()
            .expect("ffmpeg");
        assert!(made.success(), "made the JPEG");
        let jpeg = std::fs::read(&picture).expect("read");
        let audio = VirtualAudio::start().expect("PipeWire runs");
        let camera = audio
            .add_camera(CameraSpec {
                name: "avb-test-camera".into(),
                description: "AVB test camera".into(),
                sizes: vec![(320, 240), (640, 480)],
                frame_rate: 30,
            })
            .expect("added");
        assert!(!camera.in_use(), "nothing reads it yet");
        assert_eq!(camera.chosen(), None, "no app settled a size yet");
        assert!(
            !camera.show(vec![0; picture_room(640, 480) as usize + 1]),
            "too large to show"
        );
        let mut reader = Command::new("timeout")
            .args(["10", "gst-launch-1.0", "-q", "pipewiresrc"])
            .args(["target-object=avb-test-camera", "num-buffers=10", "!"])
            .args([
                "image/jpeg,width=320,height=240",
                "!",
                "jpegdec",
                "!",
                "fakesink",
            ])
            .spawn()
            .expect("gst-launch-1.0");
        let mut used = false;
        let mut settled = false;
        let until = Instant::now() + Duration::from_secs(10);
        let finished = loop {
            if let Some(status) = reader.try_wait().expect("waited") {
                break Some(status);
            }
            if Instant::now() > until {
                break None;
            }
            assert!(camera.show(jpeg.clone()));
            used |= camera.in_use();
            settled |= camera.chosen() == Some((320, 240));
            std::thread::sleep(Duration::from_millis(33));
        };
        let status = finished.expect("the reader ended");
        assert!(status.success(), "the reader took 10 pictures: {status}");
        assert!(used, "in use while the reader's link lasted");
        assert!(settled, "the reader settled 320x240 of the two sizes");
        let _ = std::fs::remove_file(picture);
    }
}
