#!/usr/bin/env python3
"""Validate the x-restact OpenAPI extension schema and the example documents.

Checks:
  1. x-restact-extension.schema.json is a valid JSON Schema (Draft 2020-12).
  2. Each examples/*.openapi.yaml validates against it (the schema constrains
     only the x-restact-* keywords; the rest of the OpenAPI doc passes through).
  3. Every operation `{ $ref: '#/components/x-restact-verbs/<name>' }` resolves
     to a definition that exists in components.x-restact-verbs.
  4. asyncAccepted accepts the operation resource in its first state and
     refuses a body that carries members outside it.

Requires: PyYAML, jsonschema. Run: python3 openapi/scripts/validate.py
"""
from __future__ import annotations

import copy
import json
import sys
from pathlib import Path

try:
    import yaml
    from jsonschema import Draft202012Validator
except ImportError as exc:  # pragma: no cover
    sys.exit(f"missing dependency: {exc} (install commands: header of scripts/ci/requirements.txt)")

OPENAPI_DIR = Path(__file__).resolve().parents[1]
SCHEMA_PATH = OPENAPI_DIR / "x-restact-extension.schema.json"
EXAMPLES_DIR = OPENAPI_DIR / "examples"
HTTP_FIXTURE = OPENAPI_DIR / "fixtures" / "http-verbs.openapi.yaml"

HTTP_METHODS = ("get", "put", "post", "patch", "delete")


def fail(msg: str) -> None:
    print(f"  FAIL: {msg}")


def check_schema(schema: dict) -> bool:
    try:
        Draft202012Validator.check_schema(schema)
    except Exception as exc:  # noqa: BLE001
        fail(f"schema is not a valid Draft 2020-12 schema: {exc}")
        return False
    print(f"OK   schema is valid Draft 2020-12 ({SCHEMA_PATH.name})")
    return True


def check_refs(doc: dict) -> list[str]:
    """Verify operation x-restact-verb $refs resolve into components.x-restact-verbs."""
    errors: list[str] = []
    verbs = (doc.get("components") or {}).get("x-restact-verbs") or {}
    for path, item in (doc.get("paths") or {}).items():
        if not isinstance(item, dict):
            continue
        for method in HTTP_METHODS:
            op = item.get(method)
            if not isinstance(op, dict):
                continue
            xv = op.get("x-restact-verb")
            if isinstance(xv, dict) and "$ref" in xv:
                ref = xv["$ref"]
                prefix = "#/components/x-restact-verbs/"
                if not ref.startswith(prefix):
                    errors.append(f"{method.upper()} {path}: unsupported $ref '{ref}'")
                elif ref[len(prefix):] not in verbs:
                    errors.append(f"{method.upper()} {path}: $ref '{ref}' has no target")
    return errors


def check_example(validator: Draft202012Validator, path: Path) -> bool:
    doc = yaml.safe_load(path.read_text())
    errs = sorted(validator.iter_errors(doc), key=lambda e: list(e.absolute_path))
    ref_errs = check_refs(doc)
    if not errs and not ref_errs:
        print(f"OK   {path.name}")
        return True
    print(f"FAIL {path.name}")
    for e in errs:
        loc = "/".join(str(p) for p in e.absolute_path) or "<root>"
        fail(f"{loc}: {e.message}")
    for r in ref_errs:
        fail(r)
    return False


def _verb(doc: dict, name: str) -> dict:
    return doc["components"]["x-restact-verbs"][name]


