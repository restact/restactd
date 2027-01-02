// Joins two measurement runs (runs/run1, runs/run2: the harness's native items and the Node items)
// into results.json: per-item agreement, the fitted lines, the budget pairs and the 1024 MiB table.
//   node assemble.mjs [--runs run1,run2] [--rerun run3] [--workerd w1,w2]
// It also records `pair_inputs` (inputs.mjs) from the committed HEAD, and refuses to write while an input is uncommitted, so the
// pair measured is the pair that tree builds. A fold of the local anchors leaves it alone: only the release fold checks its pair.
// --rerun is a third run of the points the first two disagreed on; --workerd are the workerd runs (the second is optional).
//   node assemble.mjs --fold-bulk b1,b2,wb1,wb2
// folds bulk-only runs (the native bulk_ops.json, node-bulk.json, workerd-bulk.json) into the tracked results.json as `bulk_ops`, and
// changes nothing else; a run of any other pair is refused.
import { execSync } from 'node:child_process';
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { dirtyPairInputs, pairInputs, repoRoot } from './inputs.mjs';
import { LIMIT as LIM, atLeast, nativeText, aboveLimit, largestNeed, nestingCoefficient } from './trapped.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const runsArg = process.argv.indexOf('--runs');
const [r1, r2] = runsArg > 0 ? process.argv[runsArg + 1].split(',') : ['run1', 'run2'];
const flag = (k) => { const i = process.argv.indexOf(`--${k}`); return i > 0 ? process.argv[i + 1] : null; };
const rerunId = flag('rerun');
const [w1, w2] = (flag('workerd') ?? '').split(',').filter(Boolean);
const MIB = 1024 * 1024, PAGE = 65536;

// Two timings agree within 10 ms when both are under 100 ms, else within 10%.
const agrees = (a, b) => (Math.max(a, b) < 100 ? Math.abs(a - b) <= 10 : Math.abs(a - b) / Math.min(a, b) <= 0.10);
const readJson = (f) => JSON.parse(readFileSync(f, 'utf8'));
const tryJson = (f) => { try { return readJson(f); } catch { return undefined; } };

