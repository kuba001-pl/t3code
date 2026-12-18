//! QR codes for links (`packages/shared/src/qrCode.ts`, Project Nayuki's generator): the same
//! segment choice, version search, ECC boost and mask penalty, so a link draws the same modules
//! as the web's `QRCodeSvg`.

use gpui_kit::{Hsla, IntoElement, Styled, px};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ecc {
    Medium,
    Quartile,
    High,
}

impl Ecc {
    fn ordinal(self) -> usize {
        match self {
            Ecc::Medium => 1,
            Ecc::Quartile => 2,
            Ecc::High => 3,
        }
    }

    fn format_bits(self) -> u32 {
        match self {
            Ecc::Medium => 0,
            Ecc::Quartile => 3,
            Ecc::High => 2,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct QrCode {
    pub size: usize,
    modules: Vec<bool>,
}

const ECC_CODEWORDS_PER_BLOCK: [[i32; 41]; 4] = [
    [
        -1, 7, 10, 15, 20, 26, 18, 20, 24, 30, 18, 20, 24, 26, 30, 22, 24, 28, 30, 28, 28, 28, 28,
        30, 30, 26, 28, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
    [
        -1, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26, 30, 22, 22, 24, 24, 28, 28, 26, 26, 26, 26, 28,
        28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    ],
    [
        -1, 13, 22, 18, 26, 18, 24, 18, 22, 20, 24, 28, 26, 24, 20, 30, 24, 28, 28, 26, 30, 28, 30,
        30, 30, 30, 28, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
    [
        -1, 17, 28, 22, 16, 22, 28, 26, 26, 24, 28, 24, 28, 22, 24, 24, 30, 28, 28, 26, 28, 30, 24,
        30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
];

const NUM_ERROR_CORRECTION_BLOCKS: [[i32; 41]; 4] = [
    [
        -1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 4, 6, 6, 6, 6, 7, 8, 8, 9, 9, 10, 12, 12, 12,
        13, 14, 15, 16, 17, 18, 19, 19, 20, 21, 22, 24, 25,
    ],
    [
        -1, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5, 5, 8, 9, 9, 10, 10, 11, 13, 14, 16, 17, 17, 18, 20, 21,
        23, 25, 26, 28, 29, 31, 33, 35, 37, 38, 40, 43, 45, 47, 49,
    ],
    [
        -1, 1, 1, 2, 2, 4, 4, 6, 6, 8, 8, 8, 10, 12, 16, 12, 17, 16, 18, 21, 20, 23, 23, 25, 27,
        29, 34, 34, 35, 38, 40, 43, 45, 48, 51, 53, 56, 59, 62, 65, 68,
    ],
    [
        -1, 1, 1, 2, 4, 4, 4, 5, 6, 8, 8, 11, 11, 16, 16, 18, 16, 19, 21, 25, 25, 25, 34, 30, 32,
        35, 37, 40, 42, 45, 48, 51, 54, 57, 60, 63, 66, 70, 74, 77, 81,
    ],
];

const PENALTY_N1: i32 = 3;
const PENALTY_N2: i32 = 3;
const PENALTY_N3: i32 = 40;
const PENALTY_N4: i32 = 10;
const ALPHANUMERIC: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

#[derive(Clone, Copy)]
enum Mode {
    Numeric,
    Alphanumeric,
    Byte,
}

impl Mode {
    fn bits(self) -> u32 {
        match self {
            Mode::Numeric => 1,
            Mode::Alphanumeric => 2,
            Mode::Byte => 4,
        }
    }

    fn char_count_bits(self, version: usize) -> usize {
        let table = match self {
            Mode::Numeric => [10, 12, 14],
            Mode::Alphanumeric => [9, 11, 13],
            Mode::Byte => [8, 16, 16],
        };
        table[(version + 7) / 17]
    }
}

struct Segment {
    mode: Mode,
    chars: usize,
    bits: Vec<bool>,
}

fn append_bits(value: u32, len: usize, bits: &mut Vec<bool>) {
    for i in (0..len).rev() {
        bits.push((value >> i) & 1 != 0);
    }
}

/// `QrSegment.makeSegments`: one numeric, alphanumeric or byte segment.
fn make_segment(text: &str) -> Option<Segment> {
    if text.is_empty() {
        return None;
    }
    let mut bits = Vec::new();
    if text.bytes().all(|b| b.is_ascii_digit()) {
        for chunk in text.as_bytes().chunks(3) {
            let value: u32 = std::str::from_utf8(chunk).ok()?.parse().ok()?;
            append_bits(value, chunk.len() * 3 + 1, &mut bits);
        }
        return Some(Segment {
            mode: Mode::Numeric,
            chars: text.len(),
            bits,
        });
    }
    if text.chars().all(|c| ALPHANUMERIC.contains(c)) {
        let index = |c: u8| ALPHANUMERIC.bytes().position(|a| a == c).unwrap_or(0) as u32;
        for pair in text.as_bytes().chunks(2) {
            match pair {
                [a, b] => append_bits(index(*a) * 45 + index(*b), 11, &mut bits),
                [a] => append_bits(index(*a), 6, &mut bits),
                _ => {}
            }
        }
        return Some(Segment {
            mode: Mode::Alphanumeric,
            chars: text.len(),
            bits,
        });
    }
    for byte in text.bytes() {
        append_bits(u32::from(byte), 8, &mut bits);
    }
    Some(Segment {
        mode: Mode::Byte,
        chars: text.len(),
        bits,
    })
}

fn raw_data_modules(version: usize) -> usize {
    let mut result = (16 * version + 128) * version + 64;
    if version >= 2 {
        let align = version / 7 + 2;
        result -= (25 * align - 10) * align - 55;
        if version >= 7 {
            result -= 36;
        }
    }
    result
}

fn data_codewords(version: usize, ecc: Ecc) -> usize {
    raw_data_modules(version) / 8
        - (ECC_CODEWORDS_PER_BLOCK[ecc.ordinal()][version]
            * NUM_ERROR_CORRECTION_BLOCKS[ecc.ordinal()][version]) as usize
}

fn rs_multiply(x: u8, y: u8) -> u8 {
    let mut z: u32 = 0;
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x11d);
        z ^= ((u32::from(y) >> i) & 1) * u32::from(x);
    }
    z as u8
}

fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    result[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..result.len() {
            result[j] = rs_multiply(result[j], root);
            if j + 1 < result.len() {
                result[j] ^= result[j + 1];
            }
        }
        root = rs_multiply(root, 0x02);
    }
    result
}

fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ result.remove(0);
        result.push(0);
        for (i, &coef) in divisor.iter().enumerate() {
            result[i] ^= rs_multiply(coef, factor);
        }
    }
    result
}

/// `QrCode.encodeText` (versions 1..=40, automatic mask, ECC boosted when it still fits).
pub fn encode_text(text: &str, ecc: Ecc) -> Option<QrCode> {
    let segment = make_segment(text);
    let total_bits = |version: usize| -> Option<usize> {
        segment.as_ref().map_or(Some(0), |seg| {
            let count_bits = seg.mode.char_count_bits(version);
            (seg.chars < 1 << count_bits).then_some(4 + count_bits + seg.bits.len())
        })
    };
    let mut version = 1;
    let used = loop {
        if let Some(used) = total_bits(version)
            && used <= data_codewords(version, ecc) * 8
        {
            break used;
        }
        if version >= 40 {
            return None;
        }
        version += 1;
    };
    let mut ecc = ecc;
    for boosted in [Ecc::Medium, Ecc::Quartile, Ecc::High] {
        if used <= data_codewords(version, boosted) * 8 {
            ecc = boosted;
        }
    }
    let mut bits = Vec::new();
    if let Some(seg) = &segment {
        append_bits(seg.mode.bits(), 4, &mut bits);
        append_bits(
            seg.chars as u32,
            seg.mode.char_count_bits(version),
            &mut bits,
        );
        bits.extend_from_slice(&seg.bits);
    }
    let capacity = data_codewords(version, ecc) * 8;
    append_bits(0, 4.min(capacity - bits.len()), &mut bits);
    append_bits(0, (8 - bits.len() % 8) % 8, &mut bits);
    let mut pad = 0xecu32;
    while bits.len() < capacity {
        append_bits(pad, 8, &mut bits);
        pad ^= 0xec ^ 0x11;
    }
    let mut codewords = vec![0u8; bits.len() / 8];
    for (i, bit) in bits.iter().enumerate() {
        codewords[i >> 3] |= u8::from(*bit) << (7 - (i & 7));
    }
    Some(Builder::new(version, ecc).build(&codewords))
}

struct Builder {
    version: usize,
    ecc: Ecc,
    size: usize,
    modules: Vec<bool>,
    function: Vec<bool>,
}

impl Builder {
    fn new(version: usize, ecc: Ecc) -> Self {
        let size = version * 4 + 17;
        Self {
            version,
            ecc,
            size,
            modules: vec![false; size * size],
            function: vec![false; size * size],
        }
    }

    fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }

    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        self.modules[y * self.size + x] = dark;
        self.function[y * self.size + x] = true;
    }

    fn build(mut self, data: &[u8]) -> QrCode {
        self.draw_function_patterns();
        let all = self.add_ecc_and_interleave(data);
        self.draw_codewords(&all);
        let mut best = 0;
        let mut min_penalty = i32::MAX;
        for mask in 0..8 {
            self.apply_mask(mask);
            self.draw_format_bits(mask);
            let penalty = self.penalty();
            if penalty < min_penalty {
                best = mask;
                min_penalty = penalty;
            }
            self.apply_mask(mask);
        }
        self.apply_mask(best);
        self.draw_format_bits(best);
        QrCode {
            size: self.size,
            modules: self.modules,
        }
    }

    fn draw_function_patterns(&mut self) {
        for i in 0..self.size {
            self.set_function(6, i, i % 2 == 0);
            self.set_function(i, 6, i % 2 == 0);
        }
        let last = self.size - 4;
        self.draw_finder(3, 3);
        self.draw_finder(last, 3);
        self.draw_finder(3, last);
        let positions = self.alignment_positions();
        let n = positions.len();
        for i in 0..n {
            for j in 0..n {
                if !((i == 0 && j == 0) || (i == 0 && j == n - 1) || (i == n - 1 && j == 0)) {
                    self.draw_alignment(positions[i], positions[j]);
                }
            }
        }
        self.draw_format_bits(0);
        self.draw_version();
    }

    fn draw_format_bits(&mut self, mask: u32) {
        let data = (self.ecc.format_bits() << 3) | mask;
        let mut rem = data;
        for _ in 0..10 {
            rem = (rem << 1) ^ ((rem >> 9) * 0x537);
        }
        let bits = ((data << 10) | rem) ^ 0x5412;
        let bit = |i: u32| (bits >> i) & 1 != 0;
        for i in 0..=5 {
            self.set_function(8, i as usize, bit(i));
        }
        self.set_function(8, 7, bit(6));
        self.set_function(8, 8, bit(7));
        self.set_function(7, 8, bit(8));
        for i in 9..15 {
            self.set_function(14 - i as usize, 8, bit(i));
        }
        let size = self.size;
        for i in 0..8 {
            self.set_function(size - 1 - i as usize, 8, bit(i));
        }
        for i in 8..15 {
            self.set_function(8, size - 15 + i as usize, bit(i));
        }
        self.set_function(8, size - 8, true);
    }

    fn draw_version(&mut self) {
        if self.version < 7 {
            return;
        }
        let mut rem = self.version as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1f25);
        }
        let bits = ((self.version as u32) << 12) | rem;
        for i in 0..18 {
            let dark = (bits >> i) & 1 != 0;
            let a = self.size - 11 + i % 3;
            let b = i / 3;
            self.set_function(a, b, dark);
            self.set_function(b, a, dark);
        }
    }

    fn draw_finder(&mut self, x: usize, y: usize) {
        for dy in -4i32..=4 {
            for dx in -4i32..=4 {
                let dist = dx.abs().max(dy.abs());
                let (xx, yy) = (x as i32 + dx, y as i32 + dy);
                if (0..self.size as i32).contains(&xx) && (0..self.size as i32).contains(&yy) {
                    self.set_function(xx as usize, yy as usize, dist != 2 && dist != 4);
                }
            }
        }
    }

    fn draw_alignment(&mut self, x: usize, y: usize) {
        for dy in -2i32..=2 {
            for dx in -2i32..=2 {
                self.set_function(
                    (x as i32 + dx) as usize,
                    (y as i32 + dy) as usize,
                    dx.abs().max(dy.abs()) != 1,
                );
            }
        }
    }

    fn alignment_positions(&self) -> Vec<usize> {
        if self.version == 1 {
            return Vec::new();
        }
        let count = self.version / 7 + 2;
        let step = if self.version == 32 {
            26
        } else {
            (self.version * 4 + 4).div_ceil(count * 2 - 2) * 2
        };
        let mut result = vec![6];
        let mut pos = self.size - 7;
        while result.len() < count {
            result.insert(1, pos);
            pos -= step;
        }
        result
    }

    fn add_ecc_and_interleave(&self, data: &[u8]) -> Vec<u8> {
        let blocks_count = NUM_ERROR_CORRECTION_BLOCKS[self.ecc.ordinal()][self.version] as usize;
        let ecc_len = ECC_CODEWORDS_PER_BLOCK[self.ecc.ordinal()][self.version] as usize;
        let raw = raw_data_modules(self.version) / 8;
        let short_blocks = blocks_count - raw % blocks_count;
        let short_len = raw / blocks_count;
        let divisor = rs_divisor(ecc_len);
        let mut blocks: Vec<Vec<u8>> = Vec::new();
        let mut k = 0;
        for i in 0..blocks_count {
            let len = short_len - ecc_len + usize::from(i >= short_blocks);
            let mut block = data[k..k + len].to_vec();
            k += len;
            let ecc = rs_remainder(&block, &divisor);
            if i < short_blocks {
                block.push(0);
            }
            block.extend(ecc);
            blocks.push(block);
        }
        let mut result = Vec::with_capacity(raw);
        for i in 0..blocks[0].len() {
            for (j, block) in blocks.iter().enumerate() {
                if i != short_len - ecc_len || j >= short_blocks {
                    result.push(block[i]);
                }
            }
        }
        result
    }

    fn draw_codewords(&mut self, data: &[u8]) {
        let mut i = 0;
        let mut right = self.size as i32 - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..self.size {
                for j in 0..2 {
                    let x = (right - j) as usize;
                    let upward = (right + 1) & 2 == 0;
                    let y = if upward { self.size - 1 - vert } else { vert };
                    if !self.function[y * self.size + x] && i < data.len() * 8 {
                        self.modules[y * self.size + x] = (data[i >> 3] >> (7 - (i & 7))) & 1 != 0;
                        i += 1;
                    }
                }
            }
            right -= 2;
        }
    }

    fn apply_mask(&mut self, mask: u32) {
        for y in 0..self.size {
            for x in 0..self.size {
                let invert = match mask {
                    0 => (x + y) % 2 == 0,
                    1 => y % 2 == 0,
                    2 => x % 3 == 0,
                    3 => (x + y) % 3 == 0,
                    4 => (x / 3 + y / 2) % 2 == 0,
                    5 => (x * y) % 2 + (x * y) % 3 == 0,
                    6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
                    _ => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
                };
                let at = y * self.size + x;
                if !self.function[at] && invert {
                    self.modules[at] = !self.modules[at];
                }
            }
        }
    }

    fn penalty(&self) -> i32 {
        let size = self.size as i32;
        let mut result = 0;
        for horizontal in [true, false] {
            for a in 0..self.size {
                let mut run_color = false;
                let mut run = 0;
                let mut history = [0i32; 7];
                for b in 0..self.size {
                    let color = if horizontal {
                        self.get(b, a)
                    } else {
                        self.get(a, b)
                    };
                    if color == run_color {
                        run += 1;
                        if run == 5 {
                            result += PENALTY_N1;
                        } else if run > 5 {
                            result += 1;
                        }
                    } else {
                        add_history(run, &mut history, size);
                        if !run_color {
                            result += count_patterns(&history) * PENALTY_N3;
                        }
                        run_color = color;
                        run = 1;
                    }
                }
                if run_color {
                    add_history(run, &mut history, size);
                    run = 0;
                }
                run += size;
                add_history(run, &mut history, size);
                result += count_patterns(&history) * PENALTY_N3;
            }
        }
        for y in 0..self.size - 1 {
            for x in 0..self.size - 1 {
                let color = self.get(x, y);
                if color == self.get(x + 1, y)
                    && color == self.get(x, y + 1)
                    && color == self.get(x + 1, y + 1)
                {
                    result += PENALTY_N2;
                }
            }
        }
        let dark = self.modules.iter().filter(|m| **m).count() as i32;
        let total = size * size;
        let k = ((dark * 20 - total * 10).abs() + total - 1) / total - 1;
        result + k * PENALTY_N4
    }
}

