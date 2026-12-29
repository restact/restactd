// rust-deps.mjs: module-to-module reference counts for one Rust crate, by lexical scan (design D1).
// Node built-ins only, deterministic. A reference is a `use` leaf, a qualified path, or a later bare
// use of an imported name; method calls are invisible by design, so weights count references, not calls.
import fs from 'node:fs';
import path from 'node:path';

const IDENT_START = /[\p{L}_]/u;
const IDENT_CHAR = /[\p{L}\p{N}_]/u;
const blank = (s) => s.replace(/[^\r\n]/g, ' ');

/** Same-length copy of `s` with comments and string/raw/byte/char literals (delimiters and r/b/c
 *  prefixes included) turned into spaces; newlines and lifetimes stay. */
export function lex(s) {
  let out = '';
  let i = 0;
  const n = s.length;
  const take = (j) => { out += blank(s.slice(i, j)); i = j; };
  // End index of a "..." body starting at the opening quote, honouring backslash escapes.
  const strEnd = (q) => { let j = q + 1; while (j < n && s[j] !== '"') j += s[j] === '\\' ? 2 : 1; return Math.min(j + 1, n); };
  while (i < n) {
    const c = s[i];
    if (c === '/' && s[i + 1] === '/') {
      let j = i; while (j < n && s[j] !== '\n') j++;
      take(j);
    } else if (c === '/' && s[i + 1] === '*') {
      let j = i + 2, depth = 1; // block comments nest
      while (j < n && depth) {
        if (s[j] === '/' && s[j + 1] === '*') { depth++; j += 2; }
        else if (s[j] === '*' && s[j + 1] === '/') { depth--; j += 2; }
        else j++;
      }
      take(j);
    } else if (IDENT_START.test(c) && !(i > 0 && IDENT_CHAR.test(s[i - 1]))) {
      let j = i; while (j < n && IDENT_CHAR.test(s[j])) j++;
      const word = s.slice(i, j);
      if (/^(b|c)$/.test(word) && s[j] === '"') take(strEnd(j));
      else if (word === 'b' && s[j] === "'") take(charEnd(s, j));
      else if (/^(r|br|cr)$/.test(word) && (s[j] === '"' || s[j] === '#')) {
        let k = j, hashes = 0; while (s[k] === '#') { hashes++; k++; }
        if (s[k] === '"') { // r#"..."#: closes at a quote followed by the same number of hashes
          const close = '"' + '#'.repeat(hashes);
          const e = s.indexOf(close, k + 1);
          take(e < 0 ? n : e + close.length);
        } else { out += word; i = j; } // r#ident, a raw identifier
      } else { out += word; i = j; }
    } else if (c === '"') take(strEnd(i));
    else if (c === "'") {
      // A char literal is `'\...'` or one code point then `'`; anything else is a lifetime or label.
      const cp = s.codePointAt(i + 1);
      const w = cp > 0xffff ? 2 : 1;
      if (s[i + 1] === '\\' || (cp !== undefined && s[i + 1] !== "'" && s[i + 1 + w] === "'")) take(charEnd(s, i));
      else { out += c; i++; }
    } else { out += c; i++; }
  }
  return out;
}

// End index (exclusive) of the char literal whose opening quote is at q.
function charEnd(s, q) {
  let j = q + 1;
  if (s[j] === '\\') j += 2; else j += s.codePointAt(j) > 0xffff ? 2 : 1;
  while (j < s.length && s[j] !== "'") j++; // \u{...} and \x.. escapes run to the closing quote
  return Math.min(j + 1, s.length);
}

/** Leaves of a use tree (text without `use` and `;`): `{self}` yields the parent path, a glob the
 *  parent path with glob: true. Source order. */
