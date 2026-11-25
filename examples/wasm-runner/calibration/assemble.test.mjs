// node --test assemble.test.mjs
// assemble.mjs and render.mjs on synthetic runs (synthetic.mjs): data the tooling already handled must render as it did,
// and data the declared 1024 MiB maximum changes (points stopped at it) must read true.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { build, REGIONS } from './synthetic.mjs';
import { mibN } from './trapped.mjs';

const MIB = 1024 * 1024;
const golden = JSON.parse(readFileSync(new URL('./fixtures/regions-unprojected.json', import.meta.url), 'utf8'));

test('data with no point stopped at the maximum renders the regions it was blessed with', () => {
  const { regions } = build();
  for (const n of REGIONS) assert.equal(regions[n], golden[n], n);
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
