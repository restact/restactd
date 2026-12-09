#!/usr/bin/env bash
# lint-skills.sh — keep the plugin skills honest. Checks every
# plugins/*/skills/*/SKILL.md for:
#   - strictly valid YAML frontmatter (PyYAML) with `name:` == the skill directory name
#   - a non-empty single-line `description:` (≤1024 chars) containing a
#     "restact"/"REST:ACT" trigger word (Codex/Cursor match skills on it)
#   - a body within the progressive-disclosure budget (≤200 lines)
#   - every references/, scripts/ and ../restact-* path mentioned in the body
#     actually existing on disk
#   - every scripts/*.sh being executable
# plus: no retired helper script (invoke/discover/deploy-verb/mint-hs256-token) exists or is named
# under plugins/, plugin.json / marketplace.json parse and their versions agree, a
# single canonical marketplace.json (the repo-root .claude-plugin/ one — a
# second marketplace.json anywhere under plugins/ would shadow it), the
# vendored sources.lock is current, (if shellcheck is installed) every
# plugins/**/*.sh passes shellcheck, and the mcp/restact-pins.env updater's
# fixture test (tools/test-update-restact-pins.sh) and the MCP bootstrap's
# decision-logic fixture test (tools/test-restact-bootstrap.sh) pass, and
# sources.lock's merge behaviour (tools/test-lock-merge.sh): different docs
# merge cleanly, the same doc conflicts, a malformed lock fails --check-lock.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FAILURES=0

fail() {
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$1" >&2
}

lint_skill() {
  local skill_md="$1"
  local skill_dir skill_name rel
  skill_dir="$(dirname "$skill_md")"
  skill_name="$(basename "$skill_dir")"
  rel="${skill_md#"$REPO_ROOT"/}"

  # --- frontmatter ---------------------------------------------------------
  if [ "$(head -n1 "$skill_md")" != "---" ]; then
    fail "$rel: missing frontmatter (first line must be ---)"
    return
  fi
  local fm_end
  fm_end="$(awk 'NR>1 && $0=="---" {print NR; exit}' "$skill_md")"
  if [ -z "$fm_end" ]; then
    fail "$rel: unterminated frontmatter"
    return
  fi

  # Strict YAML parse (PyYAML): an unquoted `: ` in a description is invalid YAML (restact#350).
  # name and description come from the parse (so quotes are not counted) and must be strings.
  # A missing parser is a failure, never a skip.
  local name description fields
  name="" description=""
  if ! python3 -c 'import yaml' 2>/dev/null; then
    fail "$rel: python3 + PyYAML required for the strict frontmatter parse (apt install python3-yaml / pip install pyyaml)"
  elif ! fields="$(awk -v end="$fm_end" 'NR>1 && NR<end' "$skill_md" | python3 -c '
import sys, yaml
d = yaml.safe_load(sys.stdin)
n, s = d["name"], d["description"]
assert isinstance(n, str) and isinstance(s, str) and "\n" not in n and "\n" not in s
sys.stdout.write(n + "\x1f" + s)' 2>/dev/null)"; then
    fail "$rel: frontmatter is not valid YAML with single-line string name and description (quote values containing ': ')"
  else
    name="${fields%%$'\x1f'*}"
    description="${fields#*$'\x1f'}"
  fi

  [ "$name" = "$skill_name" ] || fail "$rel: frontmatter name '$name' != directory name '$skill_name'"
  if [ -z "$description" ]; then
    fail "$rel: missing or multi-line description (must be a single line)"
  else
    [ "${#description}" -le 1024 ] || fail "$rel: description exceeds 1024 chars (${#description})"
    case "$(printf '%s' "$description" | tr '[:upper:]' '[:lower:]')" in
      *restact*|*rest/act*|*rest:act*) ;;
      *) fail "$rel: description lacks a restact/REST:ACT trigger word" ;;
    esac
  fi

  # --- body budget ----------------------------------------------------------
  local body_lines total_lines
  total_lines="$(wc -l <"$skill_md" | tr -d ' ')"
  body_lines=$((total_lines - fm_end))
  [ "$body_lines" -le 200 ] || fail "$rel: body is $body_lines lines (budget 200 — move depth into references/)"

  # --- referenced paths exist ----------------------------------------------
  # Candidate relative paths: references/..., scripts/..., ../restact-*/...
  local p clean
  while IFS= read -r p; do
    clean="${p%%[),\`\"\']*}"           # strip trailing markdown punctuation
    clean="${clean%.}"
    [ -n "$clean" ] || continue
    if [ ! -e "$skill_dir/$clean" ]; then
      fail "$rel: references missing path: $clean"
    fi
  done < <(grep -oE '(\.\./restact-[a-z-]+/)?(references|scripts)/[A-Za-z0-9._{}/-]+' "$skill_md" | sort -u)

  # --- scripts executable ---------------------------------------------------
  local s
  for s in "$skill_dir"/scripts/*.sh; do
    [ -e "$s" ] || continue
    [ -x "$s" ] || fail "${s#"$REPO_ROOT"/}: not executable (chmod +x)"
  done
}

# --- per-skill checks --------------------------------------------------------
found_any=""
for skill_md in "$REPO_ROOT"/plugins/*/skills/*/SKILL.md; do
  [ -e "$skill_md" ] || continue
  found_any=1
  lint_skill "$skill_md"
done
[ -n "$found_any" ] || fail "no SKILL.md files found under plugins/*/skills/"

