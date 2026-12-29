// check-site-build: the post-build validator (missing pages, build-log errors, thin pages).
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { slugPath } from './sync-content.mjs';
import { checkSiteBuild } from './check-site-build.mjs';

const CLI = path.join(path.dirname(fileURLToPath(import.meta.url)), 'check-site-build.mjs');
// Every temp dir is removed after the file's tests, passing or failing.
const tmpDirs = [];
const tmp = () => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), 'csb-'));
  tmpDirs.push(d);
  return d;
};
after(() => {
  for (const d of tmpDirs) fs.rmSync(d, { recursive: true, force: true });
});
const EDIT_BASE = 'https://github.com/restact/restactd/edit/main/';
const editLink = (href) => `<a href="${href}" class="sl-flex print:hidden" data-astro-cid-x><svg></svg>Edit page</a>`;
const page = (dist, slug, text = 'x', edit = '') => {
  const f = path.join(dist, ...slugPath('', slug).split('/').filter(Boolean), 'index.html');
  fs.mkdirSync(path.dirname(f), { recursive: true });
  fs.writeFileSync(f, `<html><div class="sl-markdown-content">${text}</div><footer>${edit ? editLink(edit) : ''}</footer></html>`);
};
const manifestOf = (d, entries) => {
  const f = path.join(d, 'm.json');
  fs.writeFileSync(f, JSON.stringify(entries));
  return f;
};
const llms = (dist, text = '# restactd\n\n> Documentation for restactd.\n') => {
  fs.mkdirSync(dist, { recursive: true });
  fs.writeFileSync(path.join(dist, 'llms.txt'), text);
  if (text.startsWith('# restactd')) for (const f of ['llms-full.txt', 'llms-small.txt']) fs.writeFileSync(path.join(dist, f), 'x');
};
const HOME_SRC = 'docs-site/src/content/docs/index.mdx';
// The hand-written home page and its source, which the gate requires whenever --repo-root is given.
const home = (dist, repoRoot, href = `${EDIT_BASE}${HOME_SRC}`) => {
  fs.mkdirSync(path.join(repoRoot, path.dirname(HOME_SRC)), { recursive: true });
  fs.writeFileSync(path.join(repoRoot, HOME_SRC), 'x');
  fs.mkdirSync(dist, { recursive: true });
  fs.writeFileSync(path.join(dist, 'index.html'), `<html>${href ? editLink(href) : ''}</html>`);
};
const GEN = { src: 'generated:c4-all-views', slug: 'architecture/c4-all-views' };

test('a diagram file with two lit elements breaks the one-light rule; one lit element passes', () => {
  const d = tmp();
  const m = manifestOf(d, [GEN]);
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'architecture/c4-all-views');
  fs.mkdirSync(path.join(dist, 'diagrams'));
  const lit = '<rect style="fill:#fff !important;stroke:#56d5c9 !important"/>';
  fs.writeFileSync(path.join(dist, 'diagrams', 'one.svg'), `<svg>${lit}<span style="color:#56d5c9 !important"/></svg>`);
  assert.deepEqual(checkSiteBuild({ dist, manifest: m }), []);
  fs.writeFileSync(path.join(dist, 'diagrams', 'two.svg'), `<svg>${lit}${lit}</svg>`);
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /two\.svg.*2 lit/);
});

test('slugPath collapses a trailing index', () => {
  assert.equal(slugPath('', 'a/b'), '/a/b/');
  assert.equal(slugPath('/x', 'a/index'), '/x/a/');
  assert.equal(slugPath('', 'index'), '/');
});

test('an empty or missing dist is a violation before anything else', () => {
  const d = tmp();
  const m = manifestOf(d, [GEN]);
  assert.match(checkSiteBuild({ dist: path.join(d, 'none'), manifest: m })[0], /missing or empty/);
  fs.mkdirSync(path.join(d, 'dist'));
  assert.match(checkSiteBuild({ dist: path.join(d, 'dist'), manifest: m })[0], /missing or empty/);
});

test('a manifest slug missing from dist is named; the c4 page is required even if the manifest drops it', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'a/one');
  const v = checkSiteBuild({ dist, manifest: manifestOf(d, [{ src: 'docs/a.md', slug: 'a/one' }, { src: 'docs/b.md', slug: 'a/two' }]) });
  assert.deepEqual(v, ['dist missing manifest slug: a/two', 'dist missing hardcoded page: architecture/c4-all-views']);
});