fn add_history(mut run: i32, history: &mut [i32; 7], size: i32) {
    if history[0] == 0 {
        run += size;
    }
    history.copy_within(0..6, 1);
    history[0] = run;
}

fn count_patterns(h: &[i32; 7]) -> i32 {
    let n = h[1];
    let core = n > 0 && h[2] == n && h[3] == n * 3 && h[4] == n && h[5] == n;
    i32::from(core && h[0] >= n * 4 && h[6] >= n) + i32::from(core && h[6] >= n * 4 && h[0] >= n)
}

impl QrCode {
    pub fn module(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }
}

/// `QRCodeSvg`: the code at `size` px with `margin` light modules, dark runs in `color` (the
/// light modules are the caller's background).
pub fn element(code: QrCode, size: f32, margin: usize, color: Hsla) -> impl IntoElement {
    gpui_kit::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let cell = size / (code.size + margin * 2) as f32;
            for y in 0..code.size {
                let mut start = None;
                for x in 0..=code.size {
                    match (code.module(x, y), start) {
                        (true, None) => start = Some(x),
                        (false, Some(from)) => {
                            window.paint_quad(gpui_kit::fill(
                                gpui_kit::Bounds {
                                    origin: gpui_kit::point(
                                        bounds.origin.x + px((from + margin) as f32 * cell),
                                        bounds.origin.y + px((y + margin) as f32 * cell),
                                    ),
                                    size: gpui_kit::size(px((x - from) as f32 * cell), px(cell)),
                                },
                                color,
                            ));
                            start = None;
                        }
                        _ => {}
                    }
                }
            }
        },
    )
    .size(px(size))
}

