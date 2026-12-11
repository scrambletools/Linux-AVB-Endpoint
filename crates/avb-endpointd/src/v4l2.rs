//! V4L2 cameras: what they capture, and their pictures as they come through memory-mapped buffers.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where udev names each camera by its make and serial.
pub const BY_ID: &str = "/dev/v4l/by-id";

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

pub const MJPEG: u32 = fourcc(b"MJPG");
pub const JPEG: u32 = fourcc(b"JPEG");
pub const H264: u32 = fourcc(b"H264");
pub const YUYV: u32 = fourcc(b"YUYV");

const CAPTURE: u32 = 1;
const MMAP: u32 = 1;
const CAP_VIDEO_CAPTURE: u32 = 0x1;
const CAP_STREAMING: u32 = 0x0400_0000;
const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const DISCRETE: u32 = 1;
const FLAG_ERROR: u32 = 0x40;
const TIMESTAMP_MASK: u32 = 0xe000;
const TIMESTAMP_MONOTONIC: u32 = 0x2000;
const BUFFERS: u32 = 4;

#[repr(C)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct FormatDescription {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    pixel_format: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PixelFormat {
    width: u32,
    height: u32,
    pixel_format: u32,
    field: u32,
    bytes_per_line: u32,
    size_image: u32,
    colorspace: u32,
    private: u32,
    flags: u32,
    encoding: u32,
    quantization: u32,
    transfer: u32,
}

/// The union after `v4l2_format`'s type, aligned as its pointers are.
#[repr(C)]
struct FormatData {
    pixel: PixelFormat,
    rest: [u8; 152],
    align: [usize; 0],
}

#[repr(C)]
struct Format {
    kind: u32,
    data: FormatData,
}

#[repr(C)]
struct StreamParameters {
    kind: u32,
    capability: u32,
    capture_mode: u32,
    numerator: u32,
    denominator: u32,
    extended_mode: u32,
    read_buffers: u32,
    reserved: [u32; 4],
    rest: [u32; 40],
}

#[repr(C)]
struct RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
union Memory {
    offset: u32,
    pointer: libc::c_ulong,
    planes: *mut c_void,
    fd: i32,
}

#[repr(C)]
struct Buffer {
    index: u32,
    kind: u32,
    bytes_used: u32,
    flags: u32,
    field: u32,
    timestamp: libc::timeval,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    location: Memory,
    length: u32,
    reserved: u32,
    request_fd: i32,
}

#[repr(C)]
struct FrameSize {
    index: u32,
    pixel_format: u32,
    kind: u32,
    values: [u32; 6],
    reserved: [u32; 2],
}

#[repr(C)]
struct FrameInterval {
    index: u32,
    pixel_format: u32,
    width: u32,
    height: u32,
    kind: u32,
    values: [u32; 6],
    reserved: [u32; 2],
}

const fn request(direction: u32, number: u32, size: usize) -> libc::Ioctl {
    ((direction << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | number) as libc::Ioctl
}

const READ: u32 = 2;
const WRITE: u32 = 1;
const BOTH: u32 = 3;
const QUERYCAP: libc::Ioctl = request(READ, 0, size_of::<Capability>());
const ENUM_FMT: libc::Ioctl = request(BOTH, 2, size_of::<FormatDescription>());
const S_FMT: libc::Ioctl = request(BOTH, 5, size_of::<Format>());
const REQBUFS: libc::Ioctl = request(BOTH, 8, size_of::<RequestBuffers>());
const QUERYBUF: libc::Ioctl = request(BOTH, 9, size_of::<Buffer>());
const QBUF: libc::Ioctl = request(BOTH, 15, size_of::<Buffer>());
const DQBUF: libc::Ioctl = request(BOTH, 17, size_of::<Buffer>());
const STREAMON: libc::Ioctl = request(WRITE, 18, size_of::<i32>());
const STREAMOFF: libc::Ioctl = request(WRITE, 19, size_of::<i32>());
const S_PARM: libc::Ioctl = request(BOTH, 22, size_of::<StreamParameters>());
const ENUM_FRAMESIZES: libc::Ioctl = request(BOTH, 74, size_of::<FrameSize>());
const ENUM_FRAMEINTERVALS: libc::Ioctl = request(BOTH, 75, size_of::<FrameInterval>());

/// Asks the driver for `request` on `value`, again where a signal broke in.
#[allow(unsafe_code)]
fn ask<T>(file: &File, request: libc::Ioctl, value: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: each request is made with the struct whose size its number carries, valid for the call.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, std::ptr::from_mut(value)) } >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// A struct of the driver's, all zeros, as V4L2 wants its unused fields.
#[allow(unsafe_code)]
fn zeroed<T>() -> T {
    // SAFETY: only used for the plain structs above, of integers, arrays and a pointer, for which zero is valid.
    unsafe { std::mem::zeroed() }
}

