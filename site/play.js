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
        `<td>${esc(d.binding || "")}</td></tr>`;
    }).join("");
    $("verbs").innerHTML = rows || `<tr><td colspan="3" class="dim">no verbs deployed yet</td></tr>`;
    setDot(true);
    $("conn").innerHTML = `<span class="ok">connected</span>`;
  } catch (e) {
    setDot(false);
    $("conn").innerHTML = `<span class="bad">unreachable — is the host running?</span>`;
  }
}

async function deploy() {
  const out = $("d-out");
  const file = $("d-file").files[0];
  if (!file) { out.innerHTML = `<span class="bad">choose a .wasm file first</span>`; return; }
  const route = encodeURIComponent($("d-route").value.trim());
  const kind = $("d-kind").value;
  const calls = $("d-calls").value.trim();
  let q = `/v1/modules?verb=${route}&kind=${kind}`;
  if (calls) q += `&calls=${encodeURIComponent(calls)}`;
  out.textContent = "deploying…";
  const bytes = await file.arrayBuffer();
  const r = await api("POST", q, { headers: { "content-type": "application/wasm" }, body: bytes });
  out.innerHTML = fmtResponse(r);
  if (r.status === 201) refresh();
}

async function invoke() {
  const out = $("i-out");
  const method = $("i-method").value;
  const route = $("i-route").value.trim().replace(/^\//, "");
  const opts = {};
  if (method === "POST") { opts.body = $("i-body").value; }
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

window.addEventListener("DOMContentLoaded", refresh);
