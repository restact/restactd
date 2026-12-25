---
status: accepted
amends: [16, 22]
summary: >-
  The host owns its compile cache instead of wasmtime's per-user cache. Each entry is a
  serialized component sealed with HMAC-SHA256 over the engine fingerprint, the component's SHA-256 and
  the artifact, checked in memory before the one unsafe deserialize, which lives in a separate small
  crate. A failed check recompiles. The key is an operator file or a per-install 0600 key.
---
# ADR-0119 — Verified compile cache

Driven by restact#323. D7 amends ADR-0022's zero-`unsafe` invariant. It closes the known gap ADR-0016 records about
wasmtime's cache.

## Context

- A process-isolation worker (ADR-0019) is a fresh process. Without a disk cache it compiles every
  component it loads, the JavaScript runner (about 1 MB) and the Python runner (about 3.8 MB) included,
  on every request. Measured on 2026-10-17 on the development box (debug build, machine shared with
  other builds, one sample each): boot to `/healthz` took 102 s with an empty cache and 2.7 s with a
  warm one. The black-box suites boot dozens of hosts, each in a fresh data directory, and depend on
  that cross-boot reuse.
- `wasmtime::Cache::from_file(None)` would read `$HOME/.config/wasmtime/config.toml` (which can
  redirect the cache directory) and would store artifacts under `~/.cache/wasmtime`, named by a hash of the
  compile inputs. On a hit wasmtime loads the stored native code without checking it. Whoever can write
  either path would run native code inside restactd: the same Unix user, a shared or NFS home, a mounted or
  restored cache directory (a CI cache restore is one).
- The draft's Security Considerations: a precompiled artifact MUST be trusted only if the server itself
  produced it and its integrity is verified before use.
- wasmtime offers no hook to verify its own cache entries. The only way to load native code the host
  stored itself is `Component::deserialize`, an `unsafe fn`: the caller promises the bytes came from a
  compatible `serialize`. The workspace sets `unsafe_code = "forbid"` (ADR-0022).
- Threat bound: code execution as the restactd user already wins (ptrace, `/proc/<pid>/mem`, the
  environment, the configuration); no cache design changes that. The target is a filesystem-level
  attacker who can plant or replace files where the cache lives.

## Decisions

**D1 — wasmtime's cache is off; the host caches compiled components itself.**

- The engine `Config` never calls `Config::cache`, and no wasmtime cache configuration file is read.
- Every component compile goes through one function on the executor's shared context: the deploy-time
  compile, `register_script_runtime` for the runners at boot, and the lazy compile in `pre_for_sha` in
  the parent and in workers. Nothing else calls `Component::from_binary`, and a test pins that.
- wasmtime is built without its `cache` feature (`default-features = false` in every manifest), so its
  cache crate is not in the build. `clippy.toml` `disallowed-methods` bans `Component::from_binary`,
  `new`, `from_file` and `CodeBuilder::compile_component`; the single allowed call is in `compile_cache.rs`.

**D2 — Location.**

- `RESTACT_COMPILE_CACHE_DIR`. Default: `$XDG_CACHE_HOME/restactd` when `XDG_CACHE_HOME` is an absolute
  path, else `$HOME/.cache/restactd`. The value `off` (in any letter case) turns the disk cache off.
  Under `RESTACT_ISOLATION=process` a cache that ends up off for any reason (`off`, neither variable set,
  a refused root or default key) refuses boot ([ADR-0164](0164-compile-child-process-ceiling.md)).
  Outside isolation an explicit `off` logs at info and any other reason prints one warning.
