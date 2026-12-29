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
import copy, hashlib, json, re, sys, os, tempfile
import yaml

NIGHTLY_CRON = '23 6 * * 1'
# The publish job's parsed YAML, frozen: the nightly work must not change it by a byte. A deliberate
# change to publish updates this digest in the same change.
PUBLISH_FROZEN_SHA256 = '45954b39c22e52572e1954a14e869d4f6a18d7a519dc40e6441be37619b5209a'
# Every job runs on this pinned hosted label; ROUTED is a visibility-routed runs-on expression, which the mutants put back.
HOSTED_LABEL = 'ubuntu-26.04'
REFUSAL_STEP = {'name': 'refuse a non-hosted runner unless the repository is private', 'if': "${{ runner.environment != 'github-hosted' }}", 'run': 'exit 1'}
ROUTED = "${{ github.event.repository.private == true && '%s' || 'ubuntu-latest' }}"
PIN = re.compile(r'^[^@\s]+@[0-9a-f]{40}$')
RETENTION = "${{ github.event.repository.private == true && 1 || 7 }}"
NOT_NIGHTLY_SHAPE = "github.event.repository.private != true && needs.preflight.outputs.channel != 'nightly'"   # build-hosted, docs, the docs .sha256 and pins steps
NIGHTLY_OK = "(github.event.repository.private == true || vars.NIGHTLY_PRERELEASE == 'true')"
# `private == false` is true for a missing field too (null and false both coerce to 0), so publish compares the
# JSON text, which is 'null' when the field is absent.
CONFIRMED_PUBLIC = "toJSON(github.event.repository.private) == 'false'"
IS_PRIVATE = "${{ github.event.repository.private == true }}"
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


def runner_guard_steps(job):
    """Steps that refuse a non-hosted runner: with every job on a hosted label there is nothing for them to refuse."""
    return [x for x in steps(job) if 'runner.environment' in str(x.get('if', '')) or 'non-hosted runner' in str(x.get('name', ''))]


def check_runner(out, prefix, name, job, label=HOSTED_LABEL):
    if job.get('runs-on') != label:
        out.append(f'{prefix}05-RUNNER {name}: runs-on must be the literal {label}, got {job.get("runs-on")!r}')
    if runner_guard_steps(job):
        out.append(f'{prefix}06-NOGUARD {name}: no runner-refusal step (every job runs hosted)')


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
    if set(on) != {'push', 'schedule', 'workflow_dispatch'} or on.get('push') != {'tags': ['v*']}:
        out.append('R01-TRIGGERS on: must be push tags [v*], schedule and workflow_dispatch only')
    if on.get('schedule') != [{'cron': NIGHTLY_CRON}] or len(re.findall(r'(?m)^\s*-?\s*cron:', t)) != 1 \
            or not re.search(r"(?m)^\s*-\s*cron: '" + re.escape(NIGHTLY_CRON) + r"'\s*$", t):
        out.append(f"R01-TRIGGERS on.schedule: exactly one entry, cron '{NIGHTLY_CRON}' on one line (weekly, Monday 06:23 UTC)")
    ins = ((on.get('workflow_dispatch') or {}).get('inputs')) or {}
    ch, vr = ins.get('channel') or {}, ins.get('version') or {}
    if set(ins) != {'channel', 'version'}:
        out.append(f'R01-TRIGGERS workflow_dispatch inputs must be exactly channel and version, got {sorted(ins)}')
    if ch.get('type') != 'choice' or ch.get('options') != ['dry-run', 'nightly'] or ch.get('default') != 'dry-run':
        out.append('R01-TRIGGERS inputs.channel must be type: choice, options exactly [dry-run, nightly], default: dry-run')
    if vr.get('required') is not False:
        out.append('R01-TRIGGERS inputs.version must be required: false (a nightly ignores it)')
    jobs = d['jobs']
    want = {'preflight', 'verify', 'runners', 'build-linux-x86_64', 'build-hosted', 'image', 'publish', 'publish-nightly'}
    if set(jobs) - {'docs', 'sbom'} != want:   # `docs` and `sbom` are required of the real file by R50 and R51, not of the fixtures
        out.append(f'R03-JOBS jobs must be exactly {sorted(want)} (plus docs and sbom), got {sorted(jobs)}')
        if not (want - {'publish-nightly'}) <= set(jobs):
            return out
    for n in jobs:
        if n != 'preflight' and 'preflight' not in needs_closure(jobs, n):
            out.append(f'R04-PREFLIGHT {n}: does not depend on preflight')
    for n in ('preflight', 'verify', 'runners', 'build-linux-x86_64', 'image', 'publish-nightly'):
        if n in jobs:
            check_runner(out, 'R', n, jobs[n])
    bh = jobs['build-hosted']
    inc = (bh.get('strategy', {}).get('matrix', {}) or {}).get('include', [])
    if {i.get('os') for i in inc} != {'ubuntu-24.04-arm', 'macos-15'} or bh.get('runs-on') != '${{ matrix.os }}':
        out.append('R07-HOSTED build-hosted: matrix must be exactly ubuntu-24.04-arm and macos-15, runs-on ${{ matrix.os }}')
    if 'github.event.repository.private' not in str(bh.get('if', '')):
        out.append('R07-HOSTED build-hosted: must be skipped on a private repository, decided on github.event.repository.private')
    pub = jobs['publish']
    if pub.get('runs-on') != HOSTED_LABEL:
        out.append(f'R08-PUBLISH publish: runs-on must be the literal {HOSTED_LABEL}')
    if pub.get('environment') != 'release':
        out.append('R08-PUBLISH publish: environment must be release')
    c = str(pub.get('if', ''))
    if "github.event_name == 'push'" not in c or CONFIRMED_PUBLIC not in c:
        out.append(f'R08-PUBLISH publish: if must require a push event and a repository confirmed public ({CONFIRMED_PUBLIC})')
    priv = {'id-token', 'attestations', 'packages'}
    for n, job in jobs.items():
        p = job.get('permissions') or {}
        if isinstance(p, str):   # `permissions: write-all` (a string) is a violation, not a crash
            if n != 'publish' or p != 'read-all':
                out.append(f'R09-PRIV {n}: permissions: {p} is a blanket grant')
            continue
        if n == 'publish-nightly':
            if p != {'contents': 'write'}:
                out.append(f'R09-PRIV publish-nightly: permissions must be exactly contents: write, got {p}')
        elif n != 'publish' and (set(p) & priv or 'write' in p.values()):
            out.append(f'R09-PRIV {n}: holds a privileged permission, only publish (and publish-nightly, contents: write alone) may')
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
        check_runner(out, 'D', n, job)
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
        out.append('A07-WORKDIR release-build must set RESTACT_RELEASE_WORK under ${{ runner.temp }} (job-scoped scratch, kept out of the checkout and $HOME)')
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


def check_release_local_notices(text):
    """release-local.sh checks the notices before anything builds and again after packing, on code lines only
    (the header comment names these commands too)."""
    out = []
    code = [re.sub(r'\s#.*$', '', l) for l in text.split('\n') if not l.lstrip().startswith('#')]
    for need in ('make check-notices', 'make notices-verify', 'make notices-graph-check', '--notices release/notices'):
        if not any(need in l for l in code):
            out.append(f'S06-LOCAL release-local.sh must run {need} (a code line, not a comment)')
    first = lambda pred: next((i for i, l in enumerate(code) if pred(l)), None)
    ck = first(lambda l: 'make check-notices' in l)
    bd = first(lambda l: 'build-runners.sh' in l or 'build-fixtures.sh' in l or ('build-target.sh' in l and '--check' not in l))
    if ck is not None and bd is not None and ck > bd:
        out.append('S06-LOCAL release-local.sh must run make check-notices before the first build step')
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
    if not re.search(r'smoke\.sh[^\n]*--client\b[^\n]*restact-v', text):
        out.append('A04-SMOKE build-target.sh must pass the restact tarball to smoke.sh with --client, so the published client commands are smoked')
    if 'build-linux.sh' not in text or 'build-binaries.sh' not in text:
        out.append('A06-BUILD build-target.sh must build through build-linux.sh (Linux) and build-binaries.sh (macOS)')
    return out


def norm(c):
    """An `if:` condition with a surrounding ${{ }} removed and whitespace collapsed."""
    c = str(c).strip()
    m = re.fullmatch(r'\$\{\{(.*)\}\}', c, re.S)
    return ' '.join((m.group(1) if m else c).split())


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
    return ("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && github.repository == 'restact/restactd' "
            f"&& {CONFIRMED_PUBLIC} && !cancelled() && !failure()")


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
    want_pub = published_if(d)
    if norm(pub.get('if', '')) != want_pub:
        out.append(f'R22-PUBLISH-IF publish: if must be exactly [{want_pub}], got [{norm(pub.get("if", ""))}]')
    if norm(jobs['build-hosted'].get('if', '')) != NOT_NIGHTLY_SHAPE:
        out.append(f'R23-HOSTED-IF build-hosted: if must be exactly [{NOT_NIGHTLY_SHAPE}] (an unknown visibility counts as public; a nightly is x86_64 only), got [{norm(jobs["build-hosted"].get("if", ""))}]')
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
    # The calibration tables describe one pair: verify fails a release whose built pair differs, and only a nightly may warn.
    cp = [x for x in steps(jobs['verify']) if 'check-calibrated-pair.sh' in x.get('run', '')]
    if len(cp) != 1:
        out.append('R54-CAL-PAIR verify: must have exactly one step running scripts/release/check-calibrated-pair.sh')
    else:
        x, r = cp[0], cp[0]['run']
        for arg in ('--sums runners/wasm-runner/SHA256SUMS', '--results examples/wasm-runner/calibration/results.json'):
            if arg not in r:
                out.append(f'R54-CAL-PAIR verify: check-calibrated-pair.sh must be given {arg}')
        nightly_only = 'if [ "$CHANNEL" = nightly ]; then flag=(--warn); fi'
        if nightly_only not in r or '--warn' in r.replace(nightly_only, '') or '"${flag[@]}"' not in r:
            out.append('R54-CAL-PAIR verify: --warn may only be set under `if [ "$CHANNEL" = nightly ]` and passed as "${flag[@]}"')
        if (x.get('env') or {}).get('CHANNEL') != '${{ needs.preflight.outputs.channel }}':
            out.append('R54-CAL-PAIR verify: the check step needs CHANNEL: ${{ needs.preflight.outputs.channel }} in env')
        if 'continue-on-error' in x or 'if' in x:
            out.append('R54-CAL-PAIR verify: the check step must run on every channel and must not continue-on-error')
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
    if j.get('runs-on') != HOSTED_LABEL:
        out.append(f'R50-DOCS-HOSTED docs: runs-on must be the literal {HOSTED_LABEL} (Docker, the Playwright image and public registries), got {j.get("runs-on")!r}')
    if norm(j.get('if', '')) != NOT_NIGHTLY_SHAPE:
        out.append(f'R50-DOCS-IF docs: if must be exactly [{NOT_NIGHTLY_SHAPE}] like build-hosted, got [{norm(j.get("if", ""))}]')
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
    if not str((j.get('env') or {}).get('DOCS_SITE_IN_IMAGE', '')).strip():
        out.append('R50-DOCS-SETUP docs: the job env must set DOCS_SITE_IN_IMAGE so the build runs in the pinned Playwright image, as docs-site.yml does')
    if re.search(r'install-deps|apt(-get)?\s', '\n'.join(runs(j))):
        out.append('R50-DOCS-SETUP docs: no step may fetch from the distro mirrors (apt, playwright install-deps)')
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
        # Source links in the published docs point at the release tag, not at a moving main.
        if e.get('DOCS_REF') != 'v${{ needs.preflight.outputs.version }}':
            out.append(f'R50-DOCS-ENV docs: make docs-site-check must run with DOCS_REF=v${{{{ needs.preflight.outputs.version }}}}, got {e.get("DOCS_REF")!r}')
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
    shastep = [x for x in steps(jobs['verify']) if re.search(r'sha256sum\s+-c\s+--strict\s+"?restactd-docs-v', x.get('run', ''))]
    if shastep and shastep[0].get('if') != '${{ %s }}' % NOT_NIGHTLY_SHAPE:
        out.append('R50-DOCS-VERIFY-IF verify: the docs .sha256 step must carry exactly `if: ${{ %s }}` like the pins step, got ' % NOT_NIGHTLY_SHAPE + repr(shastep[0].get('if')))
    v = jobs['verify'].get('needs')
    v = [v] if isinstance(v, str) else list(v or [])
    if 'docs' not in v:
        out.append(f'R50-DOCS-VERIFY verify: needs must include docs, got {v}')
    vi = norm(jobs['verify'].get('if', ''))
    if '!cancelled()' not in vi or '!failure()' not in vi:
        out.append('R50-DOCS-VERIFY verify: if must keep !cancelled() && !failure() so a skipped docs job (private repository) does not skip verify')
    return out



V_EXPR = '${{ needs.preflight.outputs.version }}'
# SBOM -> the files it describes, as publish attests them.
SBOM_SUBJECTS = {
    **{p: f'assets/{p}-v{V_EXPR}-*.tar.gz' for p in ('restactd', 'restactd-full', 'restact', 'restact-conformance')},
    'js-runner': 'runners/js_runner.wasm', 'py-runner': 'runners/py_runner.wasm',
    'wasm-runner': 'runners/wasm-runner/wasm_compiler.wasm runners/wasm-runner/wasm_runner.wasm',
}
SBOM_IMAGES = ('slim', 'full')
IMAGE_SBOM_ARGS = '--image "a-$flavour.tar" --crates "dist/tarballs/$product-v$VERSION.cdx.json" --out "image-sbom/image-$flavour.cdx.json"'


