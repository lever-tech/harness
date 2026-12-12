//! CLI grammar and generated help checks, independent of configuration and TTYs.
use super::*;

fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

#[test]
fn bare_and_attach_have_the_same_surface_and_handler() {
    let bare = parse(&[]).unwrap();
    let attached = args("attach");
    let attached = parse(&attached).unwrap();
    assert_eq!(bare.spec.1, attached.spec.1);
    assert!(std::ptr::fn_addr_eq(bare.spec.3, attached.spec.3));
    for command in ["", "attach "] {
        let words = args(&format!(
            "{command}--config c --state-dir state --session parent/child --profile p --auto"
        ));
        let invocation = parse(&words).unwrap();
        assert_eq!(invocation.get("session"), Some("parent/child"));
        assert!(invocation.has("auto"));
    }
}

#[test]
fn usages_are_the_grammar() {
    let one = |name, meta| vec![(name, meta)];
    assert_eq!(
        groups(SPECS[1].1),
        [
            (false, false, one("config", Some("FILE"))),
            (
                false,
                false,
                vec![("state-dir", Some("DIR")), ("host", Some("COMMAND"))]
            ),
            (true, false, one("session", Some("ID|new"))),
            (
                true,
                false,
                vec![
                    ("prompt", Some("TEXT")),
                    ("prompt-file", Some("FILE")),
                    ("continue", None)
                ]
            ),
            (false, false, one("profile", Some("NAME"))),
            (false, false, one("model", Some("NAME"))),
            (false, false, one("auto", None)),
            (false, false, one("name", Some("NAME"))),
            (false, false, one("effort", Some("EFFORT"))),
            (false, true, one("shell", Some("[NAME=]VALUE"))),
            (false, false, one("timeout", Some("SECONDS"))),
            (false, false, one("archive", None)),
            (false, false, one("json", None)),
        ]
    );
    for line in [
        "run --session new --prompt x --profile p --auto --archive --json",
        "run --state-dir state --session parent/child --prompt-file -",
        "--name n --effort high --prompt x",
        "--session ab --profile p --prompt-file task",
        "run --session ab --prompt x --profile p --name n --effort high",
        "attach --session ab --prompt x",
        "archive --state-dir state ab",
        "archive --host reach ab",
        "delete --state-dir state ab",
        "delete --host reach ab",
        "fork ab",
        "fork --host reach ab",
        "fork --profile p --name n --effort high ab",
        "fork --model big ab",
        "run --session new --prompt x --model big",
        "--model models/big --session ab",
        "fork --shell box=/srv ab",
        "sessions --host reach --watch",
        "sessions --archived",
        "sessions --archived --json",
        "--host reach --session ab",
        "next --host reach",
        "pipe --state-dir state --config c",
        "serve",
        "serve --state-dir state --config c --listen 127.0.0.1:1",
        "serve --public-url https://lh.example.com",
        "serve --listen /run/lh/web.sock --public-url https://host/workspace/",
        "restore ab",
        "daemon --state-dir state --config c",
        "policy check --profile p shell ls",
        "mcp tools files",
        "mcp tools --profile p --json files",
        "mcp tools --json",
        "paths --auth-dir a --json log",
        "paths socket",
        "mcp login files",
        "mcp login --config c --profile p files",
        "mcp logout --config c --profile p files",
        "auth login --auth-dir a",
        "auth token --config c",
        "config show --profile p",
        "config help",
        "config default",
    ] {
        assert!(parse(&args(line)).is_ok(), "{line}");
    }
    let check = args("policy check --profile p -- shell --version");
    assert_eq!(parse(&check).unwrap().values, ["shell", "--version"]);
}

