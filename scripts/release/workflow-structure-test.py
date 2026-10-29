#!/usr/bin/env python3
"""Structure checks for the release workflows (restact#485 T11, the 2026-10-29 cut, section 5).

Run through scripts/release/workflow-structure-test.sh. The predicates live HERE, in the test,
so the implementer cannot satisfy them by editing the checker; they pin behaviour of the files
(who runs where, who holds privileges, what is cached, how input reaches a shell), not their layout.

  1. every rule accepts the GOOD fixture (fixtures/*.good.yml);
  2. each mutant of a good fixture is rejected, and the report names the rule (the pattern in
     scripts/ci/test-image-check.sh); the mutation must apply, so a fixture edit breaks loudly;
  3. the same rules run on the REAL files; that half is red until the workflows are written.
"""
import re, sys, os
import yaml

ROUTED = "${{ github.repository_id == '1255628624' && '%s' || 'ubuntu-latest' }}"
PIN = re.compile(r'^[^@\s]+@[0-9a-f]{40}$')
ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..'))


def load(path):
    raw = open(path).read()
    d = yaml.safe_load(raw)
    t = '\n'.join(l for l in raw.split('\n') if not l.lstrip().startswith('#'))   # comments may name what they forbid
    if True in d and 'on' not in d:   # YAML 1.1 reads the key `on` as True
        d['on'] = d.pop(True)
    return t, d


def steps(job):
    return job.get('steps', [])


def runs(job):
    return [s.get('run', '') for s in steps(job)]


def uses(job):
    return [s['uses'] for s in steps(job) if 'uses' in s]


def needs_closure(jobs, name, seen=None):
    seen = seen if seen is not None else set()
    n = jobs[name].get('needs', [])
    n = [n] if isinstance(n, str) else n
    for x in n:
        if x not in seen:
            seen.add(x)
            needs_closure(jobs, x, seen)
    return seen


def guard_first(job):
    ss = steps(job)
    if not ss:
        return False
    g = ss[0]
    c = str(g.get('if', ''))
    return ("runner.environment != 'github-hosted'" in c and 'github.repository_id' in c
            and re.search(r'\bexit 1\b', g.get('run', '')) is not None)


def check_common(t, d, out, prefix):
    """Rules shared by every workflow file."""
    for name, job in d['jobs'].items():
        for u in uses(job):
            if not u.startswith('./') and not PIN.match(u):
                out.append(f'{prefix}-PIN {name}: action not pinned to a full commit sha: {u}')
        if 'timeout-minutes' not in job:
            out.append(f'{prefix}-TIMEOUT {name}: no timeout-minutes')
    if d.get('permissions') != {'contents': 'read'}:
        out.append(f'{prefix}-PERMS top-level permissions must be exactly contents: read')
    for pat, why in (('actions/cache', 'a cache'), ('rust-cache', 'a cache'), ('type=gha', 'a layer cache'),
                     ('qemu', 'QEMU'), ('softprops', 'a third-party release action')):
        if pat in t:
            out.append(f'{prefix}-BANNED mentions {pat} ({why} is not allowed)')


