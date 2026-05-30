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
  if (mt === "text/x-assemblyscript") return "AssemblyScript";
  if (mt === "application/wasm") return "wasm";
  return mt;
}

// ---- in-browser AssemblyScript compilation -----------------------------------

let _ascPromise = null;
// Lazily load the AssemblyScript compiler. web.js (in the page head) installed
// an import map, so the bare specifier `assemblyscript/asc` resolves to the
// bundled compiler; binaryen loads on demand. ~multi-MB, hence lazy + cached.
function loadAsc() {
  if (!_ascPromise) {
    _ascPromise = import("assemblyscript/asc").then((m) => m.default || m);
  }
  return _ascPromise;
}

let _prelude = null;
async function preludeSource() {
  if (_prelude == null) {
    const r = await fetch(base() + "/examples/act.ts");
    _prelude = await r.text();
  }
  return _prelude;
}

// Compile an AssemblyScript snippet (which imports "./act") to a wasm module.
// Returns a Uint8Array, or throws with the compiler diagnostics.
async function compileAS(userSource, onStage) {
  if (onStage) onStage("loading compiler…");
  const asc = await loadAsc();
  const prelude = await preludeSource();
  const sources = { "input.ts": userSource, "act.ts": prelude };
  let wasm = null;
  if (onStage) onStage("compiling…");
  const { error, stderr } = await asc.main(
    // -O3, no-GC stub runtime, drop the `env.abort` import (only `restact` remains).
    ["input.ts", "--outFile", "output.wasm", "-O3", "--runtime", "stub", "--use", "abort="],
    {
      readFile: (name) => {
        let key = name.startsWith("./") ? name.slice(2) : name;
        if (sources[key] != null) return sources[key];
        if (sources[key + ".ts"] != null) return sources[key + ".ts"];
        return null; // not ours → AS resolves its own stdlib internally
      },
      writeFile: (name, contents) => { if (name.endsWith(".wasm")) wasm = contents; },
      listFiles: () => [],
    }
  );
  if (error) {
    const msg = (stderr && stderr.toString && stderr.toString()) || String(error);
    throw new Error(msg);
  }
  if (!wasm) throw new Error("compiler produced no wasm output");
  return wasm;
}

// Compile the editor's source in the browser, then deploy the wasm to the host.
async function authorAndDeploy() {
  const out = $("d-out");
  const status = $("d-status");
  const route = $("d-route").value.trim();
  const kind = $("d-kind").dataset.value;
  out.textContent = "";
  const setStatus = (t) => { status.textContent = t; };
  let wasm;
  try {
    wasm = await compileAS($("code").value, setStatus);
  } catch (e) {
    setStatus("");
    out.innerHTML = `<span class="bad">compile failed</span>\n` + esc(String(e.message || e));
    return;
  }
  setStatus(`deploying… (${wasm.byteLength.toLocaleString()} bytes of wasm)`);
  const q = `/v1/modules?verb=${encodeURIComponent(route)}&kind=${kind}&lang=text/x-assemblyscript`;
  const r = await api("POST", q, {
    headers: { "content-type": "application/wasm" },
    body: wasm,
  });
  out.innerHTML = fmtResponse(r);
  // If the example declares data properties, set them right after deploy.
  if (r.status === 201 && loadedProps) {
    setStatus("declaring data properties…");
    const path = "/v1/" + route.replace(/\{/g, "%7B").replace(/\}/g, "%7D") + "/props";
    const pr = await api("PUT", path, {
      headers: { "content-type": "application/json" },
      body: loadedProps,
    });
    const ok = pr.status === 204;
    out.innerHTML +=
      `\n<span class="${ok ? "ok" : "bad"}">props ${pr.status}</span> ` + esc(loadedProps);
  }
  setStatus("");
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
// PUT to …/props right after the wasm.
const EXAMPLES = {
  hello: { file: "hello.ts", route: "hello:greet", kind: "function", invokeRoute: "hello:greet", method: "GET", body: "Ada" },
  counter: { file: "counter.ts", route: "counters/{id}:increment", kind: "action", invokeRoute: "counters/1:increment", method: "POST", body: "" },
  global: {
    file: "counter.ts", route: "pages/{id}:hit", kind: "action",
    invokeRoute: "pages/home:hit", method: "POST", body: "",
    props: '[{"name":"count","scope":"shared"}]',
  },
};

// The data-property declaration for the currently-loaded example (or null).
let loadedProps = null;

async function loadExample(name) {
  const ex = EXAMPLES[name];
  if (!ex) return;
  $("code").value = "loading…";
  const r = await fetch(base() + "/examples/" + ex.file);
  $("code").value = await r.text();
  $("d-route").value = ex.route;
  setSelect("d-kind", ex.kind);
  $("i-route").value = ex.invokeRoute;
  setSelect("i-method", ex.method);
  $("i-body").value = ex.body;
  loadedProps = ex.props || null;
  $("d-out").textContent = "";
  $("d-status").textContent = loadedProps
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
