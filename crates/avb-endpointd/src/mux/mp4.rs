//! H.264 in a fragmented MP4 file (ISO/IEC 14496-12 and -15): the movie
//! header once the first key picture brings the parameter sets, then a
//! fragment, a `moof` and its `mdat`, each second or so. A file cut short
//! plays up to its last whole fragment.

use std::io::{self, Write};

use super::h264::{self, AUD, PPS, SPS, SequenceInfo};
use super::{Container, LAST_PICTURE, PIECE, Pace};

/// Ticks a second of the track's time, as video takes it.
const TIMESCALE: u32 = 90_000;

/// The one track's ID.
const TRACK: u32 = 1;

/// Sample flags: a key picture depends on none; any other on one before
/// it, and is no sync sample.
const KEY_FLAGS: u32 = 0x0200_0000;
const OTHER_FLAGS: u32 = 0x0101_0000;

/// A picture waiting for its fragment: its data as MP4 has it, each NAL
/// unit after its length, and its time in ticks.
struct Sample {
    data: Vec<u8>,
    key: bool,
    at: u64,
}

/// H.264 written to `out` as a fragmented MP4.
pub struct Mp4<W: Write> {
    out: W,
    started: bool,
    pace: Pace,
    waiting: Vec<Sample>,
    /// The last fragment's last picture's length, for the very last.
    last_length: u64,
    fragments: u32,
    finished: bool,
}

impl<W: Write> Mp4<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            started: false,
            pace: Pace::default(),
            waiting: Vec::new(),
            last_length: ticks(LAST_PICTURE),
            fragments: 0,
            finished: false,
        }
    }

    /// The file written so far, as tests read it.
    pub fn get_ref(&self) -> &W {
        &self.out
    }

    /// Writes the fragment of the pictures waiting, the last lasting
    /// until `next`, or as long as the one before it where none follows.
    fn write_fragment(&mut self, next: Option<u64>) -> io::Result<()> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let lengths: Vec<u64> = (0..self.waiting.len())
            .map(|at| {
                let following = self.waiting.get(at + 1).map(|sample| sample.at).or(next);
                match following {
                    Some(following) => following.saturating_sub(self.waiting[at].at).max(1),
                    None => self.last_length,
                }
            })
            .collect();
        self.last_length = *lengths.last().unwrap_or(&self.last_length);
        self.fragments += 1;
        let samples = std::mem::take(&mut self.waiting);
        let fragment = fragment(self.fragments, &samples, &lengths);
        self.out.write_all(&fragment)?;
        self.out.flush()
    }
}

impl<W: Write> Container for Mp4<W> {
    fn picture(&mut self, data: &[u8], key: bool, at: i64) -> io::Result<bool> {
        if self.finished {
            return Ok(false);
        }
        let units = h264::nal_units(data);
        if !self.started {
            if !key {
                return Ok(false);
            }
            let sps: Vec<&[u8]> = units
                .iter()
                .copied()
                .filter(|unit| h264::nal_type(unit) == SPS)
                .collect();
            let pps: Vec<&[u8]> = units
                .iter()
                .copied()
                .filter(|unit| h264::nal_type(unit) == PPS)
                .collect();
            let Some(info) = sps.first().and_then(|sps| h264::sequence_info(sps)) else {
                // A key picture without its parameter sets: wait for one
                // with them.
                return Ok(false);
            };
            if pps.is_empty() {
                return Ok(false);
            }
            self.out.write_all(&init_segment(&info, &sps, &pps))?;
            self.started = true;
        }
        let at = ticks(self.pace.next(at));
        // Each NAL unit after its length; the parameter sets and access
        // unit delimiters are the header's.
        let mut sample = Vec::with_capacity(data.len());
        for unit in units {
            if matches!(h264::nal_type(unit), SPS | PPS | AUD) {
                continue;
            }
            sample.extend_from_slice(&(unit.len() as u32).to_be_bytes());
            sample.extend_from_slice(unit);
        }
        // A fragment ends before a key picture, or once it spans a piece.
        let span = self
            .waiting
            .first()
            .is_some_and(|first| at.saturating_sub(first.at) >= ticks(PIECE));
        if key || span {
            self.write_fragment(Some(at))?;
        }
        self.waiting.push(Sample {
            data: sample,
            key,
            at,
        });
        Ok(true)
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.write_fragment(None)?;
        self.out.flush()
    }
}

