// REST:ACT playground — a thin client over the host's HTTP API.
"use strict";

const $ = (id) => document.getElementById(id);

// Show or hide an element through the .hidden class: the page's CSP allows no inline style
// attribute, so visibility lives in the stylesheet.
function setShown(el, on) {
  if (el) el.classList.toggle("hidden", !on);
}
// The playground is a static page on its own origin; it calls a host across CORS (ADR-0194).
const DEFAULT_BASE = "http://127.0.0.1:8080";

// Validate a host base: http: or https: only, reduced to origin plus any path prefix, so a
// `?host=` link cannot point a fetch at another scheme or carry credentials. Anything else
// falls back to the default.
function normalizeBase(value) {
  const v = String(value == null ? "" : value).trim();
  if (!v) return DEFAULT_BASE;
  let u;
  try { u = new URL(v); } catch (_) { return DEFAULT_BASE; }
  if (u.protocol !== "http:" && u.protocol !== "https:") return DEFAULT_BASE;
  return u.origin + u.pathname.replace(/\/+$/, "");
}

// The base from the page's `?host=` parameter.
function baseFromLocation() {
  let host = null;
  try { host = new URLSearchParams(location.search).get("host"); } catch (_) { /* no query */ }
  return normalizeBase(host);
}

const base = () => activeBase;

// Encode a path's `{id}` brace placeholders so fetch() doesn't choke on them and
// the host receives the literal pattern segment (mirrors curl's -g requirement).
const encPath = (p) => p.replace(/\{/g, "%7B").replace(/\}/g, "%7D");

// Perform a request; returns { status, headers, text }.
async function api(method, path, { headers = {}, body = undefined } = {}) {
  const resp = await fetch(base() + path, { method, headers, body, redirect: "error" });
  const text = await resp.text();
  return { status: resp.status, headers: resp.headers, text };
}

function fmtResponse(r) {
  const ok = r.status >= 200 && r.status < 300;
  const cls = ok ? "ok" : "bad";
  let lines = [`<span class="${cls}">HTTP ${r.status}</span>`];
  const etag = r.headers.get("etag");
  const loc = r.headers.get("location");
  if (etag) lines.push(`ETag: ${esc(etag)}`);
  if (loc) lines.push(`Location: ${esc(loc)}`);
  // Pretty-print a Problem Details or JSON body; otherwise raw text.
  let bodyShown = r.text;
  try {
    const j = JSON.parse(r.text);
    if (j.restact_code) {
      lines.push(`restact_code: <span class="bad">${esc(j.restact_code)}</span>`);
      if (j.detail) lines.push(`detail: ${esc(j.detail)}`);
      bodyShown = "";
    } else {
      bodyShown = JSON.stringify(j, null, 2);
    }
  } catch (_) { /* not JSON */ }
  if (bodyShown) lines.push("\n" + esc(bodyShown));
  return lines.join("\n");
}

// HTML-escape for both text content and (double-quoted) attribute values —
// includes quotes so a value placed in a `data-*` attribute can't break out of
// it. NOTE: this is NOT sufficient to safely interpolate into an inline event
// handler (e.g. onclick="f('…')"), because the browser HTML-decodes the
// attribute before the JS parser runs, so an entity-encoded quote still closes
// the JS string. Row clicks therefore use data- attributes + delegated
// listeners (see DOMContentLoaded), never inline handlers.
function esc(s) {
  return String(s).replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]),
  );
}

function setDot(live) {
  const d = $("conn-dot");
  if (d) d.className = "dot " + (live ? "live" : "dead");
}

// Optional features the conformance suite gates on, with a human label. Keys match the
// discovery document's `service.features` vocabulary.
const OPTIONAL_FEATURES = [
  ["composition", "composition"],
  ["code-management", "code management"],
  ["conditional-requests", "conditional requests"],
  ["async-operations", "async operations"],
  ["data-properties", "data properties"],
  ["object-data-access", "object data access"],
  ["data-plane", "data plane"],
  ["query-input", "query input"],
  ["object-listing", "object listing"],
  ["object-query", "object query (filter/readMask)"],
  ["binary-values", "binary values"],
  ["object-binary", "binary verb capability"],
  ["object-binding", "object binding"],
  ["object-policy", "object policy"],
  ["active-properties", "accessor dispatch"],
  ["caller-identity", "caller identity"],
  ["runs-as-owner", "runs-as-owner"],
  ["source-languages", "source languages (JS/Python)"],
  ["event-subscriptions", "event subscriptions"],
  ["lifecycle-hooks", "lifecycle hooks"],
  ["schedules", "schedules"],
];

// Optional surfaces a default host does not advertise; the suite skips them there.
const NOT_YET = ["atomic-invocation", "transactional"];

// The declarations a verb descriptor carries (capabilities.interfaces, callGraph, runsAs,
// requiresFeatures, produces), as short chips. Every value comes from the host, so each is escaped.
function declChips(d) {
  const chips = [];
  const tag = (label, value) => `<span class="tag">${esc(label)}: ${esc(value)}</span>`;
  const list = (x) => (Array.isArray(x) ? x : x == null ? [] : [x]);
  const caps = d.capabilities || {};
  for (const i of list(caps.interfaces)) chips.push(tag("capability", i));
  for (const c of list(d.callGraph)) {
    const e = c && typeof c === "object" ? c : { verb: c };
    chips.push(tag("calls", e.verb) .replace("</span>", e.kind ? ` (${esc(e.kind)})</span>` : "</span>"));
  }
  if (d.runsAs) chips.push(tag("runs as", d.runsAs));
  for (const f of list(d.requiresFeatures)) chips.push(tag("requires", f));
  if (d.produces) chips.push(tag("produces", d.produces));
  return chips.join(" ");
}