#[test]
fn a_change_that_waits_on_the_owner_has_a_bound_and_names_what_it_waited_for() {
    // A copy, a delete and a warm take as long as the files or the provider
    // do, and no longer than half an hour, so that an owner gone deaf does
    // not hold a script for ever.
    for how in [
        sessions::Change::Delete,
        sessions::Change::Fork,
        sessions::Change::Warm,
    ] {
        assert_eq!(how.wait(), std::time::Duration::from_secs(1800));
    }

    // Putting one away or bringing it back is a move, answered as soon.
    for how in [sessions::Change::Archive, sessions::Change::Restore] {
        assert_eq!(how.wait(), lh_daemon::client::WAIT);
    }

    assert_eq!(sessions::Change::Warm.words(), "warm");
    assert_eq!(sessions::Change::Fork.words(), "fork");
}

#[test]
fn a_change_waits_no_longer_than_its_bound_when_no_answer_comes() {
    use lh_host::clock::Clock;
    use lh_session::protocol::Down;
    use sessions::Change;
    use std::time::Duration;

    let clock = Clock::test(None);
    let (owner, events) = std::sync::mpsc::channel::<Down>();
    let (heard, answer) = std::sync::mpsc::channel();
    let waiting = clock.clone();
    std::thread::spawn(move || {
        let result = sessions::changed(&events, &waiting, Change::Fork, "abcd1234");

        heard.send(result.map(|_| ())).ok();
    });

    // Time moves past the bound and a message nobody asked for wakes the
    // wait, however late it began: with no bound the wait would hold the
    // thread for ever, and with its bound it says what it waited for.
    let mut refused = None;
    for _ in 0..5 {
        clock.advance(Duration::from_secs(1800));
        owner.send(Down::Done { tag: 99 }).unwrap();
        if let Ok(answer) = answer.recv_timeout(Duration::from_millis(100)) {
            refused = Some(answer.unwrap_err());
            break;
        }
    }

    let refused = refused.expect("a wait that ends within its bound");
    assert_eq!(refused.name(), "Timeout");
    assert!(
        refused
            .report(false)
            .contains("fork of abcd1234 took longer than 1800 s"),
        "{}",
        refused.report(false)
    );
}

#[test]
fn a_listing_of_the_shelf_is_printed_once_and_not_followed() {
    let words = args("sessions --archived --watch");
    let invocation = parse(&words).unwrap();
    let mut out = Vec::new();
    let error = sessions::run(&invocation, &mut out).unwrap_err();

    // Nothing of a session put away changes, so a watch of one is refused
    // before any connection is opened.
    assert!(
        error.report(false).contains("--archived"),
        "{}",
        error.report(false)
    );
    assert!(out.is_empty());
}

#[test]
fn a_model_named_for_one_run_is_the_word_the_owner_reads() {
    // The four commands that make or change a session take it, written as
    // the file writes the model or by the key it has there.
    for (line, expected) in [
        ("--model big", Some("big")),
        ("attach --model models/big", Some("models/big")),
        ("run --session new --prompt x --model big", Some("big")),
        ("fork --model big ab", Some("big")),
        ("--session ab", None),
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let wanted = resolve::Wanted::read(&invocation).unwrap();

        assert_eq!(wanted.model.as_deref(), expected, "{line}");
    }
    // A model is a word: an option with none after it, and an empty one, are
    // both refused.
    for words in [
        vec!["--model".to_owned()],
        vec!["--model".to_owned(), String::new()],
    ] {
        assert!(parse(&words).is_err(), "{words:?}");
    }
}

