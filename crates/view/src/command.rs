//! Everything a person can do, in one table.
//!
//! The palette lists it and runs it by name, help lists its keys, and the
//! keymap is built from it: a command exists in all three or in none, and
//! only once the app does it. A row says what the command is called, what
//! it needs, which keys reach it from where, and what it does as a value
//! the app acts on.
//!
//! What a person does rarely is two keys: `alt+g` begins a sequence, and a
//! letter completes it (`alt+g t` is the timeline). The letter is spent only
//! while the first key waits, so a rare command costs the draft no chord.

/// What the keys go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Focus {
    /// The draft: text is typed, and only chords are commands.
    Composer,
    /// The menu surface: text filters.
    Menu,
    /// An approval that waits for its answer.
    Question,
}

/// What a command needs before it runs. The menu surface asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argument {
    None,
    /// Free text, which may be empty.
    Text,
    Effort,
    /// One of what the session's grant holds of a tool.
    Held,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Back,
    On,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Line(Way),
    Page(Way),
    /// The whole history: its end, where the newest is and the view follows
    /// it, or its beginning, where the first record is.
    End(Way),
}

/// What a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    // The session.
    Send,
    Newline,
    /// Empty the whole draft, or the menu's query, from any caret: undo
    /// brings it back, and recall holds only what was sent.
    Clear,
    /// Write the draft in the person's own editor.
    Edit,
    /// Edit the conversation's context in the person's own editor.
    EditContext,
    Stop,
    /// Warm the provider's cache for this session's prefix.
    Warm,
    /// Go on by itself when the limit the last turn failed on resets, or no
    /// longer.
    Resume,
    /// Take a queued prompt back before the turn runs it.
    Withdraw,
    Compact,
    /// Stand the conversation where a branch of it was, or before a prompt.
    Timeline,
    Name,
    Effort,
    /// Go on as another profile of the owner's.
    Profile,
    /// Go on with another model of the owner's configuration, or the
    /// profile's own.
    Model,
    /// Put what commands run through in the draft, to change and send.
    Shell,
    /// Turn off for this conversation, or on again, one thing its grant
    /// holds of this tool: `mcp` or `agent`.
    Switch(Builtin),
    /// Paste an image, file, or text from the local clipboard.
    Paste,
    /// Attach a local file from the client machine to the prompt.
    Attach,
    /// Remove an attached file from the prompt.
    Detach,
    /// Put a prompt written before in the draft.
    Recall,
    /// Correct the misspelled word at the caret, or take it for a word.
    Spell,

    // The sessions.
    Sessions,
    /// A new session, of the profile typed.
    New,
    /// Go on in a copy of the session on screen.
    Fork,
    /// The session shown before this one.
    Before,
    /// The next or previous session that needs the person.
    Waiting(Way),
    /// Put a session away: the one `listed` under the cursor, or the one
    /// on screen.
    Archive {
        listed: bool,
    },
    /// Delete a session and its files: the one `listed` under the cursor,
    /// or the one on screen.
    Delete {
        listed: bool,
    },

    // Where the keys go.
    Palette,
    Help,
    Stats,
    /// A lone `esc` in the draft: nothing yet. A second one within the
    /// window opens the timeline.
    Escape,
    Quit,

    // The history.
    /// Copy the last answer, as it was recorded, to the clipboard.
    Copy,
    /// Read the block the screen begins with, all of its details open, in
    /// the person's own editor.
    Read,
    /// Find a line of the session.
    Search,
    Scroll(Scroll),
    /// Move between the prompts the model received.
    Prompt(Way),
    /// Show less or more of every session.
    Zoom,

    // The menu.
    Move(Way),
    /// Left or right in a list that is a tree: out of the row's branch, or
    /// in under it. Where the list is flat, or a query has narrowed it,
    /// the key is the query's caret.
    Tree(Way),
    Choose,
    Complete,
    Back,

    // A question.
    Allow,
    Deny,
    Explain,
    Later,
    /// Read the whole request a waiting question asks about: the call as it
    /// was recorded, why it is asked, and every input it would be given.
    /// Reading grants nothing and answers nothing.
    Review,
}

impl Action {
    /// Whether it is only how a person reads, types and chooses: moving
    /// about what is there, a line break, a step in the menu. Nothing was
    /// done by it that is worth looking back on.
    pub fn passes(self) -> bool {
        matches!(
            self,
            Self::Scroll(_)
                | Self::Prompt(_)
                | Self::Escape
                | Self::Newline
                | Self::Clear
                | Self::Move(_)
                | Self::Tree(_)
                | Self::Choose
                | Self::Complete
                | Self::Back
        )
    }
}

pub struct Command {
    /// What the palette lists and runs. Empty for what only keys reach: a
    /// motion, an answer.
    pub name: &'static str,
    pub about: &'static str,
    pub action: Action,
    /// What the menu asks for before the command runs.
    pub argument: Argument,
    /// Key sequences as `keys::parse` reads them, by focus.
    pub keys: &'static [(Focus, &'static str)],
}

