// REST/ACT playground — a thin client over the host's HTTP API.
"use strict";

const $ = (id) => document.getElementById(id);
const base = () => $("base").value.trim().replace(/\/$/, "");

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

function esc(s) {
  return String(s).replace(/[&<>]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;" }[c]));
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
      return `<tr><td>${esc(e.route || d.name || "")}</td>` +
        `<td><span class="chip ${esc(d.kind)}">${esc(d.kind || "")}</span></td>` +
        `<td>${esc(d.binding || "")}</td>` +
        `<td class="dim">${esc(srcLabel(d.sourceMediaType))}</td></tr>`;
    }).join("");
    $("verbs").innerHTML = rows || `<tr><td colspan="4" class="dim">no verbs deployed yet</td></tr>`;
    applyLangs(s.acceptedSourceLanguages);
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
function onLangChange() {
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
  const lbl = $("src-label");
  if (lbl) lbl.textContent = "source (" + srcLabel(lang) + ")";
  loadExample(currentExample);
}

// ---- deploy ------------------------------------------------------------------

// Deploy the editor's JavaScript to the host as the verb's SOURCE. The host
// stores it and interprets it server-side via the shared QuickJS runner
// (ADR-0024) — there is no client-side compile step.
async function authorAndDeploy() {
  const out = $("d-out");
  const status = $("d-status");
  const route = $("d-route").value.trim();
  const kind = $("d-kind").dataset.value;
  out.textContent = "";
  status.textContent = "deploying…";
  const lang = ($("d-lang") && $("d-lang").dataset.value) || "text/javascript";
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
  refresh();
  // Prefill the editor (only on the playground page). A `#counter` / `#hello`
  // hash (e.g. from the demos page) selects which example to load.
  if ($("code")) {
    const want = location.hash.replace(/^#/, "");
    loadExample(EXAMPLES[want] ? want : "hello");
  }
});