// Render the service descriptor and the verb table from a discovery document.
// Every value comes from the host, so each goes through esc().
function renderDiscovery(doc) {
  doc = doc || {};
  const s = doc.service || {};
  const features = Array.isArray(s.features) ? s.features : [];
  $("service").innerHTML =
    `version <b>${esc(s.version || "?")}</b> · consistency <b>${esc(s.consistency || "?")}</b>` +
    (s.openapi ? ` · openapi <code>${esc(s.openapi)}</code>` : "") +
    ` · features: ${features.map((f) => `<span class="tag">${esc(f)}</span>`).join(" ")}`;
  const rows = (doc.verbs || []).map((e) => {
    const d = e.verb || {};
    const route = e.route || d.name || "";
    // The route rides a data- attribute read by a delegated listener, never an inline
    // onclick, so a route containing quotes cannot break out into executable JS.
    return `<tr data-route="${esc(route)}" title="load into the editor">` +
      `<td>${esc(route)}</td>` +
      `<td><span class="chip ${esc(d.kind)}">${esc(d.kind || "")}</span></td>` +
      `<td>${esc(d.binding || "")}</td>` +
      `<td class="dim">${esc(srcLabel(d.sourceMediaType))}</td>` +
      `<td class="decl">${declChips(d)}</td></tr>`;
  }).join("");
  $("verbs").innerHTML = rows || `<tr><td colspan="5" class="dim">no verbs deployed yet</td></tr>`;
  return features;
}

// Render the conformance self-check: which optional checks the suite would run against
// this host. `features` is the advertised list, or null when discovery was unreachable.
function renderSelfCheck(features) {
  const advertised = new Set(features || []);
  const pills = OPTIONAL_FEATURES.map(([key, label]) =>
    `<span class="pill${advertised.has(key) ? " done" : ""}">${esc(label)}</span>`);
  // Advertised features with no label here are shown under their own name.
  for (const f of advertised) {
    if (!OPTIONAL_FEATURES.some(([k]) => k === f)) pills.push(`<span class="pill done">${esc(f)}</span>`);
  }
  const opt = $("conf-optional");
  if (opt) opt.innerHTML = pills.join("");
  const skipped = $("conf-skipped");
  if (skipped) {
    skipped.innerHTML = NOT_YET.filter((f) => !advertised.has(f))
      .map((f) => `<span class="pill">${esc(f)}</span>`).join("");
  }
}

// The base every call uses. It is the one the page shows (#base-active); editing the input
// changes it only on Refresh or Enter (applyBase), so what is shown is what is called.
let activeBase = DEFAULT_BASE;

function applyBase() {
  activeBase = normalizeBase($("base").value);
  $("base").value = activeBase;
  const el = $("base-active");
  if (el) el.textContent = activeBase;
}

async function refresh() {
  $("conn").textContent = "";
  try {
    const r = await api("GET", "/.well-known/restact");
    if (r.status !== 200) {
      setDot(false); $("conn").innerHTML = `<span class="bad">discovery ${r.status}</span>`;
      renderSelfCheck(null);
      return;
    }
    const doc = JSON.parse(r.text);
    const s = doc.service || {};
    const features = renderDiscovery(doc);
    renderSelfCheck(features);
    applyLangs(s.acceptedSourceLanguages);
    // The object browser (panel 06) is gated on the host advertising object-listing.
    if (features.includes("object-listing")) {
      listObjects();
    } else {
      const w = $("o-browser-wrap");
      setShown(w, false);
    }
    setDot(true);
    $("conn").innerHTML = `<span class="ok">connected</span>`;
  } catch (e) {
    setDot(false);
    renderSelfCheck(null);
    $("conn").innerHTML = `<span class="bad">unreachable — is the host running, and does its RESTACT_CORS_ALLOW_ORIGIN list this page's origin?</span>`;
  }
}

// Short label for a source media type, for the discovery table.
function srcLabel(mt) {
  if (!mt) return "";
  if (mt === "text/javascript") return "JavaScript";
  if (mt === "text/x-python") return "Python";
  if (mt === "application/wasm") return "wasm";
  return mt;
}

// Reflect the host's advertised source languages in the playground's language
// picker: show only the non-wasm languages the host can actually accept (so a
// host built without the Python runner won't offer Python), and hide the whole
// control if there's nothing to choose. Driven by discovery's
// `acceptedSourceLanguages`; a brand-new language needs an <li> in
// index.html.
function applyLangs(langs) {
  const sel = $("d-lang");
  if (!sel) return;
  const usable = new Set((langs || []).filter((l) => l !== "application/wasm"));
  let firstVisible = null;
  sel.querySelectorAll("li").forEach((li) => {
    const ok = usable.has(li.dataset.value);
    setShown(li, ok);
    if (ok && !firstVisible) firstVisible = li.dataset.value;
  });
  // If the selected language is no longer offered, fall back to the first shown.
  if (!usable.has(sel.dataset.value) && firstVisible) {
    setSelect("d-lang", firstVisible);
    onLangChange();
  }
  const wrap = sel.closest(".lang-wrap");
  setShown(wrap, usable.size > 1);
}

