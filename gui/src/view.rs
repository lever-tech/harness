//! What the window shows of an [`App`], and what a press or a key does to it.
//!
//! Nothing here decides: a handler names what the person did, and the state
//! works out the rest.
use lh_web::{
    action::{Action, ReviewWay},
    state::{BlockOut, HeldOut, QuestionOut, Row},
};
use rune::{Color, Cx, El, FileDialogOptions, Key, KeyEvent, ScrollSpec, Tx, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, Kit, Markdown, PaletteSeed, TextArea,
    TextInput, glyphs,
    shell::{self, RowStatus, Sidebar, SidebarRow, SplitView, Toolbar},
};

use crate::{
    app::App,
    config::Theme,
    palette::{Item, Own, Palette, Pick, title},
    usage::{GROUPS, RANGES, Usage},
};

/// The keys of the elements that are asked to scroll or to take the keyboard.
pub const TALK: &str = "talk";
pub const COMPOSER: &str = "composer";
pub const TO_BOTTOM: &str = "to-bottom";
const QUERY: &str = "query";

/// The column the words are set to.
const MEASURE: f32 = 720.0;
const HANG: f32 = 16.0;
const INDENT: f32 = 16.0;
const MENU: f32 = 560.0;

/// Under it a window has room for one pane: a phone, or a tile.
const NARROW: f32 = 640.0;

/// The brand's two inks on its two grounds, as it writes them.
fn kit(theme: Theme, system_dark: bool) -> Kit {
    let dark = match theme {
        Theme::System => system_dark,
        Theme::Dark => true,
        Theme::Light => false,
    };
    let (ground, ink, accent) = match dark {
        true => (0x000000, 0xffffff, 0x77aacc),
        false => (0xffffff, 0x000000, 0x2b6285),
    };

    Kit::from_palette(PaletteSeed {
        bg: Color::srgb(ground),
        fg: Color::srgb(ink),
        accent: Color::srgb(accent),
    })
}

pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    app.focus(cx.window_focused());
    app.narrow.set(cx.window_size().0 < NARROW);

    let k = kit(app.theme, cx.system_dark());
    let mut toolbar = Toolbar::new().title(app.title());

    if let Some(limits) = &app.state.limits {
        let ink = tone(limits.level, &k).unwrap_or(k.c.text_muted);
        toolbar = toolbar.trailing(text(limits.text.clone()).font(k.ty.small).color(ink));
    }

    let [top, right, bottom, left] = cx.safe_area();
    // The keyboard of a phone stands over the bottom, and over what is kept
    // clear there.
    let bottom = bottom.max(cx.keyboard_inset());

    let panes = if app.narrow.get() {
        single(app, toolbar, &k)
    } else {
        SplitView::new(conversation(app, &k))
            .sidebar(&app.pane, |app: &mut App| &mut app.pane, sidebar(app, &k))
            .toolbar(toolbar)
            .titlebar_inset(cx.titlebar_inset())
            .reduced_motion(cx.is_reduced_motion())
            .build(&k)
    };

    let mut root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .pt(top)
        .pr(right)
        .pb(bottom)
        .pl(left)
        .on_drop_file_handles(|app: &mut App, files, _| app.attach(files))
        .child(panes);

    if let Some(usage) = &app.usage {
        root = root.child(spent(usage, cx.window_size().0 - left - right, &k));
    }
    if let Some(palette) = &app.palette {
        root = root.child(menu(app, palette, &k));
    }
    root
}

/// One pane at a time, and the way between the two.
fn single(app: &App, toolbar: Toolbar, k: &Kit) -> El {
    let (glyph, label) = if app.roster {
        (&glyphs::CHEVRON_RIGHT, "Conversation")
    } else {
        (&glyphs::CHEVRON_LEFT, "Sessions")
    };
    let way = IconButton::new(glyph)
        .variant(IconButtonVariant::GhostMuted)
        .label(label)
        .on_press(|app: &mut App, _: &mut Tx| app.roster = !app.roster)
        .build(k)
        .key("roster");
    let pane = if app.roster {
        sidebar(app, k).w_full().px(8.0)
    } else {
        conversation(app, k)
    };

    col()
        .w_full()
        .h_full()
        .child(toolbar.leading(way).build(k))
        .child(el().w_full().grow(1.0).min_h(0.0).child(pane))
}

