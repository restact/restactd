// Tests for rust-deps.mjs, the module-dependency scanner behind the C4 arrows (design D1).
// Run: node --test docs-site/scripts/rust-deps.test.mjs
//
// API contract pinned here:
//   scanCrate({ srcDir, libName, mapModule }) -> [{ from, to, weight, declared }]
//     Reads every .rs file under srcDir. A file's module path is its path below srcDir without
//     the extension, `mod.rs` collapsing into its directory: a.rs -> ['a'], mcp/tools.rs ->
//     ['mcp','tools'], lib.rs -> [] (the crate root), main.rs -> ['main']. Inline `mod x { }`
//     and `mod x;` declarations add modules below the declaring one. The children of a crate
//     root (lib.rs or main.rs) resolve from the crate root, so `mod x;` in main.rs makes
//     `x::f()` and `use x::T;` point at the module `x`.
//     Each reference is resolved to the longest known module path, and mapModule(segments)
//     turns that path (and the referencing file's own path) into a component name; a null
//     result drops the reference. Self-references (from === to) are dropped.
//     A `#[cfg(test)]` item is dropped up to its depth-0 `;` or `,`, the brace matching its first
//     `{`, or an unmatched closing `}`, `)` or `]`, whichever comes first (so a cfg(test) struct
//     field or struct-literal field ends at its own comma).
//     Known limitation: a file declared by a nested `#[cfg(test)] mod x;` (below the top level)
//     is scanned as live code, and the caller's mapModule can null it.
//     `<>` is not tracked, so a cfg(test) FIELD whose type has a comma inside generics
//     (`t: HashMap<u8, crate::b::T>,`) ends at that comma; keyword-led items are unaffected.
//     `weight` counts references, `declared` is true when a non-test `use` links the pair.
//     The result is sorted by from, then to (plain string order).
//   lex(source) -> string
//     Same length as source. Every character of a comment or a string/raw/byte/char literal,
//     delimiters and any r/b prefix included, becomes a space; newlines stay. Lifetimes stay.
//   expandUseTree(text) -> [{ path: string[], alias: string|null, glob: boolean }]
//     `text` is a use tree without the `use` keyword or the `;`. A `self` leaf yields its
//     parent's path; a glob leaf yields its parent's path with glob: true. Source order.
//   libNameFromCargoToml(text) -> string
//     `[lib] name` if present, else the `[package] name` with `-` turned into `_`.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { scanCrate, lex, expandUseTree, libNameFromCargoToml } from './rust-deps.mjs';

// Component = first path segment; the crate root is `lib`.
const firstSeg = (segs) => (segs.length ? segs[0] : 'lib');
// Component = the whole module path, to tell a child module from its parent.
const fullPath = (segs) => (segs.length ? segs.join('::') : 'lib');

// Write `files` ({ 'a.rs': source, 'mcp/tools.rs': source }) into a temp src dir and scan it.
function scan(files, { libName = 'restactd', mapModule = firstSeg } = {}) {
  const srcDir = fs.mkdtempSync(path.join(os.tmpdir(), 'rustdeps-'));
  try {
    for (const [rel, src] of Object.entries(files)) {
      const p = path.join(srcDir, rel);
      fs.mkdirSync(path.dirname(p), { recursive: true });
      fs.writeFileSync(p, src);
    }
    return scanCrate({ srcDir, libName, mapModule });
  } finally {
    fs.rmSync(srcDir, { recursive: true, force: true });
  }
}
const stub = 'pub fn x() {}\n';
const edge = (from, to, weight, declared) => ({ from, to, weight, declared });

// 1. Lexing

