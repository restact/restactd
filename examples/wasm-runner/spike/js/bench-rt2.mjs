import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { createHash } from 'node:crypto';
const comp = await import('./c-sync/wasm_runner.js');
const rt = await import('./rt-sync/wasm_runner_rt.js');
const rss = () => Math.round(process.memoryUsage().rss / 1048576);
const sha = (b) => createHash('sha256').update(b).digest('hex').slice(0, 16);
const frame = (mode, c, text = '') => {
  const h = Buffer.alloc(7); h[0] = 0x52; h[1] = 0x41; h[2] = mode; h.writeUInt32LE(c.length, 3);
  return new Uint8Array(Buffer.concat([h, c, Buffer.from(text)]));
};
const med = (a) => a.slice().sort((x, y) => x - y)[Math.floor(a.length / 2)];
const go = (m, f) => {
  const s = performance.now(); let r;
  try { r = { ok: Buffer.from(m.invoke(f)) }; } catch (e) { r = { err: e.payload ?? { message: String(e) } }; }
  return [r, performance.now() - s];
};
mkdirSync('arts', { recursive: true });
const arts = {};
console.log('## compile');
for (const n of ['demo', 'word_count', 'netizen', 'js_runner']) {
  const w = readFileSync(`../${n}.wasm`);
  const ts = []; let r, before = rss(), after;
  for (let i = 0; i < 3; i++) { [r, ] = [null]; const [rr, t] = go(comp, frame(2, w)); r = rr; ts.push(t); if (i === 0) after = rss(); }
  const row = { n, first_ms: +ts[0].toFixed(0), med3_ms: +med(ts).toFixed(0), rss_before: before, rss_after_first: after, rss_after_3: rss() };
  if (r.ok) {
    arts[n] = r.ok; writeFileSync(`arts/${n}.node.pulley`, r.ok);
    let nat = null; try { nat = readFileSync(`../${n}.rt.pulley`); } catch {}
    Object.assign(row, { bytes: r.ok.length, sha: sha(r.ok), eq_native: nat ? Buffer.compare(nat, r.ok) === 0 : 'n/a' });
  } else row.err = r.err;
  console.log(JSON.stringify(row));
}
console.log('## run');
const cases = [['demo', 'count a b c', 5], ['demo', 'call x:y hello', 5], ['demo', 'grow 64', 1], ['demo', 'loop', 1], ['word_count', 'the quick brown fox', 5], ['netizen', '', 5]];
for (const [n, t, k] of cases) {
  const ts = []; let r;
  for (let i = 0; i < k; i++) { const [rr, tt] = go(rt, frame(1, arts[n], t)); r = rr; ts.push(tt); }
  console.log(JSON.stringify({ n, t, out: r.ok ? r.ok.toString() : r.err, first_ms: +ts[0].toFixed(1), med_ms: +med(ts).toFixed(1) }));
}
console.log('rss_peak', rss());
