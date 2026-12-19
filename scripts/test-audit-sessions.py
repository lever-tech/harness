#!/usr/bin/env python3
"""Tests for `scripts/audit-sessions.py`.

Every fixture is a synthetic v30 log in a `tempfile.TemporaryDirectory`: no test
reads the owner's state directory, a real session log, or the network. Nothing
here reads outside the repository or the temporary directory it made.
"""

import importlib.util
import io
import json
import os
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SOURCE = os.path.join(HERE, "audit-sessions.py")

SESSION = "k7m2x9qd"

# What no report may ever say: a prompt, instructions, a command, a tool's
# output, a summary, and a failure's facts.
PROMPT = "TOPSECRET-PROMPT-never-printed"
INSTRUCTIONS = "TOPSECRET-INSTRUCTIONS-never-printed"
COMMAND = "TOPSECRET-COMMAND-never-printed"
OUTPUT = "TOPSECRET-TOOL-OUTPUT-never-printed"
SUMMARY = "TOPSECRET-SUMMARY-never-printed"
DETAIL = "TOPSECRET-DETAIL-never-printed"


def load():
    """The auditor, from its file: its name has a dash, so it is no module."""
    spec = importlib.util.spec_from_file_location("audit_sessions", SOURCE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


audit = load()


def run(*argv):
    """Run the auditor here: its status, its stdout, and its stderr."""
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        status = audit.main(list(argv))
    return status, out.getvalue(), err.getvalue()


class State:
    """A state directory of synthetic session logs."""

    def __init__(self, place):
        self.root = place
        os.makedirs(os.path.join(place, "sessions"), exist_ok=True)

    def directory(self, session_id, root="sessions"):
        """Where a session's directory is: an agent is under its parent's `agents`."""
        parts = session_id.split("/")
        path = os.path.join(self.root, root, parts[0])
        for part in parts[1:]:
            path = os.path.join(path, "agents", part)
        return path

    def write(self, session_id, lines, root="sessions"):
        """One session's log, as its records are written: one per line."""
        path = self.directory(session_id, root)
        os.makedirs(path, exist_ok=True)
        body = b"".join(json.dumps(line).encode("utf-8") + b"\n" for line in lines)
        with open(os.path.join(path, "log.jsonl"), "wb") as log:
            log.write(body)
        return path

    def append(self, session_id, body, root="sessions"):
        """Raw bytes after a session's records: a torn or malformed line."""
        with open(os.path.join(self.directory(session_id, root), "log.jsonl"), "ab") as log:
            log.write(body)


def opening(model="claude-x", profile="main", instructions=INSTRUCTIONS):
    """The records every session begins with: its header and its frame."""
    lines = [
        {"type": "session", "version": 30, "shells": [], "directory": "/home/someone",
         "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": model, "max_tokens": None, "instructions": instructions,
         "tools": [], "extra_body": None, "cache_ttl": None},
    ]
    if profile is not None:
        lines.append({"type": "settings", "name": None, "profile": profile, "effort": None,
                      "shells": None})
    return lines


def started(turn=1, at=1000):
    return {"type": "started", "turn": turn, "at_ms": at}


def message(role="user", content=PROMPT):
    return {"type": "message", "message": {"role": role, "content": content}}


def attempt(number=1, status=200, error=None, usage=None, retry=None, ended=1000,
            purpose="reply", estimate=None, detail=None):
    """One exchange, as `Attempt` writes it: facts, never content."""
    record = {
        "type": "attempt", "attempt": number, "http_status": status,
        "error": error, "detail": detail, "at": None, "bytes": 1, "ms": 10,
        "retry_ms": retry, "output_ms": None, "answer_ms": None, "usage": usage,
        "timings": None, "body_sha256": "0123456789abcdef", "unsent_thinking": 0,
        "cost_usd_estimate": estimate, "cold_usd_estimate": None, "ended_unix_ms": ended,
    }
    if purpose != "reply":
        record["purpose"] = purpose
    return record


def done(turn=1, outcome="completed", failure=None, compacting=0):
    return {"type": "done", "turn": turn, "outcome": outcome, "failure": failure,
            "timing": {"total_ms": compacting, "ended_unix_ms": 9,
                       "by_phase": {"compacting": compacting}}}


def usage(prompt=0, completion=0, cached=0, cost=None):
    return {"prompt_tokens": prompt, "completion_tokens": completion,
            "cached_tokens": cached, "cost": cost}


def typical():
    """One session, one turn, one exchange of a hundred prompt tokens."""
    return opening() + [
        started(),
        message(),
        attempt(usage=usage(prompt=100, completion=10, cached=40, cost=0.5)),
        done(),
    ]


def growing():
    """Two turns: a plain exchange, then a 429 retried twice in one second."""
    return opening() + [
        started(),
        message(),
        attempt(usage=usage(prompt=100, completion=10, cached=40, cost=0.5)),
        done(),
        started(turn=2, at=2000),
        attempt(number=1, status=429, error="HttpStatus", detail=DETAIL, retry=500, ended=10_000),
        attempt(number=2, status=429, error="HttpStatus", detail=DETAIL, retry=900, ended=10_400),
        attempt(number=3, ended=11_000,
                usage=usage(prompt=200, completion=20, cached=100, cost=0.25)),
        done(turn=2, outcome="cancelled"),
    ]


class AuditTest(unittest.TestCase):
    def report(self, place, *argv):
        """The JSON report of one scan, which must have gone well."""
        status, out, err = run(place, "--json", *argv)
        self.assertEqual(status, 0, err)
        return json.loads(out)

    def test_lines_caps_to_an_exact_prefix(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            state.write(SESSION, growing())
            whole = self.report(place)
            self.assertEqual(whole["turns"]["attempts"]["total"], 4)
            self.assertEqual(whole["tokens"]["prompt"], 300)
            self.assertEqual(whole["turns"]["open"], 0)
            self.assertEqual(whole["rate_limit"]["attempts"], 2)

            # Six lines are the header, the frame, the settings, the first
            # turn's start, its message, and its one exchange: nothing after.
            prefix = self.report(place, "--lines", SESSION + "=6")
            self.assertEqual(prefix["sessions"]["capped"], {SESSION: 6})
            self.assertEqual(prefix["turns"]["started"], 1)
            self.assertEqual(prefix["turns"]["done"], 0)
            self.assertEqual(prefix["turns"]["open"], 1)
            self.assertEqual(prefix["turns"]["attempts"]["total"], 1)
            self.assertEqual(prefix["turns"]["attempts"]["with_retry"], 0)
            self.assertEqual(prefix["rate_limit"]["attempts"], 0)
            self.assertEqual(prefix["sessions"]["torn_tails"], 0)
            self.assertEqual(prefix["tokens"], {
                "prompt": 100, "cached": 40, "cache_write": 0, "completion": 10,
                "reasoning": 0, "cache_hit_ratio": 0.4, "unpriced_tokens": 0,
            })
            self.assertEqual(prefix["cost"]["total_usd"], 0.5)

            # The same cap is the same report, every time.
            again = self.report(place, "--lines", SESSION + "=6")
            self.assertEqual(again, prefix)

            # A cap past the end reads the whole log: only its echo differs.
            beyond = self.report(place, "--lines", SESSION + "=99")
            self.assertEqual(beyond["sessions"]["capped"], {SESSION: 99})
            for section in ("turns", "tokens", "cost", "rate_limit", "compaction", "errors"):
                self.assertEqual(beyond[section], whole[section])

    def test_a_cap_naming_no_session_is_reported(self):
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, typical())
            report = self.report(place, "--lines", "nosuchid=3")
            self.assertEqual(report["sessions"]["unused_caps"], ["nosuchid"])
            self.assertEqual(report["sessions"]["capped"], {"nosuchid": 3})
            self.assertEqual(report["sessions"]["total"], 1)

    def test_a_cap_without_a_count_is_refused(self):
        with tempfile.TemporaryDirectory() as place:
            State(place)
            with self.assertRaises(SystemExit):
                run(place, "--lines", SESSION)

    def test_symlinks_are_skipped_not_followed(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            real = state.write(SESSION, typical())
            sessions = os.path.join(place, "sessions")
            os.symlink(real, os.path.join(sessions, "linked"))
            shadow = os.path.join(sessions, "shadow")
            os.makedirs(shadow)
            os.symlink(os.path.join(real, "log.jsonl"), os.path.join(shadow, "log.jsonl"))
            os.symlink(os.path.join(place, "nowhere"), os.path.join(sessions, "dangling"))

            report = self.report(place)
            self.assertEqual(report["sessions"]["total"], 1)
            self.assertEqual(report["sessions"]["links_skipped"], 3)
            self.assertEqual(report["sessions"]["without_log"], 0)
            # Read once, through none of the three links.
            self.assertEqual(report["turns"]["attempts"]["total"], 1)
            self.assertEqual(report["tokens"]["prompt"], 100)

    def test_a_torn_tail_and_a_malformed_line_are_counted(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            state.write(SESSION, opening() + [started(), message()])
            state.append(SESSION, b'{"type": "done" "turn": 1}\n')
            state.append(SESSION, json.dumps(done()).encode() + b"\n")
            state.append(SESSION, b'{"type": "started", "turn": 2, "at_m')

            status, out, err = run(place, "--json")
            self.assertEqual(status, 0, err)
            report = json.loads(out)
            self.assertEqual(report["sessions"]["torn_tails"], 1)
            self.assertEqual(report["sessions"]["malformed_lines"], 1)
            self.assertEqual(report["sessions"]["total"], 1)
            # The malformed line is no record; the ones beside it still are.
            self.assertEqual(report["turns"]["started"], 1)
            self.assertEqual(report["turns"]["done"], 1)

    def test_rate_limit_collisions_cache_ratio_and_a_cut_turn(self):
        lines = opening() + [
            started(),
            attempt(number=1, status=429, error="HttpStatus", retry=400, ended=2000),
            attempt(number=2, status=429, error="HttpStatus", retry=800, ended=2900),
            attempt(number=3, status=429, error="HttpStatus", retry=600, ended=9000),
            attempt(number=4, ended=9500,
                    usage=usage(prompt=1000, completion=100, cached=750, cost=0.02)),
        ]
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, lines)
            report = self.report(place)
            # Two 429s in the second that ended at 2000 ms, one in another.
            self.assertEqual(report["rate_limit"], {
                "attempts": 3, "same_second_collisions": 1, "max_per_second": 2,
            })
            self.assertEqual(report["turns"]["transient"], {"HttpStatus": 3})
            self.assertEqual(report["tokens"]["cache_hit_ratio"], 0.75)
            # No `done`: the turn is open, and every attempt is its.
            self.assertEqual(report["turns"]["open"], 1)
            self.assertEqual(report["turns"]["attempts"], {
                "total": 4, "warm": 0, "mean": 4.0, "max": 4, "retried": 1,
                "with_retry": 3,
            })

    def test_costs_compaction_and_error_names(self):
        lines = opening() + [
            started(),
            attempt(usage=usage(prompt=1000, completion=10, cost=0.0), estimate=0.25),
            attempt(status=500, error="HttpStatus", detail=DETAIL, purpose="summary", retry=1000),
            {"type": "edit", "kind": "compaction",
             "entries": [{"role": "user", "content": SUMMARY}, 4]},
            done(outcome="failed", failure={"error": "ProviderError", "detail": DETAIL},
                 compacting=5),
        ]
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, lines)
            report = self.report(place)
            # A zero against real tokens is no price: the recorded estimate is.
            self.assertEqual(report["cost"], {
                "reported_usd": 0.0, "estimated_usd": 0.25, "total_usd": 0.25,
                "unmeasured_attempts": 1,
            })
            self.assertEqual(report["compaction"], {
                "edits": 1, "summary_attempts": 1, "ms": 5, "errors": {"HttpStatus": 1},
            })
            self.assertEqual(report["errors"]["attempts"], {"HttpStatus": 1})
            self.assertEqual(report["errors"]["turns"], {"ProviderError": 1})
            self.assertEqual(report["turns"]["outcomes"], {"failed": 1})
            self.assertEqual(report["turns"]["transient"], {"HttpStatus": 1})

    def test_an_unreadable_log_is_counted_with_its_reason(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            os.makedirs(os.path.join(state.directory(SESSION), "log.jsonl"))
            report = self.report(place)
            self.assertEqual(report["sessions"]["total"], 1)
            self.assertEqual(report["sessions"]["unreadable"], 1)
            self.assertEqual(report["sessions"]["unreadable_reasons"], {"NotRegularFile": 1})
            self.assertEqual(report["sessions"]["versions"], {"unreadable": 1})
            self.assertEqual(report["sessions"]["unreadable_ids"], [SESSION])

    def test_a_dir_without_a_log_is_counted(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            os.makedirs(state.directory(SESSION))
            with open(os.path.join(state.directory(SESSION), "log.draft"), "wb") as draft:
                draft.write(b"")
            report = self.report(place)
            self.assertEqual(report["sessions"]["total"], 0)
            self.assertEqual(report["sessions"]["without_log"], 1)

    def test_agents_and_archive_are_sessions(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            state.write("parent", typical())
            state.write("parent/review", typical())
            state.write("shelved", typical(), root="archive")

            live = self.report(place)
            self.assertEqual(live["roots"], ["sessions"])
            self.assertEqual(live["sessions"]["total"], 2)
            self.assertEqual(live["turns"]["attempts"]["total"], 2)

            both = self.report(place, "--include-archive")
            self.assertEqual(both["roots"], ["sessions", "archive"])
            self.assertEqual(both["sessions"]["total"], 3)
            self.assertEqual(both["turns"]["attempts"]["total"], 3)

            # A state dir with no archive to read says so by naming no root,
            # and is no failure.
            bare = os.path.join(place, "bare")
            State(bare).write("alone", typical())
            alone = self.report(bare, "--include-archive")
            self.assertEqual(alone["roots"], ["sessions"])
            self.assertEqual(alone["sessions"]["total"], 1)

    def test_a_warm_attempt_is_counted_and_measured(self):
        lines = opening() + [
            attempt(purpose="warm", usage=usage(prompt=100, completion=1, cost=0.02)),
        ]
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, lines)
            report = self.report(place)
            self.assertEqual(report["turns"]["attempts"]["total"], 1)
            self.assertEqual(report["turns"]["attempts"]["warm"], 1)
            self.assertEqual(report["cost"]["unmeasured_attempts"], 0)

    def test_an_older_log_is_not_v30(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            older = opening()
            older[0]["version"] = 28
            state.write(SESSION, older)
            report = self.report(place)
            self.assertEqual(report["sessions"]["current"], 0)
            self.assertEqual(report["sessions"]["other"], 1)
            self.assertEqual(report["sessions"]["versions"], {"28": 1})
            self.assertEqual(report["sessions"]["other_ids"], [SESSION])

    def test_a_record_of_an_unknown_type_is_counted(self):
        lines = opening() + [{"type": "notice", "level": "info"}, started(), message(), done()]
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, lines)
            report = self.report(place)
            self.assertEqual(report["sessions"]["unknown_records"], 1)
            # The records beside it are read as they always were.
            self.assertEqual(report["turns"]["done"], 1)
            self.assertEqual(report["turns"]["outcomes"], {"completed": 1})

    def test_a_version_that_is_no_number_is_no_version(self):
        lines = opening()
        lines[0]["version"] = PROMPT
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, lines)
            report = self.report(place)
            self.assertEqual(report["sessions"]["versions"], {"none": 1})
            self.assertEqual(report["sessions"]["current"], 0)
            self.assertEqual(report["sessions"]["other_ids"], [SESSION])
            status, out, _ = run(place)
            self.assertEqual(status, 0)
            self.assertNotIn(PROMPT, out)

    def test_a_state_dir_without_sessions_fails_loudly(self):
        with tempfile.TemporaryDirectory() as place:
            status, out, err = run(place)
            self.assertEqual(status, 1)
            self.assertEqual(out, "")
            self.assertIn("no sessions directory", err)
            self.assertNotIn(place, err)

    def test_the_default_state_dir_is_the_xdg_one(self):
        with tempfile.TemporaryDirectory() as place:
            State(os.path.join(place, "lh")).write(SESSION, typical())
            env = {"XDG_STATE_HOME": place, "HOME": place}
            with mock.patch.dict(os.environ, env):
                status, out, err = run("--json")
            self.assertEqual(status, 0, err)
            self.assertEqual(json.loads(out)["sessions"]["total"], 1)

            # Without XDG_STATE_HOME, the home's own state directory.
            State(os.path.join(place, ".local", "state", "lh")).write(SESSION, typical())
            with mock.patch.dict(os.environ, {"HOME": place, "XDG_STATE_HOME": ""}):
                status, out, err = run("--json")
            self.assertEqual(status, 0, err)
            self.assertEqual(json.loads(out)["sessions"]["total"], 1)

    def test_a_relative_xdg_state_home_is_ignored(self):
        with tempfile.TemporaryDirectory() as place:
            State(os.path.join(place, ".local", "state", "lh")).write(SESSION, typical())
            env = {"XDG_STATE_HOME": "relative/state", "HOME": place}
            with mock.patch.dict(os.environ, env):
                status, out, _ = run("--json")
            self.assertEqual(status, 0)
            self.assertEqual(json.loads(out)["sessions"]["total"], 1)


class PrivacyTest(unittest.TestCase):
    """What the report says, and what it may never say."""

    def snooped(self):
        """One session with a secret in every field that holds content."""
        return opening(instructions=INSTRUCTIONS) + [
            {"type": "input", "id": 1, "client": "c", "key": 1, "text": PROMPT, "at_ms": 1},
            started(),
            message(),
            message("assistant", "text " + OUTPUT),
            {"type": "policy", "tool_call_id": "c1", "command": COMMAND,
             "decision": "allow", "approval": None, "why": COMMAND},
            {"type": "child", "name": "review", "profile": "main"},
            attempt(error=PROMPT, detail=DETAIL, usage=usage(prompt=10, completion=1, cost=0.01)),
            {"type": "edit", "kind": "manual",
             "entries": [{"role": "user", "content": SUMMARY}, 4]},
            {"type": "rewind", "to": 3},
            done(outcome=PROMPT, failure={"error": OUTPUT, "detail": DETAIL}),
        ]

    def test_no_content_and_no_path_reaches_either_report(self):
        with tempfile.TemporaryDirectory() as place:
            state = State(place)
            state.write(SESSION, self.snooped())
            # A name field holding more than a name is no name either.
            state.write("longname", opening(model=PROMPT * 4, profile=None) + [
                started(),
                attempt(usage=usage(prompt=10, completion=1)),
            ])

            reports = []
            for argv in ((), ("--json",), ("--include-archive", "--json")):
                status, out, err = run(place, *argv)
                self.assertEqual(status, 0, err)
                reports.append((out, err))

            secrets = (PROMPT, INSTRUCTIONS, COMMAND, OUTPUT, SUMMARY, DETAIL, place)
            for out, err in reports:
                for secret in secrets:
                    self.assertNotIn(secret, out)
                    self.assertNotIn(secret, err)

            report = json.loads(reports[1][0])
            # A field that is no name is reported as one, never as itself.
            self.assertEqual(report["errors"]["attempts"], {"other": 1})
            self.assertEqual(report["errors"]["turns"], {"other": 1})
            self.assertEqual(report["turns"]["outcomes"], {"other": 1})
            self.assertEqual(sorted(report["models"]), ["claude-x", "other"])

    def test_the_text_report_shows_the_numbers_it_counted(self):
        with tempfile.TemporaryDirectory() as place:
            State(place).write(SESSION, growing())
            status, out, err = run(place)
            self.assertEqual(status, 0, err)
            self.assertEqual(err, "")
            said = ("sessions: 1", "turns: 2 started, 2 done, 0 open",
                    "prompt 300", "cached 140 (46.7%)", "429: attempts 2",
                    "same-second collisions 1", "$0.75", "model claude-x",
                    "profile main", "error names: HttpStatus 2")
            for phrase in said:
                self.assertIn(phrase, out)




class ProviderHealthTest(unittest.TestCase):
    """Per-(wire, host, model) timeouts, latency percentiles, and 400-after-retry."""

    def test_provider_health_tracks_timeouts_gaps_and_400_after_retry(self):
        with tempfile.TemporaryDirectory() as place:
            records = [
                {"type": "session", "version": audit.VERSION, "directory": "/tmp", "created_ms": 1},
                {
                    "type": "frame",
                    "endpoint": "https://generativelanguage.googleapis.com/v1/interactions?secret=NOPE",
                    "wire": "gemini_interactions",
                    "model": "gemini-4-neon",
                },
                started(),
                {
                    "type": "attempt",
                    "purpose": "reply",
                    "http_status": 0,
                    "error": "RequestTimeout",
                    "ms": 60000,
                },
                {
                    "type": "attempt",
                    "purpose": "reply",
                    "http_status": 200,
                    "error": "RequestTimeout",
                    "ms": 120000,
                    "output_ms": [2000, 2000],
                },
                {
                    "type": "attempt",
                    "purpose": "reply",
                    "http_status": 400,
                    "error": "HttpStatus",
                    "ms": 500,
                },
                done(outcome="failed", failure={"error": "HttpStatus"}),
                started(),
                {
                    "type": "attempt",
                    "purpose": "reply",
                    "http_status": 200,
                    "ms": 8000,
                    "output_ms": [1500, 7000],
                    "answer_ms": [6500, 7000],
                    "usage": usage(prompt=100, completion=20),
                },
                done(),
            ]
            State(place).write(SESSION, records)
            status, out, err = run(place, "--json")
            self.assertEqual(status, 0, err)
            self.assertNotIn("secret=NOPE", out)
            report = json.loads(out)
            key = "gemini_interactions generativelanguage.googleapis.com gemini-4-neon"
            self.assertIn(key, report["providers"])
            health = report["providers"][key]
            self.assertEqual(health["attempts"], 4)
            self.assertEqual(health["errors"], 3)
            self.assertEqual(health["timeout_status_0"], 1)
            self.assertEqual(health["timeout_status_200"], 1)
            self.assertEqual(health["http_400_after_retry"], 1)
            self.assertEqual(health["ms_max"], 120000)
            self.assertEqual(health["output_ms_p95"], 2000)
            self.assertEqual(health["gap_ms_p95"], 5000)

            status, text_out, err = run(place)
            self.assertEqual(status, 0, err)
            self.assertNotIn("secret=NOPE", text_out)
            self.assertIn(f"provider {key}:", text_out)
            self.assertIn("timeouts 0=1/200=1", text_out)
            self.assertIn("400-after-retry 1", text_out)


if __name__ == "__main__":
    unittest.main()