test('lex blanks comments and literals, keeps length, newlines and lifetimes', () => {
  const src = [
    'let a = 1; // crate::b::x',
    '/* /* nested */ crate::b::y */ let b = 2;',
    'let s = "crate::b::z"; let r = r#"a"b"#; let bs = b"x"; let rb = br"y";',
    "let c = '{'; fn f<'a>(x: &'a T) {}",
  ].join('\n');
  const out = lex(src);
  assert.equal(out.length, src.length);
  assert.deepEqual(
    out.split('\n').map((l) => l.length),
    src.split('\n').map((l) => l.length),
  );
  assert.ok(!out.includes('crate::b'), out);
  assert.ok(!out.includes('nested') && !out.includes('{\''), out);
  assert.equal(out.split('\n')[0], 'let a = 1;' + ' '.repeat(src.split('\n')[0].length - 10));
  assert.match(out, /let a = 1;/);
  assert.match(out, /let b = 2;/);
  assert.match(out, /fn f<'a>\(x: &'a T\) \{\}/);
  assert.equal(lex("let c = '{';"), 'let c = ' + '   ' + ';');
  assert.equal(lex('let s = "a\\"b";'), 'let s = ' + ' '.repeat(6) + ';');
});

test('references inside comments and literals are not counted', () => {
  const a = [
    '// crate::b::x();',
    '/* crate::b::x(); /* crate::b::x(); */ crate::b::x(); */',
    'fn f() {',
    '    let s = "crate::b::x";',
    '    let r = r#"crate::b::x"#;',
    '    let bs = b"crate::b::x";',
    '    let rb = br"crate::b::x";',
    '    crate::b::real();',
    '}',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, false)]);
});

test('char literals of a quote, an escaped quote and a brace do not derail the lexer', () => {
  const a = [
    'fn f() {',
    "    let q = '\"';",
    "    let e = '\\'';",
    "    let c = '{';",
    '    crate::b::real();',
    '}',
    '#[cfg(test)]',
    "fn h() { let c = '}'; crate::b::in_test(); }",
    'fn g() { crate::b::also_real(); }',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 2, false)]);
});

test("a lifetime is not a char literal: the path after 'a still counts", () => {
  const a = "fn f<'a>(x: &'a crate::b::T) {}\n";
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, false)]);
});

// 2. Use trees

test('expandUseTree returns the leaves with alias and glob flags', () => {
  assert.deepEqual(expandUseTree('crate::{a::{B, C as D}, b, c::*}'), [
    { path: ['crate', 'a', 'B'], alias: null, glob: false },
    { path: ['crate', 'a', 'C'], alias: 'D', glob: false },
    { path: ['crate', 'b'], alias: null, glob: false },
    { path: ['crate', 'c'], alias: null, glob: true },
  ]);
  assert.deepEqual(expandUseTree('crate::a::{self, E}'), [
    { path: ['crate', 'a'], alias: null, glob: false },
    { path: ['crate', 'a', 'E'], alias: null, glob: false },
  ]);
});

test('a nested use tree weighs one per leaf, a glob once', () => {
  const a = 'use crate::{a2::{B, C as D}, b, c::*};\n';
  assert.deepEqual(
    scan({ 'a.rs': a, 'a2.rs': stub, 'b.rs': stub, 'c.rs': stub }),
    [edge('a', 'a2', 2, true), edge('a', 'b', 1, true), edge('a', 'c', 1, true)],
  );
});

test('`use crate::a::{self, E}` counts both leaves', () => {
  const x = 'use crate::a::{self, E};\n';
  assert.deepEqual(scan({ 'x.rs': x, 'a.rs': stub }), [edge('x', 'a', 2, true)]);
});

test('a use inside a function body counts and is declared', () => {
  const a = 'fn f() {\n    use crate::b::X;\n}\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, true)]);
});

// 3. Bare names

test('a name imported from B counts at each later bare use', () => {
  const a = [
    'use crate::b::Foo;',
    'fn f() {',
    '    let v = Foo::new();',
    '    let x: Foo = v;',
    '}',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 3, true)]);
});

test('a bare name after `.` or `::` is not the imported one', () => {
  const a = [
    'use crate::b::Foo;',
    'fn f(y: S) {',
    '    let _ = y.Foo;',
    '    let _ = z::Foo;',
    '}',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, true)]);
});

test('an alias counts under the alias name', () => {
  const a = 'use crate::b::Foo as D;\nfn f() { D::new(); }\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 2, true)]);
});

// 4. Qualified paths

test('a qualified path counts toward its module and is not declared', () => {
  assert.deepEqual(
    scan({ 'a.rs': 'fn f() { crate::b::g(); }\n', 'b.rs': stub }),
    [edge('a', 'b', 1, false)],
  );
});

