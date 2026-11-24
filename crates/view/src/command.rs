//! Everything a person can do, in one table.
//!
//! The palette lists it and runs it by name, help lists its keys, and the
//! keymap is built from it: a command exists in all three or in none, and
//! only once the app does it. A row says what the command is called, what
//! it needs, which keys reach it from where, and what it does as a value
//! the app acts on.
use crate::{outline::Step, page::Zoom};

/// What the keys go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Focus {
    /// The draft: text is typed, and only chords are commands.
    Composer,
    /// A cursor on the history: letters are commands.
    History,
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
    /// A point of the history a rewind can go back to.
    Point,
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
    Half(Way),
    Page(Way),
}

/// A change of how much shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zooming {
    /// The next level, around.
    Next,
    /// One level, towards the story or towards everything.
    Step(Way),
    To(Zoom),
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
    Stop,
    /// Go on with a turn that did not end well.
    Continue,
    /// Warm the provider's cache for this session's prefix.
    Warm,
    /// Take a queued prompt back before the turn runs it.
    Withdraw,
    Compact,
    Rewind,
    Name,
    Effort,
    /// Go on as another profile of the owner's.
    Profile,
    /// Put what commands run through in the draft, to change and send.
    Shell,
    /// Turn off for this conversation, or on again, one thing its grant
    /// holds of this tool: `mcp` or `agent`.
    Switch(&'static str),
    /// Name a file of a mount in the draft, to send along with it.
    Load,
    /// Put a prompt written before in the draft.
    Recall,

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
    Focus(Focus),
    Quit,

    // The history.
    /// Copy the selected block with all of its details open.
    Copy,
    /// Read the selected block, all of its details open, in the person's
    /// own editor.
    Read,
    /// Find a line of the session.
    Search,
    /// The next block that holds what was last searched for.
    Again(Way),
    Step(Step),
    Scroll(Scroll),
    /// Move between the prompts the model received.
    Prompt(Way),
    Open,
    /// Close what the cursor is on, or step out of the list it is in.
    Close,
    Toggle,
    /// Show less or more of every session.
    Zoom(Zooming),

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
            Self::Step(_)
                | Self::Scroll(_)
                | Self::Prompt(_)
                | Self::Again(_)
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

use Focus::{Composer as C, History as H, Menu as M, Question as Q};

pub static COMMANDS: &[Command] = &[
    // The session.
    key("send the draft", Action::Send, &[(C, "enter")]),
    key(
        "break the line",
        Action::Newline,
        &[(C, "shift+enter"), (C, "alt+enter"), (C, "ctrl+j")],
    ),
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
        "stop",
        "stop the turn",
        Action::Stop,
        Argument::None,
        &[(H, "ctrl+c"), (C, "ctrl+c"), (Q, "ctrl+c"), (M, "ctrl+c")],
    ),
    named(
        "continue",
        "go on with a turn that failed or was stopped, as if it had not",
        Action::Continue,
        Argument::None,
        &[(H, "c")],
    ),
    named(
        "warm",
        "warm the provider's cache for this session",
        Action::Warm,
        Argument::None,
        &[],
    ),
    named(
        "withdraw",
        "take a queued prompt back",
        Action::Withdraw,
        Argument::None,
        &[],
    ),
    named(
        "compact",
        "summarize the context now, with a focus if given",
        Action::Compact,
        Argument::Text,
        &[],
    ),
    named(
        "rewind",
        "take the context back to a point",
        Action::Rewind,
        Argument::Point,
        &[(H, "r")],
    ),
    named(
        "name",
        "name the session",
        Action::Name,
        Argument::Text,
        &[],
    ),
    named(
        "effort",
        "change the effort",
        Action::Effort,
        Argument::Effort,
        &[],
    ),
    named(
        "profile",
        "go on as another profile, or as this one read again",
        Action::Profile,
        Argument::Text,
        &[],
    ),
    named(
        "shell",
        "change what a shell's commands run through: the directory, the host",
        Action::Shell,
        Argument::Text,
        &[],
    ),
    named(
        "mcp",
        "turn an MCP server off for this conversation, or on again",
        Action::Switch("mcp"),
        Argument::Held,
        &[],
    ),
    named(
        "agent",
        "turn a profile for agents off for this conversation, or on again",
        Action::Switch("agent"),
        Argument::Held,
        &[],
    ),
    named(
        "load",
        "send a file of a mount along with the prompt: @ in a draft",
        Action::Load,
        Argument::None,
        &[],
    ),
    named(
        "recall",
        "a prompt written before, in any session, into the draft",
        Action::Recall,
        Argument::None,
        &[(C, "alt+r")],
    ),
    // The sessions.
    named(
        "sessions",
        "every session, those that need you first",
        Action::Sessions,
        Argument::None,
        &[(C, "ctrl+s"), (H, "ctrl+s"), (Q, "ctrl+s")],
    ),
    named(
        "new",
        "a new session, of a profile if one is given",
        Action::New,
        Argument::Text,
        &[],
    ),
    named(
        "fork",
        "go on in a copy of this session: this one stays as it is",
        Action::Fork,
        Argument::None,
        &[],
    ),
    named(
        "before",
        "the session shown before this one",
        Action::Before,
        Argument::None,
        &[(C, "ctrl+o"), (H, "ctrl+o"), (Q, "ctrl+o")],
    ),
    named(
        "archive",
        "put the session away: out of the list, kept on disk",
        Action::Archive { listed: false },
        Argument::None,
        &[],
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
        &[],
    ),
    key(
        "delete the session under the cursor",
        Action::Delete { listed: true },
        &[(M, "ctrl+d")],
    ),
    key(
        "the next session that needs you",
        Action::Waiting(Way::On),
        &[(H, "] a"), (C, "alt+]")],
    ),
    key(
        "the previous session that needs you",
        Action::Waiting(Way::Back),
        &[(H, "[ a"), (C, "alt+[")],
    ),
    // Where the keys go.
    key(
        "every command",
        Action::Palette,
        &[(C, "ctrl+p"), (H, "ctrl+p"), (H, ":"), (Q, "ctrl+p")],
    ),
    named(
        "help",
        "every key",
        Action::Help,
        Argument::None,
        &[(H, "?")],
    ),
    key("to the history", Action::Focus(H), &[(C, "esc")]),
    key("to the draft", Action::Focus(C), &[(H, "i"), (H, "esc")]),
    named(
        "quit",
        "leave lh; the session goes on",
        Action::Quit,
        Argument::None,
        &[
            (H, "q"),
            (H, "ctrl+q"),
            (C, "ctrl+q"),
            (Q, "ctrl+q"),
            (M, "ctrl+q"),
        ],
    ),
    // The history.
    key("down", Action::Step(Step::Down), &[(H, "j"), (H, "down")]),
    key("up", Action::Step(Step::Up), &[(H, "k"), (H, "up")]),
    key("to the beginning", Action::Step(Step::First), &[(H, "g g")]),
    key(
        "to the end, and follow it",
        Action::Step(Step::Last),
        &[(H, "G")],
    ),
    key(
        "scroll a line",
        Action::Scroll(Scroll::Line(Way::On)),
        &[(H, "ctrl+e"), (C, "alt+down"), (Q, "down"), (Q, "j")],
    ),
    key(
        "scroll a line back",
        Action::Scroll(Scroll::Line(Way::Back)),
        &[(H, "ctrl+y"), (C, "alt+up"), (Q, "up"), (Q, "k")],
    ),
    key(
        "scroll half a screen",
        Action::Scroll(Scroll::Half(Way::On)),
        &[(H, "ctrl+d"), (Q, "ctrl+d")],
    ),
    key(
        "scroll half a screen back",
        Action::Scroll(Scroll::Half(Way::Back)),
        &[(H, "ctrl+u"), (Q, "ctrl+u")],
    ),
    key(
        "scroll a screen",
        Action::Scroll(Scroll::Page(Way::On)),
        &[
            (H, "pagedown"),
            (C, "pagedown"),
            (Q, "pagedown"),
            (M, "pagedown"),
        ],
    ),
    key(
        "scroll a screen back",
        Action::Scroll(Scroll::Page(Way::Back)),
        &[(H, "pageup"), (C, "pageup"), (Q, "pageup"), (M, "pageup")],
    ),
    key("the next prompt", Action::Prompt(Way::On), &[(H, "] ]")]),
    key(
        "the previous prompt",
        Action::Prompt(Way::Back),
        &[(H, "[ [")],
    ),
    key("open", Action::Open, &[(H, "l"), (H, "right")]),
    key(
        "close, or step out",
        Action::Close,
        &[(H, "h"), (H, "left")],
    ),
    key("copy", Action::Copy, &[(H, "y")]),
    key(
        "read in your editor",
        Action::Read,
        &[(H, "e"), (Q, "ctrl+g")],
    ),
    named(
        "search",
        "find a line of the session, and go to it",
        Action::Search,
        Argument::None,
        &[(H, "/"), (H, "ctrl+r"), (C, "ctrl+r")],
    ),
    key(
        "the next that holds what was searched for",
        Action::Again(Way::On),
        &[(H, "n")],
    ),
    key(
        "the previous that holds it",
        Action::Again(Way::Back),
        &[(H, "N")],
    ),
    key("open or close", Action::Toggle, &[(H, "enter")]),
    named(
        "zoom",
        "show more or less: the story, the steps, everything",
        Action::Zoom(Zooming::Next),
        Argument::None,
        &[(C, "ctrl+t"), (H, "ctrl+t"), (Q, "ctrl+t")],
    ),
    key(
        "show less",
        Action::Zoom(Zooming::Step(Way::Back)),
        &[(H, "z m")],
    ),
    key(
        "show more",
        Action::Zoom(Zooming::Step(Way::On)),
        &[(H, "z r")],
    ),
    key(
        "show the story: prompts and answers",
        Action::Zoom(Zooming::To(Zoom::Story)),
        &[(H, "z M")],
    ),
    key(
        "show everything",
        Action::Zoom(Zooming::To(Zoom::All)),
        &[(H, "z R")],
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
    key("back", Action::Back, &[(M, "esc")]),
    // A question. Its answers are letters; a chord is what it is anywhere,
    // so the way to another session or up the history stays open.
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
        &[(C, "alt+a"), (H, "alt+a"), (M, "alt+a"), (Q, "alt+a")],
    ),
];
