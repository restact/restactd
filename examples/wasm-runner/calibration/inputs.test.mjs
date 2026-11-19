// node --test inputs.test.mjs
// The pair-inputs fingerprint (inputs.mjs): results.json records what decides the released wasm-runner pair's bytes, and
// --check fails when the committed tree's inputs no longer match. Each cell builds a scratch git repo that mirrors the real layout.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '../../..');
const CLI = join(here, 'inputs.mjs');
const CAL = 'examples/wasm-runner/calibration';
const made = [];
after(() => made.forEach((d) => rmSync(d, { recursive: true, force: true })));

const ENV = {
  ...process.env,
  GIT_AUTHOR_NAME: 'Test', GIT_AUTHOR_EMAIL: 'test@example.invalid',
  GIT_COMMITTER_NAME: 'Test', GIT_COMMITTER_EMAIL: 'test@example.invalid',
  GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1',
};
const git = (dir, ...a) => execFileSync('git', ['-C', dir, ...a], { env: ENV, encoding: 'utf8' });

const RUST = 'rust:1.99.1-trixie@sha256:09027f873d45b8ecd1dc86f1fa13b7a62b875c961f017a0e331267b350430137';
const DOCKERFILE = `# Release build container.
FROM ${RUST} AS runners
ARG CARGO_COMPONENT_VERSION=0.21.1

RUN rustup target add wasm32-wasip2
RUN cargo install cargo-component --locked --version "\${CARGO_COMPONENT_VERSION}"
WORKDIR /src
COPY wit ./wit
RUN mkdir /out

FROM runners AS fixtures
RUN rustup target add wasm32-wasip1
COPY scripts/release/fixtures-inner.sh /usr/local/bin/fixtures-inner.sh

# The Rust toolchain source for the linux stages.
FROM ${RUST} AS rust-toolchain

# The WebAssembly runner pair.
FROM rust-toolchain AS wasm-runner
RUN rustup target add wasm32-wasip2
WORKDIR /src
COPY wit ./wit
COPY examples/wasm-runner ./examples/wasm-runner
COPY host/src/wasm_exec/component_count.rs ./host/src/wasm_exec/component_count.rs
COPY scripts/release/wasm-runner-inner.sh /usr/local/bin/wasm-runner-inner.sh
RUN wasm-runner-inner.sh /out/wasm-runner

FROM quay.io/pypa/manylinux_2_28_x86_64:2026.11.01-2@sha256:7e41b1c7fd64dfc69703a1124b43c404382973ee06ec5d764b85c34d2221fded AS linux-x86_64
COPY --from=rust-toolchain /usr/local/rustup /usr/local/rustup
ENV RUSTUP_HOME=/usr/local/rustup

FROM scratch AS runners-export
COPY --from=runners /out/ /
COPY --from=wasm-runner /out/wasm-runner /wasm-runner/
`;

const FILES = {
  'examples/wasm-runner/src/lib.rs': 'pub fn run() {}\n',
  'examples/wasm-runner/Cargo.toml': '[package]\nname = "wasm-runner"\n',
  'examples/wasm-runner/Cargo.lock': '# lock\n',
  'examples/wasm-runner/wasm-runner.json': readFileSync(join(here, '../wasm-runner.json'), 'utf8'),
  'examples/wasm-runner/wit-runner/fuel.wit': 'package a:b;\n',
  'examples/wasm-runner/wit-wasi/world.wit': 'package c:d;\n',
  'examples/wasm-runner/tests/pool-parity.json': '{}\n',
  'examples/wasm-runner/README.md': 'readme\n',
  'examples/wasm-runner/clippy.toml': 'msrv = "1.99"\n',
  [`${CAL}/results.json`]: '{\n "pair_sha256": { "compiler": "c", "runner": "r" }\n}\n',
  [`${CAL}/notes.txt`]: 'notes\n',
  'examples/wasm-runner/harness/Cargo.toml': '[package]\nname = "harness"\n',
  'wit/world.wit': 'package rest-act:plugin@0.1.0;\n',
  'wit/types.wit': 'interface types {}\n',
  'host/src/wasm_exec/component_count.rs': '// count\n',
  'host/src/other.rs': '// other\n',
  'scripts/release/wasm-runner-inner.sh': '#!/usr/bin/env bash\ncargo rustc --locked\n',
  'release/build.Dockerfile': DOCKERFILE,
};

