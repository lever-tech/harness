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
    assert_eq!(args(r#"{"command":"ls","timeout":30.0}"#), ls(Some(30)));
    let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
    assert!(args(&long).is_ok());
    for (arguments, error) in cases(
        r#"
            {} => give command or load
            {"cwd":"."} => unknown argument "cwd"; the arguments are ["command", "timeout", "load", "store"]
            {"command":["ls","-la"]} => command must be one string of shell code, such as "ls -la", not an array
            {"command":""} => command must be 1 to 61440 bytes, without NUL
            {"command":"ls","timeout":"60s"} => timeout must be a whole number from 1 to 1800, not "60s"
            {"command":"ls","timeout":0} => timeout must be a whole number from 1 to 1800, not 0
            {"command":"ls","timeout":1801} => timeout must be a whole number from 1 to 1800, not 1801
            {"command":"ls","dir":"."} => unknown argument "dir"; the arguments are ["command", "timeout", "load", "store"]
            "#,
    ) {
        assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
    }
    let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
    assert!(args(&long).is_err());
    // A caption a recorded schema asks for is taken, and never offered.
    let caption = args(r#"{"command":"ls","description":"list"}"#).unwrap();
    assert_eq!(caption.0.as_deref(), Some("ls"));
    let schema = shell_schema("shell", SHELL, 60, &[], "", crate::argv::InputMode::Arg);
    let parameters = &schema["parameters"];
    assert_eq!(parameters["required"], json!([]));
    assert!(parameters["properties"].get("description").is_none());
    let text = schema["description"].as_str().unwrap();
    assert!(!text.contains("description"), "{text}");
}
#[test]
fn a_direct_read_needs_load_and_refuses_a_process_timeout() {
    let direct = args(r#"{"load":"skills/read.md"}"#, false).unwrap();
    assert!(direct.command.is_none());
    assert_eq!(direct.load.as_deref(), Some("skills/read.md"));
    assert!(args(r#"{"command":null,"load":"0","timeout":null}"#, false).is_ok());
    assert_eq!(args(r#"{}"#, false).unwrap_err(), "give command or load");
    assert_eq!(
        args(r#"{"load":"0","timeout":1}"#, false).unwrap_err(),
        "timeout needs command"
    );
    assert_eq!(
        args(r#"{"load":"0","command":""}"#, false).unwrap_err(),
        "command must be 1 to 61440 bytes, without NUL"
    );
    assert!(
        args(r#"{"load":"photo.png","view":true}"#, true)
            .unwrap()
            .view
    );
}

#[test]
fn store_is_a_name_and_load_a_name_number_or_mounted_path() {
    let call = |arguments: &str| call("shell", arguments);
    let args = |arguments: &str| args(arguments, true).map(|a| (a.load, a.store));
    let long = "n".repeat(NAME_LIMIT);
    let named = format!(r#"{{"command":"wc","load":"3","store":"{long}"}}"#);
    assert_eq!(args(&named), Ok((Some("3".into()), Some(long.clone()))));
    assert_eq!(call(&named).store(), Some(long));
    let unnamed = args(r#"{"command":"wc","load":"a-1.b_C","store":null}"#);
    assert_eq!(unnamed, Ok((Some("a-1.b_C".into()), None)));
    let skill = args(r#"{"command":"cat","load":"skills/x/SKILL.md"}"#);
    assert_eq!(skill, Ok((Some("skills/x/SKILL.md".into()), None)));

    // A list is asked for by a name too: a directory's, or everything's.
    for list in ["/", "s/", "s/x/"] {
        let arguments = json!({"load": list}).to_string();
        assert_eq!(args(&arguments), Ok((Some(list.into()), None)), "{list}");
    }

    let bad = |name: &str| {
        format!(
            "load must be a stored output's name or number, an attachment's name, \
                 MOUNT/PATH, or / for a list of them, not {name}"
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
        let arguments = json!({"command": "ls", "load": name}).to_string();
        assert_eq!(
            args(&arguments),
            Err(bad(&json!(name).to_string())),
            "{name}"
        );
    }
    assert_eq!(args(r#"{"command":"ls","load":3}"#), Err(bad("3")));
    let deep = format!("s/{}", "a".repeat(PATH_LIMIT - 1));
    assert!(mounted(&deep).is_none() && mounted(&deep[..PATH_LIMIT]).is_some());

    assert_eq!(mounted("s/a/b.md"), Some(("s", "a/b.md")));
    let long = "n".repeat(NAME_LIMIT + 1);
    let long = format!(r#"{{"command":"ls","store":"{long}"}}"#);
    assert!(args(&long).is_err() && call(&long).store().is_none());
    // A name is a name even when the rest is wrong; a number never is.
    assert_eq!(call(r#"{"store":"a"}"#).store(), Some("a".into()));
    assert_eq!(call(r#"{"command":"ls","store":"7"}"#).store(), None);
    assert!(args(r#"{"command":"cat a.png","view":true,"load":"a"}"#).is_ok());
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
            r#"unknown argument "cwd"; the arguments are ["command", "timeout", "load", "store", "view"]"#,
        ),
        (
            r#"{"command":"cat a.png","view":true}"#,
            false,
            r#"unknown argument "view"; the arguments are ["command", "timeout", "load", "store"]"#,
        ),
    ] {
        assert_eq!(args(arguments, view).unwrap_err(), error, "{arguments}");
    }
    let view =
        |kinds| shell_schema("shell", SHELL, 60, kinds, "", crate::argv::InputMode::Arg)["parameters"]["properties"]["view"].to_string();
    let jpeg = view(&[Kind::Jpeg, Kind::Webp]);
    assert!(jpeg.contains("stdout is one JPEG or WebP file for you to see, e.g. `cat chart.jpg`"));
    assert!(jpeg.contains("`magick photo.heic jpg:-`"));
    assert!(jpeg.contains("pixels") && !jpeg.contains("PDF"));
    let pdf = view(&[Kind::Pdf, Kind::Png]);
    assert!(pdf.contains("stdout is one PDF or PNG file for you to see, e.g. `cat chart.png`"));
    assert!(pdf.contains("pages") && pdf.contains("pixels"));
    let text = shell_schema("shell", SHELL, 60, &[], "", crate::argv::InputMode::Arg).to_string();
    assert!(!text.contains("view") && !text.contains("PNG"), "{text}");
}
#[test]
fn an_agent_call_sends_waits_or_stops() {
    let agent = |arguments: &str| match call("agent", arguments).tool(false) {
        Ok(Tool::Agent(args)) => Ok((args.action.clone(), agent_text(&args.action))),
        Ok(_) => panic!("not agent"),
        Err(why) => Err(why),
    };
    for arguments in [
        r#"{"name":"a","prompt":"work","store":"answer"}"#,
        r#"{"name":"a","stop":true,"store":"answer"}"#,
        r#"{"wait":[],"store":"answer"}"#,
        r#"{"wait":["a","b"],"store":"answer"}"#,
    ] {
        assert_eq!(
            agent(arguments).unwrap_err(),
            r#"store needs a wait on one child: {"wait": ["NAME"], "store": "…"}"#
        );
    }
    assert!(agent(r#"{"wait":["a"],"store":"answer"}"#).is_ok());
    let send = agent(r#"{"name":"rev-1","profile":"cheap","prompt":"look","load":"3"}"#);
    let action = AgentAction::Send {
        name: "rev-1".into(),
        profile: Some("cheap".into()),
        prompt: "look".into(),
        load: Some("3".into()),
    };
    assert_eq!(send.unwrap(), (action, "rev-1 (cheap): look".into()));
    let wait = agent(r#"{"wait":["a","b"],"timeout":0}"#).unwrap();
    let names = vec!["a".into(), "b".into()];
    let action = AgentAction::Wait {
        names,
        timeout: Some(0),
    };
    assert_eq!(wait, (action, "wait for a, b".into()));
    assert_eq!(agent(r#"{"wait":[]}"#).unwrap().1, "wait for all");
    // `name` beside `wait` is one more child to wait for.
    assert_eq!(agent(r#"{"name":"a","wait":["a"]}"#).unwrap().1, "wait for a");
    assert_eq!(agent(r#"{"name":"b","wait":["a"]}"#).unwrap().1, "wait for a, b");
    assert_eq!(agent(r#"{"name":"a","wait":[]}"#).unwrap().1, "wait for all");
    let stop = agent(r#"{"name":"a","stop":true}"#).unwrap().0;
    assert_eq!(stop, AgentAction::Stop { name: "a".into() });
    for (arguments, why) in cases(
        r#"
            {} => name is missing: give the child's name
            {"name":"a"} => prompt is missing: give the message to the child, or wait or stop
            {"name":"a/b","prompt":"x"} => name must be 1 to 64 of A-Z a-z 0-9 _ -, not "a/b"
            {"wait":["a"],"prompt":"x"} => wait and prompt do not go together
            {"wait":"a"} => wait must be an array of children's names, [] for all, not a string
            {"wait":[],"timeout":1801} => timeout must be a whole number from 0 to 1800, not 1801
            {"name":"a","stop":false} => stop must be true
            {"name":"a","prompt":"x","timeout":5} => prompt and timeout do not go together
            {"name":"a","prompt":""} => prompt must be 1 to 256 KiB, without NUL
            "#,
    ) {
        assert_eq!(
            agent(arguments).map(|a| a.0),
            Err(why.into()),
            "{arguments}"
        );
    }
    // Its schema names no profile: the conversation says which there are.
    let schema = agent_schema("Start.", 4, Some("bash"));
    assert_eq!(schema["description"], "Start. At most 4 run at once.");

    // With no shell to read as, its `load` says what it reads itself.
    let load = |shell| agent_schema("", 1, shell)["parameters"]["properties"]["load"].clone();
    assert_eq!(
        load(Some("bash"))["description"],
        "Appended to the prompt; as bash's `load`."
    );
    assert_eq!(
        load(None)["description"],
        "Appended to the prompt: a stored output or a mount's file, as `notes/plan.md` for plan.md in the mount notes."
    );
    assert_eq!(schema["parameters"]["properties"]["timeout"]["minimum"], 0);
    assert_eq!(schema["parameters"]["required"], json!([]));
}
#[test]
fn an_mcp_call_lists_describes_or_calls() {
    let tool = |name: &str, arguments: &str| call(name, arguments).tool(false);
    let mcp = |arguments: &str| match tool("mcp", arguments) {
        Ok(Tool::Mcp(args)) => Ok(mcp_line(
            &args.server,
            args.tool.as_deref(),
            args.arguments.as_ref(),
            args.load.as_deref(),
        )),
        Ok(Tool::Shell(_) | Tool::Agent(_)) => panic!("not mcp"),
        Err(why) => Err(why),
    };
    for (arguments, text) in cases(
        r#"
            {"server":"git"} => git
            {"server":"git","tool":"log.v2"} => git log.v2
            {"server":"git","tool":"log","arguments":{"n":1},"timeout":5,"store":"l"} => git log {"n":1}
            {"server":"git","tool":"log","load":"args"} => git log < "args"
            {"server":"git","tool":"log","load":"skills/a/b.json"} => git log < "skills/a/b.json"
            {"server":"git","tool":null} => git
            "#,
    ) {
        assert_eq!(mcp(arguments).unwrap(), text, "{arguments}");
    }
    for (arguments, why) in cases(
        r#"
            {} => server is missing: give the name of an MCP server
            {"server":"a b"} => server must be a server's name, not "a b"
            {"server":"git","tool":7} => tool must be a tool's name, not 7
            {"server":"git","tool":"t","arguments":[]} => arguments must be an object, {} for none, not an array
            {"server":"git","arguments":{}} => arguments need a tool to call: give tool too
            {"server":"git","load":"a"} => load holds a tool's arguments here: give tool too. To read a stored output, give load alone to a tool that takes command
            {"server":"git","tool":"t","arguments":{},"load":"a"} => load and arguments do not go together: load holds the arguments
            {"server":"git","command":"ls"} => unknown argument "command"; the arguments are ["server", "tool", "arguments", "load", "timeout", "store"]
            {"server":"git","timeout":0} => timeout must be a whole number from 1 to 1800, not 0
            "#,
    ) {
        assert_eq!(mcp(arguments), Err(why.into()), "{arguments}");
    }
    // A tool of any other name is a shell: which names there are is the
    // frame's to say.
    assert!(matches!(tool("bash", r#"{"command":"ls"}"#), Ok(Tool::Shell(_))));
    assert_eq!(tool("web", "{}").unwrap_err(), "give command or load");
    // Its schema names no server: the conversation says which there are.
    // See the_tool_texts_are_the_built_in_bytes for its description.
    let schema = mcp_schema(MCP, 60);
    assert_eq!(schema["name"], "mcp");
    let parameters = &schema["parameters"];
    assert_eq!(parameters["required"], json!(["server"]));
    assert_eq!(parameters["properties"]["arguments"]["type"], "object");
    // Once a conversation called it, it stays declared.
    let mut reply = Message::text(Role::Assistant, String::new());
    assert!(!used(std::slice::from_ref(&reply), "mcp"));
    reply.tool_calls.push(call("mcp", "{}"));
    assert!(used(&[reply], "mcp"));
}

#[test]
fn the_tool_texts_are_the_built_in_bytes() {
    const RULES: &str = "Read `load` directly without a command, or run a command: get its exit status, then stdout, then \
            what it wrote to stderr under `[stderr]`. Each call is a new process that starts in the shell's \
            directory; variables and background jobs end with it. Run a long command, such as a build or \
            a test suite, in the foreground with a long enough `timeout`: a sleep to poll a background \
            job waits its full length. Calls in a reply run in order; make each step its own \
            call, chaining with && only a step that needs the one before. No \
            terminal, and stdin is empty unless `load` is set: avoid prompts and \
            pagers. Long output is cut in the middle and stored under the ID in the cut marker; \
            bare `load` cuts large outputs again, so slice them via stdin with `load` + `command` \
            (e.g. `sed -n 'A,Bp'`, `grep -n`, `wc -l`).";
    let literal = shell_schema("shell", SHELL, 60, &[], "", crate::argv::InputMode::Arg);
    let seen = " The user sees each command and how it ended, not its output. \
            At most 16 calls per reply.";
    assert_eq!(literal["description"], format!("{RULES}{seen}"));
    const TOOLS: &str = "Use an MCP server's tools: `server` alone lists them; \
            with `tool`, describes one; with `arguments` or `load`, calls it. Calls \
            in a reply run in order.";
    let listed = mcp_schema(MCP, 60);
    assert_eq!(listed["description"], TOOLS);
    assert_eq!(
        listed["parameters"]["properties"]["arguments"]["description"],
        "Tool arguments; {} for none."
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
fn the_mcp_declaration_stays_small() {
    // Every request of a profile with servers carries it: 866 bytes once
    // its texts held only what the model needs. Growth needs a reason.
    const BOUND: usize = 900;
    let now = mcp_schema(MCP, 60).to_string().len();
    assert!(now <= BOUND, "{now} bytes, past {BOUND}");
}

#[test]
fn incremental_transcript_requires_ordered_results_and_globally_unique_ids() {
    let call = |id: &str| Call::shell(id.into(), r#"{"command":"pwd"}"#.into());
    let mut assistant = Message::text(Role::Assistant, String::new());
    assistant.tool_calls = vec![call("one"), call("two")];
    let result = ToolResult::skipped(Skip::NotRun);
    let tool = |id: &str| Message::tool(id.into(), result.clone(), "not run".into());
    let mut transcript = Transcript::new([&assistant]).unwrap();
    assert_eq!(transcript.pending().len(), 2);
    assert!(transcript.push(&tool("two")).is_err());
    let messages = [assistant.clone(), tool("one"), tool("two")];
    let mut transcript = Transcript::new(&messages).unwrap();
    let duplicate = transcript.push(&assistant).unwrap_err();
    assert_eq!(duplicate.name(), "DuplicateToolCall");
    let user = Message::text(Role::User, "next".into());
    let mut transcript = Transcript::new([&assistant]).unwrap();
    assert_eq!(
        transcript.push(&user).unwrap_err().name(),
        "InvalidTranscript"
    );
}

#[test]
fn a_conversation_is_told_what_it_works_with_and_no_description_says_it() {
    // Where a conversation begins: a line for each tool.
    assert_eq!(
        told("bash", None, "env -C '/srv/a b'"),
        "[`bash`: commands run as the last argument of `env -C '/srv/a b'`]"
    );
    assert_eq!(told("mcp", None, "git, files"), "[`mcp` servers: git, files]");
    assert_eq!(told("agent", None, "none"), "[`agent` profiles: none]");

    // Where it changed: what was so until now, for what was made there.
    assert_eq!(
        told("bash", Some("env -C '/srv/a b'"), "sh -c"),
        "[the tool `bash` changed: commands ran as the last argument of \
         `env -C '/srv/a b'` until now, and run as the last argument of `sh -c` from now on]"
    );
    assert_eq!(
        told("mcp", Some("git, files"), "git"),
        "[`mcp` servers from now on: git]"
    );
    assert_eq!(
        told("agent", Some("cheap"), "cheap, strong"),
        "[`agent` profiles from now on: cheap, strong]"
    );

    // A shell's description ends with what the user sees, whatever it
    // runs through.
    let plain = shell_schema("bash", "Run.", 60, &[], "", crate::argv::InputMode::Arg);
    assert!(plain["description"].as_str().unwrap().starts_with("Run. The user sees"));
    // Mounts stand in a paragraph of their own, before the facts.
    let mounted = shell_schema("shell", "Run.", 60, &[], "Mounted: a.\n- a/x/SKILL.md: X.\n", crate::argv::InputMode::Arg);
    let text = mounted["description"].as_str().unwrap();
    assert!(text.starts_with("Run.\n\nMounted: a.\n- a/x/SKILL.md: X.\n\nThe user sees"));

    // Stdin shells say "on stdin of" and their `load` only promises bare reads.
    assert_eq!(
        told("db", None, "psql (cwd: /srv) (stdin)"),
        "[`db`: commands run on stdin of `psql (cwd: /srv)`]"
    );
    assert_eq!(
        told(
            "db",
            Some("psql (stdin)"),
            "psql (cwd: /srv) (stdin) (env: PGDATABASE)"
        ),
        "[the tool `db` changed: commands ran on stdin of `psql` until now, and run on stdin of `psql (cwd: /srv) (env: PGDATABASE)` from now on]"
    );
    assert_eq!(
        told("sh", Some("sh -c"), "sh (stdin)"),
        "[the tool `sh` changed: commands ran as the last argument of `sh -c` until now, and run on stdin of `sh` from now on]"
    );
    // An Arg shell whose cwd contains `" (stdin) "` is not misclassified as stdin.
    assert_eq!(
        told("sh", None, "sh -c (cwd: /tmp/a (stdin) b)"),
        "[`sh`: commands run as the last argument of `sh -c (cwd: /tmp/a (stdin) b)`]"
    );
    // A Stdin shell whose cwd also contains `" (stdin) "` strips only the trailing marker.
    assert_eq!(
        told("sh", None, "sh (cwd: /tmp/a (stdin) b) (stdin) (env: FOO)"),
        "[`sh`: commands run on stdin of `sh (cwd: /tmp/a (stdin) b) (env: FOO)`]"
    );
    let stdin = shell_schema("db", "Run.", 60, &[], "", crate::argv::InputMode::Stdin);
    let load = stdin["parameters"]["properties"]["load"]["description"]
        .as_str()
        .unwrap();
    assert!(load.contains("Without command only"), "{load}");
    assert!(!load.contains("With command: stdin"), "{load}");
}

#[test]
fn tool_messages_accept_up_to_files_limit_and_reject_more() {
    use crate::media::{FILES_LIMIT, Kind, Media};

    let make = |index: usize| Media {
        kind: Kind::Png,
        bytes: 64,
        width: 1,
        height: 1,
        sha256: format!("{index:064x}"),
        name: None,
    };

    let mut transcript = Transcript::default();
    let user = Message::text(Role::User, "go".into());
    transcript.check(&user).unwrap();
    transcript.commit(&user);

    let assistant = Message {
        role: Role::Assistant,
        tool_calls: vec![Call {
            id: "c1".into(),
            kind: CallKind::Function,
            function: Function {
                name: "mcp".into(),
                arguments: "{}".into(),
            },
        }],
        ..Message::text(Role::Assistant, String::new())
    };
    transcript.check(&assistant).unwrap();
    transcript.commit(&assistant);

    let mut at_limit = Message::tool("c1".into(), ToolResult::new(Status::Exited), "ok".into());
    at_limit.files = (0..FILES_LIMIT).map(make).collect();
    assert!(transcript.check(&at_limit).is_ok());

    let mut over_limit = Message::tool("c1".into(), ToolResult::new(Status::Exited), "ok".into());
    over_limit.files = (0..=FILES_LIMIT).map(make).collect();
    assert_eq!(
        transcript.check(&over_limit).unwrap_err().name(),
        "InvalidTranscript"
    );
}