// results.json carries no machine-identifying path: no string that starts with / or ~, holds a drive letter, or names a scratch directory.
function refusePaths(o, at = '') {
  for (const [k, v] of Object.entries(o ?? {})) {
    if (typeof v === 'string' && (/^[/~]/.test(v) || /[A-Za-z]:\\/.test(v) || /\.superpowers|\.claude\//.test(v))) throw new Error(`results.json would carry a local path at ${at}/${k}`);
    if (v && typeof v === 'object') refusePaths(v, `${at}/${k}`);
  }
}
// The fingerprint to record, taken before anything is computed or written.
function currentPairInputs() {
  const repo = repoRoot(here);
  const dirty = dirtyPairInputs({ repo });
  if (dirty.length) throw new Error(`refusing to write results.json: the pair's inputs have uncommitted changes, so the measured pair is not the committed tree's: ${dirty.join(', ')}`);
  return pairInputs({ repo, rev: 'HEAD' });
}
const writeResults = (results) => {
  const scrub = (o) => { for (const [k, v] of Object.entries(o ?? {})) { if (k === 'variant_dir') o[k] = 'a compiler build with the pool-parity step removed'; else if (v && typeof v === 'object') scrub(v); } };
  scrub(results);
  refusePaths(results);
  writeFileSync(join(here, 'results.json'), JSON.stringify(results, null, 1) + '\n');
};

// The anchors files the harness wrote (runs/anchors-<label>.json), each point compared with the full run's value in `reference`.
const readAnchorsFiles = () => Object.fromEntries(['local', 'release'].map((l) => [l, tryJson(join(here, 'runs', `anchors-${l}.json`))]).filter(([, f]) => f));
function foldAnchors(reference, files, fallback = {}) {
  const out = {};
  for (const label of ['local', 'release']) {
    const f = files[label] ?? fallback[label];
    if (!f) continue;
    const { pair_dir: _dropped, label: _l, ...rest } = f;
    out[label] = { ...rest, points: f.points.map((p) => {
      const r = reference[p.name];
      return r ? { name: p.name, peak_bytes: p.peak_bytes, peak_pages: p.peak_pages, time_ms: p.time_ms, reference_peak_bytes: r.peak_bytes, reference_time_ms: r.time_ms, peak_agrees: Math.ceil(p.peak_bytes / PAGE) === Math.ceil(r.peak_bytes / PAGE), time_agrees: agrees(p.time_ms, r.time_ms) } : p;
    }) };
  }
  return out;
}

// Whether the local and release pairs agree with the full run and with each other: peaks to the page, times by the 10 ms / 10% rule.
function anchorsAgreement({ local, release }) {
  if (!local || !release) return {};
  const byName = (a) => Object.fromEntries(a.points.map((p) => [p.name, p]));
  const [l, r] = [byName(local), byName(release)];
  const rows = Object.keys(l).map((n) => ({ name: n, peaks_equal_to_page: Math.ceil(l[n].peak_bytes / PAGE) === Math.ceil(r[n].peak_bytes / PAGE), times_agree: agrees(l[n].time_ms, r[n].time_ms), local_ms: l[n].time_ms, release_ms: r[n].time_ms }));
  const vsA = (a) => a.points.every((p) => p.peak_agrees && p.time_agrees);
  return { agreement: { local_matches_a: vsA(local), release_matches_a: vsA(release), local_vs_release: { all_peaks_equal: rows.every((x) => x.peaks_equal_to_page), all_times_agree: rows.every((x) => x.times_agree), points: rows } } };
}

// Bulk operations (ADR-0162 H6): one Wasm bulk op runs to completion with no fuel check, so each leg records what one costs in time.
// A run file carries `{ name, time_ms, fuel_charged? }` per item; the join is the median of the runs given (the lower of the two
// middle values when there are two, as the other timings keep the lower of two runs), and an item no run has is reported, not zeroed.
const BULK_ITEMS = ['fill_512mib', 'copy_512mib', 'grow_to_512mib', 'instantiate_512mib'];
const BULK_LEGS = ['native', 'node', 'workerd'];
const BULK_FILE = { native: 'bulk_ops', node: 'node-bulk', workerd: 'workerd-bulk' };
const pairOfRun = (doc) => doc.pair ?? doc.meta?.sha256;
const lowerMedian = (v) => [...v].sort((a, b) => a - b)[Math.floor((v.length - 1) / 2)];
/** `byLeg`: each leg's run documents. Null when no leg has one. */
function joinBulk(byLeg) {
  if (!BULK_LEGS.some((leg) => byLeg[leg]?.length)) return null;
  const bulk_ops = {}, missing = [];
  for (const leg of BULK_LEGS) {
    for (const item of BULK_ITEMS) {
      const rows = (byLeg[leg] ?? []).map((doc) => ({ doc, row: doc.data.find((d) => d.name === item) })).filter((x) => typeof x.row?.time_ms === 'number');
      if (!rows.length) { missing.push(`${leg}/${item}`); continue; }
      const fuel = [...new Set(rows.map((x) => x.row.fuel_charged).filter(Number.isFinite))];
      if (fuel.length > 1) throw new Error(`${leg}/${item}: the runs charged different fuel (${fuel.join(', ')}), so they did not run the same pair`);
      (bulk_ops[leg] ??= {})[item] = { ms: +lowerMedian(rows.map((x) => x.row.time_ms)).toFixed(3), fuel_charged: fuel[0] ?? null, pair_sha256: pairOfRun(rows[0].doc), runs: rows.length, run_ids: rows.map((x) => x.doc.run), runs_ms: rows.map((x) => +x.row.time_ms.toFixed(3)), load1_start: Math.max(...rows.map((x) => x.doc.load1_start)) };
    }
  }
  return { bulk_ops, bulk_ops_missing: missing };
}
/** The bulk run documents of `legs` (leg to run ids), by leg; a leg's file is read when the run has it. */
function bulkDocs(legs) {
  const byLeg = {};
  for (const leg of BULK_LEGS) {
    byLeg[leg] = (legs[leg] ?? []).flatMap((r) => { const doc = tryJson(join(here, 'runs', r, `${BULK_FILE[leg]}.json`)); return doc ? [{ ...doc, run: r }] : []; });
  }
  return byLeg;
}

// --fold-anchors runs/anchors-<label>.json: updates `anchors` in the tracked results.json from that file alone.
const foldArg = flag('fold-anchors');
if (foldArg) {
  const file = readJson(foldArg), tracked = readJson(join(here, 'results.json'));
  if (file.label !== 'local' && file.label !== 'release') throw new Error(`anchors label ${file.label} is not local or release`);
  if (file.label === 'release' && (file.compiler_sha256 !== tracked.pair_sha256.compiler || file.runner_sha256 !== tracked.pair_sha256.runner)) {
    throw new Error(`the release pair (${file.compiler_sha256.slice(0, 12)}, ${file.runner_sha256.slice(0, 12)}) is not the measured pair (${tracked.pair_sha256.compiler.slice(0, 12)}, ${tracked.pair_sha256.runner.slice(0, 12)}): a full re-run is needed`);
  }
  const { agreement: _a, ...held } = tracked.anchors ?? {};
  if (file.label === 'release') tracked.pair_inputs = currentPairInputs();
  tracked.anchors = foldAnchors(tracked.anchors_reference, { [file.label]: file }, held);
  Object.assign(tracked.anchors, anchorsAgreement(tracked.anchors));
  writeResults(tracked);
  console.error(`anchors folded: ${file.label}`);
  process.exit(0);
}
// --fold-bulk run[,run...]: replaces `bulk_ops` in the tracked results.json from those runs alone, and writes nothing else.
const foldBulkArg = flag('fold-bulk');
if (foldBulkArg) {
  const runs = foldBulkArg.split(',').filter(Boolean), tracked = readJson(join(here, 'results.json'));
  const want = tracked.pair_sha256;
  const refuse = (message) => { console.error(message); process.exit(1); };
  if (!want) refuse('results.json records no pair_sha256 for a bulk run to be compared with');
  const byLeg = bulkDocs({ native: runs, node: runs, workerd: runs });
  const bad = BULK_LEGS.flatMap((leg) => byLeg[leg].map((doc) => [doc, pairOfRun(doc)]).filter(([, p]) => !p || p.compiler !== want.compiler || p.runner !== want.runner)
    .map(([doc, p]) => `${doc.run}/${BULK_FILE[leg]} measured ${p ? `${p.compiler.slice(0, 8)}/${p.runner.slice(0, 8)}` : 'no recorded pair'}`));
  if (bad.length) refuse(`a bulk run did not measure the tracked pair ${want.compiler.slice(0, 8)}/${want.runner.slice(0, 8)}: ${bad.join('; ')}`);
  const none = runs.filter((r) => !BULK_LEGS.some((leg) => byLeg[leg].some((d) => d.run === r)));
  if (none.length) refuse(`no bulk file in run ${none.join(', ')}`);
  const joined = joinBulk(byLeg);
  tracked.bulk_ops = joined.bulk_ops;
  tracked.bulk_ops_missing = joined.bulk_ops_missing;
  writeResults(tracked);
  console.error(`bulk folded: ${runs.join(', ')}${joined.bulk_ops_missing.length ? `; missing ${joined.bulk_ops_missing.join(', ')}` : ''}`);
  process.exit(0);
}
const recordedInputs = currentPairInputs();
const readRunAll = (r) => Object.fromEntries(readdirSync(join(here, 'runs', r)).filter((f) => f.endsWith('.json')).map((f) => [f.replace(/\.json$/, ''), JSON.parse(readFileSync(join(here, 'runs', r, f), 'utf8'))]));
// The bulk items have their own join (bulk_ops), not the two-run agreement of the other items.
const readRun = (r) => Object.fromEntries(Object.entries(readRunAll(r)).filter(([k]) => !Object.values(BULK_FILE).includes(k)));
const A = readRun(r1), B = readRun(r2);

// Every run must have measured one pair: a native item records it as `pair`, a Node or workerd item as `meta.sha256`.
// --allow-mixed-pairs lets a set of runs that predate that record be re-assembled; the result says so.
function checkPairs() {
  const byPair = new Map(), unrecorded = [];
  for (const r of [r1, r2, rerunId, w1, w2].filter(Boolean)) {
    for (const [item, x] of Object.entries(readRunAll(r))) {
      const sha = x.pair ?? x.meta?.sha256;
      if (!sha) { unrecorded.push(`${r}/${item}`); continue; }
      const k = `${sha.compiler.slice(0, 8)}/${sha.runner.slice(0, 8)}`;
      byPair.set(k, new Set([...(byPair.get(k) ?? []), r]));
    }
  }
  const described = [...byPair].map(([k, runs]) => `${[...runs].join(',')} on ${k}`);
  const clean = byPair.size === 1 && !unrecorded.length;
  if (!clean && !process.argv.includes('--allow-mixed-pairs')) {
    throw new Error(`the runs did not all measure one pair: ${described.join('; ')}${unrecorded.length ? `; no pair recorded in ${unrecorded.slice(0, 4).join(', ')}${unrecorded.length > 4 ? ' ...' : ''}` : ''}`);
  }
  return { one_pair: clean, pairs: described, unrecorded: unrecorded.length };
}
const pairCheck = checkPairs();
/** The one pair the two runs recorded; undefined when they recorded none or several (`pair_check` lists those). */
function measuredPair(...runs) {
  const pairs = new Map(runs.flatMap((run) => Object.values(run)).map(pairOfRun).filter(Boolean).map((p) => [`${p.compiler}/${p.runner}`, p]));
  return pairs.size === 1 ? [...pairs.values()][0] : undefined;
}
const sh = (c) => execSync(c, { encoding: 'utf8', cwd: here }).trim();

// The existing results.json is read for the pair hashes when no anchors file is present.
const previous = (() => { try { return JSON.parse(readFileSync(join(here, 'results.json'), 'utf8')); } catch { return {}; } })();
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
    // Points to re-run: over 10% apart and over 2 ms; `agrees` is the final judgement.
    if (rel > 0.10 && Math.abs(a - b) > 2) out.times.bad.push({ path, a, b, rel: +rel.toFixed(3), agrees_by_final_rule: agrees(a, b) });
  }
}
const agreement = {};
const disagree = [];
for (const item of Object.keys(A)) {
  if (!(item in B)) { agreement[item] = { note: 'missing in second run' }; continue; }
  const out = { times: { n: 0, bad: [] }, peaks: { n: 0, bad: [] } };
  compare(A[item].data, B[item].data, item, out);
  disagree.push(...out.times.bad);
  agreement[item] = { timings_compared: out.times.n, timings_over_10pct: out.times.bad.length, peaks_compared: out.peaks.n, peaks_off_by_a_page: out.peaks.bad.length, worst_timing_cases: out.times.bad.sort((x, y) => y.rel - x.rel).slice(0, 8), peak_cases: out.peaks.bad.slice(0, 8) };
}

