// Regression tests for the playground's output encoding (review T-F5 / SEC-F1).
//
// The playground reflects server-controlled object paths and verb routes into the
// DOM. The defenses are (1) `esc()` escapes all five HTML break-out chars, and
// (2) clickable rows carry the value in a `data-*` attribute read by a delegated
// listener — never an inline `onclick="…${value}…"` (where an HTML-decoded quote
// would still break out into executable JS). These tests pin both so a careless
// edit can't silently reopen the stored-XSS sink.
//
// Run: node --test examples/playground/play.test.mjs   (or `make js-test`).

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
const { esc, propRowHtml, normalizeOutgoing } = sandbox;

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

test("property-definition rows escape server-supplied values (no attribute break-out)", () => {
  // The property editor renders server-controlled declaration values (name,
  // type, default, ACL tokens) into value="" attributes; each must pass through
  // esc() so a hostile value can't close the attribute and inject a handler.
  assert.strictEqual(typeof propRowHtml, "function", "propRowHtml must load from play.js");
  const html = propRowHtml({
    name: 'x" onerror="alert(1)',
    type: "<script>",
    default: "a'b",
    inherit: true,
    acl: { read: ['pub"lic'], write: ["owner"] },
  });
  assert.ok(!html.includes('" onerror='), "the break-out quote must not survive into the markup");
  assert.ok(!html.includes("<script>"), "angle brackets must be escaped");
  assert.ok(html.includes("&quot;"), "double-quotes must be escaped to &quot;");
  assert.ok(html.includes("&lt;script&gt;"), "the type value must be HTML-escaped");
});

test("normalizeOutgoing round-trips $policy and drops host-managed $-fields", () => {
  assert.strictEqual(typeof normalizeOutgoing, "function", "normalizeOutgoing must load from play.js");
  // Compare wire-serialized forms: play.js runs in a vm sandbox, so its JSON.parse
  // output carries the sandbox's Object/Array prototypes — deepStrictEqual against
  // this file's literals would trip on prototype identity. The serialized shape is
  // what actually rides the PUT, so it's the right thing to assert anyway.
  // Object form (as folded in from ?meta=policy) is preserved as $policy …
  const a = normalizeOutgoing({
    color: "teal",
    $policy: { read: ["public"], write: ["owner", "sub:bob"], delete: ["owner"] },
  });
  assert.ok(!a.error, "valid body must not error");
  assert.strictEqual(
    JSON.stringify(a.outgoing.$policy),
    JSON.stringify({ read: ["public"], write: ["owner", "sub:bob"], delete: ["owner"] }),
  );
  assert.strictEqual(a.outgoing.color, "teal");
  // … the JSON-string form (as a raw GET could return it) is parsed back to an object …
  const b = normalizeOutgoing({ $policy: '{"read":["public"]}' });
  assert.strictEqual(JSON.stringify(b.outgoing.$policy), JSON.stringify({ read: ["public"] }));
  // … host-managed $owner (and any other $-field) is dropped, never sent …
  const c = normalizeOutgoing({ x: "1", $owner: "alice", $uid: "u1" });
  assert.ok(!("$owner" in c.outgoing) && !("$uid" in c.outgoing), "$-system fields must be stripped");
  assert.strictEqual(c.outgoing.x, "1");
  // … a non-string member is a friendly client-side error (the v1 model) …
  const d = normalizeOutgoing({ n: 5 });
  assert.ok(d.error && /must be a string value/.test(d.error), "non-string member must be rejected");
  // … and a malformed $policy is rejected before any request.
  const e = normalizeOutgoing({ $policy: 42 });
  assert.ok(e.error && /\$policy/.test(e.error), "non-object $policy must be rejected client-side");
});

test("property rows use data-action + delegated listeners, not inline onclick", () => {
  // The per-row remove control carries a data-action read by a delegated
  // listener — never an inline onclick interpolating the (server-supplied)
  // property identity. And no generated handler interpolates a value at all.
  assert.ok(src.includes('data-action="rm-prop"'), "prop rows must render data-action=rm-prop");
  assert.ok(src.includes("data-prop-row"), "prop rows must be tagged data-prop-row for delegation");
  assert.ok(!/onclick="[^"]*\$\{/.test(src), "play.js must not build inline onclick handlers with interpolation");
});
