//! The deflate a PNG's image data is, read as far as a whole file needs:
//! that zlib's stream decodes to exactly the bytes IHDR describes, that every
//! scanline begins where it should, and that zlib's own check agrees.
//!
//! Nothing is decoded as pixels, and nothing is kept but the window a
//! back-reference reads: a stream that inflates past its bound stops there,
//! so a bomb costs what a photograph costs. Each byte is handed out as it is
//! made, so the one that begins a scanline is looked at where it appears.
const WINDOW: usize = 32 * 1024;
/// The longest code a Huffman tree may give a symbol.
const BITS: usize = 15;
/// The code lengths of a dynamic block, in the order they are written.
pub(super) const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];
pub(super) const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
pub(super) const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

pub(super) const CUT: &str = "its image data ends inside its stream";
pub(super) const CODES: &str = "its image data has codes that cannot be read";
pub(super) const MORE: &str = "its image data holds more than IHDR describes";
pub(super) const LESS: &str = "its image data holds less than IHDR describes";
const COPY: &str = "its image data copies from before its start";
pub(super) const ADLER: &str = "its image data fails zlib's own check";
pub(super) const TRAILING: &str = "its image data goes on past its stream";

/// Reads zlib's stream `bytes` to exactly `expected` bytes, handing each to
/// `each` as its place and its value. A place is where a scanline may begin.
pub(super) fn inflate(
    bytes: &[u8],
    expected: u64,
    mut each: impl FnMut(u64, u8) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let body = header(bytes)?;
    let mut bits = Bits {
        bytes: body,
        at: 0,
        bit: 0,
    };
    let mut out = Out {
        window: vec![0; WINDOW],
        len: 0,
        expected,
        a: 1,
        b: 0,
        held: 0,
        each: &mut each,
    };

    loop {
        let last = bits.bits(1)? == 1;
        match bits.bits(2)? {
            0 => stored(&mut bits, &mut out)?,
            1 => {
                let (literals, distances) = fixed();

                block(&mut bits, &literals, &distances, &mut out)?
            }
            2 => {
                let (literals, distances) = dynamic(&mut bits)?;

                block(&mut bits, &literals, &distances, &mut out)?
            }
            _ => return Err("its image data has a block that cannot be read"),
        }
        if last {
            break;
        }
    }

    if out.len != expected {
        return Err(LESS);
    }

    // zlib's own check of what came out, then nothing after it.
    bits.align();
    let mut sum = 0;
    for _ in 0..4 {
        sum = sum << 8 | bits.bits(8)?;
    }
    if sum != out.adler() {
        return Err(ADLER);
    }
    if bits.at != body.len() {
        return Err(TRAILING);
    }

    Ok(())
}

/// The deflate `bytes` holds, once zlib's header says it is deflate.
fn header(bytes: &[u8]) -> Result<&[u8], &'static str> {
    let [cmf, flg] = match bytes.get(..2) {
        Some(head) => [head[0], head[1]],
        None => return Err(CUT),
    };
    let method = cmf & 0x0f;
    let window = cmf >> 4;
    let check = (u16::from(cmf) << 8 | u16::from(flg)) % 31;

    if method != 8 || window > 7 || check != 0 || flg & 0x20 != 0 {
        return Err("its image data is not one zlib stream");
    }

    Ok(&bytes[2..])
}

/// Bits, the low bit of each byte first, as deflate writes them.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
    bit: u8,
}

impl Bits<'_> {
    fn bits(&mut self, count: u8) -> Result<u32, &'static str> {
        let mut value = 0;
        for at in 0..count {
            value |= self.bit()? << at;
        }

        Ok(value)
    }

    fn bit(&mut self) -> Result<u32, &'static str> {
        let byte = *self.bytes.get(self.at).ok_or(CUT)?;
        let value = u32::from(byte >> self.bit) & 1;

        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.at += 1;
        }

        Ok(value)
    }

    /// To the byte after the one read last: where a stored block's length
    /// and zlib's check begin.
    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.at += 1;
        }
    }
}

/// What a stream decodes to: the window its back-references read, how many
/// bytes it made, and zlib's running check of them.
struct Out<'a, F> {
    window: Vec<u8>,
    len: u64,
    expected: u64,
    a: u32,
    b: u32,
    held: u32,
    each: &'a mut F,
}

