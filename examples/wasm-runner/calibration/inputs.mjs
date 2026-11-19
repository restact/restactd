// The fingerprint of what decides the released wasm-runner pair's bytes. results.json records it (`pair_inputs`, written only by
// assemble.mjs), and `--check` fails when the committed tree's inputs no longer match, so a drifted pair is seen in CI and not at a release.
//   node inputs.mjs --check [--repo DIR] [--rev REV] [--results FILE]    exit 0 match, 1 differ or never recorded, 2 usage or git error
//   node inputs.mjs --print [--repo DIR] [--rev REV]                      the pair_inputs JSON
// Only committed content counts: everything is read from a git revision, never the working tree, so the value is the same on every machine.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const RESULTS = 'examples/wasm-runner/calibration/results.json';
const DOCKERFILE = 'release/build.Dockerfile';
export const STAGES = ['rust-toolchain', 'wasm-runner'];
const RUNNER = 'examples/wasm-runner/';
// tests/*.json are include_str!'d only under #[cfg(test)], so they never reach the release bytes.
const RUNNER_SKIPPED = ['calibration/', 'harness/', 'tests/'];
const RUNNER_SKIPPED_TOP = ['README.md', 'clippy.toml'];
const SINGLE_FILES = ['host/src/wasm_exec/component_count.rs', 'scripts/release/wasm-runner-inner.sh'];
// Directories and files git is asked about; `isFileInput` then picks the inputs among them.
export const PATHSPECS = [RUNNER, 'wit/', ...SINGLE_FILES, DOCKERFILE];

class Fail extends Error {}

// Only *.wit under wit/ is read by the bindings generator.
const isFileInput = (p) => SINGLE_FILES.includes(p) || (p.startsWith('wit/') && p.endsWith('.wit'))
  || (p.startsWith(RUNNER) && !RUNNER_SKIPPED.some((d) => p.startsWith(RUNNER + d)) && !RUNNER_SKIPPED_TOP.some((f) => p === RUNNER + f));

function git(repo, args, { allowFail = false } = {}) {
  try {
    return execFileSync('git', ['-C', repo, ...args], { encoding: 'utf8', maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'pipe'] });
  } catch (e) {
    if (allowFail) return null;
    throw new Fail(`git ${args.join(' ')} failed in ${repo}: ${String(e.stderr || e.message).trim()}`);
  }
}

export const repoRoot = (dir) => git(dir, ['rev-parse', '--show-toplevel']).trim();

const sha256 = (text) => createHash('sha256').update(text).digest('hex');
const sorted = (o) => Object.fromEntries(Object.entries(o).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));

/** The text of a stage: its FROM line to the line before the next FROM, without blank lines, comment lines or trailing whitespace. */
export function stageText(dockerfile, name) {
  const lines = dockerfile.split('\n');
  const starts = lines.flatMap((l, i) => (/^\s*FROM\s/i.test(l) ? [i] : []));
  for (const [n, i] of starts.entries()) {
    const m = lines[i].match(/^\s*FROM\s+.*\sAS\s+(\S+)\s*$/i);
    if (m?.[1].toLowerCase() !== name) continue;
    return lines.slice(i, starts[n + 1] ?? lines.length).map((l) => l.trimEnd()).filter((l) => l.trim() !== '' && !l.trimStart().startsWith('#')).join('\n');
  }
  throw new Fail(`${DOCKERFILE} has no stage named ${name}`);
}

export function pairInputs({ repo, rev = 'HEAD' }) {
  const files = {};
  for (const rec of git(repo, ['ls-tree', '-r', '-z', '--full-tree', '--end-of-options', rev, '--', ...PATHSPECS]).split('\0').filter(Boolean)) {
    const [meta, path] = [rec.slice(0, rec.indexOf('\t')), rec.slice(rec.indexOf('\t') + 1)];
    const oid = meta.split(' ')[2];
    if (isFileInput(path)) files[path] = oid;
  }
  for (const f of SINGLE_FILES) if (!(f in files)) throw new Fail(`${f} is not in ${rev}`);
  const docker = git(repo, ['show', '--end-of-options', `${rev}:${DOCKERFILE}`], { allowFail: true });
  if (docker === null) throw new Fail(`${DOCKERFILE} is not in ${rev}`);
  const stages = Object.fromEntries(STAGES.map((s) => [s, sha256(stageText(docker, s))]));
  const canonical = JSON.stringify({ files: Object.entries(sorted(files)), stages: Object.entries(sorted(stages)) });
  return { sha256: sha256(canonical), files: sorted(files), stages: sorted(stages) };
}

