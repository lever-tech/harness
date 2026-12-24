//! Closed records. These tables are both the reader's vocabulary and the manual.
use crate::tree::{At, Tree, scalar};
use lh_core::error::{Error, Fact, Result};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;

pub struct Field {
    pub name: &'static str,
    pub takes: &'static str,
    pub doc: &'static str,
}

macro_rules! fields {
    ($name:ident { $($field:ident: $takes:literal => $doc:literal),* $(,)? }) => {
        pub const $name: &[Field] = &[$(Field {
            name: stringify!($field), takes: $takes, doc: $doc,
        }),*];
    };
}

fields!(PROFILE {
    model: "MODEL name or record" => "The model this profile runs on, unless a person chose another for the session; unset takes the one `default` names.",
    description: "text" => "One-line summary shown to a parent profile that may start this one; at most 1024 characters.",
    effort: "[EFFORT...]" => "The efforts this role prefers, in order: the first the model offers wins, and one effort is one preference. Unset takes the model's own.",
    rules: "[PATH...]" => "System prompt files joined byte for byte; unset uses the built-in prompt.",
    hidden: "boolean" => "Default false: leaves the profile out of the listing; by name, and as an agent, it is still reachable.",
    tool_descriptions: "name or {mcp, agent}" => "Files replacing the tools' descriptions; a shell's is its record's `description`.",
    mcp: "[SERVER or {server, tools, name}...]" => "Selected servers and optional tool patterns; absent servers grant nothing.",
    agents: "[PROFILE or {profile, name, model}...]" => "Profiles this model may start, each by name or under a name of this profile's own, and optionally on a model of the entry's own, else the child's own profile `model`, else this profile's model; cycles are refused.",
    policy: "POLICY name or record" => "Ordered whole-call rules per tool; default allows agent calls.",
    shells: "[SHELL or {shell, name, target}...]" => "The shells, at most 16, each a tool of its name, in the order written. Default: one, `shell`; `[]` for none.",
    meter: "{template, command, timeout_s, max_bytes}" => "Opt-in footer appended to tool results (off by default).",
    mounts: "{NAME: PATH...}" => "Named host directories: the model reads them, you send their files.",
    private_mounts: "{NAME: PATH...}" => "Named host directories only you send files of; a name is in one of the two.",
    compact_reserve: "1 to 1000000000" => "Tokens kept free when the context is refreshed; default 32000.",
    max_running_agents: "1 to 1024" => "Agents of one session's whole tree that run at once; default 32.",
    retry_budget_s: "0 to 1800" => "Elapsed retry budget; default 300 seconds; zero disables retries.",
});
fields!(MODEL {
    id: "text" => "Required provider model id, 1 to 256 bytes; MODEL must be replaced.",
    provider: "PROVIDER name or record" => "Required provider connection settings.",
    context_tokens: "1 to 1000000000" => "Model window: the refresh threshold derives from it, and the border shows the context against it.",
    max_tokens: "1 to 4294967295" => "Reply cap, smaller than the window; required for Claude.",
    cost: "rates record" => "Nonnegative USD per million tokens, for displayed estimates only.",
    billing: "metered | plan" => "How the provider charges: by the token, else not at all; default metered. A plan shows no dollars and never estimates one.",
    media: "[MIME...]" => "Supported media types, without repeats.",
    cache_ttl: "5m | 1h" => "How long the provider keeps a prompt it has seen: Claude is asked for it, default 1h; elsewhere it is your word, and says when a session has gone cold.",
    extra_body: "JSON map" => "Extra request fields, at most 4096 bytes, excluding wire-owned keys.",
    efforts: "[EFFORT...]" => "Allowed efforts in picker order, no repeats; unset offers the wire's set.",
    default_effort: "EFFORT" => "The effort a role that asks for none runs at; must be one the model offers.",
    compact_threshold: "1 to 1000000000" => "Refresh the context after a batch at this many tokens; default window less reserve.",
});
fields!(DEFAULT {
    profile: "PROFILE name" => "The profile a command starts when it names none.",
    model: "MODEL name" => "The model a profile runs on when it names none of its own, and no model was chosen for the session.",
});
fields!(PROVIDER {
    endpoint: "URL" => "Required endpoint; plain HTTP requires loopback or allow_http.",
    wire: "chat_completions | openai_responses | anthropic_messages | gemini_interactions" => "Request format; default chat_completions.",
    dialect: "standard | gemini | opencode | chatgpt" => "Provider dialect layered over wire; unset infers from known HTTPS endpoints.",
    api_key_command: "text" => "Command printing a key, at most 4096 bytes; runs at a request, and its key is used for an hour unless the provider refuses it; `lh auth token` runs at every request.",
    headers: "text map" => "Bounded static HTTP headers sent with every request; values are redacted in show.",
    ca_file: "PATH" => "CA roots replacing the system roots.",
    allow_http: "boolean" => "Allow plaintext to non-loopback hosts; default false.",
    proxy_env: "boolean" => "Use proxy environment variables; default false.",
    billing: "metered | plan" => "How this provider charges; a model's own `billing` overrides it.",
    limits: "{headers, command}" => "Subscription rate windows, read off response headers or printed by a command; unset says nothing on the border.",
});
fields!(LIMITS {
    headers: "[WINDOW...]" => "Windows read off response headers, at most 8 and at least one where there is no command.",
    command: "[PROGRAM, ARG...]" => "Prints the windows as JSON on stdout; run by the daemon, never through a shell.",
    timeout_s: "1 to 30" => "The command's deadline in seconds; default 5.",
    max_bytes: "512 to 65536" => "The most stdout bytes of the command read; default 16384.",
    interval_s: "10 to 3600" => "The least seconds between two runs of the command, no less than its deadline; default 60.",
});
fields!(LIMIT_WINDOW {
    label: "text" => "What the border calls the window, such as `5h`: 1 to 16 bytes without spaces.",
    used: "HEADER" => "Required response header that says how much of the window is used.",
    scale: "percent | fraction" => "Required: whether that header writes `37` or `0.37`.",
    reset: "{header, form}" => "The header that says when the window resets, where the provider says.",
});
fields!(LIMIT_RESET {
    header: "HEADER" => "Required response header that says when the window resets.",
    form: "epoch | rfc3339 | seconds_after" => "Required: Unix seconds, a date and time, or seconds from the response.",
});
fields!(SERVER {
    command: "[PROGRAM, ARG...]" => "Stdio transport, exclusive with url; starts only when used.",
    url: "URL" => "HTTP transport; neither transport means an absent server.",
    allow_http: "boolean" => "Allow non-loopback plaintext MCP; default false.",
    headers: "text map" => "Bounded static HTTP headers; values are redacted in show.",
    dialect: "current | legacy" => "Protocol dialect; unset discovers it.",
    credential_command: "[PROGRAM, ARG...]" => "Lazy HTTP credential command, redacted in show.",
    oauth: "{issuer, client_id, scopes, callback_port}" => "Pinned HTTPS public-client OAuth settings.",
    timeout_s: "1 to 86400" => "Server operation deadline; default 60 seconds.",
});
fields!(POLICY {
    SHELL: "rules or action" => "The whole-call regex rules of the shell of this name, in written order; last match wins.",
    mcp: "rules or action" => "MCP whole-call regex rules in written order; last match wins.",
    agent: "rules or action" => "Agent whole-call regex rules in written order; last match wins.",
});
fields!(TOOLS {
    mcp: "PATH" => "MCP tool description file.",
    agent: "PATH" => "Agent tool description file.",
});
fields!(SHELL {
    command: "[PROGRAM, ARG...]" => "Required; at most 4096 bytes; a program with a `/` resolves against the file declaring it; a `{input}` word is where the command goes.",
    cwd: "PATH or $target" => "The directory its commands run in; unset is `/`; the built-in default shell sets `$target`.",
    target: "text or $PWD" => "What the shell runs on, or where lh itself runs; unset names none; the built-in default shell sets `$PWD`.",
    input: "arg | stdin" => "Where the command goes: the last argument, or stdin, which then takes no `load` with a command and no `{input}`; default `arg`.",
    env: "text map" => "Variables its commands get besides lh's own: at most 64 and 16384 bytes, no `=` or NUL in a name.",
    description: "PATH" => "The file replacing the tool's own description.",
    timeout_s: "0 to 86400" => "Deadline of a call that names none (0 for no limit); default 60 seconds.",
    max_timeout_s: "0 to 86400" => "Longest timeout a call may ask for (0 for no limit); default 86400 seconds.",
    output_bytes: "1024 to 1048576" => "Output the model reads at most; default 32768 bytes.",
});
fields!(METER {
    template: "text" => "Template with `{key}` harness placeholders (1 to 512 bytes).",
    command: "[PROGRAM, ARG...]" => "Host command that receives harness metrics JSON on stdin and prints a footer on stdout.",
    timeout_s: "1 to 30" => "Command timeout in seconds; default 2.",
    max_bytes: "64 to 4096" => "Maximum footer bytes appended to a tool result; default 512.",
});
fields!(SHELL_SELECTION {
    shell: "SHELL name or record" => "Required shell selection.",
    name: "NAME" => "Visible name; required for an inline shell.",
    target: "text or $PWD" => "Overrides the shell record's target.",
});
fields!(SELECTION {
    server: "SERVER name or record" => "Required server selection.",
    tools: "[PATTERN...]" => "Tool name or prefix ending in *, default every tool.",
    name: "NAME" => "Visible name; required for an inline server.",
});