test('a complete dist passes', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'a/one');
  page(dist, 'architecture/c4-all-views');
  assert.deepEqual(checkSiteBuild({ dist, manifest: manifestOf(d, [{ src: 'docs/a.md', slug: 'a/one' }, GEN]) }), []);
});

test('build log: errors and unknown collisions are violations; the known 404 line is waived; a missing log is one', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'architecture/c4-all-views');
  const m = manifestOf(d, [GEN]);
  const log = path.join(d, 'build.log');
  fs.writeFileSync(log, 'ok\n');
  assert.deepEqual(checkSiteBuild({ dist, manifest: m, buildLog: log }), []);
  fs.writeFileSync(log, 'Could not render `/404` from route `/[...slug]` as it conflicts with higher priority route `/404`.\n');
  assert.deepEqual(checkSiteBuild({ dist, manifest: m, buildLog: log }), []);
  fs.writeFileSync(log, 'Could not render `/x` from route `/[...slug]` as it conflicts with higher priority route `/x`.\n12:00 [ERROR] [content] boom\n');
  const v = checkSiteBuild({ dist, manifest: m, buildLog: log });
  assert.equal(v.length, 2);
  assert.match(v[0], /route collision/);
  assert.match(v[1], /\[ERROR\]/);
  assert.match(checkSiteBuild({ dist, manifest: m, buildLog: path.join(d, 'nope.log') })[0], /does not exist/);
});

test('minimum body: a page rendered as a bare title fails when --repo-root is given; generated sources are skipped', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  fs.mkdirSync(path.join(d, 'repo/docs'), { recursive: true });
  fs.writeFileSync(path.join(d, 'repo/docs/a.md'), `---\ntitle: A\n---\n${'word '.repeat(200)}`);
  page(dist, 'a/one', 'tiny', `${EDIT_BASE}docs/a.md`);
  page(dist, 'architecture/c4-all-views', 'tiny');
  home(dist, path.join(d, 'repo'));
  const m = manifestOf(d, [{ src: 'docs/a.md', slug: 'a/one' }, GEN]);
  assert.deepEqual(checkSiteBuild({ dist, manifest: m }), []);
  const v = checkSiteBuild({ dist, manifest: m, repoRoot: path.join(d, 'repo') });
  assert.equal(v.length, 1);
  assert.match(v[0], /truncated: a\/one/);
  page(dist, 'a/one', 'word '.repeat(150), `${EDIT_BASE}docs/a.md`);
  assert.deepEqual(checkSiteBuild({ dist, manifest: m, repoRoot: path.join(d, 'repo') }), []);
});

test('edit links: each synced page points at its source on main; the generated page has none; nothing points into the content tree', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  const repoRoot = path.join(d, 'repo');
  fs.mkdirSync(path.join(repoRoot, 'docs'), { recursive: true });
  fs.writeFileSync(path.join(repoRoot, 'docs/a.md'), 'word '.repeat(10));
  const m = manifestOf(d, [{ src: 'docs/a.md', slug: 'a/one' }, GEN]);
  home(dist, repoRoot);
  const run = (link, genLink = '') => {
    page(dist, 'a/one', 'word '.repeat(10), link);
    page(dist, 'architecture/c4-all-views', 'x', genLink);
    return checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n');
  };
  assert.equal(run(`${EDIT_BASE}docs/a.md`), '');
  assert.match(run(''), /a\/one: no Edit link/);
  assert.match(run(`${EDIT_BASE}docs/other.md`), /a\/one: Edit link .*docs\/other\.md.* expected .*docs\/a\.md/);
  assert.match(run(`${EDIT_BASE}docs-site/src/content/docs/a/one.md`), /points into the generated content tree/);
  assert.match(run(`${EDIT_BASE}docs/a.md`, `${EDIT_BASE}docs/a.md`), /c4-all-views: .*Edit link/);
  // The source must exist under the repo root, so a link to a file that is not there fails.
  fs.rmSync(path.join(repoRoot, 'docs/a.md'));
  assert.match(run(`${EDIT_BASE}docs/a.md`), /a\/one: .*docs\/a\.md.* does not exist/);
});