impl<F> Out<'_, F>
where
    F: FnMut(u64, u8) -> Result<(), &'static str>,
{
    fn put(&mut self, byte: u8) -> Result<(), &'static str> {
        if self.len == self.expected {
            return Err(MORE);
        }

        self.window[(self.len % WINDOW as u64) as usize] = byte;
        (self.each)(self.len, byte)?;
        self.len += 1;

        // 5552 bytes is the most an `a` and a `b` of 32 bits hold unreduced.
        self.a += u32::from(byte);
        self.b += self.a;
        self.held += 1;
        if self.held == 5552 {
            self.a %= 65521;
            self.b %= 65521;
            self.held = 0;
        }

        Ok(())
    }

    /// A match: `length` bytes from `distance` back, which may overlap the
    /// bytes it writes.
    fn copy(&mut self, length: u64, distance: u64) -> Result<(), &'static str> {
        if distance == 0 || distance > self.len {
            return Err(COPY);
        }
        for _ in 0..length {
            let from = (self.len - distance) % WINDOW as u64;
            let byte = self.window[from as usize];

            self.put(byte)?;
        }

        Ok(())
    }

    fn adler(&self) -> u32 {
        (self.b % 65521) << 16 | (self.a % 65521)
    }
}

/// A Huffman tree, as the count of each code length and the symbols those
/// lengths name in order: the canonical codes the format gives them.
struct Tree {
    counts: [u16; BITS + 1],
    symbols: Vec<u16>,
    /// The codes' bits no code claims: zero for a set that is whole.
    left: i32,
    /// The longest code the tree gives a symbol, zero for none.
    longest: usize,
}

impl Tree {
    fn new(lengths: &[u8]) -> Result<Self, &'static str> {
        let mut counts = [0u16; BITS + 1];
        for &length in lengths {
            counts[usize::from(length)] += 1;
        }

        // No length may name more codes than its bits hold.
        let mut left = 1i32;
        let mut longest = 0;
        for (bits, count) in (1..=BITS).zip(&counts[1..]) {
            left <<= 1;
            left -= i32::from(*count);
            if left < 0 {
                return Err(CODES);
            }
            if *count > 0 {
                longest = bits;
            }
        }

        let mut offsets = [0u16; BITS + 1];
        for length in 1..BITS {
            offsets[length + 1] = offsets[length] + counts[length];
        }

        let coded: u16 = counts[1..].iter().sum();
        let mut symbols = vec![0u16; usize::from(coded)];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length == 0 {
                continue;
            }
            let at = usize::from(offsets[usize::from(length)]);
            let slot = symbols.get_mut(at).ok_or(CODES)?;

            *slot = symbol as u16;
            offsets[usize::from(length)] += 1;
        }

        Ok(Self {
            counts,
            symbols,
            left,
            longest,
        })
    }

    /// Whether the codes fill their bits: every read finds one.
    fn whole(&self) -> bool {
        self.left == 0
    }

    /// Whether the tree is one code of one bit. Such a set is not whole, and
    /// it is the only one zlib reads anyway: nothing else can be written in
    /// it, so a block that names a distance reads no code it lacks.
    fn alone(&self) -> bool {
        self.longest == 1
    }

    /// Whether zlib would read this tree of a literal or a distance code.
    fn reads(&self) -> bool {
        self.whole() || self.alone()
    }

    /// Whether the tree names no code at all. A distance tree that names none
    /// is what a block that copies nothing writes: RFC 1951 §3.2.9, "one
    /// distance code of zero bits means that there are no distance codes used
    /// at all". zlib reads such a block and faults only on a distance that is
    /// actually read, which `decode` does.
    fn empty(&self) -> bool {
        self.longest == 0
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, &'static str> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;

        for length in 1..=BITS {
            code |= bits.bits(1)? as i32;
            let count = i32::from(self.counts[length]);
            if code - first < count {
                let at = usize::try_from(index + (code - first)).map_err(|_| CODES)?;

                return self.symbols.get(at).copied().ok_or(CODES);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }

        Err(CODES)
    }
}

