#!/usr/bin/env node
// check-public-leaks.mjs: fail when built site output contains an embargoed string (see embargo.json).
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const EXT = new Set(['.html', '.txt', '.xml', '.json', '.svg', '.md', '.mmd']);

/**
 * denylist: array of regex sources, compiled with flags gi. Returns hits ordered by index.
 * allow: [{ file: regex on the dist-relative path, text: exact context }]; with `rel`, a hit is skipped
 * only when it lies inside an occurrence of an entry's text and rel matches that entry's file.
 */
export function scan(text, denylist, allow = [], rel = '') {
  const spans = [];
  for (const a of allow) {
    if (!new RegExp(a.file).test(rel)) continue;
    for (let i = text.indexOf(a.text); i >= 0; i = text.indexOf(a.text, i + 1)) spans.push([i, i + a.text.length]);
  }
  const hits = [];
  for (const src of denylist) {
    for (const m of text.matchAll(new RegExp(src, 'gi'))) {
      if (m[0] === '') continue;
      if (spans.some(([a, b]) => m.index >= a && m.index + m[0].length <= b)) continue;
      hits.push({ match: m[0], index: m.index });
    }
  }
  return hits.sort((a, b) => a.index - b.index);
}

function* walk(dir) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1))) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) yield* walk(p);
    else if (EXT.has(path.extname(e.name).toLowerCase())) yield p;
  }
}

function main(argv) {
  const opt = {};
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === '--dir' || argv[i] === '--denylist') opt[argv[i].slice(2)] = argv[++i];
    else { console.error(`check-public-leaks: unknown argument ${argv[i]}`); return 2; }
  }
  if (!opt.dir || !fs.existsSync(opt.dir) || !fs.statSync(opt.dir).isDirectory()) {
    console.error(`check-public-leaks: directory not found: ${opt.dir}`);
    return 2;
  }
  const list = JSON.parse(fs.readFileSync(opt.denylist ?? path.join(HERE, 'embargo.json'), 'utf8'));
  const patterns = list.patterns, allow = list.allow ?? [];
  let bad = 0;
  for (const f of walk(opt.dir)) {
    const rel = path.relative(opt.dir, f).split(path.sep).join('/');
    for (const h of scan(fs.readFileSync(f, 'utf8'), patterns, allow, rel)) {
      console.log(`${rel}: ${h.match}`);
      bad++;
    }
  }
  if (bad) console.error(`check-public-leaks: ${bad} embargoed string(s) found`);
  return bad ? 1 : 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  process.exitCode = main(process.argv.slice(2));
}