def check_release_sbom(t, d):
    """R51 (restactd#792): the sbom job writes the SBOMs, verify waits for them and publish attests each one. Run on the
    REAL release.yml only; every rule is proven to bite by SBOM_MUTANTS."""
    out = []
    jobs = d['jobs']
    if 'sbom' not in jobs:
        return ['R51-SBOM-JOB the release must have an `sbom` job']
    j = jobs['sbom']
    ss = steps(j)
    if j.get('needs') not in ('preflight', ['preflight']):
        out.append(f'R51-SBOM-JOB sbom: must need preflight alone, got {j.get("needs")}')
    if j.get('runs-on') != HOSTED_LABEL:
        out.append(f'R51-SBOM-JOB sbom: runs-on must be the literal {HOSTED_LABEL}')
    if norm(j.get('if', '')) != NOT_NIGHTLY_SHAPE:
        out.append(f'R51-SBOM-IF sbom: if must be exactly [{NOT_NIGHTLY_SHAPE}] like docs, because checksums.sh --x86-only expects no SBOM')
    tool = [s for s in ss if str(s.get('uses', '')).startswith('taiki-e/install-action@')]
    if len(tool) != 1 or not re.fullmatch(r'cargo-cyclonedx@\d+\.\d+\.\d+', str((tool[0].get('with') or {}).get('tool', ''))):
        out.append('R51-SBOM-TOOL sbom: install-action must install cargo-cyclonedx at an exact version')
    i_gen = _find(j, lambda x: 'scripts/release/sbom.sh --version "v$VERSION" --out ' in x.get('run', ''))
    i_up = _find(j, lambda x: (x.get('with') or {}).get('name') == 'build-sbom')
    if i_gen is None or (ss[i_gen].get('env') or {}).get('VERSION') != V_EXPR:
        out.append('R51-SBOM-GEN sbom: must run scripts/release/sbom.sh --version "v$VERSION" --out DIR with the preflight version')
    elif i_up is None or i_up < i_gen:
        out.append('R51-SBOM-UPLOAD sbom: must upload build-sbom after the script (verify downloads pattern build-*)')
    v = jobs['verify'].get('needs')
    if 'sbom' not in ([v] if isinstance(v, str) else list(v or [])):
        out.append(f'R51-SBOM-VERIFY verify: needs must include sbom, got {v}')
    img = jobs['image']
    if 'sbom' not in (img.get('needs') or []):
        out.append(f'R51-SBOM-IMAGE-JOB image: needs must include sbom, got {img.get("needs")}')
    i_img = _find(img, lambda x: IMAGE_SBOM_ARGS in x.get('run', '') and 'slim:restactd full:restactd-full' in x['run'])
    i_iup = _find(img, lambda x: (x.get('with') or {}).get('name') == 'image-sbom')
    i_build = _find(img, lambda x: 'stage-images.sh' in x.get('run', ''))
    if None in (i_img, i_iup, i_build) or not i_build < i_img < i_iup:
        out.append('R51-SBOM-IMAGE-JOB image: must write both image SBOMs from the built archives with sbom.sh --image, then upload image-sbom')
    files, images = {}, {}
    for s in steps(jobs['publish']):
        w = s.get('with') or {}
        m = re.fullmatch(r'assets/(.+)-v' + re.escape(V_EXPR) + r'\.cdx\.json|image-sbom/image-(.+)\.cdx\.json', str(w.get('sbom-path', '')))
        if not m:
            continue
        name = m.group(1) or m.group(2)
        if not str(s.get('uses', '')).startswith('actions/attest@'):
            out.append(f'R51-SBOM-ATTEST publish: {name} must be attested by actions/attest, got {s.get("uses")}')
        elif 'subject-path' in w and 'if' not in s:
            files[name] = ' '.join(str(w['subject-path']).split())
        elif 'subject-digest' in w and s.get('if') == "${{ env.PUBLISH_APPROVED == 'true' }}" and w.get('push-to-registry') is True:
            images[name] = (w.get('subject-name'), w['subject-digest'])
    if files != SBOM_SUBJECTS:
        out.append(f'R51-SBOM-ATTEST publish: the file SBOM attestations must be exactly {SBOM_SUBJECTS}, unconditional, got {files}')
    want = {o: ('ghcr.io/restact/restactd', '${{ needs.image.outputs.%s }}' % o) for o in SBOM_IMAGES}
    if images != want:
        out.append(f'R51-SBOM-IMAGE publish: the image SBOM attestations must be exactly {want}, pushed and guarded by PUBLISH_APPROVED, got {images}')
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
    # 4. The two private-dry-run flags hang on the repository id, exactly.
    for n, job in jobs.items():
        for x in steps(job):
            r = x.get('run', '')
            for flag in ('--amd64-only', '--x86-only'):
                if flag not in r:
                    continue
                want_job = 'image' if flag == '--amd64-only' else 'verify'
                if n != want_job:
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} belongs to the {want_job} job only')
                if (x.get('env') or {}).get('PRIVATE') != IS_PRIVATE:
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} must hang on env PRIVATE: {IS_PRIVATE} exactly (the key build-hosted skips on), got {(x.get("env") or {}).get("PRIVATE")!r}')
                xo = flag == '--x86-only'   # the three-target set follows the channel too: a nightly is x86_64 only in a public repository
                cond = r'if \[ "\$PRIVATE" = true \]' + (r' \|\| \[ "\$CHANNEL" = nightly \]' if xo else '') + '; then [^\n]*'
                if not re.search(cond + re.escape(flag), r):
                    out.append(f'R39-PRIVATE-FLAG {n}: {flag} must be set only under `if [ "$PRIVATE" = true ]' + (' || [ "$CHANNEL" = nightly ]' if xo else '') + '`')
                if xo and (x.get('env') or {}).get('CHANNEL') != '${{ needs.preflight.outputs.channel }}':
                    out.append(f'R39-PRIVATE-FLAG {n}: --x86-only must also hang on env CHANNEL: needs.preflight.outputs.channel, got {(x.get("env") or {}).get("CHANNEL")!r}')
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
    mk = open(os.path.join(ROOT, 'Makefile')).read().replace('\\\n', ' ')
    gates = set(' '.join(re.findall(r'(?m)^STATIC_GATES\s*[:+]?=(.*)$', mk)).split())
    if 'release-static' not in gates:
        out.append('S05-STATIC release-static is not in the STATIC_GATES list read from the Makefile')
    for g in ('package-test', 'release-runners-test', 'crate-metadata-test'):
        if g in gates:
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
    out += check_release_local_notices(rl)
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


_is_calpair = lambda x: 'check-calibrated-pair.sh' in x.get('run', '')

# (name, mutator over a deep copy of the REAL parsed release.yml, rule that must report). A row passes only
# when the unmutated file is clean for that rule (else the mutant cannot be told apart) and the mutant
# is reported. `mutator` returns False when the mutation could not be applied (the feature is absent).
REAL_MUTANTS = [
    ('publish: && changed to ||', lambda d: _pub_if(d, lambda c: c.replace(' && ', ' || ', 1)), 'R22-PUBLISH-IF'),
    ('publish: decided on the private side', lambda d: _pub_if(d, lambda c: c.replace(CONFIRMED_PUBLIC, "toJSON(github.event.repository.private) == 'true'")), 'R22-PUBLISH-IF'),
    ('publish: an unknown visibility counts as public', lambda d: _pub_if(d, lambda c: c.replace(CONFIRMED_PUBLIC, 'github.event.repository.private != true')), 'R22-PUBLISH-IF'),
    ('publish: a missing field counts as public (private == false coerces null to false)', lambda d: _pub_if(d, lambda c: c.replace(CONFIRMED_PUBLIC, 'github.event.repository.private == false')), 'R22-PUBLISH-IF'),
    ('publish: always() for !cancelled() && !failure()', lambda d: _pub_if(d, lambda c: c.replace('!cancelled() && !failure()', 'always()')), 'R22-PUBLISH-IF'),
    ('publish: the tag-ref condition dropped', lambda d: _pub_if(d, lambda c: c.replace("startsWith(github.ref, 'refs/tags/v') && ", '')), 'R22-PUBLISH-IF'),
    ('publish: the repository pin dropped', lambda d: _pub_if(d, lambda c: c.replace("github.repository == 'restact/restactd' && ", '')), 'R22-PUBLISH-IF'),
    ('publish: the visibility guard dropped', lambda d: _pub_if(d, lambda c: c.replace(CONFIRMED_PUBLIC + ' && ', '')), 'R22-PUBLISH-IF'),
    ('publish: decided on the repository id', lambda d: _pub_if(d, lambda c: c.replace(CONFIRMED_PUBLIC, "github.repository_id != '42'")), 'R22-PUBLISH-IF'),
    ('build-hosted: the old private-only skip (a public nightly would build)', lambda d: d['jobs']['build-hosted'].__setitem__('if', '${{ github.event.repository.private != true }}'), 'R23-HOSTED-IF'),
    ('build-hosted: if inverted', lambda d: _sub_if(d['jobs']['build-hosted'], "github.event.repository.private != true", "github.event.repository.private == true"), 'R23-HOSTED-IF'),
    ('--push added to a non-publish job', lambda d: _add_step(d['jobs']['build-linux-x86_64'], {'run': 'docker buildx build --push -t x .'}), 'R24-NOPUSH'),
    ('the checksums attestation step given an if:', _attest_if, 'R25-ATTEST-IF'),
    ('a build version from github.ref_name', lambda d: _build_version(d, '${{ github.ref_name }}'), 'R26-VERSION-SRC'),
    ('a build version from github.event.inputs.version', lambda d: _build_version(d, '${{ github.event.inputs.version }}'), 'R26-VERSION-SRC'),
    ('publish: notes without --no-images', lambda d: _sub_runs(d['jobs']['publish'], '--no-images', ''), 'R35-NOTES'),
    ('verify: notes without --wasm-runner-sums', lambda d: _sub_runs(d['jobs']['verify'], ' --wasm-runner-sums runners/wasm-runner/SHA256SUMS', ''), 'R36-WASM-SUMS'),
    ('publish: notes without --wasm-runner-sums', lambda d: _sub_runs(d['jobs']['publish'], ' --wasm-runner-sums runners/wasm-runner/SHA256SUMS', ''), 'R36-WASM-SUMS'),
    ('verify: the calibrated-pair step deleted', lambda d: d['jobs']['verify']['steps'].pop(_find(d['jobs']['verify'], _is_calpair)), 'R54-CAL-PAIR'),
    ('verify: --warn made unconditional', lambda d: _step_sub(d['jobs']['verify'], _is_calpair, 'if [ "$CHANNEL" = nightly ]; then flag=(--warn); fi', 'flag=(--warn)'), 'R54-CAL-PAIR'),
    ('verify: --results dropped from the calibrated-pair step', lambda d: _step_sub(d['jobs']['verify'], _is_calpair, ' --results examples/wasm-runner/calibration/results.json', ''), 'R54-CAL-PAIR'),
    ('verify: the calibrated-pair step continues on error', lambda d: next(x for x in d['jobs']['verify']['steps'] if _is_calpair(x)).__setitem__('continue-on-error', True), 'R54-CAL-PAIR'),
    ('verify: the calibrated-pair step skipped for a release', lambda d: next(x for x in d['jobs']['verify']['steps'] if _is_calpair(x)).__setitem__('if', "${{ needs.preflight.outputs.channel == 'nightly' }}"), 'R54-CAL-PAIR'),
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
    ('verify: --x86-only always passed', lambda d: _step_sub(d['jobs']['verify'], _is_xonly, 'if [ "$PRIVATE" = true ] || [ "$CHANNEL" = nightly ]; then', 'if true; then'), 'R39-PRIVATE-FLAG'),
    ('verify: --x86-only for a private repository only (the nightly channel dropped)', lambda d: _step_sub(d['jobs']['verify'], _is_xonly, ' || [ "$CHANNEL" = nightly ]', ''), 'R39-PRIVATE-FLAG'),
    ('verify: --x86-only for a nightly only (the private test dropped)', lambda d: _step_sub(d['jobs']['verify'], _is_xonly, '[ "$PRIVATE" = true ] || ', ''), 'R39-PRIVATE-FLAG'),
    ('verify: --x86-only CHANNEL read from the input', lambda d: _set_env(d['jobs']['verify'], _is_xonly, 'CHANNEL', '${{ inputs.channel }}'), 'R39-PRIVATE-FLAG'),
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
    # R48: the pins step runs for a public run that is not a nightly, nothing narrower.
    i_pins = _find(d['jobs']['verify'], _is_pins)
    if i_pins is None or steps(d['jobs']['verify'])[i_pins].get('if') != '${{ %s }}' % NOT_NIGHTLY_SHAPE:
        out.append('R48-PINS-IF verify: the pins step must carry exactly `if: ${{ %s }}`' % NOT_NIGHTLY_SHAPE)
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
    ('the pins step on the old private-only skip', lambda d: _set_key(d['jobs']['verify'], _is_pins, 'if', '${{ github.event.repository.private != true }}'), 'R48-PINS-IF'),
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


_is_sbom_gen = lambda x: 'sbom.sh' in x.get('run', '')


def _sbom_att(d, product):
    return next(x for x in steps(d['jobs']['publish']) if str((x.get('with') or {}).get('sbom-path', '')).startswith((f'assets/{product}-v$', f'image-sbom/{product}.')))


def _set(o, k, v):
    o[k] = v


SBOM_MUTANTS = [
    ('no sbom job', lambda d: (d['jobs'].pop('sbom'), None)[1], 'R51-SBOM-JOB'),
    ('the sbom job without its skip', lambda d: _set(d['jobs']['sbom'], 'if', 'true'), 'R51-SBOM-IF'),
    ('cargo-cyclonedx at the newest version', lambda d: _set(next(x for x in steps(d['jobs']['sbom']) if 'install-action' in x.get('uses', ''))['with'], 'tool', 'cargo-cyclonedx'), 'R51-SBOM-TOOL'),
    ('the SBOMs at another version', lambda d: _step_sub(d['jobs']['sbom'], _is_sbom_gen, 'v$VERSION', 'v0.0.0'), 'R51-SBOM-GEN'),
    ('the artifact renamed so verify would miss it', lambda d: _set(next(x for x in steps(d['jobs']['sbom']) if 'upload-artifact' in x.get('uses', ''))['with'], 'name', 'sbom'), 'R51-SBOM-UPLOAD'),
    ('verify not waiting for sbom', lambda d: d['jobs']['verify']['needs'].remove('sbom'), 'R51-SBOM-VERIFY'),
    ('a runner SBOM not attested', lambda d: d['jobs']['publish']['steps'].remove(_sbom_att(d, 'py-runner')), 'R51-SBOM-ATTEST'),
    ('the full SBOM attested for the slim archives', lambda d: _set(_sbom_att(d, 'restactd-full')['with'], 'subject-path', f'assets/restactd-v{V_EXPR}-*.tar.gz'), 'R51-SBOM-ATTEST'),
    ('a file SBOM attestation given an if:', lambda d: _set(_sbom_att(d, 'restactd'), 'if', 'false'), 'R51-SBOM-ATTEST'),
    ('image not waiting for sbom', lambda d: d['jobs']['image']['needs'].remove('sbom'), 'R51-SBOM-IMAGE-JOB'),
    ('no image SBOM written', lambda d: _drop_step(d['jobs']['image'], _is_sbom_gen), 'R51-SBOM-IMAGE-JOB'),
    ('the image SBOMs swapped', lambda d: _set(_sbom_att(d, 'image-slim')['with'], 'subject-digest', '${{ needs.image.outputs.full }}'), 'R51-SBOM-IMAGE'),
    ('an image SBOM not pushed', lambda d: _set(_sbom_att(d, 'image-slim')['with'], 'push-to-registry', False), 'R51-SBOM-IMAGE'),
]

DOCS_MUTANTS = [
    ('docs setup-node with package-manager-cache true', lambda d: _docs_setup_node(d)['with'].__setitem__('package-manager-cache', True), 'R50-DOCS-NOCACHE'),
    ('docs setup-node without package-manager-cache', lambda d: (_docs_setup_node(d)['with'].pop('package-manager-cache'), None)[1], 'R50-DOCS-NOCACHE'),
    ('docs setup-node with cache: pnpm beside the false input', _docs_cache, 'R50-DOCS-NOCACHE'),
    ('verify without the docs .sha256 check', _verify_drop_sha, 'R50-DOCS-VERIFY-SHA'),
    ('verify docs-sha step without its private skip', lambda d: [x.pop('if') for x in steps(d['jobs']['verify']) if 'restactd-docs-v' in x.get('run', '') and 'sha256sum' in x.get('run', '')], 'R50-DOCS-VERIFY-IF'),
    ('verify docs-sha step on the visibility flag', lambda d: [x.__setitem__('if', '${{ !github.event.repository.private }}') for x in steps(d['jobs']['verify']) if 'restactd-docs-v' in x.get('run', '') and 'sha256sum' in x.get('run', '')], 'R50-DOCS-VERIFY-IF'),
    ('docs without the private skip', lambda d: d['jobs']['docs'].pop('if'), 'R50-DOCS-IF'),
    ('docs on the old private-only skip (a public nightly would build the docs)', lambda d: d['jobs']['docs'].__setitem__('if', '${{ github.event.repository.private != true }}'), 'R50-DOCS-IF'),
    ('verify docs-sha step on the old private-only skip', lambda d: [x.__setitem__('if', '${{ github.event.repository.private != true }}') for x in steps(d['jobs']['verify']) if 'restactd-docs-v' in x.get('run', '') and 'sha256sum' in x.get('run', '')], 'R50-DOCS-VERIFY-IF'),
    ('docs routed to arc-restact', lambda d: d['jobs']['docs'].__setitem__('runs-on', ROUTED % 'arc-restact'), 'R50-DOCS-HOSTED'),
    ('docs without needs preflight', lambda d: d['jobs']['docs'].__setitem__('needs', []), 'R50-DOCS-NEEDS'),
    ('docs with cache: pnpm', _docs_cache, 'R50-DOCS-NOCACHE'),
    ('docs-tarball before the gate', _docs_tar_first, 'R50-DOCS-ORDER'),
    ('docs with an apt install step', lambda d: d['jobs']['docs']['steps'].insert(1, {'run': 'sudo apt-get install -y x'}), 'R50-DOCS-SETUP'),
    ('docs without DOCS_SITE_IN_IMAGE', lambda d: d['jobs']['docs'].get('env', {}).pop('DOCS_SITE_IN_IMAGE', None), 'R50-DOCS-SETUP'),
    ('docs gate without DOCS_SITE', lambda d: _docs_env_del(d, 'DOCS_SITE'), 'R50-DOCS-ENV'),
    ('docs gate without DOCS_BASE', lambda d: _docs_env_del(d, 'DOCS_BASE'), 'R50-DOCS-ENV'),
    ('docs gate without DOCS_REF', lambda d: _docs_env_del(d, 'DOCS_REF'), 'R50-DOCS-ENV'),
    ('docs gate with DOCS_REF on main', lambda d: _docs_step(d, _is_docs_chk).setdefault('env', {}).__setitem__('DOCS_REF', 'main'), 'R50-DOCS-ENV'),
    ('docs gate with the wrong base', lambda d: _docs_step(d, _is_docs_chk).setdefault('env', {}).__setitem__('DOCS_BASE', '/'), 'R50-DOCS-ENV'),
    ('docs gate replaced by a bare build', lambda d: _docs_step(d, _is_docs_chk).__setitem__('run', 'cd docs-site && pnpm build'), 'R50-DOCS-GATE'),
    ('docs artifact renamed so verify would miss it', _docs_upload_name, 'R50-DOCS-UPLOAD'),
    ('verify not waiting for docs', _verify_drop_docs, 'R50-DOCS-VERIFY'),
    ('docs-tarball given another dist', lambda d: _step_sub(d['jobs']['docs'], _is_docs_tar, '--dist docs-site/dist', '--dist site'), 'R50-DOCS-PACK'),
]


# ---- the nightly prerelease rules ------------------------------------------------------------------
# The channel step is executed, not pattern-matched: its env: mapping is read from the file (each `${{ }}`
# context replaced by the case's value), preflight.sh is a stub that logs its argv, and the step must call it
# with the right flags, write the channel line, and refuse a nightly outside the private repository.

PF_STUB = r"""#!/usr/bin/env bash
echo "$*" >> "$STUB_LOG"
[ "${STUB_FAIL:-}" = 1 ] && exit 1
case "$*" in
  *--nightly*)
    if [ "${STUB_SKIP:-}" = 1 ] && case "$*" in *--skip-unchanged*) true ;; *) false ;; esac; then echo skip=true; exit 0; fi
    printf 'version=0.0.0-nightly.20261112\nprerelease=true\ntag=nightly-20261112\nskip=false\n' ;;
  *) printf 'version=0.1.0\nprerelease=false\n' ;;
esac
"""

PF_ENV = {'TAG': '${{ github.ref_name }}', 'DISPATCH_VERSION': '${{ inputs.version }}', 'EVENT': '${{ github.event_name }}',
          'CHANNEL': '${{ inputs.channel }}', 'PRIVATE': '${{ github.event.repository.private }}',
          'NIGHTLY_PRERELEASE': '${{ vars.NIGHTLY_PRERELEASE }}', 'GH_TOKEN': '${{ github.token }}', 'GH_REPO': '${{ github.repository }}'}


def _pf_run(refuse=True, skip=True, ref=True, chan=True, nightly_dispatch=True, skip_dispatch=False, push_dry=False):
    """A correct channel step (the reference), with one knob per way it can go wrong."""
    nightly_cond = '[ "$EVENT" = schedule ] || [ "$CHANNEL" = nightly ]' if nightly_dispatch else '[ "$EVENT" = schedule ]'
    skip_cond = 'true' if skip_dispatch else '[ "$EVENT" = schedule ]'
    lines = ['set -eu', 'if [ "$EVENT" = push ]; then']
    lines.append('  scripts/release/preflight.sh --dispatch-version "$TAG" >> "$GITHUB_OUTPUT"' if push_dry
                 else '  scripts/release/preflight.sh --tag "$TAG" >> "$GITHUB_OUTPUT"')
    if chan:
        lines.append('  echo "channel=release" >> "$GITHUB_OUTPUT"')
    lines.append(f'elif {nightly_cond}; then')
    if refuse:
        lines += ['  if [ "$PRIVATE" != true ] && [ "$NIGHTLY_PRERELEASE" != true ]; then',
                  '    echo "::error::nightly prereleases are built only in the private repository or when the NIGHTLY_PRERELEASE repository variable is true" >&2',
                  '    exit 1', '  fi']
    lines.append('  flags=()')
    if skip:
        lines.append(f'  if {skip_cond}; then flags=(--skip-unchanged); fi')
    lines.append('  scripts/release/preflight.sh --nightly ' + ('--ref "$GITHUB_REF" ' if ref else '') + '"${flags[@]}" >> "$GITHUB_OUTPUT"')
    if chan:
        lines.append('  echo "channel=nightly" >> "$GITHUB_OUTPUT"')
    lines += ['else', '  scripts/release/preflight.sh --dispatch-version "$DISPATCH_VERSION" >> "$GITHUB_OUTPUT"']
    if chan:
        lines.append('  echo "channel=dry-run" >> "$GITHUB_OUTPUT"')
    lines.append('fi')
    return '\n'.join(lines) + '\n'


def _pf_step(job):
    return next((s for s in steps(job) if 'preflight.sh' in s.get('run', '')), None)


def _pf_case(d, event, channel='', private='true', ref='refs/heads/main', tag='v0.1.0', version='0.1.0-dev', skip=False, fail=False):
    """Run the real channel step against a stub preflight.sh: (rc, stdout+stderr, GITHUB_OUTPUT text, [argv lines])."""
    import subprocess
    st = _pf_step(d['jobs']['preflight'])
    ctx = {'github.event_name': event, 'inputs.channel': channel, 'inputs.version': version, 'github.ref_name': tag,
           'github.event.repository.private': private, 'github.ref': ref}
    with tempfile.TemporaryDirectory(prefix='wst-pf-') as tmp:
        fp = os.path.join(tmp, 'scripts', 'release', 'preflight.sh')
        os.makedirs(os.path.dirname(fp))
        open(fp, 'w').write(PF_STUB)
        os.chmod(fp, 0o755)
        outf, logf = os.path.join(tmp, 'out'), os.path.join(tmp, 'log')
        env = {'PATH': os.environ['PATH'], 'HOME': tmp, 'GITHUB_OUTPUT': outf, 'STUB_LOG': logf,
               'GITHUB_EVENT_NAME': event, 'GITHUB_REF_NAME': tag, 'GITHUB_REF': ref}
        if skip:
            env['STUB_SKIP'] = '1'
        if fail:
            env['STUB_FAIL'] = '1'
        for k, v in (st.get('env') or {}).items():
            env[k] = re.sub(r'\$\{\{\s*([\w.]+)\s*\}\}', lambda m: ctx.get(m.group(1), ''), str(v))
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', st['run']], cwd=tmp, env=env,
                           capture_output=True, text=True)
        rd_ = lambda f: open(f).read() if os.path.exists(f) else ''
        return r.returncode, r.stdout + r.stderr, rd_(outf), [l for l in rd_(logf).split('\n') if l]


