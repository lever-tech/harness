//! Files a model looks at: their type and size. The values only: the native
//! side reads a file's bytes, hashes them, and recognises their structure.
use crate::{text, value::Id};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroU32,
};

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

/// Data URLs of a conversation's files, by SHA-256.
#[derive(Default)]
pub struct Urls(HashMap<Id, String>);
impl Urls {
    pub fn insert(&mut self, id: Id, url: String) {
        self.0.insert(id, url);
    }
    /// The URL for a place that sends the file `id`: a file may be sent in
    /// several, so each takes a copy.
    pub fn url(&self, id: &Id) -> String {
        self.0.get(id).expect("each file has a URL").clone()
    }
}

/// A file in the conversation, stored once in the session object store by its
/// hash. Made only by `new` and `named`, so one that is read, held or written
/// could describe a stored file: 1 to `FILE_LIMIT` bytes, a width and a
/// height exactly when its type has pixels, and a name fit to show.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "Written", into = "Written")]
pub struct Media {
    kind: Kind,
    bytes: usize,
    pixels: Option<(NonZeroU32, NonZeroU32)>,
    id: Id,
    name: Option<String>,
}
/// A file as a record writes it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Written {
    #[serde(rename = "type")]
    kind: Kind,
    bytes: usize,
    /// Zero, and left out, for a document.
    #[serde(default, skip_serializing_if = "zero")]
    width: u32,
    #[serde(default, skip_serializing_if = "zero")]
    height: u32,
    /// Lowercase hex.
    sha256: Id,
    /// The base name of a file the user attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}
fn zero(n: &u32) -> bool {
    *n == 0
}
impl TryFrom<Written> for Media {
    type Error = &'static str;
    fn try_from(written: Written) -> Result<Self, Self::Error> {
        let pixels = match (written.width, written.height) {
            (0, 0) => None,
            pixels => Some(pixels),
        };
        let media = Self::new(written.kind, written.bytes, pixels, written.sha256)?;
        match written.name {
            Some(name) => media.named(name),
            None => Ok(media),
        }
    }
}
impl From<Media> for Written {
    fn from(media: Media) -> Self {
        let (width, height) = media.pixels().unwrap_or((0, 0));
        Self {
            kind: media.kind,
            bytes: media.bytes,
            width,
            height,
            sha256: media.id,
            name: media.name,
        }
    }
}
impl Media {
    /// The file of `bytes` bytes whose SHA-256 is `id`; `pixels` are its
    /// width and height, which an image has and a document has not.
    pub fn new(
        kind: Kind,
        bytes: usize,
        pixels: Option<(u32, u32)>,
        id: Id,
    ) -> Result<Self, &'static str> {
        if !(1..=FILE_LIMIT).contains(&bytes) {
            return Err("a file is not empty and no larger than the limit");
        }
        let pixels = match (kind.pixels(), pixels) {
            (false, None) => None,
            (true, Some((width, height))) => {
                let side = |n| NonZeroU32::new(n).ok_or("an image has a width and a height");
                Some((side(width)?, side(height)?))
            }
            (true, None) => return Err("an image has a width and a height"),
            (false, Some(_)) => return Err("a document has no width or height"),
        };
        Ok(Self {
            kind,
            bytes,
            pixels,
            id,
            name: None,
        })
    }
    /// The same file under `name`, the base name of what the user attached.
    pub fn named(mut self, name: String) -> Result<Self, &'static str> {
        if !self::name(&name) {
            return Err("a file's name is a base name fit to show on one line");
        }
        self.name = Some(name);
        Ok(self)
    }
    pub fn kind(&self) -> Kind {
        self.kind
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    /// An image's width and height; none for a document.
    pub fn pixels(&self) -> Option<(u32, u32)> {
        (self.pixels).map(|(width, height)| (width.get(), height.get()))
    }
    /// Its object store identifier: the SHA-256 of its bytes.
    pub fn id(&self) -> &Id {
        &self.id
    }
    /// The SHA-256 of its bytes, in lowercase hex.
    pub fn sha256(&self) -> &str {
        self.id.as_str()
    }
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    /// What a short list calls it: its name, else its type.
    pub fn called(&self) -> &str {
        self.name().unwrap_or(self.kind.mime())
    }
    /// As a value reference when its size fits within `VALUE_LIMIT`, so `load`
    /// can read it directly from `objects/` without re-freezing.
    pub fn value_ref(&self) -> Option<crate::value::Ref> {
        let bytes = u64::try_from(self.bytes).ok()?;
        if bytes > crate::value::VALUE_LIMIT {
            return None;
        }
        Some(crate::value::Ref {
            id: self.id.clone(),
            kind: crate::value::Kind::Bytes,
            bytes,
            media: Some(self.kind.mime().into()),
            partial: false,
            lines: None,
        })
    }
    /// What a request says where this file would be once a provider has
    /// refused the request that carried it: what it is, the provider's own
    /// words, and, where the retry without it was accepted, what that proved.
    pub fn withheld(&self, detail: &str, accepted: bool) -> String {
        let noun = match self.pixels {
            Some(_) => "image",
            None => "document",
        };
        let retry = match accepted {
            true => ", and the retry without it was accepted",
            false => "",
        };

        format!("{noun} withheld: the request that carried it was refused (400){retry}: {detail}")
    }
    /// The name a provider gets with a document: the user's, else its digest and extension.
    pub fn filename(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("{}.{}", self.sha256(), self.kind.extension()))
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
        let kind = match self.pixels {
            Some((width, height)) => format!("{} {width}x{height}", self.kind.mime()),
            None => self.kind.mime().into(),
        };
        format!("{name}{kind}, {size}")
    }
}
/// A base name fit to show on one line.
pub fn name(name: &str) -> bool {
    text::valid(name, 255) && !name.contains('/') && !name.chars().any(text::moves)
}

