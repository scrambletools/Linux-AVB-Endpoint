//! What an MP4 file needs of H.264 (ITU-T H.264): an access unit's NAL
//! units from its Annex B byte stream, and the picture size and profile a
//! sequence parameter set says.

/// NAL unit types.
pub const SPS: u8 = 7;
pub const PPS: u8 = 8;
pub const AUD: u8 = 9;

/// The NAL units of an access unit in Annex B, each after a start code of
/// three or four octets, without them; the zero octets before a start
/// code, which Annex B allows, are left out of the unit before it.
pub fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
    // Where each start code's 00 00 01 is.
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 3 <= stream.len() {
        if stream[at] == 0 && stream[at + 1] == 0 && stream[at + 2] == 1 {
            starts.push(at);
            at += 3;
        } else {
            at += 1;
        }
    }
    let mut units = Vec::new();
    for (index, &start) in starts.iter().enumerate() {
        let begin = start + 3;
        let mut end = starts.get(index + 1).copied().unwrap_or(stream.len());
        while end > begin && stream[end - 1] == 0 {
            end -= 1;
        }
        if end > begin {
            units.push(&stream[begin..end]);
        }
    }
    units
}

/// A NAL unit's type.
pub fn nal_type(unit: &[u8]) -> u8 {
    unit.first().map_or(0, |header| header & 0x1f)
}

/// What a sequence parameter set says that a container repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceInfo {
    pub profile: u8,
    pub compatibility: u8,
    pub level: u8,
    pub chroma_format: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    /// The pictures' size in pixels, after cropping.
    pub width: u32,
    pub height: u32,
}

/// The profiles whose sequence parameter sets carry the chroma format and
/// bit depths (7.3.2.1.1).
const HIGH_PROFILES: [u8; 12] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134];

