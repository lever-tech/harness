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
            (false, false, one("auto", None)),
            (false, false, one("name", Some("NAME"))),
            (false, false, one("effort", Some("EFFORT"))),
            (false, true, one("shell", Some("[NAME=]VALUE"))),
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
        "sessions --host reach --watch",
        "--host reach --session ab",
        "next --host reach",
        "pipe --state-dir state --config c",
        "serve",
        "serve --state-dir state --config c --listen 127.0.0.1:1",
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
fn removed_commands_and_options_are_rejected() {
    for line in [
        "serve --host reach",
        "status",
        "send",
        "cancel",
        "__runtime --root state",
        "--json",
        "--model m",
        "run --session new --prompt x --model m",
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
        "archive",
        "delete",
        "delete a b",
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
    for removed in ["lh status", "lh send", "lh cancel", "--model"] {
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
    assert_eq!(positionals("[--flag]... POS"), vec![("POS", true)]);
    assert_eq!(positionals("[--json] [SERVER]"), vec![("SERVER", false)]);
    assert_eq!(
        positionals("[--config FILE] ID|new [A|B]"),
        vec![("ID|new", true), ("A|B", false)]
    );
    assert_eq!(positionals("--session ID|new POS"), vec![("POS", true)]);
}
