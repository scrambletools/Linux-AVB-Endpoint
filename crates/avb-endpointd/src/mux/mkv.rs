//! MJPEG in a Matroska file: a segment of unknown size, its header and
//! track first, then each picture a SimpleBlock in clusters of about a
//! second, each written whole. A file cut short plays up to its last
//! whole cluster; one finished says its size and length, and where each
//! cluster is, for seeking.

use std::io::{self, Seek, SeekFrom, Write};

use super::{Container, LAST_PICTURE, PIECE, Pace};

/// Element IDs (RFC 9559).
const EBML: u32 = 0x1a45_dfa3;
const EBML_VERSION: u32 = 0x4286;
const EBML_READ_VERSION: u32 = 0x42f7;
const EBML_MAX_ID_LENGTH: u32 = 0x42f2;
const EBML_MAX_SIZE_LENGTH: u32 = 0x42f3;
const DOC_TYPE: u32 = 0x4282;
const DOC_TYPE_VERSION: u32 = 0x4287;
const DOC_TYPE_READ_VERSION: u32 = 0x4285;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114d_9b74;
const SEEK: u32 = 0x4dbb;
const SEEK_ID: u32 = 0x53ab;
const SEEK_POSITION: u32 = 0x53ac;
const INFO: u32 = 0x1549_a966;
const TIMESTAMP_SCALE: u32 = 0x2a_d7b1;
const MUXING_APP: u32 = 0x4d80;
const WRITING_APP: u32 = 0x5741;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_ae6b;
const TRACK_ENTRY: u32 = 0xae;
const TRACK_NUMBER: u32 = 0xd7;
const TRACK_UID: u32 = 0x73c5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_LACING: u32 = 0x9c;
const CODEC_ID: u32 = 0x86;
const VIDEO: u32 = 0xe0;
const PIXEL_WIDTH: u32 = 0xb0;
const PIXEL_HEIGHT: u32 = 0xba;
const CLUSTER: u32 = 0x1f43_b675;
const TIMESTAMP: u32 = 0xe7;
const SIMPLE_BLOCK: u32 = 0xa3;
const CUES: u32 = 0x1c53_bb6b;
const CUE_POINT: u32 = 0xbb;
const CUE_TIME: u32 = 0xb3;
const CUE_TRACK_POSITIONS: u32 = 0xb7;
const CUE_TRACK: u32 = 0xf7;
const CUE_CLUSTER_POSITION: u32 = 0xf1;
const VOID: u32 = 0xec;

/// Room kept after the segment's start for the SeekHead written at the
/// end: three entries, each position in eight octets, and a Void after.
const SEEK_HEAD_ROOM: usize = 80;

/// The Duration element's size, which a Void keeps room for in the Info.
const DURATION_SIZE: usize = 11;

/// A segment of unknown size, as the file is written as it comes.
const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

/// The application its files name.
const APP: &str = concat!("avb-endpointd ", env!("CARGO_PKG_VERSION"));

/// MJPEG written to `out` as Matroska.
pub struct Mkv<W: Write + Seek> {
    out: W,
    started: bool,
    pace: Pace,
    /// Where the segment's size and its data are in the file.
    segment_size_at: u64,
    segment_at: u64,
    /// Where the room for the SeekHead and the Duration are.
    seek_head_at: u64,
    duration_at: u64,
    /// The Info's and Tracks' positions in the segment.
    info: u64,
    tracks: u64,
    /// The cluster being gathered: its time in ms, and its blocks.
    cluster: Option<(i64, Vec<u8>)>,
    /// Each cluster written: its time, and its position in the segment.
    cues: Vec<(i64, u64)>,
    /// The last picture's time and length in ms.
    last: Option<(i64, i64)>,
    finished: bool,
}

