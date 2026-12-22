#!/usr/bin/env node
// sync-content.mjs: copy the published docs/ pages into the Starlight content tree.
// docs/ stays the readable source; frontmatter, links and C4 diagrams are added here. See CONTRACT.md.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { REPO_URL, REPO_BRANCH } from '../site.config.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, '../..');
const GENERATED_C4 = 'generated:c4-all-views';
const KEEP = new Set(['index.mdx', '404.md']);

const FENCE = /^\s{0,3}(`{3,}|~{3,})/;

/** Call fn(line, inFence) for each line; returns lines mapped by fn (fn returns string[] or undefined to keep). */
function mapLines(md, fn) {
  const out = [];
  let fence = null;
  for (const line of md.split('\n')) {
    const m = FENCE.exec(line);
    let inFence = fence !== null;
    if (m) {
      if (fence === null) { fence = m[1][0]; inFence = true; }
      else if (m[1][0] === fence) { fence = null; out.push(...(fn(line, true) ?? [line])); continue; }
    }
    out.push(...(fn(line, inFence) ?? [line]));
  }
  return out.join('\n');
}

/** The URL path a slug is served at: a trailing `/index` collapses to the parent. `base` has no trailing slash. */
export function slugPath(base, slug) {
  const served = slug.replace(/(^|\/)index$/, '');
  return served ? `${base}/${served}/` : `${base}/`;
}

// A marker line: optional blockquote prefixes, any case, spaces inside the comment optional.
const OMIT_MARK = /^(?:>\s*)*<!--\s*(\/?)site:omit\s*-->$/i;

/**
 * Remove regions between site:omit markers, markers included. Fails closed: after stripping, any
 * line outside a code fence that still mentions site:omit is an error.
 */
export function stripOmitted(md, srcPath = '') {
  const out = [];
  let open = false;
  let fence = null;
  const lines = md.split('\n');
  lines.forEach((line, i) => {
    const mark = OMIT_MARK.exec(line.trim());
    if (!open) {
      const m = FENCE.exec(line.replace(/^(?:>\s*)+/, ''));
      if (m) {
        if (fence === null) fence = m[1][0];
        else if (m[1][0] === fence) fence = null;
      }
      if (fence === null && !m && mark) {
        if (mark[1]) throw new Error(`${srcPath}:${i + 1}: closing site:omit marker without an opening marker`);
        open = true;
        return;
      }
      out.push(line);
    } else if (mark && !mark[1]) {
      throw new Error(`${srcPath}:${i + 1}: nested site:omit marker`);
    } else if (mark) {
      open = false;
    }
  });
  if (open) throw new Error(`${srcPath}: site:omit marker is never closed`);
  let f = null;
  out.forEach((line, i) => {
    const m = FENCE.exec(line.replace(/^(?:>\s*)+/, ''));
    if (m) { if (f === null) f = m[1][0]; else if (m[1][0] === f) f = null; return; }
    if (f === null && /site\s*:\s*omit/i.test(line)) throw new Error(`${srcPath}: malformed site:omit marker near output line ${i + 1}`);
  });
  return out.join('\n');
}

/* Issue/PR refs and design-record ids, as the leak scan reads them. */
const REF = String.raw`(?:#\d+|ADR-\d{1,4})`;
const REF_ONLY_PAREN = new RegExp(String.raw`(?<!\]) ?\(\s*${REF}(?:\s*,\s*${REF})*\s*\)`, 'g');
const REF_TRAILING = new RegExp(String.raw`\s*,\s*${REF}(?:\s*,\s*${REF})*(?=\s*\))`, 'g');
/* One source of truth with the leak scan: its issue/PR and decision-id patterns (the first four in embargo.json). */
const REF_LEFT = new RegExp(
  JSON.parse(fs.readFileSync(path.join(HERE, 'embargo.json'), 'utf8')).patterns.slice(0, 4).map((p) => `(?:${p})`).join('|'),
  'i',
);

/**
 * For a manifest entry with `stripRefs: true` (CHANGELOG.md, which keeps its issue numbers and
 * decision ids as the repo's record): drop a parenthesised list made only of refs, and a trailing
 * `, #n` / `, ADR-nnnn` inside a parenthesis that has other words. Code spans and fenced code are
 * left alone. A ref still present outside code afterwards throws, so prose that cannot be cleaned
 * mechanically fails the build instead of being published.
 */
export function stripRefs(md, srcPath = '') {
  const spans = [];
  const clean = (line) => {
    spans.length = 0;
    const masked = line.replace(/`+[^`]*`+/g, (m) => `\u0000${spans.push(m) - 1}\u0000`);
    const out = masked.replace(REF_ONLY_PAREN, '').replace(REF_TRAILING, '');
    const left = REF_LEFT.exec(out);
    if (left) throw new Error(`${srcPath}: reference left in published prose: ${left[0]} (in: ${line.trim()})`);
    const bullet = /^\s*(?:[-*+]|\d+[.)])\s*$/;
    if (bullet.test(out) && !bullet.test(masked)) throw new Error(`${srcPath}: list item left empty after removing its refs: ${line.trim()}`);
    return out.replace(/\u0000(\d+)\u0000/g, (_, i) => spans[Number(i)]);
  };
  return mapLines(md, (line, inFence) => (inFence ? undefined : [clean(line)]));
}

function stripInline(s) {
  return s
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/<[^>]+>/g, '')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/(\*\*|__|\*|_)(\S(?:.*?\S)?)\1/g, '$2')
    .replace(/\s+/g, ' ')
    .trim();
}

function cap(s, max) {
  if (s.length <= max) return s;
  const cut = s.slice(0, max - 1).replace(/\s+\S*$/, '');
  return `${cut || s.slice(0, max - 1)}…`;
}

export function toStarlight(md, srcPath) {
  const lines = md.split('\n');
  let title = null;
  let titleAt = -1;
  let fence = null;
  for (let i = 0; i < lines.length; i++) {
    const m = FENCE.exec(lines[i]);
    if (m) { if (fence === null) fence = m[1][0]; else if (m[1][0] === fence) fence = null; continue; }
    if (fence === null && /^# \S/.test(lines[i])) { title = stripInline(lines[i].slice(2)); titleAt = i; break; }
  }
  let bodyLines = lines;
  if (titleAt >= 0) {
    bodyLines = lines.slice();
    bodyLines.splice(titleAt, bodyLines[titleAt + 1]?.trim() === '' ? 2 : 1);
  }
  if (title === null) {
    const stem = path.basename(srcPath, path.extname(srcPath)).replace(/-/g, ' ');
    title = stem.charAt(0).toUpperCase() + stem.slice(1);
  }
  // Description: first plain prose paragraph at or after the title position.
  let description = '';
  let para = [];
  let f = null;
  const flush = () => {
    if (para.length && !description) {
      const first = para[0].trim();
      if (!/^(#|>|[-*+]\s|\d+[.)]\s|\||<|:::|!\[|\[!)/.test(first)) description = cap(stripInline(para.join(' ')), 200);
    }
    para = [];
  };
  for (let i = Math.max(titleAt, 0); i < lines.length && !description; i++) {
    if (i === titleAt) continue;
    const line = lines[i];
    const m = FENCE.exec(line);
    if (m) {
      if (f === null) { flush(); f = m[1][0]; } else if (m[1][0] === f) f = null;
      continue;
    }
    if (f !== null) continue;
    if (line.trim() === '') flush(); else para.push(line);
  }
  flush();
  return { frontmatter: { title, description }, body: bodyLines.join('\n') };
}

const ALERT = { NOTE: 'note', TIP: 'tip', IMPORTANT: 'note', WARNING: 'caution', CAUTION: 'danger' };

export function convertAlerts(md) {
  const lines = md.split('\n');
  const out = [];
  let fence = null;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const fm = FENCE.exec(line);
    if (fm) { if (fence === null) fence = fm[1][0]; else if (m1(fm) === fence) fence = null; out.push(line); continue; }
    const a = fence === null ? /^>\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*(.*)$/i.exec(line) : null;
    if (!a) { out.push(line); continue; }
    out.push(`:::${ALERT[a[1].toUpperCase()]}`);
    if (a[2]) out.push(a[2]);
    while (i + 1 < lines.length && /^>/.test(lines[i + 1])) out.push(lines[++i].replace(/^>\s?/, ''));
    out.push(':::');
  }
  return out.join('\n');
}
const m1 = (m) => m[1][0];

const SCHEME = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;

// A tag or branch name for source links: unset or empty is the default branch; anything else must look like a
// git ref so a value from the environment can never alter the URL it is put into.
export function checkRef(ref) {
  if (ref === undefined || ref === null || ref === '') return REPO_BRANCH;
  // Each "/"-separated segment starts with a letter, digit or _, so no empty, ".", ".." or option-like segment gets in.
  if (typeof ref !== 'string' || !ref.split('/').every((seg) => /^[A-Za-z0-9_][A-Za-z0-9._-]*$/.test(seg)) || ref.includes('..')) {
    throw new Error(`implausible ref ${JSON.stringify(ref)}: want a tag or branch name (letters, digits, . _ - and / between non-empty parts)`);
  }
  return ref;
}

export function rewriteLinks(md, { srcPath, pages, repoUrl, base = '', root, ref }) {
  const gitRef = checkRef(ref);
  const dir = path.posix.dirname(srcPath);
  const byPageSrc = new Map(pages.map((p) => [p.src, p]));
  const rewrite = (target) => {
    if (!target || SCHEME.test(target) || target.startsWith('#') || target.startsWith('/')) return target;
    const hashAt = target.indexOf('#');
    const file = hashAt >= 0 ? target.slice(0, hashAt) : target;
    const anchor = hashAt >= 0 ? target.slice(hashAt) : '';
    const resolved = path.posix.normalize(path.posix.join(dir, file)).replace(/\/+$/, '');
    if (resolved === 'spec/decisions' || resolved.startsWith('spec/decisions/')) return null;
    const page = byPageSrc.get(resolved);
    if (page) return `${base}/${page.slug}/${anchor}`;
    const disk = path.join(root, resolved);
    if (resolved.startsWith('..') || !fs.existsSync(disk)) {
      throw new Error(`${srcPath}: link target not found: ${target}`);
    }
    return `${repoUrl}/${fs.statSync(disk).isDirectory() ? 'tree' : 'blob'}/${gitRef}/${resolved}${anchor}`;
  };
  return mapLines(md, (line, inFence) => {
    if (inFence) return undefined;
    const ref = /^(\s{0,3}\[[^\]]+\]:\s*)(\S+)(.*)$/.exec(line);
    if (ref) {
      const r = rewrite(ref[2]);
      if (r === null) throw new Error(`${srcPath}: reference-style link to a decision record; use an inline link so it can be dropped`);
      return [`${ref[1]}${r}${ref[3]}`];
    }
    // Code spans are left alone unless they are part of a link's text.
    return [line.replace(/(`+[^`]*`+)|(?<!!)(\[(?:[^\]`]|`[^`]*`)*\]\()([^)\s]+)((?:\s+"[^"]*")?\))/g, (whole, code, a, t, c) => {
      if (code) return code;
      const r = rewrite(t);
      if (r !== null) return `${a}${r}${c}`;
      const text = a.slice(1, -2);
      // Decision records are not published: keep the words, drop the link and any path in them.
      return /spec\/decisions/.test(text) || !text ? 'the design record' : text;
    })];
  });
}