// Re-load the current example in the freshly-picked language and update the
// source label, so switching JavaScript ⇄ Python swaps the starter code too.
// Switching language reloads an EXAMPLE, so leave edit mode first — otherwise the
// editor would show example code while Deploy still targeted the loaded verb.
function onLangChange() {
  if (editing) {
    enterEditMode(null);
    $("d-status").textContent = "";
  }
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
  const lbl = $("src-label");
  if (lbl) lbl.textContent = "source (" + srcLabel(lang) + ")";
  loadExample(currentExample);
}

// ---- deploy / edit -----------------------------------------------------------

// When editing an existing verb (loaded from the discovery table), holds the
// verb's route + the ETag of the source we loaded, so Deploy becomes a
// conditional PUT …/code (update in place) instead of a POST /act/modules
// (create). `null` in create mode. wasm verbs are never editable as text.
let editing = null;

// Toggle the author panel between create and edit modes.
function enterEditMode(info) {
  editing = info;
  $("d-deploy").textContent = info ? "Update verb" : "Deploy";
  setShown($("d-new"), !!info);
}

// The verb currently loaded from discovery (source OR wasm) for management —
// policy edit, data-property edit, delete. Distinct from `editing`, which is the
// in-place SOURCE-edit state (set only for editable source verbs); a wasm verb
// can't be edited as text but its policy/props/lifecycle are still manageable.
// `null` while authoring a fresh example.
let loadedVerb = null;

// Reveal the policy editor + Delete button and aim the Properties panel at a
// loaded verb. Called from loadVerb — any deployed verb is manageable.
function showManage(route) {
  loadedVerb = { route };
  setShown($("policy-box"), true);
  setShown($("d-delete"), true);
  if ($("p-route")) $("p-route").value = route;
}

// Hide the manage UI — we're authoring a fresh verb, not managing a deployed one.
function hideManage() {
  loadedVerb = null;
  setShown($("policy-box"), false);
  setShown($("d-delete"), false);
  if ($("pol-out")) $("pol-out").textContent = "";
}

// Leave edit mode and reset the editor to a fresh example.
function newVerb() {
  enterEditMode(null);
  $("d-status").textContent = "";
  $("d-out").textContent = "";
  loadExample(currentExample);
}

// Load an existing verb (clicked in the discovery table) into the editor. Reads
// its descriptor (meta), prefills the invoke route, and — for a source-language
// verb — fetches the source and enters edit mode. A wasm verb has no text source
// to edit, so it only prefills the invoke route.
async function loadVerb(route) {
  const status = $("d-status");
  status.textContent = "loading " + route + "…";
  let m;
  try { m = await api("GET", "/act/" + encPath(route) + "/meta"); }
  catch (e) { status.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  if (m.status !== 200) {
    status.innerHTML = `<span class="bad">meta ${m.status}</span>`;
    return;
  }
  const meta = (JSON.parse(m.text).verb) || {};
  const lang = meta.sourceMediaType || "application/wasm";
  // Prefill the invoke panel: a concrete instance for an {id} pattern.
  $("i-route").value = route.replace(/\{[^}]*\}/g, "1");
  setSelect("i-method", meta.kind === "action" ? "POST" : "GET");
  // Any deployed verb (wasm or source) is manageable: surface its policy editor,
  // the Delete button, point the Properties panel at it, and load both its policy
  // and its declared data properties so the whole verb is ready to manage.
  showManage(route);
  loadPolicy(route);
  loadProps();
  if (lang === "application/wasm") {
    enterEditMode(null);
    status.innerHTML =
      `<span class="dim">${esc(route)} is a binary (wasm) verb — not editable as text. Invoke it above; its policy, data properties, and Delete are below.</span>`;
    return;
  }
  $("d-route").value = route;
  setSelect("d-kind", meta.kind || "function");
  setSelect("d-lang", lang);
  $("src-label").textContent = "source (" + srcLabel(lang) + ")";
  let c;
  try { c = await api("GET", "/act/" + encPath(route) + "/code", { headers: { accept: lang } }); }
  catch (e) { status.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  if (c.status !== 200) {
    status.innerHTML = `<span class="bad">code ${c.status}</span>`;
    return;
  }
  $("code").value = c.text;
  loadedProps = null; // editing existing code; don't re-PUT example props
  enterEditMode({ route, etag: c.headers.get("etag") || "" });
  status.innerHTML = `editing <b>${esc(route)}</b> — Deploy updates it in place`;
}

// Deploy the editor's source to the host. In CREATE mode this POSTs to
// /act/modules; the host stores the source and interprets it server-side via the
// shared runner — no client-side compile. In EDIT mode it PUTs to
// …/code with the loaded ETag (If-Match) to update the verb in place.
async function authorAndDeploy() {
  const out = $("d-out");
  const status = $("d-status");
  const kind = $("d-kind").dataset.value;
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
  out.textContent = "";
  // ---- edit mode: update the loaded verb's source in place --------------------
  if (editing && editing.route) {
    status.textContent = "updating…";
    const headers = { "content-type": lang };
    if (editing.etag) headers["if-match"] = editing.etag;
    const r = await api("PUT", "/act/" + encPath(editing.route) + "/code", {
      headers,
      body: $("code").value,
    });
    out.innerHTML = fmtResponse(r);
    if (r.status === 204) {
      editing.etag = r.headers.get("etag") || editing.etag;
      status.innerHTML = `updated <b>${esc(editing.route)}</b>`;
      refresh();
    } else {
      status.textContent = "";
    }
    return;
  }
  // ---- create mode -----------------------------------------------------------
  const route = $("d-route").value.trim();
  status.textContent = "deploying…";
  const q = `/act/modules?verb=${encodeURIComponent(route)}&kind=${kind}&lang=${encodeURIComponent(lang)}`
    + (loadedProduces ? `&produces=${encodeURIComponent(loadedProduces)}` : "");
  const r = await api("POST", q, {
    headers: { "content-type": lang },
    body: $("code").value,
  });
  out.innerHTML = fmtResponse(r);
  // If the example declares data properties, set them right after deploy.
  if (r.status === 201 && loadedProps) {
    status.textContent = "declaring data properties…";
    const path = "/act/" + route.replace(/\{/g, "%7B").replace(/\}/g, "%7D") + "/props";
    const pr = await api("PUT", path, {
      headers: { "content-type": "application/json" },
      body: loadedProps,
    });
    const ok = pr.status === 204;
    out.innerHTML +=
      `\n<span class="${ok ? "ok" : "bad"}">props ${pr.status}</span> ` + esc(loadedProps);
  }
  status.textContent = "";
  if (r.status === 201) refresh();
}

// ---- verb lifecycle: delete + policy -----------------------------------------

// Delete the loaded verb. `DELETE /act/<verb>/code` removes the deployment whole —
// its code, policy, and declared properties — not just the source blob.
async function deleteVerb() {
  const route = (loadedVerb && loadedVerb.route) || (editing && editing.route);
  if (!route) return;
  if (typeof confirm === "function" &&
      !confirm(`Delete verb "${route}"? This removes its code, policy, and declared properties.`)) {
    return;
  }
  const out = $("d-out");
  out.textContent = "deleting…";
  let r;
  try { r = await api("DELETE", "/act/" + encPath(route) + "/code"); }
  catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 204) {
    $("d-status").innerHTML = `deleted <b>${esc(route)}</b>`;
    enterEditMode(null);
    hideManage();
    refresh();
  }
}