/// Reads a sequence parameter set, its NAL header first; none where it
/// is cut short or no SPS.
pub fn sequence_info(sps: &[u8]) -> Option<SequenceInfo> {
    if nal_type(sps) != SPS || sps.len() < 4 {
        return None;
    }
    let rbsp = unescape(&sps[1..]);
    let mut bits = Bits::new(&rbsp);
    let profile = bits.byte()?;
    let compatibility = bits.byte()?;
    let level = bits.byte()?;
    bits.ue()?; // seq_parameter_set_id
    let (mut chroma_format, mut separate_planes) = (1, false);
    let (mut bit_depth_luma, mut bit_depth_chroma) = (8, 8);
    if HIGH_PROFILES.contains(&profile) || profile == 135 {
        chroma_format = bits.ue()?;
        if chroma_format == 3 {
            separate_planes = bits.bit()?;
        }
        bit_depth_luma = bits.ue()? + 8;
        bit_depth_chroma = bits.ue()? + 8;
        bits.bit()?; // qpprime_y_zero_transform_bypass_flag
        if bits.bit()? {
            // seq_scaling_matrix_present_flag: each list, where present.
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if bits.bit()? {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            bits.bit()?; // delta_pic_order_always_zero_flag
            bits.se()?; // offset_for_non_ref_pic
            bits.se()?; // offset_for_top_to_bottom_field
            for _ in 0..bits.ue()? {
                bits.se()?; // offset_for_ref_frame
            }
        }
        _ => {}
    }
    bits.ue()?; // max_num_ref_frames
    bits.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = bits.ue()? + 1;
    let height_map_units = bits.ue()? + 1;
    let frames_only = bits.bit()?;
    if !frames_only {
        bits.bit()?; // mb_adaptive_frame_field_flag
    }
    bits.bit()?; // direct_8x8_inference_flag
    let (mut left, mut right, mut top, mut bottom) = (0, 0, 0, 0);
    if bits.bit()? {
        left = bits.ue()?;
        right = bits.ue()?;
        top = bits.ue()?;
        bottom = bits.ue()?;
    }
    // The cropping's units (7-19 to 7-22).
    let field = if frames_only { 1 } else { 2 };
    let (unit_x, unit_y) = if chroma_format == 0 || separate_planes {
        (1, field)
    } else {
        let sub_width = if chroma_format == 3 { 1 } else { 2 };
        let sub_height = if chroma_format == 1 { 2 } else { 1 };
        (sub_width, sub_height * field)
    };
    let width = (width_mbs * 16).checked_sub(unit_x * (left + right))?;
    let height = (field * height_map_units * 16).checked_sub(unit_y * (top + bottom))?;
    Some(SequenceInfo {
        profile,
        compatibility,
        level,
        chroma_format,
        bit_depth_luma,
        bit_depth_chroma,
        width,
        height,
    })
}

fn skip_scaling_list(bits: &mut Bits<'_>, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            let delta = bits.se()?;
            next = (last + delta + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// A NAL unit's payload without its emulation prevention: each 00 00 03
/// read as 00 00.
fn unescape(escaped: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(escaped.len());
    let mut zeros = 0;
    for &octet in escaped {
        if zeros >= 2 && octet == 3 {
            zeros = 0;
            continue;
        }
        zeros = if octet == 0 { zeros + 1 } else { 0 };
        raw.push(octet);
    }
    raw
}

/// Reads bits, most significant first, and Exp-Golomb codes.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn bit(&mut self) -> Option<bool> {
        let octet = *self.data.get(self.at / 8)?;
        let bit = octet >> (7 - self.at % 8) & 1 == 1;
        self.at += 1;
        Some(bit)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = value << 1 | u32::from(self.bit()?);
        }
        Some(value)
    }

    fn byte(&mut self) -> Option<u8> {
        self.bits(8).map(|value| value as u8)
    }

    /// An unsigned Exp-Golomb code.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    /// A signed Exp-Golomb code.
    fn se(&mut self) -> Option<i64> {
        let code = i64::from(self.ue()?);
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes bits, most significant first, and Exp-Golomb codes.
    #[derive(Default)]
    pub(crate) struct BitWriter {
        data: Vec<u8>,
        bits: usize,
    }

    impl BitWriter {
        pub(crate) fn bit(&mut self, bit: bool) {
            if self.bits.is_multiple_of(8) {
                self.data.push(0);
            }
            if bit {
                let last = self.data.len() - 1;
                self.data[last] |= 0x80 >> (self.bits % 8);
            }
            self.bits += 1;
        }

        pub(crate) fn bits(&mut self, value: u32, count: u32) {
            for at in (0..count).rev() {
                self.bit(value >> at & 1 == 1);
            }
        }

        pub(crate) fn ue(&mut self, value: u32) {
            let code = value + 1;
            let length = 32 - code.leading_zeros();
            self.bits(0, length - 1);
            self.bits(code, length);
        }

        /// The bits so far, after the stop bit and zeros to the octet.
        pub(crate) fn rbsp(mut self) -> Vec<u8> {
            self.bit(true);
            self.data
        }
    }

    /// A baseline SPS of `width` by `height`, multiples of 16, as
    /// `video_send` makes one.
    pub(crate) fn baseline_sps(width: u32, height: u32) -> Vec<u8> {
        let mut writer = BitWriter::default();
        writer.bits(66, 8);
        writer.bits(0xc0, 8);
        writer.bits(30, 8);
        writer.ue(0); // seq_parameter_set_id
        writer.ue(0); // log2_max_frame_num_minus4
        writer.ue(0); // pic_order_cnt_type
        writer.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        writer.ue(1); // max_num_ref_frames
        writer.bit(false);
        writer.ue(width / 16 - 1);
        writer.ue(height / 16 - 1);
        writer.bit(true); // frame_mbs_only_flag
        writer.bit(true); // direct_8x8_inference_flag
        writer.bit(false); // frame_cropping_flag
        writer.bit(false); // vui_parameters_present_flag
        let mut sps = vec![0x67];
        sps.extend(writer.rbsp());
        sps
    }

    #[test]
    fn an_access_unit_splits_into_its_nal_units() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        assert_eq!(
            nal_units(&stream),
            [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 5]]
        );
        assert!(nal_units(&[1, 2, 3]).is_empty());
        assert_eq!(nal_type(&[0x65]), 5);
    }

    #[test]
    fn a_baseline_sps_says_its_size() {
        let info = sequence_info(&baseline_sps(320, 240)).unwrap();
        assert_eq!((info.width, info.height), (320, 240));
        assert_eq!(
            (info.profile, info.compatibility, info.level),
            (66, 0xc0, 30)
        );
        assert_eq!(info.chroma_format, 1);
        assert!(sequence_info(&[0x67, 66]).is_none(), "cut short");
        assert!(sequence_info(&[0x68, 1, 2, 3, 4]).is_none(), "a PPS");
    }

    #[test]
    fn a_high_profile_sps_crops_1088_to_1080() {
        // High profile, 4:2:0, 120 by 68 macroblocks, cropped by 4 at the
        // bottom (8 lines), as a 1080p camera sends.
        let mut writer = BitWriter::default();
        writer.bits(100, 8);
        writer.bits(0, 8);
        writer.bits(40, 8);
        writer.ue(0);
        writer.ue(1); // chroma_format_idc
        writer.ue(0); // bit_depth_luma_minus8
        writer.ue(0); // bit_depth_chroma_minus8
        writer.bit(false);
        writer.bit(false); // no scaling matrix
        writer.ue(0);
        writer.ue(2); // pic_order_cnt_type 2
        writer.ue(1);
        writer.bit(false);
        writer.ue(119);
        writer.ue(67);
        writer.bit(true);
        writer.bit(true);
        writer.bit(true); // cropping
        writer.ue(0);
        writer.ue(0);
        writer.ue(0);
        writer.ue(4);
        writer.bit(false);
        let mut sps = vec![0x67];
        sps.extend(writer.rbsp());
        let info = sequence_info(&sps).unwrap();
        assert_eq!((info.width, info.height, info.profile), (1920, 1080, 100));
        assert_eq!((info.bit_depth_luma, info.bit_depth_chroma), (8, 8));
    }

    #[test]
    fn emulation_prevention_is_taken_out() {
        assert_eq!(unescape(&[0, 0, 3, 1, 0, 0, 3]), [0, 0, 1, 0, 0]);
        assert_eq!(unescape(&[0, 3, 0, 0, 3, 3]), [0, 3, 0, 0, 3]);
    }
}
