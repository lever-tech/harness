//! What a person sees of a session and does to it, as values.
//!
//! Nothing here draws or reads a key. A surface (the terminal, a page) hands
//! in what happened and paints what comes out, so the two cannot differ in
//! what a click, a key or a fold means.
//!
//! [`outline::Outline`] is the one widget that shows a tree: the history.
//! [`page`] says what of a session goes into it. [`menu::Menu`] is the one
//! list to choose from. [`command::COMMANDS`] is everything a person can
//! do, and [`keys::Keymap`] is how keys reach it.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod acts;
pub mod app;
pub mod attachments;
pub mod command;
pub mod composer;
pub mod composer_paint;
pub mod keys;
pub mod menu;
pub mod outline;
pub mod page;
pub mod paint;
pub mod reveal;
pub mod roster;
pub mod settings;

/// What a drag over the history selects, and the text it copies.
mod selection;

mod limits;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use limits::{Plan, limits, next_reset};

use lh_core::{
    argv::{InputMode, Shell},
    conversation::Message,
    model::Effort,
    usage::dollars,
};
use lh_front::line::{token_window, tokens};
use lh_session::{
    client::Mirror,
    history::{Point, What},
    protocol::{CacheOutcome, WireError},
};
use std::{collections::BTreeSet, path::Path};

/// A refusal a person meets in the course of work, in words; any other by
/// its bounded single-line summary.
pub fn error_words(error: &WireError) -> String {
    match error.code.as_str() {
        "SessionBusy" => "the session is at work".into(),
        "NothingToContinue" => "nothing to go on with: the last answer was finished".into(),
        "NothingToRewind" => "that is where the session is".into(),
        "NotAPoint" => "that is no place the conversation can stand".into(),
        "NothingToCompact" => "nothing to summarize now".into(),
        "NothingToWarm" => "nothing to warm: the conversation has not begun".into(),
        // The one reason a summary or a warm is refused where the
        // conversation has everything it needs: a call the reply made has no
        // result yet, and the turn goes on with it.
        "CallsPending" => "a call is still to come: send to go on".into(),
        "ShellUnchangeable" => {
            "that shell runs where its record says: a where changes nothing".into()
        }
        _ => error.summary.clone(),
    }
}

/// What a point of the timeline says in a list: what stands there, what it
/// is, and what the right of its row holds — `now` where the conversation is
/// on it, and how a call went otherwise.
pub fn point_words(point: &Point, now: bool) -> (String, String, String) {
    let aside = |went: String| match now {
        true => "now".into(),
        false => went,
    };

    match &point.what {
        What::Prompt(text) => (text.clone(), String::new(), aside(String::new())),
        // The end of a branch the conversation is on needs no words: nothing
        // else of it is now.
        What::End if now => ("end".into(), String::new(), "now".into()),
        What::End => (
            "end".into(),
            "where that branch ended".into(),
            aside(String::new()),
        ),
        What::Call(called) => (
            "call".into(),
            crate::page::lines::calls::one_row(&called.call),
            aside(crate::page::lines::calls::went(called.result.as_ref())),
        ),
    }
}

/// What going to a point stands before: the person's own words where a
/// prompt stands there, and what a call asks for where one stands before it.
/// None where the point is the end of a branch.
pub fn point_before(point: &Point) -> Option<String> {
    match &point.what {
        What::Prompt(text) => Some(text.clone()),
        What::Call(called) => Some(crate::page::lines::calls::one_row(&called.call)),
        What::End => None,
    }
}

/// Withdrawn prompts belonging to this client (or explicitly withdrawn by it),
/// carrying both recovered text and recovered media attachments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawnOwn {
    pub text: String,
    pub files: Vec<lh_core::media::Media>,
    pub manual: bool,
}

