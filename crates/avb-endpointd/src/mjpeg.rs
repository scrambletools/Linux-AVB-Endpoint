//! Baseline JPEG in 4:2:0, as RFC 2435's type 1 carries it, for a camera whose pictures can't go out as they come.

use avb_stream::cvf::jpeg;

/// JPEG's suggested quantizers (T.81 K.1), luminance then chrominance, in zigzag order.
const QUANTIZERS: [[u8; 64]; 2] = [
    [
        16, 11, 12, 14, 12, 10, 16, 14, 13, 14, 18, 17, 16, 19, 24, 40, 26, 24, 22, 22, 24, 49, 35,
        37, 29, 40, 58, 51, 61, 60, 57, 51, 56, 55, 64, 72, 92, 78, 64, 68, 87, 69, 55, 56, 80,
        109, 81, 87, 95, 98, 103, 104, 103, 62, 77, 113, 121, 112, 100, 120, 92, 101, 103, 99,
    ],
    [
        17, 18, 18, 24, 21, 24, 47, 26, 26, 47, 99, 66, 56, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    ],
];

/// Where each coefficient in zigzag order sits in a block.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// JPEG's suggested Huffman tables (T.81 K.3): codes of each length from 1 to 16, then values.
const DC_COUNTS: [[u8; 16]; 2] = [
    [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
    [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
];
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_COUNTS: [[u8; 16]; 2] = [
    [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d],
    [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77],
];
const AC_VALUES: [[u8; 162]; 2] = [
    [
        0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
        0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52,
        0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25,
        0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
        0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64,
        0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
        0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
        0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3,
        0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8,
        0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    ],
    [
        0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
        0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33,
        0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18,
        0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44,
        0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63,
        0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
        0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
        0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4,
        0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
        0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7,
        0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    ],
];

const SOI: u8 = 0xd8;
const EOI: u8 = 0xd9;
const SOF0: u8 = 0xc0;
const DHT: u8 = 0xc4;
const DQT: u8 = 0xdb;
const SOS: u8 = 0xda;

/// A picture in 4:2:0: luminance, and each chrominance at half its width and height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planes {
    pub width: usize,
    pub height: usize,
    pub luma: Vec<u8>,
    pub blue: Vec<u8>,
    pub red: Vec<u8>,
}

impl Planes {
    /// A black picture of `width` by `height`, each even.
    pub fn black(width: usize, height: usize) -> Self {
        let chroma = (width / 2) * (height / 2);
        Planes {
            width,
            height,
            luma: vec![0; width * height],
            blue: vec![128; chroma],
            red: vec![128; chroma],
        }
    }

    /// The picture scaled to fit `width` by `height`, centred, black where its shape leaves room.
    pub fn fit(&self, width: usize, height: usize) -> Planes {
        if (self.width, self.height) == (width, height) {
            return self.clone();
        }
        let mut out = Planes::black(width, height);
        if self.width < 2 || self.height < 2 {
            return out;
        }
        let (inner_width, inner_height) = if self.width * height > width * self.height {
            (width, (self.height * width / self.width) & !1)
        } else {
            ((self.width * height / self.height) & !1, height)
        };
        let (left, top) = (
            ((width - inner_width) / 2) & !1,
            ((height - inner_height) / 2) & !1,
        );
        let into = Area {
            stride: width,
            left,
            top,
            width: inner_width,
            height: inner_height,
        };
        scale(&self.luma, self.width, self.height, &mut out.luma, &into);
        let half = Area {
            stride: width / 2,
            left: left / 2,
            top: top / 2,
            width: inner_width / 2,
            height: inner_height / 2,
        };
        let (from_width, from_height) = (self.width / 2, self.height / 2);
        scale(&self.blue, from_width, from_height, &mut out.blue, &half);
        scale(&self.red, from_width, from_height, &mut out.red, &half);
        out
    }
}

/// A YUYV picture's planes, `stride` octets a line, its video range stretched to JPEG's full range.
pub fn from_yuyv(yuyv: &[u8], width: usize, height: usize, stride: usize) -> Option<Planes> {
    let (width, height) = (width & !1, height & !1);
    let needed = stride.checked_mul(height.checked_sub(1)?)? + width * 2;
    if width == 0 || stride < width * 2 || yuyv.len() < needed {
        return None;
    }
    let luma: [u8; 256] =
        std::array::from_fn(|value| ((value as i32 - 16) * 255 / 219).clamp(0, 255) as u8);
    let chroma = |sum: i32| (((sum - 256) * 255).div_euclid(448) + 128).clamp(0, 255) as u8;
    let mut planes = Planes::black(width, height);
    for row in 0..height {
        let line = &yuyv[row * stride..][..width * 2];
        let out = &mut planes.luma[row * width..][..width];
        for (pixel, [sample, _]) in out.iter_mut().zip(line.as_chunks::<2>().0) {
            *pixel = luma[usize::from(*sample)];
        }
    }
    let half = width / 2;
    for row in 0..height / 2 {
        let upper = &yuyv[2 * row * stride..][..width * 2];
        let lower = &yuyv[(2 * row + 1) * stride..][..width * 2];
        for column in 0..half {
            let at = column * 4;
            let sum = |offset: usize| i32::from(upper[at + offset]) + i32::from(lower[at + offset]);
            planes.blue[row * half + column] = chroma(sum(1));
            planes.red[row * half + column] = chroma(sum(3));
        }
    }
    Some(planes)
}

/// Planes of an interleaved YCbCr picture, as a JPEG decodes.
pub fn from_ycbcr(pixels: &[u8], width: usize, height: usize) -> Option<Planes> {
    let (even_width, even_height) = (width & !1, height & !1);
    if even_width == 0 || even_height == 0 || pixels.len() < width * height * 3 {
        return None;
    }
    let mut planes = Planes::black(even_width, even_height);
    for row in 0..even_height {
        let line = &pixels[row * width * 3..][..even_width * 3];
        let out = &mut planes.luma[row * even_width..][..even_width];
        for (pixel, [sample, _, _]) in out.iter_mut().zip(line.as_chunks::<3>().0) {
            *pixel = *sample;
        }
    }
    let half = even_width / 2;
    for row in 0..even_height / 2 {
        for column in 0..half {
            let sum = |channel: usize| {
                let at = |line: usize, across: usize| {
                    u32::from(pixels[(line * width + across) * 3 + channel])
                };
                let (top, left) = (row * 2, column * 2);
                at(top, left) + at(top, left + 1) + at(top + 1, left) + at(top + 1, left + 1)
            };
            planes.blue[row * half + column] = ((sum(1) + 2) / 4) as u8;
            planes.red[row * half + column] = ((sum(2) + 2) / 4) as u8;
        }
    }
    Some(planes)
}

/// Planes of a camera's JPEG, decoded.
pub fn decode(picture: &[u8]) -> Option<Planes> {
    use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::YCbCr);
    let mut decoder =
        zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(picture), options);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    if decoder.output_colorspace()? != ColorSpace::YCbCr {
        return None;
    }
    from_ycbcr(&pixels, usize::from(info.width), usize::from(info.height))
}

