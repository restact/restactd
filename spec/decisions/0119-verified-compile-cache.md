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

**Amended by [ADR-0164](0164-compile-child-process-ceiling.md) (2026-11-11):** D4's per-entry cap is 64 MiB, the fingerprint includes the dense-image setting, D5's recompile runs in the compile child and never in the host process, and process isolation with the cache off refuses to start.

**Amended by [ADR-0172](0172-runtime-bound-on-the-disk-compile-cache.md) (2026-11-12):** D4's write goes through a locked protocol with its temporary file in `inflight/`, and a skipped write warns once per path in the server rather than logging at debug; D6's boot sweep becomes a boot pass that runs after the bootstrap and every writer keeps the bound while the host runs; D8's workers also delete entries and temporary files; and the residual bullet on growth between boots no longer holds.

**Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md) (2026-11-18):** under process isolation D3's key goes to the server only, workers receive a per-boot key K_b and never K or the root; D4's entries are written only by the server; D5's recompile runs in the server on a worker's ask; D7's trust note names K holders and K_b holders; D8's cache is read and written by the server alone; and the residual bullet on a worker planting entries closes except under `RESTACT_WORKER_CONFINEMENT=off` or without Landlock.

**Amended 2026-11-18 (restactd#1638):** D7 allows a second reviewed `unsafe` site in `restact-cwasm`, the syscall wrapper that marks inherited descriptors close-on-exec at startup (see the D7 amendment below).

Driven by restact#323. D7 amends ADR-0022's zero-`unsafe` invariant, a change accepted on
2026-10-17. It closes the known gap ADR-0016 records about wasmtime's cache.

**Amended by [ADR-0168](0168-loaded-component-cache-byte-bound.md) (2026-11-17):** D4's entry carries the component's census as length-prefixed data behind a new header (`RACWCC2`), under the tag, and the label is `restact-compile-cache-v2`; an entry in the old format is a rejected entry and recompiles (D5). `deserialize_verified` is unchanged.

## Context

- A process-isolation worker (ADR-0019) is a fresh process. Without a disk cache it compiles every
  component it loads, the JavaScript runner (about 1 MB) and the Python runner (about 3.8 MB) included,
  on every request. Measured on 2026-10-17 on the development box (debug build, machine shared with
  other builds, one sample each): boot to `/healthz` took 102 s with an empty cache and 2.7 s with a
  warm one. The black-box suites boot dozens of hosts, each in a fresh data directory, and depend on
  that cross-boot reuse.
- Today `wasmtime::Cache::from_file(None)` reads `$HOME/.config/wasmtime/config.toml` (which can
  redirect the cache directory) and stores artifacts under `~/.cache/wasmtime`, named by a hash of the
  compile inputs. On a hit wasmtime loads the stored native code without checking it. Whoever can write
  either path runs native code inside restactd: the same Unix user, a shared or NFS home, a mounted or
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
  Whenever it ends up off (neither variable set, a refused root or default key, or an explicit `off`
  under isolation), boot prints exactly one warning, and under `RESTACT_ISOLATION=process` it adds that
  every worker compiles. Outside isolation an explicit `off` logs at info.
- Layout: `<root>/key` (the default key, D3) and `<root>/v1/<fingerprint prefix>/<component sha256>.cwasm`.
- The parent creates the directories with mode 0700. At boot it requires the root to be a real directory
  (a final symbolic link is refused, not followed) owned by the effective uid with no group or other
  write bit. `v1` and the fingerprint directories must meet the same rule or writes are skipped, with a
  warning once per entry path in each process (each isolation worker warns for itself). Otherwise the disk cache is off, with a
  warning. This is not fatal: the cache is an optimization, and a planted bad directory must not be able
  to stop the host.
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
- The parent resolves the key once and gives it, with the cache root, to each worker in the request it
  writes to the worker's stdin. It is never put in the environment, and the worker never reads the key
  file, so a worker cannot diverge from the checks the parent made.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation the parent no longer gives a worker K or the cache root; the request carries the per-boot key K_b instead (D3 there).

**D4 — Entry format and verification.**

- An entry is a magic-and-version header, a 32-byte tag, then the artifact from `Component::serialize`.
- The tag is HMAC-SHA256 under the key over: the label `restact-compile-cache-v1`, the engine
  fingerprint (32 bytes), the SHA-256 of the component bytes (32 bytes), and the artifact.
  - The fingerprint is a SHA-256 over wasmtime's `Engine::precompile_compatibility_hash()` and a host
    format constant. It covers the wasmtime version, the target and every code-generation setting
    (fuel, epoch interruption, the disabled proposals, memory tunables). Because it is inside the tag, an
    artifact built under other settings, for example without fuel instrumentation, never verifies,
    whatever wasmtime's own header check decides.
  - The component SHA-256 is computed inside the load function from the exact bytes being compiled. It
    is never taken from a caller, so a valid entry for one component cannot stand in for another.
- Load: read the entry into memory (refusing one larger than 16 times the module size cap), check the
  header, verify the tag in constant time, then deserialize those same in-memory bytes. Never
  `deserialize_file`, never a mapping of the path: the bytes that were checked are the bytes loaded.
- Write: compile with `Component::from_binary`, `serialize`, seal, write a temporary 0600 file with a
  unique name in the entry's directory, and rename it over the final name. The parent and workers both
  write, since a worker is the same binary holding the same key. A failed write is logged at debug
  level and otherwise ignored.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation only the server writes entries; a worker never does.

**D5 — A failed check recompiles.**

- An entry that fails any check (header, size, tag, or a deserialize error after a good tag) is never
  loaded. The host compiles from the content-store bytes, which `get_blob` has already checked against
  their SHA-256, overwrites the entry, and logs one `warn` per entry path per process. Never fatal.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation a failed check recompiles in the server, on the worker's `artifact` query, and the server sends the worker a K_b copy.

**D6 — Bounds.**

- At boot the server process (not a worker) sweeps the cache. It removes fingerprint directories other
  than its own whose newest entry is more than 30 days old. Then, if the current fingerprint's entries
  exceed `RESTACT_COMPILE_CACHE_MAX_BYTES` (default 2 GiB), it deletes the oldest-modified entries until
  the total is under three quarters of the cap. Between boots the cache grows by one entry per distinct
  component compiled.

**D7 — Where the `unsafe` lives (amends ADR-0022).**

- The one `unsafe` call, `Component::deserialize`, goes in a new small workspace crate,
  `restact-cwasm` at `host/cwasm/`, not in the host crate. The host crate keeps
  `unsafe_code = "forbid"`.
- The crate's public API is safe: seal a component, open an entry into a `Component`, compute the
  fingerprint. Open reaches the `unsafe` block only after the tag check passes. The crate does no file
  I/O; the host does all file handling.
- The crate copies the workspace lints except `unsafe_code`, which it sets to `deny`, and carries
  one `#[allow(unsafe_code)]` with a `SAFETY:` comment per site. A lint step counts the allows and fails
  on any number but the reviewed one (one when this was decided, two since the amendment below), so another
  `unsafe` needs a visible allow and a review.
- The crate's own tests: a tampered artifact, header or tag, a wrong key, a wrong fingerprint and a wrong
  component digest each fail without deserializing; a sealed entry opens.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* the holders of K are the server and the per-compile child; the holders of K_b are workers, whose bytes feed only the process that holds them. The `SAFETY:` comment of `deserialize_verified` carries the same wording.

**D7 amendment (2026-11-18, restactd#1638): a second reviewed `unsafe` site.**

A worker, the compile child and the boot probe child re-execute the server binary and inherited every descriptor the server
held without `FD_CLOEXEC`; Landlock does not revoke an open descriptor, so one survived confinement (ADR-0177). A maintainer
ruled on 2026-11-18 that the fix is option 1, in this crate:

- `host/cwasm/src/inherited_fds.rs` runs first thing at startup, before the CLI parses anything and before any thread exists
  (`main`, and `run` for an embedder that does not use our `main`). It calls `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`.
  It only marks descriptors close-on-exec and never closes one, so the server's own use of a descriptor is unchanged.
- On `ENOSYS` or `EINVAL` (kernels before 5.9 and 5.11), or `EPERM` (a seccomp profile that denies the syscall), it walks
  `/proc/self/fd` and sets `FD_CLOEXEC` on every descriptor from 3 up. On macOS it walks `/dev/fd` instead; any other
  platform refuses to start. Any other errno from `close_range` is an error.
  The `EPERM` fallback goes beyond the ruling above, which names only `ENOSYS` and `EINVAL`. Ruling (Christopher Byrd,
  2026-11-18): approved. Every other errno, and a walk that fails, still refuses to start.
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

- In-process, the parent's executor uses D1 to D5 directly. Under process isolation the worker builds
  its engine from the same `Config` (so the same fingerprint), takes root and key from the parent, and
  reads and writes the same cache.
- Mem, Fs and PostgreSQL stores are unaffected. The cache is keyed by component content, lives on the
  node's local disk, and holds nothing but compiled code.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation the server alone reads and writes the cache; a worker builds its engine from the same `Config`, so the fingerprint matches, and takes its entries from the server.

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
  restart cost matches a per-boot key. This is the fallback if the ADR-0022 amendment is declined.
- **Relax the workspace lint to `deny` and put the `unsafe` in a host module.** A smaller diff, but the
  host crate loses `forbid`, and any later `allow` there compiles.
- **wasmtime's incremental compilation cache (`CacheStore`).** Its values are native code too and need
  the same check, and a hit still runs a compile; it only skips per-function code generation.
- **A reserved name in the ADR-0087 secrets mount for the key.** That mount is the egress credential
  namespace, and a connector record can name an entry in it. A separate file keeps the key out of every
  path a verb or a registrant can reach.

## Consequences

- ADR-0016's known gap closes: the host meets the draft's precompiled-artifact MUST.
- ADR-0022's "zero `unsafe`" becomes "zero `unsafe` in the host crate, and reviewed `unsafe` in `restact-cwasm`" (one
  call at first; two sites since the D7 amendment of 2026-11-18).
- The cache moves from `~/.cache/wasmtime` to `~/.cache/restactd`. The first boot after the upgrade
  compiles everything once. The old directory is left alone for the operator to delete.
- `$HOME/.config/wasmtime/config.toml` no longer affects restactd.
- New variables: `RESTACT_COMPILE_CACHE_DIR`, `RESTACT_COMPILE_CACHE_KEY_FILE`,
  `RESTACT_COMPILE_CACHE_MAX_BYTES`.
- The worker's stdin request gains the cache root and key. It is internal: parent and worker are the
  same binary.
- On acceptance, ADR-0016's known-gap bullet and ADR-0022's lint bullet are rewritten to point here.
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
- Between boots, growth is bounded only by the distinct components compiled, which tracks deployed
  blobs; there is no storage quota yet (restact#183).
- The fingerprint relies on wasmtime's compatibility hash covering every setting that matters.
  wasmtime's own header check at deserialize is a second line.

## References

restact#323, restact#183; ADR-0016, ADR-0019, ADR-0022, ADR-0024, ADR-0025, ADR-0087; the draft's
Security Considerations (precompiled artifacts); wasmtime `Engine::precompile_compatibility_hash`,
`Component::serialize`, `Component::deserialize`.
