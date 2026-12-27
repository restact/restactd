// Tests for check-public-leaks.mjs and the shipped embargo.json (see CONTRACT.md).
import { test, after } from 'node:test';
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

test('embargo: every issue and PR reference is refused, in every form, word-bounded', () => {
  for (const n of ['1', '42', '195', '419', '2910', '12345']) {
    for (const t of [`see #${n}.`, `#${n}`, `restactd#${n}`, `restact#${n}`, `github.com/x/y/issues/${n}`, `github.com/x/y/pull/${n}`, `(#${n})`, `[#${n}](/x)`, `>#${n}<`, `"#${n}"`, `Refs: #${n}`, `title="#${n}"`, `PR#${n}`, `<code>"#${n}"</code>`, `stackumi#${n}`, `restact-specs#${n}`, `--ref=#${n}`]) {
      assert.ok(hits(t).length > 0, t);
    }
  }
  for (const t of ['&#195;', '&#x2014;', 'color:#213', 'fill:#000', 'color: #333', 'stroke="#666"', "fill='#999'", 'flood-color="#000000"', 'stop-color="#000"', 'background-color:#111', 'C# 12', '#195abc', '#a3b0b8', 'href="#409-object-binding-when-deploying-a-verb"', 'issues/abc', 'pull/x1', 'restactd#x', 'C#', 'issues/']) {
    assert.deepEqual(hits(t), [], t);
  }
});

test('embargo: Expressive Code color pairs are markup, but the same digits in prose are an issue', () => {
  const span = '<span style="--0:#A3AEC6;--1:#596375">';
  assert.deepEqual(hits(span + 'comment</span>'), []);
  assert.deepEqual(hits('<span style="--0:#123456;--1:#abcdef">x</span>'), []);
  for (const text of ['#596375', 'see #596375.', '--1:#596375', 'title="#596375"', span + '#596375</span>']) {
    assert.deepEqual(hits(text).map(h => h.match), ['#596375'], text);
  }
});

test('embargo: a design-record id and its decision path are refused', () => {
  for (const t of ['ADR-0042', 'see ADR-0043 for', 'spec/decisions/0042-foo.md']) assert.ok(hits(t).length > 0, t);
  for (const t of ['ADR-00420', '10042-x', '0041-x.md', '0043-bar.md']) assert.deepEqual(hits(t), [], t);
});

test('embargo: any spec/decisions/ path is a leak', () => {
  for (const t of ['spec/decisions/0001-x.md', 'github.com/o/r/blob/main/spec/decisions/', 'github.com/o/r/tree/main/spec/decisions']) assert.ok(hits(t).length > 0, t);
  for (const t of ['records live in the `spec/decisions/` directory', 'the decisions of the spec']) assert.deepEqual(hits(t), [], t);
});

test('embargo: cross-repository references and ADR spellings', () => {
  for (const t of ['restact-specs#13', 'restact-specs#130', 'stackumi#6870', 'stackumi#687', 'github.com/restact/restact/issues/13', 'restact-specs/pull/13',
    'github.com/restact/restactd/issues/687', 'stackumi/pull/687', 'ADR 0042', 'adr-43', 'ADR0043']) {
    assert.ok(hits(t).length > 0, t);
  }
  for (const t of ['the known gaps', 'a known gap']) assert.deepEqual(hits(t), [], t);
  for (const t of ['HTTP 408 Request Timeout', 'href="#409-object-binding-when-deploying-a-verb"']) {
    assert.deepEqual(hits(t), [], t);
  }
});

test('embargo: the event-name rule is not a leak', () => {
  for (const t of ['An event name is 1-128 bytes with no ASCII control characters (U+0000-U+001F, U+007F)', 'the event name is refused with `invalid-input`']) assert.deepEqual(hits(t), [], t);
});

test('embargo: phrases, emails and private hostnames', () => {
  for (const t of ['chris@example.com', 'pathfinder', 'host.tail1234.ts.net', 'join the tailnet', 'mailto:chris@example.com', 'k3d-dev-registry:5050', 'ssh chris@discovery', 'ssh discovery', 'kubectl --context discovery get pods', 'discovery.local']) {
    assert.ok(hits(t).length > 0, t);
  }
  for (const t of ['a residual risk remains', 'Residual Risk', 'the H5b gap', 'H8 item']) assert.deepEqual(hits(t), [], t);
});

