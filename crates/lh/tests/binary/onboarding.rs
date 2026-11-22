//! First-run onboarding through the real binary: where lh keeps its files, and
//! what a run says before there is a configuration. Both are answered without
//! a daemon or a provider.
use lh_testkit::output;
use std::{path::Path, process::Output};

fn run(root: &Path, args: &[&str]) -> Output {
    output(lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), root).args(args))
}

fn text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn error(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn paths_prints_the_configuration_state_socket_and_login() {
    let root = lh_testkit::tempdir();
    let dir = root.path();

    // Nothing exists yet: these are still the paths every command would use.
    let printed = run(dir, &["paths"]);
    lh_testkit::succeeded(&printed);
    assert_eq!(
        text(&printed),
        format!(
            "config: {}\nstate: {}\nsocket: {}\nauth: {}\n",
            dir.join("config/lh/config.yaml").display(),
            dir.join("state/lh").display(),
            dir.join("state/lh/daemon.sock").display(),
            dir.join("state/lh/chatgpt").display(),
        )
    );

    // The XDG variables decide where lh looks.
    let mut moved = lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir);
    moved
        .env("XDG_CONFIG_HOME", dir.join("xdg/config"))
        .env("XDG_STATE_HOME", dir.join("xdg/state"))
        .args(["paths"]);
    let printed = output(&mut moved);
    lh_testkit::succeeded(&printed);
    assert_eq!(
        text(&printed),
        format!(
            "config: {}\nstate: {}\nsocket: {}\nauth: {}\n",
            dir.join("xdg/config/lh/config.yaml").display(),
            dir.join("xdg/state/lh").display(),
            dir.join("xdg/state/lh/daemon.sock").display(),
            dir.join("xdg/state/lh/chatgpt").display(),
        )
    );

    // --state-dir moves the daemon and its sessions, and --config the file it
    // reads; the login keeps the XDG state it is looked up in.
    let state = dir.join("elsewhere/state");
    let config = dir.join("elsewhere/config.yaml");
    let mut named = lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir);
    named
        .args(["paths", "--state-dir"])
        .arg(&state)
        .arg("--config")
        .arg(&config);
    let printed = output(&mut named);
    lh_testkit::succeeded(&printed);
    assert_eq!(
        text(&printed),
        format!(
            "config: {}\nstate: {}\nsocket: {}\nauth: {}\n",
            config.display(),
            state.display(),
            state.join("daemon.sock").display(),
            dir.join("state/lh/chatgpt").display(),
        )
    );
}

#[test]
fn a_run_without_a_configuration_says_how_to_make_one_and_makes_nothing() {
    let root = lh_testkit::tempdir();
    let dir = root.path();
    let refused = run(dir, &["run", "--session", "new", "--prompt", "hi"]);

    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(text(&refused), "");
    assert_eq!(
        error(&refused),
        "lh: MissingConfiguration: no configuration at ~/config/lh/config.yaml: \"lh config default\" prints one to start from\n"
    );
    // No daemon was started, so no state directory was made to hold a
    // session that would have been empty.
    assert!(!dir.join("state/lh").exists());
}

#[test]
fn a_prompt_is_free_text_even_when_it_begins_with_two_dashes() {
    let root = lh_testkit::tempdir();
    let dir = root.path();
    // The word after --prompt is its text: the command goes on to the
    // configuration it would start a daemon with, not back to the grammar
    // for an option it does not know.
    let refused = run(dir, &["run", "--session", "new", "--prompt", "-- continue"]);

    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(text(&refused), "");
    assert_eq!(
        error(&refused),
        "lh: MissingConfiguration: no configuration at ~/config/lh/config.yaml: \"lh config default\" prints one to start from\n"
    );
    assert!(!dir.join("state/lh").exists());
}

#[test]
fn a_blank_prompt_is_a_wrong_command_line_and_names_the_option() {
    for prompt in ["", "   "] {
        let root = lh_testkit::tempdir();
        let dir = root.path();
        let refused = run(dir, &["run", "--session", "new", "--prompt", prompt]);

        // A prompt with nothing to send is usage (2), not a failure (1), and
        // the reason says which part of the command line is wrong.
        assert_eq!(refused.status.code(), Some(2), "{prompt:?}");
        assert_eq!(text(&refused), "", "{prompt:?}");
        let said = error(&refused);
        assert!(
            said.starts_with("lh: InvalidInvocation: --prompt is blank\n"),
            "{said}"
        );
        assert!(said.contains("usage: lh run "), "{said}");
        assert!(!dir.join("state/lh").exists(), "{prompt:?}");
    }
}
