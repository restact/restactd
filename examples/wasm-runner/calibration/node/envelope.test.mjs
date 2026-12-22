// node --test envelope.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseEnvelope } from './envelope.mjs';

const list = (names) => Buffer.concat([Buffer.from(new Uint32Array([names.length]).buffer), ...names.map((n) => Buffer.concat([Buffer.from(new Uint16Array([n.length]).buffer), Buffer.from(n)]))]);
const envelope = (version, imports, functions, artifact) => new Uint8Array(Buffer.concat([Buffer.from([version]), Buffer.alloc(32, 7), list(imports), ...(functions ? [list(functions)] : []), Buffer.from(artifact)]));

test('a version 2 envelope yields the sha256 and the bytes after both lists', () => {
  const e = parseEnvelope(envelope(2, ['a:b/c@1.0.0', 'wasi:cli/exit'], ['a:b/c@1.0.0#f'], 'ARTIFACT'));
  assert.deepEqual([...e.sha256], Array(32).fill(7));
  assert.equal(Buffer.from(e.artifact).toString(), 'ARTIFACT');
});

test('any other version is refused', () => {
  assert.throws(() => parseEnvelope(envelope(1, ['a:b/c@1.0.0'], null, 'ARTIFACT')), /envelope version 1, expected 2/);
});
