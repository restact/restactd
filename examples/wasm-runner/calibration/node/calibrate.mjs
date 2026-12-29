// Node 22 calibration of the wasm-runner pair, the counterpart of harness/tests/calibrate.rs:
//   node --expose-gc calibrate.mjs --run run1 [--only validate,hash,fuel,bulk,d13]
// Writes ../runs/<run>/node-<item>.json. Needs `npm run transpile` and the harness's
// `calibrate_export_inputs` test first (see README.md). Memory figures: the core memories'
// byte length after the call (they never shrink, so that is the instance's peak, and it must equal
// the native harness's figure) and process.memoryUsage() before and after, which is what an isolate
// limit would count.
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { cpus } from 'node:os';
import { join } from 'node:path';
import { isTrap, trappedRecord } from '../trapped.mjs';
import { here, load, frame, runScript, parseEnvelope, MODE_RUN, MODE_VALIDATE, MIB } from './lib.mjs';
import { settled } from './imports/fuel.js';
import { BULK_FIXTURES, BULK_REPEATS } from '../bulk.mjs';

const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i > 0 ? process.argv[i + 1] : d; };
const runId = arg('run', 'scratch');
const only = arg('only', '').split(',').filter(Boolean);
const nameFilter = arg('filter', '');
// The adversarial shapes are the workerd driver's; `--adversarial` runs them here too.
const withAdversarial = process.argv.includes('--adversarial');
const outDir = join(here, '..', 'runs', runId);
mkdirSync(outDir, { recursive: true });
const gc = () => { if (!globalThis.gc) throw new Error('run with node --expose-gc'); globalThis.gc(); };
const load1 = () => Number(readFileSync('/proc/loadavg', 'utf8').split(' ')[0]);
const mib = (n) => +(n / MIB).toFixed(3);
const min = (a) => Math.min(...a);
const input = (f) => new Uint8Array(readFileSync(join(here, 'inputs', f)));
const manifest = () => JSON.parse(readFileSync(join(here, 'inputs', 'manifest.json'), 'utf8'));

const compiler = await load('compiler');
const runner = await load('runner');

/** One frame into a fresh instance: time, linear memory, and the process's memory before and after. */
function call(comp, f) {
  gc();
  const m0 = process.memoryUsage();
  const t = performance.now();
  const x = comp.fresh();
  let out;
  try { out = { ok: x.invoke(f) }; } catch (e) { out = { trapped: isTrap(e), err: e.payload ? `${e.payload.code}: ${String(e.payload.message).slice(0, 80)}` : String(e).slice(0, 120) }; }
  const wall = performance.now() - t;
  const m1 = process.memoryUsage();
  return { out, wall, linear: x.linearBytes(), mem: { heapUsed: m1.heapUsed - m0.heapUsed, external: m1.external - m0.external, arrayBuffers: m1.arrayBuffers - m0.arrayBuffers, rss: m1.rss - m0.rss } };
}

/** The first (cold) call, then warm repeats; a long call gets one repeat. */
function timed(comp, f, warm = 3) {
  const first = call(comp, f);
  const times = [first.wall];
  const n = first.wall > 20_000 ? 1 : first.wall > 5_000 ? 2 : warm;
  for (let i = 0; i < n; i++) {
    const again = call(comp, f);
    if (again.linear !== first.linear) throw new Error(`linear memory differs between identical calls: ${first.linear} vs ${again.linear}`);
    times.push(again.wall);
  }
  return { first, cold_ms: times[0], warm_ms: min(times.slice(1)), times_ms: times };
}

