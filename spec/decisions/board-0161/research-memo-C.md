# Research memo C: clients, standards and performance (ADR-0161 board)

Researcher (non-voting), 2026-11-10. This memo answers section C of `research-questions.md` (C1 to C5). It takes no
position on any motion.

**How to read it.** Each section restates the question, then gives the direct answer, the evidence and a confidence
level. Section headings below mark three kinds of evidence:

- **Measured** means I ran it on odyssey on 2026-11-10.
- **Source** means I read a project's code.
- **Doc** means vendor or standards documentation.
- Anything else is labelled as a report, a vendor claim or an inference.

Local measurements are labelled **odyssey**: an AMD Ryzen 7 5800X (Zen 3, 8c/16t, SHA-NI present), kernel
7.2.15-1-omarchy. That is not the 4c/8t Intel class the CI hosts use. Method notes and the two places I departed
from the brief are at the end.

---

## C1. What reaches the model

> In current Claude Code, Claude Desktop, Cursor, Codex CLI and VS Code Copilot agent mode, which parts of a
> `CallToolResult` reach the model: `content`, `structuredContent` or `_meta`? When both `content` and
> `structuredContent` are present, which one does it see?

### Direct answer

| Client (version checked) | Both present: model sees | Only `content` | Only `structuredContent` | `_meta` to model | Basis |
|---|---|---|---|---|---|
| Claude Code 2.1.322 (latest on npm, 2026-11-10) | A rendering of `structuredContent`, plus any non-text `content` items. Text items are dropped. | `content` | `structuredContent` rendering | No | Source (shipped bundle) |
| Claude Code, error result (`isError: true`) | The joined `content` text only. `structuredContent` is dropped. | `content` text | "Unknown error" fallback | No | Source; open issue |
| Claude Desktop / claude.ai | Undocumented. One user reports Desktop 4.4 sends `structuredContent` in place of `content`, where 3.6 sent `content`. | `content` | Reported to vary | Not documented | Reports, plus one Anthropic engineer's personal comment |
| Cursor (3.14.7, per the reports) | `content` only | `content` | Empty result reaches the model | Not documented | Forum reports |
| Codex CLI (rust-v0.167.0 of 2026-11-06, and main) | `JSON.stringify`-equivalent of `structuredContent`. `content` is dropped entirely. | `content` | `structuredContent` JSON | No | Source |
| VS Code Copilot agent mode (vscode main `cad887fdb1`, 2026-11-10) | `JSON.stringify(structuredContent)`. Text items are dropped; non-text items are kept per audience. | `content` (items whose audience includes assistant) | `structuredContent` JSON | No | Source |

**`_meta`.** In the three clients whose code I read (Claude Code, Codex, VS Code), the result-level `_meta` never
enters model context. For Cursor and Claude Desktop the behaviour is undocumented. No evidence found says either one
forwards it.

**The one shape all five pass on.** A text item in `content` with no `structuredContent` alongside it reaches the
model in all five clients, Cursor included. Once `structuredContent` is present, Claude Code, Codex and VS Code drop
the `content` text. Cursor keeps only the `content` text.

### Evidence

**The MCP spec leaves this open.**
- The 2025-06-18 Tools page, "Structured Content": structured results are "returned as a JSON object in the
  `structuredContent` field… For backwards compatibility, a tool that returns structured content SHOULD also return
  the serialized JSON in a TextContent block."
  <https://modelcontextprotocol.io/specification/2025-06-18/server/tools>
- 2026-07-28, the current revision: `structuredContent` "can be any JSON value (object, array, string, number,
  boolean, or null)". It keeps the same SHOULD and adds output-schema rules ("Servers MUST provide structured results
  that conform… Clients SHOULD validate").
  <https://modelcontextprotocol.io/specification/2026-07-28/server/tools>
- On errors: "Clients SHOULD provide tool execution errors to language models to enable self-correction."
- Neither revision says which field a client forwards to the model.
- The `_meta` general section (2026-07-28) says only that it is used "to allow clients and servers to attach
  additional metadata to their interactions". It says nothing about model visibility.
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/index>
- SEP-2200, "Clarify tool result content visibility", was opened 2026-02-03 and closed unmerged 2026-05-25.
  <https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2200>

**Codex** (source).
- `codex-rs/protocol/src/models.rs:2549-2566` on main, fetched 2026-11-10; the same logic is at `:2496` in
  rust-v0.167.0.
- If `structured_content` is non-null, the function-call output body is `serde_json::to_string(structured_content)`
  and the function returns at once. Otherwise the `content` items are converted.
- `success` comes from `isError`.
- Only per-item Codex keys inside content items are read: encrypted content and image detail. The result-level
  `_meta` is not used.
- The behaviour is a known complaint. openai/codex#10334, "Codex drops MCP tool `content[]` blocks when
  `structuredContent` is present", is OPEN (created 2026-02-01).
  <https://github.com/openai/codex/issues/10334>

**VS Code / Copilot agent mode** (source: `src/vs/workbench/contrib/mcp/common/mcpLanguageModelToolContribution.ts`,
vscode main `cad887fdb1`, 2026-11-10).
- `isForModel = !audience || audience.includes(Assistant)` (:328).
- Text items go to the model only `if (isForModel && !callResult.structuredContent)` (:333). The code comment says
  structured content "represents the result of the tool call, so take that in place of any textual description".
