#!/usr/bin/env python3
"""Audit v30 lh session logs: counts, turns, retries, tokens, cost, failures.

Every fact here is structure: a record's type, a status, a name, a number, a
session id. Content never reaches the report, because no field that holds it is
ever read: no message, prompt, instructions, command, tool output, argument,
failure detail, file path, secret, or header. The only names printed are
session ids, which are directory names lh chose, and the model and profile the
log itself records. A field that should name one of them but does not is
reported as `other`, never as itself.

Reading never follows a link. A symlinked session directory, `agents`
directory, or `log.jsonl` is skipped and counted; a log is opened with
`O_NOFOLLOW` and read only as a regular file. A torn last line, a malformed
line, and an over-long line are counted, never fatal. `--lines ID=N` reads the
first `N` lines of one session, so an audit of a live, growing log is a
reproducible prefix of it.

    usage: audit-sessions.py [STATE_DIR] [--lines ID=N]... [--json] [--include-archive]

`STATE_DIR` is the directory that holds `sessions` and `archive`: the argument,
else `$XDG_STATE_HOME/lh`, else `~/.local/state/lh`. `--json` prints the same
facts as one JSON object instead of the text report. Ids are listed by name up
to MAX_LISTED, with the count of all of them beside them.
"""

import argparse
import errno
import json
import math
import os
import stat
import sys
from urllib.parse import urlsplit

# The log format this auditor reads: `VERSION` in
# `crates/session/src/record.rs`, which a format change bumps.
VERSION = 37

# Every record a v30 log may hold, as `Record` names them. One of another type
# is no record this auditor knows, and is counted rather than read.
TYPES = frozenset({
    "session",
    "frame",
    "settings",
    "grant",
    "input",
    "withdrawn",
    "started",
    "message",
    "attempt",
    "withheld",
    "policy",
    "edit",
    "rewind",
    "child",
    "completion",
    "done",
    "resume",
})

# The log's name in its session's directory, and where an agent's session
# lives under the session that began it.
LOG = "log.jsonl"
AGENTS = "agents"

# The directories under the state directory that hold sessions. `archive`
# holds those a person put away, and is read only when asked.
SESSIONS = "sessions"
ARCHIVE = "archive"

# The most bytes one record may have, with room for its newline: a longer
# line is not a record and is skipped. This is the daemon's `RECORD_LIMIT`
# plus one line of slack.
MAX_LINE = 16 * 1024 * 1024 + 64 * 1024

# How much of such a line is read and dropped before it is given up.
MAX_DRAIN = 64 * MAX_LINE

# The most names a session id may have: an id is at most 128 bytes, so at
# most 64 `/`-separated parts. A deeper tree is no tree lh writes.
MAX_DEPTH = 64

# The most session ids a report names: the counts beside them are of all.
MAX_LISTED = 20

# Faults another attempt may cure, as `session::retry::transient` says: what
# left no reply and may leave one on a repeat.
TRANSIENT = frozenset({
    "LookupFailed",
    "ConnectFailed",
    "ConnectLimit",
    "TransportFailed",
    "RequestTimeout",
    "IncompleteStream",
    "Suspended",
    "EmptyResponse",
    "ProviderError",
    "InvalidToolCall",
    "DuplicateToolCall",
    "ToolLimit",
})

# The statuses whose failure is worth a repeat: every server fault, and a
# request the far side refused too early or too often.
SERVER = range(500, 600)
RETRYABLE_STATUS = frozenset({408, 425, 429})

# A cancel that reported its usage was still metered; one that did not may
# have spent more than it said.
CANCELLED = "Cancelled"

# What a report calls a name or a number that a record does not hold: never
# the value itself, which may be anything.
OTHER = "other"

# What a report calls a name or a model a session had not set yet.
UNKNOWN = "unknown"


def whole(value):
    """A count from a record: a whole number, or zero when it is not one."""
    if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
        return value
    return 0