export function expandUseTree(text) {
  const toks = text.match(/::|[{},*]|[\p{L}_][\p{L}\p{N}_]*/gu) ?? [];
  let p = 0;
  const leaves = [];
  const tree = (prefix) => {
    const segs = [...prefix];
    if (toks[p] === '::') p++;
    for (;;) {
      const t = toks[p];
      if (t === '{') {
        p++;
        while (p < toks.length && toks[p] !== '}') {
          tree(segs);
          if (toks[p] === ',') p++;
        }
        p++;
        return;
      }
      if (t === '*') { p++; leaves.push({ path: segs, alias: null, glob: true }); return; }
      if (t === undefined || !/^[\p{L}_]/u.test(t)) return;
      segs.push(t); p++;
      if (toks[p] === '::') { p++; continue; }
      let alias = null;
      if (toks[p] === 'as') { alias = toks[p + 1] ?? null; p += 2; }
      if (segs.length > 1 && segs[segs.length - 1] === 'self') segs.pop();
      leaves.push({ path: segs, alias, glob: false });
      return;
    }
  };
  tree([]);
  return leaves;
}

/** `[lib] name` if present, else the `[package] name` with `-` turned into `_`. */
export function libNameFromCargoToml(text) {
  let section = '', lib = null, pkg = null;
  for (const line of text.split('\n')) {
    const h = /^\s*\[([^\]]*)\]/.exec(line);
    if (h) { section = h[1].trim(); continue; }
    const m = /^\s*name\s*=\s*"([^"]+)"/.exec(line);
    if (!m) continue;
    if (section === 'lib') lib = m[1];
    else if (section === 'package') pkg = m[1];
  }
  return lib ?? (pkg ?? '').replace(/-/g, '_');
}

// Drop each exact `#[cfg(test)]` item: through its first depth-0 `;` or `,`, the brace matching its
// first `{`, or up to an unmatched closing `}`, `)` or `]`. A target that is not keyword-led (a field or
// literal field) also ends at its own depth-0 comma; a keyword-led item's commas sit in generics or bounds.
const ITEM_HEAD = /^(?:\s*#\s*\[[^\]]*\])*(?:\s*pub(?:\s*\([^)]*\))?)?(?:\s*(?:async|const(?=\s+(?:unsafe|extern|fn))|unsafe|extern|default))*\s*(?:fn|impl|struct|enum|union|trait|mod|type|static|const|use|let|macro_rules)\b/;
function stripTest(s) {
  const re = /#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]/g;
  let out = '', last = 0, m;
  while ((m = re.exec(s))) {
    let i = m.index + m[0].length, depth = 0, end = s.length;
    const comma = !ITEM_HEAD.test(s.slice(i, i + 400));
    for (; i < s.length; i++) {
      const c = s[i];
      if (c === '(' || c === '[') depth++;
      else if (c === ')' || c === ']') {
        if (depth <= 0) { end = i; break; }
        depth--;
      }
      else if (depth <= 0 && c === '}') { end = i; break; }
      else if (depth <= 0 && (c === ';' || (comma && c === ','))) { end = i + 1; break; }
      else if (depth <= 0 && c === '{') {
        let b = 0;
        for (; i < s.length; i++) {
          if (s[i] === '{') b++;
          else if (s[i] === '}' && --b === 0) break;
        }
        end = Math.min(i + 1, s.length);
        break;
      }
    }
    out += s.slice(last, m.index) + blank(s.slice(m.index, end));
    last = re.lastIndex = end;
  }
  return out + s.slice(last);
}

// Identifiers, `::` and single punctuation characters, with their offsets. A lifetime or label
// (`'a`) is skipped whole so its name never reads as a path.
function tokenize(s) {
  const toks = [];
  const re = /::|'[\p{L}_][\p{L}\p{N}_]*|[\p{L}_][\p{L}\p{N}_]*|[0-9][\p{L}\p{N}_]*|[^\s]/gu;
  let m;
  while ((m = re.exec(s))) {
    if (m[0][0] === "'" && m[0].length > 1) continue;
    toks.push({ v: m[0], at: m.index, end: m.index + m[0].length, id: IDENT_START.test(m[0][0]) });
  }
  return toks;
}

// Walks a file's tokens, tracking inline `mod x { }` nesting, and returns events in source order:
//   { k: 'mod', path, pub }            a declared module (`mod x;` or inline)
//   { k: 'item', inline, name, pub }   a named item outside any function or impl body
//   { k: 'use', inline, leaves, pub, top }  one use declaration; `top` is false inside a body
//   { k: 'path', inline, segs }        a maximal `a::b::c` identifier path in code
// `inline` is the inline-module stack below the file's own module.
const ITEM = new Set(['fn', 'struct', 'enum', 'union', 'trait', 'type', 'const', 'static']);
const ITEM_MODIFIER = new Set(['async', 'const', 'unsafe', 'extern', 'default']);
function events(src, fileMod) {
  const toks = tokenize(src);
  const ev = [];
  const stack = []; // per open brace: the inline module name it opened, or null
  const inline = [];
  const isPub = (i) => { // `pub` or `pub(...)` before the item whose keyword is at i
    let b = i - 1;
    while (ITEM_MODIFIER.has(toks[b]?.v)) b--;
    if (toks[b]?.v === ')') { while (b >= 0 && toks[b].v !== '(') b--; b--; }
    return toks[b]?.v === 'pub';
  };
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.v === '{') {
      const mod = toks[i - 2]?.v === 'mod' && toks[i - 1].id ? toks[i - 1].v : null;
      stack.push(mod);
      if (mod) { inline.push(mod); ev.push({ k: 'mod', path: [...fileMod, ...inline], pub: isPub(i - 2) }); }
    } else if (t.v === '}') {
      if (stack.pop()) inline.pop();
    } else if (t.id && t.v === 'mod' && toks[i + 1]?.id) {
      if (toks[i + 2]?.v === ';') ev.push({ k: 'mod', path: [...fileMod, ...inline, toks[i + 1].v], pub: isPub(i) });
      i++; // the module name is not a path
    } else if (t.id && t.v === 'use') {
      let j = i + 1, depth = 0;
      while (j < toks.length && !(depth === 0 && toks[j].v === ';')) {
        if (toks[j].v === '{') depth++; else if (toks[j].v === '}') depth--;
        j++;
      }
      const text = j > i + 1 ? src.slice(toks[i + 1].at, toks[j - 1].end) : '';
      ev.push({ k: 'use', inline: [...inline], leaves: expandUseTree(text), pub: isPub(i), top: !stack.includes(null) });
      i = j;
    } else if (t.id && !['.', '::'].includes(toks[i - 1]?.v)) {
      const name = toks[toks[i + 1]?.v === 'mut' ? i + 2 : i + 1];
      if (ITEM.has(t.v) && toks[i - 1]?.v !== '*' && name?.id && !ITEM.has(name.v) && !ITEM_MODIFIER.has(name.v) && !stack.includes(null)) {
        ev.push({ k: 'item', inline: [...inline], name: name.v, pub: isPub(i) });
      }
      const segs = [t.v];
      while (toks[i + 1]?.v === '::' && toks[i + 2]?.id) { segs.push(toks[i + 2].v); i += 2; }
      ev.push({ k: 'path', inline: [...inline], segs });
    }
  }
  return ev;
}