/// Shows or hides the sessions, whichever way this window has them.
fn toggle_sidebar(app: &mut App) {
    if app.narrow.get() {
        app.roster = !app.roster;
    } else {
        app.pane.toggle();
    }
}

// ---- the keys that work wherever the keyboard is ----

pub fn key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if shell::is_sidebar_toggle(event) {
        toggle_sidebar(app);
    } else if event.is_command('k') {
        app.palette = Some(Palette::commands());
    } else if event.is_command('p') {
        app.palette = Some(Palette::sessions());
    } else if event.is_command('n') {
        pick(app, Pick::Open(None), tx);
    } else if event.is_command('.') {
        app.stop();
    } else if let (Key::Text(typed), None) = (&event.key, &app.palette) {
        // What is typed where nothing takes it is meant for the field: after a
        // press on a fold or on an answer, the keyboard is on neither.
        app.edit.insert(typed);
        app.written();
        tx.focus(COMPOSER, false);
    } else {
        return false;
    }
    true
}

fn pick(app: &mut App, pick: Pick, tx: &mut Tx) {
    app.palette = None;

    match pick {
        Pick::Run(name, arg) => app.run(&name, arg),
        Pick::Open(session) => app.select(session),
        Pick::Mention(name) => {
            app.edit.insert(&format!("@{name} "));
            app.written();
        }
        Pick::Own(Own::Sessions) => app.palette = Some(Palette::sessions()),
        Pick::Own(Own::Files) => app.palette = Some(Palette::files()),
        Pick::Own(Own::Attach) => choose_files(tx),
        Pick::Own(Own::Sidebar) => toggle_sidebar(app),
        Pick::Own(Own::Usage) => app.spent(|_| {}),
        Pick::Own(Own::Theme(theme)) => app.prefer(theme, app.rings),
        Pick::Own(Own::Rings(rings)) => app.prefer(app.theme, rings),
        Pick::Own(Own::FoldAll) => app.fold_all(false),
        Pick::Own(Own::UnfoldAll) => app.fold_all(true),
    }

    if app.palette.is_none() {
        app.compose(tx);
    }
}

fn choose_files(tx: &mut Tx) {
    tx.pick_files(
        FileDialogOptions::default(),
        |app: &mut App, answer, _| match answer {
            Ok(Some(files)) => app.attach(&files),
            Ok(None) => {}
            Err(error) => app.say(format!("no file was chosen: {error}")),
        },
    );
}

// ---- the sessions ----

fn sidebar(app: &App, k: &Kit) -> El {
    let new = SidebarRow::new("New session")
        .icon(&glyphs::PLUS)
        .selected(app.state.selected.is_none())
        .on_select(|app: &mut App, tx| pick(app, Pick::Open(None), tx))
        .build(k)
        .key("new");
    let list = Sidebar::new().label("Sessions").header(new);

    app.sessions
        .iter()
        .fold(list, |list, row| list.child(session(app, row, k)))
        .build(k)
}

fn session(app: &App, row: &Row, k: &Kit) -> El {
    let id = row.id.clone();
    let named = SidebarRow::new(title(row))
        .subtitle(row.summary.clone())
        .selected(app.state.selected.as_ref() == Some(&row.id))
        .on_select(move |app: &mut App, tx| pick(app, Pick::Open(Some(id.clone())), tx));
    let named = match row.attention {
        "asking" | "failed" => named.status(RowStatus::Attention),
        "unseen" => named.status(RowStatus::Unread),
        "running" => named.status(RowStatus::Busy),
        _ => named,
    };

    el().key(format!("session:{}", row.id))
        .w_full()
        .pl(INDENT * row.depth as f32)
        .child(named.build(k))
}

// ---- the conversation ----