// Load a verb's policy (GET /act/<verb>/policy) into the policy editor: the owner
// label plus the read/execute/write visibility selects (MOO simple profile).
async function loadPolicy(route) {
  const owner = $("pol-owner");
  let r;
  try { r = await api("GET", "/act/" + encPath(route) + "/policy"); }
  catch (_) { if (owner) owner.textContent = ""; return; }
  if (r.status !== 200) { if (owner) owner.textContent = ""; return; }
  let p;
  try { p = JSON.parse(r.text); } catch (_) { return; }
  // textContent (not innerHTML) — the owner is server-controlled, so never parse it as HTML.
  if (owner) owner.textContent = p.owner ? "· owner: " + p.owner : "";
  setSelect("pol-read", p.read === "owner" ? "owner" : "public");
  setSelect("pol-exec", p.execute === "owner" ? "owner" : "public");
  setSelect("pol-write", p.write === "owner" ? "owner" : "public");
  if ($("pol-out")) $("pol-out").textContent = "";
}

// Save the policy editor back (PUT /act/<verb>/policy). Omitted fields keep their
// current value server-side; we send all three.
async function savePolicy() {
  const route = loadedVerb && loadedVerb.route;
  const out = $("pol-out");
  if (!route) { out.innerHTML = `<span class="bad">load a verb first</span>`; return; }
  const body = JSON.stringify({
    read: $("pol-read").dataset.value,
    execute: $("pol-exec").dataset.value,
    write: $("pol-write").dataset.value,
  });
  out.textContent = "saving policy…";
  let r;
  try {
    r = await api("PUT", "/act/" + encPath(route) + "/policy", {
      headers: { "content-type": "application/json" },
      body,
    });
  } catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 204) refresh();
}

// Programmatically set a custom dropdown's value (label + dataset + aria).
function setSelect(id, value) {
  const sel = $(id);
  if (!sel) return;
  const li = [...sel.querySelectorAll("li")].find((o) => o.dataset.value === value);
  if (!li) return;
  sel.dataset.value = value;
  sel.querySelector(".select-label").textContent = li.textContent;
  sel.querySelectorAll("li").forEach((o) => o.setAttribute("aria-selected", String(o === li)));
}