// Third run of the points that disagreed: the two closest of the three decide agreement, and the lower of that pair
// replaces both first-two values, so every fit below uses it.
const walk = (o, parts) => parts.reduce((x, k) => x?.[k], o);
const setAt = (o, parts, v) => { const last = parts.pop(); walk(o, parts)[last] = v; };
const reruns = [];
if (rerunId) {
  const R3 = readRun(rerunId);
  for (const d of disagree) {
    const [item, ...segs] = d.path.split('/');
    // An item's data is a list of points, or an object that holds one (translation_cost.points).
    const nested = !Array.isArray(A[item].data) ? [segs.shift()] : [];
    const [idx, ...rest] = segs;
    const ent = walk(A[item].data, [...nested, idx]), key = ent.name ?? ent.verb;
    // A point with no name (node-hash) is matched by position, and only when the third run lists every point, since a
    // filtered run would shift the positions. A timing of an object that holds no list (baselines) is read by its path.
    const list3 = walk(R3[item]?.data, nested);
    const full = list3 !== undefined && list3.length === walk(A[item].data, nested).length;
    const e3 = key === undefined ? (full ? list3[idx] : undefined) : list3?.find((x) => (x.name ?? x.verb) === key);
    const v3 = e3 ? walk(e3, rest) : undefined;
    if (typeof v3 !== 'number') { reruns.push({ path: d.path, point: key, run1: d.a, run2: d.b, run3: null, agrees: agrees(d.a, d.b), note: 'not re-run' }); continue; }
    const vals = [d.a, d.b, v3];
    const pairs = [[0, 1], [0, 2], [1, 2]].map(([i, j]) => ({ lo: Math.min(vals[i], vals[j]), hi: Math.max(vals[i], vals[j]) })).sort((x, y) => (x.hi - x.lo) / x.lo - (y.hi - y.lo) / y.lo);
    const best = pairs[0];
    reruns.push({ path: d.path, point: key, run1: d.a, run2: d.b, run3: v3, closest_pair: [best.lo, best.hi], final: best.lo, agrees: agrees(best.lo, best.hi), run3_load1_start: R3[item].load1_start });
    setAt(A, [item, 'data', ...nested, idx, ...rest], best.lo);
    setAt(B, [item, 'data', ...nested, idx, ...rest], best.lo);
    // The figures the drivers derived from this timing follow the settled value.
    for (const row of [A, B].map((R) => walk(R[item].data, [...nested, idx]))) {
      if (rest[0] === 'runs') {
        const [small, large] = row.runs;
        row.fuel_per_second_slope = (large.fuel - small.fuel) / ((large.time_ms - small.time_ms) / 1000);
        row.fuel_per_second_large_run = large.fuel / (large.time_ms / 1000);
      } else if (rest[0] === 'hash_ms') row.hash_ms_per_mib = row.hash_ms / row.artifact_mib;
    }
  }
}

