#!/usr/bin/env node
// gen-c4.mjs: derive a Structurizr DSL workspace for restactd from the repository: its directory layout,
// doc comments, subsystem notes and the module references that rust-deps.mjs counts.
// Node built-ins only, deterministic (sorted, no timestamps). See CONTRACT.md for the rules this encodes.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { scanCrate, libNameFromCargoToml } from './rust-deps.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, '../..');

const TOKENS = ['plate', 'element', 'element-line', 'focus', 'focus-line', 'person', 'person-line', 'external', 'external-line', 'ink', 'ink-soft', 'edge', 'edge-label'];
const camel = (n) => n.replace(/-(\w)/g, (_, c) => c.toUpperCase());

/** The diagram colours live in the theme (`--c4-*` custom properties with plain hex values); this reads
 *  them, so the site look has one source. Structurizr's mermaid export bakes colours into each node as
 *  inline styles, so the workspace `styles` block is the only lever. A missing token or file is an error. */
export function readPalette(themePath) {
  if (!themePath || !fs.existsSync(themePath)) throw new Error(`theme file missing: ${themePath}`);
  const css = fs.readFileSync(themePath, 'utf8');
  const out = {};
  for (const n of TOKENS) {
    const m = new RegExp(`--c4-${n}\\s*:\\s*(#[0-9a-fA-F]{6})\\s*;`).exec(css);
    if (!m) throw new Error(`${themePath}: token --c4-${n} missing or not a plain #rrggbb value`);
    out[camel(n)] = m[1].toLowerCase();
  }
  return out;
}

// Subsystem notes (docs/architecture/subsystems) in priority order (first listing a module wins) with their display names and view keys.
export const GROUPS = [
  { slug: 'http-surface', name: 'HTTP surface', key: 'HostHttpSurface' },
  { slug: 'restact-execution-engine', name: 'Execution engine', key: 'HostExecutionEngine' },
  { slug: 'capability-confinement', name: 'Capability confinement', key: 'HostCapabilityConfinement' },
  { slug: 'executor-backends', name: 'Executor backends', key: 'HostExecutorBackends' },
  { slug: 'discovery-gated-features', name: 'Discovery', key: 'HostDiscovery' },
];
const SUPPORT = { slug: null, name: 'Support', key: 'HostSupport' };

// Layout direction per view, chosen by exporting each view both ways and keeping the one with the
// smaller rendered width (the text is larger when the drawing is fitted to the page column) unless
// its height passes about 2.5 times its width. Top to bottom wins everywhere except Capability
// confinement, a shallow row top to bottom (2314 by 556) and a narrow column left to right.
// Containers is top to bottom too, but sync-content.mjs drops its restactd boundary box (see
// dropSystemBoundary there). These are Structurizr's keywords. Mermaid flips the direction inside the
// export's wrapper subgraph, so `tb` draws left to right and `lr` top to bottom.
const DEFAULT_LAYOUT = 'tb';
const VIEW_LAYOUT = { HostCapabilityConfinement: 'lr' };

const DESC_MAX = 160;
const COMP_DESC_MAX = 120;
// A group with more members than this is split into numbered views (HostSupport1, HostSupport2, ...).
const GROUP_VIEW_MAX = 12;

const exists = (p) => fs.existsSync(p);
const isDir = (p) => exists(p) && fs.statSync(p).isDirectory();
const read = (p) => fs.readFileSync(p, 'utf8');
// A double quote would survive into the Mermaid export and break it, so it becomes a single quote.
const q = (s) => `"${String(s).replace(/\\/g, '\\\\').replace(/"/g, "'")}"`;

function need(root, rel, dir = false) {
  const p = path.join(root, rel);
  if (!(dir ? isDir(p) : exists(p))) throw new Error(`required source missing: ${rel} (${p})`);
  return p;
}

function truncate(s, max) {
  if (s.length <= max) return s;
  const cut = s.slice(0, max - 1).replace(/\s+\S*$/, '');
  return `${cut || s.slice(0, max - 1)}…`;
}