test('super:: resolves relative to the referencing module', () => {
  assert.deepEqual(
    scan({ 'a.rs': 'fn f() { super::b::g(); }\n', 'b.rs': stub }),
    [edge('a', 'b', 1, false)],
  );
});

test('super::super:: inside an inline mod counts the nesting', () => {
  const a = 'mod inner {\n    fn f() { super::super::b::g(); }\n}\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, false)]);
});

test('super:: from an inline mod resolves against the nested module, not the file', () => {
  const files = {
    'a.rs': 'mod b;\nmod inner {\n    fn h() { super::b::g(); }\n}\n',
    'a/b.rs': stub,
    'b.rs': stub,
  };
  // a::b is declared in a; the top-level b is a different module.
  assert.deepEqual(scan(files, { mapModule: fullPath }), [edge('a', 'a::b', 1, false)]);
});

test('self::child:: and bare child:: resolve to a module declared in the file', () => {
  const files = (call) => ({ 'a.rs': `mod child;\nfn f() { ${call}; }\n`, 'a/child.rs': stub });
  const opts = { mapModule: fullPath };
  assert.deepEqual(scan(files('self::child::x()'), opts), [edge('a', 'a::child', 1, false)]);
  assert.deepEqual(scan(files('child::x()'), opts), [edge('a', 'a::child', 1, false)]);
});

test('children of main.rs resolve from the crate root', () => {
  const main = 'mod client;\nuse client::C;\nfn main() { client::run(); }\n';
  assert.deepEqual(scan({ 'main.rs': main, 'client.rs': stub }), [edge('main', 'client', 2, true)]);
});

test('a bare qualified path from main.rs reaches a module it declares', () => {
  const main = 'mod commands;\nfn main() { commands::run(); }\n';
  assert.deepEqual(scan({ 'main.rs': main, 'commands.rs': stub }), [edge('main', 'commands', 1, false)]);
});

test('after `use ... as Bar` the alias counts and the original name does not', () => {
  const c = 'use crate::a::Foo as Bar;\nfn f() { Foo::new(); Bar::new(); }\n';
  assert.deepEqual(scan({ 'c.rs': c, 'a.rs': stub }), [edge('c', 'a', 2, true)]);
});

test('a bare external path inside an inline mod of the root makes no edge', () => {
  // `tokio::spawn()` inside `mod x` in lib.rs enters no module declared below x.
  const lib = 'mod x {\n    fn f() { tokio::spawn(); }\n}\n';
  assert.deepEqual(scan({ 'lib.rs': lib }, { mapModule: fullPath }), []);
});

test("main.rs's pub use does not feed the crate-root exports", () => {
  const main = 'mod x;\npub use x::Y;\nfn main() {}\n';
  const b = 'use crate::Y;\n';
  const edges = scan({ 'main.rs': main, 'x.rs': stub, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'lib', 1, true)]);
});

test('super:: in a use tree inside an inline mod resolves against the nested module', () => {
  const a = 'mod b;\nmod inner {\n    use super::b::G;\n    fn h() { G::new(); }\n}\n';
  const files = { 'a.rs': a, 'a/b.rs': stub, 'b.rs': stub };
  assert.deepEqual(scan(files, { mapModule: fullPath }), [edge('a', 'a::b', 2, true)]);
});

// 5. Test code

test('references in exact #[cfg(test)] items are dropped', () => {
  const a = [
    '#[cfg(test)]',
    'mod t { use crate::b::X; }',
    '#[cfg(test)]',
    'fn h() { crate::b::y(); }',
    '#[cfg(test)]',
    'use crate::b::Z;',
    'fn live() { crate::b::w(); }',
  ].join('\n');
  // Only `live` counts, which also shows the dropped `use` ended at its own `;`.
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, false)]);
});

test('only the exact cfg(test) attribute marks test code', () => {
  const a = [
    '#[cfg(not(test))]',
    'mod t { use crate::b::X; }',
    '#[cfg(all(test, x))]',
    'fn h() { crate::b::y(); }',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 2, true)]);
});

