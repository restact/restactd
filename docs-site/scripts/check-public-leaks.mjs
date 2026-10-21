#!/usr/bin/env node
// check-public-leaks.mjs: fail when built site output contains an embargoed string (see embargo.json).
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const EXT = new Set(['.html', '.txt', '.xml', '.json', '.svg', '.md', '.mmd']);

/**
 * denylist: array of regex sources, compiled with flags gi. Returns hits ordered by index.
 * allow: [{ file, text, max?, why }]; with `rel`, a hit is skipped only when it lies inside one of the first
 * `max` (default all) occurrences of an entry's exact, case-sensitive text and rel matches ^(?:file)$.
 */
export function scan(text, denylist, allow = [], rel = '') {
  const spans = [];
  for (const a of allow) {
    if (!a.text || !new RegExp('^(?:' + a.file + ')$').test(rel)) continue;
    let n = 0;
    for (let i = text.indexOf(a.text); i >= 0 && n < (a.max ?? Infinity); i = text.indexOf(a.text, i + 1), n++) spans.push([i, i + a.text.length]);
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

/** Returns an error message for a malformed allow list, else null. */
export function checkAllow(allow) {
  if (!Array.isArray(allow)) return 'allow must be an array';
  for (const [i, a] of allow.entries()) {
    if (!a || typeof a.file !== 'string' || a.file === '') return `allow[${i}].file must be a non-empty string`;
    if (typeof a.text !== 'string' || a.text === '') return `allow[${i}].text must be a non-empty string`;
    if (a.max !== undefined && !(Number.isInteger(a.max) && a.max > 0)) return `allow[${i}].max must be a positive integer`;
    if (typeof a.why !== 'string' || a.why === '') return `allow[${i}].why must be a non-empty string`;
    try { new RegExp(a.file); } catch { return `allow[${i}].file is not a valid regex`; }
  }
  return null;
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
  const bad0 = checkAllow(allow);
  if (bad0) { console.error(`check-public-leaks: ${bad0}`); return 2; }
  let bad = 0;
  const used = new Set();
  for (const f of walk(opt.dir)) {
    const rel = path.relative(opt.dir, f).split(path.sep).join('/');
    const text = fs.readFileSync(f, 'utf8');
    allow.forEach((a, i) => { if (text.includes(a.text) && new RegExp('^(?:' + a.file + ')$').test(rel)) used.add(i); });
    for (const h of scan(text, patterns, allow, rel)) {
      console.log(`${rel}: ${h.match}`);
      bad++;
    }
  }
  allow.forEach((a, i) => {
    if (used.has(i)) return;
    console.error(`check-public-leaks: allow entry ${JSON.stringify(a.text)} matched nothing in ${a.file}; remove it`);
    bad++;
  });
  if (bad) console.error(`check-public-leaks: ${bad} embargoed string(s) found`);
  return bad ? 1 : 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  process.exitCode = main(process.argv.slice(2));
}