def check_nightly_step(d):
    out = []
    pf = d['jobs']['preflight']
    if _pf_step(pf) is None:
        return ['N03-CHANNEL preflight: no step runs scripts/release/preflight.sh']
    st = _pf_step(pf)
    envs = ' '.join(str(v) for v in (st.get('env') or {}).values())
    for ctx in ('inputs.channel', 'inputs.version'):
        if ctx not in envs:
            out.append(f'N03-CHANNEL preflight: the step must take {ctx} through env: (never inline in run:)')
    # --skip-unchanged reads the published releases through gh, with the workflow's read-only token.
    for k, want in (('GH_TOKEN', '${{ github.token }}'), ('GH_REPO', '${{ github.repository }}')):
        if (st.get('env') or {}).get(k) != want:
            out.append(f'N03-GH-ENV preflight: the step env must carry {k}: {want} exactly (preflight.sh --skip-unchanged calls gh), got {(st.get("env") or {}).get(k)!r}')

    def tokens(line):
        return line.split()

    def chan_lines(o):
        return [l for l in o.split('\n') if l.startswith('channel=')]

    def need(desc, c, check):
        try:
            rc, text, o, log = c
        except TypeError:
            out.append(f'N03-CHANNEL {desc}: the step did not run')
            return
        why = check(rc, text, o, log)
        if why:
            out.append(f'N03-CHANNEL {desc}: {why}')

    def called(want_in, want_out=()):
        def f(rc, text, o, log):
            if rc != 0:
                return f'exit {rc}: {text.strip()[:120]}'
            if len(log) != 1:
                return f'preflight.sh must be called exactly once, got {log}'
            tk = tokens(log[0])
            for w in want_in:
                if w not in tk:
                    return f'preflight.sh argv {log[0]!r} lacks {w}'
            for w in want_out:
                if w in tk:
                    return f'preflight.sh argv {log[0]!r} must not carry {w}'
            return None
        return f

    def with_channel(inner, ch):
        def f(rc, text, o, log):
            return inner(rc, text, o, log) or (None if chan_lines(o) == [f'channel={ch}'] else f'GITHUB_OUTPUT must hold exactly one channel={ch} line, got {chan_lines(o)}')
        return f

    def refused(rc, text, o, log):
        if rc == 0:
            return 'a nightly outside the private repository must fail the step'
        if '::error::' not in text or 'private repository' not in text:
            return f'the refusal must be an ::error:: naming the private repository, got {text.strip()[:120]!r}'
        if log:
            return f'preflight.sh must not run before the refusal, got {log}'
        if chan_lines(o):
            return 'no channel line may be written on a refusal'
        return None

    need('a tag push', _pf_case(d, 'push', tag='v0.1.0'), with_channel(called(['--tag', 'v0.1.0'], ['--nightly', '--dispatch-version']), 'release'))
    need('a tag push in a public repository', _pf_case(d, 'push', private='false', tag='v0.1.0'), with_channel(called(['--tag', 'v0.1.0'], ['--nightly']), 'release'))
    sched = _pf_case(d, 'schedule')
    need('a schedule in the private repository', sched, with_channel(called(['--nightly', '--ref', 'refs/heads/main', '--skip-unchanged'], ['--tag', '--dispatch-version']), 'nightly'))
    need('a schedule: preflight.sh output reaches GITHUB_OUTPUT', sched, lambda rc, text, o, log: None if 'tag=nightly-20261112' in o.split('\n') and 'version=0.0.0-nightly.20261112' in o.split('\n') else f'GITHUB_OUTPUT lost the preflight lines: {o!r}')
    need('a schedule: the --ref is the triggering ref', _pf_case(d, 'schedule', ref='refs/heads/main'),
         lambda rc, text, o, log: None if log and '--ref' in tokens(log[0]) and tokens(log[0])[tokens(log[0]).index('--ref') + 1] == 'refs/heads/main' else f'--ref must be followed by refs/heads/main, got {log}')
    need('an unchanged schedule', _pf_case(d, 'schedule', skip=True), lambda rc, text, o, log: None if rc == 0 and 'skip=true' in o.split('\n') and chan_lines(o) == ['channel=nightly'] else f'must pass skip=true through and still write channel=nightly: rc={rc} out={o!r}')
    need('a dispatch with channel nightly', _pf_case(d, 'workflow_dispatch', channel='nightly'), with_channel(called(['--nightly', '--ref', 'refs/heads/main'], ['--skip-unchanged', '--dispatch-version', '--tag']), 'nightly'))
    need('a dispatch with channel nightly from another ref', _pf_case(d, 'workflow_dispatch', channel='nightly', ref='refs/heads/topic'),
         lambda rc, text, o, log: None if log and '--ref' in tokens(log[0]) and tokens(log[0])[tokens(log[0]).index('--ref') + 1] == 'refs/heads/topic' else f'--ref must carry the dispatch ref refs/heads/topic, got {log}')
    need('a dispatch with channel dry-run', _pf_case(d, 'workflow_dispatch', channel='dry-run', version='0.1.0-dev'), with_channel(called(['--dispatch-version', '0.1.0-dev'], ['--nightly', '--tag']), 'dry-run'))
    need('a dry-run dispatch in a public repository', _pf_case(d, 'workflow_dispatch', channel='dry-run', private='false', version='0.1.0-dev'), with_channel(called(['--dispatch-version', '0.1.0-dev'], ['--nightly']), 'dry-run'))
    need('a schedule outside the private repository', _pf_case(d, 'schedule', private='false'), refused)
    need('a nightly dispatch outside the private repository', _pf_case(d, 'workflow_dispatch', channel='nightly', private='false'), refused)
    need('a failing preflight.sh on the nightly path', _pf_case(d, 'schedule', fail=True), lambda rc, text, o, log: None if rc != 0 and not chan_lines(o) else f'the step must fail and write no channel line: rc={rc} out={o!r}')
    return out


PN_GH_STUB = r"""#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_LOG"
case "$1 ${2:-}" in
  "release view") echo 'release not found' >&2; exit 1 ;;
  "release list") echo '[]' ;;
  "api "*) case " $* " in *" -X POST "*) echo '{}' ;; *) echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;; esac ;;
esac
exit 0
"""