const write = (dir, rel, text) => { mkdirSync(dirname(join(dir, rel)), { recursive: true }); writeFileSync(join(dir, rel), text); };
const commit = (dir, msg = 'c') => { git(dir, 'add', '-A'); git(dir, 'commit', '-q', '-m', msg); };
const cli = (args, opts = {}) => {
  const r = spawnSync('node', [CLI, ...args], { env: { ...ENV, ...opts.env }, encoding: 'utf8', cwd: opts.cwd ?? tmpdir() });
  return { code: r.status, out: r.stdout, err: r.stderr };
};
const print = (repo) => { const r = cli(['--print', '--repo', repo]); assert.equal(r.code, 0, `--print: ${r.err}`); return JSON.parse(r.out); };
const check = (repo) => cli(['--check', '--repo', repo]);
const results = (repo) => join(repo, CAL, 'results.json');

/** A committed scratch repo; `record` (default) stores the fingerprint of its HEAD in results.json, as assemble.mjs does. */
function repoWith({ edit, record = true, files = FILES } = {}) {
  const dir = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'pair-inputs-'));
  made.push(dir);
  git(dir, 'init', '-q', '-b', 'main');
  for (const [p, t] of Object.entries(files)) write(dir, p, t);
  commit(dir, 'base');
  if (record) recordIn(dir);
  edit?.(dir);
  return dir;
}
function recordIn(dir) {
  const r = JSON.parse(readFileSync(results(dir), 'utf8'));
  r.pair_inputs = print(dir);
  writeFileSync(results(dir), JSON.stringify(r, null, 1) + '\n');
  commit(dir, 'record');
}
const mod = () => import('./inputs.mjs');
const editFile = (rel, fn) => (dir) => { write(dir, rel, fn(readFileSync(join(dir, rel), 'utf8'))); commit(dir, 'change'); };
const dockerEdit = (fn) => editFile('release/build.Dockerfile', fn);

test('an unchanged tree passes with one line', () => {
  const repo = repoWith();
  const r = check(repo);
  assert.equal(r.code, 0, r.err);
  assert.equal((r.out + r.err).trim().split('\n').length, 1);
  assert.deepEqual(Object.keys(print(repo)).sort(), ['files', 'sha256', 'stages']);
  assert.match(print(repo).sha256, /^[0-9a-f]{64}$/);
  assert.deepEqual(Object.keys(print(repo).stages).sort(), ['rust-toolchain', 'wasm-runner']);
});