test('a #[cfg(test)] struct field ends at its comma and spares the next item', () => {
  const a = 'struct S { a: u8, #[cfg(test)] t: crate::b::T, c: u8 }\nimpl S { fn f() { crate::c::g(); } }\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub, 'c.rs': stub }), [edge('a', 'c', 1, false)]);
});

test('a #[cfg(test)] struct-literal field ends at its comma and spares later code', () => {
  const a = [
    'fn mk() -> S { S { a: 1, #[cfg(test)] t: crate::b::T, c: crate::c::mk() } }',
    'fn h() { crate::d::x(); }',
  ].join('\n');
  const files = { 'a.rs': a, 'b.rs': stub, 'c.rs': stub, 'd.rs': stub };
  assert.deepEqual(scan(files), [edge('a', 'c', 1, false), edge('a', 'd', 1, false)]);
});

test('a last #[cfg(test)] field stops before the closing brace', () => {
  const a = 'struct S { c: u8, #[cfg(test)] t: crate::b::T }\nfn f() { crate::c::g(); }\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub, 'c.rs': stub }), [edge('a', 'c', 1, false)]);
});

const keywordItems = {
  'fn with a generic return type': '#[cfg(test)] fn h() -> Result<(), E> { crate::b::x(); }',
  'fn with two type parameters': '#[cfg(test)] fn h<T, U>() { crate::b::x(); }',
  'impl with two type parameters': '#[cfg(test)] impl<K, V> S<K, V> { fn f() { crate::b::x(); } }',
  'fn with a where clause': '#[cfg(test)] fn h<A, B>() where A: X, B: Y { crate::b::x(); }',
  'type alias with two-parameter generics': '#[cfg(test)] type M = HashMap<K, crate::b::T>;',
  'static with two-parameter generics': '#[cfg(test)] static S: Foo<K, crate::b::T> = x;',
  'attributed pub(crate) async fn with two type parameters':
    '#[cfg(test)] #[allow(x)] pub(crate) async fn h<T, U>() { crate::b::x(); }',
};
for (const [name, item] of Object.entries(keywordItems)) {
  test(`a #[cfg(test)] ${name} is dropped whole, commas included`, () => {
    const a = `${item}\nfn live() { crate::c::g(); }\n`;
    assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub, 'c.rs': stub }), [edge('a', 'c', 1, false)]);
  });
}

test('a #[cfg(test)] fn parameter stops at the unmatched closing paren', () => {
  const a = 'fn g(a: u8, #[cfg(test)] t: crate::b::T) { crate::c::g(); }\n';
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub, 'c.rs': stub }), [edge('a', 'c', 1, false)]);
});

// 6. Library name

test('libNameFromCargoToml: [lib] name wins, else the package name with underscores', () => {
  assert.equal(libNameFromCargoToml('[package]\nname = "foo-bar"\nversion = "0.1.0"\n'), 'foo_bar');
  const withBin = '[package]\nname = "foo-bar"\n\n[[bin]]\nname = "tool"\npath = "src/main.rs"\n';
  assert.equal(libNameFromCargoToml(withBin), 'foo_bar');
  assert.equal(libNameFromCargoToml('[package]\nname = "foo-bar"\n\n[lib]\nname = "mylib"\n'), 'mylib');
});

test("the library's own name used from a binary resolves like crate::", () => {
  const main = 'use restactd::store::S;\nfn main() {}\n';
  assert.deepEqual(scan({ 'main.rs': main, 'store.rs': stub }, { libName: 'restactd' }), [
    edge('main', 'store', 1, true),
  ]);
  // A different library name is just an external crate.
  assert.deepEqual(scan({ 'main.rs': main, 'store.rs': stub }, { libName: 'other' }), []);
});

// 7. Crate root

test('a crate-root item resolves through one hop of the root pub use', () => {
  const lib = 'pub mod auth;\npub use auth::Principal;\n';
  const b = 'use crate::Principal;\n';
  const edges = scan({ 'lib.rs': lib, 'auth.rs': stub, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'auth', 1, true)]);
});