/// Where a plane is scaled into: its line length, and the place and size it takes.
struct Area {
    stride: usize,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

/// Scales a plane of `width` by `height` into `area` of `to`, each sample weighed from its four nearest.
fn scale(from: &[u8], width: usize, height: usize, to: &mut [u8], area: &Area) {
    if area.width == 0 || area.height == 0 || width == 0 || height == 0 {
        return;
    }
    let position = |at: usize, from: usize, to: usize| -> (usize, usize, u64) {
        let fixed =
            ((at as u64 * 2 + 1) * ((from as u64) << 16) / (to as u64 * 2)).saturating_sub(1 << 15);
        let first = ((fixed >> 16) as usize).min(from - 1);
        (first, (first + 1).min(from - 1), fixed & 0xffff)
    };
    let columns: Vec<(usize, usize, u64)> = (0..area.width)
        .map(|column| position(column, width, area.width))
        .collect();
    for row in 0..area.height {
        let (upper, lower, down) = position(row, height, area.height);
        let upper = &from[upper * width..][..width];
        let lower = &from[lower * width..][..width];
        let out = &mut to[(area.top + row) * area.stride + area.left..][..area.width];
        for (pixel, &(left, right, across)) in out.iter_mut().zip(&columns) {
            let mix = |line: &[u8]| {
                u64::from(line[left]) * (65536 - across) + u64::from(line[right]) * across
            };
            let value = (mix(upper) * (65536 - down) + mix(lower) * down + (1 << 31)) >> 32;
            *pixel = value.min(255) as u8;
        }
    }
}

/// A Huffman table's code and its length for each value.
struct Huffman {
    codes: [u16; 256],
    lengths: [u8; 256],
}

impl Huffman {
    fn new(counts: &[u8; 16], values: &[u8]) -> Self {
        let mut table = Huffman {
            codes: [0; 256],
            lengths: [0; 256],
        };
        let mut code = 0u16;
        let mut values = values.iter();
        for (length, &count) in (1u8..).zip(counts) {
            for _ in 0..count {
                if let Some(&value) = values.next() {
                    table.codes[usize::from(value)] = code;
                    table.lengths[usize::from(value)] = length;
                }
                code += 1;
            }
            code <<= 1;
        }
        table
    }
}

/// An entropy-coded scan as it is written, its octets of 0xff each followed by a zero.
struct Bits<'a> {
    out: &'a mut Vec<u8>,
    held: u32,
    count: u32,
}