impl<W: Write + Seek> Mkv<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            started: false,
            pace: Pace::default(),
            segment_size_at: 0,
            segment_at: 0,
            seek_head_at: 0,
            duration_at: 0,
            info: 0,
            tracks: 0,
            cluster: None,
            cues: Vec::new(),
            last: None,
            finished: false,
        }
    }

    /// The file written so far, as tests read it.
    pub fn get_ref(&self) -> &W {
        &self.out
    }

    /// The file's start: its EBML header, then the segment's, the room
    /// for the SeekHead, the Info and the track.
    fn start(&mut self, width: u32, height: u32) -> io::Result<()> {
        let mut header = Vec::new();
        header.extend(uint(EBML_VERSION, 1));
        header.extend(uint(EBML_READ_VERSION, 1));
        header.extend(uint(EBML_MAX_ID_LENGTH, 4));
        header.extend(uint(EBML_MAX_SIZE_LENGTH, 8));
        header.extend(string(DOC_TYPE, "matroska"));
        header.extend(uint(DOC_TYPE_VERSION, 4));
        header.extend(uint(DOC_TYPE_READ_VERSION, 2));
        let mut out = element(EBML, &header);
        out.extend(id(SEGMENT));
        let segment_size_at = out.len() as u64;
        out.extend_from_slice(&UNKNOWN_SIZE);
        let segment_at = out.len() as u64;
        let seek_head_at = out.len() as u64;
        out.extend(void(SEEK_HEAD_ROOM));

        let info = out.len() as u64 - segment_at;
        let mut body = uint(TIMESTAMP_SCALE, 1_000_000);
        body.extend(string(MUXING_APP, APP));
        body.extend(string(WRITING_APP, APP));
        let duration_in_info = body.len();
        body.extend(void(DURATION_SIZE));
        let info_element = element(INFO, &body);
        let duration_at =
            out.len() as u64 + (info_element.len() - body.len()) as u64 + duration_in_info as u64;
        out.extend(info_element);

        let tracks = out.len() as u64 - segment_at;
        let mut video = uint(PIXEL_WIDTH, u64::from(width));
        video.extend(uint(PIXEL_HEIGHT, u64::from(height)));
        let mut entry = uint(TRACK_NUMBER, 1);
        entry.extend(uint(TRACK_UID, 1));
        entry.extend(uint(TRACK_TYPE, 1));
        entry.extend(uint(FLAG_LACING, 0));
        entry.extend(string(CODEC_ID, "V_MJPEG"));
        entry.extend(element(VIDEO, &video));
        out.extend(element(TRACKS, &element(TRACK_ENTRY, &entry)));

        self.out.write_all(&out)?;
        self.out.flush()?;
        self.segment_size_at = segment_size_at;
        self.segment_at = segment_at;
        self.seek_head_at = seek_head_at;
        self.duration_at = duration_at;
        self.info = info;
        self.tracks = tracks;
        self.started = true;
        Ok(())
    }

    /// Writes the cluster gathered, whole, at the end of the file.
    fn write_cluster(&mut self) -> io::Result<()> {
        let Some((time, blocks)) = self.cluster.take() else {
            return Ok(());
        };
        let position = self.out.stream_position()? - self.segment_at;
        let mut body = uint(TIMESTAMP, time.max(0) as u64);
        body.extend(blocks);
        self.out.write_all(&element(CLUSTER, &body))?;
        self.out.flush()?;
        self.cues.push((time, position));
        Ok(())
    }
}

impl<W: Write + Seek> Container for Mkv<W> {
    fn picture(&mut self, data: &[u8], _key: bool, at: i64) -> io::Result<bool> {
        if self.finished {
            return Ok(false);
        }
        if !self.started {
            let (width, height) = jpeg_size(data).unwrap_or((0, 0));
            self.start(width, height)?;
        }
        let at = self.pace.next(at) / 1_000_000;
        if let Some((last, _)) = self.last {
            self.last = Some((at, (at - last).max(1)));
        } else {
            self.last = Some((at, LAST_PICTURE / 1_000_000));
        }
        // A new cluster once this one spans a piece, or its blocks'
        // relative times would overflow.
        let starts = match &self.cluster {
            Some((time, _)) => at - time >= PIECE / 1_000_000 || at - time > i64::from(i16::MAX),
            None => true,
        };
        if starts {
            self.write_cluster()?;
            self.cluster = Some((at, Vec::new()));
        }
        if let Some((time, blocks)) = &mut self.cluster {
            // Track 1, its time from the cluster's, a key picture: every
            // JPEG is.
            let mut block = vec![0x81];
            block.extend_from_slice(&((at - *time) as i16).to_be_bytes());
            block.push(0x80);
            block.extend_from_slice(data);
            blocks.extend(element(SIMPLE_BLOCK, &block));
        }
        Ok(true)
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.finished || !self.started {
            self.finished = true;
            return Ok(());
        }
        self.finished = true;
        self.write_cluster()?;
        // The cues, after the clusters.
        let cues = self.out.stream_position()? - self.segment_at;
        let mut points = Vec::new();
        for (time, position) in &self.cues {
            let mut track = uint(CUE_TRACK, 1);
            track.extend(uint(CUE_CLUSTER_POSITION, *position));
            let mut point = uint(CUE_TIME, (*time).max(0) as u64);
            point.extend(element(CUE_TRACK_POSITIONS, &track));
            points.extend(element(CUE_POINT, &point));
        }
        self.out.write_all(&element(CUES, &points))?;
        let end = self.out.stream_position()?;

        // The segment's size, its length, and where its parts are.
        self.out.seek(SeekFrom::Start(self.segment_size_at))?;
        self.out.write_all(&size_of(end - self.segment_at, 8))?;
        let (last, length) = self.last.unwrap_or((0, 0));
        self.out.seek(SeekFrom::Start(self.duration_at))?;
        self.out
            .write_all(&float(DURATION, (last + length) as f64))?;
        let mut seeks = Vec::new();
        for (target, position) in [(INFO, self.info), (TRACKS, self.tracks), (CUES, cues)] {
            let mut seek = binary(SEEK_ID, &id(target));
            seek.extend(uint_in(SEEK_POSITION, position, 8));
            seeks.extend(element(SEEK, &seek));
        }
        let mut seek_head = element(SEEK_HEAD, &seeks);
        seek_head.extend(void(SEEK_HEAD_ROOM - seek_head.len()));
        self.out.seek(SeekFrom::Start(self.seek_head_at))?;
        self.out.write_all(&seek_head)?;
        self.out.seek(SeekFrom::Start(end))?;
        self.out.flush()
    }
}