const items = {
  // VALIDATE at the sizes of the native run, with the shapes' functions.
  validate() {
    return manifest().filter((m) => m.name.includes(nameFilter) && (withAdversarial || !m.adversarial)).map((m) => {
      const wasm = input(m.file);
      const r = timed(compiler, frame(MODE_VALIDATE, wasm));
      const row = { name: m.name, bytes: m.bytes, functions: m.functions, cold_ms: r.cold_ms, warm_ms: r.warm_ms, times_ms: r.times_ms,
        linear_bytes: r.first.linear, linear_pages: Math.ceil(r.first.linear / 65536), linear_mib: mib(r.first.linear), process_delta_bytes: r.first.mem };
      if (r.first.out.ok) {
        const e = parseEnvelope(r.first.out.ok);
        Object.assign(row, { accepted: true, artifact_bytes: e.artifact.length, sha256: Buffer.from(e.sha256).toString('hex') });
      } else Object.assign(row, { accepted: false, error: r.first.out.err }, r.first.out.trapped && trappedRecord(undefined)); // no stderr is captured here, so no host answer
      console.error(`  validate ${m.name}: ${JSON.stringify(row).slice(0, 300)}`);
      return row;
    });
  },

  // RUN with a wrong expected hash (hashes, then stops) minus RUN with a bad header version (stops
  // before hashing); both copy the same frame in.
  hash() {
    const noise = (n) => { const b = new Uint8Array(n); let s = 0x9e3779b9; for (let i = 0; i < n; i++) { s = (Math.imul(s, 1664525) + 1013904223) >>> 0; b[i] = s >>> 24; } return b; };
    return [1, 4, 8, 16].map((m) => {
      const art = noise(m * MIB);
      const hashed = frame(MODE_RUN, runScript(art, { sha256: new Uint8Array(32).fill(0xee) }));
      const skipped = frame(MODE_RUN, runScript(art, { sha256: new Uint8Array(32).fill(0xee), version: 9 }));
      for (const f of [hashed, skipped]) call(runner, f); // warm the instance's code
      const a = [], b = [];
      let ans = {};
      for (let i = 0; i < 9; i++) {
        const x = call(runner, hashed); a.push(x.wall); ans.hash = x.out.err;
        const y = call(runner, skipped); b.push(y.wall); ans.skip = y.out.err;
      }
      const row = { artifact_mib: m, hash_arm_ms: min(a), skip_arm_ms: min(b), hash_ms: min(a) - min(b), hash_ms_per_mib: (min(a) - min(b)) / m, hash_arm_all_ms: a, skip_arm_all_ms: b, answers: ans };
      console.error(`  hash ${m} MiB: ${JSON.stringify(row).slice(0, 200)}`);
      return row;
    });
  },

  // Inner fuel per second: a verb that loops until its fuel is spent, at two fuel amounts.
  fuel() {
    return ['burn-spin.wasm', 'burn-mixed.wasm'].map((f) => {
      const v = call(compiler, frame(MODE_VALIDATE, input(f)));
      const e = parseEnvelope(v.out.ok);
      const runs = [200_000_000n, 1_200_000_000n].map((fuel) => {
        const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, fuel }));
        call(runner, fr);
        const rs = [0, 1, 2].map(() => call(runner, fr));
        return { fuel: Number(fuel), time_ms: min(rs.map((r) => r.wall)), times_ms: rs.map((r) => r.wall), answer: rs[0].out.err };
      });
      const [r1, r2] = runs;
      return { verb: f, runs, fuel_per_second_slope: (r2.fuel - r1.fuel) / ((r2.time_ms - r1.time_ms) / 1000), fuel_per_second_large_run: r2.fuel / (r2.time_ms / 1000) };
    });
  },

  // One bulk operation per frame, each a stretch of work Wasmtime checks no fuel in: the time of the frame and the fuel
  // it settled with, so the fuel it was charged.
  bulk() {
    return BULK_FIXTURES.filter((b) => b.name.includes(nameFilter)).map((b) => {
      const v = call(compiler, frame(MODE_VALIDATE, input(b.file)));
      if (!v.out.ok) throw new Error(`${b.name}: VALIDATE refused the fixture: ${v.out.err}`);
      const e = parseEnvelope(v.out.ok);
      const grant = 10_000_000_000n;
      const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, fuel: grant, memory: BigInt(b.capMiB) * BigInt(MIB) }));
      const times = [], charged = [];
      for (let i = 0; i < BULK_REPEATS; i++) {
        settled.left = null;
        const r = call(runner, fr);
        if (!r.out.ok) throw new Error(`${b.name}: the fixture did not return: ${r.out.err}`);
        if (settled.left == null) throw new Error(`${b.name}: the frame never settled`);
        times.push(r.wall);
        charged.push(Number(grant - BigInt(settled.left)));
      }
      if (new Set(charged).size !== 1) throw new Error(`${b.name}: the fuel charged differs between identical calls: ${charged}`);
      console.error(`  bulk ${b.name}: ${min(times).toFixed(1)} ms, ${charged[0]} fuel`);
      return { name: b.name, time_ms: min(times), times_ms: times, fuel_charged: charged[0] };
    });
  },

  // The echo verb (a 1 MiB component) under a 32 MiB inner cap with a 12 MiB input.
  d13() {
    const v = call(compiler, frame(MODE_VALIDATE, input('echo-1MiB.wasm')));
    const e = parseEnvelope(v.out.ok);
    return [[32, 12], [32, 0]].map(([cap, inMib]) => {
      const data = new Uint8Array(inMib * MIB).fill(0x61);
      const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, memory: BigInt(cap) * BigInt(MIB) }), data);
      const r = timed(runner, fr);
      const ok = r.first.out.ok;
      return { name: `echo, ${cap} MiB cap, ${inMib} MiB input`, artifact_bytes: e.artifact.length, ok: !!ok, answer_bytes: ok?.length, error: r.first.out.err,
        linear_bytes: r.first.linear, linear_pages: Math.ceil(r.first.linear / 65536), linear_mib: mib(r.first.linear), process_delta_bytes: r.first.mem, cold_ms: r.cold_ms, warm_ms: r.warm_ms, times_ms: r.times_ms };
    });
  },
};

const meta = { node: process.version, v8: process.versions.v8, cpu: cpus()[0].model, jco: JSON.parse(readFileSync(join(here, 'node_modules/@bytecodealliance/jco/package.json'), 'utf8')).version,
  module_compile_ms: { compiler: compiler.compileMs, runner: runner.compileMs },
  sha256: JSON.parse(readFileSync(join(here, 'gen/PAIR.json'), 'utf8')) };
for (const [name, fn] of Object.entries(items)) {
  if (only.length && !only.includes(name)) continue;
  const l0 = load1();
  const data = fn();
  writeFileSync(join(outDir, `node-${name}.json`), JSON.stringify({ item: `node-${name}`, load1_start: l0, load1_end: load1(), meta, data }, null, 2));
  console.error(`node-${name} written (load ${l0} -> ${load1()})`);
}
