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

import json
import sys
from pathlib import Path

try:
    import yaml
    from jsonschema import Draft202012Validator
except ImportError as exc:  # pragma: no cover
    sys.exit(f"missing dependency: {exc} (pip install -r scripts/ci/requirements.txt)")

OPENAPI_DIR = Path(__file__).resolve().parents[1]
SCHEMA_PATH = OPENAPI_DIR / "x-restact-extension.schema.json"
EXAMPLES_DIR = OPENAPI_DIR / "examples"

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


def main() -> int:
    schema = json.loads(SCHEMA_PATH.read_text())
    ok = check_schema(schema)
    ok = check_async_accepted(schema) and ok
    validator = Draft202012Validator(schema)
    ok = check_base_url(schema, validator) and ok
    examples = sorted(EXAMPLES_DIR.glob("*.openapi.yaml"))
    if not examples:
        fail("no example documents found")
        ok = False
    for ex in examples:
        ok = check_example(validator, ex) and ok
    print("\nALL CHECKS PASSED" if ok else "\nVALIDATION FAILED")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
