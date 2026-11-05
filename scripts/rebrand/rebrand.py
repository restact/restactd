#!/usr/bin/env python3
"""Deterministic, idempotent rename for the REST:ACT rebrand (see the program's tracking issue).

Rewrites TRACKED text files (git ls-files) with an ordered rule table read from a JSON config.
Globs use fnmatch semantics (`*` also matches `/`). Rules are regexes applied in order; no rule's
`to` may re-match its own `from`, which makes a second --apply a no-op.
  --check   exit 1 if any file would change (per-file counts printed)
  PATH...   only these tracked paths (default: every tracked file)
  --apply   rewrite in place (per-file counts printed)
  --report  print residual lines still matching the sets' `near_miss` regexes in included files
  --triage OUT  after --apply: write the reviewer's pack (census, buckets, seeded sample, every
                risky line with +-2 context, syntax validation) to OUT
"""
import argparse, fnmatch, json, random, re, shutil, subprocess, sys, tomllib
from pathlib import Path

def tracked(root, paths=()):
    out = subprocess.run(["git", "-C", root, "ls-files", "-z", "--", *paths], check=True, capture_output=True).stdout
    return [p for p in out.decode().split("\0") if p]

def hit(path, globs):
    return any(fnmatch.fnmatchcase(path, g) for g in globs)

def load(cfg_path, set_names):
    cfg = json.loads(Path(cfg_path).read_text())
    gex = cfg.get("exclude", [])
    sets = []
    for name in set_names:
        s = cfg["sets"][name]
        rules = [(re.compile(r["from"]), r["to"]) for r in s["rules"]]
        near = re.compile(s["near_miss"]) if s.get("near_miss") else None
        sets.append((rules, gex + s.get("exclude", []), near))
    return sets

def read_text(p):
    data = p.read_bytes()
    if b"\0" in data:
        return None
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return None

PROSE_EXT = {"md", "mdx", "txt", "html"}
COMMENT = ("//", "#", "--", "*", "/*", "<!--")

def bucket(path, line):
    """prose/comment lines are safe by construction; everything else needs eyes with context."""
    name = path.rsplit("/", 1)[-1]
    ext = name.rsplit(".", 1)[-1] if "." in name else name
    s = line.strip()
    if ext in PROSE_EXT:
        return "risky:front-matter" if re.match(r"^[A-Za-z_-]+:\s", s) else "prose"
    if s.startswith(COMMENT):
        return "comment"
    return f"risky:{ext}"

# Parsed diffs must not depend on the user's diff.* config (prefixes, external, textconv, hunk context) (restact#535).
DIFF_FLAGS = ("--src-prefix=a/", "--dst-prefix=b/", "--no-ext-diff", "--no-textconv", "--inter-hunk-context=0")

def git(root, *args, check=True):
    return subprocess.run(["git", "-C", root, *args], check=check, capture_output=True, text=True).stdout

def changed_lines(root):
    path, n = None, 0
    for l in git(root, "diff", "HEAD", *DIFF_FLAGS, "-U0", "--no-color").splitlines():
        if l.startswith("+++ "):
            path = l[6:] if l.startswith("+++ b/") else None
        elif l.startswith("@@"):
            n = int(re.search(r"\+(\d+)", l).group(1))
        elif l.startswith("+") and path:
            yield path, n, l[1:]
            n += 1

def census(root):
    out = git(root, "diff", "HEAD", *DIFF_FLAGS, "--no-color", "--word-diff=porcelain",
              "--word-diff-regex=[A-Za-z0-9_:/-]+|[^[:space:]]")
    c = {}
    for l in out.splitlines():
        if l[:1] in "-+" and not l.startswith(("---", "+++")):
            c[l] = c.get(l, 0) + 1
    return sorted(c.items(), key=lambda kv: -kv[1])

def kind(rel, text):
    ext = rel.rsplit(".", 1)[-1]
    if ext in ("json", "toml", "sh"):
        return ext, text
    if ext in ("yml", "yaml"):
        return "yaml", text
    if ext in ("md", "mdx") and text.startswith("---\n") and text.count("---\n") >= 2:
        return "yaml", text.split("---\n", 2)[1]
    return None, None

def parse_ok(k, text, yq):
    try:
        if k == "json":
            json.loads(text)
        elif k == "toml":
            tomllib.loads(text)
        else:
            cmd = ["bash", "-n"] if k == "sh" else [yq, "e", ".", "-"]
            subprocess.run(cmd, input=text, text=True, check=True, capture_output=True)
        return True
    except Exception:
        return False