/// What of the queued prompts `inputs` withdrew is `client`'s to send again
/// (its own, or any it `asked` to withdraw), joined; and whether that was
/// asked for rather than a turn that did not end well. A failed or stopped
/// turn appends `Done`, clearing `status`, before it withdraws.
pub fn withdrawn_own(
    mirror: &Mirror,
    inputs: &[u64],
    client: &str,
    asked: &BTreeSet<u64>,
) -> Option<WithdrawnOwn> {
    let mut matched = false;
    let mut texts: Vec<&str> = Vec::new();
    let mut files: Vec<lh_core::media::Media> = Vec::new();

    for input in &mirror.glance.queue {
        if (input.client == client || asked.contains(&input.id)) && inputs.contains(&input.id) {
            matched = true;
            let written = Message::written(&input.text, input.own);
            if !written.is_empty() {
                texts.push(written);
            }
            files.extend(input.files.iter().cloned());
        }
    }
    let manual = inputs.iter().any(|id| asked.contains(id)) || mirror.status.is_some();

    matched.then(|| WithdrawnOwn {
        text: texts.join("\n\n"),
        files,
        manual,
    })
}

/// For how long the provider still has the context: nothing once it has let
/// go. `None` where nothing says: the model's record states no lifetime, no
/// request was counted, or a turn is at work, whose requests keep the context
/// there.
pub fn cache_held_ms(mirror: &Mirror, wall_ms: u64) -> Option<u64> {
    let glance = &mirror.glance;

    let counted = glance.measured.is_some() && glance.measured_ms > 0;
    if !counted || mirror.status.is_some() {
        return None;
    }

    let lifetime = glance.cache_ttl?.millis();
    let age = wall_ms.saturating_sub(glance.measured_ms);

    Some(lifetime.saturating_sub(age))
}

/// What the cache part says, and how long lh's countdown for it has left.
enum Warmth {
    /// lh's countdown still has the provider holding it, for this long.
    Warm(u64),
    /// A request measured the cache and read nothing of it: the words for it,
    /// and the rest of the countdown lh counted for that request.
    Cold { said: &'static str, held: u64 },
    /// lh's countdown is out: nothing measured the cache inside it.
    Stale,
}

/// What the cache part is, where it says anything.
fn warmth(mirror: &Mirror, wall_ms: u64) -> Option<Warmth> {
    let held = cache_held_ms(mirror, wall_ms)?;

    // A request that read nothing and wrote nothing is the provider's own
    // word, and it stands while lh's countdown for that request has anything
    // left: past it, the miss is older than the lifetime lh counts, and the
    // part says what the countdown says.
    match cache_miss(mirror) {
        Some(said) if held > 0 => Some(Warmth::Cold { said, held }),
        _ if held == 0 => Some(Warmth::Stale),
        _ => Some(Warmth::Warm(held)),
    }
}

/// What the border says of the context the provider keeps: for how long lh's
/// countdown has it warm; why the last request that measured it read nothing,
/// where that request said so; and, where lh's countdown is out and nothing
/// has measured the cache since, that it is out and what a request that finds
/// none costs.
pub fn cache_warmth(mirror: &Mirror, wall_ms: u64) -> Option<String> {
    Some(match warmth(mirror, wall_ms)? {
        Warmth::Warm(held) => format!("warm {}m", held.div_ceil(60_000)),
        Warmth::Cold { said, .. } => said.to_owned(),
        // Whether the provider still holds it, nothing says: the border says
        // what it knows, which is that its own countdown is out, and what a
        // request that finds none would cost.
        Warmth::Stale => match mirror.glance.cold_usd {
            Some(cost) => format!("stale {}", dollars(cost)),
            None => "stale".into(),
        },
    })
}

/// When the cache part next says something else with nothing happening: the
/// minute a countdown turns over, or the moment a miss is older than the
/// lifetime lh counted for it and the part says so. Nothing once that is past:
/// no minute changes it.
pub(crate) fn cache_due_in(mirror: &Mirror, wall_ms: u64) -> Option<u64> {
    match warmth(mirror, wall_ms)? {
        Warmth::Warm(held) => Some((held - 1) % 60_000 + 1),
        Warmth::Cold { held, .. } => Some(held),
        Warmth::Stale => None,
    }
}

/// Why the last request that measured the context read nothing of the
/// provider's cache, where it read nothing and wrote nothing of it: the words
/// the border says, kept inside ten columns. Nothing, where that request found
/// the cache, said nothing of it, or wrote the prefix anew — a cache written
/// is one the next request finds.
pub(crate) fn cache_miss(mirror: &Mirror) -> Option<&'static str> {
    Some(match mirror.glance.cache_outcome? {
        // The context was made anew since the request that measured it.
        CacheOutcome::Rebuilt => "miss:new",
        // It went out after lh's own countdown for the last one ran out.
        CacheOutcome::Lapsed => "miss:timer",
        // A miss lh can name no cause for, which is all it can say of it.
        CacheOutcome::Unexplained => "miss",
        CacheOutcome::Hit | CacheOutcome::Wrote | CacheOutcome::Unknown => return None,
    })
}

