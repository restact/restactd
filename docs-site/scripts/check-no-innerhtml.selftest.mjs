#!/usr/bin/env node
// check-no-innerhtml.selftest.mjs — self-tests for docs-site/scripts/check-no-innerhtml.mjs
//, the textual guard for CLAUDE.md's "no innerHTML/outerHTML/insertAdjacentHTML/
// unwaived set:html" invariant, extended to site/.
//
//   node docs-site/scripts/check-no-innerhtml.selftest.mjs
//
// ------------------------------------------------------------------------------------------
// HERMETIC BY CONSTRUCTION. Every fixture-driven case assembles a fresh os.tmpdir() tree shaped
// `<tmp>/docs-site/...`, copying one or more single-file fixtures from
// docs-site/scripts/fixtures/html/cases/** into it at whatever relative location the case needs to
// prove (inside src/ to prove detection, inside node_modules/ or dist/ to prove exclusion), then
// spawns the CLI with `cwd: tmp, args: ["--dir", "docs-site"]` — mirroring the real invocation, which
// runs from the repo root with `--dir site` defaulted. Deletes the tmp tree when done.
//
// ------------------------------------------------------------------------------------------
// THE CONTRACT THIS FILE PINS (docs-site/scripts/check-no-innerhtml.mjs does not exist yet — this IS
// the spec)
// ------------------------------------------------------------------------------------------
//   CLI: node docs-site/scripts/check-no-innerhtml.mjs [--dir site], run from the repo root.
//     - Scans every `*.astro *.mjs *.cjs *.js *.ts *.mdx` file under `<dir>`, EXCLUDING
//       `node_modules/`, `dist/`, `.astro/`, `build/` wherever they occur in the tree.
//     - The guard is TEXTUAL: a line-oriented token scan, not a parser. A hit inside a comment is
//       still a hit — commenting out a call site does not un-flag it.
//     - Forbidden, unconditionally (no waiver exists): `.innerHTML`, `.outerHTML`,
//       `insertAdjacentHTML(`.
//     - `set:html={<any expression>}` (non-literal) is always forbidden.
//     - `set:html="<literal>"` is forbidden UNLESS the immediately preceding non-blank line is
//       exactly the waiver comment for that file's syntax: `{/* site-guard: literal-set-html */}`
//       in a `.astro` file, or `// site-guard: literal-set-html` in a script file (`.mjs/.cjs/.js/
//       .ts`). The waiver is a literal string match on that one preceding line, not a pattern.
//     - Every violation is reported on stderr as `<file>:<line>: <what>`. Exit 1 if any violation
//       is found, exit 0 otherwise (including the case where nothing under `<dir>` contains any
//       of the tokens at all).
//
// ==============================================================================================
// THE DECLARED CASE COUNT
// ==============================================================================================
// Fifteen cases: the five always-forbidden tokens (innerHTML, outerHTML, insertAdjacentHTML,
// set:html-expression, set:html-literal-without-waiver), the two waiver forms (astro
// HTML-comment, script line-comment), the node_modules/dist exclusion, the token-in-a-comment
// case (proving the guard is textual by design), three exclusion-scope pins (a
// "fixtures" path segment OUTSIDE docs-site/scripts/fixtures/ is NOT excluded; a non-selftest
// docs-site/scripts/*.mjs file is still scanned; astro.config.mjs is still scanned), a non-vacuity
// pin (a nonexistent --dir is exit 1 naming the directory), the real docs-site/ tree, and
// a clean negative control.
export const EXPECTED_CASES = 15;

import { mkdtempSync, cpSync, rmSync, mkdirSync, existsSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "..", ".."); // docs-site/scripts -> site -> repo root
const casesDir = path.join(here, "fixtures", "html", "cases");
const cliPath = path.join(here, "check-no-innerhtml.mjs");

// --- fixture helpers --------------------------------------------------------------------------