test('a name the crate root imports without pub resolves to its module', () => {
  const lib = 'mod app_state;\nmod auth;\nuse app_state::AppState;\nuse auth::AuthError as Denied;\npub(crate) use auth::Principal as Who;\n';
  const b = 'use crate::AppState;\nuse super::Denied;\nfn f() { crate::Who::new(); }\n';
  const edges = scan({ 'lib.rs': lib, 'app_state.rs': stub, 'auth.rs': stub, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'app_state', 1, true), edge('b', 'auth', 2, true)]);
});

test('a crate-root glob brings in the visible items of its module', () => {
  const lib = 'mod boot;\nmod sse;\nmod store;\npub(crate) use boot::*;\nuse sse::*;\n';
  const boot = [
    'pub(crate) use crate::store::Open;', // re-exported by the globbed module
    'pub struct Plan;',
    'pub(crate) async unsafe fn run() { pub fn local() {} }',
    'pub const fn limit() {}',
    'fn hidden() {}',
    'impl Plan { pub fn method() {} }',
  ].join('\n');
  const sse = 'pub static mut TOPIC: u8 = 0;\npub trait Tap {}\n';
  const b = 'fn f() { crate::Plan; crate::run(); crate::limit(); crate::Open; crate::TOPIC; }\nuse crate::Tap;\n';
  const files = { 'lib.rs': lib, 'boot.rs': boot, 'sse.rs': sse, 'store.rs': stub, 'b.rs': b };
  assert.deepEqual(scan(files).filter((e) => e.from === 'b'), [edge('b', 'boot', 3, false), edge('b', 'sse', 2, true), edge('b', 'store', 1, false)]);
  const no = 'fn f() { crate::hidden(); crate::local(); crate::method(); }\n';
  assert.deepEqual(scan({ ...files, 'b.rs': no }).filter((e) => e.from === 'b'), [edge('b', 'lib', 3, false)]);
});

test('an item or named import of the crate root wins over a glob', () => {
  const lib = 'mod boot;\nmod store;\nuse boot::*;\nuse store::Open;\nuse ext::Outside;\nstruct Own;\n';
  const boot = 'pub struct Open;\npub struct Own;\npub struct Outside;\n';
  const b = 'use crate::{Open, Outside, Own};\n';
  const edges = scan({ 'lib.rs': lib, 'boot.rs': boot, 'store.rs': stub, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'lib', 2, true), edge('b', 'store', 1, true)]);
});

test('an import inside an inline mod or a function of lib.rs is not a crate-root name', () => {
  const lib = 'mod auth;\nmod store;\nmod prelude { pub use crate::auth::Principal; }\nfn f() { use store::Open; }\n';
  const b = 'use crate::{Open, Principal};\n';
  const edges = scan({ 'lib.rs': lib, 'auth.rs': stub, 'store.rs': stub, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'lib', 2, true)]);
});

test('a crate-root glob of an enum brings in none of its module', () => {
  const lib = 'mod boot;\nmod other;\nuse boot::Status::*;\nuse other::*;\n';
  const files = { 'lib.rs': lib, 'boot.rs': 'pub enum Status { On }\npub struct Plan;\n', 'other.rs': 'pub struct Plan;\n', 'b.rs': 'use crate::Plan;\n' };
  assert.deepEqual(scan(files).filter((e) => e.from === 'b'), [edge('b', 'other', 1, true)]);
});

test('a raw pointer type in lib.rs is not a const item', () => {
  const lib = 'mod store;\nfn f(p: *const Thing) {}\nuse store::Thing;\n';
  const files = { 'lib.rs': lib, 'store.rs': 'pub struct Thing;\n', 'b.rs': 'use crate::Thing;\n' };
  assert.deepEqual(scan(files).filter((e) => e.from === 'b'), [edge('b', 'store', 1, true)]);
});

test('a crate-root item defined in lib.rs resolves to the root', () => {
  const lib = 'pub struct Cfg;\n';
  const b = 'use crate::Cfg;\n';
  const edges = scan({ 'lib.rs': lib, 'b.rs': b });
  assert.deepEqual(edges.filter((e) => e.from === 'b'), [edge('b', 'lib', 1, true)]);
});

// 8a. Root glob scope