/// How much of a context window is used, as the border says it: `12k/200k`.
pub fn gauge(used: u64, threshold: u64) -> String {
    format!("{}/{}", tokens(used), token_window(threshold))
}

/// How full the context is. A ratio needs both numbers from the owner's
/// runtime gauge; before an owner reports it, the last provider count can
/// still stand on its own.
pub fn context(mirror: &Mirror) -> Option<String> {
    let runtime = &mirror.runtime;
    if let Some(used) = runtime.context_used
        && let Some(threshold) = runtime.context_tokens
    {
        return Some(gauge(used, threshold));
    }

    let usage = mirror.glance.measured?;
    let counted = usage.prompt_tokens.saturating_add(usage.completion_tokens);

    Some(tokens(counted))
}

/// The session's profile as shown in a status line, including any staged
/// mid-turn switch (`now → next` or `→ next`).
pub fn profile_status(mirror: &Mirror) -> Option<String> {
    match (
        mirror.glance.profile.as_str(),
        mirror.runtime.pending.profile.as_deref(),
    ) {
        ("", Some(next)) if !next.is_empty() => Some(format!("→ {next}")),
        ("", _) => None,
        (now, Some(next)) if !next.is_empty() && next != now => Some(format!("{now} → {next}")),
        (now, _) => Some(now.to_owned()),
    }
}

/// The session's effort as shown in a status line, including any staged
/// mid-turn change (`now → next` or `→ next`).
pub fn effort_status(mirror: &Mirror) -> Option<String> {
    let staged = mirror
        .runtime
        .pending
        .effort
        .map(|effort| effort.unwrap_or(Effort::Default));
    match (mirror.glance.effort, staged) {
        (Some(now), Some(next)) if next != now => {
            Some(format!("{} → {}", now.label(), next.label()))
        }
        (None, Some(next)) if next != Effort::Default => Some(format!("→ {}", next.label())),
        (Some(now), _) => Some(now.label().to_owned()),
        (None, _) => None,
    }
}

/// Where a shell runs, in the words the banner says it: its directory, with
/// the host's `home` shown as `~`, its variables and whether it reads its
/// commands from stdin, and nothing where its record says none of them.
pub fn shell_about(shell: &Shell, home: Option<&Path>) -> String {
    let vars = shell_vars(shell, home);

    if vars.is_empty() {
        return "where its launcher says".into();
    }

    vars.join(", ")
}

/// The variables a shell runs with: its directory, its own environment, and
/// stdin where it reads its commands from there.
pub(crate) fn shell_vars(shell: &Shell, home: Option<&Path>) -> Vec<String> {
    let mut vars = Vec::new();
    if let Some(cwd) = &shell.cwd {
        vars.push(format!("cwd={}", lh_core::path::shown(cwd, home)));
    }
    for (key, value) in &shell.env {
        vars.push(format!("{key}={value}"));
    }
    if shell.input == InputMode::Stdin {
        vars.push("stdin".into());
    }

    vars
}

/// The shells a session runs with, including any a mid-turn change staged
/// for its next request.
pub fn effective_shells(mirror: &Mirror) -> &[Shell] {
    mirror
        .runtime
        .pending
        .shells
        .as_deref()
        .unwrap_or(&mirror.glance.shells)
}

/// Effective on/off state and display label (`"on"`, `"off"`, `"on (next)"`,
/// `"off (next)"`) for a switch, accounting for staged mid-turn changes.
pub fn switch_state(mirror: &Mirror, tool: &str, name: &str) -> (bool, &'static str) {
    let committed_on = !mirror
        .glance
        .off
        .get(tool)
        .is_some_and(|off| off.contains(name));
    let staged = mirror
        .runtime
        .pending
        .switches
        .iter()
        .rev()
        .find(|sw| sw.tool == tool && sw.name == name)
        .map(|sw| sw.on);
    let effective_on = staged.unwrap_or(committed_on);
    let label = match (committed_on, staged) {
        (false, Some(true)) => "on (next)",
        (true, Some(false)) => "off (next)",
        (true, _) => "on",
        (false, _) => "off",
    };

    (effective_on, label)
}