function freshTmp() {
  return mkdtempSync(path.join(os.tmpdir(), "check-no-innerhtml-fixture-"));
}

function cleanup(root) {
  rmSync(root, { recursive: true, force: true });
}

/** Copy a single named fixture file from fixtures/html/cases/ to `<tmp>/docs-site/<relPath>`. */
function place(tmp, caseName, relPath) {
  const dest = path.join(tmp, "docs-site", relPath);
  mkdirSync(path.dirname(dest), { recursive: true });
  cpSync(path.join(casesDir, caseName), dest);
}

function runCli(tmp, args = ["--dir", "docs-site"]) {
  if (!existsSync(cliPath)) {
    throw new Error(
      `docs-site/scripts/check-no-innerhtml.mjs does not exist yet — the guard is not implemented`,
    );
  }
  return spawnSync("node", [cliPath, ...args], { cwd: tmp, encoding: "utf8" });
}

function runCliRepo(args) {
  if (!existsSync(cliPath)) {
    throw new Error(
      `docs-site/scripts/check-no-innerhtml.mjs does not exist yet — the guard is not implemented`,
    );
  }
  return spawnSync("node", [cliPath, ...args], { cwd: repoRoot, encoding: "utf8" });
}

function assert(cond, message) {
  if (!cond) throw new Error(message);
}

function combined(result) {
  return `${result.stdout ?? ""}${result.stderr ?? ""}`;
}

// ------------------------------------------------------------------------------------------

