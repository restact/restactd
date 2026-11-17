#!/usr/bin/env bash
# lib-install-lines.sh — sourced by the plugin tests: finds the
# `cargo install ... --git https://github.com/stackumi/restactd ... <crate>` commands
# in the plugin docs and checks them against the pinned release tag.

# install_commands <md-file> — one normalised command per line. A command may wrap
# across lines and sit inside a `>` quote; it runs from `cargo install` to the crate
# name (restact or restactd) or the closing backtick. A mention with no repo URL is prose, not a command.
install_commands() {
  sed -E 's/^[> ]+//' "$1" | tr '\n' ' ' | awk '
    {
      n = split($0, parts, "cargo install ")
      for (i = 2; i <= n; i++) {
        if (parts[i] !~ /github\.com\/stackumi\/restactd/) continue
        m = split(parts[i], tok, /[ \t]+/)
        cmd = "cargo install"
        for (j = 1; j <= m; j++) {
          t = tok[j]; closed = (t ~ /`/); gsub(/[`;.,)]+$/, "", t)
          cmd = cmd " " t
          if (closed || t == "restact" || t == "restactd") break
        }
        print cmd
      }
    }'
}

# install_line_problems <plugins-dir> <pins-file> — one line per violation, none when the
# docs and the pins agree: every command is --locked, carries exactly the pinned
# `--tag <tag>` when the pins file names a tag, and no --tag or --rev when it does not.
install_line_problems() {
  local dir="$1" pins="$2" tag f cmd count=0
  tag="$(sed -nE 's/^RESTACT_MCP_RELEASE_TAG="([^"]*)".*/\1/p' "$pins")"
  while IFS= read -r f; do
    while IFS= read -r cmd; do
      [ -n "$cmd" ] || continue
      count=$((count + 1))
      case " $cmd " in *" --locked "*) ;; *) echo "$f: not --locked: $cmd" ;; esac
      case " $cmd " in *" --rev "*) echo "$f: carries --rev: $cmd" ;; esac
      if [ -n "$tag" ]; then
        case " $cmd " in
          *" --tag $tag "*) ;;
          *) echo "$f: not pinned to --tag $tag: $cmd" ;;
        esac
        [ "$(grep -o -- '--tag' <<<"$cmd" | wc -l)" -le 1 ] || echo "$f: more than one --tag: $cmd"
      else
        case " $cmd " in *" --tag "*) echo "$f: has --tag while the pins file has no tag: $cmd" ;; esac
      fi
    done < <(install_commands "$f")
  done < <(find "$dir" -name '*.md' -type f | sort)
  [ "$count" -gt 0 ] || echo "no cargo install --git commands found under $dir"
}