fn text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

/// A way a camera captures: its coding, picture size and most pictures a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode {
    pub pixel_format: u32,
    pub width: u32,
    pub height: u32,
    pub rate: u32,
}

impl Mode {
    /// Its coding as a word: "mjpeg", "h264" or "yuyv".
    pub fn coding(&self) -> &'static str {
        match self.pixel_format {
            MJPEG | JPEG => "mjpeg",
            H264 => "h264",
            YUYV => "yuyv",
            _ => "other",
        }
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} {}x{} at {}",
            self.coding(),
            self.width,
            self.height,
            self.rate
        )
    }
}

/// A camera as its driver says: its name, where it's plugged in, and the modes read here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    pub card: String,
    pub bus: String,
    pub modes: Vec<Mode>,
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// What the camera at `path` captures, opening it only to ask.
pub fn describe(path: &Path) -> io::Result<Camera> {
    let file = open(path)?;
    let mut capability: Capability = zeroed();
    ask(&file, QUERYCAP, &mut capability)?;
    let caps = if capability.capabilities & CAP_DEVICE_CAPS != 0 {
        capability.device_caps
    } else {
        capability.capabilities
    };
    if caps & CAP_VIDEO_CAPTURE == 0 || caps & CAP_STREAMING == 0 {
        return Err(io::Error::other("not a streaming capture device"));
    }
    let mut modes = Vec::new();
    for index in 0.. {
        let mut description: FormatDescription = zeroed();
        description.index = index;
        description.kind = CAPTURE;
        if ask(&file, ENUM_FMT, &mut description).is_err() {
            break;
        }
        let pixel_format = description.pixel_format;
        if ![MJPEG, JPEG, H264, YUYV].contains(&pixel_format) {
            continue;
        }
        for (width, height) in sizes(&file, pixel_format) {
            let rate = rate(&file, pixel_format, width, height);
            modes.push(Mode {
                pixel_format,
                width,
                height,
                rate,
            });
        }
    }
    Ok(Camera {
        card: text(&capability.card),
        bus: text(&capability.bus_info),
        modes,
    })
}

/// The picture sizes a coding offers, the largest only where it gives a range.
fn sizes(file: &File, pixel_format: u32) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    for index in 0.. {
        let mut size: FrameSize = zeroed();
        size.index = index;
        size.pixel_format = pixel_format;
        if ask(file, ENUM_FRAMESIZES, &mut size).is_err() {
            break;
        }
        if size.kind == DISCRETE {
            found.push((size.values[0], size.values[1]));
        } else {
            found.push((size.values[1], size.values[4]));
            break;
        }
    }
    found
}

/// The most pictures a second a mode offers, rounded; 30 where the driver doesn't say.
fn rate(file: &File, pixel_format: u32, width: u32, height: u32) -> u32 {
    let mut best = 0;
    for index in 0.. {
        let mut interval: FrameInterval = zeroed();
        interval.index = index;
        interval.pixel_format = pixel_format;
        interval.width = width;
        interval.height = height;
        if ask(file, ENUM_FRAMEINTERVALS, &mut interval).is_err() {
            break;
        }
        let (numerator, denominator) = (interval.values[0], interval.values[1]);
        if let Some(rate) = (denominator + numerator / 2).checked_div(numerator) {
            best = best.max(rate);
        }
        if interval.kind != DISCRETE {
            break;
        }
    }
    if best == 0 { 30 } else { best }
}

