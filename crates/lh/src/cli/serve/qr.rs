//! A pairing address as a terminal can show it: the modules of a QR code,
//! two rows of them to a line.
//!
//! The format is opaque in the way a compressed file is: a symbol with one
//! module wrong still looks like a QR code and is still not one. So this is
//! a byte-mode encoder and nothing else, held to the one worked example the
//! standard itself states (the error words of a data block) and to its own
//! product: what the finished symbol carries is read back out of it.
use std::{
    io::{self, Write},
    os::fd::AsRawFd,
};

/// How many light modules stand between the code and everything around it: a
/// camera finds the symbol's edges by them.
const QUIET: usize = 2;

/// The two colours a code needs, whichever the terminal's own are: a camera
/// reads dark modules on light ones, and most refuse an inverted symbol.
const INK: &str = "\x1b[30;47m";
const PLAIN: &str = "\x1b[0m";

/// How much of the symbol is given to correcting it. The lesser of the two
/// holds more of an address in fewer modules, and a terminal screen is a
/// channel with nothing to correct.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ecc {
    Low,
    Medium,
}

impl Ecc {
    /// The two bits that name it in the symbol's own description.
    fn bits(self) -> u32 {
        match self {
            Self::Low => 1,
            Self::Medium => 0,
        }
    }

    /// The correcting words each block carries, and how many blocks there
    /// are, at this level.
    fn shape(self, version: usize) -> (usize, usize) {
        match self {
            Self::Low => (EC_LOW[version - 1], BLOCKS_LOW[version - 1]),
            Self::Medium => (EC_MEDIUM[version - 1], BLOCKS_MEDIUM[version - 1]),
        }
    }
}

/// Every word a version 1 to 10 symbol holds, correcting ones included.
const TOTAL: [usize; 10] = [26, 44, 70, 100, 134, 172, 196, 242, 292, 346];

/// The correcting words each block carries, and how many blocks there are.
const EC_LOW: [usize; 10] = [7, 10, 15, 20, 26, 18, 20, 24, 30, 18];
const BLOCKS_LOW: [usize; 10] = [1, 1, 1, 1, 1, 2, 2, 2, 2, 4];
const EC_MEDIUM: [usize; 10] = [10, 16, 26, 18, 24, 16, 18, 22, 22, 26];
const BLOCKS_MEDIUM: [usize; 10] = [1, 1, 1, 2, 2, 4, 4, 4, 5, 5];

/// The centres of each version's alignment patterns, which the standard
/// spreads out so a camera's grid does not drift across a large symbol.
const ALIGN: [&[usize]; 10] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
];

/// A finished symbol: its modules, dark or light, row by row.
pub(super) struct Qr {
    size: usize,
    dark: Vec<bool>,
}

impl Qr {
    /// `bytes` in the smallest symbol that holds them, or `None` for more
    /// than a version 10 symbol carries.
    pub(super) fn encode(bytes: &[u8], ecc: Ecc) -> Option<Self> {
        let version = (1..=10).find(|version| {
            data_words(*version, ecc) * 8 >= 4 + count_bits(*version) + bytes.len() * 8
        })?;

        let mut symbol = Matrix::new(version);
        let message = message(bytes, version, ecc);
        let (ec, blocks) = ecc.shape(version);

        symbol.functions(version, ecc);
        symbol.place(&interleaved(&message, ec, blocks));

        let mask = symbol.cheapest();

        symbol.turn(mask);
        symbol.format(ecc, mask);

        Some(Self {
            size: symbol.size,
            dark: symbol.dark,
        })
    }

    /// `bytes` in the smallest symbol that holds them, correcting as much of
    /// them as that symbol can: a level that fits the same version is a better
    /// symbol for nothing, and what is asked of a terminal is only that it
    /// holds an address.
    pub(super) fn smallest(bytes: &[u8]) -> Option<Self> {
        let low = Self::encode(bytes, Ecc::Low)?;
        let version = (low.size - 17) / 4;
        let fits =
            data_words(version, Ecc::Medium) * 8 >= 4 + count_bits(version) + bytes.len() * 8;

        match fits {
            true => Self::encode(bytes, Ecc::Medium),
            false => Some(low),
        }
    }

    /// The modules of a side.
    pub(super) fn size(&self) -> usize {
        self.size
    }

