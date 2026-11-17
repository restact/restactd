#!/usr/bin/env bash
# lib-install-lines.sh — sourced by update-restact-pins.sh: reads the plugin docs' install
# commands for our repository, checks them against the pinned release commit, and pins them.

# _install_scan <mode> <value> <md-file> — modes `commands` (list the canonical commands) and
# `problems` (value: the pinned rev) read; `rewrite` (value: the rev) prints the file pinned.
# A unit is an inline code span, a logical line of a fenced block, or a paragraph's text
# outside code; a segment of a unit (split at && || ; |) that names stackumi/restactd with
# `install` or `cargo` must be the canonical command exactly, so nothing we cannot read passes.
_install_scan() {
  awk -v mode="$1" -v value="$2" -v file="$3" '
    function hex40(   s, i) { for (i = 0; i < 40; i++) s = s "[0-9a-f]"; return s }
    BEGIN {
      EXACT = "^cargo install --locked( --rev " hex40() ")? --git https://github\\.com/stackumi/restactd( --root [^ ]+)?( --force)? (restact|restactd)$"
      HINT = "a command must sit alone in its own code span or fenced line; write it as cargo install --locked [--rev <commit>] --git https://github.com/stackumi/restactd [--root <path>] [--force] restact"
    }
    # The inline code spans of s (a backtick run to the next run of the same length): content
    # starts in CS[i], ends before CE[i], and RL[i] is the run length. Returns the count.
    function scan(s,   i, j, k, e, n, c, ns, len) {
      i = 1; ns = 0; len = length(s)
      while (i <= len) {
        if (substr(s, i, 1) != "`") { j = index(substr(s, i), "`"); if (!j) break; i += j - 1; continue }
        j = i; while (substr(s, j, 1) == "`") j++
        n = j - i; k = j; c = 0
        while (k <= len) {
          if (substr(s, k, 1) == "`") {
            e = k; while (substr(s, e, 1) == "`") e++
            if (e - k == n) { c = k; break }
            k = e
          } else k++
        }
        if (!c) { i = j; continue }
        ns++; CS[ns] = j; CE[ns] = c; RL[ns] = n; i = c + n
      }
      return ns
    }
    function norm(t) {
      gsub(/[ \t]*\n[> \t]*/, " ", t); gsub(/[ \t]+/, " ", t); sub(/^[> \t]+/, "", t); sub(/[ \t]+$/, "", t)
      return t
    }
    function ours(n,   low) { low = tolower(n); return index(low, "stackumi/restactd") && (index(low, "install") || index(low, "cargo")) }
    function splitseg(t,   rest, n) {
      n = 0; rest = t
      while (match(rest, /&&|\|\||;|\|/)) { SG[++n] = substr(rest, 1, RSTART - 1); SP[n] = substr(rest, RSTART, RLENGTH); rest = substr(rest, RSTART + RLENGTH) }
      SG[++n] = rest; SP[n] = ""
      return n
    }
    function judge(s,   r, k, root, want) {
      if (!match(s, EXACT)) {
        if (mode == "problems") print file ": non-canonical install command (" HINT "): " substr(s, 1, 160)
        return
      }
      if (mode == "commands") { print s; return }
      r = ""
      if (match(s, / --rev [0-9a-f]+/)) r = substr(s, RSTART + 7, RLENGTH - 7)
      if (value != "" && r != value) print file ": not pinned to --rev " value ": " substr(s, 1, 160)
      if (value == "" && r != "") print file ": --rev with no pinned rev: " substr(s, 1, 160)
      k = index(s, "cargo-install/")
      if (k) {
        root = substr(s, k + 14); sub(/["\047 ].*$/, "", root); want = (value != "") ? value : "head"
        if (root != want) print file ": --root is cargo-install/" root ", not cargo-install/" want ": " substr(s, 1, 160)
      }
    }
    function check_text(t,   n, i, s) {
      n = splitseg(t)
      for (i = 1; i <= n; i++) { s = norm(SG[i]); if (ours(s)) judge(s) }
    }
    # The raw segment of an exactly canonical command, pinned to value: --rev after --locked,
    # a --root key moved to the same rev; wraps and prefixes between tokens are kept.
    function pin(raw,   rest, sep, n, k, tk, sa, tail, out, t) {
      rest = raw; n = 0
      while (1) {
        sep = ""
        if (match(rest, /^([ \t]*\n[> \t]*|[> \t]+)/)) { sep = substr(rest, 1, RLENGTH); rest = substr(rest, RLENGTH + 1) }
        if (!match(rest, /^[^ \t\n]+/)) { tail = sep rest; break }
        n++; sa[n] = sep; tk[n] = substr(rest, 1, RLENGTH); rest = substr(rest, RLENGTH + 1)
      }
      out = ""
      for (k = 1; k <= n; k++) {
        if (tk[k] == "--rev") { k++; continue }
        t = tk[k]
        if (k > 1 && tk[k - 1] == "--root") gsub(/cargo-install\/([0-9a-f]+|head)/, "cargo-install/" value, t)
        out = out sa[k] t
        if (tk[k] == "--locked") out = out " --rev " value
      }
      return out tail
    }
    function rewrite_text(t,   n, i, s, out) {
      n = splitseg(t); out = ""
      for (i = 1; i <= n; i++) {
        s = norm(SG[i])
        out = out ((ours(s) && match(s, EXACT)) ? pin(SG[i]) : SG[i]) SP[i]
      }
      return out
    }
    function flush_para(   G, ns, i, pos, out, outside, prevend, run) {
      if (np == 0) return
      G = P[1]; for (i = 2; i <= np; i++) G = G "\n" P[i]
      np = 0
      ns = scan(G); out = ""; pos = 1; outside = ""; prevend = 1
      for (i = 1; i <= ns; i++) {
        run = RL[i]
        outside = outside (outside == "" ? "" : " ") substr(G, prevend, CS[i] - run - prevend)
        prevend = CE[i] + run
        if (mode == "rewrite") { out = out substr(G, pos, CS[i] - pos) rewrite_text(substr(G, CS[i], CE[i] - CS[i])); pos = CE[i] }
        else check_text(substr(G, CS[i], CE[i] - CS[i]))
      }
      outside = outside (outside == "" ? "" : " ") substr(G, prevend)
      if (mode == "rewrite") printf "%s\n", out substr(G, pos); else check_text(outside)
    }
    { raw = $0; b = raw; sub(/^[> \t]+/, "", b); sub(/[ \t]+$/, "", b)
      if (fence != "") {
        if (match(b, /^(```+|~~~+)/) && substr(b, 1, 1) == substr(fence, 1, 1) && RLENGTH >= length(fence)) {
          if (fl != "" && mode != "rewrite") check_text(fl)
          if (mode == "rewrite") printf "%s", flraw
          fence = ""; fl = ""; flraw = ""
          if (mode == "rewrite") print raw
        } else if (substr(b, length(b), 1) == "\\") {
          fl = fl substr(b, 1, length(b) - 1) " "; flraw = flraw raw "\n"
        } else {
          if (mode == "rewrite") { if (flraw == "") print rewrite_text(raw); else printf "%s%s\n", flraw, raw }
          else check_text(fl b)
          fl = ""; flraw = ""
        }
      } else if (match(b, /^(```+|~~~+)/)) {
        flush_para(); fence = substr(b, 1, RLENGTH)
        if (mode == "rewrite") print raw
      } else if (b == "") {
        flush_para()
        if (mode == "rewrite") print raw
      } else P[++np] = raw
    }
    END {
      flush_para()
      if (mode == "rewrite" && fence != "") printf "%s", flraw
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
