// Regression tests for the reference page's output encoding (#1996).
//
// reference.js reflects server-controlled discovery strings into innerHTML, so
// `esc()` must escape all five HTML break-out characters, including the quotes
// that keep a value inside a double-quoted attribute.
//
// Run: node --test site/reference.test.mjs   (or `make js-test`).

import { test } from "node:test";
import assert from "node:assert";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import vm from "node:vm";

const dir = dirname(fileURLToPath(import.meta.url));
const src = readFileSync(join(dir, "reference.js"), "utf8");

// Bare context with stubbed DOM globals; top-level `function` declarations
// (like `esc`) become properties of the context.
const sandbox = {
  document: { getElementById: () => null, addEventListener: () => {}, querySelectorAll: () => [] },
  window: { addEventListener: () => {} },
  location: { hash: "" },
};
vm.createContext(sandbox);
vm.runInContext(src, sandbox);
const { esc } = sandbox;

test("esc maps each of the five break-out characters", () => {
  assert.strictEqual(typeof esc, "function", "esc must load from reference.js");
  assert.strictEqual(esc("&"), "&amp;");
  assert.strictEqual(esc("<"), "&lt;");
  assert.strictEqual(esc(">"), "&gt;");
  assert.strictEqual(esc('"'), "&quot;");
  assert.strictEqual(esc("'"), "&#39;");
  assert.strictEqual(esc(`a&b<c>d"e'f`), "a&amp;b&lt;c&gt;d&quot;e&#39;f");
});

test("esc output stays inside a double-quoted attribute value", () => {
  const payload = `x" onmouseover="alert(1)' <b>&`;
  const out = esc(payload);
  assert.ok(!/["'<>]/.test(out), "no raw quote or angle bracket may survive: " + out);
  const html = `<span title="${out}">`;
  assert.strictEqual(html.split('"').length, 3, "attribute must open and close exactly once: " + html);
});

test("esc coerces non-string input", () => {
  assert.strictEqual(esc(42), "42");
  assert.strictEqual(esc(null), "null");
  assert.strictEqual(esc(undefined), "undefined");
  assert.strictEqual(esc({ toString: () => "<x>" }), "&lt;x&gt;");
});