- When `structuredContent` is truthy, `JSON.stringify(callResult.structuredContent)` is pushed with audience
  `[Assistant]` (:389-391).
- Image and audio items are kept per audience.
- Raw output for MCP App UI goes elsewhere (:393ff); `_meta` is not forwarded to the model.
- An independent survey reports the same: olaservo, "Structured Content vs Content: What MCP clients actually do",
  last updated 2026-06-04, <https://github.com/olaservo/mcp-sep-2200-research>. It classes VS Code and Codex as
  "structuredContent first" and notes that a separate VS Code agentHost/Claude path forwards both fields. Across the
  19 open-source clients it surveyed, 10 are content-only, 4 structured-first, 4 forward both and 1 falls back.

**Claude Code 2.1.322** (source: the minified bundle in the shipped binary,
`~/.local/share/mise/installs/claude/2.1.322/claude`).
- **Converter `_s`** (byte offset ~327735000). With `structuredContent` present, it first calls `jlr`.
  - `jlr` returns the `content` array only when `Xe()` is true: `Ym() && rn("tengu_eventual_noodle", false) === true`.
    That is a remote feature gate that defaults to false.
  - When the gate is on and all text is blank, it logs `mcp_content_over_structured` and falls back.
- **Otherwise** the model gets `QGe(structuredContent)` or its JSON serialization, plus any non-text `content` items
  in front. Text items are dropped.
- **Without `structuredContent`**, the `content` array is converted.
- **`_meta`, `structuredContent` and `resourceLinks`** are returned beside the model content as `mcpMeta` (caller at
  ~327747445). They stay in the transcript record, not in model content.
- **A caller flag `resultNotForModel`** returns the raw `content` array (~327735888). That path is not the model path.
- **Error path** (`Ps`/`$d`, ~327743594 and ~328061004). If `isError`, it throws with the joined `content` text, or
  resource-link lines, or "Unknown error". `_meta` is attached to the error object and `structuredContent` is not
  used.
  - anthropics/claude-code#86032, "MCP error results drop structuredContent, leaving the model with an unactionable
    string", is OPEN (2026-08-12). <https://github.com/anthropics/claude-code/issues/86032>
- **Changelog.** 2.0.21 "Support MCP `structuredContent` field in tool responses"; 2.1.128 "Fixed MCP tool results
  dropping images when the server returns both structured content and content blocks".
  <https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md>
- **Caveat.** This is reverse-reading a closed-source bundle. The gate is server-controlled, so the behaviour can
  change without a release.

**Claude Desktop / claude.ai** (no official documentation found).
- anthropics/claude-ai-mcp#1201 (2026-10-29, open) reports that Desktop 4.4 replaced `content` with
  `structuredContent` for the model, while 3.6 sent `content`. <https://github.com/anthropics/claude-ai-mcp/issues/1201>
