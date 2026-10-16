"use strict";
/*
 * tabularasa — a GENERIC REST:ACT client for presentation verbs (ADR-0056).
 *
 * This app knows nothing about books, or any domain. On boot it fetches the discovery
 * document, finds every *view verb* (role == "view", i.e. a function that produces
 * `application/vnd.restact.ui+json`), builds its navigation from the untemplated ones, and
 * renders whatever UI documents those verbs return — against the fixed component catalog
 * implemented in `renderNode()` below. The catalog is the trust boundary: every string is
 * rendered as text (never markup), every verb route is pattern-checked, and an unknown node
 * type renders an inert placeholder. So an untrusted uploaded verb can shape this UI but can
 * never inject markup, script, or navigation the client did not sanction.
 *
 * Deploy a new view verb (or add a field to one) with a single POST /v1/modules and it shows
 * up here on the next load — with zero changes to this file. That is the whole point.
 */

var UI_MEDIA_TYPE = "application/vnd.restact.ui+json";
// A verb route is `<object-path>:<verbName>`, object path segments may include `{id}`
// templates in discovery. We only ever append a route to `/v1/`, but validate it anyway so a
// hostile view can't smuggle a path that escapes the data plane.
var ROUTE_RE = /^[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*$/;

// ---------------------------------------------------------------- session (optional auth)
// The MVP demo runs anonymous-open, so no token is required. If one was stashed (a future
// auth layer), attach it. Kept minimal on purpose.
var TOKEN = null;
try { TOKEN = localStorage.getItem("tabularasa.token"); } catch (e) { TOKEN = null; }

// ---------------------------------------------------------------- tiny DOM builder
// h("div", {class:"x", onclick:fn}, child, child…). Strings become TEXT nodes (auto-escaped);
// there is deliberately no `innerHTML` path, so verb-supplied strings can never be markup.
function h(tag, attrs) {
  var el = document.createElement(tag);
  if (attrs) {
    for (var k in attrs) {
      if (!Object.prototype.hasOwnProperty.call(attrs, k)) continue;
      var v = attrs[k];
      if (v == null) continue;
      if (k === "class") el.className = v;
      else if (k.slice(0, 2) === "on" && typeof v === "function") el.addEventListener(k.slice(2), v);
      else el.setAttribute(k, v);
    }
  }
  for (var i = 2; i < arguments.length; i++) {
    var c = arguments[i];
    if (c == null || c === false) continue;
    if (Array.isArray(c)) { for (var j = 0; j < c.length; j++) if (c[j] != null) el.appendChild(node(c[j])); }
    else el.appendChild(node(c));
  }
  return el;
}
function node(c) { return (c instanceof Node) ? c : document.createTextNode(String(c)); }

// ---------------------------------------------------------------- toasts
function toast(msg, kind) {
  var box = document.getElementById("toasts");
  var t = h("div", { class: "toast " + (kind || "info") }, String(msg));
  box.appendChild(t);
  setTimeout(function () { t.classList.add("go"); }, 3200);
  setTimeout(function () { if (t.parentNode) t.parentNode.removeChild(t); }, 3600);
}

// ---------------------------------------------------------------- API
// One fetch wrapper: attaches a bearer if present, times out, and normalizes errors.
function api(path, opts) {
  opts = opts || {};
  var headers = opts.headers || {};
  if (TOKEN) headers["authorization"] = "Bearer " + TOKEN;
  var body = opts.body;
  if (body != null && typeof body !== "string") { headers["content-type"] = "application/json"; body = JSON.stringify(body); }
  var ctl = new AbortController();
  var timer = setTimeout(function () { ctl.abort(); }, opts.timeoutMs || 20000);
  return fetch(path, { method: opts.method || "GET", headers: headers, body: body, cache: "no-store", signal: ctl.signal })
    .then(function (res) {
      clearTimeout(timer);
      var ct = res.headers.get("content-type") || "";
      return res.text().then(function (txt) {
        var data = txt;
        if (ct.indexOf("json") >= 0 && txt) { try { data = JSON.parse(txt); } catch (e) { /* leave as text */ } }
        if (!res.ok) {
          var detail = (data && data.detail) || (data && data.title) || txt || ("HTTP " + res.status);
          throw new Error(detail);
        }
        return { data: data, contentType: ct, status: res.status };
      });
    })
    .catch(function (e) { clearTimeout(timer); throw e; });
}

// Invoke a view verb (GET function) → its UI document (parsed JSON object).
function invokeView(route, input) {
  var q = "";
  if (input && Object.keys(input).length) q = "?input=" + encodeURIComponent(JSON.stringify(input));
  return api("/v1/" + route + q).then(function (r) {
    var doc = r.data;
    if (typeof doc === "string") { try { doc = JSON.parse(doc); } catch (e) { doc = { type: "text", value: doc }; } }
    return doc;
  });
}

// Invoke an action verb (POST) with a JSON input body.
function invokeAction(route, input) {
  return api("/v1/" + route, { method: "POST", body: input || {} }).then(function (r) { return r.data; });
}

// ---------------------------------------------------------------- discovery → nav
var STATE = { nav: [], serviceOk: false };
var LAST_NAV_SIG = null;   // signature of the current nav set (routes+labels), for live-update diffing

function humanize(verbName) {
  var s = verbName.replace(/View$/, "");
  s = s.replace(/([a-z0-9])([A-Z])/g, "$1 $2");     // camelCase → spaced
  s = s.charAt(0).toUpperCase() + s.slice(1);
  return s.trim() || verbName;
}

// Derive the top-level navigation from a discovery document: untemplated view verbs become
// tabs; templated ones (library/book/{id}:detailView) are reached by drill-down links.
function computeNav(disc) {
  var verbs = (disc && disc.verbs) || [];
  var nav = [];
  for (var i = 0; i < verbs.length; i++) {
    var entry = verbs[i];
    var route = entry.route;
    var vi = entry.verb || {};
    var isView = vi.role === "view" || vi.produces === UI_MEDIA_TYPE;
    if (!isView) continue;
    if (!route || !ROUTE_RE.test(route)) continue;
    if (route.indexOf("{") >= 0) continue;
    nav.push({ route: route, label: humanize(vi.name || route) });
  }
  nav.sort(function (a, b) {                          // Home first, then alphabetical
    var ah = /^home/i.test(a.label) ? 0 : 1, bh = /^home/i.test(b.label) ? 0 : 1;
    if (ah !== bh) return ah - bh;
    return a.label < b.label ? -1 : a.label > b.label ? 1 : 0;
  });
  return nav;
}
function navSig(nav) { return nav.map(function (v) { return v.route + "|" + v.label; }).join(","); }

function applyDiscovery(disc) {
  var features = (disc.service && disc.service.features) || [];
  STATE.serviceOk = features.indexOf("presentation-verbs") >= 0;
  STATE.nav = computeNav(disc);
  LAST_NAV_SIG = navSig(STATE.nav);
}

function loadDiscovery() {
  return api("/.well-known/restact").then(function (r) { applyDiscovery(r.data); return STATE.nav; });
}

// ---------------------------------------------------------------- catalog renderer
// Each catalog node -> DOM. Strings go through h() as text nodes, so nothing a verb returns
// can be markup. Unknown types render an inert placeholder.
function renderNode(n) {
  if (n == null) return null;
  if (typeof n === "string") return h("p", { class: "t-body" }, n);
  if (Array.isArray(n)) return h("div", null, n.map(renderNode));
  switch (n.type) {
    case "page":
      return h("div", { class: "page" },
        n.title ? h("h1", { class: "page-title" }, n.title) : null,
        (n.blocks || []).map(renderNode));
    case "section":
      return h("section", { class: "section" },
        n.title ? h("h2", { class: "section-title" }, n.title) : null,
        (n.blocks || []).map(renderNode));
    case "grid": {
      var gi = n.items || [];
      var allStat = gi.length > 0 && gi.every(function (x) { return x && x.type === "stat"; });
      return h("div", { class: "grid" + (allStat ? " grid-stats" : "") }, gi.map(renderNode));
    }
    case "list":
      return h("div", { class: "list" }, (n.items || []).map(renderNode));
    case "card":
      return renderCard(n);
    case "fieldList":
      return renderFieldList(n.fields || []);
    case "field":
      return renderFieldList([n]);
    case "table":
      return renderTable(n);
    case "text":
      return h("p", { class: "t-" + (n.style || "body") }, String(n.value == null ? "" : n.value));
    case "badge":
      return h("span", { class: "badge" }, String(n.label == null ? "" : n.label));
    case "link":
      return renderLink(n);
    case "action":
      return renderAction(n);
    case "form":
      return renderForm(n);
    case "stat":
      return renderStat(n);
    case "barChart":
      return renderBarChart(n);
    case "columns":
      return renderColumns(n);
    case "divider":
      return h("div", { class: "divider" + (n.label ? " labeled" : "") },
        n.label ? h("span", { class: "divider-label" }, String(n.label)) : null);
    case "callout":
      return renderCallout(n);
    default:
      return h("div", { class: "unknown" }, "unsupported component: " + String(n.type));
  }
}

function renderStat(n) {
  return h("div", { class: "stat" },
    h("div", { class: "stat-value" }, String(n.value == null ? "—" : n.value)),
    h("div", { class: "stat-label" }, String(n.label == null ? "" : n.label)),
    n.hint ? h("div", { class: "stat-hint" }, String(n.hint)) : null);
}

// The signature component: a horizontal "collection shape" chart. Bars are leaf data
// ({label, value}), not catalog nodes. Values coerce to numbers; the fills grow on render
// (one deliberate motion, disabled under prefers-reduced-motion via CSS).
function renderBarChart(n) {
  var bars = Array.isArray(n.bars) ? n.bars : [];
  var max = 0;
  for (var i = 0; i < bars.length; i++) { var v = Number(bars[i] && bars[i].value) || 0; if (v > max) max = v; }
  var rows = bars.map(function (b) {
    var v = Number(b && b.value) || 0;
    var pct = max > 0 ? Math.max(2, Math.round((v / max) * 100)) : 0;
    var fill = h("span", { class: "bar-fill" });
    requestAnimationFrame(function () { fill.style.width = pct + "%"; });
    return h("div", { class: "bar-row" },
      h("div", { class: "bar-label" }, String(b && b.label == null ? "" : b.label)),
      h("div", { class: "bar-track" }, fill),
      h("div", { class: "bar-value" }, String(b && b.value == null ? "" : b.value) + (n.unit ? " " + n.unit : "")));
  });
  return h("div", { class: "barchart" },
    n.title ? h("div", { class: "block-title" }, n.title) : null,
    h("div", { class: "bars" }, rows));
}

function renderColumns(n) {
  var of = Array.isArray(n.of) ? n.of : [];
  return h("div", { class: "columns", "data-cols": String(of.length || 1) },
    of.map(function (col) { return h("div", { class: "col" }, (Array.isArray(col) ? col : [col]).map(renderNode)); }));
}

function renderCallout(n) {
  var style = (n.style === "hero" || n.style === "warn" || n.style === "ok") ? n.style : "info";
  return h("div", { class: "callout callout-" + style },
    n.title ? h("div", { class: "callout-title" }, String(n.title)) : null,
    h("div", { class: "callout-body" }, String(n.value == null ? "" : n.value)));
}

function renderCard(n) {
  var kids = [];
  if (n.title) kids.push(h("h3", { class: "card-title" }, n.title));
  if (n.subtitle) kids.push(h("div", { class: "card-sub" }, n.subtitle));
  if (Array.isArray(n.badges) && n.badges.length)
    kids.push(h("div", { class: "badges" }, n.badges.map(function (b) { return h("span", { class: "badge" }, String(b)); })));
  if (Array.isArray(n.fields) && n.fields.length) kids.push(renderFieldList(n.fields));
  if (Array.isArray(n.actions) && n.actions.length)
    kids.push(h("div", { class: "card-actions" }, n.actions.map(renderNode)));
  var card = h("div", { class: "card" + (n.link ? " card-link" : "") }, kids);
  if (n.link && n.link.view && ROUTE_RE.test(n.link.view)) {
    card.addEventListener("click", function () { go(n.link.view); });
    card.setAttribute("role", "button");
    card.setAttribute("tabindex", "0");
  }
  return card;
}

function renderFieldList(fields) {
  var dl = h("dl", { class: "fields" });
  for (var i = 0; i < fields.length; i++) {
    var f = fields[i] || {};
    dl.appendChild(h("dt", null, String(f.label == null ? "" : f.label)));
    dl.appendChild(h("dd", null, String(f.value == null ? "" : f.value)));
  }
  return dl;
}

function renderTable(n) {
  var cols = n.columns || [];
  var rows = n.rows || [];
  var thead = h("tr", null, cols.map(function (c) { return h("th", null, String(c)); }));
  var body = rows.map(function (r) {
    return h("tr", null, (r || []).map(function (cell) { return h("td", null, String(cell == null ? "" : cell)); }));
  });
  return h("div", { class: "table-wrap" }, h("table", { class: "table" }, h("thead", null, thead), h("tbody", null, body)));
}

function renderLink(n) {
  if (!n.view || !ROUTE_RE.test(n.view)) return h("span", { class: "t-muted" }, String(n.label || ""));
  return h("a", { class: "link", href: "#/view/" + encodeURIComponent(n.view), onclick: function (e) { e.preventDefault(); go(n.view); } }, String(n.label || n.view));
}

function renderAction(n) {
  if (!n.verb || !ROUTE_RE.test(n.verb)) return h("span", { class: "t-muted" }, String(n.label || ""));
  return h("button", {
    class: "btn",
    onclick: function () {
      var b = this;
      b.disabled = true;
      invokeAction(n.verb, n.input || {})
        .then(function () { toast((n.label || "Done") + " ✓", "ok"); rerender(); })
        .catch(function (e) { toast("Action failed: " + e.message, "err"); b.disabled = false; });
    }
  }, String(n.label || n.verb));
}

function renderForm(n) {
  var inputs = {};
  var fieldEls = (n.fields || []).map(function (f) {
    var input = h("input", { class: "in", name: f.name, placeholder: f.placeholder || "", value: f.value || "" });
    inputs[f.name] = input;
    return h("label", { class: "form-row" }, h("span", { class: "form-label" }, String(f.label || f.name)), input);
  });
  var submit = n.submit || {};
  var btn = h("button", { class: "btn primary", type: "submit" }, String(submit.label || "Submit"));
  var form = h("form", { class: "form" }, fieldEls, h("div", { class: "form-actions" }, btn));
  form.addEventListener("submit", function (e) {
    e.preventDefault();
    if (!submit.verb || !ROUTE_RE.test(submit.verb)) { toast("Form has no valid submit verb", "err"); return; }
    var payload = {};
    for (var k in inputs) if (Object.prototype.hasOwnProperty.call(inputs, k)) payload[k] = inputs[k].value;
    if (submit.extra) for (var e2 in submit.extra) if (Object.prototype.hasOwnProperty.call(submit.extra, e2)) payload[e2] = submit.extra[e2];
    btn.disabled = true;
    invokeAction(submit.verb, payload)
      .then(function () {
        toast("Saved ✓", "ok");
        // Return to the first nav view (typically Home) so the new data is visible.
        if (STATE.nav.length) go(STATE.nav[0].route); else rerender();
      })
      .catch(function (err) { toast("Save failed: " + err.message, "err"); btn.disabled = false; });
  });
  var wrap = h("div", { class: "page" });
  if (n.title) wrap.appendChild(h("h1", { class: "page-title" }, n.title));
  wrap.appendChild(form);
  return wrap;
}

// ---------------------------------------------------------------- router + shell
var CURRENT = null; // { route, input }

function go(route, input) {
  var hash = "#/view/" + encodeURIComponent(route);
  if (location.hash === hash && CURRENT && CURRENT.route === route) { renderRoute(); }
  else location.hash = hash;
}

function rerender() { if (CURRENT) renderView(CURRENT.route, CURRENT.input); }

function parseHash() {
  var m = location.hash.match(/^#\/view\/([^?]+)(?:\?(.*))?$/);
  if (!m) return null;
  var route = decodeURIComponent(m[1]);
  var input = {};
  if (m[2]) m[2].split("&").forEach(function (kv) {
    var p = kv.split("=");
    if (p[0]) input[decodeURIComponent(p[0])] = decodeURIComponent(p[1] || "");
  });
  return { route: route, input: input };
}

function shell(main) {
  var tabs = STATE.nav.map(function (v) {
    var active = CURRENT && CURRENT.route === v.route;
    return h("a", {
      class: "tab" + (active ? " active" : ""),
      href: "#/view/" + encodeURIComponent(v.route),
      onclick: function (e) { e.preventDefault(); go(v.route); }
    }, v.label);
  });
  var header = h("header", { class: "topbar" },
    h("div", { class: "brand" }, h("span", { class: "logo" }, "📚"), h("span", null, "tabularasa")),
    h("nav", { class: "tabs" }, tabs),
    h("div", { class: "spacer" }),
    h("div", { class: "hint", title: "This client renders server-authored UI from view verbs (no built-in app knowledge) and live-updates when views or data change — no reload." },
      h("span", { class: "live-dot", title: "live — polling discovery + the current view" }),
      STATE.serviceOk ? "live · presentation-verbs ✓" : "live · generic client"));
  var app = document.getElementById("app");
  app.replaceChildren(header, h("main", { class: "main" }, main));
}

function renderRoute() {
  var r = parseHash();
  if (!r) { if (STATE.nav.length) { go(STATE.nav[0].route); } else { shell(emptyState()); } return; }
  renderView(r.route, r.input);
}

function renderView(route, input) {
  CURRENT = { route: route, input: input || {} };
  LAST_DOC_SIG = null;
  if (!ROUTE_RE.test(route)) { shell(h("div", { class: "err-box" }, "Refusing to invoke an invalid verb route.")); return; }
  shell(h("div", { class: "loading" }, "Loading…"));
  invokeView(route, input)
    .then(function (doc) { LAST_DOC_SIG = JSON.stringify(doc); shell(renderNode(doc)); })
    .catch(function (e) {
      shell(h("div", { class: "err-box" },
        h("h2", null, "Could not render this view"),
        h("p", { class: "t-muted" }, String(e.message)),
        h("p", { class: "t-muted" }, "Route: " + route)));
    });
}

// ---------------------------------------------------------------- live update (no reload)
// The demo's whole point is that deploying a change makes it appear. So the client polls: it
// re-checks discovery (new/removed view tabs) and re-invokes the CURRENT view (data or
// verb-output changes), re-rendering ONLY when something actually changed — and never while
// the user is typing in a form. This covers both a newly deployed VIEW verb (a control-plane
// change, not a data-plane event) and ordinary data changes, with no host changes.
var LAST_DOC_SIG = null;
var POLLING = false;
var POLL_MS = 2500;

function isEditing() {
  var a = document.activeElement;
  return !!(a && (a.tagName === "INPUT" || a.tagName === "TEXTAREA" || a.tagName === "SELECT"));
}

function pollTick() {
  if (POLLING || document.hidden || STATE.nav == null) return;
  POLLING = true;
  var pDisc = api("/.well-known/restact").then(function (r) { return r.data; }).catch(function () { return null; });
  var pView = (CURRENT && !isEditing())
    ? invokeView(CURRENT.route, CURRENT.input).then(function (d) { return d; }).catch(function () { return null; })
    : Promise.resolve(null);
  Promise.all([pDisc, pView]).then(function (res) {
    var disc = res[0], doc = res[1];
    var navChanged = false, added = [];
    if (disc) {
      var nav = computeNav(disc);
      var sig = navSig(nav);
      if (sig !== LAST_NAV_SIG) {
        var old = {};
        STATE.nav.forEach(function (v) { old[v.route] = true; });
        added = nav.filter(function (v) { return !old[v.route]; });
        LAST_NAV_SIG = sig;
        STATE.nav = nav;
        var features = (disc.service && disc.service.features) || [];
        STATE.serviceOk = features.indexOf("presentation-verbs") >= 0;
        navChanged = true;
      }
    }
    var docChanged = doc != null && JSON.stringify(doc) !== LAST_DOC_SIG;
    if (!isEditing() && (navChanged || docChanged)) {
      if (doc != null) { LAST_DOC_SIG = JSON.stringify(doc); shell(renderNode(doc)); }
      else { renderRoute(); }   // nav changed with no current doc (empty/error state) — repaint
    }
    added.forEach(function (v) { toast("New view available: " + v.label, "ok"); });
  }).then(function () { POLLING = false; }, function () { POLLING = false; });
}

function emptyState() {
  return h("div", { class: "empty" },
    h("h1", null, "No views deployed yet"),
    h("p", { class: "t-muted" }, "This is a generic REST:ACT client. It renders view verbs it discovers from the server."),
    h("p", { class: "t-muted" }, "Seed the demo: run scripts/seed-library.sh, then reload."));
}

// ---------------------------------------------------------------- boot
function boot() {
  window.addEventListener("hashchange", renderRoute);
  // Live update: re-check discovery + the current view on an interval, and once immediately
  // whenever the tab regains focus (so switching back shows the latest without a reload).
  setInterval(pollTick, POLL_MS);
  document.addEventListener("visibilitychange", function () { if (!document.hidden) pollTick(); });
  shell(h("div", { class: "loading" }, "Discovering views…"));
  loadDiscovery()
    .then(function () { renderRoute(); })
    .catch(function (e) {
      shell(h("div", { class: "err-box" },
        h("h2", null, "Discovery failed"),
        h("p", { class: "t-muted" }, String(e.message)),
        h("p", { class: "t-muted" }, "Is the host running on this origin?")));
    });
}
boot();
