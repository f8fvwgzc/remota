//! QR codes for short texts such as the address of this host: versions 1 to 10, with the strongest
//! error correction that fits.

use std::cmp::Ordering;

const MAX_VERSION: usize = 10;

/// Indexed by error correction level (L, M, Q, H) and version - 1.
const ECC_PER_BLOCK: [[usize; MAX_VERSION]; 4] = [
    [7, 10, 15, 20, 26, 18, 20, 24, 30, 18],
    [10, 16, 26, 18, 24, 16, 18, 22, 22, 26],
    [13, 22, 18, 26, 18, 24, 18, 22, 20, 24],
    [17, 28, 22, 16, 22, 28, 26, 26, 24, 28],
];
const BLOCKS: [[usize; MAX_VERSION]; 4] = [
    [1, 1, 1, 1, 1, 2, 2, 2, 2, 4],
    [1, 1, 1, 2, 2, 4, 4, 4, 5, 5],
    [1, 1, 2, 2, 4, 4, 6, 6, 8, 8],
    [1, 1, 2, 4, 4, 4, 5, 6, 8, 8],
];
const LEVEL_FORMAT_BITS: [u32; 4] = [1, 0, 3, 2];

const ALPHANUMERIC: &[u8; 45] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

/// A square of dark and light modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    size: usize,
    dark: Vec<bool>,
}

impl QrCode {
    /// `None` if the data does not fit: at most 271 bytes, or 395 characters that are all digits,
    /// capital letters or one of ` $%*+-./:`.
    pub fn encode(data: &[u8]) -> Option<Self> {
        // Bounds the arithmetic below.
        if data.len() > 395 {
            return None;
        }
        let segment = Segment::new(data);
        let version = (1..=MAX_VERSION).find(|v| segment.byte_len(*v) <= data_capacity(0, *v))?;
        let level = (1..4)
            .rfind(|l| segment.byte_len(version) <= data_capacity(*l, version))
            .unwrap_or(0);
        let bytes = segment.into_padded_bytes(version, data_capacity(level, version));
        Some(Canvas::draw(
            version,
            level,
            &interleave_with_ecc(&bytes, level, version),
        ))
    }

    /// Modules per side, 21 to 57.
    pub fn size(&self) -> usize {
        self.size
    }

    /// False outside the code.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.dark[y * self.size + x]
    }

    /// Draws two rows per line in fixed black and white, so it scans whatever the terminal's theme
    /// is, with the quiet zone scanners need.
    pub fn to_terminal(&self) -> String {
        const QUIET: usize = 4;
        let side = self.size + 2 * QUIET;
        // Coordinates left of or above the code wrap to huge values, which are light.
        let dark = |x: usize, y: usize| self.is_dark(x.wrapping_sub(QUIET), y.wrapping_sub(QUIET));
        let mut text = String::new();
        for y in (0..side).step_by(2) {
            text.push_str("\x1b[38;5;16;48;5;231m");
            text.extend((0..side).map(|x| match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            }));
            text.push_str("\x1b[0m\n");
        }
        text
    }
}

// ---------------------------------------------------------------------------------------------
// Data

fn alphanumeric_value(byte: u8) -> Option<u32> {
    ALPHANUMERIC
        .iter()
        .position(|c| *c == byte)
        .map(|at| at as u32)
}

enum Segment<'a> {
    Alphanumeric(Vec<u32>),
    Bytes(&'a [u8]),
}

impl<'a> Segment<'a> {
    fn new(data: &'a [u8]) -> Self {
        match data
            .iter()
            .map(|b| alphanumeric_value(*b))
            .collect::<Option<Vec<_>>>()
        {
            Some(values) if !values.is_empty() => Self::Alphanumeric(values),
            _ => Self::Bytes(data),
        }
    }

    fn length_bits(&self, version: usize) -> usize {
        match (self, version <= 9) {
            (Self::Alphanumeric(_), true) => 9,
            (Self::Alphanumeric(_), false) => 11,
            (Self::Bytes(_), true) => 8,
            (Self::Bytes(_), false) => 16,
        }
    }