    /// Whether the module at column `x`, row `y` is dark.
    pub(super) fn dark(&self, x: usize, y: usize) -> bool {
        self.dark[y * self.size + x]
    }
}

/// How many bits a byte's count takes in this version.
fn count_bits(version: usize) -> usize {
    if version >= 10 { 16 } else { 8 }
}

/// The words a version and level hold before correcting words are added.
fn data_words(version: usize, ecc: Ecc) -> usize {
    let (ec, blocks) = ecc.shape(version);

    TOTAL[version - 1] - ec * blocks
}

/// What the symbol carries: the mode, the count, the bytes, and what fills
/// the rest.
fn message(bytes: &[u8], version: usize, ecc: Ecc) -> Vec<u8> {
    let capacity = data_words(version, ecc);
    let mut written = Bits::default();

    written.push(0b0100, 4);
    written.push(bytes.len() as u32, count_bits(version));

    for byte in bytes {
        written.push(u32::from(*byte), 8);
    }

    let room = capacity * 8 - written.count;

    written.push(0, room.min(4));
    written.push(0, (8 - written.count % 8) % 8);

    // Two words alternate as the padding. The standard names them, so a
    // reader can tell a filled symbol from a cut one.
    let mut pad = 0xec;

    while written.bytes.len() < capacity {
        written.bytes.push(pad);
        pad ^= 0xec ^ 0x11;
    }

    written.bytes
}

/// The message in blocks, each with its correcting words, laid out block by
/// block and then word by word inside them: how a symbol carries them, so a
/// scratch in the paper spoils one block of each.
fn interleaved(message: &[u8], ec: usize, blocks: usize) -> Vec<u8> {
    let short = message.len() / blocks;
    let long = message.len() % blocks;
    let mut split = Vec::with_capacity(blocks);
    let mut at = 0;

    for block in 0..blocks {
        let length = short + usize::from(block >= blocks - long);
        let data = &message[at..at + length];

        at += length;
        split.push((data, remainder(data, &divisor(ec))));
    }

    let mut words = Vec::new();

    for step in 0..short + 1 {
        for (data, _) in &split {
            if let Some(word) = data.get(step) {
                words.push(*word);
            }
        }
    }

    for step in 0..ec {
        for (_, correcting) in &split {
            words.push(correcting[step]);
        }
    }

    words
}

/// A run of bits, as the message is written before it is split.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    count: usize,
}

impl Bits {
    fn push(&mut self, value: u32, width: usize) {
        for at in (0..width).rev() {
            if self.count.is_multiple_of(8) {
                self.bytes.push(0);
            }

            if (value >> at) & 1 != 0 {
                let last = self.bytes.len() - 1;

                self.bytes[last] |= 0x80 >> (self.count % 8);
            }

            self.count += 1;
        }
    }
}

/// A symbol as it is built: which of its modules are dark, and which of them
/// belong to the symbol's own structure rather than to the message.
struct Matrix {
    size: usize,
    dark: Vec<bool>,
    fixed: Vec<bool>,
}

impl Matrix {
    fn new(version: usize) -> Self {
        let size = version * 4 + 17;

        Self {
            size,
            dark: vec![false; size * size],
            fixed: vec![false; size * size],
        }
    }

    fn set(&mut self, x: usize, y: usize, dark: bool) {
        self.dark[y * self.size + x] = dark;
        self.fixed[y * self.size + x] = true;
    }

    fn near(&mut self, x: isize, y: isize, dark: bool) {
        if x < 0 || y < 0 || x >= self.size as isize || y >= self.size as isize {
            return;
        }

        self.set(x as usize, y as usize, dark);
    }

