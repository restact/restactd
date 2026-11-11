#!/usr/bin/env python3
"""The asyncAccepted schema describes the 202 body as the operation resource in its first state."""
import json
import sys
from pathlib import Path

from jsonschema import Draft202012Validator

SCHEMA = json.loads(
    (Path(__file__).resolve().parents[1] / "x-restact-extension.schema.json").read_text()
)
VALIDATOR = Draft202012Validator(
    {"$ref": "#/$defs/asyncAccepted", "$defs": SCHEMA["$defs"]}
)

CASES = [
    ("operation resource in its first state", {"name": "operations/op-1-abc", "done": False}, True),
    ("legacy callId body", {"callId": "op-1-abc", "statusUrl": "/operations/op-1-abc"}, False),
    ("operation resource carrying callId", {"name": "operations/op-1-abc", "done": False, "callId": "op-1-abc"}, False),
    ("operation resource carrying statusUrl", {"name": "operations/op-1-abc", "done": False, "statusUrl": "/operations/op-1-abc"}, False),
    ("missing name", {"done": False}, False),
]


def main() -> int:
    bad = 0
    for label, doc, want in CASES:
        got = VALIDATOR.is_valid(doc)
        print(("OK   " if got == want else "FAIL ") + f"{label}: valid={got}, want {want}")
        bad += got != want
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
