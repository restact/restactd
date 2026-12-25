// Renders the calibration tables and figures of docs/reference/wasm-runner.md from results.json.
//   node render.mjs [--check] [page]
// Only the regions between `<!-- calibration:begin NAME -->` and `<!-- calibration:end NAME -->` are rewritten; --check
// exits 1 when any region differs from a fresh render.
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { aboveText, agreementText, coefficientText, crashText, largestText, nativeText } from './trapped.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const check = args.includes('--check');
const pagePath = resolve(args.find((a) => !a.startsWith('--')) ?? join(here, '../../../docs/reference/wasm-runner.md'));
const R = JSON.parse(readFileSync(join(here, 'results.json'), 'utf8'));
const MIB = 1024 * 1024;

const n0 = (v) => Math.round(v).toLocaleString('en-US');
const trim = (t) => t.replace(/\.0$/, '');
const mib = (bytes) => `${trim((bytes / MIB).toLocaleString('en-US', { minimumFractionDigits: 1, maximumFractionDigits: 1 }))} MiB`;
const mibN = (m) => `${trim(m.toLocaleString('en-US', { minimumFractionDigits: 1, maximumFractionDigits: 1 }))} MiB`;
const ms = (v) => (v == null ? '' : v < 1000 ? `${Math.round(v)} ms` : `${(v / 1000).toPrecision(3)} s`);
const val = (x) => (x == null ? '' : ms(x.value ?? x));
const kib = (b) => (b >= MIB ? `${b / MIB} MiB` : `${b / 1024} KiB`);
const sci = (v) => v.toExponential(2).replace('+', '');
const row = (cells) => `| ${cells.join(' | ')} |`;
const table = (head, align, rows) => [row(head), `|${align.map((a) => (a === 'r' ? '---:' : '---')).join('|')}|`, ...rows.map(row)].join('\n');
const P = R.published;
const byName = (items) => Object.fromEntries(items.map((p) => [p.name ?? p.verb, p]));

// Node's peaks against native, from the lowest difference to the highest; each end can be lower, higher or level.
function nodeLine({ lowest: lo, highest: hi }) {
  if (!lo.mib && !hi.mib) return 'On Node it is level with native.';
  const side = (x, detail) => `${mibN(Math.abs(x.mib))} ${x.mib < 0 ? 'lower' : 'higher'} (${x.name}${detail})`;
  const from = lo.mib ? side(lo, '') : 'level with native';
  const to = hi.mib ? `to ${side(hi, `: ${mibN(hi.node_mib)} against ${mibN(hi.native_mib)}`)} than native` : 'than native to level with it';
  return `On Node it runs from ${from} ${to}; the cause is not established.`;
}