    /// Everything a camera reads without being told where the message is: the
    /// three finders, the timing between them, the alignment patterns, the
    /// version of a large symbol, and where the description goes.
    fn functions(&mut self, version: usize, ecc: Ecc) {
        let size = self.size;

        for at in 0..size {
            self.set(6, at, at % 2 == 0);
            self.set(at, 6, at % 2 == 0);
        }

        for (x, y) in [(3, 3), (size as isize - 4, 3), (3, size as isize - 4)] {
            self.finder(x, y);
        }

        let align = ALIGN[version - 1];

        for (down, y) in align.iter().enumerate() {
            for (across, x) in align.iter().enumerate() {
                // The three corners are where the finders already stand.
                let corner = (down == 0 && (across == 0 || across == align.len() - 1))
                    || (down == align.len() - 1 && across == 0);

                if !corner {
                    self.alignment(*x, *y);
                }
            }
        }

        // A symbol of version 7 and up says which version it is, twice.
        if version >= 7 {
            let bits = version_bits(version as u32);

            for at in 0..18 {
                let dark = (bits >> at) & 1 != 0;
                let (x, y) = (size - 11 + at % 3, at / 3);

                self.set(x, y, dark);
                self.set(y, x, dark);
            }
        }

        // The description's own modules are placed before a mask is chosen:
        // they are the format's, and the message never reaches them.
        self.format(ecc, 0);
    }

    /// One of the three squares a camera finds a symbol by: a dark ring, a
    /// light ring inside it, and a dark centre.
    fn finder(&mut self, x: isize, y: isize) {
        for dy in -4isize..=4 {
            for dx in -4isize..=4 {
                let reach = dx.abs().max(dy.abs());

                self.near(x + dx, y + dy, reach != 2 && reach != 4);
            }
        }
    }

    fn alignment(&mut self, x: usize, y: usize) {
        for dy in -2isize..=2 {
            for dx in -2isize..=2 {
                let reach = dx.abs().max(dy.abs());

                self.near(x as isize + dx, y as isize + dy, reach != 1);
            }
        }
    }

    /// The symbol's own description, in both places a reader looks for it:
    /// which level corrects it, and which mask it was drawn with.
    fn format(&mut self, ecc: Ecc, mask: usize) {
        let data = ecc.bits() << 3 | mask as u32;
        let mut rest = data;

        for _ in 0..10 {
            rest = (rest << 1) ^ ((rest >> 9) * 0x537);
        }

        let bits = (data << 10 | rest) ^ 0x5412;
        let size = self.size;
        let at = |bit: usize| (bits >> bit) & 1 != 0;

        for bit in 0..=5 {
            self.set(8, bit, at(bit));
        }

        self.set(8, 7, at(6));
        self.set(8, 8, at(7));
        self.set(7, 8, at(8));

        for bit in 9..15 {
            self.set(14 - bit, 8, at(bit));
        }

        for bit in 0..8 {
            self.set(size - 1 - bit, 8, at(bit));
        }

        for bit in 8..15 {
            self.set(8, size - 15 + bit, at(bit));
        }

        // The one module that is always dark, beside the top-left finder:
        // a reader knows a symbol is the right way up by it.
        self.set(8, size - 8, true);
    }

    /// The message, in the two columns at a time a symbol is filled by:
    /// upward, then down, then up again, around the column that is the
    /// timing's.
    fn place(&mut self, words: &[u8]) {
        let size = self.size as isize;
        let mut at = 0;
        let mut right = size - 1;

        while right >= 1 {
            let column = if right == 6 { 5 } else { right };
            let up = (column + 1) & 2 == 0;

            for step in 0..size {
                for across in 0..2 {
                    let (x, y) = (column - across, if up { size - 1 - step } else { step });
                    let (x, y) = (x as usize, y as usize);

                    if self.fixed[y * self.size + x] {
                        continue;
                    }

                    // A symbol has more modules than words: what is left over
                    // is light, which is what it already is.
                    let dark = words
                        .get(at / 8)
                        .is_some_and(|word| (word >> (7 - at % 8)) & 1 != 0);

                    if dark {
                        self.dark[y * self.size + x] = true;
                    }

                    at += 1;
                }
            }

            // Past the column the pair ended on, not past the one the count
            // was at: the pair that skips the timing column is one of them.
            right = column - 2;
        }
    }

    /// The mask that leaves the fewest shapes a camera's grid could latch
    /// onto. Any of the eight reads; the standard's four rules pick the one
    /// that reads most easily.
    fn cheapest(&self) -> usize {
        let mut best = (usize::MAX, 0);

        for mask in 0..8 {
            let mut tried = Self {
                size: self.size,
                dark: self.dark.clone(),
                fixed: self.fixed.clone(),
            };

            tried.turn(mask);

            let price = tried.penalty();

            if price < best.0 {
                best = (price, mask);
            }
        }

        best.1
    }

