// node --test inputs.test.mjs
// The pair-inputs fingerprint (inputs.mjs): results.json records what decides the released wasm-runner pair's bytes, and
// --check fails when the committed tree's inputs no longer match. Each cell builds a scratch git repo that mirrors the real layout.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { chmodSync, cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '../../..');
const CLI = join(here, 'inputs.mjs');
const CAL = 'examples/wasm-runner/calibration';
const made = [];
after(() => made.forEach((d) => rmSync(d, { recursive: true, force: true })));

// The outer repo's git variables must not leak into the scratch repos (the tests also run from a git hook).
const OUTER = ['GIT_DIR', 'GIT_INDEX_FILE', 'GIT_WORK_TREE', 'GIT_COMMON_DIR'];
const ENV = {
  ...Object.fromEntries(Object.entries(process.env).filter(([k]) => !OUTER.includes(k))),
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

const RUNNER = 'examples/wasm-runner';
const changed = [
  ['src/lib.rs', editFile(`${RUNNER}/src/lib.rs`, (t) => t + '// x\n'), `changed file: ${RUNNER}/src/lib.rs`],
  ['Cargo.lock', editFile(`${RUNNER}/Cargo.lock`, (t) => t + '# x\n'), `changed file: ${RUNNER}/Cargo.lock`],
  ['wasm-runner.json', editFile(`${RUNNER}/wasm-runner.json`, (t) => t.replace(/\n$/, ' \n')), `changed file: ${RUNNER}/wasm-runner.json`],
  ['wit-runner/fuel.wit', editFile(`${RUNNER}/wit-runner/fuel.wit`, (t) => t + '// x\n'), `changed file: ${RUNNER}/wit-runner/fuel.wit`],
  ['wit-wasi/world.wit', editFile(`${RUNNER}/wit-wasi/world.wit`, (t) => t + '// x\n'), `changed file: ${RUNNER}/wit-wasi/world.wit`],
  ['wit/world.wit', editFile('wit/world.wit', (t) => t + '// x\n'), 'changed file: wit/world.wit'],
  ['component_count.rs', editFile('host/src/wasm_exec/component_count.rs', (t) => t + '// x\n'), 'changed file: host/src/wasm_exec/component_count.rs'],
  ['wasm-runner-inner.sh', editFile('scripts/release/wasm-runner-inner.sh', (t) => t + 'echo x\n'), 'changed file: scripts/release/wasm-runner-inner.sh'],
  ['rust-toolchain FROM digest', dockerEdit((t) => t.replace(/(FROM rust:\S+@sha256:)\w{64}( AS rust-toolchain)/, `$1${'a'.repeat(64)}$2`)), 'changed stage: rust-toolchain'],
  ['a RUN line in the wasm-runner stage', dockerEdit((t) => t.replace('RUN wasm-runner-inner.sh /out/wasm-runner', 'RUN wasm-runner-inner.sh /out/other')), 'changed stage: wasm-runner'],
  ['a new file under src', (d) => { write(d, `${RUNNER}/src/extra.rs`, '// new\n'); commit(d, 'add'); }, `added file: ${RUNNER}/src/extra.rs`],
  ['a deleted file under wit', (d) => { git(d, 'rm', '-q', 'wit/types.wit'); commit(d, 'rm'); }, 'removed file: wit/types.wit'],
];
for (const [name, edit, names] of changed) {
  test(`a committed change to ${name} fails, naming it and both ways out`, () => {
    const repo = repoWith({ edit });
    const r = check(repo);
    assert.equal(r.code, 1, r.err);
    assert.ok(r.err.split('\n').includes(`  ${names}`), `stderr has the line '${names}': ${r.err}`);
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
  ['tests/pool-parity.json (include_str!d only under cfg(test))', editFile(`${RUNNER}/tests/pool-parity.json`, () => '{"a":1}\n')],
  ['a non-.wit file under wit/', (d) => { write(d, 'wit/README.md', 'notes\n'); commit(d, 'add'); }],
  ['a file mode', (d) => { chmodSync(join(d, 'wit/world.wit'), 0o755); commit(d, 'chmod'); }],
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
  const edited = repoWith({ edit: unchecked.find(([n]) => n.startsWith('a comment and a blank'))[1] });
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
  write(repo, `${RUNNER}/src/lib.rs`, 'pub fn dirty() {}\n');
  const { pairInputs } = await mod();
  assert.deepEqual(await pairInputs({ repo }), before);
});

// A committed input change moves HEAD but not the earlier revision: the revision decides what is fingerprinted and what results.json says.
const inputEdits = [['an input file', editFile(`${RUNNER}/src/lib.rs`, (t) => t + '// x\n')], ['a Dockerfile stage', dockerEdit((t) => t.replace('RUN wasm-runner-inner.sh /out/wasm-runner', 'RUN wasm-runner-inner.sh /out/other'))]];
for (const [name, edit] of inputEdits) {
  test(`pairInputs at an older revision ignores a later change to ${name}`, async () => {
    const repo = repoWith();
    const before = print(repo);
    edit(repo);
    const { pairInputs } = await mod();
    assert.notEqual(print(repo).sha256, before.sha256);
    assert.deepEqual(await pairInputs({ repo, rev: 'HEAD~1' }), before);
  });
  test(`--check --rev reads the tree and results.json at that revision (${name})`, () => {
    const repo = repoWith({ edit });
    assert.equal(cli(['--check', '--repo', repo, '--rev', 'HEAD']).code, 1, 'HEAD: the change is not recorded');
    assert.equal(cli(['--check', '--repo', repo, '--rev', 'HEAD~1']).code, 0, 'HEAD~1: its own tree and results agree');
    recordIn(repo);
    assert.equal(cli(['--check', '--repo', repo, '--rev', 'HEAD']).code, 0, 'HEAD: recorded');
    const old = cli(['--check', '--repo', repo, '--rev', 'HEAD~1']);
    assert.equal(old.code, 1, 'the change commit holds the old results.json and the new tree');
  });
}

test('an uncommitted results.json is ignored: --check reads the committed one', () => {
  const recorded = repoWith();
  const text = JSON.parse(readFileSync(results(recorded), 'utf8'));
  delete text.pair_inputs;
  writeFileSync(results(recorded), JSON.stringify(text));
  assert.equal(check(recorded).code, 0, 'a working-tree results.json without pair_inputs');
  const bare = repoWith({ record: false });
  const withInputs = JSON.parse(readFileSync(results(bare), 'utf8'));
  withInputs.pair_inputs = print(bare);
  writeFileSync(results(bare), JSON.stringify(withInputs));
  assert.equal(check(bare).code, 1, 'a working-tree results.json that would match');
});

test('--check with no --repo uses the repository around the working directory', () => {
  const repo = repoWith();
  const r = cli(['--check'], { cwd: join(repo, 'wit') });
  assert.equal(r.code, 0, r.err);
});

test('a SINGLE_FILES input missing at the revision is an error (exit 2), not an omission', () => {
  const repo = repoWith({ edit: (d) => { git(d, 'rm', '-q', 'host/src/wasm_exec/component_count.rs'); commit(d, 'rm'); } });
  const r = check(repo);
  assert.equal(r.code, 2, r.err);
  assert.match(r.err, /component_count\.rs/);
});

test('a revision that looks like an option is a revision, not an option', () => {
  const r = cli(['--check', '--repo', repoWith(), '--rev', '--help']);
  assert.equal(r.code, 2, r.err);
  assert.match(r.err, /--help/);
});

test('a missing or malformed --results is one line and exit 2', () => {
  const repo = repoWith();
  const bad = join(repo, 'bad.json');
  writeFileSync(bad, '{ not json');
  for (const f of [join(repo, 'nope.json'), bad]) {
    const r = cli(['--check', '--repo', repo, '--results', f]);
    assert.equal(r.code, 2, r.err);
    assert.equal(r.err.trim().split('\n').length, 1, r.err);
  }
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
// the tooling in its calibration directory (as synthetic.mjs does), so assemble.mjs fingerprints that repo.
const TOOLING = ['assemble.mjs', 'trapped.mjs', 'inputs.mjs'];
function assembleRepo() {
  const dir = repoWith({ record: false });
  for (const f of TOOLING) cpSync(join(here, f), join(dir, CAL, f));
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
  writeFileSync(join(cal, 'runs/anchors-release.json'), JSON.stringify({ label: 'release', compiler_sha256: base.pair_sha256.compiler, runner_sha256: base.pair_sha256.runner, points: [] }));
  commit(dir, 'tooling');
  return dir;
}
const assemble = (dir, args = []) => {
  const r = spawnSync('node', [join(dir, CAL, 'assemble.mjs'), ...args], { cwd: join(dir, CAL), env: ENV, encoding: 'utf8' });
  return { code: r.status, err: r.stderr };
};

const RELEASE_FOLD = ['--fold-anchors', 'runs/anchors-release.json'];
for (const [name, args] of [['the full assemble', []], ['--fold-anchors (release)', RELEASE_FOLD]]) {
  test(`${name} refuses a dirty input and leaves results.json unchanged`, () => {
    const dir = assembleRepo();
    write(dir, `${RUNNER}/src/lib.rs`, 'pub fn dirty() {}\n');
    const before = readFileSync(results(dir), 'utf8');
    const r = assemble(dir, args);
    assert.notEqual(r.code, 0);
    assert.ok(r.err.includes(`${RUNNER}/src/lib.rs`), `names the dirty path: ${r.err}`);
    assert.equal(readFileSync(results(dir), 'utf8'), before);
  });
  test(`${name} on a clean tree records pair_inputs equal to --print`, () => {
    const dir = assembleRepo();
    const r = assemble(dir, args);
    assert.equal(r.code, 0, r.err);
    assert.deepEqual(JSON.parse(readFileSync(results(dir), 'utf8')).pair_inputs, print(dir));
  });
}

// Only the release fold checks its pair against pair_sha256, so only it may record the fingerprint.
test('a local --fold-anchors leaves pair_inputs as it was', () => {
  const dir = assembleRepo();
  const args = ['--fold-anchors', 'runs/anchors-local.json'];
  assert.equal(assemble(dir, args).code, 0);
  assert.ok(!('pair_inputs' in JSON.parse(readFileSync(results(dir), 'utf8'))), 'never recorded stays unrecorded');
  const held = { sha256: '0'.repeat(64), files: {}, stages: {} };
  const tracked = JSON.parse(readFileSync(results(dir), 'utf8'));
  writeFileSync(results(dir), JSON.stringify({ ...tracked, pair_inputs: held }, null, 1) + '\n');
  commit(dir, 'held');
  assert.equal(assemble(dir, args).code, 0);
  assert.deepEqual(JSON.parse(readFileSync(results(dir), 'utf8')).pair_inputs, held);
});

test('a release --fold-anchors of another pair refuses and records nothing', () => {
  const dir = assembleRepo();
  const f = join(dir, CAL, 'runs/anchors-release.json');
  writeFileSync(f, JSON.stringify({ ...JSON.parse(readFileSync(f, 'utf8')), compiler_sha256: 'c'.repeat(64) }));
  const before = readFileSync(results(dir), 'utf8');
  assert.notEqual(assemble(dir, RELEASE_FOLD).code, 0);
  assert.equal(readFileSync(results(dir), 'utf8'), before);
});

// The real release Dockerfile decides what the fingerprint must cover.
const REAL_DOCKERFILE = readFileSync(join(root, 'release/build.Dockerfile'), 'utf8');
test('every COPY source of the real wasm-runner stage is covered by the input list', async () => {
  const { PATHSPECS, stageText } = await mod();
  const copies = stageText(REAL_DOCKERFILE, 'wasm-runner').split('\n').filter((l) => /^COPY\s/i.test(l) && !/--from/.test(l));
  assert.ok(copies.length >= 4, 'the stage copies its inputs');
  for (const line of copies) {
    const args = line.split(/\s+/).slice(1).filter((a) => !a.startsWith('--'));
    for (const src of args.slice(0, -1).map((a) => a.replace(/^\.\//, '').replace(/\/$/, ''))) {
      assert.ok(PATHSPECS.some((p) => src === p || `${src}/` === p || `${src}/`.startsWith(p)), `${src} (${line}) is not covered`);
    }
  }
});

test('every parent of the real wasm-runner stage, followed through the chain, is a fingerprinted stage', async () => {
  const { STAGES, stageText } = await mod();
  const names = [...REAL_DOCKERFILE.matchAll(/^\s*FROM\s+.*\sAS\s+(\S+)\s*$/gim)].map((m) => m[1].toLowerCase());
  const parentsOf = (stage) => {
    const text = stageText(REAL_DOCKERFILE, stage);
    const from = text.split('\n')[0].match(/^FROM\s+(?:--\S+\s+)*(\S+)/i)[1].toLowerCase();
    const copied = [...text.matchAll(/--from=(\S+)/gi)].map((m) => m[1].toLowerCase());
    return [from, ...copied].filter((n) => names.includes(n));
  };
  const seen = new Set(), todo = ['wasm-runner'];
  while (todo.length) {
    const s = todo.pop();
    if (seen.has(s)) continue;
    seen.add(s);
    todo.push(...parentsOf(s));
  }
  assert.ok(seen.has('rust-toolchain'), 'the chain reaches rust-toolchain');
  for (const s of seen) assert.ok(STAGES.includes(s), `stage ${s} is a parent but not fingerprinted`);
});

test('the Makefile lists both gates in STATIC_GATES and ci.yml runs both in the static job', () => {
  const mk = readFileSync(join(root, 'Makefile'), 'utf8');
  const gates = mk.replaceAll('\\\n', ' ').split('\n').filter((l) => /^STATIC_GATES\s*\+?:?=/.test(l)).join(' ').split(/\s+/);
  for (const g of ['check-calibration-inputs', 'check-calibration-inputs-selftest']) {
    assert.ok(gates.includes(g), `STATIC_GATES has ${g}`);
    assert.match(mk, new RegExp(`^${g}:`, 'm'));
  }
  const ci = readFileSync(join(root, '.github/workflows/ci.yml'), 'utf8');
  assert.match(ci, /run: make check-calibration-inputs$/m);
  assert.match(ci, /run: make check-calibration-inputs-selftest$/m);
});
