#!/usr/bin/env node
/* check-site-build.mjs: a post-build validator that fails a green Astro build hiding a
 * route-collision warning, a missing page or a page that rendered as a bare title.
 *
 * CLI: node docs-site/scripts/check-site-build.mjs --dist <dir> --manifest <file>
 *      [--build-log <file>] [--repo-root <dir>]
 *   - `--dist` empty or missing -> exit 1 immediately (non-vacuity), before any other check.
 *   - For every manifest entry, the served path is `slugPath('', slug)` (a slug ending in `/index`
 *     serves at the parent path), and `<dist><servedPath>index.html` must exist. A missing one is a
 *     violation naming the slug.
 *   - `architecture/c4-all-views` is ALWAYS required in dist, independent of the manifest, so a
 *     manifest that quietly dropped the generated page cannot satisfy its own expectations.
 *   - If `--build-log` is given, every line matching the route-collision warning shape is a
 *     violation unless its trimmed text is exactly the one known /404 waiver line, and every line
 *     carrying `[ERROR]` is a violation with no waiver (astro build exits 0 on a content-loader
 *     error). A supplied but missing log is itself a violation.
 *   - Minimum body: for every manifest entry whose `src` resolves under `--repo-root` (omit the flag
 *     to turn this off), the dist page's rendered text inside its `sl-markdown-content` div must be
 *     at least MIN_BODY_RATIO of the source markdown's character count (frontmatter stripped). A page
 *     with no such div counts as 0 characters. Generated sources are skipped.
 *   - Edit links: with `--repo-root`, every synced page's "Edit page" link is
 *     `<REPO_URL>/edit/<REPO_BRANCH>/<src>` and that file exists under the root; the generated page has none.
 *     In any case no page links an edit into docs-site/src/content/docs/ except its index.mdx.
 *   - `<dist>/llms.txt` must exist with a `# restactd` heading; `llms-full.txt` and `llms-small.txt` must exist.
 *   - Exit 1 if any violation is found (each printed on stderr), exit 0 otherwise.
 */

import { existsSync, readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { slugPath } from "./sync-content.mjs";
import { REPO_URL, REPO_BRANCH } from "../site.config.mjs";

const HARDCODED_PAGES = ["architecture/c4-all-views"];

const KNOWN_404_WAIVER_LINE =
  "Could not render `/404` from route `/[...slug]` as it conflicts with higher priority route `/404`.";

const COLLISION_LINE_RE = /Could not render .* conflicts with higher priority route.*/;

// A page collapsed to a bare title renders ~0 of its source; the tightest legitimate page keeps well
// above this.
const MIN_BODY_RATIO = 0.2;

const ERROR_LINE_RE = /\[ERROR\]/;

// Starlight's "Edit page" anchor.
const EDIT_LINK_RE = /<a href="([^"]*)"[^>]*class="[^"]*sl-flex print:hidden/g;
const CONTENT_TREE_EDIT = `${REPO_URL}/edit/${REPO_BRANCH}/docs-site/src/content/docs/`;

const HOME_SRC = "docs-site/src/content/docs/index.mdx";

const pageIndexPath = (dist, slug) => path.join(dist, ...slugPath("", slug).split("/").filter(Boolean), "index.html");
const editLinksOf = (html) => [...html.matchAll(EDIT_LINK_RE)].map((m) => m[1]);

function htmlFilesUnder(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) return e.name === "_astro" ? [] : htmlFilesUnder(p);
    return e.name.endsWith(".html") ? [p] : [];
  });
}

