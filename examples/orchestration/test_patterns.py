"""Offline tests for the user-space orchestration patterns."""

from __future__ import annotations

import unittest
from dataclasses import dataclass
from typing import Callable

from lever_harness import Outcome, RunResult
from patterns import (
    Task,
    approved_marker,
    concurrent_workers,
    fan_out_join,
    pipeline,
    review_loop,
    supervisor,
)


@dataclass
class Call:
    index: int
    session: str | None
    assigned: str
    prompt: str
    options: dict[str, object]

    @property
    def cwd(self) -> str | None:
        value = self.options.get("cwd")
        return value if isinstance(value, str) else None

    @property
    def profile(self) -> str | None:
        value = self.options.get("profile")
        return value if isinstance(value, str) else None


class FakeRun:
    def __init__(self, client: FakeClient, result: RunResult) -> None:
        self.client = client
        self.result = result
        self.waited = False
        self.cancelled = False

    def wait(self) -> RunResult:
        if self.result.session in self.client.wait_error_sessions:
            raise RuntimeError("wait failed")
        if not self.waited:
            self.waited = True
            self.client.finish(self.result)
        return self.result

    def cancel(self) -> None:
        if self.cancelled:
            return
        self.cancelled = True
        if not self.waited:
            self.waited = True
            self.client.finish(None)


class FakeClient:
    def __init__(
        self,
        responder: Callable[[Call], RunResult] | None = None,
    ) -> None:
        self.responder = responder
        self.calls: list[Call] = []
        self.events: list[tuple[str, str | None]] = []
        self.runs: list[FakeRun] = []
        self.wait_error_sessions: set[str] = set()
        self.active = 0
        self.max_active = 0

    def send(self, session: str | None, prompt: str, **options: object) -> FakeRun:
        index = len(self.calls)
        assigned = session if session is not None else f"session-{index}"
        call = Call(index, session, assigned, prompt, dict(options))
        self.calls.append(call)
        self.events.append(("start", prompt))
        self.active += 1
        self.max_active = max(self.max_active, self.active)

        try:
            if self.responder is None:
                result = RunResult(
                    session=assigned,
                    outcome=Outcome.COMPLETED,
                    exit_code=0,
                    reply=f"reply: {prompt}",
                    error=None,
                )
            else:
                result = self.responder(call)
        except BaseException:
            self.active -= 1
            raise
        run = FakeRun(self, result)
        self.runs.append(run)
        return run

    def finish(self, result: RunResult | None) -> None:
        self.active -= 1
        self.events.append(("wait", result.session if result is not None else None))


def completed(call: Call, reply: str) -> RunResult:
    return RunResult(call.assigned, Outcome.COMPLETED, 0, reply, None)


def failed(call: Call, error: str = "boom") -> RunResult:
    return RunResult(call.assigned, Outcome.FAILED, 1, "", error)


class PipelineTests(unittest.TestCase):
    def test_stages_share_one_session_and_receive_the_previous_reply(self) -> None:
        replies = {
            "start": "one",
            "next:one": "two",
            "last:two": "three",
        }

        def responder(call: Call) -> RunResult:
            return completed(call, replies[call.prompt])

        client = FakeClient(responder)
        results = pipeline(
            client,
            None,
            "start",
            [lambda reply: f"next:{reply}", lambda reply: f"last:{reply}"],
            timeout=12,
            cwd="/workspace",
        )

        self.assertEqual([result.reply for result in results], ["one", "two", "three"])
        self.assertEqual(len(client.calls), 3)
        self.assertIsNone(client.calls[0].session)
        self.assertEqual(client.calls[1].session, "session-0")
        self.assertEqual(client.calls[2].session, "session-0")
        self.assertTrue(all(call.cwd == "/workspace" for call in client.calls))
        self.assertTrue(all(call.options["timeout"] == 12 for call in client.calls))

    def test_a_failed_stage_stops_the_pipeline_and_is_returned(self) -> None:
        def responder(call: Call) -> RunResult:
            if call.prompt == "second":
                return failed(call)
            return completed(call, "first")

        client = FakeClient(responder)
        results = pipeline(client, None, "first", [lambda _reply: "second", lambda _reply: "third"])
        self.assertEqual(len(results), 2)
        self.assertEqual(results[-1].outcome, Outcome.FAILED)
        self.assertEqual(len(client.calls), 2)

    def test_non_callable_stages_are_refused_before_the_first_turn(self) -> None:
        client = FakeClient()
        with self.assertRaises(ValueError):
            pipeline(client, None, "first", [lambda _reply: "next", 7])  # type: ignore[list-item]
        with self.assertRaises(ValueError):
            pipeline(client, None, "first", 7)  # type: ignore[arg-type]
        self.assertEqual(client.calls, [])


