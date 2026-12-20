//! The conversation: messages, the shell calls in them, and their results, in
//! an order the transcript checks.
use crate::{
    argv::{InputMode, Shell},
    error::{Error, Result},
    json,
    media::{self, Kind, Media},
    model::Wire,
    text,
    tool::{Builtin, Timeout},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashSet, VecDeque};

/// Calls a reply may hold; a reply with more is not answered.
pub const CALL_LIMIT: usize = 16;
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
/// Bytes of one command: room for a whole file in a heredoc.
pub(crate) const COMMAND_LIMIT: usize = 60 * 1024;
/// The default longest time limit a call may ask for, in seconds (24 hours).
pub const TIMEOUT_LIMIT: u32 = 86_400;
/// Bytes of the reason an `invalid` result gives.
pub const REASON_LIMIT: usize = 1024;
pub const TEXT_LIMIT: usize = 1024 * 1024;
/// Bytes of one prompt: a user message, or the instructions.
pub const PROMPT_LIMIT: usize = 256 * 1024;
/// Bytes of output a tool call may write.
pub const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub id: String,
    /// Always `function`; the chat wire's `type`.
    #[serde(rename = "type", default)]
    pub kind: CallKind,
    pub function: Function,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    #[default]
    Function,
}
/// One argument's name, and the name it had, which a recorded call may
/// still use.
#[derive(Clone, Copy, PartialEq)]
struct Name {
    now: &'static str,
    was: Option<&'static str>,
}
impl Name {
    /// The names a call may give it under: its own, then the one it had.
    fn spellings(&self) -> impl Iterator<Item = &'static str> {
        [self.now].into_iter().chain(self.was)
    }
    /// What `fields` hold for it, taken out of them. Null is the same as
    /// leaving an argument out.
    fn take(self, fields: &mut Map<String, Value>) -> std::result::Result<Option<Value>, String> {
        let Self { now, was } = self;
        let mut take = |name| fields.remove(name).filter(|value| !value.is_null());
        let value = take(now);
        let Some(was) = was else {
            return Ok(value);
        };
        match (value, take(was)) {
            (Some(_), Some(_)) => Err(format!("{was} is the name {now} had: give it as {now}")),
            (value, old) => Ok(value.or(old)),
        }
    }
}
/// The arguments of one tool, declared once: `$tool<T>` holds one `T` for
/// each. Their names are `NAMES`, and `LIST` has them in the order an
/// unknown argument is told them. What a call gives is read into one value
/// for each (`given`), and a schema's properties are written from one for
/// each (`properties`): a parser that destructures the first and a schema
/// that builds the second each name every argument, and no other.
macro_rules! arguments {
    ($(#[$doc:meta])* $tool:ident { $($field:ident $(was $was:ident)?),+ $(,)? }) => {
        $(#[$doc])*
        struct $tool<T> {
            $($field: T),+
        }
        impl $tool<Name> {
            const NAMES: Self = Self {
                $($field: Name {
                    now: stringify!($field),
                    was: arguments!(@was $($was)?),
                }),+
            };
            const LIST: &'static [Name] = &[$(Self::NAMES.$field),+];
        }
        impl $tool<Option<Value>> {
            /// What `fields` give for each argument, or why they cannot.
            fn given(mut fields: Map<String, Value>) -> std::result::Result<Self, String> {
                let names = $tool::<Name>::NAMES;
                Ok(Self {
                    $($field: names.$field.take(&mut fields)?),+
                })
            }
            /// A schema's `properties`: what `self` says of each argument,
            /// under its name. An argument it says nothing of is not offered.
            fn properties(self) -> Value {
                let names = $tool::<Name>::NAMES;
                let mut properties = Map::new();
                $(properties.extend(self.$field.map(|said| (names.$field.now.into(), said)));)+
                Value::Object(properties)
            }
        }
    };
    (@was) => { None };
    (@was $was:ident) => { Some(stringify!($was)) };
}
arguments!(
    /// A shell's arguments. `load` is what `read` was called.
    ShellFields { command, timeout, read was load, store, view }
);
arguments!(
    /// The `mcp` tool's arguments. `load` is what `from` was called.
    McpFields { server, tool, arguments, from was load, schema, timeout, store }
);
arguments!(
    /// The `agent` tool's arguments. `load` is what `attach` was called.
    AgentFields { action, name, profile, prompt, attach was load }
);
/// What an `agent` call does.
#[derive(Clone, Copy)]
enum Action {
    Send,
    Stop,
}
impl Action {
    const ALL: [Self; 2] = [Self::Send, Self::Stop];
    fn name(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Stop => "stop",
        }
    }
    /// The arguments it takes besides `action`.
    fn takes(self) -> &'static [Name] {
        const NAMES: AgentFields<Name> = AgentFields::NAMES;
        match self {
            Self::Send => &[NAMES.name, NAMES.profile, NAMES.prompt, NAMES.attach],
            Self::Stop => &[NAMES.name],
        }
    }
}
impl Call {
    pub fn shell(id: String, arguments: String) -> Self {
        Self {
            id,
            kind: CallKind::Function,
            function: Function {
                name: "shell".into(),
                arguments,
            },
        }
    }
    /// The tool it calls, when that is none of a profile's shells.
    pub fn builtin(&self) -> Option<Builtin> {
        Builtin::named(&self.function.name)
    }
    /// A call any provider takes back: an ID, a plain name, and arguments
    /// that are a JSON object (`repair` makes them so). It may still be
    /// unable to run; `arguments` says why.
    pub(crate) fn validate(&self) -> Result<()> {
        let Function { name, arguments } = &self.function;
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        if !text::valid(&self.id, 256)
            || !text::valid(name, 128)
            || !name.chars().all(plain)
            || object(arguments, false).is_err()
        {
            return Err(Error::new("InvalidToolCall"));
        }
        Ok(())
    }
    /// The arguments of a call, or why it cannot run, in words for the
    /// model. A tool that is neither `mcp` nor `agent` is a shell, whatever
    /// its name: whether the name is one the model was offered is the
    /// frame's to say (`Frame::unknown`). `view` is a shell argument only
    /// where the model was offered it.
    pub fn tool(&self, view: bool) -> std::result::Result<Tool, String> {
        match self.builtin() {
            Some(Builtin::Mcp) => self.mcp().map(Tool::Mcp),
            Some(Builtin::Agent) => self.agent().map(Tool::Agent),
            None => self.arguments(view).map(Tool::Shell),
        }
    }
    /// The shell arguments, or why the call cannot run, in words for the
    /// model. `view` is an argument only where the model was offered it.
    pub(crate) fn arguments(&self, view: bool) -> std::result::Result<Arguments, String> {
        let names = ShellFields::NAMES;
        let offered = |name: &&Name| view || **name != names.view;
        let offered: Vec<Name> = ShellFields::LIST.iter().filter(offered).copied().collect();
        let given = ShellFields::given(self.fields(&offered)?)?;
        let ShellFields {
            command,
            timeout,
            read,
            store: stored,
            view,
        } = given;
        let command = match command {
            Some(Value::String(command)) if text::valid(&command, COMMAND_LIMIT) => Some(command),
            Some(Value::String(_)) => {
                return Err(format!(
                    "command must be 1 to {COMMAND_LIMIT} bytes, without NUL"
                ));
            }
            None => None,
            Some(other) => {
                return Err(format!(
                    "command must be one string of shell code, such as \"ls -la\", not {}",
                    kind(&other)
                ));
            }
        };
        let timeout = shell_timeout(timeout)?;
        let read = reads(read)?;
        if command.is_none() && read.is_empty() {
            return Err("give command to run, or read to return a value".into());
        }
        // A read of a large value is bounded as a command is: a `timeout`
        // beside `read` alone is the time the read may take.
        let store = store(stored)?;
        let view = match view {
            None => false,
            Some(Value::Bool(view)) => view,
            Some(_) => return Err("view must be true or false".into()),
        };
        if view && store.is_some() {
            return Err("store and view do not go together: view's stdout is a file".into());
        }
        Ok(Arguments {
            command,
            timeout,
            read,
            store,
            view,
        })
    }
    /// The `mcp` arguments, or why the call cannot run: `server` alone
    /// lists its tools, `tool` calls one, and `schema` describes it instead.
    fn mcp(&self) -> std::result::Result<McpArguments, String> {
        let given = McpFields::given(self.fields(McpFields::LIST)?)?;
        let McpFields {
            server,
            tool,
            arguments,
            from,
            schema,
            timeout: limit,
            store: stored,
        } = given;
        let server = match server {
            Some(Value::String(server)) if server_named(&server) => server,
            None => return Err("server is missing: give the name of an MCP server".into()),
            Some(other) => {
                return Err(format!(
                    "server must be a server's name, not {}",
                    text::prefix(&other.to_string(), 80)
                ));
            }
        };
        let tool = match tool {
            None => None,
            Some(Value::String(tool)) if tool_named(&tool) => Some(tool),
            Some(other) => {
                return Err(format!(
                    "tool must be a tool's name, not {}",
                    text::prefix(&other.to_string(), 80)
                ));
            }
        };
        let arguments = match arguments {
            None => None,
            Some(Value::Object(arguments)) => Some(arguments),
            Some(other) => {
                return Err(format!(
                    "arguments must be an object, {{}} for none, not {}",
                    kind(&other)
                ));
            }
        };
        let from = from.map(load).transpose()?;
        let schema = match schema {
            None => false,
            Some(Value::Bool(schema)) => schema,
            Some(_) => return Err("schema must be true or false".into()),
        };
        if schema && (arguments.is_some() || from.is_some()) {
            return Err("schema describes a tool instead of calling it: \
                        give arguments or from without it"
                .into());
        }
        if (arguments.is_some() || from.is_some()) && tool.is_none() {
            return Err("arguments and from name a tool's own: give tool too".into());
        }
        if from.is_some() && arguments.is_some() {
            return Err("from and arguments do not go together: from holds the arguments".into());
        }
        let ask = match (tool, schema) {
            (None, _) => McpAsk::List,
            (Some(tool), true) => McpAsk::Describe { tool },
            (Some(tool), false) => McpAsk::Call {
                tool,
                arguments: match from {
                    Some(from) => McpInput::From(from),
                    None => McpInput::Given(arguments.unwrap_or_default()),
                },
            },
        };
        Ok(McpArguments {
            server,
            ask,
            timeout: timeout(limit)?,
            store: store(stored)?,
        })
    }
    /// The `agent` arguments, or why the call cannot run. One `action`
    /// says what the call does, and each action takes its own fields: no
    /// other combination of fields means anything.
    fn agent(&self) -> std::result::Result<AgentArguments, String> {
        let given = AgentFields::given(self.fields(AgentFields::LIST)?)?;
        let AgentFields {
            action,
            name,
            profile: runs,
            prompt: told,
            attach,
        } = given;
        let actions = || Action::ALL.map(Action::name).join(", ");
        let action = match action {
            Some(Value::String(action)) => {
                let named = Action::ALL.into_iter().find(|one| one.name() == action);
                named.ok_or_else(|| {
                    format!("action must be one of {}, not \"{action}\"", actions())
                })?
            }
            None => return Err(format!("action is missing: give one of {}", actions())),
            Some(other) => {
                return Err(format!(
                    "action must be one of {}, not {}",
                    actions(),
                    kind(&other)
                ));
            }
        };
        let names = AgentFields::NAMES;
        let takes = action.takes();
        let given = [
            (names.name, name.is_some()),
            (names.profile, runs.is_some()),
            (names.prompt, told.is_some()),
            (names.attach, attach.is_some()),
        ];
        let mut given = given.iter();
        if let Some((field, _)) = given.find(|(field, given)| *given && !takes.contains(field)) {
            let takes: Vec<_> = takes.iter().map(|field| field.now).collect();
            return Err(format!(
                "{} takes {}; it does not take {}",
                action.name(),
                takes.join(", "),
                field.now
            ));
        }
        let action = match action {
            Action::Send => AgentAction::Send {
                name: child(name)?,
                profile: profile(runs)?,
                prompt: prompt(told)?,
                attach: attach.map(load).transpose()?,
            },
            Action::Stop => AgentAction::Stop { name: child(name)? },
        };
        Ok(AgentArguments { action })
    }
    /// The arguments as a JSON object that holds none but `known` ones,
    /// under the name each has or had.
    fn fields(&self, known: &[Name]) -> std::result::Result<Map<String, Value>, String> {
        let value = json::strict(self.function.arguments.as_bytes())
            .map_err(|e| format!("invalid arguments: {e}"))?;
        let Value::Object(mut fields) = value else {
            return Err("the arguments must be a JSON object".into());
        };
        // The one-sentence caption a session's recorded tool schema may still
        // require: taken, never shown, so the call it rides on runs.
        fields.remove("description");
        let known: Vec<&str> = known.iter().flat_map(Name::spellings).collect();
        if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
            let name = text::prefix(name, 64);
            return Err(format!(
                "unknown argument {name:?}; the arguments are {known:?}"
            ));
        }
        Ok(fields)
    }
    /// The name a call stores its output under, when its arguments hold a
    /// valid one, whatever else is wrong with them: a call that cannot run
    /// still leaves the name referring to nothing.
    pub fn store(&self) -> Option<String> {
        let value = json::strict(self.function.arguments.as_bytes()).ok()?;
        let name = value.get("store")?.as_str()?;
        store_named(name).then(|| name.into())
    }
}
/// A name `store` may bind: a plain name that is not a number.
pub fn store_named(name: &str) -> bool {
    named(name) && !number(name)
}
/// The longest name of a stored output.
pub(crate) const NAME_LIMIT: usize = 64;
/// The longest `MOUNT/PATH` that `load` takes.
pub(crate) const PATH_LIMIT: usize = 1024;
/// A stored output's name or number: 1 to `NAME_LIMIT` of A-Z a-z 0-9 _ . -.
fn named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=NAME_LIMIT).contains(&name.len()) && name.bytes().all(plain)
}
/// The mount and the path under it that `name` reads, when it is
/// `MOUNT/PATH`: a mount's name, then plain names, none `.` or `..`, so the
/// path never leaves the mount by its spelling.
pub fn mounted(name: &str) -> Option<(&str, &str)> {
    let (mount, path) = name.split_once('/')?;
    let plain = |part: &str| !part.is_empty() && part != "." && part != "..";
    (server_named(mount)
        && text::valid(name, PATH_LIMIT)
        && !name.chars().any(text::moves)
        && path.split('/').all(plain))
    .then_some((mount, path))
}
/// The mount and the directory under it that `name` lists, when it is
/// `MOUNT/` or `MOUNT/DIR/`: the mount's own directory has the empty path.
pub fn listed(name: &str) -> Option<(&str, &str)> {
    let directory = name.strip_suffix('/')?;

    match mounted(directory) {
        Some(found) => Some(found),
        None => server_named(directory).then_some((directory, "")),
    }
}
/// What `load` takes for a list of everything it can name.
pub const ROOT: &str = "/";
/// What `load` takes for the session's own append-only JSONL log (including pre-compaction history).
pub const LOG: &str = "/log";
/// What `load` takes for the chat: every turn's messages, cut to fit. With a
/// turn's number after it, as `/chat/7`, that turn whole.
pub const CHAT: &str = "/chat";
/// The turn of the chat that `name` reads, when it is `/chat/N`, and none
/// when it is `/chat`: the overview.
pub fn chat(name: &str) -> Option<Option<u64>> {
    let rest = name.strip_prefix(CHAT)?;

    if rest.is_empty() {
        return Some(None);
    }

    let turn = rest.strip_prefix('/')?;
    let plain = !turn.is_empty() && !turn.starts_with('0') && number(turn);

    plain.then(|| turn.parse().ok()).flatten().map(Some)
}
/// Only digits: the number of an output, never a name a call gives.
pub fn number(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_digit())
}
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
fn timeout(value: Option<Value>) -> std::result::Result<Option<u32>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let s = (value.as_f64()).filter(|s| s.fract() == 0.0);
    match s.filter(|s| (1.0..=TIMEOUT_LIMIT.into()).contains(s)) {
        Some(s) => Ok(Some(s as u32)),
        None => Err(format!(
            "timeout must be a whole number from 1 to {TIMEOUT_LIMIT}, not {}",
            text::prefix(&value.to_string(), 64)
        )),
    }
}
/// A shell's own `timeout`, where `0` is no limit. How much a call may ask
/// for is its shell's to say, so any whole number of seconds is one here.
fn shell_timeout(value: Option<Value>) -> std::result::Result<Option<Timeout>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let s = (value.as_f64()).filter(|s| s.fract() == 0.0);
    match s.filter(|s| (0.0..=f64::from(u32::MAX)).contains(s)) {
        Some(s) => Ok(Some(Timeout::from(s as u32))),
        None => Err(format!(
            "timeout must be a non-negative whole number, not {}",
            text::prefix(&value.to_string(), 64)
        )),
    }
}
fn store(value: Option<Value>) -> std::result::Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(name)) if named(&name) && !number(&name) => Ok(Some(name)),
        Some(Value::String(name)) if named(&name) => Err(format!(
            "store must not be only digits: numbers already name outputs, not {name:?}"
        )),
        Some(other) => Err(format!(
            "store must be 1 to {NAME_LIMIT} of A-Z a-z 0-9 _ . -, not {}",
            text::prefix(&other.to_string(), 80)
        )),
    }
}
/// A child's name, or why it is not one.
fn child(value: Option<Value>) -> std::result::Result<String, String> {
    match value {
        Some(Value::String(name)) if child_named(&name) => Ok(name),
        None => Err("name is missing: give the child's name".into()),
        Some(other) => Err(format!(
            "name must be 1 to 64 of A-Z a-z 0-9 _ -, not {}",
            text::prefix(&other.to_string(), 80)
        )),
    }
}
/// A profile a new child runs, by a name this session may start.
fn profile(value: Option<Value>) -> std::result::Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(profile)) if text::valid_label(&profile) => Ok(Some(profile)),
        Some(other) => Err(format!(
            "profile must be a profile's name, not {}",
            text::prefix(&other.to_string(), 80)
        )),
    }
}
/// What a child is told to do.
fn prompt(value: Option<Value>) -> std::result::Result<String, String> {
    match value {
        Some(Value::String(prompt)) if text::valid(&prompt, PROMPT_LIMIT) => Ok(prompt),
        Some(Value::String(_)) => Err(format!(
            "prompt must be 1 to {} KiB, without NUL",
            PROMPT_LIMIT / 1024
        )),
        None => Err("prompt is missing: give the message to the child".into()),
        Some(other) => Err(format!("prompt must be a string, not {}", kind(&other))),
    }
}
/// One or more values to read, in order: a string, or an array of 1 to
/// `LOADS_LIMIT` strings.
fn reads(value: Option<Value>) -> std::result::Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    match value {
        Value::String(name) => Ok(vec![loaded(name)?]),
        Value::Array(items) => {
            if items.is_empty() || items.len() > crate::value::LOADS_LIMIT {
                return Err(format!(
                    "read must name 1 to {} values, not {}",
                    crate::value::LOADS_LIMIT,
                    items.len()
                ));
            }
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(name) => loaded(name),
                    other => Err(format!(
                        "read must be a name or an array of names, not {}",
                        kind(&other)
                    )),
                })
                .collect()
        }
        other => Err(unreadable(&other)),
    }
}
/// One value to read.
fn load(value: Value) -> std::result::Result<String, String> {
    match value {
        Value::String(name) => loaded(name),
        other => Err(unreadable(&other)),
    }
}
/// A name `load` may spell, or why it is none.
fn loaded(name: String) -> std::result::Result<String, String> {
    match loadable(&name) {
        true => Ok(name),
        false => Err(unreadable(&Value::String(name))),
    }
}
fn unreadable(value: &Value) -> String {
    format!(
        "read must be a stored output's name or number, an attachment's name, \
         MOUNT/PATH, /chat or /chat/N, or / for a list of them, or an array of these, not {}",
        text::prefix(&value.to_string(), 80)
    )
}
/// Whether `load` may spell `name`, whatever it means.
fn loadable(name: &str) -> bool {
    let session = name == ROOT || name == LOG || chat(name).is_some();

    named(name) || mounted(name).is_some() || listed(name).is_some() || session
}
/// A child's name: 1 to 64 of A-Z a-z 0-9 _ -, a directory's name.
pub fn child_named(name: &str) -> bool {
    server_named(name)
}
/// A shell's name, which is its tool's: 1 to 64 of A-Z a-z 0-9 _ -, and
/// none of the tools lh has under any profile.
pub fn shell_named(name: &str) -> bool {
    server_named(name) && Builtin::named(name).is_none()
}
/// An MCP server's name in the config: 1 to 64 of A-Z a-z 0-9 _ -.
pub fn server_named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-".contains(&b);
    (1..=64).contains(&name.len()) && name.bytes().all(plain)
}
/// A name an MCP tool may have: 1 to 128 of A-Z a-z 0-9 _ . -.
pub fn tool_named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=128).contains(&name.len()) && name.bytes().all(plain)
}
/// Arguments a provider would not take back become `{}`: a provider that
/// parses them would reject every later request. Returns why, with the start
/// of what the model sent. `long` says the stream sent more than was kept.
pub fn repair(arguments: &mut String, long: bool) -> Option<String> {
    let why = object(arguments, long).err()?;
    let shown = text::prefix(arguments, 256);
    let verb = if shown.len() == arguments.len() {
        "were"
    } else {
        "began"
    };
    let reason = format!(
        "the arguments {why}, so they were replaced with {{}}. They {verb}: {}",
        Value::from(shown)
    );
    *arguments = "{}".into();
    Some(reason)
}
/// Why arguments are not a JSON object within `ARGUMENT_LIMIT`.
fn object(arguments: &str, long: bool) -> std::result::Result<(), String> {
    if long || arguments.len() > ARGUMENT_LIMIT {
        return Err(format!("passed {} KiB", ARGUMENT_LIMIT / 1024));
    }
    match json::strict(arguments.as_bytes()) {
        Ok(value) if value.is_object() => Ok(()),
        Ok(_) => Err("are not a JSON object".into()),
        Err(error) => Err(format!("are not valid JSON ({error})")),
    }
}
include!("conversation/messages.rs");

#[cfg(test)]
mod tests {
    include!("conversation/tests_0.rs");
}