    fn byte_len(&self, version: usize) -> usize {
        let data_bits = match self {
            Self::Alphanumeric(values) => values.len() / 2 * 11 + values.len() % 2 * 6,
            Self::Bytes(bytes) => bytes.len() * 8,
        };
        (4 + self.length_bits(version) + data_bits).div_ceil(8)
    }

    fn into_padded_bytes(self, version: usize, capacity: usize) -> Vec<u8> {
        let length_bits = self.length_bits(version);
        let mut bits = Bits::default();
        match self {
            Self::Alphanumeric(values) => {
                bits.push(0b0010, 4);
                bits.push(values.len() as u32, length_bits);
                for pair in values.chunks(2) {
                    match pair {
                        [a, b] => bits.push(a * 45 + b, 11),
                        rest => rest.iter().for_each(|value| bits.push(*value, 6)),
                    }
                }
            }
            Self::Bytes(bytes) => {
                bits.push(0b0100, 4);
                bits.push(bytes.len() as u32, length_bits);
                bytes.iter().for_each(|byte| bits.push(u32::from(*byte), 8));
            }
        }
        // The end marker is four zero bits, or as many as still fit.
        bits.push(0, 4.min(capacity * 8 - bits.len));
        let padding = capacity - bits.bytes.len();
        bits.bytes.extend([0xEC, 0x11].iter().cycle().take(padding));
        bits.bytes
    }
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    fn push(&mut self, value: u32, count: usize) {
        for bit in (0..count).rev() {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if let Some(last) = self.bytes.last_mut() {
                *last |= ((value >> bit & 1) as u8) << (7 - self.len % 8);
            }
            self.len += 1;
        }
    }
}

/// Data and error correction bytes in one code.
fn total_bytes(version: usize) -> usize {
    let mut bits = (16 * version + 128) * version + 64;
    if version >= 2 {
        let alignments = version / 7 + 2;
        bits -= (25 * alignments - 10) * alignments - 55;
        if version >= 7 {
            bits -= 36;
        }
    }
    bits / 8
}

fn data_capacity(level: usize, version: usize) -> usize {
    total_bytes(version) - ECC_PER_BLOCK[level][version - 1] * BLOCKS[level][version - 1]
}

// ---------------------------------------------------------------------------------------------
// Reed-Solomon error correction over GF(2^8 / 0x11D)

fn multiply(x: u8, y: u8) -> u8 {
    (0..8).rev().fold(0, |z: u8, i| {
        (z << 1) ^ ((z >> 7) * 0x1D) ^ ((y >> i & 1) * x)
    })
}

fn divisor(degree: usize) -> Vec<u8> {
    let mut polynomial = vec![0; degree];
    polynomial[degree - 1] = 1;
    let mut root = 1;
    for _ in 0..degree {
        for j in 0..degree {
            let next = polynomial.get(j + 1).copied().unwrap_or(0);
            polynomial[j] = multiply(polynomial[j], root) ^ next;
        }
        root = multiply(root, 2);
    }
    polynomial
}

fn remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut remainder = vec![0; divisor.len()];
    for byte in data {
        let factor = byte ^ remainder[0];
        remainder.rotate_left(1);
        remainder[divisor.len() - 1] = 0;
        for (r, d) in remainder.iter_mut().zip(divisor) {
            *r ^= multiply(*d, factor);
        }
    }
    remainder
}

/// Splits the data into blocks, and interleaves their bytes followed by their correction bytes.
fn interleave_with_ecc(data: &[u8], level: usize, version: usize) -> Vec<u8> {
    let (blocks, ecc_len) = (
        BLOCKS[level][version - 1],
        ECC_PER_BLOCK[level][version - 1],
    );
    let short_len = data.len() / blocks;
    // The last blocks take one byte more when the data does not divide evenly.
    let (short, long) = data.split_at(short_len * (blocks - data.len() % blocks));
    let parts: Vec<&[u8]> = short
        .chunks(short_len)
        .chain(long.chunks(short_len + 1))
        .collect();
    let divisor = divisor(ecc_len);
    let corrections: Vec<_> = parts.iter().map(|part| remainder(part, &divisor)).collect();
    let data_bytes = (0..=short_len).flat_map(|i| parts.iter().filter_map(move |part| part.get(i)));
    let ecc_bytes = (0..ecc_len).flat_map(|i| corrections.iter().map(move |ecc| &ecc[i]));
    data_bytes.chain(ecc_bytes).copied().collect()
}

