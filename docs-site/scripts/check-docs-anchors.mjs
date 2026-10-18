#!/usr/bin/env node
/* check-docs-anchors.mjs — site guard: every in-repo heading anchor a synced
 * page links to must actually exist in its target file.
 *
 * WHY THIS EXISTS, AND WHAT NO OTHER GUARD COVERS. The Astro build's `starlight-links-validator`
 * checks links *between pages that reach the site*. It cannot see a link from a synced page to a
 * repo file the manifest does NOT sync (a source file's doc, a design note): such a link becomes
 * a GitHub URL on the site, those anchors are read on GitHub, and a heading rename breaks them
 * silently.
 * This guard is the comparator for that class: it re-derives each target's heading slugs and
 * refuses a fragment that resolves to none of them.
 *
 * CLI: node docs-site/scripts/check-docs-anchors.mjs [--root <repo>] [--manifest <path>]
 *   - `--root` defaults to the repo root (two levels up from this file). `--manifest` defaults to
 *     `<root>/docs-site/content.manifest.json`.
 *   - The scan set is every `.md` source the manifest names (`src`) — i.e. exactly the pages that
 *     become public. A source the manifest names but that does not exist is a violation; an empty
 *     scan set is a violation (a vacuous pass is a defect, the house rule the sibling guards
 *     follow).
 *   - Every `](<target>#<fragment>)` in a scanned file is checked. `<target>` empty means the file
 *     itself. Only in-repo Markdown targets are checked: a URL (`https:`, `mailto:` …) is skipped,
 *     and so is a non-Markdown target, because neither has headings this guard can derive.
 *   - GITHUB-SLUGGER EXACT. Slugs come from the same `github-slugger` package
 *     Starlight itself uses — never a hand-rolled approximation — with one slugger instance per
 *     target file so GitHub's duplicate-heading `-1`/`-2` suffixes are reproduced. Inline
 *     formatting is stripped from the heading text first (`` ` ``, `*`, `_`, and a `[text](url)`
 *     collapsed to `text`), which is what GitHub slugs.
 *   - Fenced code blocks are skipped on BOTH sides: a `#` line inside a fence is not a heading,
 *     and a link inside a fence is prose about syntax, not a reference. INLINE code spans are
 *     skipped on the link side for the same reason and by the same rule — this guard's own row in
 *     `docs/development.md` writes the pattern it matches as `` `](<file>.md#<fragment>)` ``, and
 *     without this the guard reports its own documentation. This mirrors `check-images.mjs`'s
 *     reasoning for the same corpus.
 *   - Exit 0 with no output when every fragment resolves. Exit 1 otherwise, one violation per line
 *     on stderr naming `file:line`, the target, the fragment, and the closest existing slug.
 */

import { readFileSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import GithubSlugger from "github-slugger";

const here = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_ROOT = path.resolve(here, "..", "..");

const LINK_RE = /\]\(([^)\s]*)#([^)\s]+)\)/g;
const INLINE_CODE_RE = /(`+)(?:[^`]|(?!\1)`)*\1/g;
const FENCE_RE = /^\s*(`{3,}|~{3,})/;
const HEADING_RE = /^(#{1,6})\s+(.*?)\s*$/;
const EXTERNAL_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;

function parseArgs(argv) {
  const opts = { root: null, manifest: null };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--root") opts.root = argv[++i];
    else if (arg === "--manifest") opts.manifest = argv[++i];
    else return { error: `unknown argument: ${arg}` };
  }
  return opts;
}

/** The [start, end) offsets of every inline code span on one line. */
function inlineCodeRanges(line) {
  const ranges = [];
  for (const m of line.matchAll(INLINE_CODE_RE)) ranges.push([m.index, m.index + m[0].length]);
  return ranges;
}

