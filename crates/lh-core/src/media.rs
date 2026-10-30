//! Files a model looks at: their type and size. The values only: the native
//! side reads a file's bytes, hashes them, and recognises their structure.
use crate::{base64, text};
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
    /// `bytes`, its stored file, as a data URL. Pure: the caller read them.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Media {
        Media {
            kind: Kind::Png,
            bytes: 4096,
            width: 1600,
            height: 900,
            sha256: "a".repeat(64),
            name: None,
        }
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
    fn a_media_has_a_file_a_name_and_a_label() {
        let mut media = image();
        assert_eq!(media.file(), format!("media-{}.png", media.sha256));
        assert_eq!(media.filename(), media.file());
        assert_eq!(media.label(), "image/png 1600x900, 4 KiB");
        media.bytes = 812 * 1024;
        assert_eq!(media.label(), "image/png 1600x900, 812 KiB");
        media.name = Some("chart.png".into());
        media.bytes = 12 * 1024 * 1024;
        assert_eq!(media.label(), "chart.png, image/png 1600x900, 12.0 MiB");
        assert_eq!(media.filename(), "chart.png");
        let document = Media {
            kind: Kind::Pdf,
            bytes: 3000,
            width: 0,
            height: 0,
            sha256: "b".repeat(64),
            name: None,
        };
        assert_eq!(document.label(), "application/pdf, 3 KiB");
        assert_eq!(
            document.filename(),
            format!("media-{}.pdf", document.sha256)
        );
        // Below 1 KiB the count is bytes, and a missing width is no pixels.
        let mut tiny = image();
        (tiny.bytes, tiny.width, tiny.height) = (1, 1, 1);
        assert_eq!(tiny.label(), "image/png 1x1, 1 bytes");
    }

    #[test]
    fn a_media_url_is_its_stored_bytes_as_a_data_url() {
        let media = image();
        assert_eq!(media.url(b"hi"), "data:image/png;base64,aGk=");
    }

    #[test]
    fn a_record_keeps_its_written_shape() {
        let media = image();
        let record = serde_json::to_value(&media).unwrap();
        assert_eq!(record["type"], "image/png");
        assert_eq!(record["sha256"], "a".repeat(64));
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), media);
        // A document leaves out its zero dimensions and an absent name.
        let document = Media {
            kind: Kind::Pdf,
            bytes: 3000,
            width: 0,
            height: 0,
            sha256: "b".repeat(64),
            name: None,
        };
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
        broken(&|media| media.bytes = 0);
        broken(&|media| media.bytes = FILE_LIMIT + 1);
        broken(&|media| media.width = 0);
        broken(&|media| media.height = 0);
        broken(&|media| media.kind = Kind::Pdf);
        broken(&|media| media.sha256 = "A".repeat(64));
        broken(&|media| media.sha256 = "a".repeat(63));
        broken(&|media| media.name = Some("a/b.png".into()));
        broken(&|media| media.name = Some("a\u{1b}b.png".into()));
        // A document with no pixels and no name is valid, and so is the
        // largest file the limit allows.
        let document = Media {
            kind: Kind::Pdf,
            bytes: FILE_LIMIT,
            width: 0,
            height: 0,
            sha256: "c".repeat(64),
            name: None,
        };
        assert!(document.valid());
    }

    #[test]
    fn only_a_plain_base_name_is_a_name() {
        assert!(name("chart.png"));
        assert!(!name("a/b.png"));
        assert!(!name("a\u{1b}b.png"));
        assert!(!name(&"a".repeat(256)));
        assert!(!name("a\u{202e}b"));
    }

    #[test]
    fn urls_count_each_place_that_sends_one() {
        let mut urls = Urls::default();
        assert!(!urls.again("a"));
        urls.insert("a".into(), "data:a".into());
        assert!(urls.again("a"));
        assert_eq!(urls.take("a"), "data:a");
        assert_eq!(urls.take("a"), "data:a");
        // The last place takes the URL, so the next one has none.
        assert!(!urls.again("a"));
    }
}