def dollars(value):
    """A cost from a record, in USD: none when it is not a sum of money."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    if not math.isfinite(value) or not 0.0 <= value <= 1_000_000.0:
        return None
    return float(value)


def name(value):
    """A record's name: an error name, an outcome. Anything else is no name,
    and is reported as one."""
    if not isinstance(value, str) or not 0 < len(value) <= 64:
        return OTHER
    if not all(ch.isascii() and (ch.isalnum() or ch == "_") for ch in value):
        return OTHER
    return value


def label(value):
    """A model or a profile, as a person wrote it in configuration: a short
    printable name. Anything else is reported as `other`."""
    if not isinstance(value, str) or not 0 < len(value) <= 64:
        return OTHER
    if not value.isprintable() or value != value.strip():
        return OTHER
    return value


def reason(error):
    """Why a file or a directory could not be read, as the system names it:
    never the path it names."""
    return errno.errorcode.get(error.errno, "OSError") if error.errno else type(error).__name__


def transient(error, status):
    """Whether another attempt could cure this failure."""
    if error == "HttpStatus":
        return status in RETRYABLE_STATUS or status in SERVER
    return error in TRANSIENT


class Counter:
    """Named counts, printed by name."""

    def __init__(self):
        self.counts = {}

    def add(self, key, by=1):
        self.counts[key] = self.counts.get(key, 0) + by

    def render(self):
        return {key: count for key, count in sorted(self.counts.items())}


def host_label(value):
    """Extract only the sanitized hostname from an HTTP(S) endpoint URL."""
    if not isinstance(value, str) or not value:
        return UNKNOWN
    try:
        parsed = urlsplit(value)
    except ValueError:
        return OTHER
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        return OTHER
    return label(parsed.hostname)


def first_ms(stretch):
    """The first of a record's `[first, last]` milliseconds, or None."""
    whole = lambda ms: isinstance(ms, int) and not isinstance(ms, bool) and ms >= 0
    if isinstance(stretch, list) and len(stretch) == 2 and all(map(whole, stretch)):
        return stretch[0]
    return None


def percentile(samples, pct):
    """Nearest-rank integer percentile of a list of non-negative ints."""
    if not samples:
        return 0
    ordered = sorted(samples)
    idx = max(0, min(len(ordered) - 1, math.ceil(pct / 100.0 * len(ordered)) - 1))
    return ordered[idx]


class ProviderHealth:
    """Per-(wire, host, model) latency, stall, and retry-cascade counters."""

    def __init__(self):
        self.attempts = 0
        self.errors = 0
        self.timeout_status_0 = 0
        self.timeout_status_200 = 0
        self.http_400_after_retry = 0
        self.ms = []
        self.output_ms = []
        self.gap_ms = []

    def record(self, record, named, status, after_transient):
        self.attempts += 1
        if named is not None and named != CANCELLED:
            self.errors += 1
            if named == "RequestTimeout":
                if status == 0:
                    self.timeout_status_0 += 1
                elif status == 200:
                    self.timeout_status_200 += 1
        if status == 400 and after_transient:
            self.http_400_after_retry += 1
        dur = record.get("ms")
        if isinstance(dur, int) and not isinstance(dur, bool) and dur >= 0:
            self.ms.append(dur)
        # Each is `[first, last]`: when that output first and last grew. The
        # gap is how long output ran before the answer began.
        out_ms = first_ms(record.get("output_ms"))
        if out_ms is not None:
            self.output_ms.append(out_ms)
            ans_ms = first_ms(record.get("answer_ms"))
            if ans_ms is not None and ans_ms >= out_ms:
                self.gap_ms.append(ans_ms - out_ms)

    def render(self):
        return {
            "attempts": self.attempts,
            "errors": self.errors,
            "timeout_status_0": self.timeout_status_0,
            "timeout_status_200": self.timeout_status_200,
            "http_400_after_retry": self.http_400_after_retry,
            "ms_p50": percentile(self.ms, 50),
            "ms_p95": percentile(self.ms, 95),
            "ms_max": max(self.ms) if self.ms else 0,
            "output_ms_p95": percentile(self.output_ms, 95),
            "gap_ms_p95": percentile(self.gap_ms, 95),
            "gap_ms_max": max(self.gap_ms) if self.gap_ms else 0,
        }


