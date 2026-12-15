"""Offline tests for the user-space orchestration patterns."""

from __future__ import annotations

import unittest
from dataclasses import dataclass
from typing import Callable

from lever_harness import Outcome, RunResult
from patterns import (
    Task,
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
        return FakeRun(self, result)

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
        with self.assertRaises(ValueError):
            concurrent_workers(FakeClient(), {"a": "pa"}, concurrency=0)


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

    def test_unknown_role_and_duplicate_task_ids_are_refused(self) -> None:
        with self.assertRaises(ValueError):
            supervisor(FakeClient(), {"writer": "p"}, [Task("t1", "missing", "work")])
        with self.assertRaises(ValueError):
            supervisor(
                FakeClient(),
                {"writer": "p"},
                [Task("t1", "writer", "a"), Task("t1", "writer", "b")],
            )


if __name__ == "__main__":
    unittest.main()
