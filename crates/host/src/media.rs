//! Files a model looks at: their type and size, read from their structure
//! alone. Nothing is decoded; converting and resizing are the shell's job.
//! The values are the portable core's; reading, hashing, and storing are the
//! host's.
mod inflate;

use lh_core::{
    media::{Kind, Media, names},
    value::Id,
};

use crate::file;

/// The file type `bytes` starts with, by its leading signature alone.
pub fn magic(bytes: &[u8]) -> Option<Kind> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Kind::Png)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(Kind::Jpeg)
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(Kind::Webp)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(Kind::Gif)
    } else if bytes.starts_with(b"%PDF-") {
        Some(Kind::Pdf)
    } else {
        None
    }
}

/// What `bytes` is, if it is a whole file of an `allowed` type; else why
/// not, as a sentence about `what` (`stdout`, or a path).
pub fn detect(bytes: &[u8], allowed: &[Kind], what: &str) -> Result<Media, String> {
    let takes = names(allowed);
    let Some(kind) = magic(bytes) else {
        return Err(format!("{what} is not {takes}: convert it"));
    };
    if !allowed.contains(&kind) {
        let name = kind.name();
        return Err(format!(
            "{what} is {name}; this model takes {takes}: convert it"
        ));
    }
    let pixels = match kind {
        Kind::Png => png(bytes).map(Some),
        Kind::Jpeg => jpeg(bytes).map(Some).map_err(String::from),
        Kind::Webp => webp(bytes).map(Some).map_err(String::from),
        Kind::Gif => gif(bytes).map(Some).map_err(String::from),
        Kind::Pdf => pdf(bytes).map(|()| None).map_err(String::from),
    }
    .map_err(|why| format!("{what} is not a whole {}: {why}", kind.name()))?;
    if pixels.is_some_and(|(width, height)| width == 0 || height == 0) {
        return Err(format!("{what} is a {} with no pixels", kind.name()));
    }
    let id = Id::of(&file::sha256(bytes));
    Media::new(kind, bytes.len(), pixels, id).map_err(|why| format!("{what}: {why}"))
}
fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    let b = bytes.get(at..at + 2)?;
    Some(u32::from(b[0]) << 8 | u32::from(b[1]))
}
fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
fn le(bytes: &[u8], at: usize, count: usize) -> Option<u32> {
    let b = bytes.get(at..at + count)?;
    Some(b.iter().rev().fold(0, |n, &b| n << 8 | u32::from(b)))
}

/// CRC-32, which every PNG chunk carries over its type and its data.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc = TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// The table CRC-32's polynomial makes.
static TABLE: [u32; 256] = table();

const fn table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut at = 0;
    while at < 256 {
        let mut crc = at as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = match crc & 1 {
                1 => 0xedb8_8320 ^ (crc >> 1),
                _ => crc >> 1,
            };
            bit += 1;
        }
        table[at] = crc;
        at += 1;
    }
    table
}

/// What IHDR says the image is, and what its data must then hold: each pass
/// of the image, as the byte stride of its scanlines and how many it has,
/// and every byte of them together.
struct Shape {
    width: u32,
    height: u32,
    passes: Vec<(u64, u64)>,
    bytes: u64,
}

/// The scanlines IHDR's fields describe: its bit depth and colour type as
/// one pixel's bits, its compression, filter and interlace as the ones a
/// decoder reads, and the image's passes.
fn shape(width: u32, height: u32, fields: &[u8]) -> Result<Shape, String> {
    let [depth, color, compression, filter, interlace] = match fields {
        [depth, color, compression, filter, interlace] => {
            [*depth, *color, *compression, *filter, *interlace]
        }
        _ => return Err("IHDR is not the thirteen bytes it is".into()),
    };
    let channels: u64 = match (color, depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1,
        (2, 8 | 16) => 3,
        (3, 1 | 2 | 4 | 8) => 1,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return Err("IHDR's colour type and bit depth do not go together".into()),
    };
    if compression != 0 {
        return Err("IHDR's compression is not zero".into());
    }
    if filter != 0 {
        return Err("IHDR's filter is not zero".into());
    }
    // The first x and y of each pass, and how far apart its pixels are.
    let passes: &[(u32, u32, u32, u32)] = match interlace {
        0 => &[(0, 0, 1, 1)],
        1 => &[
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ],
        _ => return Err("IHDR's interlace is neither 0 nor 1".into()),
    };

    let bits = u64::from(depth) * channels;
    let too_much = || "IHDR's size and depth describe more than a file holds".to_owned();
    let mut lines = Vec::with_capacity(passes.len());
    let mut bytes = 0u64;

    for &(x, y, dx, dy) in passes {
        let across = u64::from(width.saturating_sub(x)).div_ceil(u64::from(dx));
        let down = u64::from(height.saturating_sub(y)).div_ceil(u64::from(dy));
        // A pass with no pixels has no scanlines; the one pass of an image
        // that is not interlaced keeps the one of a row that holds no pixels.
        if across == 0 && interlace == 1 {
            continue;
        }
        let stride = (across * bits).div_ceil(8) + 1;
        let held = stride.checked_mul(down).ok_or_else(too_much)?;
        bytes = bytes.checked_add(held).ok_or_else(too_much)?;
        lines.push((stride, down));
    }

    Ok(Shape {
        width,
        height,
        passes: lines,
        bytes,
    })
}

/// Each scanline begins with its filter byte, which says how its row was
/// coded: 0 to 4, and never another.
struct Filters<'a> {
    passes: &'a [(u64, u64)],
    at: usize,
    start: u64,
}

impl Filters<'_> {
    fn check(&mut self, place: u64, byte: u8) -> Result<(), &'static str> {
        while let Some(&(stride, rows)) = self.passes.get(self.at) {
            let end = self.start + stride * rows;
            if place < end {
                return match (place - self.start).is_multiple_of(stride) && byte > 4 {
                    true => Err("a scanline's filter byte is not one of 0 to 4"),
                    false => Ok(()),
                };
            }
            self.start = end;
            self.at += 1;
        }

        Ok(())
    }
}

