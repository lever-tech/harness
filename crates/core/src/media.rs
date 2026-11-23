//! Files a model looks at: their type and size. The values only: the native
//! side reads a file's bytes, hashes them, and recognises their structure.
use crate::text;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Bytes of one file: the most a 512 MiB request, the largest any provider
/// takes, can carry in base64.
pub const FILE_LIMIT: usize = 384 * 1024 * 1024;
/// The most files one message or prompt carries.
pub const FILES_LIMIT: usize = 16;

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
    pub(crate) fn name(self) -> &'static str {
        self.info().1
    }
    pub(crate) fn extension(self) -> &'static str {
        self.info().2
    }
}
/// Names in a list for a sentence: `PNG, JPEG, or WebP`.
pub(crate) fn names(kinds: &[Kind]) -> String {
    let names: Vec<_> = kinds.iter().map(|k| k.name()).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).into(),
        [two, last] => format!("{two} or {last}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
    }
}

/// Data URLs of a conversation's files, by SHA-256.
#[derive(Default)]
pub struct Urls(HashMap<String, String>);
impl Urls {
    pub fn insert(&mut self, sha256: String, url: String) {
        self.0.insert(sha256, url);
    }
    /// The URL for a place that sends `sha256`: a file may be sent in
    /// several, so each takes a copy.
    pub fn url(&self, sha256: &str) -> String {
        self.0.get(sha256).expect("each file has a URL").clone()
    }
}

/// A file in the conversation, stored once in the session object store by its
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
    /// Its object store identifier, when `sha256` is valid hex.
    pub fn id(&self) -> Option<crate::value::Id> {
        crate::value::Id::parse(&self.sha256)
    }
    /// As a value reference when its size fits within `VALUE_LIMIT`, so `load`
    /// can read it directly from `objects/` without re-freezing.
    pub fn value_ref(&self) -> Option<crate::value::Ref> {
        let bytes = u64::try_from(self.bytes).ok()?;
        if bytes > crate::value::VALUE_LIMIT {
            return None;
        }
        Some(crate::value::Ref {
            id: self.id()?,
            kind: crate::value::Kind::Bytes,
            bytes,
            media: Some(self.kind.mime().into()),
            partial: false,
            lines: None,
        })
    }
    /// The name a provider gets with a document: the user's, else its digest and extension.
    pub fn filename(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("{}.{}", self.sha256, self.kind.extension()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Media {
        serde_json::from_value(serde_json::json!({"type":"image/png","bytes":4096,
            "width":1600,"height":900,"sha256":"a".repeat(64)}))
        .unwrap()
    }
    /// A PDF of `bytes` whose hash is `c` repeated.
    fn document(bytes: usize, c: &str) -> Media {
        let sha256 = c.repeat(64);
        serde_json::from_value(
            serde_json::json!({"type":"application/pdf","bytes":bytes,"sha256":sha256}),
        )
        .unwrap()
    }

    #[test]
    fn a_kind_names_itself_and_whether_it_has_pixels() {
        assert_eq!(
            KINDS.map(|kind| (kind.mime(), kind.name(), kind.extension())),
            [
                ("image/png", "PNG", "png"),
                ("image/jpeg", "JPEG", "jpg"),
                ("image/webp", "WebP", "webp"),
                ("image/gif", "GIF", "gif"),
                ("application/pdf", "PDF", "pdf"),
            ]
        );
        assert!(Kind::Png.pixels() && Kind::Jpeg.pixels() && Kind::Gif.pixels());
        assert!(!Kind::Pdf.pixels());
        assert_eq!(Kind::Jpeg.mime(), "image/jpeg");
        assert_eq!(Kind::Webp.extension(), "webp");
    }

    #[test]
    fn names_join_into_a_sentence() {
        assert_eq!(names(&[]), "");
        assert_eq!(names(&[Kind::Png]), "PNG");
        assert_eq!(names(&[Kind::Png, Kind::Pdf]), "PNG or PDF");
        assert_eq!(names(&KINDS), "PNG, JPEG, WebP, GIF, or PDF");
    }

    #[test]
    fn a_media_has_a_name_a_label_and_bounded_value_ref() {
        let mut media = image();
        assert_eq!(media.filename(), format!("{}.png", media.sha256));
        assert_eq!(media.label(), "image/png 1600x900, 4 KiB");
        let value = media.value_ref().expect("fits within VALUE_LIMIT");
        assert_eq!(value.id.as_str(), media.sha256);
        assert_eq!(value.bytes, 4096);
        assert_eq!(value.media.as_deref(), Some("image/png"));
        assert!(value.valid());
        media.bytes = 812 * 1024;
        assert_eq!(media.label(), "image/png 1600x900, 812 KiB");
        media.name = Some("chart.png".into());
        media.bytes = 12 * 1024 * 1024;
        assert_eq!(media.label(), "chart.png, image/png 1600x900, 12.0 MiB");
        assert_eq!(media.filename(), "chart.png");
        media.bytes = crate::value::VALUE_LIMIT as usize;
        assert!(media.value_ref().is_some());
        media.bytes = crate::value::VALUE_LIMIT as usize + 1;
        assert!(media.value_ref().is_none());
        let document = document(3000, "b");
        assert_eq!(document.label(), "application/pdf, 3 KiB");
        let file = format!("{}.pdf", document.sha256);
        assert_eq!(document.filename(), file);
        // Below 1 KiB the count is bytes, and a missing width is no pixels.
        let mut tiny = image();
        (tiny.bytes, tiny.width, tiny.height) = (1, 1, 1);
        assert_eq!(tiny.label(), "image/png 1x1, 1 bytes");
    }

    #[test]
    fn a_record_keeps_its_written_shape() {
        let media = image();
        let record = serde_json::to_value(&media).unwrap();
        assert_eq!(record["type"], "image/png");
        assert_eq!(record["sha256"], "a".repeat(64));
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), media);
        // A document leaves out its zero dimensions and an absent name.
        let document = document(3000, "b");
        let record = serde_json::to_value(&document).unwrap();
        assert!(record.get("width").is_none() && record.get("height").is_none());
        assert!(record.get("name").is_none());
        assert_eq!(record["type"], "application/pdf");
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), document);
    }

    #[test]
    fn only_a_whole_stored_file_is_valid() {
        assert!(image().valid());
        let broken = |change: &dyn Fn(&mut Media)| {
            let mut media = image();
            change(&mut media);
            assert!(!media.valid(), "{:?}", media);
        };
        let changes: [fn(&mut Media); 9] = [
            |media| media.bytes = 0,
            |media| media.bytes = FILE_LIMIT + 1,
            |media| media.width = 0,
            |media| media.height = 0,
            |media| media.kind = Kind::Pdf,
            |media| media.sha256 = "A".repeat(64),
            |media| media.sha256 = "a".repeat(63),
            |media| media.name = Some("a/b.png".into()),
            |media| media.name = Some("a\u{1b}b.png".into()),
        ];
        for change in changes {
            broken(&change);
        }
        // A document with no pixels and no name is valid, and so is the
        // largest file the limit allows.
        assert!(document(FILE_LIMIT, "c").valid());
    }

    #[test]
    fn only_a_plain_base_name_is_a_name() {
        assert!(name("chart.png"));
        for bad in ["a/b.png", "a\u{1b}b.png", &"a".repeat(256), "a\u{202e}b"] {
            assert!(!name(bad), "{bad:?}");
        }
    }
}
