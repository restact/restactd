#!/usr/bin/env bash
# lib-install-lines.sh — sourced by update-restact-pins.sh: finds the
# `cargo install ... --git https://github.com/stackumi/restactd ... <crate>` commands in the
# plugin docs and checks them against the pinned release commit.

# install_commands <md-file> — one normalised command per line. A command runs from
# `cargo install` to the crate name (restact or restactd) or the closing backtick, across a
# wrap or a `>` quote, and counts only when our repository URL is inside that span: prose
# naming no repository, and another repository's command, are not ours.
install_commands() {
  sed -E 's/^[> ]+//' "$1" | tr '\n' ' ' | awk '
    {
      n = split($0, parts, "cargo install ")
      for (i = 2; i <= n; i++) {
        m = split(parts[i], tok, /[ \t]+/)
        cmd = "cargo install"
        for (j = 1; j <= m; j++) {
          t = tok[j]; closed = (t ~ /`/); gsub(/[`;.,)]+$/, "", t)
          cmd = cmd " " t
          if (closed || t == "restact" || t == "restactd") break
        }
        if (cmd ~ /(^| )https:\/\/github\.com\/stackumi\/restactd( |$)/) print cmd
      }
    }'
}

# install_line_problems <plugins-dir> <pins-file> — one line per violation, none when the
# docs and the pins agree. A tag can move, so a command is pinned by commit: --locked, never
# --tag, and with a pinned rev exactly one `--rev <rev>` right after --locked and any --root
# under cargo-install/<rev>; with no rev, no --rev and any --root under cargo-install/head.
install_line_problems() {
  local dir="$1" pins="$2" rev f cmd tok root count=0
  rev="$(sed -nE 's/^RESTACT_MCP_RELEASE_REV="([^"]*)".*/\1/p' "$pins")"
  while IFS= read -r f; do
    while IFS= read -r cmd; do
      [ -n "$cmd" ] || continue
      count=$((count + 1))
      case " $cmd " in *" --locked "*) ;; *) echo "$f: not --locked: $cmd" ;; esac
      case " $cmd " in *" --tag "*) echo "$f: carries --tag: $cmd" ;; esac
      root=""
      for tok in $cmd; do case "$tok" in */cargo-install/*) root="${tok%\"}"; root="${root##*/cargo-install/}" ;; esac; done
      if [ -n "$rev" ]; then
        case " $cmd " in
          *" --locked --rev $rev "*) ;;
          *) echo "$f: not pinned to --rev $rev right after --locked: $cmd" ;;
        esac
        [ "$(grep -o -- '--rev' <<<"$cmd" | wc -l)" -le 1 ] || echo "$f: more than one --rev: $cmd"
        [ -z "$root" ] || [ "$root" = "$rev" ] || echo "$f: --root is cargo-install/$root, not cargo-install/$rev: $cmd"
      else
        case " $cmd " in *" --rev "*) echo "$f: has --rev while the pins file has none: $cmd" ;; esac
        [ -z "$root" ] || [ "$root" = head ] || echo "$f: --root is cargo-install/$root, not cargo-install/head: $cmd"
      fi
    done < <(install_commands "$f")
  done < <(find "$dir" -name '*.md' -type f | sort)
  [ "$count" -gt 0 ] || echo "no cargo install --git commands found under $dir"
}