def check_publish_step_exec(d):
    """N16-EXEC: the real publish-nightly step (its env with the contexts substituted, then its run) executed against a stub gh
    and a valid asset directory must reach the create call; the step's env and the script's parser are only proven to agree
    by running them together."""
    import shutil, subprocess
    pn = [x for x in steps(d['jobs'].get('publish-nightly', {})) if 'publish-nightly.sh' in x.get('run', '')]
    if len(pn) != 1:
        return ['N16-EXEC publish-nightly: no single step runs publish-nightly.sh']
    st = pn[0]
    ver, tag, sha = '0.0.0-nightly.20261112', 'nightly-20261112', '0123456789abcdef0123456789abcdef01234567'
    ctx = {'needs.preflight.outputs.tag': tag, 'needs.preflight.outputs.version': ver, 'github.sha': sha,
           'github.token': 'ghs_t1445token', 'github.repository': 'acme/widgets'}
    with tempfile.TemporaryDirectory(prefix='wst-pn-') as tmp:
        sd = os.path.join(tmp, 'scripts', 'release')
        os.makedirs(sd)
        for f in os.listdir(os.path.join(ROOT, 'scripts', 'release')):
            if f.endswith('.sh') and not f.endswith('-test.sh'):
                shutil.copy(os.path.join(ROOT, 'scripts', 'release', f), sd)
        os.makedirs(os.path.join(tmp, 'bin'))
        gh = os.path.join(tmp, 'bin', 'gh')
        open(gh, 'w').write(PN_GH_STUB)
        os.chmod(gh, 0o755)
        assets = os.path.join(tmp, 'assets')
        os.makedirs(assets)
        for n in (f'restactd-runners-v{ver}.tar.gz', *(f'{p}-v{ver}-x86_64-unknown-linux-gnu.tar.gz' for p in ('restactd', 'restactd-full', 'restact', 'restact-conformance'))):
            open(os.path.join(assets, n), 'w').write(n + '\n')
        r = subprocess.run([os.path.join(sd, 'checksums.sh'), '--x86-only', assets, ver], capture_output=True, text=True)
        if r.returncode != 0:
            return [f'N16-EXEC publish-nightly: the test fixture could not build checksums.txt: {r.stderr.strip()[:120]}']
        logf = os.path.join(tmp, 'log')
        env = {'PATH': os.path.join(tmp, 'bin') + ':' + os.environ['PATH'], 'HOME': tmp, 'STUB_LOG': logf}
        for k, v in (st.get('env') or {}).items():
            env[k] = re.sub(r'\$\{\{\s*([\w.]+)\s*\}\}', lambda m: ctx.get(m.group(1), ''), str(v))
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', st['run']], cwd=tmp, env=env, capture_output=True, text=True)
        log = open(logf).read() if os.path.exists(logf) else ''
        if r.returncode != 0:
            return [f'N16-EXEC publish-nightly: the step failed with its own env (exit {r.returncode}): {(r.stderr or r.stdout).strip()[:160]}']
        if f'release create {tag} ' not in log:
            return [f'N16-EXEC publish-nightly: the step exited 0 but never ran gh release create {tag}: {log[:160]!r}']
    return []


def check_release_nightly(t, d):
    """The nightly prerelease rules for release.yml. Run on the good fixture and on the REAL file."""
    out = []
    jobs = d['jobs']
    pf = jobs['preflight']
    want_if = "github.event_name != 'schedule' || github.event.repository.private == true || vars.NIGHTLY_PRERELEASE == 'true'"
    if norm(pf.get('if', '')) != want_if:
        out.append(f'N02-PREFLIGHT-IF preflight: if must be exactly [{want_if}] so a copied schedule in another repository skips everything, got [{norm(pf.get("if", ""))}]')
    pstep = _pf_step(pf)
    pid = (pstep or {}).get('id')
    want_outs = {k: '${{ steps.%s.outputs.%s }}' % (pid, k) for k in ('version', 'prerelease', 'channel', 'tag', 'skip')}
    if pid is None or pf.get('outputs') != want_outs:
        out.append(f'N04-OUTPUTS preflight: outputs must be exactly version, prerelease, channel, tag and skip from the preflight step, got {pf.get("outputs")}')
    out += check_nightly_step(d)
    out += check_publish_step_exec(d)
    if norm(jobs['runners'].get('if', '')) != "needs.preflight.outputs.skip != 'true'":
        out.append(f"N11-RUNNERS-IF runners: if must be exactly [needs.preflight.outputs.skip != 'true'], got [{norm(jobs['runners'].get('if', ''))}]")
    if 'if' in jobs['build-linux-x86_64']:
        out.append('N11-UNCHANGED build-linux-x86_64: no if (it skips with runners)')
    want_img = "!cancelled() && !failure() && needs.preflight.result == 'success' && needs.preflight.outputs.channel != 'nightly'"
    if norm(jobs['image'].get('if', '')) != want_img:
        out.append(f'N14-IMAGE-IF image: if must be exactly [{want_img}], got [{norm(jobs["image"].get("if", ""))}]')
    want_ver = "!cancelled() && !failure() && needs.preflight.result == 'success' && needs.preflight.outputs.skip != 'true'"
    if norm(jobs['verify'].get('if', '')) != want_ver:
        out.append(f'N15-VERIFY-IF verify: if must be exactly [{want_ver}], got [{norm(jobs["verify"].get("if", ""))}]')
    rn = [s for s in steps(jobs['verify']) if s.get('name') == 'release notes render']
    if len(rn) != 1 or norm(rn[0].get('if', '')) != "needs.preflight.outputs.channel != 'nightly'":
        out.append("N15-NOTES-IF verify: the `release notes render` step must carry if: needs.preflight.outputs.channel != 'nightly' (a nightly has no CHANGELOG section)")
    pn = jobs.get('publish-nightly')
    if pn is None:
        out.append('N16-JOB the release must have a publish-nightly job')
        return out
    need = pn.get('needs')
    need = [need] if isinstance(need, str) else list(need or [])
    if sorted(need) != ['preflight', 'verify']:
        out.append(f'N16-NEEDS publish-nightly: needs must be exactly [preflight, verify], got {need}')
    want_pn = ("!cancelled() && " + NIGHTLY_OK + " && github.ref == 'refs/heads/main' && needs.preflight.result == 'success' "
               "&& needs.verify.result == 'success' && needs.preflight.outputs.channel == 'nightly' && needs.preflight.outputs.skip != 'true'")
    if norm(pn.get('if', '')) != want_pn:
        out.append(f'N16-IF publish-nightly: if must be exactly [{want_pn}] (explicit results: image, build-hosted and docs are skipped transitive needs), got [{norm(pn.get("if", ""))}]')
    if 'environment' in pn:
        out.append('N16-ENV publish-nightly: no environment (a nightly needs no reviewer gate and holds no secrets)')
    if pn.get('timeout-minutes') != 15:
        out.append(f'N16-TIMEOUT publish-nightly: timeout-minutes must be 15, got {pn.get("timeout-minutes")}')
    pt = yaml.safe_dump(pn)
    for pat in ('attest', 'docker', 'push-images', 'skopeo', 'id-token', 'packages', 'repository_id'):
        if pat in pt:
            out.append(f'N16-SCOPE publish-nightly: mentions {pat}; it makes no attestation, no image and decides on the visibility flag alone')
    ss = steps(pn)
    ck = [s for s in ss if str(s.get('uses', '')).startswith('actions/checkout@')]
    dl = [s for s in ss if str(s.get('uses', '')).startswith('actions/download-artifact@')]
    rn_ = [s for s in ss if 'publish-nightly.sh' in s.get('run', '')]
    if len(ss) != 3 or len(ck) != 1 or len(dl) != 1 or len(rn_) != 1:
        out.append(f'N16-STEPS publish-nightly: steps must be exactly checkout, download release-assets and the publish-nightly.sh call, got {len(ss)}')
    else:
        if not (ss.index(ck[0]) < ss.index(dl[0]) < ss.index(rn_[0])):
            out.append('N16-STEPS publish-nightly: order must be checkout, download, publish')
        if ck[0].get('with') != {'persist-credentials': False}:
            out.append(f'N16-CHECKOUT publish-nightly: checkout takes persist-credentials: false and nothing else (the triggering sha), got {ck[0].get("with")}')
        if dl[0].get('with') != {'name': 'release-assets', 'path': 'assets'}:
            out.append(f'N16-DOWNLOAD publish-nightly: download must be release-assets into assets, got {dl[0].get("with")}')
        want_env = {'GH_TOKEN': '${{ github.token }}', 'GH_REPO': '${{ github.repository }}', 'TAG': '${{ needs.preflight.outputs.tag }}',
                    'VERSION': '${{ needs.preflight.outputs.version }}', 'SHA': '${{ github.sha }}'}
        if rn_[0].get('env') != want_env:
            out.append(f'N16-ENV-VARS publish-nightly: the publish step env must be exactly {want_env}, got {rn_[0].get("env")}')
        call = ' '.join(rn_[0]['run'].split())
        if call != 'scripts/release/publish-nightly.sh --tag "$TAG" --version "$VERSION" --sha "$SHA" --assets assets':
            out.append(f'N16-CALL publish-nightly: the run must be exactly scripts/release/publish-nightly.sh --tag "$TAG" --version "$VERSION" --sha "$SHA" --assets assets, got {call!r}')
    # Every nightly decision hangs on the visibility flag, never the repository id (which survives the flip).
    # Every string in a job, and in the workflow-level env/defaults, is normalised (case, spaces around dots, ['x'] index syntax) first.
    for n, part in list(jobs.items()) + [(k, d[k]) for k in ('env', 'defaults') if k in d]:
        text = _norm_expr(part)
        if 'repository_id' in text:
            out.append(f'N20-REPO-ID {n}: reads the repository id; decide on github.event.repository.private')
    return out


def _norm_expr(obj):
    """All string leaves of a parsed YAML value, lowercased, with whitespace around dots dropped and ['x'] / ["x"] rewritten as .x."""
    leaves = []

    def walk(o):
        if isinstance(o, dict):
            for k, v in o.items():
                leaves.append(str(k))
                walk(v)
        elif isinstance(o, (list, tuple)):
            for v in o:
                walk(v)
        else:
            leaves.append(str(o))
    walk(obj)
    t = '\n'.join(leaves).lower()
    t = re.sub(r"\[\s*['\"]([^'\"\]]+)['\"]\s*\]", r'.\1', t)
    return re.sub(r'\s*\.\s*', '.', t)


def check_publish_frozen(d):
    h = hashlib.sha256(json.dumps(d['jobs']['publish'], sort_keys=True).encode()).hexdigest()
    if h != PUBLISH_FROZEN_SHA256:
        return ['N17-PUBLISH-FROZEN the publish job must be byte-for-byte what it was before the nightly channel (its parsed YAML hash changed)']
    return []


def _pn(d):
    return d['jobs']['publish-nightly']


def _pn_if(d, old, new):
    return _sub_if(_pn(d), old, new)


def _pn_step(d, pred):
    return next(s for s in steps(_pn(d)) if pred(s))


_is_pn_run = lambda x: 'publish-nightly.sh' in x.get('run', '')


def _drop_key(job_fn, key):
    return lambda d: job_fn(d).pop(key)