const fn named(
    name: &'static str,
    about: &'static str,
    action: Action,
    argument: Argument,
    keys: &'static [(Focus, &'static str)],
) -> Command {
    Command {
        name,
        about,
        action,
        argument,
        keys,
    }
}

const fn key(
    about: &'static str,
    action: Action,
    keys: &'static [(Focus, &'static str)],
) -> Command {
    named("", about, action, Argument::None, keys)
}

use Focus::{Composer as C, Menu as M, Question as Q};
use lh_core::tool::Builtin;

pub static COMMANDS: &[Command] = &[
    // The session.
    key("send the draft", Action::Send, &[(C, "enter")]),
    // Alt+Enter and Ctrl+J break the line too, and are the draft's own: a
    // binding may not take them, so they are the composer's and not a row.
    key("break the line", Action::Newline, &[(C, "shift+enter")]),
    key(
        "empty the draft: undo brings it back",
        Action::Clear,
        &[(C, "ctrl+u"), (M, "ctrl+u")],
    ),
    named(
        "edit",
        "write the draft in your editor",
        Action::Edit,
        Argument::None,
        &[(C, "ctrl+g")],
    ),
    named(
        "context",
        "edit the conversation in your editor",
        Action::EditContext,
        Argument::None,
        &[(C, "alt+g x")],
    ),
    named(
        "stop",
        "stop the turn",
        Action::Stop,
        Argument::None,
        &[(C, "ctrl+c"), (Q, "ctrl+c")],
    ),
    named(
        "warm",
        "warm the provider's cache for this session",
        Action::Warm,
        Argument::None,
        &[(C, "alt+g k")],
    ),
    named(
        "resume",
        "go on by itself when the limit resets, or no longer",
        Action::Resume,
        Argument::None,
        &[(C, "alt+g r")],
    ),
    named(
        "withdraw",
        "take the newest queued prompt back",
        Action::Withdraw,
        Argument::None,
        &[(C, "alt+g w")],
    ),
    named(
        "compact",
        "refresh the context now",
        Action::Compact,
        Argument::None,
        &[(C, "alt+g c")],
    ),
    named(
        "timeline",
        "the conversation's branches, to stand in one again",
        Action::Timeline,
        Argument::None,
        &[(C, "alt+g t")],
    ),
    named(
        "name",
        "name the session",
        Action::Name,
        Argument::Text,
        &[(C, "alt+g i")],
    ),
    named(
        "effort",
        "change the effort",
        Action::Effort,
        Argument::Effort,
        &[(C, "alt+g e")],
    ),
    named(
        "profile",
        "go on as another profile, or as this one read again",
        Action::Profile,
        Argument::Text,
        &[(C, "alt+g p")],
    ),
    named(
        "model",
        "go on with another model, or the profile's own",
        Action::Model,
        Argument::Text,
        &[(C, "ctrl+m"), (C, "alt+g j")],
    ),
    named(
        "shell",
        "change what a shell's commands run through: the directory, the host",
        Action::Shell,
        Argument::Text,
        &[(C, "alt+g o")],
    ),
    named(
        "mcp",
        "turn an MCP server off for this conversation, or on again",
        Action::Switch(Builtin::Mcp),
        Argument::Held,
        &[(C, "alt+g m")],
    ),
    named(
        "agent",
        "change sub-agents: model, effort, max running, or turn a profile off",
        Action::Switch(Builtin::Agent),
        Argument::Held,
        &[(C, "alt+g a")],
    ),
    named(
        "paste",
        "paste an image, file, or text from the clipboard",
        Action::Paste,
        Argument::None,
        &[(C, "ctrl+v")],
    ),
    named(
        "attach",
        "attach a local file to the prompt",
        Action::Attach,
        Argument::Text,
        &[(C, "alt+g l")],
    ),
    named(
        "detach",
        "remove an attached file from the prompt",
        Action::Detach,
        Argument::None,
        &[(C, "alt+g u")],
    ),
    named(
        "recall",
        "a prompt written before, in any session, into the draft",
        Action::Recall,
        Argument::None,
        &[(C, "alt+r")],
    ),
    named(
        "spell",
        "correct a misspelled word of the draft, or add it to your words",
        Action::Spell,
        Argument::None,
        &[(C, "alt+g z")],
    ),
    // The sessions.
    named(
        "sessions",
        "every session, those that need you first",
        Action::Sessions,
        Argument::None,
        &[(C, "ctrl+s"), (Q, "ctrl+s")],
    ),
    named(
        "new",
        "a new session, on the profile and model last chosen here",
        Action::New,
        Argument::None,
        &[(C, "alt+n")],
    ),
    named(
        "fork",
        "go on in a copy of this session: this one stays as it is",
        Action::Fork,
        Argument::None,
        &[(C, "alt+g f")],
    ),
    named(
        "before",
        "the session shown before this one",
        Action::Before,
        Argument::None,
        &[(C, "ctrl+o"), (Q, "ctrl+o")],
    ),
    named(
        "archive",
        "put the session away: out of the list, kept on disk",
        Action::Archive { listed: false },
        Argument::None,
        &[(C, "alt+g b")],
    ),
    key(
        "put the session under the cursor away",
        Action::Archive { listed: true },
        &[(M, "ctrl+x")],
    ),
    named(
        "delete",
        "delete the session on screen, with its files and its agents",
        Action::Delete { listed: false },
        Argument::None,
        &[(C, "alt+g d")],
    ),
    key(
        "delete the session under the cursor",
        Action::Delete { listed: true },
        &[(M, "ctrl+d")],
    ),
    // The pair reads left to right, and neither key is one the draft
    // answers: a chord after `ESC` is Alt with that key. `alt+[` cannot be
    // one of them, since `ESC [` begins every arrow and function key.
    key(
        "the previous session that needs you",
        Action::Waiting(Way::Back),
        &[(C, "alt+,")],
    ),
    key(
        "the next session that needs you",
        Action::Waiting(Way::On),
        &[(C, "alt+.")],
    ),
    // Where the keys go.
    key(
        "every command",
        Action::Palette,
        &[(C, "ctrl+p"), (Q, "ctrl+p")],
    ),
    named(
        "help",
        "every key",
        Action::Help,
        Argument::None,
        &[(C, "alt+g h")],
    ),
    named(
        "stats",
        "usage, cost, cache, TTFT, speeds; then a range and a grouping: 7d provider",
        Action::Stats,
        Argument::Text,
        &[(C, "alt+g s")],
    ),
    key(
        "twice, go back to a point of the conversation",
        Action::Escape,
        &[(C, "esc")],
    ),
    named(
        "quit",
        "leave lh; the session goes on. Twice Ctrl+C, with nothing left to stop, leaves too",
        Action::Quit,
        Argument::None,
        &[(C, "ctrl+q"), (Q, "ctrl+q"), (M, "ctrl+q")],
    ),
    // The history. Every motion here is a scroll of the same axis: a line, a
    // screen, or the whole of it.
    key(
        "scroll a line",
        Action::Scroll(Scroll::Line(Way::On)),
        &[(C, "ctrl+down"), (Q, "down"), (Q, "j")],
    ),
    key(
        "scroll a line back",
        Action::Scroll(Scroll::Line(Way::Back)),
        &[(C, "ctrl+up"), (Q, "up"), (Q, "k")],
    ),
    key(
        "scroll a screen",
        Action::Scroll(Scroll::Page(Way::On)),
        &[(C, "pagedown"), (Q, "pagedown"), (M, "pagedown")],
    ),
    key(
        "scroll a screen back",
        Action::Scroll(Scroll::Page(Way::Back)),
        &[(C, "pageup"), (Q, "pageup"), (M, "pageup")],
    ),
    key(
        "to the end, and follow it",
        Action::Scroll(Scroll::End(Way::On)),
        &[(C, "ctrl+end")],
    ),
    key(
        "to the beginning",
        Action::Scroll(Scroll::End(Way::Back)),
        &[(C, "ctrl+home")],
    ),
    key(
        "the next prompt",
        Action::Prompt(Way::On),
        &[(C, "ctrl+pagedown")],
    ),
    key(
        "the previous prompt",
        Action::Prompt(Way::Back),
        &[(C, "ctrl+pageup")],
    ),
    named(
        "copy",
        "copy the last answer as it was recorded",
        Action::Copy,
        Argument::None,
        &[(C, "alt+y")],
    ),
    named(
        "read",
        "read what is here, whole, in your editor",
        Action::Read,
        Argument::None,
        &[(Q, "ctrl+g")],
    ),
    named(
        "search",
        "find a line of the session, and go to it",
        Action::Search,
        Argument::None,
        &[(C, "ctrl+r")],
    ),
    named(
        "zoom",
        "show more or less: the story, the steps, everything",
        Action::Zoom,
        Argument::None,
        &[(C, "ctrl+t"), (Q, "ctrl+t")],
    ),
    // The menu.
    key("down", Action::Move(Way::On), &[(M, "down"), (M, "ctrl+n")]),
    key("up", Action::Move(Way::Back), &[(M, "up"), (M, "ctrl+p")]),
    key(
        "close, or step out to the branch above",
        Action::Tree(Way::Back),
        &[(M, "left")],
    ),
    key(
        "open, step in beneath it, or on past it",
        Action::Tree(Way::On),
        &[(M, "right")],
    ),
    key("choose", Action::Choose, &[(M, "enter")]),
    key("complete", Action::Complete, &[(M, "tab")]),
    key("back", Action::Back, &[(M, "esc"), (M, "ctrl+c")]),
    // A question. Its answers are letters; a chord is what it is anywhere,
    // so the way to another session stays open.
    key("allow once", Action::Allow, &[(Q, "y")]),
    key("deny", Action::Deny, &[(Q, "n")]),
    named(
        "",
        "deny, and say what to do instead",
        Action::Explain,
        Argument::Text,
        &[(Q, "e")],
    ),
    key("answer later", Action::Later, &[(Q, "esc")]),
    named(
        "review approval",
        "read the whole request a waiting approval asks about",
        Action::Review,
        Argument::None,
        &[(C, "alt+a"), (M, "alt+a"), (Q, "alt+a")],
    ),
];