def check_release(t, d):
    out = []
    check_common(t, d, out, 'R')
    on = d.get('on', {})
    tags = (on.get('push') or {}).get('tags')
    if tags != ['v*'] or 'workflow_dispatch' not in on or set(on) - {'push', 'workflow_dispatch'}:
        out.append('R01-TRIGGERS on: must be push tags [v*] and workflow_dispatch only')
    jobs = d['jobs']
    want = {'preflight', 'verify', 'runners', 'build-linux-x86_64', 'build-hosted', 'image', 'publish'}
    if set(jobs) != want:
        out.append(f'R03-JOBS jobs must be exactly {sorted(want)}, got {sorted(jobs)}')
        return out
    for n in jobs:
        if n != 'preflight' and 'preflight' not in needs_closure(jobs, n):
            out.append(f'R04-PREFLIGHT {n}: does not depend on preflight')
    place = {'preflight': 'arc-light', 'verify': 'arc-light', 'runners': 'arc-restact',
             'build-linux-x86_64': 'arc-restact', 'image': 'arc-restact'}
    for n, pool in place.items():
        if jobs[n].get('runs-on') != ROUTED % pool:
            out.append(f'R05-RUNNER {n}: runs-on must be the routed {pool} expression, got {jobs[n].get("runs-on")!r}')
        if not guard_first(jobs[n]):
            out.append(f'R06-GUARD {n}: first step must be the fail-closed runner guard')
    bh = jobs['build-hosted']
    inc = (bh.get('strategy', {}).get('matrix', {}) or {}).get('include', [])
    if {i.get('os') for i in inc} != {'ubuntu-24.04-arm', 'macos-15'} or bh.get('runs-on') != '${{ matrix.os }}':
        out.append('R07-HOSTED build-hosted: matrix must be exactly ubuntu-24.04-arm and macos-15, runs-on ${{ matrix.os }}')
    if 'repository.private' not in str(bh.get('if', '')):
        out.append('R07-HOSTED build-hosted: must be skipped on a private repository')
    pub = jobs['publish']
    if pub.get('runs-on') != 'ubuntu-latest':
        out.append('R08-PUBLISH publish: runs-on must be the literal ubuntu-latest')
    if pub.get('environment') != 'release':
        out.append('R08-PUBLISH publish: environment must be release')
    c = str(pub.get('if', ''))
    if "github.event_name == 'push'" not in c or 'repository.private' not in c:
        out.append('R08-PUBLISH publish: if must require a push event and a non-private repository')
    priv = {'id-token', 'attestations', 'packages'}
    for n, job in jobs.items():
        p = job.get('permissions') or {}
        if n != 'publish' and (set(p) & priv or 'write' in p.values()):
            out.append(f'R09-PRIV {n}: holds a privileged permission, only publish may')
    pp = pub.get('permissions') or {}
    if not {'id-token', 'attestations'} <= set(pp):
        out.append('R09-PRIV publish: must hold id-token and attestations')
    prun = '\n'.join(runs(pub))
    i_create, i_up, i_undraft = prun.find('gh release create'), prun.find('gh release upload'), prun.find('--draft=false')
    if i_create < 0 or '--draft' not in prun[i_create:i_up if i_up > 0 else None].split('\n')[0]:
        out.append('R13-DRAFT publish: must `gh release create --draft`')
    if not (0 <= i_create < i_up < i_undraft):
        out.append('R13-DRAFT publish: order must be create --draft, upload, then undraft (--draft=false)')
    atts = [s for s in steps(pub) if str(s.get('uses', '')).startswith('actions/attest-build-provenance@')]
    if not any('subject-checksums' in (s.get('with') or {}) for s in atts):
        out.append('R14-ATTEST publish: attest-build-provenance with subject-checksums is required')
    if not any(str((s.get('with') or {}).get('push-to-registry')).lower() == 'true' for s in atts):
        out.append('R14-ATTEST publish: an image attestation with push-to-registry is required')
    sk = [s for s in steps(pub) if 'skopeo' in s.get('run', '')]
    if not sk or any('vars.PUBLISH_APPROVED' not in str(s.get('if', '')) for s in sk):
        out.append('R15-PUSH publish: every skopeo push step must be guarded by vars.PUBLISH_APPROVED')
    if any(not re.search(r'quay\.io/skopeo/\S+@sha256:[0-9a-f]{64}', s.get('run', '')) for s in sk):
        out.append('R21-SKOPEO publish: skopeo must run from a digest-pinned container')
    for n, job in jobs.items():
        for s in steps(job):
            if str(s.get('uses', '')).startswith('actions/upload-artifact@') and str((s.get('with') or {}).get('retention-days')) != '1':
                out.append(f'R16-RETENTION {n}: upload-artifact must set retention-days: 1')
    for n in ('build-linux-x86_64', 'build-hosted'):
        if './.github/actions/release-build' not in uses(jobs[n]):
            out.append(f'R17-BUILD {n}: must call ./.github/actions/release-build')
    for n, job in jobs.items():
        for r in runs(job):
            if '${{' in r:
                out.append(f'R18-INJECTION {n}: a ${{{{ }}}} expression inside run: (pass it through env:)')
    vr = '\n'.join(runs(jobs['verify']))
    if 'scripts/release/notes.sh' not in vr or 'update-restact-pins.sh' not in vr or '--checksums-file' not in vr:
        out.append('R19-VERIFY verify: must run notes.sh and update-restact-pins.sh --checksums-file')
    it = yaml.safe_dump(jobs['image'])
    if it.count('rewrite-timestamp=true') < 2:
        out.append('R20-IMAGE image: both of the two builds must set rewrite-timestamp=true')
    for tok in ('SOURCE_DATE_EPOCH', 'linux/amd64', 'linux/arm64',
                'image-structure.sh --release', 'image-boot-smoke.sh --release'):
        if tok not in it:
            out.append(f'R20-IMAGE image: missing {tok}')
    return out


