//! Files a model looks at: their type and size, read from their structure
//! alone. Nothing is decoded; converting and resizing are the shell's job.
use crate::{base64, file, text};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Bytes of one file: the most a 512 MiB request, the largest any provider
/// takes, can carry in base64.
pub const FILE_LIMIT: usize = 384 * 1024 * 1024;

/// A type of file lh can send.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Kind {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/webp")]
    Webp,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "application/pdf")]
    Pdf,
}
pub const KINDS: [Kind; 5] = [Kind::Png, Kind::Jpeg, Kind::Webp, Kind::Gif, Kind::Pdf];
impl Kind {
    /// Its MIME type, its name in a sentence, and its file extension.
    fn info(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Kind::Png => ("image/png", "PNG", "png"),
            Kind::Jpeg => ("image/jpeg", "JPEG", "jpg"),
            Kind::Webp => ("image/webp", "WebP", "webp"),
            Kind::Gif => ("image/gif", "GIF", "gif"),
            Kind::Pdf => ("application/pdf", "PDF", "pdf"),
        }
    }
    /// Whether it is an image, with a width and a height.
    pub fn pixels(self) -> bool {
        self != Kind::Pdf
    }
    pub fn mime(self) -> &'static str {
        self.info().0
    }
    pub fn name(self) -> &'static str {
        self.info().1
    }
    pub fn extension(self) -> &'static str {
        self.info().2
    }
}
/// Names in a list for a sentence: `PNG, JPEG, or WebP`.
pub fn names(kinds: &[Kind]) -> String {
    let names: Vec<_> = kinds.iter().map(|k| k.name()).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).into(),
        [two, last] => format!("{two} or {last}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
    }
}

/// Data URLs of a conversation's files, by SHA-256, each with the number of
/// places that still send it. The last place takes the URL itself, so a
/// request body holds each copy once.
#[derive(Default)]
pub struct Urls(HashMap<String, (String, usize)>);
impl Urls {
    /// Count one more place that sends `sha256`; false if it has no URL yet.
    pub fn again(&mut self, sha256: &str) -> bool {
        self.0.get_mut(sha256).map(|(_, uses)| *uses += 1).is_some()
    }
    pub fn insert(&mut self, sha256: String, url: String) {
        self.0.insert(sha256, (url, 1));
    }
    /// The URL for one place that sends `sha256`.
    pub fn take(&mut self, sha256: &str) -> String {
        let (url, uses) = self.0.get_mut(sha256).expect("each place was counted");
        *uses -= 1;
        if *uses > 0 {
            return url.clone();
        }
        self.0.remove(sha256).expect("present").0
    }
}

/// A file in the conversation, stored once in the session directory by its
/// hash.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Media {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub bytes: usize,
    /// Zero, and left out, for a document.
    #[serde(default, skip_serializing_if = "zero")]
    pub width: u32,
    #[serde(default, skip_serializing_if = "zero")]
    pub height: u32,
    /// Lowercase hex.
    pub sha256: String,
    /// The base name of a file the user attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}
