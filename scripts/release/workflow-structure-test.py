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
import copy, re, sys, os, tempfile
import yaml

ROUTED = "${{ github.repository_id == '1255628624' && '%s' || 'ubuntu-latest' }}"
PIN = re.compile(r'^[^@\s]+@[0-9a-f]{40}$')
RETENTION = '${{ github.event.repository.private && 1 || 7 }}'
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


def retention(v):
    try:
        return int(v)
    except (TypeError, ValueError):
        return 0


def referenced_scripts(text):
    """The contents of every scripts/(release|ci)/*.sh the text names and the tree has (the thin workflow
    moves logic into scripts; the structure rules look through the call)."""
    out = ''
    for m in sorted(set(re.findall(r'scripts/(?:release|ci)/[A-Za-z0-9_.-]+\.sh', text))):
        f = os.path.join(ROOT, m)
        if os.path.isfile(f):
            out += '\n' + open(f).read()
    return out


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
    if set(jobs) not in (want, want | {'docs'}):   # `docs` (restact#901) is required of the real file by R50, not of the fixtures
        out.append(f'R03-JOBS jobs must be exactly {sorted(want)} (plus docs), got {sorted(jobs)}')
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
        if isinstance(p, str):   # `permissions: write-all` (a string) is a violation, not a crash
            if n != 'publish' or p != 'read-all':
                out.append(f'R09-PRIV {n}: permissions: {p} is a blanket grant')
            continue
        if n != 'publish' and (set(p) & priv or 'write' in p.values()):
            out.append(f'R09-PRIV {n}: holds a privileged permission, only publish may')
    pp = pub.get('permissions') or {}
    if isinstance(pp, str) or not {'id-token', 'attestations'} <= set(pp):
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
    sk = [s for s in steps(pub) if 'skopeo' in s.get('run', '') or 'push-images.sh' in s.get('run', '')]
    if not sk or any('PUBLISH_APPROVED' not in str(s.get('if', '')) for s in sk):
        out.append('R15-PUSH publish: every image push step must be guarded by PUBLISH_APPROVED')
    if any('skopeo' in s.get('run', '') and not re.search(r'quay\.io/skopeo/\S+@sha256:[0-9a-f]{64}', s.get('run', '')) for s in sk):
        out.append('R21-SKOPEO publish: skopeo must run from a digest-pinned container')
    for n, job in jobs.items():
        for s in steps(job):
            if str(s.get('uses', '')).startswith('actions/upload-artifact@') and (s.get('with') or {}).get('retention-days') != RETENTION:
                out.append(f'R16-RETENTION {n}: upload-artifact must set retention-days to [{RETENTION}] (7 days in the public repository, where a re-run after a failed publish needs them; 1 in the private one)')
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
    it = yaml.safe_dump(jobs['image']) + referenced_scripts(yaml.safe_dump(jobs['image']))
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
    if not re.search(r'scripts/release/build-target\.sh "\$TARGET" "\$VERSION"', body):
        out.append('A01-COMPOSITE release-build must run scripts/release/build-target.sh "$TARGET" "$VERSION" (the script builds, packages and smokes)')
    for m in unresolved_scripts(body):
        out.append(f'A05-SCRIPTS release-build runs {m}, which does not exist or is not executable')
    envs = [s.get('env', {}) for s in r.get('steps', []) if 'build-target.sh' in s.get('run', '')]
    if not any(str(e.get('RESTACT_RELEASE_WORK', '')).startswith('${{ runner.temp }}') for e in envs):
        out.append('A07-WORKDIR release-build must set RESTACT_RELEASE_WORK under ${{ runner.temp }} (ARC dind shares only the work tree and /tmp)')
    if '${{' in body:
        out.append('A02-INJECTION release-build: a ${{ }} expression inside run: (pass it through env:)')
    for s in r.get('steps', []):
        u = s.get('uses', '')
        if u and not u.startswith('./') and not PIN.match(u):
            out.append(f'A03-PIN release-build: action not pinned: {u}')
    return out


def unresolved_scripts(text):
    """Every repo script (scripts/ or plugins/ ... .sh|.py) the text names that is missing or, for a .sh, not executable."""
    out = []
    for m in sorted(set(re.findall(r'(?<![\w/.-])((?:scripts|plugins)/[A-Za-z0-9_./-]+\.(?:sh|py))\b', text))):
        f = os.path.join(ROOT, m)
        if not os.path.isfile(f) or (m.endswith('.sh') and not os.access(f, os.X_OK)):
            out.append(m)
    return out


def check_build_target(text):
    """build-target.sh builds, packs the four per-target products, then smokes the tarballs it packed."""
    out = []
    if not text:
        return ['A04-SMOKE scripts/release/build-target.sh is missing']
    text = '\n'.join(l for l in text.split('\n') if not l.lstrip().startswith('#'))   # comments may name what they describe
    pk = [m.start() for m in re.finditer(r'package\.sh', text)]
    sm = [m.start() for m in re.finditer(r'smoke\.sh', text)]
    for prod in ('restactd', 'restactd-full', 'restact', 'restact-conformance'):
        if not re.search(r'--product ' + re.escape(prod) + r'\b(?![-\w])', text):
            out.append(f'A04-SMOKE build-target.sh must package --product {prod}')
    if not sm or not pk or min(sm) < max(pk):
        out.append('A04-SMOKE build-target.sh must run smoke.sh on the packaged tarballs, after every package.sh call')
    if 'build-linux.sh' not in text or 'build-binaries.sh' not in text:
        out.append('A06-BUILD build-target.sh must build through build-linux.sh (Linux) and build-binaries.sh (macOS)')
    return out


def norm(c):
    """An `if:` condition with a surrounding ${{ }} removed and whitespace collapsed."""
    c = str(c).strip()
    m = re.fullmatch(r'\$\{\{(.*)\}\}', c, re.S)
    return ' '.join((m.group(1) if m else c).split())


def private_id(d):
    m = re.search(r"github\.repository_id == '(\d+)'", str(d['jobs']['preflight'].get('runs-on', '')))
    return m.group(1) if m else '<private repository id not found in the routed runs-on>'


def job_text(job):
    """The job's YAML plus the contents of every release/ci script it calls."""
    t = yaml.safe_dump(job)
    return t + referenced_scripts(t)


def makefile_recipe(target):
    mk = open(os.path.join(ROOT, 'Makefile')).read().split('\n')
    body, on = [], False
    for l in mk:
        if re.match(r'^[A-Za-z0-9_.-]+:', l):
            on = l.startswith(target + ':')
            continue
        if on and l.startswith('\t'):
            body.append(l)
    return '\n'.join(body)


def published_if(d):
    return ("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && github.repository == 'stackumi/restactd' "
            f"&& github.repository_id != '{private_id(d)}' && !github.event.repository.private && !cancelled() && !failure()")


def packs_runners(text):
    """True when the text (or a release/ci script it calls) PACKS the runners tarball: it runs
    package.sh --product restactd-runners, or a `tar` command line that produces restactd-runners-*. Merely naming the file
    (the release notes, the checksums set) is not packing."""
    full = text + referenced_scripts(text)
    return re.search(r'package\.sh[^\n]*--product restactd-runners\b', full) is not None or re.search(r'(?m)(^|[\s;&|(])tar\s[^\n]*restactd-runners-', full) is not None


