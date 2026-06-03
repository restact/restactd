// Regression tests for the playground's output encoding (review T-F5 / SEC-F1).
//
// The playground reflects server-controlled object paths and verb routes into the
// DOM. The defenses are (1) `esc()` escapes all five HTML break-out chars, and
// (2) clickable rows carry the value in a `data-*` attribute read by a delegated
// listener — never an inline `onclick="…${value}…"` (where an HTML-decoded quote
// would still break out into executable JS). These tests pin both so a careless
// edit can't silently reopen the stored-XSS sink.
//
// Run: node --test site/play.test.mjs   (or `make js-test`).

import { test } from "node:test";
import assert from "node:assert";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import vm from "node:vm";

const dir = dirname(fileURLToPath(import.meta.url));
const src = readFileSync(join(dir, "play.js"), "utf8");

// Load play.js in a bare context. It only touches the DOM inside a
// DOMContentLoaded callback (not at load), so stubbed globals suffice; top-level
// `function` declarations (like `esc`) become properties of the context.
const sandbox = {
  document: { getElementById: () => null, addEventListener: () => {}, querySelectorAll: () => [] },
  window: { addEventListener: () => {} },
  location: { hash: "" },
};
vm.createContext(sandbox);
vm.runInContext(src, sandbox);
const { esc } = sandbox;

test("esc encodes all five HTML break-out characters", () => {
  assert.strictEqual(typeof esc, "function", "esc must load from play.js");
  assert.strictEqual(esc(`a&b<c>d"e'f`), "a&amp;b&lt;c&gt;d&quot;e&#39;f");
});

test("esc neutralizes attribute-breakout payloads (quotes)", () => {
  assert.ok(!esc(`x" onerror="alert(1)`).includes('"'), "double-quote must be escaped");
  assert.ok(!esc(`x' );alert(1);('`).includes("'"), "single-quote must be escaped");
});

test("clickable rows use data-* attributes + delegated listeners, not inline onclick", () => {
  // The row renderers must carry the value in data- attributes …
  assert.ok(src.includes("data-route="), "verb rows must render data-route");
  assert.ok(src.includes("data-path="), "object rows must render data-path");
  // … and must NOT interpolate values into inline onclick handlers (the SEC-F1 sink).
  assert.ok(!/onclick="loadVerb\(/.test(src), "no inline onclick=loadVerb(");
  assert.ok(!/onclick="loadObject\(/.test(src), "no inline onclick=loadObject(");
});
