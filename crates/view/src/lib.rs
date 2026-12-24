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
pub mod alert;
pub mod ask;
pub mod attachments;
pub mod command;
pub mod outline;
pub mod page;
pub mod paint;
pub mod reveal;
pub mod roster;
pub mod settings;

mod limits;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use limits::{Plan, limits, next_reset};

use lh_client::{
    mirror::Mirror,
    protocol::{CacheOutcome, WireError},
    timeline::{Point, What},
};
use lh_core::time::Wall;
use lh_core::tool::Builtin;
use lh_core::{
    argv::{InputMode, Shell},
    conversation::Message,
    model::Effort,
    usage::dollars,
};
use lh_front::{
    border::Variable,
    line::{token_window, tokens},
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
        "NothingToCompact" => "nothing to refresh now".into(),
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
/// is, and what the right of its row holds: `now` where the conversation is,
/// and how a call went otherwise.
pub fn point_words(point: &Point, now: bool) -> (String, String, String) {
    let (name, about, went) = match &point.what {
        What::Prompt(text) => (text.clone(), String::new(), String::new()),
        What::End if now => ("end".into(), String::new(), String::new()),
        What::End => (
            "end".into(),
            "where that branch ended".into(),
            String::new(),
        ),
        What::Call { call, result } => (
            "call".into(),
            page::lines::calls::one_row(call),
            page::lines::calls::went(result.as_deref()),
        ),
    };

    match now {
        true => (name, about, "now".into()),
        false => (name, about, went),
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
pub fn cache_held_ms(mirror: &Mirror, wall: Wall) -> Option<u64> {
    let glance = &mirror.glance;

    let counted = glance.measured.is_some() && glance.measured_ms.millis() > 0;
    if !counted || mirror.status.is_some() {
        return None;
    }

    let lifetime = glance.cache_ttl?.millis();
    let age = wall.since(glance.measured_ms);

    Some(lifetime.saturating_sub(age))
}

/// When the limit the session's last turn failed on resets, where the session
/// could go on then.
pub fn resets(mirror: &Mirror) -> Option<Wall> {
    let ended = mirror.runtime.ended.as_ref()?;

    ended.resets_ms.filter(|_| mirror.runtime.can_continue)
}

/// When the session goes on by itself, as the person had it do.
pub fn resumes(mirror: &Mirror) -> Option<Wall> {
    mirror.runtime.ended.as_ref()?.resume_ms
}

/// What a border says of a session that waits for a limit to reset.
pub fn resuming(mirror: &Mirror, now: Option<Wall>, utc_offset_seconds: i32) -> Option<String> {
    let at = resumes(mirror)?;
    let at = page::lines::calendar::near(at, now, utc_offset_seconds);

    Some(format!("goes on at {at}"))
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
fn warmth(mirror: &Mirror, wall: Wall) -> Option<Warmth> {
    let held = cache_held_ms(mirror, wall)?;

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
pub fn cache_warmth(mirror: &Mirror, wall: Wall) -> Option<String> {
    Some(match warmth(mirror, wall)? {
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
pub fn cache_due_in(mirror: &Mirror, wall: Wall) -> Option<u64> {
    match warmth(mirror, wall)? {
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
pub fn cache_miss(mirror: &Mirror) -> Option<&'static str> {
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

/// How full the context is, as a share of where it compacts. A share needs
/// both numbers from the owner's runtime gauge; before an owner reports it,
/// the last provider count can still stand on its own.
pub fn context(mirror: &Mirror) -> Option<String> {
    let runtime = &mirror.runtime;
    if let Some(used) = runtime.context_used
        && let Some(threshold) = runtime.context_tokens.filter(|tokens| *tokens > 0)
    {
        let percent = u128::from(used) * 100 / u128::from(threshold);

        return Some(format!("{percent}%"));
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

/// The session's model as shown in a status line: the model's configuration
/// name where the owner gives one, else the provider id from the frame.
pub fn model_status(mirror: &Mirror) -> Option<String> {
    mirror
        .runtime
        .model_name
        .clone()
        .filter(|name| !name.is_empty())
        .or_else(|| (!mirror.glance.model.is_empty()).then(|| mirror.glance.model.clone()))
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
pub fn shell_vars(shell: &Shell, home: Option<&Path>) -> Vec<String> {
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

/// The most columns a variable takes in a status line.
const VARIABLE_COLUMNS: usize = 40;

/// What `variable` is in the session, with a change staged for its next
/// request (`now → next`). A long directory keeps its end, which tells one
/// from another. Nothing where the session has no such shell, or the shell no
/// such variable.
pub fn shell_variable(mirror: &Mirror, variable: &Variable) -> Option<String> {
    let home = mirror.glance.home.as_deref();
    let of = |shells: &[Shell]| {
        let shell = match &variable.shell {
            Some(name) => shells.iter().find(|shell| shell.name == *name)?,
            None => shells.first()?,
        };

        match variable.name.as_str() {
            Variable::CWD => {
                let cwd = shell.cwd.as_ref()?;
                Some(lh_front::width::keep_end(
                    &lh_core::path::shown(cwd, home),
                    VARIABLE_COLUMNS,
                ))
            }
            name => {
                let value = shell.env.get(name).filter(|value| !value.is_empty())?;
                Some(lh_front::width::keep_start(value, VARIABLE_COLUMNS))
            }
        }
    };
    let now = of(&mirror.glance.shells);
    let next = of(effective_shells(mirror));

    match (now, next) {
        (Some(now), Some(next)) if now != next => Some(format!("{now} → {next}")),
        (None, Some(next)) => Some(format!("→ {next}")),
        (now, _) => now,
    }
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
pub fn switch_state(mirror: &Mirror, tool: Builtin, name: &str) -> (bool, &'static str) {
    let committed_on = !mirror
        .glance
        .off
        .get(&tool)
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
        let (effective_on, _) = switch_state(mirror, sw.tool, &sw.name);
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

// The mark of work still going, and the clock it moves by. A paint-only clock;
// it never changes the owner's phase or history.
pub mod motion {
    use lh_front::{Line, line::Style, width::columns};

    /// The cells a light travels in a second: it moves one cell a frame, which
    /// is the same speed on a row of twenty cells and a row of two hundred.
    const FRAME_MS: u64 = 50;
    /// The cells a light travels past the end of a row before it comes in at
    /// the start again. A row holds one light at a time, and its period is
    /// its own width and this gap, a cell a frame.
    const GAP: u64 = 24;
    /// The cells either side of a crown that take the edge.
    const EDGE: usize = 2;

    /// Which frame `now_ms` is in: every motion is cut into them.
    pub fn frame(now_ms: u64) -> u64 {
        now_ms / FRAME_MS
    }

    /// Where the light of a row stands: the two ways the mark of work still
    /// going can be at one moment.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Crown {
        /// The words are still being written inside the row: the crown stands
        /// on the last cell the reveal has shown, and moves when they do.
        /// `next` is the moment the reveal shows more, and `None` where it has
        /// nothing left to show — no frame between two of its steps paints
        /// anything.
        Held { cells: usize, next: Option<u64> },
        /// The words are whole, or have filled the row: the crown lets go of
        /// the front and the light crosses the row from where it stood, a cell
        /// a frame.
        LetGo,
    }

    /// The phase a light keeps once it has let go of a front: how far it
    /// stands off the frame's own, so that a crown on cell `cells` goes on
    /// from there on the frame it was let go on, rather than jumping to
    /// wherever a clock shared with every other row has it.
    ///
    /// The offset is kept whole rather than reduced to a period: a row's
    /// period is its own width, so `swept` reduces it on the row it paints.
    pub fn phase(cells: usize, now_ms: u64) -> u64 {
        (cells as u64).wrapping_sub(frame(now_ms))
    }

    /// The frames one light takes to come round a row of `cells` cells.
    fn period(cells: usize) -> u64 {
        cells as u64 + GAP
    }

    /// `row` with the mark of work still going on it, at the frame `now_ms` is
    /// in, on the phase the row's own light keeps.
    pub fn across(row: &Line, crown: Crown, now_ms: u64, phase: u64) -> Line {
        let cells = columns(&row.text());

        match crown {
            // The words are still being written: the crown stands on the last
            // of them, where the reveal's front is, and moves when they do.
            Crown::Held { cells: front, .. } => held(row, cells.min(front)),
            // One light on the row, a cell a frame.
            Crown::LetGo => swept(row, cells, now_ms, phase),
        }
    }

    /// When `row` next paints something other than what it paints at `now_ms`,
    /// and `None` where it paints one thing for ever: a row with no words in
    /// it, and a crown held at a front the reveal has nothing more to show of.
    ///
    /// What a frame paints is the answer, rather than the arithmetic that got
    /// it there: a row too short to hold a whole light is lit for the frames
    /// the light crosses it in, and rests for the rest of its period — frames
    /// a client has no reason to be woken for.
    pub fn turning(row: &Line, crown: Crown, now_ms: u64, phase: u64) -> Option<u64> {
        match crown {
            // A clock at its end has no frame past it, and names none.
            Crown::Held { next, .. } => next.filter(|next| *next > now_ms),
            Crown::LetGo => {
                let painted = across(row, crown, now_ms, phase);
                let at = frame(now_ms);

                // A light moves a cell a frame, so a row wears a new face on
                // every frame it is lit. The frames of a period are all the
                // faces there are, and one past them is the frame it began in.
                for ahead in 1..=period(columns(&row.text())) + 1 {
                    let then = at.saturating_add(ahead).saturating_mul(FRAME_MS);

                    if then > now_ms && across(row, crown, then, phase) != painted {
                        return Some(then);
                    }
                }

                None
            }
        }
    }

    /// The crown held on the last cell shown, its edge behind it: the light
    /// does not move, the words do.
    fn held(row: &Line, cells: usize) -> Line {
        let crown = cells.saturating_sub(1);

        row.restyle(0, cells, Style::ShineBase)
            .restyle(crown.saturating_sub(EDGE), crown, Style::ShineEdge)
            .restyle(crown, crown + 1, Style::ShineCore)
    }

    /// One light on the row, a cell a frame, on the phase the row's light
    /// keeps: a row that has let go of a front goes on from the cell it let go
    /// on, and a row that never held one is crossed where the frame puts it.
    /// The light comes round once the row's width and the gap after it. What
    /// it leaves is the base a header's words are left in while its work goes.
    fn swept(row: &Line, cells: usize, now_ms: u64, phase: u64) -> Line {
        let line = row.restyle(0, cells, Style::ShineBase);
        let crown = (frame(now_ms).wrapping_add(phase) % period(cells)) as usize;

        if crown >= cells {
            return line;
        }
        line.restyle(
            crown.saturating_sub(EDGE),
            crown.saturating_add(EDGE + 1),
            Style::ShineEdge,
        )
        .restyle(crown, crown + 1, Style::ShineCore)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cache_due_in, cache_held_ms, cache_miss, cache_warmth, error_words, motion, withdrawn_own,
    };
    use crate::motion::Crown;
    use lh_client::mirror::Mirror;
    use lh_client::{
        protocol::{CacheOutcome, WireError},
        record::Accepted,
    };
    use lh_core::record::InputOrigin;
    use lh_core::time::Wall;
    use lh_core::{model::CacheTtl, usage::Usage};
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
            "nothing to refresh now"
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
            at_ms: Wall::from_millis(0),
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
        mirror.glance.measured_ms = Wall::from_millis(10_000);
        mirror.glance.cache_ttl = Some(CacheTtl::FiveMinutes);
        mirror.glance.cold_usd = Some(0.34);
        mirror.glance.cache_outcome = outcome;

        mirror
    }

    #[test]
    fn cache_warmth_formats_warm_stale_and_unmeasured() {
        let mut mirror = Mirror::new("s").paged(0);
        assert_eq!(cache_warmth(&mirror, Wall::from_millis(100_000)), None);

        mirror = telling(None);

        assert_eq!(
            cache_held_ms(&mirror, Wall::from_millis(70_000)),
            Some(240_000)
        );
        assert_eq!(
            cache_warmth(&mirror, Wall::from_millis(70_000)),
            Some("warm 4m".into())
        );
        assert_eq!(
            cache_due_in(&mirror, Wall::from_millis(70_000)),
            Some(60_000)
        );

        // lh's countdown is out, and nothing has measured the cache since:
        // what the provider still holds, nothing says, so the part says only
        // that lh's own clock is past it, and what a miss would cost.
        assert_eq!(cache_held_ms(&mirror, Wall::from_millis(400_000)), Some(0));
        assert_eq!(
            cache_warmth(&mirror, Wall::from_millis(400_000)),
            Some("stale $0.34".into())
        );
        assert_eq!(cache_due_in(&mirror, Wall::from_millis(400_000)), None);
    }

    #[test]
    fn a_request_that_found_the_cache_says_warm_and_one_that_wrote_it_too() {
        for found in [CacheOutcome::Hit, CacheOutcome::Wrote] {
            let mirror = telling(Some(found));
            assert_eq!(
                cache_warmth(&mirror, Wall::from_millis(70_000)),
                Some("warm 4m".into())
            );
            assert_eq!(cache_miss(&mirror), None);
        }

        // `unknown` is a wire that counts no cache, and a session whose first
        // request found nothing to read: neither is a cache lh saw go, so both
        // leave lh's own countdown to say what it says.
        let unknown = telling(Some(CacheOutcome::Unknown));
        assert_eq!(
            cache_warmth(&unknown, Wall::from_millis(70_000)),
            Some("warm 4m".into())
        );
        assert_eq!(
            cache_warmth(&unknown, Wall::from_millis(400_000)),
            Some("stale $0.34".into())
        );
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
            assert_eq!(
                cache_warmth(&mirror, Wall::from_millis(70_000)),
                Some(said.into())
            );
            assert_eq!(cache_miss(&mirror), Some(said));
            assert!(said.chars().count() <= 10, "{said}");

            // Nothing changes until lh's countdown for that request is out.
            assert_eq!(
                cache_due_in(&mirror, Wall::from_millis(70_000)),
                Some(240_000)
            );
        }
    }

    #[test]
    fn a_miss_older_than_its_lifetime_says_what_the_countdown_says() {
        let mut mirror = telling(Some(CacheOutcome::Unexplained));

        // A miss stands while lh's countdown for that request has anything
        // left, and gives way to the countdown's own word past it.
        assert_eq!(
            cache_warmth(&mirror, Wall::from_millis(309_999)),
            Some("miss".into())
        );
        assert_eq!(
            cache_warmth(&mirror, Wall::from_millis(310_000)),
            Some("stale $0.34".into())
        );

        mirror.glance.cold_usd = None;
        assert_eq!(
            cache_warmth(&mirror, Wall::from_millis(310_000)),
            Some("stale".into())
        );
    }

    /// The columns of `row` whose crown is on them: the light at its
    /// brightest.
    fn crowned(row: &lh_front::Line) -> Vec<usize> {
        use lh_front::{line::Style, width::columns};

        let mut at = 0;
        let mut covered = Vec::new();

        for span in &row.spans {
            let cells = columns(&span.text);

            if span.style == Style::ShineCore {
                covered.extend(at..at + cells);
            }
            at += cells;
        }

        covered
    }

    fn row(cells: usize) -> lh_front::Line {
        lh_front::Line::new(lh_front::line::Style::Text, &"x".repeat(cells))
    }

    /// The cell the light's first crown stands on, where one is on the row at
    /// `now_ms`.
    fn crown(row: &lh_front::Line, now_ms: u64, phase: u64) -> Option<usize> {
        crowned(&motion::across(row, Crown::LetGo, now_ms, phase))
            .first()
            .copied()
    }

    /// A light moves a cell a frame whatever the row is long: nothing is
    /// stretched over a row of two hundred cells, and nothing crawls on one of
    /// twenty.
    #[test]
    fn a_frame_moves_the_crown_one_cell_whatever_the_row_is_long() {
        for cells in [20, 200] {
            let row = row(cells);
            let mut seen: Vec<usize> = Vec::new();

            for frame in 0..=10 {
                let crowned = crowned(&motion::across(&row, Crown::LetGo, frame * 50, 0));

                assert_eq!(
                    crowned.first().copied(),
                    Some(frame as usize),
                    "{cells} cells at frame {frame}"
                );
                seen.push(crowned[0]);
            }

            // Consecutive frames are one cell apart: the crown never jumps a
            // cell, and never stands still on one.
            assert!(
                seen.windows(2).all(|pair| pair[1] == pair[0] + 1),
                "{cells} cells: {seen:?}"
            );
        }
    }

    /// Each row is measured on its own, from the clock: the frames a light
    /// takes to cross fifteen cells are the same fifteen on a row of twenty and
    /// on a row of two hundred.
    #[test]
    fn the_light_crosses_fifteen_cells_in_fifteen_frames_on_any_row() {
        for cells in [20, 200] {
            let row = row(cells);
            let mut reached: Vec<u64> = Vec::new();

            // The frames the light's first crown stands on the cell two and on
            // the cell fifteen further along. A light that stretched with the
            // row would reach the second one sooner on the longer row.
            for frame in 0..=40u64 {
                if let Some(2 | 17) = crown(&row, frame * 50, 0) {
                    reached.push(frame * 50);
                }
            }

            assert_eq!(reached, [100, 850], "{cells} cells: {reached:?}");
        }
    }

    /// A light that lets go of a front goes on from the cell it was held on:
    /// the phase is its own, and the frames after the hand-over are the cells
    /// after it.
    #[test]
    fn a_light_that_lets_go_goes_on_from_the_cell_it_was_held_on() {
        let row = row(80);
        // Held on cell 20, and let go on the frame five seconds is in.
        let phase = motion::phase(20, 5_000);

        assert_eq!(
            crown(&row, 5_000, phase),
            Some(20),
            "the cell it was let go on"
        );
        assert_eq!(
            crown(&row, 5_050, phase),
            Some(21),
            "the next frame, the next cell"
        );
        assert_eq!(
            crown(&row, 6_000, phase),
            Some(40),
            "a second on, twenty more"
        );

        // The row holds that light and no other.
        assert_eq!(
            crowned(&motion::across(&row, Crown::LetGo, 5_000, phase)),
            [20]
        );
    }

    /// What a frame paints is the answer: the turn named is the frame that
    /// paints something else, and a row with no words in it turns never.
    #[test]
    fn the_turn_named_is_the_frame_that_paints_something_else() {
        let wide = row(40);

        for now in [0, 51, 1_037, 2_399] {
            let turn = motion::turning(&wide, Crown::LetGo, now, 0).expect("a frame ahead");

            assert!(turn > now, "{now} turns at {turn}");
            assert_ne!(
                motion::across(&wide, Crown::LetGo, turn, 0),
                motion::across(&wide, Crown::LetGo, now, 0),
                "the frame named paints what the one before it did, at {now}"
            );
        }

        // A row of one cell is dark for most of its period: the light is on
        // it for one frame of the twenty-five and comes round on the next.
        let tiny = row(1);

        assert_eq!(motion::turning(&tiny, Crown::LetGo, 0, 0), Some(50));
        assert_eq!(motion::turning(&tiny, Crown::LetGo, 150, 0), Some(1_250));

        // A row with no words in it wears no light at all.
        assert_eq!(motion::turning(&row(0), Crown::LetGo, 0, 0), None);
    }

    /// The crown of words that are still being written stands on the last cell
    /// they have reached, and does not move until they do: the words are what
    /// moves, and the light waits at their front for them.
    #[test]
    fn a_crown_holds_the_front_of_words_still_being_written() {
        use lh_front::{line::Style, width::columns};

        let row = row(8);
        let held = Crown::Held {
            cells: 5,
            next: Some(1_000),
        };
        let across = motion::across(&row, held, 0, 0);

        assert_eq!(crowned(&across), [4], "the last cell shown");
        assert_eq!(
            columns(&across.text()),
            8,
            "and no cell of the row is added"
        );
        assert_eq!(
            across,
            motion::across(&row, held, 950, 0),
            "a frame between two steps paints nothing new"
        );
        assert_eq!(motion::turning(&row, held, 0, 0), Some(1_000));

        // The words up to the front are the light's: the base it leaves, its
        // edge, and the crown on the last cell shown. What is past the front
        // is no words yet, and is left as the row had it.
        let styles: Vec<Style> = across
            .spans
            .iter()
            .flat_map(|span| std::iter::repeat_n(span.style, columns(&span.text)))
            .collect();

        assert_eq!(
            styles,
            [
                Style::ShineBase,
                Style::ShineBase,
                Style::ShineEdge,
                Style::ShineEdge,
                Style::ShineCore,
                Style::Text,
                Style::Text,
                Style::Text,
            ]
        );
    }

    /// A front with nothing left to show paints one thing until the stream
    /// brings more: no frame is asked for, and the end of the clock is no
    /// frame at all.
    #[test]
    fn a_held_front_with_nothing_to_show_asks_for_no_frame() {
        let row = row(8);
        let rest = Crown::Held {
            cells: 5,
            next: None,
        };

        assert_eq!(motion::turning(&row, rest, 0, 0), None);
        assert_eq!(motion::turning(&row, rest, u64::MAX, 0), None);

        // A reveal that names the frame it is asked about names nothing new,
        // and the end of the clock names no frame past it.
        let now = Crown::Held {
            cells: 5,
            next: Some(1_000),
        };

        assert_eq!(motion::turning(&row, now, 1_000, 0), None);
        assert_eq!(
            motion::turning(
                &row,
                Crown::Held {
                    cells: 5,
                    next: Some(u64::MAX),
                },
                u64::MAX,
                0
            ),
            None
        );
    }

    /// The cell a light lets go on is the phase it keeps: a row that fills as
    /// it arrives is crossed from its own last cell, not from wherever a clock
    /// shared with every other row has it.
    #[test]
    fn a_light_lets_go_on_the_cell_its_words_reached() {
        let row = row(40);

        // The words reach the row's last cell: nothing is held, and the light
        // goes on from the cell it stood on.
        let phase = motion::phase(7, 1_000);

        assert_eq!(crown(&row, 1_000, phase), Some(7));
        assert_eq!(crown(&row, 1_050, phase), Some(8), "and goes on from there");
    }
}
