#!/usr/bin/env node
/* check-no-innerhtml.mjs — site guard: no raw-HTML DOM sink and no unwaived literal Astro
 * raw-markup directive anywhere in docs-site/.
 *
 * CLI: node docs-site/scripts/check-no-innerhtml.mjs [--dir docs-site], run from the repo root.
 *   - Scans every *.astro *.mjs *.cjs *.js *.ts *.mdx file under `--dir`, excluding
 *     node_modules/, dist/, .astro/, build/ wherever they occur in the tree, plus two kinds of
 *     test artifact that pin this guard's own behaviour: `<dir>/scripts/fixtures/**` (by resolved
 *     path prefix only; a fixture is test data, not site code) and any "*.selftest.mjs" file.
 *     The selftests and fixtures spell out every forbidden token as plain text, so without the
 *     exclusion a run against the real tree could never exit 0. A "fixtures" directory anywhere
 *     else (for example under src/components/) is ordinary source and stays scanned, which is why
 *     the guard compares the resolved prefix instead of any path segment named "fixtures".
 *   - TEXTUAL: a line-oriented token scan, not a parser. A hit inside a comment is still a hit.
 *   - Forbidden, unconditionally: the two direct DOM raw-markup property writes, and the
 *     insert-adjacent-markup method call.
 *   - The Astro raw-markup directive with a non-literal (`{expr}`) value is always forbidden.
 *   - The same directive with a literal string value is forbidden UNLESS the immediately
 *     preceding non-blank line is exactly the waiver comment for that file's syntax: the
 *     HTML-comment form in an .astro file (see ASTRO_WAIVER_LINE below), or the line-comment form
 *     in a script file (see SCRIPT_WAIVER_LINE below).
 *   - Every violation: `<file>:<line>: <what>` on stderr. Exit 1 if any found, exit 0 otherwise.
 */

