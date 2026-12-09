//! TUI attachment lifecycle: Ctrl+V clipboard paste, `/attach`, `/detach`,
//! compact strip above the composer border, `@` completion, refusal &
//! withdrawal recovery, per-session scoping, and remote `--host` media drops.
use super::*;
use crate::app::sessions::brief;
use lh_core::{
    media::{Kind as MediaKind, Media},
    record::InputOrigin,
};
use lh_session::{
    protocol::{Attached, Uploaded, UploadedKind, WireError},
    record::Accepted,
};
use lh_view::app::{ClipboardOutcome, LocalFile};

fn draft(app: &mut App) -> String {
    app.screen(0)
        .lines
        .last()
        .map(Line::text)
        .unwrap_or_default()
}

fn uploaded(hex: &str, name: &str, bytes: usize) -> Uploaded {
    Uploaded {
        id: hex.repeat(64),
        name: name.into(),
        kind: UploadedKind::Media,
        bytes,
    }
}

fn remote_app() -> App {
    let mut orig = origin();
    orig.remote = true;
    let mut app = App::new("root".into(), ME.into(), orig, Env::default(), 80, 18).unwrap();
    app.open();
    app.handle(head(0), 0);
    app
}

fn find_upload(intents: &[Intent]) -> Option<(u64, String, String)> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Upload {
            tag, session, name, ..
        }) => Some((*tag, session.clone(), name.clone())),
        _ => None,
    })
}

fn find_prompt(intents: &[Intent]) -> Option<(u64, String, Vec<Attached>)> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Prompt {
            tag, text, files, ..
        }) => Some((*tag, text.clone(), files.clone())),
        _ => None,
    })
}

fn run_command(app: &mut App, name: &str) -> Vec<Intent> {
    let mut out = press(app, Key::control('p'));
    for ch in name.chars() {
        out.extend(press(app, char(ch)));
    }
    out.extend(press(app, Key::new(Code::Enter)));
    out
}

#[test]
fn ctrl_v_clipboard_image_stages_strip_blocks_in_flight_send_and_sends_media_only() {
    let mut app = following();

    // Strip is hidden when nothing is attached or uploading.
    assert!(!text(&mut app).contains("attached ·"));

    // Ctrl+V requests a background local clipboard read.
    let intents = press(&mut app, Key::control('v'));
    let (id, session) = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadClipboard { id, session } => Some((*id, session.clone())),
            _ => None,
        })
        .expect("ReadClipboard intent");
    assert_eq!(session, "root");

    // Pressing Enter while the clipboard read is in flight is blocked.
    let blocked = press(&mut app, Key::new(Code::Enter));
    assert!(find_prompt(&blocked).is_none());
    assert!(text(&mut app).contains("not sent: a file is still arriving"));

    // Delivering clipboard PNG starts an Up::Upload as clip-1.png.
    let intents = app.handle(
        Occurrence::Clipboard {
            id,
            session: "root".into(),
            outcome: ClipboardOutcome::Media {
                ext: "png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        },
        10,
    );
    let (upload_tag, upload_session, name) = find_upload(&intents).expect("Up::Upload");
    assert_eq!(upload_session, "root");
    assert_eq!(name, "clip-1.png");

    // While upload is in flight, strip shows uploading and Enter is still blocked.
    let screen = app.screen(10);
    let rows: Vec<String> = screen.lines.iter().map(Line::text).collect();
    assert!(
        rows.iter().any(|r| r.contains("attached · uploading…")),
        "{rows:?}"
    );
    let blocked = press(&mut app, Key::new(Code::Enter));
    assert!(find_prompt(&blocked).is_none());
    assert!(text(&mut app).contains("not sent: a file is still arriving"));

    // Upload completes: strip sits directly above the composer border, caret stays on draft row.
    app.handle(
        Occurrence::Down(Down::Uploaded {
            tag: upload_tag,
            session: "root".into(),
            file: uploaded("a", "clip-1.png", 412 * 1024),
        }),
        20,
    );
    let screen = app.screen(20);
    let rows: Vec<String> = screen.lines.iter().map(Line::text).collect();
    let strip_row = rows
        .iter()
        .position(|r| r.contains("attached · clip-1.png (412 KiB)"))
        .expect("strip row");
    assert!(
        rows[strip_row + 1].contains('─'),
        "border sits directly below strip: {:?}",
        &rows[strip_row..]
    );
    let (caret_row, _) = screen.caret.expect("composer caret");
    assert_eq!(usize::from(caret_row), strip_row + 2);

    // Media-only send (empty composer text) succeeds and hides the strip again.
    let sent = press(&mut app, Key::new(Code::Enter));
    let (_, prompt_text, files) = find_prompt(&sent).expect("Up::Prompt");
    assert_eq!(prompt_text, "");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "clip-1.png");
    assert!(!text(&mut app).contains("attached ·"));
}

