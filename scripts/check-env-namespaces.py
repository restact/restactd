#!/usr/bin/env python3
"""Guard (restactd#589, CLI design 3.8): the host and the `restact` client crate read disjoint
RESTACT_* environment names, and the host reads nothing in the bridge's RESTACT_MCP_* namespace
(the exact name RESTACT_MCP, ADR-0093, is the one allowed host name).

A name counts as read when it is a whole string literal in a .rs file under host/src (the host)
or cli (the client): env::var("RESTACT_FOO"), clap's env = "RESTACT_FOO". A name merely
mentioned inside a longer string or a comment is prose, not a read.

Usage: check-env-namespaces.py [REPO_ROOT]
Exit 0 clean, 1 on a defect (named on stderr), 2 on a usage or layout error.
"""
import pathlib
import re
import sys

LITERAL = re.compile(r'"(RESTACT_[A-Z0-9_]+)"')


def names(root: pathlib.Path) -> dict[str, str]:
    """Name -> first file that reads it."""
    found: dict[str, str] = {}
    for path in sorted(root.rglob("*.rs")):
        if "target" in path.relative_to(root).parts:
            continue
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.lstrip().startswith("//"):
                continue
            for name in LITERAL.findall(line):
                found.setdefault(name, str(path))
    return found


def main(argv: list[str]) -> int:
    if len(argv) > 2:
        print("usage: check-env-namespaces.py [REPO_ROOT]", file=sys.stderr)
        return 2
    repo = pathlib.Path(argv[1] if len(argv) == 2 else pathlib.Path(__file__).resolve().parent.parent)
    host_dir, cli_dir = repo / "host" / "src", repo / "cli"
    for d in (host_dir, cli_dir):
        if not d.is_dir():
            print(f"check-env-namespaces: {d} is not a directory", file=sys.stderr)
            return 2
    host, client = names(host_dir), names(cli_dir)
    if not host:
        print(f"check-env-namespaces: no RESTACT_* names found under {host_dir}", file=sys.stderr)
        return 2
    bad = False
    for name in sorted(host.keys() & client.keys()):
        print(f"{name}: read by both the host ({host[name]}) and the client ({client[name]})", file=sys.stderr)
        bad = True
    for name in sorted(host):
        if name.startswith("RESTACT_MCP_"):
            print(f"{name}: the host reads a name in the bridge's RESTACT_MCP_* namespace ({host[name]})", file=sys.stderr)
            bad = True
    if bad:
        return 1
    print(f"check-env-namespaces: ok ({len(host)} host names, {len(client)} client names, disjoint)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