class FanOutTests(unittest.TestCase):
    def test_every_worker_starts_before_any_wait_and_each_gets_its_workspace(self) -> None:
        client = FakeClient()
        results = fan_out_join(
            client,
            {"alpha": "pa", "beta": "pb", "gamma": "pc"},
            workspaces={"alpha": "/wa", "beta": "/wb", "gamma": "/wc"},
            timeout=30,
        )

        self.assertEqual(list(results), ["alpha", "beta", "gamma"])
        self.assertTrue(all(result.ok for result in results.values()))
        self.assertEqual(
            [kind for kind, _ in client.events],
            ["start", "start", "start", "wait", "wait", "wait"],
        )
        self.assertEqual(client.max_active, 3)
        self.assertEqual(
            [call.prompt for call in client.calls],
            ["pa", "pb", "pc"],
        )
        self.assertEqual(
            [call.cwd for call in client.calls],
            ["/wa", "/wb", "/wc"],
        )
        self.assertEqual(
            [client.calls[i].assigned for i in range(3)],
            ["session-0", "session-1", "session-2"],
        )

    def test_duplicate_worker_names_are_refused(self) -> None:
        with self.assertRaises(ValueError):
            fan_out_join(FakeClient(), [("a", "pa"), ("a", "pb")])

    def test_invalid_jobs_and_workspaces_are_refused_before_starting(self) -> None:
        for jobs, workspaces in [
            ([("a", "pa"), ("a", "pb")], None),
            ([("a", "pa"), ("a", "pb", "extra")], None),
            ([{"a": "b"}], None),
            ("ab", None),
            ({"a": "pa"}, {"other": "/w"}),
            ({"a": "pa"}, {"a": ""}),
        ]:
            with self.subTest(jobs=jobs, workspaces=workspaces):
                client = FakeClient()
                with self.assertRaises(ValueError):
                    fan_out_join(client, jobs, workspaces=workspaces)  # type: ignore[arg-type]
                self.assertEqual(client.calls, [])

    def test_a_send_failure_cancels_and_waits_started_workers(self) -> None:
        def responder(call: Call) -> RunResult:
            if call.index == 1:
                raise RuntimeError("cannot start")
            return completed(call, "ok")

        client = FakeClient(responder)
        with self.assertRaises(RuntimeError):
            fan_out_join(client, {"a": "pa", "b": "pb", "c": "pc"})
        self.assertEqual(len(client.runs), 1)
        self.assertTrue(client.runs[0].cancelled)
        self.assertTrue(client.runs[0].waited)
        self.assertEqual(client.active, 0)

    def test_a_wait_failure_cancels_and_waits_every_started_worker(self) -> None:
        client = FakeClient()
        client.wait_error_sessions.add("session-0")
        with self.assertRaises(RuntimeError):
            fan_out_join(client, {"a": "pa", "b": "pb", "c": "pc"})
        self.assertEqual(len(client.runs), 3)
        self.assertTrue(all(run.cancelled and run.waited for run in client.runs))
        self.assertEqual(client.active, 0)


class ConcurrentWorkersTests(unittest.TestCase):
    def test_concurrency_bounds_the_active_sessions(self) -> None:
        client = FakeClient()
        jobs = [(f"job-{number}", f"prompt-{number}") for number in range(5)]
        results = concurrent_workers(client, jobs, concurrency=2)

        self.assertEqual(list(results), [name for name, _ in jobs])
        self.assertEqual(client.max_active, 2)
        self.assertTrue(all(result.ok for result in results.values()))
        self.assertEqual(len(client.calls), 5)

    def test_concurrency_must_be_positive(self) -> None:
        for value in (0, -1, True):
            with self.subTest(value=value):
                with self.assertRaises(ValueError):
                    concurrent_workers(FakeClient(), {"a": "pa"}, concurrency=value)

    def test_batch_wait_failure_cancels_the_batch_and_starts_no_more(self) -> None:
        client = FakeClient()
        client.wait_error_sessions.add("session-1")
        jobs = [(f"job-{number}", f"p-{number}") for number in range(3)]
        with self.assertRaises(RuntimeError):
            concurrent_workers(client, jobs, concurrency=2)
        self.assertEqual(len(client.calls), 2)
        self.assertEqual(len(client.runs), 2)
        self.assertTrue(client.runs[1].cancelled)
        self.assertEqual(client.active, 0)

    def test_unknown_workspace_is_refused_before_starting(self) -> None:
        client = FakeClient()
        with self.assertRaises(ValueError):
            concurrent_workers(client, {"a": "pa"}, workspaces={"missing": "/w"})
        self.assertEqual(client.calls, [])


