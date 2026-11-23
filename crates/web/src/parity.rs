//! Every command a person has, and what a page does for it.
//!
//! The inventory is taken from [`lh_view::command::COMMANDS`], which is
//! everything a person can do in either client: one entry here per distinct
//! action there, and none twice. A page does not advertise what it has not
//! got, so each entry says what the page does and from which milestone.
//!
//! `A` is the vertical slice this crate is the state of: the list and a
//! conversation, reading and paging, sending and streaming, status, stop,
//! switching, and answering what a turn asks. `B` is everyday control and
//! `C` is parity, where no entry may be left undone.
//!
//! Terminal motion is not a page's work: real scrolling, real focus and the
//! tab's own close replace a cursor, a page of rows and a quit key. Those say
//! so, rather than claiming a page button nothing would press.
use lh_view::command::Action;

/// One command, what a page does for it, and when.
struct Entry {
    action: Action,
    /// What a person does in the page for it.
    mapping: &'static str,
    /// The milestone it is reachable in: `A`, `B` or `C`.
    milestone: char,
}

const fn done(action: Action, mapping: &'static str, milestone: char) -> Entry {
    Entry {
        action,
        mapping,
        milestone,
    }
}

use Action::{
    Again, Allow, Archive, Back, Before, Choose, Clear, Close, Compact, Complete, Continue, Copy,
    Delete, Deny, Edit, Effort, Explain, Focus, Fork, Help, Later, Load, Move, Name, New, Newline,
    Open, Palette, Profile, Prompt, Quit, Read, Recall, Review, Rewind, Scroll, Search, Send,
    Sessions, Shell, Step, Stop, Switch, Toggle, Tree, Waiting, Warm, Withdraw, Zoom,
};
use lh_view::{
    command::{Focus as F, Scroll as S, Way, Zooming},
    outline,
    page::Zoom as Level,
};

