// REST/ACT playground — a thin client over the host's HTTP API.
"use strict";

const $ = (id) => document.getElementById(id);
const base = () => $("base").value.trim().replace(/\/$/, "");

// Encode a path's `{id}` brace placeholders so fetch() doesn't choke on them and
// the host receives the literal pattern segment (mirrors curl's -g requirement).
const encPath = (p) => p.replace(/\{/g, "%7B").replace(/\}/g, "%7D");

// Perform a request; returns { status, headers, text }.
async function api(method, path, { headers = {}, body = undefined } = {}) {
  const resp = await fetch(base() + path, { method, headers, body });
  const text = await resp.text();
  return { status: resp.status, headers: resp.headers, text };
}

function fmtResponse(r) {
  const ok = r.status >= 200 && r.status < 300;
  const cls = ok ? "ok" : "bad";
  let lines = [`<span class="${cls}">HTTP ${r.status}</span>`];
  const etag = r.headers.get("etag");
  const loc = r.headers.get("location");
  const allow = r.headers.get("allow");
  if (etag) lines.push(`ETag: ${esc(etag)}`);
  if (loc) lines.push(`Location: ${esc(loc)}`);
  if (allow) lines.push(`Allow: ${esc(allow)}`);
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

async function refresh() {
  $("conn").textContent = "";
  try {
    const r = await api("GET", "/.well-known/restact");
    if (r.status !== 200) { setDot(false); $("conn").innerHTML = `<span class="bad">discovery ${r.status}</span>`; return; }
    const doc = JSON.parse(r.text);
    const s = doc.service || {};
    $("service").innerHTML =
      `version <b>${esc(s.version || "?")}</b> · consistency <b>${esc(s.consistency || "?")}</b>` +
      ` · features: ${(s.features || []).map((f) => `<span class="tag">${esc(f)}</span>`).join(" ")}`;
    const rows = (doc.verbs || []).map((e) => {
      const d = e.verb || {};
      const route = e.route || d.name || "";
      // Click a row to load that verb into the editor below. The route rides a
      // data- attribute read by a delegated listener (NOT an inline onclick), so
      // a route containing quotes can't break out into executable JS (SEC-F1).
      return `<tr data-route="${esc(route)}" title="load into the editor">` +
        `<td>${esc(route)}</td>` +
        `<td><span class="chip ${esc(d.kind)}">${esc(d.kind || "")}</span></td>` +
        `<td>${esc(d.binding || "")}</td>` +
        `<td class="dim">${esc(srcLabel(d.sourceMediaType))}</td></tr>`;
    }).join("");
    $("verbs").innerHTML = rows || `<tr><td colspan="4" class="dim">no verbs deployed yet</td></tr>`;
    applyLangs(s.acceptedSourceLanguages);
    // The object browser (panel 05) is gated on the host advertising object-listing.
    if ((s.features || []).includes("object-listing")) {
      listObjects();
    } else {
      const w = $("o-browser-wrap");
      if (w) w.style.display = "none";
    }
    setDot(true);
    $("conn").innerHTML = `<span class="ok">connected</span>`;
  } catch (e) {
    setDot(false);
    $("conn").innerHTML = `<span class="bad">unreachable — is the host running?</span>`;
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
// `acceptedSourceLanguages` (ADR-0010); a brand-new language needs an <li> in
// playground.html.
function applyLangs(langs) {
  const sel = $("d-lang");
  if (!sel) return;
  const usable = new Set((langs || []).filter((l) => l !== "application/wasm"));
  let firstVisible = null;
  sel.querySelectorAll("li").forEach((li) => {
    const ok = usable.has(li.dataset.value);
    li.style.display = ok ? "" : "none";
    if (ok && !firstVisible) firstVisible = li.dataset.value;
  });
  // If the selected language is no longer offered, fall back to the first shown.
  if (!usable.has(sel.dataset.value) && firstVisible) {
    setSelect("d-lang", firstVisible);
    onLangChange();
  }
  const wrap = sel.closest(".lang-wrap");
  if (wrap) wrap.style.display = usable.size > 1 ? "" : "none";
}

// Re-load the current example in the freshly-picked language and update the
// source label, so switching JavaScript ⇄ Python swaps the starter code too.
// Switching language reloads an EXAMPLE, so leave edit mode first — otherwise the
// editor would show example code while Deploy still targeted the loaded verb (L4).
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
// conditional PUT …/code (update in place) instead of a POST /v1/modules
// (create). `null` in create mode. wasm verbs are never editable as text.
let editing = null;

// Toggle the author panel between create and edit modes.
function enterEditMode(info) {
  editing = info;
  $("d-deploy").textContent = info ? "Update verb" : "Deploy";
  $("d-new").style.display = info ? "" : "none";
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
  try { m = await api("GET", "/v1/" + encPath(route) + "/meta"); }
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
  if (lang === "application/wasm") {
    enterEditMode(null);
    status.innerHTML =
      `<span class="dim">${esc(route)} is a binary (wasm) verb — not editable as text; invoke it above</span>`;
    return;
  }
  $("d-route").value = route;
  setSelect("d-kind", meta.kind || "function");
  setSelect("d-lang", lang);
  $("src-label").textContent = "source (" + srcLabel(lang) + ")";
  let c;
  try { c = await api("GET", "/v1/" + encPath(route) + "/code", { headers: { accept: lang } }); }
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
// /v1/modules; the host stores the source and interprets it server-side via the
// shared runner (ADR-0024) — no client-side compile. In EDIT mode it PUTs to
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
    const r = await api("PUT", "/v1/" + encPath(editing.route) + "/code", {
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
  const q = `/v1/modules?verb=${encodeURIComponent(route)}&kind=${kind}&lang=${encodeURIComponent(lang)}`;
  const r = await api("POST", q, {
    headers: { "content-type": lang },
    body: $("code").value,
  });
  out.innerHTML = fmtResponse(r);
  // If the example declares data properties, set them right after deploy.
  if (r.status === 201 && loadedProps) {
    status.textContent = "declaring data properties…";
    const path = "/v1/" + route.replace(/\{/g, "%7B").replace(/\}/g, "%7D") + "/props";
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
// `props` (optional) is a data-property declaration (ADR-0020) deployed via a
// PUT to …/props right after the source is POSTed (the host interprets the JS
// server-side — there is no client-side compile).
// Each example has a source file per language; `loadExample` picks the file for
// the currently-selected language so the starter code matches the picker.
const EXAMPLES = {
  hello: { files: { "text/javascript": "hello.js", "text/x-python": "hello.py" }, route: "hello:greet", kind: "function", invokeRoute: "hello:greet", method: "GET", body: "Ada" },
  whoami: { files: { "text/javascript": "whoami.js", "text/x-python": "whoami.py" }, route: "whoami:me", kind: "function", invokeRoute: "whoami:me", method: "GET", body: "", note: "caller identity is ambient (no grant) — with no auth configured you'll see anonymous; send a bearer token and the subject/roles fill in" },
  counter: { files: { "text/javascript": "counter.js", "text/x-python": "counter.py" }, route: "counters/{id}:increment", kind: "action", invokeRoute: "counters/1:increment", method: "POST", body: "" },
  global: {
    files: { "text/javascript": "counter.js", "text/x-python": "counter.py" }, route: "pages/{id}:hit", kind: "action",
    invokeRoute: "pages/home:hit", method: "POST", body: "",
    props: '[{"name":"count","scope":"shared"}]',
  },
};

// The data-property declaration for the currently-loaded example (or null).
let loadedProps = null;
// Which example is loaded, so a language switch can reload it in the new language.
let currentExample = "hello";

async function loadExample(name) {
  const ex = EXAMPLES[name];
  if (!ex) return;
  currentExample = name;
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
  const file = ex.files[lang] || ex.files["text/javascript"];
  $("code").value = "loading…";
  const r = await fetch(base() + "/examples/" + file);
  $("code").value = await r.text();
  $("d-route").value = ex.route;
  setSelect("d-kind", ex.kind);
  $("i-route").value = ex.invokeRoute;
  setSelect("i-method", ex.method);
  $("i-body").value = ex.body;
  loadedProps = ex.props || null;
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
  const r = await api(method, "/v1/" + route, opts);
  out.innerHTML = fmtResponse(r);
}

async function quick(cmd) {
  const out = $("q-out");
  out.textContent = `POST /v1/demo:run  «${cmd}»…`;
  const r = await api("POST", "/v1/demo:run", { body: cmd });
  out.innerHTML = `<span class="hint">demo:run «${esc(cmd)}»</span>\n` + fmtResponse(r);
}

// ---- objects (the data plane / noun) -----------------------------------------

// Read & validate the object-path field; show a hint and return null if empty.
function objPath(out) {
  const p = $("o-path").value.trim().replace(/^\//, "");
  if (!p) { out.innerHTML = `<span class="bad">enter an object path</span>`; return null; }
  return p;
}

// Read an object's stored data (GET /v1/<obj>) into the JSON editor.
async function objectGet() {
  const out = $("o-out");
  const path = objPath(out);
  if (!path) return;
  out.textContent = "fetching…";
  let r;
  try { r = await api("GET", "/v1/" + encPath(path)); }
  catch (e) { out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`; return; }
  out.innerHTML = fmtResponse(r);
  if (r.status === 200) {
    try { $("o-body").value = JSON.stringify(JSON.parse(r.text), null, 2); } catch (_) { /* keep raw */ }
  } else if (r.status === 404) {
    $("o-body").value = "{\n  \n}";
  }
}

// Save the JSON editor to an object (PUT /v1/<obj>). Validates locally that it's
// a JSON object of string values — the v1 property model — before sending, so
// mistakes get a friendly message instead of a 400 round-trip.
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
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    out.innerHTML = `<span class="bad">body must be a JSON object</span>`;
    return;
  }
  const bad = Object.entries(parsed).find(([, v]) => typeof v !== "string");
  if (bad) {
    out.innerHTML = `<span class="bad">property "${esc(bad[0])}" must be a string value (v1 model)</span>`;
    return;
  }
  out.textContent = "saving…";
  let r;
  try {
    r = await api("PUT", "/v1/" + encPath(path), {
      headers: { "content-type": "application/json" },
      body: JSON.stringify(parsed),
    });
  } catch (e) {
    out.innerHTML = `<span class="bad">request failed: ${esc(e.message)}</span>`;
    return;
  }
  out.innerHTML = fmtResponse(r);
  if (r.status === 204) listObjects();
}

// Populate the object browser from GET /v1 (the object-listing feature). Hidden
// when the host doesn't advertise it (checked by the caller in refresh()).
async function listObjects() {
  const wrap = $("o-browser-wrap");
  let r;
  try { r = await api("GET", "/v1"); }
  catch (_) { if (wrap) wrap.style.display = "none"; return; }
  if (r.status !== 200) { if (wrap) wrap.style.display = "none"; return; }
  let doc;
  try { doc = JSON.parse(r.text); } catch (_) { return; }
  const objs = doc.objects || [];
  $("o-list").innerHTML = objs.length
    ? objs.map((o) =>
        // data- attribute + delegated listener, never an inline onclick, so a
        // path containing quotes can't break out into executable JS (SEC-F1).
        `<tr data-path="${esc(o.path)}" title="load this object">` +
        `<td>${esc(o.path)}</td><td class="dim">${esc(String(o.properties))}</td></tr>`).join("")
    : `<tr><td colspan="2" class="dim">no objects stored yet</td></tr>`;
  if (wrap) wrap.style.display = "";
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

window.addEventListener("DOMContentLoaded", () => {
  initSelects();
  // Delegated row clicks. The clicked row's value lives in a data- attribute and
  // is read via `dataset` (a plain string, never re-parsed as JS), so a verb
  // route or object path containing quotes cannot break out and execute. The
  // tbodies are stable across re-renders, so one listener each suffices (SEC-F1).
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
  refresh();
  // Prefill the editor (only on the playground page). A `#counter` / `#hello`
  // hash (e.g. from the demos page) selects which example to load.
  if ($("code")) {
    const want = location.hash.replace(/^#/, "");
    loadExample(EXAMPLES[want] ? want : "hello");
  }
});
