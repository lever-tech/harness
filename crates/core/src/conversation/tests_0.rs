use super::*;
// The prompts live beside the config that names them; the schema and
// the text it documents are checked together.
const SHELL: &str = include_str!("../../../config/src/prompts/shell.md");
const MCP: &str = include_str!("../../../config/src/prompts/mcp.md");
/// `arguments => error` lines.
fn cases(table: &str) -> impl Iterator<Item = (&str, &str)> {
    table
        .trim()
        .lines()
        .map(|line| line.trim().split_once(" => ").unwrap())
}
fn call(name: &str, arguments: &str) -> Call {
    let mut call = Call::shell("c".into(), arguments.into());
    call.function.name = name.into();
    call
}
fn args(arguments: &str, view: bool) -> std::result::Result<Arguments, String> {
    call("shell", arguments).arguments(view)
}
#[test]
fn the_arguments_are_the_command_and_an_optional_timeout() {
    let args = |arguments: &str| args(arguments, false).map(|a| (a.command, a.timeout));
    let ls = |timeout| Ok((Some("ls".into()), timeout));
    assert_eq!(args(r#"{"command":"ls","timeout":null}"#), ls(None));
    assert_eq!(
        args(r#"{"command":"ls","timeout":30.0}"#),
        ls(Some(30.into()))
    );
    // `0` is no limit: whether a call may ask for none is its shell's to say.
    assert_eq!(
        args(r#"{"command":"ls","timeout":0}"#),
        ls(Some(Timeout::Unlimited))
    );
    let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
    assert!(args(&long).is_ok());
    for (arguments, error) in cases(
        r#"
            {} => give command to run, or read to return a value
            {"cwd":"."} => unknown argument "cwd"; the arguments are ["command", "timeout", "read", "load", "store"]
            {"command":["ls","-la"]} => command must be one string of shell code, such as "ls -la", not an array
            {"command":""} => command must be 1 to 61440 bytes, without NUL
            {"command":"ls","timeout":"60s"} => timeout must be a non-negative whole number, not "60s"
            {"command":"ls","timeout":-1} => timeout must be a non-negative whole number, not -1
            {"command":"ls","dir":"."} => unknown argument "dir"; the arguments are ["command", "timeout", "read", "load", "store"]
            "#,
    ) {
        assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
    }
    let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
    assert!(args(&long).is_err());
    // A caption a recorded schema asks for is taken, and never offered.
    let caption = args(r#"{"command":"ls","description":"list"}"#).unwrap();
    assert_eq!(caption.0.as_deref(), Some("ls"));
    let schema = shell_schema(
        "shell",
        SHELL,
        60.into(),
        86_400.into(),
        &[],
        "",
        crate::argv::InputMode::Arg,
    );
    let parameters = &schema["parameters"];
    assert_eq!(parameters["required"], json!([]));
    assert!(parameters["properties"].get("description").is_none());
    let text = schema["description"].as_str().unwrap();
    assert!(!text.contains("description"), "{text}");
}
#[test]
fn a_direct_read_needs_read_and_takes_a_timeout_of_its_own() {
    let direct = args(r#"{"read":"skills/read.md"}"#, false).unwrap();
    assert!(direct.command.is_none());
    assert_eq!(direct.read, vec!["skills/read.md"]);
    assert!(args(r#"{"command":null,"read":"0","timeout":null}"#, false).is_ok());
    assert_eq!(
        args(r#"{}"#, false).unwrap_err(),
        "give command to run, or read to return a value"
    );
    // A read of a large value is as bounded as a command: `timeout` stands
    // beside it.
    assert_eq!(
        args(r#"{"read":"0","timeout":1}"#, false).unwrap().timeout,
        Some(1.into())
    );
    assert_eq!(
        args(r#"{"read":"0","command":""}"#, false).unwrap_err(),
        "command must be 1 to 61440 bytes, without NUL"
    );
    assert!(
        args(r#"{"read":"photo.png","view":true}"#, true)
            .unwrap()
            .view
    );
    // `load` is the name `read` had: a call recorded then still runs, once.
    let legacy = args(r#"{"load":"skills/read.md"}"#, false).unwrap();
    assert_eq!(legacy.read, vec!["skills/read.md"]);
    assert_eq!(
        args(r#"{"read":"a","load":"a"}"#, false).unwrap_err(),
        "load is the name read had: give it as read"
    );
}

#[test]
fn store_is_a_name_and_read_a_name_number_or_mounted_path() {
    let call = |arguments: &str| call("shell", arguments);
    let args = |arguments: &str| args(arguments, true).map(|a| (a.read, a.store));
    let long = "n".repeat(NAME_LIMIT);
    let named = format!(r#"{{"command":"wc","read":"3","store":"{long}"}}"#);
    assert_eq!(args(&named), Ok((vec!["3".into()], Some(long.clone()))));
    assert_eq!(call(&named).store(), Some(long));
    let unnamed = args(r#"{"command":"wc","read":"a-1.b_C","store":null}"#);
    assert_eq!(unnamed, Ok((vec!["a-1.b_C".into()], None)));
    let skill = args(r#"{"command":"cat","read":"skills/x/SKILL.md"}"#);
    assert_eq!(skill, Ok((vec!["skills/x/SKILL.md".into()], None)));

    // A list is asked for by a name too: a directory's, or everything's.
    for list in ["/", "s/", "s/x/"] {
        let arguments = json!({"read": list}).to_string();
        assert_eq!(args(&arguments), Ok((vec![list.into()], None)), "{list}");
    }

    let bad = |name: &str| {
        format!(
            "read must be a stored output's name or number, an attachment's name, \
                 MOUNT/PATH, /chat or /chat/N, or / for a list of them, or an array of these, not {name}"
        )
    };
    for (arguments, error) in cases(
        r#"
            {"command":"ls","store":"12"} => store must not be only digits: numbers already name outputs, not "12"
            {"command":"ls","store":"a b"} => store must be 1 to 64 of A-Z a-z 0-9 _ . -, not "a b"
            {"command":"ls","store":""} => store must be 1 to 64 of A-Z a-z 0-9 _ . -, not ""
            {"command":"cat a.png","view":true,"store":"a"} => store and view do not go together: view's stdout is a file
            "#,
    ) {
        assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
    }
    // A path never leaves its mount by its spelling.
    for name in [
        "../x", "s/../x", "s/./x", "s//x", "s/x//", "//", "/x", "a b/x", "s/x\n",
    ] {
        let arguments = json!({"command": "ls", "read": name}).to_string();
        assert_eq!(
            args(&arguments),
            Err(bad(&json!(name).to_string())),
            "{name}"
        );
    }
    assert_eq!(args(r#"{"command":"ls","read":3}"#), Err(bad("3")));
    let deep = format!("s/{}", "a".repeat(PATH_LIMIT - 1));
    assert!(mounted(&deep).is_none() && mounted(&deep[..PATH_LIMIT]).is_some());

    assert_eq!(mounted("s/a/b.md"), Some(("s", "a/b.md")));
    let long = "n".repeat(NAME_LIMIT + 1);
    let long = format!(r#"{{"command":"ls","store":"{long}"}}"#);
    assert!(args(&long).is_err() && call(&long).store().is_none());
    // A name is a name even when the rest is wrong; a number never is.
    assert_eq!(call(r#"{"store":"a"}"#).store(), Some("a".into()));
    assert_eq!(call(r#"{"command":"ls","store":"7"}"#).store(), None);
    assert!(args(r#"{"command":"cat a.png","view":true,"read":"a"}"#).is_ok());

    // An array reads one to `LOADS_LIMIT` values in order.
    let array = json!({"command":"cat","read":["a","3","skills/x/SKILL.md"]}).to_string();
    assert_eq!(
        args(&array),
        Ok((
            vec!["a".into(), "3".into(), "skills/x/SKILL.md".into()],
            None
        ))
    );
    assert_eq!(
        args(r#"{"command":"cat","read":["a","a"]}"#),
        Ok((vec!["a".into(), "a".into()], None))
    );
    let names: Vec<_> = (0..crate::value::LOADS_LIMIT)
        .map(|i| format!("n{i}"))
        .collect();
    let max = json!({"command": "cat", "read": names}).to_string();
    assert_eq!(args(&max), Ok((names.clone(), None)));
    let over: Vec<_> = (0..=crate::value::LOADS_LIMIT)
        .map(|i| format!("n{i}"))
        .collect();
    let over = json!({"command": "cat", "read": over}).to_string();
    assert_eq!(
        args(&over).unwrap_err(),
        format!(
            "read must name 1 to {} values, not {}",
            crate::value::LOADS_LIMIT,
            crate::value::LOADS_LIMIT + 1
        )
    );
    assert_eq!(
        args(r#"{"command":"cat","read":[]}"#).unwrap_err(),
        format!(
            "read must name 1 to {} values, not 0",
            crate::value::LOADS_LIMIT
        )
    );
    assert_eq!(
        args(r#"{"command":"cat","read":["a",3]}"#).unwrap_err(),
        "read must be a name or an array of names, not a number"
    );
    assert_eq!(
        args(r#"{"command":"cat","read":["a","../x"]}"#).unwrap_err(),
        bad(&json!("../x").to_string())
    );
}
#[test]
fn view_is_an_argument_only_where_it_was_offered() {
    let viewed = |arguments: &str| args(arguments, true).map(|a| a.view);
    assert_eq!(viewed(r#"{"command":"cat a.png","view":true}"#), Ok(true));
    assert_eq!(viewed(r#"{"command":"ls","view":false}"#), Ok(false));
    assert_eq!(viewed(r#"{"command":"ls","view":null}"#), Ok(false));
    for (arguments, view, error) in [
        (
            r#"{"command":"ls","view":"true"}"#,
            true,
            "view must be true or false",
        ),
        (
            r#"{"command":"ls","cwd":"."}"#,
            true,
            r#"unknown argument "cwd"; the arguments are ["command", "timeout", "read", "load", "store", "view"]"#,
        ),
        (
            r#"{"command":"cat a.png","view":true}"#,
            false,
            r#"unknown argument "view"; the arguments are ["command", "timeout", "read", "load", "store"]"#,
        ),
    ] {
        assert_eq!(args(arguments, view).unwrap_err(), error, "{arguments}");
    }
    let view = |kinds| {
        shell_schema(
            "shell",
            SHELL,
            60.into(),
            86_400.into(),
            kinds,
            "",
            crate::argv::InputMode::Arg,
        )["parameters"]["properties"]["view"]
            .to_string()
    };
    let jpeg = view(&[Kind::Jpeg, Kind::Webp]);
    assert!(jpeg.contains("stdout is one JPEG or WebP file for you to see, e.g. `cat chart.jpg`"));
    assert!(jpeg.contains("`magick photo.heic jpg:-`"));
    assert!(jpeg.contains("pixels") && !jpeg.contains("PDF"));
    let pdf = view(&[Kind::Pdf, Kind::Png]);
    assert!(pdf.contains("stdout is one PDF or PNG file for you to see, e.g. `cat chart.png`"));
    assert!(pdf.contains("pages") && pdf.contains("pixels"));
    let text = shell_schema(
        "shell",
        SHELL,
        60.into(),
        86_400.into(),
        &[],
        "",
        crate::argv::InputMode::Arg,
    )
    .to_string();
    assert!(
        !text.contains("\"view\"") && !text.contains("PNG"),
        "{text}"
    );
}
#[test]
fn an_agent_call_sends_or_stops_by_its_action() {
    let agent = |arguments: &str| match call("agent", arguments).tool(false) {
        Ok(Tool::Agent(args)) => Ok((args.action.clone(), agent_text(&args.action))),
        Ok(_) => panic!("not agent"),
        Err(why) => Err(why),
    };
    let send =
        agent(r#"{"action":"send","name":"rev-1","profile":"cheap","prompt":"look","attach":"3"}"#);
    let action = AgentAction::Send {
        name: "rev-1".into(),
        profile: Some("cheap".into()),
        prompt: "look".into(),
        attach: Some("3".into()),
    };
    assert_eq!(send.unwrap(), (action, "rev-1 (cheap): look".into()));
    assert_eq!(
        agent(r#"{"action":"stop","name":"a"}"#).unwrap().0,
        AgentAction::Stop { name: "a".into() }
    );
    // `wait` and `status` are gone from the model-facing tool: a child's
    // answer arrives by itself, and no result can be stored.
    for (arguments, why) in cases(
        r#"
            {} => action is missing: give one of send, stop
            {"action":"run","name":"a"} => action must be one of send, stop, not "run"
            {"action":7} => action must be one of send, stop, not a number
            {"action":"wait"} => action must be one of send, stop, not "wait"
            {"action":"status"} => action must be one of send, stop, not "status"
            {"action":"wait","names":["a"]} => unknown argument "names"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"status","store":"x"} => unknown argument "store"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"send","prompt":"x"} => name is missing: give the child's name
            {"action":"send","name":"a"} => prompt is missing: give the message to the child
            {"action":"send","name":"a/b","prompt":"x"} => name must be 1 to 64 of A-Z a-z 0-9 _ -, not "a/b"
            {"action":"send","name":"a","prompt":"x","timeout":5} => unknown argument "timeout"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"stop","name":"a","store":"x"} => unknown argument "store"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"stop","name":"a","profile":"x"} => stop takes name; it does not take profile
            {"action":"stop","name":"a","prompt":"x"} => stop takes name; it does not take prompt
            {"action":"stop","name":"a","attach":"3"} => stop takes name; it does not take attach
            {"action":"stop","name":"a","load":"3"} => stop takes name; it does not take attach
            {"action":"send","name":"a","prompt":""} => prompt must be 1 to 256 KiB, without NUL
            {"action":"send","name":"a","prompt":"x","store":"y"} => unknown argument "store"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"send","name":"a","prompt":"x","load":"y","attach":"y"} => load is the name attach had: give it as attach
            {"action":"send","name":"a","prompt":"x","wait":[]} => unknown argument "wait"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            {"action":"send","name":"a","prompt":"x","stop":true} => unknown argument "stop"; the arguments are ["action", "name", "profile", "prompt", "attach", "load"]
            "#,
    ) {
        assert_eq!(
            agent(arguments).map(|a| a.0),
            Err(why.into()),
            "{arguments}"
        );
    }

    // Its schema names only send and stop, and one action, no profile or
    // wait arguments: the conversation says which profiles there are.
    let schema = agent_schema("Start.", 4, Some("bash"));
    assert_eq!(schema["description"], "Start. At most 4 run at once.");
    let parameters = &schema["parameters"];
    assert_eq!(parameters["required"], json!(["action"]));
    assert_eq!(
        parameters["properties"]["action"]["enum"],
        json!(["send", "stop"])
    );
    assert!(parameters["properties"].get("wait").is_none());
    assert!(parameters["properties"].get("stop").is_none());
    assert!(parameters["properties"].get("names").is_none());
    assert!(parameters["properties"].get("timeout").is_none());
    assert!(parameters["properties"].get("store").is_none());

    // With no shell to read as, its `attach` says what it reads itself.
    let attach = |shell| agent_schema("", 1, shell)["parameters"]["properties"]["attach"].clone();
    assert_eq!(
        attach(Some("bash"))["description"],
        "For send: Appended to the prompt; as bash's `read`."
    );
    assert!(
        attach(None)["description"]
            .as_str()
            .unwrap()
            .starts_with("For send: Appended to the prompt: a stored output")
    );
}
#[test]
fn an_mcp_call_lists_describes_or_calls() {
    let tool = |name: &str, arguments: &str| call(name, arguments).tool(false);
    let mcp = |arguments: &str| match tool("mcp", arguments) {
        Ok(Tool::Mcp(args)) => Ok((
            mcp_line(&args.server, args.tool(), args.given(), args.from()),
            args.discovery(),
        )),
        Ok(Tool::Shell(_) | Tool::Agent(_)) => panic!("not mcp"),
        Err(why) => Err(why),
    };
    // A call is what a `tool` names, unless `schema` asks to describe it:
    // a call that forgot its arguments calls with `{}` and the server says so.
    for (arguments, text, discovery) in [
        (r#"{"server":"git"}"#, "git", true),
        (r#"{"server":"git","tool":"log.v2"}"#, "git log.v2", false),
        (
            r#"{"server":"git","tool":"log","arguments":{"n":1},"timeout":5,"store":"l"}"#,
            r#"git log {"n":1}"#,
            false,
        ),
        (
            r#"{"server":"git","tool":"log","from":"args"}"#,
            r#"git log < "args""#,
            false,
        ),
        (
            r#"{"server":"git","tool":"log","from":"skills/a/b.json"}"#,
            r#"git log < "skills/a/b.json""#,
            false,
        ),
        (
            r#"{"server":"git","tool":"log","schema":true}"#,
            "git log",
            true,
        ),
        (r#"{"server":"git","tool":null}"#, "git", true),
        // `load` is the name `from` had: a recorded call still runs.
        (
            r#"{"server":"git","tool":"log","load":"args"}"#,
            r#"git log < "args""#,
            false,
        ),
    ] {
        assert_eq!(
            mcp(arguments).unwrap(),
            (text.into(), discovery),
            "{arguments}"
        );
    }
    let asked = |arguments: &str| match tool("mcp", arguments) {
        Ok(Tool::Mcp(args)) => args.ask,
        _ => panic!("not mcp"),
    };
    let log = || "log".to_owned();
    assert_eq!(asked(r#"{"server":"git"}"#), McpAsk::List);
    // `schema` describes a tool, and with no tool there is the list to read.
    assert_eq!(asked(r#"{"server":"git","schema":true}"#), McpAsk::List);
    assert_eq!(
        asked(r#"{"server":"git","tool":"log","schema":true}"#),
        McpAsk::Describe { tool: log() }
    );
    for none in [
        r#"{"server":"git","tool":"log"}"#,
        r#"{"server":"git","tool":"log","arguments":{}}"#,
        r#"{"server":"git","tool":"log","schema":false}"#,
    ] {
        let call = McpAsk::Call {
            tool: log(),
            arguments: McpInput::Given(Map::new()),
        };
        assert_eq!(asked(none), call, "no arguments is {{}}: {none}");
    }
    assert_eq!(
        asked(r#"{"server":"git","tool":"log","from":"args"}"#),
        McpAsk::Call {
            tool: log(),
            arguments: McpInput::From("args".into()),
        }
    );
    for (arguments, why) in cases(
        r#"
            {} => server is missing: give the name of an MCP server
            {"server":"a b"} => server must be a server's name, not "a b"
            {"server":"git","tool":7} => tool must be a tool's name, not 7
            {"server":"git","tool":"t","arguments":[]} => arguments must be an object, {} for none, not an array
            {"server":"git","arguments":{}} => arguments and from name a tool's own: give tool too
            {"server":"git","from":"a"} => arguments and from name a tool's own: give tool too
            {"server":"git","tool":"t","arguments":{},"from":"a"} => from and arguments do not go together: from holds the arguments
            {"server":"git","tool":"t","schema":true,"arguments":{}} => schema describes a tool instead of calling it: give arguments or from without it
            {"server":"git","tool":"t","schema":"yes"} => schema must be true or false
            {"server":"git","command":"ls"} => unknown argument "command"; the arguments are ["server", "tool", "arguments", "from", "load", "schema", "timeout", "store"]
            {"server":"git","timeout":0} => timeout must be a whole number from 1 to 86400, not 0
            "#,
    ) {
        assert_eq!(
            mcp(arguments).map(|(text, _)| text),
            Err(why.into()),
            "{arguments}"
        );
    }
    // A tool of any other name is a shell: which names there are is the
    // frame's to say.
    assert!(matches!(
        tool("bash", r#"{"command":"ls"}"#),
        Ok(Tool::Shell(_))
    ));
    assert_eq!(
        tool("web", "{}").unwrap_err(),
        "give command to run, or read to return a value"
    );
    // Its schema names no server: the conversation says which there are.
    // See the_tool_texts_are_the_built_in_bytes for its description.
    let schema = mcp_schema(MCP, 60);
    assert_eq!(schema["name"], "mcp");
    let parameters = &schema["parameters"];
    assert_eq!(parameters["required"], json!(["server"]));
    assert_eq!(parameters["properties"]["arguments"]["type"], "object");
    // Once a conversation called it, it stays declared.
    let mut reply = Assistant::text(String::new());
    assert!(!used(&[reply.clone().into()], Builtin::Mcp));
    reply.tool_calls.push(call("mcp", "{}"));
    assert!(used(&[reply.into()], Builtin::Mcp));
}

#[test]
fn the_tool_texts_are_the_built_in_bytes() {
    // The tool's description is its file, then what the user sees.
    let literal = shell_schema(
        "shell",
        SHELL,
        60.into(),
        86_400.into(),
        &[],
        "",
        crate::argv::InputMode::Arg,
    );
    let seen = "The user sees each command and how it ended, not its output. \
            At most 16 calls per reply.";
    assert_eq!(
        literal["description"],
        format!("{} {seen}", SHELL.trim_end())
    );
    let listed = mcp_schema(MCP, 60);
    assert_eq!(listed["description"], MCP.trim_end());
    // A read is what this tool's own field is called, and one name says it.
    let properties = &literal["parameters"]["properties"];
    assert!(properties.get("read").is_some() && properties.get("load").is_none());
    assert!(
        properties["store"]["description"]
            .as_str()
            .unwrap()
            .contains("Not with `view`")
    );
    assert_eq!(
        listed["parameters"]["properties"]["arguments"]["description"],
        "The tool's own arguments; leave it out for none."
    );
    // Leaving `timeout` out means the server's default for mcp, and the
    // file's for a command.
    let timeout =
        |schema: &Value| schema["parameters"]["properties"]["timeout"]["description"].clone();
    assert_eq!(
        timeout(&listed),
        "Seconds before the call is stopped, restarting the server; default: the server's, else 60."
    );
    assert_eq!(
        timeout(&literal),
        "Seconds before the call is stopped; default 60."
    );
}

#[test]
fn a_schema_offers_each_argument_its_tool_takes_and_no_other() {
    let offered = |schema: Value| -> Vec<String> {
        let properties = schema["parameters"]["properties"].as_object().unwrap();
        properties.keys().cloned().collect()
    };
    let taken = |names: &[Name]| {
        let mut names: Vec<_> = names.iter().map(|name| name.now).collect();
        names.sort_unstable();
        names
    };
    let shell = |media: &[Kind]| {
        let input = crate::argv::InputMode::Arg;
        offered(shell_schema("shell", SHELL, 60.into(), 86_400.into(), media, "", input))
    };
    assert_eq!(shell(&[Kind::Png]), taken(ShellFields::LIST));
    // `view` is offered only to a model that takes files.
    let blind: Vec<_> = (ShellFields::LIST.iter().copied())
        .filter(|name| *name != ShellFields::NAMES.view)
        .collect();
    assert_eq!(shell(&[]), taken(&blind));
    assert_eq!(offered(mcp_schema(MCP, 60)), taken(McpFields::LIST));
    assert_eq!(offered(agent_schema("", 1, None)), taken(AgentFields::LIST));
}

#[test]
fn the_mcp_declaration_stays_small() {
    // Every request of a profile with servers carries it: 1.1 KiB once its
    // texts held only what the model needs (`from` and `schema` bought the
    // call that describes by accident). Growth needs a reason.
    const BOUND: usize = 1150;
    let now = mcp_schema(MCP, 60).to_string().len();
    assert!(now <= BOUND, "{now} bytes, past {BOUND}");
}

#[test]
fn incremental_transcript_requires_ordered_results_and_globally_unique_ids() {
    let call = |id: &str| Call::shell(id.into(), r#"{"command":"pwd"}"#.into());
    let assistant = Message::Assistant(Assistant {
        tool_calls: vec![call("one"), call("two")],
        ..Assistant::text(String::new())
    });
    let result = ToolResult::skipped(Skip::NotRun, None);
    let tool = |id: &str| Message::tool(id.into(), result.clone(), "not run".into());
    let mut transcript = Transcript::new([&assistant]).unwrap();
    assert_eq!(transcript.pending().len(), 2);
    assert!(transcript.push(&tool("two")).is_err());
    let messages = [assistant.clone(), tool("one"), tool("two")];
    let mut transcript = Transcript::new(&messages).unwrap();
    let duplicate = transcript.push(&assistant).unwrap_err();
    assert_eq!(duplicate.name(), "DuplicateToolCall");
    let user = Message::user("next".into());
    let mut transcript = Transcript::new([&assistant]).unwrap();
    assert_eq!(
        transcript.push(&user).unwrap_err().name(),
        "InvalidTranscript"
    );
}

#[test]
fn a_conversation_is_told_what_it_works_with_and_no_description_says_it() {
    use crate::argv::InputMode::{Arg, Stdin};
    let shell = |name: &str, through: &str, input| {
        let through = through.to_owned();

        Fact::Shell(name.into(), Runs { through, input })
    };
    let servers = |names: &str| Fact::Servers(names.into());
    let profiles = |names: &str| Fact::Profiles(names.into());

    // Where a conversation begins: a line for each tool.
    assert_eq!(
        told(None, &shell("bash", "env -C '/srv/a b'", Arg)),
        "[`bash`: commands run as the last argument of `env -C '/srv/a b'`]"
    );
    assert_eq!(
        told(None, &servers("git, files")),
        "[`mcp` servers: git, files]"
    );
    assert_eq!(told(None, &profiles("none")), "[`agent` profiles: none]");

    // Where it changed: what was so until now, for what was made there.
    assert_eq!(
        told(
            Some(&shell("bash", "env -C '/srv/a b'", Arg)),
            &shell("bash", "sh -c", Arg)
        ),
        "[the tool `bash` changed: commands ran as the last argument of \
         `env -C '/srv/a b'` until now, and run as the last argument of `sh -c` from now on]"
    );
    assert_eq!(
        told(Some(&servers("git, files")), &servers("git")),
        "[`mcp` servers from now on: git]"
    );
    assert_eq!(
        told(Some(&profiles("cheap")), &profiles("cheap, strong")),
        "[`agent` profiles from now on: cheap, strong]"
    );

    // A shell's description ends with what the user sees, whatever it
    // runs through.
    let plain = shell_schema(
        "bash",
        "Run.",
        60.into(),
        86_400.into(),
        &[],
        "",
        crate::argv::InputMode::Arg,
    );
    assert!(
        plain["description"]
            .as_str()
            .unwrap()
            .starts_with("Run. The user sees")
    );
    // Mounts stand in a paragraph of their own, before the facts.
    let mounted = shell_schema(
        "shell",
        "Run.",
        60.into(),
        86_400.into(),
        &[],
        "Mounted: a.\n- a/x/SKILL.md: X.\n",
        crate::argv::InputMode::Arg,
    );
    let text = mounted["description"].as_str().unwrap();
    assert!(text.starts_with("Run.\n\nMounted: a.\n- a/x/SKILL.md: X.\n\nThe user sees"));

    // Stdin shells say "on stdin of" and their `load` only promises bare reads.
    assert_eq!(
        told(None, &shell("db", "psql (cwd: /srv)", Stdin)),
        "[`db`: commands run on stdin of `psql (cwd: /srv)`]"
    );
    assert_eq!(
        told(
            Some(&shell("db", "psql", Stdin)),
            &shell("db", "psql (cwd: /srv) (env: PGDATABASE)", Stdin)
        ),
        "[the tool `db` changed: commands ran on stdin of `psql` until now, \
         and run on stdin of `psql (cwd: /srv) (env: PGDATABASE)` from now on]"
    );
    assert_eq!(
        told(Some(&shell("sh", "sh -c", Arg)), &shell("sh", "sh", Stdin)),
        "[the tool `sh` changed: commands ran as the last argument of `sh -c` until now, \
         and run on stdin of `sh` from now on]"
    );

    // What is told of a shell is where its command goes, whatever its
    // launcher, directory and variables spell; a variable's value is never
    // told.
    let spelled = |input| {
        let launcher = vec!["sh".to_owned(), "(stdin)".to_owned()];

        Shell {
            name: "sh".into(),
            launcher: crate::argv::Argv::try_from(launcher).unwrap(),
            cwd: Some("/tmp/a (stdin) (env: b)".into()),
            input,
            env: [("FOO".to_owned(), "secret".to_owned())].into(),
        }
    };
    let through = "sh '(stdin)' (cwd: /tmp/a (stdin) (env: b)) (env: FOO)";
    assert_eq!(Fact::shell(&spelled(Arg)), shell("sh", through, Arg));
    assert_eq!(Fact::shell(&spelled(Stdin)), shell("sh", through, Stdin));
    assert_eq!(
        told(None, &Fact::shell(&spelled(Arg))),
        format!("[`sh`: commands run as the last argument of `{through}`]")
    );
    // A fact is of the tool a conversation is told it under.
    assert_eq!(servers("a").tool(), "mcp");
    assert_eq!(profiles("a").tool(), "agent");
    assert_eq!(shell("db", "psql", Stdin).tool(), "db");
    let stdin = shell_schema(
        "db",
        "Run.",
        60.into(),
        86_400.into(),
        &[],
        "",
        crate::argv::InputMode::Stdin,
    );
    let read = stdin["parameters"]["properties"]["read"]["description"]
        .as_str()
        .unwrap();
    assert!(read.contains("Without command only"), "{read}");
    assert!(!read.contains("With command: stdin"), "{read}");
}

#[test]
fn tool_messages_accept_up_to_files_limit_and_reject_more() {
    use crate::media::{FILES_LIMIT, Kind, Media};

    let make = |index: usize| Media::new(Kind::Png, 64, Some((1, 1)), crate::value::Id::try_from(format!("{index:064x}")).unwrap()).unwrap();

    let mut transcript = Transcript::default();
    let user = Message::user("go".into());
    transcript.check(&user).unwrap();
    transcript.commit(&user);

    let assistant = Message::Assistant(Assistant {
        tool_calls: vec![Call {
            id: "c1".into(),
            kind: CallKind::Function,
            function: Function {
                name: "mcp".into(),
                arguments: "{}".into(),
            },
        }],
        ..Assistant::text(String::new())
    });
    transcript.check(&assistant).unwrap();
    transcript.commit(&assistant);

    let holding = |files: Vec<Media>| {
        Message::Tool(ToolMessage {
            tool_call_id: "c1".into(),
            result: ToolResult::exited(0),
            content: "ok".into(),
            files,
        })
    };
    let at_limit = holding((0..FILES_LIMIT).map(make).collect());
    assert!(transcript.check(&at_limit).is_ok());

    let over_limit = holding((0..=FILES_LIMIT).map(make).collect());
    assert_eq!(
        transcript.check(&over_limit).unwrap_err().name(),
        "InvalidTranscript"
    );
}

/// The written fields the message tests build lines from.
const FILE: &str = r#"{"type":"image/png","bytes":64,"width":1,"height":1,"sha256":"00000000000000000000000000000000000000000000000000000000000000aa"}"#;
const CALL: &str = r#"{"id":"c","type":"function","function":{"name":"shell","arguments":"{}"}}"#;
const SEAL: &str = r#"{"output":[],"endpoint":"e","wire":"openai_responses","model":"m"}"#;
const RESULT: &str = r#"{"status":"exited","exit_code":0}"#;
/// `line` with each `$NAME` replaced by that field's written form.
fn written(line: &str) -> String {
    line.replace("$FILE", FILE)
        .replace("$CALL", CALL)
        .replace("$SEAL", SEAL)
        .replace("$RESULT", RESULT)
}

#[test]
fn a_message_reads_back_as_the_line_that_wrote_it() {
    type Is = fn(&Message) -> bool;
    let lines: [(&str, Is); 9] = [
        (r#"{"role":"system","content":"s"}"#, |m| {
            matches!(m, Message::System(_))
        }),
        (r#"{"role":"user","content":"u"}"#, |m| {
            matches!(m, Message::User(_))
        }),
        (
            r#"{"role":"user","content":"u f","files":[$FILE],"own":1}"#,
            |m| matches!(m, Message::User(user) if user.files.len() == 1 && user.own == Some(1)),
        ),
        (r#"{"role":"user","content":"n","prompt":"note"}"#, |m| {
            matches!(m, Message::Note(_))
        }),
        (r#"{"role":"assistant","content":"a"}"#, |m| {
            matches!(m, Message::Assistant(_))
        }),
        (
            r#"{"role":"assistant","tool_calls":[$CALL],"reasoning":"r","provider_state":$SEAL}"#,
            |m| matches!(m, Message::Assistant(reply) if reply.content.is_none()),
        ),
        (r#"{"role":"assistant"}"#, |m| {
            matches!(m, Message::Assistant(_))
        }),
        (
            r#"{"role":"assistant","content":"c","prompt":"checkpoint"}"#,
            |m| matches!(m, Message::Checkpoint(_)),
        ),
        (
            r#"{"role":"tool","content":"t","tool_call_id":"c","result":$RESULT,"files":[$FILE]}"#,
            |m| matches!(m, Message::Tool(tool) if tool.files.len() == 1),
        ),
    ];
    for (line, is) in lines {
        let line = written(line);
        let message: Message =
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line}: {error}"));
        assert!(is(&message), "{line}");
        assert_eq!(serde_json::to_string(&message).unwrap(), line);
    }
}

#[test]
fn a_line_holding_what_is_another_kinds_is_no_message() {
    for line in [
        // No text, where only a reply may be without.
        r#"{"role":"system"}"#,
        r#"{"role":"user"}"#,
        r#"{"role":"user","prompt":"note"}"#,
        r#"{"role":"assistant","prompt":"checkpoint"}"#,
        r#"{"role":"tool","tool_call_id":"c","result":$RESULT}"#,
        // A framing its role has none of.
        r#"{"role":"system","content":"s","prompt":"note"}"#,
        r#"{"role":"system","content":"s","prompt":"checkpoint"}"#,
        r#"{"role":"user","content":"u","prompt":"checkpoint"}"#,
        r#"{"role":"assistant","content":"a","prompt":"note"}"#,
        r#"{"role":"tool","content":"t","tool_call_id":"c","result":$RESULT,"prompt":"note"}"#,
        // What only a reply has.
        r#"{"role":"system","content":"s","reasoning":"r"}"#,
        r#"{"role":"user","content":"u","tool_calls":[$CALL]}"#,
        r#"{"role":"user","content":"u","reasoning":"r"}"#,
        r#"{"role":"user","content":"u","provider_state":$SEAL}"#,
        r#"{"role":"user","content":"n","reasoning":"r","prompt":"note"}"#,
        r#"{"role":"assistant","content":"c","tool_calls":[$CALL],"prompt":"checkpoint"}"#,
        r#"{"role":"assistant","content":"c","reasoning":"r","prompt":"checkpoint"}"#,
        r#"{"role":"assistant","content":"c","provider_state":$SEAL,"prompt":"checkpoint"}"#,
        r#"{"role":"tool","content":"t","tool_calls":[$CALL],"tool_call_id":"c","result":$RESULT}"#,
        r#"{"role":"tool","content":"t","tool_call_id":"c","reasoning":"r","result":$RESULT}"#,
        r#"{"role":"tool","content":"t","tool_call_id":"c","provider_state":$SEAL,"result":$RESULT}"#,
        // What only a result has, and a result short of either.
        r#"{"role":"system","content":"s","tool_call_id":"c"}"#,
        r#"{"role":"user","content":"u","tool_call_id":"c"}"#,
        r#"{"role":"user","content":"u","result":$RESULT}"#,
        r#"{"role":"user","content":"n","result":$RESULT,"prompt":"note"}"#,
        r#"{"role":"assistant","content":"a","tool_call_id":"c"}"#,
        r#"{"role":"assistant","content":"a","result":$RESULT}"#,
        r#"{"role":"assistant","content":"c","tool_call_id":"c","prompt":"checkpoint"}"#,
        r#"{"role":"tool","content":"t","tool_call_id":"c"}"#,
        r#"{"role":"tool","content":"t","result":$RESULT}"#,
        // Files, and whose part of the text is whose.
        r#"{"role":"system","content":"s","files":[$FILE]}"#,
        r#"{"role":"system","content":"s","own":1}"#,
        r#"{"role":"user","content":"n","prompt":"note","files":[$FILE]}"#,
        r#"{"role":"user","content":"n","prompt":"note","own":1}"#,
        r#"{"role":"assistant","content":"a","files":[$FILE]}"#,
        r#"{"role":"assistant","content":"a","own":1}"#,
        r#"{"role":"assistant","content":"c","prompt":"checkpoint","files":[$FILE]}"#,
        r#"{"role":"assistant","content":"c","prompt":"checkpoint","own":1}"#,
        r#"{"role":"tool","content":"t","tool_call_id":"c","result":$RESULT,"own":1}"#,
        // A field no kind has.
        r#"{"role":"user","content":"u","name":"n"}"#,
    ] {
        let line = written(line);
        let refused = json::parse::<Message>(line.as_bytes()).map(|_| ());
        assert_eq!(
            refused.map_err(|error| error.name()),
            Err("InvalidJson"),
            "{line}"
        );
    }
}

#[test]
fn a_result_reads_back_as_the_line_that_wrote_it() {
    type Is = fn(&End) -> bool;
    let lines: [(&str, Is); 18] = [
        (r#"{"status":"exited","exit_code":0}"#, |end| {
            matches!(end, End::Exited { code: 0, refused: None })
        }),
        (r#"{"status":"exited","exit_code":3,"error":"no file"}"#, |end| {
            matches!(end, End::Exited { code: 3, refused: Some(_) })
        }),
        (r#"{"status":"signaled","signal":9}"#, |end| {
            matches!(end, End::Signaled { signal: 9 })
        }),
        (r#"{"status":"timeout"}"#, |end| {
            matches!(end, End::Timeout { exit: None })
        }),
        (r#"{"status":"timeout","exit_code":1}"#, |end| {
            matches!(end, End::Timeout { exit: Some(Exit::Code(1)) })
        }),
        (r#"{"status":"timeout","signal":9}"#, |end| {
            matches!(end, End::Timeout { exit: Some(Exit::Signal(9)) })
        }),
        (r#"{"status":"cancelled"}"#, |end| {
            matches!(end, End::Cancelled { exit: None })
        }),
        (r#"{"status":"cancelled","signal":15}"#, |end| {
            matches!(end, End::Cancelled { exit: Some(Exit::Signal(15)) })
        }),
        (r#"{"status":"limit","error":"OutputLimit"}"#, |end| {
            matches!(end, End::Limit { limit: Limit::Output, exit: None })
        }),
        (r#"{"status":"limit","signal":9,"error":"FileLimit"}"#, |end| {
            matches!(end, End::Limit { limit: Limit::File, exit: Some(Exit::Signal(9)) })
        }),
        (r#"{"status":"failed","error":"SpawnFailed"}"#, |end| {
            matches!(end, End::Failed { error, exit: None } if error == SPAWN_FAILED)
        }),
        (r#"{"status":"failed","exit_code":0,"error":"CaptureFailed"}"#, |end| {
            matches!(end, End::Failed { exit: Some(Exit::Code(0)), .. })
        }),
        (r#"{"status":"interrupted"}"#, |end| {
            matches!(end, End::Interrupted)
        }),
        (r#"{"status":"skipped","reason":"denied","error":"not here"}"#, |end| {
            matches!(end, End::Skipped { reason: Skip::Denied, why: Some(_) })
        }),
        (r#"{"status":"skipped","reason":"declined"}"#, |end| {
            matches!(end, End::Skipped { reason: Skip::Declined, why: None })
        }),
        (r#"{"status":"skipped","reason":"not_run"}"#, |end| {
            matches!(end, End::Skipped { reason: Skip::NotRun, why: None })
        }),
        (r#"{"status":"skipped","reason":"invalid","error":"no command"}"#, |end| {
            matches!(end, End::Skipped { reason: Skip::Invalid, why: Some(_) })
        }),
        (r#"{"status":"edited","output_bytes":2,"elapsed_ms":5}"#, |end| {
            matches!(end, End::Edited)
        }),
    ];
    for (line, is) in lines {
        let result: ToolResult =
            serde_json::from_str(line).unwrap_or_else(|error| panic!("{line}: {error}"));
        assert!(is(&result.end), "{line}");
        assert_eq!(serde_json::to_string(&result).unwrap(), line);
    }
}

#[test]
fn a_line_holding_what_is_another_ends_is_no_result() {
    for line in [
        // An end without what it has.
        r#"{"status":"exited"}"#,
        r#"{"status":"exited","signal":9}"#,
        r#"{"status":"signaled"}"#,
        r#"{"status":"signaled","exit_code":1}"#,
        r#"{"status":"limit"}"#,
        r#"{"status":"limit","error":"SpawnFailed"}"#,
        r#"{"status":"failed"}"#,
        r#"{"status":"skipped"}"#,
        // A program ends by a code or by a signal.
        r#"{"status":"exited","exit_code":0,"signal":9}"#,
        r#"{"status":"signaled","exit_code":0,"signal":9}"#,
        r#"{"status":"timeout","exit_code":0,"signal":9}"#,
        r#"{"status":"cancelled","exit_code":0,"signal":9}"#,
        r#"{"status":"limit","exit_code":0,"signal":9,"error":"OutputLimit"}"#,
        r#"{"status":"failed","exit_code":0,"signal":9,"error":"CaptureFailed"}"#,
        // A program that was never waited for ended in no way.
        r#"{"status":"interrupted","exit_code":0}"#,
        r#"{"status":"interrupted","signal":9}"#,
        r#"{"status":"skipped","reason":"denied","exit_code":0}"#,
        r#"{"status":"skipped","reason":"denied","signal":9}"#,
        r#"{"status":"edited","exit_code":0}"#,
        r#"{"status":"edited","signal":9}"#,
        // A cause where the end has none.
        r#"{"status":"signaled","signal":9,"error":"e"}"#,
        r#"{"status":"timeout","error":"e"}"#,
        r#"{"status":"cancelled","error":"e"}"#,
        r#"{"status":"interrupted","error":"e"}"#,
        r#"{"status":"edited","error":"e"}"#,
        // A reason for what ran.
        r#"{"status":"exited","reason":"denied","exit_code":0}"#,
        r#"{"status":"signaled","reason":"denied","signal":9}"#,
        r#"{"status":"timeout","reason":"denied"}"#,
        r#"{"status":"cancelled","reason":"denied"}"#,
        r#"{"status":"limit","reason":"denied","error":"OutputLimit"}"#,
        r#"{"status":"failed","reason":"denied","error":"e"}"#,
        r#"{"status":"interrupted","reason":"denied"}"#,
        r#"{"status":"edited","reason":"denied"}"#,
        // A field no end has.
        r#"{"status":"edited","code":0}"#,
    ] {
        let refused = json::parse::<ToolResult>(line.as_bytes()).map(|_| ());
        assert_eq!(
            refused.map_err(|error| error.name()),
            Err("InvalidJson"),
            "{line}"
        );
    }
}
