// Joins two measurement runs (runs/run1, runs/run2: the harness's native items and the Node items)
// into results.json: per-item agreement, the fitted lines, the budget pairs and the 1024 MiB table.
//   node assemble.mjs [--runs run1,run2]
import { execSync } from 'node:child_process';
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const runsArg = process.argv.indexOf('--runs');
const [r1, r2] = runsArg > 0 ? process.argv[runsArg + 1].split(',') : ['run1', 'run2'];
const MIB = 1024 * 1024, PAGE = 65536;
const readRun = (r) => Object.fromEntries(readdirSync(join(here, 'runs', r)).filter((f) => f.endsWith('.json')).map((f) => [f.replace(/\.json$/, ''), JSON.parse(readFileSync(join(here, 'runs', r, f), 'utf8'))]));
const A = readRun(r1), B = readRun(r2);
const sh = (c) => execSync(c, { encoding: 'utf8', cwd: here }).trim();

// Timings agree within 10% (a floor of 2 ms keeps sub-millisecond jitter from deciding it); peaks to the page.
const TIME_KEY = /(^|_)time_ms$|(^|_)(cold|warm|hash|skip)_ms$|_arm_ms$|^hash_ms(_per_mib)?$/;
const PEAK_KEY = /peak_bytes$|^linear_bytes$/;
function compare(a, b, path, out) {
  if (a && typeof a === 'object' && b && typeof b === 'object') {
    for (const k of Object.keys(a)) { if (k in b) compare(a[k], b[k], `${path}/${k}`, out); }
    return;
  }
  const key = path.split('/').pop();
  if (typeof a !== 'number' || typeof b !== 'number') return;
  if (PEAK_KEY.test(key)) { out.peaks.n++; if (Math.abs(a - b) > PAGE) out.peaks.bad.push({ path, a, b }); }
  else if (TIME_KEY.test(key)) {
    out.times.n++;
    const rel = Math.abs(a - b) / Math.min(a, b);
    if (rel > 0.10 && Math.abs(a - b) > 2) out.times.bad.push({ path, a, b, rel: +rel.toFixed(3) });
  }
}
const agreement = {};
for (const item of Object.keys(A)) {
  if (!(item in B)) { agreement[item] = { note: 'missing in second run' }; continue; }
  const out = { times: { n: 0, bad: [] }, peaks: { n: 0, bad: [] } };
  compare(A[item].data, B[item].data, item, out);
  agreement[item] = { timings_compared: out.times.n, timings_over_10pct: out.times.bad.length, peaks_compared: out.peaks.n, peaks_off_by_a_page: out.peaks.bad.length, worst_timing_cases: out.times.bad.sort((x, y) => y.rel - x.rel).slice(0, 8), peak_cases: out.peaks.bad.slice(0, 8) };
}

// Points of the native VALIDATE items, for the fits and the tables.
const pts = (R, item) => R[item]?.data ?? [];
const allValidate = (R) => ['validate_code_heavy', 'per_function', 'adversarial_shapes', 'pool_parity_shapes'].flatMap((i) => pts(R, i).map((p) => ({ ...p, item: i })));
const best = (name, key, f) => { const x = [A, B].map((R) => allValidate(R).find((p) => p.name === name)).filter(Boolean); return x.length ? f(...x.map((p) => p[key])) : null; };
const merged = allValidate(A).map((p) => ({ ...p, time_ms: best(p.name, 'time_ms', Math.min), peak_bytes: Math.max(p.peak_bytes, best(p.name, 'peak_bytes', Math.max) ?? 0) }));
const compiled = merged.filter((p) => p.compiled !== false && p.name && p.peak_bytes);

