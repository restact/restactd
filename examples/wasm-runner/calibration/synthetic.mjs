// Runs assemble.mjs and render.mjs on synthetic runs rebuilt from fixtures/items.json, in a temp copy of the tooling inside a
// scratch git repo that mirrors the input layout (assemble.mjs fingerprints the committed inputs and refuses a dirty one), so the
// tests do not need runs/ (gitignored) or a measured pair. `project` makes every compiler point whose fixture peak is
// above the declared 1024 MiB maximum come back as the compiler build records it: stopped at the maximum.
// The fixtures are frozen data of one measured pair; a calibration re-run does not refresh them. If a deliberate render change moves
// the unprojected regions, rebuild fixtures/regions-unprojected.json from `build().regions` after checking the change by eye.
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const MIB = 1024 * 1024, MAX = 1024 * MIB;
const VALIDATE = new Set(['validate_code_heavy', 'per_function', 'adversarial_shapes', 'pool_parity_shapes']);
const MEMORY = 'compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)';
// The outer repo's git variables must not leak into the scratch repo (this also runs from a git hook).
const OUTER = ['GIT_DIR', 'GIT_INDEX_FILE', 'GIT_WORK_TREE', 'GIT_COMMON_DIR'];
const GIT_ENV = {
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

/** `crash`: also add one point that trapped with no memory marker. `rerun`: the two runs disagree on a translation_cost point
 *  (its data is an object that holds the point list) and a third run measures it. */
export function build({ project = false, crash = false, workerd = false, rerun = false } = {}) {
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
  const pair = { compiler: 'a'.repeat(64), runner: 'b'.repeat(64) };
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
  // One workerd run: a completed point and one stopped at the maximum, which must not count as completed.
  if (workerd) {
    mkdirSync(join(cal, 'runs', 'w1'), { recursive: true });
    const row = (name, mib, extra) => ({ name, linear_bytes: mib * MIB, linear_pages: mib * 16, linear_mib: mib, ...extra });
    writeFileSync(join(cal, 'runs', 'w1', 'workerd-validate.json'), JSON.stringify({ item: 'workerd-validate', load1_start: 0, meta: { sha256: pair }, data: [row('small', 50, { accepted: true }), row('stopped', 1023, { accepted: false, refused_at_maximum: true })] }));
  }
  execFileSync('node', [join(cal, 'assemble.mjs'), ...(workerd ? ['--workerd', 'w1'] : []), ...(rerun ? ['--rerun', 'run3'] : [])], { cwd: cal, env: GIT_ENV, stdio: ['ignore', 'ignore', 'ignore'] });
  const results = JSON.parse(readFileSync(join(cal, 'results.json'), 'utf8'));
  const page = join(out, 'page.md');
  writeFileSync(page, REGIONS.map((n) => `<!-- calibration:begin ${n} -->\n<!-- calibration:end ${n} -->\n`).join('\n'));
  execFileSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, stdio: ['ignore', 'ignore', 'ignore'] });
  const text = readFileSync(page, 'utf8');
  const regions = Object.fromEntries(REGIONS.map((n) => [n, text.match(new RegExp(`<!-- calibration:begin ${n} -->\\n([\\s\\S]*?)\\n<!-- calibration:end ${n} -->`))[1]]));
  return { results, regions, projected: [...new Set(projected)], items };
}
