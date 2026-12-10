---
name: run-host
description: Start, check, and stop a local restactd for manual testing (curl, the `restact mcp` bridge, the playground in a browser) without colliding with k3d's :8080 or killing other sessions' hosts. Use whenever you need a live host that a black-box script isn't starting for you.
---

# run-host

## Start

On pathfinder the k3d `dev` load balancer owns `:8080`, so a local host uses **`127.0.0.1:9180`**
(free here; stackumi's dev stack uses 9080 and 8081–8215). Pick another free port if 9180 is
taken — `lsof -iTCP:9180 -sTCP:LISTEN` first.

```sh
cargo build -p restactd                       # or: make build
RESTACT_BIND=127.0.0.1:9180 sh -c \
  "echo \$\$ >$SCRATCHPAD/host-9180.pid; exec ./target/debug/restactd" >"$SCRATCHPAD/host-9180.log" 2>&1
```

The `sh -c ... exec` records the host's own pid, the one to stop it by (see Stop).

Run the second command as a **background** Bash command so it survives across steps (the harness
notifies when it exits). Put the log in your scratchpad, not the repo. Common additions:

- `RESTACT_DATA_DIR=$SCRATCHPAD/data` — durable store (absent → in-memory, wiped on restart).
- `RESTACT_JWT_SECRET=...` — HS256 auth. Once any auth is set, anonymous mutation is `401` (M3)
  and object binding defaults to `strict` (ADR-0113).
- `RESTACT_ISOLATION=process` — the process-isolation backend (needs a data dir or database URL). On macOS, or a kernel or
  container without Landlock, also set `RESTACT_WORKER_CONFINEMENT=off`, or the host refuses to start.
- `RESTACT_SEED_DIRS=examples:docs` — seed the demo verbs, the sample JS/Python verbs and the docs pages (nothing is seeded without it; `docs/seeding.md`).
- `RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160` — admit the playground (`make playground`, a static page on :9160) and point it at this host with `?host=http://127.0.0.1:9180`.
- The JS/Python tiers turn on only if the runners are built (`make build-runners`); otherwise
  `PUT text/javascript` / `text/x-python` → 415.

If the user wants to watch the output live (`HERDR_ENV=1`), open a sibling pane that tails the log,
following the global Herdr rules, and close it when you're done.

## Check

```sh
for _ in $(seq 1 600); do curl -sf http://127.0.0.1:9180/healthz >/dev/null && break; sleep 0.1; done
curl -s http://127.0.0.1:9180/.well-known/restact | jq '.service.features'
```

`/healthz` is liveness and `/readyz` is readiness. Bound-verb routes need `curl -g` (or `%7Bid%7D`)
so curl doesn't glob-expand `{id}`.

## Stop

Kill the **pid you started**, or the port, never by binary path:

```sh
kill "$(cat "$SCRATCHPAD/host-9180.pid")"   # always works, including under RESTACT_ISOLATION=process
RESTACT_BIND=127.0.0.1:9180 make kill      # kills only a restactd listening on :9180
# or: lsof -tiTCP:9180 -sTCP:LISTEN | xargs -r kill
```

Under `RESTACT_ISOLATION=process` the parent is non-dumpable, so `lsof` and the port lookup find
nothing. Use the recorded pid, or `RESTACT_BIND=127.0.0.1:9180 RESTACT_DATA_DIR=<its data dir> make kill`
(the pid comes from the data-dir lock). Or start with `RESTACT_PARENT_DUMPABLE=1` to keep it visible.

Never `pkill -f target/debug/restactd`: it kills every restactd on the machine, including
other sessions' hosts on unrelated ports.