- On that thread, Olivier Chafik (GitHub @ochafik; profile company @anthropics; he writes "views expressed are my
  own") said on 2026-11-04: "Claude Code has historically only passed structuredContent back to the model, while
  claude.ai was passing content (and only structuredContent if content was empty). The two are converging and the
  semantics are in between atm."
  - On 2026-10-30 and 2026-11-04 he recommended `_meta` as "the spec-unambiguous way to pass data to the app w/o
    passing it to the model."
  - This is a personal comment, not documentation.
- anthropics/claude-ai-mcp#563 (2026-07-06, open) reports local stdio `structuredContent` lost.
- **Confidence: low.** The behaviour is in flux and undocumented.

**Cursor** (forum reports; no documentation found).
- Forum topic 167346 (Jim Beno, 2026-08-03, Cursor 3.14.7) reports that with both fields present only `content`
  reaches the model, and a structured-only result reaches it as empty. <https://forum.cursor.com/t/167346>
- A reply in that thread from "Mohit" (mohitjain, 2026-08-04), written as Cursor's answer, though the page states no role:
  "today Cursor effectively uses the text `content` channel for the model", and "Cursor can show the JSON in the tool
  card but still deliver an empty result to the model."
- Topic 156072 (2026-03-27): the user deanrie first said `structuredContent` is sent (03-28), then retracted it on
  03-29: "Looks like my earlier reply was too optimistic". <https://forum.cursor.com/t/156072>
- I could not verify the current Cursor release. **Confidence: medium-low.**

### Confidence
- High for Codex and VS Code (read at a pinned commit).
- High for Claude Code as shipped today, with the remote-gate caveat.
- Low for Claude Desktop.
- Medium-low for Cursor.
- High that the spec is silent.

---

## C2. Handler return shapes

> Which shapes do AWS Lambda proxy integration, Netlify Functions, Vercel Functions and Cloudflare Workers teach:
> `statusCode` or `status`, a string body or an object body?

### Direct answer

| Platform (current docs) | Status key | Body | What happens on the wrong shape |
|---|---|---|---|
| AWS API Gateway REST, Lambda proxy (payload 1.0) | `statusCode` | String; objects must be `JSON.stringify`'d | Any other format: **502 Bad Gateway** |
| AWS HTTP API (payload 2.0) and Lambda function URLs | `statusCode` | String | No `statusCode` but valid JSON: **200**, `application/json`, body = the whole returned value |
| Netlify Functions, current API | Web `Response`: `new Response(body, { status })` | `BodyInit` (string, bytes, stream) or `Response.json(obj)` | Not stated in the docs. Platform rules are in the next table. |
| Netlify Functions, Lambda compatibility (deprecated) | `statusCode` | String | As AWS |
| Vercel Functions, Node (current) | Web `Response`, `status` in init | As Fetch | As Fetch |
| Vercel, legacy Node helpers | `res.status(code)` | `res.send(string \| object \| Buffer)`, `res.json(obj)` | n/a |
| Vercel, Python | ASGI/WSGI frameworks, or `BaseHTTPRequestHandler.send_response(200)` | Framework-dependent (FastAPI returns a dict) | n/a |
| Cloudflare Workers (JS and Python) | Web `Response`, `status` in init | As Fetch | A non-`Response` return is a runtime **TypeError** |

No platform teaches returning a plain `{status, headers, body}` object. The `statusCode` + string-body shape is
taught by AWS and by Netlify's deprecated compatibility mode. The word `status` appears only as a member of the
Fetch `Response` init dictionary, in the second argument, with the body passed first.

**What happens in Fetch itself.** Measured in Node 24.22.1 (undici's Fetch implementation; I did not test workerd,
Deno or Bun):

| Call | Result |
|---|---|
| `new Response("x", { statusCode: 404 })` | Status **200**. The unknown init member is ignored silently. |
| `new Response({ a: 1 })` | Body `"[object Object]"`, `text/plain;charset=UTF-8` |
| `Response.json({ a: 1 }, { status: 201 })` | `201`, `application/json`, `{"a":1}` |
| `new Response("x", { status: 600 })` | `RangeError` |
| `new Response("x", { status: 199 })` | `RangeError` |

### Evidence

**AWS.**
- API Gateway REST proxy: the function must return
  `{isBase64Encoded, statusCode, headers, multiValueHeaders, body: "..."}`. "If the function output is of a
  different format, API Gateway returns a 502 Bad Gateway error response." Example: `{"statusCode": 200, "body":
  "results"}`.
  <https://docs.aws.amazon.com/apigateway/latest/developerguide/set-up-lambda-proxy-integrations.html>
- re:Post says the body must be a string and to use `JSON.stringify`.
  <https://repost.aws/knowledge-center/malformed-502-api-gateway>
- HTTP API payload 2.0: if the function returns valid JSON without a `statusCode`, API Gateway assumes
  `isBase64Encoded: false`, `statusCode: 200`, `content-type: application/json`, and the body is the function's
  response.
  <https://docs.aws.amazon.com/apigateway/latest/developerguide/http-api-develop-integrations-lambda.html>
- Function URLs follow the same rule ("valid statusCode are within the range of 100 to 599"). Example:
  `statusCode: 201, body: JSON.stringify(...)`. <https://docs.aws.amazon.com/lambda/latest/dg/urls-invocation.html>
- **Inference from the 2.0 rule:** a returned `{status: 404, body: "x"}` would be sent as a 200 whose body is
  `{"status":404,"body":"x"}`.
- The Lambda Python handler page's example returns `{"statusCode": 200, "message": ...}`.

**Netlify.**
- The current API's default export takes a web `Request` and `Context` "and returns a web platform Response".
  Example: `return new Response("Hello, world!")`. Last updated Oct 22, 2026.
  <https://docs.netlify.com/build/functions/get-started/>
- The Lambda compatibility page (Jun 9, 2026) uses `statusCode: 200, body: JSON.stringify({...})`.
  <https://docs.netlify.com/build/functions/lambda-compatibility/>
  - "Lambda compatibility mode is deprecated. As of July 1, 2027, deploys containing functions in this mode will no
    longer be accepted."

**Vercel.**
- Node runtime (last updated 2026-08-11): `export default { fetch(request) { return new Response(...) } }` or
  `export function GET(request)`, and `Response.json(...)`. The legacy `(req, res)` helpers are `res.status()`,
  `res.send()` (string, object or Buffer), `res.json()` and `res.redirect()`.
  <https://vercel.com/docs/functions/runtimes/node-js>
- Python runtime (2026-08-12): ASGI/WSGI apps, or a `class handler(BaseHTTPRequestHandler)` calling
  `self.send_response(200)`. <https://vercel.com/docs/functions/runtimes/python>

**Cloudflare.**
- "To respond to the request with a response, return a Response object"; example
  `return new Response('Hello World!')` (Apr 23, 2026).
  <https://developers.cloudflare.com/workers/runtime-apis/handlers/fetch/>
- Returning a string gives "TypeError: Incorrect type for Promise: the Promise did not resolve to 'Response'".
  <https://github.com/cloudflare/workers-sdk/issues/4512>
- Python Workers: `from workers import WorkerEntrypoint, Response`; `return Response("Hello World!")`.
  <https://developers.cloudflare.com/workers/languages/python/>

**Fetch Standard** (Last Updated 19 October 2026).
- "If init["status"] is not in the range 200 to 599, inclusive, then throw a RangeError."
- `Response.json(data, init)` serializes `data` as JSON.
- `Response.redirect(url, status)` parses `url` and sets the serialized URL as `Location`. It accepts only 301, 302,
  303, 307 or 308. <https://fetch.spec.whatwg.org/#response-class>

### Confidence
High: every row is the platform's own current documentation, and the Node behaviour was measured. Which shape models
reproduce most often is not measured here. That is a question about training data, and I found no study of it.

---

## C3. WHATWG `Location` bytes

> For values matching the draft's form-1 `Location` grammar, exactly which bytes does the `url` crate 2.x
> serialization change, against base `https://origin.invalid`? For example `'` in the query, `%2e` and `%2E`
> segments, and the case of percent-encodings.