NIGHTLY_MUTANTS = [
    ('preflight: the schedule repository condition removed', lambda d: d['jobs']['preflight'].pop('if'), 'N02-PREFLIGHT-IF'),
    ('preflight: the condition on the negated visibility flag', lambda d: d['jobs']['preflight'].__setitem__('if', "${{ github.event_name != 'schedule' || !github.event.repository.private }}"), 'N02-PREFLIGHT-IF'),
    ('preflight: the condition inverted', lambda d: _sub_if(d['jobs']['preflight'], "github.event_name != 'schedule'", "github.event_name == 'schedule'"), 'N02-PREFLIGHT-IF'),
    ('preflight: the repository variable dropped', lambda d: _sub_if(d['jobs']['preflight'], " || vars.NIGHTLY_PRERELEASE == 'true'", ''), 'N02-PREFLIGHT-IF'),
    ('preflight: the variable read as truthy', lambda d: _sub_if(d['jobs']['preflight'], "vars.NIGHTLY_PRERELEASE == 'true'", 'vars.NIGHTLY_PRERELEASE'), 'N02-PREFLIGHT-IF'),
    ('preflight: a repository that is not confirmed private', lambda d: _sub_if(d['jobs']['preflight'], '== true', '== false'), 'N02-PREFLIGHT-IF'),
    ('preflight: the condition on the repository id', lambda d: d['jobs']['preflight'].__setitem__('if', "${{ github.event_name != 'schedule' || github.repository_id == '42' }}"), 'N02-PREFLIGHT-IF'),
    ('preflight: GH_TOKEN dropped from the step', lambda d: _pf_step(d['jobs']['preflight'])['env'].pop('GH_TOKEN'), 'N03-GH-ENV'),
    ('preflight: GH_REPO dropped from the step', lambda d: _pf_step(d['jobs']['preflight'])['env'].pop('GH_REPO'), 'N03-GH-ENV'),
    ('preflight: GH_TOKEN from a secret', lambda d: _pf_step(d['jobs']['preflight'])['env'].__setitem__('GH_TOKEN', '${{ secrets.NIGHTLY_TOKEN }}'), 'N03-GH-ENV'),
    ('preflight: GH_REPO from an input', lambda d: _pf_step(d['jobs']['preflight'])['env'].__setitem__('GH_REPO', '${{ inputs.version }}'), 'N03-GH-ENV'),
    ('preflight: a write permission for the token', lambda d: d['jobs']['preflight'].__setitem__('permissions', {'contents': 'write'}), 'R09-PRIV'),
    ('preflight: the channel output dropped', lambda d: d['jobs']['preflight']['outputs'].pop('channel'), 'N04-OUTPUTS'),
    ('preflight: the tag output dropped', lambda d: d['jobs']['preflight']['outputs'].pop('tag'), 'N04-OUTPUTS'),
    ('preflight: the skip output dropped', lambda d: d['jobs']['preflight']['outputs'].pop('skip'), 'N04-OUTPUTS'),
    ('preflight: the skip output reading the version', lambda d: d['jobs']['preflight']['outputs'].__setitem__('skip', d['jobs']['preflight']['outputs']['version']), 'N04-OUTPUTS'),
    ('channel step: a nightly allowed in any repository', lambda d: _pf_mut(d, refuse=False), 'N03-CHANNEL'),
    ('channel step: no --skip-unchanged on a schedule', lambda d: _pf_mut(d, skip=False), 'N03-CHANNEL'),
    ('channel step: --skip-unchanged on a dispatch too', lambda d: _pf_mut(d, skip_dispatch=True), 'N03-CHANNEL'),
    ('channel step: no --ref', lambda d: _pf_mut(d, ref=False), 'N03-CHANNEL'),
    ('channel step: no channel line', lambda d: _pf_mut(d, chan=False), 'N03-CHANNEL'),
    ('channel step: a nightly dispatch read as a dry run', lambda d: _pf_mut(d, nightly_dispatch=False), 'N03-CHANNEL'),
    ('channel step: a tag push through the dispatch flag', lambda d: _pf_mut(d, push_dry=True), 'N03-CHANNEL'),
    ('channel step: the channel input interpolated into the script', lambda d: _pf_mut(d, inline=True), 'R18-INJECTION'),
    ('runners: the skip condition removed', lambda d: d['jobs']['runners'].pop('if'), 'N11-RUNNERS-IF'),
    ('runners: skipping on the wrong value', lambda d: _sub_if(d['jobs']['runners'], "!= 'true'", "== 'true'"), 'N11-RUNNERS-IF'),
    ('build-linux-x86_64: its own if', lambda d: d['jobs']['build-linux-x86_64'].__setitem__('if', "${{ needs.preflight.outputs.skip != 'true' }}"), 'N11-UNCHANGED'),
    ('image: not skipped for a nightly', lambda d: _sub_if(d['jobs']['image'], " && needs.preflight.outputs.channel != 'nightly'", ''), 'N14-IMAGE-IF'),
    ('image: runs when preflight was skipped', lambda d: _sub_if(d['jobs']['image'], " && needs.preflight.result == 'success'", ''), 'N14-IMAGE-IF'),
    ('image: always()', lambda d: d['jobs']['image'].__setitem__('if', '${{ always() }}'), 'N14-IMAGE-IF'),
    ('verify: runs for an unchanged schedule', lambda d: _sub_if(d['jobs']['verify'], " && needs.preflight.outputs.skip != 'true'", ''), 'N15-VERIFY-IF'),
    ('verify: runs when preflight was skipped', lambda d: _sub_if(d['jobs']['verify'], " && needs.preflight.result == 'success'", ''), 'N15-VERIFY-IF'),
    ('verify: the failure guard dropped', lambda d: _sub_if(d['jobs']['verify'], ' && !failure()', ''), 'N15-VERIFY-IF'),
    ('verify: the notes render runs for a nightly', lambda d: next(s for s in d['jobs']['verify']['steps'] if s.get('name') == 'release notes render').pop('if'), 'N15-NOTES-IF'),
    ('verify: the notes render skipped for a release', lambda d: next(s for s in d['jobs']['verify']['steps'] if s.get('name') == 'release notes render').__setitem__('if', "${{ needs.preflight.outputs.channel == 'nightly' }}"), 'N15-NOTES-IF'),
    ('publish-nightly: absent', lambda d: d['jobs'].pop('publish-nightly'), 'R03-JOBS'),
    ('publish-nightly: also needs image', lambda d: _pn(d).__setitem__('needs', ['preflight', 'verify', 'image']), 'N16-NEEDS'),
    ('publish-nightly: not gated on verify', lambda d: _pn(d).__setitem__('needs', ['preflight']), 'N16-NEEDS'),
    ('publish-nightly: the visibility test dropped', lambda d: _pn_if(d, NIGHTLY_OK + " && ", ''), 'N16-IF'),
    ('publish-nightly: the repository variable dropped', lambda d: _pn_if(d, " || vars.NIGHTLY_PRERELEASE == 'true'", ''), 'N16-IF'),
    ('publish-nightly: the private test dropped', lambda d: _pn_if(d, 'github.event.repository.private == true || ', ''), 'N16-IF'),
    ('publish-nightly: the variable read as truthy', lambda d: _pn_if(d, "vars.NIGHTLY_PRERELEASE == 'true'", 'vars.NIGHTLY_PRERELEASE'), 'N16-IF'),
    ('publish-nightly: not confirmed private', lambda d: _pn_if(d, 'private == true', 'private == false'), 'N16-IF'),
    ('publish-nightly: the main ref dropped', lambda d: _pn_if(d, "github.ref == 'refs/heads/main' && ", ''), 'N16-IF'),
    ('publish-nightly: the channel condition dropped', lambda d: _pn_if(d, " && needs.preflight.outputs.channel == 'nightly'", ''), 'N16-IF'),
    ('publish-nightly: the skip condition dropped', lambda d: _pn_if(d, " && needs.preflight.outputs.skip != 'true'", ''), 'N16-IF'),
    ('publish-nightly: the verify result dropped', lambda d: _pn_if(d, " && needs.verify.result == 'success'", ''), 'N16-IF'),
    ('publish-nightly: the preflight result dropped', lambda d: _pn_if(d, " && needs.preflight.result == 'success'", ''), 'N16-IF'),
    ('publish-nightly: an implicit success() instead of explicit results', lambda d: _pn(d).__setitem__('if', "${{ !cancelled() }}"), 'N16-IF'),
    ('publish-nightly: decided on the repository id', lambda d: _pn_if(d, 'github.event.repository.private == true', "github.repository_id == '42'"), 'N16-IF'),
    ('publish-nightly: a truthy visibility flag', lambda d: _pn_if(d, 'github.event.repository.private == true', 'github.event.repository.private'), 'N16-IF'),
    ('publish-nightly: an environment', lambda d: _pn(d).__setitem__('environment', 'release'), 'N16-ENV'),
    ('publish-nightly: a 30 minute timeout', lambda d: _pn(d).__setitem__('timeout-minutes', 30), 'N16-TIMEOUT'),
    ('publish-nightly: an attestation step', lambda d: _add_step(_pn(d), {'uses': 'actions/attest-build-provenance@a2bbfa25375fe432b6a289bc6b6cd05ecd0c4c32', 'with': {'subject-checksums': 'assets/checksums.txt'}}), 'N16-SCOPE'),
    ('publish-nightly: an image push', lambda d: _add_step(_pn(d), {'run': 'scripts/release/push-images.sh x'}), 'N16-SCOPE'),
    ('publish-nightly: an extra step', lambda d: _add_step(_pn(d), {'run': 'echo hi'}), 'N16-STEPS'),
    ('publish-nightly: the checkout keeps credentials', lambda d: _set_with(_pn(d), _is_ckout, 'persist-credentials', True), 'N16-CHECKOUT'),
    ('publish-nightly: a checkout of main', lambda d: _set_with(_pn(d), _is_ckout, 'ref', 'main'), 'N16-CHECKOUT'),
    ('publish-nightly: the wrong artifact', lambda d: _set_with(_pn(d), lambda x: str(x.get('uses', '')).startswith('actions/download-artifact@'), 'name', 'build-x86_64-unknown-linux-gnu'), 'N16-DOWNLOAD'),
    ('publish-nightly: the token from a secret', lambda d: _pn_step(d, _is_pn_run)['env'].__setitem__('GH_TOKEN', '${{ secrets.NIGHTLY_TOKEN }}'), 'N16-ENV-VARS'),
    ('publish-nightly: the sha from the event', lambda d: _pn_step(d, _is_pn_run)['env'].__setitem__('SHA', '${{ github.event.after }}'), 'N16-ENV-VARS'),
    ('build-hosted: the repository id in bracket spelling', lambda d: d['jobs']['build-hosted'].__setitem__('if', "${{ github['repository_id'] != '42' }}"), 'N20-REPO-ID'),
    ('build-hosted: the repository id in double-quoted bracket spelling', lambda d: d['jobs']['build-hosted'].__setitem__('if', '${{ github["repository_id"] != 42 }}'), 'N20-REPO-ID'),
    ('build-hosted: the repository id with spaces around the dots', lambda d: d['jobs']['build-hosted'].__setitem__('if', '${{ github . repository_id != 42 }}'), 'N20-REPO-ID'),
    ('build-hosted: the repository id in mixed case', lambda d: d['jobs']['build-hosted'].__setitem__('if', '${{ GitHub.Repository_Id != 42 }}'), 'N20-REPO-ID'),
    ('a workflow-level env reading the repository id', lambda d: d.__setitem__('env', {'RID': '${{ github.repository_id }}'}), 'N20-REPO-ID'),
    ('a workflow-level default reading the repository id', lambda d: d.__setitem__('defaults', {'run': {'working-directory': '${{ github.repository_id }}'}}), 'N20-REPO-ID'),
    ('build-hosted: a run reading $GITHUB_REPOSITORY_ID', lambda d: d['jobs']['build-hosted']['steps'].append({'run': 'test "$GITHUB_REPOSITORY_ID" != 42'}), 'N20-REPO-ID'),
    ('build-hosted: the repository id put back on its if', lambda d: d['jobs']['build-hosted'].__setitem__('if', "${{ github.repository_id != '42' }}"), 'N20-REPO-ID'),
    ('an upload-artifact retention from the repository id', lambda d: [x['with'].__setitem__('retention-days', "${{ github.repository_id == '42' && 1 || 7 }}") for x in steps(d['jobs']['runners']) if str(x.get('uses', '')).startswith('actions/upload-artifact@')], 'N20-REPO-ID'),
    ('publish-nightly: the version from the tag output', lambda d: _pn_step(d, _is_pn_run)['env'].__setitem__('VERSION', '${{ needs.preflight.outputs.tag }}'), 'N16-EXEC'),
    ('publish-nightly: the tag from the ref name', lambda d: _pn_step(d, _is_pn_run)['env'].__setitem__('TAG', '${{ github.ref_name }}'), 'N16-ENV-VARS'),
    ('publish-nightly: the --sha argument dropped', lambda d: _step_sub(_pn(d), _is_pn_run, ' --sha "$SHA"', ''), 'N16-CALL'),
    ('publish-nightly: the assets from elsewhere', lambda d: _step_sub(_pn(d), _is_pn_run, '--assets assets', '--assets .'), 'N16-CALL'),
    ('publish-nightly: a floating label', lambda d: _pn(d).__setitem__('runs-on', 'ubuntu-latest'), 'R05-RUNNER'),
    ('publish-nightly: a visibility-routed expression', lambda d: _pn(d).__setitem__('runs-on', ROUTED % 'arc-restact'), 'R05-RUNNER'),
    ('publish-nightly: a self-hosted label', lambda d: _pn(d).__setitem__('runs-on', 'self-hosted'), 'R05-RUNNER'),
    ('publish-nightly: a runner-refusal step added', lambda d: _pn(d)['steps'].insert(0, copy.deepcopy(REFUSAL_STEP)), 'R06-NOGUARD'),
    ('publish-nightly: id-token', lambda d: _pn(d)['permissions'].__setitem__('id-token', 'write'), 'R09-PRIV'),
    ('publish-nightly: contents read only', lambda d: _pn(d)['permissions'].__setitem__('contents', 'read'), 'R09-PRIV'),
    ('publish-nightly: no permissions block', lambda d: _pn(d).pop('permissions'), 'R09-PRIV'),
    ('publish-nightly: packages write', lambda d: _pn(d)['permissions'].__setitem__('packages', 'write'), 'R09-PRIV'),
    ('verify: contents write', lambda d: d['jobs']['verify'].__setitem__('permissions', {'contents': 'write'}), 'R09-PRIV'),
    ('preflight: contents write', lambda d: d['jobs']['preflight'].__setitem__('permissions', {'contents': 'write'}), 'R09-PRIV'),
]

# Real file only: the fixture's publish job is a sketch.
FROZEN_MUTANTS = [
    ('publish: a different timeout', lambda d: d['jobs']['publish'].__setitem__('timeout-minutes', 31), 'N17-PUBLISH-FROZEN'),
    ('publish: an extra condition', lambda d: _pub_if(d, lambda c: c + ' && true'), 'N17-PUBLISH-FROZEN'),
    ('publish: a step dropped', lambda d: d['jobs']['publish']['steps'].pop(), 'N17-PUBLISH-FROZEN'),
    ('publish: a new permission', lambda d: d['jobs']['publish']['permissions'].__setitem__('actions', 'read'), 'N17-PUBLISH-FROZEN'),
]


def _pf_mut(d, inline=False, **kw):
    st = _pf_step(d['jobs']['preflight'])
    if st is None:
        return False
    st['env'] = dict(PF_ENV)
    st['run'] = _pf_run(**kw)
    if inline:
        st['run'] = st['run'].replace('"$CHANNEL"', '"${{ inputs.channel }}"')


CHECKS = {'release': check_release, 'docker': check_docker, 'action': check_action}


def run(kind, path):
    t, d = load(path)
    return CHECKS[kind](t, d)


