// Runs assemble.mjs and render.mjs on synthetic runs rebuilt from fixtures/items.json, in a temp copy of the tooling inside a
// scratch git repo that mirrors the input layout (assemble.mjs fingerprints the committed inputs and refuses a dirty one), so the
// tests do not need runs/ (gitignored) or a measured pair. `project` makes every compiler point whose fixture peak is
// above the declared 1024 MiB maximum come back as the compiler build records it: stopped at the maximum.
// The fixtures are frozen data of one measured pair; a calibration re-run does not refresh them. If a deliberate render change moves
// the unprojected regions, rebuild fixtures/regions-unprojected.json from `build().regions` after checking the change by eye.
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { execFileSync, spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const MIB = 1024 * 1024, MAX = 1024 * MIB;
const VALIDATE = new Set(['validate_code_heavy', 'per_function', 'adversarial_shapes', 'pool_parity_shapes']);
const MEMORY = 'compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)';
// The outer repo's git variables must not leak into the scratch repo (this also runs from a git hook).
const OUTER = ['GIT_DIR', 'GIT_INDEX_FILE', 'GIT_WORK_TREE', 'GIT_COMMON_DIR'];
export const GIT_ENV = {
  ...Object.fromEntries(Object.entries(process.env).filter(([k]) => !OUTER.includes(k))),
  GIT_AUTHOR_NAME: 'Test', GIT_AUTHOR_EMAIL: 'test@example.invalid',
  GIT_COMMITTER_NAME: 'Test', GIT_COMMITTER_EMAIL: 'test@example.invalid',
  GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1',
};
const DOCKERFILE = `FROM rust:1 AS rust-toolchain
FROM rust-toolchain AS wasm-runner
RUN wasm-runner-inner.sh /out/wasm-runner
`;
const made = [];
process.on('exit', () => made.forEach((d) => rmSync(d, { recursive: true, force: true })));
export const REGIONS = ['nestingfacts', 'nesting', 'pastbound', 'budget', 'budgetfacts'];

// The bulk-operation items, by leg: the run file each leg writes (native: bulk_ops; Node and workerd: <leg>-bulk) and the median
// each item must come out at. A leg's run carries `{ name, time_ms, fuel_charged? }` per item; workerd cannot read fuel.
export const PAIR = { compiler: 'a'.repeat(64), runner: 'b'.repeat(64) };
export const BULK_ITEMS = ['fill_512mib', 'copy_512mib', 'grow_to_512mib', 'instantiate_512mib'];
export const BULK_LEGS = ['native', 'node', 'workerd'];
export const BULK_FILE = { native: 'bulk_ops', node: 'node-bulk', workerd: 'workerd-bulk' };
export const BULK_MEDIAN_MS = { native: [32, 39, 65, 65], node: [90, 95, 130, 120], workerd: [70, 75, 140, 135] };
export const BULK_FUEL = [536870917, 536805381, 8194, 0];
// Three runs of one leg at these offsets from the median: the median is not the mean or the minimum, and no pair of
// runs is over 2 ms apart, so the full assemble's disagreement rule leaves them alone.
export const BULK_RUN_OFFSETS = [-2, 0, 0];

/** Writes the bulk items of every leg into `runs/<run>/`, `offset` ms from each median. `omit` is a list of `leg/item`
 *  left out; `pair` is the sha256 pair the run records. */
export function writeBulkRun(cal, run, { offset = 0, omit = [], pair = PAIR, legs = BULK_LEGS } = {}) {
  mkdirSync(join(cal, 'runs', run), { recursive: true });
  for (const leg of legs) {
    const data = BULK_ITEMS.filter((n) => !omit.includes(`${leg}/${n}`)).map((name) => {
      const i = BULK_ITEMS.indexOf(name);
      return { name, time_ms: BULK_MEDIAN_MS[leg][i] + offset, ...(leg !== 'workerd' && { fuel_charged: BULK_FUEL[i] }) };
    });
    const sha = leg === 'native' ? { pair } : { meta: { sha256: pair, ...(leg === 'node' && { node: 'v22', v8: '12.4.1', jco: '1.41.0' }) } };
    writeFileSync(join(cal, 'runs', run, `${BULK_FILE[leg]}.json`), JSON.stringify({ item: BULK_FILE[leg], load1_start: 0, ...sha, data }));
  }
}

/** `bulk`: also write the bulk-operation items of all three legs into run1, run2, run3 (every run joined) and w1 (offsets in
 *  BULK_RUN_OFFSETS from each median; workerd's single run is at its median); `bulkOmit` leaves `leg/item` out of every run.
 *  `crash`: also add one point that trapped with no memory marker. `rerun`: the two runs disagree on a translation_cost point
 *  (its data is an object that holds the point list) and a third run measures it. `rerunUnnamed`: the same for a node-hash
 *  point, whose rows carry no name. `noVariant`: the runs had no compiler build without the pool-parity step. `log` is what
 *  assemble.mjs printed. */
export function build({ project = false, crash = false, workerd = false, rerun = false, rerunUnnamed = false, bulk = false, bulkOmit = [], noVariant = false } = {}) {
  const out = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'calibration-synthetic.'));
  made.push(out);
  const runner = join(out, 'examples/wasm-runner');
  const cal = join(runner, 'calibration');
  mkdirSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim'), { recursive: true });
  mkdirSync(join(runner, 'harness'), { recursive: true });
  for (const f of ['assemble.mjs', 'trapped.mjs', 'render.mjs', 'inputs.mjs']) cpSync(join(here, f), join(cal, f));
  cpSync(join(here, '../wasm-runner.json'), join(runner, 'wasm-runner.json'));
  cpSync(join(here, '../harness/Cargo.lock'), join(runner, 'harness/Cargo.lock'));
  writeFileSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim/package.json'), '{"version":"0.0.0"}');
  // The input layout, committed clean: assemble.mjs records its fingerprint and would refuse a dirty input.
  for (const [rel, text] of [['examples/wasm-runner/src/lib.rs', '// runner\n'], ['wit/world.wit', 'package a:b;\n'], ['host/src/wasm_exec/component_count.rs', '// count\n'], ['scripts/release/wasm-runner-inner.sh', '#!/bin/sh\n'], ['release/build.Dockerfile', DOCKERFILE]]) {
    mkdirSync(dirname(join(out, rel)), { recursive: true });
    writeFileSync(join(out, rel), text);
  }
  const git = (...a) => {
    try { execFileSync('git', ['-C', out, ...a], { env: GIT_ENV, stdio: ['ignore', 'pipe', 'pipe'] }); } catch (e) { throw new Error(`git ${a.join(' ')} failed: ${e.stderr}`); }
  };
  git('init', '-q', '-b', 'main');
  git('add', '-A');
  git('commit', '-q', '-m', 'inputs');
  const items = JSON.parse(readFileSync(join(here, 'fixtures/items.json'), 'utf8'));
  const pair = PAIR;
  const projected = [];
  const proj = (item, p) => {
    if (!project || !VALIDATE.has(item) || !(p.peak_bytes > MAX)) return p;
    projected.push(p.name);
    const { sha256: _s, artifact_bytes: _a, ...rest } = p;
    return { ...rest, peak_bytes: MAX - 65536, peak_pages: 16383, peak_mib: (MAX - 65536) / MIB, accepted: false, compiled: true, outer_cap_hit: false, refused_at_maximum: true, refusal: { code: 'invalid-component', message: MEMORY } };
  };
  for (const [run, which] of [['run1', 'first'], ['run2', 'second']]) {
    mkdirSync(join(cal, 'runs', run), { recursive: true });
    for (const [item, v] of Object.entries(items)) {
      let data = structuredClone(v[which]);
      if (Array.isArray(data)) data = data.map((p) => proj(item, p));
      if (noVariant && item === 'translation_cost') data = { variant_dir: null, points: data.points.map((p) => ({ ...p, without_pool_parity: null })) };
      if (crash && item === 'adversarial_shapes') {
        const base = data.find((p) => p.accepted === true && /^nested_br_table_one/.test(p.shape));
        data.push({ ...base, name: 'crash probe', accepted: false, trapped: true, refusal: { code: 'internal', message: 'the host could not compile the component' } });
      }
      writeFileSync(join(cal, 'runs', run, `${item}.json`), JSON.stringify({ item, pair, load1_start: 0, data, ...(item.startsWith('node-') ? { meta: { node: 'v22', v8: '12.4.1', jco: '1.41.0', sha256: pair } } : {}) }));
    }
  }
  if (rerun) {
    const at = (run, ms) => {
      const f = join(cal, 'runs', run, 'translation_cost.json');
      const j = JSON.parse(readFileSync(f, 'utf8'));
      j.data.points[0].with_pool_parity.time_ms = ms;
      writeFileSync(f, JSON.stringify(j));
      return j;
    };
    at('run1', 1000); at('run2', 2000);
    mkdirSync(join(cal, 'runs', 'run3'), { recursive: true });
    const third = at('run2', 1050);
    writeFileSync(join(cal, 'runs', 'run3', 'translation_cost.json'), JSON.stringify(third));
    at('run2', 2000);
  }
  // node-hash rows carry no name: the runs disagree on the third row only, and run3's first row differs from its third.
  if (rerunUnnamed) {
    const at = (run, i, ms) => {
      const f = join(cal, 'runs', run, 'node-hash.json');
      const j = JSON.parse(readFileSync(f, 'utf8'));
      j.data[i].skip_arm_ms = ms;
      writeFileSync(f, JSON.stringify(j));
      return j;
    };
    at('run1', 2, 100); at('run2', 2, 200);
    mkdirSync(join(cal, 'runs', 'run3'), { recursive: true });
    const third = structuredClone(at('run2', 2, 105));
    third.data[0].skip_arm_ms = 1;
    writeFileSync(join(cal, 'runs', 'run3', 'node-hash.json'), JSON.stringify(third));
    at('run2', 2, 200);
  }
  // One workerd run: a completed point and one stopped at the maximum, which must not count as completed.
  if (workerd) {
    mkdirSync(join(cal, 'runs', 'w1'), { recursive: true });
    const row = (name, mib, extra) => ({ name, linear_bytes: mib * MIB, linear_pages: mib * 16, linear_mib: mib, ...extra });
    writeFileSync(join(cal, 'runs', 'w1', 'workerd-validate.json'), JSON.stringify({ item: 'workerd-validate', load1_start: 0, meta: { sha256: pair }, data: [row('small', 50, { accepted: true }), row('stopped', 1023, { accepted: false, refused_at_maximum: true })] }));
  }
  if (bulk) {
    mkdirSync(join(cal, 'runs', 'run3'), { recursive: true });
    ['run1', 'run2', 'run3'].forEach((run, i) => writeBulkRun(cal, run, { offset: BULK_RUN_OFFSETS[i], omit: bulkOmit, legs: ['native', 'node'] }));
    mkdirSync(join(cal, 'runs', 'w1'), { recursive: true });
    writeBulkRun(cal, 'w1', { omit: bulkOmit, legs: ['workerd'] });
  }
  const withWorkerd = workerd || bulk;
  const withRerun = rerun || rerunUnnamed || bulk;
  const assembled = spawnSync('node', [join(cal, 'assemble.mjs'), ...(withWorkerd ? ['--workerd', 'w1'] : []), ...(withRerun ? ['--rerun', 'run3'] : [])], { cwd: cal, env: GIT_ENV, encoding: 'utf8' });
  if (assembled.status !== 0) throw new Error(`assemble.mjs failed: ${assembled.stderr}`);
  const results = JSON.parse(readFileSync(join(cal, 'results.json'), 'utf8'));
  const page = join(out, 'page.md');
  const regionNames = bulk ? [...REGIONS, 'bulk', 'bulkfuel'] : REGIONS;
  writeFileSync(page, regionNames.map((n) => `<!-- calibration:begin ${n} -->\n<!-- calibration:end ${n} -->\n`).join('\n'));
  execFileSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, stdio: ['ignore', 'ignore', 'ignore'] });
  const text = readFileSync(page, 'utf8');
  const regions = Object.fromEntries(regionNames.map((n) => [n, text.match(new RegExp(`<!-- calibration:begin ${n} -->\\n([\\s\\S]*?)\\n<!-- calibration:end ${n} -->`))?.[1] ?? (n.startsWith('bulk') ? '' : undefined)]));
  return { results, regions, projected: [...new Set(projected)], items, cal, log: assembled.stderr };
}