const ASSET_DIR = 'docs-assets';

/** Re-point relative markdown images at `<base>/docs-assets/<repo path>`; returns the repo paths to copy. */
export function rewriteImages(md, { srcPath, base = '', root }) {
  const dir = path.posix.dirname(srcPath);
  const assets = new Set();
  const out = mapLines(md, (line, inFence) => {
    if (inFence) return undefined;
    return [line.split(/(`+[^`]*`+)/).map((seg, i) => (i % 2 ? seg
      : seg.replace(/(!\[[^\]]*\]\()([^)\s]+)((?:\s+"[^"]*")?\))/g, (whole, a, t, c) => {
        if (SCHEME.test(t) || t.startsWith('/') || t.startsWith('#')) return whole;
        const resolved = path.posix.normalize(path.posix.join(dir, t));
        if (resolved.startsWith('..') || !fs.existsSync(path.join(root, resolved))) {
          throw new Error(`${srcPath}: image not found: ${t}`);
        }
        assets.add(resolved);
        return `${a}${base}/${ASSET_DIR}/${resolved}${c}`;
      }))).join('')];
  });
  return { md: out, assets: [...assets].sort() };
}

/* One light per view. Structurizr styles the restactd boundary subgraph with the same Focus tag as
   the host, so a component view would carry two lit outlines. A boundary named
   "restactd" loses its stroke and colour here; the host (or the system node, in SystemContext,
   which is not a subgraph) stays the one lit element. */
export function oneLight(mmd) {
  return mmd.replace(
    /^(\s*subgraph \w+ \["restactd"\]\n\s*style \w+ fill:#[0-9a-fA-F]{6}),stroke:#[0-9a-fA-F]{6},color:#[0-9a-fA-F]{6}$/gm,
    '$1',
  );
}
/* The Containers view without its restactd boundary box. Mermaid lays the nodes outside a boundary
   out badly: the five external systems stack in one column, one rank each, and the host's Uses edges
   run behind the boxes in between. With no boundary they share a rank and every edge is clear. Each
   container's type line says Container, and the view title names the system.
   Structurizr's own switch for this (structurizr.softwareSystemBoundaries) is not honoured by its
   Mermaid exporter, so the box is removed from the exported text: the subgraph opener, its style line
   and its closing `end` (the boundary holds no nested subgraph). */
export function dropSystemBoundary(mmd) {
  const lines = mmd.split('\n');
  const open = lines.findIndex((l) => /^\s*subgraph \w+ \["restactd"\]$/.test(l));
  if (open === -1) return mmd;
  const close = lines.findIndex((l, i) => i > open && /^\s*end$/.test(l));
  if (close === -1) throw new Error('dropSystemBoundary: the restactd boundary has no closing end');
  if (lines.slice(open + 1, close).some((l) => /^\s*subgraph /.test(l))) throw new Error('dropSystemBoundary: nested subgraph inside the restactd boundary');
  const id = /subgraph (\w+)/.exec(lines[open])[1];
  return lines
    .filter((l, i) => i !== open && i !== close && !(i > open && i < close && new RegExp(`^\\s*style ${id} `).test(l)))
    .join('\n');
}
const fence = (c4Dir, key) => {
  const raw = fs.readFileSync(path.join(c4Dir, `structurizr-${key}.mmd`), 'utf8');
  const mmd = key === 'Containers' ? dropSystemBoundary(raw) : raw;
  return `\`\`\`mermaid\n${oneLight(mmd).replace(/\n+$/, '')}\n\`\`\``;
};

/** `<!-- c4:Key -->` embeds one view; `<!-- c4:Prefix* -->` embeds every view whose key starts with Prefix. */
export function embedC4(md, c4Dir, mode = 'fail') {
  const natural = new Intl.Collator('en', { numeric: true }).compare;
  const missing = (label) => {
    if (mode === 'fail') throw new Error(`C4 view ${label} missing in ${c4Dir} (run make c4-export)`);
    return `> C4 view ${label} unavailable: run \`make c4-export\` to generate it.`;
  };
  return md.split('\n').map((line) => {
    const m = /^<!-- c4:([A-Za-z0-9]+)(\*?) -->\s*$/.exec(line);
    if (!m) return line;
    if (!m[2]) return fs.existsSync(path.join(c4Dir, `structurizr-${m[1]}.mmd`)) ? fence(c4Dir, m[1]) : missing(m[1]);
    const keys = (fs.existsSync(c4Dir) ? fs.readdirSync(c4Dir) : [])
      .map((f) => /^structurizr-(.+)\.mmd$/.exec(f)?.[1])
      .filter((k) => k && k.startsWith(m[1]))
      .sort(natural);
    return keys.length ? keys.map((k) => `**${k}**\n\n${fence(c4Dir, k)}`).join('\n\n') : missing(`${m[1]}*`);
  }).join('\n');
}

export function buildSidebar(manifest) {
  const groups = new Map();
  manifest.forEach((p, i) => {
    if (!groups.has(p.group)) groups.set(p.group, []);
    groups.get(p.group).push({ label: p.label, slug: p.slug, order: p.order ?? 0, i });
  });
  return [...groups].map(([label, items]) => ({
    label,
    items: items.sort((a, b) => a.order - b.order || a.i - b.i).map(({ label: l, slug }) => ({ label: l, slug })),
  }));
}

export function readManifest(file) {
  const m = JSON.parse(fs.readFileSync(file, 'utf8'));
  if (!Array.isArray(m)) throw new Error(`${file}: manifest must be a JSON array`);
  return m;
}

/* `editUrl` points the "Edit page" link at the source file, not the generated copy;
   generated pages and stubs get `false`. */
function frontmatter({ title, description }, entry, repoUrl, editable = true) {
  const editUrl = editable ? JSON.stringify(`${repoUrl}/edit/${REPO_BRANCH}/${entry.src}`) : 'false';
  return `---\ntitle: ${JSON.stringify(title)}\ndescription: ${JSON.stringify(description)}\neditUrl: ${editUrl}\nsidebar:\n  label: ${JSON.stringify(entry.label)}\n  order: ${Number(entry.order ?? 0)}\n---\n`;
}

const VIEW_RANK = (k) => (k === 'SystemContext' ? 0 : k === 'Containers' ? 1 : k === 'HostComponents' ? 2 : k === 'BridgeComponents' || k === 'ClientCoreComponents' ? 4 : k === 'DockerDeployment' ? 5 : 3);

/** Context, containers, host overview, host groups, restact mcp then the client core it builds on, deployment. */
export function orderViews(keys) {
  return [...keys].sort((a, b) => VIEW_RANK(a) - VIEW_RANK(b) || a.localeCompare(b));
}

/** A heading for a view key; a numbered split reads "(1 of N)". */
export function viewLabel(key, all) {
  const fixed = { SystemContext: 'System context', Containers: 'Containers', HostComponents: 'Host components', BridgeComponents: 'restact mcp components', ClientCoreComponents: 'Client core components', DockerDeployment: 'Deployment' };
  if (fixed[key]) return fixed[key];
  const m = /^Host(.+?)(\d+)?$/.exec(key);
  if (!m) return key;
  const name = m[1].replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase();
  if (!m[2]) return `Host: ${name}`;
  const n = all.filter((k) => k.startsWith(`Host${m[1]}`) && /^\d+$/.test(k.slice(4 + m[1].length))).length;
  return `Host: ${name} (${m[2]} of ${n})`;
}

function allViewsBody(c4Dir, mode) {
  const keys = fs.existsSync(c4Dir)
    ? orderViews(fs.readdirSync(c4Dir).map((f) => /^structurizr-(.+)\.mmd$/.exec(f)?.[1]).filter(Boolean))
    : [];
  if (!keys.length) {
    if (mode === 'fail') throw new Error(`no C4 views in ${c4Dir} (run make c4-export)`);
    return '> C4 views unavailable: run `make c4-export` to generate them.\n';
  }
  const intro = 'Every C4 view of restactd on one page, from the system context down to the host modules and the deployment. [How the diagrams are made](/architecture/c4-model/) explains where each one comes from.\n\n';
  return intro + keys.map((k) => `## ${viewLabel(k, keys)}\n\n${embedC4(`<!-- c4:${k} -->`, c4Dir, mode)}\n`).join('\n');
}

export function sync({ root, manifest, out, publicDir = path.join(root, 'docs-site/public'), c4Dir, c4Missing = 'fail', allowMissing = false, repoUrl = REPO_URL, base = '', ref }) {
  repoUrl = repoUrl.replace(/\/+$/, '');
  checkRef(ref);
  const errors = [];
  const slugs = new Map();
  for (const p of manifest) {
    if (slugs.has(p.slug)) errors.push(`duplicate slug ${p.slug} (${slugs.get(p.slug)} and ${p.src})`);
    slugs.set(p.slug, p.src);
  }
  const outputs = [];
  const assets = new Set();
  for (const entry of manifest) {
    try {
      if (entry.src === GENERATED_C4) {
        const fm = frontmatter({ title: entry.label, description: 'Every generated C4 view of restactd.' }, entry, repoUrl, false);
        outputs.push([entry.slug, `${fm}${allViewsBody(c4Dir, c4Missing)}`]);
        continue;
      }
      const file = path.join(root, entry.src);
      if (!fs.existsSync(file)) {
        if (!allowMissing) throw new Error(`${entry.src}: source file not found`);
        outputs.push([entry.slug, `${frontmatter({ title: entry.label, description: '' }, entry, repoUrl, false)}This page is a stub: ${entry.src} has not been written yet.\n`]);
        continue;
      }
      let md = stripOmitted(fs.readFileSync(file, 'utf8'), entry.src);
      if (entry.stripRefs) md = stripRefs(md, entry.src);
      const { frontmatter: fmv, body } = toStarlight(md, entry.src);
      let b = convertAlerts(body);
      b = rewriteLinks(b, { srcPath: entry.src, pages: manifest, repoUrl, base, root, ref });
      const img = rewriteImages(b, { srcPath: entry.src, base, root });
      img.assets.forEach((a) => assets.add(a));
      b = embedC4(img.md, c4Dir, c4Missing);
      outputs.push([entry.slug, `${frontmatter(fmv, entry, repoUrl)}${b.replace(/^\n+/, '')}`]);
    } catch (e) {
      errors.push(e.message);
    }
  }
  if (errors.length) return { errors };
  fs.mkdirSync(out, { recursive: true });
  for (const name of fs.readdirSync(out)) {
    if (!KEEP.has(name)) fs.rmSync(path.join(out, name), { recursive: true, force: true });
  }
  fs.rmSync(path.join(publicDir, ASSET_DIR), { recursive: true, force: true });
  for (const a of assets) {
    const dest = path.join(publicDir, ASSET_DIR, a);
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.copyFileSync(path.join(root, a), dest);
  }
  for (const [slug, text] of outputs) {
    const dest = path.join(out, `${slug}.md`);
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.writeFileSync(dest, text);
  }
  return { errors: [], written: outputs.length };
}

function main(argv) {
  const opt = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--allow-missing') opt.allowMissing = true;
    else if (/^--(root|manifest|out|c4-dir|c4-missing|repo-url|base|public|ref)$/.test(a)) opt[a.slice(2)] = argv[++i];
    else { console.error(`sync-content: unknown argument ${a}`); return 1; }
  }
  const root = path.resolve(opt.root ?? REPO_ROOT);
  try {
    const manifest = readManifest(path.resolve(opt.manifest ?? path.join(root, 'docs-site/content.manifest.json')));
    const mode = opt['c4-missing'] ?? 'fail';
    if (!['fail', 'placeholder'].includes(mode)) throw new Error('--c4-missing must be fail or placeholder');
    const r = sync({
      root,
      manifest,
      out: path.resolve(opt.out ?? path.join(root, 'docs-site/src/content/docs')),
      publicDir: path.resolve(opt.public ?? path.join(root, 'docs-site/public')),
      c4Dir: path.resolve(opt['c4-dir'] ?? path.join(root, 'docs-site/build/c4')),
      c4Missing: mode,
      allowMissing: !!opt.allowMissing,
      repoUrl: opt['repo-url'],
      base: (opt.base ?? process.env.DOCS_BASE ?? '').replace(/\/+$/, ''),
      ref: opt.ref ?? process.env.DOCS_REF,
    });
    if (r.errors.length) {
      for (const e of r.errors) console.error(`sync-content: ${e}`);
      return 1;
    }
    console.log(`sync-content: wrote ${r.written} pages`);
    return 0;
  } catch (e) {
    console.error(`sync-content: ${e.message}`);
    return 1;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  process.exitCode = main(process.argv.slice(2));
}