/// Nanoseconds as ticks of the track's time.
fn ticks(nanoseconds: i64) -> u64 {
    (nanoseconds.max(0) as u128 * u128::from(TIMESCALE) / 1_000_000_000) as u64
}

/// A box: its size, its type, then `body`.
fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// A full box: a box whose body starts with its version and flags.
fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut whole = Vec::with_capacity(body.len() + 4);
    whole.extend_from_slice(&((u32::from(version) << 24) | (flags & 0x00ff_ffff)).to_be_bytes());
    whole.extend_from_slice(body);
    mp4_box(kind, &whole)
}

/// The unity matrix of a movie or track header.
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

/// The file's start: `ftyp`, and the movie header with the one track,
/// its sample description from the parameter sets, and no samples, as
/// the fragments carry them.
fn init_segment(info: &SequenceInfo, sps: &[&[u8]], pps: &[&[u8]]) -> Vec<u8> {
    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso6avc1mp41");
    let mut mvhd = words(&[0, 0, 1000, 0, 0x0001_0000]);
    mvhd.extend_from_slice(&[0x01, 0x00, 0, 0]);
    mvhd.extend_from_slice(&[0; 8]);
    mvhd.extend(words(&MATRIX));
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend(words(&[TRACK + 1]));
    let mvhd = full_box(b"mvhd", 0, 0, &mvhd);

    let mut tkhd = words(&[0, 0, TRACK, 0, 0]);
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    tkhd.extend(words(&MATRIX));
    tkhd.extend(words(&[info.width << 16, info.height << 16]));
    let tkhd = full_box(b"tkhd", 0, 3, &tkhd);

    let mut mdhd = words(&[0, 0, TIMESCALE, 0]);
    // "und", and pre_defined.
    mdhd.extend_from_slice(&[0x55, 0xc4, 0, 0]);
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd);
    let mut hdlr = words(&[0]);
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(b"VideoHandler\0");
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr);

    let vmhd = full_box(b"vmhd", 0, 1, &[0; 8]);
    let url = full_box(b"url ", 0, 1, &[]);
    let mut dref = words(&[1]);
    dref.extend(url);
    let dinf = mp4_box(b"dinf", &full_box(b"dref", 0, 0, &dref));

    let mut stsd = words(&[1]);
    stsd.extend(avc1(info, sps, pps));
    let mut stbl = full_box(b"stsd", 0, 0, &stsd);
    stbl.extend(full_box(b"stts", 0, 0, &words(&[0])));
    stbl.extend(full_box(b"stsc", 0, 0, &words(&[0])));
    stbl.extend(full_box(b"stsz", 0, 0, &words(&[0, 0])));
    stbl.extend(full_box(b"stco", 0, 0, &words(&[0])));
    let mut minf = vmhd;
    minf.extend(dinf);
    minf.extend(mp4_box(b"stbl", &stbl));
    let mut mdia = mdhd;
    mdia.extend(hdlr);
    mdia.extend(mp4_box(b"minf", &minf));
    let mut trak = tkhd;
    trak.extend(mp4_box(b"mdia", &mdia));

    let trex = full_box(b"trex", 0, 0, &words(&[TRACK, 1, 0, 0, 0]));
    let mut moov = mvhd;
    moov.extend(mp4_box(b"trak", &trak));
    moov.extend(mp4_box(b"mvex", &trex));

    let mut out = ftyp;
    out.extend(mp4_box(b"moov", &moov));
    out
}

