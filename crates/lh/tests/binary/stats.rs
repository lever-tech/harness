//! `lh stats` over logs a session wrote: a price in the class it came in, the
//! same figures in JSON, a line an attempt in JSONL, and a page too narrow to
//! hold the table. The state is crafted, so what the numbers are is known
//! before the binary is asked.
use lh_core::time::Wall;
use lh_core::{
    model::{CacheTtl, Wire},
    record::{Attempt, Frame, Purpose},
    time::Stretch,
    usage::Usage,
};
use lh_session::record::{Header, Record, VERSION};
use lh_testkit::{tempdir, write};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    path::{Path, PathBuf},
    process::Stdio,
};

/// The endpoint of the provider that bills by the token, and the one of the
/// provider that does not.
const METERED: &str = "https://api.anthropic.com/v1/messages";
const PLAN: &str = "https://opencode.ai/zen/v1/chat/completions";
/// An endpoint the configuration does not name at all.
const NAMELESS: &str = "https://example.invalid/v1/chat/completions";
/// Two endpoints that serve one model id, and bill differently.
const TWIN_PLAN: &str = "https://plan.invalid/v1/chat/completions";
const TWIN_METERED: &str = "https://tokens.invalid/v1/chat/completions";
/// An endpoint whose model is written in place in a profile.
const IN_PLACE: &str = "https://in-place.invalid/v1/chat/completions";

fn frame(model: &str, endpoint: &str, wire: Wire, ttl: Option<CacheTtl>) -> Record {
    Record::Frame(Frame {
        endpoint: endpoint.into(),
        wire,
        dialect: Default::default(),
        model: model.into(),
        max_tokens: None,
        instructions: String::new(),
        tools: Vec::new(),
        extra_body: None,
        cache_ttl: ttl,
    })
}

fn header() -> Record {
    Record::Session(Header {
        version: VERSION,
        shells: Vec::new(),
        directory: "/".into(),
        created_ms: Wall::from_millis(1),
    })
}

/// One exchange, priced the way `cost` says and estimated at `estimate`.
fn attempt(prompt: u64, completion: u64, cost: Option<f64>, estimate: Option<f64>) -> Record {
    Record::Attempt(Attempt {
        purpose: Purpose::Reply,
        attempt: 1,
        http_status: 200,
        error: None,
        detail: None,
        at: None,
        bytes: 0,
        ms: 1_000,
        retry_ms: None,
        output_ms: Some(Stretch::at(200).through(900)),
        answer_ms: Some(Stretch::at(300).through(900)),
        usage: Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_tokens: Some(0),
            cache_write_tokens: Some(0),
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: cost,
        }),
        timings: None,
        body_sha256: "0".repeat(16),
        unsent_thinking: 0,
        cost_usd_estimate: estimate,
        cold_usd_estimate: None,
        ended_unix_ms: Some(Wall::from_millis(1_000)),
    })
}

/// The log of the session `id`, one record a line, as the daemon writes it.
fn log(state: &Path, id: &str, records: &[Record]) {
    let dir = state.join("sessions").join(id);

    fs::create_dir_all(&dir).unwrap();
    let lines: Vec<String> = (records.iter())
        .map(|record| serde_json::to_string(record).unwrap())
        .collect();
    fs::write(dir.join(lh_daemon::log::NAME), lines.join("\n") + "\n").unwrap();
}

/// What the configuration says the two endpoints charge: one by the token,
/// the other not at all.
fn config(root: &Path) -> PathBuf {
    let path = root.join("config.json");

    write(
        &path,
        json!({
            "providers": {
                "anthropic": { "endpoint": METERED },
                "opencode": { "endpoint": PLAN, "billing": "plan" },
            },
            "models": {
                "opus": { "id": "claude-opus", "provider": "providers/anthropic" },
                "zen": { "id": "opencode-zen", "provider": "providers/opencode" },
            },
        }),
    );
    path
}

