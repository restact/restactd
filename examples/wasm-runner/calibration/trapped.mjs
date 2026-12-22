// How the calibration reads a VALIDATE the compiler's declared maximum stopped (`refused_at_maximum`). The compiler's own
// peak for such a point is not measurable on this pair, so it is published as above 1024 MiB. The native compile child's
// growth (restactd's engine, a separate process) is published beside it under that name, never in its place. Pure, so
// the tests can drive it.
import { readFileSync } from 'node:fs';

export const MIB = 1024 * 1024;
export const LIMIT = 1024 * MIB;

export const mibN = (m) => `${m.toLocaleString('en-US', { minimumFractionDigits: 1, maximumFractionDigits: 1 }).replace(/\.0$/, '')} MiB`;
const ref = (n) => `\`${n}\``;
const list = (l) => l.map(ref).join(', ');

/** What the native compile child measured for a point: `{ bytes }`, `{ capped: true }` (killed at the 8 GiB cap), or null. */
export const nativeOf = (p) => (p.native?.rss_growth_bytes != null ? { bytes: p.native.rss_growth_bytes } : p.native?.ok === false && /capped/.test(p.native.peak ?? '') ? { capped: true } : null);

/** The native figure as the page words it, or null. */
export const nativeText = (p) => { const n = nativeOf(p); return n?.capped ? '>8 GiB (capped)' : n ? mibN(n.bytes / MIB) : null; };

/** A lower bound on what a compile needed: its peak, or just above the maximum for a point stopped at it. */
export const atLeast = (p) => (p.refused_at_maximum ? Math.max(p.peak_bytes, LIMIT + 1) : p.peak_bytes);

/** Bytes per depth squared at depth 25,000, from the native child when the compiler was stopped there. */
export function nestingCoefficient(nest) {
  const p = nest.find((x) => x.name === 'nested_br_table_one depth 25000');
  if (!p) return { value: null, missing: 'the depth 25,000 point was not measured or was refused after compiling' };
  if (!p.refused_at_maximum) return { value: p.peak_bytes / p.param ** 2, native: false };
  const n = nativeOf(p);
  if (n?.bytes != null) return { value: n.bytes / p.param ** 2, native: true };
  return { value: null, missing: n?.capped ? 'the native compile child hit the 8 GiB cap at depth 25,000' : 'the native compile child has no figure for depth 25,000' };
}

export const coefficientText = (c, native, missing) => (c == null
  ? `- The peak grows with the square of the nesting depth; the coefficient was not measured, because ${missing ?? 'the depth 25,000 point has no figure'}; a size cap holds it only on the sizes measured.`
  : `- The peak grows with the square of the nesting depth, about ${c} bytes times depth squared at the deepest point${native ? ', as restactd\'s compile child measured it (the compiler was stopped at its maximum there)' : ''}; a size cap holds it only on the sizes measured.`);

/** Every point refused at the maximum, and any other point whose peak is above `limit`, each with what became of it. */
export const aboveLimit = (compiled, limit) => compiled.flatMap((p) => {
  if (!p.refused_at_maximum && !(p.peak_bytes > limit)) return [];
  const final = p.accepted === true ? 'accepted (an artifact is produced)' : p.refused_at_maximum ? 'refused at the maximum (the compiler traps)' : `refused after compiling: ${(p.refusal?.message ?? '').slice(0, 90)}`;
  const native = p.refused_at_maximum ? { native_compile_child: nativeText(p) } : {};
  return [{ name: p.name, bytes: p.bytes, functions: p.functions, peak_mib: p.refused_at_maximum ? null : +(p.peak_bytes / MIB).toFixed(1), count_accepted: true, final, ...native, outer_cap_hit: !!p.outer_cap_hit }];
});

/** The point that needed most. A point refused at the maximum needed more than the limit: the native child's capped answer ranks first, then its measured growth. */
export function largestNeed(compiled) {
  const refused = compiled.filter((p) => p.refused_at_maximum);
  const capped = refused.find((p) => nativeOf(p)?.capped);
  const rank = (p) => (p.refused_at_maximum ? Math.max(nativeOf(p)?.bytes ?? 0, LIMIT) : p.peak_bytes);
  const p = capped ?? compiled.find((x) => x.outer_cap_hit) ?? compiled.reduce((m, x) => (rank(x) > rank(m) ? x : m));
  const n = nativeOf(p);
  return { name: p.name, outer_cap_hit: !!p.outer_cap_hit, refused_at_maximum: !!p.refused_at_maximum, ...(p.refused_at_maximum ? { native_capped: !!n?.capped, native_mib: n?.bytes != null && n.bytes > LIMIT ? +(n.bytes / MIB).toFixed(1) : null } : { peak_mib: +(p.peak_bytes / MIB).toFixed(1) }) };
}