/// Whether the session has staged mid-turn settings not already shown inline
/// by the caller's profile and effort status indicators.
pub fn has_unshown_pending_settings(
    mirror: &Mirror,
    shows_profile: bool,
    shows_effort: bool,
) -> bool {
    if !mirror.runtime.pending_settings {
        return false;
    }

    let glance = &mirror.glance;
    let pending = &mirror.runtime.pending;
    let profile_unshown = !shows_profile
        && pending
            .profile
            .as_deref()
            .is_some_and(|next| !next.is_empty() && next != glance.profile.as_str());
    let effort_unshown = !shows_effort
        && pending
            .effort
            .map(|effort| effort.unwrap_or(Effort::Default))
            .is_some_and(|next| next != glance.effort.unwrap_or(Effort::Default));
    let switches_staged = pending.switches.iter().any(|sw| {
        let committed_on = !glance
            .off
            .get(&sw.tool)
            .is_some_and(|off| off.contains(&sw.name));
        let (effective_on, _) = switch_state(mirror, &sw.tool, &sw.name);
        effective_on != committed_on
    });
    let shells_staged = pending
        .shells
        .as_ref()
        .is_some_and(|shells| shells != &glance.shells);
    let opaque_pending = pending.profile.is_none()
        && pending.effort.is_none()
        && pending.switches.is_empty()
        && pending.shells.is_none();

    profile_unshown || effort_unshown || switches_staged || shells_staged || opaque_pending
}

// The mark of work still going, the shape it takes, and the clock it moves
// by. A paint-only clock; it never changes the owner's phase or history.
mod motion {
    use crate::page::Motion;
    use lh_front::{Line, line::Style, width::columns};

    /// How long one sweep takes, whatever the row is long.
    const PERIOD_MS: u64 = 2_400;
    /// The cells of travel one sweep is cut into: a frame every 75 ms, which
    /// reads as motion. A client is woken for the frames that paint something
    /// other than the one before, which on a short row is fewer than these.
    const FRAMES: u64 = 32;
    pub(crate) const FRAME_MS: u64 = PERIOD_MS / FRAMES;
    /// The cells the window takes, its crown in the middle of them.
    const WINDOW: usize = 5;

    /// Which frame `now_ms` is in: every motion is cut into them.
    pub(crate) fn frame(now_ms: u64) -> u64 {
        now_ms / FRAME_MS
    }

    /// When `motion` on `row` next paints something other than what it paints
    /// at `now_ms`, and `None` where it paints one thing for ever: a row with
    /// no words in it wears no window and swells nothing.
    ///
    /// A window moves by whole cells, so the frames it spends on the same one
    /// are frames a client has no reason to wake for; the breathe turns over
    /// once a period, and not on every frame of one. What a frame paints is
    /// the answer, rather than the arithmetic that got it there.
    pub(crate) fn turning(row: &Line, motion: Motion, now_ms: u64) -> Option<u64> {
        let painted = across(row, motion, now_ms);
        let at = frame(now_ms);

        // A turn comes within one period of the motion, and the period after
        // that is the one it began in: a row that paints the same through it
        // all paints that for ever. A clock at its end has no frame past it,
        // and saturates rather than wrapping round to one it has been in.
        for ahead in 1..=FRAMES + 1 {
            let then = at.saturating_add(ahead).saturating_mul(FRAME_MS);

            if across(row, motion, then) != painted {
                return Some(then);
            }
        }

        None
    }

    /// `row` with `motion` on it, at the frame `now_ms` is in.
    pub(crate) fn across(row: &Line, motion: Motion, now_ms: u64) -> Line {
        match motion {
            Motion::Shine => swept(row, now_ms),
            Motion::Breathe => swelling(row, now_ms),
        }
    }

    /// The shine: the base a header's words are left in while its work goes,
    /// an edge either side of a crown at full brightness. The window sweeps
    /// left to right once a period, and travels the row's own width and its
    /// own, so that it comes in and leaves rather than beginning on the words.
    fn swept(row: &Line, now_ms: u64) -> Line {
        let cells = columns(&row.text());
        let travel = cells + WINDOW;
        let at = (frame(now_ms) % FRAMES) as usize * travel / FRAMES as usize;
        let crown = at + WINDOW / 2;

        row.restyle(0, cells, Style::ShineBase)
            .restyle(at, at + WINDOW, Style::ShineEdge)
            .restyle(crown, crown + 1, Style::ShineCore)
    }

