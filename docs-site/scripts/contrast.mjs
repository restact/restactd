#!/usr/bin/env node
/* contrast.mjs — measure this site's colour pairs, from the stylesheet's own tokens.
 *
 *   node scripts/contrast.mjs          # table
 *   node scripts/contrast.mjs --check  # table, and exit 1 if any pair is under its floor
 *
 * WHY IT EXISTS. A contrast number written into a stylesheet comment or a report by hand goes
 * stale, and a stale number hides a regression. This regenerates every ratio from the tokens, so a
 * token edit moves the measurement with it.
 *
 * WHAT IT READS. `src/styles/theme.css`, and nothing else: the base `:root` blocks are the dark
 * scheme, `:root[data-theme='light']` is what the light scheme rebinds over it. Pairs are named by
 * TOKEN, never by hex, so a token edit moves the measurement with it and cannot silently leave a
 * stale ratio behind.
 *
 * WHAT IT CANNOT SEE. Only the pairs listed in PAIRS below, and only flat colours — no alpha
 * compositing, no gradients, and nothing about what actually paints on the built page. A colour
 * introduced without a row here is unmeasured. Contrast is WCAG 2.x sRGB relative luminance
 * (WCAG 2.2 §1.4.3): AA wants 4.5:1 for body text, 3:1 for large text and for the non-text
 * boundaries of a UI component.
 */

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { palette as ec } from '../src/lib/ec-themes.mjs';

const CSS = fileURLToPath(new URL('../src/styles/theme.css', import.meta.url));

/** Plain-hex custom properties per rule, split by selector: rules naming the light scheme rebind the
 *  base tokens, every other `:root` rule is the base (the dark scheme and the scheme-invariant blocks). */
