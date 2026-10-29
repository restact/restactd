#!/usr/bin/env bash
# Structure check of a built restactd image: scripts/ci/image-structure.sh IMAGE
#
# Reads the image config (`docker image inspect`) and the filesystem of a CREATED, never started
# container (`docker export`). Nothing in the image runs. Asserts the runtime contract of the
# distroless image:
#   - Config.User is exactly 65532:65532 (numeric, so a kubelet runAsNonRoot check passes);
#   - no /bin/sh, apt, curl or wget;
#   - the CA bundle exists (outbound TLS, the otel verifier);
#   - every regular file under /app and /usr/local/share/restactd is other-readable (an
#     unreadable wasm artifact silently skips the docs bootstrap);
#   - /data is owned by 65532;
#   - HEALTHCHECK is exec-form and runs `restactd healthcheck`.
# Exit 0 when every assertion holds, 1 when any fails, 2 on a usage or docker error.
set -u
[ $# -eq 1 ] && [ -n "$1" ] || { echo "usage: $0 IMAGE" >&2; exit 2; }
IMAGE="$1"
command -v docker >/dev/null 2>&1 || { echo "docker not found" >&2; exit 2; }
docker image inspect "$IMAGE" >/dev/null 2>&1 || { echo "no such image: $IMAGE" >&2; exit 2; }

tmp="$(mktemp -d)"
CID=""
cleanup() { [ -n "$CID" ] && docker rm -f "$CID" >/dev/null 2>&1; rm -rf "$tmp"; }
trap cleanup EXIT

fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

# ---- image config ------------------------------------------------------------------------------
user="$(docker image inspect --format '{{.Config.User}}' "$IMAGE")"
[ "$user" = "65532:65532" ] && ok "Config.User is 65532:65532" || bad "Config.User is '$user', want exactly 65532:65532"

hc="$(docker image inspect --format '{{json .Config.Healthcheck.Test}}' "$IMAGE")"
# Exec form is ["CMD", ...]; shell form is ["CMD-SHELL", "..."].
if [ "$hc" = '["CMD","restactd","healthcheck"]' ]; then
  ok "HEALTHCHECK is exec-form: restactd healthcheck"
else
  bad "HEALTHCHECK test is $hc, want [\"CMD\",\"restactd\",\"healthcheck\"]"
fi

# ---- filesystem --------------------------------------------------------------------------------
CID="$(docker create "$IMAGE")" || { echo "docker create failed" >&2; exit 2; }
docker export "$CID" > "$tmp/fs.tar" || { echo "docker export failed" >&2; exit 2; }
tar --numeric-owner -tvf "$tmp/fs.tar" > "$tmp/list.txt" 2> "$tmp/tar.err" || { echo "tar failed: $(head -3 "$tmp/tar.err")" >&2; exit 2; }
# One path per line, no leading ./ or trailing / (symlinks keep their name, not the target).
tar -tf "$tmp/fs.tar" | sed -e 's#^\./##' -e 's#/$##' > "$tmp/paths.txt"

has() { grep -qxF -- "$1" "$tmp/paths.txt"; }

# /bin is a symlink to /usr/bin on merged-usr bases, so a tar listing shows the file as usr/bin/X;
# look in both places.
for n in sh apt curl wget; do
  if has "bin/$n" || has "usr/bin/$n"; then bad "/bin/$n exists in the image"; else ok "/bin/$n is absent"; fi
done

has etc/ssl/certs/ca-certificates.crt && ok "/etc/ssl/certs/ca-certificates.crt exists" \
  || bad "/etc/ssl/certs/ca-certificates.crt is missing"

# Other-readable regular files. tar -tv line: "-rw-r--r-- 0/0 size date time path"; the other-read
# bit is character 8 of the mode string.
checked=0
for root in app usr/local/share/restactd; do
  has "$root" || { echo "note - /$root not present, skipped"; continue; }
  n="$(awk -v r="$root/" 'substr($1,1,1)=="-" && index($6, r)==1 {c++} END{print c+0}' "$tmp/list.txt")"
  unread="$(awk -v r="$root/" 'substr($1,1,1)=="-" && index($6, r)==1 && substr($1,8,1)!="r" {print $1, $6}' "$tmp/list.txt")"
  checked=$((checked + n))
  if [ "$n" -eq 0 ]; then
    bad "/$root holds no regular files (nothing to check)"
  elif [ -n "$unread" ]; then
    bad "/$root has files that are not other-readable: $(printf '%s' "$unread" | head -3 | tr '\n' ';')"
  else
    ok "all $n regular files under /$root are other-readable"
  fi
done
[ "$checked" -gt 0 ] || bad "found no application files to check the readability of"

# /data owner: "drwxr-xr-x 65532/65532 0 ... data/"
dline="$(awk '$6=="data/" {print $1, $2}' "$tmp/list.txt" | head -1)"
case "$dline" in
  d*" 65532/"*) ok "/data is owned by 65532 ($dline)" ;;
  "") bad "/data is missing" ;;
  *) bad "/data is not owned by 65532 ($dline)" ;;
esac

exit "$fail"