fn zero(n: &u32) -> bool {
    *n == 0
}
impl Media {
    /// Its file in the session directory.
    pub fn file(&self) -> String {
        format!("media-{}.{}", self.sha256, self.kind.extension())
    }
    /// The name a provider gets with a document: the user's, else its file's.
    pub fn filename(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.file())
    }
    /// Store `bytes`, the file, in a session's directory.
    pub fn store(&self, dir: &file::Directory, bytes: &[u8]) -> crate::error::Result<()> {
        file::replace_with(dir, &self.file(), &[bytes])
    }
    /// `bytes`, its stored file, as a data URL.
    pub fn url(&self, bytes: &[u8]) -> String {
        format!(
            "data:{};base64,{}",
            self.kind.mime(),
            base64::standard(bytes)
        )
    }
    /// What it is, in a few words: `image/png 1600x900, 812 KiB`, or
    /// `application/pdf, 40 KiB`.
    pub fn label(&self) -> String {
        let size = match self.bytes {
            0..1024 => format!("{} bytes", self.bytes),
            1024..0xa0_0000 => format!("{} KiB", self.bytes.div_ceil(1024)),
            _ => format!("{:.1} MiB", self.bytes as f64 / (1024.0 * 1024.0)),
        };
        let name = self
            .name
            .as_ref()
            .map(|n| format!("{n}, "))
            .unwrap_or_default();
        let kind = match self.kind.pixels() {
            true => format!("{} {}x{}", self.kind.mime(), self.width, self.height),
            false => self.kind.mime().into(),
        };
        format!("{name}{kind}, {size}")
    }
    /// Whether a record's fields could describe a stored file.
    pub fn valid(&self) -> bool {
        let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
        (1..=FILE_LIMIT).contains(&self.bytes)
            && (self.width > 0 && self.height > 0) == self.kind.pixels()
            && (self.width == 0) == (self.height == 0)
            && self.sha256.len() == 64
            && self.sha256.chars().all(hex)
            && self.name.as_deref().is_none_or(name)
    }
}
/// A base name fit to show on one line.
pub fn name(name: &str) -> bool {
    text::valid(name, 255) && !name.contains('/') && !name.chars().any(text::moves)
}
/// The lowercase hex SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    file::sha256(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What `bytes` is, if it is a whole file of an `allowed` type; else why
/// not, as a sentence about `what` (`stdout`, or a path).
pub fn detect(bytes: &[u8], allowed: &[Kind], what: &str) -> Result<Media, String> {
    let takes = names(allowed);
    let kind = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Kind::Png
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Kind::Jpeg
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Kind::Webp
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Kind::Gif
    } else if bytes.starts_with(b"%PDF-") {
        Kind::Pdf
    } else {
        return Err(format!("{what} is not {takes}: convert it"));
    };
    if !allowed.contains(&kind) {
        let name = kind.name();
        return Err(format!(
            "{what} is {name}; this model takes {takes}: convert it"
        ));
    }
    let (width, height) = match kind {
        Kind::Png => png(bytes),
        Kind::Jpeg => jpeg(bytes),
        Kind::Webp => webp(bytes),
        Kind::Gif => gif(bytes),
        Kind::Pdf => pdf(bytes),
    }
    .map_err(|why| format!("{what} is not a whole {}: {why}", kind.name()))?;
    if kind.pixels() && (width == 0 || height == 0) {
        return Err(format!("{what} is a {} with no pixels", kind.name()));
    }
    Ok(Media {
        kind,
        bytes: bytes.len(),
        width,
        height,
        sha256: sha256(bytes),
        name: None,
    })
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