    /// Turns every module the mask names over, and none of the format's.
    fn turn(&mut self, mask: usize) {
        for y in 0..self.size {
            for x in 0..self.size {
                let at = y * self.size + x;

                if !self.fixed[at] && turned(mask, x, y) {
                    self.dark[at] = !self.dark[at];
                }
            }
        }
    }

    /// The four things the standard counts against a symbol: runs of one
    /// colour, blocks of it, the shape a finder has, and how far the dark
    /// half is from half.
    fn penalty(&self) -> usize {
        let size = self.size;
        let mut price = 0;

        for y in 0..size {
            let mut run = 1;

            for x in 1..size {
                if self.dark[y * size + x] == self.dark[y * size + x - 1] {
                    run += 1;
                } else {
                    price += run_price(run);
                    run = 1;
                }
            }

            price += run_price(run);
        }

        for x in 0..size {
            let mut run = 1;

            for y in 1..size {
                if self.dark[y * size + x] == self.dark[(y - 1) * size + x] {
                    run += 1;
                } else {
                    price += run_price(run);
                    run = 1;
                }
            }

            price += run_price(run);
        }

        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let first = self.dark[y * size + x];

                if self.dark[y * size + x + 1] == first
                    && self.dark[(y + 1) * size + x] == first
                    && self.dark[(y + 1) * size + x + 1] == first
                {
                    price += 3;
                }
            }
        }

        // A finder's own shape, found in the message: a reader may take it
        // for one.
        for y in 0..size {
            for x in 0..size.saturating_sub(10) {
                let across: Vec<bool> = (0..11).map(|at| self.dark[y * size + x + at]).collect();
                let down: Vec<bool> = (0..11).map(|at| self.dark[(x + at) * size + y]).collect();

                for line in [&across, &down] {
                    if finder_shaped(line) {
                        price += 40;
                    }
                }
            }
        }

        let dark = self.dark.iter().filter(|dark| **dark).count();
        let share = dark * 200 / (size * size);

        price + share.abs_diff(100) / 5 * 10
    }
}

/// What a run of one colour costs: nothing until five modules, then three,
/// and one more for each past it.
fn run_price(run: usize) -> usize {
    if run < 5 { 0 } else { 3 + (run - 5) }
}

/// Whether eleven modules read as a finder with its quiet zone: the one
/// shape a camera is looking for.
fn finder_shaped(line: &[bool]) -> bool {
    let edge = [true, false, true, true, true, false, true];

    (line[0..7] == edge && line[7..11].iter().all(|dark| !*dark))
        || (line[4..11] == edge && line[0..4].iter().all(|dark| !*dark))
}

/// Which of the eight masks turns the module at column `x`, row `y`.
fn turned(mask: usize, x: usize, y: usize) -> bool {
    let low = x * y % 3;

    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (x / 3 + y / 2).is_multiple_of(2),
        5 => x * y % 2 + low == 0,
        6 => (x * y % 2 + low).is_multiple_of(2),
        _ => ((x + y) % 2 + low).is_multiple_of(2),
    }
}

/// The bits a symbol of version 7 and up carries to name itself.
fn version_bits(version: u32) -> u32 {
    let mut rest = version;

    for _ in 0..12 {
        rest = (rest << 1) ^ ((rest >> 11) * 0x1f25);
    }

    version << 12 | rest
}

/// The generator polynomial of `degree` correcting words: the product of
/// (x - α^i) for the first `degree` powers, highest coefficient first.
fn divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];

    result[degree - 1] = 1;

    let mut root = 1u8;

    for _ in 0..degree {
        for at in 0..degree {
            result[at] = mul(result[at], root);

            if at + 1 < degree {
                result[at] ^= result[at + 1];
            }
        }

        root = mul(root, 2);
    }

    result
}

/// The correcting words of `data`: the remainder of it, shifted by their
/// count, divided by the generator.
fn remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];

    for byte in data {
        let factor = byte ^ result[0];

        result.remove(0);
        result.push(0);

        for (at, coefficient) in divisor.iter().enumerate() {
            result[at] ^= mul(*coefficient, factor);
        }
    }

    result
}

