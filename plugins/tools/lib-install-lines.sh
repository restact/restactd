#!/usr/bin/env bash
# lib-install-lines.sh — sourced by update-restact-pins.sh: reads the plugin docs' install
# commands for our repository, checks them against the pinned release commit, and pins them.

# _install_scan <mode> <value> <md-file> — `commands` lists the canonical commands, `problems`
# (value: the pinned rev) lists violations, `rewrite` (value: the rev) prints the file pinned.
# Lines are judged one by one, no Markdown: see the ritual in plugins/README.md.
_install_scan() {
  LC_ALL=C awk -v mode="$1" -v value="$2" -v file="$3" '
    function hex40(   s, i) { for (i = 0; i < 40; i++) s = s "[0-9a-f]"; return s }
    BEGIN {
      key = "(" hex40() "|head)"
      root = "\"[$][{]XDG_CACHE_HOME:-[$]HOME/[.]cache[}]\"/restact/restact/cargo-install/" key
      CANON = "^cargo install --locked( --rev " hex40() ")? --git https://github[.]com/restact/restactd( --root " root ")? (restact|restactd)$"
      HINT = "an install command sits alone on one line: a fenced line, or one inline span; write it as cargo install --locked [--rev <commit>] --git https://github.com/restact/restactd [--root \"${XDG_CACHE_HOME:-$HOME/.cache}\"/restact/restact/cargo-install/<commit>] restact"
      split("$ { } ; | & \\ -- stackumi <code <pre", FORBID, " ")  # internal-refs:allow
    }
    # The line as the checker reads it: no CR, indentation, `>` markers or one list marker.
    function normalize(raw,   l) {
      l = raw; sub(/\r$/, "", l); sub(/^[ \t]+/, "", l)
      while (substr(l, 1, 1) == ">") { l = substr(l, 2); sub(/^[ \t]+/, "", l) }
      sub(/^([-*+]|[0-9]+[.)]) +/, "", l); sub(/[ \t]+$/, "", l)
      return l
    }
    function trig(low) {
      if (index(low, "--git")) return 1
      if (index(low, "restact/restactd") && (index(low, "cargo") || index(low, "install"))) return 1
      return index(low, "cargo") && index(low, "install") && low ~ /(^|[^a-z0-9_])restactd?([^a-z0-9_]|$)/
    }
    # Named entities dropped; &#NN; and &#xNN; of any length as the character they spell
    # (a non-ASCII one becomes "?").
    function decode(s,   out, body, n, i, c, ok) {
      out = ""; gsub(/&[A-Za-z][A-Za-z0-9]*;/, "", s)
      while (match(s, /&#[xX]?[0-9a-fA-F]+;/)) {
        body = substr(s, RSTART + 2, RLENGTH - 3); n = 0; ok = 1
        if (body ~ /^[xX]/) { body = substr(body, 2); for (i = 1; i <= length(body); i++) if (n < 4096) n = n * 16 + index("0123456789abcdef", tolower(substr(body, i, 1))) - 1 }
        else if (body ~ /^[0-9]+$/) { for (i = 1; i <= length(body); i++) if (n < 4096) n = n * 10 + substr(body, i, 1) }
        else ok = 0
        c = (ok && n > 0 && n < 128) ? sprintf("%c", n) : (ok ? "?" : "")
        out = out substr(s, 1, RSTART - 1) c; s = substr(s, RSTART + RLENGTH)
      }
      return out s
    }
    # Judged as written and with quote, backslash and entity noise removed.
    function triggered(l,   b) {
      if (trig(tolower(l))) return 1
      b = decode(l); gsub(/["\047\\]/, "", b)
      return trig(tolower(b))
    }
    function squash(t) { gsub(/[ \t]+/, " ", t); sub(/^ /, "", t); sub(/ $/, "", t); return t }
    # The squashed command when the line passes (bare, or alone in one inline span), else "".
    function command(l,   nb, t, a, b, i, outside) {
      t = l; nb = gsub(/`/, "", t)
      if (nb == 0) t = squash(l)
      else if (nb == 2) {
        a = index(l, "`"); b = index(substr(l, a + 1), "`") + a
        outside = tolower(substr(l, 1, a - 1) " " substr(l, b + 1))
        for (i = 1; i in FORBID; i++) if (index(outside, FORBID[i])) return ""
        t = squash(substr(l, a + 1, b - a - 1))
      } else return ""
      return (t ~ CANON) ? t : ""
    }
    # <rev> and <key> of a passing command, in REV and KEY.
    function parts(c,   k) {
      REV = ""; KEY = ""
      if (match(c, / --rev [0-9a-f]+/)) REV = substr(c, RSTART + 7, RLENGTH - 7)
      k = index(c, "cargo-install/")
      if (k) { KEY = substr(c, k + 14); sub(/[ ].*$/, "", KEY) }
    }
    # Pins the command part of a raw line: --rev after --locked, the --root key to the same rev.
    function pin(r,   p, l, s) {
      if (match(r, /--rev[ \t]+[0-9a-f]+/)) {
        p = RSTART; l = RLENGTH; s = substr(r, p, l); sub(/[0-9a-f]+$/, value, s)
        r = substr(r, 1, p - 1) s substr(r, p + l)
      } else if (match(r, /--locked/)) r = substr(r, 1, RSTART + RLENGTH - 1) " --rev " value substr(r, RSTART + RLENGTH)
      if (match(r, /cargo-install\/([0-9a-f]+|head)/)) r = substr(r, 1, RSTART - 1) "cargo-install/" value substr(r, RSTART + RLENGTH)
      return r
    }
    function rewrite_line(raw, l,   a, b) {
      if (gsub(/`/, "&", raw) == 0) return pin(raw)
      a = index(raw, "`"); b = index(substr(raw, a + 1), "`") + a
      return substr(raw, 1, a) pin(substr(raw, a + 1, b - a - 1)) substr(raw, b)
    }
    { l = normalize($0); cont = prev; prev = ($0 ~ /\\\r?$/)
      if (!triggered(l)) { if (mode == "rewrite") print; next }
      c = command(l)
      if (cont) {
        if (mode == "problems") print file ":" NR ": non-canonical install command (a command may not continue from the line before, which ends in a backslash): " substr(l, 1, 160)
        if (mode == "rewrite") print
        next
      }
      if (mode == "rewrite") { print (c != "") ? rewrite_line($0, l) : $0; next }
      if (c == "") { if (mode == "problems") print file ":" NR ": non-canonical install command (" HINT "): " substr(l, 1, 160); next }
      if (mode == "commands") { print c; next }
      parts(c)
      if (value != "" && REV != value) print file ":" NR ": not pinned to --rev " value ": " substr(l, 1, 160)
      if (value == "" && REV != "") print file ":" NR ": --rev with no pinned rev: " substr(l, 1, 160)
      if (KEY != "" && KEY != (value != "" ? value : "head")) print file ":" NR ": --root key " KEY " is not " (value != "" ? value : "head") ": " substr(l, 1, 160)
    }' "$3"
}

# install_commands <md-file> — each canonical command of ours, one per line.
install_commands() { _install_scan commands "" "$1"; }

# install_line_problems <plugins-dir> <pins-file> — one line per violation, none when the
# docs and the pins agree: pinned by commit (a tag can move), `--rev <rev>` right after
# --locked and any --root under cargo-install/<rev> (cargo-install/head when unpinned).
install_line_problems() {
  local dir="$1" pins="$2" rev f count=0
  rev="$(sed -nE 's/^RESTACT_MCP_RELEASE_REV="([^"]*)".*/\1/p' "$pins")"
  while IFS= read -r f; do
    count=$((count + $(install_commands "$f" | wc -l)))
    _install_scan problems "$rev" "$f"
  done < <(find "$dir" -name '*.md' -type f | sort)
  [ "$count" -gt 0 ] || echo "no cargo install --git commands found under $dir"
}