/// A state directory of three sessions: one metered provider that priced one
/// exchange, estimated another, and priced neither of the rest; one plan; and
/// one endpoint the configuration no longer names.
fn state(root: &Path) -> PathBuf {
    let state = root.join("state/lh");

    log(
        &state,
        "metered",
        &[
            header(),
            frame(
                "claude-opus",
                METERED,
                Wire::AnthropicMessages,
                Some(CacheTtl::OneHour),
            ),
            // The provider's own price.
            attempt(10_000, 100, Some(0.25), None),
            // Nobody priced it and local rates did.
            attempt(20_000, 200, None, Some(0.01)),
            // Nobody priced it and no rate could.
            attempt(30_000, 300, None, None),
            // The provider said nothing was charged, with tokens spent.
            attempt(40_000, 400, Some(0.0), None),
        ],
    );
    log(
        &state,
        "plan",
        &[
            header(),
            frame("opencode-zen", PLAN, Wire::ChatCompletions, None),
            attempt(150_000_000, 1_000_000, Some(0.0), None),
        ],
    );
    log(
        &state,
        "nameless",
        &[
            header(),
            frame("some-model", NAMELESS, Wire::ChatCompletions, None),
            attempt(1_000, 10, Some(9.99), None),
        ],
    );
    config(root);
    state
}

/// A state whose two endpoints serve one model id, one as a plan and one by
/// the token, and whose third is written in place in a profile rather than in
/// any `models` map.
fn twin_state(root: &Path) -> PathBuf {
    let state = root.join("state/lh");

    log(
        &state,
        "remote",
        &[
            header(),
            frame("shared-model", TWIN_PLAN, Wire::ChatCompletions, None),
            attempt(100_000, 1_000, None, Some(1.20)),
        ],
    );
    log(
        &state,
        "local",
        &[
            header(),
            frame("shared-model", TWIN_METERED, Wire::ChatCompletions, None),
            attempt(100_000, 1_000, Some(0.10), None),
        ],
    );
    log(
        &state,
        "in-place",
        &[
            header(),
            frame("in-place-model", IN_PLACE, Wire::ChatCompletions, None),
            attempt(50_000, 500, None, Some(0.40)),
        ],
    );
    write(
        &root.join("config.json"),
        json!({
            "providers": {
                "plan": { "endpoint": TWIN_PLAN, "billing": "plan" },
                "tokens": { "endpoint": TWIN_METERED },
            },
            "models": {
                "remote": { "id": "shared-model", "provider": "providers/plan" },
                "local": { "id": "shared-model", "provider": "providers/tokens" },
            },
            // The daemon reads a model written here and in no `models` map;
            // `lh stats` reads the same record.
            "profiles": {
                "in-place": {
                    "model": {
                        "id": "in-place-model",
                        "provider": { "endpoint": IN_PLACE, "billing": "plan" },
                    },
                },
            },
        }),
    );
    state
}

/// The binary run in `root` on the crafted state, as it writes to a pipe.
fn run(root: &Path, args: &[&str]) -> (String, String, i32) {
    let mut command = crate::lh(root);

    command.args([
        "stats",
        "--config",
        "config.json",
        "--state-dir",
        "state/lh",
    ]);
    command.args(args);
    let output = super::command::output(&mut command);
    let code = output.status.code().unwrap_or(-1);

    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
        code,
    )
}

/// The binary run with its output on a terminal `columns` wide: what `lh
/// stats` writes for a page that narrow, read back from the terminal.
fn on_a_terminal(root: &Path, columns: u16) -> String {
    let (mut master, mut slave): (RawFd, RawFd) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 40,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: two descriptor outputs and a winsize this call reads once; it
    // owns both descriptors it returns.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    assert_eq!(opened, 0);
    // SAFETY: a successful openpty returned two fresh descriptors.
    let (mut master, slave) =
        unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
    // SAFETY: a live descriptor this call owns; F_SETFD takes integer flags.
    let cloexec = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    assert_eq!(cloexec, 0);
    let mut command = crate::lh(root);

    command
        .args([
            "stats",
            "--config",
            "config.json",
            "--state-dir",
            "state/lh",
        ])
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::null());
    let mut child = crate::forked(&mut command);
    // The child holds the terminal now: a copy of the slave left open here,
    // in the command's stdio or beside it, would leave the master reading
    // forever, waiting for a write side that never closes.
    drop(command);
    drop(slave);

    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];

    loop {
        match master.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                assert!(bytes.len() + count <= 1024 * 1024, "unbounded tty output");
                bytes.extend_from_slice(&chunk[..count]);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    || error.raw_os_error() == Some(libc::EIO) =>
            {
                break;
            }
            Err(error) => panic!("tty read: {error}"),
        }
    }
    assert!(child.wait().unwrap().success(), "stats on a terminal");

    String::from_utf8(bytes).unwrap()
}