# --- single canonical marketplace ---------------------------------------------
# The repo-root .claude-plugin/marketplace.json is the ONE discovered
# marketplace (explicit "./plugins/<name>" path sources). A second
# marketplace.json anywhere under plugins/ would shadow it for a Claude Code
# checkout install and has bitten this repo before (an untracked
# plugins/.claude-plugin/marketplace.json) — refuse to regress.
while IFS= read -r stray; do
  fail "stray marketplace.json under plugins/ (shadows the canonical .claude-plugin/marketplace.json): ${stray#"$REPO_ROOT"/}"
done < <(find "$REPO_ROOT/plugins" -name 'marketplace.json')

# --- manifest JSON + version agreement ---------------------------------------
if command -v python3 >/dev/null 2>&1; then
  python3 - "$REPO_ROOT" <<'PY' || FAILURES=$((FAILURES + 1))
import json, sys
from pathlib import Path

root = Path(sys.argv[1])
ok = True

def die(msg):
    global ok
    ok = False
    print(f"FAIL  {msg}", file=sys.stderr)

try:
    mp = json.loads((root / ".claude-plugin/marketplace.json").read_text())
except Exception as e:  # noqa: BLE001
    die(f".claude-plugin/marketplace.json: {e}")
    sys.exit(1)

# Claude Code marketplace semantics: local plugin sources must be EXPLICIT
# relative paths starting "./", resolved against the directory containing
# .claude-plugin/ (the repo root here). Bare-name sources (resolved via
# metadata.pluginRoot) are rejected by shipping Claude Code releases with
# "This plugin uses a source type your Claude Code version does not support"
# (empirically confirmed on 2.1.201) — refuse them here so they can't regress.

def resolve_source(src):
    return root / src

for entry in mp.get("plugins", []):
    name = entry.get("name", "?")
    src = entry.get("source", "")
    if not src.startswith("./"):
        die(
            f"marketplace plugin '{name}': source {src!r} must be an explicit"
            " './'-prefixed relative path (bare names fail to install on"
            " current Claude Code)"
        )
        continue
    pj_path = resolve_source(src) / ".claude-plugin/plugin.json"
    if not pj_path.is_file():
        die(f"marketplace plugin '{name}': missing {pj_path.relative_to(root)}")
        continue
    try:
        pj = json.loads(pj_path.read_text())
    except Exception as e:  # noqa: BLE001
        die(f"{pj_path.relative_to(root)}: {e}")
        continue
    if pj.get("name") != name:
        die(f"plugin.json name '{pj.get('name')}' != marketplace entry '{name}'")
    if pj.get("version") != entry.get("version"):
        die(f"plugin '{name}': version mismatch marketplace={entry.get('version')} plugin.json={pj.get('version')}")

