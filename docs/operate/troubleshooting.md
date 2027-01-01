# Troubleshooting

For HTTP errors, look up the `application/problem+json` response by status and `restact_code`. The examples show actual response bodies. If startup fails, check stderr for a `fatal:` or `error:` line. The process exits with a non-zero status.

## Startup

### The system glibc is too old

```text
./restactd: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.28' not found
```

The Linux release binaries need glibc 2.28 or later. Run them on a newer distribution, or use the [container image](docker.md#released-images), which brings its own libc. `ldd --version` prints the glibc version of the machine.

### macOS refuses to open the binary

The macOS binaries are unsigned and not notarized, so Gatekeeper reports that the developer cannot be verified or that the file is damaged. If the archive came through a browser, clear the quarantine flag on the unpacked directory and run it again:

```sh
xattr -dr com.apple.quarantine restactd-v0.1.0-aarch64-apple-darwin   # the directory you unpacked
```

### Address already in use

```text
Error: Address already in use (os error 98)
```

Another process holds the port; the default is `127.0.0.1:8080`. Find and stop it, or bind elsewhere:

```sh
lsof -tiTCP:8080 -sTCP:LISTEN          # who owns the port
RESTACT_BIND=127.0.0.1:9180 restactd   # or pick another port
```

Stop an old restactd by the port it listens on. Matching by process name also kills hosts you did not mean to stop.

On Linux, a host running with `RESTACT_ISOLATION=process` is non-dumpable. Tools such as `lsof`, `ss -p` and `fuser` cannot show its PID even though it holds the port. Use the PID your supervisor or shell recorded at startup.

If you have a checkout and use the filesystem store, you can also run `RESTACT_DATA_DIR=<dir> make kill`. Set `RESTACT_BIND` if the port differs from 8080. The command reads the PID from the data directory's lock and signals it only if the kernel confirms that it holds the lock. A PostgreSQL host has no such lock, so use the recorded PID.

`RESTACT_PARENT_DUMPABLE=1` makes the host visible again and enables gdb, perf and core dumps for the host and its workers. Leave it off in production. It lets an escaped worker read the parent's environment and memory.

### Refuses to start on a non-loopback address

```text
fatal: RESTACT_BIND=0.0.0.0:8080 is not a loopback address; set RESTACT_ALLOWED_HOSTS to the host names clients use (comma-separated), or * to accept any Host
```

A host bound beyond loopback must say which `Host` names it answers to. Set `RESTACT_ALLOWED_HOSTS=restact.example.com`. See [Allowed host names](docker.md#allowed-host-names).

### Refuses to start with no authentication

```text
fatal: RESTACT_BIND=0.0.0.0:8080 is not a loopback address and no authentication is configured, so anyone who can reach it can read and write; set RESTACT_JWT_SECRET, OIDC (RESTACT_OIDC_ISSUER, RESTACT_OIDC_JWKS_URL, RESTACT_OIDC_AUDIENCE) or RESTACT_TRUSTED_IDENTITY_HEADER, or set RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 to serve it without authentication anyway
```

A host bound beyond loopback with no authentication would let anyone who reaches the port read and write. The container image binds `0.0.0.0` inside the container, so a plain `docker run` hits this. Turn on [authentication](../configuration.md#authentication--authorization), or, to try the host on your own machine with a loopback-published port, pass `-e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1`.

### Cannot open the data directory

```text
fatal: cannot open RESTACT_DATA_DIR=/data: Permission denied (os error 13)
```

The directory is not writable by the server's user, or its `store/deployments.json`, `store/registrations.json` or `store/format.json` is corrupt. The host will not fall back to memory. In the Docker image the user is uid 65532, so the data directory must be owned by it: a fresh, empty named volume is, and a bind mount or a volume holding files from another uid needs the `chown` in [Run it](docker.md#run-it).

### The data directory has the old layout

The host (or an offline command such as `restactd audit`, `checkpoint` or `restore`) exits on a data directory whose top level holds `format.json`, `deployments.json`, `objects.json`, `state/` or `blobs/`. The filesystem store keeps its files in `<data-dir>/store/` (format `restact-fsstore/3`), and nothing migrates a directory written by an older release. A `store/` with an older format stamp is refused too. The host exits 1 and the offline commands exit 2, before they change anything.

Start the host on a new, empty data directory, or restore a snapshot written by this release with `restactd restore --from <snapshot>`. A snapshot of the older format is refused. If the message says the directory is the store directory, point `RESTACT_DATA_DIR` at its parent. See [Filesystem](storage.md#filesystem).

### The data directory is in use

```text
fatal: data directory /data is in use (restactd server, pid 812, since 1792512000)
```

Another restactd holds the lock on `<data-dir>/locks/data-dir.lock`. Stop it, or point this host at its own directory. Under Docker, Kubernetes or systemd a restart policy retries until the old process has exited. A host killed with `SIGKILL` under `RESTACT_ISOLATION=process` takes its workers with it on Linux, so the directory is free again within seconds. See [Filesystem](storage.md#filesystem).

If the lock file itself cannot be opened (wrong permissions, or a directory or symlink where the file should be), the host exits 1 with `fatal: cannot open RESTACT_DATA_DIR=<dir>`. It does not serve unlocked. Only a filesystem whose `flock` fails makes the host warn that the lock is not held, and then serve; under `RESTACT_ISOLATION=process` the cross-process lock probe refuses that filesystem and the host exits 1.

A directory with a `RESTORE-IN-PROGRESS.json` file also refuses to start, because an earlier `restactd restore` did not finish. Run `restactd restore --from <source>`, with the snapshot directory the interrupted restore used, to complete or roll it back. The refusal message names that directory.

### Refuses to start over the identity key

Pairwise caller identity needs a per-store key ([Identity key](../configuration.md#identity-key)). A store with no data creates it and boots. Otherwise the boot refuses in these cases, each with a `fatal:` line that names its remedy.

The store's data was written under an identity mode that differs from the one `RESTACT_IDENTITY_DISCLOSE_REAL` asks for:

```text
fatal: identity mode: this store's data was written under the pairwise identity mode, but RESTACT_IDENTITY_DISCLOSE_REAL asks for real. Set RESTACT_IDENTITY_DISCLOSE_REAL to match (on is real, off is pairwise), or stop the server and run `restactd identity-key mode real`, which changes every identifier verbs read.
```

Put the setting back, or switch the record on purpose with the server stopped ([The identity key](storage.md#the-identity-key)). Switching changes every identifier verbs read.

The store holds data but never had a key (written by a build before the feature):

```text
fatal: identity key: this store holds data but has never had an identity key (it was written by a build before pairwise identity). Stop the server and run `restactd identity-key create`, or set RESTACT_IDENTITY_DISCLOSE_REAL=1 to keep giving verbs the real identity.
```

Run `restactd identity-key create` ([The identity key](storage.md#the-identity-key)) with the server stopped, or set `RESTACT_IDENTITY_DISCLOSE_REAL=1` to keep real identities. With a new key, verbs read pairwise identifiers, so a verb that stored a real subject and compares it with `subject()` no longer matches; disclose instead if such verbs must keep working.

The key is missing, but a key id shows one existed:

```text
fatal: identity key: this store's data was written under an identity key that is missing. Put it back from a backup (`<data-dir>/identity.key`, or the `host_keys` row `identity`). `restactd identity-key create --replace` makes a new key instead, which changes every identifier verbs have stored.
```

The key present is not the one the data was written under:

```text
fatal: identity key: this store's data was written under a different identity key than the one present. Put the matching key in place. `restactd identity-key create --replace` adopts a new key instead, which changes every identifier verbs have stored.
```

Restore the right key from your backup; `--replace` is the last resort, since every identifier a verb stored under its caller changes. A key file that is not a regular file owned by the server's user, with no group or other permission bits and exactly 32 bytes, refuses boot in every case. With `RESTACT_IDENTITY_DISCLOSE_REAL=1` a missing key does not refuse on a store recorded as real or with no recorded mode: the host boots without one and logs a `warning:`. On a store recorded as pairwise, run `restactd identity-key mode real` first.

A mode record that is neither `pairwise` nor `real` (a damaged `store/identity.mode`) refuses boot too, and the line names `restactd identity-key mode <pairwise|real>`, which overwrites it with the mode the data was written under.

A `RESTACT_IDENTITY_DISCLOSE_REAL` that is not a boolean, or a `RESTACT_IDENTITY_CLAIMS` that names `sub`, `act`, `grant` or the OIDC subject claim or holds an empty entry, also refuses boot and names the variable.

### Refuses to start: could not read the deployments

```text
fatal: refusing to boot: could not read the deployments from the store: <error>
```

The host could not list its deployed verbs. Serving from an empty list would apply none of their property declarations, so a property declared private would read as public, and the host exits instead. Fix the store (the PostgreSQL connection, or the data directory's permissions and disk) and start again. When the error is `invalid deployments record`, one row of the PostgreSQL `deployments` table cannot be decoded: restore the table from a backup, or, when the error names the record's `kind`, see the next section. The same line with `objects` in place of `deployments` means that the host could not read the stored objects. Under `RESTACT_ISOLATION=process`, a worker that cannot list the deployed verbs cannot be refused at startup, so it answers every request `503` with `Retry-After: 1` and the detail "the list of deployed verbs could not be read; retry" until the store reads again. `restactd audit` exits 1 for the same reason instead of auditing an empty registry.

### Refuses to start: the list of refused subjects cannot be read

The host does not start without the list, because that would let everyone on it back in. The message names the file, `<data-dir>/refused-subjects.json`, or the PostgreSQL table `refused_subjects`. If the file belongs to another system user, correct its owner. If it is damaged, put back the copy from the newest snapshot, or move the file away, and then [refuse](storage.md#refuse-a-subject) the missing names again before you start the server. A missing file means that nobody is refused.

### A stored verb record has an unknown `kind`

```text
fatal: cannot open RESTACT_DATA_DIR=/data: deployments manifest at /data/store/deployments.json is corrupt (Data error at line 1 column 214: a verb record's kind is neither 'function' nor 'action'; the restact.guest.wasm log line names the record); refusing to load — set that record's kind to 'function' or 'action', or restore deployments from a backup
```

On PostgreSQL:

```text
fatal: refusing to boot: could not read the deployments from the store: invalid deployments record: a verb record's kind is neither 'function' nor 'action'; the restact.guest.wasm log line names the record; set that record's kind to 'function' or 'action', or restore deployments from a backup
```

The server never writes such a record, so the store was changed outside it. The record is refused whole: it is not run, rewritten or removed. The error holds no stored text. A `WARN` line on the log target `restact.guest.wasm` gives the route, the field and the value, escaped and cut short if long:

```text
refused a deployment record: route 'notes/{id}:summarize', field kind, value 'actoin'
```

The default log filter shows it. If `RESTACT_LOG` hides that target, add `restact.guest.wasm=warn` and start again. `restactd checkpoint`, `restore`, `reown`, `audit` and `identity-key` print the line on stderr.

Find the record by its route and set the field to `function` or `action`: in `<data-dir>/store/deployments.json` with the server stopped, or in the `record` column of the PostgreSQL `deployments` table. A field such as `history[0].kind` is an earlier version kept in the same record. Or restore from a backup.

A server already running on PostgreSQL does not stop: each reconcile logs that it could not read the store, and keeps the verbs it holds until the row is fixed. Under `RESTACT_ISOLATION=process` each call's worker reads the records itself, so calls answer `503` until then.

### Refuses to start over an authentication setting

If an authentication setting is invalid, the host stops before serving requests. Check the variable named in the startup message for these problems.

- Only some of `RESTACT_OIDC_ISSUER`, `RESTACT_OIDC_JWKS_URL` and `RESTACT_OIDC_AUDIENCE` are set, or any `RESTACT_OIDC_*` variable is set while one of the three is missing or blank. OIDC errors start with `fatal: OIDC configuration:`.
- `RESTACT_OIDC_JWKS_URL` is a remote `http://` URL or does not parse, `RESTACT_OIDC_JWKS_TTL_SECS` is not a whole number, or `RESTACT_OIDC_JWT_HEADER` is not a valid header name.
- `RESTACT_OIDC_ROLES_CLAIM` or `RESTACT_OIDC_GROUPS_CLAIM` is blank, has white space at an end, holds a control character, is a malformed JSON Pointer, or names a claim with its own meaning, such as `sub` or `scope`.
- `RESTACT_JWT_SECRET` or `RESTACT_TRUSTED_IDENTITY_HEADER` is set but empty or blank.
- `RESTACT_JWT_SECRET` is shorter than 32 bytes. The message reads `RESTACT_JWT_SECRET is too short`. Generate a secret with `openssl rand -base64 48`.
- `RESTACT_JWT_SECRET` is `replace-with-at-least-32-random-bytes`, the example value from the docs, which anyone can read. The message reads `RESTACT_JWT_SECRET is a published example value`. `restactd token mint` refuses it too. Generate a secret with `openssl rand -base64 48`.
- `RESTACT_TRUSTED_ROLES_HEADER`, `RESTACT_TRUSTED_SCOPES_HEADER` or `RESTACT_TRUSTED_GROUPS_HEADER` is set without `RESTACT_TRUSTED_IDENTITY_HEADER`.
- Any of these variables holds a value that is not valid UTF-8.

Set the missing value, or unset the variable you did not mean to set. The boolean switches `RESTACT_PG_ALLOW_PLAINTEXT` and `RESTACT_EGRESS_ALLOW_LOOPBACK` refuse boot too when they hold anything other than `1`, `true`, `on`, `yes`, `0`, `false`, `off` or `no`.

### PostgreSQL refuses `sslmode=disable`

`RESTACT_DATABASE_URL` connections use TLS by default, and the modes `disable`, `allow` and `prefer` are refused at startup:

```text
fatal: cannot connect to RESTACT_DATABASE_URL: RESTACT_DATABASE_URL permits a plaintext/downgradeable TLS connection (sslmode=disable|allow|prefer); set sslmode=require or verify-full, or set RESTACT_PG_ALLOW_PLAINTEXT=1 to allow it (loopback/dev only)
```

The fix is to use TLS (`sslmode=require`, or `verify-full` with a CA). For a throwaway local database only, set `RESTACT_PG_ALLOW_PLAINTEXT=1`. See [PostgreSQL](storage.md#postgresql).

If instead the boot log says the database URL is set but the binary was built without the `postgres` feature, the host refuses to start rather than fall back to another store:

```text
fatal: RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; use the `restactd-full` download or the `-full` image, or build with `--features postgres`, or unset RESTACT_DATABASE_URL
```

Use the `restactd-full` download or the `-full` image, build with `--features postgres`, or unset the variable.

### Compile ceiling boot refusals

The host re-runs its own binary twice at boot to check that the compile memory ceiling holds, and prints one `compile ceiling:` line with the limits. Three refusals:

```text
fatal: compile memory ceiling check failed (not enforced): this kernel does not apply RLIMIT_DATA to the compile child's allocations; set RESTACT_COMPILE_ALLOW_UNENFORCED=1 to boot anyway, at the cost that one compile can then use all of this host's memory
```

The kernel or container does not limit the child's memory, or the child cannot commit memory at all (`could not commit`). Fix the platform, or set `RESTACT_COMPILE_ALLOW_UNENFORCED=1` to boot with a `NOT ENFORCED` error line and the boot line saying so.

```text
fatal: compile child probe failed (fingerprint): ... RESTACT_COMPILE_ALLOW_UNENFORCED does not cover this check
```

The binary cannot be re-executed as its compile child, or the child's engine differs from the host's. The override never covers these two; run the binary the host was built as.

```text
fatal: compile child probe failed (broken probe): ... RESTACT_COMPILE_ALLOW_UNENFORCED does not cover this check
```

A probe allocation did not grow the child's data segment, the probe's second thread never started, or the child could not read its own `VmData` from `/proc/self/status`, so the probe's answer proves nothing about the ceiling. The refusal names which one. A spawn error (`os error 11` is a thread or process limit, or a thread stack the kernel refused to map) or an unreadable `/proc` is the platform's; an allocation that did not grow means the binary's probe is broken. The override never covers any of them; fix the platform, or report the build that produced the binary.

With `RESTACT_ISOLATION=process`, `RESTACT_COMPILE_CACHE_DIR=off` (or no usable cache root) also refuses boot, because the host serves every component a worker asks for from the cache, compiling it on a miss. A cache directory under the store, under any other path a worker may read, or holding one (the store, a TLS or password file), refuses boot too, unless `RESTACT_WORKER_CONFINEMENT=off`.

Under `RESTACT_ISOLATION=process` the host also makes a `slots/<id>/` directory under the cache directory and holds a lock on `slots/<id>/alive` while it runs. A boot that cannot create them refuses to start, so the cache directory must be writable by the server's user. The next boot removes the directories of a host that has exited; a live host's are never touched.

### Refuses to start: the compile cache cannot hold this host's pool files

```text
fatal: the compile cache <dir> cannot hold this host's pool files (<error>); under RESTACT_ISOLATION=process make it writable on a filesystem where flock works, or point RESTACT_COMPILE_CACHE_DIR at one
```

Under `RESTACT_ISOLATION=process` the host keeps its compile slot files under the cache directory. The directory is read-only, not writable by the server's user, or on a filesystem without working `flock`. Make it writable on a local filesystem, or point `RESTACT_COMPILE_CACHE_DIR` at one. Without process isolation the same condition only makes the cache read-only (next entry).

### Compile cache is read-only

```text
warning: compile cache: cannot lock <dir>/bound (<error>); the cache is read-only for this process: compiled components still load from it, and none are written
```

The host keeps the cache bounded with a lock file in the cache directory, and the directory's filesystem would not grant it. Some network and FUSE mounts do not support `flock`. The same warning appears when `bound` or `inflight` in the directory is not a private file or directory owned by the server's user. The host still starts, and entries already in the cache still load, but nothing new is written: each new verb compiles on every load from disk. Under `RESTACT_ISOLATION=process` an unwritable directory or one without working `flock` refuses boot instead (previous entry); a `bound` or `inflight` entry the server's user does not own still only makes the cache read-only there. Move `RESTACT_COMPILE_CACHE_DIR` to a local filesystem. If the lock is only busy (another process holds it past 10 seconds at boot), the host warns and the cache stays writable.

### Egress boot refusals

Setting `RESTACT_EGRESS_ALLOW` turns on mediated outbound calls, and the host checks the surrounding configuration before it starts. Three messages, in the order you will meet them:

```text
error: RESTACT_EGRESS_ALLOW is set but no secrets are in service — a destination allowlist with nothing to splice is a misconfiguration. Set RESTACT_SECRETS_URL, register HostBuilder::secret_lookup in a program that embeds the server, or unset RESTACT_EGRESS_ALLOW.
```

Set `RESTACT_SECRETS_URL=file:/etc/restact/secrets.json`, or an OpenBao URL on a build with the `openbao` feature. The secrets settings have refusals of their own:

- `RESTACT_SECRETS_MOUNT is no longer used, so unset it.` The variable of an earlier release is still set. Follow [Upgrade from a secrets mount](storage.md#upgrade-from-a-secrets-mount).
- `RESTACT_SECRETS_URL secrets file failed its boot check: it holds N entries of an earlier version of restactd`. Keep that file for a rollback, name a new one, and store each secret again, as the same page describes.
- `cannot open RESTACT_SECRETS_URL=…`. The secrets file must be mode `0600` in a directory that is not group- or world-writable.

```text
error: RESTACT_EGRESS_ALLOW is set but RESTACT_EGRESS_CONNECTOR_PREFIX is not — the host must know where connectors live before it will call through one. Set it to the positional prefix connectors are created under, e.g. 'ws/{ws}/connectors'.
```

Set `RESTACT_EGRESS_CONNECTOR_PREFIX=ws/{ws}/connectors`.

```text
error: RESTACT_EGRESS_ALLOW names the loopback destination(s) [127.0.0.1] — the only path by which a non-public destination is ever reachable, and never the default. Set RESTACT_EGRESS_ALLOW_LOOPBACK to acknowledge it (deterministic test harnesses only), or remove the entry.
```

Remove the loopback entry from the allowlist. `RESTACT_EGRESS_ALLOW_LOOPBACK` exists for test harnesses only.

### Webhook verification is not offered

```text
warning: webhook verification needs a durable store, so it is not offered: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)
```

`RESTACT_SECRETS_URL` is set, but the store is in-memory and `RESTACT_WEBHOOK_VERIFICATION` is unset. The replay guard has to survive a restart, so the host starts without `webhook-verification` and a deploy with `verify` is refused. Set `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`, or set `RESTACT_WEBHOOK_VERIFICATION=off` if you do not want the feature and the line.

```text
fatal: RESTACT_WEBHOOK_VERIFICATION needs a durable store to keep accepted deliveries across restarts: set RESTACT_WEBHOOK_VERIFICATION=off, or set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)
```

The same configuration with `RESTACT_WEBHOOK_VERIFICATION` set to on is refused, because an operator who asks for verification gets it or an error. Use a durable store, or set the variable to `off`. See [Receive signed webhooks](../guides/webhooks.md#prerequisites).

### Refuses to start over a connection setting

`RESTACT_MAX_CONNECTIONS`, `RESTACT_MAX_CONNECTIONS_PER_SOURCE`, `RESTACT_HEADER_READ_TIMEOUT_MS` and `RESTACT_SEND_TIMEOUT_MS` refuse boot on a value that is not a whole number or `off` (the per-source share also refuses a value above `RESTACT_MAX_CONNECTIONS`), and the two timeouts refuse a value under 1000 (a milliseconds mistake) or over 86400000 (24 hours). `RESTACT_PROBE_BIND` refuses a non-loopback address, a host name, port 0, the port of `RESTACT_BIND`, and an address it cannot bind. Each message names the variable and the value. Fix the value, or set `off` to remove the limit (`RESTACT_PROBE_BIND=off` turns the probe listener off). In the image the probe listener takes port 8081, so a `--network host` run or a `RESTACT_BIND` on that port needs `RESTACT_PROBE_BIND=off` or another port.

### Export is configured but nothing arrives

The first boot line tells you:

```text
telemetry: off (otel feature not compiled)
```

The binary was built without `--features otel`. See [OpenTelemetry](observability.md#opentelemetry).

## Requests

### Connections reset under load

If clients see "connection reset" or "connection refused" without an HTTP status, check the log for `connection cap reached` or, with `RESTACT_MAX_CONNECTIONS_PER_SOURCE` set, `per-source connection share reached`.

- **One source is at its limit.** A single client address holds its entire share, even if the node still has room. Behind a proxy, all connections come from the proxy's address. Turn off the share on the host and apply per-client limits at the proxy.
- **The node is at its limit.** The host already has `RESTACT_MAX_CONNECTIONS` open connections and resets new ones at accept. These requests never reached a handler, so you can retry safely or let the proxy try another upstream. Count event streams (`RESTACT_MAX_SSE_STREAMS`), requests in handlers (`RESTACT_MAX_INFLIGHT`) and idle connections in the proxy's keep-alive pool. Raise the cap for legitimate traffic (the open-file limit follows it) or shrink the proxy pool.

The host closes connections with incomplete request heads after `RESTACT_HEADER_READ_TIMEOUT_MS` and disconnects clients that stop reading responses after `RESTACT_SEND_TIMEOUT_MS`. If idle connections close just as the proxy reuses them and the proxy returns `502`, its idle timeout exceeds the host's. Lower the proxy timeout or raise `RESTACT_HEADER_READ_TIMEOUT_MS`.

### `503` on large reads

A `GET` for a large blob, object or listing answers `503` `unavailable` with `Retry-After: 1`, while small responses keep working. The node's budget for response bodies held for slow readers (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`) is full: clients that read slowly, or never finish a download, hold their share until they read it or disconnect. The refusal changed nothing, so retry. If it recurs, find the slow readers (a proxy that buffers badly, a stalled client, an abandoned download), or raise the budget if the node has the memory. See [Sizing](performance.md#sizing).

### Large downloads are slow from far away

With `RESTACT_SEND_BUFFER_BYTES` at its default of 64 KiB the kernel no longer grows a connection's send buffer, so a client's throughput is capped at about the queued payload per round trip: roughly 9 MiB/s at a 10 ms round trip and 0.9 MiB/s at 100 ms. Put the host behind a proxy on the same host or network, which keeps the cost out of the client's path, or raise the value. `off` restores autotuning and the larger kernel queue per connection. The boot line `send buffer: requested ..., kernel reports ...` shows what the kernel applied.

### Event streams report a `gap`

A subscriber that reads more slowly than events arrive gets a `gap` frame instead of the events it missed. The host holds each event once for all live subscribers, up to the larger of `RESTACT_EVENT_TOTAL_MAX_BYTES` and `RESTACT_EVENT_RING_MAX_BYTES`; a subscriber that falls further behind than that window gets the `gap`, even when the flood is on another topic. No `gap` says how many events were missed. Resubscribe with the last event id to resume from the replay ring, or read faster, or raise the two budgets. See [Configuration](../configuration.md).

### `414` on a deploy

The request target (path and query) is over 64 KiB. A deploy carries its metadata in the query string, so long `input_schema`, `output_schema`, `description` or `calls` values add up even when each is within its own limit. Shorten them. Behind a proxy, the proxy's own limit may be the one hit (nginx allows an 8 KiB request line by default, an AWS ALB 16 KiB): see [Running behind a filtering proxy](production.md#running-behind-a-filtering-proxy). The same `414` on a function call means `?input=` is too long; send the input in the body.

### `431` on any request

The request line plus headers are over 128 KiB, or the request has more than 100 header fields. Look for a very large cookie jar or bearer token, or a proxy that adds many headers. Behind a proxy, its own limit may be the one hit.

### `403` on every request from another machine

```json
{"detail":"the request's Host is not allowed; set RESTACT_ALLOWED_HOSTS to the host names clients use","restact_code":"forbidden","status":403,"title":"Forbidden",…}
```

The `Host` header names something not in `RESTACT_ALLOWED_HOSTS`. Add the name clients use, including the public name behind a proxy, and make the proxy forward the original `Host`. `/healthz` and `/readyz` are exempt.

Turn on [authentication](../configuration.md#authentication--authorization) first. The allowlist stops DNS rebinding, not other machines: a caller that sends `Host: localhost` passes it.

### `401` on every write after enabling auth

```json
{"detail":"authentication required to deploy on this server","restact_code":"unauthorized","status":401,"title":"Unauthorized",…}
```

Once any authentication is configured, anonymous callers cannot deploy, change verbs, or write object data. Send a bearer token:

```sh
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/wasm' --data-binary @verb.wasm \
  'localhost:8080/act/modules?verb=mine:hi&kind=function'
```

If you do send a token and still get `401`, the body says why:

```json
{"detail":"invalid bearer token: bad signature encoding","restact_code":"unauthorized",…}
```

Check that the token hasn't expired. If you use a shared secret, verify that the signer used the host's `RESTACT_JWT_SECRET` and that every node uses the same secret. For OIDC, check the issuer, audience and JWKS URL. If all of that is right, the operator may have [refused the subject](storage.md#refuse-a-subject). The answer does not say so, but the server log does, and `restactd subject list` shows the names. Custom routes return the same `401` as `/act` for a token that fails verification. They never treat that request as anonymous.

### `403 forbidden`, "may not publish to this topic"

The verb holds the `event` grant, and the [publish list](../http-api.md#who-may-publish-to-a-topic) of the topic's
object does not admit it. Read the list with `GET /act/<object>?meta=policy`, as whoever may set the object's
`$policy`. Two causes are easy to miss:

- **Nothing is stored at the topic.** A path with no object and no anchor above it has no owner, so `owner` and
  `code:owner` match nobody there. Create the object before the verb publishes to it.
- **The verb was redeployed with a delegated token.** Code saved that way matches no `code:` entry. Its owner saves
  the code again with their own credential.

### `403` limited to the accounts the operator allows

| `detail` | Cause and fix |
|---|---|
| `creating '<path>' is limited to the accounts the operator allows (RESTACT_CREATION_ALLOW)` | The caller is not on the list and no governing anchor reaches the path. Add an entry that admits the caller, or create below an anchor whose `write` policy admits them. A `runs_as=owner` verb, a lifecycle hook and a schedule or subscription firing are admitted only by a `sub:` entry or `public`. |
| `registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)` | The caller is not on the list. Add an entry that admits them. |

Both lists are read at startup, and each node reads its own environment, so set the same value on every node. See [Configuration](../configuration.md).

### `403` "may not create objects under governed prefix"

The named folder governs the path and does not admit this caller to create there. A caller it does not let read gets `404` instead.

- Where the folder's `$policy` has a `create` list, that list alone decides, and `write` does not. It is exact, so the folder's owner must be in it to create.
- Without `create`, the `write` list decides.
- A lifecycle hook, a schedule or subscription firing and a `runs_as=owner` verb hold a subject and no role, so a `role:` entry does not admit them.
- At the default consistency level each `set-at` of a plain verb is stored by itself. A caller on `create` and not on `write` creates the object with the first and is refused at the second. Name `creator` in `write`, write through the bound object, use an HTTP verb or a `PUT`, or run the server at `atomic-invocation`.

A `400` that names `create` or `creator` means the word stands where it is not taken: both need a `$policy` with `"inherit": true` and `RESTACT_POLICY_INHERITANCE`. See [Who may create below a folder](../concepts/identity-and-authority.md#who-may-create-below-a-folder).

### `403` only for authors its operator trusts

| `detail` | Cause and fix |
|---|---|
| `a verb in this request would run with the authority of someone who did not save its code, and this server allows that only for authors its operator trusts` | `RESTACT_TRUSTED_AUTHORS` is set and does not cover the verb that was called, or one that it calls. At start the server logs how many stored verbs this affects and up to 20 of their routes. Add the author as `sub:<id>`, or `seeded` for seeded verbs, and restart. If the author is listed already, someone else or an agent saved the code last, or the verb has a new owner: the owner saves it again with their own credential. |
| `the target's code was saved neither by you nor by an author this server trusts, so this registration would never fire` | The same, for the target of a schedule or subscription. |

The list is read at startup, and each node reads its own environment, so set the same value on every node.

### `403` when an operator writes to an object with an accessor

```text
<route> is an accessor you do not own or did not write, so nothing ran. Repeat the request with X-Restact-Operator-Exempt: run-accessor to run it, or, on PUT and DELETE, skip-accessor to act on the stored object without it
```

This answers a `PUT`, `PATCH`, `POST` or `DELETE` on an object by one of the `RESTACT_ADMIN_REOWN` subjects. Send `X-Restact-Operator-Exempt: run-accessor` to run the accessor, or `skip-accessor` on a `PUT` or `DELETE` to act on the stored object. With the client that is `--run-accessor` or `--skip-accessor` on `restact put` and `restact rm`. See [An operator's object write and accessor verbs](../http-api.md#an-operators-object-write-and-accessor-verbs).

### `409 object-binding` when deleting an object

Under strict binding a `DELETE` of an object removes the verbs anchored at it, but not one that runs as its owner or has the invoker grant. The problem lists those verbs in `restact_blocking_verbs`, at most 16. Delete each with `DELETE /act/<verb>/code` (use `curl -g` for a route with `{id}`), then delete the object. With no object at the path, create it again first. If that create is refused, clear the reason: for `ancestor-claim` the owners of what lies below remove it, under governed creation send a `$policy`, and for `quota` delete another object of yours. The list may be incomplete when it holds 16, so repeat until the object goes.

While objects are stored below the path, the `DELETE` is also refused for a verb that declares a data property that is `shared` or not readable by `public`, and `restact_blocking_verbs` lists it too. Write each such property with `scope` `instance` and `read` `["public"]` (`PUT /act/<verb>/props`), then delete the object. Where that write is refused because another verb's rule overlaps, the `detail` says what to do instead.

### `409 conflict` when removing a data property or a verb

A `PUT …/props` that leaves out a data property that is `shared` or not readable by `public`, and a `DELETE …/code` of a verb that declares one, are refused while objects the rule may cover are stored ([Keeping a closed data property](../http-api.md#keeping-a-closed-data-property)). The `detail` names the properties. Write each with `scope` `instance` and `read` `["public"]` first (everyone who may read an object can then read a value it holds under those names), then repeat the request. Where that write is refused because another verb's rule overlaps, the `detail` says what to do instead.

### `409 object-binding` when deploying a verb

```json
{"detail":"object 'mine' does not exist; create it (PUT /act/mine) before deploying a verb on it (strict object-binding)","restact_code":"object-binding",…}
```

With authentication on, `RESTACT_OBJECT_BINDING` defaults to `strict`: a verb can bind only to an object that already exists. Create the object first, then deploy:

```sh
curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"mine"}' localhost:8080/act/mine
```

For a wildcard route such as `ws/{id}:action`, create the collection root (`ws`) first. Property values on the data plane are typed, so `{"a":1}` is stored as a number; a value outside the rules (a number beyond ±(2^53−1) such as `1e21`, nesting past 64 levels, a non-string `$owner`) is refused with `400` `invalid-input`.

### Recovering from `governing-anchor`

A `DELETE` of an object whose `$policy` carries `inherit: true` answers `409` with this code while an object below it stores no `$policy`, or one whose `read` list holds `inherited`, and has no nearer anchor, or when the check passes 10,000 objects below it. Deleting the anchor would take those objects out of its owner's control. An object with any `$policy` answers the same when its deletion would give an object below it new readers, or would list it to new callers: a folder farther up hands reading or listing down, or `anonymous` owns the object below and the deleted object handed one of them down. The refusal is not retryable and names no object; the operator log names the first one (`governing-anchor: refused delete of …`). The anchor's owner picks one: delete the objects below it first; give each a `$policy` of its own without `inherited`; or rewrite the anchor's `$policy` without `inherit` and then delete it, which does move those objects to the default policy.

### A `409 conflict` below a governing anchor

With `RESTACT_POLICY_INHERITANCE` on, a write that creates an object with no `$policy` of its own below a governing anchor, removes an object's `$policy` there, starts to use `inherited` in its `read` list, or un-marks a nested anchor, waits its turn against a `DELETE` of that anchor. If the anchor was deleted, un-marked or replaced by a nearer one during the write, the answer is `409` `conflict` with the detail "the policy that governs this object changed while the write was in progress", and nothing is stored by the refused write. A verb can handle the code when the write is made at the call (`set-at`, `update-at` or `set-bytes-at` on another object under the `conditional` level, or `set-at-if` or `update-at-if`, in a verb that is not an HTTP verb); a refusal at commit fails the invocation, and foreign writes that already landed under the `conditional` level stay. With `RESTACT_GOVERNED_CREATION` on and no anchor left above the object, a creation or a `$policy` removal gets governed creation's refusal instead: `403` on the data plane and from a write made at the call, while a write committed after the verb returns is dropped and the call succeeds (an atomic write set that held a verb's delete answers `409` `conflict` instead).

A creation also gets this `409`, with the same detail, when a parent path changed while it was in progress, for example a parent was deleted, or a parent deep in the tree was created with an inherited policy. This needs authentication configured, and applies to a creation that carries its own `$policy` too. Send it again; the second attempt is decided against what is stored now. A parent whose policy does not admit the caller gives the ordinary `404` or `403` instead.

Four causes of `409` `conflict` involve no anchor or parent: a verb's write to a path it already deleted in the same invocation, a held `update-at` whose object was deleted before the commit, a write of a `shared` property after a `shared` value that the call read has changed, and an atomic write set that held a verb's delete and was discarded because the commit refused one of its writes, in which case nothing in the set was stored and the object remains. A write that a declared property's `final` or `acl` refuses at commit answers `property-final` (`409`) or `forbidden` (`403`) instead.

Before sending the write again, check that the anchor is still there and still marked. A plain `GET` does not show the mark: `GET /act/<anchor>?meta=policy&raw=1` shows `inherit: true` to whoever may set the anchor's `$policy`, and anyone else gets `404` there and should ask that owner. With no marked anchor above the object, the same write stores it with no inherited policy, so it is read by its owner only, unless `RESTACT_GOVERNED_CREATION` refuses it. The operator log names the object, the anchor and the caller (`governing anchor or parent changed: refused write of …`).

### Recovering from `ancestor-claim`

```json
{"detail":"cannot create 'area/x': objects or verb definitions at or below it might belong to another principal, …","restact_code":"ancestor-claim",…}
```

With the ancestor-creation guard on, nobody may create an object above something another principal owns. The refusal is not retryable. The host's operator log names the first foreign object or definition that blocked it (`ancestor-claim: refused create of …`). A store written before the guard can already hold such claims.

1. List them with `restactd audit ancestry` (see [Audit a store for ancestor claims](storage.md#audit-a-store-for-ancestor-claims)). It runs beside a live server and changes nothing. Run it with the server's environment and working directory, so it applies the same guard settings and reads the same seed directories; seeded state shows as `host-bootstrap` and is not counted (the audit follows `RESTACT_SEED_DIRS`).
2. For a refused create, pick one remedy: use a different path; have the descendants' owners delete first; or have the operator create the object directly (an `RESTACT_ADMIN_REOWN` subject sends `X-Restact-Operator-Exempt: ancestor-claim`), then reown it, without `subtree`, to the intended owner.
3. For a claimed ancestor or an orphan definition in the audit, `POST /admin/reown` the ancestor to its rightful owner. With the server stopped, or no `RESTACT_ADMIN_REOWN` subject, run `restactd reown` instead (see [Move ownership offline](storage.md#move-ownership-offline)). An orphan definition is reowned with `subtree: true`, or by reowning its anchor path, which also selects the deployments anchored there. Reown pauses the object's lifecycle hooks and withdraws runs-as-owner.
4. If a same-level pattern pair is listed, accept the new winner (the leftmost literal) or delete one of the two verbs.

A deleted root has to be re-created before its owner's descendants can be reached again. The only exemption source is `RESTACT_ADMIN_REOWN`. A writer who owns 10,000 or more objects or verb definitions at or below an absent path is always refused at that path, and the operator log says `check limit reached`; the operator creates the path, then reowns it (not `subtree`) to the writer. On the filesystem store the check reads each object below the path, so a create above very many existing objects can also answer `504` `timeout` when the check outlives the request or verb deadline; the remedy is the same as for the bound.

### A worker panic backtrace has no symbols

Under `RESTACT_ISOLATION=process` a confined worker cannot read the host binary, so a panic backtrace in its stderr shows addresses and no function names. To get symbols, reproduce the call with `RESTACT_WORKER_CONFINEMENT=off`.

### `500 verb-unlinkable` when invoking a verb

```json
{"detail":"the stored verb 'docs/1:summarize' no longer links against this host (import rest-act:plugin/retired@0.1.0); redeploy it against this host or delete it","restact_code":"verb-unlinkable",…}
```

The stored component imports an interface this host no longer provides, or provides with a different signature, usually after a host upgrade. The verb never ran. The host also writes one line per verb to stderr, `verb-unlinkable: route=<route> import=<import>`: at startup when the stored import names show a removed interface, and on the first call when only linking shows a changed signature. The verb stays in discovery. Redeploy it built against this host, or delete it. A JavaScript or Python verb keeps the script runner it was deployed with, so deploy the same source again; there is nothing to change or build.

### `500 internal` or `503` on the first call to a stored verb

```json
{"detail":"the stored component could not be compiled within this host's compile limits","restact_code":"internal",…}
```

A stored component compiles on its first call after a restart, unless the compile cache holds it. That compile runs in the same memory-capped child as a deploy, under `RESTACT_COMPILE_MAX_MEMORY_MB` and `RESTACT_COMPILE_CPU_SECONDS`. The `500` means it was refused: the limits were lowered since the deploy, or an upgrade made it need more. The host writes `compile refused: class=<class> origin=lazy sha256=<12 hex> ...` to stderr with the limits, and answers the same for ten minutes without compiling again. Raise the limit, or redeploy a smaller component. A component refused for its loaded-component charge, such as one deployed under a higher ceiling than this host holds now, writes `compile refused: class=refused reason=charge origin=load sha256=<12 hex> charge=<bytes> ceiling=<bytes>` instead, once, and the `500` carries the memory-bound detail rather than the compile-limits one.

A `503 unavailable` with `Retry-After` means the compile needed more CPU time than allowed (usually a loaded host; it is remembered for a minute only after two refusals in a row) or no compile slot came free in time. A first call waits for a slot until its deadline less `RESTACT_COMPILE_CPU_SECONDS` or for half of the time it has left, whichever is longer; with 64 first calls already waiting, the next is refused at once. Retry. If it keeps happening and the host has the memory, raise `RESTACT_COMPILE_CONCURRENCY`. Calls that arrive together for the same component share one compile, and a cached verb's first call never waits for another verb's compile. A `504` means the request deadline passed while the compile ran.

### `503` naming the verb's stored code

```json
{"detail":"the verb's stored code could not be read; retry","restact_code":"unavailable",…}
```

```json
{"detail":"the verb's stored code is missing or damaged; an operator must restore it, or its owner must redeploy it","restact_code":"unavailable",…}
```

At startup and on a reload, the host reads each deployed verb's code from the store. Under `RESTACT_ISOLATION=process` a worker's restore reads it only for a record that does not state whether its code is a component (one written before that was recorded); otherwise it reads a verb's code when the call first runs it. When that read fails or the code is gone, the host (or the worker, on its inherited stderr) writes `warning: blob read failed for '<route>': <error>` or `warning: blob <sha256> missing for '<route>'`, once per route, and keeps the verb's place. A worker also writes `warning: blob <sha256> is not a component for '<route>'` when the stored bytes are not a component. The verb's property declarations, policy and route resolution still apply, so a property it declares `read: owner` stays hidden and a more specific route is not replaced by a less specific one. Only the code is unavailable: invoking the verb answers `503`, and changing its properties is refused with the same `503`.

**With `Retry-After: 1`**, the read failed, usually because of a busy store or a failover. On PostgreSQL, the next successful reconciliation (`RESTACT_PG_RESYNC_INTERVAL_SECS`) reads the code again and clears the refusal. On the filesystem store, retrying alone won't help. Restart the host or have the owner redeploy the verb.

Under `RESTACT_ISOLATION=process` the first form also answers a call whose worker could not start on the store, for example because `store/page-token.key` or `store/format.json` cannot be read. The verb did not run, and its `Idempotency-Key` or webhook delivery is free to be sent again. The worker writes `the worker could not open the store or build its executor: <error>` to stderr. If every isolated call answers this, fix what that line names; retrying alone does not help. A worker that cannot set up the write locks in `store/locks/` when it starts, for example because `stripe.key` is missing or invalid, exits instead: the call answers `500` `internal`, its `Idempotency-Key` or webhook delivery stays claimed, and stderr has a `fatal:` line that names the problem.

**Without `Retry-After`**, the store answered but the code is missing or failed its content check. Retrying cannot fix an incomplete backup, a partial directory copy, or a missing or damaged file.

- **Verb owner.** On any store, redeploy the verb with the same code or new code, or delete it. Send that write without `If-Match` because a tag from before the loss may no longer match. If the verb has a [closed data property](../http-api.md#keeping-a-closed-data-property) over stored objects, upload its code again first. This clears the refusal while preserving the rule. You can then declare the property open and delete the verb.
- **Shared JavaScript or Python runner.** Restart the host to have it check the stored copy of its current runner and replace missing or damaged bytes. A restart cannot recover an earlier runner build. Each affected verb's owner must redeploy it to use the current runner.
- **Operator.** Restore the blob from a snapshot (see [Backup and restore](storage.md#backup-and-restore)). A restart clears the refusal, as does the next reconciliation on PostgreSQL.

### `503` on a verb shared with `readers:`

A call, a schedule or subscription create, or a `:verb` request answers `503` `unavailable` with `Retry-After: 1` and the detail `a store read needed to decide this request failed; retry`. A `readers:<path>` matcher in the verb's policy could not be checked, because the host could not read what it needs, and no other matcher admits the caller. The log has `object store error while resolving a readers: matcher for '<path>'`. Repair the store and retry. A caller whom another matcher admits, such as `owner`, is not affected.

### `503` on every request after a failed reset

```json
{"detail":"the list of deployed verbs could not be read; retry","restact_code":"unavailable",…}
```

`POST /admin/reset` failed to wipe the store, and the host then could not list what the wipe left. It cannot say which property declarations still apply, so it refuses every request that reads or writes object data or a deployment, `/mcp` and event subscriptions included, with this `503` and `Retry-After: 1`. `/healthz`, `/readyz`, discovery, `/openapi.json` and `POST /admin/reset` stay open. Run the reset again once the store is healthy: a reset that wipes lifts the refusal at once. On PostgreSQL the next reconcile tick lifts it too, if the list reads. On the filesystem store a restart does. A clear or a wipe that stopped unexpectedly leaves the same refusal.

From the moment a reset clears the host until the store is wiped, the same requests answer `503` with `Retry-After: 1` and the detail "the host is being reset; retry", and so does a listing, a `?meta` read or an event subscription still running then. From there until the reset returns, a request that finds no verb where it looks for one, an object's accessor included, answers the same. An ownership move other than a dry run, or a property write or a verb removal that would store something, answers the same from the time the reset has drained the running invocations until it returns. Send the request again.

### A reset answers `500`, or a checkpoint refuses because of `store/state.wiped`

`POST /admin/reset` answers `500` `internal` with the detail "the reset could not be completed". The reason is in the server log, on the `reset failed:` line. On the filesystem store it says one of two things:

- `not reset:` this reset removed no object. Correct what the message names (permissions; a directory or a mount point in or at `store/state/` or `store/state.wiped/`; or one of the two on another filesystem than the store, which a btrfs subvolume counts as), keep the `store/state.wiped/` directory itself, then run the reset again.
- `the objects are removed, but` the objects are gone and a later step failed; the message names the path. Verbs, schedules, grants and binary values can be partly removed, and object data can stay on disk in `store/state.wiped/`. Event history is cleared and open event streams end. Correct the cause, keep that directory itself, then restart the server, which removes the remaining object data. `POST /admin/reset` also clears the rest, and it deletes everything written since.

While `store/state/` cannot be made, as on a full disk, object writes fail.

`restactd checkpoint` with no server running refuses a data directory that holds `store/state.wiped/`. Clear what blocks inside that directory, if anything, keep the directory, which marks the interrupted reset, and start the server once. See [Storage and scaling](storage.md).

### `503` on a call, or a lifecycle hook that did not run, after many verbs were deployed

A call to a verb that worked before answers `503 unavailable` with `Retry-After`, or a write succeeds but its `onCreate`, `onChange` or `onDelete` hook logged a failure. The host keeps compiled components loaded only up to `RESTACT_LOADED_COMPONENTS_MAX_BYTES` and drops the least recently used for space, so a verb or hook that was dropped is loaded again at its next use. With the disk compile cache on that is a quick open that takes no compile slot. With `RESTACT_COMPILE_CACHE_DIR=off`, or the entry gone from disk, the reload compiles, takes a turn in the deploy queue and, if no slot comes free in time (its deadline less `RESTACT_COMPILE_CPU_SECONDS`, or half of the time it has left, whichever is longer), answers the same busy `503`; a hook that waited too long is logged and the write stays committed. Retry, then check the boot line `loaded components: up to N bytes per process; runners pinned: M bytes` against how many verbs you deploy and call (see [Performance](performance.md#sizing)); raise the variable, or turn the disk cache on. A reload is never charged to a fuel or call quota.

### `500 invalid-verb-response` from an HTTP verb

```json
{"detail":"response.setStatus(429): status 429 is refused: it claims the server's own quota or failure","restact_code":"invalid-verb-response","status":500,…}
```

A verb deployed with `http=true` set a response the host's rules refuse: a status outside its table, a header field it may not set, a `Location` that leaves the origin, a content type it did not declare, or a `handle` that returned something other than `{status, headers, body}`. The detail names the rule and the field, never the value the verb gave. Nothing it buffered was committed. Fix the verb; the rules are in [Authoring verbs](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects).

Under `RESTACT_ISOLATION=process` the parent checks the worker's response again against its own copy of the verb's record. A response that fails that check answers the same `500` and writes the line `webhook-audit: reason=worker-integrity route=<route>`. The verb's own rules cannot produce that mismatch by themselves: it means the worker returned a response its frame would have refused, or none, which points at a bug in the worker or an escape from its sandbox. The worker may already have committed, so the host drops the worker's events and answers a retry with the same `Idempotency-Key` with `409` `conflict` instead of running the verb again. Treat the line as an incident: keep the log line and the request, and report it.

### Webhook deliveries fail

A sender reports failed deliveries to a verb deployed with `verify`. The host logs one `webhook-audit:` line per refusal with a `reason`, except a refusal by the blocking-read limit (the last row), which shows only in the invocation access log (`RESTACT_ACCESS_LOG_INVOCATIONS`) or tracing; the line shapes are in [Observability](observability.md#webhook-deliveries), and the receiver itself in [Receive signed webhooks](../guides/webhooks.md).

| Reason | Status | Cause and fix |
|---|---|---|
| `too-large` | `413` | The body is over [`RESTACT_WEBHOOK_MAX_BODY_BYTES`](../configuration.md#quotas--rate-limiting). |
| `wrong-route` | `403` | The request reached the verb by inheritance and not at its own route. Point the sender at the route's own URL. |
| `missing-header` | `403` | A header field the scheme signs with is absent. A proxy that strips it, or Svix without its `webhook-` white label, are the usual causes. |
| `malformed-header` | `403` | The field does not have the scheme's shape. Check the scheme name in `verify` against the sender. |
| `stale-timestamp`, `future-timestamp` | `403` | The signed timestamp is more than 300 seconds from the host's clock. Check NTP on both ends. |
| `mismatch` | `403` | The signature differs. The stored key is not the sender's, or the body was changed on the way (a proxy that re-encodes it). |
| `not-bound` | `503` | The secret's `verifiers` no longer lists this route and owner. Add the entry. |
| `secret-denied` | `503` | The owner can no longer read the secret. |
| `secret-unavailable` | `503` | The secrets backend or the object store did not answer. Senders that retry recover on their own. |
| `key-too-short` | `503` | The stored key is under 16 bytes. Generate a longer one at the sender (`openssl rand -hex 32`) and store it with `PUT /secrets/<name>`. |
| `owner-changed` | `503` | The verb's owner changed after the deploy. Redeploy it as the new owner and list that owner in `verifiers`. |
| `replay`, `in-flight` | `200`, `409` | An earlier delivery with the same signature was accepted, or still runs (`request-in-flight`, with `Retry-After: 1`). Not a fault. |
| `guard-full` | `503` | The host could not record the delivery, told apart by the audit line's `scope` and the response detail. With the detail `the replay guard could not record this delivery; retry later`, the guard could not record it: its store did not answer (PostgreSQL; the host log has `webhook replay guard ... failed`), the replay log could not be written (a filesystem host), the system gave no random bytes, or the claim was lost before the verb started. The response carries `Retry-After: 1` and the verb did not run. With a `scope`, the replay guard is full: for `owner`, raise `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` or move the receiver to an owner of its own; for `host`, raise `RESTACT_WEBHOOK_MAX_REPLAY_IDS`. No `Retry-After` is sent, since identities last up to 72 hours. With no `scope` and a detail that names the claim capacity, this node's claim capacity is full: it is starting too many deliveries and idempotent calls at once. That is transient, the response carries `Retry-After: 1`, and the sender's retry succeeds once the node drains. No variable is named, since the capacity follows the database pool size (`RESTACT_PG_POOL_SIZE`) on PostgreSQL and is 16 on the other stores. |
| `quota` | `429` | The owner's webhook account is spent for the window, has too many deliveries in flight on this node (`RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` sets that share), or has used its share of this node's claim capacity for deliveries still starting (a quarter of it; `Retry-After: 1`, nothing was claimed). The detail says which. |
| `rate-limited` | `503` | The key had to be loaded from the secrets backend while a load of another key for the same owner was running; the host allows one per owner at a time. Senders that retry recover on their own. |
| none | `503`, `429` | No `reason`, no `webhook-audit:` line and no `restact.webhook.deliveries` count. The delivery's reads before its signature check could not take a blocking-read permit: `503` when every permit stayed taken for 1 s, `429` when the anonymous share is full under authentication, since a sender is anonymous until its signature verifies. Nothing ran. A sender that retries recovers; one that does not loses the delivery until it is redelivered. See [`too many reads in progress`](#budget-exhaustion) and raise `RESTACT_MAX_BLOCKING_READS` or its anonymous share if deliveries bunch up. |

Every `503` for a key problem looks the same to the sender, by design; the audit line has the reason.

### `405` when invoking a verb

```json
{"detail":"verb is a Action; invoke it with POST","restact_code":"method-not-allowed",…}
```

A `function` verb is invoked with `GET`, an `action` with `POST`. Match the method to the verb's kind.

### `415` on a JavaScript or Python upload

```json
{"detail":"no runtime for source language 'text/javascript'","restact_code":"unsupported-language","status":415,…}
```

The host started without the scripting tier because the runner component was not found. With `RESTACT_SEED_DIRS` naming a bundle that lists script verbs as `optional` entries, the boot log counts them as skipped, because no runtime is registered for their language. Build the runner and point the host at it:

```sh
./scripts/build-js-runner.sh      # QuickJS runner, needs cargo-component
./scripts/build-py-runner.sh      # Python runner
```

From a release archive, keep `share/restactd/runners/` next to `bin/` (see [Install](../start/install.md#unpack-and-run)); a `restactd` copied out on its own has no runners and starts without the scripting tiers. An installed binary (one whose directory has a sibling `share/restactd/`) looks only under `share/restactd/runners/` and never in its working directory. A binary run from a source checkout looks at `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm` and `examples/py-runner/…/py_runner.wasm` relative to its working directory. `RESTACT_JS_RUNNER_WASM` and `RESTACT_PY_RUNNER_WASM` override the paths; the first boot line (`layout: installed (share …)` or `layout: checkout (cwd …)`) says which rule applied, and a `javascript:` or `python:` line says what happened to each tier. The Docker image includes both unless built with `make docker-build-core`.

A tier can also be off because a runner was refused. If the log says a runner's sha256 does not match its pin, the file at the path is not the one the pin names. A release build pins the runners it shipped with, so a replaced file under `share/restactd/runners/` leaves the tier off: restore the shipped file, or set both `RESTACT_JS_RUNNER_WASM` (or `RESTACT_PY_RUNNER_WASM`) and the matching `RESTACT_JS_RUNNER_SHA` (or `RESTACT_PY_RUNNER_SHA`) to run a different runner. The warning reads:

```text
warning: JS runner at <path> sha256 is <actual> but this release build pins <expected>; refusing to register (JavaScript tier disabled); to run a different runner set both RESTACT_JS_RUNNER_WASM and RESTACT_JS_RUNNER_SHA
```

A tier can also be off because the runner took longer to compile than the compile limit allows. The runners compile at boot under `RESTACT_COMPILE_CPU_SECONDS`, and a small or CPU-throttled host can run past it. The host then logs one of these two warnings, and the tier stays off until you raise the variable and restart. On a source build with no runner pin, a runner already stored from an earlier boot keeps serving, and the warning says so in place of "tier off":

```text
warning: the Python runner at <path> hit the compile CPU limit of 30 s (RESTACT_COMPILE_CPU_SECONDS); Python tier off, raise the limit and restart to register it
warning: the Python runner at <path> was stopped at the compile wall-clock limit of 61 s, which RESTACT_COMPILE_CPU_SECONDS sets; Python tier off, raise the variable and restart to register it
```

A refused or unreadable runner withdraws the tier: discovery drops the language and a new deploy returns `415`, while verbs already deployed keep running with the runner they were deployed with. That holds on the filesystem store and on PostgreSQL alike. The boot line is `javascript: off (<reason>)` when the tier is gone and `javascript: stored runner kept (<reason>)` only when no pin is set, the default file is absent or cannot be registered, and a stored runner still serves it. If the layout line reads `checkout` for a binary you installed, the executable could not be resolved at start (for example it was replaced while running); the warning above the line gives the reason, and restarting the process fixes it.

To find out at start instead of at the first upload, set `RESTACT_REQUIRE_SCRIPT_TIERS=js,python` (or only the one you need). A server whose required runner does not register then exits with status 1, and its `fatal:` line gives the reason. See [Seeding and runners](../configuration.md#seeding-and-runners).

### `422 invalid-source` on a JavaScript or Python upload

The script failed the syntax check at deploy time:

```json
{"detail":"Error: invalid property name\n    at verb:1:19\n","restact_code":"invalid-source","status":422,"title":"Unprocessable Entity",…}
```

The `detail` carries the interpreter's message and position. For JavaScript nested too deeply to parse it reads `source rejected during validation:` and the limit, `script stack limit exceeded` or `memory limit exceeded`, with no position: flatten the nesting. Fix the script and upload again. Runtime errors appear later, at invocation, as `script-error`, and a WebAssembly trap as `trap`. Both have a fixed `detail`. To see what the runtime said, call as someone who may replace the verb's code and read `restact_failure` ([Errors](../reference/errors.md#a-failed-verbs-runtime-message)). For a failed lifecycle hook, schedule or subscription firing, look in the host's log.

### `501` feature not supported

```json
{"detail":"server schedules are disabled (RESTACT_DISABLE_SCHEDULES)","restact_code":"unsupported-feature","status":501,…}
```

The request needs a feature this host has turned off or does not have. The `detail` names the switch. Check what the host advertises before you rely on a feature:

```sh
curl -s localhost:8080/.well-known/restact | jq '.service.features'
```

If the feature is missing from the list, the host does not support it. If it is disabled by an environment variable the message names, remove that variable.

### curl changes the `{id}` in a route

```sh
curl -X POST -H 'Content-Type: application/wasm' --data-binary @verb.wasm 'localhost:8080/act/modules?verb=things/{id}:poke&kind=function'
```

This deploys the verb as `things/id:poke`. curl treats `{id}` as a glob set and sends only `id`. The same happens when you call `GET /act/things/{id}:poke`. Pass `-g` (globoff), or URL-encode the braces as `%7B` and `%7D`:

```sh
curl -g -X POST -H 'Content-Type: application/wasm' --data-binary @verb.wasm 'localhost:8080/act/modules?verb=things/{id}:poke&kind=function'
```

Remove the wrongly named verb with `DELETE /act/things/id:poke/code` (answers `204`), then deploy again with `-g`.

## Deploy validation errors

`POST /act/modules` rejects a bad upload with a specific code:

| Status | `restact_code` | Cause |
|---|---|---|
| `400` | `invalid-component` | The body is not a WebAssembly component, or uses a WebAssembly feature the host refuses (the detail carries the engine's reason, such as `exceptions proposal not enabled` or `gc types are disallowed`), or declares a component-typed import or an instance-export alias of a component (the detail names the construct), or compiles more functions than `RESTACT_MAX_COMPONENT_FUNCTIONS` allows (the detail names which limit fired and both numbers; split the component, raise `RESTACT_MAX_COMPONENT_FUNCTIONS`, or flatten deeply nested instantiation, which a fixed limit of 2048 component instances caps; see [An invalid component](../reference/errors.md#an-invalid-component)), or compiles to something the host cannot keep loaded within its memory bound for one component, 128 MiB (the detail says `the compiled component needs more memory to keep loaded than this host allows`; the host also writes `compile refused: class=refused reason=charge origin=deploy sha256=<12 hex> charge=<bytes> ceiling=<bytes>` to stderr, with `charge=unmeasured` when the component's census could not be read, and a repeat upload of the same bytes is answered from the refusal cache and logs nothing more; see [An invalid component](../reference/errors.md#an-invalid-component)), or it lacks the `invoke` export of the verb world (the detail names the export). Build with `cargo component build --release`, or with the SDK's `cargo build --target wasm32-wasip2`. |
| `400` | `invalid-input` | A bad query parameter. Examples: `exec must be 'public' or 'owner' (got 'nobody')`; `verb name 'b_x' is not a valid identifier (camelCase: [a-z][a-zA-Z0-9]*)`. A missing `verb` or a number parameter such as `fuel` that is not a number is the same code (the detail names the field). |
| `401` | `unauthorized` | Anonymous deploy on a host with auth configured. |
| `403` | `disallowed-import` | The component imports something outside the sandbox, such as sockets or filesystem access beyond the allow-list, or an interface the host does not provide (the detail names it, with control characters shown as spaces, invisible characters removed, and a very long name cut with `…`). Remove the import. |
| `409` | `object-binding` | Strict binding and the object does not exist; see above. |
| `412` | `precondition-failed` | You sent `If-None-Match: *` and the route already holds a verb. |
| `413` | `payload-too-large` | The upload is over the 10 MiB module limit (`module is N bytes; limit is 10485760`). A request body over 12 MiB is refused earlier by the HTTP layer; that is the same `413` problem document. |
| `415` | `unsupported-language` | No runtime for that source language (see above), or the upload names none. Send `Content-Type: application/wasm` for a component; `curl --data-binary` alone sends `application/x-www-form-urlencoded`, which is refused. |
| `422` | `invalid-source` | The script has a syntax error. |

Verb names are camelCase identifiers: letters and digits, starting with a lowercase letter, no underscores or hyphens.

## Budget exhaustion

Every invocation runs under fuel, wall-clock, memory and quota limits. The status and `restact_code` tell you which one:

| Status | `restact_code` | Body `detail` | Meaning and fix |
|---|---|---|---|
| `429` | `cpu-budget` | `CPU budget exhausted` | The verb used its fuel. It was deployed with a low `fuel=`, or the verb needs more. Redeploy with a higher `fuel=`, up to `RESTACT_MAX_VERB_FUEL`. A composed call tree shares one budget (`shared request compute budget exhausted`). With the detail `a call of this verb used up its fuel limit`, the verb passed on the `call-limit` of a [call it limited](../guides/composition.md#limit-one-call): raise the limit it gives, or catch `call-limit`. |
| `429` | `quota` | `per-tenant calls quota exhausted` | The caller used up a cap; the `detail` names the dimension. For calls and fuel (`RESTACT_QUOTA_CALLS`, `RESTACT_QUOTA_FUEL`), `RESTACT_QUOTA_WINDOW_SECS` makes the cap a per-window budget that resets with the window. Without a window the cap is a lifetime total: on the in-memory and filesystem stores it clears when the host restarts, on PostgreSQL it persists in the database until the state is reset. Storage bytes, the object count and the deployed-verb count (`RESTACT_QUOTA_STORAGE_BYTES`, `RESTACT_QUOTA_OBJECTS`, `RESTACT_QUOTA_VERBS`) are never windowed; they cap what an owner holds, so deleting or overwriting objects, blobs or verbs frees budget. A deploy of a new route over the verb cap gets this `429`; redeploying an existing route is never refused. |
| `429` | `quota` | `too many of this caller's requests are running on this node; retry when one finishes` | The caller already has its maximum number of verbs or object reads (data-plane `GET`/`HEAD`, the facet's `get_object`) running on this node (`RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`; `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS` for anonymous callers when authentication is configured). It carries `Retry-After: 1`; retry when one of the caller's calls finishes, or raise the cap. |
| `429` | `quota` | `this caller's running verbs hold their share of the server's instance pool; retry when one of them has finished` | The caller's running verbs, composed ones included, have as many memories and tables as one account may hold at once (a quarter of the pool that `RESTACT_MAX_WASM_INFLIGHT` sizes, half for anonymous callers when authentication is configured). An ordinary verb has one memory and two tables, so this is met by verbs that declare many. It carries `Retry-After: 1`. Give the verb fewer memories or tables, or raise the caller's cap on concurrent calls, which raises the share. |
| `503` | `unavailable` | `the server's instance pool has no free slot; retry when other verbs have finished` | The running verbs of all callers together leave too few memories or tables in the pool, so this call could not start. It carries `Retry-After: 1`. If it happens often, look for verbs that declare many memories or tables, or raise `RESTACT_MAX_WASM_INFLIGHT`, which sizes the pool at start (values from 256 to 1024 change its size). |
| `429` | `quota` | `too many of this caller's schedule or subscription writes are running on this node; retry when one finishes` | The caller already has its maximum number of schedule or subscription creates and deletes in progress on this node (`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`, 4 by default). It carries `Retry-After: 1`; retry when one of them finishes, or raise the cap. |
| `429` | `quota` | `this account has too many event streams open on this node; close one and retry` | The caller already holds its share of the node's event streams (`RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL`, a quarter of `RESTACT_MAX_SSE_STREAMS` by default). It carries `Retry-After: 1`. Close a stream, share one stream between tabs, or raise the share for an account that serves many users. |
| `429` | `quota` | `too many event streams from unauthenticated callers are open on this node; retry later` | Authentication is configured and unauthenticated callers together hold their share of the event streams (`RESTACT_MAX_SSE_STREAMS_ANONYMOUS`, half by default). It carries `Retry-After: 1`. Sign in, or raise the share if your readers are unauthenticated. |
| `504` | `timeout` | `wall-clock deadline exceeded` | The verb ran past its `wall_ms` (ceiling `RESTACT_MAX_VERB_WALL_MS`, default 30 seconds). Time spent sleeping or waiting on a WASI clock counts. With the detail `a call of this verb ran past its time limit`, the verb passed on the `call-limit` of a [call it limited](../guides/composition.md#limit-one-call): raise the limit it gives, or catch `call-limit`. In a call tree the root verb's `wall_ms` bounds the whole tree, so raise the root's. The same status covers `RESTACT_REQUEST_TIMEOUT_MS`. A request body that arrives too slowly is cut with `408`, also `timeout`. |
| `507` | `memory-limit` | `memory limit exceeded` | The verb's linear memories together needed more than its `mem_mb` (ceiling `RESTACT_MAX_VERB_MEMORY_MB`, default 512), or it grew past a memory maximum its own module declares (a JavaScript verb's runner declares 160 MiB). A JavaScript verb also gets it when it exhausts the runner's own 24 MiB script heap, with `script heap limit exceeded` (or `memory limit exceeded` when the store limit binds first); raising `mem_mb` does not raise that heap, so shrink what the script holds. A refused heap allocation ends the call, so a script that catches the failure and returns still gets `507`. It also gets it when the script recurses past the runner's 192 KiB stack, with `script stack limit exceeded`; that error cannot be caught, so make the recursion shallower or iterate. |
| `508` | `composition-cycle` | | A verb called itself, or composition went too deep or too wide. |
| `429` | `quota` | `too many requests from unauthenticated callers are in progress; retry later` | Authentication is configured and unauthenticated requests already hold their share of the request slots (`RESTACT_MAX_INFLIGHT_ANONYMOUS`, half of `RESTACT_MAX_INFLIGHT` by default). The request did nothing, so retry after `Retry-After: 1`. A request with a bad or expired token counts as unauthenticated and can get this instead of a `401`. If your real clients are unauthenticated, raise the share or set it to `off`. |
| `429` | `quota` | `the server's buffer for request bodies from unauthenticated callers is full; retry later` | The same, for the body budget (`RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`, half of the budget by default). |
| `503` | `unavailable` | `the server's buffer for request bodies is full; retry later` | The node's budget for buffered request bodies (`RESTACT_MAX_INFLIGHT_BODY_BYTES`, 256 MiB by default) is taken by other uploads. The request did nothing, so retry after `Retry-After: 1`. If it recurs with little traffic, a few large uploads or stalled clients are holding the budget: raise it, or look for clients that send a body slowly. |
| `503` | `unavailable` | `too many reads in progress; retry later` | Every blocking-read permit (`RESTACT_MAX_BLOCKING_READS`, 64 per node by default) stayed taken for 1 s. Listings, `?meta`, `:verb` property reads, discovery, `/openapi.json`, event subscribes, schedule and subscription list and item reads, a schedule or subscription create's reads, a webhook delivery's reads before its signature check, and a poll, listing or cancel of an operation that failed with runtime text share it. Retry after `Retry-After: 1`. If it recurs with little traffic, slow store reads or a flood of dropped requests are holding the permits: check the store's latency first, then raise the limit. |
| `429` | `quota` | `this caller already has its share of the idempotent or asynchronous requests this node is starting; retry shortly` | The caller has used its share (a quarter) of this node's claim capacity for idempotent calls and for `respond-async` starts, keyed or not. The response carries `Retry-After: 1` and nothing was claimed or started, so a retry, with the same key if it had one, is safe. A test or client that fires many keyed or `respond-async` calls at once as one caller sees this; spread the load or retry after the header. |
| `503` | `unavailable` | `too many idempotent or asynchronous requests are being started on this node; retry later` | Every permit of this node's claim capacity (`RESTACT_PG_POOL_SIZE` on PostgreSQL, else 16) stayed taken for a second. It covers idempotent calls and every `respond-async` start. The response carries `Retry-After: 1` and nothing was claimed or started. A database that answers slowly is the usual cause. |
| `409` | `request-in-flight` | `a request with Idempotency-Key '...' is already in progress` | The first call under this key is still running. Repeat with the same key after `Retry-After: 1`. On PostgreSQL, a node that stops during a keyed call, a database write that fails while it settles or releases the key (`commit_failed` or `release_failed` in the host log), or a claim whose reply is lost can leave the key answering this for a few minutes with nothing running; it then answers `conflict` (next row). |
| `409` | `conflict` | `the first request with this Idempotency-Key was lost before it answered and may have run; ...` or `the first request with this Idempotency-Key recorded no outcome; it may have run or may still be running, ...` | The host does not run the call again under this key. Do not simply repeat it: read back the state the call would have changed, and send a new key only if the write is missing. The first message follows a worker lost without a reply under process isolation, or a store fault at the commit. The second is PostgreSQL only: the key has been claimed with no outcome for longer than any request on the answering node could hold it. The first call can still be running, for example when `RESTACT_REQUEST_TIMEOUT_MS` is `0` or the nodes have different limits. On PostgreSQL the key is removed once it is older than both `RESTACT_PG_RETENTION_SECS` and that limit, and a request with that key then runs. |
| `503` | `unavailable` | `the Idempotency-Key could not be claimed; retry later` | PostgreSQL did not answer the claim; the host log has `claim_failed`. Nothing ran and the response carries `Retry-After: 1`, so repeat with the same key. PostgreSQL can still record a claim the host gave up on, so for a while a repeat can answer `request-in-flight` (a webhook delivery, for up to its claim lease); a key then answers `conflict`. |
| `429` | `quota` | `the owner's webhook account has too many deliveries starting on this node; retry shortly` | A signed webhook delivery, the same share for the owner's webhook account. `Retry-After: 1`; nothing was claimed. |
| `503` | `unavailable` | `this node is starting too many deliveries (its claim capacity, not the replay guard); retry later` | A signed webhook delivery found the claim capacity full for a second. `Retry-After: 1`; the audit reason is `guard-full` with no `scope`. |
| `429` | `quota` | `too many reads from unauthenticated callers are in progress; retry later` | The anonymous share of the same limit (`RESTACT_MAX_BLOCKING_READS_ANONYMOUS`, half by default) is full. Authenticated callers are not affected. |
| `503` | `unavailable` | `the server is shutting down and did not start this request; retry` | The host received a stop signal before the request started. It did nothing, so retry after `Retry-After: 1`; the retry reaches another node, or this one once it has restarted. |
| `503` | `unavailable` | `the server's buffer for responses is full; retry later` | The node's budget for response bodies it holds for slow readers (`RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`, 256 MiB by default) is taken by clients that have not read their large responses. A `GET` or `OPTIONS` that got this changed nothing, so retry after `Retry-After: 1`. A write whose response does not fit waits instead, and a wait past the request deadline is a `504` whose outcome is unknown; retry it with its `Idempotency-Key`. If it recurs, look for clients that read slowly or abandon downloads, or raise the budget. |
| `503` | `unavailable` | `the server is fetching its identity provider's keys; retry later` | OIDC is configured and 256 requests are already waiting on one fetch of the identity provider's keys, each carrying a token whose `kid` the host does not hold (a new or rotated key, or a flood of made-up ones). The request did nothing, so retry after `Retry-After: 1`. The default anonymous share answers `429` before this, so it appears only where that share or the request cap was raised or turned off. If it recurs, check that the host can reach `RESTACT_OIDC_JWKS_URL`. |
| `503` | `unavailable` | `too many concurrent event subscriptions`, `backing store is unreachable` | `RESTACT_MAX_SSE_STREAMS` reached, or `/readyz` reporting the store down. Retry later; the first case clears when a subscriber disconnects. |

The per-verb limits are set at deploy time, with `fuel`, `mem_mb` and `wall_ms` query parameters on `POST /act/modules`. The host clamps each to its ceiling, so a request above the ceiling is silently lowered, not refused. A real example, a verb deployed with `fuel=1`:

```json
{"detail":"CPU budget exhausted","restact_code":"cpu-budget","restact_verb":":b1","status":429,"title":"Too Many Requests",…}
```

and with `mem_mb=1`:

```json
{"detail":"memory limit exceeded","restact_code":"memory-limit","restact_verb":":b4","status":507,"title":"Insufficient Storage",…}
```

## Still stuck

Turn on more logging and look at the line for your request:

```sh
RESTACT_LOG=debug RESTACT_ACCESS_LOG=1 RESTACT_ACCESS_LOG_INVOCATIONS=1 restactd
```

Then see [Observability](observability.md). For a suspected vulnerability, report it privately as described in [Reporting a vulnerability](../architecture/security-model.md#reporting-a-vulnerability), not in a public issue.