def check_release_r1(t, d):
    """The r1 code-review rules (2026-10-29). Run on the REAL release.yml only; the unit of mutation is
    a deep copy of the real parsed file (see REAL_MUTANTS), so every rule is also proven to bite."""
    out = []
    jobs = d['jobs']
    pub = jobs['publish']
    pid = private_id(d)
    want_pub = published_if(d)
    if norm(pub.get('if', '')) != want_pub:
        out.append(f'R22-PUBLISH-IF publish: if must be exactly [{want_pub}], got [{norm(pub.get("if", ""))}]')
    if norm(jobs['build-hosted'].get('if', '')) != '!github.event.repository.private':
        out.append(f'R23-HOSTED-IF build-hosted: if must be exactly [!github.event.repository.private], got [{norm(jobs["build-hosted"].get("if", ""))}]')
    for n, job in jobs.items():
        if n == 'publish':
            continue
        jt = yaml.safe_dump(job)
        for pat in ('--push', 'docker push', 'push: true', 'push-to-registry', 'type=registry'):
            if pat in jt:
                out.append(f'R24-NOPUSH {n}: mentions {pat}; only publish may push or attest an image (skopeo is fine for a local archive conversion)')
    for s in steps(pub):
        if 'subject-checksums' in (s.get('with') or {}) and 'if' in s:
            out.append('R25-ATTEST-IF publish: the checksums attestation step must run unconditionally (no if:)')
    for n, job in jobs.items():
        for s in steps(job):
            w = s.get('with') or {}
            if s.get('uses') == './.github/actions/release-build':
                if w.get('version') != '${{ needs.preflight.outputs.version }}':
                    out.append(f'R26-VERSION-SRC {n}: the version input must be ${{{{ needs.preflight.outputs.version }}}}, got {w.get("version")!r}')
                if w.get('target') != '${{ matrix.target }}' and '${{' in str(w.get('target')):
                    out.append(f'R26-VERSION-SRC {n}: the target input must be a literal or matrix.target, got {w.get("target")!r}')
            elif 'version' in w and '${{' in str(w['version']) and w['version'] != '${{ needs.preflight.outputs.version }}':
                out.append(f'R26-VERSION-SRC {n}: a version input from {w["version"]!r}')
    # The runners tarball is packed exactly once, by runners or verify, never per build leg.
    packers = [n for n, j in jobs.items() if packs_runners('\n'.join(runs(j)))]
    if len(packers) != 1 or packers[0] not in ('runners', 'verify'):
        out.append(f'R28-RUNNERS-TARBALL restactd-runners-v<VERSION>.tar.gz must be packed by exactly one of runners/verify, found in {packers}')
    act = os.path.join(ROOT, '.github/actions/release-build/action.yml')
    if os.path.exists(act):
        at = open(act).read()
        if packs_runners(at):
            out.append('R28-RUNNERS-TARBALL the release-build action (a per-leg step) must not pack the runners tarball')
    # Thin workflow.
    for n, job in jobs.items():
        for r in runs(job):
            if re.search(r'sha256sum(?! -c)', r) and 'update-restact-pins.sh' not in r and 'pins' not in r:
                out.append(f'R29-THIN {n}: inline sha256sum in run: (use scripts/release/checksums.sh)')
            if 'docker buildx build' in r or re.search(r'for flavour in', r):
                out.append(f'R29-THIN {n}: an inline image build loop in run: (use scripts/release/stage-images.sh)')
    for n, scr in (('verify', 'checksums.sh'), ('image', 'stage-images.sh'), ('publish', 'push-images.sh')):
        if f'scripts/release/{scr}' not in '\n'.join(runs(jobs[n])):
            out.append(f'R29-THIN {n}: must call scripts/release/{scr}')
    for scr in ('checksums.sh', 'stage-images.sh', 'push-images.sh'):
        f = os.path.join(ROOT, 'scripts/release', scr)
        if not (os.path.isfile(f) and os.access(f, os.X_OK)):
            out.append(f'R29-THIN scripts/release/{scr} must exist and be executable')
    pj = os.path.join(ROOT, 'scripts/release/push-images.sh')
    if os.path.isfile(pj) and not re.search(r'quay\.io/skopeo/\S+@sha256:[0-9a-f]{64}', open(pj).read()):
        out.append('R29-THIN push-images.sh: skopeo must run from a digest-pinned container')
    # Handoff integrity.
    ps = steps(pub)
    ptxt = '\n'.join(runs(pub))
    i_sum, i_up = ptxt.find('sha256sum -c'), ptxt.find('gh release upload')
    if not (0 <= i_sum < i_up):
        out.append('R30-HANDOFF publish: must run `sha256sum -c` over the downloaded assets before `gh release upload`')
    idx = lambda pred: next((i for i, s in enumerate(ps) if pred(s)), None)
    i_dig = idx(lambda s: 'index.json' in s.get('run', '') and 'needs.image.outputs.slim' in str(s.get('env', {})) and 'needs.image.outputs.full' in str(s.get('env', {})))
    i_push = idx(lambda s: 'skopeo' in s.get('run', '') or 'push-images.sh' in s.get('run', ''))
    i_att = idx(lambda s: str(s.get('uses', '')).startswith('actions/attest-build-provenance@') and 'subject-digest' in (s.get('with') or {}))
    if i_dig is None:
        out.append('R30-HANDOFF publish: a step must compare each OCI archive index.json digest with needs.image.outputs.slim/full (both in env:)')
    elif any(x is not None and i_dig > x for x in (i_push, i_att)):
        out.append('R30-HANDOFF publish: the OCI digest check must come before the skopeo push and the image attestation')
    # Re-runs.
    if not (0 <= ptxt.find('release-state.sh') < ptxt.find('gh release create')):
        out.append('R31-RERUN publish: create the draft only if absent (release-state.sh before `gh release create`; r2 replaced the inline gh release view)')
    if '--clobber' not in ptxt:
        out.append('R31-RERUN publish: `gh release upload` must use --clobber')
    cc = d.get('concurrency')
    if not isinstance(cc, dict) or 'github.ref' not in str(cc.get('group', '')) or cc.get('cancel-in-progress') is not False:
        out.append('R31-RERUN release.yml: needs concurrency: {group keyed on github.ref, cancel-in-progress: false}')
    # PUBLISH_APPROVED is read once.
    whole = yaml.safe_dump(d)
    if whole.count('vars.PUBLISH_APPROVED') != 1:
        out.append(f'R32-APPROVED vars.PUBLISH_APPROVED must be read in exactly one place, found {whole.count("vars.PUBLISH_APPROVED")}')
    if 'vars.PUBLISH_APPROVED' not in yaml.safe_dump(pub.get('env', {})):
        out.append('R32-APPROVED publish: vars.PUBLISH_APPROVED must be read once, at the publish job env: scope')
    for n in jobs:
        if n != 'publish' and 'PUBLISH_APPROVED' in yaml.safe_dump(jobs[n]):
            out.append(f'R32-APPROVED {n}: must not branch on PUBLISH_APPROVED')
    # The conformance fixtures are built once in `runners` and every build leg downloads them (the hosted legs
    # cannot build them), so the conformance tarball is the same on every target.
    if not any('build-fixtures.sh' in r for r in runs(jobs['runners'])):
        out.append('R36-FIXTURES runners must run scripts/release/build-fixtures.sh')
    if not any(str(x.get('uses', '')).startswith('actions/upload-artifact@') and (x.get('with') or {}).get('name') == 'fixtures' for x in steps(jobs['runners'])):
        out.append('R36-FIXTURES runners must upload an artifact named fixtures')
    for n in ('build-linux-x86_64', 'build-hosted'):
        if not any(str(x.get('uses', '')).startswith('actions/download-artifact@') and (x.get('with') or {}).get('name') == 'fixtures' and (x.get('with') or {}).get('path') == 'dist/fixtures' for x in steps(jobs[n])):
            out.append(f'R36-FIXTURES {n} must download the fixtures artifact to dist/fixtures')
    # Minors.
    for s in steps(jobs['image']):
        if str(s.get('uses', '')).startswith('actions/upload-artifact@') and (s.get('with') or {}).get('name') == 'image-oci':
            pth = str((s.get('with') or {}).get('path'))
            if pth != 'a-*.tar':
                out.append(f'R33-OCI image-oci must upload exactly a-*.tar (the archives publish pushes), path is {pth!r}')
    vt = '\n'.join(runs(jobs['verify']))
    pin_steps = [s for s in steps(jobs['verify']) if 'update-restact-pins.sh' in s.get('run', '')]
    cmp_steps = [s for s in steps(jobs['verify']) if 'sha256sum' in s.get('run', '') and re.search(r'SHA256_|pins', s.get('run', ''))
                 or re.search(r'scripts/release/\S*pins\S*\.sh', s.get('run', ''))]
    if not pin_steps or '--pins-file' not in vt or not cmp_steps:
        out.append('R34-PINS-SHA verify: after update-restact-pins.sh writes the temp pins file, compare its three SHA256_* values with `sha256sum` of the restact tarballs')
    # Notes are written by publish (the only job that knows whether images were pushed).
    pn = [x for x in steps(pub) if 'notes.sh' in x.get('run', '')]
    if not pn or not any('--no-images' in x['run'] and 'PUBLISH_APPROVED' in x['run'] + str(x.get('env', {})) for x in pn):
        out.append('R35-NOTES publish: must run notes.sh and pass --no-images based on PUBLISH_APPROVED')
    for x in steps(jobs['verify']):
        if 'notes.sh' in x.get('run', '') and 'assets' in x['run']:
            out.append('R35-NOTES verify: must not write notes into assets/ (publish produces the final notes)')
    for x in steps(jobs['verify']):
        if str(x.get('uses', '')).startswith('actions/upload-artifact@') and 'notes' in str((x.get('with') or {}).get('path')):
            out.append('R35-NOTES verify: must not upload notes')
    # The release notes print the WebAssembly runner's hashes, so every notes.sh call needs its sums file.
    wn = [(n, x) for n in ('verify', 'publish') for x in steps(jobs[n]) if 'notes.sh' in x.get('run', '')]
    if not any(n == 'verify' for n, _ in wn):
        out.append('R36-WASM-SUMS verify: must run notes.sh')
    for n, x in wn:
        if '--wasm-runner-sums runners/wasm-runner/SHA256SUMS' not in x['run']:
            out.append(f'R36-WASM-SUMS {n}: notes.sh must be given --wasm-runner-sums runners/wasm-runner/SHA256SUMS')
    return out


def _find(job, pred):
    return next((i for i, x in enumerate(steps(job)) if pred(x)), None)


def _docs_env(job, s):
    e = dict(job.get('env') or {})
    e.update(s.get('env') or {})
    return e


