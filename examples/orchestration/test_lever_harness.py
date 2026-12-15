"""Offline tests for the thin external-session adapter.

A fake executable stands in for `lh`; no test contacts a provider, sleeps or
reads the wall clock. The live binary is exercised by the probe in the plan,
not by these unit tests.
"""

from __future__ import annotations

import errno
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from lever_harness import Harness, HarnessError, Outcome, Run, RunResult, _writer


FAKE_LH = '''import json
import os
import signal
import sys
from pathlib import Path

argv = sys.argv[1:]
command = argv[0]
cancel_mode = os.environ.get("FAKE_CANCEL") == "1"
stdout_then_cancel = os.environ.get("FAKE_STDOUT_THEN_CANCEL") == "1"
if cancel_mode or stdout_then_cancel:
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})

if os.environ.get("FAKE_SKIP_STDIN") == "1":
    data = ""
else:
    data = sys.stdin.buffer.read().decode("utf-8")
record = {"program": sys.argv[0], "argv": argv, "stdin": data, "cwd": os.getcwd()}
log = Path(os.environ["FAKE_LOG"])
with log.open("a", encoding="utf-8") as handle:
    handle.write(json.dumps(record) + "\\n")

if cancel_mode:
    Path(os.environ["FAKE_READY"]).write_text("ready", encoding="utf-8")
    signal.sigwait({signal.SIGINT})
    Path(os.environ["FAKE_SIGNAL_LOG"]).write_text("sigint", encoding="utf-8")
    raise SystemExit(130)

if command == "run":
    if os.environ.get("FAKE_RAW_STDOUT") == "1":
        os.write(1, b"\\xff")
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
sys.stdout.flush()
sys.stderr.flush()

if stdout_then_cancel:
    Path(os.environ["FAKE_READY"]).write_text("ready", encoding="utf-8")
    signal.sigwait({signal.SIGINT})
    Path(os.environ["FAKE_SIGNAL_LOG"]).write_text("sigint", encoding="utf-8")
    raise SystemExit(130)

raise SystemExit(int(os.environ.get("FAKE_EXIT", "0")))
'''