fields!(AGENT_SELECTION {
    profile: "PROFILE name" => "Required profile selection.",
    name: "NAME" => "Visible name, shown and started by this profile alone; default the profile's own name.",
    model: "MODEL name" => "The model this child runs on, as `models/KEY` or `KEY`; unset takes the child's own profile `model`, else the parent's model, else `default`. A child keeps the model it was born on.",
    effort: "[EFFORT...]" => "The efforts this child runs at, in order: the first its model offers wins, ahead of the child's profile `effort`. Unset takes the child's profile `effort`.",
});

fields!(THEME {
    text: "LOOK" => "What the model says; its colors are those of every role that names none.",
    prompt: "LOOK" => "What you wrote: a prompt in the history, the draft.",
    paper: "LOOK" => "The ground of what you wrote: a message in the history in its background, across the width.",
    muted: "LOOK" => "Output, facts, times, hints.",
    chrome: "LOOK" => "Tree marks, borders, rules.",
    heading: "LOOK" => "A Markdown heading.",
    marker: "LOOK" => "The mark that opens a list item.",
    code: "LOOK" => "Inline code.",
    link: "LOOK" => "A link.",
    strong: "LOOK" => "Strong emphasis.",
    emphasis: "LOOK" => "Emphasis.",
    ask: "LOOK" => "What waits for your answer.",
    notice: "LOOK" => "What the client tells you in passing.",
    fault: "LOOK" => "What went wrong.",
    selection: "LOOK" => "The block or menu row under the cursor.",
    match: "LOOK" => "The parts of a menu row that answer what was typed.",
    misspelled: "LOOK" => "A word of the draft that no dictionary has.",
    shine_base: "LOOK" => "A header's words while the shine of running work sweeps over them.",
    shine_edge: "LOOK" => "The edge either side of the shine's crown.",
    shine_core: "LOOK" => "The crown of the shine: its one brightest cell.",
});
fields!(LOOK {
    fg: "COLOR" => "The color of the text.",
    bg: "COLOR" => "The color behind it.",
    bold: "boolean" => "Default false.",
    dim: "boolean" => "Default false.",
    italic: "boolean" => "Default false.",
    underline: "boolean" => "Default false.",
    reverse: "boolean" => "The two colors swapped; default false.",
});