def _unknown_http_member(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["bogus"] = True


def _unknown_http_verbs_member(doc: dict) -> None:
    doc["info"]["x-restact"]["httpVerbs"]["bogus"] = True


def _unknown_world(doc: dict) -> None:
    _verb(doc, "page")["capabilities"]["world"] = "plugin-llm-http-handler"


def _unlisted_combination_world(doc: dict) -> None:
    _verb(doc, "page")["capabilities"]["world"] = "plugin-compose-http-handler"


def _bad_redirects(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["redirects"] = "follow-all"


def _verify_without_scheme(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["verify"] = {}


def _verify_unknown_member(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["verify"]["secret"] = "/secrets/x"


def _bad_feature_token(doc: dict) -> None:
    doc["info"]["x-restact"]["features"].append("verb-http-handlers")


def _drop_redirects(doc: dict) -> None:
    del _verb(doc, "page")["httpVerb"]["redirects"]


def _drop_produces(doc: dict) -> None:
    del _verb(doc, "page")["httpVerb"]["produces"]


def _empty_http_verbs(doc: dict) -> None:
    doc["info"]["x-restact"]["httpVerbs"] = {}


def _uppercase_header(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["requestHeaders"] = ["X-GitHub-Event"]


def _non_token_ceiling_header(doc: dict) -> None:
    doc["info"]["x-restact"]["httpVerbs"]["requestHeaders"].append("bad name")


def _duplicate_header(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["requestHeaders"] = ["accept", "accept"]


def _bad_scheme(doc: dict) -> None:
    _verb(doc, "receive")["httpVerb"]["verify"]["scheme"] = "GitHub"


def _webhook_without_secrets(doc: dict) -> None:
    doc["info"]["x-restact"]["features"].remove("secrets-management")


NEED_HTTP_HANDLER = ("webhook-verification", "verb-http-query", "verb-relative-location")


def _without_http_handler(token: str, keep: str | None = None):
    """Drop verb-http-handler and every other token that needs it, so only the rule for `token` may refuse."""

    def mutate(doc: dict) -> None:
        features = doc["info"]["x-restact"]["features"]
        for gone in ("verb-http-handler", *(t for t in NEED_HTTP_HANDLER if t != token)):
            features.remove(gone)
        if keep:
            assert keep in features, f"the fixture must list {keep}"

    return mutate


def _removed_api_root_token(doc: dict) -> None:
    doc["info"]["x-restact"]["features"].append("request-api-root")


def _query_underscore(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["requestQuery"] = ["_x"]


def _query_input(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["requestQuery"] = ["input"]


def _query_access_token(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["requestQuery"] = ["access_token"]


def _query_too_many(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["requestQuery"] = [f"p{i}" for i in range(18)]


def _query_duplicate(doc: dict) -> None:
    _verb(doc, "page")["httpVerb"]["requestQuery"] = ["tag", "tag"]


# (name, mutation, token the refusal message must name). Naming the mutated
# token keeps a case from passing for an unrelated reason, such as the schema
# not knowing `httpVerb` at all.
HTTP_REFUSALS = (
    ("httpVerb unknown member", _unknown_http_member, "'bogus' was unexpected"),
    ("service.httpVerbs unknown member", _unknown_http_verbs_member, "'bogus' was unexpected"),
    ("unknown world", _unknown_world, "'plugin-llm-http-handler' is not one of"),
    ("world outside the curated four", _unlisted_combination_world, "'plugin-compose-http-handler' is not one of"),
    ("redirects outside the enum", _bad_redirects, "'follow-all' is not one of"),
    ("verify without scheme", _verify_without_scheme, "'scheme' is a required property"),
    ("verify unknown member", _verify_unknown_member, "'secret' was unexpected"),
    ("unknown feature token", _bad_feature_token, "'verb-http-handlers' is not one of"),
    ("httpVerb without redirects", _drop_redirects, "'redirects' is a required property"),
    ("httpVerb without produces", _drop_produces, "'produces' is a required property"),
    ("service.httpVerbs without requestHeaders", _empty_http_verbs, "'requestHeaders' is a required property"),
    ("uppercase header name", _uppercase_header, "'X-GitHub-Event' does not match"),
    ("non-token ceiling header", _non_token_ceiling_header, "'bad name' does not match"),
    ("duplicate header name", _duplicate_header, "has non-unique elements"),
    ("scheme outside the registry grammar", _bad_scheme, "'GitHub' does not match"),
    ("webhook-verification without verb-http-handler", _without_http_handler("webhook-verification"), "'webhook-verification'"),
    ("requestQuery name starting with _", _query_underscore, "'_x' does not match"),
    ("requestQuery name input", _query_input, "'input' does not match"),
    ("requestQuery name access_token", _query_access_token, "'access_token' does not match"),
    ("requestQuery with 18 entries", _query_too_many, "is too long"),
    ("duplicate requestQuery name", _query_duplicate, "has non-unique elements"),
    ("verb-http-query without verb-http-handler", _without_http_handler("verb-http-query"), "'verb-http-query'"),
    ("verb-relative-location without verb-http-handler", _without_http_handler("verb-relative-location"), "'verb-relative-location'"),
    ("unknown token request-api-root", _removed_api_root_token, "'request-api-root' is not one of"),
)

# (name, mutation) pairs the schema must accept.
HTTP_ACCEPTS = (
    # Verification needs a lookup for the key, which an embedder may supply without `secrets-management`.
    ("webhook-verification without secrets-management", _webhook_without_secrets),
    # `host-api-root` does not depend on the HTTP switch; every token that does is dropped with it.
    ("host-api-root without verb-http-handler", _without_http_handler("host-api-root", keep="host-api-root")),
)


def check_http_fixture(validator: Draft202012Validator) -> bool:
    base = yaml.safe_load(HTTP_FIXTURE.read_text())
    errs = list(validator.iter_errors(base))
    ok = base_ok = not errs
    if ok:
        print(f"OK   {HTTP_FIXTURE.name}")
    else:
        print(f"FAIL {HTTP_FIXTURE.name}")
        for e in errs:
            loc = "/".join(str(p) for p in e.absolute_path) or "<root>"
            fail(f"{loc}: {e.message[:160]}")
    for name, mutate, token in HTTP_REFUSALS:
        doc = copy.deepcopy(base)
        mutate(doc)
        # Match the whole message: a "contains" error lists every feature token before the text it is checked for.
        # That list also names tokens the error is not about, so a second error could stand in for the rule under test.
        msgs = [e.message for e in validator.iter_errors(doc)]
        if not base_ok:
            # Refused only because the baseline already is; proves nothing.
            print(f"FAIL refused: {name}")
            fail("unproven: the valid fixture is itself refused")
            ok = False
        elif len(msgs) == 1 and token in msgs[0]:
            print(f"OK   refused: {name}")
        else:
            print(f"FAIL refused: {name}")
            fail(f"want one error, naming '{token}'; errors: {[m[:160] for m in msgs[:3]] or 'none (accepted)'}")
            ok = False
    for name, mutate in HTTP_ACCEPTS:
        doc = copy.deepcopy(base)
        mutate(doc)
        msgs = [e.message for e in validator.iter_errors(doc)]
        if base_ok and not msgs:
            print(f"OK   accepted: {name}")
        else:
            print(f"FAIL accepted: {name}")
            fail(f"errors: {[m[:160] for m in msgs[:3]]}")
            ok = False
    return ok


ASYNC_ACCEPTED_CASES = [
    ("operation resource in its first state", {"name": "operations/op-1-abc", "done": False}, True),
    ("callId/statusUrl body", {"callId": "op-1-abc", "statusUrl": "/operations/op-1-abc"}, False),
    ("operation resource carrying callId", {"name": "operations/op-1-abc", "done": False, "callId": "op-1-abc"}, False),
    ("operation resource carrying statusUrl", {"name": "operations/op-1-abc", "done": False, "statusUrl": "/operations/op-1-abc"}, False),
    ("missing name", {"done": False}, False),
]


def check_async_accepted(schema: dict) -> bool:
    """asyncAccepted describes the 202 body as the operation resource in its first state."""
    v = Draft202012Validator({"$ref": "#/$defs/asyncAccepted", "$defs": schema["$defs"]})
    ok = True
    for label, doc, want in ASYNC_ACCEPTED_CASES:
        got = v.is_valid(doc)
        if got != want:
            fail(f"asyncAccepted {label}: valid={got}, want {want}")
            ok = False
    return ok


# Members whose value is a URI reference; behind a base URL with a path prefix it includes the prefix.
PREFIXED_REFERENCES = ("discovery", "openapi", "asyncStatusPath")


def check_base_url(schema: dict, validator: Draft202012Validator) -> bool:
    """A server may sit under a path prefix: the prefixed forms validate, and the schema says
    which `info.x-restact` members are URI references that carry the prefix."""
    ok = True
    doc = {
        "openapi": "3.1.0",
        "info": {
            "title": "t",
            "version": "1",
            "x-restact": {
                "discovery": "/restact/.well-known/restact",
                "openapi": "/restact/openapi.json",
                "asyncStatusPath": "/restact/operations",
            },
        },
        "servers": [{"url": "https://h.example/restact"}],
        "paths": {},
    }
    for e in validator.iter_errors(doc):
        fail(f"a prefixed base URL document does not validate: {e.message}")
        ok = False
    props = schema["$defs"]["serviceConfig"]["properties"]
    for name in PREFIXED_REFERENCES:
        text = props[name].get("description", "")
        if "base URL" not in text:
            fail(f"info.x-restact.{name} does not say a value behind a base URL with a path prefix includes the prefix")
            ok = False
    if ok:
        print("OK   base URL with a path prefix")
    return ok


def _entry(**extra: object) -> dict:
    return {"route": "docs/{id}:render", "verb": {"name": "render", "kind": "function"}, **extra}


# (label, discovery document, want valid). The ownership marker is an entry member beside `route` and
# `verb`, never a member of the `verb` descriptor that meta and /openapi.json reuse.
DISCOVERY_CASES = (
    ("an entry carrying ownedByCaller true", {"service": {}, "verbs": [_entry(ownedByCaller=True)]}, True),
    ("an entry carrying ownedByCaller false", {"service": {}, "verbs": [_entry(ownedByCaller=False)]}, True),
    ("an entry without the member (a server without the token)", {"service": {}, "verbs": [_entry()]}, True),
    ("the token in service.features", {"service": {"features": ["verb-owned-by-caller"]}, "verbs": []}, True),
    ("ownedByCaller as a string", {"service": {}, "verbs": [_entry(ownedByCaller="true")]}, False),
    ("ownedByCaller as null", {"service": {}, "verbs": [_entry(ownedByCaller=None)]}, False),
    ("an unknown entry member", {"service": {}, "verbs": [_entry(owner="alice")]}, False),
    ("an entry without a route", {"service": {}, "verbs": [{"verb": {"name": "render", "kind": "function"}}]}, False),
    ("an entry without a verb", {"service": {}, "verbs": [{"route": "docs/{id}:render"}]}, False),
    (
        "ownedByCaller inside the verb descriptor",
        {"service": {}, "verbs": [{"route": "docs/{id}:render", "verb": {"name": "render", "kind": "function", "ownedByCaller": True}}]},
        False,
    ),
)


def check_discovery_document(schema: dict) -> bool:
    """The discovery document's shape is machine-checkable: `discoveryDocument` holds `service` and `verbs`,
    each of which is a `discoveryVerbEntry` (ADR-0191)."""
    defs = schema["$defs"]
    ok = True
    for name in ("discoveryVerbEntry", "discoveryDocument"):
        if name not in defs:
            fail(f"$defs.{name} is missing")
            ok = False
    if "verb-owned-by-caller" not in defs["featureToken"]["enum"]:
        fail("featureToken lacks verb-owned-by-caller")
        ok = False
    if "discoveryVerbEntry" in defs:
        required = set(defs["discoveryVerbEntry"].get("required", []))
        if required != {"route", "verb"}:
            fail(f"discoveryVerbEntry requires {sorted(required)}, want route and verb")
            ok = False
        if defs["discoveryVerbEntry"].get("properties", {}).get("ownedByCaller", {}).get("type") != "boolean":
            fail("discoveryVerbEntry.ownedByCaller is not a boolean")
            ok = False
    if "ownedByCaller" in defs["verb"]["properties"]:
        fail("the verb descriptor declares ownedByCaller; it belongs to the entry")
        ok = False
    if not ok:
        return False
    v = Draft202012Validator({"$ref": "#/$defs/discoveryDocument", "$defs": defs})
    for label, doc, want in DISCOVERY_CASES:
        got = v.is_valid(doc)
        if got != want:
            fail(f"discovery document, {label}: valid={got}, want {want}")
            ok = False
    if ok:
        print("OK   discovery document and verb entry")
    return ok


def main() -> int:
    schema = json.loads(SCHEMA_PATH.read_text())
    ok = check_schema(schema)
    ok = check_discovery_document(schema) and ok
    ok = check_async_accepted(schema) and ok
    validator = Draft202012Validator(schema)
    ok = check_base_url(schema, validator) and ok
    examples = sorted(EXAMPLES_DIR.glob("*.openapi.yaml"))
    if not examples:
        fail("no example documents found")
        ok = False
    for ex in examples:
        ok = check_example(validator, ex) and ok
    ok = check_http_fixture(validator) and ok
    print("\nALL CHECKS PASSED" if ok else "\nVALIDATION FAILED")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
