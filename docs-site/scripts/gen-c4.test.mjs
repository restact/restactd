// Tests for gen-c4.mjs (see CONTRACT.md). Run: node --test docs-site/scripts/*.test.mjs
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const GEN = path.join(HERE, 'gen-c4.mjs');
const FULL = path.join(HERE, 'fixtures/gen-c4/full');
const MINIMAL = path.join(HERE, 'fixtures/gen-c4/minimal');
const REPO_ROOT = path.resolve(HERE, '../..');

const { generate, scrubInternal, readPalette } = await import(pathToFileURL(GEN).href);

// Every temp dir a test makes is removed after the file's tests, passing or failing: a variant is a
// full copy of the fixture tree, and they used to pile up in the temp dir.
const tmpDirs = [];
const mkTmp = (prefix) => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  tmpDirs.push(d);
  return d;
};
after(() => {
  for (const d of tmpDirs) fs.rmSync(d, { recursive: true, force: true });
});

function variant(mutate, src = FULL) {
  const d = mkTmp('genc4-');
  fs.cpSync(src, d, { recursive: true });
  const tp = path.join(d, 'docs-site/src/styles');
  fs.mkdirSync(tp, { recursive: true });
  fs.copyFileSync(path.join(HERE, 'fixtures/gen-c4/theme.css'), path.join(tp, 'theme.css'));
  mutate?.(d);
  return d;
}
const THEME = path.join(HERE, 'fixtures/gen-c4/theme.css');
const gen = (root, minWeight) => generate({ root, themePath: THEME, ...(minWeight ? { minWeight } : {}) });
const cli = (...args) => spawnSync(process.execPath, [GEN, ...args], { encoding: 'utf8' });
const rm = (d, p) => fs.rmSync(path.join(d, p), { recursive: true, force: true });
// Delete a source and drop it from every subsystem note: a note that lists a missing path is an error.
const rmSource = (d, p) => {
  rm(d, p);
  const dir = path.join(d, 'docs/architecture/subsystems');
  for (const f of fs.readdirSync(dir)) {
    const note = path.join(dir, f);
    fs.writeFileSync(note, fs.readFileSync(note, 'utf8').replace(new RegExp(`^\\s*-\\s+path:\\s*${p.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\\s*$\\n`, 'm'), ''));
  }
};