#[test]
fn ctrl_v_falls_back_to_plain_text_even_when_offline() {
    let mut app = following();
    app.handle(Occurrence::Lost(None), 10);

    let intents = press(&mut app, Key::control('v'));
    let id = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadClipboard { id, .. } => Some(*id),
            _ => None,
        })
        .expect("ReadClipboard");

    app.handle(
        Occurrence::Clipboard {
            id,
            session: "root".into(),
            outcome: ClipboardOutcome::Text("hello clip".into()),
        },
        20,
    );
    assert!(draft(&mut app).contains("hello clip"));
}

#[test]
fn attach_command_at_completion_and_detach_menu() {
    let mut app = following();

    // Run `/attach /tmp/mockup.png`.
    let mut intents = run_command(&mut app, "attach");
    assert_eq!(app.focus(), Focus::Menu);
    for ch in "/tmp/mockup.png".chars() {
        intents.extend(press(&mut app, char(ch)));
    }
    intents.extend(press(&mut app, Key::new(Code::Enter)));

    let (read_id, path) = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadFile { id, path, .. } => Some((*id, path.clone())),
            _ => None,
        })
        .expect("ReadFile");
    assert_eq!(path, "/tmp/mockup.png");

    let intents = app.handle(
        Occurrence::LocalFile {
            id: read_id,
            session: "root".into(),
            result: Ok(LocalFile {
                name: "mockup.png".into(),
                data: "iVBORw0KGgo=".into(),
            }),
            note: None,
        },
        10,
    );
    let (tag1, _, _) = find_upload(&intents).expect("upload 1");
    app.handle(
        Occurrence::Down(Down::Uploaded {
            tag: tag1,
            session: "root".into(),
            file: uploaded("a", "mockup.png", 1024),
        }),
        20,
    );

    // Stage a second file via Ctrl+V.
    let intents = press(&mut app, Key::control('v'));
    let clip_id = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadClipboard { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();
    let intents = app.handle(
        Occurrence::Clipboard {
            id: clip_id,
            session: "root".into(),
            outcome: ClipboardOutcome::Media {
                ext: "png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        },
        30,
    );
    let (tag2, _, _) = find_upload(&intents).expect("upload 2");
    app.handle(
        Occurrence::Down(Down::Uploaded {
            tag: tag2,
            session: "root".into(),
            file: uploaded("b", "clip-1.png", 2048),
        }),
        40,
    );

    // Typing `@` offers staged attachment names even with no mount files,
    // inserting plain filename text (no magic token or `@` sigil).
    kind(&mut app, "compare ");
    press(&mut app, char('@'));
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).contains("mockup.png"));
    // The cursor opens at the foot, on the newest file; up to the first.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Enter));
    assert_eq!(app.focus(), Focus::Composer);
    assert!(
        draft(&mut app).contains("compare mockup.png "),
        "draft was: {:?}",
        draft(&mut app)
    );

    // `/detach` opens a menu listing both files plus `all`.
    run_command(&mut app, "detach");
    assert_eq!(app.focus(), Focus::Menu);
    let menu_screen = text(&mut app);
    assert!(menu_screen.contains("mockup.png"));
    assert!(menu_screen.contains("clip-1.png"));
    assert!(menu_screen.contains("all"));

    // Detach the first item (`mockup.png`), then single Esc exits detach
    // back to composer. The cursor opens at the foot, on `all`; up twice
    // to the first file.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Enter));
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::Composer);
    let screen = text(&mut app);
    assert!(!screen.contains("mockup.png ("));
    assert!(screen.contains("attached · clip-1.png (2 KiB)"));
}