# (kind, name, old, new, rule that must report). `old` must occur once, so fixture drift fails loudly.
MUTANTS = [
    ('release', 'a pull_request trigger', "workflow_dispatch:\n    inputs:", "pull_request:\n  workflow_dispatch:\n    inputs:", 'R01-TRIGGERS'),
    ('release', 'a branch push trigger', "tags: ['v*']", "branches: [main]", 'R01-TRIGGERS'),
    ('release', 'no schedule trigger', "  schedule:\n    - cron: '23 6 * * 1'\n", "", 'R01-TRIGGERS'),
    ('release', 'a second schedule entry', "    - cron: '23 6 * * 1'\n", "    - cron: '23 6 * * 1'\n    - cron: '0 0 * * *'\n", 'R01-TRIGGERS'),
    ('release', 'a daily schedule', "'23 6 * * 1'", "'23 6 * * *'", 'R01-TRIGGERS'),
    ('release', 'a schedule cron split over lines', "    - cron: '23 6 * * 1'\n", "    - cron: >-\n        23 6 * * 1\n", 'R01-TRIGGERS'),
    ('release', 'a third channel option', "          - nightly\n        default", "          - nightly\n          - release\n        default", 'R01-TRIGGERS'),
    ('release', 'a channel that defaults to nightly', "        default: dry-run\n", "        default: nightly\n", 'R01-TRIGGERS'),
    ('release', 'a free-text channel', "        type: choice\n", "        type: string\n", 'R01-TRIGGERS'),
    ('release', 'a required version input', "        required: false\n", "        required: true\n", 'R01-TRIGGERS'),
    ('release', 'no channel input', "      channel:\n        description: dry-run rehearses a release without publishing, nightly publishes a prerelease of main\n        type: choice\n        options:\n          - dry-run\n          - nightly\n        default: dry-run\n", "", 'R01-TRIGGERS'),
    ('release', 'publish-nightly granted id-token', "    timeout-minutes: 15\n    permissions:\n      contents: write\n", "    timeout-minutes: 15\n    permissions:\n      contents: write\n      id-token: write\n", 'R09-PRIV'),
    ('release', 'publish-nightly without write access', "    timeout-minutes: 15\n    permissions:\n      contents: write\n", "    timeout-minutes: 15\n    permissions:\n      contents: read\n", 'R09-PRIV'),
    ('release', 'verify granted contents write', "  verify:\n    needs: preflight\n", "  verify:\n    permissions:\n      contents: write\n    needs: preflight\n", 'R09-PRIV'),
    ('release', 'write-all top-level permissions', "permissions:\n  contents: read\n\njobs:", "permissions: write-all\n\njobs:", 'R-PERMS'),
    ('release', 'verify drops its preflight dependency', "  verify:\n    needs: preflight\n", "  verify:\n", 'R04-PREFLIGHT'),
    ('release', 'the image job on a floating label', "  image:\n    needs: [preflight, runners]\n    if: ${{ !cancelled() && !failure() && needs.preflight.result == 'success' && needs.preflight.outputs.channel != 'nightly' }}\n    runs-on: ubuntu-26.04", "  image:\n    needs: [preflight, runners]\n    if: ${{ !cancelled() && !failure() && needs.preflight.result == 'success' && needs.preflight.outputs.channel != 'nightly' }}\n    runs-on: ubuntu-latest", 'R05-RUNNER'),
    ('release', 'runners back on the routed expression', "  runners:\n    needs: preflight\n    if: ${{ needs.preflight.outputs.skip != 'true' }}\n    runs-on: ubuntu-26.04", "  runners:\n    needs: preflight\n    if: ${{ needs.preflight.outputs.skip != 'true' }}\n    runs-on: ${{ github.event.repository.private == true && 'arc-restact' || 'ubuntu-latest' }}", 'R05-RUNNER'),
    ('release', 'a runner-refusal step added to runners', "  runners:\n    needs: preflight\n    if: ${{ needs.preflight.outputs.skip != 'true' }}\n    runs-on: ubuntu-26.04\n    timeout-minutes: 60\n    steps:\n", "  runners:\n    needs: preflight\n    if: ${{ needs.preflight.outputs.skip != 'true' }}\n    runs-on: ubuntu-26.04\n    timeout-minutes: 60\n    steps:\n      - name: refuse a non-hosted runner unless the repository is private\n        if: ${{ runner.environment != 'github-hosted' }}\n        run: exit 1\n", 'R06-NOGUARD'),
    ('release', 'a self-hosted label in the hosted matrix', "- os: macos-15", "- os: arc-restact", 'R07-HOSTED'),
    ('release', 'build-hosted without the private skip', "    if: ${{ github.event.repository.private != true && needs.preflight.outputs.channel != 'nightly' }}\n", "", 'R07-HOSTED'),
    ('release', 'publish on the routed pool', "    runs-on: ubuntu-26.04\n    environment: release", "    runs-on: ${{ github.event.repository.private == true && 'arc-restact' || 'ubuntu-latest' }}\n    environment: release", 'R08-PUBLISH'),
    ('release', 'publish on a floating label', "    runs-on: ubuntu-26.04\n    environment: release", "    runs-on: ubuntu-latest\n    environment: release", 'R08-PUBLISH'),
    ('release', 'a floating label in the hosted matrix', "- os: macos-15", "- os: macos-latest", 'R07-HOSTED'),
    ('release', 'publish without the release environment', "    environment: release\n", "", 'R08-PUBLISH'),
    ('release', 'publish that also runs on dispatch', "github.event_name == 'push' && ", "", 'R08-PUBLISH'),
    ('release', 'publish that ignores a private repository', " && " + CONFIRMED_PUBLIC + " && !cancelled()", " && !cancelled()", 'R08-PUBLISH'),
    ('release', 'publish that runs on a private repository', CONFIRMED_PUBLIC + " && !cancelled()", "toJSON(github.event.repository.private) == 'true' && !cancelled()", 'R08-PUBLISH'),
    ('release', 'publish that runs when visibility is unknown', CONFIRMED_PUBLIC + " && !cancelled()", "github.event.repository.private != true && !cancelled()", 'R08-PUBLISH'),
    ('release', 'publish that treats a missing field as public', CONFIRMED_PUBLIC + " && !cancelled()", "github.event.repository.private == false && !cancelled()", 'R08-PUBLISH'),
    ('release', 'id-token granted to a build job', "  build-hosted:\n    needs: [preflight, runners]\n", "  build-hosted:\n    permissions:\n      id-token: write\n    needs: [preflight, runners]\n", 'R09-PRIV'),
    ('release', 'a cache in a build', "      - run: scripts/release/build-runners.sh\n", "      - uses: actions/cache@8d9e4a1c5b7f3a2d6e0c9b8a7f6e5d4c3b2a1f0e # v4\n        with:\n          path: target\n          key: k\n      - run: scripts/release/build-runners.sh\n", 'R-BANNED'),
    ('release', 'a QEMU step', "      - uses: docker/setup-buildx-action", "      - uses: docker/setup-qemu-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f # v3\n      - uses: docker/setup-buildx-action", 'R-BANNED'),
    ('release', 'an action pinned to a tag', "uses: actions/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c # v8.0.1\n      - name: create the draft release", "uses: actions/download-artifact@v8\n      - name: create the draft release", 'R-PIN'),
    ('release', 'a release published without a draft', "gh release create \"$TAG\" --draft --title", "gh release create \"$TAG\" --title", 'R13-DRAFT'),
    ('release', 'undraft before upload', "          gh release upload \"$TAG\" dist/*.tar.gz checksums.txt\n", "          gh release edit \"$TAG\" --draft=false\n          gh release upload \"$TAG\" dist/*.tar.gz checksums.txt\n", 'R13-DRAFT'),
    ('release', 'no subject-checksums attestation', "          subject-checksums: checksums.txt\n", "          subject-path: dist/x\n", 'R14-ATTEST'),
    ('release', 'an unguarded image push', "        if: ${{ vars.PUBLISH_APPROVED == 'true' }}\n", "", 'R15-PUSH'),
    ('release', 'skopeo from the runner PATH', "docker run --rm -v \"$PWD:/w\" quay.io/skopeo/stable@sha256:1111111111111111111111111111111111111111111111111111111111111111 copy", "skopeo copy", 'R21-SKOPEO'),
    ('release', 'an artifact kept for the default 90 days', "          name: runners\n          path: dist/runners\n          retention-days: ${{ github.event.repository.private == true && 1 || 7 }}\n", "          name: runners\n          path: dist/runners\n", 'R16-RETENTION'),
    ('release', 'an artifact kept for one day', "          name: runners\n          path: dist/runners\n          retention-days: ${{ github.event.repository.private == true && 1 || 7 }}\n", "          name: runners\n          path: dist/runners\n          retention-days: 1\n", 'R16-RETENTION'),
    ('release', 'hosted build not using the composite action', "      - uses: ./.github/actions/release-build\n        with:\n          target: ${{ matrix.target }}\n", "      - run: cargo build --release\n", 'R17-BUILD'),
    ('release', 'a workflow input interpolated into a shell', "scripts/release/preflight.sh --dispatch-version \"$DISPATCH_VERSION\"", "scripts/release/preflight.sh --dispatch-version ${{ inputs.version }}", 'R18-INJECTION'),
    ('release', 'the tag name interpolated into a shell', "gh release edit \"$TAG\" --draft=false", "gh release edit ${{ github.ref_name }} --draft=false", 'R18-INJECTION'),
    ('release', 'verify without the pins updater', "      - run: plugins/tools/update-restact-pins.sh --checksums-file checksums.txt --dry-run\n", "", 'R19-VERIFY'),
    ('release', 'an image build without a reproducible timestamp', "dest=a-$flavour.tar,rewrite-timestamp=true", "dest=a-$flavour.tar", 'R20-IMAGE'),
    ('release', 'an image job that skips the release structure check', "      - run: scripts/ci/image-structure.sh --release restactd:release-slim\n", "", 'R20-IMAGE'),
    ('docker', 'a tag trigger', "on:\n  workflow_dispatch:", "on:\n  push:\n    tags: ['v*']\n  workflow_dispatch:", 'D01-TRIGGER'),
    ('docker', 'a registry login and push', "      - run: docker build", "      - uses: docker/login-action@8d2750c68a42422c14e847fe6c8ac0403b4cbd6f # v3\n      - run: docker build", 'D03-NOPUSH'),
    ('docker', 'the -pg variant', "restactd-check:default .", "restactd-check:default . && docker build -t restactd-check:pg --build-arg WITH_PG=1 -pg .", 'D03-NOPUSH'),
    ('docker', 'a floating label', "runs-on: ubuntu-26.04", "runs-on: ubuntu-latest", 'D05-RUNNER'),
    ('docker', 'a visibility-routed expression', "runs-on: ubuntu-26.04", "runs-on: ${{ github.event.repository.private == true && 'arc-restact' || 'ubuntu-latest' }}", 'D05-RUNNER'),
    ('docker', 'a runner-refusal step added', "    steps:\n", "    steps:\n      - name: refuse a non-hosted runner unless the repository is private\n        if: ${{ runner.environment != 'github-hosted' }}\n        run: exit 1\n", 'D06-NOGUARD'),
    ('docker', 'a missing boot smoke', "      - run: scripts/ci/image-boot-smoke.sh restactd-check:default\n", "", 'D06-CHECKS'),
    ('action', 'a non-composite action', "using: composite", "using: node20", 'A01-COMPOSITE'),
    ('action', 'an input interpolated into a shell', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh ${{ inputs.target }} \"$VERSION\"", 'A02-INJECTION'),
    ('action', 'the version not passed to the build script', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh \"$TARGET\"", 'A01-COMPOSITE'),
    ('action', 'the cargo work dir left under $HOME', "RESTACT_RELEASE_WORK: ${{ runner.temp }}/release-work", "RESTACT_RELEASE_WORK: ~/.cache/release-work", 'A07-WORKDIR'),
    ('action', 'a script that does not exist', "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\"", "run: scripts/release/build-target.sh \"$TARGET\" \"$VERSION\" && scripts/release/no-such-script.sh", 'A05-SCRIPTS'),
]

def _notices_runs(job):
    return '\n'.join(runs(job))


def _set_step_env(job, needle, env):
    for st in job['steps']:
        if needle in st.get('run', ''):
            st['env'] = env
            return True
    return False


def _drop_step(job, pred):
    n = len(job['steps'])
    job['steps'] = [st for st in job['steps'] if not pred(st)]
    return len(job['steps']) != n


def _set_with_tool(job, tool):
    for st in job['steps']:
        if str(st.get('uses', '')).startswith('taiki-e/install-action@'):
            st['with'] = {'tool': tool}
            return True
    return False


def _move_install_last(job):
    for i, st in enumerate(job['steps']):
        if str(st.get('uses', '')).startswith('taiki-e/install-action@'):
            job['steps'].append(job['steps'].pop(i))
            return True
    return False


def check_notices_wiring(d):
    """Third-party notices: verify packs with --notices release/notices, the runners job regenerates and diffs,
    each build leg checks its graph, and the PR gate (ci.yml supply-chain) checks the licence fingerprint."""
    out = []
    jobs = d['jobs']
    pk = [r for r in runs(jobs['verify']) if '--product restactd-runners' in r]
    if not pk or not all('--notices release/notices' in r for r in pk):
        out.append('N30-VERIFY-NOTICES verify must pass --notices release/notices to package.sh --product restactd-runners')
    if 'make notices-verify' not in _notices_runs(jobs['runners']):
        out.append('N31-RUNNERS-VERIFY the runners job must run make notices-verify')
    action = os.path.join(ROOT, REAL['action'])
    arun = ''
    if os.path.isfile(action):
        arun = '\n'.join(s.get('run', '') for s in yaml.safe_load(open(action))['runs']['steps'])
    for leg in ('build-linux-x86_64', 'build-hosted'):
        txt = _notices_runs(jobs[leg]) + (arun if './.github/actions/release-build' in uses(jobs[leg]) else '')
        if 'make notices-graph-check' not in txt:
            out.append(f'N32-LEG-GRAPH {leg} must run make notices-graph-check')
    # The graph checked is the leg's own target, not another one.
    gx = [s for s in steps(jobs['build-linux-x86_64']) if 'make notices-graph-check' in s.get('run', '')]
    if gx and not all('TARGET=x86_64-unknown-linux-gnu' in s['run'] for s in gx):
        out.append('N32-LEG-GRAPH build-linux-x86_64 must check TARGET=x86_64-unknown-linux-gnu')
    gh = [s for s in steps(jobs['build-hosted']) if 'make notices-graph-check' in s.get('run', '')]
    if gh and not all('TARGET="$TARGET"' in s['run'] and (s.get('env') or {}).get('TARGET') == '${{ matrix.target }}' for s in gh):
        out.append('N32-LEG-GRAPH build-hosted must check its own matrix target (env TARGET: ${{ matrix.target }}, make notices-graph-check TARGET="$TARGET")')
    # The runners job installs cargo-about at the mise.toml version before it regenerates.
    m = re.search(r'(?m)^"github:EmbarkStudios/cargo-about"\s*=\s*"([^"]+)"', open(os.path.join(ROOT, 'mise.toml')).read())
    pin = m.group(1) if m else '?'
    rs = steps(jobs['runners'])
    vi = [i for i, s in enumerate(rs) if 'make notices-verify' in s.get('run', '')]
    ii = [i for i, s in enumerate(rs) if str(s.get('uses', '')).startswith('taiki-e/install-action@')
          and (s.get('with') or {}).get('tool') == 'cargo-about@' + pin]
    if not vi or not ii or min(ii) > vi[0]:
        out.append(f'N34-RUNNERS-CARGO-ABOUT the runners job must install cargo-about@{pin} (the mise.toml pin, taiki-e/install-action) before make notices-verify')
    return out


def check_notices_ci():
    out = []
    p = os.path.join(ROOT, '.github/workflows/ci.yml')
    j = yaml.safe_load(open(p))['jobs'].get('supply-chain')
    if not j or 'make notices-fingerprint-check' not in _notices_runs(j):
        out.append('N33-CI-FINGERPRINT ci.yml supply-chain job must run make notices-fingerprint-check')
    return out


NOTICES_MUTANTS = [
    ('verify: --notices dropped', lambda d: _sub_runs(d['jobs']['verify'], ' --notices release/notices', ''), 'N30-VERIFY-NOTICES'),
    ('verify: a different notices dir', lambda d: _sub_runs(d['jobs']['verify'], '--notices release/notices', '--notices nowhere'), 'N30-VERIFY-NOTICES'),
    ('runners: notices-verify dropped', lambda d: _sub_runs(d['jobs']['runners'], 'make notices-verify', 'true'), 'N31-RUNNERS-VERIFY'),
    ('build-linux-x86_64: graph check dropped', lambda d: _sub_runs(d['jobs']['build-linux-x86_64'], 'make notices-graph-check', 'true'), 'N32-LEG-GRAPH'),
    ('build-hosted: graph check dropped', lambda d: _sub_runs(d['jobs']['build-hosted'], 'make notices-graph-check', 'true'), 'N32-LEG-GRAPH'),
    ('build-linux-x86_64: another target\'s graph', lambda d: _sub_runs(d['jobs']['build-linux-x86_64'], 'TARGET=x86_64-unknown-linux-gnu', 'TARGET=aarch64-unknown-linux-gnu'), 'N32-LEG-GRAPH'),
    ('build-hosted: a fixed target instead of the matrix one', lambda d: _set_step_env(d['jobs']['build-hosted'], 'make notices-graph-check', {'TARGET': 'aarch64-apple-darwin'}), 'N32-LEG-GRAPH'),
    ('runners: cargo-about install dropped', lambda d: _drop_step(d['jobs']['runners'], lambda s: str(s.get('uses', '')).startswith('taiki-e/install-action@')), 'N34-RUNNERS-CARGO-ABOUT'),
    ('runners: cargo-about at another version', lambda d: _set_with_tool(d['jobs']['runners'], 'cargo-about@0.0.1'), 'N34-RUNNERS-CARGO-ABOUT'),
    ('runners: cargo-about installed after the verify', lambda d: _move_install_last(d['jobs']['runners']), 'N34-RUNNERS-CARGO-ABOUT'),
]


GOOD = {'release': 'release.good.yml', 'docker': 'docker.good.yml', 'action': 'action.good.yml'}
REAL = {'release': '.github/workflows/release.yml', 'docker': '.github/workflows/docker.yml',
        'action': '.github/actions/release-build/action.yml'}


# ---- nightly prereleases from a public repository (restact/restactd#2139) ------------------------------
# Written first, red until release.yml changed. The nightly path is allowed when the repository is private OR the
# repository variable NIGHTLY_PRERELEASE is 'true'; the nightly SHAPE (x86_64 only: no build-hosted, docs, pins
# check or three-target checksums) is keyed on the preflight channel, not on privacy. Conditions are EVALUATED
# (a small GitHub-expression evaluator), the preflight step and the checksums step are EXECUTED against stubs,
# so the cases pin behaviour and not the spelling of an expression. The older exact-spelling rules (N02, N16-IF,
# R23, R39, R48, R50-DOCS-IF, R50-DOCS-VERIFY-IF and the good fixture) were updated to the public-nightly
# spellings and are kept beside these, which pin the behaviour.