// Points of the native VALIDATE items, for the fits and the tables.
const pts = (R, item) => R[item]?.data ?? [];
const allValidate = (R) => ['validate_code_heavy', 'per_function', 'adversarial_shapes', 'pool_parity_shapes'].flatMap((i) => pts(R, i).map((p) => ({ ...p, item: i })));
const best = (name, key, f) => { const x = [A, B].map((R) => allValidate(R).find((p) => p.name === name)).filter(Boolean); return x.length ? f(...x.map((p) => p[key])) : null; };
const merged = allValidate(A).map((p) => ({ ...p, time_ms: best(p.name, 'time_ms', Math.min), peak_bytes: Math.max(p.peak_bytes, best(p.name, 'peak_bytes', Math.max) ?? 0) }));
const compiled = merged.filter((p) => p.compiled !== false && p.name && p.peak_bytes);
// A point the compiler's declared maximum stopped has no measurable peak: it counts at just above the maximum, a lower bound the tables label.
const bytesOf = atLeast;

// Fits. a, c: the trivial verb. b, d: the largest (value - a) / bytes over the ordinary-code points, so the line
// a + b x bytes is at or above every one of them, the real runners included. f: slope per function.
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
const ordinary = compiled.filter((p) => (p.shape === 'code_heavy' || p.shape === 'real') && p.accepted === true);
const bound = (key, base) => ordinary.reduce((m, p) => { const v = (p[key] - base) / p.bytes; return v > m.v ? { v, at: p.name } : m; }, { v: 0 });
const bPeak = bound('peak_bytes', a0), dTime = bound('time_ms', c0);
const codeHeavyOnly = ordinary.filter((p) => p.shape === 'code_heavy');
const bCode = codeHeavyOnly.reduce((m, p) => Math.max(m, (p.peak_bytes - a0) / p.bytes), 0), dCode = codeHeavyOnly.reduce((m, p) => Math.max(m, (p.time_ms - c0) / p.bytes), 0);
const fits = {
  peak_bytes: { a_bytes: a0, b_bound_bytes_per_byte: bPeak.v, b_bound_at: bPeak.at, b_bound_code_heavy: bCode, bound_over: ordinary.map((p) => p.name), f_bytes_per_function: { empty_funcs: perFn('empty_funcs', 'peak_bytes'), empty_funcs_escaped: perFn('empty_funcs_escaped', 'peak_bytes') }, note: 'b_bound is the largest (peak - a) / bytes over bound_over, so a + b x bytes is at or above each of those points; it does not bound the function-dense or nesting shapes, which f and the adversarial table cover. per_shape holds the steepest step between two sizes of each shape, for reading only' },
  time_ms: { c_ms: c0, d_bound_ms_per_byte: dTime.v, d_bound_at: dTime.at, d_bound_code_heavy: dCode, d_ms_per_function: { empty_funcs: perFn('empty_funcs', 'time_ms'), empty_funcs_escaped: perFn('empty_funcs_escaped', 'time_ms') } },
  per_shape: perShape,
};