/// The product of two elements of GF(256), under the polynomial the
/// standard's symbols are drawn over.
fn mul(left: u8, right: u8) -> u8 {
    let (mut left, mut right, mut product) = (left, right, 0u8);

    for _ in 0..8 {
        if right & 1 != 0 {
            product ^= left;
        }

        let high = left & 0x80;

        left <<= 1;
        if high != 0 {
            left ^= 0x1d;
        }
        right >>= 1;
    }

    product
}

/// The terminal a code is drawn on.
pub(super) struct Room {
    pub(super) columns: usize,
    pub(super) rows: usize,
}

impl Room {
    /// What this terminal has, or `None` where standard error is no
    /// terminal, or one that will not say.
    pub(super) fn measure() -> Option<Self> {
        // SAFETY: a winsize is integers all through, and every one of them is
        // written by the ioctl below before any is read.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };

        // SAFETY: TIOCGWINSZ fills the winsize it is handed or fails, and
        // reads nothing else.
        let asked =
            unsafe { libc::ioctl(std::io::stderr().as_raw_fd(), libc::TIOCGWINSZ, &mut size) };

        (asked == 0 && size.ws_col > 0 && size.ws_row > 0).then_some(Self {
            columns: usize::from(size.ws_col),
            rows: usize::from(size.ws_row),
        })
    }
}

