#!/usr/bin/env node
/* check-images.mjs — site guard: still-image budget, motion-media budget, and Markdown
 * image-reference sanity (non-empty alt, resolvable target) over the repository's authoritative
 * `docs/` prose tree.
 *
 * CLI: node docs-site/scripts/check-images.mjs [--root <repo>] [--max-still-bytes 409600]
 *      [--max-motion-bytes 8388608]
 *   - `--root` defaults to the repo root (two levels up from this file: docs-site/scripts -> site ->
 *     repo root). `<root>/docs/**` is scanned.
 *   - Still images (*.png, *.jpg, *.jpeg, *.svg) over `--max-still-bytes` are a violation.
 *   - Motion media (*.gif, *.mp4, *.webm) is checked against the SEPARATE, larger
 *     `--max-motion-bytes` budget — never the still budget.
 *   - Every `![alt](target)` in every markdown file under `<root>/docs`, PLUS the repository
 *     README.md, which lives outside that tree (see OUTSIDE_DOCS_MARKDOWN below), is checked: an empty `alt` is a
 *     violation naming file:line; a `target` that does not resolve relative to the referencing
 *     file's own directory is a violation naming file:line and the missing target. A match found
 *     only inside an inline code span (`` `...` ``) or a fenced code block is prose ABOUT the
 *     syntax, not a real reference, and is not checked — the same reasoning that keeps
 *     `docs/cookbook.md`'s "`![img]()`" example from being flagged as a broken image.
 *   - External targets (a URL, or an in-page anchor) are not resolved against the filesystem.
 *   - Exit 0 with no output when nothing is wrong. Exit 1, with one violation per line on stderr,
 *     otherwise.
 */

import { readdirSync, statSync, readFileSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const STILL_EXTENSIONS = new Set([".png", ".jpg", ".jpeg", ".svg"]);
const MOTION_EXTENSIONS = new Set([".gif", ".mp4", ".webm"]);
const MARKDOWN_EXTENSIONS = new Set([".md", ".mdx"]);

const IMAGE_REF_RE = /!\[([^\]]*)\]\(([^)]+)\)/g;
/* An HTML `<img>` is the ONLY way Markdown can size an image (GitHub honours `width=`/`height=`,
 * which README.md needs for a 2x wordmark PNG — a relative SVG does not render at all in a private
 * repository's README). It is the same kind of reference as `![alt](src)` and is checked the same
 * way: `alt` empty or missing is a violation, and a relative `src` must resolve. One tag per match;
 * attributes in any order; either quote style. */
const HTML_IMG_RE = /<img\b[^>]*>/gi;
const ATTR_RE = /\b(src|alt)\s*=\s*(?:"([^"]*)"|'([^']*)')/gi;

/** Yields `{alt, target}` for every image reference on ONE line — Markdown and HTML alike. */
function* imageRefs(line) {
  for (const match of line.matchAll(IMAGE_REF_RE)) yield { alt: match[1], target: match[2] };
  for (const tag of line.matchAll(HTML_IMG_RE)) {
    const attrs = { src: undefined, alt: "" };
    for (const a of tag[0].matchAll(ATTR_RE)) attrs[a[1].toLowerCase()] = a[2] ?? a[3] ?? "";
    if (attrs.src === undefined) continue; // not an image reference (nothing to resolve)
    yield { alt: attrs.alt, target: attrs.src };
  }
}

/* ONE MARKDOWN FILE THE `docs/**` WALK CANNOT SEE: the repository README, which carries image
 * references of its own and is the first page a visitor to the repository reads. A NAMED LIST, not a
 * glob: a repo-wide walk would pull in plans, vendored trees and anything a future directory adds.
 * Each entry is OPTIONAL (a fixture root without it is not a violation). A manifest source outside
 * `docs/` belongs here too; nothing enforces that but this comment. */
const OUTSIDE_DOCS_MARKDOWN = ["README.md"];