fn conversation(app: &App, k: &Kit) -> El {
    let talk = col()
        .key(TALK)
        .w_full()
        .h_full()
        .scroll(ScrollSpec {
            stick_bottom: app.following,
        })
        .scroll_anchor()
        .on_at_bottom(App::at_bottom)
        .child(column().py(24.0).gap(10.0).children(blocks(app, k)));

    let mut pane = el().w_full().grow(1.0).min_h(0.0).child(talk);
    if !app.at_bottom {
        pane = pane.child(to_bottom(k));
    }

    col()
        .w_full()
        .h_full()
        .child(pane)
        .child(column().pb(14.0).gap(8.0).children(foot(app, k)))
}

/// The one column everything of a session stands in.
fn column() -> El {
    col()
        .w_full()
        .max_w(MEASURE + 2.0 * HANG)
        .px(HANG)
        .self_center()
}

/// The way back to the end, over what it covers: only the button itself is
/// there to be pressed or to hide anything.
fn to_bottom(k: &Kit) -> El {
    let button = Button::new("Go to bottom")
        .icon(&glyphs::CHEVRON_DOWN)
        .variant(ButtonVariant::Neutral)
        .on_press(|app: &mut App, tx: &mut Tx| {
            app.following = true;
            tx.scroll_to_bottom(TALK);
        })
        .build(k)
        .key(TO_BOTTOM);

    row()
        .pin(Some(0.0), None, Some(0.0), Some(10.0))
        .justify_center()
        .child(button)
}

fn blocks(app: &App, k: &Kit) -> Vec<El> {
    let mut shown = Vec::new();

    // Before anything of it came there is nothing for a page to stand before.
    if app.state.older && !app.blocks.is_empty() {
        shown.push(earlier(app, k));
    }
    if app.state.selected.is_some() && app.state.blank && app.blocks.is_empty() {
        shown.push(quiet("Nothing was said here yet.", k).key("blank"));
    }
    shown.extend(app.showing().into_iter().map(|part| block(app, part, k)));
    shown
}

fn earlier(app: &App, k: &Kit) -> El {
    row().w_full().justify_center().key("earlier").child(
        Button::new("Earlier")
            .variant(ButtonVariant::GhostMuted)
            .disabled(!app.state.earlier_ready)
            .on_press(|app: &mut App| {
                if let Some(session) = app.state.selected.clone() {
                    app.act(Action::Earlier { session });
                }
            })
            .build(k),
    )
}

fn quiet(words: impl Into<String>, k: &Kit) -> El {
    text(words.into())
        .font(k.ty.small)
        .color(k.c.text_muted)
        .wrap()
}

/// The ink of a word the coordinator says something stands in.
fn tone(name: &str, k: &Kit) -> Option<Color> {
    match name {
        "fault" => Some(k.c.danger.fg),
        "ask" => Some(k.c.warning.fg),
        _ => None,
    }
}

fn block(app: &App, block: &BlockOut, k: &Kit) -> El {
    let drawn = match block.kind.as_str() {
        "you" | "queued" => said(app, block, k),
        "answer" => Markdown::new(block.text.as_str())
            .selectable(true)
            .streaming(block.active)
            .on_link_tx(|_: &mut App, url: &str, tx: &mut Tx| {
                // Only what a browser opens: a file or a program is not a link.
                if url.starts_with("https://") || url.starts_with("http://") {
                    let _ = tx.open_url(url);
                }
            })
            .build(k),
        _ if app.folds(block) => fold(app, block, k),
        _ => {
            let words = if block.text.is_empty() {
                &block.head
            } else {
                &block.text
            };
            let ink = tone(&block.tone, k).unwrap_or(k.c.text_muted);
            text(words.clone())
                .font(k.ty.small)
                .color(ink)
                .wrap_anywhere()
                .selectable(true)
        }
    };
    let held = block.files.iter().map(|file| held(app, file, k));

    col()
        .key(block.id.clone())
        .w_full()
        .gap(4.0)
        .pl(INDENT * block.depth as f32)
        .child(drawn)
        .children(held)
}

