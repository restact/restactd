// Tests for sync-content.mjs (see CONTRACT.md).
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SYNC = path.join(HERE, 'sync-content.mjs');
const FIX = path.join(HERE, 'fixtures/sync');
const { toStarlight, convertAlerts, rewriteLinks, embedC4, buildSidebar, stripOmitted, orderViews, viewLabel, rewriteImages, stripRefs } = await import(pathToFileURL(SYNC).href);

const REPO = 'https://github.com/restact/restactd';
const PAGES = [
  { src: 'docs/http-api.md', slug: 'reference/http-api' },
  { src: 'docs/start/quickstart.md', slug: 'start/quickstart' },
];
const tmpDirs = [];
const tmp = () => { const d = fs.mkdtempSync(path.join(os.tmpdir(), 'sync-')); tmpDirs.push(d); return d; };
after(() => { for (const d of tmpDirs) fs.rmSync(d, { recursive: true, force: true }); });
const rw = (md, over = {}) =>
  rewriteLinks(md, { srcPath: 'docs/start/quickstart.md', pages: PAGES, repoUrl: REPO, base: '/restactd', root: FIX, ...over });

// ---- toStarlight
test('toStarlight: H1 becomes title and leaves the body; first paragraph becomes a stripped description', () => {
  const r = toStarlight('# Hello world\n\nThis is **bold**, `code` and a [link](x.md) in prose.\n\n## Next\n\nmore\n', 'docs/a.md');
  assert.equal(r.frontmatter.title, 'Hello world');
  assert.equal(r.frontmatter.description, 'This is bold, code and a link in prose.');
  assert.ok(!/^# Hello/m.test(r.body));
  assert.match(r.body, /This is \*\*bold\*\*/);
  assert.match(r.body, /## Next/);
});

test('toStarlight: description skips lists, fences, comments and is capped at 200 chars', () => {
  const r = toStarlight(`# T\n\n<!-- c4:X -->\n\n- item\n\n${'word '.repeat(100)}\n`, 'docs/a.md');
  assert.ok(r.frontmatter.description.startsWith('word word'));
  assert.ok(r.frontmatter.description.length <= 200);
});

test('toStarlight: H1 inside a code fence is not the title; no H1 falls back to the file name', () => {
  const r = toStarlight('```sh\n# comment\n```\n\nBody text here.\n', 'docs/my-page.md');
  assert.equal(r.frontmatter.title, 'My page');
  assert.match(r.body, /# comment/);
});

// ---- alerts
test('convertAlerts: maps all five kinds', () => {
  const out = (k) => convertAlerts(`> [!${k}]\n> Line one\n> Line two\n`);
  assert.equal(out('NOTE'), ':::note\nLine one\nLine two\n:::\n');
  assert.equal(out('TIP'), ':::tip\nLine one\nLine two\n:::\n');
  assert.equal(out('IMPORTANT'), ':::note\nLine one\nLine two\n:::\n');
  assert.equal(out('WARNING'), ':::caution\nLine one\nLine two\n:::\n');
  assert.equal(out('CAUTION'), ':::danger\nLine one\nLine two\n:::\n');
});

test('convertAlerts: plain blockquotes and fenced alerts are untouched', () => {
  const md = '> just a quote\n\n```md\n> [!NOTE]\n> inside fence\n```\n';
  assert.equal(convertAlerts(md), md);
});

// ---- links
test('rewriteLinks: page links become slug URLs with base and anchor', () => {
  assert.equal(rw('[x](../http-api.md#errors)'), '[x](/restactd/reference/http-api/#errors)');
  assert.equal(rw('[x](../http-api.md)'), '[x](/restactd/reference/http-api/)');
  assert.equal(rw('[x](./quickstart.md)'), '[x](/restactd/start/quickstart/)');
  assert.equal(rw('[x](../http-api.md)', { base: '' }), '[x](/reference/http-api/)');
});

test('rewriteLinks: repo files and dirs go to GitHub; decision records become plain text', () => {
  assert.equal(rw('[l](../../host/src/lib.rs)'), `[l](${REPO}/blob/main/host/src/lib.rs)`);
  assert.equal(rw('[h](../../host/)'), `[h](${REPO}/tree/main/host)`);
  assert.equal(rw('See [the ADR](../../spec/decisions/0001-x.md#d1) now.'), 'See the ADR now.');
  assert.equal(rw('See [spec/decisions/0001-x.md](../../spec/decisions/0001-x.md).'), 'See the design record.');
  assert.doesNotMatch(rw('[a](../../spec/decisions/0001-x.md)'), /spec|decisions|\(/);
});

test('rewriteLinks: a link whose text is code is rewritten; code spans that are not link text are not', () => {
  assert.equal(rw('[`host/`](../../host/)'), `[\`host/\`](${REPO}/tree/main/host)`);
  assert.equal(rw('see [`a` and `b`](../../host/src/lib.rs) now'), `see [\`a\` and \`b\`](${REPO}/blob/main/host/src/lib.rs) now`);
  assert.equal(rw('[`spec/decisions/0001-x.md`](../../spec/decisions/0001-x.md)'), 'the design record');
  assert.equal(rw('use `[x](../nope.md)` here'), 'use `[x](../nope.md)` here');
});

test('rewriteLinks: absolute, anchor, mailto, root-absolute and image links are untouched', () => {
  for (const l of ['[a](https://example.com/x)', '[a](#top)', '[a](mailto:x@y.co)', '[a](/already/absolute)', '![i](../images/x.svg)']) {
    assert.equal(rw(l), l);
  }
});

test('rewriteLinks: links inside fenced code are untouched; a missing target throws naming it', () => {
  const fenced = '```md\n[x](../nope.md)\n```\n';
  assert.equal(rw(fenced), fenced);
  assert.throws(() => rw('[x](../../does/not/exist.md)'), /does\/not\/exist\.md/);
});

// ---- c4 embedding
test('embedC4: marker embeds the LikeC4 export as Mermaid', () => {
  const out = embedC4('before\n<!-- c4:SystemContext -->\nafter\n', path.join(FIX, 'c4'), 'fail');
  assert.equal(out, 'before\n```mermaid\nflowchart TB\n  client["Client"] --> restactd["restactd"]\n```\nafter\n');
});

test('embedC4: a missing view throws in fail mode and shows a placeholder otherwise', () => {
  assert.throws(() => embedC4('<!-- c4:Nope -->\n', path.join(FIX, 'c4'), 'fail'), /Nope/);
  const out = embedC4('<!-- c4:Nope -->\n', path.join(FIX, 'c4'), 'placeholder');
  assert.match(out, /C4 view Nope unavailable/);
  assert.doesNotMatch(out, /```mermaid/);
});

// ---- sidebar
test('buildSidebar: groups in first-appearance order, items by order', () => {
  const m = [
    { src: 'a', slug: 'g/two', group: 'Guides', order: 2, label: 'Two' },
    { src: 'b', slug: 's/one', group: 'Start', order: 1, label: 'One' },
    { src: 'c', slug: 'g/one', group: 'Guides', order: 1, label: 'One' },
  ];
  assert.deepEqual(buildSidebar(m), [
    { label: 'Guides', items: [{ label: 'One', slug: 'g/one' }, { label: 'Two', slug: 'g/two' }] },
    { label: 'Start', items: [{ label: 'One', slug: 's/one' }] },
  ]);
});

// ---- CLI end to end
function setup(manifest) {
  const root = tmp();
  fs.cpSync(FIX, root, { recursive: true });
  if (manifest) fs.writeFileSync(path.join(root, 'manifest.json'), JSON.stringify(manifest));
  const out = path.join(root, 'out');
  fs.mkdirSync(path.join(out, 'old'), { recursive: true });
  fs.writeFileSync(path.join(out, 'index.mdx'), 'HOME');
  fs.writeFileSync(path.join(out, '404.md'), 'NF');
  fs.writeFileSync(path.join(out, 'stale.md'), 'x');
  fs.writeFileSync(path.join(out, 'old/page.md'), 'x');
  return { root, out };
}
const run = (root, out, ...extra) =>
  spawnSync(process.execPath, [SYNC, '--root', root, '--manifest', path.join(root, 'manifest.json'), '--out', out,
    '--c4-dir', path.join(root, 'c4'), '--repo-url', REPO, '--base', '/restactd', ...extra],
    // A release build exports DOCS_REF; these cells assert the default ref.
    { encoding: 'utf8', env: { ...process.env, DOCS_REF: '' } });

test('CLI: writes pages with frontmatter, converted body, wipes stale output, keeps index.mdx and 404.md', () => {
  const { root, out } = setup();
  const r = run(root, out);
  assert.equal(r.status, 0, r.stderr);
  const page = fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8');
  assert.match(page, /^---\ntitle: "Intro page"\n/);
  assert.match(page, /description: "Intro uses the guide, reads lib/);
  assert.ok(page.includes(`editUrl: "${REPO}/edit/main/docs/intro.md"\n`));
  assert.match(page, /sidebar:\n {2}label: "Intro"\n {2}order: 1\n/);
  assert.match(page, /\(\/restactd\/guides\/guide\/#setup\)/);
  assert.match(page, new RegExp(`\\(${REPO}/blob/main/host/src/lib\\.rs\\)`));
  assert.match(page, /:::note\nRemember this\.\n:::/);
  assert.match(page, /```mermaid\nflowchart TB/);
  assert.match(page, /\[not rewritten\]\(missing-in-fence\.md\)/);
  assert.equal(fs.readFileSync(path.join(out, 'index.mdx'), 'utf8'), 'HOME');
  assert.equal(fs.readFileSync(path.join(out, '404.md'), 'utf8'), 'NF');
  assert.ok(!fs.existsSync(path.join(out, 'stale.md')));
  assert.ok(!fs.existsSync(path.join(out, 'old')));
});

test('CLI: generates architecture/c4-all-views.md with only LikeC4 exports, context first, with human headings and an intro', () => {
  const { root, out } = setup();
  fs.writeFileSync(path.join(root, 'c4/other-HostOther.mmd'), 'flowchart TB');
  fs.writeFileSync(path.join(root, 'c4/likec4-Service_v2-API.mmd'), 'flowchart LR\n  api["HTTP API"]');
  assert.equal(run(root, out).status, 0);
  const p = fs.readFileSync(path.join(out, 'architecture/c4-all-views.md'), 'utf8');
  assert.equal(p.match(/```mermaid/g)?.length, 3);
  assert.match(p, /## Service_v2-API/);
  assert.doesNotMatch(p, /HostOther|<!-- c4:/);
  const a = p.indexOf('## System context'), b = p.indexOf('## Containers');
  assert.ok(a > 0 && b > a, 'System context before Containers');
  assert.match(p, /^[^#\n].*\.\n/m, 'a one-sentence intro');
  assert.match(p, /```mermaid\n---\nconfig:\n  htmlLabels: false\n---\nflowchart LR/);
  assert.match(p, /```mermaid\nflowchart TB/);
  assert.match(p, /\neditUrl: false\n/, 'a generated page has no source to edit');
});

test('CLI: without --repo-url the edit link uses the site config repository and branch', async () => {
  const { REPO_URL, REPO_BRANCH } = await import(pathToFileURL(path.join(HERE, '../site.config.mjs')).href);
  const { root, out } = setup();
  const r = spawnSync(process.execPath, [SYNC, '--root', root, '--manifest', path.join(root, 'manifest.json'), '--out', out,
    '--c4-dir', path.join(root, 'c4')], { encoding: 'utf8' });
  assert.equal(r.status, 0, r.stderr);
  assert.ok(fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8').includes(`editUrl: "${REPO_URL}/edit/${REPO_BRANCH}/docs/intro.md"\n`));
});

test('CLI: a repo URL with a trailing slash still gives a clean edit link', () => {
  const { root, out } = setup();
  assert.equal(run(root, out, '--repo-url', `${REPO}/`).status, 0);
  assert.ok(fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8').includes(`editUrl: "${REPO}/edit/main/docs/intro.md"\n`));
});

test('CLI: a missing c4 view fails by default and passes with --c4-missing placeholder', () => {
  const { root, out } = setup();
  fs.rmSync(path.join(root, 'c4/likec4-SystemContext.mmd'));
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /SystemContext/);
  const { root: r2, out: o2 } = setup();
  fs.rmSync(path.join(r2, 'c4'), { recursive: true });
  const ok = run(r2, o2, '--c4-missing', 'placeholder');
  assert.equal(ok.status, 0, ok.stderr);
  assert.match(fs.readFileSync(path.join(o2, 'start/intro.md'), 'utf8'), /C4 view SystemContext unavailable/);
});

test('CLI: a missing src fails unless --allow-missing, which writes a marked stub', () => {
  const m = JSON.parse(fs.readFileSync(path.join(FIX, 'manifest.json'), 'utf8'));
  m.push({ src: 'docs/not-written.md', slug: 'guides/later', group: 'Guides', order: 5, label: 'Later' });
  const { root, out } = setup(m);
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /docs\/not-written\.md/);
  const ok = run(root, out, '--allow-missing');
  assert.equal(ok.status, 0, ok.stderr);
  const stub = fs.readFileSync(path.join(out, 'guides/later.md'), 'utf8');
  assert.match(stub, /title: "Later"/);
  assert.match(stub, /This page is a stub/);
  assert.match(stub, /\neditUrl: false\n/, 'a stub has no source to edit');
});

test('CLI: a duplicate slug fails naming the slug', () => {
  const m = JSON.parse(fs.readFileSync(path.join(FIX, 'manifest.json'), 'utf8'));
  m.push({ ...m[1], src: 'docs/guide.md' });
  const { root, out } = setup(m);
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /guides\/guide/);
});

test('CLI: a link to a nonexistent file fails the run naming source and target', () => {
  const { root, out } = setup();
  fs.appendFileSync(path.join(root, 'docs/guide.md'), '\nSee [gone](gone.md).\n');
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /gone\.md/);
});

// ---- site:omit markers
test('viewLabel and orderViews: human headings, numbered splits, context to deployment', () => {
  const keys = ['DockerDeployment', 'ClientCoreComponents', 'HostSupport2', 'BridgeComponents', 'HostCapabilityConfinement', 'HostSupport1', 'HostComponents', 'Containers', 'SystemContext'];
  const ordered = orderViews(keys);
  assert.deepEqual(ordered, ['SystemContext', 'Containers', 'HostComponents', 'HostCapabilityConfinement', 'HostSupport1', 'HostSupport2', 'BridgeComponents', 'ClientCoreComponents', 'DockerDeployment']);
  assert.deepEqual(ordered.map((k) => viewLabel(k, ordered)), ['System context', 'Containers', 'Host components', 'Host: capability confinement', 'Host: support (1 of 2)', 'Host: support (2 of 2)', 'restact mcp components', 'Client core components', 'Deployment']);
});

test('stripOmitted: removes the region and both marker lines', () => {
  const md = 'keep one\n<!-- site:omit -->\nsecret\nmore secret\n<!-- /site:omit -->\nkeep two\n';
  assert.equal(stripOmitted(md, 'docs/a.md'), 'keep one\nkeep two\n');
  assert.equal(stripOmitted('no markers\n', 'docs/a.md'), 'no markers\n');
  const two = '<!-- site:omit -->\na\n<!-- /site:omit -->\nmid\n<!-- site:omit -->\nb\n<!-- /site:omit -->\n';
  assert.equal(stripOmitted(two, 'docs/a.md'), 'mid\n');
});

test('stripOmitted: unclosed, stray close and nested markers throw naming the file', () => {
  assert.throws(() => stripOmitted('<!-- site:omit -->\nx\n', 'docs/a.md'), /docs\/a\.md/);
  assert.throws(() => stripOmitted('x\n<!-- /site:omit -->\n', 'docs/a.md'), /docs\/a\.md/);
  assert.throws(() => stripOmitted('<!-- site:omit -->\n<!-- site:omit -->\n<!-- /site:omit -->\n<!-- /site:omit -->\n', 'docs/a.md'), /nested/);
});

test('CLI: omitted regions never reach the synced page, and a bad marker fails the run', () => {
  const { root, out } = setup();
  fs.appendFileSync(path.join(root, 'docs/guide.md'), '\n<!-- site:omit -->\nEMBARGOED-TEXT\n<!-- /site:omit -->\n');
  assert.equal(run(root, out).status, 0);
  assert.doesNotMatch(fs.readFileSync(path.join(out, 'guides/guide.md'), 'utf8'), /EMBARGOED-TEXT|site:omit/);
  fs.appendFileSync(path.join(root, 'docs/guide.md'), '\n<!-- site:omit -->\nunclosed\n');
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /guide\.md/);
});

// ---- images
test('rewriteImages: relative images are collected and re-pointed under the public asset prefix', () => {
  const r = rewriteImages('a ![A pic](../images/pic.svg "t") b ![ext](https://x.io/i.png) ![abs](/already.png)\n```md\n![in fence](../nope.png)\n```\n',
    { srcPath: 'docs/start/quickstart.md', base: '/restactd', root: path.join(FIX) });
  assert.deepEqual(r.assets, ['docs/images/pic.svg']);
  assert.match(r.md, /!\[A pic\]\(\/restactd\/docs-assets\/docs\/images\/pic\.svg "t"\)/);
  assert.match(r.md, /\(https:\/\/x\.io\/i\.png\) !\[abs\]\(\/already\.png\)/);
  assert.match(r.md, /!\[in fence\]\(\.\.\/nope\.png\)/);
  assert.throws(() => rewriteImages('![x](missing.png)', { srcPath: 'docs/a.md', base: '', root: FIX }), /missing\.png/);
});

test('CLI: referenced images are copied to public/docs-assets and the reference is rewritten; a missing image fails', () => {
  const { root, out } = setup();
  fs.mkdirSync(path.join(root, 'docs-site/public/docs-assets/stale'), { recursive: true });
  assert.equal(run(root, out).status, 0);
  assert.match(fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8'), /!\[A pic\]\(\/restactd\/docs-assets\/docs\/images\/pic\.svg\)/);
  assert.ok(fs.existsSync(path.join(root, 'docs-site/public/docs-assets/docs/images/pic.svg')));
  assert.ok(!fs.existsSync(path.join(root, 'docs-site/public/docs-assets/stale')));
  fs.appendFileSync(path.join(root, 'docs/guide.md'), '\n![gone](images/gone.png)\n');
  const r = run(root, out);
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /gone\.png/);
});

// ---- wildcard c4 markers
test('embedC4: <!-- c4:Prefix* --> embeds every matching view, naturally sorted, each under a caption', () => {
  const d = tmp();
  for (const k of ['HostSupport10', 'HostSupport2', 'HostSupport1', 'HostOther']) fs.writeFileSync(path.join(d, `likec4-${k}.mmd`), `flowchart LR\n  ${k}\n`);
  const out = embedC4('x\n<!-- c4:HostSupport* -->\ny\n', d, 'fail');
  assert.equal(out, 'x\n**Part 1 of 3**\n\n```mermaid\nflowchart LR\n  HostSupport1\n```\n\n**Part 2 of 3**\n\n```mermaid\nflowchart LR\n  HostSupport2\n```\n\n**Part 3 of 3**\n\n```mermaid\nflowchart LR\n  HostSupport10\n```\ny\n');
  assert.doesNotMatch(out, /HostOther/);
});

test('embedC4: a wildcard with no match throws in fail mode and shows a placeholder otherwise', () => {
  assert.throws(() => embedC4('<!-- c4:Nope* -->\n', path.join(FIX, 'c4'), 'fail'), /Nope\*/);
  const out = embedC4('<!-- c4:Nope* -->\n', path.join(FIX, 'c4'), 'placeholder');
  assert.match(out, /C4 view Nope\* unavailable/);
  assert.doesNotMatch(out, /```mermaid/);
});

test('stripOmitted: case, spacing and blockquote variants are all markers', () => {
  for (const [open, close] of [['<!-- SITE:OMIT -->', '<!-- /Site:Omit -->'], ['<!--site:omit-->', '<!--/site:omit-->'], ['<!--   site:omit   -->', '<!--  /site:omit  -->'], ['> <!-- site:omit -->', '> <!-- /site:omit -->'], ['>> <!-- site:omit -->', '>> <!-- /site:omit -->']]) {
    const out = stripOmitted(`keep\n${open}\n> secret\nmore\n${close}\nend\n`, 'docs/a.md');
    assert.equal(out, 'keep\nend\n', open);
  }
  const alert = stripOmitted('> [!NOTE]\n> shown\n> <!-- site:omit -->\n> hidden\n> <!-- /site:omit -->\n> shown too\n', 'docs/a.md');
  assert.equal(alert, '> [!NOTE]\n> shown\n> shown too\n');
});

test('stripOmitted: fails closed on a marker that is not a whole line, but not inside a code fence', () => {
  assert.throws(() => stripOmitted('text <!-- site:omit --> more\n', 'docs/a.md'), /docs\/a\.md/);
  assert.throws(() => stripOmitted('<!-- site:omit -->\nx\n<!-- /site:omit --> trailing\n', 'docs/a.md'), /docs\/a\.md/);
  assert.throws(() => stripOmitted('<!-- site:omit x -->\n', 'docs/a.md'), /docs\/a\.md/);
  for (const bad of ['<!-- site : omit -->', '<!-- site: omit -->', '<!-- SITE :OMIT -->', '<!-- /site :omit -->']) {
    assert.throws(() => stripOmitted(`a\n${bad}\nb\n`, 'docs/a.md'), /docs\/a\.md/, bad);
  }
  assert.equal(stripOmitted('```md\n<!-- site:omit -->\n```\n', 'docs/a.md'), '```md\n<!-- site:omit -->\n```\n');
});

test('rewriteLinks: a reference-style link to a decision record throws', () => {
  assert.throws(() => rw('See [the record][adr].\n\n[adr]: ../../spec/decisions/0001-x.md\n'), /decision record/);
  assert.equal(rw('See [x][r].\n\n[r]: ../../host/src/lib.rs\n'), `See [x][r].\n\n[r]: ${REPO}/blob/main/host/src/lib.rs\n`);
});

test('embedC4: preserves Containers boundaries, labels and styles exactly', () => {
  const dir = path.join(FIX, 'c4');
  const source = fs.readFileSync(path.join(dir, 'likec4-Containers.mmd'), 'utf8');
  assert.equal(embedC4('<!-- c4:Containers -->', dir), '```mermaid\n' + source + '```');
});

test('embedC4: single and wildcard markers accept every character the exporter allows in a key', () => {
  const dir = tmp();
  fs.writeFileSync(path.join(dir, 'likec4-Service_v2-API.mmd'), 'flowchart LR\n  api\n');
  for (const key of ['Service_v2-API', 'Service_v2-*']) {
    assert.match(embedC4(`<!-- c4:${key} -->`, dir), /```mermaid\nflowchart LR\n  api\n```/);
  }
});

test('embedC4: other Mermaid files cannot fill a missing single view or wildcard', () => {
  const dir = tmp();
  fs.writeFileSync(path.join(dir, 'other-HostSupport.mmd'), 'flowchart TB');
  for (const key of ['HostSupport', 'HostSupport*']) {
    assert.throws(() => embedC4(`<!-- c4:${key} -->`, dir), /HostSupport/);
  }
});

// ---- stripRefs (manifest flag stripRefs: true)
test('stripRefs: a parenthesised list of issue refs and decision ids goes, with the space before it', () => {
  assert.equal(stripRefs('Locks the directory (#522). Next.\n', 'CHANGELOG.md'), 'Locks the directory. Next.\n');
  assert.equal(stripRefs('as bytes (#558, #559, #561).\n', 'CHANGELOG.md'), 'as bytes.\n');
  assert.equal(stripRefs('A rule (ADR-0126) here.\n', 'CHANGELOG.md'), 'A rule here.\n');
  assert.equal(stripRefs('create-only(#182) write\n', 'CHANGELOG.md'), 'create-only write\n');
  assert.equal(stripRefs('both (#12, ADR-0034) end\n', 'CHANGELOG.md'), 'both end\n');
});

test('stripRefs: a trailing ref inside a parenthesis that has other words is trimmed, nothing else', () => {
  assert.equal(stripRefs('reads (capped at 6 MiB, ADR-0126) ok\n', 'CHANGELOG.md'), 'reads (capped at 6 MiB) ok\n');
  assert.equal(stripRefs('reads (capped at 6 MiB, #123) ok\n', 'CHANGELOG.md'), 'reads (capped at 6 MiB) ok\n');
  assert.equal(stripRefs('reads (capped, #1, ADR-0002) ok\n', 'CHANGELOG.md'), 'reads (capped) ok\n');
  assert.equal(stripRefs('Plain prose, with (parens) and a [link](#setup).\n', 'CHANGELOG.md'), 'Plain prose, with (parens) and a [link](#setup).\n');
});

test('stripRefs: code spans and fenced code keep their text', () => {
  const md = 'Use `(#12)` and `ADR-0001` here (#9).\n\n```sh\necho "(#5)" # ADR-0003\n```\n';
  assert.equal(stripRefs(md, 'CHANGELOG.md'), 'Use `(#12)` and `ADR-0001` here.\n\n```sh\necho "(#5)" # ADR-0003\n```\n');
  assert.equal(stripRefs('x (`a`, #3) y\n', 'CHANGELOG.md'), 'x (`a`) y\n');
});

test('stripRefs: a ref that is left over throws naming the file and the text', () => {
  assert.throws(() => stripRefs('Fixed in #77 for good.\n', 'CHANGELOG.md'), /CHANGELOG\.md.*#77/);
  assert.throws(() => stripRefs('Per ADR-0126 the cap holds.\n', 'CHANGELOG.md'), /CHANGELOG\.md.*ADR-0126/);
  assert.throws(() => stripRefs('Closes (see #5 and more).\n', 'CHANGELOG.md'), /#5/);
});

test('CLI: a stripRefs entry is cleaned and a leftover fails the run; an unflagged entry is left as written', () => {
  const { root, out } = setup([
    { src: 'docs/ref-changes.md', slug: 'p/ref', group: 'G', order: 1, label: 'Ref', stripRefs: true },
    { src: 'docs/plain-page.md', slug: 'p/plain', group: 'G', order: 2, label: 'Plain' },
  ]);
  fs.writeFileSync(path.join(root, 'docs/ref-changes.md'), '# Changes\n\nIntro line (#5).\n\n- Item (capped, ADR-0126) ok (#1, #2).\n');
  fs.writeFileSync(path.join(root, 'docs/plain-page.md'), '# Plain\n\nKeeps (#5) and ADR-0126 as written.\n');
  const r = run(root, out);
  assert.equal(r.status, 0, r.stderr);
  const ref = fs.readFileSync(path.join(out, 'p/ref.md'), 'utf8');
  assert.match(ref, /description: "Intro line\."/);
  assert.match(ref, /\n- Item \(capped\) ok\.\n/);
  assert.doesNotMatch(ref, /#\d|ADR-/);
  assert.match(fs.readFileSync(path.join(out, 'p/plain.md'), 'utf8'), /Keeps \(#5\) and ADR-0126 as written\.\n$/);
  fs.writeFileSync(path.join(root, 'docs/ref-changes.md'), '# Changes\n\nSee #5 now.\n');
  const bad = run(root, out);
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /docs\/ref-changes\.md.*#5/);
});

test('stripRefs: a leftover is judged by the leak scan patterns, so repo-qualified and URL forms fail', () => {
  for (const bad of ['see restactd#12 now', 'see PR#12 now', 'at github.com/x/y/issues/522 now', 'at x/pull/9 now', 'per adr-0126 now', 'per ADR 12 now']) {
    assert.throws(() => stripRefs(`${bad}\n`, 'CHANGELOG.md'), /CHANGELOG\.md/, bad);
  }
});

test('stripRefs: a link destination is not a ref list; an emptied bullet throws', () => {
  assert.throws(() => stripRefs('Go [to anchor](#12) now.\n', 'CHANGELOG.md'), /#12/); // left whole, then refused by the leftover check
  assert.throws(() => stripRefs('- (#5)\n', 'CHANGELOG.md'), /CHANGELOG\.md.*empty/i);
  assert.throws(() => stripRefs('  * (ADR-0001, #2)\n', 'CHANGELOG.md'), /empty/i);
  assert.equal(stripRefs('- kept (#5)\n', 'CHANGELOG.md'), '- kept\n');
});

// ---- the editor stubs and the release ref
const STUBS = ['sdk/js/restact.d.ts', 'sdk/python/restact.pyi', 'sdk/python/__builtins__.pyi'];
const guide = (md, over = {}) => rw(md, { srcPath: 'docs/guides/javascript.md', ...over });

test('rewriteLinks: a guide\'s relative link to each editor stub becomes an absolute blob URL on main', () => {
  for (const s of STUBS) {
    assert.equal(guide(`[stub](../../${s})`), `[stub](${REPO}/blob/main/${s})`);
  }
});

test('rewriteLinks: a release ref replaces main in blob and tree links; unset or empty keeps main', () => {
  assert.equal(guide('[s](../../sdk/js/restact.d.ts)', { ref: 'v1.2.3' }), `[s](${REPO}/blob/v1.2.3/sdk/js/restact.d.ts)`);
  assert.equal(guide('[d](../../host/src)', { ref: 'v1.2.3' }), `[d](${REPO}/tree/v1.2.3/host/src)`);
  assert.equal(guide('[s](../../sdk/js/restact.d.ts)', { ref: '' }), `[s](${REPO}/blob/main/sdk/js/restact.d.ts)`);
  assert.equal(guide('[s](../../sdk/js/restact.d.ts)', { ref: undefined }), `[s](${REPO}/blob/main/sdk/js/restact.d.ts)`);
});

const BAD_REFS = ['v1 2', 'v1\t2', 'a..b', '../x', '-v1', 'v1;rm', 'v1?x', 'v1#x', 'v1@{0}', 'v\xe9', 'v1/', '/v1', 'a//b', '.', './x', 'a/./b', 'a/-b'];

test('rewriteLinks: a ref that is not a plausible tag or branch name is refused, not put in a URL', () => {
  for (const ref of BAD_REFS) {
    assert.throws(() => guide('[s](../../sdk/js/restact.d.ts)', { ref }), /ref/i, JSON.stringify(ref));
  }
  for (const ref of ['v1.2.3', 'v1.2.3-rc.1', 'v0.1.0-rc.1', 'release/v1', 'refs/tags/v1', 'main', 'a_b']) {
    assert.doesNotThrow(() => guide('[s](../../sdk/js/restact.d.ts)', { ref }), ref);
  }
});

const runEnv = (root, out, env, ...extra) =>
  spawnSync(process.execPath, [SYNC, '--root', root, '--manifest', path.join(root, 'manifest.json'), '--out', out,
    '--c4-dir', path.join(root, 'c4'), '--repo-url', REPO, '--base', '/restactd', ...extra],
  { encoding: 'utf8', env: { ...process.env, DOCS_REF: '', ...env } });

test('CLI: --ref points blob links at the ref while the edit link stays on main', () => {
  const { root, out } = setup();
  const r = run(root, out, '--ref', 'v1.2.3');
  assert.equal(r.status, 0, r.stderr);
  const page = fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8');
  assert.ok(page.includes(`(${REPO}/blob/v1.2.3/host/src/lib.rs)`), page);
  assert.ok(page.includes(`editUrl: "${REPO}/edit/main/docs/intro.md"\n`), 'the edit link stays on main');
});

test('CLI: the DOCS_REF environment variable is the default ref; empty means main', () => {
  const a = setup();
  const ra = runEnv(a.root, a.out, { DOCS_REF: 'v9.8.7' });
  assert.equal(ra.status, 0, ra.stderr);
  const pa = fs.readFileSync(path.join(a.out, 'start/intro.md'), 'utf8');
  assert.ok(pa.includes(`(${REPO}/blob/v9.8.7/host/src/lib.rs)`), pa);
  assert.ok(pa.includes(`editUrl: "${REPO}/edit/main/docs/intro.md"\n`));
  const b = setup();
  const rb = runEnv(b.root, b.out, { DOCS_REF: '' });
  assert.equal(rb.status, 0, rb.stderr);
  assert.ok(fs.readFileSync(path.join(b.out, 'start/intro.md'), 'utf8').includes(`(${REPO}/blob/main/host/src/lib.rs)`));
});

test('CLI: --ref beats DOCS_REF', () => {
  const { root, out } = setup();
  const r = runEnv(root, out, { DOCS_REF: 'v9.8.7' }, '--ref', 'v1.2.3');
  assert.equal(r.status, 0, r.stderr);
  assert.ok(fs.readFileSync(path.join(out, 'start/intro.md'), 'utf8').includes(`/blob/v1.2.3/host/src/lib.rs`));
});

test('CLI: an implausible DOCS_REF or --ref fails the run naming ref and writes no page', () => {
  for (const ref of BAD_REFS) {
    const e = setup();
    const re = runEnv(e.root, e.out, { DOCS_REF: ref });
    assert.equal(re.status, 1, `DOCS_REF=${JSON.stringify(ref)} must exit 1`);
    assert.match(re.stderr, /ref/i);
    assert.ok(!fs.existsSync(path.join(e.out, 'start/intro.md')), `DOCS_REF=${JSON.stringify(ref)} wrote a page`);
    const f = setup();
    const rf = run(f.root, f.out, '--ref', ref);
    assert.equal(rf.status, 1, `--ref ${JSON.stringify(ref)} must exit 1`);
    assert.doesNotMatch(rf.stderr, /unknown argument/, '--ref must be a known flag');
    assert.match(rf.stderr, /ref/i);
    assert.ok(!fs.existsSync(path.join(f.out, 'start/intro.md')));
  }
});
