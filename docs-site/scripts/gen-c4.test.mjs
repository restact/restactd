// Tests for gen-c4.mjs (see CONTRACT.md). Run: node --test docs-site/scripts/*.test.mjs
import { test } from 'node:test';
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

function variant(mutate, src = FULL) {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), 'genc4-'));
  fs.cpSync(src, d, { recursive: true });
  const tp = path.join(d, 'docs-site/src/styles');
  fs.mkdirSync(tp, { recursive: true });
  fs.copyFileSync(path.join(HERE, 'fixtures/gen-c4/theme.css'), path.join(tp, 'theme.css'));
  mutate?.(d);
  return d;
}
const THEME = path.join(HERE, 'fixtures/gen-c4/theme.css');
const gen = (root, minCalls) =>
  generate({ root, wiringPath: path.join(root, 'wiring.json'), themePath: THEME, ...(minCalls ? { minCalls } : {}) });
const cli = (...args) => spawnSync(process.execPath, [GEN, ...args], { encoding: 'utf8' });
const rm = (d, p) => fs.rmSync(path.join(d, p), { recursive: true, force: true });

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
  for (const m of hostBlock.matchAll(/^\s*group "([^"]+)"\s*\{/gm)) out[m[1]] = comps(block(hostBlock, m.index)).map((c) => c.name);
  return out;
};
const viewKeys = (dsl) =>
  [...dsl.matchAll(/^\s*(?:systemContext|container|component|deployment)\b.*"([A-Za-z0-9]+)"\s*\{\s*$/gm)].map((m) => m[1]);
const viewBody = (dsl, key) => {
  const m = new RegExp(`^\\s*(?:systemContext|container|component|deployment)\\b.*"${key}"\\s*\\{\\s*$`, 'm').exec(dsl);
  assert.ok(m, `view ${key} missing`);
  return block(dsl, m.index);
};
// Host edges as `a->b:label` (label with the Minor tag marked `*`).
const edges = (dsl) =>
  [...dsl.matchAll(/^\s*r_\w+ = restactd\.host\.(\w+) -> restactd\.host\.(\w+) "([^"]*)"(.*)$/gm)].map(
    (m) => `${m[1]}->${m[2]}:${m[3]}${/"Minor"/.test(m[4]) ? '*' : ''}`);