// Example presets: load the source into the editor and wire up route + invoke.
// `props` (optional) is a data-property declaration deployed via a
// PUT to …/props right after the source is POSTed (the host interprets the JS
// server-side — there is no client-side compile).
// Each example has a source file per language; `loadExample` picks the file for
// the currently-selected language so the starter code matches the picker.
const EXAMPLES = {
  hello: { files: { "text/javascript": "hello.js", "text/x-python": "hello.py" }, route: "hello:greet", kind: "function", produces: "text/plain", invokeRoute: "hello:greet", method: "GET", body: "Ada" },
  whoami: { files: { "text/javascript": "whoami.js", "text/x-python": "whoami.py" }, route: "whoami:me", kind: "function", invokeRoute: "whoami:me", method: "GET", body: "", note: "caller identity is ambient (no grant). The playground has no bearer field and calls anonymously, so you will see the anonymous caller; a host with authentication fills in the subject and roles for a bearer token sent by another client" },
  counter: { files: { "text/javascript": "counter.js", "text/x-python": "counter.py" }, route: "counters/{id}:increment", kind: "action", invokeRoute: "counters/1:increment", method: "POST", body: "" },
  global: {
    files: { "text/javascript": "counter.js", "text/x-python": "counter.py" }, route: "pages/{id}:hit", kind: "action",
    invokeRoute: "pages/home:hit", method: "POST", body: "",
    props: '{"dataProperties":[{"name":"count","scope":"shared"}]}',
  },
};

// The data-property declaration for the currently-loaded example (or null).
let loadedProps = null;
// The output media type the loaded example declares at deploy (or null: the host's default for a script verb).
let loadedProduces = null;
// Which example is loaded, so a language switch can reload it in the new language.
let currentExample = "hello";

async function loadExample(name) {
  const ex = EXAMPLES[name];
  if (!ex) return;
  currentExample = name;
  // Loading an example means authoring a fresh verb — leave both source-edit mode
  // (so Deploy creates via POST /act/modules instead of updating the last-loaded
  // verb in place) and the manage UI for that loaded verb.
  enterEditMode(null);
  hideManage();
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
  const file = ex.files[lang] || ex.files["text/javascript"];
  $("code").value = "loading…";
  // The example sources ship beside this page, not on the host.
  const r = await fetch("./examples/" + file, { redirect: "error" });
  $("code").value = r.ok ? await r.text() : "// could not load ./examples/" + file + " (HTTP " + r.status + ")";
  $("d-route").value = ex.route;
  if ($("p-route")) $("p-route").value = ex.route;
  setSelect("d-kind", ex.kind);
  $("i-route").value = ex.invokeRoute;
  setSelect("i-method", ex.method);
  $("i-body").value = ex.body;
  loadedProps = ex.props || null;
  loadedProduces = ex.produces || null;
  const lbl = $("src-label");
  if (lbl) lbl.textContent = "source (" + srcLabel(lang) + ")";
  $("d-out").textContent = "";
  $("d-status").textContent = ex.note
    ? ex.note
    : loadedProps
      ? "this example declares count as a shared (global) property"
      : "";
}