/// A file a block holds. In a page an image is drawn where it stands, and any
/// file is saved by pressing it; a window has no server to have one from.
#[cfg(target_arch = "wasm32")]
fn held(app: &App, file: &HeldOut, k: &Kit) -> El {
    use crate::platform;

    let Some(session) = app.state.selected.clone() else {
        return quiet(named(file), k);
    };
    let label = format!("Save {}", named(file));
    let shown = match (&app.images, drawn(file, app.narrow.get())) {
        (Some(images), Some((width, height))) => {
            let address = platform::address(&session, file);
            el().size(width, height)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .pixels(images.url(&address, width, 1.0).pixels())
        }
        _ => quiet(label.clone(), k),
    };
    let saved = file.clone();

    shown
        .key(format!("held:{}", file.sha256))
        .role("button")
        .label(label)
        .focusable(true)
        .on_press(move |_: &mut App| platform::save(&session, &saved))
}

#[cfg(not(target_arch = "wasm32"))]
fn held(_: &App, file: &HeldOut, k: &Kit) -> El {
    quiet(named(file), k)
}

/// The size an image is drawn at where it stands: its own, or what there is
/// room for. None is a file with no picture a browser is sure to have.
#[cfg(any(target_arch = "wasm32", test))]
pub fn drawn(file: &HeldOut, narrow: bool) -> Option<(f32, f32)> {
    const DRAWN: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    const TALL: f32 = 360.0;

    // The most bytes drawn unasked: a larger one is a file to save.
    const MOST: u64 = 32 * 1024 * 1024;

    let (width, height) = (file.width as f32, file.height as f32);
    if !DRAWN.contains(&file.kind.as_str()) || file.bytes > MOST || width * height == 0.0 {
        return None;
    }
    let wide = if narrow { 320.0 } else { MEASURE };
    let by = (wide / width).min(TALL / height).min(1.0);

    Some(((width * by).max(1.0), (height * by).max(1.0)))
}

fn named(file: &HeldOut) -> String {
    let size = match file.bytes {
        bytes if bytes < 1024 => format!("{bytes} B"),
        bytes if bytes < 1024 * 1024 => format!("{} KiB", bytes / 1024),
        bytes => format!("{} MiB", bytes / 1024 / 1024),
    };
    format!("{} · {size}", file.name)
}

/// The words of a prompt: one that waits says so and them in its head,
/// having no part in the history yet.
pub fn prompt(block: &BlockOut) -> &str {
    if block.text.is_empty() {
        &block.head
    } else {
        &block.text
    }
}