_GH_TOK = re.compile(r"\s*(?:(\d+(?:\.\d+)?)|'((?:[^']|'')*)'|([A-Za-z_][\w.\-]*)|(==|!=|&&|\|\||[()!,]))")


def _gh_tokens(s):
    pos, out = 0, []
    s = s.strip()
    while pos < len(s):
        m = _GH_TOK.match(s, pos)
        if not m:
            raise ValueError(f'cannot tokenize {s[pos:pos + 20]!r} in {s!r}')
        num, string, ident, op = m.groups()
        out.append(('n', float(num)) if num else ('s', string.replace("''", "'")) if string is not None else ('i', ident) if ident else ('o', op))
        pos = m.end()
    return out


def _gh_num(v):
    if v is None:
        return 0.0
    if isinstance(v, bool):
        return 1.0 if v else 0.0
    if isinstance(v, (int, float)):
        return float(v)
    if v.strip() == '':
        return 0.0
    try:
        return float(v)
    except ValueError:
        return float('nan')


def _gh_truthy(v):
    return not (v is None or v is False or v == '' or (isinstance(v, (int, float)) and not isinstance(v, bool) and (v == 0 or v != v)))


def _gh_eq(a, b):
    if type(a) is type(b) or (a is None and b is None):
        return a.lower() == b.lower() if isinstance(a, str) else a == b
    return _gh_num(a) == _gh_num(b)


def _gh_json(v):
    return 'null' if v is None else 'true' if v is True else 'false' if v is False else json.dumps(v)


def gh_eval(expr, ctx):
    """Evaluate a GitHub Actions expression: == != && || ! ( ), literals, context lookups, toJSON, startsWith and the status
    functions (cancelled, failure, success, always). Loose equality as GitHub does it (null, false and '' coerce to 0)."""
    toks = _gh_tokens(expr)
    i = [0]

    def peek():
        return toks[i[0]] if i[0] < len(toks) else (None, None)

    def take():
        i[0] += 1
        return toks[i[0] - 1]

    def p_or():
        v = p_and()
        while peek() == ('o', '||'):
            take()
            r = p_and()
            v = v if _gh_truthy(v) else r
        return v

    def p_and():
        v = p_eq()
        while peek() == ('o', '&&'):
            take()
            r = p_eq()
            v = r if _gh_truthy(v) else v
        return v

    def p_eq():
        v = p_un()
        while peek() in (('o', '=='), ('o', '!=')):
            op = take()[1]
            r = p_un()
            v = _gh_eq(v, r) if op == '==' else not _gh_eq(v, r)
        return v

    def p_un():
        if peek() == ('o', '!'):
            take()
            return not _gh_truthy(p_un())
        return p_pri()

    def p_pri():
        k, v = take()
        if (k, v) == ('o', '('):
            r = p_or()
            assert take() == ('o', ')')
            return r
        if k in ('n', 's'):
            return v
        if k != 'i':
            raise ValueError(f'unexpected {v!r} in {expr!r}')
        if peek() == ('o', '('):
            take()
            args = []
            while peek() != ('o', ')'):
                args.append(p_or())
                if peek() == ('o', ','):
                    take()
            take()
            f = v.lower()
            if f == 'cancelled' or f == 'failure':
                return False
            if f in ('success', 'always'):
                return True
            if f == 'tojson':
                return _gh_json(args[0])
            if f == 'startswith':
                return isinstance(args[0], str) and args[0].lower().startswith(str(args[1]).lower())
            raise ValueError(f'unknown function {v} in {expr!r}')
        if v in ('true', 'false', 'null'):
            return {'true': True, 'false': False, 'null': None}[v]
        cur = ctx
        for part in v.split('.'):
            cur = cur.get(part) if isinstance(cur, dict) else None
        return cur

    r = p_or()
    if i[0] != len(toks):
        raise ValueError(f'trailing tokens in {expr!r}')
    return r


def gh_cond(value, ctx):
    """A job or step if: (with or without the wrapper) as a boolean. A missing if: runs."""
    if value is None:
        return True
    s = str(value).strip()
    m = re.fullmatch(r'\$\{\{(.*)\}\}', s, re.S)
    return _gh_truthy(gh_eval(m.group(1) if m else s, ctx))


def gh_subst(value, ctx):
    """An env value with every expression evaluated: true and false as text, null as the empty string."""
    def one(m):
        v = gh_eval(m.group(1), ctx)
        return '' if v is None else 'true' if v is True else 'false' if v is False else str(v)
    return re.sub(r'\$\{\{(.*?)\}\}', one, str(value))


def gh_ctx(event='workflow_dispatch', private=False, var='', channel='dry-run', skip='false', ref='refs/heads/main',
           repo='restact/restactd', ref_name='main', chan_input='', version='0.1.0-dev', pre='success', ver='success'):
    return {'github': {'event_name': event, 'ref': ref, 'ref_name': ref_name, 'repository': repo, 'sha': 'a' * 40,
                       'token': 'tok', 'event': {'repository': {'private': private}}},
            'vars': {'NIGHTLY_PRERELEASE': var},
            'inputs': {'channel': chan_input, 'version': version},
            'needs': {'preflight': {'result': pre, 'outputs': {'channel': channel, 'skip': skip, 'version': '0.0.0-nightly.20261112',
                                                              'tag': 'nightly-20261112', 'prerelease': 'true'}},
                      'verify': {'result': ver}}}


def _is_checksums_step(x):
    return 'checksums.sh' in x.get('run', '')


def _exec_checksums_step(d, ctx):
    """Run the real pack-and-checksums step of verify against stubs; the argv checksums.sh got, or an error string."""
    import subprocess
    st = next((x for x in steps(d['jobs']['verify']) if _is_checksums_step(x)), None)
    if st is None:
        return 'verify has no step that runs checksums.sh'
    with tempfile.TemporaryDirectory(prefix='wst-ck-') as tmp:
        for n, body in (('package.sh', ''), ('checksums.sh', 'for a in "$@"; do if [ -d "$a" ]; then echo x > "$a/checksums.txt"; fi; done\n')):
            fp = os.path.join(tmp, 'scripts', 'release', n)
            os.makedirs(os.path.dirname(fp), exist_ok=True)
            open(fp, 'w').write('#!/usr/bin/env bash\nif [ "$(basename "$0")" = checksums.sh ]; then echo "$*" >> "$STUB_LOG"; fi\n' + body + 'exit 0\n')
            os.chmod(fp, 0o755)
        os.makedirs(os.path.join(tmp, 'bin'))
        open(os.path.join(tmp, 'bin', 'git'), 'w').write('#!/usr/bin/env bash\necho 1700000000\n')
        os.chmod(os.path.join(tmp, 'bin', 'git'), 0o755)
        os.makedirs(os.path.join(tmp, 'assets'))
        logf = os.path.join(tmp, 'log')
        env = {'PATH': os.path.join(tmp, 'bin') + os.pathsep + os.environ['PATH'], 'HOME': tmp, 'STUB_LOG': logf, 'RUNNER_TEMP': tmp}
        for k, v in (st.get('env') or {}).items():
            env[k] = gh_subst(v, ctx)
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', st['run']], cwd=tmp, env=env, capture_output=True, text=True)
        if r.returncode != 0:
            return f'the step failed (exit {r.returncode}): {(r.stderr or r.stdout).strip()[:160]}'
        log = open(logf).read().strip().split('\n') if os.path.exists(logf) else []
        return log


def _pf_case_public(d, event, channel='', private=False, var='', ref='refs/heads/main', tag='v0.1.0', version='0.1.0-dev', skip=False):
    """_pf_case with the repository variable and the expression evaluator: (rc, text, GITHUB_OUTPUT, [argv lines])."""
    import subprocess
    st = _pf_step(d['jobs']['preflight'])
    ctx = gh_ctx(event=event, private=private, var=var, ref=ref, ref_name=tag, chan_input=channel, version=version)
    with tempfile.TemporaryDirectory(prefix='wst-pfp-') as tmp:
        fp = os.path.join(tmp, 'scripts', 'release', 'preflight.sh')
        os.makedirs(os.path.dirname(fp))
        open(fp, 'w').write(PF_STUB)
        os.chmod(fp, 0o755)
        outf, logf = os.path.join(tmp, 'out'), os.path.join(tmp, 'log')
        env = {'PATH': os.environ['PATH'], 'HOME': tmp, 'GITHUB_OUTPUT': outf, 'STUB_LOG': logf,
               'GITHUB_EVENT_NAME': event, 'GITHUB_REF_NAME': tag, 'GITHUB_REF': ref}
        if skip:
            env['STUB_SKIP'] = '1'
        for k, v in (st.get('env') or {}).items():
            env[k] = gh_subst(v, ctx)
        r = subprocess.run(['bash', '--noprofile', '--norc', '-eo', 'pipefail', '-c', st['run']], cwd=tmp, env=env, capture_output=True, text=True)
        rd_ = lambda f: open(f).read() if os.path.exists(f) else ''
        return r.returncode, r.stdout + r.stderr, rd_(outf), [l for l in rd_(logf).split('\n') if l]


PRIVATE_ONLY = "${{ github.event.repository.private != true }}"


def private_only_reverts():
    """[(name, fn(d) -> bool)]: each puts back one of origin/main's private-only spellings (restact/restactd#2139)."""
    def set_if(job, pred, val):
        def f(d):
            for x in ([d['jobs'][job]] if pred is None else steps(d['jobs'][job])):
                if pred is None or pred(x):
                    x['if'] = val
                    return True
            return False
        return f

    def sub_run(job, pred, old, new):
        def f(d):
            return bool(_step_sub(d['jobs'][job], pred, old, new))
        return f
    is_docs_sha = lambda x: 'restactd-docs-v' in x.get('run', '') and 'sha256sum' in x.get('run', '')
    return [
        ('the preflight job if on private only', set_if('preflight', None, "${{ github.event_name != 'schedule' || github.event.repository.private == true }}")),
        ('the preflight step refusing unless private', sub_run('preflight', lambda x: 'preflight.sh' in x.get('run', ''), 'if [ "$PRIVATE" != true ] && [ "${NIGHTLY_PRERELEASE,,}" != true ]; then', 'if [ "$PRIVATE" != true ]; then')),
        ('publish-nightly on private only', lambda d: bool(d['jobs']['publish-nightly'].update({'if': d['jobs']['publish-nightly']['if'].replace(
            "(github.event.repository.private == true || vars.NIGHTLY_PRERELEASE == 'true')", 'github.event.repository.private == true')}) or True)),
        ('build-hosted skipped for private only', set_if('build-hosted', None, PRIVATE_ONLY)),
        ('docs skipped for private only', set_if('docs', None, PRIVATE_ONLY)),
        ('the docs .sha256 step skipped for private only', set_if('verify', is_docs_sha, PRIVATE_ONLY)),
        ('the pins step skipped for private only', set_if('verify', _is_pins, PRIVATE_ONLY)),
        ('checksums.sh --x86-only for private only', sub_run('verify', _is_xonly, ' || [ "$CHANNEL" = nightly ]', '')),
    ]


