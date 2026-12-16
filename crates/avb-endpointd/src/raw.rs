//! Raw video, IEEE 1722's RVF, as the daemon takes and sends it: Basic
//! Video's 8-bit 4:2:2 in BT.709 at video range, turned to and from the
//! full-range 4:2:0 planes its JPEGs use. A listener here shows a raw
//! stream on a PipeWire camera, or dumps it, as JPEGs; a camera output
//! sends its pictures raw at 240p.

use std::io;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use atdecc::MacAddress;
use atdecc::stream_format::StreamFormat;
use avb_stream::MediaClock;
use avb_stream::cvf::{Codec, Coded};
use avb_stream::rvf::{self, Packer, RawFormat};

use crate::mjpeg::{Encoder, Planes};

/// `colorspace` of BT.709 (IEEE 1722-2016, Table 43); others are read as BT.601.
const BT709: u8 = 0x8;

/// The JPEG quality a raw picture is coded at for a camera or a dump.
const QUALITY: u8 = 85;

/// Raw video's frame rate here.
pub const RATE: u16 = 30;

/// The size a camera output sends raw video at (BV-45).
pub const SIZE: (u16, u16) = (320, 240);

/// The sizes a video input takes raw video at: 240p on a 100 Mb/s port, 720p at 1 Gb/s and 1080p at 2.5 Gb/s (BV-54).
pub const INPUT_SIZES: [(u16, u16); 3] = [SIZE, (1280, 720), (1920, 1080)];

/// From a camera picture's capture to its first frame's going to the MAC, the same for every picture (BV-52): room to decode, fit and convert it.
pub const SEND_DELAY: std::time::Duration = std::time::Duration::from_millis(40);

/// How far a picture's start may be put back for the one before to finish: a quarter of a picture, so a faster camera has every other picture left out rather than falling behind.
pub const LEEWAY: std::time::Duration = std::time::Duration::from_micros(250_000 / RATE as u64);

/// Class B's measurement intervals a second.
const CLASS_B_INTERVALS: u32 = 4000;

/// Basic Video's raw format at `size` and [`RATE`].
pub fn format((width, height): (u16, u16)) -> StreamFormat {
    rvf::basic_format(width, height, rvf::rate_code(RATE).unwrap_or_default())
}

/// Whether a listener here takes `format`: raw video of a size, 8-bit 4:2:2 or 4:2:0 line pairs.
pub fn readable(format: StreamFormat) -> bool {
    rvf::raw_format(format)
        .is_some_and(|raw| raw.packing().is_some() && raw.width > 0 && raw.height > 0)
}

/// Whether a talker here sends `format`: as [`Packer`] packs it.
pub fn sendable(format: StreamFormat) -> bool {
    rvf::raw_format(format).is_some_and(|raw| Packer::new(0, raw, 1).is_some())
}

/// A raw format's picture size, in pixels.
pub fn size(format: StreamFormat) -> Option<(u32, u32)> {
    let raw = rvf::raw_format(format)?;
    Some((u32::from(raw.width), u32::from(raw.height)))
}

/// What a raw stream in `format` reserves: its frames' size, and the most in a class B interval.
pub fn reservation(format: StreamFormat) -> Option<(u16, u16)> {
    let packer = Packer::new(0, rvf::raw_format(format)?, 1)?;
    Some((
        packer.max_frame_size(),
        packer.max_interval_frames(CLASS_B_INTERVALS),
    ))
}

/// How long after its first line a picture `height` lines tall at `rate` a second shows whole, as its last line is due, in nanoseconds.
pub fn last_line_ns(height: u16, rate: u32) -> u32 {
    let picture = 1_000_000_000 / u64::from(rate.max(1));
    let lines = u64::from(height.max(1));
    u32::try_from(picture * (lines - 1) / lines).unwrap_or(u32::MAX)
}

/// A raw picture's planes as a JPEG takes them: 4:2:0 at full range, BT.601, from BT.709 where its format says so.
pub fn jpeg_planes(planes: &rvf::Planes, colorspace: u8) -> Planes {
    // (Y - 16, Cb - 128, Cr - 128) to full-range codes, in 2^14ths.
    let [luma, blue_y, red_y, blue_blue, red_blue, blue_red, red_red] = if colorspace == BT709 {
        [19077, 1895, 3657, 18462, -2064, -1351, 18342]
    } else {
        [19077, 0, 0, 18651, 0, 0, 18651]
    };
    let (width, height) = (planes.width & !1, planes.height & !1);
    let mut out = Planes::black(width, height);
    if width == 0 || height == 0 || planes.chroma_width == 0 {
        return out;
    }
    let chroma_at = |row: usize, column: usize| {
        let row = (row * planes.chroma_height / planes.height).min(planes.chroma_height - 1);
        let at = row * planes.chroma_width + (column / 2).min(planes.chroma_width - 1);
        (
            i32::from(planes.cb[at]) - 128,
            i32::from(planes.cr[at]) - 128,
        )
    };
    let code =
        |value: i32, offset: i32| ((value + 8192) >> 14).saturating_add(offset).clamp(0, 255) as u8;
    for row in 0..height {
        for column in 0..width {
            let (blue, red) = chroma_at(row, column);
            let y = i32::from(planes.y[row * planes.width + column]) - 16;
            out.luma[row * width + column] = code(luma * y + blue_y * blue + red_y * red, 0);
        }
    }
    let half = width / 2;
    for row in 0..height / 2 {
        for column in 0..half {
            let (upper_blue, upper_red) = chroma_at(row * 2, column * 2);
            let (lower_blue, lower_red) = chroma_at(row * 2 + 1, column * 2);
            let (blue, red) = (upper_blue + lower_blue, upper_red + lower_red);
            out.blue[row * half + column] = code((blue_blue * blue + red_blue * red) / 2, 128);
            out.red[row * half + column] = code((blue_red * blue + red_red * red) / 2, 128);
        }
    }
    out
}