/// Chunks from IHDR to IEND, each whole: its CRC over its type and data, its
/// IHDR the fields a decoder reads, and its image data one zlib stream of
/// exactly the bytes those scanlines hold, each beginning with its filter.
/// Data after IEND is allowed, as for JPEG. APNG is refused.
fn png(bytes: &[u8]) -> Result<(u32, u32), String> {
    let cut = "it ends before its last chunk";
    let mut at = 8;
    let mut whole: Option<Shape> = None;
    let mut data = false;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    loop {
        let length = be32(bytes, at).ok_or(cut)? as usize;
        let kind = bytes.get(at + 4..at + 8).ok_or(cut)?;
        let end = (at + 12).checked_add(length).ok_or(cut)?;
        if length > 0x7fff_ffff || end > bytes.len() {
            return Err(cut.into());
        }
        if crc32(&bytes[at + 4..end - 4]) != be32(bytes, end - 4).ok_or(cut)? {
            return Err(match kind.iter().all(u8::is_ascii_alphabetic) {
                true => format!("chunk {} fails its CRC", String::from_utf8_lossy(kind)),
                false => "a chunk fails its CRC".into(),
            });
        }
        match (kind, whole.is_some()) {
            (b"IHDR", false) if length == 13 => {
                let width = be32(bytes, at + 8).ok_or(cut)?;
                let height = be32(bytes, at + 12).ok_or(cut)?;
                let fields = bytes.get(at + 16..at + 21).ok_or(cut)?;

                whole = Some(shape(width, height, fields)?);
            }
            (_, false) => return Err("it does not start with IHDR".into()),
            (b"IHDR", _) => return Err("it has two IHDR chunks".into()),
            (b"acTL", _) => return Err("it is animated; send one frame".into()),
            (b"IDAT", _) => {
                data = true;
                spans.push((at + 8, end - 4));
            }
            (b"IEND", true) if data => {
                let shape = whole.expect("checked above");
                // One stream, cut across the chunks: one chunk of it is the
                // whole of it, and no copy.
                let mut joined = Vec::new();
                let image = match spans.as_slice() {
                    [one] => bytes.get(one.0..one.1).ok_or(cut)?,
                    spans => {
                        for (from, to) in spans {
                            joined.extend_from_slice(bytes.get(*from..*to).ok_or(cut)?);
                        }
                        &joined
                    }
                };
                let mut filters = Filters {
                    passes: &shape.passes,
                    at: 0,
                    start: 0,
                };

                inflate::inflate(image, shape.bytes, |place, byte| filters.check(place, byte))
                    .map_err(str::to_owned)?;

                return Ok((shape.width, shape.height));
            }
            (b"IEND", _) => return Err("it has no image data".into()),
            _ => {}
        }
        at = end;
    }
}

/// Segments to the first scan, then its data, through any later segments,
/// to the end marker. Data after it, such as a camera's, is allowed.
fn jpeg(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let cut = "it ends before its end marker";
    let mut at = 2;
    let mut size = None;
    let mut scanned = false;
    loop {
        if *bytes.get(at).ok_or(cut)? != 0xff {
            return Err("a segment does not start with a marker");
        }
        // Fill bytes may come before a marker.
        while bytes.get(at + 1) == Some(&0xff) {
            at += 1;
        }
        let marker = *bytes.get(at + 1).ok_or(cut)?;
        at += 2;
        match marker {
            0xd9 if scanned => return size.ok_or(cut),
            0xd9 => return Err("it has no scan"),
            0xd8 | 0x00 => return Err("a marker is out of place"),
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = be16(bytes, at).ok_or(cut)? as usize;
        if length < 2 || at + length > bytes.len() {
            return Err(cut);
        }
        let sof = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
        if sof && size.is_none() {
            // Its frame header: the precision, the size, and the parts after
            // them, each with the blocks it samples by and its own table.
            let short = "its frame header is too short";
            let parts = match length {
                8.. => usize::from(*bytes.get(at + 7).ok_or(cut)?),
                _ => return Err(short),
            };
            let precision = *bytes.get(at + 2).ok_or(cut)?;
            if !(1..=4).contains(&parts) || length != 8 + 3 * parts {
                return Err("its frame header is not the length it says");
            }
            if !(1..=16).contains(&precision) {
                return Err("its frame header's precision is not one at all");
            }
            let mut sampled = 0;
            for part in 0..parts {
                let factor = *bytes.get(at + 9 + 3 * part).ok_or(cut)?;
                let (across, down) = (factor >> 4, factor & 15);
                if !(1..=4).contains(&across) || !(1..=4).contains(&down) {
                    return Err("a part of its frame samples too widely");
                }
                sampled += usize::from(across) * usize::from(down);
            }
            if sampled > 10 {
                return Err("its frame samples more than ten blocks at once");
            }
            let height = be16(bytes, at + 3).ok_or(cut)?;

            size = Some((be16(bytes, at + 5).ok_or(cut)?, height));
        }
        at += length;
        if marker != 0xda {
            continue;
        }
        if size.is_none() {
            return Err("a scan comes before the frame header");
        }
        scanned = true;
        // Entropy data: a 0xFF byte is stuffing, a restart, fill, or the
        // next marker.
        loop {
            let next = bytes.get(at..).ok_or(cut)?.iter().position(|&b| b == 0xff);
            at += next.ok_or(cut)?;
            match *bytes.get(at + 1).ok_or(cut)? {
                0x00 | 0xd0..=0xd7 => at += 2,
                0xff => at += 1,
                0xd9 => return size.ok_or(cut),
                _ => break,
            }
        }
    }
}

/// A RIFF file of exactly its stated length; the size from its first chunk.
/// Animation is refused, as is a header that names none.
fn webp(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let cut = "its length is not the one its header gives";
    let length = le(bytes, 4, 4).ok_or(cut)? as usize;
    if length.checked_add(8) != Some(bytes.len()) {
        return Err(cut);
    }
    let mut at = 12;
    let mut size = None;
    let mut data = false;
    while at < bytes.len() {
        let kind = bytes.get(at..at + 4).ok_or(cut)?;
        let length = le(bytes, at + 4, 4).ok_or(cut)? as usize;
        let chunk = bytes.get(at + 8..at + 8 + length).ok_or(cut)?;
        let bad = "its first chunk is damaged";
        match (kind, size) {
            (b"VP8 ", None) => {
                // Its frame tag: a still image is a key frame that is shown,
                // and its first partition is inside the chunk.
                let tag = le(chunk, 0, 3).filter(|_| chunk.len() >= 10).ok_or(bad)?;
                let partition = (tag >> 5) as usize;
                if chunk.get(3..6) != Some(b"\x9d\x01\x2a")
                    || (tag & 1) != 0
                    || (tag >> 1 & 7) > 3
                    || (tag >> 4 & 1) == 0
                    || partition > chunk.len() - 10
                {
                    return Err(bad);
                }
                let side = |at| le(chunk, at, 2).map(|n| n & 0x3fff).ok_or(bad);
                size = Some((side(6)?, side(8)?));
            }
            (b"VP8L", None) => {
                let bits = le(chunk, 1, 4).filter(|_| chunk[0] == 0x2f).ok_or(bad)?;
                if bits >> 29 != 0 {
                    return Err("its first chunk is of a version no file writes");
                }
                size = Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1));
            }
            (b"VP8X", None) => {
                let flags = *chunk.first().ok_or(bad)?;
                if (flags & 0x02) != 0 {
                    return Err("it is animated; send one frame");
                }
                if (flags & 0b1100_0001) != 0 {
                    return Err("its extended header sets flags no file sets");
                }
                let side = |at| le(chunk, at, 3).map(|n| n + 1).ok_or(bad);
                size = Some((side(4)?, side(7)?));
            }
            (b"ANIM" | b"ANMF", _) => return Err("it is animated; send one frame"),
            (_, None) => return Err("it does not start with an image chunk"),
            _ => {}
        }
        data |= kind == b"VP8 " || kind == b"VP8L";
        at += 8 + length + length % 2;
    }
    if at != bytes.len() {
        return Err(cut);
    }
    match size {
        Some(size) if data => Ok(size),
        _ => Err("it has no image data"),
    }
}