#[cfg(test)]
mod tests {
    use super::*;

    // `QRCodeSvg` for the two store links, from the web's generator.
    const APP_STORE: [&str; 37] = [
        "#######...####.#..#.#####...#.#######",
        "#.....#..#.#.#...###....#..##.#.....#",
        "#.###.#.##..####...####.#..#..#.###.#",
        "#.###.#.#####.#..#.#...#.##.#.#.###.#",
        "#.###.#.#.####....####.#....#.#.###.#",
        "#.....#.#..###.##.#.#.....##..#.....#",
        "#######.#.#.#.#.#.#.#.#.#.#.#.#######",
        "........#.###.##....##.....#.........",
        "#.#####...#....#..###....#.#..#####..",
        ".#.##..####..#####....#####.#.....##.",
        ".##.#.###.....#..#..#.#...###.##...##",
        ".#...#.#.#..###.#....##.#...####....#",
        "....###.##...##..#....##.##.###.#####",
        "........##..#.#.####.#.#....##.#.....",
        "...#..##..#..#####..###..#####.###..#",
        "..#.#..#...###.#####.#.#...#.####..##",
        "..#.#####..###..#....#.#.#.#.##.#.###",
        "..#.##...####.##..#.##.##.#....#.#.#.",
        "#..##.##..#.#####..#.#....###.#...###",
        ".#.#.#...#...#.#..#####.#.###.##....#",
        ".....##.......##.#.##.#.##.#.##.###..",
        "##..#...#.#..#..#.##..###...##...#...",
        "#.###.#..###..###.#...#..###.#.###.##",
        "..#.....##....###...#.....#.#####...#",
        ".##.#.##...##..#..#.####.#...##.#.###",
        "#.#..#.#.#...#.##....#.####.#..#..#..",
        "#.###.#.##.#.#......##..####..##.#.##",
        "#.#....#.#.#.##.#....#..#.....##...##",
        "#.##..#.#..#.#...##.#.###############",
        "........###...#.########.#.##...##.#.",
        "#######...######.#..##......#.#.#.###",
        "#.....#.#.#.#....#######...##...##.#.",
        "#.###.#.#..#..###..#.#.#.#.######.##.",
        "#.###.#.#.#....#.##.#####.#.###.##..#",
        "#.###.#.#...#..##..#.#...#.#.#.....##",
        "#.....#....##.##...###.#..#.##..#...#",
        "#######.##..##.###.#....###..#..#.###",
    ];

