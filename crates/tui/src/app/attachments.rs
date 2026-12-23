//! Terminal attachment workflow: clipboard paste, local file attachment,
//! remote drag-and-drop media auto-upload, detach menu, and compact strip.
use super::{
    App, ClipboardOutcome, Intent, LocalFile,
    menus::{self, Choice, Stage, StageKind},
};
use crate::menu::Menu;
use lh_client::protocol::{Up, Uploaded, WireError};
use lh_core::media::FILES_LIMIT;
use lh_front::{Line, line::Style, width::columns};
use lh_view::attachments::Staged;
use std::collections::BTreeMap;

/// Kind of in-flight client-local read awaiting a background worker result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    /// Local OS clipboard read (may resolve to plain text, media, file, or empty).
    Clipboard,
    /// Explicit local file read (`/attach` or remote media path probe).
    File,
}

/// Bounded tracker for in-flight client-local clipboard/file reads.
#[derive(Default)]
pub(super) struct LocalReads {
    next_id: u64,
    active: BTreeMap<u64, (String, ReadKind)>,
}

impl LocalReads {
    pub(super) fn start(&mut self, session: String, kind: ReadKind) -> Option<u64> {
        if self.active.len() >= FILES_LIMIT {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        self.active.insert(self.next_id, (session, kind));
        Some(self.next_id)
    }

    pub(super) fn finish(&mut self, id: u64) -> Option<(String, ReadKind)> {
        self.active.remove(&id)
    }

    pub(super) fn clear_session(&mut self, session: &str) {
        self.active.retain(|_, (s, _)| s != session);
    }

    /// Any local read (clipboard or file) in flight for `session`: blocks Send
    /// so a prompt never races ahead of a just-pasted image.
    pub(super) fn any_for(&self, session: &str) -> bool {
        self.active.values().any(|(s, _)| s == session)
    }

    /// File reads in flight for `session` (shown as `uploading…` in the strip
    /// and counted against `FILES_LIMIT`).
    pub(super) fn file_count(&self, session: &str) -> usize {
        self.active
            .values()
            .filter(|(s, kind)| s == session && *kind == ReadKind::File)
            .count()
    }
}

impl App {
    /// Whether `session` has any upload or local read still in flight.
    pub(super) fn uploading_any(&self, session: &str) -> bool {
        self.tray.uploading(session) || self.local_reads.any_for(session)
    }

    /// Whether `session` has a known file upload or file read in flight.
    pub(super) fn uploading_file(&self, session: &str) -> bool {
        self.tray.uploading(session) || self.local_reads.file_count(session) > 0
    }

    /// Starts reading the local OS clipboard on a background worker (`Ctrl+V`).
    pub(super) fn paste_clipboard(&mut self, intents: &mut Vec<Intent>) {
        let session = self.view.session.clone();
        let Some(id) = self.local_reads.start(session.clone(), ReadKind::Clipboard) else {
            self.tell("too many files are arriving at once".into());
            return;
        };
        intents.push(Intent::ReadClipboard { id, session });
    }

    /// Starts reading a local file path to upload to the shown session (`/attach`).
    pub(super) fn attach_path(&mut self, path: String, intents: &mut Vec<Intent>) {
        let path = unescape_path(path.trim());
        if path.is_empty() {
            self.tell_problem("not attached: give a file path".into());
            return;
        }
        if self.lost.is_some() {
            self.tell_problem("not attached: there is no connection to lh yet".into());
            return;
        }
        let session = self.view.session.clone();
        let total = self
            .tray
            .count(&session)
            .saturating_add(self.local_reads.file_count(&session));
        if total >= FILES_LIMIT {
            self.tell_problem(format!("at most {FILES_LIMIT} files can be attached"));
            return;
        }
        let Some(id) = self.local_reads.start(session.clone(), ReadKind::File) else {
            self.tell("too many files are arriving at once".into());
            return;
        };
        intents.push(Intent::ReadFile { id, session, path });
    }