### Direct answer

I tested `url` 2.5.8, the version Cargo.lock pins on main, 975-t18 and fix-975. I took
`base.join(value)` and the slice from `Position::BeforePath` onward, which is D11's "path, query and fragment of the
resolved URL". For form-1 values it changes bytes in exactly two ways.

1. **Dot segments are removed** (RFC 3986 §5.2.4-like, per WHATWG path state).
   - Literal `.` and `..` segments are removed.
   - The percent-encoded forms are removed in any case: `%2e`, `%2E`, `.%2e`, `%2e.`, `%2e%2e`, `%2E%2e` and so on.
   - A trailing dot segment leaves a trailing `/`.
   - `..` above the root is dropped.
2. **`'` (0x27) in the query becomes `%27`.** This is the WHATWG special-query percent-encode set for `https`.
   - `'` in the path or the fragment is unchanged.

**Nothing else changes.** Percent-escape case is kept (`%7e` stays `%7e`, `%C3%A9` stays `%C3%A9`). No escape is
decoded (`%41%42` stays). Empty `?` and `#` are kept, and so are `%2e` bytes inside the query.

There is a structural reason the list is this short. The form-1 grammar (RFC 3986 `path-absolute` / `query` /
`fragment`) admits no character that the WHATWG path, query or fragment percent-encode sets touch (C0 controls,
space, `"`, `#`, `<`, `>`, `` ` ``, `^`, `{`, `}`), except `'` in the special-query set. No authority is present, so
no IDNA or host serialization runs.

**Measured byte examples** (the hex is exact program output):

| Verb's value | Serialized | Bytes in → out |
|---|---|---|
| `/a?q='x'` | `/a?q=%27x%27` | `2f 61 3f 71 3d 27 78 27` → `2f 61 3f 71 3d 25 32 37 78 25 32 37` |
| `/a/%2e%2e/b` | `/b` | `2f 61 2f 25 32 65 25 32 65 2f 62` → `2f 62` |
| `/a/%2E/b` | `/a/b` | `2f 61 2f 25 32 45 2f 62` → `2f 61 2f 62` |
| `/a/b/%2e%2e?x#y` | `/a/?x#y` | → `2f 61 2f 3f 78 23 79` |
| `/a/b/.` | `/a/b/` | `2f 61 2f 62 2f 2e` → `2f 61 2f 62 2f` |
| `/..` | `/` | `2f 2e 2e` → `2f` |
| `/%7e`, `/caf%c3%a9`, `/a#f'g`, `/a?%2e%2E`, `/a.b/.c/..d/...` | unchanged | — |

**Finding outside the question: the serialization can produce a network-path reference.** Several values pass every
form-1 text rule (the second character is not `/`, and there is no `\` and no `%2F`/`%5C`) and pass the origin
check, yet serialize to a path that begins `//`:

- `/..//evil.example`
- `/.//evil.example`
- `/%2e//evil.example`
- `/%2e%2e//evil.example`
- `/a/..//evil.example`
- `/a/%2E%2E//evil.example`
- `/a/b/../..//evil.example/x?y#z`

The slice D11 sends is then `//evil.example…`, bytes `2f 2f 65 76 69 6c …`. Sent as `Location`, that resolves
against `https://h.example` to `https://evil.example/` in the `url` crate and in Node 24's WHATWG `URL`. The verb's
original text stays same-origin in all three parsers I tried:

| Parser | `/..//evil.example` resolves to |
|---|---|
| `url` crate | `https://h.example//evil.example` |
| Node `URL` (WHATWG) | `https://h.example//evil.example` |
| Python 3.14 `urljoin` (RFC 3986 style) | `https://h.example/evil.example` |

WHATWG's serializer has a guard for exactly this collapse: "append U+002F (/) followed by U+002E (.)" when the path
starts with an empty segment. It applies only when the URL's host is null, and it guards the full serialization, not
a path slice. <https://url.spec.whatwg.org/#concept-url-serializer>

**Fuzz** (2,000,000 random valid form-1 values, base `https://origin.invalid`, checked against a two-rule model:
dot-segment removal plus `'` → `%27` in the query):

| Measure | Count |
|---|---|
| Values changed | 123,345 |
| Lost the origin | 0 |
| Serialized output starting with `//` | 1,982 |
| Model misses | 6 |

All six misses are the `url` crate's drive-letter deviation. It will not pop a segment that looks like a Windows
drive letter in any scheme: `/Z:/..` → `/Z:/`, where WHATWG gives `/` (WHATWG applies that exception only to
`file:` URLs with a one-segment path). Source: `url-2.5.8/src/parser.rs:1383-1393`
(`last_slash_can_be_removed`). Known upstream as servo/rust-url#1113, "Path shortening is implemented incorrectly"
(OPEN, 2026-04-15). <https://github.com/servo/rust-url/issues/1113>

### Evidence
- WHATWG URL Standard, Last Updated 19 October 2026 (<https://url.spec.whatwg.org/>):
  - #single-dot-path-segment: `"."` or an ASCII case-insensitive match for `"%2e"`.
  - #double-dot-path-segment: `".."` or an ASCII case-insensitive match for `".%2e"`, `"%2e."` or `"%2e%2e"`.
  - #special-query-percent-encode-set: "the query percent-encode set and U+0027 (')".
  - #path-state: "for input /usr/.. the result is / and not a lack of a path".
  - #shorten-a-urls-path: the drive-letter exception is for scheme `file` only.
- The draft's form-1 rule is at `restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md:479-487`. Its
  test vectors (:500-518) contain no dot-segment vector.
- ADR D11 says the serialization is sent: `fix-975/spec/decisions/0161-…md:209-219`. The rejected alternative,
  sending the verb's text, is at :526-527.
- The T4 implementation at 975-t4 `a217b0ae`, `host/src/http_verb/response.rs:413-457`:
  - `check_location` refuses a `/` in the second character, then checks that `base.join(value)` keeps the origin.
  - It returns `Result<(), Refusal>` and produces no serialization, so today the verb's text is what would be sent.
  - The tests (`response_tests.rs`) cover `//`, `\`, `%5C` and `%2F%2F`, but not `/..//`.
- Probe and fuzz programs: scratchpad `research-c/urlprobe/src/main.rs` and `src/bin/fuzz.rs`.

### Confidence
- High for the byte list: measured, matched to the spec, and fuzzed.
- High that the `//` outputs exist.
- I did not test browsers or curl. Node's `URL` stands in for WHATWG.

---

## C4. HMAC throughput

> Single-core HMAC-SHA256 throughput for `ring` 0.17 and for RustCrypto `hmac` 0.13 with `sha2` 0.11, at 1 KiB and
> 12 MiB, on 4c/8t x86-64. Measuring on odyssey is acceptable if you label it.

### Direct answer

**odyssey, measured**: Ryzen 7 5800X, SHA-NI present, observed max clock 4.85 GHz, pinned to one core. Each figure is
the median of 7 runs.

| Backend | 1 KiB per op | 1 KiB throughput | 12 MiB per op | 12 MiB throughput |
|---|---|---|---|---|
| ring 0.17.14, SHA-NI, cached key | 0.582 µs | 1.76 GB/s | 5.47 ms | 2.30 GB/s |
| ring, mirror of T18 `verify` (2× `Key::new` + compare MAC) | 1.016 µs | 1.01 GB/s | 5.48 ms | 2.30 GB/s |
| hmac 0.13 + sha2 0.11, SHA-NI, cloned keyed MAC | 0.555 µs | 1.85 GB/s | 5.35 ms | 2.35 GB/s |
| hmac 0.13 + sha2 0.11, `new_from_slice` per call | 0.608 µs | 1.68 GB/s | 5.35 ms | 2.35 GB/s |
| ring, SSSE3 path forced (no SHA-NI) | 1.888 µs | 0.54 GB/s | 19.7 ms | 0.64 GB/s |
| ring T18 mirror, SSSE3 | 2.907 µs | 0.35 GB/s | 19.6 ms | 0.64 GB/s |
| sha2 0.11 `soft` (pure Rust, no SHA-NI) | 2.905 µs | 0.35 GB/s | 35.8 ms | 0.35 GB/s |
| ring, AVX path forced on AMD | 3.554 µs | 0.29 GB/s | 41.1 ms | 0.31 GB/s |

The forced-AVX row is **not representative**: ring gates that path to Intel ("Pre-Zen AMD CPUs had slow SHLD/SHRD"),
and I forced it on Zen 3.

**The CI-class hosts have no SHA-NI.**
- discovery is an i5-8259U (Coffee Lake, 4c/8t, 3.8 GHz max turbo); pathfinder is an i7-7700T (Kaby Lake).
  Sources: `~/code/stackumi-infra/arc/README.md:1391` and `:182`; Intel ARK for the i5-8259U.
- On Intel, SHA extensions start at Goldmont (Atom), Cannon Lake/Ice Lake (mobile) and Rocket Lake (desktop).
  <https://en.wikipedia.org/wiki/Intel_SHA_extensions> (edited 2026-10-04)
- On those hosts ring 0.17.14 picks its AVX path (Intel + AVX). sha2 0.11.1 picks `soft`: it has no AVX2 or SSSE3
  backend on x86_64, only SHA-NI or soft.

**The nearest published figure for that class** is third-party: moq-dev/rind PR #165, merged 2026-11-01. On an
i7-8700 (Coffee Lake, no SHA-NI, 4.6 GHz turbo) it measured aws-lc-rs's `sha256_block_data_order_avx`, the same
perlasm family ring uses:

| Operation | Time | Throughput |
|---|---|---|
| SHA-256, 8 KB | 17.2 µs | ≈ 476 MB/s |
| SHA-256, 64 KB | 134.8 µs | ≈ 486 MB/s |
| JWT HS256 sign | 1074 ns | — |

<https://github.com/moq-dev/rind/pull/165>

**Inference (not measured):** scaling by clock (3.8/4.6) gives roughly 0.39-0.40 GB/s for ring on discovery. A
12 MiB body would then take about 30 ms, and 1 KiB about 2.5-3 µs. sha2 `soft` on discovery is likely in the same
0.25-0.35 GB/s band as odyssey's soft row, scaled down for clock. I found no published number for it.

### Evidence and method
- Crate versions: ring 0.17.14, hmac 0.13.0 and sha2 0.11.1 in Cargo.lock on main, 975-t18 and fix-975.
  `host/Cargo.toml:108,113,120`.
- Bench crate: scratchpad `research-c/hmacbench`. It used opt-level 3, codegen-units 1 and fat LTO; restactd's
  `dist` profile is release + thin LTO (`Cargo.toml:80-85`). That difference should not move the compression-bound
  12 MiB rows. **Inference.**
- Both libraries cross-check equal at 0, 1, 63, 64, 65 bytes, 1 KiB and 12 MiB.
- Each case ran 7 repetitions, with a minimum time of 0.7 s (1 KiB) or 1.5 s (12 MiB), pinned with `taskset -c 6`.
  Load was 7.2 at the start and 2.6 at the end.
- ring's SHA-256 dispatch is in `ring-0.17.14/src/digest/sha2/sha2_32.rs:44-58`. To force a path I patched in two
  env switches in a scratch copy: `src/cpu/intel.rs:274,280`, RING_FORCE_NO_SHA and RING_FORCE_INTEL.
- sha2 was forced to soft with `--cfg sha2_backend="soft"` (`sha2-0.11.1/src/sha256.rs:1-64`).
- The T18 `verify` mirror follows `975-t18/host/src/http_verb/webhook/schemes.rs:226-248` (commit `858afd25`).
  - Per call it does `Key::new`, a context over prefix + body and `sign`.
  - It then does a second `Key::new(tag)`, `sign(tag)`, and `hmac::verify` for each candidate.
  - Its fixed overhead is about 0.43 µs per call on SHA-NI and about 1.0 µs on SSSE3. That is negligible at 12 MiB
    and roughly doubles the cost at 1 KiB.

### Confidence
- High for the odyssey rows: medians tight, except sha2-soft at 12 MiB, which ranged 31-43 ms.
- Medium for the CI-class inference: one third-party benchmark on a sibling CPU, scaled by clock only.

---

## C5. Small-append `fdatasync` latency

> Typical p50 and p99 on local NVMe ext4 and btrfs, on EBS gp3, on a PD-balanced class, and on Longhorn.

### Direct answer

| Class | p50 | p99 | Source type |
|---|---|---|---|
| **Local NVMe btrfs, odyssey** (consumer DRAM-less drive, no PLP, LUKS) | ≈ 1.2 ms | 1.6-2.3 ms (p99.9 ≈ 5 ms) | **Measured** |
| Local NVMe ext4 | not measured (no ext4 on odyssey) | — | — |
| Local NVMe, published (fs not always stated) | — | — | Independent |
| · consumer NVMe without PLP | 0.8-9.6 ms per write+fsync | — | Percona 2018 |
| · enterprise NVMe with PLP | ≈ 0.14 ms | — | Percona 2018 |
| · instance-local NVMe, EC2 | ≈ 35 µs per write | — | BtrLog |
| · Hetzner local NVMe | — | 1-3 ms | Blog |
| EBS gp3 | "single-digit millisecond" | — | AWS (vendor) |
| · EBS, best median for small appends | 311-318 µs | — | BtrLog |
| · EBS gp3 as plotted | ≈ 1 ms | — | BtrLog Fig. 10 (approximate) |
| · etcd fio on an AWS m5.xlarge | — | 6.4 ms (p99.5 9.1 ms) | D2iQ |
| PD-balanced (GCP) | no published fdatasync figure found | — | — |
| · nearest: GCP hyperdisk-balanced | 453 µs write latency | — | BtrLog |
| Longhorn | avg 1.9 ms | 2.3 ms | Kubedo (vendor blog) |
| · DRBD, Mayastor, Ceph RBD | avg 0.37-0.41 ms | 0.51-0.62 ms | Kubedo (vendor blog) |

**For scale, the etcd thresholds.** etcd asks for `wal_fsync_duration_seconds` "p99 duration should be less than
10ms". Its hardware page recommends "500 sequential IOPS (e.g., a typical local SSD or a high performance
virtualized block device)".

**Serial throughput.** A single writer doing append + `fdatasync` on odyssey managed 720-820 syncs/s.

### Evidence

**odyssey, measured.**
- Device and filesystem: Samsung 980 1 TB (DRAM-less consumer NVMe, no power-loss protection) behind LUKS
  dm-crypt, under btrfs `compress=zstd:3,ssd,space_cache=v2`. The device write cache is write-back with FUA = 1.
- Method: Python `os.write` + `os.fdatasync`, 5000 iterations after 200 warm-up, two rounds, at load ≈ 1.9 on a live
  desktop. Script: scratchpad `research-c/fsyncbench/fsb.py`. Files were written under `~/.cache` on `/home`; see
  the deviations.

| Round | Test | p50 | p90 | p99 | p99.9 | max | syncs/s |
|---|---|---|---|---|---|---|---|
| 1 | append 128 B | 1199 µs | 1207 | 1595 | 4903 | 10199 | 819 |
| 1 | append 1 KiB | 1242 | 1306 | 2208 | 4988 | 5705 | 782 |
| 1 | overwrite 128 B, preallocated | 1198 | 1297 | 2276 | 4908 | 45213 | 795 |
| 2 | append 128 B | 1201 | 1300 | 2036 | 4894 | 5003 | 803 |
| 2 | append 1 KiB | 1290 | 1307 | 2300 | 4998 | 15056 | 776 |
| 2 | overwrite 128 B | 1205 | 1308 | 2306 | 8094 | 395834 | 720 |

- I cannot separate the btrfs cost from the device's flush cost without an ext4 control on the same drive.
- One 396 ms outlier occurred in round 2. A consumer drive's flush latency is the likely floor. **Inference.**

**Published.**
- **Percona**, "Fsync Performance on Storage Devices" (Yves Trudeau, 2018-02-08), 512 B write + fsync:
  <https://www.percona.com/blog/fsync-performance-storage-devices/>

  | Device | Latency | Rate |
  |---|---|---|
  | Samsung 960 PRO | 3.8 ms | 267/s |
  | Samsung MZVPV512 | 9.6 ms | — |
  | Intel 750 | 0.49 ms | — |
  | Intel PC-3100 (no PLP) | 0.79 ms | — |
  | Intel PC-3700 (PLP) | 0.14 ms | 7380/s |
  | Dell PERC with BBU | 0.04 ms | — |

- **BtrLog: Low-Latency Logging for Cloud Database Systems** (Kuschewski, Nguyen, Jasny, Ziegler, Leis, El-Hindi;
  PVLDB 19(10):2894-2907, 2026; arXiv 2606.27051). Independent academic work, measured with fio and sockperf.
  - Remote block storage write latency: AWS EBS 311 µs, GCP hyperdisk-balanced on n4-standard-2 453 µs, Azure
    PremiumV2_LRS 776 µs. The network + local-SSD baselines were 76, 71 and 301 µs.
  - Best EBS (io2) median: 318 µs.
  - The paper's cost/latency figure places EBS gp3 near 1.0 ms. I read that from the figure, so it is approximate.
- **AWS EBS docs** (vendor): "gp3 volumes provide single-digit millisecond latency"; baseline 3,000 IOPS and
  125 MiB/s. On io2 Block Express it says it cuts "I/Os exceeding 800 microseconds by over 10 times" compared
  with General Purpose volumes. <https://docs.aws.amazon.com/ebs/latest/userguide/general-purpose.html>
- **D2iQ engineering** (Jabar Asadi, 2023-04-12), etcd fio (`--fdatasync=1 --bs=2300`) on an AWS m5.xlarge, volume
  type not stated: "99.00th=[ 6376], 99.50th=[ 9138], 99.90th=[13721]" µs.
  <https://eng.d2iq.com/blog/etcd-performance-benchmarking/>
- **Kubedo** (2025-07-29, no author; Kubedo is a managed-cloud vendor), etcd-perf on 40 VMs per backend, 10 nodes,
  60 NVMe drives with write cache disabled. Replica count and block size are not stated.
  <https://kubedo.com/fsync-latency-etcd-benchmark/>

  | Backend | p99 | avg |
  |---|---|---|
  | Longhorn | 2.3 ms | 1.9 ms |
  | DRBD/LINSTOR | 0.51 ms | 0.37 ms |
  | Mayastor | 0.56 ms | 0.39 ms |
  | Ceph RBD | 0.62 ms | 0.41 ms |
  | GlusterFS | 4.9 ms | 2.7 ms |

- **Longhorn's own wiki** (v1.13.0) shows only a local-path fio baseline on the page (4k, iodepth 1: write 24 µs).
  Its v1/v2 results are in a linked PDF that I did not extract.
  <https://github.com/longhorn/longhorn/wiki/Performance-Benchmark>
- **bex.co** (Dora Noda, 2026-08-24), a blog: Hetzner local NVMe p99 1-3 ms; a cloud volume (Ceph) median 5-8 ms and
  p99 15-40 ms. <https://bex.co/blog/2026/08/24/etcd-fsync-tax-hetzner-nvme-vs-cloud-volumes>
- **etcd.** FAQ: <https://etcd.io/docs/v3.6/faq/>. Hardware page (v3.6): "500 sequential IOPS (e.g., a typical local
  SSD or a high performance virtualized block device) is recommended".

### Confidence
- Medium for local NVMe: the spread across devices is wide, and PLP dominates.
- Low-medium for gp3: vendor wording, one academic figure and one blog.
- Low for pd-balanced: no direct figure.
- Low-medium for Longhorn: one vendor blog, and the replica count is unknown.

---

## Implications the board may want to check

These are facts that bear on positions in the record. Each one says what was found, not what to do.

1. **ADR D15 and the bridge put status and `Location` in `_meta`.** In Claude Code, Codex and VS Code, read in source,
   result `_meta` does not reach the model. Cursor and Desktop are undocumented. (C1)
2. **A text item in `content` does not reach the model in three of the five clients when `structuredContent` is
   present.** Claude Code, Codex and VS Code drop `content` text then. Cursor does the reverse: it drops
   `structuredContent`. (C1)
3. **Claude Code drops `structuredContent` from `isError` results** and gives the model only the joined `content`
   text (anthropics/claude-code#86032, open). A bridge tool error for a status of 400 or more reaches Claude Code's
   model only through its text. (C1)
4. **Mode `0x03` takes a returned `{status, headers, body}` object, a shape no surveyed platform teaches.** AWS and
   Netlify-compat teach `statusCode` + string body. The web platforms teach `new Response(body, {status})`. On the
   wrong key, two mainstream runtimes fail silently with 200: AWS payload 2.0 / function URLs (by their documented
   rule), and Fetch's own `Response` init (measured in Node). (C2)
5. **D11's "send the serialization" can turn an accepted form-1 value into a network-path reference** (`//host…`)
   that leaves the origin. 1,982 of 2M random valid values did so. The draft's text rule (second character not `/`)
   and the origin check both pass these values. The draft's test vectors and the T4 tests contain no dot-segment
   case. (C3)
6. **The serialization's other change is cosmetic**: `'` → `%27` in the query. Escape case is never normalized. (C3)
7. **The engineer's "1–2 GB/s per core" estimate** (`board-engineer.md:178`) matches SHA-NI hardware (measured 2.3
   GB/s). On discovery and pathfinder, which lack SHA-NI, the best available evidence points to about 0.4 GB/s for
   ring and less for `sha2` soft. A 12 MiB delivery would cost about 30 ms of CPU there, against 5.5 ms on odyssey.
   (C4)
8. **On hosts without SHA-NI, ring and sha2 0.11 are not equivalent.** ring has an AVX assembly path (and SSSE3 at
   0.64 GB/s on odyssey). sha2 0.11 has only pure-Rust soft. With SHA-NI they are within 3% of each other. (C4)
9. **"Fs throughput ≈ 1/fsync latency"** (`board-engineer.md:195`) gives about 800 deliveries/s per serial writer on
   odyssey's consumer NVMe. On a no-PLP consumer drive like the Samsung 960 PRO in Percona's test, it is a few
   hundred. On Longhorn, about 500 at Kubedo's 1.9 ms average. (C5)

## Adjacent facts the board did not ask about

- **The `url` crate deviates from WHATWG on drive-letter-like segments** in non-`file` schemes. `/a/c:/..` stays
  `/a/c:/` (servo/rust-url#1113, open). It does not lose the origin. A host and a WHATWG browser can disagree on the
  resolved path. (C3)
- **WHATWG's serializer has its own guard** against an empty-first-segment path being read as an authority (`/.`
  prefix). It applies only to host-less URLs, not to a path slice taken from an `https` URL. (C3)
- **Fetch's `Response.redirect(url, status)` applies the same serialization.** Measured in Node:
  `https://h.example/a/../b?q='x'` → `https://h.example/b?q=%27x%27`. (C2/C3)
- **Netlify's Lambda compatibility mode stops accepting deploys on 2027-07-01**, so the `statusCode` shape is
  leaving one of the four surveyed platforms. (C2)
- **Claude Code caps what it stores alongside a tool result.** `structuredContent` kept in the transcript record is
  limited to 1,048,576 JSON characters, or 8,388,608 for a tool with a `ui://` resource. Result `_meta` has a similar
  cap. Over the cap it sets `structuredContentOmitted` (bundle offset ~295238227). I did not trace whether this
  changes the model-facing text.
- **An Anthropic engineer's personal comment recommends `_meta`** for data meant for the app and not the model. That
  matches the observed behaviour in C1.
- **ring's SHA-256 AVX path is Intel-only by design.** On AMD without SHA-NI (pre-Zen), ring falls to SSSE3.
  (`ring-0.17.14/src/digest/sha2/sha2_32.rs:44-58`)

## Method notes and deviations from the brief

- **Cargo target directories** went under `/home/chris/.cache/restact-research-c/target/`, not the scratch
  directory. A standing memory rule forbids a cargo target under `/tmp` or the scratchpad, and the scratchpad is a
  per-user-quota tmpfs. Builds ran under `flock ~/code/.heavy-gate-2.lock` after the load wait.
- **The `fdatasync` test files** were written under `/home/chris/.cache/restact-research-c/fsync`. The scratchpad is
  a tmpfs, so a test there would have measured RAM, not btrfs. The script removed each file after its run.
- **Cleanup.** Both `~/.cache` directories, plus the downloaded copies of the WHATWG pages and the BtrLog PDF, were
  deleted after this memo was written. The scratch sources stay in the session scratchpad
  (`research-c/{hmacbench,urlprobe,fsyncbench,ring-0.17.14-patched}`) and need a rebuild to rerun.
- **What I did not run or edit.** No repo file was edited. Nothing ran on discovery or pathfinder.