/// The sample entry: the pictures' size, and the decoder's configuration
/// with the parameter sets (14496-15, 5.3.3.1).
fn avc1(info: &SequenceInfo, sps: &[&[u8]], pps: &[&[u8]]) -> Vec<u8> {
    let mut entry = vec![0; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 16]);
    entry.extend_from_slice(&(info.width.min(0xffff) as u16).to_be_bytes());
    entry.extend_from_slice(&(info.height.min(0xffff) as u16).to_be_bytes());
    entry.extend(words(&[0x0048_0000, 0x0048_0000, 0]));
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 32]);
    entry.extend_from_slice(&[0x00, 0x18, 0xff, 0xff]);

    let mut avcc = vec![
        1,
        info.profile,
        info.compatibility,
        info.level,
        0xfc | 3,
        0xe0 | sps.len().min(31) as u8,
    ];
    for unit in sps.iter().take(31) {
        avcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
        avcc.extend_from_slice(unit);
    }
    avcc.push(pps.len().min(255) as u8);
    for unit in pps.iter().take(255) {
        avcc.extend_from_slice(&(unit.len() as u16).to_be_bytes());
        avcc.extend_from_slice(unit);
    }
    if matches!(info.profile, 100 | 110 | 122 | 144) {
        avcc.push(0xfc | (info.chroma_format as u8 & 3));
        avcc.push(0xf8 | (info.bit_depth_luma.saturating_sub(8) as u8 & 7));
        avcc.push(0xf8 | (info.bit_depth_chroma.saturating_sub(8) as u8 & 7));
        avcc.push(0);
    }
    entry.extend(mp4_box(b"avcC", &avcc));
    mp4_box(b"avc1", &entry)
}