    /// The breathe: the words of work paused while it waits on a child, the
    /// whole row swelling from the base to the edge and back. It turns over at
    /// a shine's period and takes two of them, on the same clock, so the two
    /// motions cannot drift apart.
    fn swelling(row: &Line, now_ms: u64) -> Line {
        let style = match (frame(now_ms) / FRAMES) % 2 {
            0 => Style::ShineBase,
            _ => Style::ShineEdge,
        };

        row.restyle(0, columns(&row.text()), style)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cache_due_in, cache_held_ms, cache_miss, cache_warmth, error_words, motion, withdrawn_own,
    };
    use lh_core::record::InputOrigin;
    use lh_core::{model::CacheTtl, usage::Usage};
    use lh_session::client::Mirror;
    use lh_session::{
        protocol::{CacheOutcome, WireError},
        record::Accepted,
    };
    use std::collections::BTreeSet;

    #[test]
    fn error_words_translates_known_codes_and_falls_back_to_summary() {
        assert_eq!(
            error_words(&WireError::code("SessionBusy")),
            "the session is at work"
        );
        assert_eq!(
            error_words(&WireError::code("NothingToContinue")),
            "nothing to go on with: the last answer was finished"
        );
        assert_eq!(
            error_words(&WireError::code("NothingToCompact")),
            "nothing to summarize now"
        );
        assert_eq!(
            error_words(&WireError::code("NothingToWarm")),
            "nothing to warm: the conversation has not begun"
        );
        assert_eq!(
            error_words(&WireError::code("CallsPending")),
            "a call is still to come: send to go on"
        );
        assert_eq!(
            error_words(&WireError::new("Other", "custom summary", None)),
            "custom summary"
        );
    }

    #[test]
    fn withdrawn_own_joins_client_and_asked_prompts() {
        let input = |id, client: &str, text: &str, own| Accepted {
            id,
            client: client.into(),
            key: id,
            text: text.into(),
            own,
            files: Vec::new(),
            at_ms: 0,
            origin: InputOrigin::View,
        };
        let mut mirror = Mirror::new("s");
        mirror.glance.queue = vec![
            input(1, "a", "mine\n\nattached", Some(4)),
            input(2, "b", "other", None),
            input(3, "b", "asked", None),
        ];

        let asked = BTreeSet::from([3]);
        let both = Some(super::WithdrawnOwn {
            text: "mine\n\nasked".into(),
            files: Vec::new(),
            manual: true,
        });
        assert_eq!(withdrawn_own(&mirror, &[1, 2, 3], "a", &asked), both);
        let failed = Some(super::WithdrawnOwn {
            text: "mine".into(),
            files: Vec::new(),
            manual: false,
        });
        assert_eq!(withdrawn_own(&mirror, &[1], "a", &asked), failed);
        assert_eq!(withdrawn_own(&mirror, &[2], "a", &asked), None);
    }

    /// A mirror that measured `outcome` a minute ago, of a five-minute cache.
    fn telling(outcome: Option<CacheOutcome>) -> Mirror {
        let mut mirror = Mirror::new("s").paged(0);
        mirror.glance.measured = Usage::from_anthropic(1, 0, None, None, None);
        // The request began a minute ago, and the provider counts from then.
        mirror.glance.measured_ms = 10_000;
        mirror.glance.cache_ttl = Some(CacheTtl::FiveMinutes);
        mirror.glance.cold_usd = Some(0.34);
        mirror.glance.cache_outcome = outcome;

        mirror
    }

    #[test]
    fn cache_warmth_formats_warm_stale_and_unmeasured() {
        let mut mirror = Mirror::new("s").paged(0);
        assert_eq!(cache_warmth(&mirror, 100_000), None);

        mirror = telling(None);

        assert_eq!(cache_held_ms(&mirror, 70_000), Some(240_000));
        assert_eq!(cache_warmth(&mirror, 70_000), Some("warm 4m".into()));
        assert_eq!(cache_due_in(&mirror, 70_000), Some(60_000));

        // lh's countdown is out, and nothing has measured the cache since:
        // what the provider still holds, nothing says, so the part says only
        // that lh's own clock is past it, and what a miss would cost.
        assert_eq!(cache_held_ms(&mirror, 400_000), Some(0));
        assert_eq!(cache_warmth(&mirror, 400_000), Some("stale $0.34".into()));
        assert_eq!(cache_due_in(&mirror, 400_000), None);
    }