class ReviewLoopTests(unittest.TestCase):
    def test_reviewer_and_author_keep_their_own_sessions_until_approval(self) -> None:
        replies = {
            "write": "draft 1",
            "review: draft 1": "NO: fix it",
            "revise: NO: fix it": "draft 2",
            "review: draft 2": "APPROVED: good",
        }

        def responder(call: Call) -> RunResult:
            return completed(call, replies[call.prompt])

        client = FakeClient(responder)
        outcome = review_loop(
            client,
            "write",
            lambda draft: f"review: {draft}",
            make_revision=lambda _draft, review: f"revise: {review}",
            max_rounds=3,
            timeout=15,
            cwd="/code",
        )

        self.assertTrue(outcome.approved)
        self.assertEqual(outcome.rounds, 2)
        self.assertEqual(outcome.author_reply, "draft 2")
        self.assertEqual(outcome.review_reply, "APPROVED: good")
        self.assertEqual(outcome.author_session, "session-0")
        self.assertEqual(outcome.reviewer_session, "session-1")
        self.assertEqual(len(outcome.results), 4)
        self.assertEqual(len(client.calls), 4)
        self.assertIsNone(client.calls[0].session)
        self.assertIsNone(client.calls[1].session)
        self.assertEqual(client.calls[2].session, "session-0")
        self.assertEqual(client.calls[3].session, "session-1")
        self.assertTrue(all(call.cwd == "/code" for call in client.calls))

    def test_max_rounds_ends_without_approval(self) -> None:
        def responder(call: Call) -> RunResult:
            if call.prompt == "write":
                return completed(call, "draft")
            if call.prompt.startswith("review:"):
                return completed(call, "NO")
            return completed(call, "draft again")

        client = FakeClient(responder)
        outcome = review_loop(
            client,
            "write",
            lambda draft: f"review: {draft}",
            make_revision=lambda _draft, _review: "revise",
            max_rounds=2,
        )
        self.assertFalse(outcome.approved)
        self.assertEqual(outcome.rounds, 2)
        self.assertEqual(len(outcome.results), 4)

    def test_non_completed_review_stops_the_loop(self) -> None:
        def responder(call: Call) -> RunResult:
            if call.prompt == "write":
                return completed(call, "draft")
            return RunResult(call.assigned, Outcome.APPROVAL_REQUIRED, 4, "", "needs a person")

        client = FakeClient(responder)
        outcome = review_loop(client, "write", lambda _draft: "review", max_rounds=3)
        self.assertFalse(outcome.approved)
        self.assertEqual(outcome.rounds, 1)
        self.assertEqual(outcome.review_reply, "")

    def test_invalid_arguments_are_refused_before_the_author_runs(self) -> None:
        client = FakeClient()
        for kwargs in [
            {"max_rounds": 0},
            {"max_rounds": True},
            {"make_review": 7},
            {"make_revision": 7},
            {"is_approved": 7},
        ]:
            reviewed = kwargs.pop("make_review", lambda _draft: "review")
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError):
                    review_loop(client, "write", reviewed, **kwargs)  # type: ignore[arg-type]
        self.assertEqual(client.calls, [])

    def test_approved_marker_requires_the_word_not_a_prefix(self) -> None:
        self.assertTrue(approved_marker("APPROVED"))
        self.assertTrue(approved_marker("  approved: good"))
        self.assertTrue(approved_marker("APPROVED. done"))
        self.assertFalse(approved_marker("APPROVEDLY no"))
        self.assertFalse(approved_marker("not approved"))


