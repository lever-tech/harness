//! No private data, services, environment mutation, or wall-clock sleeps.
use super::*;
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs::{self as stdfs, OpenOptions},
    io::{Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const SECRET: &str = "SYNTHETIC_SECRET_NEVER_EXPORT_7391";
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        // macOS /var and /tmp are symlinks; use their real synthetic-test base.
        let base = stdfs::canonicalize(std::env::temp_dir()).unwrap();
        let path = base.join(format!(
            "lh-audit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        stdfs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn log(&self, name: &str, records: &[Value]) -> PathBuf {
        let dir = self.0.join(name);
        stdfs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let bytes = encode(records);
        private_file(&dir.join("conversation.jsonl"), &bytes);
        dir
    }
    fn collect(&self, names: &[&str], lines: &[(&str, usize)]) -> snapshot::Manifest {
        snapshot::collect(
            Some(self.0.clone()),
            &names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            &lines
                .iter()
                .map(|(s, n)| ((*s).to_owned(), *n))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = stdfs::remove_dir_all(&self.0);
    }
}
fn private_file(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}
fn encode(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}
fn base() -> Vec<Value> {
    vec![
        json!({"type":"session","version":lh_host::session::VERSION,"environment":["/bin/sh","-c"],"created_ms":1}),
        json!({"type":"frame","endpoint":format!("http://127.0.0.1:1/{SECRET}"),
            "wire":"chat_completions","model":SECRET,"effort":"high","max_tokens":null,
            "instructions":SECRET,"tools":[],"extra_body":null,"cache_ttl":null}),
    ]
}
fn start(at: u64) -> Value {
    json!({"type":"started","at_ms":at})
}
fn done() -> Value {
    json!({"type":"done","outcome":"completed","error":null,"ms":1000})
}
fn attempt(index: u64, cost: Option<f64>) -> Value {
    json!({"type":"attempt","attempt":index,"http_status":200,"error":null,"bytes":10,"ms":20,
        "retry_ms":null,"output_ms":null,"answer_ms":null,"usage":{"prompt_tokens":10,
        "completion_tokens":2,"cached_tokens":4,"reasoning_tokens":1},"timings":null,
        "body_sha256":"0123456789abcdef","cost_usd_estimate":cost})
}
fn shell(id: &str) -> Value {
    call(id, "shell", json!({"command":SECRET,"description":SECRET}))
}
fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"type":"message","message":{"role":"assistant","content":SECRET,"reasoning":SECRET,
        "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}})
}
fn result(id: &str, status: &str, bytes: usize) -> Value {
    json!({"type":"message","message":{"role":"tool","content":SECRET,"tool_call_id":id,
        "result":{"status":status,"output_bytes":bytes,"elapsed_ms":1500,"error":SECRET,
            "artifact":format!("{SECRET}.txt")}}})
}
fn traced(origin: Value) -> Value {
    json!({"type":"trace","build":{"version":"0.0.0","revision":"a".repeat(40),"dirty":true},
        "cost":{"input_usd_per_million":3.0,"output_usd_per_million":9.0,
            "cache_read_usd_per_million":0.3,"cache_write_usd_per_million":null,
            "above":{"tokens":1000,"input_usd_per_million":6.0,"output_usd_per_million":18.0}},
        "retry_max":2,"idle_timeout_s":60,"command_timeout_s":30,"command_output_bytes":1024,
        "max_running_agents":4,"compact_threshold":1000,"origin":origin})
}
fn one(cost: Option<f64>) -> Vec<Value> {
    let mut records = base();
    records.extend([start(1000), attempt(1, cost), done()]);
    records
}
fn rendered(report: &analyze::Report) -> Vec<u8> {
    snapshot::json(report, REPORT_BYTES).unwrap()
}
fn error_report(records: Vec<Value>) -> Error {
    let t = Temp::new();
    t.log("p", &records);
    let collected = snapshot::collect(Some(t.0.clone()), &["p".into()], &[]);
    match collected {
        Err(e) => e,
        Ok(m) => snapshot::report(&m).unwrap_err(),
    }
}
#[test]
fn lookup_shared_fixture_matches_runtime_and_bounded_reader() {
    let t = Temp::new();
    let fixture: Value = serde_json::from_slice(include_bytes!(
        "../../../../tests/fixtures/session-lookup.json"
    ))
    .unwrap();
    for d in fixture["directories"].as_array().unwrap() {
        stdfs::create_dir_all(t.0.join(d.as_str().unwrap())).unwrap();
    }
    for (link, target) in fixture["symlinks"].as_object().unwrap() {
        symlink(t.0.join(target.as_str().unwrap()), t.0.join(link)).unwrap();
    }
    for case in fixture["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let expected = case["expected"].as_str().map(|p| t.0.join(p));
        assert_eq!(fs::find(&t.0, id, &mut fs::budget()).ok(), expected, "{id}");
        assert_eq!(lh_host::session::id::find(&t.0, id), expected, "{id}");
    }
    for id in ["", ".", "..", "a/..", "a//b", "a\\b", "a\nb"] {
        assert!(!fs::valid_id(id));
    }
}
#[test]
fn xdg_precedence_and_relative_values_match_runtime_rule() {
    assert_eq!(
        fs::state_root(Some("/state".into()), Some("/home".into())).unwrap(),
        Path::new("/state/lh/sessions")
    );
    assert_eq!(
        fs::state_root(Some("relative".into()), Some("/home".into())).unwrap(),
        Path::new("/home/.local/state/lh/sessions")
    );
    assert!(fs::state_root(None, Some("relative".into())).is_err());
}
#[test]
fn reported_estimated_missing_and_retries_are_counted_exactly_once() {
    let t = Temp::new();
    let mut records = base();
    records.push(start(1000));
    let mut reported = attempt(1, Some(100.0));
    reported["usage"]["cost"] = json!(0.25);
    records.push(reported);
    records.push(attempt(1, Some(0.5)));
    records.push(attempt(1, None));
    let mut failed = attempt(1, None);
    failed["error"] = json!("SyntheticFailure");
    failed["usage"] = Value::Null;
    failed["retry_ms"] = json!(300);
    records.push(failed.clone());
    failed["attempt"] = json!(2);
    failed["output_ms"] = json!([1, 2]);
    records.push(failed);
    records.push(attempt(3, Some(0.125)));
    records.push(done());
    t.log("p", &records);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    let m = &report.totals_unique_logs;
    assert_eq!(m.attempts, 6);
    assert_eq!(m.reported_cost_attempts, 1);
    assert_eq!(m.estimated_cost_attempts, 2);
    assert_eq!(m.unknown_cost_attempts, 3);
    assert_eq!(m.known_usd_subtotal, 0.875);
    assert_eq!(m.unaccounted_failed_attempts, 2);
    assert_eq!(m.partial_failed_attempts, 1);
    assert_eq!(m.unknown_usage_attempts, 2);
    assert_eq!(m.prompt_tokens_known_subtotal, 40);
    assert_eq!(m.cached_tokens_known_attempts, 4);
    assert_eq!(report.logs[0].requests.len(), 4);
    assert_eq!(report.logs[0].requests[3].metrics.attempts, 3);
    assert_eq!(report.logs[0].frames[0].metrics.known_usd_subtotal, 0.875);
    assert_eq!(report.logs[0].turns[0].metrics.known_usd_subtotal, 0.875);
}
#[test]
fn missing_cost_is_not_filled_from_traced_rates() {
    let t = Temp::new();
    let mut records = base();
    records.extend([start(0), traced(Value::Null), attempt(1, None), done()]);
    t.log("p", &records);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.totals_unique_logs.unknown_cost_attempts, 1);
    assert_eq!(report.totals_unique_logs.estimated_cost_attempts, 0);
    assert!(
        report.logs[0].turns[0]
            .trace
            .as_ref()
            .unwrap()
            .recorded_rates
            .is_some()
    );
}
#[test]
fn nested_children_and_overlapping_selections_retain_associations_without_double_counting() {
    let t = Temp::new();
    t.log("p", &one(Some(1.0)));
    t.log("p/agents/child", &one(Some(2.0)));
    t.log("p/agents/child/agents/deep", &one(Some(4.0)));
    let m = t.collect(&["p", "p/child", "p"], &[("p", 5), ("p/child", 4)]);
    assert_eq!(m.logs.len(), 3);
    assert_eq!(m.edges.len(), 5);
    let report = snapshot::report(&m).unwrap();
    assert_eq!(report.totals_unique_logs.known_usd_subtotal, 7.0);
    assert_eq!(report.roots[0].metrics.known_usd_subtotal, 7.0);
    assert_eq!(report.roots[1].metrics.known_usd_subtotal, 6.0);
    assert!(report.roots_overlap);
    assert_eq!(report.roots[0].descendants_without_explicit_boundaries, [2]);
}
#[test]
fn default_reports_and_errors_contain_no_content_paths_commands_or_command_hashes() {
    let t = Temp::new();
    let mut records = base();
    let mut trace = traced(Value::Null);
    trace["build"]["version"] = json!(SECRET);
    records.extend([
        start(1000),
        trace,
        shell(SECRET),
        result(SECRET, "timeout", 2_000_000),
        shell("second"),
        result("second", "cancelled", 17),
        attempt(1, Some(0.25)),
        done(),
    ]);
    t.log(SECRET, &records);
    let m = t.collect(&[SECRET], &[]);
    let report = snapshot::report(&m).unwrap();
    for output in [String::from_utf8(rendered(&report)).unwrap(), report.text()] {
        assert!(!output.contains(SECRET));
        assert!(!output.contains(&hash(SECRET.as_bytes())));
        assert!(!output.contains(t.path().to_str().unwrap()));
        assert!(!output.contains("0123456789abcdef"));
    }
    assert_eq!(report.candidates.len(), 2);
    let repeat = report
        .candidates
        .iter()
        .find(|c| c.kind == "repeated_command")
        .unwrap();
    assert_eq!(repeat.evidence.len(), 2);
    assert_eq!(report.totals_unique_logs.tool_failures, 2);
    let e = error_report(vec![
        json!({"type":"session","version":lh_host::session::VERSION,"environment":["/bin/sh","-c"],"created_ms":1}),
        json!({"type":SECRET,"command":SECRET}),
    ]);
    assert!(!e.to_string().contains(SECRET));
    assert_eq!(e.line, Some(2));
    assert!(!format!("{e:?}").contains(SECRET));
}
#[test]
fn flat_trace_origin_disambiguates_reused_call_ids_within_an_interrupted_parent_turn() {
    let t = Temp::new();
    let dispatch = || {
        call(
            SECRET,
            "agent",
            json!({"name":SECRET,"profile":"worker","prompt":SECRET}),
        )
    };
    let policy = || json!({"type":"policy","tool_call_id":SECRET,"agent":"worker","decision":"allow","approval":null});
    let mut parent = base();
    parent.extend([
        start(1),
        start(2),
        json!({"type":"message","message":{"role":"user","content":SECRET}}),
        dispatch(),
        policy(),
        result(SECRET, "exited", 1),
        json!({"type":"edit","messages":[0,1]}),
        dispatch(),
        policy(),
    ]);
    let parent_bytes = encode(&parent).len();
    parent.extend([result(SECRET, "exited", 1), done()]);
    t.log("p", &parent);
    let mut child = base();
    child.extend([
        start(3),
        traced(json!({"turn":2,"tool_call_id":SECRET,"parent_bytes":parent_bytes})),
        done(),
    ]);
    t.log("p/agents/child", &child);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    let origin = report.logs[1].turns[0]
        .trace
        .as_ref()
        .unwrap()
        .origin
        .as_ref()
        .unwrap();
    assert_eq!(origin.parent_turn, 2);
    assert_eq!(origin.parent_bytes, parent_bytes as u64);
    assert_eq!(origin.matched_parent_log, Some(0));
    assert_eq!(origin.matched_parent_tool, Some(1));
    assert_eq!(report.logs[0].unterminated_turns, 1);
    assert!(
        !String::from_utf8(rendered(&report))
            .unwrap()
            .contains(SECRET)
    );
}
#[test]
fn compaction_edits_and_frame_changes_do_not_recount_old_attempts_or_tools() {
    let t = Temp::new();
    let mut records = base();
    records.push(start(1000));
    records.push(
        json!({"type":"message","message":{"role":"user","content":SECRET,"prompt":"compact"}}),
    );
    records.push(attempt(1, Some(0.5)));
    records.push(json!({"type":"edit","messages":[0,{"role":"assistant","content":SECRET}]}));
    let mut frame = base()[1].clone();
    frame["effort"] = json!("low");
    records.push(frame);
    records.push(json!({"type":"settings","name":SECRET,"profile":SECRET,"effort":null}));
    records.extend([attempt(1, Some(1.0)), done()]);
    t.log("p", &records);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.totals_unique_logs.attempts, 2);
    assert_eq!(report.totals_unique_logs.known_usd_subtotal, 1.5);
    assert_eq!(report.logs[0].requests[0].purpose, "compaction_inferred");
    assert_eq!(report.logs[0].requests[1].purpose, "answer_inferred");
    assert_eq!(report.logs[0].frames[0].metrics.known_usd_subtotal, 0.5);
    assert_eq!(report.logs[0].frames[1].metrics.known_usd_subtotal, 1.0);
}
#[test]
fn append_torn_tail_open_turns_and_frozen_reruns_are_deterministic() {
    let t = Temp::new();
    let mut records = base();
    records.extend([start(1000), attempt(1, Some(0.5))]);
    let dir = t.log("p", &records);
    let path = dir.join("conversation.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"sensitive_partial")
        .unwrap();
    let m = t.collect(&["p"], &[]);
    let before = snapshot::report(&m).unwrap();
    assert_eq!(before.logs[0].partial_tail_bytes_observed, 19);
    assert_eq!(before.logs[0].unterminated_turns, 1);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"more bytes\n")
        .unwrap();
    let after = snapshot::report(&m).unwrap();
    assert_eq!(rendered(&before), rendered(&after));
    assert_eq!(before.text(), after.text());
    assert_eq!(before.logs[0].cutoff_lines, 4);
}
#[test]
fn changed_prefix_truncation_and_replacement_fail_even_with_old_descriptor() {
    let t = Temp::new();
    let dir = t.log("p", &one(Some(1.0)));
    let path = dir.join("conversation.jsonl");
    let m = t.collect(&["p"], &[]);
    let original = stdfs::read(&path).unwrap();
    let mut held = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    held.seek(SeekFrom::Start(0)).unwrap();
    held.write_all(b"!").unwrap();
    assert_eq!(snapshot::report(&m).unwrap_err().code, "PrefixChanged");
    held.set_len(0).unwrap();
    assert_eq!(snapshot::report(&m).unwrap_err().code, "PrefixChanged");
    stdfs::rename(&path, dir.join("old")).unwrap();
    private_file(&path, b"replacement\n");
    assert_eq!(snapshot::report(&m).unwrap_err().code, "PrefixChanged");
    stdfs::remove_file(&path).unwrap();
    private_file(&path, &original);
    // Content-identical copies are accepted by report, unlike collection identity checks.
    assert!(snapshot::report(&m).is_ok());
    stdfs::remove_file(&path).unwrap();
    symlink(dir.join("old"), &path).unwrap();
    assert!(snapshot::report(&m).is_err());
}
#[test]
fn read_only_copy_with_relocated_locators_produces_identical_reports() {
    let t = Temp::new();
    let mut parent = one(Some(0.5));
    parent.push(json!({"type":"child","name":SECRET,"profile":"worker"}));
    let original = t.log("p", &parent);
    t.log(&format!("p/agents/{SECRET}"), &one(Some(0.25)));
    let mut m = t.collect(&["p"], &[]);
    let before = snapshot::report(&m).unwrap();
    assert!(before.logs[0].missing_recorded_children.is_empty());
    let mut copies = Vec::new();
    for (index, log) in m.logs.iter_mut().enumerate() {
        let bytes = stdfs::read(&log.sources[0].path).unwrap();
        let dir = t.path().join(format!("flat-log-{index}"));
        stdfs::create_dir(&dir).unwrap();
        private_file(&dir.join("conversation.jsonl"), &bytes);
        stdfs::set_permissions(
            dir.join("conversation.jsonl"),
            stdfs::Permissions::from_mode(0o400),
        )
        .unwrap();
        stdfs::set_permissions(&dir, stdfs::Permissions::from_mode(0o500)).unwrap();
        log.sources[0].path = dir.join("conversation.jsonl");
        copies.push(dir);
    }
    stdfs::remove_dir_all(original).unwrap();
    let after = snapshot::report(&m).unwrap();
    assert_eq!(rendered(&before), rendered(&after));
    assert_eq!(before.text(), after.text());
    assert!(
        !String::from_utf8(rendered(&after))
            .unwrap()
            .contains(SECRET)
    );
    for copy in copies {
        stdfs::set_permissions(copy, stdfs::Permissions::from_mode(0o700)).unwrap();
    }
}
#[test]
fn invalid_versions_records_duplicate_keys_bad_numbers_and_unknown_fields_are_bounded_errors() {
    for version in [
        8,
        lh_host::session::VERSION - 1,
        lh_host::session::VERSION + 1,
    ] {
        let mut r = one(None);
        r[0]["version"] = json!(version);
        assert_eq!(error_report(r).code, "UnsupportedVersion");
    }
    let current = one(None);
    let t = Temp::new();
    t.log("p", &current);
    assert!(snapshot::report(&t.collect(&["p"], &[])).is_ok());
    for bad in [
        json!({"type":"unknown","secret":SECRET}),
        json!({"type":"attempt","attempt":SECRET}),
        {
            let mut a = attempt(1, Some(-1.0));
            a["usage"] = Value::Null;
            a
        },
        {
            let mut a = attempt(1, None);
            a["attempt"] = json!(0);
            a
        },
        {
            let mut a = attempt(1, None);
            a["usage"]["cached_tokens"] = json!(100);
            a
        },
        {
            let mut a = attempt(1, None);
            a["unknown"] = json!(SECRET);
            a
        },
        {
            let mut a = traced(Value::Null);
            a["retry_max"] = json!(17);
            a
        },
    ] {
        let mut r = base();
        r.extend([start(1), bad]);
        let e = error_report(r);
        assert!(e.line.is_some());
        assert!(!e.to_string().contains(SECRET));
    }
    let t = Temp::new();
    let dir = t.log("p", &base());
    OpenOptions::new()
        .append(true)
        .open(dir.join("conversation.jsonl"))
        .unwrap()
        .write_all(b"{\"type\":\"started\",\"at_ms\":1,\"at_ms\":2}\n")
        .unwrap();
    assert_eq!(
        snapshot::report(&t.collect(&["p"], &[])).unwrap_err().code,
        "InvalidJson"
    );
}
#[test]
fn bounds_cover_file_record_lines_batch_tree_rows_manifest_and_cli() {
    let t = Temp::new();
    let dir = t.log("p", &base());
    let file = dir.join("conversation.jsonl");
    OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(FILE_BYTES as u64 + 1)
        .unwrap();
    assert_eq!(
        snapshot::collect(Some(t.0.clone()), &["p".into()], &[])
            .unwrap_err()
            .code,
        "FileLimit"
    );
    stdfs::remove_file(&file).unwrap();
    private_file(&file, &vec![b'x'; RECORD_BYTES + 1]);
    assert_eq!(
        snapshot::collect(Some(t.0.clone()), &["p".into()], &[])
            .unwrap_err()
            .code,
        "RecordLimit"
    );
    stdfs::remove_file(&file).unwrap();
    private_file(&file, &vec![b'\n'; RECORDS + 1]);
    assert_eq!(
        snapshot::collect(Some(t.0.clone()), &["p".into()], &[])
            .unwrap_err()
            .code,
        "RecordCountLimit"
    );
    assert_eq!(
        fs::Dir::open(t.path())
            .unwrap()
            .entries(&mut 0)
            .unwrap_err()
            .code,
        "DirectoryLimit"
    );
    assert!(snapshot::json(&vec![1; 20], 10).is_err());
    assert!(
        cli(vec![
            "snapshot".into(),
            "--output".into(),
            "o".into(),
            "--lines".into(),
            "p=0".into(),
            "p".into()
        ])
        .is_err()
    );
    let t = Temp::new();
    t.log("p", &base());
    let mut name = String::from("p");
    for _ in 0..DEPTH + 1 {
        name.push_str("/agents/c");
        t.log(&name, &base());
    }
    let m = t.collect(&["p"], &[]);
    assert_eq!(m.logs.len(), DEPTH + 1);
    assert_eq!(m.incomplete_discovery[0].code, "depth_limit");
    let mut invalid = m.clone();
    invalid.logs[0].observed_bytes = FILE_BYTES + 1;
    assert_eq!(
        snapshot::report(&invalid).unwrap_err().code,
        "InvalidManifest"
    );
    let mut invalid = m.clone();
    for log in &mut invalid.logs {
        log.observed_bytes = FILE_BYTES;
    }
    assert_eq!(snapshot::report(&invalid).unwrap_err().code, "BatchLimit");
    let mut invalid = m.clone();
    invalid.logs[0].cutoff_lines = RECORDS + 1;
    assert_eq!(
        snapshot::report(&invalid).unwrap_err().code,
        "InvalidManifest"
    );
    let mut invalid = m.clone();
    invalid.logs.resize(LOGS + 1, m.logs[0].clone());
    assert_eq!(
        snapshot::report(&invalid).unwrap_err().code,
        "ManifestLimit"
    );
    let mut invalid = m;
    invalid.options.report_rows -= 1;
    assert_eq!(
        snapshot::report(&invalid).unwrap_err().code,
        "RecipeOrOptionsMismatch"
    );
}
#[test]
fn symlink_components_files_hardlinks_and_fifo_are_refused_and_discovery_is_disclosed() {
    let t = Temp::new();
    let dir = t.log("p", &one(None));
    symlink(&dir, t.0.join("alias")).unwrap();
    assert!(fs::Dir::open(&t.0.join("alias")).is_err());
    assert!(fs::Dir::open(&t.0.join("alias/..")).is_err());
    let agents = dir.join("agents");
    stdfs::create_dir(&agents).unwrap();
    symlink(&dir, agents.join("linked")).unwrap();
    let m = t.collect(&["p"], &[]);
    assert_eq!(m.logs.len(), 1);
    assert_eq!(m.incomplete_discovery[0].code, "child_unavailable");
    stdfs::hard_link(dir.join("conversation.jsonl"), t.0.join("hardlink")).unwrap();
    assert!(fs::open_file(&dir.join("conversation.jsonl")).is_err());
    stdfs::remove_file(t.0.join("hardlink")).unwrap();
    let fifo = dir.join("fifo");
    let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: valid NUL terminated test path; mkfifo creates only a synthetic FIFO.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(
        fs::Dir::open(&dir)
            .unwrap()
            .file(OsStr::new("fifo"))
            .is_err()
    );
    stdfs::set_permissions(
        dir.join("conversation.jsonl"),
        stdfs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(fs::open_file(&dir.join("conversation.jsonl")).is_err());
}
#[test]
fn outputs_are_private_new_contained_and_deterministic_without_raw_copies() {
    let t = Temp::new();
    let dir = t.log("p", &one(Some(0.5)));
    let m = t.collect(&["p"], &[]);
    let report = snapshot::report(&m).unwrap();
    let output = t.0.join("audit");
    let destination = snapshot::validate_output(&m, &report, &output).unwrap();
    snapshot::write(destination, Some(&m), &report).unwrap();
    assert_eq!(
        stdfs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for name in ["manifest.json", "report.json", "report.txt"] {
        assert_eq!(
            stdfs::metadata(output.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert_eq!(stdfs::read_dir(&output).unwrap().count(), 3);
    assert!(
        snapshot::write(
            snapshot::validate_output(&m, &report, &output).unwrap(),
            Some(&m),
            &report
        )
        .is_err()
    );
    assert!(snapshot::validate_output(&m, &report, &dir.join("audit")).is_err());
    let pinned = snapshot::load(&output.join("manifest.json")).unwrap();
    let replay = snapshot::report(&pinned).unwrap();
    assert_eq!(
        stdfs::read(output.join("report.json")).unwrap(),
        rendered(&replay)
    );
    assert_eq!(
        stdfs::read_to_string(output.join("report.txt")).unwrap(),
        replay.text()
    );
    let mut mismatch = pinned;
    mismatch.recipe_sha256 = "a".repeat(64);
    assert_eq!(
        snapshot::report(&mismatch).unwrap_err().code,
        "RecipeOrOptionsMismatch"
    );
}
#[test]
fn explicit_paths_boundaries_and_cli_grammar_are_unambiguous() {
    let t = Temp::new();
    let dir = t.log("p", &one(Some(1.0)));
    assert_eq!(
        fs::resolve(
            Path::new("/nonexistent"),
            dir.to_str().unwrap(),
            &mut fs::budget()
        )
        .unwrap(),
        dir
    );
    assert_eq!(
        fs::resolve(
            t.path(),
            dir.join("conversation.jsonl").to_str().unwrap(),
            &mut fs::budget()
        )
        .unwrap(),
        dir
    );
    assert!(snapshot::collect(Some(t.0.clone()), &["p".into()], &[("p".into(), 6)]).is_err());
    assert!(
        snapshot::collect(
            Some(t.0.clone()),
            &["p".into()],
            &[("p".into(), 4), ("p".into(), 5)]
        )
        .is_err()
    );
    let m = t.collect(&["p"], &[("p", 4)]);
    assert_eq!(m.logs[0].cutoff_lines, 4);
    assert_eq!(snapshot::report(&m).unwrap().logs[0].unterminated_turns, 1);
    assert!(matches!(cli(vec!["--help".into()]).unwrap(), Command::Help));
    assert!(matches!(
        cli(vec!["report".into(), "--manifest".into(), "m".into()]).unwrap(),
        Command::Report { output: None, .. }
    ));
    assert!(matches!(
        cli(vec![
            "snapshot".into(),
            "--output".into(),
            "o".into(),
            "--".into(),
            "--session".into()
        ])
        .unwrap(),
        Command::Snapshot { .. }
    ));
}

#[test]
fn same_content_replacement_is_rejected_by_collection_identity_and_symlinked_agents_are_disclosed()
{
    let t = Temp::new();
    let dir = t.log("p", &one(Some(1.0)));
    let m = t.collect(&["p"], &[]);
    let path = dir.join("conversation.jsonl");
    stdfs::rename(&path, dir.join("old")).unwrap();
    private_file(&path, &encode(&one(Some(1.0))));
    assert_eq!(
        snapshot::verify(&m.logs[0], true).unwrap_err().code,
        "SourceReplaced"
    );
    assert!(snapshot::report(&m).is_ok());
    symlink(t.path(), dir.join("agents")).unwrap();
    let m = t.collect(&["p"], &[]);
    assert_eq!(m.incomplete_discovery[0].code, "agents_unavailable");
}
#[test]
fn resumed_results_belong_to_original_call_and_ids_can_be_reused_after_edit() {
    let t = Temp::new();
    let mut records = base();
    records.extend([
        start(1000),
        shell("same"),
        start(2000),
        result("same", "interrupted", 0),
        json!({"type":"edit","messages":[0]}),
        shell("same"),
        result("same", "exited", 1),
        done(),
    ]);
    t.log("p", &records);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.logs[0].turns[0].metrics.tool_results, 1);
    assert_eq!(report.logs[0].turns[1].metrics.tool_results, 1);
    assert_eq!(report.logs[0].tools.len(), 2);
}
#[test]
fn numerical_overflow_ambiguous_retry_sequences_and_missing_roots_are_explicit() {
    let mut records = base();
    records.push(start(0));
    let mut a = attempt(1, None);
    a["usage"]["prompt_tokens"] = json!(u64::MAX);
    records.extend([a, attempt(1, None)]);
    assert_eq!(error_report(records).code, "NumericOverflow");
    let t = Temp::new();
    let mut records = base();
    records.extend([start(0), attempt(2, None), attempt(4, None), done()]);
    t.log("p", &records);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.logs[0].requests[0].grouping, "ambiguous");
    assert_eq!(
        fs::resolve(Path::new(""), "p", &mut fs::budget())
            .unwrap_err()
            .code,
        "StatePathUnavailable"
    );
}
#[test]
fn actual_log_count_report_rows_and_manifest_byte_limits_fail_closed() {
    let t = Temp::new();
    t.log("p", &base());
    for n in 0..LOGS {
        t.log(&format!("p/agents/c{n:03}"), &base());
    }
    assert_eq!(
        snapshot::collect(Some(t.0.clone()), &["p".into()], &[])
            .unwrap_err()
            .code,
        "LogCountLimit"
    );
    let t = Temp::new();
    let mut records = base();
    records.push(start(0));
    for n in 0..(ROWS / 16 + 1) {
        let calls: Vec<_> = (0..16)
            .map(|i| {
                json!({"id":format!("call-{n}-{i}"),"type":"function",
            "function":{"name":"shell","arguments":"{}"}})
            })
            .collect();
        records.push(json!({"type":"message","message":{"role":"assistant","tool_calls":calls}}));
    }
    t.log("p", &records);
    assert_eq!(
        snapshot::report(&t.collect(&["p"], &[])).unwrap_err().code,
        "ReportRowLimit"
    );
    let path = t.0.join("manifest.json");
    private_file(&path, b"");
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(MANIFEST_BYTES as u64 + 1)
        .unwrap();
    assert_eq!(snapshot::load(&path).unwrap_err().code, "FileLimit");
    assert_eq!(
        snapshot::collect(Some(t.0.clone()), &vec!["p".into(); ROOTS + 1], &[])
            .unwrap_err()
            .code,
        "SelectionLimit"
    );
}

#[test]
fn output_creation_retains_the_validated_parent_and_rechecks_ancestry() {
    let t = Temp::new();
    let source = t.log("source", &one(Some(0.5)));
    let m = t.collect(&["source"], &[]);
    let report = snapshot::report(&m).unwrap();
    let parent = t.path().join("destination");
    stdfs::create_dir(&parent).unwrap();
    let destination = snapshot::validate_output(&m, &report, &parent.join("new")).unwrap();
    let aside = t.path().join("aside");
    stdfs::rename(&parent, &aside).unwrap();
    stdfs::rename(&source, &parent).unwrap();
    snapshot::write(destination, Some(&m), &report).unwrap();
    assert!(aside.join("new/report.json").exists());
    assert!(
        !parent.join("new").exists(),
        "never write into a replacement source inode"
    );

    let m = t.collect(&["destination"], &[]);
    let outside = t.path().join("outside");
    stdfs::create_dir(&outside).unwrap();
    let destination = snapshot::validate_output(&m, &report, &outside.join("new")).unwrap();
    stdfs::rename(&outside, parent.join("moved-inside")).unwrap();
    assert_eq!(
        snapshot::write(destination, Some(&m), &report)
            .unwrap_err()
            .code,
        "OutputInsideSession"
    );
    assert!(!parent.join("moved-inside/new").exists());
}

#[test]
fn recorded_missing_children_are_disclosed_without_following_references_or_printing_names() {
    let t = Temp::new();
    let mut parent = one(Some(0.5));
    parent.push(json!({"type":"child","name":SECRET,"profile":"worker"}));
    t.log("p", &parent);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.logs[0].missing_recorded_children.len(), 1);
    assert_eq!(
        report.logs[0].missing_recorded_children[0].first_line,
        parent.len()
    );
    assert!(
        report
            .incomplete_discovery
            .iter()
            .any(|d| d.code == "recorded_children_missing")
    );
    assert!(
        !String::from_utf8(rendered(&report))
            .unwrap()
            .contains(SECRET)
    );
    t.log(&format!("p/agents/{SECRET}"), &base());
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert!(report.logs[0].missing_recorded_children.is_empty());
}

#[test]
fn batch_lookup_enumerates_a_directory_once_across_ids_and_boundaries() {
    let t = Temp::new();
    for n in 0..1000 {
        stdfs::create_dir(t.path().join(format!("s{n:03}"))).unwrap();
    }
    let mut lookup = fs::budget();
    for n in 0..64 {
        assert!(fs::find(t.path(), &format!("s{n:03}"), &mut lookup).is_ok());
        assert!(fs::find(t.path(), &format!("S{n:03}"), &mut lookup).is_ok());
    }
    // A cached enumeration does not consume another directory-entry budget.
    assert_eq!(
        lookup
            .list(&fs::Dir::open(t.path()).unwrap())
            .unwrap()
            .len(),
        1000
    );
}

#[test]
fn mixed_historical_clock_origins_are_not_used_to_invent_elapsed_time() {
    let t = Temp::new();
    let mut records = base();
    let mut first = done();
    first["ms"] = json!(2000);
    let mut second = done();
    second["ms"] = json!(4000);
    records.extend([start(1000), first, start(13000), second]);
    t.log("old", &records);
    let report = snapshot::report(&t.collect(&["old"], &[])).unwrap();
    assert!(report.logs[0].observed_elapsed_seconds.is_none());
    assert!(report.logs[0].elapsed_incomplete);
    assert!(report.text().contains("elapsed unknown"));
    assert!(!report.text().contains("Some("));
    records[3]["at_ms"] = json!(2000);
    records[5]["at_ms"] = json!(14000);
    t.log("new", &records);
    let report = snapshot::report(&t.collect(&["new"], &[])).unwrap();
    assert_eq!(report.logs[0].observed_elapsed_seconds, Some(13.0));
    assert!(!report.logs[0].elapsed_incomplete);
}

#[test]
fn nested_unknown_usage_and_invalid_origin_boundaries_use_canonical_validation() {
    let mut records = one(Some(0.5));
    records[3]["usage"]["unexpected"] = json!(SECRET);
    assert_eq!(error_report(records).code, "InvalidRecord");
    let mut records = base();
    records.extend([
        start(1),
        traced(json!({"turn":1,"tool_call_id":"call","parent_bytes":0})),
        done(),
    ]);
    assert_eq!(error_report(records).code, "InvalidTrace");
}

#[test]
fn recipe_inputs_cover_the_shared_source_tree() {
    let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let declared: std::collections::BTreeSet<_> =
        RECIPE_INPUTS.iter().map(|(path, _)| *path).collect();
    let mut directories = vec![
        root.join("src"),
        root.join("crates/lh-host/src"),
        root.join("crates/lh-host/examples/session_audit"),
    ];
    let mut entries = 0;
    while let Some(directory) = directories.pop() {
        for entry in stdfs::read_dir(directory).unwrap() {
            entries += 1;
            assert!(entries <= ENTRIES);
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink());
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_file() {
                let path = entry.path();
                let path = path.strip_prefix(root).unwrap().to_str().unwrap();
                assert!(
                    declared.contains(path),
                    "add new source to RECIPE_INPUTS: {path}"
                );
            }
        }
    }
}

#[test]
fn many_unresolved_origins_use_the_index_without_inventing_matches() {
    let t = Temp::new();
    let mut parent = base();
    parent.push(start(1));
    for n in 0..2000 {
        let id = format!("dispatch-{n}");
        parent.push(call(
            &id,
            "agent",
            json!({"name":"child","profile":"worker","prompt":SECRET}),
        ));
        parent.push(json!({"type":"policy","tool_call_id":id,"agent":"worker","decision":"allow","approval":null}));
    }
    t.log("p", &parent);
    let mut child = base();
    for n in 0..1000 {
        child.extend([
            start(n),
            traced(json!({"turn":1,"tool_call_id":"not-a-dispatch","parent_bytes":1})),
        ]);
    }
    t.log("p/agents/child", &child);
    let report = snapshot::report(&t.collect(&["p"], &[])).unwrap();
    assert_eq!(report.logs[1].turns.len(), 1000);
    assert!(report.logs[1].turns.iter().all(|turn| {
        turn.trace
            .as_ref()
            .unwrap()
            .origin
            .as_ref()
            .unwrap()
            .matched_parent_log
            .is_none()
    }));
}

#[test]
fn maximum_pinned_batch_fits_the_cli_argument_bound() {
    let mut args = vec![
        "snapshot".into(),
        "--output".into(),
        "/synthetic/new-output".into(),
        "--sessions-root".into(),
        "/synthetic/sessions".into(),
    ];
    for root in 0..ROOTS {
        for id in [format!("p{root}"), format!("p{root}/review")] {
            args.extend(["--lines".into(), format!("{id}=5")]);
        }
    }
    args.extend((0..ROOTS).map(|root| format!("p{root}")));
    match cli(args).unwrap() {
        Command::Snapshot { lines, inputs, .. } => {
            assert_eq!(lines.len(), LOGS);
            assert_eq!(inputs.len(), ROOTS);
        }
        _ => panic!("expected snapshot"),
    }
}

#[test]
fn output_excludes_the_directories_bound_to_reads_even_after_sources_are_renamed() {
    let t = Temp::new();
    let source = t.log("source", &one(Some(0.5)));
    let m = t.collect(&["source"], &[]);
    let report = snapshot::report(&m).unwrap();
    let parent = t.path().join("destination");
    stdfs::create_dir(&parent).unwrap();
    stdfs::rename(&parent, t.path().join("aside")).unwrap();
    stdfs::rename(&source, &parent).unwrap();
    stdfs::create_dir(&source).unwrap();
    assert_eq!(
        snapshot::validate_output(&m, &report, &parent.join("new"))
            .err()
            .unwrap()
            .code,
        "OutputInsideSession"
    );
    assert!(!parent.join("new").exists());
}

#[test]
fn alias_prefixes_hash_once_per_physical_identity_and_each_copy_is_checked() {
    let t = Temp::new();
    let dir = t.log("p", &one(Some(0.5)));
    let mut inputs = Vec::new();
    for n in 0..ROOTS {
        let alias = dir.join(format!("x{n}"));
        stdfs::create_dir(&alias).unwrap();
        inputs.push(format!("{}/..", alias.display()));
    }
    let mut m = snapshot::collect(Some(t.path().into()), &inputs, &[]).unwrap();
    assert_eq!(m.logs.len(), 1);
    assert_eq!(m.logs[0].sources.len(), ROOTS);
    let mut pass = snapshot::VerifyPass::default();
    pass.verify(&m.logs[0], false).unwrap();
    assert_eq!(pass.bytes, m.logs[0].cutoff_bytes);
    let copy = t.log("copy", &one(Some(0.5)));
    m.logs[0].sources[1].path = copy.join("conversation.jsonl");
    let mut pass = snapshot::VerifyPass::default();
    pass.verify(&m.logs[0], false).unwrap();
    assert_eq!(pass.bytes, 2 * m.logs[0].cutoff_bytes);
    let mut limited = snapshot::VerifyPass::default();
    limited.bytes = BATCH_BYTES;
    assert_eq!(
        limited.verify(&m.logs[0], false).unwrap_err().code,
        "VerificationByteLimit"
    );
}

#[test]
fn relocated_alias_copies_cannot_exhaust_directory_descriptors() {
    let t = Temp::new();
    t.log("original", &one(Some(0.5)));
    let mut manifest = t.collect(&["original"], &[]);
    let original = manifest.logs[0].sources[0].clone();
    manifest.logs[0].sources.clear();
    for n in 0..=LOGS {
        let directory = t.log(&format!("copy-{n}"), &one(Some(0.5)));
        let mut source = original.clone();
        source.path = directory.join("conversation.jsonl");
        manifest.logs[0].sources.push(source);
    }
    assert_eq!(
        snapshot::report(&manifest).unwrap_err().code,
        "SourceDirectoryLimit"
    );
}