/** Strip the inline formatting GitHub removes before slugging a heading. */
function headingText(raw) {
  return raw
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/[`*_]/g, "")
    .trim();
}

/** Every heading slug in a Markdown file, derived exactly as GitHub derives them. */
function headingSlugs(file) {
  const slugger = new GithubSlugger();
  const slugs = new Set();
  let inFence = false;
  for (const line of readFileSync(file, "utf8").split("\n")) {
    if (FENCE_RE.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) continue;
    const m = HEADING_RE.exec(line);
    if (m) slugs.add(slugger.slug(headingText(m[2])));
  }
  return slugs;
}

/** The existing slug closest to `want`, to make a violation actionable rather than a riddle. */
function closest(want, slugs) {
  let best = null;
  let bestScore = -1;
  for (const s of slugs) {
    let n = 0;
    while (n < s.length && n < want.length && s[n] === want[n]) n += 1;
    if (n > bestScore) {
      bestScore = n;
      best = s;
    }
  }
  return bestScore >= 3 ? best : null;
}

export function checkDocsAnchors({ root, manifestPath }) {
  const violations = [];
  if (!existsSync(manifestPath)) {
    return [`manifest not found: ${manifestPath}`];
  }
  let manifest;
  try {
    manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  } catch (err) {
    return [`manifest is not valid JSON (${manifestPath}): ${err.message}`];
  }
  if (!Array.isArray(manifest)) return [`manifest is not an array: ${manifestPath}`];

  const sources = manifest
    .map((entry) => entry && entry.src)
    .filter((src) => typeof src === "string" && src.endsWith(".md"));
  if (sources.length === 0) {
    return [
      `no Markdown sources in ${manifestPath} — refusing to pass vacuously (a guard that scans ` +
        `nothing is not a guard)`,
    ];
  }

  const slugCache = new Map();
  const slugsFor = (file) => {
    if (!slugCache.has(file)) slugCache.set(file, headingSlugs(file));
    return slugCache.get(file);
  };

  for (const src of sources) {
    const file = path.resolve(root, src);
    if (!existsSync(file)) {
      violations.push(`${src}: manifest names this source but it does not exist`);
      continue;
    }
    const lines = readFileSync(file, "utf8").split("\n");
    let inFence = false;
    lines.forEach((line, idx) => {
      if (FENCE_RE.test(line)) {
        inFence = !inFence;
        return;
      }
      if (inFence) return;
      const codeRanges = inlineCodeRanges(line);
      for (const m of line.matchAll(LINK_RE)) {
        const [, target, fragment] = m;
        // Prose ABOUT the syntax, inside a code span, is not a reference.
        if (codeRanges.some(([s, e]) => m.index >= s && m.index < e)) continue;
        if (EXTERNAL_RE.test(target)) continue;
        const resolved = target === "" ? file : path.resolve(path.dirname(file), target);
        if (!resolved.endsWith(".md")) continue;
        if (!existsSync(resolved)) {
          violations.push(
            `${src}:${idx + 1}: link target does not exist: ${target} (fragment #${fragment})`,
          );
          continue;
        }
        const slugs = slugsFor(resolved);
        if (slugs.has(fragment)) continue;
        const rel = path.relative(root, resolved);
        const near = closest(fragment, slugs);
        violations.push(
          `${src}:${idx + 1}: no heading in ${rel} slugs to "#${fragment}"` +
            (near ? ` — closest existing anchor is "#${near}"` : "") +
            ` (github-slugger exact: no repeat-collapse, no trim)`,
        );
      }
    });
  }
  return violations;
}

const isMain = process.argv[1] && import.meta.url === `file://${process.argv[1]}`;
if (isMain) {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.error) {
    console.error(`check-docs-anchors: ${opts.error}`);
    process.exit(1);
  }
  const root = path.resolve(opts.root ?? DEFAULT_ROOT);
  const manifestPath = opts.manifest
    ? path.resolve(opts.manifest)
    : path.join(root, "docs-site", "content.manifest.json");
  const violations = checkDocsAnchors({ root, manifestPath });
  if (violations.length > 0) {
    console.error(
      `check-docs-anchors: ${violations.length} unresolved anchor(s) in synced pages — a renamed ` +
        `heading breaks these on GitHub, where the site build's link validator cannot see them:`,
    );
    for (const v of violations) console.error(`  ${v}`);
    process.exit(1);
  }
  process.exit(0);
}