    const GOOGLE_PLAY: [&str; 37] = [
        "#######...####.......#...##.#.#######",
        "#.....#...##..##.##.#..#####..#.....#",
        "#.###.#.#.#.###.#....###..#.#.#.###.#",
        "#.###.#.#.###.##.##.#.##.##...#.###.#",
        "#.###.#.#...############....#.#.###.#",
        "#.....#.##.#.##..#...#....###.#.....#",
        "#######.#.#.#.#.#.#.#.#.#.#.#.#######",
        "........##...######..###....#........",
        "#.#####..###.#.##....#.#.#....#####..",
        "######.#..#.####.##.###.#.#..#.....#.",
        ".##.####....######.#.##..####.#..#.##",
        "..####..#.#.#..#...###..#.#...##.#..#",
        ".#.#..##......####.##.#.####.####.###",
        ".###.#...###.#..#.###..##...#..#.....",
        ".##..##.##.#####..#...#..#.##.####.##",
        ".##..#.##.##.#.##.........#.##.##..##",
        "#...####.##.#.....#.#############.#..",
        "###.##...##.#####........#..##.#..##.",
        ".###..##.#####......#.###.##.#..#..##",
        "..####.######.#.#.#..###...##.###...#",
        "#.#..###....#....#..#.#####..##.###..",
        "....#..####.....########....#....#...",
        "##.#.##..####.####..##...#.#.#####.##",
        "........##..####.##..###..#.#.###..#.",
        ".##.#.###.####..#....#.####..##.#.##.",
        "#......#####.#.#..#.###.#...#....#...",
        "#.#.###....#.#.##..#......###.##..###",
        "#.##...##..##..#...###....#.#####...#",
        "#.#.####...##.##.#.#..#.##..#######.#",
        "........##.#.##.#..##..#.#.##...##.#.",
        "#######..#.#..###.#.#.#..##.#.#.#.#.#",
        "#.....#.###.##.#...##..##.###...##.#.",
        "#.###.#.###....#..#####.#########.#.#",
        "#.###.#.#.####.##....#.#.#...##.#.#.#",
        "#.###.#.##.#..#.....###.######....###",
        "#.....#...#..#..#.#..##....###..#...#",
        "#######.#####.#..#......###..#..#####",
    ];

    fn rows(code: &QrCode) -> Vec<String> {
        (0..code.size)
            .map(|y| {
                (0..code.size)
                    .map(|x| if code.module(x, y) { '#' } else { '.' })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn matches_the_web_generator() {
        let app = encode_text(
            "https://apps.apple.com/us/app/t3-code-remote-claude-more/id6787819824",
            Ecc::Medium,
        )
        .expect("fits");
        assert_eq!(rows(&app), APP_STORE);
        let play = encode_text(
            "https://play.google.com/store/apps/details?id=com.t3tools.t3code",
            Ecc::Medium,
        )
        .expect("fits");
        assert_eq!(rows(&play), GOOGLE_PLAY);
    }

    #[test]
    fn numeric_and_alphanumeric_segments() {
        assert_eq!(
            encode_text("01234567", Ecc::Medium).map(|c| c.size),
            Some(21)
        );
        assert_eq!(
            encode_text("HELLO WORLD", Ecc::Quartile).map(|c| c.size),
            Some(21)
        );
        assert_eq!(encode_text("", Ecc::Medium).map(|c| c.size), Some(21));
    }
}
