"""User-space orchestration patterns over the external session contract.

Teams, rosters, routing, retries and workflow shape live here in ordinary
Python. The harness sees only sessions and prompts. None of these patterns is
crash-safe: they keep their state in the running process.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Callable, Mapping, Protocol, Sequence

from lever_harness import DEFAULT_TIMEOUT_SECONDS, Outcome, RunResult


class Runnable(Protocol):
    def wait(self) -> RunResult: ...

    def cancel(self) -> None: ...


class Client(Protocol):
    def send(self, session: str | None, prompt: str, **options: object) -> Runnable: ...


def _items(
    prompts: Mapping[str, str] | Sequence[tuple[str, str]],
) -> list[tuple[str, str]]:
    if isinstance(prompts, Mapping):
        items = list(prompts.items())
    else:
        items = list(prompts)
    names = [name for name, _ in items]
    if len(set(names)) != len(names):
        raise ValueError("prompt names must be unique")
    return items


def _workspace(
    workspaces: Mapping[str, str] | None,
    name: str,
) -> str | None:
    if workspaces is None:
        return None
    return workspaces.get(name)


def _cancel_all(runs: Sequence[Runnable]) -> None:
    for run in runs:
        try:
            run.cancel()
        except Exception:
            # Cancelling is best effort while another start already failed.
            pass


def pipeline(
    client: Client,
    session: str | None,
    prompt: str,
    stages: Sequence[Callable[[str], str]],
    *,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    cwd: str | None = None,
) -> list[RunResult]:
    """Run one session through sequential stages that build on its last reply.

    Each stage receives the previous reply and returns the next prompt. The
    same session keeps its context. The loop stops at the first non-completed
    result and returns every result in order.
    """

    first = client.send(session, prompt, timeout=timeout, cwd=cwd).wait()
    results = [first]

    current = first
    for build_prompt in stages:
        if not current.ok or current.session is None:
            break
        next_prompt = build_prompt(current.reply)
        current = client.send(
            current.session,
            next_prompt,
            timeout=timeout,
            cwd=cwd,
        ).wait()
        results.append(current)

    return results


def fan_out_join(
    client: Client,
    prompts: Mapping[str, str] | Sequence[tuple[str, str]],
    *,
    workspaces: Mapping[str, str] | None = None,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, RunResult]:
    """Start every prompt in its own session, then wait for all and join in code.

    All workers start before any is awaited. Each worker is a separate root
    session; `workspaces` supplies a distinct starting directory for each
    worker that may write.
    """

    items = _items(prompts)
    runs: list[tuple[str, Runnable]] = []
    started: list[Runnable] = []
    try:
        for name, prompt in items:
            run = client.send(
                None,
                prompt,
                timeout=timeout,
                cwd=_workspace(workspaces, name),
            )
            runs.append((name, run))
            started.append(run)
    except Exception:
        _cancel_all(started)
        raise

    return {name: run.wait() for name, run in runs}


def concurrent_workers(
    client: Client,
    jobs: Mapping[str, str] | Sequence[tuple[str, str]],
    *,
    concurrency: int = 4,
    workspaces: Mapping[str, str] | None = None,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, RunResult]:
    """Run independent jobs in fresh sessions with a bounded worker count.

    Jobs run in batches: every worker in a batch starts before any in that
    batch is awaited, and the next batch starts only after the batch is done.
    This keeps the active session count at most `concurrency`.
    """

    if concurrency < 1:
        raise ValueError("concurrency must be at least 1")

    items = _items(jobs)
    results: dict[str, RunResult] = {}
    for start in range(0, len(items), concurrency):
        batch = items[start : start + concurrency]
        runs: list[tuple[str, Runnable]] = []
        started: list[Runnable] = []
        try:
            for name, prompt in batch:
                run = client.send(
                    None,
                    prompt,
                    timeout=timeout,
                    cwd=_workspace(workspaces, name),
                )
                runs.append((name, run))
                started.append(run)
        except Exception:
            _cancel_all(started)
            raise

        for name, run in runs:
            results[name] = run.wait()

    return results


@dataclass(frozen=True)
class ReviewOutcome:
    """Where a review loop stopped and what the two sessions last said."""

    approved: bool
    rounds: int
    author_session: str | None
    reviewer_session: str | None
    author_reply: str
    review_reply: str
    results: tuple[RunResult, ...]


def approved_marker(reply: str) -> bool:
    """The default review convention: a reply that begins with APPROVED."""

    return reply.strip().upper().startswith("APPROVED")


def _default_revision(_draft: str, review: str) -> str:
    return f"Revise your answer after this review:\n{review}"


def review_loop(
    client: Client,
    work_prompt: str,
    make_review: Callable[[str], str],
    *,
    make_revision: Callable[[str, str], str] = _default_revision,
    is_approved: Callable[[str], bool] = approved_marker,
    max_rounds: int = 3,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    cwd: str | None = None,
) -> ReviewOutcome:
    """Have one author session revise until a reviewer session approves.

    The author and reviewer are separate root sessions. `make_review` gets
    the author's latest reply and returns the reviewer's prompt. When not
    approved, `make_revision` gets the draft and review and returns the
    author's next prompt. The loop stops at a non-completed result or after
    `max_rounds` reviews.
    """

    if max_rounds < 1:
        raise ValueError("max_rounds must be at least 1")

    results: list[RunResult] = []
    author = client.send(
        None,
        work_prompt,
        timeout=timeout,
        cwd=cwd,
    ).wait()
    results.append(author)
    author_session = author.session
    author_reply = author.reply
    if not author.ok or author_session is None:
        return ReviewOutcome(
            approved=False,
            rounds=0,
            author_session=author_session,
            reviewer_session=None,
            author_reply=author_reply,
            review_reply="",
            results=tuple(results),
        )

    reviewer_session: str | None = None
    review_reply = ""
    for round_number in range(1, max_rounds + 1):
        review = client.send(
            reviewer_session,
            make_review(author_reply),
            timeout=timeout,
            cwd=cwd,
        ).wait()
        results.append(review)
        reviewer_session = review.session or reviewer_session
        review_reply = review.reply
        if not review.ok or reviewer_session is None:
            return ReviewOutcome(
                approved=False,
                rounds=round_number,
                author_session=author_session,
                reviewer_session=reviewer_session,
                author_reply=author_reply,
                review_reply=review_reply,
                results=tuple(results),
            )

        if is_approved(review_reply):
            return ReviewOutcome(
                approved=True,
                rounds=round_number,
                author_session=author_session,
                reviewer_session=reviewer_session,
                author_reply=author_reply,
                review_reply=review_reply,
                results=tuple(results),
            )

        if round_number == max_rounds:
            break

        author = client.send(
            author_session,
            make_revision(author_reply, review_reply),
            timeout=timeout,
            cwd=cwd,
        ).wait()
        results.append(author)
        author_session = author.session or author_session
        author_reply = author.reply
        if not author.ok:
            return ReviewOutcome(
                approved=False,
                rounds=round_number,
                author_session=author_session,
                reviewer_session=reviewer_session,
                author_reply=author_reply,
                review_reply=review_reply,
                results=tuple(results),
            )

    return ReviewOutcome(
        approved=False,
        rounds=max_rounds,
        author_session=author_session,
        reviewer_session=reviewer_session,
        author_reply=author_reply,
        review_reply=review_reply,
        results=tuple(results),
    )


@dataclass(frozen=True)
class Task:
    """One unit of work the supervisor assigns to a role in the team."""

    id: str
    role: str
    prompt: str


@dataclass(frozen=True)
class TaskOutcome:
    task: Task
    profile: str
    attempts: int
    result: RunResult


def supervisor(
    client: Client,
    team: Mapping[str, str],
    tasks: Sequence[Task],
    *,
    attempts: int = 2,
    workspaces: Mapping[str, str] | None = None,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, TaskOutcome]:
    """Route tasks to roles, run each in a fresh session, and retry failures.

    `team` is ordinary data mapping a role name to a harness profile. A
    failed attempt (outcome `failed`) is retried in a fresh session with the
    previous error in the prompt; an approval-required, cancelled or other
    non-failed attempt is terminal. The mapping stays in the caller's code,
    not in harness configuration.
    """

    if attempts < 1:
        raise ValueError("attempts must be at least 1")
    task_ids = [task.id for task in tasks]
    if len(set(task_ids)) != len(task_ids):
        raise ValueError("task ids must be unique")

    outcomes: dict[str, TaskOutcome] = {}
    for task in tasks:
        if task.role not in team:
            raise ValueError(f"task {task.id!r} names unknown role {task.role!r}")
        profile = team[task.role]
        prompt = task.prompt
        last: RunResult | None = None
        used = 0
        for attempt in range(1, attempts + 1):
            used = attempt
            last = client.send(
                None,
                prompt,
                timeout=timeout,
                profile=profile,
                cwd=_workspace(workspaces, task.id),
            ).wait()
            if last.outcome is not Outcome.FAILED:
                break
            if attempt < attempts:
                reason = last.error or "failed"
                prompt = f"{task.prompt}\n\nThe previous attempt failed: {reason}\nTry again."
        if last is None:
            raise RuntimeError("supervisor ran no attempt for a task")
        outcomes[task.id] = TaskOutcome(
            task=task,
            profile=profile,
            attempts=used,
            result=last,
        )

    return outcomes


__all__ = [
    "Client",
    "ReviewOutcome",
    "Runnable",
    "Task",
    "TaskOutcome",
    "approved_marker",
    "concurrent_workers",
    "fan_out_join",
    "pipeline",
    "review_loop",
    "supervisor",
]
