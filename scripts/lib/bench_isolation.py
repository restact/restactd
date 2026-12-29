#!/usr/bin/env python3
"""Helper for scripts/bench-isolation.sh (restactd#1798): seeding, load, phase parsing, reporting.

Standard library only. Linux only where it reads /proc and /sys. Every subcommand prints one JSON
object (or, for `table`, text) on stdout; the shell script owns the host process.
"""
import argparse
import hashlib
import http.client
import json
import os
import platform
import re
import statistics
import subprocess
import sys
import threading
import time
import zlib

PROVENANCE = '{"created":{"at":"2026-01-01T00:00:00Z"},"updated":{"at":"2026-01-01T00:00:00Z"}}'
OWNER = "anonymous"
OBJECT_PREFIX = "things/o"
ROUTE_PREFIX = "bench:v"


def out(obj):
    print(json.dumps(obj, sort_keys=True))


def pct(sorted_values, q):
    if not sorted_values:
        return None
    i = min(len(sorted_values) - 1, max(0, int(round(q * (len(sorted_values) - 1)))))
    return sorted_values[i]


def padded(wasm, i):
    """The component with one custom section appended: a distinct digest, still the same module."""
    payload = ("pad%d" % i).encode()
    body = bytes([1]) + b"p" + payload
    assert len(body) < 128
    return wasm + bytes([0, len(body)]) + body


def write_file(path, data):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)


def object_log(paths):
    """A whole objects.log at the worst that creates alone leave: a base of 1,000-path lines, then one-path add lines
    up to just under the length that makes a fold due (the base again plus 1 MiB, ADR-0218 D9)."""
    def frame(value):
        data = json.dumps(value, separators=(",", ":")).encode()
        return b"%08x %s\n" % (zlib.crc32(data), data)

    lines = [frame({"add": [p]}) for p in paths]
    after = [0] * (len(paths) + 1)  # after[k]: bytes of the one-path lines from k on
    for k in range(len(paths) - 1, -1, -1):
        after[k] = after[k + 1] + len(lines[k])

    def base(k):
        return b"".join(frame({"add": paths[i:min(i + 1000, k)]}) for i in range(0, k, 1000))

    # The fewest paths in the base that leave the rest under the threshold, with a little room.
    low, high = 0, len(paths)
    while low < high:
        mid = (low + high) // 2
        if after[mid] <= len(base(mid)) + 1024 * 1024 - 4096:
            high = mid
        else:
            low = mid + 1
    body = base(low)
    tail = b"".join(lines[low:])
    return frame({"format": "restact-objects/1", "epoch": os.urandom(16).hex(), "base": len(body)}) + body + tail


def cmd_now(_a):
    print("%.6f" % time.time())


def cmd_wait_ready(a):
    end = time.time() + a.timeout
    while time.time() < end:
        if a.pid and not os.path.exists("/proc/%d" % a.pid):
            out({"ok": False, "why": "host exited"})
            return 1
        try:
            c = http.client.HTTPConnection("127.0.0.1", a.port, timeout=2)
            c.request("GET", a.path)
            r = c.getresponse()
            r.read()
            c.close()
            if r.status == 200:
                out({"ok": True, "boot_s": round(time.time() - a.t0, 3)})
                return 0
        except OSError:
            pass
        time.sleep(0.05)
    out({"ok": False, "why": "timeout"})
    return 1


def cmd_seed_fs(a):
    """Write what FsStore writes: deployments.json, blobs, blob-refs, objects.log, object-counts.json, state/."""
    store = os.path.join(a.data, "store")
    with open(os.path.join(store, "deployments.json")) as f:
        records = json.load(f)
    base = next(r for r in records if r["route"] == "bench:a")
    base_sha = base["sha256"]
    with open(os.path.join(store, "blobs", base_sha + ".wasm"), "rb") as f:
        wasm = f.read()
    t0 = time.time()
    # Routes 1..verbs-1 are fillers; filler i names digest 1 + (i-1) % digests-1 of the padded family, or the
    # shared base digest when digests is 1.
    shas = {}
    if a.digests > 1:
        for d in range(1, a.digests):
            blob = padded(wasm, d)
            sha = hashlib.sha256(blob).hexdigest()
            shas[d] = sha
            write_file(os.path.join(store, "blobs", sha + ".wasm"), blob)
            write_file(os.path.join(store, "blob-refs", sha + ".json"), b'{"refs":0,"code":true,"pins":[]}')
    for i in range(1, a.verbs):
        r = dict(base)
        r["route"] = "%s%d" % (ROUTE_PREFIX, i)
        if a.digests > 1:
            r["sha256"] = shas[1 + (i - 1) % (a.digests - 1)]
        records.append(r)
    write_file(os.path.join(store, "deployments.json"), json.dumps(records, indent=2).encode())
    if a.objects > 0:
        state = os.path.join(store, "state")
        os.makedirs(state, exist_ok=True)
        paths = []
        for i in range(a.objects):
            p = "%s%d" % (OBJECT_PREFIX, i)
            paths.append(p)
            doc = json.dumps({"$owner": OWNER, "$provenance": PROVENANCE, "k": "v%d" % i}, separators=(",", ":"))
            write_file(os.path.join(state, hashlib.sha256(p.encode()).hexdigest() + ".json"), doc.encode())
        paths.sort()
        write_file(os.path.join(store, "objects.log"), object_log(paths))
        write_file(os.path.join(store, "object-counts.json"), json.dumps({OWNER: {"n": a.objects, "bytes": 0}}).encode())
    out({"seed_s": round(time.time() - t0, 3)})