// ---------------------------------------------------------------------------------------------
// Drawing

struct Canvas {
    size: usize,
    dark: Vec<bool>,
    /// Finders, timing, alignment, format and version: not data, and never masked.
    fixed: Vec<bool>,
}

impl Canvas {
    fn draw(version: usize, level: usize, bytes: &[u8]) -> QrCode {
        let size = version * 4 + 17;
        let mut canvas = Self {
            size,
            dark: vec![false; size * size],
            fixed: vec![false; size * size],
        };
        canvas.draw_patterns(version);
        canvas.draw_format(level, 0);
        canvas.draw_data(bytes);

        let mut best = (i32::MAX, 0);
        for mask in 0..8 {
            canvas.toggle_mask(mask);
            canvas.draw_format(level, mask);
            let penalty = canvas.penalty();
            if penalty < best.0 {
                best = (penalty, mask);
            }
            canvas.toggle_mask(mask);
        }
        canvas.toggle_mask(best.1);
        canvas.draw_format(level, best.1);
        QrCode {
            size,
            dark: canvas.dark,
        }
    }

    fn is_dark(&self, x: usize, y: usize) -> bool {
        self.dark[y * self.size + x]
    }

    fn set_fixed(&mut self, x: usize, y: usize, dark: bool) {
        let at = y * self.size + x;
        self.dark[at] = dark;
        self.fixed[at] = true;
    }

    /// Rings around a centre, cut off at the edge.
    fn draw_rings(&mut self, cx: usize, cy: usize, radius: usize, light_rings: &[usize]) {
        for y in cy.saturating_sub(radius)..=(cy + radius).min(self.size - 1) {
            for x in cx.saturating_sub(radius)..=(cx + radius).min(self.size - 1) {
                let ring = cx.abs_diff(x).max(cy.abs_diff(y));
                self.set_fixed(x, y, !light_rings.contains(&ring));
            }
        }
    }

    fn draw_patterns(&mut self, version: usize) {
        let size = self.size;
        for i in 0..size {
            self.set_fixed(6, i, i % 2 == 0);
            self.set_fixed(i, 6, i % 2 == 0);
        }
        for (x, y) in [(3, 3), (size - 4, 3), (3, size - 4)] {
            self.draw_rings(x, y, 4, &[2, 4]);
        }
        let last = size - 7;
        let centres = match version {
            1 => vec![],
            2..=6 => vec![6, last],
            _ => vec![6, (size - 13) / 2 + 6, last],
        };
        for &x in &centres {
            for &y in &centres {
                if ![(6, 6), (6, last), (last, 6)].contains(&(x, y)) {
                    self.draw_rings(x, y, 2, &[1]);
                }
            }
        }
        if version >= 7 {
            let bits = append_checksum(version as u32, 12, 0x1F25);
            for i in 0..18 {
                let (a, b) = (size - 11 + i % 3, i / 3);
                self.set_fixed(a, b, bits >> i & 1 != 0);
                self.set_fixed(b, a, bits >> i & 1 != 0);
            }
        }
    }

    fn draw_format(&mut self, level: usize, mask: u32) {
        let bits = append_checksum(LEVEL_FORMAT_BITS[level] << 3 | mask, 10, 0x537) ^ 0x5412;
        let size = self.size;
        for i in 0..15 {
            let dark = bits >> i & 1 != 0;
            let (x, y) = match i {
                0..=5 => (8, i),
                6 | 7 => (8, i + 1),
                8 => (7, 8),
                _ => (14 - i, 8),
            };
            self.set_fixed(x, y, dark);
            let (x, y) = if i < 8 {
                (size - 1 - i, 8)
            } else {
                (8, size - 15 + i)
            };
            self.set_fixed(x, y, dark);
        }
        self.set_fixed(8, size - 8, true);
    }

