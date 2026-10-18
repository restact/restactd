# Status and roadmap

restactd is pre-1.0 software. The contract that compiled verbs depend on is frozen; the HTTP surface and the optional features are still moving.

## What is stable

- The WIT package `rest-act:plugin@0.1.0`. Its declarations do not change, and new capabilities are added beside it, so a verb compiled today keeps linking. See [WIT interfaces](../reference/wit.md#stability).
- The core of the HTTP API: the `/v1/<object>:<verb>` addressing grammar, the function and action methods (`GET` and `POST`), the data plane for objects, problem-document errors, and the discovery document at `/.well-known/restact`. The conformance suite checks these on every change.

The WIT freeze is a commitment. For the HTTP core, the conformance suite is the check, and with no tagged release yet no version number promises anything.

## What can still change

- The details of the HTTP surface outside the core, including management routes and the shape of descriptors.
- The optional features. Each is advertised by a token in discovery, and a client must not assume one it has not seen advertised. The [feature table](../reference/features.md) says which are on by default and which an operator turns on.
- Configuration names and defaults in [Configuration](../configuration.md).

## The specification

REST:ACT is specified as an Internet-Draft, `draft-byrd-restact-protocol-00`, in the [Specification repository](https://github.com/stackumi/restact-specs) together with the registries (feature tokens, verb property names, capability interfaces, source languages). The draft is not an adopted standard and can change. restactd is the reference implementation, and the conformance suite is the executable form of the draft's requirements.

## Releases and versioning

The workspace version is `0.0.0` and nothing has been tagged. The release workflows run on tags that start with `v`: one publishes prebuilt `verbsmith` bridge binaries to a GitHub Release, and one builds and pushes the container image. Until a tag exists, build from source; see [Install](../start/install.md).

## Roadmap

Planned work is tracked as GitHub issues in the [restactd repository](https://github.com/stackumi/restactd/issues). Issues carry a type label and an area label, and a Project board groups them into programs. Search there for open work, or open an issue to propose something. See [Contributing](contributing.md).
