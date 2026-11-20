// node --test trapped.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { MIB, LIMIT, atLeast, nativeOf, nativeText, aboveLimit, largestNeed, nestingCoefficient, aboveText, largestText, coefficientText, classifyStderr, isTrap, trappedRecord } from './trapped.mjs';

const acc = (name, peak_mib, extra = {}) => ({ name, shape: 'nested_br_table_one', accepted: true, peak_bytes: peak_mib * MIB, ...extra });
// A point the compiler's declared maximum stopped: its own peak is the maximum; the native child's figure is separate.
const refused = (name, native, extra = {}) => ({ name, shape: 'nested_br_table_one', accepted: false, refused_at_maximum: true, peak_bytes: LIMIT - 65536, ...(native === 'capped' ? { native: { ok: false, peak: '>8 GiB (capped)' } } : native == null ? {} : { native: { rss_growth_bytes: native * MIB } }), ...extra });

test('the native figure is a measurement, a cap, or nothing', () => {
  assert.deepEqual(nativeOf(refused('t', 3000)), { bytes: 3000 * MIB });
  assert.deepEqual(nativeOf(refused('t', 'capped')), { capped: true });
  assert.equal(nativeOf(refused('t', null)), null);
  assert.equal(nativeText(refused('t', 'capped')), '>8 GiB (capped)');
});

test('a point refused at the maximum counts at just above it, never at its native figure', () => {
  assert.equal(atLeast(refused('t', 3000)), LIMIT + 1);
  assert.equal(atLeast(acc('a', 500)), 500 * MIB);
});

test('the depth-25,000 coefficient names its source and each reason it can be missing', () => {
  const nest = [acc('nested_br_table_one depth 10000', 100, { param: 10000 }), refused('nested_br_table_one depth 25000', 2500, { param: 25000 })];
  assert.deepEqual(nestingCoefficient(nest), { value: (2500 * MIB) / 25000 ** 2, native: true });
  assert.deepEqual(nestingCoefficient([acc('nested_br_table_one depth 25000', 600, { param: 25000 })]), { value: (600 * MIB) / 25000 ** 2, native: false });
  const reasons = [nestingCoefficient([]), nestingCoefficient([refused('nested_br_table_one depth 25000', 'capped', { param: 25000 })]), nestingCoefficient([refused('nested_br_table_one depth 25000', null, { param: 25000 })])];
  assert.equal(new Set(reasons.map((r) => r.missing)).size, 3);
  for (const r of reasons) {
    assert.equal(r.value, null);
    assert.match(coefficientText(null, false, r.missing), /was not measured, because (the depth|the native)/);
  }
  assert.match(coefficientText(6.03, true), /as restactd's compile child measured it/);
  assert.doesNotMatch(coefficientText(6.03, false), /compile child/);
});

test('every point refused at the maximum is above 1024 MiB, whatever its native figure', () => {
  const rows = [acc('big', 1100), acc('refusedLate', 1200, { accepted: false, refusal: { message: 'instance state over 1 MiB' } }), refused('capped', 'capped'), refused('measured', 3000), refused('below', 29), refused('none', null), acc('small', 10)];
  const a = aboveLimit(rows, LIMIT);
  assert.deepEqual(a.map((p) => p.name), ['big', 'refusedLate', 'capped', 'measured', 'below', 'none']);
  const at = a.filter((p) => p.final.startsWith('refused at the maximum'));
  assert.deepEqual(at.map((p) => [p.name, p.peak_mib, p.native_compile_child]), [['capped', null, '>8 GiB (capped)'], ['measured', null, '3,000 MiB'], ['below', null, '29 MiB'], ['none', null, null]]);
});

test('the sentence for peaks above the limit words an empty list as none', () => {
  assert.equal(aboveText({ total: 2, accepted: ['a'], refused: ['b'], at_maximum: [] }), 'Peaks above 1024 MiB, the default of restactd\'s compile memory ceiling: 2, of which the compiler accepts 1 (`a`) and refuses after compiling 1 (`b`).');
  assert.equal(aboveText({ total: 2, accepted: [], refused: [], at_maximum: ['x', 'y'] }), 'Peaks above 1024 MiB, the default of restactd\'s compile memory ceiling: 2, of which the compiler accepts none and refuses after compiling none and refuses at its declared maximum 2 (`x`, `y`).');
  assert.doesNotMatch(aboveText({ total: 0, accepted: [], refused: [], at_maximum: [] }), /\(\)/);
});

test('the largest need ranks a capped native child first, then a measured one, and never a smaller point', () => {
  assert.equal(largestNeed([acc('a', 900), refused('m', 3000), refused('c', 'capped')]).name, 'c');
  assert.equal(largestText(largestNeed([acc('a', 900), refused('c', 'capped')])), 'The largest need measured is `c`: it needed more than 8 GiB on restactd\'s compile child (killed at its cap), and the compiler refused it at its declared maximum.');
  const m = largestNeed([acc('a', 900), refused('m', 3000), refused('b', 29)]);
  assert.deepEqual([m.name, m.native_mib], ['m', 3000]);
  assert.match(largestText(m), /needed 3,000 MiB on restactd's compile child/);
  const none = largestNeed([acc('a', 900), refused('u', null), refused('b', 29)]);
  assert.ok(none.refused_at_maximum && none.native_mib === null);
  assert.match(largestText(none), /needed more than 1024 MiB.*no point refused at the maximum has a native figure above that/);
});

test('with no point refused at the maximum the largest need reads as a plain peak', () => {
  const l = largestNeed([acc('a', 900), acc('cap', 3000, { outer_cap_hit: true })]);
  assert.match(largestText(l), /reached 3,000 MiB and was refused its next growth at the 4 GiB limit of a wasm32 memory/);
  assert.match(largestText(largestNeed([acc('a', 900), acc('b', 100)])), /^The largest need measured is `a`: it reached 900 MiB\.$/);
});

test('a trap is told from an error the component returned', () => {
  assert.equal(isTrap(new WebAssembly.RuntimeError('unreachable')), true);
  assert.equal(isTrap(Object.assign(new Error('x'), { payload: { code: 'invalid-component' } })), false);
  assert.equal(isTrap(new RangeError('Maximum call stack size exceeded')), false);
});

test('only a memory answer is the refusal at the maximum; any other trap is a crash', () => {
  assert.deepEqual(trappedRecord(undefined), { accepted: false, refused_at_maximum: true });
  assert.equal(trappedRecord('capacity overflow').refused_at_maximum, true);
  assert.equal(trappedRecord('capacity overflow').refusal.code, 'invalid-component');
  for (const crash of ['', 'index out of bounds']) {
    const r = trappedRecord(crash);
    assert.equal(r.refused_at_maximum, undefined);
    assert.equal(r.trapped, true);
    assert.deepEqual([r.refusal.code, r.refusal.message], ['internal', 'the host could not compile the component']);
  }
});

test('stderr is classified as the host classifies it', () => {
  assert.equal(classifyStderr('memory allocation of 8 bytes failed').code, 'invalid-component');
  assert.equal(classifyStderr('index out of bounds').code, 'internal');
  assert.equal(classifyStderr('.'.repeat(4096) + 'out of memory').code, 'internal');
  assert.equal(classifyStderr(undefined).code, 'internal');
});
