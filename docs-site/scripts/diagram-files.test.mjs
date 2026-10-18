// diagram-files: the file-name guard on figures read back from built pages.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { diagramFilesFromHtml } from '../src/plugins/diagram-files.mjs';

const page = (name) =>
  `<html><body><figure data-diagram-file="${name}"><svg viewBox="0 0 10 20" width="100%"><rect/></svg></figure></body></html>`;

test('a content-hash name yields a standalone svg of natural size', () => {
  const [[name, xml]] = diagramFilesFromHtml(page('0123456789abcdef.svg'));
  assert.equal(name, '0123456789abcdef.svg');
  assert.match(xml, /^<\?xml/);
  assert.match(xml, /width="10"/);
  assert.match(xml, /height="20"/);
});

test('names that could leave the diagrams directory are refused', () => {
  for (const bad of ['../x.svg', 'a/b.svg', '0123456789abcdef.svgx', '0123456789ABCDEF.svg', '0123456789abcde.svg', 'x']) {
    assert.throws(() => diagramFilesFromHtml(page(bad)), /refusing file name/, bad);
  }
});

test('a figure without an svg is an error', () => {
  assert.throws(() => diagramFilesFromHtml('<figure data-diagram-file="0123456789abcdef.svg"></figure>'), /no <svg>/);
});
