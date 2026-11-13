//! CLI grammar and generated help checks.
use super::*;
#[test]
fn default_invocation_is_tui_without_changing_headless_grammar() {
    assert_eq!(parse(&[]).unwrap().spec.0, "");
    let args = ["--config", "custom.json", "--session", "./existing"].map(String::from);
    let invocation = parse(&args).unwrap();
    assert_eq!(invocation.spec.0, "");
    assert_eq!(invocation.get("session"), Some("./existing"));
    assert!(parse(&["--json".into()]).is_err());
}
#[test]
fn protected_browser_entry_options_are_paired_and_tcp_stays_local() {
    let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
    for line in [
        "serve --socket /private/http.sock",
        "serve --origin https://phone.example",
        "serve --socket /private/http.sock --origin https://phone.example --bind 127.0.0.1",
        "serve --socket /private/http.sock --origin https://phone.example --port 8790",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
    assert!(
        parse(&args(
            "serve --socket /private/http.sock --origin https://phone.example"
        ))
        .is_ok()
    );
    for address in [
        "0.0.0.0",
        "::",
        "192.168.1.1",
        "::ffff:192.168.1.1",
        "127.0.0.2",
        "::ffff:127.0.0.1",
    ] {
        let args = args(&format!("serve --bind {address}"));
        assert_eq!(
            bind(&parse(&args).unwrap()).unwrap_err().name(),
            "UnsafeBind"
        );
    }
    for address in ["127.0.0.1", "::1"] {
        let args = args(&format!("serve --bind {address}"));
        assert!(bind(&parse(&args).unwrap()).is_ok());
    }
}

#[test]
fn browser_default_port_normalization_cannot_strip_the_required_authority_port() {
    let args = ["serve", "--port", "80"].map(String::from);
    assert_eq!(
        bind(&parse(&args).unwrap()).unwrap_err().name(),
        "InvalidArgument"
    );
}

/// The page `man lh` shows: a name, a synopsis, every command with its usage,
/// the notes, and the config manual under them. A page has no table anywhere,
/// and no prose the writer wrapped.
#[test]
fn the_man_page_holds_every_command_and_every_field() {
    let mut out = Vec::new();
    man_page(&mut out).unwrap();
    let page = String::from_utf8(out).unwrap();
    assert!(page.starts_with(".TH LH 1\n"), "{page}");
    for section in [".SH NAME", ".SH SYNOPSIS", ".SH COMMANDS", ".SH NOTES"] {
        assert!(page.contains(&format!("{section}\n")), "{section}");
    }
    for (words, _, what, _) in SPECS {
        let words = match words.is_empty() {
            true => "lh".to_owned(),
            false => format!("lh {words}"),
        };
        let words = roff::text(&words);
        assert!(page.contains(&format!(".B \"{words}\"\n")), "{words}");
        assert!(page.contains(&roff::inline(what)), "{words}: {what}");
    }
    for (usage, what) in FLAGS {
        let usage = roff::text(usage);
        assert!(page.contains(&format!(".B \"{usage}\"\n")), "{usage}");
        assert!(page.contains(&roff::inline(what)), "{usage}: {what}");
    }
    for note in NOTES {
        assert!(page.contains(&roff::inline(note)), "{note}");
    }
    for (key, what) in lh_core::keys::Bindings::default().help(|_| true) {
        let name = roff::text(&key.name());
        let what = roff::text(&what);
        assert!(
            page.contains(&format!(".IP \"{name}\" 2\n{what}\n")),
            "{name}"
        );
    }
    for (_, usage, what) in lh_core::command::entries() {
        let name = roff::text(&format!("/{usage}"));
        let what = roff::text(what);
        assert!(
            page.contains(&format!(".IP \"{name}\" 2\n{what}\n")),
            "{name}"
        );
    }
    for field in lh_config::layer::Layer::FIELDS {
        let entry = format!(".IP \"\\fB{}\\fP\" 2\n", field.name);
        assert!(page.contains(&entry), "{}", field.name);
    }
    assert!(!page.contains("| ---"), "a table is not a page");
    assert!(!page.contains("{{fields}}"), "a marker reached the page");
    assert!(page.ends_with('\n'));
}

#[test]
fn manual_help_documents_approval_bindings_and_every_configurable_action() {
    let mut out = Vec::new();
    man_page(&mut out).unwrap();
    let page = String::from_utf8(out).unwrap();
    for (key, action) in [
        ("y", "approval.allow: allow this call once"),
        ("n", "approval.deny: deny this call"),
        ("v", "approval.view: view the complete call"),
    ] {
        assert!(
            page.contains(&format!(".IP \"{key}\" 2\n{action}\n")),
            "{key}"
        );
    }
    let manual = lh_config::manual::manual();
    for (action, _) in lh_core::keys::NAMES {
        assert!(manual.contains(&format!("`{action}`")), "{action}");
    }
}

#[test]
fn the_help_text_is_generated_from_the_commands() {
    let mut out = Vec::new();
    help(&mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    for (words, usage, what, _) in SPECS {
        let lead = row_lead(words, usage);
        assert!(text.contains(&lead), "no command line for {words:?}");
        // What it does is under its own usage, and every word of it is
        // there: the text wraps, and never drops a word.
        let at = text.find(&lead).unwrap();
        let under = &text[at..];
        let said = (under.lines().skip(1))
            .skip_while(|line| line.starts_with(&" ".repeat(lead.len())))
            .take(3)
            .map(|line| line.trim_start())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(said.contains(what), "{words:?} says {said:?}");
        assert!(
            under.lines().nth(1).is_some_and(|line| {
                line.starts_with(&" ".repeat(lead.len())) || line.starts_with(DESCRIPTION_INDENT)
            }),
            "{words:?}: the usage and what it does are set apart"
        );
        assert!(!what.is_empty() && !what.ends_with('.'), "{what:?}");
    }
    // Every row fits the width the text wraps at.
    for line in text.lines() {
        assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
    }
    assert!(usage_is_whole(&text, "serve"));
}

/// Whether `words`' usage line is all there, in order, wrapped: the
/// grammar the command parses is the grammar the help prints.
fn usage_is_whole(text: &str, words: &str) -> bool {
    let spec = SPECS.iter().find(|spec| spec.0 == words).unwrap();
    let flat = (text.split_whitespace()).collect::<Vec<_>>().join(" ");
    let flat = flat.replace(&format!("{words} "), " ");
    flat.contains(&spec.1.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[test]
fn prose_wraps_at_its_spaces_and_a_long_word_keeps_a_row() {
    assert_eq!(wrap("one two three", 7), ["one two", "three"]);
    assert_eq!(wrap("ab abcdefgh", 4), ["ab", "abcdefgh"]);
    assert_eq!(wrap("", 40), [""]);
}

#[test]
fn usage_lines_are_the_grammar() {
    let one = |name, valued| vec![(name, valued)];
    assert_eq!(
        groups(SPECS[1].1),
        [
            (false, one("config", true)),
            (false, one("state-dir", true)),
            (true, one("session", true)),
            (true, vec![("prompt", true), ("prompt-file", true)]),
            (false, one("profile", true)),
            (false, one("model", true)),
            (false, one("effort", true)),
            (false, one("name", true)),
            (false, one("auto", false)),
            (false, one("json", false)),
        ]
    );
    let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
    let line = args("run --config x --session ./s --prompt-file - --json");
    let run = parse(&line).unwrap();
    assert!(run.get("prompt-file") == Some("-") && run.has("json"));
    // `--auto` takes no value and belongs to the three turn commands.
    let auto = args("run --config x --session ./s --prompt a --auto");
    assert!(parse(&auto).unwrap().has("auto"));
    assert!(parse(&args("--auto")).unwrap().has("auto"));
    assert!(parse(&args("serve --auto")).unwrap().has("auto"));
    assert!(parse(&args("policy check --auto shell ls")).is_err());
    // `run` names its session like the UI does, with the same grammar.
    let named = args("run --config x --session ./s --prompt a --name parser");
    let named = parse(&named).unwrap();
    assert_eq!(named.get("name"), Some("parser"));
    // A session that is not a path is an id, so it must be one.
    let by_id = args("run --session abc_DEF-123 --prompt a");
    let by_id = parse(&by_id).unwrap();
    assert_eq!(by_id.get("session"), Some("abc_DEF-123"));
    assert!(parse(&args("run --session .. --prompt a")).is_err());
    // A value is never empty, so no option can pass one to clear a name.
    assert!(parse(&args("run --config x --session ./s --prompt a --name")).is_err());
    // Without `--config`, run and the UI use the same default file; the
    // UI also takes a first prompt, but never from stdin, its keyboard.
    assert!(
        parse(&args("run --session ./s --prompt a"))
            .unwrap()
            .get("config")
            .is_none()
    );
    let started = args("--session ./s --prompt-file task.md");
    let started = parse(&started).unwrap();
    assert_eq!(started.get("prompt-file"), Some("task.md"));
    assert!(parse(&args("--session ./s --prompt-file -")).is_err());
    assert!(parse(&args("--prompt a --prompt-file task.md")).is_err());
    // Capitals after no option are values, in order.
    let check = SPECS.iter().find(|spec| spec.0 == "policy check").unwrap();
    assert_eq!(positionals(check.1), [("TOOL", true), ("TEXT", true)]);
    assert!(parse(&args("policy check --profile p mcp files read")).is_err());
    let line = ["policy", "check", "shell", "git status", "--profile", "p"].map(String::from);
    let checked = parse(&line).unwrap();
    assert_eq!(checked.values, ["shell", "git status"]);
    assert_eq!(checked.get("profile"), Some("p"));
    let line = args("mcp tools files");
    let tools = parse(&line).unwrap();
    assert_eq!(tools.values, ["files"]);
    // After `--`, a value may start with `--`, and an option is a value.
    let line = args("policy check -- shell --version");
    assert_eq!(parse(&line).unwrap().values, ["shell", "--version"]);
    let line = args("policy check --profile p -- shell --profile");
    let checked = parse(&line).unwrap();
    assert_eq!(checked.values, ["shell", "--profile"]);
    assert_eq!(checked.get("profile"), Some("p"));
}
#[test]
fn grammar_rejects_ambiguity() {
    let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
    for line in [
        "run",
        "run --config x --session ./s --prompt a --prompt-file b",
        "run --config x --session ./s --prompt a --stdin",
        "run --config x --session ./s",
        "run --config x --session ./s --prompt a --effort maximum",
        "auth login --method device",
        "auth login --auth-dir",
        "policy check --policy p --command ls",
        "policy check --config c --command ls",
        "policy check shell",
        "policy check shell ls extra",
        "mcp tools a b",
        "mcp tools --server a",
        "policy check shell -- ls x",
        "policy check -- shell ls --profile p",
        "mcp tools -- a b",
        "init --",
        "init --profile p",
        "init extra",
        "init --force x",
        "config",
        "config show --force",
        "config help --force",
        "config default now",
        "session inspect",
        "auth status --auth-dir x",
        "models --auth-dir x",
        "--effort extreme",
        "--session x --session y",
        "--session-id x",
        "--session .",
        "--name",
        "--help --json",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
    for (line, expected) in [
        ("--profile p", ""),
        ("auth login --auth-dir x", "auth login"),
        ("auth login --auth-dir x --config c", "auth login"),
        ("auth token --auth-dir x", "auth token"),
        ("auth login", "auth login"),
        ("auth token --config c", "auth token"),
        ("policy check --config c shell ls", "policy check"),
        ("policy check shell ls --profile p", "policy check"),
        ("mcp tools", "mcp tools"),
        ("mcp tools --config c files", "mcp tools"),
        ("init", "init"),
        ("init --config x.json", "init"),
        ("init --force", "init"),
        ("config show", "config show"),
        ("config show --config c --profile p", "config show"),
        ("config help", "config help"),
        ("config default", "config default"),
        ("--effort high", ""),
        ("--session abc_DEF-123", ""),
        ("--session a/b", ""),
        ("--session ~/s", ""),
        (
            "run --config x --session ./s --prompt a --effort default",
            "run",
        ),
    ] {
        assert_eq!(parse(&args(line)).unwrap().spec.0, expected, "{line}");
    }
}
/// Both print what the binary holds, so a reader needs no repository.
#[test]
fn config_help_and_config_default_print_the_built_in_texts() {
    let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
    for (line, expected) in [
        ("config help", lh_config::manual::manual()),
        ("config default", lh_config::layer::DEFAULT.to_owned()),
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let mut out = Vec::new();
        assert_eq!((invocation.spec.3)(&invocation, &mut out).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), expected, "{line}");
    }
}
#[test]
fn session_arguments_use_the_shared_host_validation() {
    for dir in ["/s", "./s1", "../s", "~/s", "./a/b", "/tmp/x/child"] {
        assert!(session::id::valid_argument(dir), "{dir}");
    }
    // `PARENT/NAME` is a child's id.
    for id in ["s1", "a/b", "k7m2x9qd/review", ".s", "~s", "..s"] {
        assert!(
            session::id::valid_argument(id) && session::id::valid_id(id),
            "{id}"
        );
    }
}
