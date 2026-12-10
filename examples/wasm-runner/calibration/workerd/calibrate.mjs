// workerd calibration of the wasm-runner pair, the counterpart of ../node/calibrate.mjs:
//   node calibrate.mjs --run run1 [--only validate,hash,fuel,bulk,d13] [--filter NAME] [--port 9291]
// Starts workerd (worker.capnp) in a cgroup scope capped at 8 GiB, sends each frame over HTTP and
// times the round trip from outside the isolate (a Worker's own clocks do not advance during
// synchronous execution). Memory figures: the instance's linear memory (reported by the Worker; never
// shrinks, so it is the instance's peak) and the workerd process's resident set high-water mark
// around the call (VmHWM, reset before each call). Writes ../runs/<run>/workerd-<item>.json.
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { cpus } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { trappedRecord } from '../trapped.mjs';
import { frame, runScript, parseEnvelope, MODE_RUN, MODE_VALIDATE, MIB } from '../node/lib.mjs';
import { BULK_FIXTURES, BULK_REPEATS } from '../bulk.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const arg = (k, d) => { const i = process.argv.indexOf(`--${k}`); return i > 0 ? process.argv[i + 1] : d; };
const runId = arg('run', 'scratch');
const only = arg('only', '').split(',').filter(Boolean);
const nameFilter = arg('filter', '');
const port = Number(arg('port', '9291'));
const outDir = join(here, '..', 'runs', runId);
mkdirSync(outDir, { recursive: true });
const inputs = join(here, '..', 'node', 'inputs');
const input = (f) => new Uint8Array(readFileSync(join(inputs, f)));
const manifest = () => JSON.parse(readFileSync(join(inputs, 'manifest.json'), 'utf8'));
const load1 = () => Number(readFileSync('/proc/loadavg', 'utf8').split(' ')[0]);
const memAvailKiB = () => Number(readFileSync('/proc/meminfo', 'utf8').match(/^MemAvailable:\s+(\d+)/m)[1]);
const mib = (n) => +(n / MIB).toFixed(3);
const min = (a) => Math.min(...a);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const bin = join(here, 'node_modules/@cloudflare/workerd-linux-64/bin/workerd');

let server = null;
async function start() {
  server = spawn('systemd-run', ['--user', '--scope', '-q', '-p', 'MemoryMax=8G', '-p', 'MemorySwapMax=0', bin, 'serve', 'worker.capnp', '--socket-addr', `http=127.0.0.1:${port}`], { cwd: here, stdio: ['ignore', 'ignore', 'inherit'] });
  // Every wait is bounded and checks that workerd is still alive.
  for (let i = 0; i < 100; i++) {
    if (server.exitCode !== null) throw new Error(`workerd exited with ${server.exitCode}`);
    try { await fetch(`http://127.0.0.1:${port}/none`); return; } catch { await sleep(300); }
  }
  throw new Error('workerd did not answer within 30 s');
}
/** Kills workerd by PID and waits (at most 10 s) until it is gone, so the next one can bind the port. */
async function stop() {
  const s = server;
  server = null;
  if (!s || s.exitCode !== null) return;
  const gone = new Promise((r) => s.once('exit', r));
  try { process.kill(s.pid, 'SIGKILL'); } catch {}
  await Promise.race([gone, sleep(10_000)]);
}
const stopSync = () => { if (server && server.exitCode === null) { try { process.kill(server.pid, 'SIGKILL'); } catch {} } };
process.on('exit', stopSync);
for (const sig of ['SIGINT', 'SIGTERM']) process.on(sig, () => { stopSync(); process.exit(1); });

const status = (key) => Number(readFileSync(`/proc/${server.pid}/status`, 'utf8').match(new RegExp(`^${key}:\\s+(\\d+)`, 'm'))[1]) * 1024;
async function waitMem() { for (let i = 0; i < 120 && memAvailKiB() < 12_000_000; i++) await sleep(5000); }

/** One frame into a fresh instance in the Worker, timed over HTTP. A dead workerd (the cgroup cap) is a capped point. */
async function call(which, f) {
  if (!server || server.exitCode !== null) await start();
  try { writeFileSync(`/proc/${server.pid}/clear_refs`, '5'); } catch {}
  const rss0 = status('VmRSS');
  const t = performance.now();
  let res, body;
  try {
    res = await fetch(`http://127.0.0.1:${port}/${which}`, { method: 'POST', body: f });
    body = new Uint8Array(await res.arrayBuffer());
  } catch (e) {
    const wall = performance.now() - t;
    await stop();
    return { capped: true, wall, error: `workerd died: ${String(e.cause?.code ?? e).slice(0, 60)}` };
  }
  const wall = performance.now() - t;
  const out = res.status === 200 ? { ok: body } : (() => { try { const j = JSON.parse(new TextDecoder().decode(body)); return { err: `${j.code}: ${j.message}`.slice(0, 120), ...(j.trap && { trapped: true, stderr: j.stderr }) }; } catch { return { err: `HTTP ${res.status}` }; } })();
  return { out, wall, linear: Number(res.headers.get('x-linear-bytes')), rss_peak_delta: status('VmHWM') - rss0, rss_after: status('VmRSS') };
}