async function invoke() {
  const out = $("i-out");
  const method = $("i-method").dataset.value;
  let route = $("i-route").value.trim().replace(/^\//, "");
  const input = $("i-body").value;
  const opts = {};
  if (method === "POST") {
    // Actions carry their input in the request body.
    opts.body = input;
  } else if (input) {
    // A browser can't attach a body to a GET, so a function reads its input
    // from the query string (?input=…) — which is also part of the cache key.
    route += (route.includes("?") ? "&" : "?") + "input=" + encodeURIComponent(input);
  }
  out.textContent = "invoking…";
  const r = await api(method, "/act/" + route, opts);
  out.innerHTML = fmtResponse(r);
}

async function quick(cmd) {
  const out = $("q-out");
  out.textContent = `POST /act/demo:run  «${cmd}»…`;
  const r = await api("POST", "/act/demo:run", { body: cmd });
  out.innerHTML = `<span class="hint">demo:run «${esc(cmd)}»</span>\n` + fmtResponse(r);
}

// ---- data properties (declarations on a verb) --------------------------------

// Build one editable property-definition row. `def` is a record from
// GET …/props ({ name, scope, final, type, default, inherit, acl:{read,write} }),
// or undefined for a blank row. Every server-supplied value is esc()'d into its
// value="" attribute, the same break-out defense the discovery and object rows use,
// and the remove control carries a data-action read by a delegated listener, never
// an inline onclick interpolating a value.
function propRowHtml(def) {
  const d = def || {};
  const acl = d.acl || {};
  const v = (x) => esc(x == null ? "" : String(x));
  const scope = d.scope === "shared" ? "shared" : "instance";
  const sel = (s) => (scope === s ? " selected" : "");
  // Each cell carries an aria-label: the column headers are visual-only, so a
  // screen reader needs the control's role spelled out on the control itself.
  return (
    `<tr data-prop-row>` +
    `<td class="c-name"><input type="text" class="p-name" value="${v(d.name)}" placeholder="count" aria-label="property name" spellcheck="false" autocapitalize="off"></td>` +
    `<td><select class="p-scope" aria-label="scope">` +
      `<option value="instance"${sel("instance")}>instance</option>` +
      `<option value="shared"${sel("shared")}>shared</option>` +
    `</select></td>` +
    `<td class="c-flag ctr"><input type="checkbox" class="p-final" aria-label="final (write-once)"${d.final ? " checked" : ""}></td>` +
    `<td class="c-type"><input type="text" class="p-type" value="${v(d.type)}" placeholder="string" aria-label="type" spellcheck="false" autocapitalize="off"></td>` +
    `<td class="c-default"><input type="text" class="p-default" value="${v(d.default)}" aria-label="default value" spellcheck="false" autocapitalize="off"></td>` +
    `<td class="c-max"><input type="text" inputmode="numeric" class="p-max" value="${v(d.maxBytes)}" aria-label="largest value in bytes" spellcheck="false" autocapitalize="off"></td>` +
    `<td class="c-flag ctr"><input type="checkbox" class="p-inherit" aria-label="inherit (instance scope only)"${d.inherit ? " checked" : ""}></td>` +
    `<td><input type="text" class="p-read" value="${v((acl.read || []).join(", "))}" placeholder="public" aria-label="read ACL tokens" spellcheck="false" autocapitalize="off"></td>` +
    `<td><input type="text" class="p-write" value="${v((acl.write || []).join(", "))}" placeholder="owner" aria-label="write ACL tokens" spellcheck="false" autocapitalize="off"></td>` +
    `<td class="c-rm ctr"><button type="button" class="rm" data-action="rm-prop" aria-label="remove this property" title="remove this property">✕</button></td>` +
    `</tr>`
  );
}

// Append a property row (blank, or prefilled from a declaration record).
function addPropRow(def) {
  const tb = $("p-rows");
  if (tb) tb.insertAdjacentHTML("beforeend", propRowHtml(def));
}

// Read a verb's declared data properties (GET /act/<verb>/props) into the grid.
async function loadProps() {
  const route = $("p-route").value.trim().replace(/^\//, "");
  const out = $("p-out");
  if (!route) { out.innerHTML = `<span class="bad">enter a verb route</span>`; return; }
  out.textContent = "loading…";
  let r;
  try { r = await api("GET", "/act/" + encPath(route) + "/props"); }
  catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  $("p-rows").innerHTML = "";
  if (r.status === 200) {
    let props = [];
    try { props = JSON.parse(r.text).dataProperties || []; } catch (_) { /* ignore */ }
    props.forEach(addPropRow);
    const n = props.length;
    out.innerHTML = `<span class="ok">HTTP 200</span> ${n} declared propert${n === 1 ? "y" : "ies"}` +
      (n ? "" : ` — <span class="dim">none yet; add one below</span>`);
  } else {
    out.innerHTML = fmtResponse(r);
  }
}

// A declaration's acl from the two comma-separated fields. An empty field leaves its list out, so the host's default
// applies; the host refuses an empty list.
function aclFrom(read, write) {
  const acl = {};
  for (const [action, text] of [["read", read], ["write", write]]) {
    const list = text.split(",").map((t) => t.trim()).filter(Boolean);
    if (list.length) acl[action] = list;
  }
  return acl;
}

// One grid row as a declaration. The host checks the values, maxBytes too.
function declFromRow(tr) {
  const rec = {
    name: tr.querySelector(".p-name").value.trim(),
    scope: tr.querySelector(".p-scope").value,
    final: tr.querySelector(".p-final").checked,
    inherit: tr.querySelector(".p-inherit").checked,
    acl: aclFrom(tr.querySelector(".p-read").value, tr.querySelector(".p-write").value),
  };
  const ty = tr.querySelector(".p-type").value.trim();
  const dflt = tr.querySelector(".p-default").value;
  const max = tr.querySelector(".p-max").value.trim();
  if (ty) rec.type = ty;
  if (dflt !== "") rec.default = dflt;
  if (max) rec.maxBytes = Number(max);
  return rec;
}

// Replace a verb's data-property declarations with the grid's contents
// (PUT /act/<verb>/props). The PUT is a whole-set replace, so removing a row and
// saving deletes that property; blank-named rows are skipped.
async function saveProps() {
  const route = $("p-route").value.trim().replace(/^\//, "");
  const out = $("p-out");
  if (!route) { out.innerHTML = `<span class="bad">enter a verb route</span>`; return; }
  const props = [];
  for (const tr of $("p-rows").querySelectorAll("tr[data-prop-row]")) {
    const rec = declFromRow(tr);
    if (!rec.name) continue; // skip blank rows
    // inherit is value inheritance up the object ancestry — instance scope only
    // (a shared property has a single value on its definition object). The host
    // 400s this combination; catch it here with a friendlier message.
    if (rec.inherit && rec.scope === "shared") {
      out.innerHTML = `<span class="bad">property "${esc(rec.name)}": inherit applies only to instance scope</span>`;
      return;
    }
    props.push(rec);
  }
  out.textContent = "saving…";
  let r;
  try {
    r = await api("PUT", "/act/" + encPath(route) + "/props", {
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ dataProperties: props }),
    });
  } catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 204) {
    const n = props.length;
    $("p-status").innerHTML = `saved <b>${n}</b> propert${n === 1 ? "y" : "ies"} on ${esc(route)}`;
    refresh();
  }
}

// ---- objects (the data plane / noun) -----------------------------------------