#[test]
fn each_price_is_said_in_the_class_it_came_in() {
    let root = tempdir();
    state(root.path());
    let (out, err, code) = run(root.path(), &[]);

    assert_eq!(code, 0, "{err}");
    // A row that wrapped is read as one sentence: the page breaks lines at
    // word boundaries, not at the ends of rows.
    let page: String = out.split_whitespace().collect::<Vec<_>>().join(" ");

    // Six attempts of three sessions: two prices the provider gave, one a
    // local rate stood in for, and two nobody priced. A zero on a metered
    // provider is one of those: it says it charges by the token and then
    // charges nothing, which is not a price anyone can add up.
    assert!(page.contains("cost $10.25 · 2 unknown"), "{out}");
    // A plan is counted in tokens and never in dollars. The reported sum is
    // the metered endpoint's quarter and the nameless endpoint's own price:
    // the plan's zero adds nothing to it.
    assert!(
        page.contains("plan 1 attempt · 151.00M tokens (not billed per token)"),
        "{out}"
    );
    assert!(page.contains("$9.99"), "{out}");
    assert!(!page.contains("est."), "{out}");
    assert!(!out.contains('~'), "{out}");
    // The endpoint the file no longer names is said, rather than silently
    // read as a metered one.
    assert!(
        page.contains("1 attempt whose provider the configuration no longer names"),
        "{out}"
    );
    assert!(page.contains("a plan's dollars would be fiction"), "{out}");
    // No figure is a bound any more: nothing is estimated away behind one.
    assert!(!out.contains('≥'), "{out}");
}

#[test]
fn the_json_keeps_the_classes_apart() {
    let root = tempdir();
    state(root.path());
    let (out, err, code) = run(root.path(), &["--json"]);

    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let summary = &report["summary"];

    assert_eq!(summary["cost"], "$10.24");
    assert_eq!(summary["estimated_cost"], "$0.01");
    assert_eq!(summary["reported"], 2, "{summary}");
    assert_eq!(summary["included"], 1, "{summary}");
    assert_eq!(summary["estimated"], 1, "{summary}");
    assert_eq!(summary["unknown"], 2, "{summary}");
    assert_eq!(summary["plan_attempts"], 1, "{summary}");
    assert_eq!(summary["plan_tokens"], 151_000_000, "{summary}");
    assert_eq!(summary["unmapped"], 1, "{summary}");
    // The exact sum is its own field, so nothing reads an estimate as one.
    assert!(!out.contains('≥'), "{out}");

    let buckets = report["buckets"].as_array().unwrap();
    let plan = buckets.iter().find(|b| b["key"] == "opencode-zen").unwrap();

    assert_eq!(plan["cost"], Value::Null, "{plan}");
    assert_eq!(plan["plan_attempts"], 1, "{plan}");
}

#[test]
fn a_put_away_root_is_left_out_only_when_active_only_says_so() {
    let root = tempdir();
    let state = state(root.path());
    // The plan's session is put away: its root carries the marker.
    fs::write(state.join("sessions/plan/archived"), "").unwrap();

    // Put away, it is counted by default, as any session is.
    let (out, err, code) = run(root.path(), &["--json"]);
    assert_eq!(code, 0, "{err}");
    let summary: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(summary["summary"]["plan_attempts"], 1, "{out}");
    assert_eq!(summary["summary"]["plan_tokens"], 151_000_000, "{out}");

    // `--active-only` leaves it out, and keeps the sessions not put away.
    let (out, err, code) = run(root.path(), &["--json", "--active-only"]);
    assert_eq!(code, 0, "{err}");
    let summary: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(summary["summary"]["plan_attempts"], 0, "{out}");
    assert_eq!(summary["summary"]["plan_tokens"], 0, "{out}");
    assert_eq!(summary["summary"]["reported"], 2, "{out}");
    assert_eq!(summary["summary"]["unmapped"], 1, "{out}");
}

