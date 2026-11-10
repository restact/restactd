// Approximates the Workers limits locally (restactd#1257): per-request CPU time (process.cpuUsage)
// and isolate memory (V8 heap + external, which holds wasm linear memory; wasm memory never
// shrinks, so the post-call figure is the peak). One case per process: node --expose-gc limits.mjs
//   compile <fixture>         compiler build, FRAME_VALIDATE
//   run <fixture> <input>     runtime-only build, FRAME_RUN on ../<fixture>.rt.pulley
import { readFileSync } from 'node:fs';
const [mode, fixture, input = ''] = process.argv.slice(2);
const frame = (m, c, text) => {
  const h = Buffer.alloc(7); h[0] = 0x52; h[1] = 0x41; h[2] = m; h.writeUInt32LE(c.length, 3);
  return new Uint8Array(Buffer.concat([h, c, Buffer.from(text)]));
};
const cpu = (f) => { const c = process.cpuUsage(), t = performance.now(); const r = f(); const d = process.cpuUsage(c); return [r, (d.user + d.system) / 1000, performance.now() - t]; };
const mem = () => { gc(); const m = process.memoryUsage(); return Math.round((m.heapUsed + m.external) / 1048576); };

const base = mem();
const c0 = process.cpuUsage(), t0 = performance.now();
const mod = await import(mode === 'compile' ? './c-sync/wasm_runner.js' : './rt-sync/wasm_runner_rt.js');
const d0 = process.cpuUsage(c0);
const load = { cpu_ms: +((d0.user + d0.system) / 1000).toFixed(1), wall_ms: +(performance.now() - t0).toFixed(1) };
const afterLoad = mem();
const bytes = readFileSync(mode === 'compile' ? `../${fixture}.wasm` : `../${fixture}.rt.pulley`);
const [r, cpu_ms, wall_ms] = cpu(() => { try { return { ok: Buffer.from(mod.invoke(frame(mode === 'compile' ? 2 : 1, bytes, input))) }; } catch (e) { return { err: e.payload?.code ?? String(e) }; } });
const peak = mem();
console.log(JSON.stringify({
  mode, fixture, input, result: r.ok ? (mode === 'compile' ? `artifact ${r.ok.length} B` : r.ok.toString().slice(0, 40)) : r.err,
  load, call_cpu_ms: +cpu_ms.toFixed(1), call_wall_ms: +wall_ms.toFixed(1),
  mem_mib: { baseline: base, after_load: afterLoad, after_call: peak },
}));