def check_release_docs(t, d):
    """R50 (restact#901): the docs job builds the restactd docs with the FULL gate under the restact.org
    settings and attaches the tarball. Run on the REAL release.yml only; every rule is proven to bite by
    DOCS_MUTANTS."""
    out = []
    jobs = d['jobs']
    if 'docs' not in jobs:
        return ['R50-DOCS-JOB the release must have a `docs` job (it builds and packs the docs tarball)']
    j = jobs['docs']
    ss = steps(j)
    needs = j.get('needs')
    needs = [needs] if isinstance(needs, str) else list(needs or [])
    if 'preflight' not in needs:
        out.append(f'R50-DOCS-NEEDS docs: must need preflight, got {needs}')
    if j.get('runs-on') != 'ubuntu-latest':
        out.append(f'R50-DOCS-HOSTED docs: runs-on must be the literal ubuntu-latest (Docker, Playwright libraries and public registries), got {j.get("runs-on")!r}')
    if norm(j.get('if', '')) != '!github.event.repository.private':
        out.append(f'R50-DOCS-IF docs: if must be exactly [!github.event.repository.private] like build-hosted, got [{norm(j.get("if", ""))}]')
    # The only cache-named input allowed is setup-node's `package-manager-cache: false`, and it is required
    # there: the release never caches, and the input says so instead of resting on an upstream default.
    j2 = copy.deepcopy(j)
    sn = [s for s in steps(j2) if str(s.get('uses', '')).startswith('actions/setup-node@')]
    if not sn or any((s.get('with') or {}).get('package-manager-cache') is not False for s in sn):
        out.append('R50-DOCS-NOCACHE docs: setup-node must set package-manager-cache: false explicitly')
    for s in sn:
        (s.get('with') or {}).pop('package-manager-cache', None)
    jt = yaml.safe_dump(j2)
    if re.search(r'(?i)\bcache\b', jt):
        out.append('R50-DOCS-NOCACHE docs: no cache of any kind (no cache: pnpm, no actions/cache, no cache-dependency-path)')
    if 'install-deps chromium' not in '\n'.join(runs(j)):
        out.append('R50-DOCS-SETUP docs: must run `pnpm exec playwright install-deps chromium` (root), as docs-site.yml does')
    if 'make docs-site-install' not in '\n'.join(runs(j)):
        out.append('R50-DOCS-SETUP docs: must run make docs-site-install')
    i_chk = _find(j, lambda x: re.search(r'make\s+docs-site-check\b', x.get('run', '')) is not None)
    i_tar = _find(j, lambda x: 'docs-tarball.sh' in x.get('run', ''))
    if i_chk is None:
        out.append('R50-DOCS-GATE docs: must run the full gate, make docs-site-check')
    else:
        e = _docs_env(j, ss[i_chk])
        if e.get('DOCS_SITE') != 'https://restact.org' or e.get('DOCS_BASE') != '/docs':
            out.append(f'R50-DOCS-ENV docs: make docs-site-check must run with DOCS_SITE=https://restact.org and DOCS_BASE=/docs, got {e.get("DOCS_SITE")!r} / {e.get("DOCS_BASE")!r}')
    if i_tar is None:
        out.append('R50-DOCS-PACK docs: must run scripts/release/docs-tarball.sh')
    else:
        r = ss[i_tar].get('run', '')
        if i_chk is not None and i_tar <= i_chk:
            out.append('R50-DOCS-ORDER docs: docs-tarball.sh must run AFTER make docs-site-check (pack only what passed the gate)')
        for tok in ('--dist docs-site/dist', '--out', '--mtime'):
            if tok not in r:
                out.append(f'R50-DOCS-PACK docs: docs-tarball.sh must be given {tok}')
        if not re.search(r'--version\s+"?v\$\{?VERSION\}?"?', r):
            out.append('R50-DOCS-PACK docs: docs-tarball.sh must be given --version "v$VERSION"')
        if 'SOURCE_DATE_EPOCH' not in r or 'git log -1 --format=%ct' not in r:
            out.append('R50-DOCS-PACK docs: the mtime must come from SOURCE_DATE_EPOCH=$(git log -1 --format=%ct), as verify does')
        if (ss[i_tar].get('env') or {}).get('VERSION') != '${{ needs.preflight.outputs.version }}':
            out.append('R50-DOCS-PACK docs: VERSION must reach the pack step as env VERSION: ${{ needs.preflight.outputs.version }}')
    ups = [s for s in ss if str(s.get('uses', '')).startswith('actions/upload-artifact@')]
    if not any((s.get('with') or {}).get('name') == 'build-docs' for s in ups):
        out.append('R50-DOCS-UPLOAD docs: must upload an artifact named build-docs (verify downloads pattern build-*)')
    elif i_tar is not None and _find(j, lambda x: (x.get('with') or {}).get('name') == 'build-docs') < i_tar:
        out.append('R50-DOCS-UPLOAD docs: build-docs must be uploaded after the pack step')
    vruns = '\n'.join(runs(jobs['verify']))
    if not re.search(r'sha256sum\s+-c\s+--strict\s+"?restactd-docs-v"?\$\{?VERSION\}?"?\.tar\.gz\.sha256', vruns):
        out.append('R50-DOCS-VERIFY-SHA verify: must check the docs tarball against its .sha256 (sha256sum -c --strict restactd-docs-v"$VERSION".tar.gz.sha256)')
    elif 'cd assets' not in vruns:
        out.append('R50-DOCS-VERIFY-SHA verify: the .sha256 check must run in assets')
    v = jobs['verify'].get('needs')
    v = [v] if isinstance(v, str) else list(v or [])
    if 'docs' not in v:
        out.append(f'R50-DOCS-VERIFY verify: needs must include docs, got {v}')
    vi = norm(jobs['verify'].get('if', ''))
    if '!cancelled()' not in vi or '!failure()' not in vi:
        out.append('R50-DOCS-VERIFY verify: if must keep !cancelled() && !failure() so a skipped docs job (private repository) does not skip verify')
    return out



def _exec_run(run, files, env, cwd_setup=None):
    """Run a step's `run:` block the way Actions does (`bash -e`) in a scratch directory holding `files`
    ({path: bytes|str}); returns the exit code. The block is the REAL one (or a mutant of it)."""
    import subprocess, tempfile
    with tempfile.TemporaryDirectory(prefix='wst-exec-') as tmp:
        for rel, content in files.items():
            fp = os.path.join(tmp, rel)
            os.makedirs(os.path.dirname(fp), exist_ok=True)
            with open(fp, 'wb') as f:
                f.write(content if isinstance(content, bytes) else content.encode())
            if rel.endswith('.sh'):
                os.chmod(fp, 0o755)
        e = {'PATH': os.environ['PATH'], 'HOME': tmp, 'RUNNER_TEMP': tmp, 'GITHUB_OUTPUT': os.path.join(tmp, 'out')}
        e.update(env)
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', run], cwd=tmp, env=e,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return r.returncode


PINS_STUB = r"""#!/usr/bin/env bash
# a stand-in for plugins/tools/update-restact-pins.sh: writes the pins file from the checksums file,
# or (STUB=badN) a wrong hash for the Nth target (0, 1 or 2)
while [ $# -gt 0 ]; do case "$1" in --pins-file) P="$2"; shift ;; --checksums-file) C="$2"; shift ;; esac; shift; done
: > "$P"
i=0
for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do
  h="$(grep " restact-v.*-$t.tar.gz\$" "$C" | cut -d' ' -f1)"
  [ "$STUB" = "bad$i" ] && h=0000000000000000000000000000000000000000000000000000000000000000
  v="SHA256_$(printf '%s' "$t" | tr 'a-z-' 'A-Z_')"
  printf '%s="%s"\n' "$v" "$h" >> "$P"
  i=$((i + 1))
done
"""


def exec_pins_step(d, stub):
    """Exit code of verify's pins step with a good (stub=good) or wrong (stub=bad) pins file; None if absent."""
    i = _find(d['jobs']['verify'], lambda x: 'update-restact-pins.sh' in x.get('run', ''))
    if i is None:
        return None
    t = ['x86_64-unknown-linux-gnu', 'aarch64-unknown-linux-gnu', 'aarch64-apple-darwin']
    files = {'plugins/tools/update-restact-pins.sh': PINS_STUB}
    import hashlib
    lines = ''
    for x in t:
        body = ('tarball ' + x).encode()
        files[f'assets/restact-v1.0.0-{x}.tar.gz'] = body
        lines += f'{hashlib.sha256(body).hexdigest()}  restact-v1.0.0-{x}.tar.gz\n'
    files['assets/checksums.txt'] = lines
    return _exec_run(steps(d['jobs']['verify'])[i]['run'], files, {'VERSION': '1.0.0', 'STUB': stub, 'GITHUB_SHA': '0' * 40})


def exec_digest_step(d, slim, full):
    i = _find(d['jobs']['publish'], lambda x: 'index.json' in x.get('run', ''))
    if i is None:
        return None
    import subprocess, tempfile, io, tarfile, json
    files = {}
    for which, dg in (('slim', 'sha256:' + 'a' * 64), ('full', 'sha256:' + 'b' * 64)):
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode='w') as tf:
            data = json.dumps({'manifests': [{'digest': dg}]}).encode()
            ti = tarfile.TarInfo('index.json'); ti.size = len(data)
            tf.addfile(ti, io.BytesIO(data))
        files[f'images/a-{which}.tar'] = buf.getvalue()
    return _exec_run(steps(d['jobs']['publish'])[i]['run'], files, {'SLIM': slim, 'FULL': full})