const regions = {
  versions() {
    const v = R.versions, m = R.workerd.meta;
    return table(['', 'Version'], ['l', 'l'], [['Wasmtime (native)', v.wasmtime], ['Node', `${v.node} (V8 ${v.v8.split('.').slice(0, 2).join('.')})`], ['jco, preview2-shim', `${v.jco}, ${v.preview2_shim}`], ['workerd', `${m.workerd}, compatibility date ${m.compat_date}`], ['CPU', v.cpu.replace(/ \d+-Core Processor/, '') + (v.cpu.match(/(\d+)-Core/) ? `, ${v.cpu.match(/(\d+)-Core/)[1]} cores` : '')]]);
  },
  tenmib() {
    const p = R.ten_mib_point.native;
    return `The 10 MiB point (\`ten_mib_point\`) is close to the 10 MiB limit: its artifact is ${(p.artifact_bytes / 1e6).toFixed(1)} MB, ${n0(p.functions)} functions.`;
  },
  d13facts() {
    const e = R.workerd.isolate_memory.d13_estimate_mib, nat = R.d13_case.native;
    const rss = [...(R.workerd.d13_case.first ?? []), ...(R.workerd.d13_case.second ?? [])].map((d) => d.rss_peak_delta_bytes / MIB).filter(Number.isFinite);
    return [`The workerd time includes the HTTP transfer of the ${mibN(e.frame_buffer)} frame and the 12 MiB answer. Growing the inner memory to its cap in the same case (the worst-case growth pattern) peaks at ${mibN(nat[2].peak_mib)}; with no input the echo peaks at ${mibN(nat[1].peak_mib)}.`,
      `The workerd isolate figure for this case is an estimate, not a measurement: ${mibN(e.linear_peak_a)} of linear memory, plus the ${mibN(e.frame_buffer)} frame buffer, plus a ${e.restact_js_baseline} MiB baseline for the host's own code in the isolate, is ${mibN(e.total)} (${mibN(e.total_with_output_copy)} if the 12 MiB output copy is held too) (\`workerd.isolate_memory.d13_estimate_mib\`). Local workerd applies no isolate limit, and the process's resident growth around the call (${Math.round(Math.min(...rss))} to ${Math.round(Math.max(...rss))} MiB across runs) is garbage-collection noise, not a usable figure. The authoritative figure can only be measured on Cloudflare's platform.`].join('\n\n');
  },
  budgetfacts() {
    const caps = R.budget_pairs.count_accepted_points;
    const l = caps.map((b) => { const last = b.pairs[b.pairs.length - 1]; return `${mibN(b.mib)}: ${last.size_cap_bytes ? `${kib(last.size_cap_bytes)}, worst peak ${last.worst_is_lower_bound ? 'at least ' : ''}${mibN(last.worst_peak_mib_at_that_size)}` : 'no size cap fits'}`; });
    return `Over every shape the compiled-unit count accepts, including those VALIDATE refuses after compiling, the largest size cap by budget is (\`budget_pairs.count_accepted_points\`): ${l.join('; ')}. A host that can neither preempt nor cap memory is therefore not protected by a size cap alone.`;
  },
  builds() {
    const h = (o) => `\`${o.compiler}\`  wasm_compiler.wasm\n\`${o.runner}\`  wasm_runner.wasm`;
    const sha = (o) => `compiler \`${o.compiler}\`, runner \`${o.runner}\``;
    const out = [`The release build of the pair (\`pair_sha256\`), the one a host pins:\n\n\`\`\`text\n${R.pair_sha256.compiler}  wasm_compiler.wasm\n${R.pair_sha256.runner}  wasm_runner.wasm\n\`\`\``];
    if (R.pair_check?.one_pair) out.push('Every figure was measured on that pair.');
    else out.push(`The runs measured more than one build (\`pair_check\`): ${R.pair_check.pairs.join('; ')}. The local build is ${sha(R.local_build_sha256)}; the native and Node runs ${R.measured_pair_sha256_ab ? `(\`measured_pair_sha256_ab\`) are ${sha(R.measured_pair_sha256_ab)}` : 'measured no single pair'}. Each embeds its checkout path, so builds of the same source differ in bytes.`);
    return out.join('\n\n');
  },
  agreement() {
    const f = R.facts, u = f.unresolved_timings;
    const l = [
      `- Peaks agree to the 64 KiB page across runs${f.peak_disagreements_between_runs ? `, bar ${f.peak_disagreements_between_runs} Node point${f.peak_disagreements_between_runs > 1 ? 's' : ''} (\`agreement\`)` : ''}.`,
      `- On workerd the peak equals the native figure at ${R.workerd.validate_vs_native_pages.equal} of ${R.workerd.validate_vs_native_pages.compared - R.workerd.validate_vs_native_pages.unmatched} points both ran (\`workerd.validate_vs_native_pages\`).`,
      `- ${nodeLine(f.node_vs_native_peak_mib)}`,
    ];
    for (const x of u) l.push(`- Unresolved${x.run3 == null ? ', with no third run' : ' after the third run'}: ${x.point ? `\`${x.point}\`, ` : ''}\`${x.path}\` (${[x.run1, x.run2, x.run3].filter((v) => v != null).map(ms).join(', ')}).`);
    return l.join('\n');
  },
  validate() {
    return table(['Component', 'Bytes', 'Functions', 'Peak', 'Native', 'Node', 'workerd'], ['l', 'r', 'r', 'r', 'r', 'r', 'r'],
      P.validate_code_heavy.map((p) => [p.name.replace(/^code-heavy (.*)$/, 'code-heavy $1'), n0(p.bytes), n0(p.functions), mib(p.peak_bytes), val(p.native), val(p.node), val(p.workerd)]));
  },
  perfunction() {
    const items = byName(R.items.per_function.first), t = P.per_function_time_ms;
    const label = (nm) => { const [shape, count] = nm.split(' x'); const c = Number(count); return `${n0(c)} ${shape === 'empty_funcs' ? 'empty functions' : 'empty escaped functions'}`; };
    const outcome = (p) => (p.accepted ? 'accepted' : /units|functions, types/.test(p.refusal?.message ?? '') || /compiles/.test(p.refusal?.message ?? '') ? `refused before compiling, over ${n0(R.vs_1024_mib ? 50000 : 50000)} units` : `refused after compiling, ${/instance state/.test(p.refusal?.message ?? '') ? 'instance state over 1 MiB' : 'see the item'}`);
    const names = ['empty_funcs x49992', 'empty_funcs x49993', 'empty_funcs_escaped x32753', 'empty_funcs_escaped x49992'];
    return table(['Component', 'Bytes', 'Functions', 'Peak', 'Native', 'Outcome'], ['l', 'r', 'r', 'r', 'r', 'l'],
      names.map((nm) => { const p = items[nm]; const compiled = !/compiles \d+ functions, types/.test(p.refusal?.message ?? ''); return [label(nm), n0(p.bytes), n0(p.functions), compiled ? mib(p.peak_bytes) : '', compiled ? val(t[nm]) : '', outcome(p)]; }));
  },
  fit() {
    const f = R.fits, pb = f.peak_bytes, tm = f.time_ms;
    return ['```text', 'peak = a + b x bytes + f x functions',
      `a = ${(pb.a_bytes / MIB).toFixed(2)} MiB                 (the trivial verb; ${n0(pb.a_bytes)} bytes)`,
      `b = ${pb.b_bound_bytes_per_byte.toFixed(1)} bytes per byte      (fits.peak_bytes.b_bound_bytes_per_byte; ${pb.b_bound_code_heavy.toFixed(1)} over the code-heavy points alone)`,
      `f = ${(pb.f_bytes_per_function.empty_funcs / 1024).toFixed(1)} KiB per function     (plain), ${(pb.f_bytes_per_function.empty_funcs_escaped / 1024).toFixed(1)} KiB (escaped); fits.peak_bytes.f_bytes_per_function`,
      '', 'time = c + d x size', `c = ${tm.c_ms.toFixed(1)} ms`,
      `d = ${tm.d_bound_ms_per_byte.toFixed(4)} ms per byte       (fits.time_ms.d_bound_ms_per_byte; ${tm.d_bound_code_heavy.toFixed(4)} over the code-heavy points alone), ${tm.d_ms_per_function.empty_funcs.toFixed(2)} ms per plain function, ${tm.d_ms_per_function.empty_funcs_escaped.toFixed(2)} ms per escaped function`, '```'].join('\n');
  },
  pastbound() {
    const lb = (x) => (x.at_least ? 'at least ' : '');
    const rows = R.past_bound.shapes.map((x) => [`\`${x.shape}\``, lb(x) + n0(x.bytes_per_byte), `${x.at}, ${n0(x.bytes)} bytes, ${lb(x)}${mibN(x.peak_mib)}${x.native_compile_child ? ` (restactd's compile child: ${x.native_compile_child})` : ''}`]);
    return `Every other measured shape the compiler accepts goes past the line. The worst rate of each family, as (peak minus \`a\`) divided by bytes (\`past_bound\`):\n\n${table(['Shape', 'Bytes per byte', 'At'], ['l', 'r', 'l'], rows)}`;
  },
  nesting() {
    const t = P.adversarial_time_ms, items = byName(R.items.adversarial_shapes.first);
    const peak = (p) => (p.refused_at_maximum ? `refused at the maximum, above 1,024 MiB${nativeText(p) ? ` (restactd's compile child: ${nativeText(p)})` : ''}` : mib(p.peak_bytes));
    const rows = Object.keys(items).filter((nm) => /^nested_br_table_one depth/.test(nm)).map((nm) => { const p = items[nm]; return [n0(p.param), n0(p.bytes), peak(p), val(t[nm])]; });
    return table(['Depth', 'Bytes', 'Peak', 'Native time'], ['r', 'r', 'r', 'r'], rows);
  },
  nestingfacts() {
    const f = R.facts, items = byName(R.items.adversarial_shapes.first);
    const grid = Object.values(items).filter((p) => p.shape === 'nested_br_table' && (p.accepted || p.refused_at_maximum));
    const ref = (n) => `\`${n}\``;
    const l = [
      coefficientText(f.nesting_bytes_per_depth_squared, f.nesting_coefficient_from_native_child, f.nesting_coefficient_missing),
      `- \`nested_br_table\` (a few functions): ${grid.map((p) => `${p.name.replace('nested_br_table ', '')} ${p.refused_at_maximum ? 'refused at the maximum' : mibN(p.peak_bytes / MIB)}`).join(', ')}.`,
      `- ${agreementText(f.native_child_rss_vs_peak)}`,
      `- ${aboveText(f.above_1024)}`,
      `- ${largestText(f.largest_need)}`,
      ...(f.crashes?.length ? [`- ${crashText(f.crashes)}`] : []),
    ];
    return l.join('\n');
  },
  hash() {
    const h = P.hash_ms_per_mib;
    return table(['Artifact', 'Native', 'Node', 'workerd'], ['r', 'r', 'r', 'r'], Object.keys(h.native).map((k) => [`${k} MiB`, h.native[k].value.toFixed(1), h.node[k].value.toFixed(1), h.workerd?.[k] ? h.workerd[k].value.toFixed(1) : '']));
  },
  fuel() {
    const f = P.fuel_per_second, label = ['branch to itself', 'arithmetic, load, store'];
    return table(['Verb', 'Native', 'Node', 'workerd'], ['l', 'r', 'r', 'r'], label.map((l, i) => [l, sci(f.native[i].value), sci(f.node[i].value), f.workerd ? sci(f.workerd[i].value) : '']));
  },
  d13() {
    const n = R.d13_case.native[0], d = P.d13_time_ms, nd = R.d13_case.node[0], w = R.workerd.d13_case;
    const wd = (w.second ?? w.first)[0];
    return table(['', 'Native', 'Node', 'workerd'], ['l', 'r', 'r', 'r'], [
      ['Linear-memory peak', mibN(n.peak_mib), mibN(nd.linear_mib), mibN(wd.linear_mib)],
      ['Time', val(d.native), val(d.node), val(d.workerd)],
      ['Completes, echoes 12 MiB', n.ok ? 'yes' : 'no', nd.ok ? 'yes' : 'no', wd.ok ? 'yes' : 'no']]);
  },
  bulk() {
    const b = R.bulk_ops ?? {};
    const label = { fill_512mib: 'memory.fill, 512 MiB', copy_512mib: 'memory.copy, 512 MiB less 64 KiB, overlapping', grow_to_512mib: 'memory.grow, 1 page to 512 MiB in one operation', instantiate_512mib: 'instantiating a 512 MiB memory' };
    return table(['Operation', 'Native', 'Node', 'workerd'], ['l', 'r', 'r', 'r'], Object.entries(label).map(([item, l]) => [l, ...['native', 'node', 'workerd'].map((leg) => val(b[leg]?.[item]?.ms))]));
  },
  bulkfuel() {
    const b = R.bulk_ops ?? {};
    const label = { fill_512mib: 'memory.fill', copy_512mib: 'memory.copy', grow_to_512mib: 'memory.grow', instantiate_512mib: 'instantiation' };
    // The legs that read fuel must agree: the same pair charges the same.
    const charged = Object.entries(label).map(([item, l]) => {
      const seen = [...new Set(['native', 'node'].map((leg) => b[leg]?.[item]?.fuel_charged).filter((f) => f != null))];
      if (seen.length > 1) throw new Error(`bulk_ops ${item}: native and Node charged different fuel (${seen.join(', ')})`);
      return [l, seen[0]];
    }).filter(([, f]) => f != null);
    if (!charged.length) return '';
    const base = charged.find(([l]) => l === 'instantiation')?.[1];
    return `Fuel charged to each whole frame, after it ran (\`bulk_ops.<leg>.<item>.fuel_charged\`, the same on native and Node; workerd reports none): ${charged.filter(([l]) => l !== 'instantiation').map(([l, f]) => `${l} ${n0(f)}`).join(', ')}.${base != null ? ` Every frame includes the fixture's own ${n0(base)} fuel, which the instantiation frame shows alone: instantiating a memory is charged nothing.` : ''}`;
  },
  budget() {
    const rows = R.budget_pairs.validate_accepted_points.map((b) => {
      const last = b.pairs[b.pairs.length - 1], same = b.pairs.every((p) => p.size_cap_bytes === last.size_cap_bytes);
      const caps = b.pairs.map((p) => p.function_cap);
      return [Number.isInteger(b.mib) ? b.name : `${b.name} (${mibN(b.mib)})`, last.size_cap_bytes ? kib(last.size_cap_bytes) : 'none', last.worst_peak_mib_at_that_size == null ? '' : mibN(last.worst_peak_mib_at_that_size), same ? `none binds (${n0(caps[0])} to ${n0(caps[caps.length - 1])})` : 'varies, see `budget_pairs`'];
    });
    return table(['Budget', 'Size cap', 'Worst peak at that size', 'Function cap'], ['l', 'r', 'r', 'l'], rows);
  },
};

let page = readFileSync(pagePath, 'utf8');
let changed = 0;
for (const [name, render] of Object.entries(regions)) {
  const re = new RegExp(`(<!-- calibration:begin ${name} -->)[\\s\\S]*?(<!-- calibration:end ${name} -->)`);
  if (!re.test(page)) { if (check) { console.error(`missing region ${name}`); process.exit(1); } continue; }
  const next = page.replace(re, (_m, a, b) => `${a}\n${render()}\n${b}`);
  if (next !== page) changed++;
  page = next;
}
if (check) { if (changed) { console.error(`${changed} calibration region(s) differ from a fresh render`); process.exit(1); } console.error('calibration regions match'); }
else { writeFileSync(pagePath, page); console.error(`rendered ${changed} region(s) into ${pagePath}`); }
