#!/usr/bin/env python3
"""Offline harness LOC: runtime / total / total + deps.

Default: this repository's current worktree, including nonignored untracked
source. --ref reads immutable Git objects using this same counter. Other
harnesses require explicit local --path or existing --cache directories.
Never clones, fetches, resets, installs, builds, or runs project code.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

TARGET = "x86_64-unknown-linux-gnu"
METRIC = "tokei code; loc-table-v1"
CODE = {".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".go", ".zig", ".py", ".sh",
        ".css", ".html", ".sql", ".astro", ".vue", ".svelte", ".kt", ".swift", ".java",
        ".c", ".h", ".cc", ".cpp", ".lua", ".nix", ".ex", ".exs"}
TEST_SEG = {"tests", "test", "__tests__", "__test__", "testdata", "fixtures", "e2e", "e2e-tests",
            "bench", "benches", "benchmarks", "spec", "specs", "__snapshots__", "snapshots",
            "testing", "mocks", "test-utils", "testutils", "testkit", "lh-testkit"}
TEST_FILE = re.compile(r"(_test\.go|\.test\.(ts|tsx|js|jsx|mjs|cjs)|\.spec\.(ts|tsx|js|jsx|mjs|cjs)"
                       r"|^tests?\.rs|_tests?\.rs|^test_.*\.py|.*_test\.py|\.snap)$")
EXCLUDE = {".git", "plan", "target", "vendor", "node_modules", ".cargo-home", ".lh-chatgpt",
           ".harness-chatgpt"}
SRC_DEP = {".rs", ".c", ".h", ".cc", ".cpp", ".cxx", ".s", ".m", ".mm"}

# name: (source, runtime dirs, test dirs, dev dirs, docs dirs, other dirs, strip, rust manifest)
H = {
 "codex":      ("https://github.com/openai/codex", ["codex-rs/"], [], [".github/", "scripts/", "bazel/", "tools/",
                "third_party/", "patches/", ".cargo/", ".vscode/", "codex-cli/"], ["docs/"], ["sdk/"], "rust", "codex-rs"),
 "goose":      ("https://github.com/aaif-goose/goose", ["crates/", "ui/"], ["evals/"], [".github/", "scripts/",
                ".devcontainer/", ".cargo/", ".blox/", ".intersect/", "bin/", "workflow_recipes/", "examples/"],
                ["documentation/"], ["services/", "oidc-proxy/", "buzz/"], "rust", "."),
 "qwen-code":  ("https://github.com/QwenLM/qwen-code", ["packages/"], ["integration-tests/", "evals/"],
                [".github/", "scripts/", "tools/", ".gemini/", ".qwen/", "integrations/", ".devcontainer/"],
                ["docs/", "docs-site/"], [], None, None),
 "cline":      ("https://github.com/cline/cline", ["apps/", "sdk/"], [], [".github/", "scripts/", ".agents/",
                ".claude/", ".clinerules/", "evals/", "apps/examples/", "sdk/examples/"], ["docs/"], [], None, None),
 "crush":      ("https://github.com/charmbracelet/crush", [""], [], [".github/", "scripts/", "schema/", ".agents/"],
                ["docs/"], [], None, None),
 "opencode":   ("https://github.com/anomalyco/opencode", ["packages/"], [], [".github/", "script/", "nix/", "infra/",
                ".husky/", ".vscode/", ".zed/", ".opencode/", "perf/", "patches/", ".devcontainer/"],
                ["packages/web/", "packages/console/", "packages/stats/", "specs/"],
                ["services/", "sdks/", "salesforce/"], None, None),
 "pi":         ("https://github.com/earendil-works/pi", ["packages/"], [], [".github/", "scripts/", "nix/",
                ".husky/", ".pi/"], [], [], None, "packages/env/daemon"),
 "fx":         ("https://github.com/vercel-labs/fx", ["src/"], ["tests/", "benchmarks/"], [".github/", "scripts/",
                ".fx/"], [], ["sdk/"], "zig", None),
 "lh":         ("local", ["src/", "crates/", "web/"], [], [".cargo-home/", ".github/", "scripts/",
                "examples/", ".cargo/", "flake.nix", "flake.lock", "Taskfile.lua", "build.rs"], ["plan/"], [], "rust", "."),
}

# ---------------------------------------------------------------- local inputs

def run(argv, cwd=None, data=None, extra_env=None):
    env = dict(os.environ, GIT_NO_LAZY_FETCH="1", GIT_TERMINAL_PROMPT="0",
               GIT_OPTIONAL_LOCKS="0", CARGO_NET_OFFLINE="true", RUSTUP_AUTO_INSTALL="0",
               COREPACK_ENABLE_NETWORK="0")
    env.update(extra_env or {})
    result = subprocess.run([str(a) for a in argv], cwd=cwd, input=data,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
    if result.returncode:
        raise ValueError("{} failed:\n{}".format(" ".join(map(str, argv)),
                         result.stderr.decode(errors="replace").strip()))
    return result.stdout


def inside(path, root):
    try:
        path.relative_to(root)
        return True
    except ValueError:
        return False


def excluded(rel):
    parts = Path(rel).parts
    return (bool(EXCLUDE & set(parts)) or (len(parts) > 1 and parts[0].startswith("session-"))
            or bool(parts and parts[0].startswith("chatgpt.json")))


def inventory(repo):
    raw = run(["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"], repo)
    return sorted({os.fsdecode(p) for p in raw.split(b"\0") if p
                   and not excluded(os.fsdecode(p))
                   and ((repo / os.fsdecode(p)).exists() or (repo / os.fsdecode(p)).is_symlink())})


def snapshot(repo, revision, dest):
    """Copy immutable blobs, without checkout hooks, filters or export-ignore."""
    entries = []
    for entry in run(["git", "ls-tree", "-rz", revision], repo).split(b"\0"):
        if not entry:
            continue
        meta, raw_name = entry.split(b"\t", 1)
        mode, kind, oid = meta.split()
        name = os.fsdecode(raw_name)
        if excluded(name):
            continue
        if kind != b"blob":
            raise ValueError("Unavailable submodule source at " + name)
        entries.append((name, mode, oid))
    blobs = run(["git", "cat-file", "--batch"], repo,
                b"".join(oid + b"\n" for _, _, oid in entries))
    pos, links = 0, []
    for name, mode, oid in entries:
        end = blobs.index(b"\n", pos)
        header = blobs[pos:end].split()
        if len(header) != 3 or header[:2] != [oid, b"blob"]:
            raise ValueError("Unavailable Git blob for " + name)
        size = int(header[2]); pos = end + 1
        content = blobs[pos:pos + size]; pos += size + 1
        dst = dest / name
        dst.parent.mkdir(parents=True, exist_ok=True)
        if mode == b"120000":
            links.append((dst, os.fsdecode(content)))
        else:
            dst.write_bytes(content)
    for dst, target in links:
        if not inside((dst.parent / target).resolve(), dest):
            raise ValueError("Snapshot symlink escapes repository: " + str(dst.relative_to(dest)))
        dst.symlink_to(target)
    return sorted(name for name, _, _ in entries)


# ---------------------------------------------------------------- text helpers

RAW_STRING = re.compile(r'(?:br|cr|r)(#*)"')
ATTRIBUTE_START = re.compile(r"#\s*\[")


def mask(text):
    """Comments and string/char contents blanked, same length."""
    out, n, i = list(text), len(text), 0
    def blank(a, b):
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i); j = n if j < 0 else j
            blank(i, j); i = j
        elif text.startswith("/*", i):
            d, j = 1, i + 2
            while j < n and d:
                if text.startswith("/*", j): d, j = d + 1, j + 2
                elif text.startswith("*/", j): d, j = d - 1, j + 2
                else: j += 1
            blank(i, j); i = j
        elif (c in "rbc" and (i == 0 or not (text[i-1].isalnum() or text[i-1] == "_"))
              and RAW_STRING.match(text, i)):
            m = RAW_STRING.match(text, i); close = '"' + m.group(1)
            j = text.find(close, m.end()); j = n if j < 0 else j + len(close)
            blank(i, j); i = j
        elif c == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\": j += 2; continue
                if text[j] == '"': j += 1; break
                j += 1
            blank(i, j); i = j
        elif c == "'":
            m = re.match(r"'(?:\\.[^']*|[^'\\])'", text[i:i+6])
            if m: blank(i, i + m.end()); i += m.end()
            else: i += 1
        else: i += 1
    return "".join(out)

def brace_span(masked, q):
    d, r, n = 0, q, len(masked)
    while r < n:
        if masked[r] == "{": d += 1
        elif masked[r] == "}":
            d -= 1
            if d == 0: return r + 1
        r += 1
    return n

def _skip_attrs(masked, j):
    while True:
        k = j
        while k < len(masked) and masked[k] in " \t\r\n": k += 1
        if ATTRIBUTE_START.match(masked, k):
            d, q = 0, k
            while q < len(masked):
                if masked[q] == "[": d += 1
                elif masked[q] == "]":
                    d -= 1
                    if d == 0: q += 1; break
                q += 1
            j = q; continue
        return j

def _is_field(masked, j):
    k = j
    m = re.compile(r"\s*pub(\s*\([^)]*\))?\s*").match(masked, k)
    if m: k = m.end()
    # Named/shorthand fields and comma-delimited unit/tuple enum variants.
    return re.compile(r"\s*[A-Za-z_][A-Za-z0-9_]*\s*(?::(?!:)|[,}]|\(|=(?!>))").match(masked, k) is not None


def _with_comma(masked, end):
    q = end
    while q < len(masked) and masked[q].isspace(): q += 1
    return q + 1 if q < len(masked) and masked[q] == "," else end


def _end_item(masked, j):
    pd, q = 0, j
    while q < len(masked):
        ch = masked[q]
        if ch in "([": pd += 1
        elif ch in ")]": pd -= 1
        elif masked.startswith("=>", q) and pd == 0:
            return _end_field(masked, j)
        elif ch == ";" and pd == 0: return q + 1
        elif ch == "{" and pd == 0:
            end = brace_span(masked, q)
            after = end
            while after < len(masked) and masked[after].isspace(): after += 1
            if masked.startswith("=>", after):
                # This brace closes a struct pattern, not the match arm body.
                return _end_field(masked, j)
            return _with_comma(masked, end)
        # Item headers still ignore commas: fn/impl/type generics are not fields.
        q += 1
    return len(masked)


def _end_field(masked, j, expression=False):
    pd = ad = 0
    q = j
    while q < len(masked):
        if pd == 0 and masked.startswith("=>", q):
            body = q + 2
            while body < len(masked) and masked[body].isspace(): body += 1
            if body < len(masked) and masked[body] == "{":
                # A block arm may omit its comma; never consume the next arm.
                return _with_comma(masked, brace_span(masked, body))
            return _end_field(masked, body, expression=True)
        ch = masked[q]
        if ch in "([{": pd += 1
        elif ch in ")]}":
            pd -= 1
            if pd < 0: return q
        elif ch == "=" and pd == 0 and ad == 0: expression = True
        elif ch == "<" and pd == 0 and (not expression or ad or q == j or masked[q-2:q] == "::"):
            ad += 1
        elif ch == ">" and pd == 0 and masked[q-1:q] not in {"-", "="}:
            ad = max(0, ad - 1)
        elif ch in ",;" and pd == 0 and ad == 0: return q + 1
        q += 1
    return len(masked)

ATTR = re.compile(r"#\s*\[\s*(?:cfg\s*\(|test\s*\])")


def positive_cfg(expr):
    """Prove a test gate; mixed production/test alternatives are NOT proof."""
    structural = mask(expr).strip()
    if structural == "test" or re.fullmatch(r'\s*feature\s*=\s*"testing"\s*', expr):
        return True
    call = re.fullmatch(r"(all|any|not)\s*\((.*)\)", structural, re.S)
    if not call or call[1] == "not":
        return False
    # Split using the mask so commas/parens inside strings cannot become gates.
    masked = mask(expr)
    start, end = masked.index("(") + 1, masked.rfind(")")
    depth, last, args = 0, start, []
    for i in range(start, end):
        if masked[i] == "(": depth += 1
        elif masked[i] == ")": depth -= 1
        elif masked[i] == "," and depth == 0:
            args.append(expr[last:i]); last = i + 1
    if masked[last:end].strip():
        args.append(expr[last:end])
    gates = [positive_cfg(a) for a in args]
    return bool(gates) and (any(gates) if call[1] == "all" else all(gates))


def rust_regions(text):
    """Historical item/field scanner, with positive cfg and direct test gates."""
    masked, spans, modules = mask(text), [], []
    for m in ATTR.finditer(masked):
        depth, end = 0, m.start()
        while end < len(masked):
            if masked[end] == "[": depth += 1
            elif masked[end] == "]":
                depth -= 1
                if depth == 0:
                    end += 1
                    break
            end += 1
        attr = masked[m.start():end]
        if "(" in attr:
            a = masked.index("(", m.start(), end)
            b = masked.rfind(")", a, end)
            if b < a or not positive_cfg(text[a + 1:b]):
                continue
        s = m.start()
        while True:  # retain the historical preceding doc/attribute absorption
            ls = text.rfind("\n", 0, s) + 1
            pe = ls - 1
            if pe <= 0: break
            ps = text.rfind("\n", 0, pe) + 1
            prev = text[ps:pe].strip()
            if prev.startswith("///") or (prev.startswith("#[") and prev.endswith("]")): s = ps
            else: break
        j = _skip_attrs(masked, m.start())
        stop = _end_field(masked, j) if _is_field(masked, j) else _end_item(masked, j)
        spans.append((s, stop))
        decl = re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", masked[j:stop])
        if decl:
            explicit = re.search(r'#\s*\[\s*path\s*=\s*"([^"\n]+)"\s*\]', text[s:j])
            modules.append((decl[1], explicit[1] if explicit else None))
    return spans, modules


def strip_rust(text, spans):
    out, last = [], 0
    for s, e in sorted(spans):
        if s < last:
            last = max(last, e)
            continue
        out.append(text[last:s]); last = e
    out.append(text[last:])
    return "".join(out)


ZT = re.compile(r'(?m)^[ \t]*test(\s+"(?:[^"\\]|\\.)*")?\s*\{')

def strip_zig(text):
    masked, out, last = mask(text), [], 0
    for m in ZT.finditer(masked):
        s, e = m.start(), brace_span(masked, m.end() - 1)
        if s < last: last = max(last, e); continue
        out.append(text[last:s]); last = e
    out.append(text[last:])
    return "".join(out)

# ---------------------------------------------------------------- bucket counts

def tokei_code(path):
    if not path.exists():
        return 0  # a genuinely empty bucket, not an unavailable input
    result = json.loads(run(["tokei", "--hidden", "--no-ignore", "--output", "json", path]))
    total = result.get("Total", {}).get("code")
    if type(total) is not int or total < 0:
        raise ValueError("Unrecognized tokei JSON output for " + str(path))
    return total


def bucket_of(rel, rule):
    for i, key in ((4, "docs"), (3, "dev"), (5, "other"), (2, "test")):
        if any(rel.startswith(p) for p in rule[i]): return key
    parts = Path(rel).parts
    if TEST_FILE.search(parts[-1]) or TEST_SEG & set(p.lower() for p in parts[:-1]):
        return "test"
    if "examples" in parts[:-1] or parts[-1] == "build.rs": return "dev"
    if rule is H["lh"] and rel.startswith("crates/"):
        return "runtime" if re.match(r"crates/[^/]+/src/", rel) else "dev"
    if any(rel.startswith(p) for p in rule[1]): return "runtime"
    return "dev"


def count_source(repo, files, rule, stage):
    contents, regions, gated = {}, {}, set()
    digest = hashlib.sha256()
    for rel in files:
        src = repo / rel
        if src.suffix.lower() not in CODE:
            continue
        if not inside(src.resolve(strict=True), repo):
            raise ValueError("Source symlink escapes repository: " + rel)
        data = src.read_bytes()
        contents[rel] = data
        digest.update(os.fsencode(rel) + b"\0" + data + b"\0")
        if rule[6] == "rust" and src.suffix == ".rs":
            regions[rel] = rust_regions(data.decode("utf-8"))
    for rel, (_, modules) in regions.items():
        p = Path(rel)
        for name, explicit in modules:
            base = p.parent if p.name in {"lib.rs", "main.rs", "mod.rs"} else p.parent / p.stem
            candidates = [p.parent / explicit] if explicit else [base / (name + ".rs"), base / name / "mod.rs"]
            matches = [os.path.normpath(str(c)) for c in candidates if os.path.normpath(str(c)) in contents]
            if len(matches) != 1:
                raise ValueError("Unavailable/ambiguous test module in {}: {}".format(rel, candidates))
            # perf.rs/build.rs and other dual-use examples are dev, not wholly tests.
            if "examples" not in Path(matches[0]).parts and Path(matches[0]).name != "build.rs":
                gated.add(matches[0])
    # Ordinary descendants of a test-only external module are also test support.
    test_roots = gated | {rel for rel in contents if bucket_of(rel, rule) == "test" and rel.endswith(".rs")}
    prefixes = [str(Path(rel).parent if Path(rel).name == "mod.rs" else Path(rel).with_suffix("")) + "/"
                for rel in test_roots]
    gated.update(rel for rel in contents if any(rel.startswith(prefix) for prefix in prefixes)
                 and "examples" not in Path(rel).parts and Path(rel).name != "build.rs")
    runtime_files = []
    for rel, data in contents.items():
        dst = stage / "total" / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes(data)  # total is unmodified tokei code, never mask-derived
        if bucket_of(rel, rule) != "runtime" or rel in gated:
            continue
        cut = data
        if rel in regions:
            cut = strip_rust(data.decode("utf-8"), regions[rel][0]).encode("utf-8")
        elif rule[6] == "zig" and rel.endswith(".zig"):
            cut = strip_zig(data.decode("utf-8")).encode("utf-8")
        dst = stage / "runtime" / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes(cut)
        runtime_files.append(rel)
    return {"runtime": tokei_code(stage / "runtime"), "total": tokei_code(stage / "total"),
            "source_sha256": digest.hexdigest(), "source_files": sorted(contents),
            "runtime_files": runtime_files, "external_test_files": sorted(gated)}


# ------------------------------------------------------------- dependency code

def walk_source(root, extensions, skip):
    def fail(error):
        raise error
    for base, dirs, files in os.walk(root, onerror=fail):
        dirs[:] = sorted(d for d in dirs if d.lower() not in skip)
        for name in sorted(files):
            p = Path(base) / name
            if p.suffix.lower() in extensions:
                yield p


def deps_rust(repo, manifest):
    root = repo / (manifest or ".")
    common = ["--offline", "--locked"]
    tree = run(["cargo", "tree"] + common + ["--target", TARGET, "-e", "normal,build",
               "--prefix", "none", "--format", "{p}"], root).decode()
    if not tree.strip():
        raise ValueError("Cargo returned an empty dependency graph at " + str(root))
    meta = json.loads(run(["cargo", "metadata"] + common + ["--format-version", "1",
                          "--filter-platform", TARGET], root))
    workspace = set(meta["workspace_members"])
    by_key = {}
    for package in meta["packages"]:
        by_key.setdefault((package["name"], package["version"]), []).append(package)
    records, roots, seen = [], [], set()
    for line in tree.splitlines():
        if not line.strip(): continue  # cargo separates multiple root trees with a blank line
        match = re.match(r"^(\S+) v(\S+)(?:\s|$)", line)
        if not match:
            raise ValueError("Unrecognized cargo tree entry: " + line)
        key = (match[1], match[2])
        if key in seen: continue
        seen.add(key)
        packages = by_key.get(key, [])
        if len(packages) != 1:
            raise ValueError("Unavailable/ambiguous Cargo source for {} {}".format(*key))
        package = packages[0]
        if package["id"] in workspace: continue
        manifest_path = Path(package["manifest_path"])
        if not manifest_path.is_file():
            raise ValueError("Missing dependency manifest: " + str(manifest_path))
        source = manifest_path.parent.resolve(strict=True)
        for target in package["targets"]:
            if not {"test", "bench", "example"} & set(target["kind"]) and not Path(target["src_path"]).is_file():
                raise ValueError("Missing Cargo dependency source: " + target["src_path"])
        roots.append(source)
        records.append({"kind": "cargo", "id": package["id"], "source": str(source)})
    selected = []
    for root in sorted(set(roots)):
        selected.extend(walk_source(root, SRC_DEP, {"tests", "benches", "examples", "fuzz", "testdata"}))
    return selected, records


def deps_go(repo):
    out = run(["go", "list", "-mod=readonly", "-deps", "-f",
               "{{if .Module}}{{if not .Module.Main}}{{.Dir}}{{end}}{{end}}", "./..."], repo,
              extra_env={"GOPROXY": "off", "GOSUMDB": "off", "GOTOOLCHAIN": "local", "GOVCS": "*:off",
                         "GONOPROXY": "none", "GOPRIVATE": "", "GOTELEMETRY": "off"})
    selected, records = [], []
    for name in sorted(set(out.decode().splitlines())):
        if not name.strip(): continue
        root = Path(name).resolve(strict=True)
        if not root.is_dir(): raise ValueError("Missing Go source: " + name)
        records.append({"kind": "go", "source": str(root)})
        # go list already enumerates individual packages; do not recursively double count.
        selected.extend(p for p in root.glob("*.go") if not p.name.endswith("_test.go"))
    return selected, records


def deps_js(repo):
    if (repo / "package-lock.json").is_file():
        lock = json.loads((repo / "package-lock.json").read_text())
        if "packages" not in lock:
            raise ValueError("npm lockfile v2/v3 required (or use --no-deps)")
        roots = []
        for name, entry in lock["packages"].items():
            if "node_modules/" not in name or entry.get("dev") or entry.get("link"):
                continue
            # npm reifies its own layout: a recorded path can be absent, deduped at
            # another path or an optional package for another os/cpu.
            if not (repo / name).exists():
                continue
            root = (repo / name).resolve(strict=True)
            package = json.loads((root / "package.json").read_text())
            if package.get("version") != entry.get("version"):
                raise ValueError("Cached npm version differs from lock: " + name)
            roots.append(root)
    else:
        if (repo / "bun.lock").is_file():
            lock = json.loads(re.sub(r",(\s*[}\]])", r"\1", (repo / "bun.lock").read_text()))
            stack = [repo / p for p in lock["workspaces"]]
        else:
            # Read workspace paths only; never install or run lifecycle scripts.
            workspaces = json.loads(run(["pnpm", "list", "--recursive", "--depth", "-1", "--json"], repo,
                                        extra_env={"npm_config_offline": "true", "npm_config_ignore_pnpmfile": "true",
                                                   "npm_config_ignore_scripts": "true"}))
            stack = [repo] + [Path(p["path"]) for p in workspaces]
        seen, roots = set(), []
        while stack:
            root = stack.pop().resolve(strict=True)
            if root in seen: continue
            if not inside(root, repo):
                raise ValueError("Cached JS package escapes repository: " + str(root))
            seen.add(root)
            package = json.loads((root / "package.json").read_text())
            if "node_modules" in root.relative_to(repo).parts:
                roots.append(root)
            optional = package.get("optionalDependencies", {})
            for name in set(package.get("dependencies", {})) | set(optional):
                base, found = root, None
                while inside(base, repo):
                    candidate = base / "node_modules" / name
                    if (candidate / "package.json").is_file():
                        found = candidate.resolve(strict=True)
                        break
                    base = base.parent
                if found is None:
                    if name in optional: continue  # absent on this os/cpu, or never built
                    raise ValueError("Missing cached JS dependency {} from {}".format(name, root))
                stack.append(found)
    selected, records = [], []
    skip = {"test", "tests", "__tests__", "fixtures", "testdata", "examples", "benchmark",
            "benchmarks", "coverage", ".github", "docs", "node_modules"}
    for root in sorted(set(roots)):
        if not inside(root, repo):
            raise ValueError("Cached JS package escapes repository: " + str(root))
        records.append({"kind": "javascript", "source": str(root)})
        selected.extend(p for p in walk_source(root, {".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx"}, skip)
                        if not re.search(r"(\.test\.|\.spec\.|\.d\.ts$)", p.name))
    return selected, records


def count_deps(repo, rule, first_party, stage):
    selected, records = [], []
    rust_root = repo / (rule[7] or ".")
    if rule[7] is not None and not (rust_root / "Cargo.toml").is_file():
        raise ValueError("Missing Cargo manifest: " + str(rust_root / "Cargo.toml"))
    if (rust_root / "Cargo.toml").is_file():
        if not (rust_root / "Cargo.lock").is_file():
            raise ValueError("Cargo.lock required at " + str(rust_root))
        paths, receipt = deps_rust(repo, rule[7])
        selected.extend(paths); records.extend(receipt)
    if (repo / "go.mod").is_file():
        paths, receipt = deps_go(repo)
        selected.extend(paths); records.extend(receipt)
    js_locks = [p for p in ("package-lock.json", "bun.lock", "pnpm-lock.yaml") if (repo / p).is_file()]
    if js_locks:
        if len(js_locks) != 1: raise ValueError("Ambiguous JavaScript lockfiles: " + str(js_locks))
        paths, receipt = deps_js(repo)
        selected.extend(paths); records.extend(receipt)
    elif (repo / "package.json").is_file():
        package = json.loads((repo / "package.json").read_text())
        if package.get("dependencies") or package.get("optionalDependencies") or package.get("workspaces"):
            raise ValueError("JavaScript lockfile required (or use --no-deps)")
    # Canonical files are counted once, and never again as workspace/first-party code.
    own = {(repo / name).resolve(strict=True) for name in first_party}
    files = sorted({p.resolve(strict=True) for p in selected} - own)
    digest = hashlib.sha256()
    for i, source in enumerate(files):
        data = source.read_bytes()
        digest.update(os.fsencode(str(source)) + b"\0" + data + b"\0")
        dst = stage / "deps" / str(i) / source.name
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes(data)
    return tokei_code(stage / "deps"), records, digest.hexdigest(), len(files)


# ------------------------------------------------------------------------ main

def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--only", nargs="+", choices=sorted(H), default=["lh"], help="harnesses (default: lh)")
    ap.add_argument("--repo", type=Path, default=Path(__file__).resolve().parent.parent, help="local lh repository")
    ap.add_argument("--path", action="append", default=[], metavar="NAME=PATH", help="explicit local harness checkout")
    ap.add_argument("--cache", type=Path, help="existing cache; harness directories use URL basenames")
    ap.add_argument("--ref", help="lh-only immutable commit, instead of the current worktree")
    ap.add_argument("--no-deps", action="store_true", help="skip dependencies; third column is unavailable, not zero")
    ap.add_argument("--json", type=Path, help="write a JSON receipt (parent directory must exist)")
    ap.add_argument("--label", help="deterministic comparison label (default: WORKTREE or resolved commit)")
    args = ap.parse_args()
    if len(set(args.only)) != len(args.only): ap.error("duplicate harness names")
    if args.ref and args.only != ["lh"]: ap.error("--ref requires --only lh")
    paths = {}
    for entry in args.path:
        name, sep, value = entry.partition("=")
        if not sep or not value or name not in H or name in paths:
            ap.error("--path requires a unique known NAME=PATH")
        paths[name] = Path(value).expanduser()
    for tool in ("git", "tokei"):
        if not shutil.which(tool): raise ValueError("Missing required tool: " + tool)
    rows = []
    for name in args.only:
        if name in paths:
            repo = paths[name]
        elif name == "lh":
            repo = args.repo.expanduser()
        elif args.cache:
            repo = args.cache.expanduser() / H[name][0].rstrip("/").split("/")[-1]
        else:
            raise ValueError("{} requires --path {}=PATH or --cache PATH".format(name, name))
        repo = repo.resolve(strict=True)
        top = Path(os.fsdecode(run(["git", "rev-parse", "--show-toplevel"], repo)).rstrip("\n")).resolve(strict=True)
        if top != repo: raise ValueError("Expected repository root: " + str(repo))
        revision = run(["git", "rev-parse", "--verify", "--end-of-options", (args.ref or "HEAD") + "^{commit}"], repo).decode().strip()
        with tempfile.TemporaryDirectory(prefix="loc-table-") as tmp:
            stage = Path(tmp).resolve()  # macOS temporary paths may traverse /var symlinks
            source = repo
            if args.ref:
                source = stage / "snapshot"
                source.mkdir()
                files = snapshot(repo, revision, source)
            else:
                files = inventory(repo)
            row = count_source(source, files, H[name], stage / "counts")
            row.update(harness=name, repository=str(repo), revision=revision,
                       input="git objects" if args.ref else "worktree",
                       label=args.label or (revision if args.ref else "WORKTREE"))
            row.update(deps=None, total_plus_deps=None, dependency_sources=[], dependency_sha256=None,
                       dependency_files=None)
            if not args.no_deps:
                deps, records, digest, nfiles = count_deps(source, H[name], row["source_files"], stage / "counts")
                row.update(deps=deps, total_plus_deps=row["total"] + deps,
                           dependency_sources=records, dependency_sha256=digest, dependency_files=nfiles)
            rows.append(row)
    receipt = {"metric": METRIC, "target": TARGET, "cargo_edges": "normal,build",
               "dependencies": not args.no_deps, "tool_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
               "tokei_version": run(["tokei", "--version"]).decode().strip(), "rows": rows}
    if args.json:
        # Exclusive creation prevents overwriting source, caches or earlier receipts.
        with args.json.expanduser().open("x") as out:
            json.dump(receipt, out, indent=2, sort_keys=True)
            out.write("\n")
    print("| harness | runtime | total | total + deps |\n|---|---|---|---|")
    for row in rows:
        dep_total = "—" if row["total_plus_deps"] is None else format(row["total_plus_deps"], ",")
        print("| `{}` | {:,} | {:,} | {} |".format(row["harness"], row["runtime"], row["total"], dep_total))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError) as error:
        print("loc-table: " + str(error), file=sys.stderr)
        sys.exit(1)