function parseArgs(argv) {
  const opts = { dist: null, manifest: null, buildLog: null, repoRoot: null };
  const map = { "--dist": "dist", "--manifest": "manifest", "--build-log": "buildLog", "--repo-root": "repoRoot" };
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

function distHasPage(dist, slug) {
  return existsSync(pageIndexPath(dist, slug));
}

/** Strip a leading YAML frontmatter block, mirroring sync-content.mjs's own stripLeadingFrontmatter. */
function stripLeadingFrontmatter(text) {
  const lines = text.split("\n");
  if (lines[0]?.trim() !== "---") return text;
  const end = lines.findIndex((l, i) => i > 0 && l.trim() === "---");
  if (end === -1) return text;
  return lines.slice(end + 1).join("\n");
}

/**
 * The rendered text length of a dist page's `sl-markdown-content` div — the Starlight body
 * wrapper (verified against real `docs-site/dist` output). A page with no such div renders as 0, never
 * a skip: that is exactly mutation 1's shape.
 */
function renderedBodyLength(distIndexHtmlPath) {
  if (!existsSync(distIndexHtmlPath)) return 0;
  const html = readFileSync(distIndexHtmlPath, "utf8");
  const marker = html.indexOf("sl-markdown-content");
  if (marker === -1) return 0;
  const openEnd = html.indexOf(">", marker) + 1;
  const footerStart = html.indexOf("<footer", openEnd);
  const chunk = html.slice(openEnd, footerStart === -1 ? undefined : footerStart);
  const text = chunk.replace(/<[^>]+>/g, "").replace(/\s+/g, " ").trim();
  return text.length;
}

/**
 * @param {{ dist: string, manifest: string, buildLog?: string, repoRoot?: string }} opts
 * @returns {string[]} violations
 */
export function checkSiteBuild(opts) {
  const violations = [];

  const distExists = opts.dist && existsSync(opts.dist);
  const distNonEmpty = distExists && readdirSync(opts.dist).length > 0;
  if (!distNonEmpty) {
    return [`--dist ${opts.dist ?? "(none)"} is missing or empty — a nav-free build must never exit 0`];
  }

  const manifest = JSON.parse(readFileSync(opts.manifest, "utf8"));
  for (const entry of manifest) {
    const slug = entry.slug;
    if (!distHasPage(opts.dist, slug)) {
      violations.push(`dist missing manifest slug: ${slug}`);
      continue;
    }

    // Every diagram fits the column: a canvas with an inline min-width would scroll sideways.
    const pageHtml = readFileSync(pageIndexPath(opts.dist, slug), "utf8");
    if (/class="ta-diagram-canvas"[^>]*min-width/.test(pageHtml)) {
      violations.push(`${slug}: a diagram canvas carries an inline min-width; diagrams fit the column`);
    }

    // Edit link: off unless --repo-root is supplied.
    if (opts.repoRoot) {
      const links = editLinksOf(pageHtml);
      if (entry.src.startsWith("generated:")) {
        if (links.length) violations.push(`${slug}: the generated page has an Edit link (${links[0]}); it has no source to edit`);
      } else if (links.length === 0) {
        violations.push(`${slug}: no Edit link`);
      } else {
        const expected = `${REPO_URL}/edit/${REPO_BRANCH}/${entry.src}`;
        if (links[0] !== expected) violations.push(`${slug}: Edit link ${links[0]} expected ${expected}`);
        else if (!existsSync(path.join(opts.repoRoot, entry.src))) violations.push(`${slug}: Edit link source ${entry.src} does not exist under the repo root`);
      }
    }

    // Minimum body: off unless --repo-root is supplied; skipped per entry when `src` is not a file there.
    if (!opts.repoRoot) continue;
    const srcPath = path.join(opts.repoRoot, entry.src);
    if (!existsSync(srcPath)) continue;
    const sourceText = stripLeadingFrontmatter(readFileSync(srcPath, "utf8"));
    const sourceLen = sourceText.trim().length;
    if (sourceLen === 0) continue;
    const distIndexPath = pageIndexPath(opts.dist, slug);
    const renderedLen = renderedBodyLength(distIndexPath);
    const ratio = renderedLen / sourceLen;
    if (ratio < MIN_BODY_RATIO) {
      violations.push(
        `dist page body looks truncated: ${slug} (rendered ${renderedLen} chars vs source ` +
          `${sourceLen} chars, ratio ${ratio.toFixed(3)} < floor ${MIN_BODY_RATIO})`,
      );
    }
  }

  // The hand-written home page edits its own source in the content tree.
  if (opts.repoRoot) {
    const homeFile = path.join(opts.dist, "index.html");
    const links = existsSync(homeFile) ? editLinksOf(readFileSync(homeFile, "utf8")) : [];
    const expected = `${REPO_URL}/edit/${REPO_BRANCH}/${HOME_SRC}`;
    if (links.length === 0) violations.push("home page: no Edit link");
    else if (links[0] !== expected) violations.push(`home page: Edit link ${links[0]} expected ${expected}`);
    else if (!existsSync(path.join(opts.repoRoot, HOME_SRC))) violations.push(`home page: Edit link source ${HOME_SRC} does not exist under the repo root`);
  }

  // Hardcoded pages, independent of the manifest.
  for (const slug of HARDCODED_PAGES) {
    if (!distHasPage(opts.dist, slug)) {
      violations.push(`dist missing hardcoded page: ${slug}`);
    }
  }

  // A copied page edits its source, never the generated copy; only the hand-written home page links into the content tree.
  for (const f of htmlFilesUnder(opts.dist)) {
    for (const href of editLinksOf(readFileSync(f, "utf8"))) {
      if (href.startsWith(CONTENT_TREE_EDIT) && href !== `${REPO_URL}/edit/${REPO_BRANCH}/${HOME_SRC}`) {
        violations.push(`${path.relative(opts.dist, f)}: Edit link points into the generated content tree: ${href}`);
      }
    }
  }

  // The llms.txt index (starlight-llms-txt) must be emitted and name the project.
  const llmsFile = path.join(opts.dist, "llms.txt");
  if (!existsSync(llmsFile)) violations.push("dist missing llms.txt");
  else if (!/^# restactd$/m.test(readFileSync(llmsFile, "utf8"))) violations.push("llms.txt does not name the project: no `# restactd` heading");
  for (const f of ["llms-full.txt", "llms-small.txt"]) {
    if (!existsSync(path.join(opts.dist, f))) violations.push(`dist missing ${f}`);
  }

  // One light per diagram: at most one element in a drawing carries the focus line (see oneLight in
  // sync-content.mjs). A second means the restactd boundary or another element is lit again.
  const diagrams = path.join(opts.dist, "diagrams");
  if (existsSync(diagrams)) {
    const theme = readFileSync(new URL("../src/styles/theme.css", import.meta.url), "utf8");
    const focus = /--c4-focus-line:\s*(#[0-9a-fA-F]{6})/.exec(theme)?.[1];
    if (!focus) violations.push("theme.css has no --c4-focus-line token to check diagrams against");
    else {
      const strokeLit = new RegExp(`stroke:\\s*${focus}`, "gi");
      for (const f of readdirSync(diagrams).filter((n) => n.endsWith(".svg"))) {
        const n = (readFileSync(path.join(diagrams, f), "utf8").match(strokeLit) ?? []).length;
        if (n > 1) violations.push(`diagrams/${f}: ${n} lit elements (${focus}); a diagram carries one light`);
      }
    }
  }

  // Build-log route-collision scan. A SUPPLIED but nonexistent or misspelled --build-log is a loud
  // violation, never a silent narrowing of this whole half: `make docs-site-check` always tees a
  // real one, so a missing path here is a real misconfiguration. Only the absence of `--build-log` ENTIRELY (opts.buildLog itself falsy)
  // skips this section, since the flag is documented as optional.
  if (opts.buildLog && !existsSync(opts.buildLog)) {
    violations.push(`--build-log ${opts.buildLog} does not exist — a supplied build log must be readable`);
  } else if (opts.buildLog) {
    const text = readFileSync(opts.buildLog, "utf8");
    for (const line of text.split("\n")) {
      const match = COLLISION_LINE_RE.exec(line);
      if (!match) continue;
      const full = match[0].trim();
      if (full !== KNOWN_404_WAIVER_LINE) {
        violations.push(`build log route collision (not the known /404 waiver): ${full}`);
      }
    }
    for (const line of text.split("\n")) {
      if (ERROR_LINE_RE.test(line)) {
        violations.push(`build log carries an [ERROR] line (astro build exits 0 on these): ${line.trim()}`);
      }
    }
  }

  return violations;
}

const isMain = process.argv[1] && import.meta.url === `file://${path.resolve(process.argv[1])}`;
if (isMain) {
  try {
    const parsed = parseArgs(process.argv.slice(2));
    if (!parsed.dist) throw new Error("--dist is required");
    if (!parsed.manifest) throw new Error("--manifest is required");
    const violations = checkSiteBuild(parsed);
    if (violations.length > 0) {
      for (const v of violations) console.error(v);
      process.exit(1);
    }
    process.exit(0);
  } catch (err) {
    console.error(`check-site-build: ${err.message}`);
    process.exit(1);
  }
}