/// Fragment `sequence`: a `moof` saying each sample's length, size and
/// whether it is a key picture, then the `mdat` of the samples.
fn fragment(sequence: u32, samples: &[Sample], lengths: &[u64]) -> Vec<u8> {
    let mfhd = full_box(b"mfhd", 0, 0, &words(&[sequence]));
    // default-base-is-moof
    let tfhd = full_box(b"tfhd", 0, 0x02_0000, &words(&[TRACK]));
    let start = samples.first().map_or(0, |sample| sample.at);
    let tfdt = full_box(b"tfdt", 1, 0, &start.to_be_bytes());
    // data offset, and each sample's length, size and flags.
    let trun_flags = 0x0001 | 0x0100 | 0x0200 | 0x0400;
    let trun_body = |offset: u32| {
        let mut body = words(&[samples.len() as u32, offset]);
        for (sample, length) in samples.iter().zip(lengths) {
            body.extend(words(&[
                (*length).min(u64::from(u32::MAX)) as u32,
                sample.data.len() as u32,
                if sample.key { KEY_FLAGS } else { OTHER_FLAGS },
            ]));
        }
        body
    };
    let moof_of = |offset: u32| {
        let mut traf = tfhd.clone();
        traf.extend(tfdt.clone());
        traf.extend(full_box(b"trun", 0, trun_flags, &trun_body(offset)));
        let mut moof = mfhd.clone();
        moof.extend(mp4_box(b"traf", &traf));
        mp4_box(b"moof", &moof)
    };
    // The data starts after the moof and the mdat's header.
    let moof_size = moof_of(0).len() as u32;
    let mut out = moof_of(moof_size + 8);
    let data: usize = samples.iter().map(|sample| sample.data.len()).sum();
    out.extend_from_slice(&(data as u32 + 8).to_be_bytes());
    out.extend_from_slice(b"mdat");
    for sample in samples {
        out.extend_from_slice(&sample.data);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::h264::tests::baseline_sps;

    /// The boxes at the top of `data`: each one's type and body.
    fn boxes(data: &[u8]) -> Vec<(String, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= data.len() {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            let kind = String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned();
            out.push((kind, &data[at + 8..at + size]));
            at += size;
        }
        assert_eq!(at, data.len(), "whole boxes");
        out
    }

    fn unit(header: u8, length: usize) -> Vec<u8> {
        let mut unit = vec![0, 0, 0, 1, header];
        unit.extend((0..length).map(|at| (at % 200) as u8 + 1));
        unit
    }

    fn key(sps: &[u8]) -> Vec<u8> {
        let mut picture = vec![0, 0, 0, 1];
        picture.extend_from_slice(sps);
        picture.extend(unit(0x68, 3));
        picture.extend(unit(0x65, 500));
        picture
    }

    #[test]
    fn h264_goes_in_fragments_from_its_first_key_picture() {
        let sps = baseline_sps(320, 240);
        let mut mp4 = Mp4::new(Vec::new());
        let ms = |ms: i64| ms * 1_000_000;
        // Before the first key picture: left out.
        assert!(!mp4.picture(&unit(0x41, 50), false, 0).unwrap());
        assert!(mp4.picture(&key(&sps), true, ms(10)).unwrap());
        assert!(mp4.picture(&unit(0x41, 100), false, ms(43)).unwrap());
        assert!(mp4.picture(&unit(0x41, 120), false, ms(77)).unwrap());
        // A key picture ends the fragment before it.
        assert!(mp4.picture(&key(&sps), true, ms(110)).unwrap());
        mp4.finish().unwrap();
        assert!(!mp4.picture(&unit(0x41, 10), false, ms(140)).unwrap());

        let file = mp4.get_ref();
        let top = boxes(file);
        let kinds: Vec<&str> = top.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "moov", "moof", "mdat", "moof", "mdat"]);
        // The sample entry has the size and the parameter sets.
        let moov = top[1].1;
        let avcc = moov
            .windows(4)
            .position(|window| window == b"avcC")
            .unwrap();
        assert_eq!(&moov[avcc + 4..avcc + 8], &[1, 66, 0xc0, 30]);
        let avc1 = moov
            .windows(4)
            .position(|window| window == b"avc1")
            .unwrap();
        assert_eq!(&moov[avc1 + 4 + 24..avc1 + 4 + 28], &[1, 64, 0, 240]);

        // The first fragment: three samples, 33 ms, 34 ms and 33 ms long
        // in 90 kHz ticks, the first a key picture.
        let moof = boxes(top[2].1);
        let traf = boxes(moof[1].1);
        assert_eq!(traf[1].0, "tfdt");
        assert_eq!(&traf[1].1[4..], &900u64.to_be_bytes());
        let trun = traf[2].1;
        assert_eq!(u32::from_be_bytes(trun[4..8].try_into().unwrap()), 3);
        let offset = u32::from_be_bytes(trun[8..12].try_into().unwrap()) as usize;
        let entry = |at: usize, field: usize| {
            let from = 12 + at * 12 + field * 4;
            u32::from_be_bytes(trun[from..from + 4].try_into().unwrap())
        };
        assert_eq!([entry(0, 0), entry(1, 0), entry(2, 0)], [2970, 3060, 2970]);
        assert_eq!(entry(0, 2), KEY_FLAGS);
        assert_eq!(entry(1, 2), OTHER_FLAGS);
        // The key sample is its IDR alone, after its length.
        assert_eq!(entry(0, 1), 4 + 501);
        let moof_start = top[0].1.len() + 8 + top[1].1.len() + 8;
        assert_eq!(
            &file[moof_start + offset..moof_start + offset + 5],
            &[0, 0, 1, 0xf5, 0x65]
        );
        // The last fragment: one picture, as long as the one before it.
        let traf = boxes(boxes(top[4].1)[1].1);
        assert_eq!(&traf[2].1[12..16], &2970u32.to_be_bytes());
    }

    #[test]
    fn a_long_run_without_key_pictures_still_goes_in_pieces() {
        let sps = baseline_sps(64, 64);
        let mut mp4 = Mp4::new(Vec::new());
        mp4.picture(&key(&sps), true, 0).unwrap();
        for n in 1..=90 {
            mp4.picture(&unit(0x41, 20), false, n * 33_333_333).unwrap();
        }
        let fragments = boxes(mp4.get_ref())
            .iter()
            .filter(|(kind, _)| kind == "moof")
            .count();
        assert_eq!(fragments, 2, "two whole seconds written, the third waiting");
    }

    #[test]
    fn a_key_picture_without_its_parameter_sets_waits() {
        let mut mp4 = Mp4::new(Vec::new());
        assert!(!mp4.picture(&unit(0x65, 10), true, 0).unwrap());
        assert!(mp4.get_ref().is_empty());
        mp4.finish().unwrap();
        assert!(mp4.get_ref().is_empty());
    }
}