- Layout: `<root>/key` (the default key, D3) and `<root>/v1/<fingerprint prefix>/<component sha256>.cwasm`.
- The parent creates the directories with mode 0700. At boot it requires the root to be a real directory
  (a final symbolic link is refused, not followed) owned by the effective uid with no group or other
  write bit. `v1` and the fingerprint directories must meet the same rule or writes are skipped, with a
  warning once per entry path in the server. Otherwise the disk cache is off (D2's first bullet), which
  outside isolation is not fatal: the cache is an optimization, and a planted bad directory must not be
  able to stop the host.
- The default is not inside `RESTACT_DATA_DIR`. Suites and fresh deployments start new data
  directories, and the cache belongs to a node, not to shared state (each PostgreSQL node keeps its
  own). An operator may point it into the data volume.

**D3 — Key.**

- `RESTACT_COMPILE_CACHE_KEY_FILE` names an operator-provided key, for example a read-only secret mount
  on a different filesystem from the cache. Its bytes are the key, 32 to 4096 of them. A missing or
  unreadable file, or a size outside that range, is a fatal boot error: the operator asked for this
  posture, and quietly falling back to the default key would weaken it. A file readable by group or
  other is used, with a warning.
- Unset, the key is `<root>/key`: 32 bytes from the OS random source, created on first boot as a 0600
  file. It is written to a temporary name and hard-linked into place, so two hosts starting at once
  agree on one key (the loser reads the winner's file). An existing key file that is not a regular file
  owned by the effective uid, mode 0600 or stricter and exactly 32 bytes turns the disk cache off with a
  warning. It is never regenerated in place, since another host sharing the directory may be using it.
- The trade-off. The default key sits beside the cache, so an attacker who can read the restactd user's
  files and write the cache can forge entries. What it does stop: entries planted by anyone who cannot
  read the key, a cache directory copied or restored without its key, the wasmtime configuration-file
  redirection, torn or corrupted writes, and an artifact of one component served for another. An
  operator key kept off that filesystem also stops a whole-directory replacement and any reader of the
  cache's filesystem.
- The server resolves the key once. Under process isolation it gives no worker K or the cache root:
  the request carries a per-boot key K_b instead ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)
  D3). The key is never put in the environment.

**D4 — Entry format and verification.**

- An entry is a magic-and-version header (`RACWCC2`), a 32-byte tag, then the component's census as
  length-prefixed data ([ADR-0168](0168-loaded-component-cache-byte-bound.md)) and the artifact from
  `Component::serialize`.
- The tag is HMAC-SHA256 under the key over: the label `restact-compile-cache-v2`, the engine
  fingerprint (32 bytes), the SHA-256 of the component bytes (32 bytes), and what follows the tag.
  An entry in another format is rejected and recompiles (D5).
  - The fingerprint is a SHA-256 over wasmtime's `Engine::precompile_compatibility_hash()`, a host
    format constant and the dense-image setting. It covers the wasmtime version, the target and every code-generation
    setting
    (fuel, epoch interruption, the disabled proposals, memory tunables). Because it is inside the tag, an
    artifact built under other settings, for example without fuel instrumentation, never verifies,
    whatever wasmtime's own header check decides.
  - The component SHA-256 is computed inside the load function from the exact bytes being compiled. It
    is never taken from a caller, so a valid entry for one component cannot stand in for another.
- Load: read the entry into memory (refusing one larger than 64 MiB), check the
  header, verify the tag in constant time, then deserialize those same in-memory bytes. Never
  `deserialize_file`, never a mapping of the path: the bytes that were checked are the bytes loaded.
- Write: seal the compiled artifact and write it through the locked protocol of
  [ADR-0172](0172-runtime-bound-on-the-disk-compile-cache.md), with its temporary file in `inflight/`.
  Under process isolation only the server writes entries. A skipped write warns once per path in the
  server.

**D5 — A failed check recompiles.**

- An entry that fails any check (header, size, tag, or a deserialize error after a good tag) is never
  loaded. The content-store bytes, which `get_blob` has already checked against their SHA-256, are
  compiled in the compile child ([ADR-0164](0164-compile-child-process-ceiling.md)), the entry is
  overwritten, and one `warn` is logged per entry path per process. Never fatal. Under process
  isolation this happens in the server, on the worker's `artifact` query, and the server sends the
  worker a K_b copy.

**D6 — Bounds.**