/// The cameras udev names by make and serial, each its first video node.
pub fn by_id() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(BY_ID) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-video-index0"))
        })
        .collect();
    found.sort();
    found
}

/// The by-id name of a camera given as a node such as /dev/video0.
pub fn resolve(node: &Path) -> Option<PathBuf> {
    let target = std::fs::canonicalize(node).ok()?;
    by_id()
        .into_iter()
        .find(|path| std::fs::canonicalize(path).is_ok_and(|other| other == target))
}

/// What says which camera it is across restarts: USB make, model, serial and firmware.
pub fn identity(path: &Path) -> Option<String> {
    let node = std::fs::canonicalize(path).ok()?;
    let name = node.file_name()?.to_str()?;
    let usb = Path::new("/sys/class/video4linux")
        .join(name)
        .join("device/..");
    let read = |file: &str| {
        std::fs::read_to_string(usb.join(file))
            .ok()
            .map(|value| value.trim().to_owned())
    };
    let (vendor, product, firmware) = (read("idVendor")?, read("idProduct")?, read("bcdDevice")?);
    Some(match read("serial") {
        Some(serial) if !serial.is_empty() => format!("usb:{vendor}:{product}:{serial}:{firmware}"),
        _ => format!("usb:{vendor}:{product}:{firmware}"),
    })
}

/// A buffer the driver fills, mapped here.
struct Mapped {
    start: *mut c_void,
    length: usize,
}

/// A picture as the camera gave it.
pub struct Frame<'a> {
    pub data: &'a [u8],
    /// When it was captured, on the monotonic clock, where the driver says.
    pub captured: Option<Duration>,
    pub damaged: bool,
}

/// A camera capturing in one mode.
pub struct Stream {
    file: File,
    buffers: Vec<Mapped>,
    pub bytes_per_line: u32,
}

// SAFETY: the mappings belong to the stream alone, and go with it to the thread that reads it.
#[allow(unsafe_code)]
unsafe impl Send for Stream {}

