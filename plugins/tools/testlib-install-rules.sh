#!/usr/bin/env bash
# testlib-install-rules.sh — sourced by the plugin tests: the rule the docs' install
# commands must follow, written independently of the updater so it can check it.

# ti_commands <md-file> — one normalised command per line. A command is the tokens from
# `cargo install` to the crate name (restact or restactd) or the closing backtick, across
# a wrap or a `>` quote; it counts only when our repository URL is inside that span.
# Prose with no URL, and another repository's command, are not commands of ours.
ti_commands() {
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

# ti_problems <plugins-dir> <pins-file> — one line per violation, none when docs and pins
# agree. Every command is --locked and never --tag (a tag can move). With a pinned rev it
# carries exactly one `--rev <rev>` right after --locked and any --root under
# cargo-install/<rev>; with no rev it carries no --rev and any --root is cargo-install/head.
ti_problems() {
  local dir="$1" pins="$2" rev f cmd tok root
  rev="$(sed -nE 's/^RESTACT_MCP_RELEASE_REV="([^"]*)".*/\1/p' "$pins")"
  while IFS= read -r f; do
    while IFS= read -r cmd; do
      [ -n "$cmd" ] || continue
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
    done < <(ti_commands "$f")
  done < <(find "$dir" -name '*.md' -type f | sort)
}

# ti_count <plugins-dir> — how many commands of ours the docs carry.
ti_count() {
  local f
  while IFS= read -r f; do ti_commands "$f"; done < <(find "$1" -name '*.md' -type f | sort) | wc -l
}