/// A prompt of the person's, and the way back to before it.
fn said(app: &App, block: &BlockOut, k: &Kit) -> El {
    let ink = if block.kind == "queued" {
        k.c.text_muted
    } else {
        k.c.text_base
    };
    let words = text(prompt(block))
        .font(k.ty.body)
        .color(ink)
        .wrap_anywhere()
        .selectable(true)
        .grow(1.0)
        .min_w(0.0);
    let mut plane = row()
        .w_full()
        .gap(8.0)
        .items_start()
        .padding(12.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .child(words);

    if app.state.rewindable.contains(&block.id) {
        let id = block.id.clone();
        plane = plane.child(
            IconButton::new(&glyphs::CHEVRONS_LEFT)
                .variant(IconButtonVariant::GhostMuted)
                .help("Go back to before this")
                .label("Go back to before this")
                .on_press(move |app: &mut App| {
                    if let Some(session) = app.state.selected.clone() {
                        app.act(Action::Rewind {
                            session,
                            block: id.clone(),
                        });
                    }
                })
                .build(k)
                .key(format!("back:{}", block.id)),
        );
    }
    plane
}

/// A row that opens: what it is in one line, and what it holds under that.
fn fold(app: &App, block: &BlockOut, k: &Kit) -> El {
    let open = app.is_open(block);
    let ink = tone(&block.tone, k).unwrap_or(if block.active {
        k.c.text_base
    } else {
        k.c.text_muted
    });
    let id = block.id.clone();
    let mark = if open {
        &glyphs::CHEVRON_DOWN
    } else {
        &glyphs::CHEVRON_RIGHT
    };
    let words = if block.head.is_empty() {
        &block.kind
    } else {
        &block.head
    };

    let head = row()
        .key(format!("fold:{}", block.id))
        .role("button")
        .label(words.clone())
        .expanded(open)
        .focusable(true)
        .w_full()
        .gap(6.0)
        .py(2.0)
        .center_y()
        .on_press(move |app: &mut App| app.toggle(&id))
        .child(rune::icon(mark, 12.0).color(k.c.icon_muted))
        .child(
            text(words.clone())
                .font(k.ty.ui)
                .color(ink)
                .grow(1.0)
                .min_w(0.0)
                .max_lines(1),
        );

    let mut whole = col().w_full().gap(4.0).child(head);
    if open && !block.group && !block.text.is_empty() {
        whole = whole.child(
            text(block.text.clone())
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .wrap_anywhere()
                .selectable(true)
                .pl(18.0),
        );
    }
    whole
}

// ---- under the conversation ----

fn foot(app: &App, k: &Kit) -> Vec<El> {
    let mut parts = Vec::new();

    if let Some(question) = &app.state.question {
        parts.push(asked(question, k));
    }
    if let Some(lost) = &app.state.recovered {
        parts.push(
            banner(format!("Not known to have been sent: {}", lost.text), k)
                .key("recovered")
                .child(small("Take it back").on_press(App::recover).build(k))
                .child(
                    small("Discard")
                        .on_press(|app: &mut App| app.act(Action::DismissRecovered))
                        .build(k),
                ),
        );
    }
    if let Some(pending) = app
        .state
        .pending
        .as_ref()
        .filter(|pending| pending.uncertain)
    {
        parts.push(
            banner(format!("It may not have arrived: {}", pending.text), k)
                .key("pending")
                .child(
                    small("Send again")
                        .on_press(|app: &mut App| app.act(Action::RetryPrompt))
                        .build(k),
                ),
        );
    }
    if let Some((words, trouble)) = app.standing() {
        let ink = if trouble {
            k.c.danger.fg
        } else {
            k.c.text_muted
        };
        let words = text(words)
            .key("notice")
            .font(k.ty.small)
            .color(ink)
            .wrap_anywhere()
            .selectable(true)
            .grow(1.0)
            .min_w(0.0);
        let mut line = row().w_full().gap(8.0).center_y().child(words);

        if !app.gone.is_empty() {
            line = line.child(
                small("Try again")
                    .on_press(App::try_again)
                    .build(k)
                    .key("try-again"),
            );
        }
        parts.push(line);
    }
    parts.push(composer(app, k));
    parts.push(status(app, k));
    parts
}

fn banner(words: String, k: &Kit) -> El {
    row()
        .w_full()
        .gap(8.0)
        .center_y()
        .padding(8.0)
        .radius(k.radius.md)
        .border(1.0, k.c.border_base)
        .child(
            text(words)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap_anywhere()
                .max_lines(3)
                .grow(1.0)
                .min_w(0.0),
        )
}

fn small(label: &str) -> Button {
    Button::new(label.to_owned()).variant(ButtonVariant::Outline)
}

/// The call that waits for the person, whole: nothing it would run is cut.
fn asked(question: &QuestionOut, k: &Kit) -> El {
    let who = match &question.from {
        Some(child) => format!("{child} asks to run {}", question.tool),
        None => format!("Run {}?", question.tool),
    };
    let mono = |words: &str| {
        text(words.to_owned())
            .font(k.ty.mono)
            .color(k.c.text_base)
            .wrap_anywhere()
            .selectable(true)
    };
    let mut whole = col()
        .key("asked-words")
        .w_full()
        .gap(6.0)
        .max_h(280.0)
        .scroll(ScrollSpec::default())
        .child(text(who).font(k.ty.ui_medium).color(k.c.warning.fg))
        .child(mono(&question.call));

    for words in [&question.asks, &question.why, &question.loads] {
        if !words.is_empty() {
            whole = whole.child(quiet(words.clone(), k).wrap_anywhere());
        }
    }

    let mut answers = row()
        .gap(8.0)
        .center_y()
        .child(
            Button::new("Allow")
                .variant(ButtonVariant::Contrast)
                .on_press(|app: &mut App| app.answer(true))
                .build(k)
                .key("allow"),
        )
        .child(
            Button::new("Refuse")
                .variant(ButtonVariant::Outline)
                .on_press(|app: &mut App| app.answer(false))
                .build(k)
                .key("refuse"),
        );

    if let (Some(at), Some(count)) = (question.index, question.queued) {
        answers = answers
            .child(
                small("Previous")
                    .on_press(|app: &mut App| app.review(ReviewWay::Prev))
                    .build(k),
            )
            .child(quiet(format!("{at} of {count}"), k))
            .child(
                small("Next")
                    .on_press(|app: &mut App| app.review(ReviewWay::Next))
                    .build(k),
            );
    }

    col()
        .key("asked")
        .w_full()
        .gap(10.0)
        .padding(12.0)
        .radius(k.radius.md)
        .border(1.0, k.c.warning.fg)
        .child(whole)
        .child(answers)
}

fn composer(app: &App, k: &Kit) -> El {
    let hint = match app.state.question {
        Some(_) => "why not, where you refuse",
        None => "message",
    };
    let field = TextArea::new(&app.edit)
        .label("Message")
        .placeholder(hint)
        .auto_grow(1, 12)
        .plain()
        .width(None)
        .return_inserts_newline(false)
        .on_edit(|app: &mut App| &mut app.edit)
        .on_change(|app: &mut App, _: &mut Tx| app.written())
        .on_submit(|app: &mut App, _: &mut Tx| app.submit())
        .build(k)
        .key(COMPOSER);

    let mut act = row().w_full().gap(6.0).center_y().child(
        IconButton::new(&glyphs::PLUS)
            .variant(IconButtonVariant::GhostMuted)
            .label("Attach a file")
            .help("Attach a file")
            .on_press(|_: &mut App, tx: &mut Tx| choose_files(tx))
            .build(k)
            .key("attach"),
    );
    act = act.child(
        IconButton::new(&glyphs::CHEVRON_UP)
            .variant(IconButtonVariant::GhostMuted)
            .label("Commands")
            .help("Commands")
            .on_press(|app: &mut App, _: &mut Tx| app.palette = Some(Palette::commands()))
            .build(k)
            .key("commands"),
    );
    act = act.children(app.files().into_iter().map(|(name, slot)| {
        let shown = name.clone();
        Button::new(name)
            .variant(ButtonVariant::Outline)
            .icon(&glyphs::CLOSE)
            .on_press(move |app: &mut App| app.detach(slot))
            .build(k)
            .key(format!("file:{slot:?}:{shown}"))
    }));
    act = act.child(el().grow(1.0));

    if app.state.stop_token.is_some() {
        act = act.child(
            Button::new("Stop")
                .variant(ButtonVariant::Outline)
                .on_press(App::stop)
                .build(k)
                .key("stop"),
        );
    }
    act = act.child(
        Button::new(app.sends())
            .variant(ButtonVariant::Contrast)
            .disabled(!app.sendable())
            .on_press(App::submit)
            .build(k)
            .key("send"),
    );

    col()
        .w_full()
        .gap(6.0)
        .padding(8.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        // The frame looks like the field, so a press on it is one on the field.
        .on_press(|_: &mut App, tx: &mut Tx| tx.focus(COMPOSER, false))
        .child(field)
        .child(act)
}

/// What the session runs on and what it is doing, in one line.
fn status(app: &App, k: &Kit) -> El {
    let doing = app.doing();
    let mut line = row().w_full().gap(12.0).center_y().px(4.0);

    if !doing.is_empty() {
        line = line.child(
            text(doing)
                .key("doing")
                .font(k.ty.small)
                .color(k.c.text_base)
                .max_lines(1),
        );
    }
    let meta = app.runs_on();

    line.child(
        text(meta)
            .key("meta")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .max_lines(1)
            .grow(1.0)
            .min_w(0.0),
    )
}

// ---- what was spent ----

/// The report in columns of one width, as a terminal has it.
fn spent(usage: &Usage, room: f32, k: &Kit) -> El {
    const PAD: f32 = 16.0;
    const AROUND: f32 = 12.0;

    // How far one letter of the fixed face moves the line, at its size.
    let letter = k.ty.mono.size * 0.6;
    let width = (room - 2.0 * AROUND).min(820.0);
    let columns = ((width - 2.0 * PAD - 2.0) / letter).max(24.0) as usize;

    let choice = |label: &'static str, on: bool| {
        Button::new(label).variant(match on {
            true => ButtonVariant::Neutral,
            false => ButtonVariant::GhostMuted,
        })
    };
    let ranges = RANGES.into_iter().map(|range| {
        choice(range, usage.range == range)
            .on_press(move |app: &mut App| app.spent(|usage| usage.range = range))
            .build(k)
            .key(format!("range:{range}"))
    });
    let groups = GROUPS.into_iter().map(|group| {
        choice(group.label(), usage.group == group)
            .on_press(move |app: &mut App| app.spent(|usage| usage.group = group))
            .build(k)
            .key(format!("group:{}", group.label()))
    });
    let close = IconButton::new(&glyphs::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .label("Close")
        .on_press(|app: &mut App, _: &mut Tx| app.usage = None)
        .build(k)
        .key("close-spent");

    let head = row()
        .w_full()
        .center_y()
        .child(row().gap(2.0).children(ranges))
        .child(el().grow(1.0))
        .child(close);
    let report = text(usage.text(columns))
        .font(k.ty.mono)
        .color(k.c.text_base)
        .nowrap()
        .selectable(true);

    let panel = col()
        .key("spent")
        .w_full()
        .max_w(width)
        .max_h_full()
        .gap(8.0)
        .padding(PAD)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(head)
        .child(row().w_full().gap(2.0).children(groups))
        .child(
            col()
                .key("report")
                .w_full()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(report),
        )
        .modal(true, |app: &mut App| app.usage = None);

    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .padding(AROUND)
        .items_center()
        .justify_center()
        .child(panel)
}

// ---- the menu ----

fn menu(app: &App, palette: &Palette, k: &Kit) -> El {
    let items = palette.items(app);
    let count = items.len();
    let rows = (items.iter().enumerate().rev())
        .map(|(at, item)| choice(item, at, palette.at == Some(at), k));

    let list = col()
        .key("choices")
        .w_full()
        .max_h(360.0)
        .scroll(ScrollSpec::stick_bottom())
        .children(rows);
    let query = TextInput::new(&palette.edit)
        .label(palette.hint().to_owned())
        .placeholder(palette.hint().to_owned())
        .width(None)
        .on_edit(|app: &mut App| match &mut app.palette {
            Some(palette) => &mut palette.edit,
            None => &mut app.edit,
        })
        .on_change(|app: &mut App, _: &mut Tx| {
            if let Some(palette) = &mut app.palette {
                palette.typed();
            }
        })
        .on_submit(|app: &mut App, tx: &mut Tx| {
            let chosen = app.palette.as_ref().and_then(|palette| palette.picked(app));
            if let Some(chosen) = chosen {
                pick(app, chosen, tx);
            }
        })
        .on_key(move |app: &mut App, event: &KeyEvent, tx: &mut Tx| {
            let up = match event.key {
                Key::Up => true,
                Key::Down => false,
                _ => return false,
            };
            if let Some(palette) = &mut app.palette {
                palette.step(up, count);
                if let Some(at) = palette.at {
                    tx.scroll_into_view(format!("choice:{at}"));
                }
            }
            true
        })
        .build(k)
        .key(QUERY);

    let panel = col()
        .key("menu")
        .w_full()
        .max_w(MENU)
        .gap(6.0)
        .padding(8.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(list)
        .child(query)
        .modal(true, |app: &mut App| app.palette = None);

    col()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .padding(24.0)
        .items_center()
        .justify_center()
        .child(panel)
}

fn choice(item: &Item, at: usize, chosen: bool, k: &Kit) -> El {
    let taken = item.pick.clone();
    let line = row()
        .key(format!("choice:{at}"))
        .role("option")
        .label(item.name.clone())
        .w_full()
        .gap(12.0)
        .px(10.0)
        .py(6.0)
        .radius(k.radius.sm)
        .center_y()
        .on_press(move |app: &mut App, tx: &mut Tx| pick(app, taken.clone(), tx))
        .child(
            text(item.name.clone())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .max_lines(1),
        )
        .child(
            text(item.about.clone())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .max_lines(1)
                .grow(1.0)
                .min_w(0.0),
        );

    if chosen {
        line.fill(k.c.layer_03)
    } else {
        line
    }
}
