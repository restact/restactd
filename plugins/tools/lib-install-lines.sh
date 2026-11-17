#!/usr/bin/env bash
# lib-install-lines.sh — sourced by update-restact-pins.sh: reads the plugin docs' install
# commands for our repository and checks them against the pinned release commit.

# _install_scan <mode> <pinned-rev> <md-file> — `commands` lists the canonical commands of ours,
# `problems` the violations. A span naming stackumi/restactd in any spelling must be canonical:
# a spelling we do not read must never pass.
_install_scan() {
  awk -v mode="$1" -v pinned="$2" -v file="$3" '
    BEGIN {
      CANON = "^cargo install --locked( --rev [0-9a-f]+)? --git https://github\\.com/stackumi/restactd([ \t`\"\047;,)]|\\.([ \t]|$)|$)"
    }
    function check(sp,   m, r, tmp, n, root, rest, name, nt, tt, i, root_next) {
      sub(/[ \t]+$/, "", sp)
      if (!match(sp, CANON)) {
        if (mode == "problems")
          print file ": non-canonical install command (write it as cargo install --locked [--rev <commit>] --git https://github.com/stackumi/restactd ...): " substr(sp, 1, 140)
        return
      }
      m = substr(sp, 1, RLENGTH); r = ""
      if (match(m, / --rev [0-9a-f]+/)) r = substr(m, RSTART + 7, RLENGTH - 7)
      if (r != "" && length(r) != 40) {
        if (mode == "problems") print file ": non-canonical install command (--rev wants a 40-character commit): " substr(sp, 1, 140)
        return
      }
      if (mode == "commands") { print sp; return }
      if (index(sp, "--tag")) print file ": carries --tag: " substr(sp, 1, 140)
      tmp = sp; n = gsub(/--rev/, "", tmp)
      if (n > 1) print file ": more than one --rev: " substr(sp, 1, 140)
      if (pinned != "" && r != pinned) print file ": not pinned to --rev " pinned " right after --locked: " substr(sp, 1, 140)
      if (pinned == "" && r != "") print file ": --rev with no pinned rev: " substr(sp, 1, 140)
      # cargo lets a later --branch or --tag override --rev, so only these may follow the URL.
      nt = split(substr(sp, length(m) + 1), tt, /[ \t]+/); root_next = 0
      for (i = 1; i <= nt; i++) {
        name = tt[i]; sub(/[;.,)]+$/, "", name)
        if (name == "") continue
        if (root_next) { root_next = 0; continue }
        if (name == "--root") root_next = 1
        else if (name != "--force" && name != "restact" && name != "restactd")
          print file ": " name " is not allowed after the URL (only --root <path>, --force and the crate name): " substr(sp, 1, 140)
      }
      rest = sp
      while ((n = index(rest, "cargo-install/")) > 0) {
        rest = substr(rest, n + 14)
        name = rest; sub(/[ \t"\047].*$/, "", name)
        root = (pinned != "") ? pinned : "head"
        if (name != root) print file ": --root is cargo-install/" name ", not cargo-install/" root ": " substr(sp, 1, 140)
      }
    }
    function flush(   ns, pos, i, j, e, t, sp, low, prev, starts, gl) {
      if (g == "") return
      ns = 0; pos = 1; gl = tolower(g)
      while (pos <= length(gl) && match(substr(gl, pos), /\$?\{?cargo[a-z0-9_.]*\}?[ \t]/)) {
        j = pos + RSTART - 1
        prev = (j > 1) ? substr(g, j - 1, 1) : ""
        if (prev !~ /[A-Za-z0-9_-]/) { starts[++ns] = j; pos = j + RLENGTH } else pos = j + 1
      }
      for (i = 1; i <= ns; i++) {
        e = length(g) + 1
        t = index(substr(g, starts[i]), "`"); if (t) e = starts[i] + t - 1
        if (i < ns && starts[i + 1] < e) e = starts[i + 1]
        sp = substr(g, starts[i], e - starts[i]); low = tolower(sp)
        if (index(low, "install") && index(low, "stackumi/restactd")) check(sp)
      }
      g = ""
    }
    { b = $0; sub(/^[> \t]+/, "", b); sub(/[ \t]+$/, "", b)
      if (b == "") flush(); else g = (g == "") ? b : g " " b }
    END { flush() }' "$3"
}

# install_commands <md-file> — each canonical command of ours, one per line.
install_commands() { _install_scan commands "" "$1"; }

# install_line_problems <plugins-dir> <pins-file> — one line per violation, none when the
# docs and the pins agree: pinned by commit (a tag can move), never --tag, `--rev <rev>`
# right after --locked and any --root under cargo-install/<rev> (cargo-install/head unpinned).
install_line_problems() {
  local dir="$1" pins="$2" rev f count=0
  rev="$(sed -nE 's/^RESTACT_MCP_RELEASE_REV="([^"]*)".*/\1/p' "$pins")"
  while IFS= read -r f; do
    count=$((count + $(install_commands "$f" | wc -l)))
    _install_scan problems "$rev" "$f"
  done < <(find "$dir" -name '*.md' -type f | sort)
  [ "$count" -gt 0 ] || echo "no cargo install --git commands found under $dir"
}