impl Bits<'_> {
    fn put(&mut self, code: u32, length: u8) {
        let length = u32::from(length);
        self.held = (self.held << length) | (code & ((1 << length) - 1));
        self.count += length;
        while self.count >= 8 {
            let octet = (self.held >> (self.count - 8)) as u8;
            self.out.push(octet);
            if octet == 0xff {
                self.out.push(0);
            }
            self.count -= 8;
        }
        self.held &= (1 << self.count) - 1;
    }

    fn finish(&mut self) {
        if self.count > 0 {
            let room = 8 - self.count;
            self.put((1 << room) - 1, room as u8);
        }
    }
}

/// The JPEG category of a coefficient, and the bits that say it within that category.
fn category(value: i32) -> (u8, u32) {
    let size = 32 - value.unsigned_abs().leading_zeros();
    let bits = if value < 0 { value - 1 } else { value };
    (size as u8, bits as u32)
}

/// Codes [`Planes`] as baseline JPEGs that RFC 2435's type 1 carries.
pub struct Encoder {
    quality: u8,
    tables: [u8; 128],
    divisors: [[f32; 64]; 2],
    cosines: [[f32; 8]; 8],
    dc: [Huffman; 2],
    ac: [Huffman; 2],
}

impl Encoder {
    /// An encoder at `quality`, 1 to 99, as RFC 2435 scales its tables.
    pub fn new(quality: u8) -> Self {
        let cosines = std::array::from_fn(|frequency| {
            let weight = if frequency == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            std::array::from_fn(|at| {
                let angle = (2 * at + 1) as f32 * frequency as f32 * std::f32::consts::PI / 16.0;
                weight / 2.0 * angle.cos()
            })
        });
        let mut encoder = Encoder {
            quality: 0,
            tables: [0; 128],
            divisors: [[1.0; 64]; 2],
            cosines,
            dc: [0, 1].map(|id| Huffman::new(&DC_COUNTS[id], &DC_VALUES)),
            ac: [0, 1].map(|id| Huffman::new(&AC_COUNTS[id], &AC_VALUES[id])),
        };
        encoder.set_quality(quality);
        encoder
    }

    pub fn quality(&self) -> u8 {
        self.quality
    }

    pub fn set_quality(&mut self, quality: u8) {
        let quality = quality.clamp(1, 99);
        if quality == self.quality {
            return;
        }
        self.quality = quality;
        let factor = u32::from(quality);
        let scale = if factor < 50 {
            5000 / factor
        } else {
            200 - factor * 2
        };
        for (table, quantizers) in QUANTIZERS.iter().enumerate() {
            for (zigzag, &value) in quantizers.iter().enumerate() {
                let scaled = ((u32::from(value) * scale + 50) / 100).clamp(1, 255) as u8;
                self.tables[table * 64 + zigzag] = scaled;
                self.divisors[table][ZIGZAG[zigzag]] = f32::from(scaled);
            }
        }
    }