/// Splits `raw` into `(stem, Some(ext))` when it ends with a plain ASCII
/// extension (`.png`, `.tar` etc.) after a non-empty stem.
fn split_extension(raw: &str) -> (&str, Option<&str>) {
    let Some((stem, ext)) = raw.rsplit_once('.') else {
        return (raw, None);
    };
    let valid_ext = !stem.is_empty()
        && (1..=16).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    if valid_ext {
        (stem, Some(ext))
    } else {
        (raw, None)
    }
}

/// Cleans an uploaded or attached filename into a handle that always passes
/// [`crate::conversation::store_named`] (1..=64 ASCII `[A-Za-z0-9_.-]`, not
/// all digits) and [`name`], preserving a readable stem and extension.
pub fn sanitize_name(raw: &str, fallback_stem: &str, fallback_ext: Option<&str>) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let (raw_stem, raw_ext) = split_extension(base);

    let ext = raw_ext
        .or(fallback_ext)
        .filter(|e| (1..=16).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()));

    let mut stem = String::new();
    let mut prev_sep = false;
    for b in raw_stem.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-' {
            stem.push(b as char);
            prev_sep = false;
        } else if !prev_sep && !stem.is_empty() {
            stem.push('-');
            prev_sep = true;
        }
    }
    let safe_fallback: String = fallback_stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let safe_fallback = if safe_fallback.is_empty() {
        "file"
    } else {
        &safe_fallback
    };

    let trimmed = stem.trim_matches(['-', '_', '.']);
    let mut stem = if trimmed.is_empty() {
        safe_fallback.to_owned()
    } else {
        trimmed.to_owned()
    };

    if ext.is_none() && crate::conversation::number(&stem) {
        stem = format!("{safe_fallback}-{stem}");
    }

    let suffix = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let limit = crate::conversation::NAME_LIMIT.saturating_sub(suffix.len());
    if stem.len() > limit {
        stem.truncate(limit);
        let cleaned = stem.trim_end_matches(['-', '_', '.']);
        if cleaned.is_empty() {
            stem = safe_fallback[..safe_fallback.len().min(limit)].to_owned();
        } else {
            stem = cleaned.to_owned();
        }
    }

    let candidate = format!("{stem}{suffix}");
    if crate::conversation::store_named(&candidate) && candidate != "." && candidate != ".." {
        candidate
    } else {
        let mut fallback = fallback_stem.to_owned();
        if fallback.is_empty() || !crate::conversation::store_named(&fallback) {
            fallback = "file".into();
        }
        let limit = crate::conversation::NAME_LIMIT.saturating_sub(suffix.len());
        fallback.truncate(limit);
        format!("{fallback}{suffix}")
    }
}

