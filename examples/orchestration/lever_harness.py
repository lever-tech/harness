"""A thin Python adapter over the external session contract in docs/external-sessions.md.

This module drives the existing `lh` command line. It does not speak the
daemon wire protocol. Synchronous calls return results; `Harness.send` and
`Harness.continue_turn` return a `Run` that owns one `lh run` process and can
be waited on or cancelled.
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import threading
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, Mapping, Sequence


DEFAULT_TIMEOUT_SECONDS = 86_400
MAX_TIMEOUT_SECONDS = 86_400
MAX_OUTPUT_BYTES = 16 * 1024 * 1024
CLI_TIMEOUT_SECONDS = 3_600
READ_CHUNK = 64 * 1024
# Give a run that was asked to stop this long to leave before it is killed.
CANCEL_GRACE_SECONDS = 15


class Outcome(str, Enum):
    """How one externally driven turn ended."""

    COMPLETED = "completed"
    APPROVAL_REQUIRED = "approval_required"
    CANCELLED = "cancelled"
    FAILED = "failed"


class HarnessError(RuntimeError):
    """The adapter could not start a command or could not read its answer."""

    def __init__(
        self,
        message: str,
        *,
        exit_code: int | None = None,
        stderr: str | None = None,
    ) -> None:
        super().__init__(message)
        self.exit_code = exit_code
        self.stderr = stderr


@dataclass(frozen=True)
class RunResult:
    """The final result of one `lh run` process."""

    session: str | None
    outcome: Outcome
    exit_code: int
    reply: str
    error: str | None

    @property
    def ok(self) -> bool:
        return self.outcome is Outcome.COMPLETED

    def raise_for_status(self) -> None:
        if not self.ok:
            detail = self.error or self.outcome.value
            raise HarnessError(
                f"session {self.session or '<unknown>'} {self.outcome.value}: {detail}",
                exit_code=self.exit_code,
                stderr=self.error,
            )


@dataclass(frozen=True)
class SessionStatus:
    """A snapshot of one session from `lh sessions --json`."""

    id: str
    name: str | None
    profile: str
    model: str
    archived: bool
    attended: bool
    phase: str | None
    turns: int
    ended_outcome: str | None
    ended_error: str | None
    fault: str | None
    raw: Mapping[str, Any]

    @property
    def running(self) -> bool:
        return self.phase is not None


def _validate_timeout(timeout: int) -> int:
    if isinstance(timeout, bool) or not isinstance(timeout, int):
        raise ValueError("timeout must be a whole number of seconds")
    if not 1 <= timeout <= MAX_TIMEOUT_SECONDS:
        raise ValueError(f"timeout must be from 1 to {MAX_TIMEOUT_SECONDS} seconds")
    return timeout


def _absolute_path(name: str, value: str | os.PathLike[str]) -> Path:
    raw = os.fspath(value)
    if not isinstance(raw, str) or not raw:
        raise ValueError(f"{name} must be a non-empty path")
    return Path(os.path.abspath(raw))


def _optional_text(name: str, value: object) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str) or not value:
        raise ValueError(f"{name} must be a non-empty string")
    return value


def _session_id(value: object, *, what: str = "session") -> str:
    if not isinstance(value, str) or not value:
        raise ValueError(f"{what} must be a non-empty string id")
    if value == "new":
        raise ValueError(f"new is not an existing {what}")
    return value


def _shell_values(value: object) -> tuple[str, ...]:
    if isinstance(value, (str, bytes)) or value is None:
        raise ValueError("shells must be a sequence of non-empty shell values")
    try:
        shells = tuple(value)  # type: ignore[arg-type]
    except TypeError as error:
        raise ValueError("shells must be a sequence of non-empty shell values") from error
    for shell in shells:
        if not isinstance(shell, str) or not shell:
            raise ValueError("each shell must be a non-empty string")
    return shells


def _reader(
    stream: Any,
    limit: int,
    label: str,
    on_exceed: Any,
) -> tuple[bytes, HarnessError | None]:
    chunks: list[bytes] = []
    total = 0
    error: HarnessError | None = None

    read = getattr(stream, "read1", stream.read)
    try:
        while True:
            try:
                chunk = read(READ_CHUNK)
            except OSError as caught:
                error = HarnessError(f"could not read lh {label}: {caught}")
                break
            if not chunk:
                break
            total += len(chunk)
            if total > limit:
                error = HarnessError(f"lh {label} exceeded {limit} bytes")
                on_exceed()
                break
            chunks.append(chunk)
    finally:
        try:
            stream.close()
        except OSError:
            pass

    return b"".join(chunks), error


def _writer(stream: Any, data: bytes) -> OSError | None:
    error: OSError | None = None
    try:
        if data:
            stream.write(data)
            stream.flush()
    except BrokenPipeError:
        # The child may have refused the command before reading the prompt.
        # Its exit status and stderr are the report, not this broken pipe.
        pass
    except OSError as caught:
        error = caught
    finally:
        try:
            stream.close()
        except OSError:
            pass
    return error


def _decode(data: bytes, what: str) -> str:
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise HarnessError(f"lh {what} was not valid UTF-8: {error}") from error


def _take_session_line(text: str) -> tuple[str | None, str]:
    """Remove the leading `session ID` line and return both it and the rest."""

    lines = text.splitlines(keepends=True)
    if not lines:
        return None, text
    plain = lines[0].rstrip("\r\n")
    if not plain.startswith("session "):
        return None, text
    candidate = plain[len("session ") :]
    if not candidate or any(char.isspace() for char in candidate):
        return None, text
    return candidate, "".join(lines[1:])


def _strip_final_newline(text: str) -> str:
    if text.endswith("\n"):
        return text[:-1]
    return text


def _outcome(exit_code: int) -> Outcome:
    if exit_code == 0:
        return Outcome.COMPLETED
    if exit_code == 4:
        return Outcome.APPROVAL_REQUIRED
    if exit_code == 130:
        return Outcome.CANCELLED
    return Outcome.FAILED


class Run:
    """One owned `lh run` process and its one external turn."""

    def __init__(
        self,
        process: subprocess.Popen[bytes],
        *,
        expected_new: bool,
        requested_session: str | None,
        limit: int = MAX_OUTPUT_BYTES,
    ) -> None:
        self._process = process
        self._expected_new = expected_new
        self._requested_session = requested_session
        self._limit = limit
        self._lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._result: RunResult | None = None
        self._reader_errors: dict[str, HarnessError] = {}
        self._writer_errors: list[OSError] = []
        self._stdout = b""
        self._stderr = b""
        self._threads: list[threading.Thread] = []
        self._limit_cancelled = False
        self._kill_timer: threading.Timer | None = None

        self._start_readers()

    def _begin_write(self, data: bytes) -> None:
        stdin = self._process.stdin
        if stdin is None:
            raise HarnessError("lh process has no stdin pipe for its prompt")
        writer = threading.Thread(
            target=self._write_prompt,
            args=(stdin, data),
            name="lh-stdin",
            daemon=True,
        )
        self._threads.append(writer)
        writer.start()

    def _write_prompt(self, stream: Any, data: bytes) -> None:
        error = _writer(stream, data)
        if error is not None:
            with self._state_lock:
                self._writer_errors.append(error)

    def _start_readers(self) -> None:
        stdout_thread = threading.Thread(
            target=self._read_stream,
            args=(self._process.stdout, "stdout"),
            name="lh-stdout",
            daemon=True,
        )
        stderr_thread = threading.Thread(
            target=self._read_stream,
            args=(self._process.stderr, "stderr"),
            name="lh-stderr",
            daemon=True,
        )
        self._threads = [stdout_thread, stderr_thread]
        for thread in self._threads:
            thread.start()

    def _read_stream(self, stream: Any, which: str) -> None:
        data, error = _reader(stream, self._limit, which, self._output_limit)
        with self._state_lock:
            if which == "stdout":
                self._stdout = data
            else:
                self._stderr = data
            if error is not None:
                self._reader_errors[which] = error

    def _output_limit(self) -> None:
        with self._state_lock:
            first = not self._limit_cancelled
            self._limit_cancelled = True
        if not first:
            return
        self._signal_cancel()
        if self._process.poll() is None:
            timer = threading.Timer(CANCEL_GRACE_SECONDS, self._kill)
            timer.daemon = True
            self._kill_timer = timer
            timer.start()

    def _kill(self) -> None:
        try:
            self._process.kill()
        except OSError:
            pass

    def _signal_cancel(self) -> None:
        if self._process.poll() is not None:
            return
        try:
            self._process.send_signal(signal.SIGINT)
        except OSError:
            pass

    def cancel(self) -> None:
        """Ask the owned run to withdraw its prompt or stop its turn.

        This only sends the request. Call `wait()` to observe its end.
        """

        self._signal_cancel()

    def wait(self) -> RunResult:
        """Wait for the process and return its one result."""

        with self._lock:
            if self._result is not None:
                return self._result

            exit_code = self._process.wait()
            for thread in self._threads:
                thread.join()
            with self._state_lock:
                timer = self._kill_timer
                reader_errors = [
                    self._reader_errors[which]
                    for which in ("stdout", "stderr")
                    if which in self._reader_errors
                ]
                writer_errors = list(self._writer_errors)
            if timer is not None:
                timer.cancel()

            if reader_errors:
                raise reader_errors[0]

            stdout = _decode(self._stdout, "stdout")
            stderr = _decode(self._stderr, "stderr")
            if writer_errors:
                raise HarnessError(
                    f"could not write lh prompt: {writer_errors[0]}",
                    exit_code=exit_code,
                    stderr=stderr.strip() or None,
                )

            session = self._requested_session
            error_text = stderr
            if self._expected_new:
                found, error_text = _take_session_line(stderr)
                if found is not None:
                    session = found
                elif exit_code == 0:
                    raise HarnessError(
                        "lh run created a session but printed no session id",
                        exit_code=exit_code,
                        stderr=stderr,
                    )

            result = RunResult(
                session=session,
                outcome=_outcome(exit_code),
                exit_code=exit_code,
                reply=_strip_final_newline(stdout),
                error=error_text.strip() or None,
            )
            self._result = result
            return result


def _brief_required_string(brief: Mapping[str, Any], field: str) -> str:
    value = brief.get(field)
    if not isinstance(value, str):
        raise HarnessError(f"lh sessions returned a brief with non-string {field!r}")
    return value


def _brief_optional_string(brief: Mapping[str, Any], field: str) -> str | None:
    value = brief.get(field)
    if value is None:
        return None
    if not isinstance(value, str):
        raise HarnessError(f"lh sessions returned a brief with non-string {field!r}")
    return value


def _brief_bool(brief: Mapping[str, Any], field: str) -> bool:
    value = brief.get(field, False)
    if not isinstance(value, bool):
        raise HarnessError(f"lh sessions returned a brief with non-boolean {field!r}")
    return value


def _brief_turns(brief: Mapping[str, Any]) -> int:
    value = brief.get("turns", 0)
    if isinstance(value, bool) or not isinstance(value, int):
        raise HarnessError("lh sessions returned a brief with a non-integer 'turns'")
    return value


def _status_from_brief(brief: Mapping[str, Any]) -> SessionStatus:
    ended = brief.get("ended")
    if ended is not None and not isinstance(ended, Mapping):
        raise HarnessError("lh sessions returned a brief with a non-object ended field")

    ended_outcome = None
    ended_error = None
    if ended is not None:
        ended_outcome = _brief_optional_string(ended, "outcome")
        ended_error = _brief_optional_string(ended, "error")

    return SessionStatus(
        id=_brief_required_string(brief, "id"),
        name=_brief_optional_string(brief, "name"),
        profile=_brief_required_string(brief, "profile"),
        model=_brief_required_string(brief, "model"),
        archived=_brief_bool(brief, "archived"),
        attended=_brief_bool(brief, "attended"),
        phase=_brief_optional_string(brief, "phase"),
        turns=_brief_turns(brief),
        ended_outcome=ended_outcome,
        ended_error=ended_error,
        fault=_brief_optional_string(brief, "fault"),
        raw=brief,
    )


class Harness:
    """The CLI-level external session client."""

    def __init__(
        self,
        binary: str | os.PathLike[str] = "lh",
        *,
        state_dir: str | os.PathLike[str] | None = None,
        config: str | os.PathLike[str] | None = None,
        host: str | None = None,
        env: Mapping[str, str] | None = None,
    ) -> None:
        """Build a client. Paths are absolute so a call's cwd cannot move them.

        When `env` is given it is the child's entire environment, not an
        overlay on the current one.
        """

        binary = os.fspath(binary)
        if not isinstance(binary, str) or not binary:
            raise ValueError("binary must be a non-empty string")
        if "/" in binary:
            binary = os.path.abspath(binary)
        if state_dir is not None and host is not None:
            raise ValueError("state_dir and host are mutually exclusive")
        if config is not None and host is not None:
            raise ValueError(
                "config and host are mutually exclusive: --host uses the remote configuration"
            )
        if host is not None and (not isinstance(host, str) or not host):
            raise ValueError("host must be a non-empty command string")
        self.binary = binary
        self.state_dir = _absolute_path("state_dir", state_dir) if state_dir is not None else None
        self.config = _absolute_path("config", config) if config is not None else None
        self.host = host
        if env is not None:
            self.env = dict(env)
            if not all(
                isinstance(key, str) and isinstance(value, str)
                for key, value in self.env.items()
            ):
                raise ValueError("env keys and values must be strings")
        else:
            self.env = None

    def _connection_args(self) -> list[str]:
        args: list[str] = []
        if self.config is not None:
            args.append(f"--config={self.config}")
        if self.state_dir is not None:
            args.append(f"--state-dir={self.state_dir}")
        elif self.host is not None:
            args.append(f"--host={self.host}")
        return args

    def _metadata(
        self,
        command: str,
        args: Sequence[str],
        *,
        cwd: str | os.PathLike[str] | None = None,
    ) -> subprocess.CompletedProcess[bytes]:
        argv = [self.binary, command, *self._connection_args(), *args]
        try:
            process = subprocess.Popen(
                argv,
                cwd=cwd,
                env=self.env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        except OSError as error:
            raise HarnessError(f"could not start {self.binary}: {error}") from error

        captured: dict[str, bytes] = {}
        errors: dict[str, HarnessError] = {}
        lock = threading.Lock()

        def stop() -> None:
            try:
                process.kill()
            except OSError:
                pass

        def drain(stream: Any, which: str) -> None:
            data, error = _reader(stream, MAX_OUTPUT_BYTES, f"{command} {which}", stop)
            with lock:
                captured[which] = data
                if error is not None:
                    errors[which] = error

        assert process.stdout is not None and process.stderr is not None
        threads = [
            threading.Thread(
                target=drain,
                args=(process.stdout, "stdout"),
                name=f"lh-{command}-stdout",
                daemon=True,
            ),
            threading.Thread(
                target=drain,
                args=(process.stderr, "stderr"),
                name=f"lh-{command}-stderr",
                daemon=True,
            ),
        ]
        for thread in threads:
            thread.start()

        timed_out = False
        try:
            returncode = process.wait(timeout=CLI_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired:
            timed_out = True
            stop()
            process.wait()
        except BaseException:
            stop()
            process.wait()
            for thread in threads:
                thread.join()
            raise

        for thread in threads:
            thread.join()
        if timed_out:
            raise HarnessError(f"lh {command} took longer than {CLI_TIMEOUT_SECONDS} s")
        for which in ("stdout", "stderr"):
            if which in errors:
                raise errors[which]
        if returncode != 0:
            stderr = _decode(captured.get("stderr", b""), f"{command} stderr").strip()
            raise HarnessError(
                f"lh {command} exited {returncode}: {stderr or '<no diagnostic>'}",
                exit_code=returncode,
                stderr=stderr or None,
            )
        return subprocess.CompletedProcess(
            argv,
            returncode,
            captured.get("stdout", b""),
            captured.get("stderr", b""),
        )

    @staticmethod
    def _settle_args(
        *,
        profile: str | None,
        model: str | None,
        name: str | None,
        effort: str | None,
        shells: Sequence[str],
    ) -> list[str]:
        args: list[str] = []
        if profile is not None:
            args.append(f"--profile={profile}")
        if model is not None:
            args.append(f"--model={model}")
        if name is not None:
            args.append(f"--name={name}")
        if effort is not None:
            args.append(f"--effort={effort}")
        for shell in shells:
            args.append(f"--shell={shell}")
        return args

    def _spawn_run(
        self,
        session: str | None,
        prompt: str | None,
        *,
        continue_turn: bool,
        timeout: int,
        profile: str | None,
        model: str | None,
        name: str | None,
        effort: str | None,
        shells: Sequence[str],
        auto: bool,
        listed: bool,
        cwd: str | os.PathLike[str] | None,
    ) -> Run:
        timeout = _validate_timeout(timeout)
        if session is not None:
            if session == "new":
                raise ValueError("use session=None to create a new session")
            session = _session_id(session)
        if prompt is not None and not isinstance(prompt, str):
            raise ValueError("prompt must be a string")
        profile = _optional_text("profile", profile)
        model = _optional_text("model", model)
        name = _optional_text("name", name)
        effort = _optional_text("effort", effort)
        shells = _shell_values(shells)
        if auto and session is not None:
            raise ValueError("auto is accepted only for a new session")
        if listed and session is not None:
            raise ValueError("listed is accepted only for a new session")
        if session is not None and len(shells) > 1:
            raise ValueError("an existing session accepts at most one shell")
        if continue_turn and prompt is not None:
            raise ValueError("continue_turn takes no prompt")
        if not continue_turn and prompt is None:
            raise ValueError("send needs a prompt")
        if continue_turn and session is None:
            raise ValueError("continue_turn needs an existing session")

        named = "new" if session is None else session
        args = [self.binary, "run", *self._connection_args(), f"--session={named}"]
        args.extend(
            self._settle_args(
                profile=profile,
                model=model,
                name=name,
                effort=effort,
                shells=shells,
            )
        )
        args.append(f"--timeout={timeout}")
        if auto:
            args.append("--auto")
        if listed:
            args.append("--listed")

        stdin_data: bytes | None
        if continue_turn:
            args.append("--continue")
            stdin_data = None
        else:
            args.append("--prompt-file=-")
            try:
                stdin_data = prompt.encode("utf-8")
            except UnicodeEncodeError as error:
                raise ValueError(f"prompt cannot be encoded as UTF-8: {error}") from error

        return self._start(
            args,
            stdin_data=stdin_data,
            cwd=cwd,
            expected_new=session is None,
            requested_session=session,
        )

    def _start(
        self,
        args: Sequence[str],
        *,
        stdin_data: bytes | None,
        cwd: str | os.PathLike[str] | None,
        expected_new: bool,
        requested_session: str | None,
    ) -> Run:
        try:
            process = subprocess.Popen(
                list(args),
                cwd=cwd,
                env=self.env,
                stdin=subprocess.PIPE if stdin_data is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        except OSError as error:
            raise HarnessError(f"could not start {self.binary}: {error}") from error

        try:
            run = Run(
                process,
                expected_new=expected_new,
                requested_session=requested_session,
                limit=MAX_OUTPUT_BYTES,
            )
            if stdin_data is not None:
                run._begin_write(stdin_data)
        except BaseException:
            try:
                process.kill()
            except OSError:
                pass
            process.wait()
            raise
        return run

    def send(
        self,
        session: str | None,
        prompt: str,
        *,
        timeout: int = DEFAULT_TIMEOUT_SECONDS,
        profile: str | None = None,
        model: str | None = None,
        name: str | None = None,
        effort: str | None = None,
        shells: Sequence[str] = (),
        auto: bool = False,
        listed: bool = False,
        cwd: str | os.PathLike[str] | None = None,
    ) -> Run:
        """Start one prompt, creating a new session when `session` is None."""

        return self._spawn_run(
            session,
            prompt,
            continue_turn=False,
            timeout=timeout,
            profile=profile,
            model=model,
            name=name,
            effort=effort,
            shells=shells,
            auto=auto,
            listed=listed,
            cwd=cwd,
        )

    def continue_turn(
        self,
        session: str,
        *,
        timeout: int = DEFAULT_TIMEOUT_SECONDS,
        profile: str | None = None,
        model: str | None = None,
        name: str | None = None,
        effort: str | None = None,
        shells: Sequence[str] = (),
        cwd: str | os.PathLike[str] | None = None,
    ) -> Run:
        """Ask an existing session to continue a failed, stopped or cut turn."""

        return self._spawn_run(
            session,
            None,
            continue_turn=True,
            timeout=timeout,
            profile=profile,
            model=model,
            name=name,
            effort=effort,
            shells=shells,
            auto=False,
            listed=False,
            cwd=cwd,
        )

    def sessions(self) -> list[SessionStatus]:
        """List every saved session, including archived ones."""

        completed = self._metadata("sessions", ["--json"])
        text = _decode(completed.stdout, "sessions stdout")
        sessions: list[SessionStatus] = []
        for number, line in enumerate(text.splitlines(), start=1):
            if not line.strip():
                continue
            try:
                brief = json.loads(line)
            except json.JSONDecodeError as error:
                raise HarnessError(
                    f"lh sessions returned invalid JSON on line {number}: {error}"
                ) from error
            if not isinstance(brief, dict):
                raise HarnessError(f"lh sessions returned a non-object on line {number}")
            sessions.append(_status_from_brief(brief))
        return sessions

    def status(self, session: str) -> SessionStatus | None:
        """Return a snapshot of one exact session id, or None if it is not saved."""

        session = _session_id(session)
        for status in self.sessions():
            if status.id == session:
                return status
        return None

    def fork(
        self,
        session: str,
        *,
        profile: str | None = None,
        model: str | None = None,
        name: str | None = None,
        effort: str | None = None,
        shell: str | None = None,
        listed: bool = False,
        cwd: str | os.PathLike[str] | None = None,
    ) -> str:
        """Copy a session and its descendants as a new independent root."""

        session = _session_id(session)
        profile = _optional_text("profile", profile)
        model = _optional_text("model", model)
        name = _optional_text("name", name)
        effort = _optional_text("effort", effort)
        shell_value = _optional_text("shell", shell)
        args: list[str] = []
        args.extend(
            self._settle_args(
                profile=profile,
                model=model,
                name=name,
                effort=effort,
                shells=[] if shell_value is None else [shell_value],
            )
        )
        if listed:
            args.append("--listed")
        args.extend(["--", session])
        completed = self._metadata("fork", args, cwd=cwd)
        text = _decode(completed.stdout, "fork stdout").strip()
        lines = [line for line in text.splitlines() if line.strip()]
        if len(lines) != 1:
            raise HarnessError(f"lh fork printed {len(lines)} ids instead of one")
        return lines[0].strip()

    def archive(
        self,
        session: str,
        *,
        cwd: str | os.PathLike[str] | None = None,
    ) -> None:
        """Put one session and its descendants away, keeping them."""

        session = _session_id(session)
        self._metadata("archive", ["--", session], cwd=cwd)

    def delete(
        self,
        session: str,
        *,
        cwd: str | os.PathLike[str] | None = None,
    ) -> None:
        """Delete one idle session and its descendants; its files are gone."""

        session = _session_id(session)
        self._metadata("delete", ["--", session], cwd=cwd)

    def restore(
        self,
        session: str,
        *,
        cwd: str | os.PathLike[str] | None = None,
    ) -> None:
        """Bring an archived root back into the list."""

        session = _session_id(session)
        self._metadata("restore", ["--", session], cwd=cwd)


__all__ = [
    "DEFAULT_TIMEOUT_SECONDS",
    "Harness",
    "HarnessError",
    "MAX_OUTPUT_BYTES",
    "MAX_TIMEOUT_SECONDS",
    "Outcome",
    "Run",
    "RunResult",
    "SessionStatus",
]