    /// Two columns at a time from the right, alternately upwards and downwards.
    fn draw_data(&mut self, bytes: &[u8]) {
        let mut bits = bytes
            .iter()
            .flat_map(|byte| (0..8).rev().map(move |bit| byte >> bit & 1 != 0));
        for pair in 0..(self.size - 1) / 2 {
            let right = self.size - 1 - pair * 2;
            // Skip the vertical timing pattern.
            let right = if right <= 6 { right - 1 } else { right };
            for step in 0..self.size {
                let y = if pair % 2 == 0 {
                    self.size - 1 - step
                } else {
                    step
                };
                for x in [right, right - 1] {
                    let at = y * self.size + x;
                    if !self.fixed[at] {
                        self.dark[at] = bits.next().unwrap_or(false);
                    }
                }
            }
        }
    }

    fn toggle_mask(&mut self, mask: u32) {
        for (at, dark) in self.dark.iter_mut().enumerate() {
            let (x, y) = (at % self.size, at / self.size);
            let toggle = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (x / 3 + y / 2) % 2 == 0,
                5 => x * y % 2 + x * y % 3 == 0,
                6 => (x * y % 2 + x * y % 3) % 2 == 0,
                _ => ((x + y) % 2 + x * y % 3) % 2 == 0,
            };
            *dark ^= toggle && !self.fixed[at];
        }
    }

    /// How hard the code would be to scan, by the rules of ISO/IEC 18004.
    fn penalty(&self) -> i32 {
        let size = self.size;
        let mut score = 0;
        for a in 0..size {
            score += line_penalty(size, (0..size).map(|b| self.is_dark(b, a)));
            score += line_penalty(size, (0..size).map(|b| self.is_dark(a, b)));
        }
        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let dark = self.is_dark(x, y);
                let square = [(x + 1, y), (x, y + 1), (x + 1, y + 1)];
                if square.iter().all(|(x, y)| self.is_dark(*x, *y) == dark) {
                    score += 3;
                }
            }
        }
        let total = (size * size) as i32;
        let dark = self.dark.iter().filter(|dark| **dark).count() as i32;
        // One step for each started 5% away from an even balance, less one; exact balance is -1.
        let steps = ((dark * 20 - total * 10).abs() + total - 1) / total - 1;
        score + steps * 10
    }
}

/// Appends the remainder of dividing by `generator`, which has `count` + 1 bits.
fn append_checksum(value: u32, count: u32, generator: u32) -> u32 {
    let remainder = (0..count).fold(value, |rem, _| {
        (rem << 1) ^ ((rem >> (count - 1)) * generator)
    });
    value << count | remainder
}

/// Scores long runs of one colour, and patterns that look like a finder.
fn line_penalty(size: usize, modules: impl Iterator<Item = bool>) -> i32 {
    // Lengths of the last seven runs, newest first; the light border counts as part of the line.
    let mut runs = [0; 7];
    let push = |runs: &mut [usize; 7], len: usize| {
        let len = if runs[0] == 0 { len + size } else { len };
        runs.rotate_right(1);
        runs[0] = len;
    };
    let (mut score, mut colour, mut len) = (0, false, 0);
    for dark in modules {
        if dark == colour {
            len += 1;
            score += match len.cmp(&5) {
                Ordering::Less => 0,
                Ordering::Equal => 3,
                Ordering::Greater => 1,
            };
        } else {
            push(&mut runs, len);
            if !colour {
                score += finder_patterns(&runs) * 40;
            }
            (colour, len) = (dark, 1);
        }
    }
    if colour {
        push(&mut runs, len);
        len = 0;
    }
    push(&mut runs, len + size);
    score + finder_patterns(&runs) * 40
}