// A module under the crate root that does `use crate::*;` sees the root's modules by bare name
// (`auth::f()`), as the crate root's own children do. The scanner must resolve those from the root.
test('a bare module path after `use crate::*;` resolves from the crate root', () => {
  const lib = 'mod auth;\nmod server;\n';
  const dispatch = 'use crate::*;\nfn f() { auth::check(); }\n';
  const edges = scan({ 'lib.rs': lib, 'auth.rs': stub, 'server/mod.rs': 'mod dispatch;\n', 'server/dispatch.rs': dispatch });
  assert.deepEqual(edges.filter((e) => e.from === 'server'), [edge('server', 'auth', 1, false), edge('server', 'lib', 1, true)]);
});

test('the same bare path without `use crate::*;` still makes no edge', () => {
  const lib = 'mod auth;\nmod server;\n';
  const dispatch = 'fn f() { auth::check(); }\n';
  const edges = scan({ 'lib.rs': lib, 'auth.rs': stub, 'server/mod.rs': 'mod dispatch;\n', 'server/dispatch.rs': dispatch });
  assert.deepEqual(edges.filter((e) => e.from === 'server'), []);
});

test('a `use crate::*;` inside an inline mod gives that mod the root scope', () => {
  const lib = 'mod auth;\nmod server;\n';
  const dispatch = 'mod inner {\n    use crate::*;\n    fn f() { auth::check(); }\n}\n';
  const edges = scan({ 'lib.rs': lib, 'auth.rs': stub, 'server/mod.rs': 'mod dispatch;\n', 'server/dispatch.rs': dispatch });
  assert.deepEqual(edges.filter((e) => e.from === 'server'), [edge('server', 'auth', 1, false), edge('server', 'lib', 1, true)]);
});

// 8. Ignored paths

test('std, core, ::crate and external crates make no edge; self-references are dropped', () => {
  const a = [
    'use std::collections::HashMap;',
    'use serde::Serialize;',
    'fn f() {',
    '    core::mem::drop(1);',
    '    std::fs::read("x");',
    '    ::serde::de::value();',
    '    tokio::spawn(g());',
    '    crate::a::g();',
    '    self::g();',
    '    crate::b::real();', // positive control: the lexer is still in sync after the ignored lines
    '}',
    'fn g() {}',
  ].join('\n');
  assert.deepEqual(scan({ 'a.rs': a, 'b.rs': stub }), [edge('a', 'b', 1, false)]);
});

// 9. Mapping

test('mapModule turns module paths into components, and null drops the reference', () => {
  const bridge = (segs) => (segs[0] === 'mcp' ? (segs[1] ?? null) : segs.length ? segs[0] : 'lib');
  const files = {
    'client.rs': 'use crate::mcp::tools::T;\nuse crate::skip::S;\n',
    'mcp/mod.rs': 'pub mod tools;\n',
    'mcp/tools.rs': 'fn f() { crate::client::run(); }\n',
    'skip.rs': stub,
  };
  const dropSkip = (segs) => (segs[0] === 'skip' ? null : bridge(segs));
  assert.deepEqual(scan(files, { mapModule: dropSkip }), [
    edge('client', 'tools', 1, true),
    edge('tools', 'client', 1, false),
  ]);
});

// 10. Output

test('the result is sorted and exact for a mixed snippet', () => {
  const a = [
    'fn pre() { crate::d::go(); }', // d is seen first, so the final sort is what orders the result
    'use crate::b::{X, Y};',
    'use crate::c::*;',
    '// crate::d::nope();',
    'fn run() {',
    '    let s = "crate::d::nope";',
    '    let v: X = X::new();',
    '    crate::b::helper();',
    '    Y::make();',
    '}',
    '#[cfg(test)]',
    'mod tests { use crate::d::T; fn t() { crate::c::z(); } }',
  ].join('\n');
  const files = { 'd.rs': stub, 'c.rs': stub, 'b.rs': 'fn q() { crate::a::q(); }\n', 'a.rs': a };
  const want = [
    edge('a', 'b', 6, true), // 2 leaves + X twice + helper + Y::make
    edge('a', 'c', 1, true),
    edge('a', 'd', 1, false),
    edge('b', 'a', 1, false),
  ];
  assert.deepEqual(scan(files), want);
  assert.deepEqual(scan(files), want);
});
