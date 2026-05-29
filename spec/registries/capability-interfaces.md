# REST/ACT Capability Interfaces registry

A *capability interface* is a host interface a verb's WebAssembly component may import. A verb has
**no ambient authority**: any interface it does not import is unreachable (draft §Capability Model,
[ADR-0009](../decisions/0009-layered-capability-interfaces.md)). This registry names the standard
interfaces; on upload a server MUST reject a component importing an interface it does not permit
(`403`, `restact_code=disallowed-import`).

- Registration policy: **Specification Required** (see [`README.md`](README.md)).
- Identifiers are WIT interface ids of the form `namespace:package/interface` with an OPTIONAL
  `@major.minor.patch` version suffix.
- The interfaces in the frozen [`../../wit/world.wit`](../../wit/world.wit) (`rest-act:plugin@0.1.0`)
  are the normative source for the v1 entries below; the `x-restact-verb.capabilities.interfaces`
  field references this registry.

## Registered interfaces (v1)

| Interface | World | Authority granted | Status | Reference |
|---|---|---|---|---|
| `rest-act:plugin/host` | `plugin`, `plugin-compose` | Structured logging (`log`) only. The minimal ambient capability granted to every verb. | provisional | `wit/world.wit`; draft §Capability Model |
| `rest-act:plugin/compose` | `plugin-compose` | Invoke another verb (`invoke`). **Gated**: linked only for components targeting `plugin-compose`, and enforced at runtime against the declared call graph, shared budget, depth/fan-out/cycle bounds, and authority attenuation (draft §Composition). | provisional | `wit/world.wit`; draft §Composition |
| `rest-act:plugin/types` | both | No functions; shared type definitions (`payload`, `invocation-error`, `log-level`). Not authority-granting. | provisional | `wit/world.wit` |

## Reserved / planned

The following interfaces are reserved for later versions and are added here as separate,
individually-gated interfaces so that a verb's imported set remains an exact, auditable capability
manifest. They are **not** part of `rest-act:plugin@0.1.0`.

| Interface (planned) | Intended authority | Status |
|---|---|---|
| `rest-act:plugin/world` (or `object`) | Object-graph access: read/write the bound object's data, traverse ancestors, list children — environment-grade use. | reserved |
| `rest-act:plugin/event` | Read the visitor/event payload for triggered invocations; publish events to a topic. | reserved |
| `rest-act:plugin/kv` | Scoped key-value storage. | reserved |
| `rest-act:plugin/egress` | Allow-listed outbound HTTP. | reserved |

> Implementation note: the reference host's upload allow-list (`ALLOWED_IMPORT_PREFIXES` in
> `host/src/wasm_exec.rs`) permits `rest-act:plugin/` plus the authority-free WASI interfaces Rust's
> std pulls in (linked but populated empty). Authority-granting WASI interfaces (`wasi:sockets`,
> `wasi:http`, real `wasi:filesystem`) are absent, so a component importing them is rejected.
