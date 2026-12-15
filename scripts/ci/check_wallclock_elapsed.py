#!/usr/bin/env python3
"""Flag elapsed-time arithmetic on a wall-clock source in the black-box suites.

bash $SECONDS, `date +%s` and python time.time() follow CLOCK_REALTIME, so a clock step on a runner
can fail a timing bound (restact#2037, restact#2050). An elapsed bound reads a monotonic source: curl's
%{time_total}, python time.monotonic(), or /proc/uptime. A wall-clock TIMESTAMP is fine (a token's exp,
a unique tag), so these are not flagged:
  - a line that sets a token claim: `exp=...` or a quoted `"exp":` key,
  - `$(date ...)` glued after word characters (a unique name suffix).
A site that really means wall time carries `# wallclock-ok: <reason>` on its line or on a comment line
directly above; a marker with no reason is itself an error.
Usage: check_wallclock_elapsed.py FILE...   Exit 1 listing file:line for each site.
"""
import re
import sys

SOURCES = re.compile(
    r"(?<![\w])\$?\{?SECONDS\b"            # bash $SECONDS / SECONDS in arithmetic
    r"|\bdate\s+(?:-\S+\s+)*[\"']?\+[\"']?%s"  # date +%s, date -u +%s, date '+%s', date +"%s", +%s%N, +%s%3N
    r"|\bEPOCHREALTIME\b|\bEPOCHSECONDS\b"
    r"|\btime\.time(?:_ns)?\(\)"
)
EXP = re.compile(r"(?<![\w.])exp=|\\?\"exp\\?\"\s*:")
GLUED = re.compile(r"\w\$\(date\b[^)]*\)")
MARK = re.compile(r"wallclock-ok:(.*)$")


def code_part(line):
    """The line without a trailing shell/python comment (a '#' after whitespace, outside quotes)."""
    sq = dq = False
    for i, ch in enumerate(line):
        if ch == "'" and not dq:
            sq = not sq
        elif ch == '"' and not sq:
            dq = not dq
        elif ch == "#" and not sq and not dq and (i == 0 or line[i - 1].isspace()):
            return line[:i]
    return line


def marker(line):
    m = MARK.search(line)
    if not m:
        return None
    return m.group(1).strip(" -:\t")


def scan(path):
    bad = []
    try:
        lines = open(path, encoding="utf-8", errors="replace").read().splitlines()
    except OSError as e:
        return [(path, 0, "unreadable: %s" % e)]
    prev = ""
    for n, raw in enumerate(lines, 1):
        mk = marker(raw)
        if mk is not None and not mk:
            bad.append((path, n, "wallclock-ok needs a reason"))
        code = code_part(raw)
        if code.strip() and SOURCES.search(code) and not EXP.search(code) and not GLUED.search(code):
            ok = False
            for text in (raw, prev):
                mk = marker(text)
                if mk:
                    ok = True
            if not ok:
                bad.append((path, n, raw.strip()))
        prev = raw if raw.lstrip().startswith("#") else ""
    return bad


def main(files):
    hits = []
    for f in files:
        hits += scan(f)
    for p, n, t in hits:
        print("%s:%d: %s" % (p, n, t[:160]))
    if hits:
        print("check-wallclock-elapsed: wall-clock source on a suite path; bound elapsed time with curl "
              "%{time_total}, python time.monotonic() or scripts/lib/mono.sh, or mark a real timestamp "
              "with '# wallclock-ok: <reason>'", file=sys.stderr)
        return 1
    print("check-wallclock-elapsed: clean")
    return 0


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print("usage: check_wallclock_elapsed.py FILE...", file=sys.stderr)
        sys.exit(2)
    sys.exit(main(sys.argv[1:]))