class Totals:
    """Token and cost sums: for one model, one profile, or every session."""

    def __init__(self):
        self.prompt = 0
        self.cached = 0
        self.cache_write = 0
        self.completion = 0
        self.reasoning = 0
        self.unpriced_tokens = 0
        self.reported = 0.0
        self.estimated = 0.0
        self.unmeasured = 0

    def metered(self, usage, estimate):
        """Add one exchange's usage, priced as its record says it was: the
        provider's cost, else the estimate recorded with it. A reported zero
        against real tokens prices nothing, and is no price."""
        prompt = whole(usage.get("prompt_tokens"))
        completion = whole(usage.get("completion_tokens"))
        read = whole(usage.get("cached_tokens"))
        write = whole(usage.get("cache_write_tokens"))
        reasoning = whole(usage.get("reasoning_tokens"))
        if read + write > prompt:
            read = write = 0
        if reasoning > completion:
            reasoning = 0
        self.prompt += prompt
        self.completion += completion
        self.cached += read
        self.cache_write += write
        self.reasoning += reasoning
        reported = dollars(usage.get("cost"))
        if reported is not None and (reported != 0.0 or prompt == completion == 0):
            self.reported += reported
            return
        estimated = dollars(estimate)
        if estimated is not None:
            self.estimated += estimated
            return
        self.unpriced_tokens += prompt + completion

    def unmeasured_attempt(self):
        """One exchange may have spent what nothing metered: every sum here is
        then a lower bound, and the report says so."""
        self.unmeasured += 1

    def render(self):
        hit = round(self.cached / self.prompt, 4) if self.prompt else 0.0
        return {
            "tokens": {
                "prompt": self.prompt,
                "cached": self.cached,
                "cache_write": self.cache_write,
                "completion": self.completion,
                "reasoning": self.reasoning,
                "cache_hit_ratio": hit,
                "unpriced_tokens": self.unpriced_tokens,
            },
            "cost": {
                "reported_usd": round(self.reported, 6),
                "estimated_usd": round(self.estimated, 6),
                "total_usd": round(self.reported + self.estimated, 6),
                "unmeasured_attempts": self.unmeasured,
            },
        }


