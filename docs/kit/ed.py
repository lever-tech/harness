"""rep(path, pairs): exact replacements, all checked before anything is written.
A pair is (old, new) for exactly one match, or (old, new, n); n=0 means one or more."""
from pathlib import Path
def rep(path, pairs):
    p = Path(path); s = p.read_text(); bad = []
    for a, b, *n in pairs:
        n = n[0] if n else 1; c = s.count(a)
        if (n == 0 and c == 0) or (n and c != n):
            bad.append((a[:70], c, n))
        s = s.replace(a, b)
    if bad:
        raise SystemExit(f"{path}: {bad}")
    p.write_text(s)