function listRs(dir, rel = '') {
  const out = [];
  for (const e of fs.readdirSync(path.join(dir, rel), { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1))) {
    const r = rel ? `${rel}/${e.name}` : e.name;
    if (e.isDirectory()) out.push(...listRs(dir, r));
    else if (e.name.endsWith('.rs')) out.push(r);
  }
  return out;
}

// a.rs -> [a], a/mod.rs -> [a], lib.rs -> [] (the crate root), main.rs -> [main]. A crate root's
// children resolve from [] (see `base` in scanCrate), whichever file declares them.
function fileModule(rel) {
  if (rel === 'lib.rs') return [];
  const segs = rel.replace(/\.rs$/, '').split('/');
  if (segs[segs.length - 1] === 'mod') segs.pop();
  return segs;
}

/** Reference counts between the modules of one crate, as sorted `[{ from, to, weight, declared }]`.
 *  `mapModule(segments)` names the component of a module path (null drops it); `declared` is true when
 *  a non-test `use` links the pair. */
export function scanCrate({ srcDir, libName, mapModule }) {
  const files = listRs(srcDir).map((rel) => {
    const mod = fileModule(rel);
    const base = rel === 'main.rs' ? [] : mod; // where the file's own `mod` items and paths resolve from
    return { rel, mod, base, ev: events(stripTest(lex(fs.readFileSync(path.join(srcDir, rel), 'utf8'))), base) };
  });
  const known = new Set();
  for (const f of files) {
    known.add(f.mod.join('::'));
    for (const e of f.ev) if (e.k === 'mod') known.add(e.path.join('::'));
  }
  const exports = new Map(); // crate-root name -> the module it came from, [] for the root itself or another crate

  // The module a path points into, or null for an external or unresolvable one. `cur` is the
  // referencing module (file module plus inline nesting).
  const resolve = (segs, cur) => {
    const f = segs[0];
    let abs, rel = false;
    if (f === 'crate' || f === libName) abs = segs.slice(1);
    else if (f === 'self' || f === 'super') {
      abs = [...cur];
      let i = f === 'self' ? 1 : 0;
      while (segs[i] === 'super') { abs.pop(); i++; }
      abs.push(...segs.slice(i));
    } else { abs = [...cur, ...segs]; rel = true; }
    let k = abs.length;
    while (k > 0 && !known.has(abs.slice(0, k).join('::'))) k--;
    let m = abs.slice(0, k);
    if (rel && m.length <= cur.length) return null; // did not enter a module declared below `cur`
    if (m.length === 0 && abs.length > 0) m = exports.get(abs[0]) ?? m; // one hop through the root's imports
    return m;
  };

  // Adds the names of module `mod` to `names`. Every module sees the root's private names; a glob brings in
  // only the visible ones of the module it names. A named import or an item wins over a glob.
  const collect = (mod, names, all, seen) => {
    const id = mod.join('::');
    if (seen.has(id)) return;
    seen.add(id);
    const put = (name, m) => { if (!names.has(name)) names.set(name, m); };
    const globs = [];
    for (const f of files) {
      if (f.rel === 'main.rs') continue; // the binary's own crate root
      for (const e of f.ev) {
        if (!(all || e.pub)) continue;
        if (e.k === 'mod') {
          if (e.path.length === mod.length + 1 && e.path.slice(0, -1).join('::') === id) put(e.path[mod.length], e.path);
          continue;
        }
        if (e.k === 'path' || [...f.base, ...e.inline].join('::') !== id) continue;
        if (e.k === 'item') put(e.name, mod);
        else if (e.top) {
          for (const l of e.leaves) {
            const m = resolve(l.path, mod);
            if (!l.glob) put(l.alias ?? l.path[l.path.length - 1], m ?? []);
            else if (m && (m.at(-1) === l.path.at(-1) || ['crate', 'self', 'super'].includes(l.path.at(-1)))) globs.push(m); // not an enum's glob
          }
        }
      }
    }
    for (const g of globs) collect(g, names, false, seen);
  };
  collect([], exports, true, new Set());

  const acc = new Map();
  for (const f of files) {
    const from = mapModule(f.mod);
    if (from == null) continue;
    const imports = new Map(); // local name -> module, for later bare occurrences
    // Inline nestings that glob-import the crate root: a bare `auth::f()` there names a root module.
    const rootGlobs = f.ev.filter((e) => e.k === 'use' && e.leaves.some((l) => l.glob && l.path.length === 1 && l.path[0] === 'crate')).map((e) => e.inline);
    const underRootGlob = (inline) => rootGlobs.some((g) => g.every((s, i) => inline[i] === s));
    const add = (m, declared) => {
      const to = mapModule(m);
      if (to == null || to === from) return;
      const key = `${from}\0${to}`;
      const r = acc.get(key) ?? { from, to, weight: 0, declared: false };
      r.weight++;
      r.declared ||= declared;
      acc.set(key, r);
    };
    for (const e of f.ev) {
      if (e.k === 'use') {
        for (const l of e.leaves) {
          const m = resolve(l.path, [...f.base, ...e.inline]);
          if (!m) continue;
          add(m, true);
          const name = l.glob ? null : l.alias ?? l.path[l.path.length - 1];
          if (name && name !== '_') imports.set(name, m);
        }
      } else if (e.k === 'path') {
        const imp = imports.get(e.segs[0]);
        let m = imp ?? (e.segs.length > 1 ? resolve(e.segs, [...f.base, ...e.inline]) : null);
        if (!m && e.segs.length > 1 && underRootGlob(e.inline)) {
          const r = resolve(['crate', ...e.segs], []);
          if (r && r.length) m = r;
        }
        if (m) add(m, false);
      }
    }
  }
  return [...acc.values()].sort((a, b) => (a.from < b.from ? -1 : a.from > b.from ? 1 : a.to < b.to ? -1 : a.to > b.to ? 1 : 0));
}