// Budget pairs: for each budget the largest (size cap, function cap) whose worst measured compile
// peak among the count-accepted points inside both caps stays within it.
const SIZES = [4, 8, 16, 32, 64, 256, 512, 1024, 2048, 4096, 8192, 10240].map((k) => k * 1024);
const FNS = [4096, 8192, 16384, 32752, 49992];
const envelopeOf = (rows) => (size, fn) => { const r = rows.filter((p) => p.bytes <= size && p.functions <= fn), v = Math.max(a0, ...r.map(bytesOf)); return { v, lower: r.some((p) => p.refused_at_maximum && bytesOf(p) === v) }; };
const envelopeCompiled = envelopeOf(compiled), envelopeAccepted = envelopeOf(compiled.filter((p) => p.accepted === true));
const BUDGETS = [{ name: 'workerd 128 MB isolate (122.1 MiB) less the restact-js runner\'s 13 MiB baseline; the compiler\'s own code is not counted', mib: 128e6 / MIB - 13 }, { name: 'Node 512 MiB', mib: 512 }, { name: 'Node 1024 MiB, the default compile memory ceiling', mib: 1024 }, { name: 'Node 2048 MiB', mib: 2048 }];
const pairsFor = (envelope) => BUDGETS.map((b) => ({ ...b, pairs: FNS.map((fn) => { const ok = SIZES.filter((s) => envelope(s, fn).v <= b.mib * MIB), at = ok.length ? envelope(ok[ok.length - 1], fn) : null; return { function_cap: fn, size_cap_bytes: ok.length ? ok[ok.length - 1] : null, worst_peak_mib_at_that_size: at ? +(at.v / MIB).toFixed(1) : null, ...(at?.lower && { worst_is_lower_bound: true }) }; }) }));
// Over every point the count accepts (null: a tiny hostile component already exceeds the budget, so no size cap bounds the peak),
// and over the points VALIDATE finally accepts.
const pairs = { count_accepted_points: pairsFor(envelopeCompiled), validate_accepted_points: pairsFor(envelopeAccepted) };

// The 1024 MiB table: every shape's largest compiler-instance peak, and what became of it.
const shapes = Object.entries(Object.groupBy(compiled, (p) => p.shape)).map(([shape, rows]) => {
  const top = rows.reduce((m, p) => (bytesOf(p) > bytesOf(m) ? p : m));
  return { shape, max_peak_mib: +(bytesOf(top) / MIB).toFixed(1), at: top.name, bytes: top.bytes, functions: top.functions, above_1024_mib: !!top.refused_at_maximum || bytesOf(top) > LIM, ...(top.refused_at_maximum && { at_least: true }), final_outcome: top.accepted === true ? 'accepted' : top.refused_at_maximum ? 'refused at the maximum' : `refused: ${top.refusal?.message?.slice(0, 80) ?? 'trap'}`, outer_cap_hit: !!top.outer_cap_hit };
}).sort((x, y) => y.max_peak_mib - x.max_peak_mib);
const above = aboveLimit(compiled, LIM);
const notCompiled = merged.filter((p) => p.compiled === false).map((p) => ({ name: p.name, refusal: p.refusal?.message?.slice(0, 90) }));
const verdict = {
  limit_mib: 1024,
  compiled_peaks_above_limit: above,
  accepted_artifacts_above_limit: above.filter((p) => p.final.startsWith('accepted')).length,
  shapes,
  refused_by_the_count_before_compiling_no_peak: notCompiled,
};

function anchorsReference() {
  const pick = (rows, name) => rows.find((p) => p.name === name);
  const v = (name, p) => [`VALIDATE ${name}`, { peak_bytes: p.peak_bytes, time_ms: p.time_ms }];
  const heavy = pts(A, 'validate_code_heavy'), adv = pts(A, 'adversarial_shapes');
  const d13 = pts(A, 'd13_run')[0];
  return Object.fromEntries([
    v('trivial verb', A.baselines.data.validate_trivial),
    v('code-heavy 10 MiB', pick(heavy, 'code-heavy 10 MiB')),
    v('nested_br_table_one depth 10000', pick(adv, 'nested_br_table_one depth 10000')),
    v('nested_br_table_one depth 15000', pick(adv, 'nested_br_table_one depth 15000')),
    v('js_runner', pick(heavy, 'js_runner')),
    v('py_runner', pick(heavy, 'py_runner')),
    ['RUN D13: echo, 32 MiB cap, 12 MiB input', { peak_bytes: d13.peak_bytes, time_ms: d13.time_ms }],
  ]);
}