    /// Codes `planes`, each side even, into `out`.
    pub fn encode(&self, planes: &Planes, out: &mut Vec<u8>) {
        out.clear();
        self.headers(planes, out);
        let mut bits = Bits {
            out,
            held: 0,
            count: 0,
        };
        let mut previous = [0i32; 3];
        let (half_width, half_height) = (planes.width / 2, planes.height / 2);
        for top in (0..planes.height).step_by(16) {
            for left in (0..planes.width).step_by(16) {
                for (down, across) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                    let mut block = gather(
                        &planes.luma,
                        (planes.width, planes.height),
                        (left + across, top + down),
                    );
                    self.code_block(&mut bits, &mut block, 0, &mut previous[0]);
                }
                for (plane, slot) in [(&planes.blue, 1), (&planes.red, 2)] {
                    let mut block = gather(plane, (half_width, half_height), (left / 2, top / 2));
                    self.code_block(&mut bits, &mut block, 1, &mut previous[slot]);
                }
            }
        }
        bits.finish();
        out.extend_from_slice(&[0xff, EOI]);
    }

    fn headers(&self, planes: &Planes, out: &mut Vec<u8>) {
        out.extend_from_slice(&[0xff, SOI]);
        let mut tables = Vec::with_capacity(130);
        for (id, table) in self.tables.as_chunks::<64>().0.iter().enumerate() {
            tables.push(id as u8);
            tables.extend_from_slice(table);
        }
        segment(out, DQT, &tables);
        let [height_high, height_low] = (planes.height as u16).to_be_bytes();
        let [width_high, width_low] = (planes.width as u16).to_be_bytes();
        segment(
            out,
            SOF0,
            &[
                8,
                height_high,
                height_low,
                width_high,
                width_low,
                3,
                1,
                0x22,
                0,
                2,
                0x11,
                1,
                3,
                0x11,
                1,
            ],
        );
        let mut huffman = Vec::new();
        for id in 0..2 {
            huffman.push(id as u8);
            huffman.extend_from_slice(&DC_COUNTS[id]);
            huffman.extend_from_slice(&DC_VALUES);
            huffman.push(0x10 | id as u8);
            huffman.extend_from_slice(&AC_COUNTS[id]);
            huffman.extend_from_slice(&AC_VALUES[id]);
        }
        segment(out, DHT, &huffman);
        segment(out, SOS, &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);
    }

    fn code_block(
        &self,
        bits: &mut Bits<'_>,
        block: &mut [f32; 64],
        table: usize,
        previous: &mut i32,
    ) {
        self.transform(block);
        let divisors = &self.divisors[table];
        let quantized: [i32; 64] =
            std::array::from_fn(|at| (block[ZIGZAG[at]] / divisors[ZIGZAG[at]]).round() as i32);
        let (dc, ac) = (&self.dc[table], &self.ac[table]);
        let (size, value) = category(quantized[0] - *previous);
        *previous = quantized[0];
        bits.put(
            u32::from(dc.codes[usize::from(size)]),
            dc.lengths[usize::from(size)],
        );
        bits.put(value, size);
        let mut run = 0u8;
        for &coefficient in &quantized[1..] {
            if coefficient == 0 {
                run += 1;
                continue;
            }
            while run >= 16 {
                bits.put(u32::from(ac.codes[0xf0]), ac.lengths[0xf0]);
                run -= 16;
            }
            let (size, value) = category(coefficient);
            let symbol = usize::from(run << 4 | size);
            bits.put(u32::from(ac.codes[symbol]), ac.lengths[symbol]);
            bits.put(value, size);
            run = 0;
        }
        if run > 0 {
            bits.put(u32::from(ac.codes[0]), ac.lengths[0]);
        }
    }

    /// The two-dimensional DCT of a block in place, rows then columns.
    fn transform(&self, block: &mut [f32; 64]) {
        let mut rows = [0f32; 64];
        for row in 0..8 {
            let line = &block[row * 8..row * 8 + 8];
            for (frequency, cosines) in self.cosines.iter().enumerate() {
                rows[row * 8 + frequency] = line
                    .iter()
                    .zip(cosines)
                    .map(|(sample, cosine)| sample * cosine)
                    .sum();
            }
        }
        for (frequency, cosines) in self.cosines.iter().enumerate() {
            for column in 0..8 {
                block[frequency * 8 + column] = (0..8)
                    .map(|row| cosines[row] * rows[row * 8 + column])
                    .sum();
            }
        }
    }
}