fields!(NOTIFY {
    on: "[asks | failed | done...]" => "Which needs ring; default all three.",
    when: "away | always" => "Whether a need rings only while you are not at the client; default away.",
    sessions: "all | shown" => "Every session in the list, or the one on screen and its agents; default all.",
    how: "[desktop | bell...]" => "How the terminal is asked to ring; default both.",
    command: "[PROGRAM, ARG...]" => "Run for each ring with its title and body added; unset runs none.",
    report: "[status | resume...]" => "What the terminal is told of the client: what it does (OSC 7501), and the command that reopens it (OSC 7577); default both.",
});

fields!(SPELL {
    dictionaries: "[NAME...]" => "Hunspell dictionaries to check by, 1 to 8, each a file name without its ending; unset takes those of your locale, English, and any in another alphabet.",
});

fields!(ROOT {
    profiles: "map of NAME: Profile" => "The entries a person starts; `default` names one, a short name leaves `profiles` out.",
    models: "map of NAME: Model" => "The model axis: provider, id, window, efforts and the effort it carries when a role asks for none.",
    providers: "map of NAME: Provider" => "Where models are reached.",
    policies: "map of NAME: Policy" => "What a call needs before it runs.",
    shells: "map of NAME: Shell" => "What a profile's commands run through.",
    servers: "map of NAME: Server" => "The MCP servers a profile may select.",
    theme: "LOOK name or Theme" => "How the terminal client looks.",
    themes: "map of NAME: Theme" => "Where a theme record waits to be named.",
    status: "{left: [PART...], right: [PART...]}" => "What each side of the status bar under the draft says; a side left out keeps its default. A part is a name the manual lists, or a variable of a shell: `$cwd`, `$NAME`, or `$SHELL.NAME`.",
    notify: "boolean or Notify" => "What the terminal client tells you when a session you are not looking at needs you, and how; default true.",
    zoom: "story | steps | everything" => "How much of a session the terminal client shows when it opens: the story is prompts and answers, steps a line for each call, everything every output and thought; default story.",
    spell: "boolean or Spell" => "Whether the terminal client marks misspelled words of the draft, and by which dictionaries; default true.",
    keys: "text map" => "Key sequences of one key or two, each bound to a command of the terminal client; a command name of nothing unbinds the sequence.",
    default: "PROFILE name or {profile, model}" => "What a command starts when it names no profile: the profile, and the model it runs on.",
});

