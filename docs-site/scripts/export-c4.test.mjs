import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { exportViews } from './export-c4.mjs';

test('publish the computed LikeC4 views, including relationships lifted to the parent system', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'likec4-export-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const out = join(dir, 'out');
  const source = join(dir, 'example.c4');
  writeFileSync(source, `specification {
    element person
    element softwareSystem
    element container
    tag Focus
  }
  model {
    client = person 'Client'
    service = softwareSystem 'Server' {
      #Focus
      api = container 'HTTP API'
    }
    client -> service.api 'Reads objects'
  }
  views {
    view Context { include * }
    view Detail { include client, service.* }
  }`);
  await exportViews(dir, out);
  assert.deepEqual(readdirSync(out).sort(), ['likec4-Context.mmd', 'likec4-Detail.mmd']);
  const context = readFileSync(join(out, 'likec4-Context.mmd'), 'utf8');
  assert.match(context, /htmlLabels: false/); // SVG text remains visible when the reader's fonts differ.
  assert.match(context, /Server/);
  assert.match(context, /Reads objects/);
  assert.doesNotMatch(context, /HTTP API/);
  assert.match(readFileSync(join(out, 'likec4-Detail.mmd'), 'utf8'), /HTTP API/);
  writeFileSync(join(out, 'likec4-Obsolete.mmd'), 'old');
  writeFileSync(join(out, 'notes.txt'), 'keep');
  await exportViews(dir, out);
  assert.deepEqual(readdirSync(out).sort(), ['likec4-Context.mmd', 'likec4-Detail.mmd', 'notes.txt']);
  writeFileSync(source, 'model { broken = undefinedKind }');
  await assert.rejects(exportViews(dir, out));
  assert.equal(readFileSync(join(out, 'likec4-Context.mmd'), 'utf8'), context);
});