// Read & validate the object-path field; show a hint and return null if empty.
function objPath(out) {
  const p = $("o-path").value.trim().replace(/^\//, "");
  if (!p) { out.innerHTML = `<span class="bad">enter an object path</span>`; return null; }
  return p;
}

// Read an object's stored data (GET /act/<obj>) into the JSON editor.
async function objectGet() {
  const out = $("o-out");
  const path = objPath(out);
  if (!path) return;
  out.textContent = "fetching…";
  let r;
  try { r = await api("GET", "/act/" + encPath(path)); }
  catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 200) {
    // The representation is data values only — the host keeps reserved system
    // fields (`$owner`, `$policy`) out of reads (concepts §13). The object-level
    // `$policy` is read back through the manage-gated metadata channel, in its
    // stored form (`?meta=policy&raw=1`): if the caller may manage the object, fold
    // it into the editor as `$policy` so it's visible and round-trips on Save.
    // A 404 there just means it's not the caller's to manage — omit it silently.
    let doc;
    try { doc = JSON.parse(r.text); } catch (_) { doc = null; }
    if (doc && typeof doc === "object" && !Array.isArray(doc)) {
      try {
        const pr = await api("GET", "/act/" + encPath(path) + "?meta=policy&raw=1");
        if (pr.status === 200) {
          const pol = JSON.parse(pr.text);
          const stored = storedPolicy(pol);
          if (stored) doc.$policy = stored;
          out.innerHTML +=
            `\n<span class="ok">policy</span> readable — owner <b>${esc(pol.owner)}</b> ` +
            (stored ? "(folded into the editor as $policy)" : "(the object sets no $policy of its own)");
        }
      } catch (_) { /* leave $policy out of the editor */ }
      $("o-body").value = JSON.stringify(doc, null, 2);
    } else {
      try { $("o-body").value = JSON.stringify(JSON.parse(r.text), null, 2); } catch (_) { /* keep raw */ }
    }
  } else if (r.status === 404) {
    $("o-body").value = "{\n  \n}";
  }
}

// The `$policy` to edit, from the raw view: every member but the two that describe the object, so one this page
// does not know survives Save. Null when nothing is set, since saving empty lists would give the object a policy.
function storedPolicy(view) {
  const { owner, source, ...policy } = view;
  return Object.values(policy).some((v) => !Array.isArray(v) || v.length > 0) ? policy : null;
}

// Normalize the parsed object-editor body into the PUT payload, returning
// `{ outgoing }` on success or `{ error }` (a plain message) on a client-side
// validation failure. Pure (no DOM, no escaping — the caller esc()s the message
// at the render boundary) so it is unit-testable. Rules: ordinary members must be
// string values (the v1 model); the reserved `$policy` may be an object OR the
// JSON string a GET returns; every other `$`-prefixed field (e.g.
// `$owner`) is host-managed and dropped rather than rejected, so a GET'd object
// round-trips cleanly.
function normalizeOutgoing(parsed) {
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    return { error: "body must be a JSON object" };
  }
  const outgoing = {};
  for (const [k, v] of Object.entries(parsed)) {
    if (k === "$policy") {
      let pol = v;
      if (typeof pol === "string") {
        try { pol = JSON.parse(pol); } catch (_) { /* fall through to the type check */ }
      }
      if (pol === null || typeof pol !== "object" || Array.isArray(pol)) {
        return { error: `"$policy" must be an object of read/write/delete token arrays` };
      }
      outgoing.$policy = pol;
      continue;
    }
    if (k.startsWith("$")) continue; // host-managed system field (e.g. $owner) — not client-writable
    if (typeof v !== "string") {
      return { error: `property "${k}" must be a string value (v1 model)` };
    }
    outgoing[k] = v;
  }
  return { outgoing };
}