/// Blocks from the screen descriptor to the trailer. Data after it is
/// allowed. A second image is animation, refused: providers show only the
/// first frame.
fn gif(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let cut = "it ends before its trailer";
    let size = (le(bytes, 6, 2).ok_or(cut)?, le(bytes, 8, 2).ok_or(cut)?);
    // A color table's size, from a packed byte's flag and its low bits.
    let table = |packed: u8| match packed & 0x80 {
        0 => 0,
        _ => 3 << ((packed & 7) + 1),
    };
    let mut at = 13 + table(*bytes.get(10).ok_or(cut)?);
    let mut image = false;
    loop {
        match *bytes.get(at).ok_or(cut)? {
            0x3b if image => return Ok(size),
            0x3b => return Err("it has no image data"),
            0x21 => {
                let label = *bytes.get(at + 1).ok_or(cut)?;
                at += 2;
                // A control block says what it does in four bytes.
                if label == 0xf9 && *bytes.get(at).ok_or(cut)? != 4 {
                    return Err("its control block is not four bytes");
                }
            }
            0x2c if image => return Err("it is animated; send one frame"),
            0x2c => {
                image = true;
                // The descriptor, its color table, and the code size: an
                // image whose codes are none a decoder reads cannot be.
                let codes = at + 11 + table(*bytes.get(at + 9).ok_or(cut)?);
                match *bytes.get(codes - 1).ok_or(cut)? {
                    1..=8 => {}
                    _ => return Err("an image's code size is not one to eight"),
                }
                at = codes;
            }
            _ => return Err("a block does not start with a known byte"),
        }
        // Sub-blocks, each after its length, to an empty one.
        loop {
            let length = *bytes.get(at).ok_or(cut)? as usize;
            at += 1 + length;
            if length == 0 {
                break;
            }
        }
    }
}