function schemes(css) {
  const base = {};
  const lightOnly = {};
  for (const [, selector, body] of css.replace(/\/\*[\s\S]*?\*\//g, '').matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    if (!/:root/.test(selector) || /:not\(/.test(selector)) continue;
    const target = /data-theme=['"]light['"]/.test(selector) ? lightOnly : base;
    for (const [, name, value] of body.matchAll(/(--[\w-]+)\s*:\s*(#[0-9a-fA-F]{3,6})\s*;/g)) target[name] = value.trim();
  }
  return { dark: base, light: { ...base, ...lightOnly } };
}

const css = readFileSync(CSS, 'utf8');
const { dark, light } = schemes(css);

/** #rgb / #rrggbb → [r, g, b], 0-255. Anything else is a hard error: a silent 0 would read as
 *  black and inflate every ratio it appears in. */
function rgb(value) {
  const hex = value.trim().toLowerCase();
  const m = /^#([0-9a-f]{3}|[0-9a-f]{6})$/.exec(hex);
  if (!m) throw new Error(`not a plain hex colour: ${JSON.stringify(value)}`);
  const h = m[1].length === 3 ? [...m[1]].map((c) => c + c).join('') : m[1];
  return [0, 2, 4].map((i) => Number.parseInt(h.slice(i, i + 2), 16));
}

/** WCAG 2.x relative luminance. */
function luminance(value) {
  const [r, g, b] = rgb(value).map((channel) => {
    const c = channel / 255;
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

export function ratio(fg, bg) {
  const [a, b] = [luminance(fg), luminance(bg)].sort((x, y) => y - x);
  return (a + 0.05) / (b + 0.05);
}

/* The pairs this site actually paints. `fg`/`bg` are token names, or a literal hex where the colour is
 * genuinely a constant and not a token. 4.5 is AA body text; 3 is large text and the non-text boundary
 * of a UI component. */
const PAIRS = [
  ['body text', '--ink', '--ground', 4.5],
  ['header text on the brand band', '--on-brand', '--brand', 4.5],
  ['body text on a panel', '--ink', '--surface', 4.5],
  ['secondary text', '--ink-2', '--ground', 4.5],
  ['tertiary text, on its worst ground', '--ink-3', '--surface-2', 4.5],
  ['link and accent as text', '--signal', '--ground', 4.5],
  ['link hover', '--signal-hover', '--ground', 4.5],
  ['label on the primary fill', '--on-signal', '--signal', 4.5],
  ['action colour as text', '--action', '--ground', 4.5],
  ['good', '--good', '--surface-2', 3],
  ['warn', '--warn', '--surface-2', 3],
  ['danger', '--danger', '--surface-2', 3],
  // The diagram plate and the C4 colours are scheme-invariant, so one row covers both schemes.
  ['diagram ink on the plate', '--c4-ink', '--c4-plate', 4.5],
  ['diagram soft ink on the plate', '--c4-ink-soft', '--c4-plate', 4.5],
  ['relationship label on the plate', '--c4-edge-label', '--c4-plate', 4.5],
  ['relationship line on the plate', '--c4-edge', '--c4-plate', 3],
  ['label on an element', '--c4-ink', '--c4-element', 4.5],
  ['label on the focus element', '--c4-ink', '--c4-focus', 4.5],
  ['label on a person', '--c4-ink', '--c4-person', 4.5],
  ['label on an external system', '--c4-ink-soft', '--c4-external', 4.5],
  ['focus border on the plate', '--c4-focus-line', '--c4-plate', 3],
  ['element border on the plate', '--c4-element-line', '--c4-plate', 3],
  ['person border on the plate', '--c4-person-line', '--c4-plate', 3],
  ['external border on the plate', '--c4-external-line', '--c4-plate', 3],
  ['element border on its fill', '--c4-element-line', '--c4-element', 3],
  // The current nav item: --signal in the dark scheme, --signal-hover in the light one.
  ['current nav item', '--signal', '--surface-2', 4.5, 'dark'],
  ['current nav item', '--signal-hover', '--surface-2', 4.5, 'light'],
  // Expressive Code syntax colours (src/lib/ec-themes.mjs, literal hex per scheme) on the grounds the
  // site renders them on: codeBackground and terminalBackground are --sunk, the title bars --sunk-head.
  ...['dark', 'light'].flatMap((scheme) => [
    ['code text', ec[scheme].ink2, '--sunk', 4.5, scheme],
    ['code comment', ec[scheme].ink3, '--sunk', 4.5, scheme],
    ['code keyword', ec[scheme].signal, '--sunk', 4.5, scheme],
    ['code string and function', ec[scheme].ink, '--sunk', 4.5, scheme],
    ['code text in a frame title bar', ec[scheme].ink2, '--sunk-head', 4.5, scheme],
  ]),
  // The hairline rules between regions are decorative and carry no information, so they are not measured.
];

const SCHEMES = [
  ['dark', dark],
  ['light', light],
];

let failures = 0;
const rows = [];
for (const [scheme, tokens] of SCHEMES) {
  for (const [label, fg, bg, floor, only] of PAIRS) {
    if (only && only !== scheme) continue;
    const resolve = (name) => (name.startsWith('--') ? tokens[name] : name);
    const fgValue = resolve(fg);
    const bgValue = resolve(bg);
    if (!fgValue || !bgValue) throw new Error(`unresolved token in "${label}": ${fg} / ${bg}`);
    // A scheme-invariant pair resolves identically in both schemes; print it once. A literal hex
    // is invariant by construction — it is not a token and no scheme can rebind it.
    const fixed = (name) => !name.startsWith('--') || dark[name] === light[name];
    const invariant = !only && fixed(fg) && fixed(bg);
    if (scheme === 'light' && invariant) continue;
    const r = ratio(fgValue, bgValue);
    const ok = r >= floor;
    if (!ok) failures += 1;
    rows.push({
      scheme: invariant ? 'both' : scheme,
      label,
      pair: `${fg} on ${bg}`,
      colours: `${fgValue} on ${bgValue}`,
      ratio: r,
      floor,
      ok,
    });
  }
}

const width = (key) => Math.max(...rows.map((row) => String(row[key]).length));
const w = { scheme: width('scheme'), label: width('label'), colours: width('colours') };
for (const row of rows) {
  console.log(
    [
      row.scheme.padEnd(w.scheme),
      row.label.padEnd(w.label),
      row.colours.padEnd(w.colours),
      `${row.ratio.toFixed(2)}:1`.padStart(8),
      row.ok ? `≥ ${row.floor}` : `UNDER ${row.floor}`,
    ].join('  '),
  );
}

if (process.argv.includes('--check') && failures > 0) {
  console.error(`\n${failures} pair(s) under their floor.`);
  process.exit(1);
}