#[test]
fn refused_and_withdrawn_prompts_restore_attachments_and_session_switch_preserves_tray() {
    let mut app = following();
    // Register a second session so we can switch between them.
    app.handle(
        Occurrence::Down(Down::Briefs {
            briefs: vec![brief("root", 0), brief("other", 0)],
        }),
        0,
    );

    // Stage an attachment on `root`.
    let intents = press(&mut app, Key::control('v'));
    let clip_id = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadClipboard { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();
    let intents = app.handle(
        Occurrence::Clipboard {
            id: clip_id,
            session: "root".into(),
            outcome: ClipboardOutcome::Media {
                ext: "png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        },
        10,
    );
    let (upload_tag, _, _) = find_upload(&intents).unwrap();
    app.handle(
        Occurrence::Down(Down::Uploaded {
            tag: upload_tag,
            session: "root".into(),
            file: uploaded("a", "clip-1.png", 500),
        }),
        20,
    );
    assert!(text(&mut app).contains("attached · clip-1.png (500 B)"));

    // Switch to `other`: strip disappears; switch back via Ctrl+O: strip returns.
    press(&mut app, Key::control('s'));
    for ch in "other".chars() {
        press(&mut app, char(ch));
    }
    press(&mut app, Key::new(Code::Enter));
    assert_eq!(app.session(), "other");
    assert!(!text(&mut app).contains("attached ·"));

    press(&mut app, Key::control('o'));
    assert_eq!(app.session(), "root");
    assert!(text(&mut app).contains("attached · clip-1.png (500 B)"));

    // Send prompt with file, then refuse it: both text and file come back.
    kind(&mut app, "inspect this");
    let sent = press(&mut app, Key::new(Code::Enter));
    let (prompt_tag, _, files) = find_prompt(&sent).expect("Up::Prompt");
    assert_eq!(files.len(), 1);
    assert!(!text(&mut app).contains("attached ·"));

    app.handle(
        Occurrence::Down(Down::Failed {
            tag: prompt_tag,
            error: WireError::new("UnsupportedMedia", "this model does not read images", None),
        }),
        30,
    );
    assert!(draft(&mut app).contains("inspect this"));
    assert!(text(&mut app).contains("attached · clip-1.png (500 B)"));

    // Clear draft & detach, then verify Record::Withdrawn restores media files too.
    press(&mut app, Key::control('u'));
    run_command(&mut app, "detach");
    press(&mut app, Key::new(Code::Enter));
    assert!(!text(&mut app).contains("attached ·"));

    let mut glance = Glance::default();
    glance.queue.push(Accepted {
        id: 42,
        client: ME.into(),
        key: 99,
        text: "queued with img".into(),
        own: None,
        files: vec![Media {
            sha256: "d".repeat(64),
            kind: MediaKind::Png,
            name: Some("restored.png".into()),
            bytes: 4096,
            width: 64,
            height: 64,
        }],
        at_ms: 0,
        origin: InputOrigin::View,
    });
    app.handle(
        event(Event::Head {
            next: 5,
            glance: Box::new(glance),
            status: Some(Status {
                run: 1,
                phase: Phase::Thinking,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: 0,
                turn_elapsed_ms: 0,
                attempt: 1,
                retry: None,
                call: None,
            }),
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        40,
    );
    app.handle(
        event(Event::Record {
            seq: 5,
            record: Arc::new(Record::Withdrawn { inputs: vec![42] }),
        }),
        50,
    );
    assert!(draft(&mut app).contains("queued with img"));
    assert!(text(&mut app).contains("attached · restored.png (4 KiB)"));
}

#[test]
fn remote_session_probes_single_media_path_paste_while_local_pastes_verbatim() {
    // Local session: bracketed paste of a media path stays verbatim text.
    let mut local = following();
    let intents = local.handle(Occurrence::Paste("/tmp/My\\ Logo.png".into()), 10);
    assert!(intents.is_empty());
    assert!(draft(&mut local).contains("/tmp/My\\ Logo.png"));

    // Remote (--host) session: single media path paste probes local disk.
    let mut remote = remote_app();
    let intents = remote.handle(Occurrence::Paste("/tmp/My\\ Logo.png".into()), 10);
    let (probe_id, path, raw) = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ProbeMediaPaste { id, path, raw, .. } => Some((*id, path.clone(), raw.clone())),
            _ => None,
        })
        .expect("ProbeMediaPaste");
    assert_eq!(path, "/tmp/My Logo.png");
    assert_eq!(raw, "/tmp/My\\ Logo.png");

    // If local file exists & is media, it uploads and announces the remote note.
    let intents = remote.handle(
        Occurrence::LocalFile {
            id: probe_id,
            session: "root".into(),
            result: Ok(LocalFile {
                name: "My Logo.png".into(),
                data: "iVBORw0KGgo=".into(),
            }),
            note: Some("attached My Logo.png · local path not on remote host".into()),
        },
        20,
    );
    let (tag, _, _) = find_upload(&intents).expect("Up::Upload");
    remote.handle(
        Occurrence::Down(Down::Uploaded {
            tag,
            session: "root".into(),
            file: uploaded("e", "My-Logo.png", 1024),
        }),
        30,
    );
    let screen = text(&mut remote);
    assert!(screen.contains("attached My Logo.png · local path not on remote host"));
    assert!(screen.contains("attached · My-Logo.png (1 KiB)"));

    // If a remote paste is NOT a local media file, PasteFallback puts raw text in composer.
    let intents = remote.handle(Occurrence::Paste("/tmp/missing.png".into()), 40);
    let probe2 = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ProbeMediaPaste { id, .. } => Some(*id),
            _ => None,
        })
        .expect("ProbeMediaPaste 2");
    remote.handle(
        Occurrence::PasteFallback {
            id: probe2,
            text: "/tmp/missing.png".into(),
        },
        50,
    );
    assert!(draft(&mut remote).contains("/tmp/missing.png"));
}

#[test]
fn stale_local_reads_for_a_departed_session_are_ignored() {
    let mut app = following();
    app.handle(
        Occurrence::Down(Down::Briefs {
            briefs: vec![brief("root", 0), brief("other", 0)],
        }),
        0,
    );

    let intents = press(&mut app, Key::control('v'));
    let id = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::ReadClipboard { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();

    // Session departs before the background clipboard read finishes.
    app.handle(
        Occurrence::Down(Down::Deleted {
            sessions: vec!["root".into()],
        }),
        10,
    );

    let late = app.handle(
        Occurrence::Clipboard {
            id,
            session: "root".into(),
            outcome: ClipboardOutcome::Media {
                ext: "png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        },
        20,
    );
    assert!(
        find_upload(&late).is_none(),
        "must not upload to departed session: {late:?}"
    );
}