    /// Probes a single local media path dropped into a remote (`--host`) session.
    pub(super) fn probe_media_paste(
        &mut self,
        path: String,
        raw: String,
        intents: &mut Vec<Intent>,
    ) {
        let session = self.view.session.clone();
        let Some(id) = self.local_reads.start(session.clone(), ReadKind::Clipboard) else {
            self.write(&raw);
            return;
        };
        intents.push(Intent::ProbeMediaPaste {
            id,
            session,
            path,
            raw,
        });
    }

    /// Handles the result of a background local clipboard read.
    pub(super) fn clipboard_read(
        &mut self,
        id: u64,
        session: String,
        outcome: ClipboardOutcome,
        intents: &mut Vec<Intent>,
    ) {
        if self.local_reads.finish(id).is_none() {
            return;
        }
        match outcome {
            ClipboardOutcome::Text(text) => {
                if self.view.session == session {
                    self.write(&text);
                }
            }
            ClipboardOutcome::Empty => {
                self.tell("clipboard is empty".into());
            }
            ClipboardOutcome::Error(why) => {
                self.tell_problem(why);
            }
            ClipboardOutcome::Media { ext, data } => {
                self.clip_seq = self.clip_seq.saturating_add(1);
                let name = format!("clip-{}.{ext}", self.clip_seq);
                self.send_upload(session, name, data, None, intents);
            }
            ClipboardOutcome::File(file) => {
                self.send_upload(session, file.name, file.data, None, intents);
            }
        }
    }

    /// Handles the result of a background local file read or remote media probe.
    pub(super) fn local_file_read(
        &mut self,
        id: u64,
        session: String,
        result: Result<LocalFile, String>,
        note: Option<String>,
        intents: &mut Vec<Intent>,
    ) {
        if self.local_reads.finish(id).is_none() {
            return;
        }
        match result {
            Ok(file) => self.send_upload(session, file.name, file.data, note, intents),
            Err(why) => self.tell_problem(why),
        }
    }

    /// Falls back to pasting raw text when a remote media probe found no local
    /// supported media file.
    pub(super) fn paste_fallback(&mut self, id: u64, text: String) {
        let Some((session, _)) = self.local_reads.finish(id) else {
            return;
        };
        if self.view.session == session {
            self.write(&text);
        }
    }

    fn send_upload(
        &mut self,
        session: String,
        name: String,
        data: String,
        note: Option<String>,
        intents: &mut Vec<Intent>,
    ) {
        if self.lost.is_some() {
            self.tell_problem("not attached: there is no connection to lh yet".into());
            return;
        }
        if self.orphan && session == self.view.session {
            self.tell_problem("not attached: the session is gone".into());
            return;
        }
        self.tag += 1;
        let tag = self.tag;
        if self
            .tray
            .start_upload(tag, session.clone(), name.clone())
            .is_err()
        {
            self.tell_problem(format!("at most {FILES_LIMIT} files can be attached"));
            return;
        }
        if let Some(note) = note {
            self.upload_notes.insert(tag, note);
        }
        intents.push(Intent::Send(Up::Upload {
            tag,
            session,
            name,
            data,
        }));
    }

    /// Records a completed upload from the daemon.
    pub(super) fn uploaded(&mut self, tag: u64, session: &str, file: Uploaded) {
        let note = self.upload_notes.remove(&tag);
        if self.tray.finish_upload(tag, session, file).is_some() {
            if let Some(note) = note {
                self.tell(note);
            }
            if session == self.view.session {
                self.refresh_detach();
                self.refresh_load();
            }
        }
    }

    /// Handles a failed upload response from the daemon. Returns `true` if
    /// `tag` belonged to an upload.
    pub(super) fn upload_failed(&mut self, tag: u64, error: &WireError) -> bool {
        self.upload_notes.remove(&tag);
        let Some(pending) = self.tray.fail_upload(tag) else {
            return false;
        };
        let why = lh_view::error_words(error);
        if pending.session == self.view.session {
            self.tell_problem(format!("{}: {why}", pending.name));
        } else {
            self.tell_problem(format!(
                "{}: {}: {why}",
                self.label(&pending.session),
                pending.name
            ));
        }
        true
    }

