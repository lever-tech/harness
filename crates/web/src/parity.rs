//! Compile-checked command parity between the terminal and the browser page.
//!
//! Every [`lh_view::command::Action`] variant is matched exhaustively: either
//! it is backed by a typed [`crate::action::Action`] that [`Coordinator`]
//! handles, or it is explicitly classified as browser-native UI behavior
//! (editing, scrolling, focus, selection, clipboard, dialog, tab close).
use crate::action::{Action as WebAction, ZoomMode};
use lh_core::{model::Effort, record::Switch};
use lh_session::protocol::Launch;
use lh_view::{
    command::{Action, Focus, Scroll, Way, Zooming},
    outline,
    page::Zoom as Level,
};

/// How the web client satisfies one terminal command.
pub(crate) enum Parity {
    /// Browser-native UI behavior (scrolling, focus, selection, clipboard,
    /// editing, dialog/disclosure, or closing the tab).
    Native(&'static str),
    /// Coordinator/protocol action constructed and verified against
    /// [`crate::coordinator::Coordinator::apply`].
    Action(fn() -> WebAction),
}

/// Exhaustive compile-checked mapping from every [`lh_view::command::Action`]
/// to its web implementation.
pub(crate) fn parity(action: Action) -> Parity {
    match action {
        // The conversation.
        Action::Send => Parity::Action(|| WebAction::Send {
            session: "s".into(),
            text: "hi".into(),
        }),
        Action::Newline => Parity::Native("browser editing: line break in the composer"),
        Action::Clear => Parity::Native("browser editing: select draft and delete"),
        Action::Edit => Parity::Native("native textarea editing; no external editor"),
        Action::Stop => Parity::Action(|| WebAction::Stop {
            session: "s".into(),
            token: "t".into(),
        }),
        Action::Continue => Parity::Action(|| WebAction::Continue {
            session: "s".into(),
            token: "t".into(),
        }),
        Action::Warm => Parity::Action(|| WebAction::Warm {
            session: "s".into(),
        }),
        Action::Withdraw => Parity::Action(|| WebAction::Withdraw {
            session: "s".into(),
            inputs: Vec::new(),
        }),
        Action::Compact => Parity::Action(|| WebAction::Compact {
            session: "s".into(),
            focus: None,
        }),
        Action::Rewind => Parity::Action(|| WebAction::Rewind {
            session: "s".into(),
            to: "0".into(),
        }),
        Action::Name => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: Some("renamed".into()),
            effort: None,
            profile: None,
            shell: None,
            switch: None,
        }),
        Action::Effort => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: Some(Effort::Medium),
            profile: None,
            shell: None,
            switch: None,
        }),
        Action::Profile => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: None,
            profile: Some("default".into()),
            shell: None,
            switch: None,
        }),
        Action::Shell => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: None,
            profile: None,
            shell: Some(Launch {
                name: "sh".into(),
                words: Vec::new(),
            }),
            switch: None,
        }),
        Action::Switch("mcp") => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Switch {
                tool: "mcp".into(),
                name: "server".into(),
                on: false,
            }),
        }),
        Action::Switch("agent") => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Switch {
                tool: "agent".into(),
                name: "helper".into(),
                on: false,
            }),
        }),
        Action::Switch(_) => Parity::Action(|| WebAction::Set {
            session: "s".into(),
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Switch {
                tool: "mcp".into(),
                name: "other".into(),
                on: true,
            }),
        }),
        Action::Load => Parity::Action(|| WebAction::Loadable { profile: None }),
        Action::Recall => Parity::Action(|| WebAction::Recall),

        // The sessions.
        Action::Sessions => Parity::Action(|| WebAction::Select { session: None }),
        Action::New => Parity::Action(|| WebAction::Create {
            profile: String::new(),
            directory: String::new(),
        }),
        Action::Fork => Parity::Action(|| WebAction::Fork {
            session: "s".into(),
        }),
        Action::Before => Parity::Action(|| WebAction::Before),
        Action::Waiting(Way::On) => Parity::Action(|| WebAction::NextWaiting { back: false }),
        Action::Waiting(Way::Back) => Parity::Action(|| WebAction::NextWaiting { back: true }),
        Action::Archive {
            listed: false | true,
        } => Parity::Action(|| WebAction::Archive {
            session: "s".into(),
        }),
        Action::Delete {
            listed: false | true,
        } => Parity::Action(|| WebAction::Delete {
            session: "s".into(),
        }),

        // Where the keys go.
        Action::Palette => Parity::Native("on-demand <dialog> command palette"),
        Action::Help => Parity::Native("on-demand <dialog> command palette lists commands"),
        Action::Focus(Focus::Composer | Focus::History | Focus::Menu | Focus::Question) => {
            Parity::Native("native browser focus between draft, transcript, and dialogs")
        }
        Action::Quit => Parity::Native("closing the browser tab; daemon continues"),

        // The history.
        Action::Copy => Parity::Native("native browser text selection and clipboard"),
        Action::Read => Parity::Native("native expandable block detail in the page"),
        Action::Search => Parity::Native("native browser find in transcript"),
        Action::Again(Way::On | Way::Back) => Parity::Native("native browser find next/previous"),
        Action::Step(
            outline::Step::Up
            | outline::Step::Down
            | outline::Step::First
            | outline::Step::Last
            | outline::Step::Out,
        ) => Parity::Native("native browser scrolling and focus replace a block cursor"),
        Action::Scroll(
            Scroll::Line(Way::On | Way::Back)
            | Scroll::Half(Way::On | Way::Back)
            | Scroll::Page(Way::On | Way::Back),
        ) => Parity::Native("native browser scrolling and auto-loading earlier records"),
        Action::Prompt(Way::On | Way::Back) => {
            Parity::Native("native transcript scrolling between prompts")
        }
        Action::Open | Action::Close | Action::Toggle => {
            Parity::Native("native <details> disclosure controls on transcript blocks")
        }
        Action::Zoom(Zooming::Next) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::Next,
        }),
        Action::Zoom(Zooming::Step(Way::Back)) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::Less,
        }),
        Action::Zoom(Zooming::Step(Way::On)) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::More,
        }),
        Action::Zoom(Zooming::To(Level::Story)) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::Story,
        }),
        Action::Zoom(Zooming::To(Level::Steps)) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::Steps,
        }),
        Action::Zoom(Zooming::To(Level::All)) => Parity::Action(|| WebAction::Zoom {
            mode: ZoomMode::All,
        }),

        // Choosing from a list.
        Action::Move(Way::On | Way::Back) => Parity::Native("native focus moves through list"),
        Action::Tree(Way::On | Way::Back) => Parity::Native("native disclosure controls"),
        Action::Choose | Action::Complete => Parity::Native("native Enter/Tab on focused item"),
        Action::Back => Parity::Native("native Escape closes open dialog"),

        // A question.
        Action::Allow => Parity::Action(|| WebAction::Answer {
            session: "s".into(),
            token: "t".into(),
            allow: true,
            note: None,
        }),
        Action::Deny => Parity::Action(|| WebAction::Answer {
            session: "s".into(),
            token: "t".into(),
            allow: false,
            note: None,
        }),
        Action::Explain => Parity::Action(|| WebAction::Answer {
            session: "s".into(),
            token: "t".into(),
            allow: false,
            note: Some("try another way".into()),
        }),
        Action::Later => Parity::Native("approval card remains visible until answered"),
        Action::Review => Parity::Native("approval card shows tool, arguments, reason, and loads"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::Coordinator;
    use lh_core::usage::UsageTotal;
    use lh_session::{
        protocol::{Down, Event, Glance, VERSION},
        record::Accepted,
        roster::Brief,
    };
    use lh_view::command::COMMANDS;
    use serde_json::Value;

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

    fn online_coordinator() -> Coordinator {
        let mut coord = Coordinator::new();
        let feed = |c: &mut Coordinator, down: &Down| {
            let mut framed = b"+".to_vec();
            framed.extend_from_slice(&serde_json::to_vec(down).expect("down encodes"));
            c.take(&framed).expect("down taken");
        };

        coord.apply(WebAction::Connect {
            client: "0123456789abcdef".into(),
            utc_offset_seconds: 0,
            wall_ms: None,
        });
        feed(&mut coord, &Down::Hello { version: VERSION });
        feed(
            &mut coord,
            &Down::Briefs {
                briefs: vec![Brief {
                    id: "s".into(),
                    name: None,
                    saved: true,
                    profile: "dev".into(),
                    model: String::new(),
                    phase: None,
                    ended: None,
                    seen: None,
                    turns: 0,
                    active_ms: 0,
                    usage: UsageTotal::default(),
                    context_used: None,
                    context_tokens: None,
                    call: None,
                    fault: None,
                }],
            },
        );
        coord.apply(WebAction::Select {
            session: Some("s".into()),
        });
        let mut glance = Glance {
            profile: "dev".into(),
            ..Glance::default()
        };
        glance.queue.push(Accepted {
            id: 1,
            client: "0123456789abcdef".into(),
            key: 1,
            text: "queued".into(),
            own: None,
            files: Vec::new(),
            at_ms: 0,
            origin: Default::default(),
        });
        feed(
            &mut coord,
            &Down::Event {
                session: "s".into(),
                event: Event::Head {
                    next: 0,
                    glance: Box::new(glance),
                    status: None,
                    runtime: Default::default(),
                    catchup: Vec::new(),
                },
            },
        );
        coord
    }

    #[test]
    fn every_command_is_covered_and_actions_round_trip_through_coordinator() {
        let actions = actions();
        assert_eq!(actions.len(), 70, "the terminal's commands changed");

        let mut action_count = 0usize;
        let mut native_count = 0usize;
        let mut emitted_up = 0usize;

        for command in actions {
            match parity(command) {
                Parity::Native(description) => {
                    assert!(
                        !description.is_empty(),
                        "{command:?} has empty native description"
                    );
                    native_count += 1;
                }
                Parity::Action(make) => {
                    action_count += 1;
                    let web_action = make();

                    // 1. Direct Coordinator::apply on an online, head-loaded coordinator.
                    let mut coord = online_coordinator();
                    let raw = coord.apply(web_action.clone());
                    let parsed: Value = serde_json::from_slice(&raw)
                        .expect("Coordinator::apply must return valid JSON");
                    assert!(
                        parsed.get("state").is_some(),
                        "{command:?} answer missing state"
                    );
                    if parsed["up"]
                        .as_array()
                        .is_some_and(|lines| !lines.is_empty())
                    {
                        emitted_up += 1;
                    }

                    // 2. Wire `!{...}` Coordinator::take round-trip (must not reject).
                    let mut framed = b"!".to_vec();
                    framed.extend_from_slice(
                        &serde_json::to_vec(&web_action).expect("web action serializes"),
                    );
                    let mut coord2 = Coordinator::new();
                    let taken = coord2
                        .take(&framed)
                        .unwrap_or_else(|| panic!("{command:?} rejected by Coordinator::take"));
                    let parsed2: Value = serde_json::from_slice(&taken)
                        .expect("Coordinator::take must return valid JSON");
                    assert!(parsed2.get("state").is_some());
                }
            }
        }

        assert!(
            action_count >= 25,
            "expected substantial coordinator action coverage"
        );
        assert!(
            emitted_up >= 15,
            "online parity run must exercise Up emission (got {emitted_up})"
        );
        assert!(native_count > 0);
        assert_eq!(action_count + native_count, 70);
    }
}