def check_release_r2(t, d):
    """The r2 code-review rules (2026-10-29). REAL release.yml only; mutated deep copies prove each one bites."""
    out = []
    jobs = d['jobs']
    pub = jobs['publish']
    ps = steps(pub)
    ptxt = '\n'.join(runs(pub))
    # 2. Re-runs never touch a published release: the state comes from release-state.sh, which tells a
    # missing release from an API error; the image push re-checks that the release is still a draft.
    i_state = _find(pub, lambda x: 'release-state.sh' in x.get('run', '') and 'gh release create' in x.get('run', ''))
    if i_state is None:
        out.append('R36-STATE publish: the step that creates the draft must ask scripts/release/release-state.sh first')
    else:
        rs = ps[i_state]['run']
        if not 0 <= rs.find('release-state.sh') < rs.find('gh release create'):
            out.append('R36-STATE publish: release-state.sh must run before gh release create')
    if re.search(r'gh release view[^\n]*(/dev/null|\|\| *(true|:))', ptxt) or re.search(r'2>&1', '\n'.join(r for r in runs(pub) if 'gh release' in r)):
        out.append('R36-STATE publish: gh release view output/errors must not be swallowed (/dev/null, 2>&1, || true)')
    if 'gh release view' in ptxt:
        out.append('R36-STATE publish: ask release-state.sh, not an inline gh release view')
    i_push = _find(pub, lambda x: 'push-images.sh' in x.get('run', ''))
    if i_push is None or not 0 <= ps[i_push]['run'].find('release-state.sh --require-draft') < ps[i_push]['run'].find('push-images.sh'):
        out.append('R36-STATE publish: the image push step must run `release-state.sh --require-draft` before push-images.sh')
    # 5. Every check before the first write.
    i_sum = _find(pub, lambda x: 'sha256sum -c' in x.get('run', ''))
    i_dl = _find(pub, lambda x: str(x.get('uses', '')).startswith('actions/download-artifact@') and (x.get('with') or {}).get('name') == 'image-oci')
    i_dig = _find(pub, lambda x: 'index.json' in x.get('run', ''))
    i_first_write = _find(pub, lambda x: 'release-state.sh' in x.get('run', '') or 'gh release' in x.get('run', ''))
    if None in (i_sum, i_dl, i_dig, i_first_write):
        out.append('R37-ORDER publish: needs the checksum step, the image-oci download, the digest check and the draft step')
    else:
        if not (i_sum < i_first_write and i_dl < i_dig < i_first_write):
            out.append('R37-ORDER publish: sha256sum -c, the image download and the OCI digest check must all come before the draft is created')
        for j, x in enumerate(ps):
            if (str(x.get('uses', '')).startswith('actions/attest-build-provenance@') or 'push-images.sh' in x.get('run', '')) and j < i_dig:
                out.append('R37-ORDER publish: an attestation or push comes before the OCI digest check')
    # 6. Upload exactly the names in checksums.txt.
    up = [x for x in ps if 'gh release upload' in x.get('run', '')]
    if not up or any('*' in x['run'] or 'asset-names.sh' not in x['run'] for x in up):
        out.append('R38-UPLOAD publish: gh release upload must take the names from scripts/release/asset-names.sh, never a glob')
    # 4. The two private-dry-run flags hang on github.event.repository.private, exactly.
    for n, job in jobs.items():
        for x in steps(job):
            r = x.get('run', '')
            for flag in ('--amd64-only', '--x86-only'):
                if flag not in r:
                    continue
                want_job = 'image' if flag == '--amd64-only' else 'verify'
                if n != want_job:
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} belongs to the {want_job} job only')
                if (x.get('env') or {}).get('PRIVATE') != '${{ github.event.repository.private }}':
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} must hang on env PRIVATE: ${{{{ github.event.repository.private }}}} exactly (the key build-hosted skips on), got {(x.get("env") or {}).get("PRIVATE")!r}')
                if not re.search(r'if \[ "\$PRIVATE" = true \]; then [^\n]*' + re.escape(flag), r):
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} must be set only under `if [ "$PRIVATE" = true ]`')
    for n, job in jobs.items():
        for x in steps(job):
            r = x.get('run', '')
            if ('stage-images.sh' in r and '--amd64-only' not in r) or ('scripts/release/checksums.sh' in r and '--x86-only' not in r):
                out.append(f'R39-PRIVATE-FLAG {n}: the script is called without its private-dry-run flag path')
    # 7. publish checks out the triggering sha only.
    for x in ps:
        if str(x.get('uses', '')).startswith('actions/checkout@'):
            w = x.get('with') or {}
            if set(w) - {'persist-credentials'}:
                out.append(f'R40-CHECKOUT publish: checkout must take no ref/repository/path input (the triggering sha only), got {sorted(set(w) - {"persist-credentials"})}')
    # 7. The pins comparison and the digest comparison are behaviour: execute the real steps.
    good = exec_pins_step(d, 'good')
    wrong = 0 if any(exec_pins_step(d, f'bad{n}') == 0 for n in (0, 1, 2)) else 1
    if good is None:
        out.append('R41-PINS-EXEC verify: no pins step to execute')
    elif good != 0:
        out.append(f'R41-PINS-EXEC verify: the pins step fails on matching hashes (exit {good})')
    elif wrong == 0:
        out.append('R41-PINS-EXEC verify: the pins step passes a pins file whose hash for ANY target is not the tarball\'s (the comparison must be fatal for every target)')
    dg = 'sha256:' + 'a' * 64, 'sha256:' + 'b' * 64
    ok_, bad_, empty_ = exec_digest_step(d, *dg), exec_digest_step(d, dg[0], 'sha256:' + 'c' * 64), exec_digest_step(d, '', dg[1])
    if ok_ is None:
        out.append('R42-DIGEST-EXEC publish: no digest step to execute')
    elif ok_ != 0:
        out.append(f'R42-DIGEST-EXEC publish: the digest step fails on matching digests (exit {ok_})')
    elif bad_ == 0 or empty_ == 0:
        out.append('R42-DIGEST-EXEC publish: the digest step must fail on a differing digest and on an empty expected digest')
    return out



def check_scripts_and_make():
    out = []
    if not os.path.isfile(os.path.join(ROOT, 'scripts/release/checksums-test.sh')):
        out.append('S01-CHECKSUMS-TEST scripts/release/checksums-test.sh is missing')
    # Each release test runs once in the static gates: check-version runs bump-version-test.sh, and
    # release-static runs every scripts/release/*-test.sh by glob, so the two must not overlap.
    cv, rs = makefile_recipe('check-version'), makefile_recipe('release-static')
    runs_cv = 'bump-version-test.sh' in cv
    runs_rs = '*-test.sh' in rs or 'bump-version-test.sh' in rs
    if runs_cv and runs_rs:
        out.append('M01-ONCE bump-version-test.sh runs twice in the static gates (check-version and the release-static glob)')
    # Every repo script a workflow or composite action runs exists and is executable (a missing
    # scripts/release/build-target.sh made the whole release-build action unrunnable).
    wf = os.path.join(ROOT, '.github')
    for dp, _, fns in sorted(os.walk(wf)):
        for fn in sorted(fns):
            if fn.endswith(('.yml', '.yaml')):
                path = os.path.join(dp, fn)
                for m in unresolved_scripts(open(path).read()):
                    out.append(f'S03-SCRIPTS {os.path.relpath(path, ROOT)} runs {m}, which does not exist or is not executable')
    # One layout for the runners tarball: package.sh --product restactd-runners (share/restactd/runners/).
    if os.path.exists(os.path.join(ROOT, 'scripts/release/pack-runners.sh')) or os.path.exists(os.path.join(ROOT, 'scripts/release/pack-runners-test.sh')):
        out.append('S04-ONE-LAYOUT pack-runners.sh (a flat tarball) must not exist beside package.sh --product restactd-runners')
    for dp, _, fns in os.walk(os.path.join(ROOT, 'scripts')):
        for fn in fns:
            if fn.endswith(('.sh', '.py')) and fn != 'workflow-structure-test.py' and 'pack-runners' in open(os.path.join(dp, fn)).read():
                out.append(f'S04-ONE-LAYOUT {os.path.relpath(os.path.join(dp, fn), ROOT)} still names pack-runners')
    # The light static job must not run the heavy lint-test job's package-check tests, and nothing runs twice.
    rs_ = makefile_recipe('release-static')
    if 'package-check' not in rs_:
        out.append('S05-STATIC release-static must exclude scripts/release/package-check*.sh (they need the warm CARGO_HOME of the heavy lint-test job)')
    sg = re.search(r'(?m)^STATIC_GATES\s*:=(.*)$', open(os.path.join(ROOT, 'Makefile')).read())
    for g in ('package-test', 'release-runners-test', 'crate-metadata-test'):
        if sg and re.search(r'(?<![\w-])' + g + r'(?![\w-])', sg.group(1)):
            out.append(f'S05-STATIC {g} is in STATIC_GATES but release-static already runs its test script (it would run twice)')
    ci = open(os.path.join(ROOT, '.github/workflows/ci.yml')).read()
    for g in ('package-test', 'release-runners-test', 'crate-metadata-test'):
        if re.search(r'run: make ' + g + r'\b', ci):
            out.append(f'S05-STATIC ci.yml runs make {g}, which release-static already covers')
    # make release-local runs the same verify the workflow runs, through the same scripts.
    rl = open(os.path.join(ROOT, 'scripts/release/release-local.sh')).read()
    for need in ('scripts/release/build-target.sh', 'scripts/release/checksums.sh', 'scripts/release/notes.sh', 'plugins/tools/update-restact-pins.sh'):
        if need not in rl:
            out.append(f'S06-LOCAL release-local.sh must run {need}')
    if 'hashlib' in rl or re.search(r'>\s*"?\$OUT/SHA256SUMS', rl):
        out.append('S06-LOCAL release-local.sh must not hash the tarballs itself (checksums.sh writes checksums.txt)')
    bt = os.path.join(ROOT, 'scripts/release/build-target.sh')
    out += check_build_target(open(bt).read() if os.path.isfile(bt) else '')
    # BuildKit is pinned once (stage-images.sh) and the workflow's setup-buildx builder uses the same ref.
    si = open(os.path.join(ROOT, 'scripts/release/stage-images.sh')).read()
    pin = re.search(r'(?m)^BUILDKIT_IMAGE=(moby/buildkit:v[0-9][0-9.]*@sha256:[0-9a-f]{64})\s*$', si)
    if not pin:
        out.append('S07-BUILDKIT stage-images.sh must pin BUILDKIT_IMAGE=moby/buildkit:vX.Y.Z@sha256:<index digest>')
    for ln in si.split('\n'):
        if 'buildx create' in ln and not ln.lstrip().startswith('#') and '--driver-opt "image=$BUILDKIT_IMAGE"' not in ln:
            out.append('S07-BUILDKIT every buildx create in stage-images.sh must pass --driver-opt "image=$BUILDKIT_IMAGE"')
    rel_t = open(os.path.join(ROOT, '.github/workflows/release.yml')).read()
    for u in re.finditer(r'(?m)^\s*-?\s*uses: docker/setup-buildx-action@.*\n((?:[ \t]+(?:with:|\w[\w-]*:.*)\n)*)', rel_t):
        if not pin or f'image={pin.group(1)}' not in u.group(1):
            out.append('S07-BUILDKIT release.yml: docker/setup-buildx-action must carry driver-opts: image=<the BUILDKIT_IMAGE pin> (its default builder floats on moby/buildkit:buildx-stable-1)')
    # Stale text (r2 finding 9).
    rel = open(os.path.join(ROOT, '.github/workflows/release.yml')).read()
    if 'docs/development.md' in rel:
        out.append('S02-STALE release.yml points to docs/development.md, which has no Releasing section')
    if 'verify and notes never branch on it' in rel:
        out.append('S02-STALE release.yml says notes never branch on PUBLISH_APPROVED; publish\'s notes do')
    mk = open(os.path.join(ROOT, 'Makefile')).read()
    m = re.search(r'(?m)^image-check-test:.*##(.*)$', mk)
    if not m or 'tag paths' in m.group(1):
        out.append('S02-STALE the Makefile help for image-check-test still says "tag paths" (docker.yml has no tag path)')
    return out


