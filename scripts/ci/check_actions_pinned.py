"""Helper for check-actions-pinned.sh: parse each YAML file given and check EVERY `uses` value.

Each value must be a `./` local path, `owner/repo[/path]@<40 lowercase hex>`, or
`docker://...@sha256:<64 hex>`, AND must sit on a block-form `uses: <value> # vX.Y.Z` line
(docker refs need no version comment) at the line PyYAML read it from. Anything else (flow
mappings, quoted keys, multi-line strings, unparseable files) is refused.
Usage: python3 -I check_actions_pinned.py ROOT FILE...   Exit 1 on any violation.
"""
import re
import sys

try:
    import yaml
except ImportError:
    sys.stderr.write("check-actions-pinned: PyYAML is required (python3 -m pip install pyyaml)\n")
    sys.exit(2)

SHA = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")
DOCKER = re.compile(r"^docker://\S+@sha256:[0-9a-f]{64}$")
BLOCK = re.compile(r"^\s*(?:-\s+)?uses:[ \t]+(\S+)(?:[ \t]+#(.*))?$")
VERSION = re.compile(r"^\s*v?[0-9]")


def uses_nodes(node, seen, out):
    if id(node) in seen:
        return
    seen.add(id(node))
    if isinstance(node, yaml.MappingNode):
        for k, v in node.value:
            if isinstance(k, yaml.ScalarNode) and k.value == "uses":
                out.append(v)
            uses_nodes(k, seen, out)
            uses_nodes(v, seen, out)
    elif isinstance(node, yaml.SequenceNode):
        for c in node.value:
            uses_nodes(c, seen, out)


def main():
    root, files = sys.argv[1], sys.argv[2:]
    bad = 0
    for f in files:
        rel = f[len(root):].lstrip("/") if f.startswith(root) else f
        with open(f, encoding="utf-8") as fh:
            text = fh.read()
        lines = text.splitlines()
        try:
            doc = list(yaml.compose_all(text, Loader=yaml.SafeLoader))
        except yaml.YAMLError as e:
            print(f"{rel}: not parseable YAML, refused: {str(e).splitlines()[0] if str(e) else e}")
            bad = 1
            continue
        found = []
        for d in doc:
            if d is not None:
                uses_nodes(d, set(), found)
        for v in found:
            n = v.start_mark.line + 1
            src = lines[n - 1].strip() if 0 < n <= len(lines) else ""
            if not isinstance(v, yaml.ScalarNode):
                print(f"{rel}:{n}: uses is not a string: {src}")
                bad = 1
                continue
            val = v.value
            if val.startswith(("./", "../")):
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
                bad = 1
            elif not m or m.group(1) != val:
                why = "write the block form `uses: <ref> # vX.Y.Z`"
                if m and m.group(1)[:1] in "\"'":
                    why = "unquote the ref"
                print(f"{rel}:{n}: {val} ({why}): {src}")
                bad = 1
            elif need_ver and not (m.group(2) is not None and VERSION.match(m.group(2))):
                print(f"{rel}:{n}: {val} (missing '# vX.Y.Z' comment)")
                bad = 1
    sys.exit(1 if bad else 0)


main()
