"""Helper for check-actions-pinned.sh: parse each YAML file given and check EVERY `uses` value.

Each value must be a `./` local path, `owner/repo[/path]@<40 lowercase hex>`, or
`docker://...@sha256:<64 hex>`, AND must sit on a block-form `uses: <value> # vX.Y.Z` line
(docker refs need no version comment) at the line PyYAML read it from. Anything else (flow
mappings, quoted keys, multi-line strings, unparseable files) is refused. A `./` or `../` path is followed to its
action.yml/action.yaml and scanned; one that resolves outside ROOT, or has no action file and is not an existing
workflow file, is refused (the guard cannot verify it).
Also refused: any YAML tag, a U+FEFF after the first character and U+0085/U+2028/U+2029 anywhere (parsers
disagree on whether they end a line), a `uses:` line no parsed value accounts for (e.g. text in a
block scalar), and any file that cannot be decoded or parsed (reported, then the scan goes on).
Usage: python3 -E -P check_actions_pinned.py ROOT FILE...   Exit 1 on any violation, 2 without PyYAML.
"""
import sys

# -E ignores PYTHON* variables and -P (3.11+, the repo's floor) keeps the script directory and cwd off
# sys.path. Still drop this script's own directory here, before any other import (stdlib included),
# so a sibling file such as re.py cannot shadow a module when the helper is run without -P.
# realpath on both sides, because CPython builds sys.path[0] from the resolved path of a symlinked script.
_here = __import__("os").path.dirname(__import__("os").path.realpath(__file__))
sys.path[:] = [p for p in sys.path if __import__("os").path.realpath(p or ".") != _here]

import os
import re

try:
    import yaml
except ImportError:
    sys.stderr.write("check-actions-pinned: PyYAML is required (python3 -m pip install --require-hashes -r scripts/ci/requirements.txt)\n")
    sys.exit(2)

SHA = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
DOCKER = re.compile(r"^docker://\S+@sha256:[0-9a-f]{64}$")
BLOCK = re.compile(r"^\s*(?:-\s+)?uses:[ \t]+(\S+)(?:[ \t]+#(.*))?$")
VERSION = re.compile(r"^\s*v?[0-9]")
USES_LINE = re.compile(r"(^|[\s{,-])uses:")
COMMENT = re.compile(r"^\s*#")
LINE_BREAKS = ("\u0085", "\u2028", "\u2029")


def uses_nodes(node, seen, out, keylines):
    if id(node) in seen:
        return
    seen.add(id(node))
    if isinstance(node, yaml.MappingNode):
        for k, v in node.value:
            if isinstance(k, yaml.ScalarNode) and k.value == "uses":
                out.append(v)
                keylines.add(k.start_mark.line + 1)
            uses_nodes(k, seen, out, keylines)
            uses_nodes(v, seen, out, keylines)
    elif isinstance(node, yaml.SequenceNode):
        for c in node.value:
            uses_nodes(c, seen, out, keylines)


