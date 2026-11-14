// Runs assemble.mjs and render.mjs on synthetic runs rebuilt from fixtures/items.json, in a temp copy of the tooling,
// so the tests do not need runs/ (gitignored) or a measured pair. `project` makes every compiler point whose old peak was
// above the declared 1024 MiB maximum come back as the new compiler build records it: stopped at the maximum.
import { cpSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const MIB = 1024 * 1024, MAX = 1024 * MIB;
const VALIDATE = new Set(['validate_code_heavy', 'per_function', 'adversarial_shapes', 'pool_parity_shapes']);
const MEMORY = 'compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)';
export const REGIONS = ['nestingfacts', 'nesting', 'pastbound', 'budget', 'budgetfacts'];

/** `crash`: also add one point that trapped with no memory marker. */
export function build({ project = false, crash = false } = {}) {
  const out = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'calibration-synthetic.'));
  const cal = join(out, 'calibration');
  mkdirSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim'), { recursive: true });
  mkdirSync(join(out, 'harness'), { recursive: true });
  for (const f of ['assemble.mjs', 'trapped.mjs', 'render.mjs']) cpSync(join(here, f), join(cal, f));
  cpSync(join(here, '../wasm-runner.json'), join(out, 'wasm-runner.json'));
  cpSync(join(here, '../harness/Cargo.lock'), join(out, 'harness/Cargo.lock'));
  writeFileSync(join(cal, 'node/node_modules/@bytecodealliance/preview2-shim/package.json'), '{"version":"0.0.0"}');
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
  execFileSync('node', [join(cal, 'assemble.mjs')], { cwd: cal, stdio: ['ignore', 'ignore', 'ignore'] });
  const results = JSON.parse(readFileSync(join(cal, 'results.json'), 'utf8'));
  const page = join(out, 'page.md');
  writeFileSync(page, REGIONS.map((n) => `<!-- calibration:begin ${n} -->\n<!-- calibration:end ${n} -->\n`).join('\n'));
  execFileSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, stdio: ['ignore', 'ignore', 'ignore'] });
  const text = readFileSync(page, 'utf8');
  const regions = Object.fromEntries(REGIONS.map((n) => [n, text.match(new RegExp(`<!-- calibration:begin ${n} -->\\n([\\s\\S]*?)\\n<!-- calibration:end ${n} -->`))[1]]));
  return { results, regions, projected: [...new Set(projected)], items };
}