def option(argv: list[str], name: str) -> str | None:
    prefix = name + "="
    for index, arg in enumerate(argv):
        if arg == name:
            return argv[index + 1] if index + 1 < len(argv) else None
        if arg.startswith(prefix):
            return arg[len(prefix):]
    return None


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
        self.assertEqual(sum(arg == "--shell" or arg.startswith("--shell=") for arg in argv), 2)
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
        self.assertFalse(
            any(arg == "--prompt-file" or arg.startswith("--prompt-file=") for arg in argv)
        )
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


    def test_relative_connection_paths_are_absolute_despite_cwd(self) -> None:
        old = os.getcwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, old)
        work = self.root / "work"
        work.mkdir()
        harness = Harness(
            "./fake-lh",
            state_dir="state",
            config="config.yaml",
            env=self.env(FAKE_SESSION_ID="abc12345"),
        )
        result = harness.send(None, "go", cwd=work).wait()

        self.assertEqual(result.session, "abc12345")
        call = self.calls()[0]
        self.assertEqual(call["program"], str(self.root / "fake-lh"))
        argv = call["argv"]
        self.assertEqual(option(argv, "--state-dir"), str(self.root / "state"))
        self.assertEqual(option(argv, "--config"), str(self.root / "config.yaml"))

    def test_config_and_host_are_exclusive(self) -> None:
        with self.assertRaises(ValueError):
            Harness(config="config.yaml", host="ssh box lh pipe")
        with self.assertRaises(ValueError):
            Harness(binary="")
        with self.assertRaises(ValueError):
            Harness(env={"X": 1})  # type: ignore[dict-item]
        with self.assertRaises(ValueError):
            Harness(state_dir="")
        with self.assertRaises(ValueError):
            Harness(config="")

    def test_writer_broken_pipe_is_not_a_failure(self) -> None:
        harness = self.harness(FAKE_SKIP_STDIN="1")
        result = harness.send("existing", "x" * 300_000).wait()
        self.assertIs(result.outcome, Outcome.COMPLETED)
        self.assertEqual(result.session, "existing")

    def test_unexpected_writer_error_is_reported(self) -> None:
        def fail_write(stream: object, _data: bytes) -> OSError:
            stream.close()  # type: ignore[attr-defined]
            return OSError(errno.EIO, "input/output error")

        harness = self.harness(FAKE_EXIT="1", FAKE_STDERR="lh: child stopped\n")
        with mock.patch("lever_harness._writer", side_effect=fail_write):
            with self.assertRaises(HarnessError) as caught:
                harness.send("existing", "go").wait()
        self.assertIn("could not write lh prompt", str(caught.exception))
        self.assertEqual(caught.exception.exit_code, 1)
        self.assertEqual(caught.exception.stderr, "lh: child stopped")

    def test_output_limit_cancels_the_run_and_raises(self) -> None:
        env = self.env(
            FAKE_STDOUT_THEN_CANCEL="1",
            FAKE_STDOUT="x" * 100,
        )
        process = subprocess.Popen(
            [str(self.binary), "run", "--session", "existing"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        run = Run(
            process,
            expected_new=False,
            requested_session="existing",
            limit=10,
        )
        with self.assertRaises(HarnessError) as caught:
            run.wait()
        self.assertIn("stdout exceeded 10 bytes", str(caught.exception))
        self.assertEqual(self.signal_log.read_text(encoding="utf-8"), "sigint")

    def test_non_utf8_output_raises(self) -> None:
        harness = self.harness(FAKE_RAW_STDOUT="1")
        with self.assertRaises(HarnessError) as caught:
            harness.send("existing", "go").wait()
        self.assertIn("not valid UTF-8", str(caught.exception))

    def test_writer_helper_distinguishes_broken_pipe_and_other_os_error(self) -> None:
        class Broken:
            def write(self, _data: bytes) -> None:
                raise BrokenPipeError()

            def flush(self) -> None:
                pass

            def close(self) -> None:
                pass

        class Failing:
            def write(self, _data: bytes) -> None:
                raise OSError(errno.EIO, "io")

            def flush(self) -> None:
                pass

            def close(self) -> None:
                pass

        self.assertIsNone(_writer(Broken(), b"x"))
        error = _writer(Failing(), b"x")
        self.assertIsInstance(error, OSError)

    def test_option_values_beginning_with_double_dash_are_encoded_inline(self) -> None:
        harness = self.harness()
        result = harness.send("--all", "go", name="--odd", shells=["--target"]).wait()
        self.assertEqual(result.session, "--all")
        self.assertEqual(result.outcome, Outcome.COMPLETED)
        argv = self.calls()[0]["argv"]
        self.assertEqual(option(argv, "--session"), "--all")
        self.assertEqual(option(argv, "--name"), "--odd")
        self.assertEqual(option(argv, "--shell"), "--target")
        self.assertIn("--shell=--target", argv)

    def test_more_invalid_options_fail_before_spawning(self) -> None:
        harness = self.harness()
        cases = [
            lambda: harness.send(None, "go", profile=""),
            lambda: harness.send(None, "go", model=7),
            lambda: harness.send(None, "go", shells=[""]),
            lambda: harness.send(None, "go", shells=["ok", 7]),
            lambda: harness.send(7, "go"),
            lambda: harness.status(""),
            lambda: harness.status("new"),
            lambda: harness.fork(None),
            lambda: harness.archive(7),
            lambda: harness.continue_turn("new"),
            lambda: harness.send(None, "\ud800"),
        ]
        for call in cases:
            with self.subTest(call=call):
                with self.assertRaises(ValueError):
                    call()
        self.assertEqual(self.calls(), [])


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


    def test_session_commands_put_positionals_after_double_dash(self) -> None:
        harness = self.harness(FAKE_FORK="copy9999\n")
        harness.archive("--all")
        harness.delete("--all")
        harness.restore("--all")
        self.assertEqual(harness.fork("--all"), "copy9999")
        calls = self.calls()
        self.assertEqual(len(calls), 4)
        for call in calls:
            argv = call["argv"]
            self.assertEqual(argv[-2:], ["--", "--all"])

    def test_sessions_output_is_bounded(self) -> None:
        harness = self.harness(FAKE_SESSIONS=self.brief("abc12345"))
        with mock.patch("lever_harness.MAX_OUTPUT_BYTES", 20):
            with self.assertRaises(HarnessError) as caught:
                harness.sessions()
        self.assertIn("sessions stdout exceeded 20 bytes", str(caught.exception))

    def test_malformed_brief_fields_raise(self) -> None:
        cases = [
            json.dumps({"id": "a"}),
            self.brief("a", archived="yes"),
            self.brief("a", turns=True),
            self.brief("a", ended=[]),
            self.brief("a", ended={"outcome": 1}),
        ]
        for payload in cases:
            with self.subTest(payload=payload):
                harness = self.harness(FAKE_SESSIONS=payload + "\n")
                with self.assertRaises(HarnessError):
                    harness.sessions()


if __name__ == "__main__":
    unittest.main()
