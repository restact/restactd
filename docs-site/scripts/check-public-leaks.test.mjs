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
// The issue numbers come from the shipped list, so this file never has to state them.
const IDS = /\(\?:((?:\d+\|)+\d+)\)/.exec(EMBARGO[0])[1].split('|');

test('scan: returns match and index, ordered by index', () => {
  const r = scan('xx foo yy bar', ['bar', 'foo']);
  assert.deepEqual(r.map((h) => [h.match, h.index]), [['foo', 3], ['bar', 10]]);
  assert.deepEqual(scan('clean', ['foo']), []);
});

test('embargo: issue references in every form, word-bounded', () => {
  for (const n of IDS) {
    for (const t of [`see #${n}.`, `restactd#${n}`, `restact#${n}`, `github.com/x/y/issues/${n}`, `github.com/x/y/pull/${n}`, `(#${n})`]) {
      assert.ok(hits(t).length > 0, t);
    }
  }
  for (const t of ['#2910', 'issues/2910', 'restactd#3750', '&#195;', 'color:#213', '#195abc', '#194', 'issues/1950']) {
    assert.deepEqual(hits(t), [], t);
  }
});

test('embargo: ADR-0120 and ADR-0121, as names and filename prefixes', () => {
  for (const t of ['ADR-0120', 'see ADR-0121 for', 'spec/decisions/0120-foo.md', '0121-bar.md']) assert.ok(hits(t).length > 0, t);
  for (const t of ['ADR-01200', '10120-x', '0119-x.md']) assert.deepEqual(hits(t), [], t);
});

test('embargo: any spec/decisions/ path is a leak', () => {
  for (const t of ['spec/decisions/0001-x.md', 'github.com/o/r/blob/main/spec/decisions/', 'github.com/o/r/tree/main/spec/decisions']) assert.ok(hits(t).length > 0, t);
  for (const t of ['records live in the `spec/decisions/` directory', 'the decisions of the spec']) assert.deepEqual(hits(t), [], t);
});

test('embargo: cross-repository references and ADR spellings', () => {
  for (const t of ['restact-specs#13', 'restact-specs # 13', 'stackumi#687', 'stackumi #687', 'github.com/stackumi/restact-specs/issues/13', 'restact-specs/pull/13',
    'github.com/stackumi/restactd/issues/687', 'stackumi/pull/687', 'ADR 0120', 'adr-121', 'ADR0121', 'the known gaps', 'a known gap']) {
    assert.ok(hits(t).length > 0, t);
  }
  for (const t of ['restact-specs#130', 'restact-specs/issues/130', 'stackumi#6870', 'HTTP 408 Request Timeout', 'href="#409-object-binding-when-deploying-a-verb"']) {
    assert.deepEqual(hits(t), [], t);
  }
});

test('embargo: the published event-name rule passes now that its fix has shipped', () => {
  for (const t of ['An event name is 1-128 bytes with no ASCII control characters (U+0000-U+001F, U+007F)', 'the event name is refused with `invalid-input`']) assert.deepEqual(hits(t), [], t);
});

test('embargo: phrases, emails and private hostnames', () => {
  for (const t of ['a residual risk remains', 'Residual Risk', 'the H5b gap', 'H8 item', 'chris@example.com', 'pathfinder', 'host.tail1234.ts.net', 'join the tailnet', 'mailto:chris@example.com', 'k3d-dev-registry:5050', 'ssh chris@discovery', 'ssh discovery', 'kubectl --context discovery get pods', 'discovery.local']) {
    assert.ok(hits(t).length > 0, t);
  }
});