test('a page outside the manifest cannot link an edit into the generated content tree', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  const repoRoot = path.join(d, 'repo');
  fs.mkdirSync(path.join(repoRoot, 'docs'), { recursive: true });
  fs.writeFileSync(path.join(repoRoot, 'docs/a.md'), 'word '.repeat(10));
  const m = manifestOf(d, [{ src: 'docs/a.md', slug: 'a/one' }, GEN]);
  page(dist, 'a/one', 'word '.repeat(10), `${EDIT_BASE}docs/a.md`);
  page(dist, 'architecture/c4-all-views');
  home(dist, repoRoot);
  assert.equal(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), '');
  fs.writeFileSync(path.join(dist, '404.html'), `<html>${editLink(`${EDIT_BASE}docs-site/src/content/docs/404.md`)}</html>`);
  assert.match(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), /points into the generated content tree/);
});

test('the home page must carry its own Edit link to index.mdx, and that file must exist', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  const repoRoot = path.join(d, 'repo');
  const m = manifestOf(d, [GEN]);
  page(dist, 'architecture/c4-all-views');
  home(dist, repoRoot);
  assert.deepEqual(checkSiteBuild({ dist, manifest: m, repoRoot }), []);
  home(dist, repoRoot, '');
  assert.match(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), /home page: no Edit link/);
  home(dist, repoRoot, `${EDIT_BASE}docs/other.md`);
  assert.match(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), /home page: Edit link .*other\.md.* expected/);
  home(dist, repoRoot);
  fs.rmSync(path.join(repoRoot, HOME_SRC));
  assert.match(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), /home page: .*index\.mdx.* does not exist/);
  fs.rmSync(path.join(dist, 'index.html'));
  assert.match(checkSiteBuild({ dist, manifest: m, repoRoot }).join('\n'), /home page: no Edit link/);
  // Without --repo-root the home page is not checked.
  assert.deepEqual(checkSiteBuild({ dist, manifest: m }), []);
});

test('CLI: exit 1 with the violations on stderr, 0 when clean, 1 for a missing argument', () => {
  const d = tmp();
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'architecture/c4-all-views');
  const m = manifestOf(d, [GEN, { src: 'docs/z.md', slug: 'z' }]);
  const bad = spawnSync(process.execPath, [CLI, '--dist', dist, '--manifest', m], { encoding: 'utf8' });
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /manifest slug: z/);
  const ok = spawnSync(process.execPath, [CLI, '--dist', dist, '--manifest', manifestOf(d, [GEN])], { encoding: 'utf8' });
  assert.equal(ok.status, 0, ok.stderr);
  assert.equal(spawnSync(process.execPath, [CLI, '--dist', dist], { encoding: 'utf8' }).status, 1);
  // --repo-root turns on the Edit-link checks, so the missing home page link fails the run.
  const rooted = spawnSync(process.execPath, [CLI, '--dist', dist, '--manifest', manifestOf(d, [GEN]), '--repo-root', d], { encoding: 'utf8' });
  assert.equal(rooted.status, 1);
  assert.match(rooted.stderr, /home page/);
});

test('a diagram canvas with an inline min-width is a violation', () => {
  const d = tmp();
  const m = manifestOf(d, [GEN]);
  const dist = path.join(d, 'dist');
  llms(dist);
  page(dist, 'architecture/c4-all-views');
  assert.deepEqual(checkSiteBuild({ dist, manifest: m }), []);
  page(dist, 'architecture/c4-all-views', '<div class="ta-diagram-canvas" style="min-width: 1109px"></div>');
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /inline min-width/);
});

test('llms.txt must exist in dist and name the project', () => {
  const d = tmp();
  const m = manifestOf(d, [GEN]);
  const dist = path.join(d, 'dist');
  page(dist, 'architecture/c4-all-views');
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /missing llms\.txt/);
  llms(dist, '# Something else\n\n[a](/restactd/start/install/)\n');
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /llms\.txt.*restactd/);
  llms(dist);
  for (const f of ['llms-full.txt', 'llms-small.txt']) fs.rmSync(path.join(dist, f));
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /missing llms-full\.txt/);
  fs.writeFileSync(path.join(dist, 'llms-full.txt'), 'x');
  assert.match(checkSiteBuild({ dist, manifest: m }).join('\n'), /missing llms-small\.txt/);
  fs.writeFileSync(path.join(dist, 'llms-small.txt'), 'x');
  assert.deepEqual(checkSiteBuild({ dist, manifest: m }), []);
});
