//! A session's stored files, for the page that shows them: `GET
//! /object/<session>/<sha256>` answers the bytes the session's store holds
//! under that name.
//!
//! The bytes came from a model's commands or a person's upload, so they are
//! never what the page runs: a raster image is said to be one, by its own
//! first bytes and never by a name, and everything else is a download. Each
//! answer forbids scripts and embedding, whatever a browser makes of it.
use super::http;
use lh_core::media::FILE_LIMIT;
use lh_host::{objects, session::id};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// What the path of a stored file begins with, inside the server.
pub(super) const PREFIX: &str = "/object/";

/// What every stored file is answered with besides its type: it is opened
/// by nothing and runs nothing, even where a browser is sent to it.
const SEALED: &str = "content-security-policy: default-src 'none'; sandbox\r\n";

/// Answers `rest`, the path after [`PREFIX`]: the file whole, or its head
/// alone for a `HEAD`, or that there is no such file.
pub(super) fn answer(
    out: &mut impl Write,
    sessions: &Path,
    rest: &str,
    head: bool,
    extra: &str,
) -> io::Result<()> {
    let Some(mut file) = open(sessions, rest) else {
        let text = "text/plain; charset=utf-8";

        return http::answer(out, "404 Not Found", text, extra, b"nothing here");
    };

    let length = file.metadata()?.len();
    let mut first = [0; 12];
    let read = read_up_to(&mut file, &mut first)?;
    file.seek(SeekFrom::Start(0))?;

    let (kind, shown) = match image(&first[..read]) {
        Some(kind) => (kind, "inline"),
        None => ("application/octet-stream", "attachment"),
    };
    let own = format!("{SEALED}content-disposition: {shown}\r\n{extra}");
    let length = usize::try_from(length).map_err(io::Error::other)?;

    http::head(out, "200 OK", kind, &own, length)?;

    if !head {
        // A file that grew since it was measured is not this name's: the
        // store never writes one twice, so only its measured bytes go.
        io::copy(&mut file.take(length as u64), out)?;
    }

    out.flush()
}

/// The store's file `rest` names, where it is one: a session's id as its
/// directory lists it, then 64 lowercase hex digits. Nothing on the way is
/// a link, and nothing bigger than a file the store keeps is answered.
fn open(sessions: &Path, rest: &str) -> Option<File> {
    let (session, name) = rest.rsplit_once('/')?;

    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);

    if name.len() != 64 || !name.bytes().all(digit) || !id::valid_id(session) {
        return None;
    }

    let directory = id::place(sessions, session)?.join(objects::DIRECTORY);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(name))
        .ok()?;

    let meta = file.metadata().ok()?;
    let kept = meta.is_file() && meta.len() <= FILE_LIMIT as u64;

    kept.then_some(file)
}

/// As many of `buffer`'s bytes as the file has, from its start.
fn read_up_to(file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;

    while filled < buffer.len() {
        match file.read(&mut buffer[filled..])? {
            0 => break,
            count => filled += count,
        }
    }

    Ok(filled)
}

/// The raster image `first` begins, as its media type: the kinds a page
/// draws and a model takes. A vector image or a document is a script's
/// carrier, and is never one of them.
fn image(first: &[u8]) -> Option<&'static str> {
    let webp = first.len() >= 12 && first.starts_with(b"RIFF") && &first[8..12] == b"WEBP";

    match first {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        _ if webp => Some("image/webp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn digest(bytes: &[u8]) -> String {
        lh_core::digest::hex(&lh_host::file::sha256(bytes))
    }

    /// A store of one session `s1` and its agent `s1/child`, each with one
    /// file, and the directory that holds them.
    fn store() -> (lh_testkit::TempDir, String, String) {
        let dir = lh_testkit::tempdir();
        let sessions = dir.path().join("sessions");
        let child = sessions.join("s1/agents/child/objects");
        let own = sessions.join("s1/objects");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&own).unwrap();

        let (png, text) = (digest(PNG), digest(b"<svg onload=alert(1)>"));
        fs::write(own.join(&png), PNG).unwrap();
        fs::write(child.join(&text), b"<svg onload=alert(1)>").unwrap();

        (dir, png, text)
    }

    fn answered(sessions: &Path, rest: &str, head: bool) -> String {
        let mut out = Vec::new();

        answer(&mut out, sessions, rest, head, "").unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn an_image_is_answered_as_itself_and_anything_else_as_a_sealed_download() {
        let (dir, png, text) = store();
        let sessions = dir.path().join("sessions");

        let image = answered(&sessions, &format!("s1/{png}"), false);
        assert!(image.starts_with("HTTP/1.1 200 OK\r\ncontent-type: image/png\r\n"));
        assert!(image.contains("content-disposition: inline\r\n"));
        assert!(image.contains("x-content-type-options: nosniff\r\n"));
        assert!(image.contains("default-src 'none'; sandbox\r\n"));
        assert!(image.ends_with("\r\n\r\n\u{fffd}PNG\r\n\u{1a}\n\0\0\0\rIHDR"));

        // What claims to be markup is bytes to save, in a child's store too.
        let markup = answered(&sessions, &format!("s1/child/{text}"), false);
        assert!(markup.contains("content-type: application/octet-stream\r\n"));
        assert!(markup.contains("content-disposition: attachment\r\n"));
        assert!(markup.contains("default-src 'none'; sandbox\r\n"));

        // A head says the length and sends none of it.
        let head = answered(&sessions, &format!("s1/{png}"), true);
        assert!(head.contains(&format!("content-length: {}\r\n", PNG.len())));
        assert!(head.ends_with("\r\n\r\n"));
    }

    #[test]
    fn a_name_that_is_not_a_stored_file_of_a_session_is_nothing() {
        let (dir, png, text) = store();
        let sessions = dir.path().join("sessions");
        fs::write(dir.path().join("secret"), b"x").unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("secret"),
            sessions.join("s1/objects").join("c".repeat(64)),
        )
        .unwrap();

        let refused = [
            // The file is the other session's, or no session's.
            format!("s1/{text}"),
            format!("s2/{png}"),
            // Not a digest.
            format!("s1/{}", png.to_uppercase()),
            format!("s1/{}", &png[1..]),
            "s1/../../secret".into(),
            format!("../sessions/s1/{png}"),
            format!("s1/./{png}"),
            png.clone(),
            // A link is never followed out of the store.
            format!("s1/{}", "c".repeat(64)),
        ];

        for rest in refused {
            let said = answered(&sessions, &rest, false);
            assert!(
                said.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "{rest}: {said}"
            );
        }
    }

    #[test]
    fn only_the_raster_images_a_page_draws_are_images() {
        let cases: [(&[u8], Option<&str>); 7] = [
            (PNG, Some("image/png")),
            (b"\xff\xd8\xff\xe0", Some("image/jpeg")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF\0\0\0\0WEBPVP8 ", Some("image/webp")),
            (b"RIFF\0\0\0\0WAVEfmt ", None),
            (b"<svg xmlns=", None),
            (b"%PDF-1.7", None),
        ];

        for (first, kind) in cases {
            assert_eq!(image(first), kind, "{first:?}");
        }
    }
}