test('header says the file is generated', () => {
  const first = gen(FULL).split('\n')[0];
  assert.match(first, /^\/\/.*generated/i);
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
    rm(r, 'host/src/pg'); rm(r, 'host/src/oidc.rs'); rm(r, 'host/src/egress.rs');
    rm(r, 'host/src/telemetry'); rm(r, 'docker-compose.openbao.yml'); rm(r, 'mcp');
  });
  const dsl = gen(d);
  for (const id of ['idp', 'postgres', 'origins', 'otel', 'secrets', 'agent', 'mcp']) {
    assert.doesNotMatch(dsl, new RegExp(`^\\s*${id} = `, 'm'), id);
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
  assert.equal(host.find((c) => c.name === 'caps').desc, "Capability 'gate' checks."); // a double quote would break the Mermaid export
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

test('edges: the set is graft imports (extracted) between included modules, weighted by calls of any confidence, labelled plain uses', () => {
  assert.deepEqual(edges(gen(FULL)).sort(), [
    'discovery->util:uses*',
    'executor->caps:uses',
    'executor->store:uses*', // import with no calls at all
    'invoke->caps:uses*',
    'invoke->executor:uses*',
    'lib->invoke:uses*',
    'lib->store:uses*',
  ]);
  // not edges: inferred-only calls (executor->util), inferred imports (discovery->caps), same-module, tests, off-disk
  assert.doesNotMatch(gen(FULL, 1), /executor -> restactd\.host\.util|discovery -> restactd\.host\.caps|ghost/);
});

test('edges: --min-calls only decides which edges the overview HostComponents hides (Minor tag)', () => {
  const minor = (dsl) => edges(dsl).filter((e) => e.endsWith('*')).length;
  assert.equal(edges(gen(FULL, 1)).length, 7);
  assert.equal(minor(gen(FULL, 1)), 1);
  assert.equal(minor(gen(FULL, 3)), 2);
  assert.equal(minor(gen(FULL, 100)), 7);
  const dsl = gen(FULL);
  assert.match(viewBody(dsl, 'HostComponents'), /exclude "relationship\.tag==Minor"/);
  assert.doesNotMatch(viewBody(dsl, 'HostHttpSurface'), /Minor/);
  assert.match(viewBody(dsl, 'BridgeComponents'), /exclude "relationship\.tag==Minor"/);
  assert.doesNotMatch(gen(FULL, 1), /mcp\.bridge\.tools -> mcp\.bridge\.client .*Minor/);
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

test('edges naming a module that is not on disk are ignored', () => {
  assert.doesNotMatch(gen(FULL, 1), /ghost/);
});

test('views: exact key set', () => {
  assert.deepEqual(viewKeys(gen(FULL)).sort(), [
    'BridgeComponents', 'Containers', 'DockerDeployment', 'HostCapabilityConfinement', 'HostComponents', 'HostDiscovery',
    'HostExecutionEngine', 'HostExecutorBackends', 'HostHttpSurface', 'HostSupport', 'SystemContext',
  ]);
});

test('views: every view has autoLayout; non-group views use include *', () => {
  const dsl = gen(FULL);
  for (const k of viewKeys(dsl)) assert.match(viewBody(dsl, k), /autoLayout/, k);
  for (const k of ['SystemContext', 'Containers', 'BridgeComponents']) assert.match(viewBody(dsl, k), /include \*/, k);
});

const inc = (dsl, k) => [...viewBody(dsl, k).matchAll(/include\s+restactd\.host\.(\w+)/g)].map((m) => m[1]).sort();
const exc = (dsl, k) => [...viewBody(dsl, k).matchAll(/exclude\s+(r_\w+)/g)].map((m) => m[1]).sort();

test('group view: members plus only neighbours joined by a non-Minor edge', () => {
  const dsl = gen(FULL); // min-calls 8: only executor->caps is strong
  assert.deepEqual(inc(dsl, 'HostHttpSurface'), ['egress', 'invoke', 'lib']);
  assert.deepEqual(inc(dsl, 'HostDiscovery'), ['discovery']);
  assert.deepEqual(inc(dsl, 'HostExecutionEngine'), ['caps', 'executor']);
  const d3 = gen(FULL, 3); // weak: executor->store (0), invoke->caps (2)
  assert.deepEqual(inc(d3, 'HostHttpSurface'), ['egress', 'executor', 'invoke', 'lib', 'store']);
  assert.deepEqual(inc(d3, 'HostDiscovery'), ['discovery', 'util']);
});

test('group view: Minor edges touching a non-member are excluded by relationship id; member-member edges stay', () => {
  const d3 = gen(FULL, 3);
  assert.match(d3, /^\s*r_executor_store = restactd\.host\.executor -> restactd\.host\.store "uses"/m);
  assert.deepEqual(exc(d3, 'HostHttpSurface'), ['r_executor_store']);
  assert.deepEqual(exc(d3, 'HostDiscovery'), []);
  const all = gen(FULL, 100); // every edge Minor, so no neighbours at all
  assert.deepEqual(inc(all, 'HostHttpSurface'), ['egress', 'invoke', 'lib']);
  assert.deepEqual(exc(all, 'HostHttpSurface'), []);
});

test('a group over 12 members splits into numbered views by sorted module name', () => {
  const d = variant((r) => {
    for (let i = 0; i < 14; i++) fs.writeFileSync(path.join(r, `host/src/zz${String(i).padStart(2, '0')}.rs`), `//! Module ${i}.\n`);
  });
  const dsl = gen(d);
  const keys = viewKeys(dsl).filter((k) => k.startsWith('HostSupport'));
  assert.deepEqual(keys.sort(), ['HostSupport1', 'HostSupport2']);
  const m1 = inc(dsl, 'HostSupport1'), m2 = inc(dsl, 'HostSupport2');
  assert.equal(m1.length + m2.length, 17); // oidc, telemetry, util + 14
  assert.ok(m1.length <= 12 && m2.length <= 12);
  assert.ok(m1.every((n) => !m2.includes(n)));
  assert.ok(!viewKeys(dsl).includes('HostSupport'));
});

test('restact-mcp components come from mcp/src', () => {
  const dsl = gen(FULL);
  const m = /^\s*bridge = container/m.exec(dsl);
  const names = comps(block(dsl, m.index)).map((c) => c.name).sort();
  assert.deepEqual(names, ['client', 'main', 'tools']);
  assert.match(dsl, /mcp\.bridge\.main -> mcp\.bridge\.tools "uses"(?: "" "Minor")?$/m);
  assert.match(dsl, /mcp\.bridge\.tools -> mcp\.bridge\.client "uses"(?: "" "Minor")?$/m);
});

test('client core: with cli/, the bridge builds on the core and still calls the host itself', () => {
  const d = variant((r) => {
    fs.mkdirSync(path.join(r, 'cli/src'), { recursive: true });
    fs.writeFileSync(path.join(r, 'cli/Cargo.toml'), '[package]\nname = "fixture-restact"\nversion = "0.1.0"\n\n[workspace]\n');
    for (const f of ['lib', 'testing', 'route', 'host']) fs.writeFileSync(path.join(r, `cli/src/${f}.rs`), `//! The ${f} module.\n`);
  });
  const dsl = gen(d);
  const m = /^\s*core = container/m.exec(dsl);
  assert.deepEqual(comps(block(dsl, m.index)).map((c) => c.name).sort(), ['host', 'route']);
  assert.match(dsl, /^\s*mcp\.bridge -> restactd\.host "Calls verbs" "HTTP"$/m);
  assert.match(dsl, /^\s*mcp\.bridge -> cli\.core "Builds on" "Rust crate"$/m);
  assert.match(dsl, /^\s*mcp\.bridge -> cli\.core\.host "Makes its HTTP calls through" "Rust crate"$/m);
  assert.doesNotMatch(dsl, /cli\.core(\.\w+)? -> restactd\.host/);
  assert.ok(viewKeys(dsl).includes('ClientCoreComponents'));
  assert.doesNotMatch(viewBody(dsl, 'ClientCoreComponents'), /exclude/, 'core edges are never hidden as Minor');
  assert.match(viewBody(dsl, 'SystemContext'), /^\s*include agent$/m, 'the agent is shown beside the bridge');
  assert.match(viewBody(gen(FULL), 'SystemContext'), /^\s*include agent$/m);
  const noHost = variant((r) => {
    fs.mkdirSync(path.join(r, 'cli/src'), { recursive: true });
    fs.writeFileSync(path.join(r, 'cli/Cargo.toml'), '[package]\nname = "fixture-restact"\nversion = "0.1.0"\n\n[workspace]\n');
    fs.writeFileSync(path.join(r, 'cli/src/route.rs'), '//! The route module.\n');
  });
  const nh = gen(noHost);
  assert.match(nh, /^\s*mcp\.bridge -> cli\.core "Builds on" "Rust crate"$/m);
  assert.doesNotMatch(nh, /cli\.core\.host/, 'no edge to a host module the core does not have');
  const plain = gen(FULL);
  assert.match(plain, /^\s*mcp\.bridge -> restactd\.host "Calls verbs" "HTTP"$/m);
  assert.doesNotMatch(plain, /cli\.core/);
  assert.ok(!viewKeys(plain).includes('ClientCoreComponents'));
});

test('deployment: compose services and Dockerfile become deployment nodes', () => {
  const dsl = gen(FULL);
  for (const n of ['postgres', 'node-a', 'openbao']) assert.match(dsl, new RegExp(`deploymentNode "${n}"`), n);
  const d = variant((r) => { rm(r, 'Dockerfile'); rm(r, 'docker-compose.postgres.yml'); rm(r, 'docker-compose.openbao.yml'); });
  assert.ok(!viewKeys(gen(d)).includes('DockerDeployment'));
});

test('minimal repo generates (no mcp, no externals, no deployment)', () => {
  const dsl = generate({ root: MINIMAL, wiringPath: path.join(MINIMAL, 'wiring.json'), themePath: THEME });
  assert.match(dsl, /HostComponents/);
  assert.deepEqual(groups(containerBlock(dsl, 'host')), { 'HTTP surface': ['lib'] });
  assert.ok(!viewKeys(dsl).includes('BridgeComponents'));
});

test('deterministic and sorted', () => {
  const a = gen(FULL), b = gen(FULL);
  assert.equal(a, b);
  const cp = variant();
  assert.equal(gen(cp), a, 'independent of checkout location');
  const e = [...a.matchAll(/^\s*r_\w+ = restactd\.host\.\w+ -> .*$/gm)].map((m) => m[0].trim());
  assert.deepEqual(e, [...e].sort());
  assert.doesNotMatch(a, /\d{4}-\d{2}-\d{2}T\d{2}:/, 'no timestamps');
});

test('missing required sources: exit 2 naming the path', () => {
  for (const [rmPath, needle] of [
    ['README.md', 'README.md'], ['host/Cargo.toml', 'host/Cargo.toml'], ['host/src', 'host/src'],
    ['docs/graft-concepts', 'graft-concepts'], ['mcp/src', 'mcp/src'],
  ]) {
    const d = variant((r) => rm(r, rmPath));
    const r = cli('--root', d, '--wiring', path.join(d, 'wiring.json'), '--stdout');
    assert.equal(r.status, 2, `${rmPath}: ${r.stderr}`);
    assert.ok(r.stderr.includes(needle), `${rmPath}: stderr=${r.stderr}`);
  }
});

test('missing wiring.json: exit 2, names the path and make graft-build', () => {
  const d = variant((r) => rm(r, 'wiring.json'));
  const r = cli('--root', d, '--stdout');
  assert.equal(r.status, 2);
  assert.match(r.stderr, /make graft-build/);
  assert.ok(r.stderr.includes('wiring.json'));
  assert.throws(() => generate({ root: d, wiringPath: path.join(d, 'wiring.json'), themePath: THEME }), /wiring\.json/);
});

test('CLI: --stdout prints the DSL; default wiring and out are under root', () => {
  const d = variant((r) => {
    fs.mkdirSync(path.join(r, 'graft/.graph'), { recursive: true });
    fs.renameSync(path.join(r, 'wiring.json'), path.join(r, 'graft/.graph/wiring.json'));
  });
  const so = cli('--root', d, '--stdout');
  assert.equal(so.status, 0, so.stderr);
  assert.match(so.stdout, /HostComponents/);
  const r = cli('--root', d);
  assert.equal(r.status, 0, r.stderr);
  const out = path.join(d, 'docs/architecture/c4/workspace.dsl');
  assert.equal(fs.readFileSync(out, 'utf8'), so.stdout);
  const custom = path.join(d, 'x/y/w.dsl');
  assert.equal(cli('--root', d, '--out', custom, '--min-calls', '2').status, 0);
  assert.equal(edges(fs.readFileSync(custom, 'utf8')).filter((e) => e.endsWith('*')).length, 1);
});

// Smoke: the real repo. The worktree has no graft cache unless one is built or GEN_C4_SMOKE_WIRING points at one.
const realWiring = process.env.GEN_C4_SMOKE_WIRING || path.join(REPO_ROOT, 'graft/.graph/wiring.json');
test('smoke: real repo generates >= 10 host components',
  { skip: fs.existsSync(realWiring) ? false : `no ${realWiring} (run make graft-build or set GEN_C4_SMOKE_WIRING)` },
  () => {
    const dsl = generate({ root: REPO_ROOT, wiringPath: realWiring, themePath: THEME });
    assert.match(dsl, /HostComponents/);
    assert.ok(comps(containerBlock(dsl, 'host')).length >= 10);
    const all = [...comps(containerBlock(dsl, 'host')), ...comps(block(dsl, /^\s*bridge = container/m.exec(dsl).index))];
    for (const c of all) assert.ok(looksClean(c.desc.replace(/\\"/g, '"')), `${c.name}: ${c.desc}`);
  });

test('styles: deployment nodes are styled; each view carries its chosen autoLayout keyword', () => {
  const dsl = gen(FULL);
  assert.match(dsl, /element "Deployment Node" \{/);
  assert.match(dsl, /element "Infrastructure Node" \{/);
  for (const [k, dir] of Object.entries({ SystemContext: 'tb', Containers: 'tb', HostComponents: 'tb', HostCapabilityConfinement: 'lr', DockerDeployment: 'tb' })) {
    assert.match(viewBody(dsl, k), new RegExp(`autoLayout ${dir}\\b`), k);
  }
  assert.doesNotMatch(dsl, /\\"/, 'no escaped double quotes anywhere');
});

const hex = (name) => new RegExp(`--c4-${name}:\\s*(#[0-9a-f]{6})`).exec(fs.readFileSync(THEME, 'utf8'))[1];
const styleOf = (dsl, tag) => new RegExp(`element "${tag}" \\{([^}]*)\\}`).exec(dsl)[1];

test('palette: element styles come from the --c4-* tokens in the theme file', () => {
  const dsl = gen(FULL);
  assert.match(styleOf(dsl, 'Person'), new RegExp(`background ${hex('person')}[\\s\\S]*stroke ${hex('person-line')}`));
  assert.match(styleOf(dsl, 'Container'), new RegExp(`background ${hex('element')}[\\s\\S]*stroke ${hex('element-line')}`));
  assert.match(styleOf(dsl, 'External'), new RegExp(`background ${hex('external')}[\\s\\S]*stroke ${hex('external-line')}`));
  assert.match(styleOf(dsl, 'External'), /border dashed/);
  assert.match(dsl, new RegExp(`relationship "Relationship" \\{[^}]*color ${hex('edge')}`));
  for (const tag of ['Person', 'Software System', 'Container', 'Component']) assert.match(styleOf(dsl, tag), new RegExp(`color ${hex('ink')}`), tag);
  assert.match(styleOf(dsl, 'External'), new RegExp(`color ${hex('ink-soft')}`), 'external text is the soft ink');
});

test('palette: the focus colour marks only the restactd system and host, and no other element', () => {
  const dsl = gen(FULL);
  assert.match(styleOf(dsl, 'Focus'), new RegExp(`stroke ${hex('focus-line')}`));
  const uses = dsl.split('\n').filter((l) => /"Focus"/.test(l) && /=\s*(softwareSystem|container|component|person)\b/.test(l));
  assert.equal(uses.length, 2, uses.join('\n'));
  assert.ok(uses.some((l) => /^\s*restactd = softwareSystem/.test(l)));
  assert.ok(uses.some((l) => /^\s*host = container/.test(l)));
  const others = dsl.split(hex('focus-line')).length - 1;
  assert.equal(others, 1, 'the focus line colour appears in one style only');
});

test('palette: a missing token is an error naming it; so is a missing theme file', () => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), 'theme-'));
  const css = fs.readFileSync(THEME, 'utf8').replace(/\s*--c4-edge-label:[^;]*;/, '');
  const f = path.join(d, 'theme.css');
  fs.writeFileSync(f, css);
  assert.throws(() => generate({ root: FULL, wiringPath: path.join(FULL, 'wiring.json'), themePath: f }), /--c4-edge-label/);
  assert.throws(() => generate({ root: FULL, wiringPath: path.join(FULL, 'wiring.json'), themePath: path.join(d, 'none.css') }), /none\.css/);
  const r = cli('--root', FULL, '--wiring', path.join(FULL, 'wiring.json'), '--theme', f, '--stdout');
  assert.equal(r.status, 2);
  assert.match(r.stderr, /--c4-edge-label/);
});

test('palette: the exported palette is parsed from the theme, not hard-coded', () => {
  const p = readPalette(THEME);
  assert.equal(p.focusLine, hex('focus-line'));
  assert.equal(Object.keys(p).length, 13);
});

const wired = () => variant((r) => {
  fs.mkdirSync(path.join(r, 'graft/.graph'), { recursive: true });
  fs.renameSync(path.join(r, 'wiring.json'), path.join(r, 'graft/.graph/wiring.json'));
});

test('--check: passes on the committed file, fails on drift or a missing file, and never writes', () => {
  const d = wired();
  const committed = path.join(d, 'docs/architecture/c4/workspace.dsl');
  const missing = cli('--root', d, '--check');
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /workspace\.dsl/);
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
  const d = wired();
  assert.equal(cli('--root', d).status, 0);
  fs.rmSync(path.join(d, 'graft/.graph/wiring.json'));
  const r = cli('--root', d, '--check');
  assert.equal(r.status, 2);
  assert.match(r.stderr, /make graft-build/);
});

test('output is byte-identical across runs', () => {
  const d = wired();
  const a = cli('--root', d, '--stdout').stdout;
  assert.equal(cli('--root', d, '--stdout').stdout, a);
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
  for (const m of dsl.matchAll(/^\s*r_\w+ = restactd\.host\.(\w+) -> restactd\.host\.(\w+) "[^"]*"\s*$/gm)) { strong.add(m[1]); strong.add(m[2]); }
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
