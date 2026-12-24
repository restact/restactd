#!/bin/bash
# selftest-bsd-tools.sh DIR: fill DIR with commands that refuse what macOS refuses, so a Linux run with DIR
# first on PATH shows a GNU-only call in the hooks. Stand-ins, not a Mac: they cover the differences named
# below and pass everything else to the real tool.
set -eu
DIR=$1
real() { command -v "$1" || { echo "selftest-bsd-tools: no $1" >&2; return 1; }; }
# tool NAME < BODY: BODY runs with REAL set to the tool's own path.
tool() {
  local path
  path=$(real "$1") # on its own line, so that a missing tool stops the script
  { printf '#!/bin/bash\nREAL=%q\n' "$path"; cat; } >"$DIR/$1"
  chmod +x "$DIR/$1"
}
# There is no tac: tail -r reverses.
tool tac <<<'echo "tac: command not found" >&2; exit 127'
TAC=$(real tac)
tool tail <<EOF
if [ "\${1:-}" = -r ]; then shift; exec $(printf %q "$TAC") "\$@"; fi
exec "\$REAL" "\$@"
EOF
refuse() { # NAME OPTION-GLOB
  tool "$1" <<EOF
for a in "\$@"; do case "\$a" in $2) echo "$1: illegal option \$a" >&2; exit 1 ;; esac; done
exec "\$REAL" "\$@"
EOF
}
refuse find '-printf'
refuse touch '-d*'
refuse xargs '-r*'
refuse grep '*\\b*' # not in POSIX regular expressions
tool date <<'EOF'
case "${1:-}" in
  -d*) echo "date: illegal time format" >&2; exit 1 ;;
  -r) s=$2; shift 2; exec "$REAL" -d "@$s" "$@" ;;
esac
exec "$REAL" "$@"
EOF
tool stat <<'EOF'
[ "${1:-}" = -f ] || { echo "stat: illegal option -- c" >&2; exit 1; }
f=${2//%m/%Y} f=${f//%N/%n}
shift 2
exec "$REAL" -c "$f" "$@"
EOF
# C.UTF-8 is missing on older releases (a tool then works on bytes); en_US.UTF-8 is there. In a UTF-8 locale
# sed and cut stop at an invalid sequence, and wc pads its count.
LOCALE='case "${LC_ALL:-}" in C.UTF-8) export LC_ALL=C ;; *.UTF-8) export LC_ALL=C.UTF-8 ;; esac'
STRICT_INPUT="$LOCALE
for last in \"\$@\"; do :; done
if [ -f \"\$last\" ]; then in=\$last; else
  in=\$(mktemp \"\${TMPDIR:-/tmp}/bsd-tool.XXXXXX\"); trap 'rm -f \"\$in\"' EXIT
  cat >\"\$in\"; exec <\"\$in\"
fi
if [ \"\${LC_ALL:-C}\" = C.UTF-8 ] && ! iconv -f UTF-8 -t UTF-8 \"\$in\" >/dev/null 2>&1; then
  echo \"\${0##*/}: illegal byte sequence\" >&2; exit 1
fi"
tool awk <<<'LC_ALL=C exec "$REAL" "$@"' # length() counts bytes
tool wc <<EOF
$LOCALE
printf '%8s\n' "\$("\$REAL" "\$@")"
EOF
tool cut <<EOF
$STRICT_INPUT
"\$REAL" "\$@"
EOF
# BSD, macOS and musl regex libraries refuse a repeat count over 255 (RE_DUP_MAX).
tool sed <<EOF
$STRICT_INPUT
for a in "\$@"; do
  for n in \$(printf '%s' "\$a" | grep -oE '\{[0-9]+(,[0-9]*)?\}' | tr -c '0-9\n' ' '); do
    [ "\$n" -le 255 ] || { echo "sed: RE error: invalid repetition count(s)" >&2; exit 1; }
  done
done
"\$REAL" "\$@"
EOF