/// What a page does for every command there is.
static WEB_PARITY: &[Entry] = &[
    // The conversation.
    done(Send, "the composer's send: one prompt, one keyed line", 'A'),
    done(
        Newline,
        "the browser's own editing: a line break in the composer",
        'A',
    ),
    done(
        Clear,
        "the page's own editing: select the draft and delete it",
        'B',
    ),
    done(
        Edit,
        "native editing and selection; no external editor",
        'B',
    ),
    done(
        Stop,
        "stop in the conversation's chrome, armed by its stop token",
        'A',
    ),
    done(
        Continue,
        "continue the turn that failed or was stopped",
        'A',
    ),
    done(
        Warm,
        "warm the provider's cache for this conversation's prefix",
        'C',
    ),
    done(Withdraw, "take a queued prompt back into the draft", 'C'),
    done(Compact, "compact the context, with a focus", 'C'),
    done(Rewind, "rewind to a point of the history", 'C'),
    done(Name, "name the conversation", 'C'),
    done(Effort, "choose the effort", 'C'),
    done(Profile, "go on as another profile", 'C'),
    done(
        Shell,
        "change what the shell's commands run through, from the draft",
        'C',
    ),
    done(
        Switch("mcp"),
        "turn one MCP server off for this conversation, or on",
        'C',
    ),
    done(
        Switch("agent"),
        "turn one agent profile off for this conversation, or on",
        'C',
    ),
    done(
        Load,
        "name a configured file in the draft, to send along",
        'B',
    ),
    done(Recall, "put a prompt written before back in the draft", 'B'),
    // The sessions.
    done(
        Sessions,
        "the list beside the conversation, and back to it when narrow",
        'A',
    ),
    done(New, "a new session: a profile and a directory", 'A'),
    done(Fork, "copy the conversation beside itself", 'C'),
    done(Before, "the conversation shown before this one", 'B'),
    done(
        Waiting(Way::On),
        "the next conversation that needs you",
        'B',
    ),
    done(Waiting(Way::Back), "the one before it that needs you", 'B'),
    done(Archive { listed: false }, "put this conversation away", 'C'),
    done(
        Archive { listed: true },
        "put the one picked in the list away",
        'C',
    ),
    done(
        Delete { listed: false },
        "delete this conversation and its files",
        'C',
    ),
    done(
        Delete { listed: true },
        "delete the one picked in the list",
        'C',
    ),
    // Where the keys go.
    done(
        Palette,
        "the page's own command list, from the same table",
        'C',
    ),
    done(Help, "the page's own help: one effective action list", 'C'),
    done(
        Focus(F::Composer),
        "focus moves between the draft and the transcript natively",
        'A',
    ),
    done(
        Focus(F::History),
        "focus moves between the draft and the transcript natively",
        'A',
    ),
    done(Quit, "closing the tab; the daemon goes on without it", 'A'),
    // The history.
    done(
        Copy,
        "select and copy with the browser's own selection",
        'B',
    ),
    done(
        Read,
        "the block is opened whole in the page; there is no editor",
        'C',
    ),
    done(
        Search,
        "the transcript is searched by the page's own find, and by its search",
        'B',
    ),
    done(
        Again(Way::On),
        "the next block holding what was searched for",
        'B',
    ),
    done(Again(Way::Back), "the block before it", 'B'),
    done(
        Step(outline::Step::Up),
        "the browser's scrolling and focus replace a block cursor",
        'A',
    ),
    done(
        Step(outline::Step::Down),
        "the browser's scrolling and focus replace a block cursor",
        'A',
    ),
    done(
        Step(outline::Step::First),
        "the top of the transcript: scrolling there reads older records",
        'A',
    ),
    done(
        Step(outline::Step::Last),
        "the end of the transcript, which is where following rests",
        'A',
    ),
    done(Scroll(S::Line(Way::On)), "native scrolling: one line", 'A'),
    done(
        Scroll(S::Line(Way::Back)),
        "native scrolling: one line back",
        'A',
    ),
    done(
        Scroll(S::Half(Way::On)),
        "native scrolling: half a screen",
        'A',
    ),
    done(
        Scroll(S::Half(Way::Back)),
        "native scrolling: half a screen back",
        'A',
    ),
    done(
        Scroll(S::Page(Way::On)),
        "native scrolling: a screen, which also asks for older records",
        'A',
    ),
    done(
        Scroll(S::Page(Way::Back)),
        "native scrolling: a screen back, which reads older records",
        'A',
    ),
    done(Prompt(Way::On), "the next prompt of the conversation", 'B'),
    done(Prompt(Way::Back), "the prompt before it", 'B'),
    done(Open, "unfold the block in the conversation", 'B'),
    done(Close, "fold it again, or step out of its group", 'B'),
    done(Toggle, "fold or unfold whatever is on the block", 'B'),
    done(
        Zoom(Zooming::Next),
        "the next of the shared levels, around",
        'B',
    ),
    done(
        Zoom(Zooming::Step(Way::Back)),
        "one level towards the story",
        'B',
    ),
    done(
        Zoom(Zooming::Step(Way::On)),
        "one level towards everything",
        'B',
    ),
    done(Zoom(Zooming::To(Level::Story)), "the story level", 'B'),
    done(Zoom(Zooming::To(Level::All)), "the everything level", 'B'),
    // Choosing from a list.
    done(Move(Way::On), "native focus moves down a list", 'B'),
    done(Move(Way::Back), "native focus moves up a list", 'B'),
    done(
        Tree(Way::Back),
        "use the list's disclosure control to close a branch",
        'B',
    ),
    done(
        Tree(Way::On),
        "use the list's disclosure control to open a branch",
        'B',
    ),
    done(Choose, "enter on the item in focus", 'B'),
    done(Complete, "the item in focus, completed", 'B'),
    done(Back, "escape closes what is open on top", 'B'),
    // A question.
    done(
        Allow,
        "allow once, in the conversation, with the call, reason and loads shown",
        'A',
    ),
    done(Deny, "deny it, in the conversation", 'A'),
    done(
        Explain,
        "the question's reason and every input it would be given",
        'A',
    ),
    done(
        Later,
        "leave the question standing and come back to it",
        'A',
    ),
    done(
        Review,
        "the approval card: the tool, its arguments, the reason and every input",
        'A',
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use lh_view::command::COMMANDS;

    /// Each value of `Action` the commands hold, once each.
    fn actions() -> Vec<Action> {
        let mut seen: Vec<Action> = Vec::new();

        for command in COMMANDS {
            if !seen.contains(&command.action) {
                seen.push(command.action);
            }
        }

        seen
    }

    #[test]
    fn every_command_is_listed_once_and_nothing_else_is() {
        let actions = actions();

        for action in &actions {
            let listed = WEB_PARITY.iter().filter(|entry| entry.action == *action);
            let count = listed.count();

            assert_eq!(count, 1, "{action:?} is listed {count} times");
        }
        for entry in WEB_PARITY {
            assert!(
                actions.contains(&entry.action),
                "{:?} is no command of the terminal's",
                entry.action
            );
            assert!(
                matches!(entry.milestone, 'A' | 'B' | 'C'),
                "{:?} is of no milestone",
                entry.action
            );
            assert!(!entry.mapping.is_empty(), "{:?} says nothing", entry.action);
        }
        assert_eq!(WEB_PARITY.len(), actions.len());
        assert_eq!(actions.len(), 70, "the terminal's commands changed");
    }
}
