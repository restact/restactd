// How the calibration reads a VALIDATE the compiler's declared maximum stopped (`refused_at_maximum`): its own peak is
// the maximum, so the need the figures use is the native leg's unbounded growth. Pure, so trapped.test.mjs can drive it.
export const MIB = 1024 * 1024;

export const mibN = (m) => `${m.toLocaleString('en-US', { minimumFractionDigits: 1, maximumFractionDigits: 1 }).replace(/\.0$/, '')} MiB`;

/** The bytes a compile needed: its peak, or for a point stopped at the maximum the native growth (null when none was measured). */
export const needOf = (p) => (p.refused_at_maximum ? p.native?.rss_growth_bytes ?? null : p.peak_bytes);

/** Bytes per depth squared at depth 25,000, from the need so a trapped point still gives it; null when it was not measured. */
export function nestingCoefficient(nest) {
  const p = nest.find((x) => x.name === 'nested_br_table_one depth 25000');
  const need = p && needOf(p);
  return need == null ? null : need / p.param ** 2;
}

export const coefficientText = (c) => (c == null
  ? '- The peak grows with the square of the nesting depth; the coefficient was not measured, because the deepest point stopped at the compiler\'s declared maximum with no native figure; a size cap holds it only on the sizes measured.'
  : `- The peak grows with the square of the nesting depth, about ${c} bytes times depth squared at the deepest point; a size cap holds it only on the sizes measured.`);

/** The compiled points whose need is above `limit`, each with what became of it. */
export const aboveLimit = (compiled, limit) => compiled.flatMap((p) => {
  const need = needOf(p);
  if (need == null || !(need > limit)) return [];
  const final = p.accepted === true ? 'accepted (an artifact is produced)' : p.refused_at_maximum ? 'refused at the maximum (the compiler traps)' : `refused after compiling: ${(p.refusal?.message ?? '').slice(0, 90)}`;
  return [{ name: p.name, bytes: p.bytes, functions: p.functions, peak_mib: +(need / MIB).toFixed(1), count_accepted: true, final, outer_cap_hit: !!p.outer_cap_hit }];
});

export function largestNeed(compiled) {
  const known = compiled.filter((p) => needOf(p) != null);
  const p = known.find((x) => x.outer_cap_hit) ?? known.reduce((m, x) => (needOf(x) > needOf(m) ? x : m));
  return { name: p.name, peak_mib: +(needOf(p) / MIB).toFixed(1), outer_cap_hit: !!p.outer_cap_hit, refused_at_maximum: !!p.refused_at_maximum };
}

export const largestText = (l) => `The largest need measured is \`${l.name}\`: it ${l.refused_at_maximum ? `needed ${mibN(l.peak_mib)} on the native leg and was refused at the compiler's declared maximum` : `reached ${mibN(l.peak_mib)}${l.outer_cap_hit ? ' and was refused its next growth at the 4 GiB limit of a wasm32 memory' : ''}`}.`;

export function aboveText(a) {
  const ref = (n) => `\`${n}\``, at = a.at_maximum ?? [];
  return `Peaks above 1024 MiB, the default of restactd's compile memory ceiling: ${a.total}, of which the compiler accepts ${a.accepted.length} (${a.accepted.map(ref).join(', ')}) and refuses after compiling ${a.refused.length} (${a.refused.map(ref).join(', ')})${at.length ? ` and refuses at the compiler's declared maximum ${at.length} (${at.map(ref).join(', ')})` : ''}.`;
}

// The host's answer to a trapped VALIDATE; harness/src/validate_trap.rs holds the Rust copy of these markers and texts.
const CAPTURE_BYTES = 4096;
const MARKERS = ['memory allocation of ', 'out of memory', 'capacity overflow'];
export const MEMORY_TEXT = 'compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)';
export const CRASH_TEXT = 'the host could not compile the component';

/** The answer for the first bytes of the compiler's stderr after a trapped VALIDATE. */
export function classifyStderr(stderr) {
  const seen = Buffer.from(String(stderr ?? '')).subarray(0, CAPTURE_BYTES).toString('latin1');
  return MARKERS.some((m) => seen.includes(m)) ? { code: 'invalid-component', message: MEMORY_TEXT } : { code: 'internal', message: CRASH_TEXT };
}

/** True for a trap (an `unreachable` from the compiler's allocation-failure path), false for an error the component returned. */
export const isTrap = (e) => e instanceof WebAssembly.RuntimeError && !e.payload;

/** The record fields for a VALIDATE that trapped: the label, and the host's answer when stderr was captured. */
export const trappedRecord = (stderr) => ({ accepted: false, refused_at_maximum: true, ...(stderr == null ? {} : { refusal: classifyStderr(stderr) }) });
