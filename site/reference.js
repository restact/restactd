// REST:ACT reference page — the "live" parts: the running host's discovery
// document, a conformance self-check derived from it, and the WIT
// contract rendered inline. Same-origin fetches only (the site is served by the
// host), so no base-URL field is needed.
"use strict";

const $ = (id) => document.getElementById(id);

// Escapes quotes too, so a value placed in an attribute cannot break out of it.
function esc(s) {
  return String(s).replace(
    /[&<>"']/g,
    (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]),
  );
}

// Optional features the conformance suite gates on, paired with a human label.
// Keys match the discovery document's `service.features` vocabulary.
const OPTIONAL_FEATURES = [
  ["composition", "composition"],
  ["code-management", "code management"],
  ["conditional-requests", "conditional requests"],
  ["async-operations", "async operations"],
  ["data-properties", "data properties"],
  ["object-data-access", "object data access"],
  ["data-plane", "data plane"],
  ["query-input", "query input"],
  // Data-plane enablers for building applications.
  ["object-listing", "object listing"],
  ["object-query", "object query (filter/read_mask)"],
  ["binary-values", "binary values"],
  ["object-binary", "binary verb capability"],
  // Object/verb coupling, policy, and accessor dispatch.
  ["object-binding", "object binding"],
  ["object-policy", "object policy"],
  ["active-properties", "accessor dispatch"],
  // Identity, execution, and the scripting tiers.
  ["caller-identity", "caller identity"],
  ["runs-as-owner", "runs-as-owner"],
  ["source-languages", "source languages (JS/Python)"],
  // Eventing, lifecycle, scheduling.
  ["event-subscriptions", "event subscriptions"],
  ["lifecycle-hooks", "lifecycle hooks"],
  ["schedules", "schedules"],
];

// Known optional surfaces the reference host does not advertise by default — the
// suite SKIPs these here and exercises them against a server that does advertise
// them (atomic-invocation is opt-in via RESTACT_CONSISTENCY; transactional is
// deferred).
const NOT_YET = [
  "atomic-invocation",
  "transactional",
];

function setDot(live) {
  const d = $("conn-dot");
  if (d) d.className = "dot " + (live ? "live" : "dead");
}

// Short label for a source media type, for the discovery table.
function srcLabel(mt) {
  if (!mt) return "";
  if (mt === "text/javascript") return "JavaScript";
  if (mt === "application/wasm") return "wasm";
  return mt;
}

// Fetch the live discovery document, render the service descriptor + verb table,
// then drive the conformance self-check from the advertised feature set.
async function loadDiscovery() {
  try {
    const resp = await fetch("/.well-known/restact");
    if (!resp.ok) {
      setDot(false);
      $("conn").innerHTML = `<span class="bad">discovery ${resp.status}</span>`;
      return renderSelfCheck(null);
    }
    const doc = await resp.json();
    const s = doc.service || {};
    const features = s.features || [];
    $("service").innerHTML =
      `version <b>${esc(s.version || "?")}</b> · consistency <b>${esc(s.consistency || "?")}</b>` +
      ` · features: ${features.map((f) => `<span class="tag">${esc(f)}</span>`).join(" ")}`;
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
    renderSelfCheck(features);
  } catch (e) {
    setDot(false);
    $("conn").innerHTML = `<span class="bad">unreachable — is the host running?</span>`;
    renderSelfCheck(null);
  }
}

// Render the conformance self-check: which optional checks run against this host.
// `features` is the advertised list, or null when discovery was unreachable.
function renderSelfCheck(features) {
  const advertised = new Set(features || []);
  $("conf-optional").innerHTML = OPTIONAL_FEATURES.map(([key, label]) => {
    const on = advertised.has(key);
    return `<span class="pill${on ? " done" : ""}">${esc(label)}</span>`;
  }).join("");
  // Anything advertised that we don't have a label for, surface it too.
  const extra = (features || []).filter((f) => !OPTIONAL_FEATURES.some(([k]) => k === f));
  if (extra.length) {
    $("conf-optional").innerHTML += extra
      .map((f) => `<span class="pill done">${esc(f)}</span>`).join("");
  }
  $("conf-skipped").innerHTML = NOT_YET
    .filter((f) => !advertised.has(f))
    .map((f) => `<span class="pill">${esc(f)}</span>`).join("");
}

// ---- WIT contract, rendered inline from the source --------------------

const WIT_KEYWORDS = /\b(package|world|interface|import|export|use|type|record|variant|enum|flags|resource|func|static|constructor|include|as)\b/g;
const WIT_TYPES = /\b(result|option|list|tuple|stream|future|string|bool|char|u8|u16|u32|u64|s8|s16|s32|s64|f32|f64)\b/g;

// Lightweight, XSS-safe WIT highlighter: escape first, then wrap known tokens.
// Comments are split off per line so a `//` inside code is handled correctly.
function highlightWit(src) {
  return src.split("\n").map((line) => {
    let code = line, comment = "";
    const ci = line.indexOf("//");
    if (ci >= 0) { code = line.slice(0, ci); comment = line.slice(ci); }
    let h = esc(code)
      .replace(WIT_KEYWORDS, '<span class="k">$1</span>')
      .replace(WIT_TYPES, '<span class="t">$1</span>');
    if (comment) h += `<span class="c">${esc(comment)}</span>`;
    return h;
  }).join("\n");
}

async function loadWit() {
  const el = $("wit-src");
  // The whole package the host binds: the worlds, their interfaces, then each capability.
  const parts = await Promise.all(
    ["world", "types", "host", "compose", "object", "identity", "event", "llm"].map((n) => `/wit/${n}.wit`).map((u) =>
      fetch(u).then((r) => (r.ok ? r.text() : "")).catch(() => "")),
  );
  const src = parts.filter(Boolean).join("\n\n");
  if (src) {
    el.innerHTML = highlightWit(src);
  } else {
    el.textContent = "could not load the WIT contract — see ../wit/";
  }
}

// Copy buttons: data-copy="<id>" copies that element's text to the clipboard.
function initCopy() {
  document.addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-copy]");
    if (!btn) return;
    const src = $(btn.dataset.copy);
    if (!src) return;
    try {
      await navigator.clipboard.writeText(src.textContent);
      const was = btn.textContent;
      btn.textContent = "copied ✓";
      setTimeout(() => { btn.textContent = was; }, 1400);
    } catch (_) { /* clipboard blocked — no-op */ }
  });
}

window.addEventListener("DOMContentLoaded", () => {
  initCopy();
  loadDiscovery();
  loadWit();
});