def apply_if_present(d, fn):
    try:
        return fn(d) is not False
    except (KeyError, StopIteration, IndexError, TypeError):
        return False


def _sub_if(job, old, new):
    c = str(job.get('if', ''))
    if old not in c:
        return False
    job['if'] = c.replace(old, new, 1)


def _pub_if(d, fn):
    """Mutate the publish condition starting from the CORRECT one, so a mutant is a one-edit departure from
    the rule whatever the file says today."""
    d['jobs']['publish']['if'] = fn(published_if(d))


def _add_step(job, step):
    job['steps'].append(step)


def _attest_if(d):
    for s in d['jobs']['publish']['steps']:
        if 'subject-checksums' in (s.get('with') or {}):
            s['if'] = "${{ vars.PUBLISH_APPROVED == 'true' }}"
            return
    return False


def _build_version(d, v):
    for s in d['jobs']['build-linux-x86_64']['steps']:
        if s.get('uses') == './.github/actions/release-build':
            s['with']['version'] = v
            return
    return False


def _sub_runs(job, old, new):
    hit = False
    for s in job['steps']:
        if old in s.get('run', ''):
            s['run'] = s['run'].replace(old, new)
            hit = True
    return hit


# (name, mutator over a deep copy of the REAL parsed release.yml, rule that must report). A row passes only
# when the unmutated file is clean for that rule (else the mutant cannot be told apart) and the mutant
# is reported. `mutator` returns False when the mutation could not be applied (the feature is absent).
REAL_MUTANTS = [
    ('publish: && changed to ||', lambda d: _pub_if(d, lambda c: c.replace(' && ', ' || ', 1)), 'R22-PUBLISH-IF'),
    ('publish: the ! dropped from private', lambda d: _pub_if(d, lambda c: c.replace('!github.event.repository.private', 'github.event.repository.private')), 'R22-PUBLISH-IF'),
    ('publish: always() for !cancelled() && !failure()', lambda d: _pub_if(d, lambda c: c.replace('!cancelled() && !failure()', 'always()')), 'R22-PUBLISH-IF'),
    ('publish: the tag-ref condition dropped', lambda d: _pub_if(d, lambda c: c.replace("startsWith(github.ref, 'refs/tags/v') && ", '')), 'R22-PUBLISH-IF'),
    ('publish: the repository pin dropped', lambda d: _pub_if(d, lambda c: c.replace("github.repository == 'stackumi/restactd' && ", '')), 'R22-PUBLISH-IF'),
    ('publish: the repository_id guard dropped', lambda d: _pub_if(d, lambda c: re.sub(r"github\.repository_id != '\d+' && ", '', c)), 'R22-PUBLISH-IF'),
    ('build-hosted: if inverted', lambda d: _sub_if(d['jobs']['build-hosted'], '!github.event.repository.private', 'github.event.repository.private'), 'R23-HOSTED-IF'),
    ('--push added to a non-publish job', lambda d: _add_step(d['jobs']['build-linux-x86_64'], {'run': 'docker buildx build --push -t x .'}), 'R24-NOPUSH'),
    ('the checksums attestation step given an if:', _attest_if, 'R25-ATTEST-IF'),
    ('a build version from github.ref_name', lambda d: _build_version(d, '${{ github.ref_name }}'), 'R26-VERSION-SRC'),
    ('a build version from github.event.inputs.version', lambda d: _build_version(d, '${{ github.event.inputs.version }}'), 'R26-VERSION-SRC'),
    ('publish: notes without --no-images', lambda d: _sub_runs(d['jobs']['publish'], '--no-images', ''), 'R35-NOTES'),
    ('verify: notes without --wasm-runner-sums', lambda d: _sub_runs(d['jobs']['verify'], ' --wasm-runner-sums runners/wasm-runner/SHA256SUMS', ''), 'R36-WASM-SUMS'),
    ('publish: notes without --wasm-runner-sums', lambda d: _sub_runs(d['jobs']['publish'], ' --wasm-runner-sums runners/wasm-runner/SHA256SUMS', ''), 'R36-WASM-SUMS'),
    ('verify: writing notes into assets', lambda d: _add_step(d['jobs']['verify'], {'run': 'scripts/release/notes.sh > assets/notes.md'}), 'R35-NOTES'),
    ('permissions: write-all on a job is a rule violation, not a crash', lambda d: d['jobs']['build-hosted'].__setitem__('permissions', 'write-all'), 'R09-PRIV'),
    ('permissions: write-all on publish', lambda d: d['jobs']['publish'].__setitem__('permissions', 'write-all'), 'R09-PRIV'),
    ('publish: gh release upload without --clobber', lambda d: _sub_runs(d['jobs']['publish'], ' --clobber', ''), 'R31-RERUN'),
    ('concurrency: cancel-in-progress true', lambda d: d['concurrency'].__setitem__('cancel-in-progress', True), 'R31-RERUN'),
    ('publish: no sha256sum -c over the assets', lambda d: _sub_runs(d['jobs']['publish'], 'sha256sum -c', 'true'), 'R30-HANDOFF'),
    ('verify: an inline sha256sum', lambda d: _add_step(d['jobs']['verify'], {'run': 'sha256sum assets/* > assets/checksums.txt'}), 'R29-THIN'),
    ('image: an inline image build loop', lambda d: _add_step(d['jobs']['image'], {'run': 'for flavour in slim full; do docker buildx build .; done'}), 'R29-THIN'),
    ('verify: branching on PUBLISH_APPROVED', lambda d: _add_step(d['jobs']['verify'], {'if': "${{ vars.PUBLISH_APPROVED == 'true' }}", 'run': 'true'}), 'R32-APPROVED'),
    ('a second job packing the runners tarball through the script', lambda d: _add_step(d['jobs']['image'], {'run': 'scripts/release/package.sh --product restactd-runners --version v1.0.0 --out assets --runners runners'}), 'R28-RUNNERS-TARBALL'),
    ('a build leg packing the runners tarball', lambda d: _add_step(d['jobs']['build-hosted'], {'run': 'tar -czf dist/restactd-runners-v1.tar.gz dist/runners'}), 'R28-RUNNERS-TARBALL'),
]


def _step_sub(job, pred, old, new):
    hit = False
    for x in job['steps']:
        if pred(x) and old in x.get('run', ''):
            x['run'] = x['run'].replace(old, new)
            hit = True
    return hit


def _move_step(job, pred, to_end=True):
    i = _find(job, pred)
    if i is None:
        return False
    x = job['steps'].pop(i)
    job['steps'].append(x)


def _set_with(job, pred, key, val):
    for x in job['steps']:
        if pred(x):
            x.setdefault('with', {})[key] = val
            return
    return False


def _set_env(job, pred, key, val):
    for x in job['steps']:
        if pred(x):
            x.setdefault('env', {})[key] = val
            return
    return False


