# Guest SDKs

Libraries for *writing* ACT verbs. A verb is a `wasm32-wasip2` component targeting the
[`rest-act:plugin`](../wit/world.wit) world; the SDK wraps the generated `wit-bindgen` bindings
in an ergonomic API.

- `sdk/rust/` — **tier 1** (Phase 1). Built with `cargo-component`; wraps `invoke`, `host.log`,
  and the gated `compose.invoke`. Ships a `cargo component new` template.
- Tier-2 paths to document: TinyGo, C/C++ (WASI-SDK), and a size-capped JS/Javy option.

> Excluded from the root Cargo workspace (different target + build tool). Build with
> `cargo component build --release`.
