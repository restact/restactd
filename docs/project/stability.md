# Stability and versioning

restactd is pre-1.0. Before upgrading, check compatibility for your compiled verbs and back up your data. See [Status and roadmap](status.md) for the release plan.

## What does not break

### Compiled verbs

The WIT package `rest-act:plugin@0.1.0` freezes at outside adoption: the first release that is not a release candidate (a tag with no `-rc`), or earlier if a maintainer declares it. A public release candidate does not freeze it, and its release notes say the interface may still change. From the freeze on, an existing declaration is never removed or changed. A new capability arrives as an addition in the same package, and the host binds the superset of every world, so a verb compiled against the frozen package keeps linking on a later host. The guarantee runs one way. A verb that imports a newer interface will not link on an older host, so check the feature token first. The rules are on the [WIT interfaces](../reference/wit.md#stability) page.

### Discovery

An optional behaviour is advertised as a token in `service.features`, and a new capability gets a new token. A client checks for the token before it relies on the behaviour, so a host that lacks a feature is never mistaken for one that has it. The tokens are listed in [Feature flags in discovery](../reference/features.md).

## What can change before 1.0

- The HTTP management and admin routes.
- The shape of verb descriptors, except the fields the draft requires: `route`, the verb's `name` and `kind`, `binding`, `callGraph` and `capabilities` where the verb declares them, and `runsAs` when a verb runs as its owner. Other descriptor fields can change.
- The Rust embedding API that [Embed restactd in a Rust app](../building-applications.md) describes.
- Environment variable names and defaults in [Configuration](../configuration.md).
- Metric names, units and labels, as listed for each release in [`metrics.json`](../operate/metrics.json).

The core (the addressing grammar, the function and action methods, the data plane, problem documents and discovery) follows the draft specification and is checked by the [conformance suite](../reference/conformance.md), which lists [what it covers and what it does not](../reference/conformance.md#what-the-suite-covers). Each release's notes record the [protocol revision, WIT digest and conformance version](releasing.md#the-compatibility-baseline) it ships. The draft itself is not an adopted standard and can change.

## Stored data and upgrades

### Filesystem store

The store directory, `<data-dir>/store/`, holds a `format.json` file naming the layout, currently `restact-fsstore/3`. A host refuses to open a store whose stamp names another format or cannot be parsed, and refuses a data directory that holds the older layout's files at its top level. Nothing migrates a data directory between layouts. A store directory with data but no stamp is adopted and stamped on first open.

### PostgreSQL

The schema migrations are embedded in the binary and run at boot, once, under a database lock, so several nodes can start together. They only move forward: there are no down migrations.

### Downgrades

Downgrades are not supported. Take a backup before you upgrade (see [Storage and scaling](../operate/storage.md#backup-and-restore)), and restore it if you need to go back to an older release.

## Which releases get fixes

Before 1.0, only the latest release gets fixes. Report a vulnerability as [SECURITY.md](../../SECURITY.md) describes.