impl Stream {
    /// Opens the camera at `path` capturing in `mode`, its buffers queued and streaming.
    #[allow(unsafe_code)]
    pub fn open(path: &Path, mode: Mode) -> io::Result<Stream> {
        let file = open(path)?;
        let mut format: Format = zeroed();
        format.kind = CAPTURE;
        format.data.pixel.width = mode.width;
        format.data.pixel.height = mode.height;
        format.data.pixel.pixel_format = mode.pixel_format;
        ask(&file, S_FMT, &mut format)?;
        let pixel = format.data.pixel;
        if (pixel.pixel_format, pixel.width, pixel.height)
            != (mode.pixel_format, mode.width, mode.height)
        {
            return Err(io::Error::other(format!(
                "it gave {}x{} for {mode}",
                pixel.width, pixel.height
            )));
        }
        let mut parameters: StreamParameters = zeroed();
        parameters.kind = CAPTURE;
        parameters.numerator = 1;
        parameters.denominator = mode.rate.max(1);
        let _ = ask(&file, S_PARM, &mut parameters);
        let mut wanted: RequestBuffers = zeroed();
        wanted.count = BUFFERS;
        wanted.kind = CAPTURE;
        wanted.memory = MMAP;
        ask(&file, REQBUFS, &mut wanted)?;
        let mut stream = Stream {
            file,
            buffers: Vec::new(),
            bytes_per_line: pixel.bytes_per_line,
        };
        for index in 0..wanted.count {
            let mut buffer = stream.buffer(index);
            ask(&stream.file, QUERYBUF, &mut buffer)?;
            let length = buffer.length as usize;
            // SAFETY: the driver gave this offset and length for this descriptor's buffer `index`.
            let start = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    stream.file.as_raw_fd(),
                    buffer.location.offset as libc::off_t,
                )
            };
            if start == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            stream.buffers.push(Mapped { start, length });
            ask(&stream.file, QBUF, &mut buffer)?;
        }
        let mut kind = CAPTURE as i32;
        ask(&stream.file, STREAMON, &mut kind)?;
        Ok(stream)
    }

    fn buffer(&self, index: u32) -> Buffer {
        let mut buffer: Buffer = zeroed();
        buffer.index = index;
        buffer.kind = CAPTURE;
        buffer.memory = MMAP;
        buffer
    }

    /// Waits up to `wait` for the next picture, has `take` read it, and gives its buffer back.
    #[allow(unsafe_code)]
    pub fn next<R>(
        &mut self,
        wait: Duration,
        take: impl FnOnce(&Frame<'_>) -> R,
    ) -> io::Result<Option<R>> {
        let mut poll = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one pollfd, valid for the call.
        let ready = unsafe { libc::poll(&raw mut poll, 1, wait) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(error)
            };
        }
        if ready == 0 {
            return Ok(None);
        }
        if poll.revents & (libc::POLLERR | libc::POLLHUP) != 0 && poll.revents & libc::POLLIN == 0 {
            return Err(io::Error::other("the camera went away"));
        }
        let mut buffer = self.buffer(0);
        match ask(&self.file, DQBUF, &mut buffer) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        }
        let Some(mapped) = self.buffers.get(buffer.index as usize) else {
            return Err(io::Error::other("a buffer the camera never had"));
        };
        let used = (buffer.bytes_used as usize).min(mapped.length);
        // SAFETY: the buffer is mapped for `length` octets and the driver has written `used` of them.
        let data = unsafe { std::slice::from_raw_parts(mapped.start.cast::<u8>(), used) };
        let monotonic = buffer.flags & TIMESTAMP_MASK == TIMESTAMP_MONOTONIC;
        let captured = (monotonic && buffer.timestamp.tv_sec >= 0).then(|| {
            Duration::new(buffer.timestamp.tv_sec as u64, 0)
                + Duration::from_micros(buffer.timestamp.tv_usec.max(0) as u64)
        });
        let frame = Frame {
            data,
            captured,
            damaged: buffer.flags & FLAG_ERROR != 0,
        };
        let taken = take(&frame);
        ask(&self.file, QBUF, &mut buffer)?;
        Ok(Some(taken))
    }
}

impl Drop for Stream {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let mut kind = CAPTURE as i32;
        let _ = ask(&self.file, STREAMOFF, &mut kind);
        for mapped in &self.buffers {
            // SAFETY: each was mapped by `open` with this length and is unmapped once, here.
            unsafe { libc::munmap(mapped.start, mapped.length) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structs are the kernel's sizes, so each request's number is right.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn structs_are_the_kernels_sizes() {
        assert_eq!(size_of::<Capability>(), 104);
        assert_eq!(size_of::<FormatDescription>(), 64);
        assert_eq!(size_of::<PixelFormat>(), 48);
        assert_eq!(size_of::<Format>(), 208);
        assert_eq!(size_of::<StreamParameters>(), 204);
        assert_eq!(size_of::<RequestBuffers>(), 20);
        assert_eq!(size_of::<Buffer>(), 88);
        assert_eq!(size_of::<FrameSize>(), 44);
        assert_eq!(size_of::<FrameInterval>(), 52);
        assert_eq!(QUERYCAP, 0x8068_5600);
        assert_eq!(S_FMT, 0xc0d0_5605);
        assert_eq!(DQBUF, 0xc058_5611);
        assert_eq!(STREAMON, 0x4004_5612);
        assert_eq!(ENUM_FRAMEINTERVALS, 0xc034_564b);
    }

    #[test]
    fn modes_say_their_coding() {
        let mode = Mode {
            pixel_format: MJPEG,
            width: 1280,
            height: 720,
            rate: 30,
        };
        assert_eq!(mode.to_string(), "mjpeg 1280x720 at 30");
        assert_eq!(fourcc(b"YUYV"), 0x5659_5559);
    }
}
