// node --test trapped.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { MIB, needOf, aboveLimit, largestNeed, nestingCoefficient, aboveText, largestText, coefficientText, classifyStderr, isTrap, trappedRecord } from './trapped.mjs';

const LIM = 1024 * MIB;
const acc = (name, peak_mib, extra = {}) => ({ name, shape: 'nested_br_table_one', accepted: true, peak_bytes: peak_mib * MIB, ...extra });
// A point the compiler's declared maximum stopped: its own peak is the maximum, the native leg's growth is the unbounded need.
const trapped = (name, native_mib, extra = {}) => ({ name, shape: 'nested_br_table_one', accepted: false, refused_at_maximum: true, peak_bytes: LIM, ...(native_mib == null ? {} : { native: { rss_growth_bytes: native_mib * MIB } }), ...extra });

test('a trapped point needs what the native leg measured, not the maximum it stopped at', () => {
  assert.equal(needOf(trapped('t', 3000)), 3000 * MIB);
  assert.equal(needOf(trapped('t', null)), null);
  assert.equal(needOf(acc('a', 500)), 500 * MIB);
});

test('the depth-25,000 coefficient comes from the native need when the point trapped', () => {
  const nest = [acc('nested_br_table_one depth 10000', 100, { param: 10000 }), trapped('nested_br_table_one depth 25000', 2500, { param: 25000 })];
  assert.equal(nestingCoefficient(nest), (2500 * MIB) / 25000 ** 2);
  const unknown = [trapped('nested_br_table_one depth 25000', null, { param: 25000 })];
  assert.equal(nestingCoefficient(unknown), null);
  assert.match(coefficientText(null), /not measured/);
  assert.doesNotMatch(coefficientText(null), /null/);
});

test('above 1024 MiB splits into accepted, refused after compiling and trapped at the maximum', () => {
  const rows = [acc('big', 1100), acc('refused', 1200, { accepted: false, refusal: { message: 'instance state over 1 MiB' } }), trapped('deep', 3000), trapped('unknown', null), acc('small', 10)];
  const a = aboveLimit(rows, LIM);
  assert.deepEqual(a.map((p) => p.name), ['big', 'refused', 'deep']);
  assert.equal(a.find((p) => p.name === 'deep').peak_mib, 3000);
  assert.match(a.find((p) => p.name === 'deep').final, /^refused at the maximum/);
  const text = aboveText({ total: 3, accepted: ['big'], refused: ['refused'], at_maximum: ['deep'] });
  assert.match(text, /refuses at the compiler's declared maximum 1 \(`deep`\)/);
});

test('the sentence for peaks above the limit is unchanged when nothing trapped', () => {
  const t = aboveText({ total: 2, accepted: ['a'], refused: ['b'], at_maximum: [] });
  assert.equal(t, 'Peaks above 1024 MiB, the default of restactd\'s compile memory ceiling: 2, of which the compiler accepts 1 (`a`) and refuses after compiling 1 (`b`).');
});

test('the largest need never silently picks a trapped point', () => {
  const rows = [acc('a', 900), trapped('t', 2000), trapped('u', null)];
  const l = largestNeed(rows);
  assert.deepEqual([l.name, l.peak_mib, l.refused_at_maximum], ['t', 2000, true]);
  assert.match(largestText(l), /refused at the compiler's declared maximum/);
  const none = largestNeed([acc('a', 900), trapped('u', null)]);
  assert.deepEqual([none.name, none.refused_at_maximum], ['a', false]);
  assert.doesNotMatch(largestText(none), /maximum/);
});

test('the largest need of an outer-cap point keeps its old sentence', () => {
  const l = largestNeed([acc('a', 900), acc('cap', 3000, { outer_cap_hit: true })]);
  assert.match(largestText(l), /4 GiB limit of a wasm32 memory/);
});

test('a trap is told from an error the component returned', () => {
  assert.equal(isTrap(new WebAssembly.RuntimeError('unreachable')), true);
  assert.equal(isTrap(Object.assign(new Error('x'), { payload: { code: 'invalid-component' } })), false);
  assert.equal(isTrap(new RangeError('Maximum call stack size exceeded')), false);
});

test('a trapped record without stderr carries the label and no host answer', () => {
  assert.deepEqual(trappedRecord(undefined), { accepted: false, refused_at_maximum: true });
  assert.equal(trappedRecord('capacity overflow').refusal.code, 'invalid-component');
});

test('stderr is classified as the host classifies it', () => {
  assert.equal(classifyStderr('memory allocation of 8 bytes failed').code, 'invalid-component');
  assert.equal(classifyStderr('index out of bounds').code, 'internal');
  assert.equal(classifyStderr('.'.repeat(4096) + 'out of memory').code, 'internal');
  assert.equal(classifyStderr(undefined).code, 'internal');
});