/// `base` when no file has that name, else `base` with `-2`, `-3`, … before
/// any extension: the first no file has, within `NAME_LIMIT` and
/// `store_named`.
pub fn unique_name(base: &str, taken: &BTreeSet<String>) -> String {
    let base = if crate::conversation::store_named(base) {
        base.to_owned()
    } else {
        sanitize_name(base, "file", None)
    };
    if !taken.contains(&base) {
        return base;
    }

    let (stem, ext) = split_extension(&base);
    let suffix_ext = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let numbered = |n: usize| {
        let tag = format!("-{n}");
        let limit = crate::conversation::NAME_LIMIT
            .saturating_sub(suffix_ext.len())
            .saturating_sub(tag.len());
        let mut cut = stem.len().min(limit);
        while cut > 0 && !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = stem[..cut].trim_end_matches(['-', '_', '.']);
        let head = if head.is_empty() { "file" } else { head };
        let name = format!("{head}{tag}{suffix_ext}");
        debug_assert!(crate::conversation::store_named(&name), "{name}");

        name
    };

    // Two numbers never make one name, so of one name more than are taken,
    // one is free.
    (2..taken.len() + 3)
        .map(numbered)
        .find(|name| !taken.contains(name))
        .expect("more names than are taken")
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
        let sized = |bytes: usize, pixels| {
            Media::new(Kind::Png, bytes, Some(pixels), image().id().clone()).unwrap()
        };
        let media = image();
        assert_eq!(media.filename(), format!("{}.png", media.sha256()));
        assert_eq!(media.label(), "image/png 1600x900, 4 KiB");
        let value = media.value_ref().expect("fits within VALUE_LIMIT");
        assert_eq!(&value.id, media.id());
        assert_eq!(value.bytes, 4096);
        assert_eq!(value.media.as_deref(), Some("image/png"));
        assert!(value.valid());
        let media = sized(812 * 1024, (1600, 900));
        assert_eq!(media.label(), "image/png 1600x900, 812 KiB");
        let media = sized(12 * 1024 * 1024, (1600, 900));
        let media = media.named("chart.png".into()).unwrap();
        assert_eq!(media.label(), "chart.png, image/png 1600x900, 12.0 MiB");
        assert_eq!(media.filename(), "chart.png");
        assert_eq!(media.name(), Some("chart.png"));
        assert_eq!(
            (media.called(), image().called()),
            ("chart.png", "image/png")
        );
        let limit = crate::value::VALUE_LIMIT as usize;
        assert!(sized(limit, (1, 1)).value_ref().is_some());
        assert!(sized(limit + 1, (1, 1)).value_ref().is_none());
        let document = document(3000, "b");
        assert_eq!(document.label(), "application/pdf, 3 KiB");
        let file = format!("{}.pdf", document.sha256());
        assert_eq!(document.filename(), file);
        assert_eq!((document.pixels(), document.name()), (None, None));
        // Below 1 KiB the count is bytes.
        let tiny = sized(1, (1, 1));
        assert_eq!(tiny.label(), "image/png 1x1, 1 bytes");
        assert_eq!((tiny.kind(), tiny.bytes()), (Kind::Png, 1));
        assert_eq!(tiny.pixels(), Some((1, 1)));
    }

    #[test]
    fn a_record_keeps_its_written_shape() {
        let media = image();
        let record = serde_json::to_value(&media).unwrap();
        let whole = serde_json::json!({"type":"image/png","bytes":4096,"width":1600,
            "height":900,"sha256":"a".repeat(64)});
        assert_eq!(record, whole);
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), media);
        let named = media.named("chart.png".into()).unwrap();
        let record = serde_json::to_value(&named).unwrap();
        assert_eq!(record["name"], "chart.png");
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), named);
        // A document leaves out its zero dimensions and an absent name.
        let document = document(3000, "b");
        let record = serde_json::to_value(&document).unwrap();
        assert!(record.get("width").is_none() && record.get("height").is_none());
        assert!(record.get("name").is_none());
        assert_eq!(record["type"], "application/pdf");
        assert_eq!(serde_json::from_value::<Media>(record).unwrap(), document);
    }

    #[test]
    fn only_a_whole_stored_file_is_read_or_made() {
        use serde_json::{Value, json};
        let written = serde_json::to_value(image()).unwrap();
        let refused = |change: &dyn Fn(&mut Value)| {
            let mut record = written.clone();
            change(&mut record);
            let read = serde_json::from_value::<Media>(record.clone());
            assert!(read.is_err(), "{record}");
        };
        let changes: [fn(&mut Value); 12] = [
            |media| media["bytes"] = json!(0),
            |media| media["bytes"] = json!(FILE_LIMIT + 1),
            |media| media["width"] = json!(0),
            |media| media["height"] = json!(0),
            |media| _ = media.as_object_mut().unwrap().remove("width"),
            |media| media["type"] = json!("application/pdf"),
            |media| media["type"] = json!("image/tiff"),
            |media| media["sha256"] = json!("A".repeat(64)),
            |media| media["sha256"] = json!("a".repeat(63)),
            |media| media["name"] = json!("a/b.png"),
            |media| media["name"] = json!("a\u{1b}b.png"),
            |media| media["more"] = json!(1),
        ];
        for change in changes {
            refused(&change);
        }
        let id = || image().id().clone();
        assert!(Media::new(Kind::Png, 1, Some((1, 1)), id()).is_ok());
        for (kind, bytes, pixels) in [
            (Kind::Png, 0, Some((1, 1))),
            (Kind::Png, FILE_LIMIT + 1, Some((1, 1))),
            (Kind::Png, 1, Some((0, 1))),
            (Kind::Png, 1, Some((1, 0))),
            (Kind::Png, 1, None),
            (Kind::Pdf, 1, Some((1, 1))),
        ] {
            assert!(Media::new(kind, bytes, pixels, id()).is_err(), "{kind:?}");
        }
        for name in ["a/b.png", "a\u{1b}b.png"] {
            assert!(image().named(name.into()).is_err(), "{name:?}");
        }
        // A document with no pixels and no name is one, and so is the largest
        // file the limit allows; a document may write its zero dimensions.
        let largest = document(FILE_LIMIT, "c");
        assert_eq!(largest.bytes(), FILE_LIMIT);
        let zeroes = json!({"type":"application/pdf","bytes":1,"width":0,"height":0,
            "sha256":"c".repeat(64)});
        assert_eq!(
            serde_json::from_value::<Media>(zeroes).unwrap().pixels(),
            None
        );
        for (width, height) in [(0, 5), (5, 0), (5, 5)] {
            let sized = json!({"type":"application/pdf","bytes":1,"width":width,
                "height":height,"sha256":"c".repeat(64)});
            let read = serde_json::from_value::<Media>(sized);
            assert!(read.is_err(), "{width}x{height}");
        }
    }

    #[test]
    fn only_a_plain_base_name_is_a_name() {
        assert!(name("chart.png"));
        for bad in ["a/b.png", "a\u{1b}b.png", &"a".repeat(256), "a\u{202e}b"] {
            assert!(!name(bad), "{bad:?}");
        }
    }

    #[test]
    fn sanitize_name_always_produces_loadable_store_names() {
        use crate::conversation::store_named;

        assert_eq!(
            sanitize_name("Screenshot 2026-04-12 at 10.30.15.png", "file", None),
            "Screenshot-2026-04-12-at-10.30.15.png"
        );
        assert_eq!(sanitize_name("日本語.png", "file", Some("png")), "file.png");
        assert_eq!(sanitize_name("12345", "file", None), "file-12345");
        assert_eq!(sanitize_name("12345.png", "file", None), "12345.png");
        assert_eq!(
            sanitize_name("..hidden..", "clip", Some("png")),
            "hidden.png"
        );
        assert_eq!(sanitize_name("...", "clip", Some("png")), "clip.png");

        let long = format!("{}.png", "a".repeat(120));
        let cleaned = sanitize_name(&long, "file", None);
        assert_eq!(cleaned.len(), crate::conversation::NAME_LIMIT);
        assert!(cleaned.ends_with(".png"));
        assert!(store_named(&cleaned));

        for sample in [
            "Screenshot 2026-04-12 at 10.30.15.png",
            "日本語.png",
            "my (draft) #2.jpeg",
            "123456",
            ".",
            "..",
            "",
            &long,
        ] {
            let out = sanitize_name(sample, "file", Some("png"));
            assert!(store_named(&out), "{sample:?} -> {out:?}");
            assert!(name(&out), "{sample:?} -> {out:?}");
        }
    }

    #[test]
    fn unique_name_deduplicates_and_stays_within_limit() {
        use crate::conversation::{NAME_LIMIT, store_named};

        let mut used = BTreeSet::new();
        let names: Vec<String> = (0..120)
            .map(|_| {
                let name = unique_name("clip.png", &used);
                assert!(used.insert(name.clone()), "{name} was taken");
                name
            })
            .collect();
        assert_eq!(names[..3], ["clip.png", "clip-2.png", "clip-3.png"]);
        assert_eq!(names[119], "clip-120.png");

        // A name as long as one may be gives up its end to the number, and
        // the name that makes is passed over when it is taken too.
        let longest = format!("{}.png", "x".repeat(60));
        assert_eq!(longest.len(), NAME_LIMIT);
        let mut used = BTreeSet::from([longest.clone()]);
        let second = unique_name(&longest, &used);
        assert_eq!(second, format!("{}-2.png", "x".repeat(58)));
        used.insert(second.clone());
        assert_eq!(
            unique_name(&second, &used),
            format!("{}-3.png", "x".repeat(58))
        );
        for n in 0..40 {
            let name = unique_name(&longest, &used);
            assert!(name.len() <= NAME_LIMIT && store_named(&name), "{name}");
            assert!(used.insert(name), "the name of round {n} was taken");
        }

        // A name no store takes is cleaned first.
        assert_eq!(unique_name("a b.png", &BTreeSet::new()), "a-b.png");
    }
}