def check(f, rel, locals_out):
    """Print one line per violation in file f; return True if any."""
    bad = False
    with open(f, encoding="utf-8") as fh:
        text = fh.read()
    lines = text.split("\n")
    # Parsers disagree on these as line breaks: refuse the file before parsing it.
    for i, line in enumerate(lines):
        body = line[1:] if i == 0 and line.startswith("\ufeff") else line
        for ch in ("\ufeff",) + LINE_BREAKS:
            if ch in body:
                print(f"{rel}:{i + 1}: U+{ord(ch):04X} is refused here (parsers disagree on it as a line break): {line.strip()}")
                bad = True
    if bad:
        return True
    try:
        doc = list(yaml.compose_all(text, Loader=yaml.SafeLoader))
    except yaml.YAMLError as e:
        print(f"{rel}: not parseable YAML, refused: {str(e).splitlines()[0] if str(e) else e}")
        return True
    for tok in yaml.scan(text, Loader=yaml.SafeLoader):
        if isinstance(tok, yaml.TagToken):
            n = tok.start_mark.line + 1
            print(f"{rel}:{n}: a YAML tag is refused (parsers disagree on where it ends): {lines[n - 1].strip()}")
            bad = True
            break
    found, keylines = [], set()
    for d in doc:
        if d is not None:
            uses_nodes(d, set(), found, keylines)
    accounted = set(keylines)
    for v in found:
        accounted.add(v.start_mark.line + 1)
        n = v.start_mark.line + 1
        src = lines[n - 1].strip() if 0 < n <= len(lines) else ""
        if not isinstance(v, yaml.ScalarNode):
            print(f"{rel}:{n}: uses is not a string: {src}")
            bad = True
            continue
        val = v.value
        if val.startswith(("./", "../")):
            locals_out.append((val, n))
            continue
        m = BLOCK.match(lines[n - 1]) if 0 < n <= len(lines) else None
        if SHA.match(val):
            ok_val, need_ver = True, True
        elif DOCKER.match(val):
            ok_val, need_ver = True, False
        else:
            ok_val, need_ver = False, False
        if not ok_val:
            print(f"{rel}:{n}: {val}")
            bad = True
        elif not m or m.group(1) != val:
            why = "write the block form `uses: <ref> # vX.Y.Z`"
            if m and m.group(1)[:1] in "\"'":
                why = "unquote the ref"
            print(f"{rel}:{n}: {val} ({why}): {src}")
            bad = True
        elif need_ver and not (m.group(2) is not None and VERSION.match(m.group(2))):
            print(f"{rel}:{n}: {val} (missing '# vX.Y.Z' comment)")
            bad = True
    # Reverse pass: a line that reads as a `uses:` key but that no parsed key or value accounts for.
    for i, line in enumerate(lines):
        if (i + 1) not in accounted and not COMMENT.match(line) and USES_LINE.search(line):
            print(f"{rel}:{i + 1}: a uses: line that no parsed uses accounts for (block scalar or parser disagreement): {line.strip()}")
            bad = True
    return bad


def main():
    root, files = sys.argv[1], sys.argv[2:]
    bad = False
    queue, seen = list(files), set(os.path.realpath(f) for f in files)
    realroot = os.path.realpath(root)
    while queue:
        f = queue.pop(0)
        rel = f[len(root):].lstrip("/") if f.startswith(root) else f
        locs = []
        try:
            bad = check(f, rel, locs) or bad
        except (RecursionError, MemoryError) as e:
            print(f"{rel}: refused ({type(e).__name__}: nesting or size beyond what the guard will parse)")
            bad = True
        except UnicodeDecodeError as e:
            print(f"{rel}: refused (not valid UTF-8: {e.reason} at byte {e.start})")
            bad = True
        except Exception as e:  # any other per-file failure: refuse this file, keep scanning
            print(f"{rel}: refused ({type(e).__name__}: {str(e).splitlines()[0] if str(e) else e})")
            bad = True
        # A local `uses: ./path` resolves against the repo root: scan the action file it points at. A path the
        # guard cannot verify (outside the root, no action file, no such workflow) is refused, not skipped.
        for v, n in locs:
            d = os.path.realpath(os.path.join(root, v))
            if d != realroot and not d.startswith(realroot + os.sep):
                print(f"{rel}:{n}: {v} (resolves outside the repository, so its uses cannot be verified)")
                bad = True
                continue
            if os.path.isfile(d) and d.endswith((".yml", ".yaml")):
                continue  # a reusable workflow: scanned with the workflows
            found = False
            for name in ("action.yml", "action.yaml"):
                cand = os.path.join(d, name)
                if not os.path.isfile(cand):
                    continue
                found = True
                real = os.path.realpath(cand)
                if real != realroot and not real.startswith(realroot + os.sep):
                    print(f"{rel}:{n}: {v} ({name} resolves outside the repository, so its uses cannot be verified)")
                    bad = True
                elif real not in seen:
                    seen.add(real)
                    queue.append(cand)
            if not found:
                print(f"{rel}:{n}: {v} (no action.yml or action.yaml there, so its uses cannot be verified)")
                bad = True
    sys.exit(1 if bad else 0)


main()