- After the bootstrap the server (not a worker) runs a boot pass: it removes fingerprint directories
  other than its own whose newest file is more than 30 days old, then evicts least recently used
  entries of its own directory. Every writer keeps the total under
  `RESTACT_COMPILE_CACHE_MAX_BYTES` (default 2 GiB) while the host runs
  ([ADR-0172](0172-runtime-bound-on-the-disk-compile-cache.md)).

**D7 — Where the `unsafe` lives (amends ADR-0022).**

- The one `unsafe` call, `Component::deserialize`, goes in a new small workspace crate,
  `restact-cwasm` at `host/cwasm/`, not in the host crate. The host crate keeps
  `unsafe_code = "forbid"`.
- The crate's public API is safe: seal a component, open an entry into a `Component`, compute the
  fingerprint. Open reaches the `unsafe` block only after the tag check passes. The crate does no file
  I/O; the host does all file handling.
- The crate copies the workspace lints except `unsafe_code`, which it sets to `deny`, and carries
  one `#[allow(unsafe_code)]` with a `SAFETY:` comment per site. A lint step counts the allows and fails
  on any number but the reviewed two (below), so another
  `unsafe` needs a visible allow and a review.
- The crate's own tests: a tampered artifact, header or tag, a wrong key, a wrong fingerprint and a wrong
  component digest each fail without deserializing; a sealed entry opens.

The holders of K are the server and the per-compile child. The holders of K_b are workers, whose bytes
feed only the process that holds them ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)). The
`SAFETY:` comment of `deserialize_verified` carries the same wording.

**D7, second reviewed `unsafe` site (restactd#1638).**

A worker, the compile child and the boot probe child re-execute the server binary and would inherit every descriptor
the server
held without `FD_CLOEXEC`; Landlock does not revoke an open descriptor, so one would survive confinement (ADR-0177).
The fix
is in this crate:

- `host/cwasm/src/inherited_fds.rs` runs first thing at startup, before the CLI parses anything and before any thread exists
  (`main`, and `run` for an embedder that does not use our `main`). It calls `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`.
  It only marks descriptors close-on-exec and never closes one, so the server's own use of a descriptor is unchanged.
- On `ENOSYS` or `EINVAL` (kernels before 5.9 and 5.11), or `EPERM` (a seccomp profile that denies the syscall), it walks
  `/proc/self/fd` and sets `FD_CLOEXEC` on every descriptor from 3 up. On macOS it walks `/dev/fd` instead; any other
  platform refuses to start. Any other errno from `close_range` is an error.
  Every other errno, and a walk that fails, refuses to start.
- When both methods fail (for example `/proc` is not mounted) the server refuses to start in every executor mode, because
  the compile child runs untrusted modules with or without process isolation.
- No new crate. The `close_fds` crate was rejected: it carries about 50 `unsafe` uses, has had no release since 2021-06-05,
  and would add a dependency to audit that is larger than the few lines it replaces. `libc` is the one new normal
  dependency of `restact-cwasm`.
- The crate now holds two `#[allow(unsafe_code)]` sites, each with a `SAFETY:` comment: `Component::deserialize` in
  `lib.rs` and one `sys` function in `inherited_fds.rs`. The `close_range` syscall and `fcntl(F_GETFD/F_SETFD)` are
  integer-only, so they share that one site.
- `scripts/check-unsafe.sh` counts exactly two allows and two `unsafe` tokens in the crate's source (everything but its
  own `target/`), requires a `SAFETY:` comment in the `//` block directly above each `unsafe`, and still fails on any
  `unsafe` in the host crate. Its compiler count is pinned per file, one site each in `lib.rs` and `inherited_fds.rs`,
  so moving a site is a reviewed change to the guard.
  A third site, or one without a `SAFETY:` comment, fails the guard.

**D8 — Both executor backends and every store.**

- In-process, the parent's executor uses D1 to D5 directly. Under process isolation the server alone
  reads and writes the cache; a worker builds its engine from the same `Config`, so the fingerprint
  matches, and takes its entries from the server ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)).
- Mem, Fs and PostgreSQL stores are unaffected. The cache is keyed by component content, lives on the
  node's local disk, and holds nothing but compiled code.

## Alternatives considered

