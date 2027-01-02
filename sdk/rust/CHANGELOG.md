# Changelog

All notable changes to `restact-sdk` are recorded here. The SDK versions on its own, apart from
restactd. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- `publish_ephemeral` wraps the `event` interface's `publish-ephemeral`: an event for the streams open now, never stored. Needs a host that advertises `ephemeral-events`.
- `compose_limited` (with `CallLimits`) wraps the `compose` interface's `invoke-limited`: one composed call under its own fuel and time limits. Needs a host that advertises `composition-limits`.
- `object::update_at` and `object::update_at_if` wrap `update-at` and `update-at-if`, writes that never create an object, the second conditional on a property's value. Need a host that advertises `object-update`.
- `object::remove_at_if` wraps `remove-at-if`: a `remove_at` that first compares a property's value. Needs a host that advertises `object-remove-if`.
- `object::query_select` wraps `query-select`: a `query` whose rows carry only the named properties. Needs a host that advertises `verb-object-query-select`.
- `object::get_many_at` wraps `get-many-at`: several properties of one object in one call. Needs a host that advertises `object-get-many`.
- `caller::subject_kind` (with the `caller::SubjectForm` enum) and `object::set_subject` / `object::set_subject_at`, wrapping the `identity` and `object` additions of ADR-0173.
- An `http` Cargo feature and `restact_sdk::http` (`request::method`, `request::header`, `response::set_status`, `set_header`, `set_content_type`). `http` alone builds `plugin-http-handler`, `http,object` builds `plugin-object-http-handler`, and any combination with `compose` or `event` builds `plugin-object-compose-event-http-handler`. A verb that uses it must be deployed with `http=true` on a host that advertises `verb-http-handler`.
- `object::set_bytes` and `object::set_bytes_at` wrap the `object` interface's `set-bytes` and `set-bytes-at`, so a compiled verb can write an object's binary value under the authority a binary `PUT` of it would need. The JavaScript and Python tiers read binary values but do not write them.
- Typed property values (ADR-0136): `object::PropertyValue` (`Text`/`Json`), and an optional `json` Cargo feature with `TryFrom` conversions to and from `serde_json::Value`. `json` takes effect with `object`; the SDK does not validate a `Json` payload, and the host refuses a bad one with `invalid-input`.
- `object::remove` and `object::remove_at` wrap the `object` interface's `remove` and `remove-at`, which remove a property under the authority that sets it.
- `object::delete`, `object::delete_at`, `object::remove_bytes` and `object::remove_bytes_at` wrap the `object` interface's functions of the same names; `delete` and `delete_at` (feature `object-delete`) delete an object under the authority a data-plane `DELETE` needs, and the `remove_bytes` pair (feature `object-binary-write`) removes only its binary value.
- Package metadata (`description`, `repository`, `readme`, `documentation`, `keywords`, `categories`), a README with an example verb, crate-level docs and `[package.metadata.docs.rs]` settings so the crate can be published and documented on docs.rs (#497).
- `api_root` wraps the `host` interface's `api-root`: the path of the API root as a client reaches it, the base URL's path prefix then `/act`. Every verb can call it, with no Cargo feature. Needs a host that advertises `host-api-root`.
- `http::request::query` and `query_all` wrap the `request` interface's `query` and `query-all`: the first value, or every value in order, of a query parameter the verb declared in `request_query`. Needs a host that advertises `verb-http-query`.

### Changed

- The crate is licensed under Apache-2.0 only (`license = "Apache-2.0"`), replacing the provisional dual licence.
- BREAKING: `object::get`, `set`, `get_at`, `set_at` and `set_at_if` take and return `PropertyValue` instead of `String`/`&str`; query rows carry it too.
- BREAKING: in the bundled `wit/`, the `llm` interface's `completion` record gains `dropped-content`, true when the host left a non-text block of the provider's response out of `text`. A compiled verb that imports `llm` must be rebuilt and deployed again. The SDK has no wrapper for `llm`, so only verbs that generate their own bindings from this `wit/` are affected.
- The bindings are generated in `build.rs` with `wit-bindgen-rust` 0.64 instead of `wit_bindgen::generate!` on a pinned 0.44. The built components' imports and exports are unchanged, the public API is unchanged, and `rust-version` is 1.88 (#233).