test('embargo: the paging cursor field name is not a leak', () => {
  assert.deepEqual(hits('"next":{"orderValue":"02"}'), []);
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
  for (const t of ['ADR-0071', 'see ADR 0071.', 'ADR0071', 'adr-0071', 'Adr 118', 'ADR-71', 'ADR-7', 'ADR 7', 'ADR #94', 'ADRs 0094', 'ADR\u20100094', 'ADR\u20130094', 'ADR\u20140094', 'ADR\u22120071', 'ADR - 0071', 'ADR \u2013 0071', 'ADR #43', 'ADR--0043', 'ADR\u20110043', '(ADR-0094 D8)', '[ADR-0071](/x)', 'href="#adr-0071-the-thing"', '{"t":"ADR-0117"}', 'ADR-0012', 'ADR 1200']) {
    assert.ok(hits(t).length > 0, t);
  }
  for (const t of ['ADR', 'ADRs', 'an ADR is a record', 'HADR-0071', 'ADR-00710', 'href="#adr-section"', 'color:#a3b0b8', 'v0.71.0', 'ADR-x']) assert.deepEqual(hits(t), [], t);
});

const TROUBLE = 'operate/troubleshooting/index.html';

// A fixture allow list (three quoted server messages, scoped to the troubleshooting page and llms-full.txt) that
// exercises the allow mechanism independently of what embargo.json ships.
const MSGS = [
  'is not a loopback address; set RESTACT_ALLOWED_HOSTS to the host names clients use (comma-separated), or * to accept any Host (ADR-0117)',
  'a destination allowlist with nothing to splice is a misconfiguration (ADR-0094 D8). Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT (ADR-0087 D3), or unset RESTACT_EGRESS_ALLOW.',
  'Host is not allowed; set RESTACT_ALLOWED_HOSTS to the host names clients use (ADR-0117)',
];
const FIXTURE_ALLOW = MSGS.map((text) => ({ file: '^(?:operate/troubleshooting/index\\.html|llms-full\\.txt)$', text, max: 2, why: 'fixture' }));
const scanFile = (rel, text) => scan(text, EMBARGO, FIXTURE_ALLOW, rel);

test('allow: the three quoted server messages pass on the troubleshooting page and llms-full.txt only', () => {
  for (const q of MSGS) {
    assert.deepEqual(scanFile(TROUBLE, `<span>${q}</span>`), [], q);
    assert.deepEqual(scanFile(TROUBLE, `${q} x ${q}`), [], 'twice');
    assert.ok(scanFile('operate/other/index.html', q).length > 0, q);
  }
  for (const q of MSGS) assert.deepEqual(scanFile('llms-full.txt', q), [], 'llms-full.txt repeats the page text');
  for (const q of MSGS) assert.ok(scanFile('llms-small.txt', q).length > 0, 'a path outside `file` fails');
});

test('allow: each shipped and fixture text holds only id hits', () => {
  const shipped = JSON.parse(fs.readFileSync(path.join(HERE, 'embargo.json'), 'utf8')).allow;
  for (const a of [...shipped, ...FIXTURE_ALLOW]) {
    const raw = scan(a.text, EMBARGO);
    assert.ok(raw.length > 0 && raw.every((h) => /^ADR/i.test(h.match)), a.text);
    assert.deepEqual(scan(a.text, EMBARGO, [a], TROUBLE), [], a.text);
  }
});

test('allow: the same id in other text fails, even on the troubleshooting page', () => {
  for (const t of ['<p>This is documented in (ADR-0117) as well.</p>', 'accept any Host (ADR-0118)', 'see ADR-0117', 'a misconfiguration (ADR-0071)',
    '<p>Set it to * to accept any Host (ADR-0117) in prose.</p>', 'Host is not allowed; set RESTACT_ALLOWED_HOSTS to the host names clients use (adr-0117)']) {
    assert.ok(scanFile(TROUBLE, t).length > 0, t);
  }
  assert.equal(scanFile(TROUBLE, `${MSGS[2]} then see (ADR-0117)`).length, 1);
  assert.equal(scanFile(TROUBLE, `${MSGS[2]} ${MSGS[2]} ${MSGS[2]}`).length, 1);
  assert.equal(scanFile('a/' + TROUBLE, MSGS[2]).length, 1);
  assert.deepEqual(scanFile(TROUBLE, `see ADR-0071 then ${MSGS[2]}`).map((h) => h.match), ['ADR-0071']);
  assert.equal(scan('ab ADR-0071 cd', ['ADR-\\d+ cd'], [{ file: '^x$', text: 'ab ADR-0071' }], 'x').length, 1);
  assert.equal(scan('ab ADR-0071 cd', ['ADR-\\d+ cd'], [{ file: '^x$', text: 'ADR-0071 cd' }], 'x').length, 0);
  assert.equal(scan('ADR-0071', ['ADR-\\d+'], [{ file: 'x', text: 'ADR-0071' }], 'ax').length, 1, 'file is anchored');
  assert.equal(scan('ADR-0071', ['ADR-\\d+'], [{ file: 'a', text: 'ADR-0071' }], 'xa').length, 1, 'file is anchored at the start');
  assert.equal(scan('ADR-0071', ['ADR-\\d+'], [{ file: 'x|y', text: 'ADR-0071' }], 'xz').length, 1, 'file is grouped');
});