// Save the JSON editor to an object (PUT /act/<obj>). Validates locally via
// normalizeOutgoing so mistakes get a friendly message instead of a 400
// round-trip.
async function objectSave() {
  const out = $("o-out");
  const path = objPath(out);
  if (!path) return;
  let parsed;
  try {
    parsed = JSON.parse($("o-body").value);
  } catch (e) {
    out.innerHTML = `<span class="bad">not valid JSON: ${esc(e.message)}</span>`;
    return;
  }
  const norm = normalizeOutgoing(parsed);
  if (norm.error) {
    out.innerHTML = `<span class="bad">${esc(norm.error)}</span>`;
    return;
  }
  out.textContent = "saving…";
  let r;
  try {
    r = await api("PUT", "/act/" + encPath(path), {
      headers: { "content-type": "application/json" },
      body: JSON.stringify(norm.outgoing),
    });
  } catch (e) {
    out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`;
    return;
  }
  out.innerHTML = fmtResponse(r);
  if (r.status >= 200 && r.status < 300) listObjects();
}

// Delete an object's stored data (DELETE /act/<obj>). In a coupled object-binding
// mode the host also cascades to the verbs bound here; here it's just
// the data plane.
async function objectDelete() {
  const out = $("o-out");
  const path = objPath(out);
  if (!path) return;
  if (typeof confirm === "function" &&
      !confirm(`Delete object "/act/${path}"? This removes its stored data.`)) {
    return;
  }
  out.textContent = "deleting…";
  let r;
  try { r = await api("DELETE", "/act/" + encPath(path)); }
  catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 204) {
    $("o-body").value = "{\n  \n}";
    listObjects();
  }
}

// Populate the object browser from GET /act (the object-listing feature). Hidden
// when the host doesn't advertise it (checked by the caller in refresh()).
async function listObjects() {
  const wrap = $("o-browser-wrap");
  let r;
  try { r = await api("GET", "/act"); }
  catch (_) { setShown(wrap, false); return; }
  if (r.status !== 200) { setShown(wrap, false); return; }
  let doc;
  try { doc = JSON.parse(r.text); } catch (_) { return; }
  const objs = doc.objects || [];
  $("o-list").innerHTML = objs.length
    ? objs.map((o) =>
        // data- attribute + delegated listener, never an inline onclick, so a
        // path containing quotes can't break out into executable JS.
        `<tr data-path="${esc(o.path)}" title="load this object">` +
        `<td>${esc(o.path)}</td><td class="dim">${esc(String(o.properties ?? ""))}</td></tr>`).join("")
    : `<tr><td colspan="2" class="dim">no objects stored yet</td></tr>`;
  setShown(wrap, true);
}

// Load a browsed object into the path field + editor.
async function loadObject(path) {
  $("o-path").value = path;
  await objectGet();
}

// Custom dropdowns. The current value lives in `el.dataset.value`; click or
// keyboard picks an <li>, which updates the label and aria-selected state.
function initSelects() {
  const allSelects = [...document.querySelectorAll(".select")];
  for (const sel of allSelects) {
    const btn = sel.querySelector(".select-btn");
    const label = sel.querySelector(".select-label");
    const opts = [...sel.querySelectorAll("li")];
    const choose = (li) => {
      sel.dataset.value = li.dataset.value;
      label.textContent = li.textContent;
      opts.forEach((o) => o.setAttribute("aria-selected", String(o === li)));
      // Switching the language picker reloads the starter example in that language.
      if (sel.id === "d-lang") onLangChange();
    };
    const close = () => { sel.classList.remove("open"); btn.setAttribute("aria-expanded", "false"); };
    const open = () => {
      for (const o of allSelects) if (o !== sel) o.classList.remove("open");
      sel.classList.add("open"); btn.setAttribute("aria-expanded", "true");
    };
    const toggle = () => (sel.classList.contains("open") ? close() : open());

    btn.addEventListener("click", (e) => { e.stopPropagation(); toggle(); });
    opts.forEach((li) =>
      li.addEventListener("click", (e) => { e.stopPropagation(); choose(li); close(); btn.focus(); }));
    btn.addEventListener("keydown", (e) => {
      const cur = opts.findIndex((o) => o.getAttribute("aria-selected") === "true");
      if (e.key === "ArrowDown") { e.preventDefault(); open(); choose(opts[Math.min(cur + 1, opts.length - 1)]); }
      else if (e.key === "ArrowUp") { e.preventDefault(); open(); choose(opts[Math.max(cur - 1, 0)]); }
      else if (e.key === "Enter" || e.key === " ") { e.preventDefault(); toggle(); }
      else if (e.key === "Escape") { close(); }
    });
  }
  // One outside-click listener closes any open menu.
  document.addEventListener("click", () => allSelects.forEach((s) => s.classList.remove("open")));
}

// Button actions by name (data-act). Each is called with its data-arg only.
const ACTIONS = {
  refresh: () => { applyBase(); refresh(); },
  loadExample: (n) => loadExample(n),
  authorAndDeploy: () => authorAndDeploy(),
  newVerb: () => newVerb(),
  deleteVerb: () => deleteVerb(),
  savePolicy: () => savePolicy(),
  invoke: () => invoke(),
  loadProps: () => loadProps(),
  addPropRow: () => addPropRow(),
  saveProps: () => saveProps(),
  objectGet: () => objectGet(),
  objectSave: () => objectSave(),
  objectDelete: () => objectDelete(),
  quick: (c) => quick(c),
};

window.addEventListener("DOMContentLoaded", () => {
  initSelects();
  $("base").value = baseFromLocation();
  applyBase();
  // The buttons carry data-act (and data-arg) read by one delegated listener; there are no
  // inline handlers, so the page's CSP needs no 'unsafe-inline'.
  document.addEventListener("click", (e) => {
    const el = e.target && e.target.closest ? e.target.closest("[data-act]") : null;
    const fn = el && ACTIONS[el.dataset.act];
    if (fn) fn(el.dataset.arg);
  });
  $("base").addEventListener("keydown", (e) => {
    if (e.key === "Enter") { applyBase(); refresh(); }
  });
  // Delegated row clicks. The clicked row's value lives in a data- attribute and
  // is read via `dataset` (a plain string, never re-parsed as JS), so a verb
  // route or object path containing quotes cannot break out and execute. The
  // tbodies are stable across re-renders, so one listener each suffices.
  const verbsBody = $("verbs");
  if (verbsBody) {
    verbsBody.addEventListener("click", (e) => {
      const tr = e.target.closest("tr[data-route]");
      if (tr) loadVerb(tr.dataset.route);
    });
  }
  const objBody = $("o-list");
  if (objBody) {
    objBody.addEventListener("click", (e) => {
      const tr = e.target.closest("tr[data-path]");
      if (tr) loadObject(tr.dataset.path);
    });
  }
  // Delegated remove for property rows. The button carries a data-action (never
  // an inline onclick with an interpolated value); the row it sits in is found
  // via closest(), so a server-supplied property name can't reach a JS string.
  const propRows = $("p-rows");
  if (propRows) {
    propRows.addEventListener("click", (e) => {
      const btn = e.target.closest('button[data-action="rm-prop"]');
      if (btn) {
        const tr = btn.closest("tr[data-prop-row]");
        if (tr) tr.remove();
      }
    });
  }
  refresh();
  // Prefill the editor (only on the playground page). A `#counter` / `#hello`
  // hash selects which example to load.
  if ($("code")) {
    const want = location.hash.replace(/^#/, "");
    loadExample(EXAMPLES[want] ? want : "hello");
  }
});