def check_docker(t, d):
    out = []
    check_common(t, d, out, 'D')
    if set(d.get('on', {})) != {'workflow_dispatch'}:
        out.append('D01-TRIGGER docker.yml must be workflow_dispatch only (no tag, push or pull_request trigger)')
    for pat in ('-pg', '{{major}}', 'metadata-action', 'docker/login-action', 'push: true', 'docker push', 'ghcr.io', 'packages: write'):
        if pat in t:
            out.append(f'D03-NOPUSH docker.yml mentions {pat}: the dev validation builds and checks, it never publishes')
    jobs = d['jobs']
    for n, job in jobs.items():
        if job.get('runs-on') != ROUTED % 'arc-restact' or not guard_first(job):
            out.append(f'D05-RUNNER {n}: must be the routed arc-restact job with the guard first')
    body = '\n'.join('\n'.join(runs(j)) for j in jobs.values())
    for s in ('scripts/ci/image-structure.sh', 'scripts/ci/image-boot-smoke.sh'):
        if s not in body:
            out.append(f'D06-CHECKS docker.yml must run {s}')
    return out


def check_action(t, d):
    out = []
    r = d.get('runs', {})
    if r.get('using') != 'composite':
        out.append('A01-COMPOSITE release-build must be a composite action')
    body = '\n'.join(s.get('run', '') for s in r.get('steps', []))
    if 'scripts/release/build-target.sh' not in body:
        out.append('A01-COMPOSITE release-build must run scripts/release/build-target.sh')
    if '${{' in body:
        out.append('A02-INJECTION release-build: a ${{ }} expression inside run: (pass it through env:)')
    for s in r.get('steps', []):
        u = s.get('uses', '')
        if u and not u.startswith('./') and not PIN.match(u):
            out.append(f'A03-PIN release-build: action not pinned: {u}')
    return out


CHECKS = {'release': check_release, 'docker': check_docker, 'action': check_action}


def run(kind, path):
    t, d = load(path)
    return CHECKS[kind](t, d)