/// A baseline or progressive JPEG's size in pixels, from its frame
/// header.
pub fn jpeg_size(jpeg: &[u8]) -> Option<(u32, u32)> {
    if jpeg.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut at = 2;
    while at + 4 <= jpeg.len() {
        if jpeg[at] != 0xff {
            return None;
        }
        let marker = jpeg[at + 1];
        let length = usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let frame = jpeg.get(at + 4..at + 9)?;
            let height = u16::from_be_bytes([frame[1], frame[2]]);
            let width = u16::from_be_bytes([frame[3], frame[4]]);
            return Some((u32::from(width), u32::from(height)));
        }
        at += 2 + length;
    }
    None
}

/// An element ID, its marker bits included, in as few octets as it has.
fn id(id: u32) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let skip = bytes.iter().take_while(|byte| **byte == 0).count().min(3);
    bytes[skip..].to_vec()
}

/// A size as a variable-length integer of `width` octets.
fn size_of(size: u64, width: usize) -> Vec<u8> {
    let mut out = size.to_be_bytes()[8 - width..].to_vec();
    out[0] |= 0x80 >> (width - 1);
    out
}

/// A size in as few octets as hold it.
fn size(size: u64) -> Vec<u8> {
    let width = (1..=8)
        .find(|width| size < (1u64 << (7 * width)) - 1)
        .unwrap_or(8);
    size_of(size, width)
}