export function largestText(l) {
  const head = `The largest need measured is ${ref(l.name)}: it `;
  if (!l.refused_at_maximum) return `${head}reached ${mibN(l.peak_mib)}${l.outer_cap_hit ? ' and was refused its next growth at the 4 GiB limit of a wasm32 memory' : ''}.`;
  const stop = 'the compiler refused it at its declared maximum';
  if (l.native_capped) return `${head}needed more than 8 GiB on restactd's compile child (killed at its cap), and ${stop}.`;
  if (l.native_mib != null) return `${head}needed ${mibN(l.native_mib)} on restactd's compile child, and ${stop}.`;
  return `${head}needed more than 1024 MiB: ${stop}, and no point refused at the maximum has a native figure above that.`;
}

export function aboveText(a) {
  const at = a.at_maximum ?? [];
  const some = (l) => (l.length ? `${l.length} (${list(l)})` : 'none');
  const beside = (n) => (a.native_compile_child?.[n] ? `${ref(n)} (restactd's compile child: ${a.native_compile_child[n]})` : ref(n));
  return `Peaks above 1024 MiB, the default of restactd's compile memory ceiling: ${a.total}, of which the compiler accepts ${some(a.accepted)} and refuses after compiling ${some(a.refused)}${at.length ? ` and refuses at its declared maximum ${at.length} (${at.map(beside).join(', ')})` : ''}.`;
}

/** The sentence on the native child's agreement with the compiler's peaks, naming the points it was computed on. */
export function agreementText(f) {
  const refusedWith = f.refused_with_native ?? [], refusedWithout = f.refused_without_native ?? [];
  const base = `A native compile child on the same Wasmtime with restactd's engine configuration (not the compile-child binary) stays within ${f.max_pct}% of those peaks at the ${f.points_with} nesting points ${refusedWith.length || refusedWithout.length ? 'the compiler completed ' : ''}that have a native figure${f.points_without.length ? `; ${list(f.points_without)} have none` : ''}.`;
  return [base, refusedWith.length && `The ${refusedWith.length} points the compiler refused at its maximum have a native figure but no compiler peak to compare it with: ${list(refusedWith)}.`, refusedWithout.length && `${refusedWithout.length} such points have no native figure: ${list(refusedWithout)}.`].filter(Boolean).join(' ');
}

export const crashText = (names) => `Points that trapped with no memory marker on the compiler's stderr, which a host answers as a crash, not as a refusal at the maximum: ${list(names)}.`;

// The host's answer to a trapped VALIDATE, read from the same file restactd's harness checks its constants against.
const H14 = JSON.parse(readFileSync(new URL('../wasm-runner.json', import.meta.url), 'utf8')).validate_trap;
export const MEMORY = H14.out_of_memory, CRASH = H14.other;

/** The answer for the first bytes of the compiler's stderr after a trapped VALIDATE. */
export function classifyStderr(stderr) {
  const seen = Buffer.from(String(stderr ?? '')).subarray(0, H14.stderr_capture_bytes).toString('latin1');
  const a = H14.markers.some((m) => seen.includes(m)) ? MEMORY : CRASH;
  return { code: a.code, message: a.message };
}

/** True for a trap (an `unreachable` from the compiler's allocation-failure path), false for an error the component returned. */
export const isTrap = (e) => e instanceof WebAssembly.RuntimeError && !e.payload;

/** The record fields for a VALIDATE that trapped. With stderr, only a memory answer is the refusal at the maximum and any other is a crash; without it (Node) the label alone. */
export function trappedRecord(stderr) {
  if (stderr == null) return { accepted: false, refused_at_maximum: true };
  const refusal = classifyStderr(stderr);
  return { accepted: false, [refusal.code === MEMORY.code ? 'refused_at_maximum' : 'trapped']: true, refusal };
}
