"""Offline tests for the thin external-session adapter.

A fake executable stands in for `lh`; no test contacts a provider, sleeps or
reads the wall clock. The live binary is exercised by the probe in the plan,
not by these unit tests.
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

from lever_harness import Harness, HarnessError, Outcome, RunResult


FAKE_LH = '''import json
import os
import signal
import sys
from pathlib import Path

argv = sys.argv[1:]
command = argv[0]
data = sys.stdin.buffer.read().decode("utf-8")
record = {"argv": argv, "stdin": data, "cwd": os.getcwd()}
log = Path(os.environ["FAKE_LOG"])
with log.open("a", encoding="utf-8") as handle:
    handle.write(json.dumps(record) + "\\n")

if os.environ.get("FAKE_CANCEL") == "1":
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
    Path(os.environ["FAKE_READY"]).write_text("ready", encoding="utf-8")
    signal.sigwait({signal.SIGINT})
    Path(os.environ["FAKE_SIGNAL_LOG"]).write_text("sigint", encoding="utf-8")
    raise SystemExit(130)

if command == "run":
    sys.stdout.write(os.environ.get("FAKE_STDOUT", ""))
    session_id = os.environ.get("FAKE_SESSION_ID")
    if session_id:
        sys.stderr.write(f"session {session_id}\\n")
elif command == "sessions":
    sys.stdout.write(os.environ.get("FAKE_SESSIONS", ""))
elif command == "fork":
    sys.stdout.write(os.environ.get("FAKE_FORK", ""))

stderr = os.environ.get("FAKE_STDERR")
if stderr:
    sys.stderr.write(stderr)

raise SystemExit(int(os.environ.get("FAKE_EXIT", "0")))
'''


def option(argv: list[str], name: str) -> str | None:
    if name not in argv:
        return None
    index = argv.index(name)
    if index + 1 >= len(argv):
        return None
    return argv[index + 1]


class AdapterCase(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.binary = self.root / "fake-lh"
        self.binary.write_text(f"#!{sys.executable}\n" + FAKE_LH, encoding="utf-8")
        self.binary.chmod(0o755)
        self.log = self.root / "calls.jsonl"
        self.ready = self.root / "ready"
        self.signal_log = self.root / "signal"

    def env(self, **values: str) -> dict[str, str]:
        env = os.environ.copy()
        env.update(
            {
                "FAKE_LOG": str(self.log),
                "FAKE_READY": str(self.ready),
                "FAKE_SIGNAL_LOG": str(self.signal_log),
            }
        )
        env.update(values)
        return env

    def harness(self, **values: str) -> Harness:
        return Harness(
            str(self.binary),
            state_dir=self.root / "state",
            config=self.root / "config.json",
            env=self.env(**values),
        )

    def calls(self) -> list[dict[str, object]]:
        if not self.log.exists():
            return []
        lines = self.log.read_text(encoding="utf-8").splitlines()
        return [json.loads(line) for line in lines if line.strip()]


class RunTests(AdapterCase):
    def test_send_new_creates_one_bounded_process_with_prompt_on_stdin(self) -> None:
        work = self.root / "work"
        work.mkdir()
        harness = self.harness(FAKE_SESSION_ID="abc12345", FAKE_STDOUT="the reply\n")
        run = harness.send(
            None,
            "hello\nworld",
            timeout=42,
            profile="writer",
            model="fast",
            name="worker-1",
            effort="high",
            shells=["/work", "build=/remote"],
            auto=True,
            listed=True,
            cwd=work,
        )
        result = run.wait()

        self.assertIs(result.outcome, Outcome.COMPLETED)
        self.assertEqual(result.session, "abc12345")
        self.assertEqual(result.reply, "the reply")
        self.assertIsNone(result.error)
        self.assertTrue(result.ok)
        self.assertIs(run.wait(), result, "wait is idempotent")

        calls = self.calls()
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertIsInstance(argv, list)
        self.assertEqual(argv[0], "run")
        self.assertEqual(option(argv, "--config"), str(self.root / "config.json"))
        self.assertEqual(option(argv, "--state-dir"), str(self.root / "state"))
        self.assertEqual(option(argv, "--session"), "new")
        self.assertEqual(option(argv, "--timeout"), "42")
        self.assertEqual(option(argv, "--profile"), "writer")
        self.assertEqual(option(argv, "--model"), "fast")
        self.assertEqual(option(argv, "--name"), "worker-1")
        self.assertEqual(option(argv, "--effort"), "high")
        self.assertEqual(argv.count("--shell"), 2)
        self.assertIn("--auto", argv)
        self.assertIn("--listed", argv)
        self.assertEqual(option(argv, "--prompt-file"), "-")
        self.assertNotIn("--prompt", argv)
        self.assertNotIn("hello\nworld", argv)
        self.assertEqual(calls[0]["stdin"], "hello\nworld")
        self.assertEqual(Path(calls[0]["cwd"]).resolve(), work.resolve())

    def test_existing_session_maps_exit_codes_and_keeps_its_id(self) -> None:
        for code, expected in [
            (1, Outcome.FAILED),
            (2, Outcome.FAILED),
            (4, Outcome.APPROVAL_REQUIRED),
            (130, Outcome.CANCELLED),
        ]:
            with self.subTest(code=code):
                harness = self.harness(
                    FAKE_EXIT=str(code),
                    FAKE_STDOUT="partial\n",
                    FAKE_STDERR="lh: what happened\n",
                )
                result = harness.send("existing", "go").wait()
                self.assertIs(result.outcome, expected)
                self.assertEqual(result.exit_code, code)
                self.assertEqual(result.session, "existing")
                self.assertEqual(result.reply, "partial")
                self.assertEqual(result.error, "lh: what happened")
                self.assertFalse(result.ok)
                with self.assertRaises(HarnessError):
                    result.raise_for_status()

        harness = self.harness(FAKE_STDOUT="without newline")
        result = harness.send("existing", "go").wait()
        self.assertEqual(result.reply, "without newline")

    def test_new_failure_without_a_session_line_reports_no_session(self) -> None:
        harness = self.harness(FAKE_EXIT="1", FAKE_STDERR="lh: UnknownProfile\n")
        result = harness.send(None, "go").wait()
        self.assertEqual(result.outcome, Outcome.FAILED)
        self.assertIsNone(result.session)
        self.assertEqual(result.error, "lh: UnknownProfile")

    def test_new_success_without_a_session_line_is_an_adapter_error(self) -> None:
        harness = self.harness(FAKE_EXIT="0")
        with self.assertRaises(HarnessError) as caught:
            harness.send(None, "go").wait()
        self.assertIn("no session id", str(caught.exception))

    def test_new_approval_strips_the_session_line_from_error_text(self) -> None:
        harness = self.harness(
            FAKE_SESSION_ID="newid123",
            FAKE_EXIT="4",
            FAKE_STDERR="lh: a call waits for approval\n",
        )
        result = harness.send(None, "go").wait()
        self.assertEqual(result.outcome, Outcome.APPROVAL_REQUIRED)
        self.assertEqual(result.session, "newid123")
        self.assertEqual(result.error, "lh: a call waits for approval")
        self.assertEqual(result.reply, "")

    def test_continue_sends_no_prompt_and_no_stdin(self) -> None:
        harness = self.harness()
        result = harness.continue_turn("sess123", timeout=9, effort="low").wait()
        self.assertIs(result.outcome, Outcome.COMPLETED)
        self.assertEqual(result.session, "sess123")
        argv = self.calls()[0]["argv"]
        self.assertEqual(option(argv, "--session"), "sess123")
        self.assertEqual(option(argv, "--timeout"), "9")
        self.assertEqual(option(argv, "--effort"), "low")
        self.assertIn("--continue", argv)
        self.assertNotIn("--prompt-file", argv)
        self.assertEqual(self.calls()[0]["stdin"], "")

    def test_invalid_options_fail_before_spawning(self) -> None:
        harness = self.harness()
        cases = [
            lambda: harness.send("new", "go"),
            lambda: harness.send("", "go"),
            lambda: harness.send(None, "go", timeout=0),
            lambda: harness.send(None, "go", timeout=86_401),
            lambda: harness.send("s", "go", auto=True),
            lambda: harness.send("s", "go", listed=True),
            lambda: harness.send("s", "go", shells=["one", "two"]),
            lambda: harness.send(None, 7),
            lambda: harness.continue_turn("new"),
        ]
        for call in cases:
            with self.subTest(call=call):
                with self.assertRaises(ValueError):
                    call()
        self.assertEqual(self.calls(), [])
        with self.assertRaises(ValueError):
            harness.continue_turn(None)

    def test_cancel_signals_the_owned_run_and_returns_cancelled(self) -> None:
        harness = self.harness(FAKE_CANCEL="1")
        run = harness.send(None, "slow")
        try:
            for _ in range(5_000_000):
                if self.ready.exists():
                    break
                if run._process.poll() is not None:
                    self.fail("fake lh exited before becoming ready")
                os.sched_yield()
            else:
                self.fail("fake lh never became ready")

            run.cancel()
            result = run.wait()
        finally:
            if run._process.poll() is None:
                run._process.kill()
                run._process.wait()

        self.assertIs(result.outcome, Outcome.CANCELLED)
        self.assertEqual(result.exit_code, 130)
        self.assertEqual(self.signal_log.read_text(encoding="utf-8"), "sigint")
        run.cancel()


class MetadataTests(AdapterCase):
    def brief(self, session_id: str, **extra: object) -> str:
        fields: dict[str, object] = {
            "id": session_id,
            "name": "worker",
            "profile": "writer",
            "model": "fast",
            "archived": True,
            "attended": False,
            "phase": "generating",
            "turns": 2,
            "ended": {"seq": 7, "outcome": "completed", "error": None},
            "fault": None,
        }
        fields.update(extra)
        return json.dumps(fields)

    def test_sessions_and_status_read_one_snapshot(self) -> None:
        first = self.brief("abc12345")
        second = self.brief(
            "child/review",
            phase=None,
            ended={"seq": 9, "outcome": "failed", "error": "ProviderFailed"},
            fault="lost",
            turns=4,
        )
        harness = self.harness(FAKE_SESSIONS=first + "\n" + second + "\n\n")

        sessions = harness.sessions()
        self.assertEqual([item.id for item in sessions], ["abc12345", "child/review"])
        self.assertTrue(sessions[0].running)
        self.assertEqual(sessions[0].ended_outcome, "completed")
        self.assertFalse(sessions[1].running)
        self.assertEqual(sessions[1].ended_error, "ProviderFailed")
        self.assertEqual(sessions[1].fault, "lost")
        self.assertEqual(sessions[1].turns, 4)

        status = harness.status("abc12345")
        self.assertIsNotNone(status)
        assert status is not None
        self.assertEqual(status.profile, "writer")
        self.assertEqual(status.model, "fast")
        self.assertTrue(status.archived)
        self.assertFalse(status.attended)
        self.assertEqual(status.phase, "generating")
        self.assertIsNone(harness.status("abc"))

        argv = self.calls()[0]["argv"]
        self.assertEqual(argv[0], "sessions")
        self.assertEqual(option(argv, "--config"), str(self.root / "config.json"))
        self.assertEqual(option(argv, "--state-dir"), str(self.root / "state"))
        self.assertIn("--json", argv)

    def test_malformed_or_failed_sessions_raise(self) -> None:
        harness = self.harness(FAKE_SESSIONS="not json\n")
        with self.assertRaises(HarnessError):
            harness.sessions()

        harness = self.harness(FAKE_EXIT="1", FAKE_STDERR="lh: DaemonClosed\n")
        with self.assertRaises(HarnessError) as caught:
            harness.sessions()
        self.assertEqual(caught.exception.exit_code, 1)
        self.assertEqual(caught.exception.stderr, "lh: DaemonClosed")

    def test_fork_returns_one_new_id_and_passes_settle_options(self) -> None:
        harness = self.harness(FAKE_FORK="copy9999\n")
        copied = harness.fork(
            "origin",
            profile="p",
            model="m",
            name="n",
            effort="low",
            shell="build=/remote",
            listed=True,
        )
        self.assertEqual(copied, "copy9999")
        argv = self.calls()[0]["argv"]
        self.assertEqual(argv[0], "fork")
        self.assertEqual(option(argv, "--profile"), "p")
        self.assertEqual(option(argv, "--model"), "m")
        self.assertEqual(option(argv, "--name"), "n")
        self.assertEqual(option(argv, "--effort"), "low")
        self.assertEqual(option(argv, "--shell"), "build=/remote")
        self.assertIn("--listed", argv)
        self.assertEqual(argv[-1], "origin")

    def test_fork_rejects_extra_output_and_command_failure(self) -> None:
        harness = self.harness(FAKE_FORK="one\ntwo\n")
        with self.assertRaises(HarnessError):
            harness.fork("origin")

        harness = self.harness(FAKE_EXIT="1", FAKE_STDERR="lh: SessionNotForked\n")
        with self.assertRaises(HarnessError) as caught:
            harness.fork("origin")
        self.assertEqual(caught.exception.exit_code, 1)
        self.assertEqual(caught.exception.stderr, "lh: SessionNotForked")

    def test_archive_delete_restore_name_one_session(self) -> None:
        harness = self.harness()
        harness.archive("abc12345")
        harness.delete("abc12345")
        harness.restore("abc12345")
        calls = self.calls()
        self.assertEqual(
            [call["argv"][0] for call in calls],
            ["archive", "delete", "restore"],
        )
        for call in calls:
            argv = call["argv"]
            self.assertEqual(option(argv, "--state-dir"), str(self.root / "state"))
            self.assertEqual(argv[-1], "abc12345")

    def test_state_dir_and_host_are_exclusive(self) -> None:
        with self.assertRaises(ValueError):
            Harness(state_dir="/tmp/state", host="ssh box lh pipe")

    def test_run_result_raise_for_status_lets_success_pass(self) -> None:
        RunResult("s", Outcome.COMPLETED, 0, "ok", None).raise_for_status()
        with self.assertRaises(HarnessError):
            RunResult("s", Outcome.FAILED, 1, "", "bad").raise_for_status()


if __name__ == "__main__":
    unittest.main()