def run_psql(container, user, db, sql):
    p = subprocess.run(
        ["docker", "exec", "-i", container, "psql", "-U", user, "-d", db, "-v", "ON_ERROR_STOP=1", "-q", "-At"],
        input=sql.encode(), capture_output=True,
    )
    if p.returncode != 0:
        sys.stderr.write(p.stderr.decode(errors="replace"))
        raise SystemExit("psql failed")
    return p.stdout.decode()


def cmd_seed_pg(a):
    """The same rows the PostgreSQL store writes, by SQL: blobs, deployments, object_attrs, object_counts."""
    t0 = time.time()
    sql = []
    if a.verbs > 1:
        if a.digests > 1:
            # A custom section (id 0, size, name length 1, name 'p', payload) after the module: a new digest.
            sql.append(
                "CREATE TEMP TABLE padmap AS SELECT d, encode(sha256(b), 'hex') AS sha, b FROM ("
                " SELECT d, bl.bytes || '\\x00'::bytea || set_byte('\\x00'::bytea, 0, length(c)) || c AS b"
                " FROM blobs bl, generate_series(1, %d) d,"
                " LATERAL (SELECT '\\x0170'::bytea || convert_to('pad' || d::text, 'UTF8') AS c) x"
                " WHERE bl.sha256 = (SELECT record->>'sha256' FROM deployments WHERE route = 'bench:a')) y;"
                % (a.digests - 1)
            )
            sql.append("INSERT INTO blobs (sha256, bytes) SELECT sha, b FROM padmap;")
            sql.append(
                "INSERT INTO deployments (route, record) SELECT '%s' || i,"
                " jsonb_set(jsonb_set(t.record, '{route}', to_jsonb('%s' || i)), '{sha256}', to_jsonb(m.sha))"
                " FROM deployments t, generate_series(1, %d) i JOIN padmap m ON m.d = 1 + (i - 1) %% %d"
                " WHERE t.route = 'bench:a';" % (ROUTE_PREFIX, ROUTE_PREFIX, a.verbs - 1, a.digests - 1)
            )
        else:
            sql.append(
                "INSERT INTO deployments (route, record) SELECT '%s' || i,"
                " jsonb_set(t.record, '{route}', to_jsonb('%s' || i)) FROM deployments t, generate_series(1, %d) i"
                " WHERE t.route = 'bench:a';" % (ROUTE_PREFIX, ROUTE_PREFIX, a.verbs - 1)
            )
    if a.objects > 0:
        sql.append(
            "INSERT INTO object_attrs (object_path, attrs) SELECT '%s' || i,"
            " jsonb_build_object('$owner', '%s', '$provenance', '%s', 'k', 'v' || i) FROM generate_series(0, %d) i;"
            % (OBJECT_PREFIX, OWNER, PROVENANCE.replace("'", "''"), a.objects - 1)
        )
        sql.append(
            "INSERT INTO object_counts (owner, n, bytes) VALUES ('%s', %d, 0)"
            " ON CONFLICT (owner) DO UPDATE SET n = EXCLUDED.n;" % (OWNER, a.objects)
        )
    sql.append("ANALYZE;")
    if sql:
        run_psql(a.container, a.user, a.db, "\n".join(sql))
    out({"seed_s": round(time.time() - t0, 3)})


