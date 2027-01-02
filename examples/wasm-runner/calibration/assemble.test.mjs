// node --test assemble.test.mjs
// assemble.mjs and render.mjs on synthetic runs (synthetic.mjs): data the tooling already handled must render as it did,
// and data the declared 1024 MiB maximum changes (points stopped at it) must read true.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { build, writeBulkRun, GIT_ENV, REGIONS, PAIR, BULK_ITEMS, BULK_LEGS, BULK_MEDIAN_MS, BULK_FUEL, BULK_RUN_OFFSETS } from './synthetic.mjs';
import { mibN } from './trapped.mjs';

const MIB = 1024 * 1024;
const golden = JSON.parse(readFileSync(new URL('./fixtures/regions-unprojected.json', import.meta.url), 'utf8'));

test('data with no point stopped at the maximum renders the regions it was blessed with', () => {
  const { regions } = build();
  for (const n of REGIONS) assert.equal(regions[n], golden[n], n);
});

test('runs without the compiler variant are named, and runs with it are not', () => {
  const without = build({ noVariant: true });
  assert.ok(without.results.items.translation_cost.first.points.every((p) => p.without_pool_parity === null));
  assert.match(without.log, /without_pool_parity.*CALIBRATION_VARIANT_DIR/);
  assert.doesNotMatch(build().log, /CALIBRATION_VARIANT_DIR/);
});

const P = build({ project: true, crash: true });
const names = (l) => l.map((x) => x.name ?? x);
const refused = P.results.items.adversarial_shapes.first.filter((p) => p.refused_at_maximum);
const nativeOf = (name) => P.items.adversarial_shapes.first.find((p) => p.name === name)?.native;

test('every point refused at the maximum is above 1024 MiB, whatever its native figure', () => {
  const f = P.results.facts.above_1024;
  assert.ok(P.projected.length >= 8, 'the fixture projects points');
  assert.equal(f.total, P.projected.length);
  assert.deepEqual([...f.at_maximum].sort(), [...P.projected].sort());
  // A native child capped at 8 GiB, and one that grew less than the maximum, are both in the list.
  assert.ok(f.at_maximum.includes('table_filled 2 MiB'));
  assert.ok(P.projected.some((n) => (nativeOf(n)?.rss_growth_bytes ?? Infinity) < 1024 * MIB && nativeOf(n)), 'a native figure below 1024 MiB');
});