_is_create = lambda x: 'gh release create' in x.get('run', '')
_is_digest = lambda x: 'index.json' in x.get('run', '')
_is_pins = lambda x: 'update-restact-pins.sh' in x.get('run', '')
_is_push = lambda x: 'push-images.sh' in x.get('run', '')
_is_xonly = lambda x: '--x86-only' in x.get('run', '')
_is_aonly = lambda x: '--amd64-only' in x.get('run', '')
_is_upload = lambda x: 'gh release upload' in x.get('run', '')
_is_ckout = lambda x: str(x.get('uses', '')).startswith('actions/checkout@')
_is_dl_img = lambda x: str(x.get('uses', '')).startswith('actions/download-artifact@') and (x.get('with') or {}).get('name') == 'image-oci'

R2_MUTANTS = [
    ('publish: the state script removed from the create step', lambda d: _step_sub(d['jobs']['publish'], _is_create, 'release-state.sh', 'true'), 'R36-STATE'),
    ('publish: an inline gh release view swallowing its errors', lambda d: _add_step(d['jobs']['publish'], {'run': 'gh release view "$TAG" >/dev/null 2>&1 || true'}), 'R36-STATE'),
    ('publish: the image push without the draft re-check', lambda d: _step_sub(d['jobs']['publish'], _is_push, '--require-draft', ''), 'R36-STATE'),
    ('publish: the OCI digest check moved after the draft create', lambda d: _move_step(d['jobs']['publish'], _is_digest), 'R37-ORDER'),
    ('publish: the image download moved after the draft create', lambda d: _move_step(d['jobs']['publish'], _is_dl_img), 'R37-ORDER'),
    ('publish: sha256sum -c moved after the draft create', lambda d: _move_step(d['jobs']['publish'], lambda x: 'sha256sum -c' in x.get('run', '')), 'R37-ORDER'),
    ('publish: upload by glob', lambda d: _step_sub(d['jobs']['publish'], _is_upload, 'asset-names.sh', 'asset-names.sh >/dev/null; echo assets/*'), 'R38-UPLOAD'),
    ('publish: upload without asset-names.sh', lambda d: _step_sub(d['jobs']['publish'], _is_upload, 'scripts/release/asset-names.sh', 'ls'), 'R38-UPLOAD'),
    ('verify: --x86-only keyed on the event name', lambda d: _set_env(d['jobs']['verify'], _is_xonly, 'PRIVATE', "${{ github.event_name == 'workflow_dispatch' }}"), 'R39-PRIVATE-FLAG'),
    ('image: --amd64-only keyed on the event name', lambda d: _set_env(d['jobs']['image'], _is_aonly, 'PRIVATE', "${{ github.event_name != 'push' }}"), 'R39-PRIVATE-FLAG'),
    ('verify: --x86-only always passed', lambda d: _step_sub(d['jobs']['verify'], _is_xonly, 'if [ "$PRIVATE" = true ]; then', 'if true; then'), 'R39-PRIVATE-FLAG'),
    ('image: --amd64-only under the inverse condition', lambda d: _step_sub(d['jobs']['image'], _is_aonly, '"$PRIVATE" = true', '"$PRIVATE" != true'), 'R39-PRIVATE-FLAG'),
    ('the pins comparison made non-fatal', lambda d: _step_sub(d['jobs']['verify'], _is_pins, '|| { echo', '|| true || { echo'), 'R41-PINS-EXEC'),
    ('the digest comparison replaced by true', lambda d: _step_sub(d['jobs']['publish'], _is_digest, '[ -n "$want" ] && [ "$got" = "$want" ]', 'true'), 'R42-DIGEST-EXEC'),
    ('image-oci uploading *-*.tar', lambda d: _set_with(d['jobs']['image'], lambda x: (x.get('with') or {}).get('name') == 'image-oci', 'path', '*-*.tar'), 'R33-OCI'),
    ('publish: checkout of the default branch', lambda d: _set_with(d['jobs']['publish'], _is_ckout, 'ref', '${{ github.event.repository.default_branch }}'), 'R40-CHECKOUT'),
    ('publish: checkout of main', lambda d: _set_with(d['jobs']['publish'], _is_ckout, 'ref', 'main'), 'R40-CHECKOUT'),
]


FAKE_GH = r"""#!/usr/bin/env bash
printf '%s\n' "$*" >> "$LOG"
case "$1 $2" in
  "release view") case "$MODE" in
    draft) echo '{"isDraft":true}' ;;
    published) echo '{"isDraft":false}' ;;
    absent) echo 'release not found' >&2; exit 1 ;;
    *) echo 'HTTP 502' >&2; exit 1 ;;
  esac ;;
esac
exit 0
"""


def exec_gh_step(d, pred, mode):
    """Run publish's real step (the one matching pred) under `bash -eo pipefail` with a fake gh in state `mode`;
    returns (exit code, the gh calls, whether push-images.sh ran), or None if there is no such step."""
    import subprocess, tempfile, shutil, hashlib
    i = _find(d['jobs']['publish'], pred)
    if i is None:
        return None
    run = steps(d['jobs']['publish'])[i]['run']
    with tempfile.TemporaryDirectory(prefix='wst-gh-') as tmp:
        os.makedirs(tmp + '/bin'); os.makedirs(tmp + '/scripts/release'); os.makedirs(tmp + '/assets')
        with open(tmp + '/bin/gh', 'w') as f:
            f.write(FAKE_GH)
        os.chmod(tmp + '/bin/gh', 0o755)
        for n in ('release-state.sh', 'asset-names.sh'):
            shutil.copy(os.path.join(ROOT, 'scripts', 'release', n), tmp + '/scripts/release/' + n)
        with open(tmp + '/scripts/release/push-images.sh', 'w') as f:
            f.write('#!/bin/sh\necho PUSHED >> "$LOG"\n')
        os.chmod(tmp + '/scripts/release/push-images.sh', 0o755)
        body = b'x'
        open(tmp + '/assets/restactd-v1.tar.gz', 'wb').write(body)
        open(tmp + '/assets/checksums.txt', 'w').write(hashlib.sha256(body).hexdigest() + '  restactd-v1.tar.gz\n')
        open(tmp + '/notes.md', 'w').write('n')
        env = {'PATH': tmp + '/bin:' + os.environ['PATH'], 'HOME': tmp, 'RUNNER_TEMP': tmp, 'LOG': tmp + '/log', 'MODE': mode,
               'TAG': 'v1.0.0', 'GH_REPO': 'o/r', 'GH_TOKEN': 'x', 'VERSION': '1.0.0', 'PRERELEASE': 'false', 'REGISTRY_TOKEN': 'x', 'ACTOR': 'a'}
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', run], cwd=tmp, env=env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        log = open(tmp + '/log').read().split('\n') if os.path.exists(tmp + '/log') else []
        log = [x for x in log if x]
        return r.returncode, [x for x in log if x != 'PUSHED'], 'PUSHED' in log


def exec_sum_step(d, case):
    """Exit code of publish's `sha256sum -c` step over a consistent (good) or broken assets directory."""
    import hashlib, shutil
    i = _find(d['jobs']['publish'], lambda x: 'sha256sum -c' in x.get('run', ''))
    if i is None:
        return None
    a, b = b'aaa', b'bbb'
    sums = {'restactd-a.tar.gz': hashlib.sha256(a).hexdigest(), 'restactd-b.tar.gz': hashlib.sha256(b).hexdigest()}
    files = {'assets/restactd-a.tar.gz': a, 'assets/restactd-b.tar.gz': b}
    lines = ''.join(f'{h}  {n}\n' for n, h in sums.items())
    if case == 'bare':
        lines = f'{sums["restactd-a.tar.gz"]}  restactd-a.tar.gz\nrestactd-b.tar.gz\n'
    if case == 'stray':
        files['assets/stray.txt'] = b'x'
    if case == 'tampered':
        files['assets/restactd-b.tar.gz'] = b'bbbX'
    files['assets/checksums.txt'] = lines
    with open(os.path.join(ROOT, 'scripts/release/asset-names.sh')) as f:
        files['scripts/release/asset-names.sh'] = f.read()
    return _exec_run(steps(d['jobs']['publish'])[i]['run'], files, {})


