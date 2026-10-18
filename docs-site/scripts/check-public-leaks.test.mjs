// Tests for check-public-leaks.mjs and the shipped embargo.json (see CONTRACT.md).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const CHECK = path.join(HERE, 'check-public-leaks.mjs');
const EMBARGO = JSON.parse(fs.readFileSync(path.join(HERE, 'embargo.json'), 'utf8')).patterns;
const { scan } = await import(pathToFileURL(CHECK).href);
const hits = (t) => scan(t, EMBARGO);

test('scan: returns match and index, ordered by index', () => {
  const r = scan('xx foo yy bar', ['bar', 'foo']);
  assert.deepEqual(r.map((h) => [h.match, h.index]), [['foo', 3], ['bar', 10]]);
  assert.deepEqual(scan('clean', ['foo']), []);
});

test('embargo: issue references in every form, word-bounded', () => {
  for (const n of [195, 213, 230, 291, 292, 295, 307, 310, 311, 375, 407]) {
    for (const t of [`see #${n}.`, `restactd#${n}`, `restact#${n}`, `github.com/x/y/issues/${n}`, `(#${n})`]) {
      assert.ok(hits(t).length > 0, t);
    }
  }
  for (const t of ['#2910', 'issues/2910', 'restactd#3750', '&#195;', 'color:#213', '#195abc', '#194', 'issues/1950']) {
    assert.deepEqual(hits(t), [], t);
  }
});

test('embargo: ADR-0120 and ADR-0121, as names and filename prefixes', () => {
  for (const t of ['ADR-0120', 'see ADR-0121 for', 'spec/decisions/0120-foo.md', '0121-bar.md']) assert.ok(hits(t).length > 0, t);
  for (const t of ['ADR-0122', 'ADR-01200', '10120-x', 'ADR-0094', '0119-x.md']) assert.deepEqual(hits(t), [], t);
});

test('embargo: any spec/decisions/ path is a leak', () => {
  for (const t of ['spec/decisions/0001-x.md', 'github.com/o/r/blob/main/spec/decisions/']) assert.ok(hits(t).length > 0, t);
  for (const t of ['github.com/o/r/tree/main/spec/decisions', 'restactd#408', 'see #409', 'issues/410', 'restact-specs#13', 'stackumi#687',
    'an event name with a newline crashes the stream', 'event names containing CR/LF break SSE']) assert.ok(hits(t).length > 0, t);
  for (const t of ['records live in the `spec/decisions/` directory', 'HTTP 408 Request Timeout', 'restact-specs#130', 'name the event in the topic', 'href="#409-object-binding-when-deploying-a-verb"']) assert.deepEqual(hits(t), [], t);
  assert.deepEqual(hits('the decisions of the spec'), []);
});

test('embargo: phrases, emails and private hostnames', () => {
  for (const t of ['a residual risk remains', 'Residual Risk', 'the H5b gap', 'H8 item', 'chris@example.com', 'pathfinder', 'host.tail1234.ts.net', 'join the tailnet', 'mailto:chris@example.com', 'k3d-dev-registry:5050', 'ssh chris@discovery', 'ssh discovery', 'kubectl --context discovery get pods', 'discovery.local']) {
    assert.ok(hits(t).length > 0, t);
  }
});

test('embargo: URL userinfo is not an email; Tailscale as a product name is allowed', () => {
  for (const x of ['postgres://restact:PASSWORD@db.internal:5432/restact', 'https://user@example.com/x', 'RESTACT_DATABASE_URL=postgres://u:p@db.example.org/d']) assert.deepEqual(hits(x), [], x);
  for (const x of ['Tailscale Serve in front', 'the auth proxy list: Tailscale']) assert.deepEqual(hits(x), [], x);
});

test('embargo: the protocol word "discovery" is not banned', () => {
  for (const t of ['GET /.well-known/restact discovery document', 'Discovery: the document lists features', 'the discovery document', 'H50 and H85', 'logo@2x.png', '@astrojs/starlight', 'npm i @scope/pkg']) {
    assert.deepEqual(hits(t), [], t);
  }
});

function dist(files) {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), 'leaks-'));
  for (const [p, c] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(d, p)), { recursive: true });
    fs.writeFileSync(path.join(d, p), c);
  }
  return d;
}
const cli = (...a) => spawnSync(process.execPath, [CHECK, ...a], { encoding: 'utf8' });

test('CLI: clean tree exits 0', () => {
  const d = dist({ 'index.html': '<p>The discovery document.</p>', 'a/b.json': '{"x":1}' });
  assert.equal(cli('--dir', d).status, 0);
});

test('CLI: leaks in html/txt/xml/json exit 1, listing file: match; other extensions are not scanned', () => {
  const d = dist({
    'index.html': '<p>ok</p>', 'deep/page/index.html': '<p>see #195</p>', 'robots.txt': 'pathfinder',
    'sitemap.xml': '<a>restact#407</a>', 'pagefind/meta.json': '{"t":"residual risk"}', 'app.js': 'pathfinder #195', 'x.css': 'tailscale',
  });
  const r = cli('--dir', d);
  assert.equal(r.status, 1);
  const o = r.stdout + r.stderr;
  assert.match(o, /deep\/page\/index\.html: #195/);
  assert.match(o, /robots\.txt: pathfinder/);
  assert.match(o, /sitemap\.xml: restact#407/);
  assert.match(o, /pagefind\/meta\.json: residual risk/);
  assert.doesNotMatch(o, /app\.js|x\.css/);
});

test('CLI: --denylist overrides the default; a missing dir exits 2', () => {
  const d = dist({ 'a.html': 'pathfinder banana' });
  const deny = path.join(d, 'deny.json');
  fs.writeFileSync(deny, JSON.stringify({ patterns: ['banana'] }));
  const r = cli('--dir', d, '--denylist', deny);
  assert.equal(r.status, 1);
  assert.match(r.stdout + r.stderr, /a\.html: banana/);
  assert.doesNotMatch(r.stdout + r.stderr, /pathfinder/);
  assert.equal(cli('--dir', path.join(d, 'nope')).status, 2);
});
