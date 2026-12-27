#!/usr/bin/env node
// gen-c4.mjs: derive a LikeC4 workspace for restactd from the repository: its directory layout,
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
 *  them for native LikeC4 colours and the site renderer. A missing token or file is an error. */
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

// The site fits each diagram to the column width. These views are narrower top to bottom.
const TOP_BOTTOM = new Set(['SystemContext', 'BridgeComponents', 'HostCapabilityConfinement', 'HostSupport1']);

const DESC_MAX = 160;
const COMP_DESC_MAX = 120;
// A group with more members than this is split into numbered views (HostSupport1, HostSupport2, ...).
const GROUP_VIEW_MAX = 12;

const exists = (p) => fs.existsSync(p);
const isDir = (p) => exists(p) && fs.statSync(p).isDirectory();
const read = (p) => fs.readFileSync(p, 'utf8');
// Keep inline labels readable in both the DSL and exported diagrams.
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
  return pairs
    .filter((p) => names.has(p.from) && names.has(p.to) && (p.declared || p.weight >= minWeight))
    .map((p) => ({ a: p.from, b: p.to, minor: minor && p.weight < minWeight }))
    .sort((x, y) => x.a === y.a ? (x.b < y.b ? -1 : 1) : (x.a < y.a ? -1 : 1));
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
    ['idp', has('host/src/oidc.rs') || has('host/src/oidc'), 'OIDC provider', 'Publishes the keys the host uses to verify JWTs.', 'Fetches keys'],
    ['postgres', has('host/src/pg'), 'PostgreSQL', 'Optional shared storage for objects, blobs and verb deployments.', 'Stores data'],
    ['origins', has('host/src/egress.rs'), 'External HTTP services', 'Services that verbs can reach through a configured connector.', 'Sends requests'],
    ['otel', has('host/src/telemetry'), 'OTLP collector', 'Receives traces and metrics when telemetry is enabled.', 'Exports telemetry'],
    ['secrets', has('docker-compose.openbao.yml'), 'Secrets store', 'OpenBao or a mounted directory holds credentials for outbound requests.', 'Reads secrets'],
    ['conformance', has('conformance/Cargo.toml'), 'Conformance suite', 'Checks the features the server advertises.'],
  ].filter((e) => e[1]);

  const L = ['// LikeC4 model generated by docs-site/scripts/gen-c4.mjs from the repository. Do not edit.'];
  const line = (depth, value) => L.push(pad(depth) + value);
  L.push('specification {');
  // LikeC4 derives a palette from each base colour. The site renderer uses the same theme tokens.
  for (const [role, color] of Object.entries({ normal: P.elementLine, actor: P.personLine, accent: P.focusLine, outside: P.externalLine, arrow: P.edge })) {
    line(1, `color ${role} ${color}`);
  }
  line(1, 'element person { style { shape person color actor } }');
  for (const kind of ['softwareSystem', 'container', 'component']) line(1, `element ${kind} { style { color normal } }`);
  for (const kind of ['dockerImage', 'composeStack', 'composeService']) line(1, `deploymentNode ${kind} { style { color normal } }`);
  for (const tag of ['Focus', 'External', 'Minor', ...GROUPS.map((g) => g.key), SUPPORT.key]) line(1, `tag ${tag}`);
  L.push('}', '', 'model {');
  line(1, 'client = person "API client" "An application or script that calls verbs and reads objects over HTTP."');
  line(1, 'author = person "Verb author" "Uploads verbs written in Rust, JavaScript or Python."');
  if (hasMcp) line(1, 'agent = person "AI agent" "Uses REST:ACT tools through the restact mcp bridge."');
  for (const [id, , name, desc] of ext) line(1, `${id} = softwareSystem ${q(name)} ${q(desc)} { #External }`);
  L.push('');
  const description = typeof overrides.system === 'string' ? sentenceCap(scrubInternal(overrides.system.replace(/\s+/g, ' ').trim()), DESC_MAX) : readmeDescription(readme);
  line(1, `restactd = softwareSystem "restactd" ${q(description)} { #Focus`);
  line(2, `host = container "Host" "Serves the HTTP API and runs verbs under fuel, memory and time limits." ${q(`Rust · Wasmtime ${wasmtime}`)} { #Focus`);

  const byGroup = new Map();
  for (const m of hostMods) {
    const g = groupOf(m.name, concepts);
    if (!byGroup.has(g.name)) byGroup.set(g.name, { g, mods: [] });
    byGroup.get(g.name).mods.push(m);
  }
  const ordered = [...GROUPS, SUPPORT].filter((g) => byGroup.has(g.name)).map((g) => byGroup.get(g.name));

  const component = (m) => `${m.name} = component ${q(m.name)} ${q(m.desc)} "Rust module"`;
  for (const { g, mods } of ordered) {
    for (const m of mods) line(3, `${component(m)} { #${g.key} }`);
  }
  line(2, '}');
  line(2, 'verbs = container "Verbs" "Uploaded components can use only the capabilities granted to them." "WASI 0.2"');
  if (has('examples/js-runner')) line(2, 'jsRunner = container "JavaScript runner" "Interprets JavaScript verbs." "Rust · QuickJS"');
  if (has('examples/py-runner')) line(2, 'pyRunner = container "Python runner" "Interprets Python verbs." "Rust · Monty"');
  line(2, 'store = container "Local object store" "Stores objects and content-addressed blobs in memory or on disk." "Memory or disk"');
  line(1, '}');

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
    line(1, 'cli = softwareSystem "restact client core" "Rust library for accessing a REST:ACT host over HTTP." {');
    line(2, 'core = container "Client core" "Handles discovery, route construction, HTTP requests and error responses." "Rust library" {');
    for (const m of mods) line(3, component(m));
    line(2, '}');
    line(1, '}');
  }
  if (hasMcp) {
    // `mod.rs` is the module root (the bridge's startup), like `lib` for the core: not a component.
    const mods = modulesOf(mcpSrc, overrides.mcp).filter((m) => m.name !== 'mod');
    // Like the core, the bridge's arrows are never Minor: its views are small and each box must stay connected.
    bridgeEdges = edgesOf(cliPairs, new Set(mods.map((m) => `bridge:${m.name}`)), minWeight, false).map((e) => ({ ...e, a: e.a.slice(7), b: e.b.slice(7) }));
    L.push('');
    line(1, 'mcp = softwareSystem "restact mcp" "Exposes a REST:ACT host’s verbs as MCP tools." {');
    line(2, 'bridge = container "MCP bridge" "Builds tools from the discovery document and forwards calls." "Rust" {');
    for (const m of mods) line(3, component(m));
    line(2, '}');
    line(1, '}');
  }

  L.push('');
  line(1, 'client -> restactd.host "Calls verbs and accesses objects" { technology "HTTP" }');
  line(1, 'author -> restactd.host "Uploads verbs" { technology "HTTP" }');
  for (const [id, , , , label] of ext) {
    if (id === 'conformance') line(1, 'conformance -> restactd.host "Checks features" { technology "HTTP" }');
    else line(1, `restactd.host -> ${id} ${q(label)} { style { line solid color arrow } }`);
  }
  if (has('examples/js-runner')) line(1, 'restactd.host -> restactd.jsRunner "Runs JavaScript"');
  if (has('examples/py-runner')) line(1, 'restactd.host -> restactd.pyRunner "Runs Python"');
  line(1, 'restactd.host -> restactd.verbs "Runs Wasm"');
  line(1, 'restactd.host -> restactd.store "Reads and writes"');
  if (hasMcp) {
    line(1, 'agent -> mcp.bridge "Calls tools" { technology "MCP" }');
    line(1, 'mcp.bridge -> restactd.host "Calls verbs" { technology "HTTP" }');
    // LikeC4 merges these two links at system level. Matching labels keep that edge readable.
    line(1, 'mcp.bridge -> cli.core "Uses HTTP client" { technology "Rust crate" }');
    if (cliHasHost) line(1, 'mcp.bridge -> cli.core.host "Uses HTTP client" { technology "Rust crate" }');
  }
  for (const [scope, edges] of [['restactd.host', hostEdges], ['cli.core', cliEdges], ['mcp.bridge', bridgeEdges]]) {
    if (edges.length) L.push('');
    for (const { a, b, minor } of edges) line(1, `${scope}.${a} -> ${scope}.${b} "uses"${minor ? ' #Minor' : ''}`);
  }
  L.push('}');

  // Each Compose file is a separate example. Don't infer cross-stack links from logical instances.
  const deployments = [];
  const stacks = ['postgres', 'openbao'].map((id) => {
    const file = `docker-compose.${id}.yml`;
    return { id, services: has(file) ? serviceKeys(path.join(root, file)).sort() : [] };
  }).filter(({ services }) => services.length);
  if (has('Dockerfile') || stacks.length) {
    L.push('', 'deployment {');
    if (has('Dockerfile')) {
      line(1, 'image = dockerImage "restactd image" {');
      line(2, 'instanceOf restactd.host');
      if (has('examples/js-runner')) line(2, 'instanceOf restactd.jsRunner');
      if (has('examples/py-runner')) line(2, 'instanceOf restactd.pyRunner');
      line(2, 'instanceOf restactd.verbs');
      line(2, 'instanceOf restactd.store');
      line(1, '}');
      deployments.push('image');
    }
    for (const { id, services } of stacks) {
      const stack = `${id}Example`;
      deployments.push(stack);
      line(1, `${stack} = composeStack "${id === 'postgres' ? 'PostgreSQL' : 'OpenBao'} example" {`);
      // Compose also accepts leading digits and dots, which LikeC4 identifiers cannot contain.
      const ids = new Map();
      for (const name of services) {
        let key = name;
        if (!/^[A-Za-z_][\w-]*$/.test(name)) {
          key = `_service_${ids.size}`;
          while (services.includes(key)) key += '_';
        }
        ids.set(name, key);
      }
      for (const [name, key] of ids) line(2, `${key} = composeService ${q(name)}`);
      const connect = (a, b, label) => {
        if (ids.has(a) && ids.has(b)) line(2, `${ids.get(a)} -> ${ids.get(b)} ${q(label)}`);
      };
      if (id === 'postgres') {
        for (const node of ['node-a', 'node-b']) connect(node, 'postgres', 'Stores data');
      } else {
        connect('host', 'openbao', 'Reads secrets');
        connect('token-writer', 'host', 'Writes token to shared volume');
      }
      line(1, '}');
    }
    L.push('}');
  }

  L.push('', 'views {');
  line(1, 'style element.tag = #External { border dashed color outside }');
  line(1, 'style element.tag = #Focus { color accent }');
  const view = (key, scope, title, description, rules = ['include *']) => {
    L.push('');
    const type = scope === 'deployment' ? 'deployment view' : 'view';
    const of = scope && type === 'view' ? ` of ${scope}` : '';
    line(1, `${type} ${key}${of} {`);
    line(2, `title ${q(title)}`);
    line(2, `description ${q(description)}`);
    for (const rule of rules) line(2, rule);
    line(2, `autoLayout ${TOP_BOTTOM.has(key) ? 'TopBottom' : 'LeftRight'}`);
    line(1, '}');
  };
  view('SystemContext', null, 'REST:ACT system context', 'See who calls restactd and which external services it can use.', hasCli ? ['include *', 'exclude cli'] : ['include *']);
  view('Containers', 'restactd', 'Inside restactd', 'Follow an HTTP request to the host, its verb runners and the object store.');
  const strongNames = [...new Set(hostEdges.filter((e) => !e.minor).flatMap((e) => [e.a, e.b]))].sort();
  const includeHost = (n) => `include restactd.host.${n}`;
  view('HostComponents', 'restactd.host', 'Host dependencies', 'Trace the most frequent dependencies between modules in the host crate.', [
    ...(strongNames.length ? strongNames.map(includeHost) : ['include *']),
    'exclude * -> * where tag is #Minor',
  ]);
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
      const rules = [...inc].sort().map(includeHost);
      for (const e of hostEdges) {
        if (e.minor && inc.has(e.a) && inc.has(e.b) && !(members.has(e.a) && members.has(e.b))) {
          rules.push(`exclude restactd.host.${e.a} -> restactd.host.${e.b}`);
        }
      }
      const suffix = parts > 1 ? p + 1 : '';
      const range = [...members];
      const description = range.length === 1 ? `Dependencies of the ${range[0]} module.`
        : `Modules from ${range[0]} through ${range.at(-1)} and their dependencies.`;
      view(`${g.key}${suffix}`, 'restactd.host', `${g.name}${suffix ? ` (${suffix} of ${parts})` : ''}`, description, rules);
    }
  }
  if (hasMcp) view('BridgeComponents', 'mcp.bridge', 'MCP bridge', 'See how restact mcp turns the verbs a host advertises into tools.');
  if (hasCli) view('ClientCoreComponents', 'cli.core', 'Client core', 'Find the modules that build routes, send HTTP requests and interpret responses.');
  if (deployments.length) view('DockerDeployment', 'deployment', 'Docker image and Compose examples', 'Compare the standalone image with the PostgreSQL and OpenBao setups.', deployments.flatMap((n) => [`include ${n}`, `include ${n}.*`]));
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
    const out = path.resolve(opt.out ?? path.join(root, 'docs/architecture/c4/workspace.c4'));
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