def check_release_r3(t, d):
    """The r3 code-review rules (2026-10-29): the state gate by EXECUTION, plus what execution cannot see.
    REAL release.yml only; mutated deep copies prove each one bites."""
    out = []
    pub = d['jobs']['publish']
    ps = steps(pub)
    up = 'release upload --clobber v1.0.0 restactd-v1.tar.gz checksums.txt'
    # R43: the create step and the push step's prefix, run for real against a fake gh in each release state.
    res = {m: exec_gh_step(d, _is_create, m) for m in ('absent', 'draft', 'published', 'err')}
    if res['published'] is None:
        out.append('R43-STATE-EXEC publish: no create step to execute')
    else:
        rc, calls, _ = res['published']
        if rc == 0 or calls != ['release view v1.0.0 --json isDraft']:
            out.append(f'R43-STATE-EXEC publish: a published release must stop the create step at once with only `release view` called (exit {rc}, calls {calls})')
        rc, calls, _ = res['err']
        if rc == 0 or any(c.startswith(('release create', 'release edit', 'release upload')) for c in calls):
            out.append(f'R43-STATE-EXEC publish: a gh API error must stop the create step before any write (exit {rc}, calls {calls})')
        rc, calls, _ = res['draft']
        if rc != 0 or any(c.startswith('release create') for c in calls) or not any(c.startswith('release edit v1.0.0 --notes-file') for c in calls) or calls[-1:] != [up]:
            out.append(f'R43-STATE-EXEC publish: a draft must be edited and its listed assets uploaded, never created over (exit {rc}, calls {calls})')
        rc, calls, _ = res['absent']
        if rc != 0 or not any(c.startswith('release create v1.0.0 --draft') for c in calls) or any(c.startswith('release edit') for c in calls) or calls[-1:] != [up]:
            out.append(f'R43-STATE-EXEC publish: an absent release must be created as a draft and its listed assets uploaded (exit {rc}, calls {calls})')
    for m in ('published', 'err', 'absent', 'draft'):
        r = exec_gh_step(d, _is_push, m)
        if r is None:
            out.append('R43-STATE-EXEC publish: no push step to execute')
            break
        rc, calls, pushed = r
        if m == 'draft':
            if rc != 0 or not pushed:
                out.append(f'R43-STATE-EXEC publish: the push step must push for a draft (exit {rc}, pushed {pushed})')
        elif rc == 0 or pushed:
            out.append(f'R43-STATE-EXEC publish: the push step must refuse and not push when the release is {m} (exit {rc}, pushed {pushed})')
    # R44: nothing in publish may swallow a failure.
    for where, node in [('job', pub)] + [(x.get('name') or x.get('uses') or x.get('run', '')[:40], x) for x in ps]:
        if 'continue-on-error' in node:
            out.append(f'R44-COE publish: continue-on-error on {where}')
    # R45: the image download, the digest check and the push are all or nothing together.
    ifs = {k: (ps[i].get('if') if i is not None else 'MISSING') for k, i in
           (('download', _find(pub, _is_dl_img)), ('digest', _find(pub, _is_digest)), ('push', _find(pub, _is_push)))}
    if len(set(map(str, ifs.values()))) != 1 or ifs['push'] in (None, 'MISSING'):
        out.append(f'R45-IF-EQ publish: the image download, digest and push steps must carry one identical if: {ifs}')
    # R46: making the release public is the last write step.
    pubs = [i for i, x in enumerate(ps) if _is_public(x)]
    if len(pubs) != 1 or pubs[0] != len(ps) - 1:
        out.append('R46-LAST-WRITE publish: `gh release edit --draft=false` must be the one and last step')
    # --verify-tag: the draft is created only for a tag that exists.
    if res['absent'] is not None and not any(c.startswith('release create') and '--verify-tag' in c for c in res['absent'][1]):
        out.append('R43-STATE-EXEC publish: gh release create must pass --verify-tag')
    # R48: the pins step runs whenever the repository is not private, nothing narrower.
    i_pins = _find(d['jobs']['verify'], _is_pins)
    if i_pins is None or steps(d['jobs']['verify'])[i_pins].get('if') != '${{ !github.event.repository.private }}':
        out.append('R48-PINS-IF verify: the pins step must carry exactly `if: ${{ !github.event.repository.private }}`')
    # R49: the assets step, executed: it passes a consistent directory and fails on a bare line, a stray file, a tampered file.
    for case, ok in (('good', True), ('bare', False), ('stray', False), ('tampered', False)):
        rc = exec_sum_step(d, case)
        if rc is None:
            out.append('R49-SUM-EXEC publish: no assets check step to execute')
            break
        if (rc == 0) != ok:
            out.append(f'R49-SUM-EXEC publish: the assets check step must {"pass" if ok else "fail on"} a {case} assets directory (exit {rc})')
    # R47: sha256sum -c must be strict (a line without a hash is otherwise skipped).
    for x in ps:
        if 'sha256sum -c' in x.get('run', '') and '--strict' not in x['run']:
            out.append('R47-STRICT publish: sha256sum -c must run with --strict')
    return out


_is_sumc = lambda x: 'sha256sum -c' in x.get('run', '')
_is_public = lambda x: '--draft=false' in x.get('run', '')


def _move_before_push(d):
    ss = d['jobs']['publish']['steps']
    i = next(i for i, x in enumerate(ss) if _is_public(x))
    x = ss.pop(i)
    ss.insert(next(j for j, y in enumerate(ss) if _is_push(y)), x)


def _set_key(job, pred, key, val):
    for x in job['steps']:
        if pred(x):
            x[key] = val
            return
    return False


def _digest_if(d):
    return _set_key(d['jobs']['publish'], _is_digest, 'if', "${{ env.PUBLISH_APPROVED == 'nope' }}")


R3_MUTANTS = [
    ('create: state swallowed (|| state=draft)', lambda d: _step_sub(d['jobs']['publish'], _is_create, 'state="$(scripts/release/release-state.sh "$TAG")"', 'state="$(scripts/release/release-state.sh "$TAG")" || state=draft'), 'R43-STATE-EXEC'),
    ('create: the state result ignored', lambda d: _step_sub(d['jobs']['publish'], _is_create, 'if [ "$state" = draft ]; then', 'if true; then'), 'R43-STATE-EXEC'),
    ('push: --require-draft || true', lambda d: _step_sub(d['jobs']['publish'], _is_push, '"$TAG" > /dev/null', '"$TAG" > /dev/null || true'), 'R43-STATE-EXEC'),
    ('push: --require-draft removed', lambda d: _step_sub(d['jobs']['publish'], _is_push, 'scripts/release/release-state.sh --require-draft "$TAG" > /dev/null\n', ''), 'R43-STATE-EXEC'),
    ('upload: $(ls) instead of the listed names', lambda d: _step_sub(d['jobs']['publish'], _is_upload, '"${files[@]}"', '$(ls)'), 'R43-STATE-EXEC'),
    ('continue-on-error on create', lambda d: _set_key(d['jobs']['publish'], _is_create, 'continue-on-error', True), 'R44-COE'),
    ('continue-on-error on the digest step', lambda d: _set_key(d['jobs']['publish'], _is_digest, 'continue-on-error', True), 'R44-COE'),
    ('continue-on-error on the push step', lambda d: _set_key(d['jobs']['publish'], _is_push, 'continue-on-error', True), 'R44-COE'),
    ('continue-on-error on the publish job', lambda d: d['jobs']['publish'].__setitem__('continue-on-error', True), 'R44-COE'),
    ('the digest step narrowed to another if:', _digest_if, 'R45-IF-EQ'),
    ('the image download narrowed to another if:', lambda d: _set_key(d['jobs']['publish'], _is_dl_img, 'if', "${{ false }}"), 'R45-IF-EQ'),
    ('--draft=false moved before the push', _move_before_push, 'R46-LAST-WRITE'),
    ('--draft=false followed by another write step', lambda d: _add_step(d['jobs']['publish'], {'run': 'gh release edit "$TAG" --notes-file notes.md'}), 'R46-LAST-WRITE'),
    ('sha256sum -c without --strict', lambda d: _step_sub(d['jobs']['publish'], _is_sumc, ' --strict', ''), 'R47-STRICT'),
    ('the sum step: asset-names.sh || true', lambda d: _step_sub(d['jobs']['publish'], _is_sumc, 'scripts/release/asset-names.sh assets > /dev/null', 'scripts/release/asset-names.sh assets > /dev/null || true'), 'R49-SUM-EXEC'),
    ('the sum step: --ignore-missing', lambda d: _step_sub(d['jobs']['publish'], _is_sumc, 'sha256sum -c --strict', 'sha256sum -c --ignore-missing'), 'R47-STRICT'),
    ('the pins step narrowed to never run', lambda d: _set_key(d['jobs']['verify'], _is_pins, 'if', '${{ false }}'), 'R48-PINS-IF'),
    ('create without --verify-tag', lambda d: _step_sub(d['jobs']['publish'], _is_create, ' --verify-tag', ''), 'R43-STATE-EXEC'),
    ('pins: only the x86_64 target compared', lambda d: _step_sub(d['jobs']['verify'], _is_pins, 'for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do', 'for target in x86_64-unknown-linux-gnu; do'), 'R41-PINS-EXEC'),
]


def _docs_step(d, pred):
    return next(x for x in d['jobs']['docs']['steps'] if pred(x))


_is_docs_chk = lambda x: 'docs-site-check' in x.get('run', '')
_is_docs_tar = lambda x: 'docs-tarball.sh' in x.get('run', '')


def _docs_cache(d):
    s = _docs_step(d, lambda x: str(x.get('uses', '')).startswith('actions/setup-node@'))
    s.setdefault('with', {})['cache'] = 'pnpm'


def _docs_tar_first(d):
    ss = d['jobs']['docs']['steps']
    i = next(i for i, x in enumerate(ss) if _is_docs_tar(x))
    ss.insert(next(j for j, x in enumerate(ss) if _is_docs_chk(x)), ss.pop(i))


def _docs_env_del(d, key):
    j = d['jobs']['docs']
    s = _docs_step(d, _is_docs_chk)
    del s['env'][key]
    if key in (j.get('env') or {}):
        del j['env'][key]


def _docs_upload_name(d):
    s = _docs_step(d, lambda x: str(x.get('uses', '')).startswith('actions/upload-artifact@') and (x.get('with') or {}).get('name') == 'build-docs')
    s['with']['name'] = 'docs'


def _verify_drop_docs(d):
    n = d['jobs']['verify']['needs']
    if 'docs' not in n:
        return False
    n.remove('docs')


def _docs_setup_node(d):
    return _docs_step(d, lambda x: str(x.get('uses', '')).startswith('actions/setup-node@'))


def _verify_drop_sha(d):
    for s in d['jobs']['verify']['steps']:
        r = s.get('run', '')
        if '.tar.gz.sha256' in r:
            s['run'] = '\n'.join(l for l in r.split('\n') if '.tar.gz.sha256' not in l)
            return
    return False


