# restact-cwasm

An internal crate of [restactd](https://crates.io/crates/restactd), the REST:ACT reference host. It
stores Wasmtime's compiled components on disk as sealed entries: each entry is HMAC-verified before
it is deserialized, so a tampered or foreign file is refused instead of run (ADR-0119). It also marks the
inherited descriptors close-on-exec at startup (restactd#1638). The
reviewed `unsafe` sites in the workspace (two) live here.

It is published only because restactd depends on it, at the exact same version. Its API is not
stable and is not meant for use outside restactd.

Source and design notes: <https://github.com/stackumi/restactd>.