test('embargo: the paging cursor field name is a leak, word-bounded', () => {
  assert.ok(hits('"next":{"orderValue":"02"}').length > 0);
  assert.deepEqual(hits('the orderValues are sorted'), []);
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

test('embargo: design-record ids are refused in every spelling', () => {
  for (const t of ['ADR-0071', 'see ADR 0071.', 'ADR0071', 'adr-0071', 'Adr 118', 'ADR-71', '(ADR-0094 D8)', '[ADR-0071](/x)', 'href="#adr-0071-the-thing"', '{"t":"ADR-0117"}', 'ADR-0012', 'ADR 1200']) {
    assert.ok(hits(t).length > 0, t);
  }
  for (const t of ['ADR', 'ADRs', 'an ADR is a record', 'HADR-0071', 'ADR-01200', 'ADR-7', 'href="#adr-section"', 'color:#a3b0b8', 'v0.71.0', 'ADR-x']) assert.deepEqual(hits(t), [], t);
});

const SHIPPED_ALLOW = JSON.parse(fs.readFileSync(path.join(HERE, 'embargo.json'), 'utf8')).allow;
const TROUBLE = 'operate/troubleshooting/index.html';
const scanFile = (rel, text) => scan(text, EMBARGO, SHIPPED_ALLOW, rel);

test('allow: the three quoted server messages pass on the troubleshooting page only', () => {
  const quoted = [
    'or * to accept any Host (ADR-0117)</span>',
    'is a misconfiguration (ADR-0094 D8). Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT (ADR-0087 D3), or unset',
    'set RESTACT_ALLOWED_HOSTS to the host names clients use (ADR-0117)&#x22;,',
  ];
  for (const q of quoted) {
    assert.deepEqual(scanFile(TROUBLE, q), [], q);
    assert.ok(scanFile('operate/other/index.html', q).length > 0, q);
  }
  assert.ok(SHIPPED_ALLOW.length <= 4 && SHIPPED_ALLOW.every((a) => /#425/.test(a.why)));
});

test('allow: the same id in other text fails, even on the troubleshooting page', () => {
  for (const t of ['<p>This is documented in (ADR-0117) as well.</p>', 'accept any Host (ADR-0118)', 'see ADR-0117', 'to accept any Host (ADR-0117) and ADR-0071', 'a misconfiguration (ADR-0071)']) {
    assert.ok(scanFile(TROUBLE, t).length > 0, t);
  }
  assert.equal(scanFile(TROUBLE, 'to accept any Host (ADR-0117) then see (ADR-0117)').length, 1);
  assert.equal(scanFile('a/' + TROUBLE, 'to accept any Host (ADR-0117)').length, 1);
});

test('CLI: ids fail the gate; the troubleshooting contexts pass only at their own path', () => {
  const ok = dist({ [TROUBLE]: '<p>or * to accept any Host (ADR-0117)</p>', 'index.html': '<p>ADRs and ADR</p>' });
  assert.equal(cli('--dir', ok).status, 0);
  const bad1 = dist({ [TROUBLE]: '<p>or * to accept any Host (ADR-0117)</p><p>see ADR-0117</p>' });
  assert.equal(cli('--dir', bad1).status, 1);
  const bad2 = dist({ 'http-api/index.html': '<p>See ADR-0071.</p>', 'x/y.json': '{"a":"or * to accept any Host (ADR-0117)"}' });
  const r = cli('--dir', bad2);
  assert.equal(r.status, 1);
  assert.match(r.stdout, /http-api\/index\.html: ADR-0071/);
  assert.match(r.stdout, /x\/y\.json: ADR-0117/);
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

test('CLI: leaks in html/txt/xml/json exit 1, listing file: match; css and js are not scanned', () => {
  const d = dist({
    'index.html': '<p>ok</p>', 'deep/page/index.html': '<p>see #195</p>', 'robots.txt': 'pathfinder',
    'sitemap.xml': '<a>restact#419</a>', 'pagefind/meta.json': '{"t":"residual risk"}', 'app.js': 'pathfinder #195', 'x.css': 'tailscale',
  });
  const r = cli('--dir', d);
  assert.equal(r.status, 1);
  const o = r.stdout + r.stderr;
  assert.match(o, /deep\/page\/index\.html: #195/);
  assert.match(o, /robots\.txt: pathfinder/);
  assert.match(o, /sitemap\.xml: restact#419/);
  assert.match(o, /pagefind\/meta\.json: residual risk/);
  assert.doesNotMatch(o, /app\.js|x\.css/);
});

test('CLI: svg, md and mmd files are scanned too', () => {
  const d = dist({ 'a.svg': '<text>pathfinder</text>', 'b.md': 'pathfinder', 'c/d.mmd': 'pathfinder' });
  const o = cli('--dir', d);
  assert.equal(o.status, 1);
  for (const f of ['a.svg', 'b.md', 'c/d.mmd']) assert.ok((o.stdout + o.stderr).includes(f), f);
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