def cmd_load(a):
    body = a.body.encode() if a.body else None
    lat = []
    errs = [0]
    codes = {}
    lock = threading.Lock()
    deadline = time.time() + a.max_seconds
    counter = [0]

    def one(conn):
        t = time.perf_counter()
        try:
            conn.request(a.method, a.path, body=body, headers={"Content-Type": "text/plain"})
            r = conn.getresponse()
            r.read()
            code = r.status
        except (OSError, http.client.HTTPException):
            code = 0
            conn.close()
        return (time.perf_counter() - t) * 1000.0, code

    def worker(limit, record):
        conn = http.client.HTTPConnection("127.0.0.1", a.port, timeout=120)
        while True:
            with lock:
                if counter[0] >= limit or time.time() > deadline:
                    return
                counter[0] += 1
            ms, code = one(conn)
            if record:
                with lock:
                    codes[code] = codes.get(code, 0) + 1
                    if code == 200:
                        lat.append(ms)
                    else:
                        errs[0] += 1

    def run(limit, record):
        counter[0] = 0
        ts = [threading.Thread(target=worker, args=(limit, record)) for _ in range(a.conc)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()

    run(a.warmup, False)
    deadline = time.time() + a.max_seconds
    t0 = time.time()
    run(a.requests, True)
    wall = time.time() - t0
    lat.sort()
    out({
        "n": len(lat), "errors": errs[0], "codes": {str(k): v for k, v in sorted(codes.items())},
        "p50_ms": round(pct(lat, 0.5), 3) if lat else None, "p99_ms": round(pct(lat, 0.99), 3) if lat else None,
        "max_ms": round(lat[-1], 3) if lat else None, "rps": round(len(lat) / wall, 2) if wall > 0 else None,
        "wall_s": round(wall, 3), "conc": a.conc,
    })


MARK = "restact-phase"


def phase_text(raw):
    """The phase line in `raw`: the line itself in the text log format, or the `message` of a `restact.phase`
    event in the JSON format. Anything else comes back unchanged, so the intact-line check below rejects it."""
    if raw.startswith("{"):
        try:
            ev = json.loads(raw)
        except ValueError:
            return raw
        if isinstance(ev, dict) and ev.get("target") == "restact.phase" and isinstance(ev.get("message"), str):
            return ev["message"]
    return raw


def parse_lines(path, offset):
    """(rows, dropped): every parsed phase line, and the count of lines that name the prefix but are not
    exactly one intact line (an interleaved or truncated write)."""
    rows = []
    dropped = 0
    with open(path, "rb") as f:
        f.seek(offset)
        for raw in f.read().decode(errors="replace").splitlines():
            if MARK not in raw:
                continue
            raw = phase_text(raw)
            if not raw.startswith(MARK + " ") or raw.count(MARK) != 1:
                dropped += 1
                continue
            kv = dict(p.split("=", 1) for p in raw.split(" ")[1:] if "=" in p)
            try:
                rows.append((kv["side"], kv["phase"], int(kv["dur_us"]), int(kv["at_us"]), kv))
            except (KeyError, ValueError):
                dropped += 1
    return rows, dropped


def cmd_phases(a):
    by = {}
    peaks = []
    workers = set()
    rows, dropped = parse_lines(a.log, a.offset)
    # The process start-up between the parent's spawn() returning and the worker's first stamp (loader, main,
    # telemetry set-up) is in no phase of its own, so derive it per worker pid.
    spawn_end = {}
    first = {}
    for side, phase, dur, at, kv in rows:
        pid = kv.get("worker")
        by.setdefault("%s.%s" % (side, phase), []).append(dur)
        workers.add(pid)
        if side == "parent" and phase == "spawn":
            spawn_end[pid] = at + dur
        if side == "worker" and phase == "total":
            first[pid] = at
            if "peak_rss_kb" in kv:
                peaks.append(int(kv["peak_rss_kb"]))
    for pid, at in first.items():
        if pid in spawn_end:
            by.setdefault("worker.startup", []).append(max(0, at - spawn_end[pid]))
    res = {}
    for k, v in by.items():
        v.sort()
        res[k] = {"n": len(v), "p50_ms": round(pct(v, 0.5) / 1000.0, 3), "p99_ms": round(pct(v, 0.99) / 1000.0, 3)}
    peaks.sort()
    out({
        "workers": len(workers), "phases": res, "phase_lines_dropped": dropped,
        "worker_peak_rss_kb_p50": pct(peaks, 0.5), "worker_peak_rss_kb_max": peaks[-1] if peaks else None,
    })


def cmd_rss(a):
    res = {}
    try:
        with open("/proc/%d/status" % a.pid) as f:
            for line in f:
                if line.startswith(("VmRSS:", "VmHWM:")):
                    res[line.split(":")[0]] = int(line.split()[1])
    except OSError:
        pass
    out({"parent_rss_kb": res.get("VmRSS"), "parent_hwm_kb": res.get("VmHWM")})


def mount_source(path):
    """The device node of the mount holding PATH, from the longest matching mount point."""
    real = os.path.realpath(path)
    best = ("", "")
    try:
        with open("/proc/self/mountinfo") as f:
            for line in f:
                left, _, right = line.partition(" - ")
                point = left.split()[4].replace("\\040", " ")
                src = right.split()[1] if len(right.split()) > 1 else ""
                if (real == point or real.startswith(point.rstrip("/") + "/")) and len(point) >= len(best[0]):
                    best = (point, src)
    except OSError:
        pass
    return best[1]


def block_device_class(path):
    """rotational | ssd | unknown for the device holding PATH, following partitions and device-mapper slaves."""
    src = mount_source(path)
    if not src.startswith("/dev/"):
        return "unknown"
    seen = []

    def rotational(d):
        for p in (os.path.join(d, "queue", "rotational"), os.path.join(os.path.dirname(d), "queue", "rotational")):
            if os.path.exists(p):
                with open(p) as f:
                    seen.append(f.read().strip())
                return
        slaves = os.path.join(d, "slaves")
        if os.path.isdir(slaves):
            for s in os.listdir(slaves):
                rotational(os.path.realpath(os.path.join(slaves, s)))

    try:
        rotational(os.path.realpath("/sys/class/block/" + os.path.basename(os.path.realpath(src))))
    except OSError:
        pass
    if not seen:
        return "unknown"
    return "rotational" if "1" in seen else "ssd"


def cmd_env(a):
    mem = 0
    try:
        with open("/proc/meminfo") as f:
            mem = int(f.readline().split()[1]) // 1024
    except (OSError, ValueError):
        pass
    try:
        load = open("/proc/loadavg").read().split()[:3]
    except OSError:
        load = []
    fstype = ""
    try:
        fstype = subprocess.run(["stat", "-f", "-c", "%T", a.path], capture_output=True, text=True).stdout.strip()
    except OSError:
        pass
    try:
        sha = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True, cwd=a.repo).stdout.strip()
        dirty = bool(subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], capture_output=True, text=True, cwd=a.repo).stdout.strip())
    except OSError:
        sha, dirty = "", False
    out({
        "nproc": os.cpu_count(), "mem_mb": mem, "loadavg": load, "storage_class": block_device_class(a.path),
        "fstype": fstype, "kernel": "%s %s" % (platform.system(), platform.release()), "git_sha": sha,
        "git_dirty": dirty, "binary": os.path.basename(a.binary), "binary_bytes": os.path.getsize(a.binary) if os.path.exists(a.binary) else None,
        "profile": "release" if "/release/" in a.binary else "debug-or-other",
    })


