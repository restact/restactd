// POST /compile (body = inner component) -> artifact bytes; POST /run?id=<sha>&input=<text> (or artifact as body).
// Each build is instantiated only on its own path (dynamic import; esbuild still bundles both into one script).
import { frame, logs } from './common.js';
const store = new Map(); // shortcut: per-isolate cache, use KV/R2 for a real deploy
const e = new TextEncoder(), d = new TextDecoder();
const TRUSTED = new Set([
  'cdb34e96789d814d5fb5610d92e476ccd11e09974faa814ff0d6cd10a317a333', // demo
  '0d79de992ccac5a614dc648bf3122d7114abcb6913cb40af98b72580deee85ab', // word_count
  '3f03abd948aaa7166239365c83cf85ab821a723a0a6e84e0d79263a0329423d5', // netizen
]);
const hex = async (b) => [...new Uint8Array(await crypto.subtle.digest('SHA-256', b))].map((x) => x.toString(16).padStart(2, '0')).join('');
const run = (inst, f) => {
  const s = performance.now();
  try { return { ok: inst.invoke(f), ms: performance.now() - s }; }
  catch (x) { return { err: x.payload ?? { message: String(x), stack: String(x.stack).slice(0, 300) }, ms: performance.now() - s }; }
};
export default {
  async fetch(req, env) {
    const u = new URL(req.url);
    // A deployed spike must not compile for strangers: require the SPIKE_KEY secret.
    if (!env.SPIKE_KEY || req.headers.get('x-spike-key') !== env.SPIKE_KEY) return new Response('forbidden', { status: 403 });
    try {
      if (u.pathname === '/compile') {
        const wasm = new Uint8Array(await req.arrayBuffer());
        const t0 = performance.now();
        const inst = await (await import('./compiler.js')).default();
        const init_ms = performance.now() - t0;
        const r = run(inst, frame(2, wasm));
        if (r.err) return Response.json({ err: r.err, ms: r.ms, init_ms }, { status: 422 });
        const id = await hex(r.ok); store.set(id, r.ok);
        return new Response(r.ok, { headers: { 'x-artifact-id': id, 'x-ms': r.ms.toFixed(1), 'x-init-ms': init_ms.toFixed(1) } });
      }
      if (u.pathname === '/run') {
        // Only artifacts this isolate compiled: deserializing caller-supplied bytes is unsafe.
        let art = store.get(u.searchParams.get('id') ?? '');
        if (!art) {
          // An artifact in the body is accepted only if it is one the compiler produced (pinned
          // sha256), standing in for the host's integrity-checked artifact store.
          const body = new Uint8Array(await req.arrayBuffer());
          if (!TRUSTED.has(await hex(body))) return new Response('unknown artifact', { status: 404 });
          art = body;
        }
        const inst = await (await import('./runtime.js')).default();
        const r = run(inst, frame(1, art, e.encode(u.searchParams.get('input') ?? '')));
        return Response.json({ out: r.ok ? d.decode(r.ok) : r.err, ok: !r.err, ms: r.ms, logs: logs.splice(0) });
      }
      return new Response('POST /compile | POST /run?id=&input=', { status: 404 });
    } catch (x) { return Response.json({ fatal: String(x), stack: String(x.stack).slice(0, 600) }, { status: 500 }); }
  },
};
