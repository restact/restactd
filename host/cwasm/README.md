# restact-cwasm

[restactd](https://crates.io/crates/restactd), the REST:ACT reference host, uses this internal crate
to cache compiled Wasmtime components on disk. Before deserializing a cache entry, the crate verifies
its HMAC. This check rejects tampered or foreign files before they can run (ADR-0119).

At startup the crate also marks inherited file descriptors as close-on-exec. These two tasks account
for both reviewed `unsafe` sites in the workspace.

We publish the crate because restactd depends on the exact same version. Its API is unstable
and intended only for restactd.

Source and design notes: <https://github.com/restact/restactd>.