// Fits. a, c: the trivial verb. b, d: the steepest slope across sizes of any shape that stays within
// 1 GiB (the shapes above it are step-shaped, reported in the 1024 MiB table). f: slope per function.
const triv = A.baselines.data.validate_trivial;
const a0 = triv.peak_bytes, c0 = triv.time_ms;
const slopes = (rows, k) => { const r = [...rows].sort((x, y) => x.bytes - y.bytes); let m = { v: 0 }; for (let i = 1; i < r.length; i++) { const db = r[i].bytes - r[i - 1].bytes; if (db >= 4096) { const v = (r[i][k] - r[i - 1][k]) / db; if (v > m.v) m = { v, from: r[i - 1].name, to: r[i].name }; } } return m; };
// Only artifacts VALIDATE produces, and not the shapes whose size is their function count (fitted by f).
const FUNCTION_SHAPES = /^(empty_funcs|empty_funcs_escaped|escaped_funcs|adapters_.*)$/;
const byShape = Object.groupBy(compiled.filter((p) => p.accepted === true && !FUNCTION_SHAPES.test(p.shape)), (p) => p.shape);
const perShape = Object.entries(byShape).map(([shape, rows]) => ({ shape, peak_per_byte: slopes(rows, 'peak_bytes'), time_per_byte_ms: slopes(rows, 'time_ms') }));
const worst = (k) => perShape.reduce((m, s) => (s[k].v > (m?.[k].v ?? -1) ? s : m), null);
const funcRows = (shape) => merged.filter((p) => p.shape === shape && p.accepted === true).sort((x, y) => x.functions - y.functions);
const perFn = (shape, k) => { const r = funcRows(shape); const l = r[r.length - 1], f = r[0]; return (l[k] - f[k]) / (l.functions - f.functions); };
const fits = {
  peak_bytes: { a_bytes: a0, b_bytes_per_byte: worst('peak_per_byte')?.peak_per_byte.v, b_from_shape: worst('peak_per_byte')?.shape, f_bytes_per_function: { empty_funcs: perFn('empty_funcs', 'peak_bytes'), empty_funcs_escaped: perFn('empty_funcs_escaped', 'peak_bytes') }, note: 'b is the steepest step between two measured sizes of any one shape; a shape whose peak saturates (nested_br_table) makes the line an upper bound only for the sizes measured' },
  time_ms: { c_ms: c0, d_ms_per_byte: worst('time_per_byte_ms')?.time_per_byte_ms.v, d_from_shape: worst('time_per_byte_ms')?.shape, d_ms_per_function: { empty_funcs: perFn('empty_funcs', 'time_ms'), empty_funcs_escaped: perFn('empty_funcs_escaped', 'time_ms') } },
  per_shape: perShape,
};

// Budget pairs: for each budget the largest (size cap, function cap) whose worst measured compile
// peak among the count-accepted points inside both caps stays within it.
const SIZES = [4, 8, 16, 32, 64, 256, 512, 1024, 2048, 4096, 8192, 10240].map((k) => k * 1024);
const FNS = [4096, 8192, 16384, 32752, 49992];
const envelopeOf = (rows) => (size, fn) => Math.max(a0, ...rows.filter((p) => p.bytes <= size && p.functions <= fn).map((p) => p.peak_bytes));
const envelopeCompiled = envelopeOf(compiled), envelopeAccepted = envelopeOf(compiled.filter((p) => p.accepted === true));
const BUDGETS = [{ name: 'restact-js workerd isolate (128 MB isolate minus the 13 MiB runner baseline)', mib: 128 - 13 }, { name: 'Node, 512 MiB', mib: 512 }, { name: 'Node, 1024 MiB (RESTACT_COMPILE_MAX_MEMORY_MB default)', mib: 1024 }, { name: 'Node, 2048 MiB', mib: 2048 }];
const pairsFor = (envelope) => BUDGETS.map((b) => ({ ...b, pairs: FNS.map((fn) => { const ok = SIZES.filter((s) => envelope(s, fn) <= b.mib * MIB); return { function_cap: fn, size_cap_bytes: ok.length ? ok[ok.length - 1] : null, worst_peak_mib_at_that_size: ok.length ? +(envelope(ok[ok.length - 1], fn) / MIB).toFixed(1) : null }; }) }));
// Over every point the count accepts (null: a tiny hostile component already exceeds the budget, so no size cap bounds the peak),
// and over the points VALIDATE finally accepts.
const pairs = { count_accepted_points: pairsFor(envelopeCompiled), validate_accepted_points: pairsFor(envelopeAccepted) };