/// Chunks from IHDR to IEND. Data after it is allowed, as for JPEG. APNG is
/// refused.
fn png(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let cut = "it ends before its last chunk";
    let mut at = 8;
    let mut size = None;
    let mut data = false;
    loop {
        let length = be32(bytes, at).ok_or(cut)? as usize;
        let kind = bytes.get(at + 4..at + 8).ok_or(cut)?;
        let end = (at + 12).checked_add(length).ok_or(cut)?;
        if length > 0x7fff_ffff || end > bytes.len() {
            return Err(cut);
        }
        match (kind, size) {
            (b"IHDR", None) if length == 13 => {
                size = Some((
                    be32(bytes, at + 8).ok_or(cut)?,
                    be32(bytes, at + 12).ok_or(cut)?,
                ));
            }
            (_, None) => return Err("it does not start with IHDR"),
            (b"IHDR", _) => return Err("it has two IHDR chunks"),
            (b"acTL", _) => return Err("it is animated; send one frame"),
            (b"IDAT", _) => data = true,
            (b"IEND", Some(size)) if data => return Ok(size),
            (b"IEND", _) => return Err("it has no image data"),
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
            let height = be16(bytes, at + 3).filter(|_| length >= 8).ok_or(cut)?;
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
/// Animation is refused.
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
                if chunk.get(3..6) != Some(b"\x9d\x01\x2a") {
                    return Err(bad);
                }
                let side = |at| le(chunk, at, 2).map(|n| n & 0x3fff).ok_or(bad);
                size = Some((side(6)?, side(8)?));
            }
            (b"VP8L", None) => {
                let bits = le(chunk, 1, 4).filter(|_| chunk[0] == 0x2f).ok_or(bad)?;
                size = Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1));
            }
            (b"VP8X", None) => {
                let flags = *chunk.first().ok_or(bad)?;
                if flags & 0x02 != 0 {
                    return Err("it is animated; send one frame");
                }
                let side = |at| le(chunk, at, 3).map(|n| n + 1).ok_or(bad);
                size = Some((side(4)?, side(7)?));
            }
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
            0x21 => at += 2,
            0x2c if image => return Err("it is animated; send one frame"),
            0x2c => {
                image = true;
                // The descriptor, its color table, and the code size.
                at += 11 + table(*bytes.get(at + 9).ok_or(cut)?);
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
fn pdf(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    let tail = &bytes[bytes.len().saturating_sub(1024)..];
    match tail.windows(5).any(|w| w == b"%%EOF") {
        true => Ok((0, 0)),
        false => Err("it has no end marker in its last 1 KiB"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Rng, fuzz};

    fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let length = (data.len() as u32).to_be_bytes();
        [&length[..], kind, data, &[0; 4]].concat()
    }
    fn png(width: u32, height: u32) -> Vec<u8> {
        let header = [
            &width.to_be_bytes()[..],
            &height.to_be_bytes(),
            &[8, 2, 0, 0, 0],
        ]
        .concat();
        [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &header),
            &chunk(b"tEXt", b"a\0b"),
            &chunk(b"IDAT", b"\x78\x9c\xff\xd9"),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }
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
    /// A lossless, lossy, or extended WebP.
    fn webp(width: u32, height: u32, form: usize) -> Vec<u8> {
        let lossless = (width - 1) | (height - 1) << 14;
        let lossless = [&[0x2f][..], &lossless.to_le_bytes(), b"\x00\x11"].concat();
        let lossy = [
            &[0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a][..],
            &(width as u16).to_le_bytes(),
            &(height as u16).to_le_bytes(),
            &[0],
        ]
        .concat();
        match form {
            0 => riff(&[(b"VP8L", lossless)]),
            1 => riff(&[(b"VP8 ", lossy)]),
            _ => {
                let mut header = vec![0x10, 0, 0, 0];
                header.extend(&(width - 1).to_le_bytes()[..3]);
                header.extend(&(height - 1).to_le_bytes()[..3]);
                riff(&[
                    (b"VP8X", header),
                    (b"ALPH", vec![1, 2, 3]),
                    (b"VP8 ", lossy),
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
    /// A PDF: its header, a body, and the end marker last.
    fn pdf(body: usize) -> Vec<u8> {
        [&b"%PDF-1.7\n"[..], &vec![b'x'; body], b"\n%%EOF"].concat()
    }
    /// A valid file of each type, and its size.
    fn valid(rng: &mut Rng) -> (Vec<u8>, Kind, (u32, u32)) {
        let width = rng.range(1..=16383) as u32;
        let height = rng.range(1..=16383) as u32;
        let bytes = match rng.below(5) {
            3 => (
                gif(width as u16, height as u16, 1, rng.chance(50)),
                Kind::Gif,
            ),
            4 => return (pdf(rng.below(2000)), Kind::Pdf, (0, 0)),
            0 => (png(width, height), Kind::Png),
            1 => (
                jpeg(width as u16, height as u16, rng.chance(50)),
                Kind::Jpeg,
            ),
            _ => (webp(width, height, rng.below(3)), Kind::Webp),
        };
        (bytes.0, bytes.1, (width, height))
    }

    #[test]
    fn whole_files_give_their_type_and_size() {
        fuzz(300, |rng| {
            let (bytes, kind, (width, height)) = valid(rng);
            let media = detect(&bytes, &KINDS, "stdout").unwrap();
            assert_eq!(
                (media.kind, media.width, media.height),
                (kind, width, height)
            );
            assert_eq!((media.bytes, media.sha256.len()), (bytes.len(), 64));
            assert!(media.valid());
        });
        // A camera's data after the end, in a JPEG or a PNG.
        let tailed = [jpeg(4, 3, false), b"\xff\xd8MPF trailer".to_vec()].concat();
        assert_eq!(detect(&tailed, &KINDS, "stdout").unwrap().width, 4);
        let tailed = [png(4, 3), b"trailer".to_vec()].concat();
        assert_eq!(detect(&tailed, &KINDS, "stdout").unwrap().width, 4);
        // A segment between the last scan and the end marker.
        let mut late = jpeg(4, 3, false);
        late.splice(
            late.len() - 2..,
            [segment(0xfe, b"note"), vec![0xff, 0xd9]].concat(),
        );
        assert_eq!(detect(&late, &KINDS, "stdout").unwrap().width, 4);
        let mut media = detect(&png(1600, 900), &KINDS, "stdout").unwrap();
        assert_eq!(media.file(), format!("media-{}.png", media.sha256));
        media.bytes = 812 * 1024;
        assert_eq!(media.label(), "image/png 1600x900, 812 KiB");
        media.name = Some("chart.png".into());
        media.bytes = 12 * 1024 * 1024;
        assert_eq!(media.label(), "chart.png, image/png 1600x900, 12.0 MiB");
        // A document has no pixels, and its record leaves them out.
        let media = detect(&pdf(3000), &KINDS, "stdout").unwrap();
        assert_eq!(media.label(), "application/pdf, 3 KiB");
        assert_eq!(media.filename(), format!("media-{}.pdf", media.sha256));
        let record = serde_json::to_value(&media).unwrap();
        assert!(record.get("width").is_none() && record["type"] == "application/pdf");
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), media);
        // An end marker more than 1 KiB before the end is not the end.
        let late = [pdf(10), vec![b'x'; 1024]].concat();
        assert!(detect(&late, &KINDS, "stdout").is_err());
    }
    #[test]
    fn every_cut_of_a_whole_file_is_refused() {
        fuzz(30, |rng| {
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
        fuzz(3000, |rng| {
            let (bytes, _, _) = valid(rng);
            let damaged = rng.mutate(&bytes);
            if let Ok(media) = detect(&damaged, &KINDS, "stdout") {
                assert!(media.valid());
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