    /// Opens the menu to remove one or all staged attachments from the shown session.
    pub(super) fn detach_menu(&mut self) {
        let items = self.detach_items();
        if items.is_empty() {
            self.tell("no files are attached".into());
            return;
        }
        self.menus.push(Stage {
            menu: Menu::new("detach · remove an attached file", items),
            kind: StageKind::Detach,
        });
    }

    /// Removes one staged attachment by slot.
    pub(super) fn detach_slot(&mut self, slot: u64) {
        let session = self.view.session.clone();
        if let Some(removed) = self.tray.detach_slot(&session, slot) {
            self.tell(format!("detached {}", removed.file.name));
        }
        self.refresh_detach();
        self.refresh_load();
    }

    /// Removes every staged attachment from the shown session.
    pub(super) fn detach_all(&mut self) {
        let session = self.view.session.clone();
        let n = self.tray.detach_all(&session);
        if n > 0 {
            let word = if n == 1 { "file" } else { "files" };
            self.tell(format!("detached {n} {word}"));
        }
        self.menus.clear();
        self.refresh_load();
    }

    pub(super) fn detach_items(&self) -> Vec<crate::menu::Item<Choice>> {
        let staged = self.tray.staged(&self.view.session);
        if staged.is_empty() {
            return Vec::new();
        }
        let mut items: Vec<_> = staged
            .iter()
            .map(|item| {
                let aside = format_bytes(item.file.bytes);
                menus::item(&item.file.name, "", aside, Choice::DetachSlot(item.slot))
            })
            .collect();
        if staged.len() > 1 {
            items.push(menus::item(
                "all",
                "remove every attached file",
                format!("{} files", staged.len()),
                Choice::DetachAll,
            ));
        }
        items
    }

    fn refresh_detach(&mut self) {
        if !self
            .menus
            .iter()
            .any(|stage| matches!(stage.kind, StageKind::Detach))
        {
            return;
        }
        let items = self.detach_items();
        if items.is_empty() {
            self.menus.clear();
            return;
        }
        if let Some(stage) = self
            .menus
            .iter_mut()
            .find(|stage| matches!(stage.kind, StageKind::Detach))
        {
            stage.menu.relist(items, |a, b| match (a, b) {
                (Choice::DetachSlot(a), Choice::DetachSlot(b)) => a == b,
                (Choice::DetachAll, Choice::DetachAll) => true,
                _ => false,
            });
        }
    }

    /// Compact one-row attachment strip rendered directly above the composer
    /// border, or `None` when the shown session has no staged or arriving files.
    pub(super) fn attachment_strip(&self, width: usize) -> Option<Line> {
        let staged = self.tray.staged(&self.view.session);
        let uploading = self.uploading_file(&self.view.session);
        if staged.is_empty() && !uploading {
            return None;
        }
        if width == 0 {
            return None;
        }
        // Named as one row of its own, so a drag over it copies what it says.
        Some(render_strip(staged, uploading, width).own(0))
    }
}

/// Renders the one-line attachment strip cleanly within `width` display columns.
pub(crate) fn render_strip(staged: &[Staged], uploading: bool, width: usize) -> Line {
    let tail = if uploading { " · uploading…" } else { "" };
    if staged.is_empty() {
        return Line::new(Style::Muted, "attached · uploading…").clip(width);
    }

    let entries: Vec<String> = staged
        .iter()
        .map(|item| {
            if item.file.bytes > 0 {
                format!("{} ({})", item.file.name, format_bytes(item.file.bytes))
            } else {
                item.file.name.clone()
            }
        })
        .collect();

    let prefix = "attached · ";
    let full = format!("{prefix}{}{tail}", entries.join(" · "));
    if columns(&full) <= width {
        return Line::new(Style::Muted, &full);
    }

    // Fit as many whole items as possible plus ` · +N more` (+ optional tail).
    let mut best: Option<String> = None;
    let mut acc = String::from(prefix);
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            acc.push_str(" · ");
        }
        acc.push_str(entry);
        let remaining = entries.len() - (index + 1);
        let suffix = if remaining > 0 {
            format!(" · +{remaining} more{tail}")
        } else {
            tail.to_owned()
        };
        let candidate = format!("{acc}{suffix}");
        if columns(&candidate) <= width {
            best = Some(candidate);
        } else {
            break;
        }
    }

    if let Some(line) = best {
        return Line::new(Style::Muted, &line);
    }

    // Ultra-narrow fallback: show count instead of truncating mid-filename.
    let word = if staged.len() == 1 { "file" } else { "files" };
    let compact = format!("attached · {} {word}{tail}", staged.len());
    Line::new(Style::Muted, &compact).clip(width)
}