// The 1024 MiB table: every shape's largest compiler-instance peak, and what became of it.
const LIM = 1024 * MIB;
const shapes = Object.entries(Object.groupBy(compiled, (p) => p.shape)).map(([shape, rows]) => {
  const top = rows.reduce((m, p) => (p.peak_bytes > m.peak_bytes ? p : m));
  return { shape, max_peak_mib: +(top.peak_bytes / MIB).toFixed(1), at: top.name, bytes: top.bytes, functions: top.functions, above_1024_mib: top.peak_bytes > LIM, final_outcome: top.accepted === true ? 'accepted' : `refused: ${top.refusal?.message?.slice(0, 80) ?? 'trap'}`, outer_cap_hit: !!top.outer_cap_hit };
}).sort((x, y) => y.max_peak_mib - x.max_peak_mib);
const above = compiled.filter((p) => p.peak_bytes > LIM).map((p) => ({ name: p.name, bytes: p.bytes, functions: p.functions, peak_mib: +(p.peak_bytes / MIB).toFixed(1), count_accepted: true, final: p.accepted === true ? 'accepted (an artifact is produced)' : `refused after compiling: ${(p.refusal?.message ?? '').slice(0, 90)}`, outer_cap_hit: !!p.outer_cap_hit }));
const notCompiled = merged.filter((p) => p.compiled === false).map((p) => ({ name: p.name, refusal: p.refusal?.message?.slice(0, 90) }));
const verdict = {
  limit_mib: 1024,
  compiled_peaks_above_limit: above,
  accepted_artifacts_above_limit: above.filter((p) => p.final.startsWith('accepted')).length,
  shapes,
  refused_by_the_count_before_compiling_no_peak: notCompiled,
};

const results = {
  generated: new Date().toISOString().slice(0, 10),
  runs: { first: r1, second: r2 },
  versions: {
    wasmtime: (readFileSync(join(here, '../harness/Cargo.lock'), 'utf8').match(/name = "wasmtime"\nversion = "([^"]+)"/) ?? [])[1],
    node: A['node-validate']?.meta.node ?? A['node-d13']?.meta.node, v8: A['node-d13']?.meta.v8,
    jco: A['node-d13']?.meta.jco, preview2_shim: JSON.parse(readFileSync(join(here, 'node/node_modules/@bytecodealliance/preview2-shim/package.json'), 'utf8')).version,
    cpu: sh("lscpu | sed -n 's/^Model name:[ \\t]*//p'"), rustc: sh('rustc --version'),
  },
  pair_sha256: A['node-d13']?.meta.sha256,
  load1_at_start: Object.fromEntries(Object.entries(A).map(([k, v]) => [k, { first: v.load1_start, second: B[k]?.load1_start }])),
  agreement,
  items: Object.fromEntries(Object.keys(A).map((k) => [k, { first: A[k].data, second: B[k]?.data }])),
  fits,
  ten_mib_point: { native: A.validate_code_heavy.data.find((p) => p.name === 'code-heavy 10 MiB'), node: A['node-validate']?.data.find((x) => x.name === 'code-heavy 10 MiB') },
  d13_case: { native: A.d13_run.data, node: A['node-d13']?.data },
  hash_cost: { native: A.hash_cost.data.map((x) => ({ artifact_mib: x.artifact_mib, ms_per_mib: x.hash_ms_per_mib })), node: A['node-hash']?.data.map((x) => ({ artifact_mib: x.artifact_mib, ms_per_mib: x.hash_ms_per_mib })), method: 'a wrong expected hash (hashes, then stops) minus a bad header version (stops before hashing), minimum of 9 interleaved runs each' },
  inner_fuel_per_second: { native: A.inner_fuel_per_second.data.map((x) => ({ verb: x.verb, slope: x.fuel_per_second_slope })), node: A['node-fuel']?.data.map((x) => ({ verb: x.verb, slope: x.fuel_per_second_slope })) },
  budget_pairs: pairs,
  vs_1024_mib: verdict,
};
writeFileSync(join(here, 'results.json'), JSON.stringify(results, null, 1) + '\n');
console.error(`results.json written: ${Object.keys(results.items).length} items; ${above.length} compiled points above 1024 MiB; agreement: ${Object.entries(agreement).map(([k, v]) => `${k} t${v.timings_over_10pct ?? '?'}/p${v.peaks_off_by_a_page ?? '?'}`).join(' ')}`);