const MIB_ = MIB;
function workerdSection() {
  if (!w1) return undefined;
  const W1 = readRun(w1), W2 = w2 ? readRun(w2) : {};
  const val = W1['workerd-validate']?.data ?? [];
  const native = [...pts(A, 'validate_code_heavy'), ...pts(A, 'adversarial_shapes'), ...pts(A, 'per_function')];
  const compareNative = val.filter((r) => !r.capped && r.linear_bytes).map((r) => {
    const n = native.find((p) => p.name === r.name || p.name === `${r.name}`);
    return n ? { name: r.name, workerd_pages: r.linear_pages, native_pages: n.peak_pages, equal: r.linear_pages === n.peak_pages } : { name: r.name, note: 'no native point of that name' };
  });
  const done = val.filter((r) => !r.capped && r.linear_bytes && !r.refused_at_maximum && !r.trapped);
  const biggest = done.reduce((m, r) => (r.linear_bytes > (m?.linear_bytes ?? 0) ? r : m), null);
  const d13 = W1['workerd-d13']?.data?.[0];
  const mibOf = (n) => +(n / MIB_).toFixed(1);
  const frameBytes = d13 ? 12 * MIB_ + d13.artifact_bytes + 52 + 7 : null;
  return {
    meta: W1['workerd-validate']?.meta ?? W1['workerd-d13']?.meta,
    runs: { first: w1, second: w2 ?? null },
    load1_at_start: Object.fromEntries(Object.entries(W1).map(([k, x]) => [k, { first: x.load1_start, second: W2[k]?.load1_start }])),
    validate: val,
    validate_runs: 'first run only (w1); the hash, fuel and D13 items have a second run',
    validate_vs_native_pages: { compared: compareNative.length, equal: compareNative.filter((c) => c.equal).length, differing: compareNative.filter((c) => c.equal === false), unmatched: compareNative.filter((c) => c.note).length },
    hash_cost: { first: W1['workerd-hash']?.data.map((x) => ({ artifact_mib: x.artifact_mib, ms_per_mib: x.hash_ms_per_mib })), second: W2['workerd-hash']?.data.map((x) => ({ artifact_mib: x.artifact_mib, ms_per_mib: x.hash_ms_per_mib })), method: 'RUN with a wrong expected hash minus RUN with a bad header version, timed over HTTP, minimum of 9 interleaved each; the frame transfer cancels' },
    inner_fuel_per_second: { first: W1['workerd-fuel']?.data.map((x) => ({ verb: x.verb, slope: x.fuel_per_second_slope })), second: W2['workerd-fuel']?.data.map((x) => ({ verb: x.verb, slope: x.fuel_per_second_slope })) },
    d13_case: { first: W1['workerd-d13']?.data, second: W2['workerd-d13']?.data },
    isolate_memory: {
      completed_above_128_mib: biggest ? biggest.linear_mib > 128 : null,
      largest_completed_point: biggest && { name: biggest.name, linear_mib: biggest.linear_mib, rss_peak_delta_mib: biggest.rss_peak_delta_mib },
      method: "workerd's own process: VmHWM of the workerd process, reset before each call, minus its VmRSS before; and the instance's linear memory reported by the Worker",
      d13_measured_rss_peak_delta_mib: d13 && mibOf(d13.rss_peak_delta_bytes),
      d13_estimate_mib: d13 && { label: 'ESTIMATE, not a measurement', linear_peak_a: mibOf(d13.linear_bytes), frame_buffer: mibOf(frameBytes), restact_js_baseline: 13, total: mibOf(d13.linear_bytes + frameBytes + 13 * MIB_), total_with_output_copy: mibOf(d13.linear_bytes + frameBytes + 12 * MIB_ + 13 * MIB_) },
    },
    budget_pairs_128_mb_isolate: pairs.validate_accepted_points[0],
    budget_pairs_128_mb_isolate_count_accepted: pairs.count_accepted_points[0],
  };
}

const reference = anchorsReference();
const anchors = foldAnchors(reference, readAnchorsFiles(), previous.anchors);


