---
status: accepted
summary: >-
  The /mcp facet returns a successful body byte-exact. The declared media type decides its shape:
  JSON types are structured content where the revision admits the value, textual UTF-8 is text,
  and anything else is base64 (image, audio or an embedded blob resource). A body whose verb
  declared no media type is never JSON: it is text, or a blob when not UTF-8. No WIT, schema or
  token change.
---
# ADR-0153 — /mcp facet results follow the declared media type

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): an HTTP verb's facet result carries `_meta["restact/http-response"]`.

**Status.** Proposed 2026-11-05; accepted 2026-12-24 with the amendment below. **Origin.** restactd#1142, from the
review of #1098. **Feature token:** none. The "Parity" paragraph of `draft-byrd-restact-mcp-00` carries the normative text.

## Context

The Parity paragraph of the MCP facet draft (`draft-byrd-restact-mcp-00`) returns JSON content as structured content "and all other content as
text", and says a server "MUST NOT rewrite a verb's output". The facet used to decide by parsing the body
and decoded every body with `from_utf8_lossy`. A binary body (a `$blob` object, image output) lost its
invalid bytes to U+FFFD, and a `text/plain` body of `42` became `structuredContent: 42` on 2026-07-28.

A plain wasm verb with no `produces` declaration is served as `application/octet-stream`. That type is the host's
fallback and not the verb's word, so the facet has to tell it from a declared one: otherwise a text result becomes a blob.
A script verb with no `produces` declares `application/json` by default (ADR-0198).

## Decision

1. **Declared media type.** When the response's type was declared (a verb's `produces`, a native verb's
   content type, a stored blob's type, or the host's own JSON responses):
   - `application/json`, `text/json` or a `+json` type is parsed refusing repeated member names only (U+0000 is
     admitted; that refusal exists for storage). It is structured content, with the body as one text
     block, where the negotiated revision admits the value: an object always, any value from 2026-07-28.
   - Other textual types (`text/*`, XML, JavaScript, form-urlencoded), or a JSON body that does not
     qualify, are one text block holding the body unchanged, when the body is valid UTF-8.
   - Anything else is base64 of the exact bytes: an `image` block for `image/*`, an `audio` block for
     `audio/*`, otherwise an embedded `resource` with blob contents and the response's media type.
2. **Undeclared media type.** When the verb declared none, the host marks the response (a private
   `UndeclaredMediaType` extension set where it falls back to `application/octet-stream`). Such a body is never
   JSON, even when it parses as JSON: it is one text block holding the body unchanged when it is valid UTF-8,
   otherwise an `application/octet-stream` blob, and it has no structured content. The marker is set where the
   parent builds the response, so both executor backends behave alike. A content type that a native verb sets at
   run time does not come back from an isolation worker, so there it counts as undeclared, over HTTP as well
   (restactd#1028). A native verb that returns JSON on both backends declares `produces`.
3. **Resource URI.** A blob resource's `uri` is the URL of the equivalent HTTP request,
   `http://<Host><path>`, with the path percent-encoded (controls, space, `"#%<>?`, backtick, `{}` and
   non-ASCII; `/` and `:` kept).
4. Failure bodies are unchanged: a JSON object is a structured tool error, anything else is text.

## Consequences

- No verb output is rewritten on the facet. A wasm component or a native verb that returns JSON and declares no
  `produces` has no structured content; deploy it with `produces=application/json`.
- The `restact mcp` bridge applies this rule over HTTP (restactd#1171, `cli/docs/mcp/DESIGN.md` D31). HTTP carries no
  declared-type marker, so it treats an absent type and `application/octet-stream` alike: neither is JSON.

## Amendment 2026-12-15: the origin of a resource uri (restactd#1863, approved by Nathan Byrd)

Item 3's `http://<Host>` is wrong behind a proxy that terminates TLS or renames the host: a client that follows the
uri reaches a name or scheme it cannot use. `RESTACT_PUBLIC_ORIGIN` names the origin instead. Set, the uri is that
value, then the same percent-encoded path; unset, the form in item 3 stays and a host that never sets it is unchanged.

- The value is a scheme and an authority only: `http` or `https`, and equal to its own canonical origin, so upper case,
  a default port, userinfo, a path, a query, a fragment, a trailing `/`, port `0`, a port above 65535, a non-canonical
  IPv6 literal, the literal `null`, an internal space, a `*` and an empty label are refused. A host name may end in one
  dot, and surrounding whitespace is refused, not trimmed. This is restact-js's `publicOrigin` rule, so a host and its
  JavaScript front agree. A malformed value refuses boot (exit 1) naming the variable.
- It comes from configuration only. `Forwarded` and `X-Forwarded-*` stay ignored, so no request field steers a uri.
- It is a label. It is not checked against `RESTACT_ALLOWED_HOSTS`, adds no name to it, and is not same-origin for the
  cross-origin check, so a browser page on it still needs `RESTACT_CORS_ALLOW_ORIGIN`.
- The parent resolves it at boot; the facet runs in the parent, so a worker never reads it and both executor backends
  write the same uri.

## Amendment 2026-12-24: a body with no declared type is not JSON (restactd#2472)

Ruled by Nathan Byrd on 2026-12-24 (restact/restact#375, option A). Decision 2 used to classify an undeclared body by its
content, so a result that parsed as JSON became structured content. The title, summary, context, decisions 1 and 2 and the
consequences are rewritten above.

**Why.** A check that an embedding application registers (restactd#2373, `USAGE-CONSTRAINTS.md` in restact/restact) judges
the result before it is delivered. It reads an undeclared body as written. An uploader who writes a banned word with JSON
escapes and declares no type would pass the check, and the facet would then decode the word for the client itself. Under
this rule the client gets the bytes the check read. The client can still decode them, so a check that has to know
the words refuses a body with no declared type.

**Cost.** An MCP client that read `structuredContent` from an undeclared component or native verb finds only the text. The bytes
in the text block are the same.

**Not chosen.** Classify by content in the check too: a body could then be JSON to one parser and text to another, and
each server would have to agree on the parser, while ADR-0198 already says the host never infers a type from the bytes. Keep the
two rules apart and document the difference: the escape above stays open.

**Reach.** `call_function` and `call_action` of the `/mcp` facet, on both executor backends; `restact mcp` follows. HTTP answers,
HTTP verbs (their envelope already had this rule), object reads, listings and `get_operation` do not change. No store is touched. `plugins/`: the
host configuration cheat-sheet.