const changed = [
  ['src/lib.rs', editFile('examples/wasm-runner/src/lib.rs', (t) => t + '// x\n'), 'examples/wasm-runner/src/lib.rs'],
  ['Cargo.lock', editFile('examples/wasm-runner/Cargo.lock', (t) => t + '# x\n'), 'examples/wasm-runner/Cargo.lock'],
  ['wasm-runner.json', editFile('examples/wasm-runner/wasm-runner.json', (t) => t.replace(/\n$/, ' \n')), 'examples/wasm-runner/wasm-runner.json'],
  ['wit-runner/fuel.wit', editFile('examples/wasm-runner/wit-runner/fuel.wit', (t) => t + '// x\n'), 'examples/wasm-runner/wit-runner/fuel.wit'],
  ['wit-wasi/world.wit', editFile('examples/wasm-runner/wit-wasi/world.wit', (t) => t + '// x\n'), 'examples/wasm-runner/wit-wasi/world.wit'],
  ['tests/pool-parity.json', editFile('examples/wasm-runner/tests/pool-parity.json', () => '{"a":1}\n'), 'examples/wasm-runner/tests/pool-parity.json'],
  ['wit/world.wit', editFile('wit/world.wit', (t) => t + '// x\n'), 'wit/world.wit'],
  ['component_count.rs', editFile('host/src/wasm_exec/component_count.rs', (t) => t + '// x\n'), 'component_count.rs'],
  ['wasm-runner-inner.sh', editFile('scripts/release/wasm-runner-inner.sh', (t) => t + 'echo x\n'), 'wasm-runner-inner.sh'],
  ['rust-toolchain FROM digest', dockerEdit((t) => t.replace(/(FROM rust:\S+@sha256:)\w{64}( AS rust-toolchain)/, `$1${'a'.repeat(64)}$2`)), 'rust-toolchain'],
  ['a RUN line in the wasm-runner stage', dockerEdit((t) => t.replace('RUN wasm-runner-inner.sh /out/wasm-runner', 'RUN wasm-runner-inner.sh /out/other')), 'wasm-runner'],
  ['a new file under src', (d) => { write(d, 'examples/wasm-runner/src/extra.rs', '// new\n'); commit(d, 'add'); }, 'examples/wasm-runner/src/extra.rs'],
  ['a deleted file under wit', (d) => { git(d, 'rm', '-q', 'wit/types.wit'); commit(d, 'rm'); }, 'wit/types.wit'],
];
for (const [name, edit, names] of changed) {
  test(`a committed change to ${name} fails, naming it and both ways out`, () => {
    const repo = repoWith({ edit });
    const r = check(repo);
    assert.equal(r.code, 1, r.err);
    assert.ok(r.err.includes(names), `stderr names ${names}: ${r.err}`);
    assert.match(r.err, /full re-run/i);
    assert.match(r.err, /--fold-anchors/);
  });
  test(`the same change to ${name} passes once results.json records the new fingerprint`, () => {
    const repo = repoWith({ edit });
    recordIn(repo);
    const r = check(repo);
    assert.equal(r.code, 0, r.err);
  });
}

const unchecked = [
  ['calibration/notes.txt', editFile(`${CAL}/notes.txt`, (t) => t + 'more\n')],
  ['harness/Cargo.toml', editFile('examples/wasm-runner/harness/Cargo.toml', (t) => t + '# x\n')],
  ['README.md', editFile('examples/wasm-runner/README.md', (t) => t + 'more\n')],
  ['clippy.toml', editFile('examples/wasm-runner/clippy.toml', (t) => t + '# x\n')],
  ['the runners stage RUN line', dockerEdit((t) => t.replace('RUN mkdir /out', 'RUN mkdir /out /other'))],
  ['another stage (linux-x86_64)', dockerEdit((t) => t.replace('ENV RUSTUP_HOME=/usr/local/rustup', 'ENV RUSTUP_HOME=/opt/rustup'))],
  ['a comment and a blank line in the wasm-runner stage', dockerEdit((t) => t.replace('WORKDIR /src\nCOPY wit ./wit\nCOPY examples/wasm-runner', 'WORKDIR /src\n\n# a note\n   # an indented note\nCOPY wit ./wit\nCOPY examples/wasm-runner'))],
  ['trailing whitespace in the wasm-runner stage', dockerEdit((t) => t.replace('RUN wasm-runner-inner.sh /out/wasm-runner', 'RUN wasm-runner-inner.sh /out/wasm-runner   '))],
  ['a file outside every input (host/src/other.rs)', editFile('host/src/other.rs', (t) => t + '// x\n')],
];
for (const [name, edit] of unchecked) {
  test(`a change to ${name} is not an input and passes`, () => {
    const repo = repoWith({ edit });
    const r = check(repo);
    assert.equal(r.code, 0, r.err);
  });
}

test('the comment and blank-line cell really changes the Dockerfile', () => {
  const base = repoWith();
  const edited = repoWith({ edit: unchecked[6][1] });
  assert.notEqual(git(base, 'rev-parse', 'HEAD:release/build.Dockerfile'), git(edited, 'rev-parse', 'HEAD:release/build.Dockerfile'));
  assert.equal(print(base).sha256, print(edited).sha256);
});