    #[test]
    fn a_request_that_found_the_cache_says_warm_and_one_that_wrote_it_too() {
        for found in [CacheOutcome::Hit, CacheOutcome::Wrote] {
            let mirror = telling(Some(found));
            assert_eq!(cache_warmth(&mirror, 70_000), Some("warm 4m".into()));
            assert_eq!(cache_miss(&mirror), None);
        }

        // `unknown` is a wire that counts no cache, and a session whose first
        // request found nothing to read: neither is a cache lh saw go, so both
        // leave lh's own countdown to say what it says.
        let unknown = telling(Some(CacheOutcome::Unknown));
        assert_eq!(cache_warmth(&unknown, 70_000), Some("warm 4m".into()));
        assert_eq!(cache_warmth(&unknown, 400_000), Some("stale $0.34".into()));
    }

    #[test]
    fn a_miss_says_why_in_ten_columns_while_lh_counts_it() {
        for (outcome, said) in [
            (CacheOutcome::Rebuilt, "miss:new"),
            (CacheOutcome::Lapsed, "miss:timer"),
            (CacheOutcome::Unexplained, "miss"),
        ] {
            let mirror = telling(Some(outcome));

            // The countdown still has it warm, and the provider's own count
            // says otherwise: the count is the fact.
            assert_eq!(cache_warmth(&mirror, 70_000), Some(said.into()));
            assert_eq!(cache_miss(&mirror), Some(said));
            assert!(said.chars().count() <= 10, "{said}");

            // Nothing changes until lh's countdown for that request is out.
            assert_eq!(cache_due_in(&mirror, 70_000), Some(240_000));
        }
    }

    #[test]
    fn a_miss_older_than_its_lifetime_says_what_the_countdown_says() {
        let mut mirror = telling(Some(CacheOutcome::Unexplained));

        // A miss stands while lh's countdown for that request has anything
        // left, and gives way to the countdown's own word past it.
        assert_eq!(cache_warmth(&mirror, 309_999), Some("miss".into()));
        assert_eq!(cache_warmth(&mirror, 310_000), Some("stale $0.34".into()));

        mirror.glance.cold_usd = None;
        assert_eq!(cache_warmth(&mirror, 310_000), Some("stale".into()));
    }

    /// When a motion turns: the breathe over a whole period, the window by the
    /// cell it reaches, and a row with no words in it never.
    #[test]
    fn a_motion_turns_when_what_it_paints_would_change() {
        use crate::page::Motion;
        use lh_front::{Line, line::Style};

        let row = |text: &str| Line::new(Style::Text, text);
        let short = row("ls");
        let long = row(&"x".repeat(40));

        // The breathe swells a period and returns on the next: it turns once
        // in each, and no frame between two turns says anything new.
        for now in [0, 75, 2_399] {
            assert_eq!(motion::turning(&short, Motion::Breathe, now), Some(2_400));
        }
        assert_eq!(motion::turning(&short, Motion::Breathe, 2_400), Some(4_800));

        // The turns from the first frame, while they fall inside two periods.
        let faces = |row: &Line, motion: Motion| {
            let mut turns: Vec<u64> = Vec::new();
            let mut now = 0;

            while let Some(next) = motion::turning(row, motion, now) {
                if next > 4_800 || turns.len() == 6 {
                    break;
                }
                turns.push(next);
                now = next;
            }

            turns
        };

        // A window crosses two words in three faces: both of them, the second,
        // and one that has left the row until the period brings it back.
        assert_eq!(
            faces(&short, Motion::Shine),
            [375, 750, 2_400, 2_775, 3_150, 4_800]
        );
        // A row long enough to fill the travel wears a new face every frame.
        assert_eq!(faces(&long, Motion::Shine), [75, 150, 225, 300, 375, 450]);

        // A row with no words in it wears no window and swells nothing.
        assert_eq!(motion::turning(&row(""), Motion::Breathe, 0), None);
        assert_eq!(motion::turning(&row(""), Motion::Shine, 0), None);
    }
}