/// A JPEG's full-range BT.601 4:2:0 planes as Basic Video's raw lines: 4:2:2 in BT.709 at video range, in UYVY order.
pub fn uyvy(planes: &Planes) -> Vec<u8> {
    let (width, height) = (planes.width & !1, planes.height & !1);
    let half = planes.width / 2;
    let mut out = Vec::with_capacity(width * 2 * height);
    let code = |value: i32, offset: i32, (least, most): (i32, i32)| {
        ((value + 8192) >> 14)
            .saturating_add(offset)
            .clamp(least, most) as u8
    };
    for row in 0..height {
        for column in (0..width).step_by(2) {
            let at = (row / 2) * half + column / 2;
            let blue = i32::from(planes.blue[at]) - 128;
            let red = i32::from(planes.red[at]) - 128;
            let luma = |pixel: usize| {
                let y = i32::from(planes.luma[row * planes.width + pixel]);
                code(14071 * y - 1663 * blue - 2993 * red, 16, (16, 235))
            };
            out.push(code(14660 * blue + 1650 * red, 128, (16, 240)));
            out.push(luma(column));
            out.push(code(1080 * blue + 14757 * red, 128, (16, 240)));
            out.push(luma(column + 1));
        }
    }
    out
}

/// A raw video stream taken off the port, each picture handed on as a JPEG due as its last line is. Dropping it stops both threads.
pub struct AsJpeg {
    receiving: Option<rvf::receive::Receiving>,
    coding: Option<JoinHandle<()>>,
    counts: Arc<rvf::Counts>,
}

impl AsJpeg {
    /// Takes the frames of `stream_id` sent to `destination` on `interface` in `raw`, and sends each picture coded to `sink`; one it has no room for is counted skipped.
    pub fn start(
        interface: &str,
        stream_id: u64,
        destination: MacAddress,
        raw: RawFormat,
        sink: SyncSender<Coded>,
        clock: MediaClock,
    ) -> io::Result<Self> {
        let counts = Arc::new(rvf::Counts::default());
        let (pictures, taken) = sync_channel::<rvf::Picture>(2);
        let receiving = rvf::receive::Receiving::start_with_clock(
            interface,
            stream_id,
            destination,
            raw,
            pictures,
            counts.clone(),
            clock,
        )?;
        let skipped = counts.clone();
        let coding = std::thread::Builder::new()
            .name("avb-raw-jpeg".into())
            .spawn(move || {
                let encoder = Encoder::new(QUALITY);
                let mut coded = Vec::new();
                while let Ok(picture) = taken.recv() {
                    let planes = jpeg_planes(&picture.planes(), picture.format.colorspace);
                    encoder.encode(&planes, &mut coded);
                    let picture = Coded {
                        codec: Codec::Mjpeg,
                        data: coded.clone(),
                        key: true,
                        at: picture.last_at,
                    };
                    match sink.try_send(picture) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            skipped
                                .skipped
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            })?;
        Ok(Self {
            receiving: Some(receiving),
            coding: Some(coding),
            counts,
        })
    }

    /// How the stream comes: frames, lost, pictures, dropped, late and skipped.
    pub fn counts(&self) -> &Arc<rvf::Counts> {
        &self.counts
    }
}

impl Drop for AsJpeg {
    fn drop(&mut self) {
        // The receiving stops first, which ends the pictures and the coding.
        self.receiving.take();
        if let Some(thread) = self.coding.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_videos_raw_formats_are_read_and_sent_here() {
        let basic = format(SIZE);
        assert!(readable(basic) && sendable(basic));
        assert_eq!(size(basic), Some((320, 240)));
        let (frame_size, interval_frames) = reservation(basic).unwrap();
        // A line of 320 pixels in a frame, 240 lines 30 times a second in 4000 intervals.
        assert_eq!((frame_size, interval_frames), (24 + 8 + 640, 2));
        assert!(!readable(avb_stream::cvf::mjpeg_format(1, 320, 240)));
    }

    #[test]
    fn a_picture_shows_whole_as_its_last_line_is_due() {
        assert_eq!(last_line_ns(240, 30), 33_194_444);
        assert_eq!(last_line_ns(1, 30), 0);
    }

    #[test]
    fn colours_keep_their_look_from_jpeg_to_raw_and_back() {
        // Mid grey, then a saturated colour, in full-range BT.601.
        for (luma, blue, red) in [(128u8, 128u8, 128u8), (90, 200, 60), (200, 60, 170)] {
            let mut planes = Planes::black(4, 2);
            planes.luma.fill(luma);
            planes.blue.fill(blue);
            planes.red.fill(red);
            let lines = uyvy(&planes);
            let raw = rvf::Picture {
                format: rvf::raw_format(format((4, 2))).unwrap(),
                packing: rvf::Packing::Uyvy,
                data: lines,
                at: None,
                last_at: None,
                missing: 0,
            };
            let back = jpeg_planes(&raw.planes(), raw.format.colorspace);
            let near = |a: u8, b: u8| a.abs_diff(b) <= 2;
            assert!(
                near(back.luma[0], luma),
                "{luma} came back {}",
                back.luma[0]
            );
            assert!(
                near(back.blue[0], blue),
                "{blue} came back {}",
                back.blue[0]
            );
            assert!(near(back.red[0], red), "{red} came back {}", back.red[0]);
        }
    }

    #[test]
    fn black_is_video_ranges_black() {
        let lines = uyvy(&Planes::black(2, 2));
        assert_eq!(&lines[..4], &[128, 16, 128, 16]);
    }
}
