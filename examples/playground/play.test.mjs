// Regression tests for the playground's output encoding.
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
  // … and must NOT interpolate values into inline onclick handlers (the stored-XSS sink).
  assert.ok(!/onclick="loadVerb\(/.test(src), "no inline onclick=loadVerb(");
  assert.ok(!/onclick="loadObject\(/.test(src), "no inline onclick=loadObject(");
});

test("an empty ACL field leaves its list out of the declaration", () => {
  // The host refuses an empty list; a list left out keeps the default the placeholder names.
  const acl = (read, write) => JSON.stringify(sandbox.aclFrom(read, write));
  assert.strictEqual(acl("", " , "), "{}");
  assert.strictEqual(acl("public, role:ed", ""), '{"read":["public","role:ed"]}');
  assert.strictEqual(acl("", "owner"), '{"write":["owner"]}');
});

test("a declaration keeps maxBytes through the grid", () => {
  assert.ok(propRowHtml({ name: "title", maxBytes: 200 }).includes('class="p-max" value="200"'));
  const cells = (max) => ({
    ".p-name": { value: "title" }, ".p-scope": { value: "instance" }, ".p-final": { checked: false },
    ".p-inherit": { checked: false }, ".p-read": { value: "" }, ".p-write": { value: "" },
    ".p-type": { value: "" }, ".p-default": { value: "" }, ".p-max": { value: max },
  });
  const record = (max) => JSON.parse(JSON.stringify(sandbox.declFromRow({ querySelector: (s) => cells(max)[s] })));
  assert.strictEqual(record(" 200 ").maxBytes, 200);
  assert.ok(!("maxBytes" in record("")), "an empty field declares no limit");
  assert.strictEqual(record("x").maxBytes, null, "what is no number reaches the host, which refuses it");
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

// ---------------------------------------------------------------------------------------------
// Playground behaviour (ADR-0194 D4): the page is a static bundle that calls a host on another
// origin. These tests drive play.js in a vm with a recording DOM, fetch and storage, so they pin
// what the page does, not how play.js is organised.

const PAGE = "http://127.0.0.1:9160/";
const DEFAULT_BASE = "http://127.0.0.1:8080";

// Every element is a permissive stub: known fields are plain properties, any other method is a
// no-op, and any write to an *HTML property (or insertAdjacentHTML call) is recorded.
function makeEnv({ search = "", fetchHandler = null } = {}) {
  const log = { html: [], fetches: [], headerReads: [], storage: [], loads: [] };
  const els = new Map();
  const makeEl = (id) => {
    const store = { id, value: "", dataset: {}, style: {}, textContent: "", children: [] };
    return new Proxy(store, {
      get(t, k) {
        if (k in t) return t[k];
        if (typeof k === "symbol") return undefined;
        if (k === "classList") return { add() {}, remove() {}, contains: () => false, toggle() {} };
        if (k === "closest" || k === "querySelector") return () => null;
        if (k === "querySelectorAll") return () => [];
        return (...a) => {
          if (/html$/i.test(k)) log.html.push(String(a[a.length - 1]));
        };
      },
      set(t, k, v) {
        if (/html$/i.test(String(k))) log.html.push(String(v));
        t[k] = v;
        return true;
      },
    });
  };
  const getEl = (id) => {
    if (!els.has(id)) els.set(id, makeEl(id));
    return els.get(id);
  };
  const handlers = [];
  const trap = (name) => ({
    getItem: () => { log.storage.push(name); return null; },
    setItem: () => { log.storage.push(name); },
    removeItem: () => { log.storage.push(name); },
    clear: () => { log.storage.push(name); },
  });
  const sb = {
    document: {
      getElementById: getEl,
      createElement: () => makeEl("created"),
      querySelectorAll: () => [],
      addEventListener: () => {},
      get cookie() { log.storage.push("cookie"); return ""; },
      set cookie(_) { log.storage.push("cookie"); },
    },
    window: { addEventListener: (ev, cb) => { if (ev === "DOMContentLoaded") handlers.push(cb); } },
    location: {
      hash: "", search,
      href: PAGE + search, origin: "http://127.0.0.1:9160", protocol: "http:",
      host: "127.0.0.1:9160", hostname: "127.0.0.1", port: "9160", pathname: "/",
    },
    history: { replaceState() {}, pushState() {} },
    URL, URLSearchParams, console,
    confirm: () => false,
    fetch: async (url, opts = {}) => {
      url = String(url);
      log.fetches.push({ url, method: (opts && opts.method) || "GET" });
      const r = fetchHandler ? fetchHandler(url) : { status: 404, text: "" };
      return {
        status: r.status, ok: r.status >= 200 && r.status < 300,
        headers: { get: (n) => { log.headerReads.push(String(n).toLowerCase()); return (r.headers || {})[String(n).toLowerCase()] ?? null; } },
        text: async () => r.text,
        json: async () => JSON.parse(r.text),
      };
    },
  };
  Object.defineProperty(sb, "localStorage", { get() { log.storage.push("localStorage"); return trap("localStorage"); } });
  Object.defineProperty(sb, "sessionStorage", { get() { log.storage.push("sessionStorage"); return trap("sessionStorage"); } });
  vm.createContext(sb);
  vm.runInContext(src, sb);
  const settle = () => new Promise((r) => setTimeout(r, 30));
  const boot = async () => {
    for (const h of handlers) { try { await h(); } catch (e) { log.loads.push(String(e)); } }
    await settle();
  };
  return { sb, log, els, getEl, boot, settle };
}

const apiFetches = (log) => log.fetches.filter((f) => !/examples\//.test(f.url));

test("?host= accepts only http: and https: and the page then calls that base", async () => {
  for (const host of ["https://h.example:9443", "http://localhost:9000"]) {
    const env = makeEnv({ search: "?host=" + encodeURIComponent(host) });
    await env.boot();
    const api = apiFetches(env.log);
    assert.ok(api.length > 0, "the page must call the host at load (discovery)");
    for (const f of api) {
      assert.ok(f.url.startsWith(host), host + ": every API call goes to the ?host= base, got " + f.url);
    }
  }
});

test("?host= with another scheme or a relative value is refused and the default base is used", async () => {
  const hostile = [
    "javascript:alert(1)", "JavaScript:alert(1)", "data:text/html,<script>alert(1)</script>",
    "file:///etc/passwd", "ftp://h.example", "blob:http://h.example/x", "/relative/path", "//evil.example",
    "evil.example:80", "../x", "",
  ];
  for (const host of hostile) {
    const env = makeEnv({ search: "?host=" + encodeURIComponent(host) });
    await env.boot();
    const api = apiFetches(env.log);
    assert.ok(api.length > 0, JSON.stringify(host) + ": the page must still call the default host");
    for (const f of api) {
      assert.ok(f.url.startsWith(DEFAULT_BASE + "/"), JSON.stringify(host) + ": must fall back to " + DEFAULT_BASE + ", got " + f.url);
    }
  }
});

test("the page shows the active base", async () => {
  const env = makeEnv({ search: "?host=" + encodeURIComponent("https://h.example:9443") });
  await env.boot();
  const isBase = (t) => t === "https://h.example:9443" || t.startsWith("https://h.example:9443/");
  const shown = [...env.els.values()].some((e) => [e.value, e.textContent, e.innerHTML].some((s) => String(s || "").split(/\s+/).some(isBase)))
    || env.log.html.some((h) => h.split(/[\s"'<>]+/).some(isBase));
  assert.ok(shown, "some element must display the active base URL");
});

test("example sources are fetched relative to the page, not the host origin", async () => {
  const env = makeEnv({ search: "?host=" + encodeURIComponent("https://h.example:9443") });
  await env.boot();
  for (const name of ["hello", "counter", "whoami"]) {
    try { await vm.runInContext('loadExample("' + name + '")', env.sb); } catch (e) { env.log.loads.push(String(e)); }
  }
  await env.settle();
  const ex = env.log.fetches.filter((f) => /examples\//.test(f.url));
  for (const file of ["hello.js", "counter.js", "whoami.js"]) {
    const hit = ex.find((f) => f.url.endsWith("examples/" + file));
    assert.ok(hit, file + " must be fetched; fetches: " + JSON.stringify(env.log.fetches.map((f) => f.url)));
    assert.ok(/^(\.\/)?examples\//.test(hit.url), file + ": the URL must be page-relative ./examples/..., got " + hit.url);
    assert.strictEqual(new URL(hit.url, PAGE).href, PAGE + "examples/" + file);
  }
});

// Every string leaf of the discovery document carries a numbered payload that breaks out of text
// and of a double- or single-quoted attribute if it is not escaped.
let leaf = 0;
const evil = (tag) => { leaf += 1; return "<script>alert(" + tag + leaf + ")</script>\"'&<img src=x onerror=alert(" + tag + leaf + ")>"; };

function hostileDiscovery() {
  const verb = (n) => ({
    route: evil("route"),
    verb: {
      name: evil("name"), kind: evil("kind"), binding: evil("binding"), sourceMediaType: evil("media"),
      // The descriptor fields the host really emits (discovery.rs, x-restact schema).
      capabilities: { interfaces: [evil("iface"), evil("iface")] },
      callGraph: [{ verb: evil("cgverb"), kind: evil("cgkind") }],
      runsAs: evil("runsas"), requiresFeatures: [evil("reqfeat")], produces: evil("produces"),
    },
  });
  return {
    service: {
      version: evil("version"), consistency: evil("consistency"), features: ["object-listing", evil("feature"), evil("feature")],
      acceptedSourceLanguages: ["text/javascript", evil("lang")], openapi: evil("openapi"), name: evil("sname"),
    },
    verbs: [verb(1), verb(2)],
    objects: [{ path: evil("path"), properties: evil("props") }, { path: evil("path"), properties: 3 }],
    problem: { title: evil("title"), detail: evil("detail"), restact_code: evil("code") },
  };
}

test("every Discovery-panel value from a hostile host goes through esc()", async () => {
  const doc = hostileDiscovery();
  const text = JSON.stringify(doc);
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: () => ({ status: 200, text, headers: { etag: evil("etag"), location: evil("loc"), allow: evil("allow") } }),
  });
  await env.boot();
  // Run any self-check / discovery renderer play.js defines, as the Discovery panel would.
  const fns = [...src.matchAll(/^(?:async )?function (\w*(?:[Ss]elf[_]?[Cc]heck|[Rr]un[Cc]hecks|[Rr]enderDiscovery|[Dd]iscovery\w*)\w*)\(/gm)].map((m) => m[1]);
  for (const fn of fns) {
    try { await vm.runInContext(fn + "()", env.sb); } catch (e) { env.log.loads.push(String(e)); }
  }
  await env.settle();
  const html = env.log.html.join("\n");
  assert.ok(html.length > 0, "the page must render discovery into the DOM");
  assert.ok(!/<script/i.test(html), "a raw <script must never reach the DOM");
  assert.ok(!/<img/i.test(html), "a raw <img must never reach the DOM");
  assert.ok(!html.includes("\"'&"), "a raw quote sequence from a value must never reach the DOM");
  // Non-vacuous: the panel really rendered the values, escaped.
  const shown = (tag) => new RegExp("&lt;script&gt;alert\\(" + tag + "\\d+\\)&lt;/script&gt;&quot;&#39;&amp;&lt;img").test(html);
  for (const tag of ["route", "kind", "binding", "path", "version", "feature"]) {
    assert.ok(shown(tag), tag + " values must be rendered, escaped");
  }
  // The declares column: each real descriptor field of a verb is rendered in that verb's row, escaped.
  const row = env.log.html.find((h) => /alert\(route\d+\)/.test(h)) || "";
  const missing = ["iface", "cgverb", "cgkind", "runsas", "reqfeat", "produces"].filter(
    (tag) => !new RegExp("&lt;script&gt;alert\\(" + tag + "\\d+\\)&lt;/script&gt;&quot;&#39;&amp;&lt;img").test(row));
  assert.deepStrictEqual(missing, [], "the verb rows must render these declaration fields, escaped");
});

test("index.html carries a strict CSP, no inline handlers and no third-party assets", () => {
  const html = readFileSync(join(dir, "index.html"), "utf8");
  // The value holds single quotes ('self'), so it ends at the quote that opened it.
  const m = html.match(/<meta[^>]*http-equiv=["']Content-Security-Policy["'][^>]*content=(["'])(.*?)\1/i);
  assert.ok(m, "index.html must have a Content-Security-Policy meta tag");
  const d = Object.fromEntries(m[2].split(";").map((x) => x.trim()).filter(Boolean).map((x) => { const [k, ...v] = x.split(/\s+/); return [k, v]; }));
  assert.deepStrictEqual(d["default-src"], ["'self'"]);
  assert.deepStrictEqual(d["script-src"], ["'self'"], "script-src must be 'self' only, no 'unsafe-inline'");
  assert.ok(d["connect-src"] && d["connect-src"].includes("http:") && d["connect-src"].includes("https:"), "connect-src must allow http: and https:");
  assert.deepStrictEqual(d["object-src"], ["'none'"]);
  assert.deepStrictEqual(d["base-uri"], ["'none'"]);
  assert.ok(!/<[^>]*\son[a-z]+\s*=/i.test(html), "no inline on* handler attributes");
  const ext = [...html.matchAll(/<link[^>]*href=["'](https?:)?\/\/[^"']*["'][^>]*>/gi)].map((x) => x[0]);
  assert.deepStrictEqual(ext, [], "no third-party stylesheet, font or preconnect link");
  const css = readFileSync(join(dir, "style.css"), "utf8");
  assert.ok(!/@import|url\(\s*["']?(https?:)?\/\//i.test(css), "style.css must not load a remote asset");
});

test("every fetch passes redirect: error", async () => {
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: () => ({ status: 200, text: "{}" }),
  });
  const seen = [];
  const inner = env.sb.fetch;
  env.sb.fetch = (url, opts) => { seen.push({ url: String(url), redirect: opts && opts.redirect }); return inner(url, opts); };
  await env.boot();
  await vm.runInContext('loadExample("counter")', env.sb).catch(() => {});
  env.getEl("i-route").value = "hello:greet";
  env.getEl("i-method").dataset.value = "GET";
  await vm.runInContext("invoke()", env.sb).catch(() => {});
  await env.settle();
  assert.ok(seen.length >= 3, "the intercept must fire: discovery, an example and an invoke were fetched");
  for (const s of seen) assert.strictEqual(s.redirect, "error", s.url + " must be fetched with redirect: \"error\"");
});

// Get, then Save with nothing edited: the PUT carries the stored policy and nothing the view adds to it.
async function getThenSave(policy) {
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: (url) => ({
      status: 200,
      // Only the raw view is the stored policy; the effective one has the defaults filled in.
      text: JSON.stringify(!url.includes("meta=policy") ? { color: "teal" }
        : /[?&]raw=1(&|$)/.test(url) ? policy
        : { owner: "alice", source: "self", read: ["public"], write: ["owner"], delete: ["owner"], publish: ["FILLED-IN"] }),
    }),
  });
  await env.boot();
  const bodies = [];
  const plain = env.sb.fetch;
  env.sb.fetch = (url, opts) => { if (opts && opts.method === "PUT") bodies.push(opts.body); return plain(url, opts); };
  env.getEl("o-path").value = "rooms/lobby";
  await vm.runInContext("objectGet()", env.sb);
  await vm.runInContext("objectSave()", env.sb);
  assert.strictEqual(bodies.length, 1, "the intercept must fire: Save sent one PUT");
  return JSON.parse(bodies[0]);
}

test("Get then Save sends the stored policy back whole, with members the page has no words for", async () => {
  const publish = ["owner", { code: "sub:ops", verb: "rooms/{id}:say", principal: "group:team" }];
  const stored = { read: ["public"], write: [], delete: ["owner"], inherit: true, publish, later: { a: 1 } };
  const sent = await getThenSave({ owner: "alice", source: "self", ...stored });
  assert.deepStrictEqual(sent, { color: "teal", $policy: stored });
});

test("Get then Save gives an object without a policy of its own none", async () => {
  const sent = await getThenSave({ owner: "alice", source: "rooms", read: [], write: [], delete: [] });
  assert.deepStrictEqual(sent, { color: "teal" });
});

test("the base Invoke calls is the base the page shows", async () => {
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: () => ({ status: 200, text: "{}" }),
  });
  await env.boot();
  env.getEl("base").value = "http://other.example:9";   // edited, Refresh not pressed
  env.getEl("i-route").value = "hello:greet";
  env.getEl("i-method").dataset.value = "GET";
  const before = env.log.fetches.length;
  await vm.runInContext("invoke()", env.sb).catch(() => {});
  await env.settle();
  const calls = env.log.fetches.slice(before);
  assert.ok(calls.length > 0, "the intercept must fire: Invoke made a request");
  const shown = String(env.getEl("base-active").textContent || "");
  assert.ok(shown.includes("http://"), "the page must show a base; shows " + JSON.stringify(shown));
  for (const c of calls) {
    assert.ok(c.url.startsWith(shown.trim().replace(/\/$/, "")), "Invoke called " + c.url + " but the page shows " + shown);
  }
});

test("nothing reads the Allow header", async () => {
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: () => ({ status: 200, text: "{}", headers: { allow: "GET, POST, <b>PUT</b>" } }),
  });
  await env.boot();
  const out = env.sb.fmtResponse({
    status: 200, text: "{}",
    headers: { get: (n) => { env.log.headerReads.push(String(n).toLowerCase()); return String(n).toLowerCase() === "allow" ? "GET, POST" : null; } },
  });
  assert.ok(!/allow/i.test(out), "a response view must not show Allow");
  assert.ok(env.log.headerReads.length > 0, "the intercept must fire: headers are read at all");
  assert.ok(!env.log.headerReads.includes("allow"), "no code path may read the Allow header");
  assert.ok(!/["'`]allow["'`]/i.test(src), "play.js must not name the Allow header");
});

test("nothing is stored in localStorage, sessionStorage or cookies", async () => {
  const env = makeEnv({
    search: "?host=" + encodeURIComponent("http://127.0.0.1:8080"),
    fetchHandler: () => ({ status: 200, text: JSON.stringify(hostileDiscovery()) }),
  });
  await env.boot();
  await vm.runInContext('loadExample("counter")', env.sb).catch(() => {});
  await env.settle();
  assert.ok(env.log.fetches.length > 0, "the intercept must fire: the page ran and made requests");
  assert.deepStrictEqual(env.log.storage, [], "no storage API may be touched");
  const html = readFileSync(join(dir, "index.html"), "utf8");
  for (const [name, text] of [["play.js", src], ["index.html", html]]) {
    assert.ok(!/localStorage|sessionStorage|indexedDB|document\.cookie/.test(text), name + " must not name a storage API");
  }
});