/// A header at the start and an end marker near the end; nothing between is
/// read.
fn pdf(bytes: &[u8]) -> Result<(), &'static str> {
    let tail = &bytes[bytes.len().saturating_sub(1024)..];
    match tail.windows(5).any(|w| w == b"%%EOF") {
        true => Ok(()),
        false => Err("it has no end marker in its last 1 KiB"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::media::KINDS;
    use lh_testkit::{Rng, fuzz};

    /// CRC-32 written the long way. The check keeps a table, so what builds
    /// a file and what reads it cannot share one slip.
    fn crc_of(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = match crc & 1 {
                    1 => 0xedb8_8320 ^ (crc >> 1),
                    _ => crc >> 1,
                };
            }
        }
        !crc
    }

    fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let length = (data.len() as u32).to_be_bytes();
        let mut bytes = [&length[..], kind, data].concat();
        let crc = crc_of(&bytes[4..]);

        bytes.extend(crc.to_be_bytes());
        bytes
    }

    /// Bits, the low bit of each byte first, as deflate writes them.
    struct Writer {
        bytes: Vec<u8>,
        bit: u8,
    }

    impl Writer {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bit: 0,
            }
        }

        fn push(&mut self, bit: u32) {
            if self.bit == 0 {
                self.bytes.push(0);
            }
            let last = self.bytes.len() - 1;

            self.bytes[last] |= (bit as u8) << self.bit;
            self.bit = (self.bit + 1) % 8;
        }

        /// Bits as the extras of a length and a distance are written.
        fn bits(&mut self, value: u32, count: u8) {
            for at in 0..count {
                self.push(value >> at & 1);
            }
        }

        /// A code, most significant bit first, as Huffman codes are written.
        fn code(&mut self, value: u32, count: u8) {
            for at in (0..count).rev() {
                self.push(value >> at & 1);
            }
        }
    }

    /// A symbol in deflate's fixed codes: the ones every reader has.
    fn symbol(w: &mut Writer, symbol: u32) {
        let (code, count) = match symbol {
            0..=143 => (0x30 + symbol, 8),
            144..=255 => (0x190 + symbol - 144, 9),
            256..=279 => (symbol - 256, 7),
            _ => (0xc0 + symbol - 280, 8),
        };

        w.code(code, count);
    }

    /// A match of `length` bytes from one byte back.
    fn repeat(w: &mut Writer, length: u32) {
        let at = (0..29)
            .rev()
            .find(|at| u32::from(inflate::LENGTH_BASE[*at]) <= length)
            .expect("a length is three to 258");

        symbol(w, 257 + at as u32);
        w.bits(
            length - u32::from(inflate::LENGTH_BASE[at]),
            inflate::LENGTH_EXTRA[at],
        );
        w.code(0, 5);
    }

    /// Deflate of `data` in fixed codes: each byte as it comes, and a run of
    /// one byte as a match back to it.
    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut w = Writer::new();

        w.bits(1, 1);
        w.bits(1, 2);

        let mut at = 0;
        while at < data.len() {
            let byte = data[at];

            symbol(&mut w, u32::from(byte));
            at += 1;

            let run = data[at..]
                .iter()
                .take(258)
                .take_while(|next| **next == byte)
                .count();
            if run >= 3 {
                repeat(&mut w, run as u32);
                at += run;
            }
        }
        symbol(&mut w, 256);

        [&[0x78, 0x01][..], &w.bytes, &adler(data).to_be_bytes()].concat()
    }

    /// Deflate of `data` in stored blocks: no codes at all, its bytes.
    fn stored(data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x78, 0x01];
        let mut at = 0;
        loop {
            let piece = &data[at..(at + 0xffff).min(data.len())];

            at += piece.len();
            let last = at == data.len();
            let length = piece.len() as u16;

            bytes.push(u8::from(last));
            bytes.extend(length.to_le_bytes());
            bytes.extend((!length).to_le_bytes());
            bytes.extend(piece);
            if last {
                break;
            }
        }
        bytes.extend(adler(data).to_be_bytes());
        bytes
    }

    fn adler(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }

        b << 16 | a
    }

    /// What `stream` inflates to, and every place it is handed at.
    fn read(stream: &[u8], expected: u64) -> Result<(Vec<u8>, Vec<u64>), &'static str> {
        let mut out = Vec::new();
        let mut places = Vec::new();

        inflate::inflate(stream, expected, |place, byte| {
            places.push(place);
            out.push(byte);
            Ok(())
        })?;

        Ok((out, places))
    }

    /// The canonical codes a tree gives its symbols, as the numbers that
    /// write them: what a test writes in a tree it names itself.
    fn codes(lengths: &[u8]) -> Vec<(u32, u8)> {
        let mut counts = [0u32; 16];
        for &length in lengths {
            counts[usize::from(length)] += 1;
        }
        counts[0] = 0;

        let mut next = [0u32; 16];
        let mut code = 0;
        for bits in 1..16 {
            code = (code + counts[bits - 1]) << 1;
            next[bits] = code;
        }

        (lengths.iter())
            .map(|&length| match length {
                0 => (0, 0),
                _ => {
                    let at = &mut next[usize::from(length)];
                    let code = *at;

                    *at += 1;
                    (code, length)
                }
            })
            .collect()
    }

    /// A dynamic block of `literals` and `distances` codes whose code-length
    /// tree gives the 19 code-length symbols `lengths`: whatever `body`
    /// writes, it writes in that tree.
    fn dynamic(
        (literals, distances): (usize, usize),
        lengths: &[u8; 19],
        body: impl FnOnce(&mut Writer),
    ) -> Writer {
        let mut w = Writer::new();

        w.bits(1, 1);
        w.bits(2, 2);
        w.bits((literals - 257) as u32, 5);
        w.bits((distances - 1) as u32, 5);
        w.bits(15, 4);
        for &at in &inflate::ORDER {
            w.bits(u32::from(lengths[at]), 3);
        }
        body(&mut w);

        w
    }

    /// Writes `values` in the code-length tree `lengths` names.
    fn write(w: &mut Writer, lengths: &[u8; 19], values: &[u8]) {
        let codes = codes(lengths);

        for &value in values {
            let (code, bits) = codes[usize::from(value)];
            assert!(bits > 0, "the tree cannot write {value}");
            w.code(code, bits);
        }
    }

    /// The zlib stream of the block `w` writes, whose bytes `data` are.
    fn stream(w: &Writer, data: &[u8]) -> Vec<u8> {
        [&[0x78, 0x01][..], &w.bytes, &adler(data).to_be_bytes()].concat()
    }

    /// A PNG of `width` by `height` whose IHDR holds `fields` and whose image
    /// data is the zlib `stream` it is given.
    fn shaped_stream(width: u32, height: u32, fields: [u8; 5], stream: &[u8]) -> Vec<u8> {
        let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &fields].concat();
        [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &header),
            &chunk(b"IDAT", stream),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }

    /// A PNG of `width` by `height` whose IHDR holds `fields` and whose image
    /// data is `image` deflated: whole but for what a test breaks.
    fn shaped(width: u32, height: u32, fields: [u8; 5], image: &[u8]) -> Vec<u8> {
        let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &fields].concat();
        [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &header),
            &chunk(b"tEXt", b"a\0b"),
            &chunk(b"IDAT", &deflate(image)),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }

    /// Rows of one filter byte and three bytes a pixel, all zero.
    fn rows(width: u32, height: u32) -> Vec<u8> {
        vec![0u8; 3 * width as usize * height as usize + height as usize]
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        shaped(width, height, [8, 2, 0, 0, 0], &rows(width, height))
    }

    /// The image data of an interlaced image, its passes in the order the
    /// format puts them: 262 bytes for nine by nine, 33 for three by three.
    fn passes(width: u32, height: u32) -> Vec<u8> {
        let passes = [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ];
        let mut image = Vec::new();

        for (x, y, dx, dy) in passes {
            let across = width.saturating_sub(x).div_ceil(dx);
            let down = height.saturating_sub(y).div_ceil(dy);

            if across == 0 || down == 0 {
                continue;
            }
            image.resize(image.len() + ((1 + 3 * across) * down) as usize, 0);
        }

        image
    }

    /// A zlib stream as zlib writes one, in its fixed codes.
    const FIXED: [u8; 75] = [
        0x78, 0xda, 0x63, 0x60, 0x64, 0x62, 0x66, 0x61, 0x65, 0x63, 0xe7, 0xe0, 0xe4, 0xe2, 0xe6,
        0xe1, 0xe5, 0xe3, 0x17, 0x10, 0x14, 0x12, 0x16, 0x11, 0x15, 0x13, 0x97, 0x90, 0x94, 0x92,
        0x96, 0x91, 0x95, 0x93, 0x57, 0x50, 0x54, 0x52, 0x56, 0x51, 0x55, 0x53, 0xd7, 0xd0, 0xd4,
        0xd2, 0xd6, 0xd1, 0xd5, 0xd3, 0x37, 0x30, 0x34, 0x32, 0x36, 0x31, 0x35, 0x33, 0xb7, 0xb0,
        0xb4, 0xb2, 0xb6, 0xb1, 0xb5, 0xb3, 0x67, 0x18, 0x60, 0xfd, 0x00, 0xe9, 0x09, 0x17, 0xa1,
    ];
    /// And in the codes a dynamic block names for itself: 40 bytes of three
    /// symbols, which are those.
    const DYNAMIC: [u8; 32] = [
        0x78, 0xda, 0x1d, 0x86, 0x31, 0x01, 0x00, 0x00, 0x0c, 0x82, 0x28, 0x40, 0x01, 0xfb, 0x07,
        0x9d, 0x0e, 0x38, 0x80, 0xa8, 0x48, 0xf0, 0x2d, 0x5b, 0x1c, 0x7d, 0x17, 0x1c, 0x1a, 0x90,
        0x01, 0x46,
    ];

    fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
        let length = (data.len() as u16 + 2).to_be_bytes();
        [&[0xff, marker][..], &length, data].concat()
    }
    /// A baseline or progressive JPEG with stuffing, restarts, and fill in
    /// its scans.
    fn jpeg(width: u16, height: u16, progressive: bool) -> Vec<u8> {
        let frame = [
            &[8][..],
            &height.to_be_bytes(),
            &width.to_be_bytes(),
            &[1, 1, 0x11, 0],
        ]
        .concat();
        let scan = [
            &segment(0xda, &[1, 1, 0, 0, 63, 0])[..],
            b"\x12\xff\x00\x34\xff\xd0\x56\xff\xff",
        ]
        .concat();
        let mut bytes = [
            &[0xff, 0xd8][..],
            &segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"),
            &segment(0xdb, &[0; 65]),
            &segment(if progressive { 0xc2 } else { 0xc0 }, &frame),
            &segment(0xc4, &[0; 20]),
            &scan,
        ]
        .concat();
        if progressive {
            bytes.extend(segment(0xc4, &[0; 20]));
            bytes.extend(&scan);
        }
        bytes.extend([0xff, 0xd9]);
        bytes
    }
    fn riff(chunks: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (kind, data) in chunks {
            body.extend(*kind);
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        [&b"RIFF"[..], &(body.len() as u32).to_le_bytes(), &body].concat()
    }
    /// A key frame that is shown, its first partition one byte long, in a
    /// chunk of `extra` bytes after the ten of the frame header.
    fn lossy(width: u16, height: u16, extra: &[u8]) -> Vec<u8> {
        [
            &[0x30, 0x00, 0x00, 0x9d, 0x01, 0x2a][..],
            &width.to_le_bytes(),
            &height.to_le_bytes(),
            extra,
        ]
        .concat()
    }
    /// A lossless, lossy, or extended WebP.
    fn webp(width: u32, height: u32, form: usize) -> Vec<u8> {
        let lossless = (width - 1) | (height - 1) << 14;
        let lossless = [&[0x2f][..], &lossless.to_le_bytes(), b"\x00\x11"].concat();
        let frame = lossy(width as u16, height as u16, &[0]);
        match form {
            0 => riff(&[(b"VP8L", lossless)]),
            1 => riff(&[(b"VP8 ", frame)]),
            _ => {
                let mut header = vec![0x10, 0, 0, 0];
                header.extend(&(width - 1).to_le_bytes()[..3]);
                header.extend(&(height - 1).to_le_bytes()[..3]);
                riff(&[
                    (b"VP8X", header),
                    (b"ALPH", vec![1, 2, 3]),
                    (b"VP8 ", frame),
                ])
            }
        }
    }
    /// Sub-blocks of `data`, then the empty one.
    fn blocks(data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for piece in data.chunks(255) {
            bytes.push(piece.len() as u8);
            bytes.extend(piece);
        }
        bytes.push(0);
        bytes
    }
    /// A GIF of `frames` images, with color tables if `tables`.
    fn gif(width: u16, height: u16, frames: usize, tables: bool) -> Vec<u8> {
        let packed = if tables { 0x81 } else { 0 };
        let table = vec![0; if tables { 12 } else { 0 }];
        let mut bytes = [
            &b"GIF89a"[..],
            &width.to_le_bytes(),
            &height.to_le_bytes(),
            &[packed, 0, 0],
            &table,
            b"\x21\xff",
            &blocks(b"NETSCAPE2.0\x01\x00\x00"),
        ]
        .concat();
        for _ in 0..frames {
            bytes.extend(b"\x21\xf9");
            bytes.extend(blocks(&[0, 10, 0, 0]));
            bytes.push(0x2c);
            bytes.extend([0; 4]);
            bytes.extend(width.to_le_bytes());
            bytes.extend(height.to_le_bytes());
            bytes.push(packed);
            bytes.extend(&table);
            bytes.push(2);
            bytes.extend(blocks(&[0x3b; 300]));
        }
        bytes.push(0x3b);
        bytes
    }
    /// A GIF of one image of two by two, and nothing else: its screen
    /// descriptor, its desk, a descriptor whose codes are `code` wide, and
    /// its trailer.
    fn least(before: &[u8], code: u8) -> Vec<u8> {
        [
            &b"GIF89a"[..],
            &[2, 0, 2, 0, 0, 0, 0],
            before,
            b"\x2c\x00\x00\x00\x00\x02\x00\x02\x00\x00",
            &[code],
            &blocks(&[0x00; 4]),
            b"\x3b",
        ]
        .concat()
    }
    /// A PDF: its header, a body, and the end marker last.
    fn pdf(body: usize) -> Vec<u8> {
        [&b"%PDF-1.7\n"[..], &vec![b'x'; body], b"\n%%EOF"].concat()
    }
    /// A valid file of each type, and its size.
    fn valid(rng: &mut Rng) -> (Vec<u8>, Kind, Option<(u32, u32)>) {
        let width = rng.range(1..=16383) as u32;
        let height = rng.range(1..=16383) as u32;
        let bytes = match rng.below(5) {
            3 => (
                gif(width as u16, height as u16, 1, rng.chance(50)),
                Kind::Gif,
            ),
            4 => return (pdf(rng.below(2000)), Kind::Pdf, None),
            0 => {
                // A PNG carries its pixels deflated: a small image keeps a
                // fuzz of them cheap, and its own size what it says it is.
                let (across, down) = (rng.range(1..=48) as u32, rng.range(1..=48) as u32);

                return (png(across, down), Kind::Png, Some((across, down)));
            }
            1 => (
                jpeg(width as u16, height as u16, rng.chance(50)),
                Kind::Jpeg,
            ),
            _ => (webp(width, height, rng.below(3)), Kind::Webp),
        };
        (bytes.0, bytes.1, Some((width, height)))
    }

    #[test]
    fn a_zlib_stream_reads_to_exactly_the_bytes_it_holds() {
        let counted: Vec<u8> = (0..192).map(|at| (at % 64) as u8).collect();
        assert_eq!(read(&FIXED, 192).unwrap().0, counted);

        let skewed: Vec<u8> = [
            0, 0, 26, 13, 13, 13, 0, 13, 0, 26, 0, 13, 0, 13, 0, 13, 0, 0, 0, 0,
        ]
        .into_iter()
        .chain([
            26, 0, 13, 0, 0, 13, 13, 13, 13, 13, 0, 0, 26, 13, 0, 26, 13, 0, 0, 0,
        ])
        .collect();
        assert_eq!(read(&DYNAMIC, 40).unwrap().0, skewed);

        let flat = stored(&[7u8; 300]);
        let (out, places) = read(&flat, 300).unwrap();
        assert_eq!(out, vec![7u8; 300]);
        assert_eq!(places.len(), 300);

        // A stream of exactly its own length: one byte more or less is not
        // the same image.
        assert_eq!(read(&FIXED, 191).unwrap_err(), inflate::MORE);
        assert_eq!(read(&FIXED, 193).unwrap_err(), inflate::LESS);
        // Its own check, and its end.
        let mut spoilt = FIXED;
        spoilt[74] ^= 1;
        assert_eq!(read(&spoilt, 192).unwrap_err(), inflate::ADLER);
        assert_eq!(read(&FIXED[..74], 192).unwrap_err(), inflate::CUT);
        assert_eq!(
            read(&[&FIXED[..], &[0]].concat(), 192).unwrap_err(),
            inflate::TRAILING
        );
        // A header zlib does not write.
        let mut wrong = FIXED;
        wrong[0] = 0x77;
        assert_eq!(
            read(&wrong, 192).unwrap_err(),
            "its image data is not one zlib stream"
        );
    }

    #[test]
    fn a_code_set_zlib_would_not_read_is_refused() {
        // Two literal codes of one bit and one distance code of one bit: the
        // last is not whole, and zlib reads it anyway, since nothing else can
        // be written in such a tree.
        let mut one = [0u8; 19];
        one[0] = 1;
        one[1] = 1;
        let w = dynamic((257, 1), &one, |w| {
            let mut lengths = [0u8; 258];
            lengths[65] = 1; // 'A'
            lengths[256] = 1; // the end of the block
            lengths[257] = 1; // the one distance
            write(w, &one, &lengths);
            w.code(0, 1); // 'A'
            w.code(1, 1); // the end
        });
        assert_eq!(read(&stream(&w, b"A"), 1).unwrap().0, b"A");

        // One literal code of one bit is read the same way: a block that says
        // nothing but that it ended.
        let w = dynamic((257, 1), &one, |w| {
            let mut lengths = [0u8; 258];
            lengths[256] = 1;
            lengths[257] = 1;
            write(w, &one, &lengths);
            w.code(0, 1); // the end
        });
        assert_eq!(read(&stream(&w, b""), 0).unwrap().0, b"");

        // A distance code two bits long is a set neither whole nor one code
        // of one bit: no stream could have written it, and zlib refuses it.
        let mut two = [0u8; 19];
        two[0] = 1;
        two[1] = 2;
        two[2] = 2;
        let w = dynamic((257, 1), &two, |w| {
            let mut lengths = [0u8; 258];
            lengths[65] = 1;
            lengths[256] = 1;
            lengths[257] = 2;
            write(w, &two, &lengths);
            w.code(0, 1);
            w.code(1, 1);
        });
        assert_eq!(read(&stream(&w, b"A"), 1).unwrap_err(), inflate::CODES);

        // A code-length tree of one code writes nothing: the block is refused
        // before a length is read in it.
        let mut alone = [0u8; 19];
        alone[0] = 1;
        let w = dynamic((257, 1), &alone, |_| {});
        assert_eq!(read(&stream(&w, b""), 0).unwrap_err(), inflate::CODES);
    }

    #[test]
    fn a_block_that_copies_nothing_names_no_distance_code() {
        // A block that copies nothing writes a distance tree of no code at
        // all, which zlib reads: RFC 1951 §3.2.9, "one distance code of zero
        // bits means that there are no distance codes used at all". One row
        // of one greyscale pixel: the filter, and the pixel.
        let mut lengths = [0u8; 258];
        lengths[0] = 2;
        lengths[65] = 2;
        lengths[256] = 1;
        let mut tree = [0u8; 19];
        tree[0] = 1;
        tree[1] = 2;
        tree[2] = 2;

        let w = dynamic((257, 1), &tree, |w| {
            write(w, &tree, &lengths);
            let literal = codes(&lengths[..257]);
            for symbol in [0usize, 65, 256] {
                let (code, bits) = literal[symbol];
                w.code(code, bits);
            }
        });
        let row = [0u8, 65];
        let image = stream(&w, &row);

        assert_eq!(read(&image, 2).unwrap().0, row);
        // A whole file of it is one any decoder reads, so this one does too.
        let png = shaped_stream(1, 1, [8, 0, 0, 0, 0], &image);
        let media = detect(&png, &KINDS, "stdout").unwrap();
        assert_eq!((media.kind(), media.pixels()), (Kind::Png, Some((1, 1))));

        // A distance read from a tree of none is refused, as zlib refuses it:
        // the block copies three bytes and names no distance to copy from.
        let mut lengths = [0u8; 259];
        lengths[256] = 1;
        lengths[257] = 1;
        let mut tree = [0u8; 19];
        tree[0] = 1;
        tree[1] = 1;
        let w = dynamic((258, 1), &tree, |w| {
            write(w, &tree, &lengths);
            let literal = codes(&lengths[..258]);
            let (code, bits) = literal[257];
            w.code(code, bits);
        });
        assert_eq!(read(&stream(&w, b""), 3).unwrap_err(), inflate::CODES);
    }

    #[test]
    fn whole_files_give_their_type_and_size() {
        fuzz!(300, |rng| {
            let (bytes, kind, pixels) = valid(rng);
            let media = detect(&bytes, &KINDS, "stdout").unwrap();
            assert_eq!((media.kind(), media.pixels()), (kind, pixels));
            assert_eq!((media.bytes(), media.sha256().len()), (bytes.len(), 64));
            assert_eq!(media.sha256(), lh_core::digest::hex(&file::sha256(&bytes)));
        });
        // A camera's data after the end, in a JPEG or a PNG.
        let tailed = [jpeg(4, 3, false), b"\xff\xd8MPF trailer".to_vec()].concat();
        assert_eq!(
            detect(&tailed, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            4
        );
        let tailed = [png(4, 3), b"trailer".to_vec()].concat();
        assert_eq!(
            detect(&tailed, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            4
        );
        // A segment between the last scan and the end marker.
        let mut late = jpeg(4, 3, false);
        late.splice(
            late.len() - 2..,
            [segment(0xfe, b"note"), vec![0xff, 0xd9]].concat(),
        );
        assert_eq!(
            detect(&late, &KINDS, "stdout").unwrap().pixels().unwrap().0,
            4
        );
        let media = detect(&png(1600, 900), &KINDS, "stdout").unwrap();
        assert_eq!(media.filename(), format!("{}.png", media.sha256()));
        assert_eq!(media.pixels(), Some((1600, 900)));
        // A document has no pixels, and its record leaves them out.
        let media = detect(&pdf(3000), &KINDS, "stdout").unwrap();
        assert_eq!(media.label(), "application/pdf, 3 KiB");
        assert_eq!(media.filename(), format!("{}.pdf", media.sha256()));
        let record = serde_json::to_value(&media).unwrap();
        assert!(record.get("width").is_none() && record["type"] == "application/pdf");
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), media);
        // An end marker more than 1 KiB before the end is not the end.
        let late = [pdf(10), vec![b'x'; 1024]].concat();
        assert!(detect(&late, &KINDS, "stdout").is_err());
    }

    #[test]
    fn a_png_is_whole_when_its_chunks_are() {
        let image = detect(&png(9, 4), &KINDS, "stdout").unwrap();
        assert_eq!(image.pixels(), Some((9, 4)));
        // A second and third IDAT go on with the first, as an encoder cuts
        // its one stream across them.
        let stream = deflate(&rows(6, 5));
        let (head, rest) = stream.split_at(4);
        let (middle, tail) = rest.split_at(rest.len() / 2);
        let header = [
            &6u32.to_be_bytes()[..],
            &5u32.to_be_bytes(),
            &[8, 2, 0, 0, 0],
        ]
        .concat();
        let split = [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &header),
            &chunk(b"IDAT", head),
            &chunk(b"IDAT", middle),
            &chunk(b"IDAT", tail),
            &chunk(b"IEND", b""),
        ]
        .concat();
        assert_eq!(
            detect(&split, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            6
        );
        // Its passes, for an interlaced image: nine by nine and three by
        // three, whose later passes hold no pixels.
        let nine = passes(9, 9);
        assert_eq!(nine.len(), 262);
        let whole = shaped(9, 9, [8, 2, 0, 0, 1], &nine);
        assert_eq!(
            detect(&whole, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            9
        );
        let three = passes(3, 3);
        assert_eq!(three.len(), 33);
        let whole = shaped(3, 3, [8, 2, 0, 0, 1], &three);
        assert_eq!(
            detect(&whole, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            3
        );
        let short = shaped(9, 9, [8, 2, 0, 0, 1], &nine[..nine.len() - 1]);
        assert_eq!(
            detect(&short, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole PNG: its image data holds less than IHDR describes"
        );
    }

    #[test]
    fn a_png_whose_crcs_are_wrong_is_not_whole() {
        // The shape of the image that stopped a session: 480 by 300 of
        // eight-bit RGB, its chunks whole but for a checksum.
        let incident = png(480, 300);
        assert!(incident.len() > 2000);
        assert_eq!(
            detect(&incident, &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            480
        );

        let mut at = 8;
        while at + 12 <= incident.len() {
            let length = be32(&incident, at).unwrap() as usize;
            let name = String::from_utf8(incident[at + 4..at + 8].to_vec()).unwrap();
            let mut broken = incident.clone();

            broken[at + 8 + length] ^= 0xff;
            assert_eq!(
                detect(&broken, &KINDS, "stdout").unwrap_err(),
                format!("stdout is not a whole PNG: chunk {name} fails its CRC"),
                "{name}"
            );
            if name == "IEND" {
                break;
            }
            at += 12 + length;
        }
    }

    #[test]
    fn a_png_that_holds_other_bytes_than_ihdr_says_is_not_whole() {
        // A bomb: the file is small, and the image data it inflates to is
        // megabytes.
        let bomb = shaped(1, 1, [8, 2, 0, 0, 0], &vec![0u8; 4 * 1024 * 1024]);
        assert!(bomb.len() < 64 * 1024);
        assert_eq!(
            detect(&bomb, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole PNG: its image data holds more than IHDR describes"
        );
        // And one row short of a whole image.
        let short = shaped(4, 3, [8, 2, 0, 0, 0], &rows(4, 2));
        assert_eq!(
            detect(&short, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole PNG: its image data holds less than IHDR describes"
        );
        // A scanline whose filter is not one a decoder reads.
        let mut image = rows(4, 3);

        image[13] = 5;
        let bad = shaped(4, 3, [8, 2, 0, 0, 0], &image);
        assert_eq!(
            detect(&bad, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole PNG: a scanline's filter byte is not one of 0 to 4"
        );
        // The row of four pixels is thirteen bytes: the last of them is a
        // pixel, not a filter.
        image[13] = 0;
        image[12] = 9;
        let fine = shaped(4, 3, [8, 2, 0, 0, 0], &image);
        assert!(detect(&fine, &KINDS, "stdout").is_ok());
    }

    #[test]
    fn a_png_whose_header_no_decoder_reads_is_not_whole() {
        let image = rows(1, 1);
        let cases = [
            (
                [1, 2, 0, 0, 0],
                "IHDR's colour type and bit depth do not go together",
            ),
            (
                [8, 1, 0, 0, 0],
                "IHDR's colour type and bit depth do not go together",
            ),
            (
                [16, 3, 0, 0, 0],
                "IHDR's colour type and bit depth do not go together",
            ),
            (
                [8, 7, 0, 0, 0],
                "IHDR's colour type and bit depth do not go together",
            ),
            ([8, 2, 1, 0, 0], "IHDR's compression is not zero"),
            ([8, 2, 0, 1, 0], "IHDR's filter is not zero"),
            ([8, 2, 0, 0, 2], "IHDR's interlace is neither 0 nor 1"),
        ];

        for (fields, why) in cases {
            let bad = shaped(1, 1, fields, &image);

            assert_eq!(
                detect(&bad, &KINDS, "stdout").unwrap_err(),
                format!("stdout is not a whole PNG: {why}"),
                "{fields:?}"
            );
        }
        // Every depth and colour type a decoder does read.
        for (fields, pixels) in [
            ([1, 0, 0, 0, 0], 1),
            ([2, 3, 0, 0, 0], 1),
            ([16, 4, 0, 0, 0], 4),
            ([16, 6, 0, 0, 0], 8),
        ] {
            let image = vec![0u8; 1 + pixels];

            assert!(
                detect(&shaped(1, 1, fields, &image), &KINDS, "stdout").is_ok(),
                "{fields:?}"
            );
        }
    }

    #[test]
    fn a_frame_header_or_a_block_of_the_wrong_shape_is_refused() {
        // A frame header that names two parts and holds one.
        let frame = [&[8][..], &[0, 4], &[0, 6], &[2, 1, 0x11, 0]].concat();
        let mislaid = [&[0xff, 0xd8][..], &segment(0xc0, &frame)].concat();
        assert_eq!(
            detect(&mislaid, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole JPEG: its frame header is not the length it says"
        );
        // A part that samples five blocks across.
        let frame = [&[8][..], &[0, 4], &[0, 6], &[1, 1, 0x55, 0]].concat();
        let wide = [
            &[0xff, 0xd8][..],
            &segment(0xc0, &frame),
            &segment(0xda, &[1, 1, 0, 0, 63, 0]),
            b"\x00\xff\xd9",
        ]
        .concat();
        assert_eq!(
            detect(&wide, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole JPEG: a part of its frame samples too widely"
        );
        // A control block that says it is not the four bytes it is.
        let control = least(b"\x21\xf9\x03\x00\x00\x00\x00", 2);
        assert_eq!(
            detect(&control, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole GIF: its control block is not four bytes"
        );
        // An image whose codes are more than eight bits wide.
        let codes = least(b"", 9);
        assert_eq!(
            detect(&codes, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole GIF: an image's code size is not one to eight"
        );
        assert_eq!(
            detect(&least(b"", 2), &KINDS, "stdout")
                .unwrap()
                .pixels()
                .unwrap()
                .0,
            2
        );
        // A frame whose first partition runs past its own chunk.
        let past = riff(&[(b"VP8 ", lossy(2, 2, &[]))]);
        assert_eq!(
            detect(&past, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole WebP: its first chunk is damaged"
        );
        // A lossless chunk of a version no file writes.
        let future = riff(&[(
            b"VP8L",
            [&[0x2f][..], &(1u32 << 29).to_le_bytes(), b"\x00\x11"].concat(),
        )]);
        assert_eq!(
            detect(&future, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole WebP: its first chunk is of a version no file writes"
        );
        // An animation behind a header that does not say it is one.
        let mut header = vec![0x10, 0, 0, 0];
        header.extend([9, 0, 0, 9, 0, 0]);
        let animated = riff(&[
            (b"VP8X", header),
            (b"ANIM", vec![0; 6]),
            (b"VP8 ", lossy(2, 2, &[0])),
        ]);
        assert_eq!(
            detect(&animated, &KINDS, "stdout").unwrap_err(),
            "stdout is not a whole WebP: it is animated; send one frame"
        );
    }

    #[test]
    fn every_cut_of_a_whole_file_is_refused() {
        fuzz!(30, |rng| {
            let (bytes, _, _) = valid(rng);
            for end in 0..bytes.len() {
                assert!(
                    detect(&bytes[..end], &KINDS, "stdout").is_err(),
                    "{end} of {}",
                    bytes.len()
                );
            }
        });
    }
    #[test]
    fn damaged_files_never_panic() {
        fuzz!(3000, |rng| {
            let (bytes, _, _) = valid(rng);
            let damaged = rng.mutate(&bytes);
            if let Ok(media) = detect(&damaged, &KINDS, "stdout") {
                assert_eq!(
                    media.sha256(),
                    lh_core::digest::hex(&file::sha256(&damaged))
                );
            }
            let _ = detect(&rng.bytes(64), &KINDS, "stdout");
        });
    }
    #[test]
    fn refusals_say_what_stdout_is_and_what_the_model_takes() {
        let cases: [(&[u8], &[Kind], &str); 9] = [
            (
                b"",
                &KINDS,
                "stdout is not PNG, JPEG, WebP, GIF, or PDF: convert it",
            ),
            (b"out.png\n", &[Kind::Png], "stdout is not PNG: convert it"),
            (
                b"GIF89a",
                &[Kind::Png, Kind::Jpeg],
                "stdout is GIF; this model takes PNG or JPEG: convert it",
            ),
            (
                &gif(2, 2, 2, false),
                &KINDS,
                "stdout is not a whole GIF: it is animated; send one frame",
            ),
            (
                &gif(2, 2, 0, true),
                &KINDS,
                "stdout is not a whole GIF: it has no image data",
            ),
            (
                &pdf(10)[..12],
                &KINDS,
                "stdout is not a whole PDF: it has no end marker in its last 1 KiB",
            ),
            (
                &png(2, 2),
                &[Kind::Jpeg],
                "stdout is PNG; this model takes JPEG: convert it",
            ),
            (&png(0, 2), &KINDS, "stdout is a PNG with no pixels"),
            (
                &riff(&[(b"VP8X", vec![2, 0, 0, 0, 0, 0, 0, 0, 0, 0])]),
                &KINDS,
                "stdout is not a whole WebP: it is animated; send one frame",
            ),
        ];
        for (bytes, allowed, why) in cases {
            assert_eq!(detect(bytes, allowed, "stdout").unwrap_err(), why);
        }
        let mut animated = png(2, 2);
        animated.splice(33..33, chunk(b"acTL", &[0; 8]));
        assert!(
            detect(&animated, &KINDS, "stdout")
                .unwrap_err()
                .ends_with("it is animated; send one frame")
        );
    }
}