#[test]
fn jsonl_writes_a_line_an_attempt_in_the_class_it_came_in() {
    let root = tempdir();
    state(root.path());
    let (out, err, code) = run(root.path(), &["--jsonl"]);

    assert_eq!(code, 0, "{err}");
    let rows: Vec<Value> = (out.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    assert_eq!(rows.len(), 6, "{out}");
    // The field the report renamed still says which class the attempt is in,
    // under its own name, and the wire keeps its serde spelling.
    let plan = rows.iter().find(|row| row["session_id"] == "plan").unwrap();

    assert_eq!(plan["price"], "included", "{plan}");
    assert_eq!(plan["billing"], "plan", "{plan}");
    assert_eq!(plan["wire"], "chat_completions", "{plan}");
    assert_eq!(plan["request"], 1, "{plan}");
    let metered = rows
        .iter()
        .find(|row| row["session_id"] == "metered")
        .unwrap();

    assert_eq!(metered["price"], "reported", "{metered}");
    assert_eq!(metered["billing"], "metered", "{metered}");
    assert_eq!(metered["wire"], "anthropic_messages", "{metered}");
    // An attempt whose provider the configuration does not name has no
    // billing at all, rather than a guess.
    let nameless = rows
        .iter()
        .find(|row| row["session_id"] == "nameless")
        .unwrap();

    assert_eq!(nameless["billing"], Value::Null, "{nameless}");
    assert_eq!(nameless["price"], "reported", "{nameless}");

    let prices: Vec<&str> = (rows.iter())
        .filter_map(|row| row["price"].as_str())
        .collect();

    for class in ["reported", "included", "estimated", "unknown"] {
        assert!(prices.contains(&class), "{class} in {prices:?}");
    }
}

#[test]
fn one_model_id_on_two_providers_bills_as_each_of_them_says() {
    let root = tempdir();
    twin_state(root.path());
    let (out, err, code) = run(root.path(), &["--jsonl"]);

    assert_eq!(code, 0, "{err}");
    let rows: Vec<Value> = (out.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let billing = |session: &str| {
        let row = rows
            .iter()
            .find(|row| row["session_id"] == session)
            .unwrap();

        (
            row["model"].as_str().unwrap().to_owned(),
            row["provider"].as_str().unwrap().to_owned(),
            row["billing"].clone(),
            row["price"].as_str().unwrap().to_owned(),
        )
    };

    // The same id, two endpoints: one bills by the token and one does not,
    // and neither answer is taken from the other.
    assert_eq!(
        billing("remote"),
        (
            "shared-model".into(),
            "plan.invalid".into(),
            json!("plan"),
            "included".into()
        )
    );
    assert_eq!(
        billing("local"),
        (
            "shared-model".into(),
            "tokens.invalid".into(),
            json!("metered"),
            "reported".into()
        )
    );
    // A model written in place in a profile is read as the daemon reads it.
    assert_eq!(
        billing("in-place"),
        (
            "in-place-model".into(),
            "in-place.invalid".into(),
            json!("plan"),
            "included".into()
        )
    );

    let (out, err, code) = run(root.path(), &["--json", "--group-by", "provider"]);

    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let summary = &report["summary"];

    // Nothing is unmapped, and the plan's share is counted apart from the
    // dollars the metered endpoint spent.
    assert_eq!(summary["unmapped"], 0, "{summary}");
    assert_eq!(summary["plan_attempts"], 2, "{summary}");
    assert_eq!(summary["cost"], "$0.10", "{summary}");
    // A plan is no dollar at all, not even one a local rate guessed at: the
    // estimate written beside its attempt is not money.
    assert_eq!(summary["estimated"], 0, "{summary}");
    assert_eq!(summary["estimated_cost"], Value::Null, "{summary}");
    let plan = report["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|bucket| bucket["key"] == "plan.invalid")
        .unwrap();

    assert_eq!(plan["plan_attempts"], 1, "{plan}");
}

#[test]
fn a_narrow_page_breaks_its_rows_rather_than_its_columns() {
    let root = tempdir();
    state(root.path());
    let out = on_a_terminal(root.path(), 60);

    // Every row of the summary fits the page it was written for.
    for line in out.lines() {
        assert!(line.chars().count() <= 60, "{line:?} in\n{out}");
    }
    // A row too long for the page goes on under its own label.
    assert!(
        out.lines()
            .any(|line| line.starts_with(&" ".repeat(12)) && !line.trim().is_empty()),
        "{out}"
    );
    assert!(out.contains("cost"), "{out}");

    // Narrower than the table: the key column is cut with `…` rather than a
    // row running past the page, and nothing at all goes past it.
    let out = on_a_terminal(root.path(), 40);

    for line in out.lines() {
        assert!(line.chars().count() <= 40, "{line:?} in\n{out}");
    }
    let row = out
        .lines()
        .find(|line| line.contains("$9.99"))
        .expect("the model row is on the page");
    assert!(row.starts_with("some-…"), "{out}");
    assert!(!row.contains("some-model"), "{out}");
}