// The published value of every figure the page shows, chosen by the selection rule: the lower of two agreeing
// runs; where the first two disagree, the re-run's lower of the closest two (already folded into both runs
// above). A workerd run counts only if it started below a 1-minute load of 4. `from` says which runs fed it.
const LOAD_BAR = 4;
/** `paths`: the timing's path in the runs, and that of any timing it is derived from. */
function lower(paths, a, b) {
  if (typeof a !== 'number' || typeof b !== 'number') return { value: a ?? b, from: a == null ? 'second' : 'first' };
  const rerun = reruns.find((r) => paths.includes(r.path));
  return { value: Math.min(a, b), from: rerun && rerun.run3 !== null ? 'third (closest pair)' : a <= b ? 'first' : 'second', agrees: rerun ? rerun.agrees : agrees(a, b) };
}
const named = (R, item) => Object.fromEntries(pts(R, item).map((p) => [p.name ?? p.verb, p]));
function publishedNative(item, key = 'time_ms') {
  const [fa, fb] = [named(A, item), named(B, item)];
  return Object.fromEntries(Object.keys(fa).map((n, i) => [n, lower([`${item}/${i}/${key}`], fa[n][key], fb[n]?.[key])]));
}
const counted = (W, item) => (W[item] && W[item].load1_start < LOAD_BAR ? W[item].data : null);
function published() {
  const W1 = w1 ? readRun(w1) : {}, W2 = w2 ? readRun(w2) : {};
  const wd = (item) => [counted(W1, item), counted(W2, item)];
  const nativeT = publishedNative('validate_code_heavy'), nodeT = publishedNative('node-validate', 'warm_ms');
  const [wv] = wd('workerd-validate');
  const rows = pts(A, 'validate_code_heavy').map((p) => ({ name: p.name, bytes: p.bytes, functions: p.functions, peak_bytes: merged.find((m) => m.name === p.name).peak_bytes, native: nativeT[p.name], node: nodeT[p.name], workerd: wv?.find((x) => x.name === p.name) && { value: wv.find((x) => x.name === p.name).warm_ms, from: 'workerd run ' + w1 } }));
  const hashOf = (item) => Object.fromEntries(pts(A, item).map((x, i) => [x.artifact_mib, lower([`${item}/${i}/hash_ms`, `${item}/${i}/hash_ms_per_mib`], x.hash_ms_per_mib, pts(B, item)[i].hash_ms_per_mib)]));
  const wHash = wd('workerd-hash').filter(Boolean);
  const wFuel = wd('workerd-fuel').filter(Boolean);
  const wD13 = wd('workerd-d13').filter(Boolean);
  const d13Of = (R, key) => lower([`${R}/0/${key}`], pts(A, R)[0][key], pts(B, R)[0][key]);
  return {
    rule: 'lower of two agreeing runs; a third run only where the first two disagree; workerd runs count only below a 1-minute load of 4',
    validate_code_heavy: rows,
    hash_ms_per_mib: { native: hashOf('hash_cost'), node: hashOf('node-hash'), workerd: wHash.length ? Object.fromEntries(wHash[0].map((x, i) => [x.artifact_mib, { value: Math.min(...wHash.map((d) => d[i].hash_ms_per_mib)), runs_counted: wHash.length }])) : null },
    fuel_per_second: { native: pts(A, 'inner_fuel_per_second').map((x, i) => ({ verb: x.verb, value: Math.min(x.fuel_per_second_slope, pts(B, 'inner_fuel_per_second')[i].fuel_per_second_slope) })), node: pts(A, 'node-fuel').map((x, i) => ({ verb: x.verb, value: Math.min(x.fuel_per_second_slope, pts(B, 'node-fuel')[i].fuel_per_second_slope) })), workerd: wFuel.length ? wFuel[0].map((x, i) => ({ verb: x.verb, value: Math.min(...wFuel.map((d) => d[i].fuel_per_second_slope)), runs_counted: wFuel.length })) : null },
    d13_time_ms: { native: d13Of('d13_run', 'time_ms'), node: d13Of('node-d13', 'warm_ms'), workerd: wD13.length ? { value: Math.min(...wD13.map((d) => d[0].warm_ms)), runs_counted: wD13.length } : null },
    adversarial_time_ms: publishedNative('adversarial_shapes'),
    per_function_time_ms: publishedNative('per_function'),
  };
}
const publishedValues = published();
const unresolvedPublished = Object.entries(publishedValues).flatMap(([k, v]) => (v && typeof v === 'object' && !Array.isArray(v) ? Object.entries(v) : []).filter(([, x]) => x && x.agrees === false).map(([n]) => `${k}/${n}`));