function parseArgs(argv) {
  const opts = {
    root: null,
    maxStillBytes: 400 * 1024,
    maxMotionBytes: 8 * 1024 * 1024,
  };
  const map = {
    "--root": "root",
    "--max-still-bytes": "maxStillBytes",
    "--max-motion-bytes": "maxMotionBytes",
  };
  for (let i = 0; i < argv.length; i += 1) {
    const key = map[argv[i]];
    if (!key) throw new Error(`unknown argument: ${argv[i]}`);
    const value = argv[i + 1];
    if (value === undefined) throw new Error(`${argv[i]} needs a value`);
    if (key === "root") {
      opts[key] = value;
    } else {
      // M7: a non-numeric budget value must never silently disable
      // the budget check it configures — `size > NaN` is always false, so a typo'd argument
      // (e.g. a missing value swallowed by the flag before it) would otherwise pass every file
      // unconditionally rather than reporting the misconfiguration.
      const num = Number(value);
      if (Number.isNaN(num)) {
        throw new Error(`${argv[i]} ${value} is not a number`);
      }
      opts[key] = num;
    }
    i += 1;
  }
  return opts;
}

function listFilesRecursive(dir) {
  const out = [];
  if (!existsSync(dir)) return out;
  for (const name of readdirSync(dir).sort()) {
    const abs = path.join(dir, name);
    const st = statSync(abs);
    if (st.isDirectory()) {
      out.push(...listFilesRecursive(abs));
    } else {
      out.push(abs);
    }
  }
  return out;
}

/** Strip inline code spans (`` `...` ``) from a line — a match only inside one is prose about the
 * syntax, not a real reference. Assumes backticks are balanced within the line, which holds for
 * every occurrence in this repository's prose today. */
function stripInlineCode(line) {
  return line.replace(/`[^`]*`/g, "");
}

function isExternalOrAnchor(target) {
  return /^([a-z][a-z0-9+.-]*:)/i.test(target) || target.startsWith("#");
}

/**
 * @param {{ root: string, maxStillBytes: number, maxMotionBytes: number }} opts
 * @returns {string[]} violation lines (empty when clean)
 */
export function checkImages(opts) {
  const root = path.resolve(opts.root);
  const docsDir = path.join(root, "docs");
  const violations = [];

  // I1: a missing/empty docs/ is not a pass. House doctrine — a
  // guard that finds nothing to scan must not report success (the same non-vacuity shape
  // check-public-leaks/check-site-build already use).
  const files = listFilesRecursive(docsDir);
  if (!existsSync(docsDir) || files.length === 0) {
    return [`${docsDir} is missing or empty — nothing to scan is not a pass`];
  }

  for (const abs of files) {
    const ext = path.extname(abs).toLowerCase();
    const rel = path.relative(root, abs);
    if (STILL_EXTENSIONS.has(ext)) {
      const size = statSync(abs).size;
      if (size > opts.maxStillBytes) {
        violations.push(`${rel}: ${size} bytes exceeds the still-image budget (${opts.maxStillBytes} bytes)`);
      }
    } else if (MOTION_EXTENSIONS.has(ext)) {
      const size = statSync(abs).size;
      if (size > opts.maxMotionBytes) {
        violations.push(`${rel}: ${size} bytes exceeds the motion-media budget (${opts.maxMotionBytes} bytes)`);
      }
    } else if (MARKDOWN_EXTENSIONS.has(ext)) {
      violations.push(...checkMarkdownImageRefs(abs, rel));
    }
  }

  for (const relOutside of OUTSIDE_DOCS_MARKDOWN) {
    const abs = path.join(root, relOutside);
    if (existsSync(abs)) violations.push(...checkMarkdownImageRefs(abs, relOutside));
  }

  return violations;
}

/** Every `![alt](target)` in one markdown file, fenced and inline code skipped. */
function checkMarkdownImageRefs(abs, rel) {
  const violations = [];
  const lines = readFileSync(abs, "utf8").split("\n");
  let inFence = false;
  for (let i = 0; i < lines.length; i += 1) {
    const rawLine = lines[i];
    if (/^\s*```/.test(rawLine)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) continue;
    const line = stripInlineCode(rawLine);
    for (const { alt, target } of imageRefs(line)) {
      const lineNo = i + 1;
      if (alt.trim() === "") {
        violations.push(`${rel}:${lineNo}: empty alt text for image reference (${target})`);
      }
      if (!isExternalOrAnchor(target)) {
        const resolved = path.resolve(path.dirname(abs), target);
        if (!existsSync(resolved)) {
          violations.push(`${rel}:${lineNo}: image reference target does not exist: ${target}`);
        }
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
    const root = parsed.root ? path.resolve(parsed.root) : path.resolve(here, "..", "..");
    const violations = checkImages({ ...parsed, root });
    if (violations.length > 0) {
      for (const v of violations) console.error(v);
      process.exit(1);
    }
    process.exit(0);
  } catch (err) {
    console.error(`check-images: ${err.message}`);
    process.exit(1);
  }
}
