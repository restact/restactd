# OpenAPI `x-restact` extension

The `x-restact-*` OpenAPI 3.1 extension for describing ACT verbs (Phase 3). Planned artifacts:

- A published **JSON Schema** for the extension, served at a stable URL.
- **Operation-level** `x-restact-verb`:
  `{ name, kind: action|function, binding: entity|collection|unbound, idempotent,
  async: required|optional|unsupported, capabilities: { maxDurationSeconds, maxInputBytes,
  maxOutputBytes, networkAccess: none|outbound|full, sideEffects[] } }`.
- **`components.x-restact-verbs`** — reusable verb definitions.
- **`info.x-restact`** — service-wide config (`asyncStatusPath`, `defaultCapabilities`,
  discovery URI).
- An async response schema (`callId`, `statusUrl`, `estimatedDurationSeconds`).
- Annotated example OpenAPI documents.

Designed to align field-for-field with the WIT contract and the Internet-Draft.