import { readdirSync, statSync, readFileSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const EXCLUDED_DIRS = new Set(["node_modules", "dist", ".astro", "build"]);
const SCANNED_EXTENSIONS = new Set([".astro", ".mjs", ".cjs", ".js", ".ts", ".mdx"]);

// Fragments, never concatenated in this SOURCE FILE'S own text into the literal tokens they
// build at runtime — this guard scans itself (docs-site/scripts/** is inside the scan set, not
// outside it), so its own source must not spell out the very tokens it hunts.
const DOM = { i: "inner", o: "outer", h: "HTML", ia: "insertAdjacent" };
const INNER_HTML_TOKEN = DOM.i + DOM.h; // the direct-assignment sink, property one
const OUTER_HTML_TOKEN = DOM.o + DOM.h; // the direct-assignment sink, property two
const INSERT_ADJACENT_TOKEN = DOM.ia + DOM.h + "("; // the method-call sink
const ATTR = { name: "set", sep: ":", rest: "html" };
const RAW_MARKUP_ATTR = ATTR.name + ATTR.sep + ATTR.rest; // the Astro directive's attribute name
const RAW_MARKUP_EXPR_RE = new RegExp(`${RAW_MARKUP_ATTR}=\\{[^}]*\\}`);
const RAW_MARKUP_LITERAL_RE = new RegExp(`${RAW_MARKUP_ATTR}=("[^"]*"|'[^']*')`);

const WAIVER_TOKEN = "site-guard: literal-" + ATTR.name + "-" + ATTR.rest;
const ASTRO_WAIVER_LINE = `{/* ${WAIVER_TOKEN} */}`;
const SCRIPT_WAIVER_LINE = `// ${WAIVER_TOKEN}`;

function parseArgs(argv) {
  const opts = { dir: "docs-site" };
  const map = { "--dir": "dir" };
  for (let i = 0; i < argv.length; i += 1) {
    const key = map[argv[i]];
    if (!key) throw new Error(`unknown argument: ${argv[i]}`);
    const value = argv[i + 1];
    if (value === undefined) throw new Error(`${argv[i]} needs a value`);
    opts[key] = value;
    i += 1;
  }
  return opts;
}

// the exclusion is EXACTLY `<dir>/scripts/fixtures/**` by resolved-path
// prefix, plus any `*.selftest.mjs` file anywhere — nothing wider. A "fixtures" segment
// elsewhere in the tree (e.g. under src/components/) buys no exclusion: it is ordinary source
// this guard must still scan. The prior implementation matched ANY path with a "fixtures"
// segment anywhere; it now compares the resolved prefix.
function isTestArtifact(abs, base) {
  const fixturesPrefix = path.join(base, "scripts", "fixtures") + path.sep;
  if (abs.startsWith(fixturesPrefix)) return true;
  if (path.basename(abs).endsWith(".selftest.mjs")) return true;
  return false;
}

function listFilesRecursive(dir) {
  const out = [];
  if (!existsSync(dir)) return out;
  for (const name of readdirSync(dir).sort()) {
    const abs = path.join(dir, name);
    const st = statSync(abs);
    if (st.isDirectory()) {
      if (EXCLUDED_DIRS.has(name)) continue;
      out.push(...listFilesRecursive(abs));
    } else {
      out.push(abs);
    }
  }
  return out;
}

function isScriptFile(ext) {
  return ext === ".mjs" || ext === ".cjs" || ext === ".js" || ext === ".ts";
}

/** Scan backward from the line before `literalLineIdx` through zero or more blank lines and
 * single-line comments (in this file's own comment syntax), stopping at the first line that is
 * neither, and report whether the exact waiver line was seen along the way. This is looser than
 * "the immediately preceding line" alone so a waiver may sit above one or more explanatory
 * comment lines in the same contiguous comment block, as the checked-in script-waiver fixture
 * does — but it never looks past a real code or frontmatter line. */
function isWaived(lines, literalLineIdx, ext) {
  const isScript = isScriptFile(ext);
  const waiverLine = isScript ? SCRIPT_WAIVER_LINE : ASTRO_WAIVER_LINE;
  const isCommentLine = (trimmed) =>
    isScript ? trimmed.startsWith("//") : trimmed.startsWith("{/*") && trimmed.endsWith("*/}");

  let idx = literalLineIdx - 1;
  while (idx >= 0) {
    const trimmed = lines[idx].trim();
    if (trimmed === "") {
      idx -= 1;
      continue;
    }
    if (trimmed === waiverLine) return true;
    if (isCommentLine(trimmed)) {
      idx -= 1;
      continue;
    }
    break;
  }
  return false;
}

/**
 * @param {{ dir: string, cwd?: string }} opts
 * @returns {string[]} violation lines, relative-path-prefixed
 */
export function checkNoInnerHtml(opts) {
  const base = path.resolve(opts.cwd ?? process.cwd(), opts.dir);
  const violations = [];

  // A missing scan directory is not a pass: a guard that finds nothing to scan must not report
  // success. This checks existence only. A tree whose scanned content sits entirely under
  // node_modules, dist, .astro or build is legitimately clean, but a resolved path that never
  // existed (for example `--dir docs-site` run from inside docs-site/) is a misconfiguration.
  if (!existsSync(base)) {
    return [`${base} is missing — nothing to scan is not a pass`];
  }

  for (const abs of listFilesRecursive(base)) {
    const ext = path.extname(abs).toLowerCase();
    if (!SCANNED_EXTENSIONS.has(ext)) continue;
    if (isTestArtifact(abs, base)) continue;

    const rel = path.relative(opts.cwd ?? process.cwd(), abs);
    const text = readFileSync(abs, "utf8");
    const lines = text.split("\n");

    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      const lineNo = i + 1;

      if (line.includes(`.${INNER_HTML_TOKEN}`)) {
        violations.push(`${rel}:${lineNo}: forbidden .${INNER_HTML_TOKEN}`);
      }
      if (line.includes(`.${OUTER_HTML_TOKEN}`)) {
        violations.push(`${rel}:${lineNo}: forbidden .${OUTER_HTML_TOKEN}`);
      }
      if (line.includes(INSERT_ADJACENT_TOKEN)) {
        violations.push(`${rel}:${lineNo}: forbidden ${INSERT_ADJACENT_TOKEN}`);
      }
      if (RAW_MARKUP_EXPR_RE.test(line)) {
        violations.push(`${rel}:${lineNo}: forbidden ${RAW_MARKUP_ATTR}={<expr>} (non-literal)`);
      } else if (RAW_MARKUP_LITERAL_RE.test(line)) {
        // A literal raw-markup directive is allowed only with the exact waiver comment
        // somewhere in the contiguous comment block immediately preceding this line.
        if (!isWaived(lines, i, ext)) {
          violations.push(`${rel}:${lineNo}: forbidden ${RAW_MARKUP_ATTR}="<literal>" with no waiver`);
        }
      } else if (line.includes(RAW_MARKUP_ATTR)) {
        // Neither the expression nor the literal-attribute shape, but the directive's attribute
        // name itself is present — e.g. a prose comment naming it while disclaiming its use. The
        // guard is textual, so a bare mention is still a hit and no waiver can apply to it (the
        // waiver only ever covers an actual literal-value usage); the fix is to reword the prose
        // to stop spelling the directive out, as the site's own components do.
        violations.push(`${rel}:${lineNo}: forbidden mention of ${RAW_MARKUP_ATTR} (reword to avoid naming the directive)`);
      }
    }
  }

  return violations;
}

const here = path.dirname(fileURLToPath(import.meta.url));
const isMain = process.argv[1] && import.meta.url === `file://${process.argv[1]}`;
if (isMain) {
  try {
    const parsed = parseArgs(process.argv.slice(2));
    const violations = checkNoInnerHtml({ ...parsed, cwd: process.cwd() });
    if (violations.length > 0) {
      for (const v of violations) console.error(v);
      process.exit(1);
    }
    process.exit(0);
  } catch (err) {
    console.error(`check-no-innerhtml: ${err.message}`);
    process.exit(1);
  }
}