/** The first (cold) call, then warm repeats; a long call gets one repeat. */
async function timed(which, f, warm = 3) {
  // V8 keeps a big point's memory until it chooses to collect it; a fresh workerd keeps each point's resident set its own.
  if (server && server.exitCode === null && status('VmRSS') > 1.5 * 1024 * MIB) await stop();
  await waitMem();
  const first = await call(which, f);
  if (first.capped) return { first, cold_ms: first.wall, warm_ms: null, times_ms: [first.wall] };
  const times = [first.wall];
  const n = first.wall > 20_000 ? 1 : first.wall > 5_000 ? 2 : warm;
  for (let i = 0; i < n; i++) {
    const again = await call(which, f);
    if (again.capped) break;
    if (again.linear !== first.linear) throw new Error(`linear memory differs between identical calls: ${first.linear} vs ${again.linear}`);
    times.push(again.wall);
  }
  return { first, cold_ms: times[0], warm_ms: min(times.slice(1).length ? times.slice(1) : times), times_ms: times };
}

const items = {
  // VALIDATE at the sizes of the native run, with the shapes' functions and the adversarial shapes it accepts.
  async validate() {
    const rows = [];
    for (const m of manifest().filter((x) => x.name.includes(nameFilter))) {
      const r = await timed('compiler', frame(MODE_VALIDATE, input(m.file)));
      const row = { name: m.name, bytes: m.bytes, functions: m.functions, adversarial: !!m.adversarial, cold_ms: r.cold_ms, warm_ms: r.warm_ms, times_ms: r.times_ms };
      if (r.first.capped) Object.assign(row, { capped: '>8 GiB (capped)', error: r.first.error });
      else {
        Object.assign(row, { linear_bytes: r.first.linear, linear_pages: Math.ceil(r.first.linear / 65536), linear_mib: mib(r.first.linear), rss_peak_delta_bytes: r.first.rss_peak_delta, rss_peak_delta_mib: mib(r.first.rss_peak_delta) });
        if (r.first.out.ok) { const e = parseEnvelope(r.first.out.ok); Object.assign(row, { accepted: true, artifact_bytes: e.artifact.length, sha256: Buffer.from(e.sha256).toString('hex') }); }
        else Object.assign(row, { accepted: false, error: r.first.out.err }, r.first.out.trapped && trappedRecord(r.first.out.stderr ?? ''));
      }
      console.error(`  validate ${m.name}: ${JSON.stringify(row).slice(0, 300)}`);
      rows.push(row);
    }
    return rows;
  },

  // RUN with a wrong expected hash (hashes, then stops) minus RUN with a bad header version (stops
  // before hashing); both send the same frame, so the HTTP transfer cancels.
  async hash() {
    const noise = (n) => { const b = new Uint8Array(n); let s = 0x9e3779b9; for (let i = 0; i < n; i++) { s = (Math.imul(s, 1664525) + 1013904223) >>> 0; b[i] = s >>> 24; } return b; };
    const rows = [];
    for (const m of [1, 4, 8, 16]) {
      const art = noise(m * MIB);
      const hashed = frame(MODE_RUN, runScript(art, { sha256: new Uint8Array(32).fill(0xee) }));
      const skipped = frame(MODE_RUN, runScript(art, { sha256: new Uint8Array(32).fill(0xee), version: 9 }));
      for (const f of [hashed, skipped]) await call('runner', f);
      const a = [], b = [];
      const ans = {};
      for (let i = 0; i < 9; i++) {
        const x = await call('runner', hashed); a.push(x.wall); ans.hash = x.out?.err;
        const y = await call('runner', skipped); b.push(y.wall); ans.skip = y.out?.err;
      }
      const row = { artifact_mib: m, hash_arm_ms: min(a), skip_arm_ms: min(b), hash_ms: min(a) - min(b), hash_ms_per_mib: (min(a) - min(b)) / m, hash_arm_all_ms: a, skip_arm_all_ms: b, answers: ans };
      console.error(`  hash ${m} MiB: ${JSON.stringify(row).slice(0, 200)}`);
      rows.push(row);
    }
    return rows;
  },

  // Inner fuel per second: a verb that loops until its fuel is spent, at two fuel amounts.
  async fuel() {
    const rows = [];
    for (const f of ['burn-spin.wasm', 'burn-mixed.wasm']) {
      const e = parseEnvelope((await call('compiler', frame(MODE_VALIDATE, input(f)))).out.ok);
      const runs = [];
      for (const fuel of [200_000_000n, 1_200_000_000n]) {
        const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, fuel }));
        await call('runner', fr);
        const rs = [await call('runner', fr), await call('runner', fr), await call('runner', fr)];
        runs.push({ fuel: Number(fuel), time_ms: min(rs.map((r) => r.wall)), times_ms: rs.map((r) => r.wall), answer: rs[0].out.err });
      }
      const [r1, r2] = runs;
      rows.push({ verb: f, runs, fuel_per_second_slope: (r2.fuel - r1.fuel) / ((r2.time_ms - r1.time_ms) / 1000), fuel_per_second_large_run: r2.fuel / (r2.time_ms / 1000) });
    }
    return rows;
  },

  // One bulk operation per frame, each a stretch of work Wasmtime checks no fuel in. The Worker does not report the fuel
  // it settled with, so the items carry a time only.
  async bulk() {
    const rows = [];
    for (const b of BULK_FIXTURES.filter((x) => x.name.includes(nameFilter))) {
      const v = await call('compiler', frame(MODE_VALIDATE, input(b.file)));
      if (!v.out?.ok) throw new Error(`${b.name}: VALIDATE refused the fixture: ${v.out?.err ?? v.error}`);
      const e = parseEnvelope(v.out.ok);
      const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, memory: BigInt(b.capMiB) * BigInt(MIB) }));
      const times = [];
      for (let i = 0; i < BULK_REPEATS; i++) {
        // A big resident set restarts workerd, as `timed` does, so one repeat's memory is not the next one's.
        if (server && server.exitCode === null && status('VmRSS') > 1.5 * 1024 * MIB) await stop();
        await waitMem();
        const r = await call('runner', fr);
        if (r.capped || !r.out?.ok) throw new Error(`${b.name}: the fixture did not return: ${r.error ?? r.out?.err}`);
        times.push(r.wall);
      }
      console.error(`  bulk ${b.name}: ${min(times).toFixed(1)} ms`);
      rows.push({ name: b.name, time_ms: min(times), times_ms: times });
    }
    return rows;
  },

  // The echo verb (a 1 MiB component) under a 32 MiB inner cap with a 12 MiB input.
  async d13() {
    const e = parseEnvelope((await call('compiler', frame(MODE_VALIDATE, input('echo-1MiB.wasm')))).out.ok);
    const rows = [];
    for (const [cap, inMib] of [[32, 12], [32, 0]]) {
      const data = new Uint8Array(inMib * MIB).fill(0x61);
      const fr = frame(MODE_RUN, runScript(e.artifact, { sha256: e.sha256, memory: BigInt(cap) * BigInt(MIB) }), data);
      const r = await timed('runner', fr);
      const ok = r.first.out?.ok;
      rows.push({ name: `echo, ${cap} MiB cap, ${inMib} MiB input`, artifact_bytes: e.artifact.length, ok: !!ok, answer_bytes: ok?.length, error: r.first.out?.err,
        linear_bytes: r.first.linear, linear_pages: Math.ceil(r.first.linear / 65536), linear_mib: mib(r.first.linear), rss_peak_delta_bytes: r.first.rss_peak_delta, rss_after_bytes: r.first.rss_after,
        cold_ms: r.cold_ms, warm_ms: r.warm_ms, times_ms: r.times_ms });
    }
    return rows;
  },
};

await start();
const rss_idle = status('VmRSS');
const meta = { workerd: JSON.parse(readFileSync(join(here, 'node_modules/workerd/package.json'), 'utf8')).version, compat_date: '2026-11-01', node: process.version, cpu: cpus()[0].model, rss_idle_bytes: rss_idle,
  sha256: JSON.parse(readFileSync(join(here, '../node/gen/PAIR.json'), 'utf8')) };
try {
  for (const [name, fn] of Object.entries(items)) {
    if (only.length && !only.includes(name)) continue;
    const l0 = load1();
    const data = await fn();
    writeFileSync(join(outDir, `workerd-${name}.json`), JSON.stringify({ item: `workerd-${name}`, load1_start: l0, load1_end: load1(), meta, data }, null, 2));
    console.error(`workerd-${name} written (load ${l0} -> ${load1()})`);
  }
} finally { await stop(); }