DOCS_MUTANTS = [
    ('docs setup-node with package-manager-cache true', lambda d: _docs_setup_node(d)['with'].__setitem__('package-manager-cache', True), 'R50-DOCS-NOCACHE'),
    ('docs setup-node without package-manager-cache', lambda d: (_docs_setup_node(d)['with'].pop('package-manager-cache'), None)[1], 'R50-DOCS-NOCACHE'),
    ('docs setup-node with cache: pnpm beside the false input', _docs_cache, 'R50-DOCS-NOCACHE'),
    ('verify without the docs .sha256 check', _verify_drop_sha, 'R50-DOCS-VERIFY-SHA'),
    ('docs without the private skip', lambda d: d['jobs']['docs'].pop('if'), 'R50-DOCS-IF'),
    ('docs routed to arc-restact', lambda d: d['jobs']['docs'].__setitem__('runs-on', ROUTED % 'arc-restact'), 'R50-DOCS-HOSTED'),
    ('docs without needs preflight', lambda d: d['jobs']['docs'].__setitem__('needs', []), 'R50-DOCS-NEEDS'),
    ('docs with cache: pnpm', _docs_cache, 'R50-DOCS-NOCACHE'),
    ('docs-tarball before the gate', _docs_tar_first, 'R50-DOCS-ORDER'),
    ('docs gate without DOCS_SITE', lambda d: _docs_env_del(d, 'DOCS_SITE'), 'R50-DOCS-ENV'),
    ('docs gate without DOCS_BASE', lambda d: _docs_env_del(d, 'DOCS_BASE'), 'R50-DOCS-ENV'),
    ('docs gate with the wrong base', lambda d: _docs_step(d, _is_docs_chk).setdefault('env', {}).__setitem__('DOCS_BASE', '/'), 'R50-DOCS-ENV'),
    ('docs gate replaced by a bare build', lambda d: _docs_step(d, _is_docs_chk).__setitem__('run', 'cd docs-site && pnpm build'), 'R50-DOCS-GATE'),
    ('docs artifact renamed so verify would miss it', _docs_upload_name, 'R50-DOCS-UPLOAD'),
    ('verify not waiting for docs', _verify_drop_docs, 'R50-DOCS-VERIFY'),
    ('docs-tarball given another dist', lambda d: _step_sub(d['jobs']['docs'], _is_docs_tar, '--dist docs-site/dist', '--dist site'), 'R50-DOCS-PACK'),
]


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
    ('release', 'an artifact kept for the default 90 days', "          name: runners\n          path: dist/runners\n          retention-days: ${{ github.event.repository.private && 1 || 7 }}\n", "          name: runners\n          path: dist/runners\n", 'R16-RETENTION'),
    ('release', 'an artifact kept for one day', "          name: runners\n          path: dist/runners\n          retention-days: ${{ github.event.repository.private && 1 || 7 }}\n", "          name: runners\n          path: dist/runners\n          retention-days: 1\n", 'R16-RETENTION'),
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
    ('action', 'an input interpolated into a shell', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh ${{ inputs.target }} \"$VERSION\"", 'A02-INJECTION'),
    ('action', 'the version not passed to the build script', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh \"$TARGET\"", 'A01-COMPOSITE'),
    ('action', 'the cargo work dir left under $HOME', "RESTACT_RELEASE_WORK: ${{ runner.temp }}/release-work", "RESTACT_RELEASE_WORK: ~/.cache/release-work", 'A07-WORKDIR'),
    ('action', 'a script that does not exist', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\" && scripts/release/no-such-script.sh", 'A05-SCRIPTS'),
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
    with tempfile.TemporaryDirectory(prefix='wfmut-') as tmp:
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
    # r1 review rules: the REAL release.yml, then mutants of a deep copy of it (never a fixture).
    rt, rd = load(os.path.join(ROOT, REAL['release']))
    base = check_release_r1(rt, rd)
    row(not base, 'the real release.yml satisfies every r1 rule', '\n'.join(base))
    for name, mut, rule in REAL_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'real release.yml mutant [{name}] applies', 'the mutation target is absent from the real file (the feature this rule pins is not there yet)')
            continue
        mv = check_release(yaml.safe_dump(md), md) + check_release_r1(yaml.safe_dump(md), md)
        hit = [x for x in mv if x.split()[0] == rule]
        clean = not [x for x in base if x.split()[0] == rule]
        row(bool(hit) and clean, f'real release.yml: [{name}] is rejected as {rule}',
            ('the unmutated real file already violates ' + rule + ', so the mutant is not distinguishable. ' if not clean else '')
            + 'reported: ' + (' | '.join(mv) or 'nothing'))
    r2 = check_release_r2(rt, rd) + [x for x in check_release_r1(rt, rd) + check_release(rt, rd) if x.startswith('R33')]
    row(not r2, 'the real release.yml satisfies every r2 rule', '\n'.join(r2))
    for name, mut, rule in R2_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'r2 mutant [{name}] applies', 'the mutation target is absent from the real file')
            continue
        mt = yaml.safe_dump(md)
        mv = check_release_r2(mt, md) + check_release_r1(mt, md) + check_release(mt, md)
        hit = [x for x in mv if x.split()[0] == rule]
        clean = not [x for x in r2 if x.split()[0] == rule]
        row(bool(hit) and clean, f'r2: [{name}] is rejected as {rule}',
            ('the unmutated real file already violates ' + rule + '. ' if not clean else '') + 'reported: ' + (' | '.join(mv) or 'nothing'))
    r3 = check_release_r3(rt, rd)
    row(not r3, 'the real release.yml satisfies every r3 rule', '\n'.join(r3))
    for name, mut, rule in R3_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'r3 mutant [{name}] applies', 'the mutation target is absent from the real file')
            continue
        mt = yaml.safe_dump(md)
        mv = check_release_r3(mt, md) + check_release_r2(mt, md) + check_release_r1(mt, md) + check_release(mt, md)
        hit = [x for x in mv if x.split()[0] == rule]
        clean = not [x for x in r3 + r2 if x.split()[0] == rule]
        row(bool(hit) and clean, f'r3: [{name}] is rejected as {rule}',
            ('the unmutated real file already violates ' + rule + '. ' if not clean else '') + 'reported: ' + (' | '.join(mv) or 'nothing'))
    r50 = check_release_docs(rt, rd)
    row(not r50, 'the real release.yml satisfies every docs-asset rule (R50, restact#901)', '\n'.join(r50))
    for name, mut, rule in DOCS_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'docs mutant [{name}] applies', 'the mutation target is absent from the real file (the docs job is not there yet)')
            continue
        mt = yaml.safe_dump(md)
        mv = check_release_docs(mt, md) + check_release(mt, md)
        hit = [x for x in mv if x.split()[0] == rule]
        clean = not [x for x in r50 if x.split()[0] == rule]
        row(bool(hit) and clean, f'docs: [{name}] is rejected as {rule}',
            ('the unmutated real file already violates ' + rule + '. ' if not clean else '') + 'reported: ' + (' | '.join(mv) or 'nothing'))
    md = copy.deepcopy(rd)
    md['jobs']['image']['steps'].append({'run': 'scripts/release/notes.sh --tag v1.0.0 --runner-sums x --no-images > /dev/null'})
    nv = [x for x in check_release_r1(yaml.safe_dump(md), md) if x.split()[0] == 'R28-RUNNERS-TARBALL']
    row(not nv, 'R28: a job that only NAMES the runners tarball (runs notes.sh) is not a packer', '\n'.join(nv))
    v = check_scripts_and_make()
    row(not v, 'every script a workflow or action runs exists and is executable; one runners layout; each static test runs once; release-local verifies; BuildKit is pinned', '\n'.join(v))
    # The script-existence rule bites (a vacuous check passed for a missing build-target.sh).
    row(unresolved_scripts('run: scripts/release/no-such-script-r3.sh x') == ['scripts/release/no-such-script-r3.sh'], 'unresolved_scripts reports a script that does not exist')
    row(unresolved_scripts('run: scripts/release/checksums.sh x') == [], 'unresolved_scripts accepts an existing executable script')
    row(unresolved_scripts('run: scripts/release/fixtures/release.good.yml x') == [], 'unresolved_scripts looks at .sh and .py only')
    bt_path = os.path.join(ROOT, 'scripts/release/build-target.sh')
    btx = open(bt_path).read() if os.path.isfile(bt_path) else ''
    for name, f, rule in (
            ('smoke removed', lambda x: re.sub(r'smoke\.sh', 'true', x), 'A04-SMOKE'),
            ('smoke before package', lambda x: x.replace('package.sh', 'XX').replace('smoke.sh', 'package.sh').replace('XX', 'smoke.sh'), 'A04-SMOKE'),
            ('conformance not packaged', lambda x: x.replace('--product restact-conformance', '--product nothing'), 'A04-SMOKE'),
            ('no docker build', lambda x: x.replace('build-linux.sh', 'nothing.sh'), 'A06-BUILD')):
        mv = check_build_target(f(btx)) if btx else []
        row(any(m.split()[0] == rule for m in mv), f'build-target.sh: [{name}] is rejected as {rule}', 'reported: ' + (' | '.join(mv) or 'nothing'))
    print(f'\n{ok} passed, {bad} failed')
    sys.exit(1 if bad else 0)


main()