def public_nightly_cases(d):
    """[(description, None | why not)] for the public-nightly design. Every case reads the file it is given."""
    res = []
    jobs = d['jobs']

    def case(desc, why):
        res.append((desc, why))

    def cond_case(desc, value, ctx, want):
        try:
            got = gh_cond(value, ctx)
        except Exception as e:   # an expression this evaluator cannot read is a failure of the file, not of the test
            case(desc, f'the condition {value!r} cannot be evaluated: {e}')
            return
        case(desc, None if got == want else f'{"runs" if got else "skips"} but must {"run" if want else "skip"}; if: {norm(value) if value else "(none)"}')

    # 1. preflight's job if, for schedule: private OR the variable.
    pif = jobs['preflight'].get('if')
    for ev, priv, var, want, why in (
            ('schedule', True, '', True, 'a private schedule runs (unchanged)'),
            ('schedule', False, 'true', True, 'a public schedule with NIGHTLY_PRERELEASE=true runs'),
            ('schedule', False, 'True', True, 'a public schedule with NIGHTLY_PRERELEASE=True runs (expression comparison ignores case)'),
            ('schedule', False, 'TRUE', True, 'a public schedule with NIGHTLY_PRERELEASE=TRUE runs (expression comparison ignores case)'),
            ('schedule', False, '', False, 'a public schedule with the variable unset does nothing'),
            ('schedule', False, 'false', False, 'a public schedule with NIGHTLY_PRERELEASE=false does nothing'),
            ('schedule', False, 'yes', False, 'a public schedule with NIGHTLY_PRERELEASE=yes does nothing (only true counts)'),
            ('schedule', None, '', False, 'a schedule with an unknown visibility and no variable does nothing'),
            ('workflow_dispatch', False, '', True, 'a public dispatch still reaches the step (unchanged)'),
            ('push', False, '', True, 'a public tag push still reaches the step (unchanged)')):
        cond_case(f'P01 preflight if: {why}', pif, gh_ctx(event=ev, private=priv, var=var), want)

    # 1b. preflight's nightly branch, executed.
    st = _pf_step(jobs['preflight'])
    if st is None or 'vars.NIGHTLY_PRERELEASE' not in ' '.join(str(v) for v in (st.get('env') or {}).values()):
        case('P02 preflight step: the repository variable reaches the step through env:', 'no env: value reads vars.NIGHTLY_PRERELEASE (never inline in run:)')
    else:
        case('P02 preflight step: the repository variable reaches the step through env:', None)
    if st is not None:
        toks = lambda line: line.split()

        def ran_nightly(rc, text, o, log, extra=()):
            if rc != 0:
                return f'exit {rc}: {text.strip()[:140]}'
            if len(log) != 1 or '--nightly' not in toks(log[0]) or any(w not in toks(log[0]) for w in extra):
                return f'preflight.sh must be called once with --nightly {" ".join(extra)}, got {log}'
            ch = [l for l in o.split('\n') if l.startswith('channel=')]
            return None if ch == ['channel=nightly'] else f'GITHUB_OUTPUT must hold exactly one channel=nightly line, got {ch}'

        def refused(rc, text, o, log):
            if rc == 0:
                return 'a nightly in a public repository without the variable must fail the step'
            if '::error::' not in text:
                return f'the refusal must be an ::error::, got {text.strip()[:140]!r}'
            if log:
                return f'preflight.sh must not run before the refusal, got {log}'
            if [l for l in o.split('\n') if l.startswith('channel=')]:
                return 'no channel line may be written on a refusal'
            return None

        def other(want_flag, want_chan, absent):
            def f(rc, text, o, log):
                if rc != 0:
                    return f'exit {rc}: {text.strip()[:140]}'
                if len(log) != 1 or want_flag not in toks(log[0]) or absent in toks(log[0]):
                    return f'preflight.sh must be called once with {want_flag} and without {absent}, got {log}'
                ch = [l for l in o.split('\n') if l.startswith('channel=')]
                return None if ch == [f'channel={want_chan}'] else f'GITHUB_OUTPUT must hold exactly one channel={want_chan} line, got {ch}'
            return f
        for desc, c, chk in (
                ('P03 a public schedule with NIGHTLY_PRERELEASE=true builds the nightly (--nightly --skip-unchanged)', _pf_case_public(d, 'schedule', private=False, var='true'),
                 lambda *a: ran_nightly(*a, extra=('--skip-unchanged', '--ref'))),
                ('P03 a public channel=nightly dispatch with NIGHTLY_PRERELEASE=true builds the nightly', _pf_case_public(d, 'workflow_dispatch', channel='nightly', private=False, var='true'),
                 lambda *a: ran_nightly(*a, extra=('--ref',))),
                ('P03 a public schedule with NIGHTLY_PRERELEASE=True builds the nightly (the shell check agrees with the expressions)', _pf_case_public(d, 'schedule', private=False, var='True'),
                 lambda *a: ran_nightly(*a, extra=('--skip-unchanged', '--ref'))),
                ('P03 a public channel=nightly dispatch with NIGHTLY_PRERELEASE=TRUE builds the nightly', _pf_case_public(d, 'workflow_dispatch', channel='nightly', private=False, var='TRUE'),
                 lambda *a: ran_nightly(*a, extra=('--ref',))),
                ('P03 a public schedule without the variable is refused', _pf_case_public(d, 'schedule', private=False, var=''), refused),
                ('P03 a public nightly dispatch without the variable is refused', _pf_case_public(d, 'workflow_dispatch', channel='nightly', private=False, var=''), refused),
                ('P03 a public nightly dispatch with NIGHTLY_PRERELEASE=false is refused', _pf_case_public(d, 'workflow_dispatch', channel='nightly', private=False, var='false'), refused),
                ('P03 a private nightly dispatch without the variable still builds (unchanged)', _pf_case_public(d, 'workflow_dispatch', channel='nightly', private=True, var=''),
                 lambda *a: ran_nightly(*a, extra=('--ref',))),
                ('P03 a private schedule with the variable false still builds (unchanged)', _pf_case_public(d, 'schedule', private=True, var='false'),
                 lambda *a: ran_nightly(*a, extra=('--skip-unchanged',))),
                ('P03 a public dry-run dispatch is unchanged even with the variable set', _pf_case_public(d, 'workflow_dispatch', channel='dry-run', private=False, var='true', version='0.1.0-dev'),
                 other('--dispatch-version', 'dry-run', '--nightly')),
                ('P03 a public tag push is unchanged even with the variable set', _pf_case_public(d, 'push', private=False, var='true', tag='v0.1.0'),
                 other('--tag', 'release', '--nightly'))):
            try:
                rc, text, o, log = c
            except TypeError:
                case(desc, 'the step did not run')
                continue
            case(desc, chk(rc, text, o, log))

    # 1c. publish-nightly's if.
    pn = jobs.get('publish-nightly', {}).get('if')
    base = dict(event='schedule', channel='nightly')
    for desc, kw, want in (
            ('a private nightly publishes (unchanged)', dict(private=True), True),
            ('a public nightly with NIGHTLY_PRERELEASE=true publishes', dict(private=False, var='true'), True),
            ('a public nightly with NIGHTLY_PRERELEASE=TRUE publishes (expression comparison ignores case)', dict(private=False, var='TRUE'), True),
            ('a public nightly without the variable does not publish', dict(private=False, var=''), False),
            ('a public nightly with NIGHTLY_PRERELEASE=false does not publish', dict(private=False, var='false'), False),
            ('an unknown visibility without the variable does not publish', dict(private=None, var=''), False),
            ('a public nightly off main does not publish', dict(private=False, var='true', ref='refs/heads/topic'), False),
            ('a public run that is not a nightly does not publish', dict(private=False, var='true', channel='dry-run', event='workflow_dispatch'), False),
            ('a skipped (unchanged) public nightly does not publish', dict(private=False, var='true', skip='true'), False),
            ('a public nightly whose verify failed does not publish', dict(private=False, var='true', ver='failure'), False),
            ('a public nightly whose preflight failed does not publish', dict(private=False, var='true', pre='failure'), False)):
        cond_case('P04 publish-nightly if: ' + desc, pn, gh_ctx(**{**base, **kw}), want)

    # 2. the nightly shape follows the channel, whatever the visibility.
    shape = [(n, jobs[n].get('if'), 'job') for n in ('build-hosted', 'docs') if n in jobs]
    for x in steps(jobs['verify']):
        if 'restactd-docs-v' in x.get('run', '') and 'sha256sum' in x.get('run', ''):
            shape.append(('verify: the docs tarball .sha256 step', x.get('if'), 'step'))
        if 'update-restact-pins.sh' in x.get('run', ''):
            shape.append(('verify: the pins updater step', x.get('if'), 'step'))
    if len(shape) != 4:
        case('P05 the jobs and steps that make a build three-target and docs-bearing exist', f'expected build-hosted, docs, the docs .sha256 step and the pins step, found {[s[0] for s in shape]}')
    for n, v, kind in shape:
        for priv, chan, want, why in (
                (False, 'release', True, 'runs for a public release'),
                (False, 'dry-run', True, 'runs for a public dry run (unchanged)'),
                (None, 'release', True, 'runs for an unknown visibility (counts as public, unchanged)'),
                (False, 'nightly', False, 'is skipped for a nightly in a public repository'),
                (True, 'nightly', False, 'is skipped for a private nightly (unchanged)'),
                (True, 'dry-run', False, 'is skipped for a private dry run (unchanged)')):
            cond_case(f'P05 {n} {why}', v, gh_ctx(private=priv, channel=chan, var='true' if chan == 'nightly' else ''), want)
    # Anything else that keys on privacy to mean "skip" must also skip for a public nightly.
    for jn, job in jobs.items():
        if jn in ('preflight', 'publish', 'publish-nightly'):
            continue
        for what, v in [(jn, job.get('if'))] + [(f'{jn}: {x.get("name") or x.get("uses") or x.get("run", "")[:30]}', x.get('if')) for x in steps(job)]:
            if v is not None and 'repository.private' in str(v):
                cond_case(f'P06 {what}: a private-keyed skip also skips a public nightly', v, gh_ctx(private=False, channel='nightly', var='true'), False)

    # 2b. the checksums step selects the x86-only asset set for a nightly channel, whatever the visibility.
    for desc, priv, chan, want in (
            ('a public nightly packs the x86-only set', False, 'nightly', True),
            ('a private nightly packs the x86-only set (unchanged)', True, 'nightly', True),
            ('a private dry run packs the x86-only set (unchanged)', True, 'dry-run', True),
            ('a public release packs the full set (unchanged)', False, 'release', False),
            ('a public dry run packs the full set (unchanged)', False, 'dry-run', False)):
        r = _exec_checksums_step(d, gh_ctx(private=priv, channel=chan, var='true' if chan == 'nightly' else ''))
        if isinstance(r, str):
            case(f'P07 checksums.sh: {desc}', r)
        elif len(r) != 1:
            case(f'P07 checksums.sh: {desc}', f'checksums.sh must be called once, got {r}')
        else:
            got = '--x86-only' in r[0].split()
            case(f'P07 checksums.sh: {desc}', None if got == want else f'called as [{r[0]}]; --x86-only must be {"present" if want else "absent"}')

    # 3. unchanged: the v* publish job, the retention days, and a public schedule with the variable unset.
    pub = jobs['publish'].get('if')
    for desc, kw, want in (
            ('a v* tag push in restact/restactd, public, publishes', dict(event='push', ref='refs/tags/v0.1.0', ref_name='v0.1.0', private=False), True),
            ('an unknown visibility does not publish', dict(event='push', ref='refs/tags/v0.1.0', ref_name='v0.1.0', private=None), False),
            ('a private repository does not publish', dict(event='push', ref='refs/tags/v0.1.0', ref_name='v0.1.0', private=True), False),
            ('a fork does not publish', dict(event='push', ref='refs/tags/v0.1.0', ref_name='v0.1.0', private=False, repo='someone/restactd'), False),
            ('a public nightly schedule with the variable set does not publish a release', dict(event='schedule', private=False, var='true', channel='nightly'), False),
            ('a public dispatch does not publish a release', dict(event='workflow_dispatch', private=False, var='true'), False)):
        cond_case('P08 publish if (unchanged): ' + desc, pub, gh_ctx(**kw), want)
    bad = [f'{jn}: {x.get("with", {}).get("name")}' for jn, job in jobs.items() for x in steps(job)
           if str(x.get('uses', '')).startswith('actions/upload-artifact@') and (x.get('with') or {}).get('retention-days') != RETENTION]
    case('P09 retention-days stay keyed on privacy on every upload (unchanged)', None if not bad else f'not exactly [{RETENTION}]: {bad}')
    case('P10 the publish job is byte-for-byte what it was (unchanged)', '; '.join(check_publish_frozen(d)) or None)
    return res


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
    r51 = check_release_sbom(rt, rd)
    row(not r51, 'the real release.yml satisfies every SBOM rule (R51, restactd#792)', '\n'.join(r51))
    for name, mut, rule in SBOM_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'sbom mutant [{name}] applies', 'the mutation target is absent from the real file (the sbom job is not there yet)')
            continue
        mv = check_release_sbom(yaml.safe_dump(md), md)
        row(rule in {x.split()[0] for x in mv} - {x.split()[0] for x in r51}, f'sbom: [{name}] is rejected as {rule}', 'reported: ' + (' | '.join(mv) or 'nothing'))
    nw = check_notices_wiring(rd)
    row(not nw, 'the real release.yml wires the third-party notices (verify flag, runners verify, build-leg graph check)', '\n'.join(nw))
    for name, mut, rule in NOTICES_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'notices mutant [{name}] applies', 'the mutation target is absent from the real file (the wiring is not there yet)')
            continue
        mv = check_notices_wiring(md)
        row(bool([x for x in mv if x.split()[0] == rule]) and not [x for x in nw if x.split()[0] == rule], f'notices: [{name}] is rejected as {rule}', 'reported: ' + (' | '.join(mv) or 'nothing'))
    nc = check_notices_ci()
    row(not nc, 'ci.yml supply-chain runs make notices-fingerprint-check', '\n'.join(nc))
    ft, fd = load(os.path.join(here, GOOD['release']))
    base = check_release_nightly(ft, fd)
    row(not base, 'the good release fixture satisfies every nightly rule (the rules are sound)', '\n'.join(base))
    md = copy.deepcopy(fd)
    _pf_mut(md)
    row(not check_nightly_step(md), 'the reference channel step satisfies every channel case (the cases are sound)', '\n'.join(check_nightly_step(md)))
    rbase = check_release_nightly(rt, rd) + check_publish_frozen(rd)
    row(not rbase, 'the real release.yml satisfies every nightly rule and leaves publish untouched', '\n'.join(rbase))
    for label, src, ref in (('fixture', fd, base), ('real release.yml', rd, rbase)):
        for name, mut, rule in NIGHTLY_MUTANTS:
            md = copy.deepcopy(src)
            if not apply_if_present(md, mut):
                row(False, f'nightly {label} mutant [{name}] applies', 'the mutation target is absent' + (' (the nightly channel is not there yet)' if label != 'fixture' else ''))
                continue
            mt = yaml.safe_dump(md)
            mv = check_release(mt, md) + check_release_nightly(mt, md)
            hit = [x for x in mv if x.split()[0] == rule]
            clean = not [x for x in ref + check_release(yaml.safe_dump(src), src) if x.split()[0] == rule]
            row(bool(hit) and clean, f'nightly {label}: [{name}] is rejected as {rule}',
                ('the unmutated file already violates ' + rule + '. ' if not clean else '') + 'reported: ' + (' | '.join(mv) or 'nothing'))
    for name, mut, rule in FROZEN_MUTANTS:
        md = copy.deepcopy(rd)
        if not apply_if_present(md, mut):
            row(False, f'frozen-publish mutant [{name}] applies', 'the mutation target is absent from the real file')
            continue
        mv = check_publish_frozen(md)
        clean = not check_publish_frozen(rd)
        row(bool(mv) and clean, f'real release.yml: [{name}] is rejected as {rule}', ('the unmutated publish job already differs. ' if not clean else '') + 'reported: ' + (' | '.join(mv) or 'nothing'))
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
            ('client tarball not smoked', lambda x: x.replace('--client', '--other'), 'A04-SMOKE'),
            ('conformance not packaged', lambda x: x.replace('--product restact-conformance', '--product nothing'), 'A04-SMOKE'),
            ('no docker build', lambda x: x.replace('build-linux.sh', 'nothing.sh'), 'A06-BUILD')):
        mv = check_build_target(f(btx)) if btx else []
        row(any(m.split()[0] == rule for m in mv), f'build-target.sh: [{name}] is rejected as {rule}', 'reported: ' + (' | '.join(mv) or 'nothing'))
    rl_path = os.path.join(ROOT, 'scripts/release/release-local.sh')
    rlx = open(rl_path).read() if os.path.isfile(rl_path) else ''
    for name, f in (
            ('the check-notices command line deleted', lambda x: '\n'.join(l for l in x.split('\n') if not l.startswith('make check-notices'))),
            ('check-notices moved after the build', lambda x: x.replace('\nmake check-notices', '\ntrue', 1) + '\nmake check-notices\n'),
            ('notices-verify replaced by true', lambda x: x.replace('make notices-verify', 'true')),
            ('notices-graph-check replaced by true', lambda x: x.replace('make notices-graph-check', 'true')),
            ('--notices dropped', lambda x: x.replace('--notices release/notices', ''))):
        mut = f(rlx)
        mv = check_release_local_notices(mut) if rlx else []
        row(bool(mv) and mut != rlx, f'release-local.sh: [{name}] is rejected as S06-LOCAL', 'reported: ' + (' | '.join(mv) or 'nothing'))
    row(not check_release_local_notices(rlx), 'release-local.sh runs the notices commands on code lines, check-notices first')
    # restact/restactd#2139: nightly prereleases from a public repository.
    for desc, why in public_nightly_cases(rd):
        row(why is None, f'public nightly: {desc}', why or '')
    # The P-cases must fail on the old private-only spellings: each revert alone, then all together.
    reverts = private_only_reverts()
    for name, fn in reverts + [('all of them', None)]:
        md = copy.deepcopy(rd)
        if fn is None:
            applied = all(f(md) for _, f in reverts)
        else:
            applied = fn(md)
        failed = [dsc for dsc, why in public_nightly_cases(md) if why is not None] if applied else []
        row(applied and bool(failed), f'public nightly cases fail with {name} restored',
            'the revert did not apply to release.yml' if not applied else 'every public-nightly case still passes')
    print(f'\n{ok} passed, {bad} failed')
    sys.exit(1 if bad else 0)


if '--check-tmpdir' in sys.argv[1:]:
    import shutil
    import tempfile
    _td = tempfile.mkdtemp(prefix='workflow-structure-tmp.')
    _prev_tmp = os.environ.get('TMPDIR')
    os.environ['TMPDIR'] = _td
    tempfile.tempdir = _td
    try:
        try:
            main()
        except SystemExit as _e:
            _left = sorted(os.listdir(_td))
            if _left:
                print(f'FAIL workflow-structure-test leaves entries in TMPDIR: {_left[:5]}', file=sys.stderr)
                sys.exit(1)
            raise _e
    finally:
        if _prev_tmp is None:
            os.environ.pop('TMPDIR', None)
        else:
            os.environ['TMPDIR'] = _prev_tmp
        tempfile.tempdir = None
        shutil.rmtree(_td, ignore_errors=True)
else:
    main()