class SupervisorTests(unittest.TestCase):
    def test_roles_are_data_and_failures_retry_in_fresh_sessions(self) -> None:
        attempts = {"do": 0}

        def responder(call: Call) -> RunResult:
            if call.prompt == "do":
                attempts["do"] += 1
                return failed(call, "provider down")
            if call.prompt.startswith("do\n\nThe previous attempt failed:"):
                return completed(call, "done")
            return completed(call, "ok")

        client = FakeClient(responder)
        team = {"writer": "p-writer", "reviewer": "p-reviewer"}
        tasks = [
            Task("t1", "writer", "do"),
            Task("t2", "reviewer", "check"),
        ]
        outcomes = supervisor(
            client,
            team,
            tasks,
            attempts=2,
            workspaces={"t1": "/w1", "t2": "/w2"},
            timeout=20,
        )

        first = outcomes["t1"]
        self.assertEqual(first.profile, "p-writer")
        self.assertEqual(first.attempts, 2)
        self.assertTrue(first.result.ok)
        self.assertEqual(first.result.reply, "done")

        second = outcomes["t2"]
        self.assertEqual(second.profile, "p-reviewer")
        self.assertEqual(second.attempts, 1)
        self.assertTrue(second.result.ok)

        self.assertEqual(
            [call.profile for call in client.calls],
            ["p-writer", "p-writer", "p-reviewer"],
        )
        self.assertIsNone(client.calls[0].session)
        self.assertIsNone(client.calls[1].session, "a retry is a fresh session")
        self.assertEqual([call.cwd for call in client.calls], ["/w1", "/w1", "/w2"])
        self.assertIn("provider down", client.calls[1].prompt)

    def test_cancelled_tasks_are_not_retried(self) -> None:
        def responder(call: Call) -> RunResult:
            return RunResult(call.assigned, Outcome.CANCELLED, 130, "", "stopped")

        client = FakeClient(responder)
        outcomes = supervisor(
            client,
            {"writer": "p"},
            [Task("t1", "writer", "work")],
            attempts=3,
        )
        self.assertEqual(outcomes["t1"].attempts, 1)
        self.assertEqual(outcomes["t1"].result.outcome, Outcome.CANCELLED)

    def test_approval_required_tasks_are_not_retried(self) -> None:
        def responder(call: Call) -> RunResult:
            return RunResult(call.assigned, Outcome.APPROVAL_REQUIRED, 4, "", "approve")

        client = FakeClient(responder)
        outcomes = supervisor(
            client,
            {"writer": "p"},
            [Task("t1", "writer", "work")],
            attempts=3,
        )
        self.assertEqual(outcomes["t1"].attempts, 1)
        self.assertEqual(outcomes["t1"].result.outcome, Outcome.APPROVAL_REQUIRED)

    def test_unknown_role_and_duplicate_task_ids_are_refused(self) -> None:
        with self.assertRaises(ValueError):
            supervisor(FakeClient(), {"writer": "p"}, [Task("t1", "missing", "work")])
        with self.assertRaises(ValueError):
            supervisor(
                FakeClient(),
                {"writer": "p"},
                [Task("t1", "writer", "a"), Task("t1", "writer", "b")],
            )

    def test_the_whole_plan_is_validated_before_any_task_starts(self) -> None:
        client = FakeClient()
        with self.assertRaises(ValueError):
            supervisor(
                client,
                {"writer": "p"},
                [Task("good", "writer", "a"), Task("bad", "missing", "b")],
            )
        self.assertEqual(client.calls, [])

        client = FakeClient()
        with self.assertRaises(ValueError):
            supervisor(
                client,
                {"writer": "p"},
                [Task("t1", "writer", "a")],
                workspaces={"other": "/w"},
            )
        self.assertEqual(client.calls, [])

    def test_invalid_team_attempts_and_task_fields_are_refused(self) -> None:
        cases = [
            lambda: Task("", "writer", "work"),
            lambda: Task("t1", "", "work"),
            lambda: Task("t1", "writer", "  "),
        ]
        for build in cases:
            with self.subTest(build=build):
                with self.assertRaises(ValueError):
                    build()
        client = FakeClient()
        for kwargs in [
            {"attempts": 0},
            {"attempts": True},
            {"team": {"writer": ""}},
        ]:
            team = kwargs.get("team", {"writer": "p"})
            attempts = kwargs.get("attempts", 2)
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError):
                    supervisor(
                        client,
                        team,  # type: ignore[arg-type]
                        [Task("t1", "writer", "work")],
                        attempts=attempts,  # type: ignore[arg-type]
                    )
        self.assertEqual(client.calls, [])


if __name__ == "__main__":
    unittest.main()