def cmd_get(a):
    v = json.loads(a.json).get(a.key)
    print("" if v is None else v)


def cmd_record(a):
    row = {}
    for blob in a.merge:
        row.update(json.loads(blob))
    for kv in a.fields:
        k, v = kv.split("=", 1)
        try:
            row[k] = json.loads(v)
        except ValueError:
            row[k] = v
    with open(a.file, "a") as f:
        f.write(json.dumps(row, sort_keys=True) + "\n")


def fmt(v, nd=1):
    if v is None or v == "":
        return "-"
    if isinstance(v, float):
        return ("%." + str(nd) + "f") % v
    return str(v)


def table(rows, cols):
    widths = [max(len(c), *(len(r[i]) for r in rows)) if rows else len(c) for i, c in enumerate(cols)]
    lines = ["  ".join(c.ljust(widths[i]) for i, c in enumerate(cols))]
    lines.append("  ".join("-" * w for w in widths))
    for r in rows:
        lines.append("  ".join(r[i].ljust(widths[i]) for i in range(len(cols))))
    return "\n".join(lines)


KEY_PHASES = [
    ("parent.spawn", "spawn"), ("worker.startup", "startup"), ("worker.confine", "confine"), ("worker.store_open", "store_open"),
    ("worker.store_manifests", "manifests"), ("worker.store_index", "index"),
    ("worker.registry_restore", "restore"), ("worker.registry_blob_read", "blob_read"), ("worker.code_check_read", "code_read"),
    ("worker.artifact_ask", "art_ask"), ("worker.artifact_open", "art_open"),
    ("worker.invoke", "invoke"), ("parent.exit_wait", "exit_wait"), ("parent.reap", "reap"), ("worker.total", "w_total"),
]