sys.exit(0 if ok else 1)
PY
else
  echo "warn: python3 not found — skipping marketplace/plugin JSON checks" >&2
fi

# --- vendored drift sentinels -------------------------------------------------
"$REPO_ROOT/plugins/tools/sync-vendored.sh" --check-lock || FAILURES=$((FAILURES + 1))

# --- mcp/restact-pins.env updater fixture test (M4) -------------------------
"$REPO_ROOT/plugins/tools/test-update-restact-pins.sh" || FAILURES=$((FAILURES + 1))

# --- sources.lock merge behaviour (restact#590) --------------------------------
"$REPO_ROOT/plugins/tools/test-lock-merge.sh" || FAILURES=$((FAILURES + 1))

# --- MCP bootstrap decision-logic fixture test (M5) ---------------------------
"$REPO_ROOT/plugins/tools/test-restact-bootstrap.sh" || FAILURES=$((FAILURES + 1))

# --- the bearer goes only to references under the base URL ---------------------
"$REPO_ROOT/plugins/tools/test-watch-operation.sh" || FAILURES=$((FAILURES + 1))

# --- .mcp.json runs the bootstrap with the `mcp` subcommand --------------------
MCP_JSON="$REPO_ROOT/plugins/restact-client/.mcp.json"
if command -v python3 >/dev/null 2>&1; then
  python3 - "$MCP_JSON" <<'PY' || fail ".mcp.json must run \${CLAUDE_PLUGIN_ROOT}/mcp/restact-bootstrap.sh with args [\"mcp\"]"
import json, sys
srv = json.load(open(sys.argv[1]))["mcpServers"]["restact"]
ok = srv.get("command") == "${CLAUDE_PLUGIN_ROOT}/mcp/restact-bootstrap.sh" and srv.get("args") == ["mcp"]
sys.exit(0 if ok else 1)
PY
else
  echo "warn: python3 not found — skipping the .mcp.json check" >&2
fi

# --- retired helper scripts (restact#486) --------------------------------------
# The agent calls the `restact` CLI and `restactd token mint`; the four client-plugin helper scripts
# are gone, and nothing under plugins/ (skills, cheat-sheets, README, vendored copies) names them.
RETIRED_SCRIPTS=(invoke.sh discover.sh deploy-verb.sh mint-hs256-token.sh)
for retired in "${RETIRED_SCRIPTS[@]}"; do
  while IFS= read -r f; do
    fail "retired helper script still present: ${f#"$REPO_ROOT"/}"
  done < <(find "$REPO_ROOT/plugins" -name "$retired" -not -path '*/node_modules/*')
  while IFS= read -r f; do
    fail "$f names the retired helper script $retired (use the restact CLI)"
  done < <(cd "$REPO_ROOT" && grep -rIlE -- "(^|[^A-Za-z0-9_-])${retired//./\\.}" plugins .claude-plugin docs README.md scripts/README.md 2>/dev/null | grep -v '^plugins/tools/lint-skills\.sh$')
done

# --- shellcheck ----------------------------------------------------------------
if command -v shellcheck >/dev/null 2>&1; then
  while IFS= read -r sh; do
    shellcheck -x "$sh" || fail "shellcheck: ${sh#"$REPO_ROOT"/}"
  done < <(find "$REPO_ROOT/plugins" -name '*.sh' -not -path '*/references/*' | sort)
else
  echo "warn: shellcheck not found — skipping shell lint" >&2
fi

if [ "$FAILURES" -gt 0 ]; then
  echo "lint-skills: $FAILURES failure(s)" >&2
  exit 1
fi
echo "lint-skills: all checks passed"