# (kind, name, old, new, rule that must report). `old` must occur once, so fixture drift fails loudly.
MUTANTS = [
    ('release', 'a pull_request trigger', "workflow_dispatch:\n    inputs:", "pull_request:\n  workflow_dispatch:\n    inputs:", 'R01-TRIGGERS'),
    ('release', 'a branch push trigger', "tags: ['v*']", "branches: [main]", 'R01-TRIGGERS'),
    ('release', 'write-all top-level permissions', "permissions:\n  contents: read\n\njobs:", "permissions: write-all\n\njobs:", 'R-PERMS'),
    ('release', 'verify drops its preflight dependency', "  verify:\n    needs: preflight\n", "  verify:\n", 'R04-PREFLIGHT'),
    ('release', 'the image job on a hosted literal', "  image:\n    needs: [preflight, runners]\n    runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact' || 'ubuntu-latest' }}", "  image:\n    needs: [preflight, runners]\n    runs-on: ubuntu-latest", 'R05-RUNNER'),
    ('release', 'a heavy job on the light pool', "  runners:\n    needs: preflight\n    runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact'", "  runners:\n    needs: preflight\n    runs-on: ${{ github.repository_id == '1255628624' && 'arc-light'", 'R05-RUNNER'),
    ('release', 'the guard step removed from runners', "  runners:\n    needs: preflight\n    runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact' || 'ubuntu-latest' }}\n    timeout-minutes: 60\n    steps:\n      - name: refuse a non-hosted runner unless the repository is private\n        if: ${{ runner.environment != 'github-hosted' && github.repository_id != '1255628624' }}\n        run: |\n          echo \"::error::wrong runner\" >&2\n          exit 1\n", "  runners:\n    needs: preflight\n    runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact' || 'ubuntu-latest' }}\n    timeout-minutes: 60\n    steps:\n", 'R06-GUARD'),
    ('release', 'a self-hosted label in the hosted matrix', "- os: macos-15", "- os: arc-restact", 'R07-HOSTED'),
    ('release', 'build-hosted without the private skip', "    if: ${{ !github.event.repository.private }}\n", "", 'R07-HOSTED'),
    ('release', 'publish on a self-hosted pool', "    runs-on: ubuntu-latest\n    environment: release", "    runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact' || 'ubuntu-latest' }}\n    environment: release", 'R08-PUBLISH'),
    ('release', 'publish without the release environment', "    environment: release\n", "", 'R08-PUBLISH'),
    ('release', 'publish that also runs on dispatch', "github.event_name == 'push' && ", "", 'R08-PUBLISH'),
    ('release', 'publish that ignores a private repository', " && !github.event.repository.private && !cancelled()", " && !cancelled()", 'R08-PUBLISH'),
    ('release', 'id-token granted to a build job', "  build-hosted:\n    needs: [preflight, runners]\n", "  build-hosted:\n    permissions:\n      id-token: write\n    needs: [preflight, runners]\n", 'R09-PRIV'),
    ('release', 'a cache in a build', "      - run: scripts/release/build-runners.sh\n", "      - uses: actions/cache@8d9e4a1c5b7f3a2d6e0c9b8a7f6e5d4c3b2a1f0e # v4\n        with:\n          path: target\n          key: k\n      - run: scripts/release/build-runners.sh\n", 'R-BANNED'),
    ('release', 'a QEMU step', "      - uses: docker/setup-buildx-action", "      - uses: docker/setup-qemu-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f # v3\n      - uses: docker/setup-buildx-action", 'R-BANNED'),
    ('release', 'an action pinned to a tag', "uses: actions/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c # v8.0.1", "uses: actions/download-artifact@v8", 'R-PIN'),
    ('release', 'a release published without a draft', "gh release create \"$TAG\" --draft --title", "gh release create \"$TAG\" --title", 'R13-DRAFT'),
    ('release', 'undraft before upload', "          gh release upload \"$TAG\" dist/*.tar.gz checksums.txt\n", "          gh release edit \"$TAG\" --draft=false\n          gh release upload \"$TAG\" dist/*.tar.gz checksums.txt\n", 'R13-DRAFT'),
    ('release', 'no subject-checksums attestation', "          subject-checksums: checksums.txt\n", "          subject-path: dist/x\n", 'R14-ATTEST'),
    ('release', 'an unguarded image push', "        if: ${{ vars.PUBLISH_APPROVED == 'true' }}\n", "", 'R15-PUSH'),
    ('release', 'skopeo from the runner PATH', "docker run --rm -v \"$PWD:/w\" quay.io/skopeo/stable@sha256:1111111111111111111111111111111111111111111111111111111111111111 copy", "skopeo copy", 'R21-SKOPEO'),
    ('release', 'an artifact kept for the default 90 days', "          name: runners\n          path: dist/runners\n          retention-days: 1\n", "          name: runners\n          path: dist/runners\n", 'R16-RETENTION'),
    ('release', 'hosted build not using the composite action', "      - uses: ./.github/actions/release-build\n        with:\n          target: ${{ matrix.target }}\n", "      - run: cargo build --release\n", 'R17-BUILD'),
    ('release', 'a workflow input interpolated into a shell', "scripts/release/preflight.sh --dispatch-version \"$DISPATCH_VERSION\"", "scripts/release/preflight.sh --dispatch-version ${{ inputs.version }}", 'R18-INJECTION'),
    ('release', 'the tag name interpolated into a shell', "gh release edit \"$TAG\" --draft=false", "gh release edit ${{ github.ref_name }} --draft=false", 'R18-INJECTION'),
    ('release', 'verify without the pins updater', "      - run: plugins/tools/update-restact-pins.sh --checksums-file checksums.txt --dry-run\n", "", 'R19-VERIFY'),
    ('release', 'an image build without a reproducible timestamp', "dest=a-$flavour.tar,rewrite-timestamp=true", "dest=a-$flavour.tar", 'R20-IMAGE'),
    ('release', 'an image job that skips the release structure check', "      - run: scripts/ci/image-structure.sh --release restactd:release-slim\n", "", 'R20-IMAGE'),
    ('docker', 'a tag trigger', "on:\n  workflow_dispatch:", "on:\n  push:\n    tags: ['v*']\n  workflow_dispatch:", 'D01-TRIGGER'),
    ('docker', 'a registry login and push', "      - run: docker build", "      - uses: docker/login-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f # v3\n      - run: docker build", 'D03-NOPUSH'),
    ('docker', 'the -pg variant', "restactd-check:default .", "restactd-check:default . && docker build -t restactd-check:pg --build-arg WITH_PG=1 -pg .", 'D03-NOPUSH'),
    ('docker', 'a hosted literal runner', "runs-on: ${{ github.repository_id == '1255628624' && 'arc-restact' || 'ubuntu-latest' }}", "runs-on: ubuntu-latest", 'D05-RUNNER'),
    ('docker', 'a missing boot smoke', "      - run: scripts/ci/image-boot-smoke.sh restactd-check:default\n", "", 'D06-CHECKS'),
    ('action', 'a non-composite action', "using: composite", "using: node20", 'A01-COMPOSITE'),
    ('action', 'an input interpolated into a shell', "run: scripts/release/build-target.sh \"$TARGET\"", "run: scripts/release/build-target.sh ${{ inputs.target }}", 'A02-INJECTION'),
]