#[test]
fn removed_commands_and_options_are_rejected() {
    for line in [
        "serve --host reach",
        "status",
        "send",
        "cancel",
        "__runtime --root state",
        "--json",
        "sessions --model m",
        "config show --model m",
        "--prompt x --prompt-file task",
        "run --no-config --session x --prompt x",
        "run --session ./path --prompt x",
        "run --state-dir state --host reach --session new --prompt x",
        "daemon --host reach",
        "pipe --host reach",
        "--session ~/path",
        "--session .",
        "--session ..",
        "archive ./path",
        "delete ../x",
        "restore ~/path",
        "fork .",
        "fork --shell /a --shell /b ab",
        "warm ..",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
}

#[test]
fn a_shell_asked_for_names_one_only_when_a_tool_could_carry_that_name() {
    let asked = |line: &str| {
        let words = args(line);
        let invocation = parse(&words).unwrap();

        shells(&invocation).unwrap()
    };

    // No `=`, a name, and a left side no shell could be named: the value is
    // the whole target, a directory with an `=` in it is not a name.
    assert_eq!(
        asked("run --session new --prompt x --shell /a/b --shell box=/srv --shell /a=/srv"),
        [
            (None, "/a/b".to_owned()),
            (Some("box".to_owned()), "/srv".to_owned()),
            (None, "/a=/srv".to_owned()),
        ]
    );
    // A name lh has under every profile is no shell's name.
    assert_eq!(asked("--shell mcp=/srv"), [(None, "mcp=/srv".to_owned())]);
    // Each `--shell` repeats; a target nobody can run in is refused, as an
    // empty one or a bare name without one.
    assert_eq!(asked("--shell one=/a --shell two=/b").len(), 2);
    for line in ["--shell box=", "--shell="] {
        let words = args(line);
        let refused = match parse(&words) {
            Ok(invocation) => shells(&invocation).err().unwrap(),
            Err(error) => error,
        };

        assert!(refused.report(false).contains("--shell"), "{line}");
    }
}

#[test]
fn sixteen_shells_asked_for_at_once_fit_one_command_line() {
    let mut line = "run --session new --prompt x".to_owned();
    for index in 0..lh_core::argv::SHELL_LIMIT {
        line += &format!(" --shell s{index}=/srv/{index}");
    }
    let words = args(&line);
    let invocation = parse(&words).unwrap();
    let asked = shells(&invocation).unwrap();

    assert_eq!(asked.len(), lh_core::argv::SHELL_LIMIT);
    // The bound is a guard no person reaches, not the grammar.
    let mut many = words.clone();
    many.extend(vec!["x".to_owned(); 65]);
    let error = match parse(&many) {
        Ok(_) => panic!("a command line past the bound is refused"),
        Err(error) => error,
    };
    assert!(
        error
            .report(false)
            .contains("too many arguments (maximum 64)"),
        "{error}"
    );
}

#[test]
fn a_word_that_begins_commands_names_what_may_follow_it() {
    let usage = |line: &str| {
        let error = parse(&args(line)).err().unwrap();

        error.report(false)
    };

    let config = usage("config");
    assert!(config.contains("argument: config\n"), "{config}");
    assert!(config.contains("usage: lh config check | show | path | edit | help | default"));

    let mcp = usage("mcp sign-in files");
    assert!(mcp.contains("argument: mcp sign-in\n"), "{mcp}");
    assert!(mcp.contains("usage: lh mcp tools | login | logout"));

    // A word that begins none gets the general usage.
    assert!(usage("status").contains("usage: lh [COMMAND] [OPTIONS]; lh --help"));
}

#[test]
fn a_command_after_options_is_told_that_it_comes_first() {
    let usage = |line: &str| {
        let error = parse(&args(line)).err().unwrap();

        error.report(false)
    };

    let run = usage("--state-dir /tmp/s run --session new");
    assert!(run.contains("argument: run\n"), "{run}");
    assert!(run.contains("a command comes before its options"), "{run}");
    assert!(run.contains("usage: lh run [--config FILE]"), "{run}");

    let config = usage("--config c.yaml config check");
    assert!(config.contains("usage: lh config check | show | path | edit | help | default"));

    // Any other word there is only one the options do not take.
    let word = usage("--auto fast");
    assert!(!word.contains("comes before"), "{word}");
    assert!(word.contains("usage: lh [--config FILE]"), "{word}");
}

#[test]
fn what_a_session_is_made_with_is_refused_for_one_that_is_made() {
    for line in [
        "--session a --auto",
        "attach --session a --auto",
        "run --session a --prompt x --auto",
    ] {
        let args = args(line);
        let invocation = parse(&args).unwrap();
        let error = (invocation.spec.3)(&invocation, &mut Vec::new())
            .err()
            .unwrap();

        assert!(error.report(false).contains("--auto "), "{line}");
    }

    for line in [
        "--session a --shell /a --shell /b",
        "attach --session a --shell /a --shell /b",
        "run --session a --prompt x --shell /a --shell /b",
    ] {
        let args = args(line);
        let invocation = parse(&args).unwrap();
        let error = (invocation.spec.3)(&invocation, &mut Vec::new())
            .err()
            .unwrap();

        assert!(
            error.report(false).contains("at most one --shell"),
            "{line}"
        );
    }

    let words = args("run --session parent/child --prompt x --archive");
    let invocation = parse(&words).unwrap();
    let error = (invocation.spec.3)(&invocation, &mut Vec::new())
        .err()
        .unwrap();

    assert!(error.report(false).contains("--archive "));
}

#[test]
fn grammar_rejects_ambiguity() {
    for line in [
        "run",
        "run --session new",
        "run --prompt x",
        "run --session new --prompt a --prompt-file b",
        "--session a --session b",
        "--profile",
        "--auto x",
        "fork",
        "fork a b",
        "restore a b",
        "policy check shell",
        "policy check shell ls extra",
        "mcp tools a b",
        "mcp login",
        "mcp logout",
        "mcp login files extra",
        "mcp logout --auto files",
        "config",
        "config help --force",
        "config default now",
        "auth login --method device",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
}

#[test]
fn a_command_that_takes_many_sessions_asks_for_ids_or_one_filter() {
    // Neither: what to act on is unsaid.
    for line in ["archive", "delete", "sessions seen"] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let error = (invocation.spec.3)(&invocation, &mut Vec::new())
            .err()
            .unwrap();

        assert_eq!(error.name(), Error::INVALID_INVOCATION, "{line}");
    }

    // Both: two answers to one question.
    for line in [
        "archive --unseen a",
        "delete --all --yes a",
        "sessions seen --failed a",
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let error = (invocation.spec.3)(&invocation, &mut Vec::new())
            .err()
            .unwrap();

        assert_eq!(error.name(), Error::INVALID_INVOCATION, "{line}");
    }

    // Two filters are one too many, and the grammar itself says so.
    for line in [
        "archive --all --unseen",
        "delete --idle --failed --yes",
        "sessions seen --failed --all",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
}

#[test]
fn a_command_names_the_filters_it_offers_and_its_values_as_its_usage_does() {
    for (line, offered) in [
        (
            "archive",
            "--all, --unseen, --failed, --idle, --headless or SESSION",
        ),
        (
            "delete",
            "--all, --unseen, --failed, --idle, --headless or SESSION",
        ),
        (
            "sessions seen",
            "--all, --unseen, --failed, --headless or SESSION",
        ),
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let error = (invocation.spec.3)(&invocation, &mut Vec::new())
            .err()
            .unwrap();
        let said = error.report(false);

        assert!(said.contains(offered), "{line}: {said}");
    }

    // The filters a command does not offer are not named to it.
    let words = args("sessions seen");
    let invocation = parse(&words).unwrap();
    let error = (invocation.spec.3)(&invocation, &mut Vec::new())
        .err()
        .unwrap();

    assert!(!error.report(false).contains("--idle"));
}

#[test]
fn the_notes_say_what_a_headless_session_is() {
    let notes = NOTES.join(" ");

    assert!(
        notes.contains("--headless is a root that no attended client began or prompted"),
        "{notes}"
    );
    assert!(
        notes.contains("one attended prompt makes it attended for good"),
        "{notes}"
    );
}

#[test]
fn help_is_generated_from_the_reduced_commands() {
    let mut out = Vec::new();
    help(&mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    for (words, usage, what, _) in SPECS {
        assert!(text.contains(&row_lead(words, usage)), "{words}");
        assert!(!what.is_empty() && !what.ends_with('.'));
    }
    for line in text.lines() {
        assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
    }
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("--session ID|new"));
    assert!(flat.contains("--model NAME"));
    for removed in ["lh status", "lh send", "lh cancel"] {
        assert!(!text.contains(removed), "{removed}");
    }
}

#[test]
fn man_holds_every_kept_command_flag_note_and_config_field() {
    let mut out = Vec::new();
    man_page(&mut out).unwrap();
    let page = String::from_utf8(out).unwrap();
    assert!(page.starts_with(".TH LH 1\n"));
    for section in ["NAME", "SYNOPSIS", "COMMANDS", "NOTES"] {
        assert!(page.contains(&format!(".SH {section}\n")));
    }
    for (words, _, what, _) in SPECS {
        let words = if words.is_empty() {
            "lh".into()
        } else {
            format!("lh {words}")
        };
        assert!(page.contains(&format!(".B \"{}\"\n", roff::text(&words))));
        assert!(page.contains(&roff::inline(what)));
    }
    for (usage, what) in FLAGS {
        assert!(page.contains(&roff::text(usage)));
        assert!(page.contains(&roff::inline(what)));
    }
    for note in NOTES {
        assert!(page.contains(&roff::inline(note)));
    }
    for row in lh_config::manual::manual()
        .lines()
        .filter(|line| line.starts_with("| `"))
    {
        let name = row.split('`').nth(1).unwrap();
        assert!(page.contains(&format!(".IP \"\\fB{name}\\fP\" 2\n")));
    }
    assert!(!page.contains(".SH KEYS AND COMMANDS"));
    assert!(!page.contains("{{fields}}"));
    assert!(!page.contains("| ---"));
    assert!(page.ends_with('\n'));
}

#[test]
fn config_help_and_default_print_the_built_in_texts() {
    for (line, expected) in [
        ("config help", lh_config::manual::manual()),
        ("config default", lh_config::layer::DEFAULT.to_owned()),
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();
        let mut out = Vec::new();
        assert_eq!((invocation.spec.3)(&invocation, &mut out).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }
}

#[test]
fn prose_wraps_at_spaces_and_keeps_long_words_whole() {
    assert_eq!(wrap("one two three", 7), ["one two", "three"]);
    assert_eq!(wrap("ab abcdefgh", 4), ["ab", "abcdefgh"]);
    assert_eq!(wrap("", 40), [""]);
}

#[test]
fn positionals_handles_repeated_flags_and_union_metavars() {
    assert_eq!(positionals("[--flag]... POS"), vec![("POS", true, false)]);
    assert_eq!(
        positionals("[--json] [SERVER]"),
        vec![("SERVER", false, false)]
    );
    assert_eq!(
        positionals("[--config FILE] ID|new [A|B]"),
        vec![("ID|new", true, false), ("A|B", false, false)]
    );
    assert_eq!(
        positionals("--session ID|new POS"),
        vec![("POS", true, false)]
    );
    assert_eq!(positionals("[ID]..."), vec![("ID", false, true)]);
    assert_eq!(
        positionals("[--config FILE] --session ID|new [ID]..."),
        vec![("ID", false, true)]
    );
}

#[test]
fn a_positional_is_read_by_the_same_rule_as_a_value() {
    for word in [
        "POS",
        "[POS]",
        "POS...",
        "[POS]...",
        "ID|new",
        "DATE|Nd|Nh",
        "[NAME=]VALUE",
        "|",
        "lower",
        "",
    ] {
        let found = positionals(word);

        assert_eq!(found.len(), usize::from(metavar(word).is_some()), "{word}");
    }
}

#[test]
fn a_union_of_flags_takes_no_value_and_a_union_of_words_names_one() {
    // `|` between two options separates them: each is a flag with no value.
    let line = args("stats --json");
    let json = parse(&line).unwrap();
    assert!(json.has("json"));
    assert!(!json.has("jsonl"));

    let line = args("stats --jsonl");
    let jsonl = parse(&line).unwrap();
    assert!(jsonl.has("jsonl"));

    let both = args("stats --json --jsonl");
    assert!(parse(&both).is_err());

    // `|` between two words names the forms a value takes.
    for (line, option, value) in [
        ("stats --since 3d", "since", "3d"),
        ("stats --group-by day", "group-by", "day"),
        ("stats --purpose summary", "purpose", "summary"),
    ] {
        let words = args(line);
        let invocation = parse(&words).unwrap();

        assert_eq!(invocation.get(option), Some(value), "{line}");
    }

    // A value that names a session is still held to a session's form.
    let bad = args("archive ../bad");
    assert!(parse(&bad).is_err());
}

#[test]
fn equals_syntax_splits_first_equals_and_rejects_booleans() {
    let words: Vec<String> = [
        "run",
        "--config=c.yaml",
        "--session=new",
        "--profile=p",
        "--shell=box=/srv",
        "--prompt=-- keep=this",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let invocation = parse(&words).unwrap();
    assert_eq!(invocation.get("config"), Some("c.yaml"));
    assert_eq!(invocation.get("session"), Some("new"));
    assert_eq!(invocation.get("profile"), Some("p"));
    assert_eq!(invocation.all("shell"), ["box=/srv"]);
    assert_eq!(invocation.get("prompt"), Some("-- keep=this"));
    assert_eq!(
        shells(&invocation).unwrap(),
        [(Some("box".to_owned()), "/srv".to_owned())]
    );

    // Free-text inline empty value is accepted by grammar (blank check is in prompt()).
    let empty_args = args("run --session=new --prompt=");
    let empty_prompt = parse(&empty_args).unwrap();
    assert_eq!(empty_prompt.get("prompt"), Some(""));

    // Boolean flags reject `=`, and non-TEXT options reject empty `=`.
    for line in [
        "run --session=new --prompt=hi --json=true",
        "run --session=new --prompt=hi --auto=",
        "run --session=new --continue=1",
        "run --session=new --prompt=hi --archive=yes",
        "--auto=true",
        "--profile=",
        "--session=",
        "--shell=",
        "run --session=../bad --prompt=hi",
        "run --profile=a --profile=b --session=new --prompt=hi",
    ] {
        assert!(parse(&args(line)).is_err(), "{line}");
    }
}

#[test]
fn family_help_and_mid_command_help_resolve_matching_commands() {
    // Command families list every matching subcommand.
    for (family_name, expected) in [
        (
            "config",
            &[
                "config check",
                "config show",
                "config path",
                "config edit",
                "config help",
                "config default",
            ][..],
        ),
        ("mcp", &["mcp tools", "mcp login", "mcp logout"][..]),
        ("auth", &["auth login", "auth token"][..]),
        ("policy", &["policy check"][..]),
    ] {
        let specs = help_exact(&args(family_name));
        let names: Vec<&str> = specs.iter().map(|spec| spec.0).collect();
        assert_eq!(names, expected, "{family_name}");

        for line in [
            format!("help {family_name}"),
            format!("{family_name} --help"),
        ] {
            let mut out = Vec::new();
            assert_eq!(dispatch(&args(&line), &mut out).unwrap(), 0, "{line}");
            let text = String::from_utf8(out).unwrap();
            for cmd in expected {
                assert!(
                    text.contains(&format!("lh {cmd}")),
                    "{line}: missing {cmd}\n{text}"
                );
            }
        }
    }

    // Trailing `--help`/`-h` after intermediate options resolves the leading command.
    for (line, expected) in [
        ("run --session new --help", "lh run "),
        ("run --session=new --profile=p -h", "lh run "),
        ("config show --profile p --help", "lh config show "),
        ("config --config c.yaml --help", "lh config edit"),
        (
            "policy check --profile p shell ls --help",
            "lh policy check ",
        ),
        ("--session new --help", "lh [--config FILE]"),
    ] {
        let mut out = Vec::new();
        assert_eq!(dispatch(&args(line), &mut out).unwrap(), 0, "{line}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(expected), "{line}: {text}");
    }

    // Unknown commands, invalid family subcommands, and `help --opt` still fail.
    for line in [
        "help bogus",
        "help config bogus",
        "help --json",
        "bogus --help",
        "config bogus --help",
        "--help --json",
    ] {
        let mut out = Vec::new();
        assert!(dispatch(&args(line), &mut out).is_err(), "{line}");
    }
}

#[test]
fn config_edit_creates_parent_dirs_and_validates_on_exit() {
    let dir = lh_testkit::tempdir();
    let nested = dir.path().join("nested/sub/config.yaml");

    // Editor creates no file: parent directories exist and validation stays quiet.
    editor::edit_file_with("true", &nested).unwrap();
    assert!(nested.parent().unwrap().is_dir());
    let mut out = Vec::new();
    assert_eq!(validate_edited(&nested, &mut out).unwrap(), 0);
    assert!(out.is_empty());

    // Valid config written by editor: stays quiet and exits 0.
    let valid =
        "profiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid/x}}\n";
    std::fs::write(&nested, valid).unwrap();
    let mut out = Vec::new();
    assert_eq!(validate_edited(&nested, &mut out).unwrap(), 0);
    assert!(out.is_empty());

    // Invalid config written by editor: prints errors and returns non-zero.
    std::fs::write(&nested, "profiles:\n  a:\n    model: {}\n").unwrap();
    let mut out = Vec::new();
    assert_eq!(validate_edited(&nested, &mut out).unwrap(), 1);
    let report = String::from_utf8(out).unwrap();
    assert!(report.contains("InvalidConfig"), "{report}");
    assert!(report.contains("1 error"), "{report}");
}

#[test]
fn policy_check_prints_human_readable_by_default_and_json_with_flag() {
    let dir = lh_testkit::tempdir();
    let config = dir.path().join("config.yaml");
    std::fs::write(
        &config,
        "profiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid/x}}\n    policy:\n      shell:\n        'ls.*': allow\n        'rm .*': deny\n",
    )
    .unwrap();
    let path = config.to_string_lossy().into_owned();

    // Default output is policy::describe, with matching exit codes.
    for (cmd, expected_code, expected_text) in [
        ("ls -la", 0, "shell rule 1 \"ls.*\": allow\n"),
        ("rm -rf x", 3, "shell rule 2 \"rm .*\": deny\n"),
        ("pwd", 4, "no shell rule matches: ask\n"),
    ] {
        let argv = vec![
            "policy".into(),
            "check".into(),
            "--config".into(),
            path.clone(),
            "shell".into(),
            cmd.into(),
        ];
        let mut out = Vec::new();
        assert_eq!(dispatch(&argv, &mut out).unwrap(), expected_code, "{cmd}");
        assert_eq!(String::from_utf8(out).unwrap(), expected_text, "{cmd}");
    }

    // `--json` prints structured JSON output.
    let argv = vec![
        "policy".into(),
        "check".into(),
        "--config".into(),
        path,
        "--json".into(),
        "shell".into(),
        "ls -la".into(),
    ];
    let mut out = Vec::new();
    assert_eq!(dispatch(&argv, &mut out).unwrap(), 0);
    let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["type"], "policy");
    assert_eq!(value["tool"], "shell");
    assert_eq!(value["decision"], "allow");
    assert_eq!(value["rule"], 1);
    assert_eq!(value["regex"], "ls.*");
}

#[test]
fn help_exact_rejects_bogus_args_and_prompt_keeps_help_flags_as_text() {
    for bad in [
        vec!["help", "run", "bogus"],
        vec!["help", "config", "--bogus"],
        vec!["help", "config", "bogus"],
        vec!["help", ""],
        vec!["", "--help"],
        vec!["--help", "--help"],
        vec!["-h", "--help"],
    ] {
        let argv: Vec<String> = bad.into_iter().map(str::to_owned).collect();
        let mut out = Vec::new();
        let err = dispatch(&argv, &mut out).unwrap_err();
        assert_eq!(err.name(), "InvalidInvocation", "{argv:?}");
    }

    // `--prompt --help` and `--prompt -h` route through dispatch as prompt text,
    // not trailing help (missing `--session` triggers validation instead of help).
    for flag in ["--help", "-h"] {
        let argv: Vec<String> = ["run", "--prompt", flag]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut out = Vec::new();
        let err = dispatch(&argv, &mut out).unwrap_err();
        assert_eq!(err.name(), "InvalidInvocation", "{argv:?}");
        assert!(out.is_empty(), "help must not print for {argv:?}");

        let full: Vec<String> = ["run", "--session", "new", "--prompt", flag]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let parsed = parse(&full).unwrap();
        assert_eq!(parsed.get("prompt"), Some(flag));
    }

    // Free-text `--prompt` values (`--`, `--help`, `-h`, `""`) do not block a
    // following trailing `--help`.
    for value in ["--", "--help", "-h", ""] {
        let argv: Vec<String> = ["run", "--prompt", value, "--help"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut out = Vec::new();
        assert_eq!(dispatch(&argv, &mut out).unwrap(), 0, "{argv:?}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("lh run"), "{argv:?}: {text}");
    }
}

/// What a client says past the terminal it gave back: the command that opens
/// the session it was showing again, with the flags needed to reach that same
/// session where they are not the ones lh finds by itself. The values are the
/// shell's words, so a directory and a command with spaces in them are one
/// each.
#[test]
fn a_client_leaves_the_command_that_opens_its_session_again() {
    let line = |words: &[&str], session: &str| {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let invocation = parse(&words).unwrap();

        attach::reopen(&invocation, session)
    };

    // Nothing but the session, where lh finds the owner and the files itself.
    assert_eq!(
        line(&["--session", "q58kg9cs"], "q58kg9cs").as_deref(),
        Some("lh --session q58kg9cs")
    );

    // A state directory and a configuration that are elsewhere are said with
    // it, quoted, in the order the usage line gives them.
    assert_eq!(
        line(
            &[
                "--state-dir",
                "/tmp/my state",
                "--config",
                "/tmp/my config.json",
                "--session",
                "q58kg9cs"
            ],
            "q58kg9cs"
        )
        .as_deref(),
        Some("lh --config '/tmp/my config.json' --state-dir '/tmp/my state' --session q58kg9cs")
    );

    // A path given in the directory the client was in is named whole: the
    // line is run from where the person is, and a command that only opens a
    // session from one directory is no command to come back by.
    let here = std::env::current_dir().unwrap();
    let (config, state) = (here.join("config.json"), here.join("state"));
    assert_eq!(
        line(
            &[
                "--state-dir",
                "state",
                "--config",
                "config.json",
                "--session",
                "q58kg9cs"
            ],
            "q58kg9cs"
        )
        .as_deref(),
        Some(
            format!(
                "lh --config {} --state-dir {} --session q58kg9cs",
                lh_core::text::shell_word(&config.to_string_lossy()),
                lh_core::text::shell_word(&state.to_string_lossy()),
            )
            .as_str()
        )
    );

    // A far owner is the command it was reached through, however many words
    // that command has.
    assert_eq!(
        line(
            &["--host", "ssh h lh pipe", "--session", "q58kg9cs"],
            "q58kg9cs"
        )
        .as_deref(),
        Some("lh --host 'ssh h lh pipe' --session q58kg9cs")
    );

    // The directory the session on the screen was opened in, and not the one
    // the client was asked with: a session opened from the roster is its own.
    assert_eq!(
        line(&["--session", "q58kg9cs"], "other/child").as_deref(),
        Some("lh --session other/child")
    );

    // A session that was never made is no session a command opens.
    assert_eq!(line(&["--state-dir", "/tmp/state"], ""), None);
}

/// A flag whose value is the one lh would find by itself says nothing: the
/// command is the same without it.
#[test]
fn a_flag_at_its_default_is_left_out_of_the_line() {
    let line = |words: &[String]| {
        let invocation = parse(words).unwrap();

        attach::reopen(&invocation, "q58kg9cs")
    };

    if let Ok(root) = lh_host::config::state_root() {
        let dir = root.to_string_lossy().into_owned();
        let words: Vec<String> = ["--state-dir", dir.as_str(), "--session", "q58kg9cs"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        assert_eq!(line(&words).as_deref(), Some("lh --session q58kg9cs"));
    }

    if let Ok(paths) = lh_host::config::Paths::discover() {
        let file = paths.config.to_string_lossy().into_owned();
        let words: Vec<String> = ["--config", file.as_str(), "--session", "q58kg9cs"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        assert_eq!(line(&words).as_deref(), Some("lh --session q58kg9cs"));
    }
}