test('a results.json with no pair_inputs fails, saying it was never recorded', () => {
  const repo = repoWith({ record: false });
  const r = check(repo);
  assert.equal(r.code, 1, r.err);
  assert.match(r.err, /pair_inputs/);
  assert.match(r.err, /never recorded|not recorded|no .*recorded/i);
});

test('only committed content counts: an uncommitted edit leaves --check passing and dirtyPairInputs names it', async () => {
  const repo = repoWith();
  write(repo, 'examples/wasm-runner/src/lib.rs', 'pub fn dirty() {}\n');
  assert.equal(check(repo).code, 0);
  const { dirtyPairInputs } = await mod();
  assert.deepEqual(await dirtyPairInputs({ repo }), ['examples/wasm-runner/src/lib.rs']);
});

test('dirtyPairInputs lists nothing for a dirty notes.txt, and names a dirty Dockerfile', async () => {
  const repo = repoWith();
  write(repo, `${CAL}/notes.txt`, 'dirty\n');
  const { dirtyPairInputs } = await mod();
  assert.deepEqual(await dirtyPairInputs({ repo }), []);
  write(repo, 'release/build.Dockerfile', DOCKERFILE + '# dirty\n');
  assert.deepEqual(await dirtyPairInputs({ repo }), ['release/build.Dockerfile']);
});

test('pairInputs reads the given revision, not the working tree', async () => {
  const repo = repoWith();
  const before = print(repo);
  write(repo, 'examples/wasm-runner/src/lib.rs', 'pub fn dirty() {}\n');
  const { pairInputs } = await mod();
  assert.deepEqual(await pairInputs({ repo }), before);
  assert.deepEqual(await pairInputs({ repo, rev: 'HEAD~1' }), before, 'the record commit changed no input');
});

test('a Dockerfile without the wasm-runner stage is an error (exit 2)', () => {
  const repo = repoWith({ edit: dockerEdit((t) => t.replace('AS wasm-runner', 'AS wasm-pair')) });
  const r = check(repo);
  assert.equal(r.code, 2, r.err);
  assert.match(r.err, /wasm-runner/);
});

test('a missing release/build.Dockerfile is an error (exit 2)', () => {
  const repo = repoWith({ edit: (d) => { git(d, 'rm', '-q', 'release/build.Dockerfile'); commit(d, 'rm'); } });
  const r = check(repo);
  assert.equal(r.code, 2, r.err);
  assert.match(r.err, /build\.Dockerfile/);
});

test('an unknown flag is a usage error (exit 2)', () => {
  const repo = repoWith();
  const r = cli(['--check', '--repo', repo, '--bogus']);
  assert.equal(r.code, 2, r.err);
  assert.match(r.err, /--bogus/);
});

test('--print is byte-identical across runs, and the same tree at another path has the same sha256', () => {
  const a = repoWith(), b = repoWith();
  assert.notEqual(a, b);
  const p1 = cli(['--print', '--repo', a]), p2 = cli(['--print', '--repo', a]);
  assert.equal(p1.code, 0, p1.err);
  assert.equal(p1.out, p2.out);
  assert.equal(JSON.parse(cli(['--print', '--repo', b]).out).sha256, JSON.parse(p1.out).sha256);
  assert.deepEqual(Object.keys(JSON.parse(p1.out).files), Object.keys(JSON.parse(p1.out).files).sort());
});

test('--results reads an explicit file instead of the committed results.json', () => {
  const repo = repoWith();
  const alt = join(repo, 'alt.json');
  writeFileSync(alt, JSON.stringify({ pair_inputs: { ...print(repo), sha256: '0'.repeat(64) } }));
  assert.equal(cli(['--check', '--repo', repo, '--results', alt]).code, 1);
});