/** Input paths (repo-relative) with uncommitted changes, untracked ones included. */
export function dirtyPairInputs({ repo }) {
  const toks = git(repo, ['status', '--porcelain', '-z', '--untracked-files=all', '--', ...PATHSPECS]).split('\0').filter(Boolean);
  const paths = new Set();
  for (let i = 0; i < toks.length; i++) {
    const xy = toks[i].slice(0, 2);
    paths.add(toks[i].slice(3));
    // A rename or copy carries its source path as the next token.
    if (/[RC]/.test(xy)) paths.add(toks[++i]);
  }
  return [...paths].filter((p) => isFileInput(p) || p === DOCKERFILE).sort();
}

const WAYS_OUT = `Two ways out:
  1. re-run the calibration (examples/wasm-runner/calibration/README.md, "A full re-run");
  2. if \`make release-runners\` builds the same sha256s as pair_sha256 (the change left the pair's bytes as they were), run the release anchors on that fresh build (the command is in docs/project/releasing.md, "The wasm-runner calibration") and fold them:
     node examples/wasm-runner/calibration/assemble.mjs --fold-anchors examples/wasm-runner/calibration/runs/anchors-release.json
     The anchors must come from a \`make release-runners\` of this head, not an earlier run; the release workflow's calibrated-pair check is the backstop.
Both record the new fingerprint through assemble.mjs. Never edit pair_inputs by hand.`;

function differences(recorded, now) {
  const out = [];
  for (const [label, a, b] of [['file', recorded.files ?? {}, now.files], ['stage', recorded.stages ?? {}, now.stages]]) {
    for (const k of Object.keys(b)) if (!(k in a)) out.push(`  added ${label}: ${k}`);
    for (const k of Object.keys(a)) if (!(k in b)) out.push(`  removed ${label}: ${k}`);
    for (const k of Object.keys(b)) if (k in a && a[k] !== b[k]) out.push(`  changed ${label}: ${k}`);
  }
  return out;
}

function check({ repo, rev, results }) {
  let text;
  try { text = results ? readFileSync(results, 'utf8') : null; } catch (e) { throw new Fail(`cannot read ${results}: ${e.code ?? e.message}`); }
  if (text === null) text = git(repo, ['show', '--end-of-options', `${rev}:${RESULTS}`], { allowFail: true });
  if (text === null) throw new Fail(`${RESULTS} is not in ${rev}`);
  let recorded;
  try { recorded = JSON.parse(text).pair_inputs; } catch (e) { throw new Fail(`${results ?? RESULTS} is not valid JSON: ${e.message}`); }
  if (typeof recorded?.sha256 !== 'string') {
    console.error(`results.json has no pair_inputs: the fingerprint of the pair's inputs was never recorded.\n${WAYS_OUT}`);
    return 1;
  }
  const now = pairInputs({ repo, rev });
  if (recorded.sha256 === now.sha256) {
    console.log(`the pair's inputs match results.json (${now.sha256.slice(0, 12)}: ${Object.keys(now.files).length} files, ${STAGES.length} Dockerfile stages)`);
    return 0;
  }
  const diff = differences(recorded, now);
  console.error(`the wasm-runner pair's inputs changed since results.json was recorded, so the measured pair may no longer be the one this tree builds:\n${diff.length ? diff.join('\n') : '  (the recorded paths agree; the recorded sha256 does not)'}\n${WAYS_OUT}`);
  return 1;
}

function main(argv) {
  const opts = {};
  const valued = ['repo', 'rev', 'results'];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--check' || a === '--print') opts.mode = a.slice(2);
    else if (a.startsWith('--') && valued.includes(a.slice(2))) {
      if (i + 1 >= argv.length) throw new Fail(`${a} needs a value`);
      opts[a.slice(2)] = argv[++i];
    } else throw new Fail(`unknown argument ${a}; usage: inputs.mjs --check|--print [--repo DIR] [--rev REV] [--results FILE]`);
  }
  if (!opts.mode) throw new Fail('usage: inputs.mjs --check|--print [--repo DIR] [--rev REV] [--results FILE]');
  const repo = opts.repo ?? repoRoot(process.cwd());
  const rev = opts.rev ?? 'HEAD';
  if (opts.mode === 'print') { console.log(JSON.stringify(pairInputs({ repo, rev }), null, 1)); return 0; }
  return check({ repo, rev, results: opts.results });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    process.exitCode = main(process.argv.slice(2));
  } catch (e) {
    console.error(`inputs.mjs: ${e instanceof Fail ? e.message : e.stack}`);
    process.exitCode = 2;
  }
}