def validate(root, paths):
    ok, fail, new_fail, skipped = 0, [], 0, []
    yq = shutil.which("yq")
    for rel in sorted(paths):
        k, text = kind(rel, (Path(root) / rel).read_text())
        if not k:
            continue
        if k == "yaml" and not yq:
            skipped.append(rel)
            continue
        if parse_ok(k, text, yq):
            ok += 1
            continue
        _, before = kind(rel, git(root, "show", f"HEAD:{rel}", check=False))
        if before is not None and not parse_ok(k, before, yq):
            fail.append(f"{rel} [{k}] (pre-existing)")
        else:
            fail.append(f"{rel} [{k}]")
            new_fail += 1
    return ok, fail, new_fail, skipped

def triage(out_path, root, seed=20261015, sample_n=20):
    lines = [(p, n, t, bucket(p, t)) for p, n, t in changed_lines(root)]
    risky = [x for x in lines if x[3].startswith("risky")]
    safe = [x for x in lines if not x[3].startswith("risky")]
    counts = {}
    for x in lines:
        counts[x[3]] = counts.get(x[3], 0) + 1
    out = ["== CENSUS (word-level, top 30)"]
    out += [f"{c:6}  {w}" for w, c in census(root)[:30]]
    out.append("== BUCKETS")
    out += [f"{c:6}  {b}" for b, c in sorted(counts.items(), key=lambda kv: -kv[1])]
    k = min(sample_n, len(safe))
    out.append(f"== SAMPLE ({k} of {len(safe)} prose/comment lines, seed {seed})")
    out += [f"{p}:{n}: {t.strip()[:160]}" for p, n, t, _ in random.Random(seed).sample(safe, k)]
    out.append(f"== RISKY ({len(risky)} lines, +-2 context)")
    cache = {}
    for p, n, _, b in risky:
        src = cache.setdefault(p, (Path(root) / p).read_text().splitlines())
        out.append(f"--- {p}:{n} [{b}]")
        for i in range(max(1, n - 2), min(len(src), n + 2) + 1):
            out.append(f"{'>' if i == n else ' '}{i:5} | {src[i - 1][:160]}")
    ok, fail, new_fail, skipped = validate(root, {x[0] for x in lines})
    out.append(f"== VALIDATION  ok={ok} fail={len(fail)} new_fail={new_fail} skipped={len(skipped)}")
    out += [f"FAIL {f}" for f in fail] + [f"SKIPPED {s} (yq not on PATH)" for s in skipped]
    Path(out_path).write_text("\n".join(out) + "\n")
    print(f"TRIAGE\tlines={len(lines)}\trisky={len(risky)}\tnew_fail={new_fail}\tskipped={len(skipped)}\t{out_path}")
    return 1 if new_fail else 0

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", default=str(Path(__file__).with_name("restact.json")))
    ap.add_argument("--set", action="append", required=True, dest="sets")
    ap.add_argument("--root", default=".")
    ap.add_argument("--limit", type=int, default=200)
    mode = ap.add_mutually_exclusive_group(required=True)
    for m in ("--check", "--apply", "--report"):
        mode.add_argument(m, action="store_true")
    mode.add_argument("--triage", metavar="OUT")
    ap.add_argument("paths", nargs="*", metavar="PATH")
    a = ap.parse_args()
    if a.triage:
        return triage(a.triage, a.root)
    sets = load(a.config, a.sets)
    root = Path(a.root)
    files = hits = residual = 0
    for rel in tracked(a.root, a.paths):
        p = root / rel
        if not p.is_file():
            continue
        text = read_text(p)
        if text is None:
            continue
        new, n = text, 0
        for rules, ex, _ in sets:
            if hit(rel, ex):
                continue
            for rx, to in rules:
                new, k = rx.subn(to, new)
                n += k
        if a.report:
            for i, line in enumerate(new.splitlines(), 1):
                for _, ex, near in sets:
                    if near and not hit(rel, ex) and near.search(line):
                        residual += 1
                        if residual <= a.limit:
                            print(f"{rel}:{i}: {line.strip()[:160]}")
                        break
            continue
        if new != text:   # count only real changes, so a second --apply reports TOTAL 0 0
            files += 1
            hits += n
            print(f"{rel}\t{n}")
            if a.apply:
                p.write_bytes(new.encode("utf-8"))
    if a.report:
        print(f"RESIDUAL\t{residual}")
        return 0
    print(f"TOTAL\t{files}\t{hits}")
    return 1 if (a.check and files) else 0

if __name__ == "__main__":
    sys.exit(main())
