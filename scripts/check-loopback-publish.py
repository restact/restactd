#!/usr/bin/env python3
"""Fail when a documented container publishes an open host off the machine (restact#978).

A bare `-p 8080:8080` or compose `"8080:8080"` publishes on every interface, and on Linux Docker's
iptables rules bypass ufw and firewalld. The Host allowlist does not stop a remote caller (it checks
a header the caller writes), so an unauthenticated host must be published on loopback. A publish
passes when it binds 127.0.0.1 or [::1], or when the same command or compose service turns on
authentication (RESTACT_JWT_SECRET, or RESTACT_OIDC_ISSUER, which refuses to boot without the rest
of OIDC). RESTACT_TRUSTED_IDENTITY_HEADER does not count: on a published port any caller can send
it. Host networking (`--network host`, `network_mode: host`) and `-P` publish too.

Scanned: the tracked compose files (every service's `ports:`) and every `docker run` in the tracked
Markdown, with backslash-continued lines joined.
Usage: check-loopback-publish.py [FILE...]   (.yml/.yaml as compose, anything else as Markdown)
"""
import os, re, subprocess, sys
import yaml

AUTH = re.compile(r'\bRESTACT_(JWT_SECRET|OIDC_ISSUER)\b')
LOOPBACK = ('127.0.0.1:', '[::1]:')


def compose_problems(path):
    with open(path) as f:
        doc = yaml.safe_load(f) or {}
    out = []
    for name, svc in (doc.get('services') or {}).items():
        env = svc.get('environment') or {}
        keys = env.keys() if isinstance(env, dict) else [str(e).split('=', 1)[0] for e in env]
        if any(AUTH.search(k) for k in keys):
            continue
        if svc.get('network_mode') == 'host':
            out.append(f'{path}: service {name} uses host networking with no authentication')
        for p in svc.get('ports') or []:
            if isinstance(p, dict):
                ok = str(p.get('host_ip', '')) in ('127.0.0.1', '::1')
            else:
                ok = str(p).startswith(LOOPBACK)
            if not ok:
                out.append(f'{path}: service {name} publishes {p!r} on every interface with no authentication')
    return out


def publishes(cmd):
    toks = cmd.split()
    for i, t in enumerate(toks):
        if t in ('-p', '--publish') and i + 1 < len(toks):
            yield toks[i + 1].strip('"\'')
        elif t.startswith('--publish='):
            yield t.split('=', 1)[1].strip('"\'')
        elif t in ('-P', '--publish-all'):
            yield t
        elif t in ('--network=host', '--net=host') or (t in ('--network', '--net') and toks[i + 1:i + 2] == ['host']):
            yield '--network host'


def markdown_problems(path):
    with open(path, encoding='utf-8', errors='replace') as f:  # a fixture may hold raw bytes
        lines = f.read().split('\n')
    out, i = [], 0
    while i < len(lines):
        start, cmd = i, lines[i]
        while cmd.endswith('\\') and i + 1 < len(lines):
            i += 1
            cmd = cmd[:-1] + ' ' + lines[i]
        i += 1
        if 'docker run' not in cmd:
            continue
        # Only the command's own flags turn authentication on: not an env prefix, not a comment.
        run = re.sub(r'(^|\s)#.*$', '', cmd[cmd.index('docker run'):])
        if AUTH.search(run):
            continue
        for p in publishes(run):
            if not p.startswith(LOOPBACK):
                out.append(f'{path}:{start + 1}: docker run publishes {p} on every interface with no authentication')
    return out


def main(argv):
    os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..'))
    files = argv or subprocess.run(
        ['git', 'ls-files', '--', 'docker-compose*.yml', 'compose*.yml', '*.md'],
        capture_output=True, text=True, check=True).stdout.split()
    out = []
    for f in files:
        out += compose_problems(f) if f.endswith(('.yml', '.yaml')) else markdown_problems(f)
    for line in out:
        print(line)
    if out:
        print('check-loopback-publish: publish on 127.0.0.1 (-p 127.0.0.1:8080:8080), or turn on authentication', file=sys.stderr)
        return 1
    print('check-loopback-publish: clean')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