fn element(kind: u32, body: &[u8]) -> Vec<u8> {
    let mut out = id(kind);
    out.extend(size(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn uint(kind: u32, value: u64) -> Vec<u8> {
    let width = (1..=8)
        .find(|width| value.checked_shr(8 * *width as u32).unwrap_or(0) == 0)
        .unwrap_or(8);
    uint_in(kind, value, width)
}

fn uint_in(kind: u32, value: u64, width: usize) -> Vec<u8> {
    element(kind, &value.to_be_bytes()[8 - width..])
}

fn float(kind: u32, value: f64) -> Vec<u8> {
    element(kind, &value.to_be_bytes())
}

fn string(kind: u32, value: &str) -> Vec<u8> {
    element(kind, value.as_bytes())
}

fn binary(kind: u32, value: &[u8]) -> Vec<u8> {
    element(kind, value)
}

/// A Void element of `total` octets, its header included.
fn void(total: usize) -> Vec<u8> {
    let mut out = id(VOID);
    out.extend(size_of((total - 2) as u64, 1));
    out.resize(total, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The elements at the top of `data`: each one's ID and body; an
    /// unknown size runs to the end.
    fn elements(data: &[u8]) -> Vec<(u32, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < data.len() {
            let first = data[at];
            let id_width = first.leading_zeros() as usize + 1;
            let kind = data[at..at + id_width]
                .iter()
                .fold(0u32, |id, byte| id << 8 | u32::from(*byte));
            at += id_width;
            let width = data[at].leading_zeros() as usize + 1;
            let mut value = u64::from(data[at]) & (0xff >> width);
            for byte in &data[at + 1..at + width] {
                value = value << 8 | u64::from(*byte);
            }
            let unknown = value == (1u64 << (7 * width)) - 1;
            at += width;
            let end = if unknown {
                data.len()
            } else {
                at + value as usize
            };
            out.push((kind, &data[at..end]));
            at = end;
        }
        out
    }

    /// A JPEG's start: SOI, an APP0 and a baseline frame header.
    fn jpeg(width: u16, height: u16, fill: u8) -> Vec<u8> {
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8];
        jpeg.extend_from_slice(&height.to_be_bytes());
        jpeg.extend_from_slice(&width.to_be_bytes());
        jpeg.extend_from_slice(&[1, 1, 0x11, 0]);
        jpeg.extend(std::iter::repeat_n(fill, 40));
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg
    }

    #[test]
    fn a_jpeg_says_its_size() {
        assert_eq!(jpeg_size(&jpeg(1280, 720, 1)), Some((1280, 720)));
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff]), None);
        assert_eq!(jpeg_size(b"not a jpeg"), None);
    }

    #[test]
    fn ebml_sizes_and_ids_take_the_octets_they_need() {
        assert_eq!(size(0), [0x80]);
        assert_eq!(size(126), [0xfe]);
        assert_eq!(size(127), [0x40, 0x7f], "all ones is unknown");
        assert_eq!(size(300), [0x41, 0x2c]);
        assert_eq!(size_of(5, 8), [1, 0, 0, 0, 0, 0, 0, 5]);
        assert_eq!(id(VOID), [0xec]);
        assert_eq!(id(SEGMENT), [0x18, 0x53, 0x80, 0x67]);
        assert_eq!(uint(TRACK_NUMBER, 1), [0xd7, 0x81, 1]);
        assert_eq!(
            uint(TIMESTAMP_SCALE, 1_000_000),
            [0x2a, 0xd7, 0xb1, 0x83, 0x0f, 0x42, 0x40]
        );
        assert_eq!(void(5), [0xec, 0x83, 0, 0, 0]);
    }

    #[test]
    fn mjpeg_goes_in_clusters_with_its_times() {
        let mut mkv = Mkv::new(Cursor::new(Vec::new()));
        let ms = |ms: i64| ms * 1_000_000;
        // 45 pictures, 30 ms apart: two clusters, the second from 1.02 s.
        for n in 0..45 {
            assert!(
                mkv.picture(&jpeg(640, 480, n as u8), true, ms(n * 30))
                    .unwrap()
            );
        }
        mkv.finish().unwrap();
        assert!(!mkv.picture(&jpeg(640, 480, 0), true, ms(1400)).unwrap());
        let file = mkv.get_ref().get_ref();

        let top = elements(file);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, EBML);
        assert_eq!(top[1].0, SEGMENT);
        let segment = elements(top[1].1);
        let kinds: Vec<u32> = segment.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(
            kinds,
            [SEEK_HEAD, VOID, INFO, TRACKS, CLUSTER, CLUSTER, CUES]
        );
        // The Info's length: the last picture at 1.32 s, lasting 30 ms.
        let info = elements(segment[2].1);
        let duration = info.iter().find(|(kind, _)| *kind == DURATION).unwrap();
        assert_eq!(f64::from_be_bytes(duration.1.try_into().unwrap()), 1350.0);
        // The track: MJPEG of the first picture's size.
        let entry = elements(elements(segment[3].1)[0].1);
        let codec = entry.iter().find(|(kind, _)| *kind == CODEC_ID).unwrap();
        assert_eq!(codec.1, b"V_MJPEG");
        let video = elements(entry.iter().find(|(kind, _)| *kind == VIDEO).unwrap().1);
        assert_eq!(video[0], (PIXEL_WIDTH, &[0x02, 0x80][..]));
        assert_eq!(video[1], (PIXEL_HEIGHT, &[0x01, 0xe0][..]));
        // The second cluster: from 1020 ms, its first block at 0, a key
        // picture, the JPEG whole.
        let cluster = elements(segment[5].1);
        assert_eq!(cluster[0], (TIMESTAMP, &[0x03, 0xfc][..]));
        assert_eq!(cluster.len(), 1 + 11);
        let block = cluster[1].1;
        assert_eq!(&block[..4], &[0x81, 0, 0, 0x80]);
        assert_eq!(&block[4..], &jpeg(640, 480, 34)[..]);
        assert_eq!(&cluster[2].1[1..3], &30i16.to_be_bytes());
        // The SeekHead finds the cues where they are.
        let seeks = elements(segment[0].1);
        let cues_seek = elements(seeks[2].1);
        assert_eq!(cues_seek[0].1, &id(CUES)[..]);
        let position = u64::from_be_bytes(cues_seek[1].1.try_into().unwrap());
        let segment_at = (top[1].1.as_ptr() as usize - file.as_ptr() as usize) as u64;
        assert_eq!(
            &file[(segment_at + position) as usize..][..4],
            &id(CUES)[..]
        );
        let points = elements(elements(&file[(segment_at + position) as usize..])[0].1);
        assert_eq!(points.len(), 2);
    }

    #[test]
    fn a_file_cut_short_has_its_whole_clusters() {
        let mut mkv = Mkv::new(Cursor::new(Vec::new()));
        for n in 0..40 {
            mkv.picture(&jpeg(320, 240, 1), true, n * 33_000_000)
                .unwrap();
        }
        // Not finished, as after a crash: the segment of unknown size
        // holds the first cluster, the second still gathered.
        let file = mkv.get_ref().get_ref().clone();
        let top = elements(&file);
        let segment = elements(top[1].1);
        let kinds: Vec<u32> = segment.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [VOID, INFO, TRACKS, CLUSTER]);
        assert_eq!(elements(segment[3].1).len(), 1 + 31);
    }
}