pub(crate) const RECORDS: &[(&str, &[Field])] = &[
    ("Root", ROOT),
    ("Profile", PROFILE),
    ("Default", DEFAULT),
    ("Model", MODEL),
    ("Provider", PROVIDER),
    ("Limits", LIMITS),
    ("Limits window", LIMIT_WINDOW),
    ("Limits reset", LIMIT_RESET),
    ("Server", SERVER),
    ("Policy", POLICY),
    ("Tool descriptions", TOOLS),
    ("MCP selection", SELECTION),
    ("Shell", SHELL),
    ("Meter", METER),
    ("Shell selection", SHELL_SELECTION),
    ("Agent selection", AGENT_SELECTION),
    ("Theme", THEME),
    ("Notify", NOTIFY),
    ("Spell", SPELL),
    ("Look", LOOK),
];

pub struct Record<'a> {
    pub tree: &'a Tree,
    pub at: At<'a>,
    schema: &'static [Field],
    fields: BTreeMap<&'a str, At<'a>>,
}
impl<'a> Record<'a> {
    pub fn read(tree: &'a Tree, at: At<'a>, fields: &'static [Field]) -> Result<Self> {
        Self::open(tree, at, fields, fields, |_| false)
    }
    /// As `read`, of a record whose keys are also names the file gives:
    /// those `named` takes, which the first of `fields` stands for.
    pub fn keyed(
        tree: &'a Tree,
        at: At<'a>,
        fields: &'static [Field],
        named: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        Self::open(tree, at, fields, &fields[1..], named)
    }
    /// The record at `at`, each key one of `own` or one `named` takes:
    /// another is refused, with `fields` as what is allowed.
    fn open(
        tree: &'a Tree,
        at: At<'a>,
        fields: &'static [Field],
        own: &[Field],
        named: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        let at = resolve(tree, at)?;
        let mut values = BTreeMap::new();
        let mut unknown = Vec::new();
        for (key, value) in tree.members(at)? {
            let name = scalar(key).unwrap_or_default();
            if !own.iter().any(|field| field.name == name) && !named(name) {
                unknown.push((at.inside(key), name));
                continue;
            }
            values.insert(name, value);
        }
        if let Some((first, _)) = unknown.first() {
            let allowed = fields
                .iter()
                .map(|field| field.name)
                .collect::<Vec<_>>()
                .join(", ");
            let reason = if unknown.len() == 1 {
                format!(
                    "unknown field `{}`; allowed fields: {allowed}",
                    unknown[0].1
                )
            } else {
                let fields = unknown
                    .iter()
                    .map(|(at, name)| {
                        let (_, mark) = tree.origin(*at);
                        format!(
                            "unknown field `{name}` at line {}, column {}",
                            mark.line, mark.column
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                format!("{fields}; allowed fields: {allowed}")
            };
            return Err(tree.fail(*first, "InvalidConfig", &reason));
        }

        Ok(Self {
            tree,
            at,
            schema: fields,
            fields: values,
        })
    }
    pub fn get(&self, name: &str) -> Option<At<'a>> {
        self.fields.get(name).copied()
    }
    /// The keys it was written with, by name.
    pub fn names(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.fields.keys().copied()
    }
    pub fn need(&self, name: &str) -> Result<At<'a>> {
        self.get(name).ok_or_else(|| {
            self.tree.fail(
                self.at,
                "InvalidConfig",
                &format!("missing required field `{name}`"),
            )
        })
    }
    pub fn typed<T: DeserializeOwned>(&self, name: &'static str) -> Result<Option<T>> {
        self.get(name).map(|at| self.tree.typed(at)).transpose()
    }
    pub fn owns(&self, error: &Error) -> bool {
        error_field(error).is_some_and(|name| self.schema.iter().any(|field| field.name == name))
    }
    /// Whether this record wrote the field `error` names, rather than merely
    /// taking a field of that name: `billing` is a provider's and a model's
    /// both, and the record that wrote it is the one an error is about.
    pub fn wrote(&self, error: &Error) -> bool {
        self.owns(error) && error_field(error).is_some_and(|name| self.get(name).is_some())
    }
    pub fn locate(&self, error: Error) -> Error {
        let name = error_field(&error).unwrap_or("");
        let at = self
            .get(name)
            .map(|at| self.tree.input(at).unwrap_or(at))
            .unwrap_or(self.at);
        let location = self.tree.fail(at, error.name(), "");
        let mut error = error;
        for fact in location.facts() {
            if !matches!(fact, Fact::Reason(_)) {
                error = error.with(fact.clone());
            }
        }
        error
    }
}

fn error_field(error: &Error) -> Option<&'static str> {
    error.facts().iter().find_map(|fact| match fact {
        Fact::Field(name) => Some(*name),
        _ => None,
    })
}

/// Resolves a record target through `inputs`/`with:` and named references into
/// its defining scope.
pub fn resolve<'a>(tree: &'a Tree, at: At<'a>) -> Result<At<'a>> {
    let at = tree.input(at)?;
    if scalar(at.node).is_some() {
        tree.input(tree.name(at)?.at)
    } else {
        Ok(at)
    }
}
