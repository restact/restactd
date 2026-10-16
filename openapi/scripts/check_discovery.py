#!/usr/bin/env python3
"""Validate a REST:ACT discovery document against the x-restact schema.

Reads the discovery JSON (the body of GET /.well-known/restact) on stdin and
validates its `service` block against the schema's `serviceConfig` definition
and each entry of `verbs` against the `verb` definition. Exits non-zero with a
report on any violation.

Requires: jsonschema (>=4.18, bundles `referencing`). Used by spike-smoke.sh.
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

SCHEMA_PATH = Path(__file__).resolve().parents[1] / "x-restact-extension.schema.json"


def main() -> int:
    schema = json.loads(SCHEMA_PATH.read_text())
    sid = schema["$id"]
    registry = Registry().with_resource(uri=sid, resource=Resource.from_contents(schema))

    def validator(defname: str) -> Draft202012Validator:
        return Draft202012Validator({"$ref": f"{sid}#/$defs/{defname}"}, registry=registry)

    doc = json.load(sys.stdin)
    errs: list[str] = []
    for e in validator("serviceConfig").iter_errors(doc.get("service", {})):
        errs.append(f"service: {e.message}")
    verbs = doc.get("verbs", [])
    for i, entry in enumerate(verbs):
        descriptor = entry.get("verb", {})
        label = entry.get("route") or descriptor.get("name")
        for e in validator("verb").iter_errors(descriptor):
            errs.append(f"verbs[{i}] ({label}): {e.message}")

    if errs:
        print("DISCOVERY INVALID:")
        for m in errs:
            print(f"  - {m}")
        return 1
    print(f"discovery valid: service + {len(verbs)} verb(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