// Figures the page's prose states, computed here so the page renders them instead of carrying them by hand.
function factsOf() {
  const mibOf = (n) => +(n / MIB).toFixed(1);
  const nodeRows = (A['node-validate']?.data ?? []).map((n) => ({ n, nat: merged.find((m) => m.name === n.name) })).filter((x) => x.nat);
  const diffs = nodeRows.map((x) => ({ name: x.n.name, mib: (x.n.linear_bytes - x.nat.peak_bytes) / MIB }));
  const hi = diffs.reduce((m, d) => (d.mib > m.mib ? d : m)), lo = diffs.reduce((m, d) => (d.mib < m.mib ? d : m));
  const nodeAt = (name) => mibOf(nodeRows.find((x) => x.n.name === name).n.linear_bytes), natAt = (name) => mibOf(merged.find((m) => m.name === name).peak_bytes);
  const nest = pts(A, 'adversarial_shapes').filter((p) => /^nested_br_table/.test(p.shape) && (p.accepted === true || p.refused_at_maximum));
  const pct = nest.filter((p) => p.accepted === true && p.native?.rss_growth_bytes).map((p) => ({ name: p.name, pct: Math.abs(p.native.rss_growth_bytes / p.peak_bytes - 1) * 100 }));
  // A point that hit the outer cap, or whose native child hit its cap, needed the most; one stopped at the compiler's maximum needed more than 1024 MiB.
  const largest = largestNeed(compiled);
  const peakDisagree = Object.values(agreement).reduce((t, a) => t + (a.peaks_off_by_a_page ?? 0), 0);
  const coefficient = nestingCoefficient(nest);
  const refusedNest = nest.filter((p) => p.refused_at_maximum);
  return {
    node_vs_native_peak_mib: { highest: { ...hi, mib: +hi.mib.toFixed(1), node_mib: nodeAt(hi.name), native_mib: natAt(hi.name) }, lowest: { ...lo, mib: +lo.mib.toFixed(1) }, compared: diffs.length },
    peak_disagreements_between_runs: peakDisagree,
    unresolved_timings: reruns.filter((r) => r.agrees === false).map((r) => ({ point: r.point, path: r.path, run1: r.run1, run2: r.run2, run3: r.run3 })),
    native_child_rss_vs_peak: { max_pct: +Math.max(...pct.map((x) => x.pct)).toFixed(2), points_with: pct.length, points_without: nest.filter((p) => p.accepted === true && !p.native?.rss_growth_bytes).map((p) => p.name), ...(refusedNest.length && { refused_with_native: refusedNest.filter((p) => p.native?.rss_growth_bytes != null).map((p) => p.name), refused_without_native: refusedNest.filter((p) => p.native?.rss_growth_bytes == null).map((p) => p.name) }) },
    nesting_bytes_per_depth_squared: coefficient.value == null ? null : +coefficient.value.toFixed(2),
    ...(coefficient.native && { nesting_coefficient_from_native_child: true }),
    ...(coefficient.missing && { nesting_coefficient_missing: coefficient.missing }),
    crashes: compiled.filter((p) => p.trapped === true).map((p) => p.name),
    largest_need: largest,
    above_1024: { total: above.length, accepted: above.filter((p) => p.final.startsWith('accepted')).map((p) => p.name), refused: above.filter((p) => p.final.startsWith('refused after')).map((p) => p.name), at_maximum: above.filter((p) => p.final.startsWith('refused at the maximum')).map((p) => p.name), native_compile_child: Object.fromEntries(above.filter((p) => p.native_compile_child).map((p) => [p.name, p.native_compile_child])) },
  };
}
const facts = factsOf();
// Every shape family that goes past the line a + b x bytes (b over the code-heavy points and the two runners): its worst
// (peak - a) / bytes over all count-accepted points.
const pastBound = (() => {
  const by = {};
  for (const p of compiled) {
    if (p.shape === 'code_heavy' || p.shape === 'real' || !p.bytes) continue;
    const v = (bytesOf(p) - a0) / p.bytes;
    if (!by[p.shape] || v > by[p.shape].bytes_per_byte) by[p.shape] = { shape: p.shape, bytes_per_byte: +v.toFixed(1), at: p.name, bytes: p.bytes, peak_mib: +(bytesOf(p) / MIB).toFixed(1), ...(p.refused_at_maximum && { at_least: true, native_compile_child: nativeText(p) }) };
  }
  return Object.values(by).filter((x) => x.bytes_per_byte > bPeak.v).sort((x, y) => y.bytes_per_byte - x.bytes_per_byte);
})();

const bulk = joinBulk(bulkDocs({ native: [r1, r2, rerunId].filter(Boolean), node: [r1, r2, rerunId].filter(Boolean), workerd: [w1, w2].filter(Boolean) }));

const results = {
  generated: new Date().toISOString().slice(0, 10),
  runs: { first: r1, second: r2 },
  versions: {
    wasmtime: (readFileSync(join(here, '../harness/Cargo.lock'), 'utf8').match(/name = "wasmtime"\nversion = "([^"]+)"/) ?? [])[1],
    node: A['node-validate']?.meta.node ?? A['node-d13']?.meta.node, v8: A['node-d13']?.meta.v8,
    jco: A['node-d13']?.meta.jco, preview2_shim: JSON.parse(readFileSync(join(here, 'node/node_modules/@bytecodealliance/preview2-shim/package.json'), 'utf8')).version,
    cpu: sh("lscpu | sed -n 's/^Model name:[ \\t]*//p'"), rustc: sh('rustc --version'),
  },
  // The release build's pair when its anchors are recorded, else the local build's; the measured pair is the one every figure above was taken on.
  pair_sha256: anchors.release ? { compiler: anchors.release.compiler_sha256, runner: anchors.release.runner_sha256 } : previous.pair_sha256,
  pair_inputs: recordedInputs,
  local_build_sha256: anchors.local ? { compiler: anchors.local.compiler_sha256, runner: anchors.local.runner_sha256 } : previous.local_build_sha256,
  pair_check: pairCheck,
  measured_pair_sha256_ab: measuredPair(A, B),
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
  reruns: { run: rerunId, selection: 'points over 10% and over 2 ms apart in the first two runs', judgement: 'two closest of three; under 100 ms within 10 ms, else within 10%; final is the lower of that pair, and replaces both runs\' value in items.*.first and items.*.second at that point (the three raw values are here)', points: reruns, unresolved: reruns.filter((r) => r.agrees === false).length },
  anchors_reference: reference,
  anchors: Object.keys(anchors).length ? { ...anchors, ...anchorsAgreement(anchors) } : undefined,
  workerd: workerdSection(),
  facts,
  past_bound: { line_b: bPeak.v, shapes: pastBound },
  published: publishedValues,
  published_unresolved: unresolvedPublished,
  ...bulk,
};
writeResults(results);
if ([A, B].some((R) => R.translation_cost?.data.points.some((p) => p.without_pool_parity == null))) {
  console.error('translation_cost: without_pool_parity was not measured; build the variant and set CALIBRATION_VARIANT_DIR (README.md, "A full re-run")');
}
console.error(`results.json written: ${Object.keys(results.items).length} items; ${above.length} compiled points above 1024 MiB; agreement: ${Object.entries(agreement).map(([k, v]) => `${k} t${v.timings_over_10pct ?? '?'}/p${v.peaks_off_by_a_page ?? '?'}`).join(' ')}`);