GOOD = {'release': 'release.good.yml', 'docker': 'docker.good.yml', 'action': 'action.good.yml'}
REAL = {'release': '.github/workflows/release.yml', 'docker': '.github/workflows/docker.yml',
        'action': '.github/actions/release-build/action.yml'}


def main():
    here = os.path.join(ROOT, 'scripts', 'release', 'fixtures')
    ok = bad = 0

    def row(good, desc, detail=''):
        nonlocal ok, bad
        if good:
            ok += 1
            print(f'ok   {desc}')
        else:
            bad += 1
            print(f'FAIL {desc}')
            if detail:
                print('     ' + detail.replace('\n', '\n     '))

    for kind, f in GOOD.items():
        v = run(kind, os.path.join(here, f))
        row(not v, f'the good {kind} fixture satisfies every rule (the rules are sound)', '\n'.join(v))
    tmp = os.path.join(os.environ.get('TMPDIR', '/tmp'), f'wfmut-{os.getpid()}')
    os.makedirs(tmp, exist_ok=True)
    for kind, name, old, new, rule in MUTANTS:
        src = open(os.path.join(here, GOOD[kind])).read()
        if src.count(old) != 1:
            row(False, f'mutant [{name}] does not apply', f'the fixture no longer contains exactly one: {old[:60]!r}')
            continue
        p = os.path.join(tmp, 'm.yml')
        open(p, 'w').write(src.replace(old, new))
        v = run(kind, p)
        hit = [x for x in v if x.split()[0] == rule]
        row(bool(hit), f'{kind}: {name} is rejected as {rule}', 'reported: ' + (' | '.join(v) or 'nothing'))
    for kind, f in REAL.items():
        path = os.path.join(ROOT, f)
        if not os.path.exists(path):
            row(False, f'{f} satisfies every rule', 'the file does not exist')
            continue
        v = run(kind, path)
        row(not v, f'{f} satisfies every rule', '\n'.join(v))
    print(f'\n{ok} passed, {bad} failed')
    sys.exit(1 if bad else 0)


main()