// Return the text inside the braces opened by the first `{` at/after `from` (string-aware).
function block(dsl, from) {
  const open = dsl.indexOf('{', from);
  let depth = 0, inStr = false;
  for (let i = open; i < dsl.length; i++) {
    const c = dsl[i];
    if (inStr) { if (c === '\\') i++; else if (c === '"') inStr = false; continue; }
    if (c === '"') inStr = true;
    else if (c === '{') depth++;
    else if (c === '}' && --depth === 0) return dsl.slice(open + 1, i);
  }
  throw new Error('unbalanced braces');
}
const containerBlock = (dsl, id) => {
  const m = new RegExp(`^\\s*${id} = container `, 'm').exec(dsl);
  assert.ok(m, `container ${id} missing`);
  return block(dsl, m.index);
};
const comps = (text) =>
  [...text.matchAll(/^\s*(\w+) = component "([^"]+)" "((?:[^"\\]|\\.)*)"/gm)].map((m) => ({ id: m[1], name: m[2], desc: m[3] }));
const groups = (hostBlock) => {
  const out = {};
  const labels = { HttpSurface: 'HTTP surface', ExecutionEngine: 'Execution engine', CapabilityConfinement: 'Capability confinement', ExecutorBackends: 'Executor backends', Discovery: 'Discovery', Support: 'Support' };
  for (const m of hostBlock.matchAll(/^\s*(\w+) = component .* #Host(\w+) \}$/gm)) (out[labels[m[2]]] ??= []).push(m[1]);
  return out;
};
const viewPattern = /^\s*(?:deployment )?view (\w+)(?: of [\w.]+)? \{/gm;
const viewKeys = (dsl) => [...dsl.matchAll(viewPattern)].map((m) => m[1]);
const viewBody = (dsl, key) => {
  const m = [...dsl.matchAll(viewPattern)].find((m) => m[1] === key);
  assert.ok(m, "view missing: " + key);
  return block(dsl, m.index);
};
// Host edges as `a->b:label` (label with the Minor tag marked `*`).
const edges = (dsl) =>
  [...dsl.matchAll(/^\s*restactd\.host\.(\w+) -> restactd\.host\.(\w+) "([^"]*)"(.*)$/gm)].map(
    (m) => `${m[1]}->${m[2]}:${m[3]}${/#Minor/.test(m[4]) ? '*' : ''}`);
// The same for the client core (`cli.core.*`) and the bridge (`mcp.bridge.*`), whose arrows are never Minor.
const sysEdges = (dsl, sys) =>
  [...dsl.matchAll(new RegExp(`^\\s*${sys.replace('.', '\\.')}\\.(\\w+) -> ${sys.replace('.', '\\.')}\\.(\\w+) "([^"]*)"(.*)$`, 'gm'))].map(
    (m) => `${m[1]}->${m[2]}:${m[3]}${/#Minor/.test(m[4]) ? '*' : ''}`);
const coreEdges = (dsl) => sysEdges(dsl, 'cli.core');
const bridgeEdges = (dsl) => sysEdges(dsl, 'mcp.bridge');

test('header says the file is generated, and names the repository as its only source', () => {
  const first = gen(FULL).split('\n')[0];
  assert.match(first, /^\/\/.*generated/i);
  assert.match(first, /repository/);
  assert.doesNotMatch(first, /graft|wiring|call graph/i);
  assert.doesNotMatch(gen(FULL), /graft/i, 'no graft anywhere in the output');
});

test('LikeC4 defines its element kinds and uses native scoped and deployment views', () => {
  const dsl = gen(FULL);
  assert.match(dsl, /^specification \{/m);
  for (const kind of ['person', 'softwareSystem', 'container', 'component']) assert.ok(dsl.includes('element ' + kind), kind);
  for (const tag of ['Minor', 'Focus', 'External']) assert.ok(dsl.includes('tag ' + tag), tag);
  assert.match(dsl, /^model \{/m);
  assert.match(dsl, /^views \{/m);
  assert.match(dsl, /view Containers of restactd \{/);
  assert.match(dsl, /view HostComponents of restactd\.host \{/);
  assert.match(dsl, /deployment view DockerDeployment \{/);
  assert.doesNotMatch(dsl, /!identifiers|^workspace |deploymentEnvironment|containerInstance/m);
  assert.doesNotMatch(dsl, / -> \w+ "Uses"/);
});

test('context: persons and externals appear when their sources exist', () => {
  const dsl = gen(FULL);
  for (const id of ['client', 'author', 'agent']) assert.match(dsl, new RegExp(`^\\s*${id} = person`, 'm'), id);
  for (const id of ['idp', 'postgres', 'origins', 'otel', 'secrets']) assert.match(dsl, new RegExp(`^\\s*${id} = softwareSystem`, 'm'), id);
  assert.match(dsl, /^\s*restactd = softwareSystem "restactd"/m);
  assert.match(dsl, /restactd\.host -> postgres\b/);
  assert.match(dsl, /restactd\.host -> idp\b/);
  assert.match(dsl, /restactd\.host -> origins\b/);
  assert.match(dsl, /restactd\.host -> otel\b/);
  assert.match(dsl, /restactd\.host -> secrets\b/);
  assert.match(dsl, /agent -> mcp\.bridge\b/);
});

test('context: externals and agent vanish when their source is absent', () => {
  const d = variant((r) => {
    rmSource(r, 'host/src/pg/mod.rs'); rmSource(r, 'host/src/oidc.rs'); rmSource(r, 'host/src/egress.rs');
    rm(r, 'host/src/pg'); rm(r, 'host/src/telemetry'); rm(r, 'docker-compose.openbao.yml');
    rmSource(r, 'cli/src/mcp/mod.rs'); rmSource(r, 'cli/src/mcp/tools.rs'); rm(r, 'cli/src/mcp');
  });
  const dsl = gen(d);
  for (const id of ['idp', 'postgres', 'origins', 'otel', 'secrets', 'agent', 'mcp']) {
    assert.doesNotMatch(block(dsl, dsl.indexOf('\nmodel {')), new RegExp(`^\\s*${id} = `, 'm'), id);
  }
  assert.doesNotMatch(dsl, /BridgeComponents/);
  assert.match(dsl, /^\s*client = person/m);
  assert.match(dsl, /^\s*author = person/m);
});

test('system description is the first README prose paragraph, at most 160 chars', () => {
  assert.match(gen(FULL), /restactd = softwareSystem "restactd" "Mini is a tiny REST:ACT style host/);
  assert.doesNotMatch(gen(FULL), /Second paragraph that must not appear/);
  const d = variant((r) => fs.writeFileSync(path.join(r, 'README.md'), `# T\n\n${'word '.repeat(80)}\n`));
  const m = /restactd = softwareSystem "restactd" "([^"]*)"/.exec(gen(d));
  assert.ok(m && m[1].length > 0 && m[1].length <= 160, `len ${m?.[1].length}`);
});

test('containers: host tech carries the Wasmtime version; runners, store, conformance present when sources exist', () => {
  const dsl = gen(FULL);
  const line = /^\s*host = container .*$/m.exec(dsl)[0];
  assert.match(line, /Rust · Wasmtime 49\.0\.3/);
  assert.doesNotMatch(line, /1\.2\.3/, 'the crate version is not shown');
  assert.doesNotMatch(line, /restactd \d/);
  for (const id of ['verbs', 'jsRunner', 'pyRunner', 'store']) assert.match(dsl, new RegExp(`^\\s*${id} = container`, 'm'), id);
  assert.match(dsl, /^\s*conformance = softwareSystem/m);
  assert.match(dsl, /store = container .*"Memory or disk"/);
  assert.match(dsl, /^\s*bridge = container/m);
  const d = variant((r) => { rm(r, 'examples/py-runner'); rm(r, 'conformance'); });
  const dsl2 = gen(d);
  assert.doesNotMatch(dsl2, /^\s*pyRunner = /m);
  assert.doesNotMatch(dsl2, /^\s*conformance = /m);
  assert.match(dsl2, /^\s*jsRunner = /m);
});

test('host components: one per non-test module, tests/bin excluded, dirs collapsed', () => {
  const host = containerBlock(gen(FULL), 'host');
  const names = comps(host).map((c) => c.name).sort();
  assert.deepEqual(names, ['caps', 'discovery', 'egress', 'executor', 'invoke', 'lib', 'oidc', 'pg', 'store', 'telemetry', 'util']);
  for (const bad of ['invoke_tests', 'it', 'tool', 'mem', 'tests', 'bin']) assert.ok(!names.includes(bad), bad);
});

test('host components: a module the crate root declares under #[cfg(test)] is excluded', () => {
  const d = variant((r) => {
    fs.writeFileSync(path.join(r, 'host/src/testkit.rs'), '//! Shared test helpers.\n');
    fs.writeFileSync(path.join(r, 'host/src/probe.rs'), '//! A probe.\n');
    fs.appendFileSync(path.join(r, 'host/src/lib.rs'), '\n#[cfg(test)]\nmod testkit;\n#[cfg(test)]\npub(crate) mod probe;\n');
  });
  const names = comps(containerBlock(gen(d), 'host')).map((c) => c.name);
  for (const bad of ['testkit', 'probe']) assert.ok(!names.includes(bad), bad);
  assert.ok(names.includes('util'), 'ungated modules stay');
});

test('component description is the first //! line, quotes escaped', () => {
  const host = comps(containerBlock(gen(FULL), 'host'));
  assert.equal(host.find((c) => c.name === 'invoke').desc, 'Invocation plane.');
  assert.equal(host.find((c) => c.name === 'store').desc, 'Object store.');
  assert.equal(host.find((c) => c.name === 'caps').desc, "Capability 'gate' checks.");
});

test('groups follow concept-node priority; ungrouped go to Support; empty groups omitted', () => {
  const g = groups(containerBlock(gen(FULL), 'host'));
  assert.deepEqual(g, {
    'HTTP surface': ['egress', 'invoke', 'lib'], // invoke is listed by http-surface AND capability-confinement: first wins
    'Execution engine': ['executor'],
    'Capability confinement': ['caps'],
    'Executor backends': ['pg', 'store'],
    Discovery: ['discovery'],
    Support: ['oidc', 'telemetry', 'util'],
  });
  const d = variant((r) => { rm(r, 'host/src/util.rs'); rm(r, 'host/src/oidc.rs'); rm(r, 'host/src/telemetry'); });
  const g2 = groups(containerBlock(gen(d), 'host'));
  assert.ok(!('Support' in g2));
  assert.ok(!viewKeys(gen(d)).includes('HostSupport'));
});

test('edges: an arrow is a non-test use, labelled plain uses; test code, test files and the crate-root mapping add none', () => {
  // W = 100: only `use` arrows survive, and every one is Minor at that W.
  assert.deepEqual(edges(gen(FULL, 100)).sort(), [
    'discovery->util:uses*',
    'executor->caps:uses*',
    'executor->store:uses*',
    'invoke->caps:uses*',
    'invoke->executor:uses*',
    'lib->invoke:uses*', // the crate root is the component `lib`
    'lib->store:uses*',
    'oidc->store:uses*', // through the crate-root re-export `pub use crate::store::Store`
    'pg->store:uses*', // `use super::store::Store`
  ]);
  // never an arrow, at any W: a #[cfg(test)] use (executor->oidc), a #[cfg(test)] mod with 40 references
  // (egress->util), a `*_tests.rs` file (invoke->discovery), `tests/` and `bin/` (neither lands on `lib`),
  // a store file importing its own module (store->store).
  const all = edges(gen(FULL, 1)).join('\n');
  for (const bad of ['executor->oidc', 'egress->util', 'invoke->discovery', 'lib->executor', 'lib->util', 'store->store']) {
    assert.ok(!all.includes(bad), `${bad} in\n${all}`);
  }
  assert.doesNotMatch(gen(FULL, 1), /restactd\.host\.(invoke_tests|tests|bin|it|tool|mem)\b/);
});

test('edges: a test file below a module adds no arrow, whatever its depth', () => {
  const d = variant((r) => {
    const put = (rel, use) => {
      const f = path.join(r, rel);
      fs.mkdirSync(path.dirname(f), { recursive: true });
      fs.writeFileSync(f, `//! Test code.\n${use}\n`);
    };
    put('host/src/store/mem_tests.rs', 'use crate::discovery::Doc;');
    put('host/src/pg/events/replay_tests.rs', 'use crate::discovery::Doc;');
    put('host/src/telemetry/tests/deep.rs', 'use crate::caps::Gate;');
    put('host/src/telemetry/span_tests/deep.rs', 'use crate::store::Store;');
    put('cli/src/route/nested_tests.rs', 'use crate::host::Host;');
    put('cli/src/mcp/client/nested_tests.rs', 'use crate::mcp::tools::Tool;');
  });
  assert.deepEqual(edges(gen(d)), edges(gen(FULL)));
  assert.deepEqual(coreEdges(gen(d)), coreEdges(gen(FULL)));
  assert.deepEqual(bridgeEdges(gen(d)), bridgeEdges(gen(FULL)));
});

test('edges: a qualified-only pair is an arrow iff its weight reaches W (34 references below the default 35, 35 at it)', () => {
  const at = (w) => edges(gen(FULL, w)).filter((e) => e.startsWith('telemetry->'));
  assert.deepEqual(edges(gen(FULL)).filter((e) => e.startsWith('telemetry->')), ['telemetry->discovery:uses'], 'default W is 35');
  assert.deepEqual(at(35), ['telemetry->discovery:uses']);
  assert.deepEqual(at(34).sort(), ['telemetry->discovery:uses', 'telemetry->util:uses']);
  assert.deepEqual(at(36), [], '35 references fall short of 36');
  assert.deepEqual(at(100), []);
});

test('edges: --min-weight only decides Minor on a use arrow, and weight is use leaves plus qualified paths', () => {
  const minor = (dsl) => edges(dsl).filter((e) => e.endsWith('*')).length;
  // weights: executor->store, pg->store, oidc->store 1; invoke->caps 2; discovery->util, invoke->executor,
  // lib->invoke, lib->store 3; executor->caps 9; telemetry->util 34, telemetry->discovery 35.
  assert.equal(edges(gen(FULL, 1)).length, 11);
  assert.equal(minor(gen(FULL, 1)), 0);
  assert.equal(edges(gen(FULL, 3)).length, 11);
  assert.equal(minor(gen(FULL, 3)), 4);
  assert.equal(edges(gen(FULL, 100)).length, 9, 'the qualified-only pairs fall away');
  assert.equal(minor(gen(FULL, 100)), 9);
  assert.equal(minor(gen(FULL)), 9, 'at the default 35 only telemetry->discovery is strong');
  const dsl = gen(FULL);
  assert.match(viewBody(dsl, 'HostComponents'), /exclude \* -> \* where tag is #Minor/);
  assert.doesNotMatch(viewBody(dsl, 'HostHttpSurface'), /Minor/);
  assert.doesNotMatch(viewBody(dsl, 'BridgeComponents'), /#Minor/);
});

test('edges: the bridge and the client core never carry Minor, at any W', () => {
  for (const w of [undefined, 1, 5, 100]) {
    const dsl = gen(FULL, w);
    for (const e of [...coreEdges(dsl), ...bridgeEdges(dsl)]) assert.ok(!e.endsWith('*'), `W=${w}: ${e}`);
    assert.ok(coreEdges(dsl).includes('host->route:uses'), `W=${w}: a core use arrow stays`);
    assert.ok(bridgeEdges(dsl).includes('tools->client:uses'), `W=${w}: a bridge use arrow stays (super::)`);
  }
  assert.deepEqual(coreEdges(gen(FULL)), ['host->route:uses'], 'five qualified references are below the default W');
  assert.deepEqual(bridgeEdges(gen(FULL)), ['tools->client:uses']);
  assert.deepEqual(coreEdges(gen(FULL, 5)).sort(), ['host->route:uses', 'route->host:uses']);
  assert.deepEqual(bridgeEdges(gen(FULL, 5)).sort(), ['client->tools:uses', 'tools->client:uses']);
  assert.doesNotMatch(viewBody(gen(FULL, 100), 'ClientCoreComponents'), /exclude/);
});

test('edges: nothing crosses between the bridge and the core, and the bridge module root is no source', () => {
  // mcp/client.rs uses crate::host, but that is the hand-written `mcp.bridge -> cli.core` relationship.
  for (const w of [undefined, 1, 100]) {
    const dsl = gen(FULL, w);
    assert.doesNotMatch(dsl, /mcp\.bridge\.\w+ -> cli\.core/);
    assert.doesNotMatch(dsl, /cli\.core\.\w+ -> mcp\.bridge/);
    assert.doesNotMatch(dsl, /mcp\.bridge\.(mod|mcp) /);
  }
});

test('CLI: --min-weight needs a non-negative integer', () => {
  for (const args of [['--min-weight', 'abc'], ['--min-weight', '-1'], ['--min-weight', '2.5'], ['--min-weight', ''], ['--min-weight']]) {
    const r = cli('--root', FULL, ...args, '--stdout');
    assert.equal(r.status, 2, args.join(' '));
    assert.ok(r.stderr.includes('--min-weight'), `${args.join(' ')}: ${r.stderr}`);
    assert.equal(r.stdout, '');
  }
});

test('CLI: --wiring, and --min-calls, are unknown arguments', () => {
  for (const flag of ['--wiring', '--min-calls']) {
    const r = cli('--root', FULL, flag, '8', '--stdout');
    assert.equal(r.status, 2, flag);
    assert.ok(r.stderr.includes(`unknown argument: ${flag}`), `${flag}: ${r.stderr}`);
    assert.equal(r.stdout, '');
  }
});

const INTERNAL = [/\bADR-?\d/i, /#\d+/, /spec\/decisions/, /\bD\d+\b/, /\bM\d+\b/, /\bT\d+[a-z]?\.\d+/, /SEC-\w+/, /DESIGN\.md|CLAUDE\.md/, /\bPhase \d/, /[Mm]ilestone/, /amendment §/, /\bspike\b/i];
const looksClean = (d) =>
  !INTERNAL.some((r) => r.test(d)) && !/^[\s—–:,;.\-)]/.test(d) && (d.match(/\(/g) ?? []).length === (d.match(/\)/g) ?? []).length;

test('descriptions: first sentence of the first doc paragraph, wrapped lines joined', () => {
  const d = variant((r) => fs.writeFileSync(path.join(r, 'host/src/wrap.rs'), '//! Registers things across\n//! two wrapped lines. More text here.\n//!\n//! Second paragraph.\n'));
  assert.equal(comps(containerBlock(gen(d), 'host')).find((c) => c.name === 'wrap').desc, 'Registers things across two wrapped lines.');
  const e = variant((r) => fs.writeFileSync(path.join(r, 'host/src/abbr.rs'), '//! Reads e.g. the config and vs. the cache. Next.\n'));
  assert.equal(comps(containerBlock(gen(e), 'host')).find((c) => c.name === 'abbr').desc, 'Reads e.g. the config and vs. the cache.');
});

test('descriptions: docs-site/c4-descriptions.json overrides a module, by crate', () => {
  const d = variant((r) => {
    fs.mkdirSync(path.join(r, 'docs-site'), { recursive: true });
    fs.writeFileSync(path.join(r, 'docs-site/c4-descriptions.json'), JSON.stringify({ host: { invoke: 'Runs a verb "now".' }, mcp: { tools: 'Tool catalog.' } }));
  });
  const dsl = gen(d);
  assert.equal(comps(containerBlock(dsl, 'host')).find((c) => c.name === 'invoke').desc, "Runs a verb 'now'.");
  assert.equal(comps(block(dsl, /^\s*bridge = container/m.exec(dsl).index)).find((c) => c.name === 'tools').desc, 'Tool catalog.');
});

test('descriptions: one line, at most 120 characters, a longer one ends with an ellipsis', () => {
  const long = 'Resolves every incoming request path against the registered routes and then dispatches the matching handler with the caller identity attached to it';
  const d = variant((r) => {
    fs.writeFileSync(path.join(r, 'host/src/longdoc.rs'), `//! ${long}.\n`);
    fs.mkdirSync(path.join(r, 'docs-site'), { recursive: true });
    fs.writeFileSync(path.join(r, 'docs-site/c4-descriptions.json'), JSON.stringify({ host: { invoke: `${long} and more.` } }));
  });
  const cs = comps(containerBlock(gen(d), 'host'));
  for (const n of ['longdoc', 'invoke']) {
    const desc = cs.find((c) => c.name === n).desc;
    assert.ok(desc.length <= 120, `${n}: ${desc.length}`);
    assert.ok(desc.endsWith('…'), n);
    assert.doesNotMatch(desc, /\n/);
  }
  for (const c of cs) assert.ok(c.desc.length <= 120, c.name);
});

test('component descriptions are scrubbed of internal references', () => {
  const cases = [
    ['Invocation plane (ADR-0094).', 'Invocation plane.'],
    ['Plane, see ADR-0094 and ADR-0012.', 'Plane.'],
    ['Gate checks #45 here.', 'Gate checks here.'],
    ['Reads restact#123 data.', 'Reads data.'],
    ['Seeds (see spec/decisions/0001-x.md) the store.', 'Seeds the store.'],
    ['The document (GET /openapi.json), ADR-0054.', 'The document (GET /openapi.json).'],
    ['Empty () parens', 'Empty parens'],
    ['ADR-0094', ''],
    ['Plain text stays.', 'Plain text stays.'],
    ['D4/D5/D7: the delegation record.', 'The delegation record.'],
    ['M9 task 4, DESIGN.md D26: file-root confinement.', 'File-root confinement.'],
    ['Poison-free lock helpers (SEC-H1).', 'Poison-free lock helpers.'],
    ['Per-tenant quotas (Milestone C-3, draft §Security: denial-of-wallet).', 'Per-tenant quotas.'],
    ['In-memory registry (Phase 1 spike, hardened in Phase 4 Milestone A).', 'In-memory registry.'],
    ['amendment §8 — the budget spend plane.', 'The budget spend plane.'],
    ['— the mediated outbound call.', 'The mediated outbound call.'],
    ['Schedules and subscriptions (as resources ( — the', 'Schedules and subscriptions'],
    ['Bridge configuration (see CLAUDE.md \'Configuration surface\').', 'Bridge configuration.'],
    ['Part 2 (T24b.71): the llm dispatch.', 'Part 2: the llm dispatch.'],
  ];
  for (const [i, o] of cases) assert.equal(scrubInternal(i), o, i);
  const d = variant((r) => fs.writeFileSync(path.join(r, 'host/src/scrub.rs'), '//! Scrubbed plane (ADR-0094), see restact#12.\n'));
  assert.equal(comps(containerBlock(gen(d), 'host')).find((c) => c.name === 'scrub').desc, 'Scrubbed plane.');
});

test('views: exact key set', () => {
  assert.deepEqual(viewKeys(gen(FULL)).sort(), [
    'BridgeComponents', 'ClientCoreComponents', 'Containers', 'DockerDeployment', 'HostCapabilityConfinement', 'HostComponents', 'HostDiscovery',
    'HostExecutionEngine', 'HostExecutorBackends', 'HostHttpSurface', 'HostSupport', 'SystemContext',
  ]);
});

test('views: every view has autoLayout; non-group views use include *', () => {
  const dsl = gen(FULL);
  for (const k of viewKeys(dsl)) assert.match(viewBody(dsl, k), /autoLayout/, k);
  for (const k of ['SystemContext', 'Containers', 'BridgeComponents']) assert.match(viewBody(dsl, k), /include \*/, k);
});

const inc = (dsl, k) => [...viewBody(dsl, k).matchAll(/include\s+restactd\.host\.(\w+)/g)].map((m) => m[1]).sort();
const exc = (dsl, k) => [...viewBody(dsl, k).matchAll(/exclude restactd\.host\.(\w+) -> restactd\.host\.(\w+)/g)].map((m) => m[1] + '->' + m[2]).sort();

test('group view: members plus only neighbours joined by a non-Minor edge', () => {
  const dsl = gen(FULL, 9); // strong: executor->caps (9), telemetry->util (34), telemetry->discovery (35)
  assert.deepEqual(inc(dsl, 'HostHttpSurface'), ['egress', 'invoke', 'lib']);
  assert.deepEqual(inc(dsl, 'HostExecutionEngine'), ['caps', 'executor']);
  assert.deepEqual(inc(dsl, 'HostDiscovery'), ['discovery', 'telemetry']);
  const d3 = gen(FULL, 3); // weak: executor->store (1), invoke->caps (2), pg->store (1), oidc->store (1)
  assert.deepEqual(inc(d3, 'HostHttpSurface'), ['egress', 'executor', 'invoke', 'lib', 'store']);
  assert.deepEqual(inc(d3, 'HostDiscovery'), ['discovery', 'telemetry', 'util']);
});

test('group view: Minor edges touching a non-member are excluded by endpoint pair; member-member edges stay', () => {
  const d3 = gen(FULL, 3);
  assert.match(d3, /^\s*restactd\.host\.executor -> restactd\.host\.store "uses" #Minor/m);
  assert.deepEqual(exc(d3, 'HostHttpSurface'), ['executor->store']);
  assert.deepEqual(exc(d3, 'HostExecutionEngine'), ['invoke->caps']);
  assert.deepEqual(exc(d3, 'HostDiscovery'), []);
  assert.deepEqual(exc(gen(FULL, 9), 'HostSupport'), ['discovery->util']);
  const all = gen(FULL, 100); // every arrow Minor, so no neighbours at all
  assert.deepEqual(inc(all, 'HostHttpSurface'), ['egress', 'invoke', 'lib']);
  assert.deepEqual(exc(all, 'HostHttpSurface'), []);
});

test('a group over 12 members splits into numbered views by sorted module name', () => {
  const d = variant((r) => {
    for (let i = 0; i < 14; i++) fs.writeFileSync(path.join(r, `host/src/zz${String(i).padStart(2, '0')}.rs`), `//! Module ${i}.\n`);
  });
  const dsl = gen(d, 100); // no strong arrow, so no neighbour joins a view
  const keys = viewKeys(dsl).filter((k) => k.startsWith('HostSupport'));
  assert.deepEqual(keys.sort(), ['HostSupport1', 'HostSupport2']);
  // LikeC4 treats slashes in titles as folder separators.
  assert.match(viewBody(dsl, 'HostSupport1'), /title "Support \(1 of 2\)"/);
  for (const key of viewKeys(dsl)) assert.match(viewBody(dsl, key), /description ".+"/, key);
  const m1 = inc(dsl, 'HostSupport1'), m2 = inc(dsl, 'HostSupport2');
  assert.equal(m1.length + m2.length, 17); // oidc, telemetry, util + 14
  assert.ok(m1.length <= 12 && m2.length <= 12);
  assert.ok(m1.every((n) => !m2.includes(n)));
  assert.ok(!viewKeys(dsl).includes('HostSupport'));
});

test('restact mcp components come from cli/src/mcp, without the module root', () => {
  const dsl = gen(FULL);
  const m = /^\s*bridge = container/m.exec(dsl);
  const names = comps(block(dsl, m.index)).map((c) => c.name).sort();
  assert.deepEqual(names, ['client', 'tools']);
  assert.match(dsl, /mcp\.bridge\.tools -> mcp\.bridge\.client "uses"$/m, 'a bridge arrow is never Minor');
});

test('client core: the bridge builds on the core and still calls the host itself', () => {
  const dsl = gen(FULL);
  const m = /^\s*core = container/m.exec(dsl);
  assert.deepEqual(comps(block(dsl, m.index)).map((c) => c.name).sort(), ['host', 'route'], 'the bridge module and lib.rs are not core components');
  assert.match(dsl, /^\s*mcp\.bridge -> restactd\.host "Calls verbs" { technology "HTTP" }$/m);
  assert.match(dsl, /^\s*mcp\.bridge -> cli\.core "Uses HTTP client" { technology "Rust crate" }$/m);
  assert.match(dsl, /^\s*mcp\.bridge -> cli\.core\.host "Uses HTTP client" { technology "Rust crate" }$/m);
  assert.doesNotMatch(dsl, /cli\.core(\.\w+)? -> restactd\.host/);
  assert.ok(viewKeys(dsl).includes('ClientCoreComponents'));
  assert.doesNotMatch(viewBody(dsl, 'ClientCoreComponents'), /exclude/, 'core edges are never hidden as Minor');
  assert.match(dsl, /agent -> mcp\.bridge "Calls tools"/);
  assert.match(viewBody(dsl, 'SystemContext'), /exclude cli\b/);
  const noHost = variant((r) => rm(r, 'cli/src/host.rs'));
  const nh = gen(noHost);
  assert.match(nh, /^\s*mcp\.bridge -> cli\.core "Uses HTTP client" { technology "Rust crate" }$/m);
  assert.doesNotMatch(nh, /cli\.core\.host/, 'no edge to a host module the core does not have');
  const noBridge = gen(variant((r) => { rmSource(r, 'cli/src/mcp/mod.rs'); rmSource(r, 'cli/src/mcp/tools.rs'); rm(r, 'cli/src/mcp'); }));
  assert.match(noBridge, /^\s*cli = softwareSystem/m);
  assert.doesNotMatch(noBridge, /mcp\.bridge|agent/);
  assert.ok(!viewKeys(noBridge).includes('BridgeComponents'));
});

test('deployment: compose services and Dockerfile become deployment nodes', () => {
  const dsl = gen(FULL);
  assert.match(dsl, /^deployment \{/m);
  assert.match(dsl, /instanceOf restactd\.host/);
  assert.match(dsl, /instanceOf restactd\.jsRunner/);
  assert.match(viewBody(dsl, 'DockerDeployment'), /include image\.\*/);
  for (const n of ['postgres', 'node-a', 'openbao']) assert.ok(dsl.includes('= composeService "' + n + '"'), n);
  const real = generate({ root: REPO_ROOT, themePath: THEME });
  assert.match(real, /node-a -> postgres /);
  assert.match(real, /node-b -> postgres /);
  assert.match(real, /host -> openbao /);
  assert.match(real, /token-writer -> host ".*shared volume/);
  assert.doesNotMatch(block(real, real.indexOf('\ndeployment {')), /\/data\b/);
  const odd = variant((r) => fs.appendFileSync(path.join(r, 'docker-compose.openbao.yml'), '  9.db:\n  _service_0:\n'));
  const services = [...gen(odd).matchAll(/^\s*([a-zA-Z_][\w-]*) = composeService /gm)].map((m) => m[1]);
  assert.equal(new Set(services).size, 5, 'Compose names map to distinct LikeC4 IDs');
  const d = variant((r) => { rm(r, 'Dockerfile'); rm(r, 'docker-compose.postgres.yml'); rm(r, 'docker-compose.openbao.yml'); });
  assert.ok(!viewKeys(gen(d)).includes('DockerDeployment'));
});

test('minimal repo generates (no mcp, no externals, no deployment)', () => {
  const dsl = gen(MINIMAL);
  assert.match(dsl, /HostComponents/);
  assert.deepEqual(groups(containerBlock(dsl, 'host')), { 'HTTP surface': ['lib'] });
  assert.ok(!viewKeys(dsl).includes('BridgeComponents'));
});

test('deterministic and sorted', () => {
  const a = gen(FULL), b = gen(FULL);
  assert.equal(a, b);
  const cp = variant();
  assert.equal(gen(cp), a, 'independent of checkout location');
  const e = [...a.matchAll(/^\s*restactd\.host\.\w+ -> .*$/gm)].map((m) => m[0].trim());
  assert.deepEqual(e, [...e].sort());
  assert.doesNotMatch(a, /\d{4}-\d{2}-\d{2}T\d{2}:/, 'no timestamps');
});

test('missing required sources: exit 2 naming the path', () => {
  for (const [rmPath, needle] of [
    ['README.md', 'README.md'], ['host/Cargo.toml', 'host/Cargo.toml'], ['host/src', 'host/src'],
    ['docs/architecture/subsystems', 'docs/architecture/subsystems'],
  ]) {
    const d = variant((r) => rm(r, rmPath));
    const r = cli('--root', d, '--stdout');
    assert.equal(r.status, 2, `${rmPath}: ${r.stderr}`);
    assert.ok(r.stderr.includes(needle), `${rmPath}: stderr=${r.stderr}`);
  }
  const d = variant((r) => rm(r, 'docs/architecture/subsystems'));
  assert.throws(() => gen(d), /docs\/architecture\/subsystems/);
});

test('groups: a sources path that does not exist is an error naming the note and the path', () => {
  const d = variant((r) => {
    const note = path.join(r, 'docs/architecture/subsystems/capability-confinement.md');
    fs.writeFileSync(note, fs.readFileSync(note, 'utf8').replace('sources:\n', 'sources:\n  - path: host/src/missing.rs\n'));
  });
  const r = cli('--root', d, '--stdout');
  assert.equal(r.status, 2, r.stderr);
  assert.ok(r.stderr.includes('capability-confinement'), r.stderr);
  assert.ok(r.stderr.includes('host/src/missing.rs'), r.stderr);
  assert.equal(r.stdout, '');
  assert.throws(() => gen(d), (e) => e.message.includes('capability-confinement') && e.message.includes('host/src/missing.rs'));
  // a note that is not one of the groups is checked too
  const e = variant((r2) => {
    const note = path.join(r2, 'docs/architecture/subsystems/mcp-bridge.md');
    fs.writeFileSync(note, fs.readFileSync(note, 'utf8').replace('sources:\n', 'sources:\n  - path: cli/src/gone.rs\n'));
  });
  assert.throws(() => gen(e), (x) => x.message.includes('mcp-bridge') && x.message.includes('cli/src/gone.rs'));
});

test('groups: only the frontmatter `sources:` list counts; a `- path:` line in the body is ignored', () => {
  const d = variant((r) => {
    const note = path.join(r, 'docs/architecture/subsystems/discovery-gated-features.md');
    // an existing module that must not move into Discovery, and a path that does not exist and must not be an error
    fs.appendFileSync(note, '\n- path: host/src/oidc.rs\n  - path: host/src/not-a-file.rs\n\n```yaml\nsources:\n  - path: host/src/util.rs\n```\n');
  });
  const g = groups(containerBlock(gen(d), 'host'));
  assert.deepEqual(g.Discovery, ['discovery']);
  assert.deepEqual(g.Support, ['oidc', 'telemetry', 'util']);
});

test('CLI: --stdout prints the DSL; the default out is under root; --min-weight reaches the arrows', () => {
  const d = variant();
  const so = cli('--root', d, '--stdout');
  assert.equal(so.status, 0, so.stderr);
  assert.match(so.stdout, /HostComponents/);
  const r = cli('--root', d);
  assert.equal(r.status, 0, r.stderr);
  const out = path.join(d, 'docs/architecture/c4/workspace.c4');
  assert.equal(fs.readFileSync(out, 'utf8'), so.stdout);
  assert.equal(so.stdout, gen(d), 'the CLI default is the library default (W = 35)');
  const custom = path.join(d, 'x/y/w.c4');
  assert.equal(cli('--root', d, '--out', custom, '--min-weight', '2').status, 0);
  // at W = 2 the weight-1 arrows are Minor: executor->store, pg->store, oidc->store
  assert.equal(edges(fs.readFileSync(custom, 'utf8')).filter((e) => e.endsWith('*')).length, 3);
});

// Smoke: the real repo, always (the scanner needs no cache).
test('smoke: real repo generates >= 10 host components, lib has arrows, and no graft is named', () => {
  const dsl = generate({ root: REPO_ROOT, themePath: THEME });
  assert.match(dsl, /HostComponents/);
  assert.ok(comps(containerBlock(dsl, 'host')).length >= 10);
  assert.ok(edges(dsl).some((e) => e.startsWith('lib->')), 'the crate root is no longer an island');
  assert.doesNotMatch(dsl, /graft/i);
  const all = [...comps(containerBlock(dsl, 'host')), ...comps(block(dsl, /^\s*bridge = container/m.exec(dsl).index))];
  for (const c of all) assert.ok(looksClean(c.desc.replace(/\\"/g, '"')), `${c.name}: ${c.desc}`);
});

test('styles: deployment nodes are styled; each view carries its chosen autoLayout keyword', () => {
  const dsl = gen(FULL);
  assert.match(dsl, /deploymentNode dockerImage \{/);
  assert.match(dsl, /deploymentNode composeService \{/);
  for (const k of viewKeys(dsl)) {
    const dir = ['SystemContext', 'BridgeComponents', 'HostCapabilityConfinement'].includes(k) ? 'TopBottom' : 'LeftRight';
    assert.ok(viewBody(dsl, k).includes(`autoLayout ${dir}`), k);
  }
  assert.doesNotMatch(dsl, /\\"/, 'no escaped double quotes anywhere');
});

const hex = (name) => new RegExp(`--c4-${name}:\\s*(#[0-9a-f]{6})`).exec(fs.readFileSync(THEME, 'utf8'))[1];

test('palette: LikeC4 derives its native styles from theme base colours', () => {
  const dsl = gen(FULL);
  for (const [role, token] of Object.entries({ actor: 'person-line', normal: 'element-line', outside: 'external-line', accent: 'focus-line', arrow: 'edge' })) {
    assert.ok(dsl.includes('color ' + role + ' ' + hex(token)), role);
    assert.ok(dsl.includes('color ' + role + ' }'), role);
  }
  assert.match(dsl, /element person \{ style \{ shape person color actor/);
  assert.match(dsl, /style element\.tag = #External \{ border dashed color outside/);
  assert.match(dsl, /style element\.tag = #Focus \{ color accent/);
});

test('palette: only restactd and the host have the focus tag', () => {
  const uses = gen(FULL).split('\n').filter((l) => /#Focus/.test(l) && /=\s*(softwareSystem|container|component|person)\b/.test(l));
  assert.equal(uses.length, 2, uses.join('\n'));
  assert.ok(uses.some((l) => /^\s*restactd = softwareSystem/.test(l)));
  assert.ok(uses.some((l) => /^\s*host = container/.test(l)));
});

test('palette: a missing token is an error naming it; so is a missing theme file', () => {
  const d = mkTmp('theme-');
  const css = fs.readFileSync(THEME, 'utf8').replace(/\s*--c4-edge-label:[^;]*;/, '');
  const f = path.join(d, 'theme.css');
  fs.writeFileSync(f, css);
  assert.throws(() => generate({ root: FULL, themePath: f }), /--c4-edge-label/);
  assert.throws(() => generate({ root: FULL, themePath: path.join(d, 'none.css') }), /none\.css/);
  const r = cli('--root', FULL, '--theme', f, '--stdout');
  assert.equal(r.status, 2);
  assert.match(r.stderr, /--c4-edge-label/);
});

test('palette: the exported palette is parsed from the theme, not hard-coded', () => {
  const p = readPalette(THEME);
  assert.equal(p.focusLine, hex('focus-line'));
  assert.equal(Object.keys(p).length, 13);
});

test('--check: passes on the committed file, fails on drift or a missing file, and never writes', () => {
  const d = variant();
  const committed = path.join(d, 'docs/architecture/c4/workspace.c4');
  const missing = cli('--root', d, '--check');
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /workspace\.c4/);
  assert.match(missing.stderr, /make c4-gen/);
  assert.equal(fs.existsSync(committed), false, '--check must not write the file');
  assert.equal(cli('--root', d).status, 0);
  const ok = cli('--root', d, '--check');
  assert.equal(ok.status, 0, ok.stderr);
  const before = fs.readFileSync(committed, 'utf8');
  fs.writeFileSync(committed, before.replace(/host = container/, 'host = container /* drift */'));
  const bad = cli('--root', d, '--check');
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /drift/i);
  assert.match(bad.stderr, /make c4-gen/);
  assert.match(bad.stderr, /line \d+/, 'names the first differing line');
  fs.writeFileSync(committed, before);
  assert.equal(cli('--root', d, '--check').status, 0);
});

test('--check: a missing source is exit 2, not a drift report', () => {
  const d = variant();
  assert.equal(cli('--root', d).status, 0);
  rm(d, 'docs/architecture/subsystems');
  const r = cli('--root', d, '--check');
  assert.equal(r.status, 2);
  assert.ok(r.stderr.includes('docs/architecture/subsystems'), r.stderr);
  assert.doesNotMatch(r.stderr, /drift/i);
});

test('output is byte-identical across runs', () => {
  const d = variant();
  const first = cli('--root', d, '--stdout');
  assert.equal(first.status, 0, first.stderr);
  assert.match(first.stdout, /HostComponents/);
  assert.equal(cli('--root', d, '--stdout').stdout, first.stdout);
});

test('system description ends on a sentence boundary when one fits under the cap', () => {
  const two = 'First sentence is short and clear. Second sentence adds a little more detail here.';
  const long = `${'Word '.repeat(10).trim()} one. ${'more '.repeat(40).trim()} two.`;
  const get = (body) => {
    const d = variant((r) => fs.writeFileSync(path.join(r, 'README.md'), `# T\n\n${body}\n`));
    return /restactd = softwareSystem "restactd" "([^"]*)"/.exec(gen(d))[1];
  };
  assert.equal(get(two), two);
  assert.equal(get(long), 'Word Word Word Word Word Word Word Word Word Word one.');
  const noBoundary = get(`${'word '.repeat(60).trim()}.`);
  assert.ok(noBoundary.length <= 160 && noBoundary.endsWith('…'));
});

test('HostComponents overview includes only modules joined by a non-minor edge', () => {
  const dsl = gen(FULL);
  const body = viewBody(dsl, 'HostComponents');
  assert.doesNotMatch(body, /include \*/);
  const inc = [...body.matchAll(/include restactd\.host\.(\w+)/g)].map((m) => m[1]);
  assert.ok(inc.length > 0 && inc.length < comps(containerBlock(dsl, 'host')).length);
  const strong = new Set();
  for (const m of dsl.matchAll(/^\s*restactd\.host\.(\w+) -> restactd\.host\.(\w+) "[^"]*"\s*$/gm)) { strong.add(m[1]); strong.add(m[2]); }
  assert.deepEqual([...inc].sort(), [...strong].sort());
  const bare = variant(null, MINIMAL);
  assert.match(viewBody(gen(bare), 'HostComponents'), /include \*/, 'no strong edge: fall back to everything');
});

test('descriptions: a "system" entry in c4-descriptions.json replaces the README-derived system description', () => {
  const d = variant((r) => {
    fs.mkdirSync(path.join(r, 'docs-site'), { recursive: true });
    fs.writeFileSync(path.join(r, 'docs-site/c4-descriptions.json'), JSON.stringify({ system: 'A short chosen description.' }));
  });
  assert.match(gen(d), /restactd = softwareSystem "restactd" "A short chosen description\."/);
});

test('system description is scrubbed of internal references, from the README and from the override', () => {
  const get = (readme, over) => {
    const d = variant((r) => {
      fs.writeFileSync(path.join(r, 'README.md'), `# T\n\n${readme}\n`);
      if (over) {
        fs.mkdirSync(path.join(r, 'docs-site'), { recursive: true });
        fs.writeFileSync(path.join(r, 'docs-site/c4-descriptions.json'), JSON.stringify({ system: over }));
      }
    });
    return /restactd = softwareSystem "restactd" "([^"]*)"/.exec(gen(d))[1];
  };
  assert.equal(get('A host for verbs (ADR-0094) over HTTP.'), 'A host for verbs over HTTP.');
  assert.equal(get('Plain.', 'Chosen (see spec/decisions/0001-x.md) text.'), 'Chosen text.');
});