- **Disable the disk cache.** No `unsafe` and no key, but every worker compiles every component on every
  request, and every boot compiles the runners (102 s against 2.7 s for a debug boot, above).
  A verified cache was chosen instead.
- **A per-boot random key.** The strongest default: only the running process can produce a valid entry.
  But every restart, and every suite's host boot, pays a full compile. It could be added later as an
  opt-in key mode.
- **A digest map held by the parent and passed to workers** (the triage's Option B). The same restart
  cost as a per-boot key; workers cannot add entries; and the parent does not know which components a
  worker's composition will load, so every request would carry every digest.
- **A plain SHA-256 stored next to the artifact.** Catches corruption only. Whoever can write the
  artifact can write its hash, so it does not show the server produced it.
- **Keep wasmtime's cache in a private per-boot directory.** No `unsafe`; removes the configuration
  redirection and pre-planting. But nothing is checked before use, so the MUST is not met, and the
  restart cost matches a per-boot key.- **Relax the workspace lint to `deny` and put the `unsafe` in a host module.**
  A smaller diff, but the
  host crate loses `forbid`, and any later `allow` there compiles.
- **wasmtime's incremental compilation cache (`CacheStore`).** Its values are native code too and need
  the same check, and a hit still runs a compile; it only skips per-function code generation.
- **A reserved name in the ADR-0087 secrets mount for the key.** That mount is the egress credential
  namespace, and a connector record can name an entry in it. A separate file keeps the key out of every
  path a verb or a registrant can reach.

## Consequences

- ADR-0016's known gap closes: the host meets the draft's precompiled-artifact MUST.
- ADR-0022's "zero `unsafe`" becomes "zero `unsafe` in the host crate, and reviewed `unsafe` in `restact-cwasm`" (two
  sites, D7).
- The cache moves from `~/.cache/wasmtime` to `~/.cache/restactd`. The first boot after the upgrade
  compiles everything once. The old directory is left alone for the operator to delete.
- `$HOME/.config/wasmtime/config.toml` does not affect restactd.
- New variables: `RESTACT_COMPILE_CACHE_DIR`, `RESTACT_COMPILE_CACHE_KEY_FILE`,
  `RESTACT_COMPILE_CACHE_MAX_BYTES`.
- Under process isolation the worker's stdin request carries K_b
  ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)). It is internal: parent and worker are the same binary.
- No discovery, schema, WIT or draft change.

## Channel reach

Host-side and channel-neutral. It changes how the host loads its own compiled code, not any request or
response. The HTTP API, the restact-mcp bridge and the plugins see only boot and first-request latency.

## Residual risk

- With the default key, a reader of the restactd user's files who can also write the cache can forge
  entries. `RESTACT_COMPILE_CACHE_KEY_FILE` with a key on another filesystem closes that.
- Code execution as the restactd user defeats any cache design.
- `unsafe` produced by a dependency's `macro_rules!` expansion compiles even under `forbid(unsafe_code)`,
  because rustc does not lint external macro expansions; `scripts/check-unsafe.sh` cannot see it either.
  This applies to the host's `forbid` too.
- `unsafe` code that arrives through a new dependency (`[dependencies]`, target dependencies,
  `[patch]` or `[replace]`) is outside this per-crate guard. Dependency review governs it; the
  supply-chain `cargo deny` job limits where a dependency may come from.
- A sandbox escape in a worker cannot plant entries the server loads, except under `RESTACT_WORKER_CONFINEMENT=off` or `best-effort` on a kernel without Landlock, where the worker can read `<root>/key` ([ADR-0180](0180-workers-hold-no-compile-cache-key.md)).
- The fingerprint relies on wasmtime's compatibility hash covering every setting that matters.
  wasmtime's own header check at deserialize is a second line.

## References

restact#323, restact#183; ADR-0016, ADR-0019, ADR-0022, ADR-0024, ADR-0025, ADR-0087; the draft's
Security Considerations (precompiled artifacts); wasmtime `Engine::precompile_compatibility_hash`,
`Component::serialize`, `Component::deserialize`.