/// Draws `url` as a QR code on `out`: whether it was drawn whole. A code
/// that does not fit is not drawn at all — a clipped one scans as a
/// different address, which is worse than none.
pub(super) fn draw(out: &mut impl Write, url: &str, room: &Room) -> io::Result<bool> {
    let Some(code) = Qr::smallest(url.as_bytes()) else {
        return Ok(false);
    };

    let side = code.size() + QUIET * 2;
    let lines = side.div_ceil(2);

    // Two columns and two rows to spare: a code against the terminal's edge
    // is one whose finders may be scrolled out of sight.
    if room.columns < side + 2 || room.rows < lines + 2 {
        return Ok(false);
    }

    let module = |x: usize, y: usize| {
        let (x, y) = (x.wrapping_sub(QUIET), y.wrapping_sub(QUIET));

        x < code.size() && y < code.size() && code.dark(x, y)
    };

    for line in 0..lines {
        write!(out, "{INK}")?;

        for x in 0..side {
            let cell = match (module(x, line * 2), module(x, line * 2 + 1)) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            };

            write!(out, "{cell}")?;
        }

        writeln!(out, "{PLAIN}")?;
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message of `text` and the level it is written at, split into the
    /// blocks a symbol carries, each block whole: what a reader rebuilds
    /// before it checks it.
    fn blocks_of(text: &str, ecc: Ecc) -> (usize, usize, Vec<Vec<u8>>) {
        let version = (1..=10)
            .find(|version| {
                data_words(*version, ecc) * 8 >= 4 + count_bits(*version) + text.len() * 8
            })
            .expect("a version");
        let message = message(text.as_bytes(), version, ecc);
        let (ec, count) = ecc.shape(version);
        let short = message.len() / count;
        let long = message.len() % count;
        let mut split = Vec::new();
        let mut at = 0;

        for block in 0..count {
            let length = short + usize::from(block >= count - long);
            let data = &message[at..at + length];

            at += length;
            split.push(
                data.iter()
                    .copied()
                    .chain(remainder(data, &divisor(ec)))
                    .collect(),
            );
        }

        (version, ec, split)
    }

    /// The generator the standard states, for the degrees that carry a byte
    /// count this symbol uses: the field, its primitive element, and the power
    /// its roots start at, all at once. A wrong one of any of the three is a
    /// symbol that reads as nothing.
    #[test]
    fn the_generator_is_the_one_the_standard_states() {
        assert_eq!(divisor(7), [127, 122, 154, 164, 11, 68, 117]);
        assert_eq!(
            divisor(10),
            [216, 194, 159, 111, 199, 94, 95, 113, 157, 193]
        );
        assert_eq!(
            divisor(15),
            [
                29, 196, 111, 163, 112, 74, 10, 105, 105, 139, 132, 151, 32, 134, 26
            ]
        );

        // The same, as the standard's table prints it: the exponent of two
        // each coefficient is. The roots begin at two to the zero, which is
        // what makes the first coefficient this one.
        let stated = [251u32, 67, 46, 61, 118, 70, 64, 94, 32, 45];

        for (coefficient, exponent) in divisor(10).iter().zip(stated) {
            assert_eq!(*coefficient, power(exponent), "α^{exponent}");
        }
    }

    /// Two raised to `exponent`, in this field.
    fn power(exponent: u32) -> u8 {
        let mut value = 1u8;

        for _ in 0..exponent {
            value = mul(value, 2);
        }

        value
    }

    /// A codeword is its data and its correcting words as one polynomial, and
    /// every root of the generator is a root of it: what a reader checks
    /// before it trusts a word of one.
    #[test]
    fn a_codeword_divides_by_its_generator() {
        for degree in [7, 10, 15] {
            let data: Vec<u8> = (0..30u8).map(|byte| byte.wrapping_mul(37) ^ 0x5a).collect();
            let generator = divisor(degree);
            let words: Vec<u8> = data
                .iter()
                .copied()
                .chain(remainder(&data, &generator))
                .collect();

            for root in 0..degree {
                let at = power(root as u32);
                let mut sum = 0u8;

                for word in &words {
                    sum = mul(sum, at) ^ word;
                }

                assert_eq!(sum, 0, "degree {degree}, root α^{root}");
            }
        }
    }

    #[test]
    fn the_description_a_symbol_carries_is_the_one_the_standard_states() {
        // No data and no mask is the constant every reader knows.
        assert_eq!(described(Ecc::Medium, 0), 0x5412);
        assert_eq!(described(Ecc::Low, 0), 0x77c4);
        assert_eq!(version_bits(7), 0x07c94);

        let (version, _, _) = blocks_of("https://lh.example.com/pair/abc", Ecc::Low);
        let mut symbol = Matrix::new(version);

        symbol.functions(version, Ecc::Low);
        symbol.turn(0);
        symbol.format(Ecc::Low, 5);

        assert_eq!(read_description(&symbol), (Ecc::Low.bits(), 5));
    }

    fn described(ecc: Ecc, mask: usize) -> u32 {
        let data = ecc.bits() << 3 | mask as u32;
        let mut rest = data;

        for _ in 0..10 {
            rest = (rest << 1) ^ ((rest >> 9) * 0x537);
        }

        (data << 10 | rest) ^ 0x5412
    }

    /// The level and the mask, read from the copy of the description beside
    /// the top-left finder.
    fn read_description(symbol: &Matrix) -> (u32, usize) {
        let dark = |x: usize, y: usize| symbol.dark[y * symbol.size + x];
        let mut bits = 0u32;

        for bit in 0..=5 {
            bits |= u32::from(dark(8, bit)) << bit;
        }

        bits |= u32::from(dark(8, 7)) << 6;
        bits |= u32::from(dark(8, 8)) << 7;
        bits |= u32::from(dark(7, 8)) << 8;

        for bit in 9..15 {
            bits |= u32::from(dark(14 - bit, 8)) << bit;
        }

        let bits = bits ^ 0x5412;

        (bits >> 13 & 3, (bits >> 10 & 7) as usize)
    }

    /// Everything a finished symbol carries, read back out of its modules:
    /// the mask from its own description, the words from the two columns at
    /// a time they were placed in, and then each block checked. A placement,
    /// a mask or a description that is off is a symbol that does not scan,
    /// and this is what that looks like from the inside.
    #[test]
    fn what_a_symbol_carries_is_read_back_out_of_it() {
        for (text, ecc) in [
            (
                "https://lh.example.com/pair/8Kq2v0Yb3n1cR5tZ7xW4m",
                Ecc::Low,
            ),
            ("hi", Ecc::Medium),
        ] {
            let code = Qr::encode(text.as_bytes(), ecc).expect("a symbol");
            let size = code.size();
            let version = (size - 17) / 4;
            let (ec, count) = ecc.shape(version);
            let message = message(text.as_bytes(), version, ecc);
            let words = interleaved(&message, ec, count);

            let mut probe = Matrix::new(version);

            probe.functions(version, ecc);

            let mut described = Matrix {
                size,
                dark: code.dark.clone(),
                fixed: probe.fixed.clone(),
            };
            let (level, mask) = read_description(&described);

            assert_eq!(level, ecc.bits(), "{text}");

            // The message back out of the modules, in the order it went in.
            let mut read = Vec::new();
            let mut seen = 0;
            let mut right = size as isize - 1;

            while right >= 1 {
                let column = if right == 6 { 5 } else { right };
                let up = (column + 1) & 2 == 0;

                for step in 0..size as isize {
                    for across in 0..2 {
                        let (x, y) = (
                            column - across,
                            if up { size as isize - 1 - step } else { step },
                        );
                        let (x, y) = (x as usize, y as usize);

                        if probe.fixed[y * size + x] {
                            continue;
                        }

                        if seen % 8 == 0 {
                            read.push(0u8);
                        }

                        if code.dark(x, y) != turned(mask, x, y) {
                            let last = read.len() - 1;

                            read[last] |= 0x80 >> (seen % 8);
                        }
                        seen += 1;
                    }
                }

                right = column - 2;
            }

            read.truncate(words.len());
            assert_eq!(read, words, "{text}");

            // Each block of what it carries corrects to nothing, which is
            // what a reader checks before it trusts a word of it.
            described.fixed = probe.fixed.clone();

            for block in blocks_of(text, ecc).2 {
                for root in 0..ec {
                    let at = power(root as u32);
                    let mut sum = 0u8;

                    for word in &block {
                        sum = mul(sum, at) ^ word;
                    }

                    assert_eq!(sum, 0, "{text}, root α^{root}");
                }
            }
        }
    }

    #[test]
    fn a_symbol_is_a_square_with_the_three_squares_and_the_timing_a_reader_needs() {
        let code = Qr::encode(b"https://h.example/pair/abc", Ecc::Low).expect("a symbol");
        let size = code.size();

        assert_eq!((size - 17) % 4, 0);
        assert!((21..=57).contains(&size));

        for (x, y) in [(0, 0), (size - 7, 0), (0, size - 7)] {
            assert!(code.dark(x + 3, y + 3), "the centre of a finder");
            assert!(code.dark(x, y) && code.dark(x + 6, y + 6), "its ring");
            assert!(!code.dark(x + 1, y + 1), "the light ring inside it");
        }

        for line in 8..size - 8 {
            assert_eq!(
                code.dark(line, 6),
                line % 2 == 0,
                "the row between the finders"
            );
            assert_eq!(code.dark(6, line), line % 2 == 0, "the column between them");
        }

        assert!(code.dark(8, size - 8), "the one module always dark");
    }

    #[test]
    fn a_code_is_drawn_two_rows_a_line_and_not_at_all_where_it_does_not_fit() {
        let url = "https://lh.example.com/pair/8Kq2v0Yb3n1cR5tZ7xW4m";
        let room = Room {
            columns: 80,
            rows: 40,
        };
        let mut drawn = Vec::new();

        assert!(draw(&mut drawn, url, &room).unwrap());

        let drawn = String::from_utf8(drawn).unwrap();
        let lines: Vec<&str> = drawn.lines().collect();
        let side = Qr::smallest(url.as_bytes()).unwrap().size() + QUIET * 2;

        assert_eq!(lines.len(), side.div_ceil(2));
        assert!(lines[0].starts_with(INK));
        assert!(lines[0].ends_with(PLAIN));
        assert_eq!(
            lines[0].chars().count(),
            INK.chars().count() + side + PLAIN.chars().count()
        );
        assert!(drawn.contains('\u{2588}') && drawn.contains('\u{2580}'));
        assert!(!drawn.contains("None"));

        // A terminal too narrow or too short is given no code at all: a
        // clipped one scans as a different address.
        let mut out = Vec::new();
        let narrow = Room {
            columns: side + 1,
            rows: 40,
        };

        assert!(!draw(&mut out, url, &narrow).unwrap());
        assert!(out.is_empty());

        let short = Room {
            columns: 80,
            rows: side.div_ceil(2) + 1,
        };

        assert!(!draw(&mut out, url, &short).unwrap());
        assert!(out.is_empty());
    }

    #[test]
    fn more_than_a_version_ten_symbol_carries_is_no_symbol() {
        let most = data_words(10, Ecc::Low) - 3;

        assert!(Qr::encode(&vec![b'a'; most], Ecc::Low).is_some());
        assert!(Qr::encode(&vec![b'a'; most + 1], Ecc::Low).is_none());
        assert!(Qr::encode(&vec![b'a'; data_words(10, Ecc::Medium)], Ecc::Medium).is_none());
    }
}
