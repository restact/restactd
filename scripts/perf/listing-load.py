#!/usr/bin/env python3
"""What a listing costs beside the size of what it goes through. It reports times and gates nothing.

Each folder holds the same number of objects, with a one-letter `title` and a `body` of one shape. Every folder
gives the same answer for every body, so a difference between the rows is what the host spent on values that it did
not return. A verb asks for the names alone (`shapeAt`); `GET /act` asks for the titles (`readMask`).

    scripts/build-js-runner.sh
    scripts/perf/listing-load.py [--bin PATH] [--stores mem,fs,pg] [--objects 200] [--runs 5]

Without --bin it builds the release binary. The `pg` rows need RESTACT_DATABASE_URL to name an EMPTY database that
the script may fill; it does not clear it.
"""

import argparse
import http.client
import json
import os
import pathlib
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
RUNNER = ROOT / "examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
VERB = "function invoke(folder) { return String(obj.shapeAt(folder).children.length); }"
BODIES = {
    "one letter": lambda: "a",
    "plain text": lambda: "a" * 1_000_000,
    "one-element arrays": lambda: [[1]] * 125_000,
    "numbers": lambda: [1234567] * 125_000,
    "small objects": lambda: [{"a": 1}] * 30_000,
    "texts": lambda: ["sub:someone"] * 70_000,
}


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Host:
    def __init__(self, binary, store, work):
        self.port = free_port()
        # An explicit environment: a stray RESTACT_* variable would change what is measured.
        env = {
            "PATH": os.environ["PATH"],
            "HOME": os.environ.get("HOME", "/"),
            "RESTACT_BIND": f"127.0.0.1:{self.port}",
            "RESTACT_JS_RUNNER_WASM": str(RUNNER),
            "RESTACT_SEED_DIRS": "",
            # Past the defaults, so that a slow row is a number and not a timeout.
            "RESTACT_MAX_VERB_WALL_MS": "240000",
            "RESTACT_REQUEST_TIMEOUT_MS": "300000",
        }
        if store != "mem":
            env["RESTACT_DATA_DIR"] = str(work / store)
        if store == "pg":
            env["RESTACT_DATABASE_URL"] = os.environ["RESTACT_DATABASE_URL"]
            env["RESTACT_PG_ALLOW_PLAINTEXT"] = os.environ.get("RESTACT_PG_ALLOW_PLAINTEXT", "")
        self.log = work / f"{store}.log"
        with open(self.log, "wb") as log:
            self.proc = subprocess.Popen([binary], env=env, stdout=log, stderr=log)

    def wait(self):
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                break
            try:
                if self.call("GET", "/healthz")[0] == 200:
                    return
            except OSError:
                time.sleep(0.1)
        sys.exit(f"the host did not start:\n{self.log.read_text(errors='replace')[-3000:]}")

    def call(self, method, path, body=None, content_type=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=310)
        try:
            conn.request(method, path, body, {"Content-Type": content_type} if content_type else {})
            answer = conn.getresponse()
            return answer.status, answer.read()
        finally:
            conn.close()

    def expect(self, method, path, *rest):
        status, body = self.call(method, path, *rest)
        if status not in (200, 201, 204):
            sys.exit(f"{method} {path}: {status} {body[:400]!r}")
        return body

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()


def median_ms(runs, ask, check):
    times = []
    for _ in range(runs):
        start = time.perf_counter()
        body = ask()
        times.append((time.perf_counter() - start) * 1000)
        check(body)
        if times[0] > 10_000:
            break  # one call is enough to tell
    return statistics.median(times)


def measure(host, objects, runs):
    host.expect("POST", "/act/modules?verb=bench:names&kind=function&wall_ms=240000", VERB, "text/javascript")
    for number, (label, make) in enumerate(BODIES.items()):
        folder = f"bench{number}"
        value = json.dumps({"title": "t", "body": make()}, separators=(",", ":"))
        for i in range(objects):
            host.expect("PUT", f"/act/{folder}/o{i:04}", value, "application/json")

        def names(body):
            if body.decode().strip('"') != str(objects):
                sys.exit(f"{folder}: the verb answered {body[:200]!r}, not {objects} names")

        def titles(body):
            count = body.count(b'"title"')
            if count != objects:
                sys.exit(f"{folder}: the listing holds {count} titles, not {objects}")

        verb = median_ms(runs, lambda: host.expect("GET", f"/act/bench:names?input={folder}"), names)
        page = f"/act?prefix={folder}/&readMask=title&pageSize={objects}"
        listing = median_ms(runs, lambda: host.expect("GET", page), titles)
        yield label, len(value), verb, listing


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("--bin")
    args.add_argument("--stores", default="mem,fs")
    args.add_argument("--objects", type=int, default=200)
    args.add_argument("--runs", type=int, default=5)
    args = args.parse_args()
    stores = args.stores.split(",")
    if set(stores) - {"mem", "fs", "pg"}:
        sys.exit("--stores takes mem, fs and pg")
    if "pg" in stores and not os.environ.get("RESTACT_DATABASE_URL"):
        sys.exit("the pg rows need RESTACT_DATABASE_URL")
    if not RUNNER.exists():
        sys.exit("the JavaScript runner is missing: run scripts/build-js-runner.sh")
    if not args.bin:
        subprocess.run(["cargo", "build", "--release", "-p", "restactd", "--features", "postgres"], cwd=ROOT, check=True)
    binary = args.bin or str(ROOT / "target/release/restactd")

    print(f"{args.objects} objects per folder, median of {args.runs} calls")
    print("| Store | body | Size of one object | Verb, names alone | GET /act, titles |\n|---|---|---|---|---|")
    with tempfile.TemporaryDirectory(prefix="restact-listing-load.") as work:
        for store in stores:
            host = Host(binary, store, pathlib.Path(work))
            try:
                host.wait()
                for label, size, verb, listing in measure(host, args.objects, args.runs):
                    print(f"| {store} | {label} | {size / 1e6:.2f} MB | {verb:.1f} ms | {listing:.1f} ms |", flush=True)
            finally:
                host.stop()


if __name__ == "__main__":
    main()