class Log:
    """One session's `log.jsonl`, read within a stated bound and never through
    a link. `error` names why reading stopped, if it did; a torn, malformed, or
    over-long line is counted and never raised."""

    def __init__(self, path, cap=None):
        self.path = path
        self.cap = cap
        self.torn = 0
        self.malformed = 0
        self.oversized = 0
        self.error = None

    def __iter__(self):
        handle = self.open()
        if handle is None:
            return
        with handle:
            yield from self.lines(handle)

    def open(self):
        """The log as a regular file, opened without following a link."""
        try:
            descriptor = os.open(self.path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        except OSError as error:
            self.error = reason(error)
            return None
        try:
            regular = stat.S_ISREG(os.fstat(descriptor).st_mode)
        except OSError as error:
            os.close(descriptor)
            self.error = reason(error)
            return None
        if not regular:
            os.close(descriptor)
            self.error = "NotRegularFile"
            return None
        try:
            return os.fdopen(descriptor, "rb")
        except OSError as error:
            os.close(descriptor)
            self.error = reason(error)
            return None

    def lines(self, handle):
        """Each record, line by line. The cap bounds the lines read, whatever
        they turn out to hold, so a capped log is a prefix of the whole."""
        taken = 0
        while self.cap is None or taken < self.cap:
            try:
                chunk = handle.readline(MAX_LINE)
            except OSError as error:
                self.error = reason(error)
                return
            if not chunk:
                return
            taken += 1
            if not chunk.endswith(b"\n"):
                if len(chunk) < MAX_LINE:
                    # A write the process did not survive: nobody was told of
                    # it, so it is no record.
                    self.torn += 1
                    return
                self.oversized += 1
                if not self.drain(handle):
                    self.error = self.error or "RecordTooLong"
                    return
                continue
            record = parse(chunk)
            if record is None:
                self.malformed += 1
                continue
            yield record

    def drain(self, handle):
        """Read and drop the rest of an over-long line, up to MAX_DRAIN."""
        spent = 0
        while spent < MAX_DRAIN:
            try:
                chunk = handle.readline(MAX_LINE)
            except OSError as error:
                self.error = reason(error)
                return False
            if not chunk:
                return True
            spent += len(chunk)
            if chunk.endswith(b"\n"):
                return True
        return False


def parse(chunk):
    """One line's record as an object, or none when it is no record."""
    try:
        record = json.loads(chunk)
    except ValueError:
        return None
    return record if isinstance(record, dict) else None


class Audit:
    """The counters one scan fills, and the report they make."""

    def __init__(self, caps=None):
        self.caps = dict(caps or {})
        self.roots = []
        self.named = set()
        self.sessions = 0
        self.current = 0
        self.unknown_records = 0
        self.versions = Counter()
        self.other_ids = []
        self.torn = 0
        self.malformed = 0
        self.oversized = 0
        self.unreadable = 0
        self.unreadable_reasons = Counter()
        self.unreadable_ids = []
        self.links = 0
        self.without_log = 0
        self.turns_started = 0
        self.turns_done = 0
        self.stray_dones = 0
        self.outcomes = Counter()
        self.attempts = 0
        self.warm_attempts = 0
        self.turn_attempts = 0
        self.turn_attempts_max = 0
        self.retried_turns = 0
        self.with_retry = 0
        self.transient = Counter()
        self.attempt_errors = Counter()
        self.turn_errors = Counter()
        self.rate_limited = 0
        self.collisions = 0
        self.max_per_second = 0
        self.totals = Totals()
        self.models = {}
        self.profiles = {}
        self.providers = {}
        self.compaction_edits = 0
        self.summary_attempts = 0
        self.compaction_ms = 0
        self.compaction_errors = Counter()

    def named_once(self, listed, session_id):
        """Add a session id to a report list, up to MAX_LISTED of them."""
        if len(listed) < MAX_LISTED:
            listed.append(session_id)

    def counted_turn(self, attempts):
        """Record the attempts of one turn, open or done."""
        self.turn_attempts += attempts
        self.turn_attempts_max = max(self.turn_attempts_max, attempts)
        if attempts >= 2:
            self.retried_turns += 1

    def report(self):
        """Every fact this scan found, as one object."""
        total = self.totals.render()
        return {
            "log_version": VERSION,
            "roots": self.roots,
            "sessions": {
                "total": self.sessions,
                "current": self.current,
                "other": self.sessions - self.current,
                "versions": self.versions.render(),
                "other_ids": self.other_ids,
                "unknown_records": self.unknown_records,
                "torn_tails": self.torn,
                "malformed_lines": self.malformed,
                "over_long_lines": self.oversized,
                "unreadable": self.unreadable,
                "unreadable_reasons": self.unreadable_reasons.render(),
                "unreadable_ids": self.unreadable_ids,
                "links_skipped": self.links,
                "without_log": self.without_log,
                "capped": {key: self.caps[key] for key in sorted(self.caps)},
                "unused_caps": sorted(set(self.caps) - self.named),
            },
            "turns": {
                "started": self.turns_started,
                "done": self.turns_done,
                "open": self.turns_started - self.turns_done,
                "stray": self.stray_dones,
                "outcomes": self.outcomes.render(),
                "attempts": {
                    "total": self.attempts,
                    "warm": self.warm_attempts,
                    "mean": round(self.turn_attempts / self.turns_started, 3)
                    if self.turns_started
                    else 0.0,
                    "max": self.turn_attempts_max,
                    "retried": self.retried_turns,
                    "with_retry": self.with_retry,
                },
                "transient": self.transient.render(),
            },
            "rate_limit": {
                "attempts": self.rate_limited,
                "same_second_collisions": self.collisions,
                "max_per_second": self.max_per_second,
            },
            "tokens": total["tokens"],
            "cost": total["cost"],
            "models": {key: self.models[key].render() for key in sorted(self.models)},
            "profiles": {key: self.profiles[key].render() for key in sorted(self.profiles)},
            "providers": {key: self.providers[key].render() for key in sorted(self.providers)},
            "compaction": {
                "edits": self.compaction_edits,
                "summary_attempts": self.summary_attempts,
                "ms": self.compaction_ms,
                "errors": self.compaction_errors.render(),
            },
            "errors": {
                "attempts": self.attempt_errors.render(),
                "turns": self.turn_errors.render(),
            },
        }


def totals_of(table, key):
    """The totals of one model or profile, made when first seen."""
    if key not in table:
        table[key] = Totals()
    return table[key]


def health_of(table, key):
    """The provider-health bucket of one `(wire, host, model)`, made when first seen."""
    if key not in table:
        table[key] = ProviderHealth()
    return table[key]


def took(audit, record, model, profile):
    """Count one exchange's structure, tokens and cost: never its content."""
    status = whole(record.get("http_status"))
    error = record.get("error")
    named = name(error) if error is not None else None
    summary = record.get("purpose") == "summary"
    if summary:
        audit.summary_attempts += 1
    if named is not None:
        audit.attempt_errors.add(named)
        if transient(named, status):
            audit.transient.add(named)
        if summary:
            audit.compaction_errors.add(named)
    if record.get("retry_ms") is not None:
        audit.with_retry += 1
    usage = record.get("usage")
    if not isinstance(usage, dict):
        usage = None
    unknown = usage is None or (named is not None and named != CANCELLED)
    if usage is not None:
        estimate = record.get("cost_usd_estimate")
        audit.totals.metered(usage, estimate)
        totals_of(audit.models, model).metered(usage, estimate)
        totals_of(audit.profiles, profile).metered(usage, estimate)
    if unknown:
        audit.totals.unmeasured_attempt()
        totals_of(audit.models, model).unmeasured_attempt()
        totals_of(audit.profiles, profile).unmeasured_attempt()


def folded(audit, session_id, path, cap):
    """Fold one session's log into the audit's counters."""
    audit.named.add(session_id)
    log = Log(path, cap)
    model = UNKNOWN
    wire = UNKNOWN
    host = UNKNOWN
    profile = UNKNOWN
    version = None
    open_turn = None
    after_transient = False
    seconds = {}

    for index, record in enumerate(log):
        kind = record.get("type")
        if index == 0 and kind == "session":
            stated = record.get("version")
            version = stated if isinstance(stated, int) and not isinstance(stated, bool) else None
        if kind not in TYPES:
            audit.unknown_records += 1
        if kind == "attempt":
            audit.attempts += 1
            warm = record.get("purpose") == "warm" or open_turn is None
            if warm:
                # `lh warm` writes an attempt outside any turn.
                audit.warm_attempts += 1
            else:
                open_turn += 1
            took(audit, record, model, profile)
            status = whole(record.get("http_status"))
            error = record.get("error")
            named = name(error) if error is not None else None
            provider_key = "{} {} {}".format(wire, host, model)
            health_of(audit.providers, provider_key).record(
                record, named, status, (not warm) and after_transient
            )
            if not warm:
                after_transient = named is not None and transient(named, status)
            ended = whole(record.get("ended_unix_ms"))
            if status == 429:
                audit.rate_limited += 1
                if ended:
                    second = ended // 1000
                    seconds[second] = seconds.get(second, 0) + 1
        elif kind == "started":
            if open_turn is not None:
                audit.counted_turn(open_turn)
            open_turn = 0
            after_transient = False
            audit.turns_started += 1
        elif kind == "done":
            if open_turn is None:
                audit.stray_dones += 1
            else:
                audit.counted_turn(open_turn)
                open_turn = None
                audit.turns_done += 1
            after_transient = False
            audit.outcomes.add(name(record.get("outcome")))
            timing = record.get("timing")
            if isinstance(timing, dict) and isinstance(timing.get("by_phase"), dict):
                audit.compaction_ms += whole(timing["by_phase"].get("compacting"))
            failure = record.get("failure")
            if isinstance(failure, dict):
                audit.turn_errors.add(name(failure.get("error")))
        elif kind == "frame":
            model = label(record.get("model"))
            wire = name(record.get("wire")) if record.get("wire") is not None else UNKNOWN
            host = host_label(record.get("endpoint"))
        elif kind == "settings":
            profile = label(record.get("profile"))
        elif kind == "edit":
            if record.get("kind") == "compaction":
                audit.compaction_edits += 1

    if open_turn is not None:
        audit.counted_turn(open_turn)
    for count in seconds.values():
        audit.max_per_second = max(audit.max_per_second, count)
        if count > 1:
            audit.collisions += 1
    audit.torn += log.torn
    audit.malformed += log.malformed
    audit.oversized += log.oversized
    audit.sessions += 1
    if log.error is not None:
        audit.unreadable += 1
        audit.unreadable_reasons.add(log.error)
        audit.named_once(audit.unreadable_ids, session_id)
        audit.versions.add("unreadable")
        return
    if version == VERSION:
        audit.current += 1
        audit.versions.add(str(VERSION))
        return
    audit.named_once(audit.other_ids, session_id)
    audit.versions.add("none" if version is None else str(version))


def entries(path, audit):
    """The entries of one directory, by name, or none when it cannot be read."""
    try:
        with os.scandir(path) as found:
            return sorted(found, key=lambda entry: entry.name)
    except OSError as error:
        audit.unreadable_reasons.add(reason(error))
        return []


def session_dir(audit, path, session_id, depth):
    """One session directory: its log, and the session of each of its agents."""
    if depth > MAX_DEPTH:
        audit.unreadable_reasons.add("TooDeep")
        return
    log = os.path.join(path, LOG)
    if os.path.islink(log):
        audit.links += 1
    elif os.path.exists(log):
        folded(audit, session_id, log, audit.caps.get(session_id))
    else:
        audit.without_log += 1
    agents = os.path.join(path, AGENTS)
    if os.path.islink(agents):
        audit.links += 1
        return
    if not os.path.isdir(agents):
        return
    for entry in entries(agents, audit):
        if entry.is_symlink():
            audit.links += 1
        elif entry.is_dir(follow_symlinks=False):
            session_dir(audit, entry.path, session_id + "/" + entry.name, depth + 1)


def root_dir(audit, path):
    """Every session directly under one root: whether it was read."""
    if os.path.islink(path):
        audit.links += 1
        return False
    if not os.path.isdir(path):
        return False
    for entry in entries(path, audit):
        if entry.is_symlink():
            audit.links += 1
        elif entry.is_dir(follow_symlinks=False):
            session_dir(audit, entry.path, entry.name, 1)
    return True


def state_dir(named):
    """The directory that holds `sessions` and `archive`: the argument, else
    `$XDG_STATE_HOME/lh`, else `~/.local/state/lh`, as lh resolves it."""
    if named:
        return os.path.abspath(named)
    shared = os.environ.get("XDG_STATE_HOME") or ""
    if os.path.isabs(shared):
        return os.path.join(shared, "lh")
    home = os.environ.get("HOME") or ""
    if os.path.isabs(home):
        return os.path.join(home, ".local", "state", "lh")
    return ""


def capped(spec):
    """`ID=N`: the first `N` lines of session `ID`."""
    session_id, separator, count = spec.rpartition("=")
    if not separator or not session_id or not count.isdigit():
        raise argparse.ArgumentTypeError("expected ID=N, found {!r}".format(spec))
    return session_id, int(count)


def options(argv):
    """The command line."""
    parser = argparse.ArgumentParser(
        prog="audit-sessions.py",
        description="Audit v30 lh session logs: structure, tokens, cost, failures.",
    )
    parser.add_argument("state", nargs="?", metavar="STATE_DIR", default=None,
                        help="the directory that holds sessions and archive")
    parser.add_argument("--lines", action="append", type=capped, default=[], metavar="ID=N",
                        help="read only the first N lines of session ID; repeatable")
    parser.add_argument("--json", action="store_true", help="print the report as one JSON object")
    parser.add_argument("--include-archive", action="store_true", help="also scan archive")
    return parser.parse_args(argv)


def money(cost):
    """A cost as a report prints it, short above a cent and exact below."""
    if cost >= 0.01 or cost == 0.0:
        return "${:.2f}".format(cost)
    return "${:.4f}".format(cost)


def percents(ratio):
    """A cache hit ratio as a percentage."""
    return "{:.1f}%".format(ratio * 100.0)


def usage_line(tokens, cost):
    """One block of totals: its tokens and its cost, in one line."""
    text = "prompt {:,}, cached {:,} ({}), cache write {:,}, " \
           "completion {:,}, reasoning {:,}".format(
               tokens["prompt"],
               tokens["cached"],
               percents(tokens["cache_hit_ratio"]),
               tokens["cache_write"],
               tokens["completion"],
               tokens["reasoning"],
           )
    lower = "≥ " if cost["unmeasured_attempts"] > 0 or tokens["unpriced_tokens"] > 0 else ""
    return text, "{}{} ({} reported, {} estimated)".format(
        lower,
        money(cost["total_usd"]),
        money(cost["reported_usd"]),
        money(cost["estimated_usd"]),
    )


def text(report):
    """The concise report, from the same facts `--json` prints."""
    lines = ["v{} audit of lh session logs ({})".format(VERSION, ", ".join(report["roots"]))]
    sessions = report["sessions"]
    versions = ", ".join(
        "{} {}".format("v" + key if key.isdigit() else key, count)
        for key, count in sessions["versions"].items()
    )
    # One version only says what the two counts beside it say.
    detail = "; " + versions if len(sessions["versions"]) > 1 else ""
    lines.append("sessions: {:,} (v{} {:,}, older or unknown {:,}{})".format(
        sessions["total"], VERSION, sessions["current"], sessions["other"], detail))
    counts = [
        ("torn tails", sessions["torn_tails"]),
        ("malformed lines", sessions["malformed_lines"]),
        ("over-long lines", sessions["over_long_lines"]),
        ("unreadable logs", sessions["unreadable"]),
        ("links not followed", sessions["links_skipped"]),
        ("dirs without a log", sessions["without_log"]),
        ("unrecognised records", sessions["unknown_records"]),
    ]
    lines.append("  " + ", ".join("{} {:,}".format(what, count) for what, count in counts))
    reasons = ", ".join("{} {}".format(key, count)
                        for key, count in sessions["unreadable_reasons"].items())
    if reasons:
        lines.append("  unreadable why: " + reasons)
    if sessions["capped"]:
        caps = ", ".join("{}={}".format(key, count) for key, count in sessions["capped"].items())
        lines.append("  lines capped: " + caps)
    if sessions["unused_caps"]:
        lines.append("  caps naming no session: " + ", ".join(sessions["unused_caps"]))

    turns = report["turns"]
    attempts = turns["attempts"]
    lines.append("turns: {:,} started, {:,} done, {:,} open, {:,} stray".format(
        turns["started"], turns["done"], turns["open"], turns["stray"]))
    outcomes = ", ".join("{} {:,}".format(key, count) for key, count in turns["outcomes"].items())
    if outcomes:
        lines.append("  outcomes: " + outcomes)
    lines.append("  attempts: total {:,}, warm {:,}, per turn {}, at most {:,}, "
                 "retried turns {:,}, recorded retries {:,}".format(
                     attempts["total"], attempts["warm"], attempts["mean"],
                     attempts["max"], attempts["retried"], attempts["with_retry"]))
    faults = ", ".join("{} {:,}".format(key, count) for key, count in turns["transient"].items())
    if faults:
        lines.append("  transient failures: " + faults)

    limit = report["rate_limit"]
    lines.append("  429: attempts {:,}, same-second collisions {:,}, at most {:,} in a second"
                 .format(limit["attempts"], limit["same_second_collisions"],
                         limit["max_per_second"]))

    tokens, cost = usage_line(report["tokens"], report["cost"])
    lines.append("tokens: " + tokens)
    lines.append("cost: " + cost)

    compaction = report["compaction"]
    errors = ", ".join("{} {:,}".format(key, count)
                       for key, count in compaction["errors"].items())
    lines.append("compaction: edits {:,}, summary attempts {:,}, ms {:,}, failures {}"
                 .format(compaction["edits"], compaction["summary_attempts"],
                         compaction["ms"], errors or "none"))

    for section, blocks in (("model", report["models"]), ("profile", report["profiles"])):
        for key, block in blocks.items():
            tokens, cost = usage_line(block["tokens"], block["cost"])
            lines.append("{} {}: {}, cost {}".format(section, key, tokens, cost))

    for key, health in report["providers"].items():
        lines.append(
            "provider {}: attempts {:,}, errors {:,}, timeouts 0={:,}/200={:,}, "
            "400-after-retry {:,}, p95_ms {:,}, p95_gap_ms {:,}".format(
                key,
                health["attempts"],
                health["errors"],
                health["timeout_status_0"],
                health["timeout_status_200"],
                health["http_400_after_retry"],
                health["ms_p95"],
                health["gap_ms_p95"],
            )
        )

    faults = dict(report["errors"]["attempts"])
    for key, count in report["errors"]["turns"].items():
        faults[key] = faults.get(key, 0) + count
    named = ", ".join("{} {:,}".format(key, count) for key, count in sorted(faults.items()))
    if named:
        lines.append("error names: " + named)
    return "\n".join(lines)


def main(argv=None):
    """Scan, report, and say how it went."""
    found = options(argv)
    state = state_dir(found.state)
    if not state:
        print("audit: no state dir: name one, or set XDG_STATE_HOME or HOME", file=sys.stderr)
        return 1
    root = os.path.join(state, SESSIONS)
    if os.path.islink(root) or not os.path.isdir(root):
        print("audit: nothing to audit: the state dir has no sessions directory", file=sys.stderr)
        return 1

    caps = {}
    for session_id, count in found.lines:
        caps[session_id] = count
    audit = Audit(caps)
    audit.roots.append(SESSIONS)
    root_dir(audit, root)
    if found.include_archive and root_dir(audit, os.path.join(state, ARCHIVE)):
        audit.roots.append(ARCHIVE)

    report = audit.report()
    if found.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(text(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