export async function runSelfTests() {
  const failures = [];
  let total = 0;

  async function check(name, fn) {
    total += 1;
    try {
      await fn();
    } catch (err) {
      failures.push(`${name}: ${err.message}`);
    }
  }

  const forbiddenCases = [
    ["1. el.innerHTML = x -> exit 1 naming file:line", "inner-html.mjs", "src/inner-html.mjs"],
    ["2. el.outerHTML = x -> exit 1 naming file:line", "outer-html.mjs", "src/outer-html.mjs"],
    [
      "3. el.insertAdjacentHTML( -> exit 1 naming file:line",
      "insert-adjacent-html.mjs",
      "src/insert-adjacent-html.mjs",
    ],
    [
      "4. set:html={expr} (non-literal) -> exit 1 naming file:line",
      "set-html-expr.astro",
      "src/set-html-expr.astro",
    ],
    [
      "5. set:html=\"literal\" with NO waiver -> exit 1 naming file:line",
      "set-html-literal-no-waiver.astro",
      "src/set-html-literal-no-waiver.astro",
    ],
  ];

  for (const [name, fixtureFile, relPath] of forbiddenCases) {
    await check(name, async () => {
      const tmp = freshTmp();
      try {
        place(tmp, fixtureFile, relPath);
        const result = runCli(tmp);
        assert(result.status === 1, `expected exit 1, got ${result.status} (${combined(result)})`);
        assert(
          new RegExp(`${relPath.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}:\\d+`).test(combined(result)),
          `expected the violation to name ${relPath}:<line>, got:\n${combined(result)}`,
        );
      } finally {
        cleanup(tmp);
      }
    });
  }

  // ==============================================================================================
  // 6. set:html="literal" with the astro HTML-comment waiver on the preceding line -> exit 0
  // ==============================================================================================
  await check(
    '6. set:html="literal" waived with {/* site-guard: literal-set-html */} on the preceding line -> exit 0',
    async () => {
      const tmp = freshTmp();
      try {
        place(tmp, "set-html-literal-waived.astro", "src/set-html-literal-waived.astro");
        const result = runCli(tmp);
        assert(
          result.status === 0,
          `expected exit 0 (the literal is reviewer-waived), got ${result.status} (${combined(result)})`,
        );
      } finally {
        cleanup(tmp);
      }
    },
  );

  // ==============================================================================================
  // 7. the literal token waived with the script-comment form ("// site-guard: literal-set-html")
  // ==============================================================================================
  await check(
    "7. the literal-set-html token waived with // site-guard: literal-set-html in a script file -> exit 0",
    async () => {
      const tmp = freshTmp();
      try {
        place(tmp, "set-html-literal-script-waived.mjs", "scripts/set-html-literal-script-waived.mjs");
        const result = runCli(tmp);
        assert(
          result.status === 0,
          `expected exit 0 (the script-comment waiver form), got ${result.status} (${combined(result)})`,
        );
      } finally {
        cleanup(tmp);
      }
    },
  );

  // ==============================================================================================
  // 8. the exclusion set works: the token exists only under node_modules/ and dist/
  // ==============================================================================================
  await check(
    "8. a forbidden token present ONLY under node_modules/ and dist/ -> exit 0 (excluded trees)",
    async () => {
      const tmp = freshTmp();
      try {
        place(tmp, "inner-html.mjs", "node_modules/some-pkg/inner-html.mjs");
        place(tmp, "outer-html.mjs", "dist/bundle/outer-html.mjs");
        const result = runCli(tmp);
        assert(
          result.status === 0,
          `expected exit 0 — node_modules/ and dist/ must be excluded from the scan, got ` +
            `${result.status} (${combined(result)})`,
        );
      } finally {
        cleanup(tmp);
      }
    },
  );

  // ==============================================================================================
  // 9. a token inside a comment is still a hit — the guard is textual by design
  // ==============================================================================================
  await check("9. a forbidden token inside a comment -> exit 1 (textual guard, by design)", async () => {
    const tmp = freshTmp();
    try {
      place(tmp, "token-in-comment.mjs", "src/token-in-comment.mjs");
      const result = runCli(tmp);
      assert(
        result.status === 1,
        `expected exit 1 — a commented-out call site is still a hit for a token grep, got ` +
          `${result.status} (${combined(result)})`,
      );
      assert(
        /token-in-comment\.mjs:\d+/.test(combined(result)),
        `expected the violation to name src/token-in-comment.mjs:<line>, got:\n${combined(result)}`,
      );
    } finally {
      cleanup(tmp);
    }
  });

  // ==============================================================================================
  // 10. a "fixtures" segment OUTSIDE docs-site/scripts/fixtures/ is NOT excluded
  // ==============================================================================================
  // the exclusion is exactly `docs-site/scripts/fixtures/**` and `*.selftest.mjs` by
  // resolved-path prefix — nothing wider. A "fixtures" directory anywhere else in the tree (e.g.
  // under src/components/) is ordinary source and must still be scanned.
  await check(
    '10. a sink under src/components/fixtures/ (a "fixtures" segment OUTSIDE ' +
      "docs-site/scripts/fixtures/) -> exit 1, still scanned",
    async () => {
      const tmp = freshTmp();
      try {
        place(tmp, "inner-html.mjs", "src/components/fixtures/sneaky.mjs");
        const result = runCli(tmp);
        assert(
          result.status === 1,
          `expected exit 1 — only docs-site/scripts/fixtures/** is excluded, a "fixtures" segment ` +
            `elsewhere must not buy exclusion, got ${result.status} (${combined(result)})`,
        );
        assert(
          /src[\\/]components[\\/]fixtures[\\/]sneaky\.mjs:\d+/.test(combined(result)),
          `expected the violation to name src/components/fixtures/sneaky.mjs:<line>, got:\n${combined(result)}`,
        );
      } finally {
        cleanup(tmp);
      }
    },
  );

  // ==============================================================================================
  // 11. a non-selftest docs-site/scripts/*.mjs file is still scanned
  // ==============================================================================================
  await check(
    "11. a sink in a non-selftest docs-site/scripts/*.mjs file -> exit 1, still scanned",
    async () => {
      const tmp = freshTmp();
      try {
        place(tmp, "inner-html.mjs", "scripts/some-other-tool.mjs");
        const result = runCli(tmp);
        assert(
          result.status === 1,
          `expected exit 1 — only *.selftest.mjs is excluded among scripts/, an ordinary ` +
            `scripts/*.mjs file must still be scanned, got ${result.status} (${combined(result)})`,
        );
        assert(
          /scripts[\\/]some-other-tool\.mjs:\d+/.test(combined(result)),
          `expected the violation to name scripts/some-other-tool.mjs:<line>, got:\n${combined(result)}`,
        );
      } finally {
        cleanup(tmp);
      }
    },
  );

  // ==============================================================================================
  // 12. astro.config.mjs itself is still scanned
  // ==============================================================================================
  await check("12. a sink in astro.config.mjs -> exit 1, still scanned", async () => {
    const tmp = freshTmp();
    try {
      place(tmp, "inner-html.mjs", "astro.config.mjs");
      const result = runCli(tmp);
      assert(
        result.status === 1,
        `expected exit 1 — astro.config.mjs is ordinary source and must be scanned, got ` +
          `${result.status} (${combined(result)})`,
      );
      assert(
        /astro\.config\.mjs:\d+/.test(combined(result)),
        `expected the violation to name astro.config.mjs:<line>, got:\n${combined(result)}`,
      );
    } finally {
      cleanup(tmp);
    }
  });

  // ==============================================================================================
  // 13. I1: a nonexistent --dir -> exit 1 naming the directory (non-vacuity)
  // ==============================================================================================
  await check("13. a nonexistent --dir -> exit 1 naming the directory (non-vacuity)", async () => {
    const tmp = freshTmp();
    try {
      // Deliberately do NOT create <tmp>/docs-site — the scan root itself is missing.
      const result = runCli(tmp);
      assert(
        result.status === 1,
        `expected exit 1 — a missing scan dir has nothing to scan, and "nothing to scan" is not ` +
          `a pass, got ${result.status} (${combined(result)})`,
      );
      assert(
        combined(result).toLowerCase().includes("site"),
        `expected the violation to name the resolved directory, got:\n${combined(result)}`,
      );
    } finally {
      cleanup(tmp);
    }
  });

  // ==============================================================================================
  // 14. REAL docs-site/ from the repo root -> exit 0
  // ==============================================================================================
  // Run against the real checkout with no fixture substitution: a failure here is a real finding,
  // never grounds for a waiver in this selftest.
  await check("14. REAL docs-site/ from the repo root -> exit 0 ", async () => {
    const result = runCliRepo(["--dir", "docs-site"]);
    assert(
      result.status === 0,
      `expected exit 0 against the real docs-site/ tree ), got ${result.status}:\n${combined(result)}`,
    );
  });

  // ==============================================================================================
  // 15. clean fixture -> exit 0 (negative control: this fixture must stay green forever)
  // ==============================================================================================
  await check("15. a clean fixture tree with no forbidden tokens at all -> exit 0", async () => {
    const tmp = freshTmp();
    try {
      place(tmp, "clean.mjs", "src/clean.mjs");
      place(tmp, "clean.astro", "src/clean.astro");
      const result = runCli(tmp);
      assert(
        result.status === 0,
        `expected exit 0 on a clean tree, got ${result.status} (${combined(result)})`,
      );
    } finally {
      cleanup(tmp);
    }
  });

  // ============================================================================================
  if (total !== EXPECTED_CASES) {
    failures.push(
      `CASE COUNT: ran ${total} case(s), EXPECTED_CASES declares ${EXPECTED_CASES}. Move the ` +
        `constant in the same change that adds or removes a case — a silent shrink is exactly ` +
        `how a guard stops guarding.`,
    );
  }

  return { failures, total };
}

const isMain = process.argv[1] && import.meta.url === `file://${process.argv[1]}`;
if (isMain) {
  const { failures, total } = await runSelfTests();
  if (failures.length > 0) {
    console.error(`self-test: ${failures.length}/${total} case(s) FAILED`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log(`self-test: ${total}/${total} case(s) passed`);
  process.exit(0);
}