/// A block that holds its bytes as they are, after its own length.
fn stored<F>(bits: &mut Bits, out: &mut Out<'_, F>) -> Result<(), &'static str>
where
    F: FnMut(u64, u8) -> Result<(), &'static str>,
{
    bits.align();

    let length = bits.bits(16)?;
    let check = bits.bits(16)?;
    if length != !check & 0xffff {
        return Err("its image data has a stored block of the wrong length");
    }
    for _ in 0..length {
        let byte = bits.bits(8)? as u8;

        out.put(byte)?;
    }

    Ok(())
}

/// The codes of one block, to its end-of-block code.
fn block<F>(
    bits: &mut Bits,
    literals: &Tree,
    distances: &Tree,
    out: &mut Out<'_, F>,
) -> Result<(), &'static str>
where
    F: FnMut(u64, u8) -> Result<(), &'static str>,
{
    loop {
        match literals.decode(bits)? {
            byte @ 0..=255 => out.put(byte as u8)?,
            256 => return Ok(()),
            symbol => {
                let code = usize::from(symbol - 257);
                let base = *LENGTH_BASE.get(code).ok_or(CODES)?;
                let length = u64::from(base) + u64::from(bits.bits(LENGTH_EXTRA[code])?);
                let distance = usize::from(distances.decode(bits)?);
                let base = *DIST_BASE.get(distance).ok_or(CODES)?;
                let distance = u64::from(base) + u64::from(bits.bits(DIST_EXTRA[distance])?);

                out.copy(length, distance)?;
            }
        }
    }
}

/// The trees a dynamic block writes for itself, its code lengths in a tree
/// of their own.
fn dynamic(bits: &mut Bits) -> Result<(Tree, Tree), &'static str> {
    let literals = bits.bits(5)? as usize + 257;
    let distances = bits.bits(5)? as usize + 1;
    let codes = bits.bits(4)? as usize + 4;
    if literals > 286 || distances > 30 {
        return Err(CODES);
    }

    let mut lengths = [0u8; 19];
    for &index in ORDER.iter().take(codes) {
        lengths[index] = bits.bits(3)? as u8;
    }
    let code_tree = Tree::new(&lengths)?;
    // The lengths are written in this tree, so every code read must find
    // one: zlib reads no code-length tree that is not whole.
    if !code_tree.whole() {
        return Err(CODES);
    }

    let mut lengths = vec![0u8; literals + distances];
    let mut at = 0;
    while at < lengths.len() {
        let (value, repeat) = match code_tree.decode(bits)? {
            16 => {
                let last = *lengths.get(at.checked_sub(1).ok_or(CODES)?).ok_or(CODES)?;

                (last, 3 + bits.bits(2)? as usize)
            }
            17 => (0, 3 + bits.bits(3)? as usize),
            18 => (0, 11 + bits.bits(7)? as usize),
            value if value < 16 => (value as u8, 1),
            _ => return Err(CODES),
        };
        let end = at.checked_add(repeat).ok_or(CODES)?;
        if end > lengths.len() {
            return Err(CODES);
        }
        for slot in &mut lengths[at..end] {
            *slot = value;
        }
        at = end;
    }

    // A block that cannot say it ended is a block that never does.
    if lengths[256] == 0 {
        return Err(CODES);
    }

    // zlib reads a code set that is not whole only where it is one code of
    // one bit, or no code at all where it is the distance tree; anything else
    // is a tree a stream could never have written. A literal tree names the
    // end of the block, so it is never empty.
    let literal = Tree::new(&lengths[..literals])?;
    let distance = Tree::new(&lengths[literals..])?;
    if !literal.reads() || !(distance.reads() || distance.empty()) {
        return Err(CODES);
    }

    Ok((literal, distance))
}

/// The trees every deflate reader has, for a block that names none.
fn fixed() -> (Tree, Tree) {
    let mut lengths = [0u8; 288];
    for (symbol, length) in lengths.iter_mut().enumerate() {
        *length = match symbol {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let distances = [5u8; 32];

    (
        Tree::new(&lengths).expect("the fixed tree is whole"),
        Tree::new(&distances).expect("the fixed tree is whole"),
    )
}
