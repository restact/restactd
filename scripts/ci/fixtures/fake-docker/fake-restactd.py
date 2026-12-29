#!/usr/bin/env python3
"""A model of a running restactd container, for scripts/ci/test-image-release-mode.sh.

Serves just what scripts/ci/image-boot-smoke.sh asks of a container over HTTP:
  GET  /healthz /readyz                      200
  PUT  /act/<path>  (bearer required)         stores the body under the volume directory
  GET  /act/<path>                            the stored body, 404 if none (public read)
  POST /act/modules?verb=NAME:KIND&lang=...   deploys a verb (bearer required; 415 when the tier is off)
  GET  /act/<obj>:<verb>?input=X              invokes: "js:X" or "py:X"
The only valid bearer is `aaa.bbb.ccc`, which the fake `docker exec ... token mint` prints.
With MODE open (a container with no JWT secret) every request is authorized.
Usage: fake-restactd.py PORT VOLDIR TIERS MODE   (TIERS: both | js | py | none; MODE: auth | open)
"""
import os, sys, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT, VOL, TIERS, MODE = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
VERBS = {}
OBJS = os.path.realpath(os.path.join(VOL, "objs"))
os.makedirs(OBJS, exist_ok=True)


def path_file(p):
    # One file per object, directly under OBJS; None for a name that would land anywhere else ("..").
    f = os.path.normpath(os.path.join(OBJS, urllib.parse.quote(p, safe="")))
    if not f.startswith(OBJS + os.sep):
        return None
    return f


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, body=b""):
        if isinstance(body, str):
            body = body.encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authed(self):
        return MODE == "open" or self.headers.get("Authorization", "") == "Bearer aaa.bbb.ccc"

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        if u.path in ("/healthz", "/readyz"):
            return self.reply(200, "ok")
        if u.path.startswith("/act/"):
            seg = u.path[len("/act/"):]
            if ":" in seg.split("/")[-1] and seg in VERBS:
                x = urllib.parse.parse_qs(u.query).get("input", [""])[0]
                return self.reply(200, ("js:" if VERBS[seg] == "js" else "py:") + x)
            f = path_file(seg)
            if f and os.path.exists(f):
                return self.reply(200, open(f, "rb").read())
        self.reply(404)

    def do_PUT(self):
        data = self.body()
        if not self.authed():
            return self.reply(401)
        u = urllib.parse.urlparse(self.path)
        if not u.path.startswith("/act/"):
            return self.reply(404)
        f = path_file(u.path[len("/act/"):])
        if not f:
            return self.reply(404)
        open(f, "wb").write(data)
        self.reply(201)

    def do_POST(self):
        self.body()
        u = urllib.parse.urlparse(self.path)
        if not self.authed():
            return self.reply(401)
        if u.path == "/act/modules":
            q = urllib.parse.parse_qs(u.query)
            lang = q.get("lang", [""])[0]
            kind = "js" if lang == "text/javascript" else "py" if lang == "text/x-python" else ""
            if kind == "" or TIERS not in ("both", kind):
                return self.reply(415)
            VERBS[q.get("verb", [""])[0]] = kind
            return self.reply(201)
        self.reply(404)


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
