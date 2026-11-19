#!/usr/bin/env bash
# Report every digest-pinned container image that its registry no longer serves.
#
#   check-image-pins-resolve.sh [ROOT]
#
# A tag-and-digest pin can outlive its digest: a registry that rebuilds a version tag drops the old manifest, and
# every pull of the pinned ref then fails. This asks each registry whether the digest is still there, with no pull
# and no docker daemon (python3 standard library only). The refs come from `check-image-pins.sh --list`, the one
# scanner the pins guard uses, so both see the same set.
#
# Per ref, one line on stdout:
#   OK <ref>
#   MISSING <ref> <file:line> (<http status>)    the registry says the manifest is not there: 404 or 410, nothing else
#   SKIPPED <ref> <reason>                       any other answer (401, 403, 429, 5xx, a redirect, ...), a timeout or a transport error
# The request is HEAD, else GET, of /v2/<repo>/manifests/<digest> with the index and manifest media types in Accept,
# after the anonymous bearer-token exchange a registry's WWW-Authenticate challenge asks for. docker.io is asked at
# registry-1.docker.io and a bare name gains `library/`; quay.io, ghcr.io, mcr.microsoft.com and gcr.io are used as is.
#
# Exit 0 when every ref is OK; 1 on any MISSING or SKIPPED (a run that could not check everything is red, not green),
# or when the scan finds no ref at all; 2 on a usage error.
#
# Offline mode for the self-test: RESTACT_IMAGE_RESOLVE_FIXTURES=<dir> replaces the network with <dir>/status.map,
# lines `<registry-host>/<repo>@sha256:<digest> <status>` (the key has no tag). <status> is an HTTP status or `error`
# (a network failure); a ref whose key is absent is SKIPPED.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root=
for a in "$@"; do
  case "$a" in
    -h|--help) sed -n '2,/^set -u/{/^set -u/!p}' "$0"; exit 0 ;;
    -*) echo "check-image-pins-resolve: unknown option '$a'" >&2; exit 2 ;;
    *) [ -z "$root" ] || { echo "check-image-pins-resolve: one ROOT only" >&2; exit 2; }; root="$a" ;;
  esac
done
root="${root:-$(cd "$here/../.." && pwd)}"
[ -d "$root" ] || { echo "check-image-pins-resolve: '$root' is not a directory" >&2; exit 2; }
list="$(bash "$here/check-image-pins.sh" --list "$root")" || { echo "check-image-pins-resolve: the scan failed" >&2; exit 1; }

py="$(cat <<'PY'
import os, re, sys, json, time, urllib.request, urllib.error, urllib.parse

fixtures = os.environ.get("RESTACT_IMAGE_RESOLVE_FIXTURES")
ACCEPT = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])
TIMEOUT = 20
DEADLINE = time.monotonic() + 300  # a slow registry cannot outlast the job

def split(ref):
    """(registry host, repository, digest) of name:tag@digest."""
    name, digest = ref.split("@", 1)
    head, _, last = name.rpartition("/")
    if ":" in last:
        last = last.rsplit(":", 1)[0]
    name = f"{head}/{last}" if head else last
    first, _, rest = name.partition("/")
    if rest and ("." in first or ":" in first or first == "localhost"):
        host, repo = first, rest
    else:
        host, repo = "docker.io", name
    if host in ("docker.io", "index.docker.io", "registry-1.docker.io"):
        host = "registry-1.docker.io"
        if "/" not in repo:
            repo = "library/" + repo
    return host, repo, digest

def table():
    out = {}
    path = os.path.join(fixtures, "status.map")
    try:
        lines = open(path, encoding="utf-8").read().splitlines()
    except OSError:
        return out
    for line in lines:
        line = line.strip()
        if line and not line.startswith("#"):
            parts = line.split()
            if len(parts) == 2:
                out[parts[0]] = parts[1]
    return out

class NoRedirect(urllib.request.HTTPRedirectHandler):
    # A manifest is never redirected; following one would carry the bearer header to another host, so a 3xx
    # surfaces as its own status and the ref is SKIPPED.
    def redirect_request(self, *a, **k):
        return None

opener = urllib.request.build_opener(NoRedirect)

def fetch(url, method, headers):
    """(status, headers) of one request; a network failure raises URLError or OSError."""
    req = urllib.request.Request(url, method=method, headers=headers)
    try:
        with opener.open(req, timeout=TIMEOUT) as r:
            return r.status, r.headers
    except urllib.error.HTTPError as e:
        return e.code, e.headers

tokens = {}

def token(challenge, host, repo):
    """An anonymous pull token for the realm a `Bearer realm=...,service=...,scope=...` challenge names."""
    params = dict(re.findall(r'(\w+)="([^"]*)"', challenge))
    realm = params.get("realm")
    if not realm:
        return None
    q = {"scope": params.get("scope") or f"repository:{repo}:pull"}
    if "service" in params:
        q["service"] = params["service"]
    url = realm + ("&" if "?" in realm else "?") + urllib.parse.urlencode(q)
    if url in tokens:
        return tokens[url]
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    with opener.open(req, timeout=TIMEOUT) as r:
        body = json.load(r)
    tokens[url] = body.get("token") or body.get("access_token")
    return tokens[url]

def live(host, repo, digest):
    """HTTP status of the manifest, or a (None, reason) when nothing can be said."""
    url = f"https://{host}/v2/{repo}/manifests/{digest}"
    headers = {"Accept": ACCEPT, "User-Agent": "restactd-image-pins-resolve"}
    status = None
    for method in ("HEAD", "GET"):
        status, h = fetch(url, method, headers)
        if status == 401:
            challenge = h.get("WWW-Authenticate", "")
            if not challenge.lower().startswith("bearer"):
                return None, "HTTP 401 without a bearer challenge"
            tok = token(challenge, host, repo)
            if not tok:
                return None, "no anonymous token"
            headers = dict(headers, Authorization="Bearer " + tok)
            status, h = fetch(url, method, headers)
        if status == 200:
            return 200, None
    return status, None

def verdict(status):
    if status == 200:
        return "ok"
    return "missing" if status in (404, 410) else "skip"

fx = table() if fixtures else None
rc = 0
seen = 0
for line in sys.stdin.read().splitlines():
    ref, _, where = line.partition(" ")
    if not ref:
        continue
    seen += 1
    host, repo, digest = split(ref)
    reason = None
    if fx is None and time.monotonic() > DEADLINE:
        print(f"SKIPPED {ref} run deadline passed"); rc = 1
        continue
    if fx is not None:
        got = fx.get(f"{host}/{repo}@{digest}")
        if got is None:
            status, reason = None, "no answer recorded"
        elif got == "error":
            status, reason = None, "network error"
        else:
            status = int(got)
    else:
        try:
            status, reason = live(host, repo, digest)
        except Exception as e:  # a transport error, whatever its class, skips this ref and the rest still report
            status, reason = None, f"{type(e).__name__}: {e}"
    if status is None:
        print(f"SKIPPED {ref} {reason}"); rc = 1
    else:
        v = verdict(status)
        if v == "ok":
            print(f"OK {ref}")
        elif v == "skip":
            print(f"SKIPPED {ref} HTTP {status}"); rc = 1
        else:
            print(f"MISSING {ref} {where} ({status})"); rc = 1
if not seen:
    print("check-image-pins-resolve: the scan found no pinned image ref", file=sys.stderr)
    rc = 1
sys.exit(rc)
PY
)"
printf '%s\n' "$list" | python3 -I -c "$py"
