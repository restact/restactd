#!/usr/bin/env bash
# Selftest for scripts/check-loopback-publish.py: each way to publish an open host off the machine
# fires; a loopback publish, or one whose command or service turns authentication on, passes.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/check-loopback-publish-selftest.XXXXXX")" || exit 2
trap 'rm -rf "$tmp"' EXIT
fail=0
expect() { # NAME WANT(fire|clean) FILE-SUFFIX BODY
  printf '%s\n' "$4" >"$tmp/$1$3"
  local rc; python3 -I "$here/check-loopback-publish.py" "$tmp/$1$3" >/dev/null 2>&1; rc=$?
  case "$2:$rc" in fire:1 | clean:0) echo "ok   $1 ($2)" ;; *) echo "FAIL $1: want $2, got rc $rc"; fail=1 ;; esac
}
svc() { printf 'services:\n  a:\n    image: x\n%s\n' "$1"; }
expect compose-bare fire .yml "$(svc '    ports:
      - "8080:8080"')"
expect compose-any fire .yml "$(svc '    ports:
      - "0.0.0.0:5432:5432"')"
expect compose-container-only fire .yml "$(svc '    ports:
      - "8080"')"
expect compose-long-form fire .yml "$(svc '    ports:
      - target: 8080
        published: 8080')"
expect compose-loopback clean .yml "$(svc '    ports:
      - "127.0.0.1:8080:8080"')"
expect compose-loopback-v6 clean .yml "$(svc '    ports:
      - "[::1]:8080:8080"')"
expect compose-long-loopback clean .yml "$(svc '    ports:
      - target: 8080
        published: 8080
        host_ip: 127.0.0.1')"
expect compose-auth clean .yml "$(svc '    environment:
      RESTACT_JWT_SECRET: ${S}
    ports:
      - "8080:8080"')"
expect compose-trusted-header fire .yml "$(svc '    environment:
      RESTACT_TRUSTED_IDENTITY_HEADER: X-User
    ports:
      - "8080:8080"')"
expect compose-host-network fire .yml "$(svc '    network_mode: host')"
expect compose-expose clean .yml "$(svc '    expose:
      - "8080"')"
# The image of the fixture commands; a `$` keeps check-image-pins from reading them as real refs.
IMG=restactd:dev
fence='```'
expect md-bare fire .md "$fence"'sh
docker run -d -p 8080:8080 -v restact-data:/data $IMG
'"$fence"
expect md-publish-long fire .md "docker run --publish=8080:8080 $IMG"
expect md-continued fire .md 'docker run -d -p 8080:8080 \
  -e RESTACT_ALLOWED_HOSTS=restact.example.com \
  $IMG'
expect md-loopback clean .md 'docker run --rm -p 127.0.0.1:8080:8080 $IMG'
expect md-auth-continued clean .md 'docker run -d -p 8080:8080 \
  -e RESTACT_ALLOWED_HOSTS=restact.example.com \
  -e RESTACT_JWT_SECRET="$SECRET" \
  $IMG'
expect md-oidc clean .md 'docker run -d -p 8080:8080 -e RESTACT_OIDC_ISSUER=https://idp $IMG'
expect md-publish-all fire .md "docker run -d -P $IMG"
expect md-host-network fire .md "docker run -d --network host $IMG"
expect md-host-network-eq fire .md "docker run -d --network=host $IMG"
expect md-trusted-header fire .md "docker run -d -p 8080:8080 -e RESTACT_TRUSTED_IDENTITY_HEADER=X-User $IMG"
expect md-auth-env-prefix fire .md "RESTACT_JWT_SECRET=x docker run -d -p 8080:8080 $IMG"
expect md-auth-in-comment fire .md "docker run -d -p 8080:8080 $IMG   # set RESTACT_JWT_SECRET first"
expect md-no-publish clean .md 'docker run --rm -v restact-data:/data $IMG checkpoint'
# The real tree is clean.
if python3 -I "$here/check-loopback-publish.py" >/dev/null; then echo "ok   the repository publishes no open host off the machine"
else echo "FAIL the repository publishes an open host off the machine"; fail=1; fi
exit $fail
