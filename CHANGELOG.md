# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- `PUT` with `If-None-Match: *` is a create-only write on objects (JSON and binary), atomic under the object lock: an existing object returns `412` (#182). Every `405` carries an `Allow` header matching `OPTIONS` for the path (#245).
- Editor types for script verbs: `sdk/js/restact.d.ts` and `sdk/python/restact.pyi`, checked against `wit/` and the runners by `make check-verb-types` (#483).