/// Human-readable byte count for staged attachments.
pub(crate) fn format_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{} KiB", bytes.div_ceil(KIB))
    } else {
        format!("{bytes} B")
    }
}

/// Recognizes a bracketed paste that looks like a single local supported media
/// file path (e.g. from Finder / terminal drag-and-drop), returning the
/// unescaped path. Used only for remote (`--host`) sessions before probing the
/// local filesystem.
pub(crate) fn candidate_media_path(raw: &str) -> Option<String> {
    if raw.contains('\n') || raw.contains('\r') {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = unescape_path(trimmed);
    if !(path.starts_with('/') || path.starts_with("~/") || path.starts_with("./")) {
        return None;
    }
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    let supported = matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "pdf"
    );
    supported.then_some(path)
}

/// Strips matching surrounding single/double quotes or shell backslash-escapes
/// from a dragged/typed path.
pub(crate) fn unescape_path(input: &str) -> String {
    let bytes = input.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'))
    {
        return input[1..input.len() - 1].to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_client::protocol::UploadedKind;

    fn staged(slot: u64, name: &str, bytes: usize) -> Staged {
        Staged {
            slot,
            file: Uploaded {
                id: "a".repeat(64),
                name: name.into(),
                kind: UploadedKind::Media,
                bytes,
            },
        }
    }

    #[test]
    fn candidate_media_path_handles_shell_escapes_quotes_and_rejects_prose() {
        assert_eq!(
            candidate_media_path("/Users/alex/My\\ Shot\\ \\(1\\).png "),
            Some("/Users/alex/My Shot (1).png".into())
        );
        assert_eq!(
            candidate_media_path("'/tmp/screen shot.WEBP'"),
            Some("/tmp/screen shot.WEBP".into())
        );
        assert_eq!(
            candidate_media_path("~/Desktop/doc.pdf"),
            Some("~/Desktop/doc.pdf".into())
        );
        // Rejects non-media, multi-line, and plain relative words.
        assert_eq!(candidate_media_path("/tmp/notes.txt"), None);
        assert_eq!(candidate_media_path("/tmp/a.png\n/tmp/b.png"), None);
        assert_eq!(candidate_media_path("shot.png"), None);
        assert_eq!(candidate_media_path("please check /tmp/a.png"), None);
    }

    #[test]
    fn render_strip_truncates_cleanly_at_narrow_widths() {
        let files = vec![
            staged(1, "clip-1.png", 412 * 1024),
            staged(2, "mockup.png", 1_258_291),
            staged(3, "diagram.webp", 50 * 1024),
        ];

        let wide = render_strip(&files, false, 120).text();
        assert_eq!(
            wide,
            "attached · clip-1.png (412 KiB) · mockup.png (1.2 MiB) · diagram.webp (50 KiB)"
        );

        let mid = render_strip(&files, false, 48).text();
        assert_eq!(mid, "attached · clip-1.png (412 KiB) · +2 more");
        assert!(columns(&mid) <= 48);

        let tight = render_strip(&files, true, 30).text();
        assert!(columns(&tight) <= 30, "{tight}");
        assert!(tight.contains("3 files"), "{tight}");
    }
}