test('the largest need is the capped native child, and no sentence prints an empty list', () => {
  assert.equal(P.results.facts.largest_need.name, 'table_filled 2 MiB');
  assert.match(P.regions.nestingfacts, /table_filled 2 MiB`: .*more than 8 GiB.*compile child/);
  for (const n of REGIONS) assert.doesNotMatch(P.regions[n], /\(\)|null|NaN|undefined/, n);
  assert.match(P.regions.nestingfacts, /accepts none and refuses after compiling none/);
});

test('a native figure is never published as the compiler peak', () => {
  const grown = [...new Set(P.projected.map((n) => nativeOf(n)?.rss_growth_bytes).filter((b) => b > 1024 * MIB))].map((b) => mibN(b / MIB));
  assert.ok(grown.length);
  // Beside a refused point the native figure is allowed, under its own name; anywhere else it is a peak.
  const unlabelled = (n) => P.regions[n].replace(/ \(restactd's compile child: [^)]*\)/g, '');
  for (const n of ['pastbound', 'budgetfacts', 'budget']) for (const g of grown) assert.ok(!unlabelled(n).includes(g), `${n} carries ${g}`);
  assert.match(P.regions.pastbound, /at least [\d.,]+ MiB \(restactd's compile child: /);
  assert.match(P.regions.nestingfacts, /`table_filled 2 MiB` \(restactd's compile child: >8 GiB \(capped\)\)/);
  const peaks = [...P.results.vs_1024_mib.shapes, ...P.results.past_bound.shapes];
  assert.ok(peaks.every((s) => (s.max_peak_mib ?? s.peak_mib) <= 1024), 'a figure past the maximum is a native one');
  const refusedShapes = P.results.vs_1024_mib.shapes.filter((s) => s.final_outcome === 'refused at the maximum');
  assert.ok(refusedShapes.length && refusedShapes.every((s) => s.above_1024_mib === true));
  for (const line of P.regions.pastbound.split('\n').filter((l) => P.projected.some((n) => l.includes(`${n},`)))) assert.match(line, /at least/);
  assert.match(P.regions.budgetfacts, /at least/);
});

test('the nesting table and list say which points were refused at the maximum', () => {
  const rows = P.regions.nesting.split('\n').slice(2);
  const nest = refused.filter((p) => /^nested_br_table_one depth/.test(p.name));
  assert.ok(nest.length >= 3);
  for (const p of nest) assert.match(rows.find((r) => r.includes(`| ${p.param.toLocaleString('en-US')} |`)), /refused at the maximum/);
  assert.ok(!P.regions.nesting.includes('1,023.9 MiB'));
  assert.match(P.regions.nestingfacts, /`nested_br_table` \(a few functions\): [^\n]*refused at the maximum/);
});

test('the agreement figure names the points it was computed on and the ones it was not', () => {
  const f = P.results.facts.native_child_rss_vs_peak;
  assert.match(P.regions.nestingfacts, new RegExp(`at the ${f.points_with} nesting points the compiler completed`));
  assert.ok(f.refused_with_native.length);
  assert.match(P.regions.nestingfacts, /have a native figure but no compiler peak to compare it with: [^\n]*`nested_br_table_one depth 25000`/);
});

test('a trap with no memory marker is listed as a crash, not as refused at the maximum', () => {
  assert.deepEqual(P.results.facts.crashes, ['crash probe']);
  assert.ok(!P.results.facts.above_1024.at_maximum.includes('crash probe'));
  assert.match(P.regions.nestingfacts, /no memory marker.*`crash probe`/);
});

test('the coefficient comes from the native child at depth 25,000 and says what it is', () => {
  assert.match(P.regions.nestingfacts, /about [\d.]+ bytes times depth squared at the deepest point, as restactd's compile child measured it/);
});

test("the workerd section does not count a point stopped at the maximum as completed", () => {
  const w = build({ project: true, workerd: true }).results.workerd.isolate_memory;
  assert.equal(w.largest_completed_point.name, "small");
  assert.equal(w.completed_above_128_mib, false);
});

test('a third run settles a point whose item keeps its points under a key', () => {
  const R = build({ rerun: true }).results.reruns.points.filter((p) => p.path === 'translation_cost/points/0/with_pool_parity/time_ms');
  assert.equal(R.length, 1);
  assert.equal(R[0].run3, 1050);
  assert.equal(R[0].final, 1000);
  assert.equal(R[0].agrees, true);
});

test('a third run settles a point with no name by its position, not by the first unnamed row', () => {
  const R = build({ rerunUnnamed: true }).results.reruns.points.filter((p) => p.path === 'node-hash/2/skip_arm_ms');
  assert.equal(R.length, 1);
  assert.equal(R[0].run3, 105);
  assert.equal(R[0].final, 100);
  assert.equal(R[0].agrees, true);
});

// Assembles again after the runs of `item` are changed: `set` maps a run to a function that edits its data. run3 starts as a copy of
// run2's file, and a run set to null has no file for the item.
function assembleWith(item, set, args = ['--rerun', 'run3']) {
  const { cal } = build();
  const at = (run) => join(cal, 'runs', run, `${item}.json`);
  mkdirSync(join(cal, 'runs', 'run3'), { recursive: true });
  const base = readFileSync(at('run2'), 'utf8');
  for (const run of ['run1', 'run2', 'run3']) {
    if (set[run] === null) continue;
    const doc = JSON.parse(run === 'run3' ? base : readFileSync(at(run), 'utf8'));
    doc.data = set[run]?.(doc.data) ?? doc.data;
    writeFileSync(at(run), JSON.stringify(doc));
  }
  const r = spawnSync('node', [join(cal, 'assemble.mjs'), ...args], { cwd: cal, env: GIT_ENV, encoding: 'utf8' });
  assert.equal(r.status, 0, r.stderr);
  return { cal, results: JSON.parse(readFileSync(resultsPath(cal), 'utf8')) };
}
const rerunOf = (results, path) => results.reruns.points.filter((p) => p.path === path);

// item, the point's path, how to reach the object that holds its timing, and the timing's key.
const SETTLED = [
  ['a plain list of named points', 'validate_code_heavy', '2/time_ms', (d) => d[2], 'time_ms'],
  ['an object that holds a list', 'translation_cost', 'points/0/with_pool_parity/time_ms', (d) => d.points[0].with_pool_parity, 'time_ms'],
  ['an object that holds no list', 'baselines', 'validate_trivial/time_ms', (d) => d.validate_trivial, 'time_ms'],
  ['a list of unnamed points', 'hash_cost', '2/skip_arm_ms', (d) => d[2], 'skip_arm_ms'],
];
for (const [what, item, path, reach, key] of SETTLED) {
  test(`a third run writes the settled value into both runs: ${what}`, () => {
    const put = (v) => (d) => { reach(d)[key] = v; };
    const { results } = assembleWith(item, { run1: put(2000), run2: put(1000), run3: put(1050) });
    const [r, ...more] = rerunOf(results, `${item}/${path}`);
    assert.equal(more.length, 0);
    assert.deepEqual([r.run1, r.run2, r.run3, r.final, r.agrees], [2000, 1000, 1050, 1000, true]);
    for (const run of ['first', 'second']) assert.equal(reach(results.items[item][run])[key], 1000, run);
  });
}

test('a named point is found by its name when the third run holds only that point', () => {
  const put = (v) => (d) => { d[2].time_ms = v; };
  const { results } = assembleWith('validate_code_heavy', { run1: put(2000), run2: put(1000), run3: (d) => [{ ...d[2], time_ms: 1050 }] });
  assert.equal(rerunOf(results, 'validate_code_heavy/2/time_ms')[0].run3, 1050);
  assert.equal(results.items.validate_code_heavy.first[2].time_ms, 1000);
});

test('an unnamed point is not settled by a third run that lists fewer points', () => {
  const put = (v) => (d) => { d[2].skip_arm_ms = v; };
  const { results } = assembleWith('hash_cost', { run1: put(2000), run2: put(1000), run3: (d) => d.slice(2).map((p) => ({ ...p, skip_arm_ms: 1050 })) });
  const [r] = rerunOf(results, 'hash_cost/2/skip_arm_ms');
  assert.deepEqual([r.run3, r.note], [null, 'not re-run']);
  assert.deepEqual(['first', 'second'].map((run) => results.items.hash_cost[run][2].skip_arm_ms), [2000, 1000]);
});

for (const [what, item, path, reach, key] of SETTLED) {
  test(`a third run without the item leaves both values and says so: ${what}`, () => {
    const put = (v) => (d) => { reach(d)[key] = v; };
    const { results } = assembleWith(item, { run1: put(2000), run2: put(1000), run3: null });
    const [r] = rerunOf(results, `${item}/${path}`);
    assert.deepEqual([r.run3, r.note], [null, 'not re-run']);
    assert.deepEqual(['first', 'second'].map((run) => reach(results.items[item][run])[key]), [2000, 1000]);
  });
}

test('a timing the third run did not measure is published and listed as unresolved, not as settled', () => {
  const put = (v) => (d) => { d[2].time_ms = v; };
  const { results } = assembleWith('validate_code_heavy', { run1: put(2000), run2: put(1000), run3: (d) => d.slice(0, 2) });
  const name = results.items.validate_code_heavy.first[2].name;
  assert.deepEqual(results.published.validate_code_heavy.find((r) => r.name === name).native, { value: 1000, from: 'second', agrees: false });
  assert.deepEqual(results.facts.unresolved_timings, [{ point: name, path: 'validate_code_heavy/2/time_ms', run1: 2000, run2: 1000, run3: null }]);
  assert.equal(results.reruns.unresolved, 1);
});

test('a third run that agrees with neither leaves the published value unresolved', () => {
  const put = (v) => (d) => { d[2].time_ms = v; };
  const { results } = assembleWith('adversarial_shapes', { run1: put(1000), run2: put(2000), run3: put(4000) });
  const name = results.items.adversarial_shapes.first[2].name;
  assert.deepEqual(results.published.adversarial_time_ms[name], { value: 1000, from: 'third (closest pair)', agrees: false });
  assert.ok(results.published_unresolved.includes(`adversarial_time_ms/${name}`));
});

test('a published flag comes from the figure itself, not from a nested timing of the same point', () => {
  const put = (own, child) => (d) => { const p = d.find((x) => x.name === 'nested_br_table_one depth 10000'); p.time_ms = own; p.native = { ...p.native, time_ms: child }; };
  const flag = (r) => r.published.adversarial_time_ms['nested_br_table_one depth 10000'];
  const settledOwn = assembleWith('adversarial_shapes', { run1: put(2000, 1000), run2: put(1000, 2000), run3: put(1050, 4000) }).results;
  assert.deepEqual(flag(settledOwn), { value: 1000, from: 'third (closest pair)', agrees: true });
  const onlyChild = assembleWith('adversarial_shapes', { run1: put(1000, 1000), run2: put(1000, 2000), run3: put(1000, 4000) }).results;
  assert.deepEqual(flag(onlyChild), { value: 1000, from: 'first', agrees: true });
});

for (const [item, key, leg] of [['d13_run', 'time_ms', 'native'], ['node-d13', 'warm_ms', 'node']]) {
  test(`an unresolved D13 time is published as unresolved: ${item}`, () => {
    const put = (v) => (d) => { d[0][key] = v; };
    const { results } = assembleWith(item, { run1: put(1000), run2: put(1300), run3: put(1700) });
    assert.deepEqual(results.published.d13_time_ms[leg], { value: 1000, from: 'third (closest pair)', agrees: false });
    assert.ok(results.published_unresolved.includes(`d13_time_ms/${leg}`));
  });
}

for (const [item, leg] of [['hash_cost', 'native'], ['node-hash', 'node']]) {
  test(`an unresolved hash time leaves its cost per MiB unresolved: ${item}`, () => {
    const put = (v) => (d) => { Object.assign(d[3], { artifact_mib: 16, hash_ms: v, hash_ms_per_mib: v / 16 }); };
    const { results } = assembleWith(item, { run1: put(110), run2: put(130), run3: put(160) });
    assert.deepEqual(results.published.hash_ms_per_mib[leg][16], { value: 110 / 16, from: 'third (closest pair)', agrees: false });
    const { results: none } = assembleWith(item, { run1: put(64), run2: put(90), run3: null });
    assert.deepEqual(none.published.hash_ms_per_mib[leg][16], { value: 4, from: 'first', agrees: false }, 'not re-run');
  });
}

for (const [item, leg] of [['inner_fuel_per_second', 'native'], ['node-fuel', 'node']]) {
  test(`the fuel rate follows a settled time: ${item}`, () => {
    const put = (large) => (d) => { d[0].runs = [{ fuel: 2e8, time_ms: 2000 }, { fuel: 12e8, time_ms: large }].map((r, i) => ({ ...d[0].runs[i], ...r })); d[0].fuel_per_second_slope = 1e9 / ((large - 2000) / 1000); d[0].fuel_per_second_large_run = 12e8 / (large / 1000); };
    const { results } = assembleWith(item, { run1: put(20000), run2: put(12000), run3: put(12100) });
    for (const run of ['first', 'second']) {
      const row = results.items[item][run][0];
      assert.deepEqual([row.runs[1].time_ms, row.fuel_per_second_slope, row.fuel_per_second_large_run], [12000, 1e8, 1e8], run);
    }
    assert.equal(results.published.fuel_per_second[leg][0].value, 1e8);
  });
}

for (const [item, leg] of [['hash_cost', 'native'], ['node-hash', 'node']]) {
  test(`the hash cost per MiB follows a settled hash time: ${item}`, () => {
    // At 16 MiB the per-MiB figures differ by less than the 2 ms a point needs to be re-run, and the hash times do not.
    const put = (v) => (d) => { Object.assign(d[3], { artifact_mib: 16, hash_ms: v, hash_ms_per_mib: v / 16 }); };
    const { results } = assembleWith(item, { run1: put(44), run2: put(68), run3: put(67) });
    assert.ok(!results.reruns.points.some((p) => p.path.endsWith('hash_ms_per_mib')));
    for (const run of ['first', 'second']) assert.equal(results.items[item][run][3].hash_ms_per_mib, 67 / 16, run);
    assert.equal(results.published.hash_ms_per_mib[leg][16].value, 67 / 16);
  });
}

test('an empty third run lists every disagreeing timing', () => {
  const put = (v) => (d) => { for (const p of d) p.time_ms = v; };
  const { results } = assembleWith('adversarial_shapes', { run1: put(1000), run2: put(2000), run3: null });
  assert.equal(results.agreement.adversarial_shapes.worst_timing_cases.length, 8);
  assert.equal(results.reruns.points.filter((p) => p.note === 'not re-run').length, results.items.adversarial_shapes.first.length);
});

// Renders the `agreement` region with `change` applied to results.json's facts.
function agreementRegion(change) {
  const { cal } = build({ workerd: true });
  const r = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  change(r.facts);
  writeFileSync(resultsPath(cal), JSON.stringify(r));
  const page = join(cal, 'page.md');
  writeFileSync(page, '<!-- calibration:begin agreement -->\n<!-- calibration:end agreement -->\n');
  const out = spawnSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, encoding: 'utf8' });
  assert.equal(out.status, 0, out.stderr);
  return readFileSync(page, 'utf8').split('\n');
}
const LOW = { name: 'low' }, HIGH = { name: 'high', node_mib: 75.1, native_mib: 75 };
for (const [lo, hi, want] of [
  [-1, 0.1, 'On Node it runs from 1 MiB lower (low) to 0.1 MiB higher (high: 75.1 MiB against 75 MiB) than native; the cause is not established.'],
  [0, 0.1, 'On Node it runs from level with native to 0.1 MiB higher (high: 75.1 MiB against 75 MiB) than native; the cause is not established.'],
  [0.5, 2, 'On Node it runs from 0.5 MiB higher (low) to 2 MiB higher (high: 75.1 MiB against 75 MiB) than native; the cause is not established.'],
  [-1, 0, 'On Node it runs from 1 MiB lower (low) than native to level with it; the cause is not established.'],
  [-3, -1, 'On Node it runs from 3 MiB lower (low) to 1 MiB lower (high: 75.1 MiB against 75 MiB) than native; the cause is not established.'],
  [0, 0, 'On Node it is level with native.'],
]) {
  test(`the Node line reads true for a difference from ${lo} to ${hi} MiB`, () => {
    const lines = agreementRegion((f) => { f.node_vs_native_peak_mib = { lowest: { ...LOW, mib: lo }, highest: { ...HIGH, mib: hi }, compared: 2 }; });
    assert.equal(lines.find((l) => l.startsWith('- On Node')), `- ${want}`);
  });
}

test('an unresolved timing of an unnamed point is listed by its path alone', () => {
  const lines = agreementRegion((f) => { f.unresolved_timings = [{ path: 'node-hash/2/skip_arm_ms', run1: 100, run2: 200, run3: 400 }, { point: 'p', path: 'a/0/time_ms', run1: 1, run2: 20, run3: 40 }, { point: 'q', path: 'a/1/time_ms', run1: 1, run2: 20, run3: null }]; });
  assert.deepEqual(lines.filter((l) => l.startsWith('- Unresolved')), [
    '- Unresolved after the third run: `node-hash/2/skip_arm_ms` (100 ms, 200 ms, 400 ms).',
    '- Unresolved after the third run: `p`, `a/0/time_ms` (1 ms, 20 ms, 40 ms).',
    '- Unresolved, with no third run: `q`, `a/1/time_ms` (1 ms, 20 ms).',
  ]);
});

const OTHER = { compiler: 'c'.repeat(64), runner: 'd'.repeat(64) };
test('assemble records the pair its runs measured, not the one results.json held', () => {
  const { cal } = build();
  const held = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  writeFileSync(resultsPath(cal), JSON.stringify({ ...held, measured_pair_sha256_ab: OTHER }));
  const r = spawnSync('node', [join(cal, 'assemble.mjs')], { cwd: cal, env: GIT_ENV, encoding: 'utf8' });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(JSON.parse(readFileSync(resultsPath(cal), 'utf8')).measured_pair_sha256_ab, PAIR);
});

test('runs of two pairs, let through, record no single measured pair, and the page says so', () => {
  const { cal } = build();
  const f = join(cal, 'runs', 'run2', 'node-d13.json');
  const doc = JSON.parse(readFileSync(f, 'utf8'));
  writeFileSync(f, JSON.stringify({ ...doc, pair: OTHER, meta: { ...doc.meta, sha256: OTHER } }));
  const held = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  writeFileSync(resultsPath(cal), JSON.stringify({ ...held, pair_sha256: PAIR, local_build_sha256: PAIR, measured_pair_sha256_ab: OTHER }));
  const r = spawnSync('node', [join(cal, 'assemble.mjs'), '--allow-mixed-pairs'], { cwd: cal, env: GIT_ENV, encoding: 'utf8' });
  assert.equal(r.status, 0, r.stderr);
  const now = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  assert.equal(now.pair_check.one_pair, false);
  assert.equal(now.measured_pair_sha256_ab, undefined);
  const page = join(cal, 'page.md');
  writeFileSync(page, '<!-- calibration:begin builds -->\n<!-- calibration:end builds -->\n');
  const out = spawnSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, encoding: 'utf8' });
  assert.equal(out.status, 0, out.stderr);
  assert.match(readFileSync(page, 'utf8'), /The runs measured more than one build .*run2 on cccccccc.*the native and Node runs measured no single pair/);
});

// Bulk operations (ADR-0162 H6): one Wasm bulk op runs to completion with no fuel check, so each leg records what one op costs in time.
// A run carries `{ name, time_ms, fuel_charged? }` per item in bulk_ops.json (native), node-bulk.json and workerd-bulk.json;
// results.json carries `bulk_ops.<leg>.<item> = { ms, fuel_charged, pair_sha256 }`, ms the median over every run joined.
const ms = (leg, item) => BULK_MEDIAN_MS[leg][BULK_ITEMS.indexOf(item)];

test('bulk_ops joins the four items of each leg, ms the median across the runs joined', () => {
  const { bulk_ops: b } = build({ bulk: true }).results;
  assert.deepEqual(Object.keys(b).sort(), [...BULK_LEGS].sort());
  for (const leg of BULK_LEGS) {
    assert.deepEqual(Object.keys(b[leg]).sort(), [...BULK_ITEMS].sort(), leg);
    for (const item of BULK_ITEMS) assert.equal(b[leg][item].ms, ms(leg, item), `${leg}/${item}`);
  }
  // Native and Node ran three times (run1, run2, run3) at offsets whose median is not their mean or their minimum.
  assert.ok(BULK_RUN_OFFSETS.some((o) => o !== 0));
});

test('a bulk item records the fuel charged where the driver read it and the pair it measured', () => {
  const { bulk_ops: b } = build({ bulk: true }).results;
  BULK_ITEMS.forEach((item, i) => {
    assert.equal(b.native[item].fuel_charged, BULK_FUEL[i], `native/${item}`);
    assert.equal(b.node[item].fuel_charged, BULK_FUEL[i], `node/${item}`);
    assert.equal(b.workerd[item].fuel_charged ?? null, null, `workerd/${item}: the leg cannot read fuel, so none is invented`);
  });
  for (const leg of BULK_LEGS) for (const item of BULK_ITEMS) assert.deepEqual(b[leg][item].pair_sha256, PAIR, `${leg}/${item}`);
});

test('a run without a bulk item is reported, and the item is not zeroed', () => {
  const r = build({ bulk: true, bulkOmit: ['node/copy_512mib'] }).results;
  assert.deepEqual(r.bulk_ops_missing, ['node/copy_512mib']);
  assert.equal(r.bulk_ops.node.copy_512mib ?? null, null);
  assert.equal(r.bulk_ops.node.fill_512mib.ms, ms('node', 'fill_512mib'));
  assert.equal(r.bulk_ops.native.copy_512mib.ms, ms('native', 'copy_512mib'));
  assert.deepEqual(build({ bulk: true }).results.bulk_ops_missing, []);
});

test('results without bulk runs carry no bulk_ops', () => {
  assert.equal(build().results.bulk_ops, undefined);
});

// --fold-bulk <run>[,<run>...]: folds bulk-only runs into the tracked results.json, as --fold-anchors folds anchors.
const fold = (cal, runs) => spawnSync('node', [join(cal, 'assemble.mjs'), '--fold-bulk', runs], { cwd: cal, encoding: 'utf8' });
const resultsPath = (cal) => join(cal, 'results.json');
// A tracked results.json that has been through a release fold, so it names the pair every later run must match.
function tracked() {
  const { cal } = build();
  const r = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  writeFileSync(resultsPath(cal), JSON.stringify({ ...r, pair_sha256: PAIR, local_build_sha256: PAIR }, null, 1) + '\n');
  return cal;
}
const without = (text) => { const { bulk_ops: _b, bulk_ops_missing: _m, ...rest } = JSON.parse(text); return JSON.stringify(rest); };

test('folding bulk runs adds the median of each item and leaves every other figure byte-identical', () => {
  const cal = tracked();
  const before = readFileSync(resultsPath(cal), 'utf8');
  BULK_RUN_OFFSETS.forEach((offset, i) => writeBulkRun(cal, `bulk${i}`, { offset }));
  const r = fold(cal, 'bulk0,bulk1,bulk2');
  assert.equal(r.status, 0, r.stderr);
  const after = readFileSync(resultsPath(cal), 'utf8');
  assert.equal(without(after), without(before));
  const b = JSON.parse(after).bulk_ops;
  for (const leg of BULK_LEGS) for (const item of BULK_ITEMS) assert.equal(b[leg][item].ms, ms(leg, item), `${leg}/${item}`);
  assert.deepEqual(JSON.parse(after).bulk_ops_missing, []);
});

test('folding again replaces the earlier bulk figures and still touches nothing else', () => {
  const cal = tracked();
  writeBulkRun(cal, 'first', { offset: 5 });
  assert.equal(fold(cal, 'first').status, 0);
  const mid = readFileSync(resultsPath(cal), 'utf8');
  assert.equal(JSON.parse(mid).bulk_ops.native.fill_512mib.ms, ms('native', 'fill_512mib') + 5);
  writeBulkRun(cal, 'second', { offset: 0 });
  assert.equal(fold(cal, 'second').status, 0);
  const after = readFileSync(resultsPath(cal), 'utf8');
  assert.equal(JSON.parse(after).bulk_ops.native.fill_512mib.ms, ms('native', 'fill_512mib'));
  assert.equal(without(after), without(mid));
});

test('the fold refuses a bulk run of another pair, naming the run and the sha256 prefix, and writes nothing', () => {
  const cal = tracked();
  const before = readFileSync(resultsPath(cal), 'utf8');
  writeBulkRun(cal, 'good', {});
  writeBulkRun(cal, 'stray', { pair: { compiler: 'c'.repeat(64), runner: 'd'.repeat(64) } });
  const r = fold(cal, 'good,stray');
  assert.notEqual(r.status, 0, 'the fold must refuse');
  assert.match(r.stderr, /stray/);
  assert.match(r.stderr, /cccccccc/);
  assert.doesNotMatch(r.stderr, /good/);
  assert.equal(readFileSync(resultsPath(cal), 'utf8'), before);
});

test('a fold whose runs lack a bulk item reports it and does not zero it', () => {
  const cal = tracked();
  writeBulkRun(cal, 'part', { omit: ['workerd/grow_to_512mib', 'workerd/instantiate_512mib'] });
  const r = fold(cal, 'part');
  assert.equal(r.status, 0, r.stderr);
  const j = JSON.parse(readFileSync(resultsPath(cal), 'utf8'));
  assert.deepEqual([...j.bulk_ops_missing].sort(), ['workerd/grow_to_512mib', 'workerd/instantiate_512mib']);
  assert.equal(j.bulk_ops.workerd.grow_to_512mib ?? null, null);
  assert.equal(j.bulk_ops.workerd.fill_512mib.ms, ms('workerd', 'fill_512mib'));
});

test('the Bulk operations table has the four items for native, Node and workerd', () => {
  const { regions } = build({ bulk: true });
  const lines = regions.bulk.split('\n');
  const head = lines[0].split('|').map((c) => c.trim()).filter(Boolean);
  assert.deepEqual(head.slice(1), ['Native', 'Node', 'workerd']);
  const rows = lines.slice(2);
  assert.equal(rows.length, BULK_ITEMS.length);
  [/fill/i, /copy/i, /grow/i, /instantiat/i].forEach((label, i) => {
    const cells = rows[i].split('|').map((c) => c.trim()).filter(Boolean);
    assert.match(cells[0], label);
    BULK_LEGS.forEach((leg, j) => assert.match(cells[j + 1], new RegExp(`^${ms(leg, BULK_ITEMS[i])}(\\.0)? ms$`), `${leg}/${BULK_ITEMS[i]}: ${cells[j + 1]}`));
  });
});

test('a bulk item a leg lacks renders as a blank cell, not as 0 ms', () => {
  const { regions } = build({ bulk: true, bulkOmit: ['node/copy_512mib'] });
  const row = regions.bulk.split('\n').slice(2).find((r) => /copy/i.test(r));
  const cells = row.split('|').map((c) => c.trim());
  assert.doesNotMatch(row, /\b0 ms/);
  assert.equal(cells[3], '');
});

test('a bulk item records the runs it joined and each one\'s time, so a slow run stays visible', () => {
  const { bulk_ops: b } = build({ bulk: true }).results;
  BULK_ITEMS.forEach((item) => {
    assert.deepEqual(b.native[item].run_ids, ['run1', 'run2', 'run3'], `native/${item}`);
    assert.deepEqual(b.native[item].runs_ms, BULK_RUN_OFFSETS.map((o) => ms('native', item) + o), `native/${item}`);
    assert.deepEqual(b.workerd[item].run_ids, ['w1'], `workerd/${item}`);
    assert.equal(b.native[item].runs, 3);
  });
});

test('a full assemble refuses a bulk file of another pair, naming the run, and writes nothing', () => {
  const { cal } = build({ bulk: true });
  const before = readFileSync(resultsPath(cal), 'utf8');
  writeBulkRun(cal, 'run3', { legs: ['node'], pair: { compiler: 'c'.repeat(64), runner: 'd'.repeat(64) } });
  const r = spawnSync('node', [join(cal, 'assemble.mjs'), '--workerd', 'w1', '--rerun', 'run3'], { cwd: cal, env: GIT_ENV, encoding: 'utf8' });
  assert.notEqual(r.status, 0, 'the assemble must refuse');
  assert.match(r.stderr, /did not all measure one pair/);
  assert.match(r.stderr, /run3 on cccccccc/);
  assert.equal(readFileSync(resultsPath(cal), 'utf8'), before);
});

test('a folded bulk time is rounded to a microsecond, as are the per-run times', () => {
  const cal = tracked();
  writeBulkRun(cal, 'frac', { offset: 1 / 3 });
  assert.equal(fold(cal, 'frac').status, 0);
  const i = JSON.parse(readFileSync(resultsPath(cal), 'utf8')).bulk_ops.native.fill_512mib;
  assert.equal(i.ms, +(ms('native', 'fill_512mib') + 1 / 3).toFixed(3));
  assert.deepEqual(i.runs_ms, [i.ms]);
  assert.notEqual(i.ms, ms('native', 'fill_512mib') + 1 / 3);
});

test('the bulk fuel sentence gives each frame\'s charge and says instantiating is charged nothing', () => {
  const { regions } = build({ bulk: true });
  const s = regions.bulkfuel;
  assert.match(s, /whole frame/);
  [0, 1, 2].forEach((i) => assert.ok(s.includes(BULK_FUEL[i].toLocaleString('en-US')), `${BULK_ITEMS[i]}: ${s}`));
  assert.match(s, /instantiating a memory is charged nothing/);
  assert.doesNotMatch(s, /instantiation \d/, 'the instantiation frame is the baseline, not an operation that was charged');
});

test('the bulk fuel sentence refuses a native and a Node figure that disagree', () => {
  const cal = tracked();
  writeBulkRun(cal, 'one', {});
  const nodeFile = join(cal, 'runs', 'one', 'node-bulk.json');
  const doc = JSON.parse(readFileSync(nodeFile, 'utf8'));
  doc.data[0].fuel_charged += 1;
  writeFileSync(nodeFile, JSON.stringify(doc));
  assert.equal(fold(cal, 'one').status, 0);
  const page = join(cal, 'page.md');
  writeFileSync(page, '<!-- calibration:begin bulkfuel -->\n<!-- calibration:end bulkfuel -->\n');
  const r = spawnSync('node', [join(cal, 'render.mjs'), page], { cwd: cal, encoding: 'utf8' });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /native and Node charged different fuel/);
});