/// A block of a plane at `(left, top)`, less 128, its edges repeated past the plane's.
fn gather(plane: &[u8], (width, height): (usize, usize), (left, top): (usize, usize)) -> [f32; 64] {
    std::array::from_fn(|at| {
        let row = (top + at / 8).min(height - 1);
        let column = (left + at % 8).min(width - 1);
        f32::from(plane[row * width + column]) - 128.0
    })
}

fn segment(out: &mut Vec<u8>, code: u8, body: &[u8]) {
    out.extend_from_slice(&[0xff, code]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// A JPEG's segments before its scan, each its marker's code and body.
fn segments(picture: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    if picture.get(..2)? != [0xff, SOI] {
        return None;
    }
    let mut found = Vec::new();
    let mut at = 2;
    loop {
        if *picture.get(at)? != 0xff {
            return None;
        }
        let code = *picture.get(at + 1)?;
        let length = usize::from(u16::from_be_bytes([
            *picture.get(at + 2)?,
            *picture.get(at + 3)?,
        ]));
        let body = picture.get(at + 4..(at + 2 + length).max(at + 4))?;
        found.push((code, body));
        if code == SOS {
            return Some(found);
        }
        at += 2 + length;
    }
}

/// Whether a Huffman table segment's tables are JPEG's suggested ones.
fn suggested_tables(mut body: &[u8]) -> bool {
    while let Some((&id, rest)) = body.split_first() {
        let (class, table) = (id >> 4, usize::from(id & 0x0f));
        let Some(counts) = rest.get(..16) else {
            return false;
        };
        let total: usize = counts.iter().map(|&count| usize::from(count)).sum();
        let Some(values) = rest.get(16..16 + total) else {
            return false;
        };
        let same = match (class, table) {
            (0, 0 | 1) => counts == DC_COUNTS[table] && values == DC_VALUES,
            (1, 0 | 1) => counts == AC_COUNTS[table] && values == AC_VALUES[table],
            _ => false,
        };
        if !same {
            return false;
        }
        body = &rest[16 + total..];
    }
    true
}

/// Whether a camera's JPEG goes out as it is, as RFC 2435's type 1 of `width` by `height`.
pub fn passes(picture: &[u8], width: u32, height: u32) -> bool {
    let Some(parts) = jpeg::parts(picture) else {
        return false;
    };
    if parts.kind != 1 || (u32::from(parts.width), u32::from(parts.height)) != (width, height) {
        return false;
    }
    let Some(segments) = segments(picture) else {
        return false;
    };
    let frame_right = segments.iter().any(|&(code, body)| {
        code == SOF0
            && body.get(8) == Some(&0)
            && body.get(11) == Some(&1)
            && body.get(14) == Some(&1)
    });
    let other_frames = segments
        .iter()
        .any(|&(code, _)| (0xc1..=0xcf).contains(&code) && ![DHT, 0xc8, 0xcc].contains(&code));
    let tables_right = segments
        .iter()
        .filter(|&&(code, _)| code == DHT)
        .all(|&(_, body)| suggested_tables(body));
    frame_right && !other_frames && tables_right
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with gradients and edges in each plane.
    fn sample(width: usize, height: usize) -> Planes {
        let mut planes = Planes::black(width, height);
        for row in 0..height {
            for column in 0..width {
                let edge = if (row / 8 + column / 12) % 2 == 0 {
                    40
                } else {
                    0
                };
                planes.luma[row * width + column] = ((row * 3 + column) % 200 + edge) as u8;
            }
        }
        for row in 0..height / 2 {
            for column in 0..width / 2 {
                planes.blue[row * (width / 2) + column] = (64 + column * 2 % 128) as u8;
                planes.red[row * (width / 2) + column] = (64 + row * 3 % 128) as u8;
            }
        }
        planes
    }

    fn mean_error(left: &[u8], right: &[u8]) -> f64 {
        let total: u64 = left
            .iter()
            .zip(right)
            .map(|(&one, &other)| u64::from(one.abs_diff(other)))
            .sum();
        total as f64 / left.len() as f64
    }

    /// What it codes RFC 2435 carries as type 1, and decodes close to what went in.
    #[test]
    fn a_picture_codes_as_type_1_and_decodes_back() {
        let planes = sample(80, 48);
        let mut out = Vec::new();
        Encoder::new(90).encode(&planes, &mut out);
        let parts = jpeg::parts(&out).expect("RFC 2435 reads it");
        assert_eq!((parts.kind, parts.width, parts.height), (1, 80, 48));
        assert!(passes(&out, 80, 48));
        assert!(!passes(&out, 1280, 720), "another size");
        let back = decode(&out).expect("decodes");
        assert_eq!((back.width, back.height), (80, 48));
        assert!(mean_error(&back.luma, &planes.luma) < 3.0, "luma");
        assert!(mean_error(&back.blue, &planes.blue) < 3.0, "blue");
        assert!(mean_error(&back.red, &planes.red) < 3.0, "red");
        let mut small = Vec::new();
        Encoder::new(30).encode(&planes, &mut small);
        assert!(small.len() < out.len(), "lower quality, fewer octets");
        assert!(jpeg::packetize(&out, 1400).is_some_and(|payloads| !payloads.is_empty()));
    }

    /// A side that isn't a multiple of 16 repeats its edge.
    #[test]
    fn an_odd_size_codes() {
        let planes = sample(36, 22);
        let mut out = Vec::new();
        Encoder::new(85).encode(&planes, &mut out);
        let back = decode(&out).expect("decodes");
        assert_eq!((back.width, back.height), (36, 22));
        assert!(mean_error(&back.luma, &planes.luma) < 4.0);
    }

    /// 4:2:2, other tables or another frame don't go out as they are.
    #[test]
    fn only_type_1_with_the_suggested_tables_passes() {
        let mut out = Vec::new();
        Encoder::new(80).encode(&sample(32, 16), &mut out);
        let sof = out
            .windows(2)
            .position(|pair| pair == [0xff, SOF0])
            .expect("SOF0");
        let mut four_two_two = out.clone();
        four_two_two[sof + 11] = 0x21;
        assert!(!passes(&four_two_two, 32, 16));
        let dht = out
            .windows(2)
            .position(|pair| pair == [0xff, DHT])
            .expect("DHT");
        let mut other_tables = out.clone();
        other_tables[dht + 5 + 16] = 7;
        assert!(!passes(&other_tables, 32, 16));
        let mut shared_table = out.clone();
        shared_table[sof + 15] = 0;
        assert!(!passes(&shared_table, 32, 16));
    }

    /// YUYV's video range stretches to the full range, chrominance averaged down two lines.
    #[test]
    fn yuyv_stretches_to_full_range() {
        let line = [16, 128, 235, 128, 126, 16, 126, 240];
        let mut yuyv = line.to_vec();
        yuyv.extend_from_slice(&[0; 4]);
        yuyv.extend_from_slice(&line);
        yuyv.extend_from_slice(&[0; 4]);
        let planes = from_yuyv(&yuyv, 4, 2, 12).expect("reads");
        assert_eq!(planes.luma, [0, 255, 128, 128, 0, 255, 128, 128]);
        assert_eq!(planes.blue, [128, 0]);
        assert_eq!(planes.red, [128, 255]);
        assert_eq!(from_yuyv(&yuyv, 4, 2, 4), None, "a stride too short");
    }

    /// A 4:3 picture fits 16:9 between bars, and the same size passes as it is.
    #[test]
    fn a_picture_fits_with_bars() {
        let mut planes = Planes::black(64, 48);
        planes.luma.fill(200);
        planes.blue.fill(90);
        let fitted = planes.fit(128, 72);
        assert_eq!((fitted.width, fitted.height), (128, 72));
        let at = |column: usize, row: usize| fitted.luma[row * 128 + column];
        assert_eq!(
            (at(0, 36), at(15, 36), at(16, 36), at(111, 36), at(112, 36)),
            (0, 0, 200, 200, 0)
        );
        assert_eq!(
            (fitted.blue[36 * 64 / 2], fitted.blue[18 * 64 + 32]),
            (128, 90)
        );
        assert_eq!(planes.fit(64, 48), planes);
    }
}