def cmd_table(a):
    rows = []
    with open(a.file) as f:
        for line in f:
            if line.strip():
                rows.append(json.loads(line))
    main_cols = ["axis", "backend", "verbs", "digests", "objects", "seed_s", "boot_s", "n", "err", "p50_ms", "p99_ms",
                 "req/s", "parent_rss_mb", "worker_peak_mb", "data_mb", "lines_dropped"]
    main = []
    for r in rows:
        mb = lambda kb: None if kb is None else kb / 1024.0
        main.append([
            fmt(r.get("axis")), fmt(r.get("backend")), fmt(r.get("verbs")), fmt(r.get("digests")), fmt(r.get("objects")),
            fmt(r.get("seed_s")), fmt(r.get("boot_s")), fmt(r.get("n")), fmt(r.get("errors")),
            fmt(r.get("p50_ms")), fmt(r.get("p99_ms")), fmt(r.get("rps")), fmt(mb(r.get("parent_rss_kb"))),
            fmt(mb(r.get("worker_peak_rss_kb_max"))), fmt(r.get("data_mb")), fmt(r.get("phase_lines_dropped")),
        ])
    print("Isolated invocation, per point (informational; noisy unless the box was quiet)")
    print(table(main, main_cols))
    print()
    print("Phase p50 (ms) per point; phases nest, so a column is not a share of the total")
    cols = ["axis", "backend", "verbs", "digests", "objects"] + [short for _, short in KEY_PHASES]
    ph = []
    for r in rows:
        phases = r.get("phases") or {}
        ph.append([fmt(r.get("axis")), fmt(r.get("backend")), fmt(r.get("verbs")), fmt(r.get("digests")), fmt(r.get("objects"))]
                  + [fmt((phases.get(k) or {}).get("p50_ms"), 2) for k, _ in KEY_PHASES])
    print(table(ph, cols))


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("now")
    s.set_defaults(f=cmd_now)
    s = sub.add_parser("wait-ready")
    s.add_argument("--port", type=int, required=True)
    s.add_argument("--path", default="/readyz")
    s.add_argument("--t0", type=float, required=True)
    s.add_argument("--timeout", type=float, default=900)
    s.add_argument("--pid", type=int, default=0)
    s.set_defaults(f=cmd_wait_ready)
    s = sub.add_parser("seed-fs")
    s.add_argument("--data", required=True)
    s.add_argument("--verbs", type=int, required=True)
    s.add_argument("--digests", type=int, required=True)
    s.add_argument("--objects", type=int, required=True)
    s.set_defaults(f=cmd_seed_fs)
    s = sub.add_parser("seed-pg")
    s.add_argument("--container", required=True)
    s.add_argument("--user", default="postgres")
    s.add_argument("--db", required=True)
    s.add_argument("--verbs", type=int, required=True)
    s.add_argument("--digests", type=int, required=True)
    s.add_argument("--objects", type=int, required=True)
    s.set_defaults(f=cmd_seed_pg)
    s = sub.add_parser("load")
    s.add_argument("--port", type=int, required=True)
    s.add_argument("--method", default="POST")
    s.add_argument("--path", required=True)
    s.add_argument("--body", default="the quick brown fox")
    s.add_argument("--requests", type=int, default=200)
    s.add_argument("--warmup", type=int, default=8)
    s.add_argument("--conc", type=int, default=4)
    s.add_argument("--max-seconds", type=float, default=120)
    s.set_defaults(f=cmd_load)
    s = sub.add_parser("phases")
    s.add_argument("--log", required=True)
    s.add_argument("--offset", type=int, default=0)
    s.set_defaults(f=cmd_phases)
    s = sub.add_parser("rss")
    s.add_argument("--pid", type=int, required=True)
    s.set_defaults(f=cmd_rss)
    s = sub.add_parser("env")
    s.add_argument("--path", required=True)
    s.add_argument("--repo", required=True)
    s.add_argument("--binary", required=True)
    s.set_defaults(f=cmd_env)
    s = sub.add_parser("record")
    s.add_argument("--file", required=True)
    s.add_argument("--merge", action="append", default=[])
    s.add_argument("fields", nargs="*")
    s.set_defaults(f=cmd_record)
    s = sub.add_parser("get")
    s.add_argument("--json", required=True)
    s.add_argument("key")
    s.set_defaults(f=cmd_get)
    s = sub.add_parser("table")
    s.add_argument("--file", required=True)
    s.set_defaults(f=cmd_table)
    a = p.parse_args()
    return a.f(a) or 0


if __name__ == "__main__":
    sys.exit(main())
