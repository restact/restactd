---
status: proposed
summary: >-
  The /mcp facet returns a successful body byte-exact. A declared media type decides its shape:
  JSON types are structured content where the revision admits the value, textual UTF-8 is text,
  and anything else is base64 (image, audio or an embedded blob resource). A body whose verb
  declared no media type is classified by its content instead. No WIT, schema or feature token change.
---
# ADR-0153 — /mcp facet results follow the declared media type, or the content when none is declared

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): an HTTP verb's facet result carries `_meta["restact/http-response"]`.

**Status.** Proposed 2026-11-05. **Origin.** restactd#1142, from the review of #1098. **Feature token:** none.
The normative wording is open as restact/restact#91.

## Context

The core draft's MCP Parity paragraph returns JSON content as structured content "and all other content as
text", and says a server "MUST NOT rewrite a verb's output". The facet used to decide by parsing the body
and decoded every body with `from_utf8_lossy`. A binary body (a `$blob` object, image output) lost its
invalid bytes to U+FFFD, and a `text/plain` body of `42` became `structuredContent: 42` on 2026-07-28.

A Wasm, JavaScript or Python verb cannot set a Content-Type. Without a `produces` declaration the host
serves its output as `application/octet-stream`, and most verbs declare none. So the media type alone
cannot classify their output without turning ordinary JSON results into blobs.

## Decision

1. **Declared media type.** When the response's type was declared (a verb's `produces`, a native verb's
   content type, a stored blob's type, or the host's own JSON responses):
   - `application/json` or a `+json` type is parsed refusing repeated member names only (U+0000 is
     admitted; that refusal exists for storage). It is structured content, with the body as one text
     block, where the negotiated revision admits the value: an object always, any value from 2026-07-28.
   - Other textual types (`text/*`, XML, JavaScript, form-urlencoded), or a JSON body that does not
     qualify, are one text block holding the body unchanged, when the body is valid UTF-8.
   - Anything else is base64 of the exact bytes: an `image` block for `image/*`, an `audio` block for
     `audio/*`, otherwise an embedded `resource` with blob contents and the response's media type.
2. **Undeclared media type.** When the verb declared none, the host marks the response (a private
   `UndeclaredMediaType` extension set where it falls back to `application/octet-stream`), and the facet
   classifies by content: strict JSON as in 1, otherwise valid UTF-8 as text, otherwise an
   `application/octet-stream` blob. The marker is set where the parent builds the response, so both
   executor backends behave alike. A native verb's runtime content type does not reach an isolation
   worker, so there it counts as undeclared.
3. **Resource URI.** A blob resource's `uri` is the URL of the equivalent HTTP request,
   `http://<Host><path>`, with the path percent-encoded (controls, space, `"#%<>?`, backtick, `{}` and
   non-ASCII; `/` and `:` kept).
4. Failure bodies are unchanged: a JSON object is a structured tool error, anything else is text.

## Consequences

- No verb output is rewritten on the facet. A JSON result of an undeclared verb keeps its structured shape.
- The image, audio and blob blocks are a reading of "MUST NOT rewrite" against "all other content as text".
  restact/restact#91 asks the maintainers to amend the paragraph; until then this ADR stays proposed.
- The `restact mcp` bridge applies this rule over HTTP (restactd#1171, `cli/docs/mcp/DESIGN.md` D31). HTTP carries no
  declared-type marker, so it classifies an absent or `application/octet-stream` body by content.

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