// assemble.mjs: the only writer of results.json records the fingerprint and refuses a dirty input. The scratch repo carries a copy of
// the tooling in its calibration directory (as synthetic.mjs does), and RESTACT_PAIR_INPUTS_REPO names the repo to fingerprint.
const TOOLING = ['assemble.mjs', 'trapped.mjs', 'inputs.mjs'];
function assembleRepo() {
  const dir = repoWith({ record: false });
  for (const f of TOOLING) if (existsSync(join(here, f))) cpSync(join(here, f), join(dir, CAL, f));
  const cal = join(dir, CAL);
  mkdirSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim'), { recursive: true });
  writeFileSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim/package.json'), '{"version":"0.0.0"}');
  writeFileSync(join(dir, 'examples/wasm-runner/harness/Cargo.lock'), '');
  const base = JSON.parse(readFileSync(join(here, 'results.json'), 'utf8'));
  writeFileSync(results(dir), JSON.stringify({ pair_sha256: base.pair_sha256, anchors_reference: {} }, null, 1) + '\n');
  const items = JSON.parse(readFileSync(join(here, 'fixtures/items.json'), 'utf8'));
  const pair = { compiler: 'a'.repeat(64), runner: 'b'.repeat(64) };
  for (const [run, which] of [['run1', 'first'], ['run2', 'second']]) {
    mkdirSync(join(cal, 'runs', run), { recursive: true });
    for (const [item, v] of Object.entries(items)) {
      writeFileSync(join(cal, 'runs', run, `${item}.json`), JSON.stringify({ item, pair, load1_start: 0, data: structuredClone(v[which]), ...(item.startsWith('node-') ? { meta: { node: 'v22', v8: '12.4.1', jco: '1.41.0', sha256: pair } } : {}) }));
    }
  }
  writeFileSync(join(cal, 'runs/anchors-local.json'), JSON.stringify({ label: 'local', points: [] }));
  commit(dir, 'tooling');
  return dir;
}
const assemble = (dir, args = []) => {
  const r = spawnSync('node', [join(dir, CAL, 'assemble.mjs'), ...args], { cwd: join(dir, CAL), env: { ...ENV, RESTACT_PAIR_INPUTS_REPO: dir }, encoding: 'utf8' });
  return { code: r.status, err: r.stderr };
};

for (const [name, args] of [['the full assemble', []], ['--fold-anchors', ['--fold-anchors', 'runs/anchors-local.json']]]) {
  test(`${name} refuses a dirty input and leaves results.json unchanged`, () => {
    const dir = assembleRepo();
    write(dir, 'examples/wasm-runner/src/lib.rs', 'pub fn dirty() {}\n');
    const before = readFileSync(results(dir), 'utf8');
    const r = assemble(dir, args);
    assert.notEqual(r.code, 0);
    assert.ok(r.err.includes('examples/wasm-runner/src/lib.rs'), `names the dirty path: ${r.err}`);
    assert.equal(readFileSync(results(dir), 'utf8'), before);
  });
  test(`${name} on a clean tree records pair_inputs equal to --print`, () => {
    const dir = assembleRepo();
    const r = assemble(dir, args);
    assert.equal(r.code, 0, r.err);
    assert.deepEqual(JSON.parse(readFileSync(results(dir), 'utf8')).pair_inputs, print(dir));
  });
}

test('the Makefile lists both gates in STATIC_GATES and ci.yml runs both in the static job', () => {
  const mk = readFileSync(join(root, 'Makefile'), 'utf8');
  const gates = mk.split('\n').filter((l) => /^STATIC_GATES\s*\+?:?=/.test(l)).join(' ').split(/\s+/);
  for (const g of ['check-calibration-inputs', 'check-calibration-inputs-selftest']) {
    assert.ok(gates.includes(g), `STATIC_GATES has ${g}`);
    assert.match(mk, new RegExp(`^${g}:`, 'm'));
  }
  const ci = readFileSync(join(root, '.github/workflows/ci.yml'), 'utf8');
  assert.match(ci, /run: make check-calibration-inputs$/m);
  assert.match(ci, /run: make check-calibration-inputs-selftest$/m);
});