function stripMarkdown(s) {
  return s
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/<[^>]+>/g, '')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/(?<![\w*])(\*\*|__|\*|_)(\S(?:.*?\S)?)\1(?![\w*])/g, '$2')
    .replace(/\s+/g, ' ')
    .trim();
}

/** Whole sentences up to the cap; a first sentence longer than the cap is cut at a word with an ellipsis. */
function sentenceCap(s, max) {
  let end = 0;
  for (const m of s.matchAll(/[.!?](?=\s|$)/g)) {
    if (ABBREV.test(s.slice(0, m.index + 1))) continue;
    if (m.index + 1 > max) break;
    end = m.index + 1;
  }
  return end ? s.slice(0, end) : truncate(s, max);
}

function readmeDescription(text) {
  let fence = false;
  for (const para of text.split(/\n\s*\n/)) {
    const lines = para.split('\n');
    if (lines.some((l) => /^\s*(```|~~~)/.test(l))) { fence = !fence; continue; }
    if (fence) continue;
    const first = lines[0].trim();
    if (!first || /^(#|>|-|\*|\||<|\d+\.)/.test(first)) continue;
    const s = stripMarkdown(lines.join(' '));
    if (s) return sentenceCap(scrubInternal(s), DESC_MAX);
  }
  return '';
}

function cargoInfo(text) {
  const pkg = /\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m.exec(text);
  const wt = /^wasmtime\s*=\s*(?:"([^"]+)"|\{[^}]*?version\s*=\s*"([^"]+)")/m.exec(text);
  return { version: pkg ? pkg[1] : '?', wasmtime: wt ? wt[1] || wt[2] : '?' };
}

// Internal references that mean nothing to a reader of the public site.
const REF = '(?:ADR-\\d+|restactd?#\\d+|#\\d+|spec/decisions/\\S*|\\bD\\d+(?:/D\\d+)*\\b|\\bM\\d+\\b(?: task \\d+)?|\\bT\\d+[a-z]?\\.\\d+(?:\\.\\d+)?|SEC-\\w+|(?:DESIGN|CLAUDE)\\.md|\\bPhase \\d+\\w*|\\b[Mm]ilestones?\\s+[A-Z0-9][\\w–-]*|amendment §\\d+|\\bspike\\b)';
// A parenthetical holding one of these (or project history) is dropped whole.
const IN_PAREN = `(?:${REF}|[Mm]ilestone|\\bPhase\\b)`;

/** Remove internal references and project history from a description. */
export function scrubInternal(text) {
  let t = text
    .replace(new RegExp(`\\s*\\([^()]*${IN_PAREN}[^()]*\\)`, 'g'), '')
    .replace(new RegExp(`,?\\s*(?:(?:see|per|cf\\.?)\\s+)?${REF}(?:\\s*(?:,|and|&)\\s*${REF})*`, 'g'), '')
    .replace(/\(\s*\)/g, '')
    .replace(/\s+([.,;:])/g, '$1');
  for (let i = t.lastIndexOf('('); (t.match(/\(/g) ?? []).length > (t.match(/\)/g) ?? []).length && i >= 0; i = t.lastIndexOf('(')) {
    t = t.slice(0, i);
  }
  while ((t.match(/\)/g) ?? []).length > (t.match(/\(/g) ?? []).length) t = t.replace(/\)(?![\s\S]*\))/, '');
  t = t
    .replace(/^[\s—–:,;.\-]+/, '')
    .replace(/[\s,;:(—–-]+$/, (m) => (/\.$/.test(m) ? m : ''))
    .replace(/\s{2,}/g, ' ')
    .replace(/,\s*\./g, '.')
    .trim();
  return t.charAt(0).toUpperCase() + t.slice(1);
}

const ABBREV = /(?:e\.g|i\.e|vs|etc|cf|approx)\.$/i;

/** First sentence of the first `//!` paragraph, wrapped lines joined. */
function firstDocSentence(file) {
  if (!file || !exists(file)) return '';
  const para = [];
  for (const l of read(file).split('\n')) {
    const m = /^\s*\/\/!\s?(.*)$/.exec(l);
    if (!m) { if (l.trim()) break; if (para.length) break; continue; }
    if (!m[1].trim()) { if (para.length) break; continue; }
    para.push(m[1].trim());
  }
  const text = stripMarkdown(para.join(' '));
  let end = text.length;
  for (const m of text.matchAll(/[.!?](?=\s|$)/g)) {
    if (!ABBREV.test(text.slice(0, m.index + 1))) { end = m.index + 1; break; }
  }
  return scrubInternal(truncate(text.slice(0, end), COMP_DESC_MAX));
}

function curated(root) {
  const f = path.join(root, 'docs-site/c4-descriptions.json');
  return exists(f) ? JSON.parse(read(f)) : {};
}

/** Modules the crate root (`lib.rs`, else `main.rs`) declares under `#[cfg(test)]`: test code, not architecture. */
function testOnlyModules(srcDir) {
  const root = ['lib.rs', 'main.rs'].map((f) => path.join(srcDir, f)).find(exists);
  const names = new Set();
  if (!root) return names;
  for (const m of read(root).matchAll(/#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/g)) names.add(m[1]);
  return names;
}

/** Modules of a crate's src dir: one per `*.rs` stem or subdirectory; tests/bin/`*_tests.rs` and `#[cfg(test)]` modules excluded. */
function modulesOf(srcDir, overrides = {}) {
  const mods = new Map(); // name -> { name, files:[], dir:bool }
  const add = (name) => mods.get(name) ?? mods.set(name, { name, file: null, dir: null }).get(name);
  const testOnly = testOnlyModules(srcDir);
  for (const e of fs.readdirSync(srcDir, { withFileTypes: true })) {
    if (e.isFile() && e.name.endsWith('.rs')) {
      const stem = e.name.slice(0, -3);
      if (stem.endsWith('_tests') || testOnly.has(stem)) continue;
      add(stem).file = path.join(srcDir, e.name);
    } else if (e.isDirectory()) {
      if (e.name === 'tests' || e.name === 'bin' || testOnly.has(e.name)) continue;
      add(e.name).dir = path.join(srcDir, e.name);
    }
  }
  const out = [...mods.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  for (const m of out) {
    const docFile = m.file ?? (m.dir && exists(path.join(m.dir, 'mod.rs')) ? path.join(m.dir, 'mod.rs') : null);
    m.desc = (overrides[m.name] !== undefined ? scrubInternal(truncate(overrides[m.name].replace(/\s+/g, ' ').trim(), COMP_DESC_MAX)) : null) ?? (firstDocSentence(docFile) || (m.file && m.dir ? firstDocSentence(path.join(m.dir, 'mod.rs')) : ''));
  }
  return out;
}

// Edge set from a crate scan (rust-deps.mjs): an arrow joins two different included modules when a non-test
// `use` links them or the references between them reach minWeight. With `minor`, an arrow below minWeight is
// tagged Minor (the overview hides it); otherwise every arrow is strong.
function edgesOf(pairs, names, minWeight, minor) {
  const used = new Set();
  return pairs
    .filter((p) => names.has(p.from) && names.has(p.to) && (p.declared || p.weight >= minWeight))
    .map((p) => ({ a: p.from, b: p.to, w: p.weight, label: 'uses', minor: minor && p.weight < minWeight, id: `r_${p.from}_${p.to}` }))
    .sort((x, y) => (x.id < y.id ? -1 : x.id > y.id ? 1 : x.a < y.a ? -1 : 1))
    .map((e) => {
      let id = e.id;
      for (let n = 2; used.has(id); n++) id = `${e.id}_${n}`;
      used.add(id);
      return { ...e, id };
    });
}

// A `tests` or `*_tests` segment at any depth is test code.
const isTestPath = (segs) => segs.some((s) => s === 'tests' || s.endsWith('_tests'));

// Host module for a path of segments: the crate root is `lib`; test files and binaries are no component.
function hostModule(segs) {
  if (!segs.length) return 'lib';
  return segs[0] === 'bin' || isTestPath(segs) ? null : segs[0];
}

// One scan of cli/src serves the client core (`core:<mod>`) and the bridge (`bridge:<mod>`, from `mcp::<mod>`).
function cliModule(segs) {
  if (!segs.length) return 'core:lib';
  if (segs[0] === 'bin' || isTestPath(segs)) return null;
  if (segs[0] === 'mcp') return segs.length > 1 ? `bridge:${segs[1]}` : 'bridge:mod';
  return `core:${segs[0]}`;
}

/** The `- path:` entries of a note's frontmatter `sources:` list; a `- path:` line elsewhere is body text. */
function frontmatterSources(text) {
  const fm = /^---\r?\n([\s\S]*?)\r?\n---/.exec(text);
  if (!fm) return [];
  const out = [];
  let inSources = false;
  for (const l of fm[1].split('\n')) {
    if (/^sources:\s*$/.test(l)) { inSources = true; continue; }
    if (!inSources) continue;
    if (/^\S/.test(l)) break;
    const m = /^\s*-\s+path:\s*(\S+)\s*$/.exec(l);
    if (m) out.push(m[1]);
  }
  return out;
}

/** Sources per note slug. Every note is read and every listed path must exist, so a stale list fails the build. */
function subsystemSources(root) {
  const dir = path.join(root, 'docs/architecture/subsystems');
  const out = new Map();
  for (const f of fs.readdirSync(dir).filter((n) => n.endsWith('.md')).sort()) {
    const slug = f.slice(0, -3);
    const paths = frontmatterSources(read(path.join(dir, f)));
    for (const p of paths) {
      if (!exists(path.join(root, p))) throw new Error(`subsystem note ${slug}: sources path does not exist: ${p}`);
    }
    out.set(slug, paths);
  }
  for (const g of GROUPS) if (!out.has(g.slug)) out.set(g.slug, []);
  return out;
}

function groupOf(mod, concepts) {
  const f = `host/src/${mod}.rs`, m = `host/src/${mod}/mod.rs`, d = `host/src/${mod}/`;
  for (const g of GROUPS) {
    if ((concepts.get(g.slug) ?? []).some((s) => s === f || s === m || s.startsWith(d))) return g;
  }
  return SUPPORT;
}

function serviceKeys(file) {
  const keys = [];
  let inServices = false;
  for (const l of read(file).split('\n')) {
    if (/^services:\s*$/.test(l)) { inServices = true; continue; }
    if (inServices) {
      if (/^\S/.test(l)) break;
      const m = /^ {2}([A-Za-z0-9_.-]+):\s*$/.exec(l);
      if (m) keys.push(m[1]);
    }
  }
  return keys;
}

const pad = (n) => '    '.repeat(n);

// minWeight: the overview HostComponents hides the Minor host arrows: those a `use` links that carry fewer references than this.
export function generate({ root, minWeight = 35, themePath }) {
  root = path.resolve(root);
  const readme = read(need(root, 'README.md'));
  const hostCargo = read(need(root, 'host/Cargo.toml'));
  const hostSrc = need(root, 'host/src', true);
  need(root, 'docs/architecture/subsystems', true);
  const hasCli = exists(path.join(root, 'cli/Cargo.toml'));
  const cliSrc = hasCli ? need(root, 'cli/src', true) : null;
  // The MCP bridge (`restact mcp`) is the `mcp` module of the restact crate: a system of its own in the model.
  const hasMcp = hasCli && exists(path.join(root, 'cli/src/mcp'));
  const mcpSrc = hasMcp ? need(root, 'cli/src/mcp', true) : null;
  const P = readPalette(themePath ?? path.join(root, 'docs-site/src/styles/theme.css'));

  const has = (rel) => exists(path.join(root, rel));
  const { wasmtime } = cargoInfo(hostCargo);
  const overrides = curated(root);
  const hostMods = modulesOf(hostSrc, overrides.host);
  const hostNames = new Set(hostMods.map((m) => m.name));
  const hostPairs = scanCrate({ srcDir: hostSrc, libName: libNameFromCargoToml(hostCargo), mapModule: hostModule });
  const hostEdges = edgesOf(hostPairs, hostNames, minWeight, true);
  const concepts = subsystemSources(root);

  const ext = [
    ['idp', has('host/src/oidc.rs') || has('host/src/oidc'), 'OIDC provider', 'Issues the JWTs the host verifies against its JWKS.'],
    ['postgres', has('host/src/pg'), 'PostgreSQL', 'Optional shared object, blob and registry store.'],
    ['origins', has('host/src/egress.rs'), 'External HTTP services', 'Origins that verbs reach through mediated egress.'],
    ['otel', has('host/src/telemetry'), 'OTLP collector', 'Receives traces and metrics when telemetry is enabled.'],
    ['secrets', has('docker-compose.openbao.yml'), 'Secrets store', 'OpenBao or a mounted secrets directory that holds egress credentials.'],
    ['conformance', has('conformance/Cargo.toml'), 'Conformance suite', 'Black-box client that checks a host against the discovery document.'],
  ].filter((e) => e[1]);
  const extIds = ext.map((e) => e[0]);

  const L = [];
  L.push('// generated by docs-site/scripts/gen-c4.mjs from the repository; do not edit.');
  L.push('workspace "restactd" "Architecture of the restactd reference server." {');
  L.push(`${pad(1)}!identifiers hierarchical`);
  L.push(`${pad(1)}model {`);
  L.push(`${pad(2)}client = person "API client" "An application or script that calls verbs and reads objects over HTTP." "Person"`);
  L.push(`${pad(2)}author = person "Verb author" "Uploads verbs written in Rust, JavaScript or Python." "Person"`);
  if (hasMcp) L.push(`${pad(2)}agent = person "AI agent" "Drives restactd through the restact mcp bridge." "Person"`);
  for (const [id, , name, desc] of ext.filter((e) => e[0] !== 'conformance')) {
    L.push(`${pad(2)}${id} = softwareSystem ${q(name)} ${q(desc)} "External"`);
  }
  const conf = ext.find((e) => e[0] === 'conformance');
  if (conf) L.push(`${pad(2)}conformance = softwareSystem ${q(conf[2])} ${q(conf[3])} "External"`);
  L.push('');
  L.push(`${pad(2)}restactd = softwareSystem "restactd" ${q(typeof overrides.system === 'string' ? sentenceCap(scrubInternal(overrides.system.replace(/\s+/g, ' ').trim()), DESC_MAX) : readmeDescription(readme))} "Focus" {`);
  L.push(`${pad(3)}host = container "Host" "Serves the HTTP API, runs verbs under fuel, memory and time limits." ${q(`Rust · Wasmtime ${wasmtime}`)} "Focus" {`);

  const byGroup = new Map();
  for (const m of hostMods) {
    const g = groupOf(m.name, concepts);
    if (!byGroup.has(g.name)) byGroup.set(g.name, { g, mods: [] });
    byGroup.get(g.name).mods.push(m);
  }
  const ordered = [...GROUPS, SUPPORT].filter((g) => byGroup.has(g.name)).map((g) => byGroup.get(g.name));
  for (const { g, mods } of ordered) {
    L.push(`${pad(4)}group ${q(g.name)} {`);
    for (const m of mods) L.push(`${pad(5)}${m.name} = component ${q(m.name)} ${q(m.desc)} "Rust module" "Component"`);
    L.push(`${pad(4)}}`);
  }
  L.push(`${pad(3)}}`);
  L.push(`${pad(3)}verbs = container "Verbs" "Uploaded verb components, each confined to the capabilities it was granted." "wasip2 components"`);
  if (has('examples/js-runner')) L.push(`${pad(3)}jsRunner = container "JavaScript runner" "Interprets uploaded JavaScript verbs inside QuickJS." "Rust · QuickJS, wasip2 component"`);
  if (has('examples/py-runner')) L.push(`${pad(3)}pyRunner = container "Python runner" "Interprets uploaded Python verbs inside monty." "Rust · monty, wasip2 component"`);
  L.push(`${pad(3)}store = container "Object store" "Objects and content-addressed blobs, in memory or on disk." "Mem and Fs backends"`);
  L.push(`${pad(2)}}`);

  let bridgeEdges = [];
  let cliEdges = [];
  let cliHasHost = false;
  const cliPairs = hasCli ? scanCrate({ srcDir: cliSrc, libName: libNameFromCargoToml(read(path.join(root, 'cli/Cargo.toml'))), mapModule: cliModule }) : [];
  if (hasCli) {
    // `lib` is the crate root and `testing` is test support behind a feature: neither is architecture.
    // `mcp` is the bridge, drawn as its own system below.
    const mods = modulesOf(cliSrc, overrides.cli).filter((m) => m.name !== 'lib' && m.name !== 'testing' && m.name !== 'mcp');
    // Core edges are never Minor: the view has few boxes and each must stay connected.
    cliEdges = edgesOf(cliPairs, new Set(mods.map((m) => `core:${m.name}`)), minWeight, false).map((e) => ({ ...e, a: e.a.slice(5), b: e.b.slice(5) }));
    cliHasHost = mods.some((m) => m.name === 'host');
    L.push('');
    L.push(`${pad(2)}cli = softwareSystem "restact client core" "The Rust library that talks to a REST:ACT host over HTTP. The MCP bridge builds on it." {`);
    L.push(`${pad(3)}core = container "Client core" "Discovery model, safe route builder, problem parsing and the HTTP client for one host." "Rust library" {`);
    for (const m of mods) L.push(`${pad(4)}${m.name} = component ${q(m.name)} ${q(m.desc)} "Rust module" "Component"`);
    L.push(`${pad(3)}}`);
    L.push(`${pad(2)}}`);
  }
  if (hasMcp) {
    // `mod.rs` is the module root (the bridge's startup), like `lib` for the core: not a component.
    const mods = modulesOf(mcpSrc, overrides.mcp).filter((m) => m.name !== 'mod');
    // Like the core, the bridge's arrows are never Minor: its views are small and each box must stay connected.
    bridgeEdges = edgesOf(cliPairs, new Set(mods.map((m) => `bridge:${m.name}`)), minWeight, false).map((e) => ({ ...e, a: e.a.slice(7), b: e.b.slice(7) }));
    L.push('');
    L.push(`${pad(2)}mcp = softwareSystem "restact mcp" "MCP bridge that exposes a host's verbs as tools. A plain HTTP client of the host." {`);
    L.push(`${pad(3)}bridge = container "MCP bridge" "Builds MCP tools from the discovery document and forwards calls." "Rust" {`);
    for (const m of mods) L.push(`${pad(4)}${m.name} = component ${q(m.name)} ${q(m.desc)} "Rust module" "Component"`);
    L.push(`${pad(3)}}`);
    L.push(`${pad(2)}}`);
  }

  L.push('');
  const rel = [];
  rel.push(`client -> restactd.host "Calls verbs, reads and writes objects" "HTTP"`);
  rel.push(`author -> restactd.host "Uploads verbs" "HTTP"`);
  for (const id of extIds.filter((i) => i !== 'conformance')) rel.push(`restactd.host -> ${id} "Uses"`);
  if (has('examples/js-runner')) rel.push(`restactd.host -> restactd.jsRunner "Runs JavaScript verbs"`);
  if (has('examples/py-runner')) rel.push(`restactd.host -> restactd.pyRunner "Runs Python verbs"`);
  rel.push(`restactd.host -> restactd.verbs "Instantiates and calls"`);
  rel.push(`restactd.host -> restactd.store "Reads and writes"`);
  if (conf) rel.push(`conformance -> restactd.host "Checks" "HTTP"`);
  if (hasMcp) {
    rel.push(`agent -> mcp.bridge "Calls tools" "MCP"`);
    rel.push(`mcp.bridge -> restactd.host "Calls verbs" "HTTP"`);
    if (hasCli) {
      rel.push(`mcp.bridge -> cli.core "Builds on" "Rust crate"`);
      if (cliHasHost) rel.push(`mcp.bridge -> cli.core.host "Makes its HTTP calls through" "Rust crate"`);
    }
  }
  for (const r of rel) L.push(`${pad(2)}${r}`);
  L.push('');
  for (const e of hostEdges) L.push(`${pad(2)}${e.id} = restactd.host.${e.a} -> restactd.host.${e.b} ${q(e.label)}${e.minor ? ' "" "Minor"' : ''}`);
  for (const e of cliEdges) L.push(`${pad(2)}cli.core.${e.a} -> cli.core.${e.b} ${q(e.label)}${e.minor ? ' "" "Minor"' : ''}`);
  for (const e of bridgeEdges) L.push(`${pad(2)}mcp.bridge.${e.a} -> mcp.bridge.${e.b} ${q(e.label)}${e.minor ? ' "" "Minor"' : ''}`);

  // Deployment
  const nodes = [];
  for (const f of ['docker-compose.postgres.yml', 'docker-compose.openbao.yml']) {
    if (has(f)) for (const k of serviceKeys(path.join(root, f))) nodes.push(k);
  }
  const hasDocker = has('Dockerfile');
  if (hasDocker || nodes.length) {
    L.push('');
    L.push(`${pad(2)}deploymentEnvironment "Docker" {`);
    if (hasDocker) {
      L.push(`${pad(3)}deploymentNode "restactd image" "Container built from the Dockerfile." "Docker" {`);
      L.push(`${pad(4)}containerInstance restactd.host`);
      if (has('examples/js-runner')) L.push(`${pad(4)}containerInstance restactd.jsRunner`);
      if (has('examples/py-runner')) L.push(`${pad(4)}containerInstance restactd.pyRunner`);
      L.push(`${pad(4)}containerInstance restactd.verbs`);
      L.push(`${pad(4)}containerInstance restactd.store`);
      L.push(`${pad(3)}}`);
    }
    for (const n of [...new Set(nodes)].sort()) {
      L.push(`${pad(3)}deploymentNode ${q(n)} "Compose service." "Docker" {`);
      L.push(`${pad(4)}infrastructureNode ${q(`${n} service`)} "Service defined in a compose file." "Docker"`);
      L.push(`${pad(3)}}`);
    }
    L.push(`${pad(2)}}`);
  }
  L.push(`${pad(1)}}`);
  L.push('');

  // Views
  const dirOf = (key) => VIEW_LAYOUT[key] || DEFAULT_LAYOUT;
  const strongNames = [...new Set(hostEdges.filter((e) => !e.minor).flatMap((e) => [e.a, e.b]))].sort();
  L.push(`${pad(1)}views {`);
  L.push(`${pad(2)}systemContext restactd "SystemContext" {`, `${pad(3)}include *`, ...(hasMcp ? [`${pad(3)}include agent`] : []), `${pad(3)}autoLayout ${dirOf('SystemContext')}`, `${pad(2)}}`);
  L.push(`${pad(2)}container restactd "Containers" {`, `${pad(3)}include *`, `${pad(3)}autoLayout ${dirOf('Containers')}`, `${pad(2)}}`);
  L.push(`${pad(2)}component restactd.host "HostComponents" {`, ...(strongNames.length ? strongNames.map((n) => `${pad(3)}include restactd.host.${n}`) : [`${pad(3)}include *`]), `${pad(3)}exclude "relationship.tag==Minor"`, `${pad(3)}autoLayout ${dirOf('HostComponents')}`, `${pad(2)}}`);
  for (const { g, mods } of ordered) {
    const parts = Math.ceil(mods.length / GROUP_VIEW_MAX);
    const size = Math.ceil(mods.length / parts);
    for (let p = 0; p < parts; p++) {
      const members = new Set(mods.slice(p * size, (p + 1) * size).map((m) => m.name));
      const inc = new Set(members);
      for (const e of hostEdges) {
        if (e.minor) continue;
        if (members.has(e.a)) inc.add(e.b);
        if (members.has(e.b)) inc.add(e.a);
      }
      L.push(`${pad(2)}component restactd.host "${g.key}${parts > 1 ? p + 1 : ''}" {`);
      for (const n of [...inc].sort()) L.push(`${pad(3)}include restactd.host.${n}`);
      for (const e of hostEdges) {
        if (e.minor && inc.has(e.a) && inc.has(e.b) && !(members.has(e.a) && members.has(e.b))) L.push(`${pad(3)}exclude ${e.id}`);
      }
      L.push(`${pad(3)}autoLayout ${dirOf(g.key)}`, `${pad(2)}}`);
    }
  }
  if (hasMcp) L.push(`${pad(2)}component mcp.bridge "BridgeComponents" {`, `${pad(3)}include *`, `${pad(3)}exclude "relationship.tag==Minor"`, `${pad(3)}autoLayout ${dirOf('BridgeComponents')}`, `${pad(2)}}`);
  if (hasCli) L.push(`${pad(2)}component cli.core "ClientCoreComponents" {`, `${pad(3)}include *`, `${pad(3)}autoLayout ${dirOf('ClientCoreComponents')}`, `${pad(2)}}`);
  if (hasDocker || nodes.length) L.push(`${pad(2)}deployment restactd "Docker" "DockerDeployment" {`, `${pad(3)}include *`, `${pad(3)}autoLayout ${dirOf('DockerDeployment')}`, `${pad(2)}}`);

  L.push('');
  L.push(`${pad(2)}styles {`);
  const style = (tag, body) => L.push(`${pad(3)}element ${q(tag)} {`, ...body.map((b) => `${pad(4)}${b}`), `${pad(3)}}`);
  style('Person', ['shape person', `background ${P.person}`, `color ${P.ink}`, `stroke ${P.personLine}`]);
  for (const tag of ['Software System', 'Container', 'Component', 'Deployment Node']) {
    style(tag, [`background ${P.element}`, `color ${P.ink}`, `stroke ${P.elementLine}`]);
  }
  style('External', [`background ${P.external}`, `color ${P.inkSoft}`, `stroke ${P.externalLine}`, 'border dashed']);
  style('Infrastructure Node', [`background ${P.external}`, `color ${P.inkSoft}`, `stroke ${P.externalLine}`]);
  // The one light: the system and the host container carry the focus tag, and the site build
  // (oneLight in sync-content.mjs) strips it from the restactd boundary, so each view has one lit element.
  style('Focus', [`background ${P.focus}`, `color ${P.ink}`, `stroke ${P.focusLine}`]);
  L.push(`${pad(3)}relationship "Relationship" {`, `${pad(4)}color ${P.edge}`, `${pad(3)}}`);
  L.push(`${pad(2)}}`);
  L.push(`${pad(1)}}`);
  L.push('}');
  return `${L.join('\n')}\n`;
}

function main(argv) {
  const opt = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--stdout') opt.stdout = true;
    else if (a === '--check') opt.check = true;
    else if (/^--(root|out|min-weight|theme)$/.test(a)) opt[a.slice(2)] = argv[++i];
    else { console.error(`unknown argument: ${a}`); return 2; }
  }
  if ('min-weight' in opt && !/^\d+$/.test(opt['min-weight'] ?? '')) {
    console.error(`gen-c4: --min-weight needs a non-negative integer, got ${opt['min-weight'] === undefined ? 'no value' : `"${opt['min-weight']}"`}`);
    return 2;
  }
  const root = path.resolve(opt.root ?? REPO_ROOT);
  try {
    const dsl = generate({
      root,
      ...('min-weight' in opt ? { minWeight: Number(opt['min-weight']) } : {}),
      themePath: opt.theme ? path.resolve(opt.theme) : undefined,
    });
    const out = path.resolve(opt.out ?? path.join(root, 'docs/architecture/c4/workspace.dsl'));
    if (opt.check) {
      const rel = path.relative(root, out);
      if (!fs.existsSync(out)) {
        console.error(`gen-c4: ${rel} is missing; run make c4-gen and commit it`);
        return 1;
      }
      const have = fs.readFileSync(out, 'utf8').split('\n');
      const want = dsl.split('\n');
      const n = Math.max(have.length, want.length);
      for (let i = 0; i < n; i++) {
        if (have[i] === want[i]) continue;
        console.error(`gen-c4: ${rel} has drifted from the source at line ${i + 1}:\n  committed: ${have[i] ?? '(end of file)'}\n  generated: ${want[i] ?? '(end of file)'}\nrun make c4-gen and commit the result`);
        return 1;
      }
      return 0;
    }
    if (opt.stdout) process.stdout.write(dsl);
    else {
      fs.mkdirSync(path.dirname(out), { recursive: true });
      fs.writeFileSync(out, dsl);
    }
    return 0;
  } catch (e) {
    console.error(`gen-c4: ${e.message}`);
    return 2;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  process.exitCode = main(process.argv.slice(2));
}