/// Counts dark-light-dark in the ratio 1:1:3:1:1 with four units of light on either side.
fn finder_patterns(runs: &[usize; 7]) -> i32 {
    let [before, unit, middle @ .., after] = *runs;
    if unit == 0 || middle != [unit, 3 * unit, unit, unit] {
        return 0;
    }
    i32::from(before >= 4 * unit && after >= unit) + i32::from(after >= 4 * unit && before >= unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(code: &QrCode) -> Vec<String> {
        let row = |y| {
            (0..code.size())
                .map(|x| if code.is_dark(x, y) { '#' } else { '.' })
                .collect()
        };
        (0..code.size()).map(row).collect()
    }

    fn assert_structure(code: &QrCode, size: usize) {
        assert_eq!(code.size(), size);
        for (left, top) in [(0, 0), (size - 7, 0), (0, size - 7)] {
            for (x, y) in (0..49usize).map(|i| (i % 7, i / 7)) {
                let ring = x.abs_diff(3).max(y.abs_diff(3));
                assert_eq!(code.is_dark(left + x, top + y), ring != 2);
            }
        }
        for i in 8..size - 8 {
            assert_eq!(
                (code.is_dark(i, 6), code.is_dark(6, i)),
                (i % 2 == 0, i % 2 == 0)
            );
        }
        assert!(code.is_dark(8, size - 8));
        assert!(
            !code.is_dark(size, 0)
                && !code.is_dark(0, size)
                && !code.is_dark(usize::MAX, usize::MAX)
        );
    }

    /// Checked bit for bit against nayuki/QR-Code-generator 1.8.0 by the original project.
    const GOLDEN: [(&str, &[&str]); 3] = [
        (
            "",
            &[
                "#######...##..#######",
                "#.....#..###..#.....#",
                "#.###.#.##..#.#.###.#",
                "#.###.#.###...#.###.#",
                "#.###.#..##...#.###.#",
                "#.....#...#.#.#.....#",
                "#######.#.#.#.#######",
                "..........#..........",
                "...##.##.#.##....##..",
                "##..#....##.###.#.#.#",
                "....#.#.#.##....#.##.",
                "###.......##.##..##.#",
                "#...#.##.#..#.#...#..",
                "........#.#..#.#.#.##",
                "#######.##.....##..#.",
                "#.....#.....#..###..#",
                "#.###.#.###.####.##.#",
                "#.###.#.#...###.###..",
                "#.###.#..#..#.....###",
                "#.....#......#..#.###",
                "#######....#.#...##..",
            ],
        ),
        (
            "https://desktop.tail1a2b3c.ts.net:7443",
            &[
                "#######...##..#....#..#######",
                "#.....#...#...##.##.#.#.....#",
                "#.###.#.#..##..##.#...#.###.#",
                "#.###.#.#..###.###....#.###.#",
                "#.###.#.#.....#...###.#.###.#",
                "#.....#.#.####.####.#.#.....#",
                "#######.#.#.#.#.#.#.#.#######",
                "........#####.#.#.#..........",
                "#.#####...###..####.#.#####..",
                "..####.#.#...#.....#..###...#",
                "##..#.#..#.#.###.##....#.....",
                "..###.....#.##......##...#.#.",
                "#..#######.#..#.##.#.....##..",
                ".#.#.#.#.##.#.....#######...#",
                "#.#.#.#.#......#.##.#.##.##..",
                "###..#.#......###.....#.#..#.",
                "#...#.##.####..#####...#.##..",
                "#..#.#.#...#.##.#####.###.#.#",
                "#.#..##.#.#..#####..##.##.#..",
                "#.##...#.#####.##.#..#.##..#.",
                "#..####.#..#..##.#..#####.###",
                "........##......#...#...#####",
                "#######..#.##..#...##.#.###..",
                "#.....#.#..##.#.#.###...#..##",
                "#.###.#.#...#....#..#####.#..",
                "#.###.#.#.###.#.#....#...####",
                "#.###.#.#..##.##.###.#######.",
                "#.....#..##.#...#..##.#.##.#.",
                "#######.#.###....###.####.#..",
            ],
        ),
        (
            "http://192.168.1.42:7444/?token=0123456789abcdef0123456789abcdef",
            &[
                "#######..#......#.###..#..#######",
                "#.....#.##.###.####.#.#.#.#.....#",
                "#.###.#..###...#..#..##...#.###.#",
                "#.###.#.##.#.###.#....#...#.###.#",
                "#.###.#...#.#...#.###..#..#.###.#",
                "#.....#.#.#..#.####.#.....#.....#",
                "#######.#.#.#.#.#.#.#.#.#.#######",
                "............#.##.....###.........",
                "#####.#####.###.##.##.##.#.#.#.#.",
                "....##.#.#........##.#.#####...##",
                "###.#.####.##.##.....##....##....",
                "...#....####...#..#..###.#..#.#..",
                ".#.#..#..#.#.##.##.##.###..##....",
                "##.###..#.#.#.....##...##.##.#.##",
                "##.#.##.##....###...#.#.####.#.#.",
                "..#.##.##.#.#.#.#..###....###.#..",
                "..#..##...#.######..#.......#..#.",
                "####......#.......##..######.#.##",
                "..#.#####.######.#...##.##.###.#.",
                "#.#.#...#..#....#.#####.......#..",
                "..#..##.#.##...####.#.......##.#.",
                "#..###.#.#..##.....#.#######..###",
                "#.#...#.#.#..####.#.##..#....###.",
                "#......###..##.##.#.##....##..#..",
                "#.#..##.#...#.#####.#...######..#",
                "........##.........#.####...#...#",
                "#######.##.##..#..#..#.##.#.####.",
                "#.....#..#.#..###...###.#...#.#..",
                "#.###.#.#.##...####.#...######...",
                "#.###.#.###.###....#.###....#.#..",
                "#.###.#.###..######.#..#####...#.",
                "#.....#.###.##....##.#.#..###.#..",
                "#######.##..#.#####.#...#.#.#..#.",
            ],
        ),
    ];

    #[test]
    fn matches_the_reference_matrices() {
        for (text, golden) in GOLDEN {
            let code = QrCode::encode(text.as_bytes()).unwrap();
            assert_structure(&code, golden.len());
            assert_eq!(rows(&code), golden, "{text}");
        }
    }

    #[test]
    fn every_size_boundary_is_where_the_standard_puts_it() {
        for (limits, filler) in [
            ([17, 32, 53, 78, 106, 134, 154, 192, 230, 271], b'a'),
            ([25, 47, 77, 114, 154, 195, 224, 279, 335, 395], b'A'),
        ] {
            for (index, limit) in limits.into_iter().enumerate() {
                let size = (index + 1) * 4 + 17;
                assert_structure(&QrCode::encode(&vec![filler; limit]).unwrap(), size);
                let next = QrCode::encode(&vec![filler; limit + 1]).map(|code| code.size());
                assert_eq!(next, (index < 9).then_some(size + 4));
            }
        }
        assert_eq!(QrCode::encode(&[b'A'; 100_000]), None);
    }

    #[test]
    fn addresses_fit_the_expected_size() {
        let token = "0123456789abcdef0123456789abcdef";
        for (text, size) in [
            ("HTTP://192.168.100.100:7444/T/A3K9M7".into(), 25),
            ("HTTP://192.168.100.100:65535/T/0Z9A8B".into(), 25),
            (std::str::from_utf8(ALPHANUMERIC).unwrap().into(), 25),
            (format!("http://192.168.100.254:7444/?token={token}"), 33),
            (
                format!("http://[fd7a:115c:a1e0:ab12:4843:cd96:6258:b249]:7444/?token={token}012"),
                37,
            ),
            ("https://täil-中文-🚀.ts.net:7443/?k=1".into(), 29),
        ] {
            assert_structure(&QrCode::encode(text.as_bytes()).unwrap(), size);
        }
    }

    #[test]
    fn terminal_drawing_shows_the_same_modules() {
        let code = QrCode::encode(b"https://desktop.tail1a2b3c.ts.net:7443").unwrap();
        let text = code.to_terminal();
        let lines: Vec<Vec<char>> = text
            .lines()
            .map(|line| {
                let line = line.strip_prefix("\x1b[38;5;16;48;5;231m").unwrap();
                line.strip_suffix("\x1b[0m").unwrap().chars().collect()
            })
            .collect();
        let side = code.size() + 8;
        assert_eq!(lines.len(), side.div_ceil(2));
        for (y, line) in lines.iter().enumerate() {
            assert_eq!(line.len(), side);
            for (x, block) in line.iter().enumerate() {
                let dark = |y: usize| x >= 4 && y >= 4 && code.is_dark(x - 4, y - 4);
                assert_eq!(
                    (dark(y * 2), dark(y * 2 + 1)),
                    (matches!(block, '█' | '▀'), matches!(block, '█' | '▄'))
                );
            }
        }
    }
}