const ALL = MSGS.map((m) => `<p>${m}</p>`).join('');
// The shipped patterns with the fixture allow list, for the CLI tests that exercise allow entries.
const fixtureDeny = () => {
  const f = path.join(dist({}), 'deny.json');
  fs.writeFileSync(f, JSON.stringify({ patterns: EMBARGO, allow: FIXTURE_ALLOW }));
  return f;
};

test('CLI: an allow entry whose text occurs nowhere fails as stale', () => {
  const d = dist({ 'a.html': 'ok', 'b.html': 'gone here' });
  const run = (allow) => {
    const deny = path.join(dist({}), 'deny.json');
    fs.writeFileSync(deny, JSON.stringify({ patterns: ['banana'], allow }));
    return cli('--dir', d, '--denylist', deny);
  };
  const stale = run([{ file: '^a\\.html$', text: 'gone', why: 'w' }]);
  assert.equal(stale.status, 1);
  assert.match(stale.stderr, /allow entry .*gone.* matched nothing in \^a\\\.html\$; remove it/);
  assert.equal(run([{ file: '^nofile$', text: 'gone', why: 'w' }]).status, 1);
  assert.equal(run([{ file: '^b\\.html$', text: 'gone', why: 'w' }]).status, 0);
  assert.equal(run([{ file: '^(?:a|b)\\.html$', text: 'gone', why: 'w' }]).status, 0);
});

test('CLI: a malformed allow entry exits 2', () => {
  const d = dist({ 'a.html': 'ok' });
  for (const allow of [[{ file: '', text: 'x' }], [{ text: 'x' }], [{ file: '^a$', text: '' }], [{ file: '^a$' }], [{ file: '^a$', text: 'x', max: 0 }], [{ file: '^a$', text: 'x', max: null }], [{ file: '(', text: 'x' }],
    [{ file: '^a$', text: 'x', why: '' }], [{ file: '^a$', text: 'x', why: 3 }], 'nope']) {
    const deny = path.join(d, 'deny.json');
    fs.writeFileSync(deny, JSON.stringify({ patterns: ['banana'], allow }));
    const r = cli('--dir', d, '--denylist', deny);
    assert.equal(r.status, 2, JSON.stringify(allow));
    assert.match(r.stderr, /allow/);
  }
});

test('CLI: ids fail the gate; the troubleshooting contexts pass only at their own path', () => {
  const deny = fixtureDeny();
  const ok = dist({ [TROUBLE]: ALL, 'index.html': '<p>ADRs and ADR</p>' });
  assert.equal(cli('--dir', ok, '--denylist', deny).status, 0);
  assert.equal(cli('--dir', dist({ [TROUBLE]: ALL }), '--denylist', deny).status, 0);
  const bad1 = dist({ [TROUBLE]: `${ALL}<p>see ADR-0117</p>` });
  assert.equal(cli('--dir', bad1, '--denylist', deny).status, 1);
  const bad2 = dist({ [TROUBLE]: ALL, 'http-api/index.html': '<p>See ADR-0071.</p>', 'x/y.json': '{"a":"or * to accept any Host (ADR-0117)"}' });
  const r = cli('--dir', bad2, '--denylist', deny);
  assert.equal(r.status, 1);
  assert.match(r.stdout, /http-api\/index\.html: ADR-0071/);
  assert.match(r.stdout, /x\/y\.json: ADR-0117/);
});

const made = [];
after(() => { for (const d of made) fs.rmSync(d, { recursive: true, force: true }); });
function dist(files) {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), 'leaks-'));
  made.push(d);
  for (const [p, c] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(d, p)), { recursive: true });
    fs.writeFileSync(path.join(d, p), c);
  }
  return d;
}
const cli = (...a) => spawnSync(process.execPath, [CHECK, ...a], { encoding: 'utf8' });

test('CLI: clean tree exits 0', () => {
  const d = dist({ 'index.html': '<p>The discovery document.</p>', 'a/b.json': '{"x":1}', [TROUBLE]: '<p>Host is not allowed</p>' });
  assert.equal(cli('--dir', d).status, 0);
});

test('CLI: leaks in html/txt/xml/json exit 1, listing file: match; css and js are not scanned', () => {
  const d = dist({
    'index.html': '<p>ok</p>', 'deep/page/index.html': '<p>see #123</p>', 'robots.txt': 'pathfinder',
    'sitemap.xml': '<a>restact#456</a>', 'pagefind/meta.json': '{"t":"tailnet"}', 'app.js': 'pathfinder #123', 'x.css': 'tailscale',
  });
  const r = cli('--dir', d);
  assert.equal(r.status, 1);
  const o = r.stdout + r.stderr;
  assert.match(o, /deep\/page\/index\.html: #123/);
  assert.match(o, /robots\.txt: pathfinder/);
  assert.match(o, /sitemap\.xml: restact#456/);
  assert.match(o, /pagefind\/meta\.json: tailnet/);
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
