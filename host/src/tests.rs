//! The host's unit-test modules. Declared here so the crate root holds production code only.

#[cfg(test)]
pub(crate) mod artifact_accessor_tests;
#[cfg(test)]
pub(crate) mod body_budget_http_tests;
#[cfg(test)]
pub(crate) mod body_budget_tests;
/// ADR-0170: the anonymous shares of the body budget and the in-flight permits.
#[cfg(test)]
pub(crate) mod body_share_classify_tests;
#[cfg(test)]
pub(crate) mod body_share_http_tests;
#[cfg(test)]
pub(crate) mod budget_read_fault_tests;
/// The charge ceiling at a deploy, the entry overhead and the old entry format.
#[cfg(test)]
pub(crate) mod compile_charge_ceiling_tests;
/// The census sealed under the entry tag, `Refusal::Charge`, the open's admit and the real artifacts.
#[cfg(test)]
pub(crate) mod compile_charge_census_tests;
/// The operator's log line for a deploy refused for its charge.
#[cfg(test)]
pub(crate) mod compile_charge_log_tests;
#[cfg(test)]
pub(crate) mod compile_child_calibration;
#[cfg(test)]
pub(crate) mod compile_child_domain_tests;
/// The compile child (ADR-0164): limits, driver, probe, hand-off.
#[cfg(test)]
pub(crate) mod compile_child_tests;
#[cfg(test)]
pub(crate) mod compile_deploy_tests;
#[cfg(test)]
pub(crate) mod compile_instance_tests;
#[cfg(test)]
pub(crate) mod compile_iso_tests;
/// An isolation parent's lazy compile re-checks the disk entry after its slot wait.
#[cfg(test)]
pub(crate) mod compile_lazy_recheck_tests;
#[cfg(test)]
pub(crate) mod compile_lazy_tests;
/// The loaded-component charge holds against hostile component shapes.
#[cfg(test)]
pub(crate) mod component_charge_w1_tests;
/// ADR-0213: the CORS lists against a pinned copy of the header field registry.
#[cfg(test)]
pub(crate) mod cors_registry_tests;
/// Query parameters on an object path and on `GET /act` (ADR-0216).
#[cfg(test)]
pub(crate) mod data_plane_query_tests;
#[cfg(test)]
pub(crate) mod fs_wipe_tests;
#[cfg(test)]
pub(crate) mod idem_claim_tests;
#[cfg(test)]
pub(crate) mod idem_lost_worker_tests;
#[cfg(test)]
pub(crate) mod inflight_share_tests;
#[cfg(test)]
pub(crate) mod install_layout_tests;
/// restactd#2117: a guest verb's late error is a timeout.
#[cfg(test)]
pub(crate) mod late_guest_error_tests;
#[cfg(test)]
pub(crate) mod limit_env_tests;
/// hyper's request-target cap, which the head limit derives from; runs without the owned loop.
#[cfg(test)]
pub(crate) mod listen_hyper_cap_tests;
/// The owned accept loop's bounds.
#[cfg(test)]
pub(crate) mod listen_tests;
#[cfg(test)]
pub(crate) mod listing_deadline_tests;
#[cfg(test)]
pub(crate) mod live_window_http_tests;
#[cfg(test)]
pub(crate) mod live_window_tests;
/// A reload's scheduler turn, the cache's keys and the stats: the executor's loaded-component cache from outside (ADR-0168).
#[cfg(test)]
pub(crate) mod loaded_reload_tests;
#[cfg(test)]
pub(crate) mod lookup_during_reset_tests;
/// A caller's own access to an object: `GET /act/<obj>?meta=access` (feature `object-access-read`).
#[cfg(test)]
pub(crate) mod object_access_read_tests;
#[cfg(test)]
pub(crate) mod object_read_shares_tests;
#[cfg(test)]
pub(crate) mod oidc_refresh_tests;
#[cfg(test)]
pub(crate) mod page_store_tests;
#[cfg(test)]
pub(crate) mod page_token_tests;
/// What a load that names its members builds, on every store.
#[cfg(test)]
mod partial_load_tests;
/// Listings, `shape` and queries over loads that name their members.
#[cfg(test)]
mod partial_read_tests;
#[cfg(test)]
pub(crate) mod principal_inflight_http_tests;
#[cfg(test)]
pub(crate) mod probe_deadline_tests;
/// The parent's answer to a worker's `artifact` query (ADR-0180 D2).
#[cfg(test)]
pub(crate) mod process_artifact_tests;
/// Declarations of one property that match at one level apply together.
#[cfg(test)]
pub(crate) mod property_addup_tests;
/// Data-property declarations of two verbs whose patterns overlap.
#[cfg(test)]
pub(crate) mod property_overlap_tests;
/// The work and time declaration resolution takes beside many other verbs.
#[cfg(test)]
pub(crate) mod property_resolution_cost_tests;
/// What a failed reset leaves of the registrations and the event history.
#[cfg(test)]
mod reset_leftover_tests;
/// Requests are refused while a reset clears and wipes.
#[cfg(test)]
mod reset_readiness_tests;
#[cfg(test)]
pub(crate) mod response_budget_http_tests;
#[cfg(test)]
pub(crate) mod response_budget_socket_tests;
#[cfg(test)]
pub(crate) mod response_budget_tests;
#[cfg(test)]
mod runner_compile_limit_tests;
#[cfg(test)]
mod shared_records_tests;
#[cfg(test)]
pub(crate) mod store_checkpoint_tests;
#[cfg(test)]
pub(crate) mod store_probe_tests;
#[cfg(test)]
pub(crate) mod store_subdir_tests;
#[cfg(test)]
mod stored_kind_tests;
/// restact#1217: a hook fired by a write inside a tree is capped by that tree's deadline.
#[cfg(test)]
pub(crate) mod tree_deadline_hook_tests;
/// restact#244: one wall-clock deadline per composition tree.
#[cfg(test)]
pub(crate) mod tree_deadline_tests;
/// restact#815 (ADR-0136 D2 and D6): typed property values in the host.
#[cfg(test)]
pub(crate) mod typed_values_tests;
/// A request answered without reading its body leaves the connection honest (RFC 9112 9.6).
#[cfg(test)]
pub(crate) mod unread_body_keepalive_tests;
/// A request body that cannot be read is refused with a problem document on every route that takes one.
#[cfg(test)]
pub(crate) mod unreadable_body_tests;
/// An upload states its `kind`, and a refused `PUT` on a bare verb address says how to create a verb.
#[cfg(test)]
pub(crate) mod upload_kind_tests;
/// What a verb route resolves to for the caller: `GET /act/<obj>:<verb>/access` (feature `verb-access-read`).
#[cfg(test)]
pub(crate) mod verb_access_read_tests;
#[cfg(test)]
pub(crate) mod wasi_alloc_tests;
#[cfg(test)]
pub(crate) mod wasi_limits_tests;
/// restact#976: WASI sleeps and polls end at the verb's wall limit.
#[cfg(test)]
pub(crate) mod wasi_wall_tests;
/// The worker side of the artifact query (ADR-0180 D2, D3).
#[cfg(test)]
pub(crate) mod worker_artifact_tests;
/// A real worker whose artifact channel breaks ends at once with no reply (ADR-0180 D4).
#[cfg(test)]
pub(crate) mod worker_channel_break_tests;
/// A real worker holds no cache root, key or compile hand-over, and refuses a half-open artifact channel (ADR-0180 D5).
#[cfg(test)]
pub(crate) mod worker_no_cache_key_tests;
/// ADR-0187: the invocation write scope's parser, layers and the request's own write.
#[cfg(test)]
pub(crate) mod write_scope_tests;
#[cfg(test)]
pub(crate) mod writer_no_read_tests;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
pub(crate) mod object_read_cache_tests;
/// ADR-0108 D7: a `readers:` matcher whose store read failed.
#[cfg(test)]
mod readers_fault_tests;
#[cfg(test)]
pub(crate) mod webhook_replay_tests;

#[cfg(test)]
pub(crate) mod admin_reown_tests;
#[cfg(test)]
pub(crate) mod anchored_definitions_tests;
#[cfg(test)]
pub(crate) mod batch_delete_tests;
#[cfg(test)]
pub(crate) mod blocking_offload_tests;
/// restact#1820: a failed blocking task's text never reaches a problem detail.
#[cfg(test)]
pub(crate) mod blocking_task_detail_1820_tests;
#[cfg(test)]
pub(crate) mod bootstrap_allowlist_tests;
/// A closed read rule is not dropped while objects it may cover are stored.
#[cfg(test)]
mod declared_read_rules_tests;
/// A default-level save stores its object and the shared values beside it together.
#[cfg(test)]
mod default_save_tests;
#[cfg(test)]
pub(crate) mod delegation_advert_tests;
#[cfg(test)]
pub(crate) mod delegation_client_subject_tests;
#[cfg(test)]
pub(crate) mod delegation_edge_tests;
#[cfg(test)]
pub(crate) mod delegation_stamp_tests;
/// The egress and llm refusals carry registered codes.
#[cfg(test)]
pub(crate) mod egress_codes_tests;
#[cfg(test)]
pub(crate) mod failure_authority_tests;
#[cfg(test)]
pub(crate) mod failure_detail_tests;
#[cfg(test)]
pub(crate) mod failure_facet_tests;
#[cfg(test)]
pub(crate) mod failure_operation_tests;
#[cfg(test)]
pub(crate) mod failure_parse_tests;
#[cfg(test)]
pub(crate) mod failure_refresh_tests;
/// Host faults answer `internal` / `unavailable`.
#[cfg(test)]
pub(crate) mod fault_codes_tests;
#[cfg(test)]
pub(crate) mod fault_store_tests;
#[cfg(test)]
pub(crate) mod fenced_record_tests;
#[cfg(test)]
pub(crate) mod grants_exchange_tests;
#[cfg(test)]
pub(crate) mod grants_tests;
/// A write of a property some readers do not see is an event like any other.
#[cfg(test)]
pub(crate) mod hidden_write_event_tests;
/// restact#984: a hook runs the definition its authority was resolved from.
#[cfg(test)]
pub(crate) mod hook_definition_tests;
/// restact#307 (ADR-0120 D8): the hook read-gate tests.
#[cfg(test)]
pub(crate) mod hook_read_gate_tests;
/// The deploy warning for a lifecycle hook its owner could not run.
#[cfg(test)]
mod hook_warning_tests;
#[cfg(test)]
pub(crate) mod idem_runtime_thread_tests;
#[cfg(test)]
pub(crate) mod late_delivery_tests;
#[cfg(test)]
pub(crate) mod late_verdict_tests;
#[cfg(test)]
pub(crate) mod live_floor_tests;
#[cfg(test)]
pub(crate) mod live_lag_gap_tests;
#[cfg(test)]
pub(crate) mod mcp_failed_credential_tests;
#[cfg(test)]
pub(crate) mod mcp_six_tools_tests;
#[cfg(test)]
pub(crate) mod multi_node_mem_tests;
#[cfg(test)]
pub(crate) mod multi_node_repair_tests;
/// A native verb's descriptor advertises its wall and no memory or compute limit.
#[cfg(test)]
pub(crate) mod native_limits_discovery_tests;
pub(crate) mod native_shadow_tests;
/// restact#254 Task C1 (ADR-0111 D4): the `paused` lifecycle-hook tests.
#[cfg(test)]
pub(crate) mod paused_hook_tests;
/// Request content over a size cap answers `payload-too-large`.
#[cfg(test)]
pub(crate) mod payload_too_large_tests;
/// A verb reads back what it is creating.
#[cfg(test)]
mod pending_read_back_tests;
#[cfg(test)]
mod property_max_bytes_tests;
/// restact#311 (ADR-0120 D1/D3/D4/D5): the in-crate publish-integrity tests.
#[cfg(test)]
pub(crate) mod publish_integrity_tests;
/// ADR-0223: which publishes the `publish` list admits.
#[cfg(test)]
mod publish_list_admission_tests;
/// ADR-0223: what a refused publish answers and leaves behind.
#[cfg(test)]
mod publish_list_effects_tests;
/// ADR-0223: the `publish` list of an object's `$policy`, as stored and read back.
#[cfg(test)]
mod publish_list_record_tests;
#[cfg(test)]
mod read_set_filter_tests;
#[cfg(test)]
pub(crate) mod registration_blocking_tests;
pub(crate) mod registration_churn_tests;
#[cfg(test)]
pub(crate) mod registration_read_blocking_tests;
#[cfg(test)]
pub(crate) mod registry_restore_work_tests;
#[cfg(test)]
pub(crate) mod reown_tests;
#[cfg(test)]
pub(crate) mod replay_floor_bus_tests;
#[cfg(test)]
pub(crate) mod replay_floor_prop_tests;
#[cfg(test)]
pub(crate) mod replay_floor_tests;
#[cfg(test)]
pub(crate) mod require_artifact;
#[cfg(test)]
pub(crate) mod same_level_precedence_tests;
#[cfg(test)]
pub(crate) mod schedule_delete_tests;
// restact#612: a write dropped entirely at commit leaves no trace.
#[cfg(test)]
pub(crate) mod dropped_write_tests;
// restactd#1793: a refused batch on the filesystem store leaves none of its rows behind.
#[cfg(test)]
pub(crate) mod fs_batch_commit_tests;
#[cfg(test)]
pub(crate) mod fs_batch_isolation_tests;
#[cfg(test)]
pub(crate) mod fs_batch_rollback_tests;
// restactd#1793: an isolated worker is never killed part-way through its commit.
#[cfg(test)]
pub(crate) mod fs_batch_commit_grace_tests;
#[cfg(test)]
pub(crate) mod http_tests;
#[cfg(test)]
pub(crate) mod invoker_chain_native_tests;
#[cfg(test)]
pub(crate) mod invoker_chain_tests;
// ADR-0127: a `null` member in a data-plane PUT removes that property.
#[cfg(test)]
pub(crate) mod put_null_tests;
// ADR-0148: the object ETag covers $owner and $policy (restactd#252).
#[cfg(test)]
pub(crate) mod etag_policy_tests;
// The matchers of a property ACL over `PUT` and `GET <verb>/props`.
#[cfg(test)]
pub(crate) mod property_acl_matcher_tests;
// `PUT <verb>/code`: the size ceiling, the media type of a replaced script, and `If-Match`.
#[cfg(test)]
pub(crate) mod code_put_tests;
// restactd#2234: object.delete / delete-at / remove-bytes / remove-bytes-at at the verb tier.
#[cfg(test)]
pub(crate) mod object_delete_tests;
// A running verb answers a read by the declaration in force.
// A plain read answers by the declaration in force.
#[cfg(test)]
mod plain_read_rules_batch_tests;
#[cfg(test)]
mod plain_read_rules_page_tests;
#[cfg(test)]
mod plain_read_rules_places_tests;
#[cfg(test)]
mod plain_read_rules_reference_tests;
#[cfg(test)]
mod plain_read_rules_scan_tests;
#[cfg(test)]
mod plain_read_rules_tests;
#[cfg(test)]
mod plain_read_rules_trees_tests;
#[cfg(test)]
mod plain_read_rules_turns_tests;
#[cfg(test)]
mod running_read_rules_case_tests;
#[cfg(test)]
mod running_read_rules_change_tests;
#[cfg(test)]
mod running_read_rules_moment_tests;
#[cfg(test)]
mod running_read_rules_policy_node_tests;
#[cfg(test)]
mod running_read_rules_policy_tests;
#[cfg(test)]
mod running_read_rules_stored_tests;
#[cfg(test)]
mod running_read_rules_tests;
#[cfg(test)]
mod running_read_rules_turns_tests;
// A running verb's write is judged by the declarations in force when it is stored.
#[cfg(test)]
pub(crate) mod running_write_rules_tests;
// A cascading object DELETE over an elevated verb, and the authority the cascade needs (ADR-0217).
#[cfg(test)]
pub(crate) mod elevated_delete_tests;
// The order of the steps of an object delete under strict binding.
#[cfg(test)]
pub(crate) mod delete_order_tests;
// object.update-at / update-at-if: a write only to an object that exists, never a create.
#[cfg(test)]
pub(crate) mod object_update_tests;
// ADR-0127: object.remove / object.remove-at at the verb tier.
#[cfg(test)]
pub(crate) mod object_remove_tests;
// A write refused under a declared `acl` or `final` ends the verb's frame.
#[cfg(test)]
mod refused_property_write_tests;
// A write refused when the call commits ends the call.
#[cfg(test)]
mod commit_refusal_tests;
// `@`-prefixed property names are reserved everywhere, as `$` names are.
#[cfg(test)]
pub(crate) mod origin_guard_tests;
#[cfg(test)]
pub(crate) mod ownership_tests;
#[cfg(test)]
pub(crate) mod reserved_at_tests;
/// ADR-0047: writes running while an admin reset wipes the store.
#[cfg(test)]
pub(crate) mod reset_in_flight_write_tests;
#[cfg(test)]
pub(crate) mod transport_guard_tests;
// restact#622: a JSON request body with a repeated member name is refused 400.
#[cfg(test)]
pub(crate) mod ancestry_guard_tests;
#[cfg(test)]
pub(crate) mod anchor_delete_tests;
/// A delete gives no object new readers, and replay stops where the readers change (ADR-0226).
#[cfg(test)]
mod handed_down_delete_tests;
/// The matcher `inherited` in an object's own `read` list (ADR-0062).
#[cfg(test)]
mod inherited_matcher_tests;
/// An operator's object write asks before it runs another's accessor (ADR-0031).
#[cfg(test)]
mod operator_accessor_tests;
// restactd#2262: a creation below a marked anchor and the anchor's delete take turns.
#[cfg(test)]
pub(crate) mod anchor_create_race_tests;
// restactd#2329: a creation holds its missing parents against their creation.
#[cfg(test)]
pub(crate) mod creation_parent_lock_tests;
#[cfg(test)]
pub(crate) mod ijson_tests;
// ADR-0149: a deploy under an accessor name carries the accessor-name notice.
#[cfg(test)]
pub(crate) mod accessor_name_warning_tests;
/// restactd#722: reclaiming data blobs that no object references any more (store level).
#[cfg(test)]
pub(crate) mod blob_gc_tests;
mod creation_admission_cache_tests;
mod creation_rules_no_subject_tests;
mod creation_rules_tests;
#[cfg(test)]
pub(crate) mod cron_tests;
/// The parsed size of a verb's declarations is capped when they are written (restactd#2360).
#[cfg(test)]
mod declaration_cap_tests;
#[cfg(test)]
pub(crate) mod dot_segment_tests;
/// restactd#2414: a write over an object cap answers a non-reader as at an absent path.
#[cfg(test)]
mod hidden_size_cap_tests;
/// A document's value and non-empty-object counts are bounded.
#[cfg(test)]
pub(crate) mod json_ceiling_tests;
/// The parsed size of an /mcp body is charged to the request's body budget.
#[cfg(test)]
pub(crate) mod json_parse_charge_tests;
/// The owner every spawned test process goes through, shared with the integration tests.
#[cfg(test)]
pub(crate) mod kill_on_drop;
#[cfg(test)]
pub(crate) mod large_source_warning_tests;
/// One leading '/' in a route or object path is read as the name without it.
#[cfg(test)]
pub(crate) mod leading_slash_tests;
/// restactd#937: a U+0000 in a read-side parameter answers like Mem and Fs on every store.
#[cfg(test)]
pub(crate) mod nul_937_tests;
/// restactd#863: U+0000 is refused on every write surface, on every store.
#[cfg(test)]
pub(crate) mod nul_refusal_tests;
/// restact#391: the per-owner object-count cap, end to end over the host's write sites.
#[cfg(test)]
pub(crate) mod object_count_tests;
/// The parsed size of an object is capped when it is written (restactd#2360).
#[cfg(test)]
pub(crate) mod object_parsed_cap_tests;
#[cfg(test)]
mod object_parsed_limit_tests;
/// The parsed-size estimate agrees with resident memory (restactd#2360).
#[cfg(test)]
mod parsed_memory_tests;
/// The object path cap (1024 bytes) on every route and store.
#[cfg(test)]
pub(crate) mod path_cap_tests;
/// ADR-0234: a new path holds no hidden character.
#[cfg(test)]
mod path_characters_tests;
/// restactd#2334: creating an object deeper than 32 segments is refused, on every channel.
#[cfg(test)]
pub(crate) mod path_depth_tests;
mod refused_write_lock_tests;
#[cfg(test)]
pub(crate) mod route_query_prefix_tests;
/// `owner` on seeded content and a caller without a subject.
#[cfg(test)]
mod seeded_owner_tests;
// restact#1017: a data-plane PUT that creates answers 201, a replace 204.
#[cfg(test)]
pub(crate) mod put_create_tests;
/// The serde_json raw-value member name is refused on every write surface and in every strict parse.
#[cfg(test)]
pub(crate) mod raw_value_key_tests;
#[cfg(test)]
pub(crate) mod reserved_external_subject_tests;
#[cfg(test)]
pub(crate) mod root_scope_matrix_tests;
#[cfg(test)]
pub(crate) mod sec_principal_tests;
/// RUSTSEC-2026-0650: nested RawValue members parse without overflowing the stack.
#[cfg(test)]
pub(crate) mod serde_json_nesting_tests;
/// ADR-0221: site checks on the answers of plain actions.
#[cfg(test)]
pub(crate) mod site_checks_action_tests;
/// Site checks on results and raised errors, in process.
#[cfg(test)]
pub(crate) mod site_checks_error_tests;
#[cfg(test)]
pub(crate) mod site_checks_event_limit_tests;
/// ADR-0221: site checks on the events streams send.
#[cfg(test)]
pub(crate) mod site_checks_event_tests;
#[cfg(test)]
pub(crate) mod site_checks_guard_tests;
#[cfg(test)]
pub(crate) mod site_checks_http_tests;
/// Site checks on the values a listing returns or filters on, and preparations on `:get` (ADR-0221).
pub(crate) mod site_checks_listing_tests;
/// Site checks on plain reads of stored objects.
#[cfg(test)]
pub(crate) mod site_checks_object_tests;
#[cfg(test)]
pub(crate) mod site_checks_prepare_tests;
#[cfg(test)]
pub(crate) mod site_checks_read_tests;
/// ADR-0221: site-check registration, coverage and order.
#[cfg(test)]
pub(crate) mod site_checks_registry_tests;
/// Site checks on what an HTTP verb answers.
#[cfg(test)]
pub(crate) mod site_checks_response_tests;
#[cfg(test)]
pub(crate) mod site_checks_result_tests;
#[cfg(test)]
pub(crate) mod site_checks_support;
#[cfg(test)]
pub(crate) mod site_checks_time_tests;
#[cfg(test)]
pub(crate) mod source_validate_budget_tests;
/// restactd#183: the per-owner storage residency quota at the data plane and the embedding API.
#[cfg(test)]
pub(crate) mod storage_quota_tests;
#[cfg(test)]
pub(crate) mod verb_alias_1482_tests;
/// restactd#737: native, Wasm, facet, executor and discovery cells for `verb-not-deployed`
/// (the JavaScript and Python cells are a child of `delegation_stamp_tests`).
#[cfg(test)]
pub(crate) mod verb_not_deployed_host_tests;
/// restactd#2162: the merged verb policy is bounded by the per-action caps (400, never 413).
#[cfg(test)]
pub(crate) mod verb_policy_bound_tests;
/// restactd#988: the per-owner deployed-verb cap (`RESTACT_QUOTA_VERBS`), over every creation entry.
#[cfg(test)]
pub(crate) mod verb_quota_tests;
// restact#419 / #199: custom-route credential refusal and the /act shadowing refusal.
#[cfg(test)]
pub(crate) mod custom_route_credential_tests;
// #1092: the split core's host rules (Read-Set gating, delegated aud refusal, on[A-Z] hook
// names, `?input=`). Written FIRST (TDD).
#[cfg(test)]
pub(crate) mod core_rules_1092_tests;
// #1153: an unrecognised deploy parameter is refused 400 invalid-input.
#[cfg(test)]
pub(crate) mod strict_deploy_params_1153_tests;
// A verb definition under a coupled binding mode needs write authority over the object, not only ownership.
#[cfg(test)]
pub(crate) mod binding_write_gate_1834_tests;

// The HTTP-verb switches, the ceiling, the deployment record and the deploy parameters.
#[cfg(test)]
pub(crate) mod http_verb_deploy_tests;

// The stamped `requires`, the off switch and the boot lines.
#[cfg(test)]
pub(crate) mod http_verb_off_switch_tests;

// A deploy refusal caused by one query parameter names it in `errors[]`.
#[cfg(test)]
pub(crate) mod deploy_refusal_parameter_tests;

// A declared call's kind is recorded at the caller's write; the `calls` parse.
#[cfg(test)]
pub(crate) mod call_edge_kind_tests;

// Declared grants survive a code-only replacement, a policy write and a rollback.
#[cfg(test)]
pub(crate) mod declared_grants_1947_tests;

// An omitted grant flag: what it grants, what a replacement keeps, what the deploy answer says (ADR-0205).
#[cfg(test)]
mod explicit_allow_2252_tests;
mod request_in_flight_tests;
// A representation chosen by `Accept`: `Vary` and the validator (draft §Caching and conditional requests).
#[cfg(test)]
mod vary_accept_tests;

// The JavaScript runner's `handle`, `request` and `response` over HTTP.
#[cfg(test)]
pub(crate) mod http_verb_js_tests;
// The Python tier's `handle`, `request` and `response` (ADR-0161 D16).
#[cfg(test)]
pub(crate) mod http_verb_py_tests;

// An HTTP verb fired by a hook, schedule or subscription, or dispatched as an accessor (ADR-0161 D15).
#[cfg(test)]
pub(crate) mod http_verb_entries_tests;

// Discovery and OpenAPI for HTTP-shaped verbs: `service.httpVerbs`, `httpVerb`, the worlds and the statuses.
#[cfg(test)]
pub(crate) mod http_verb_discovery_tests;
pub(crate) mod http_verb_query_tests;
// Compiles only once host/src/query_params.rs exists.
pub(crate) mod query_params_tests;

// Webhook verification at deployment.
#[cfg(test)]
pub(crate) mod http_verb_verify_deploy_tests;

// The webhook verifier pipeline through the host (ADR-0161 D17 to D21).
#[cfg(test)]
pub(crate) mod webhook_verify_tests;

/// restactd#1099 (ADR-0157): binary writes publish lifecycle events and fire hooks.
#[cfg(test)]
pub(crate) mod binary_reaction_tests;
/// restactd#1690: blob reads are bounded by their class ceiling.
#[cfg(test)]
pub(crate) mod blob_bounded_tests;
/// restact#571: the index load reads each distinct blob at most once.
#[cfg(test)]
pub(crate) mod blob_read_tests;
#[cfg(test)]
pub(crate) mod blob_repair_tests;
/// restact#227: uploaded verbs write binary object values (`set-bytes` / `set-bytes-at`).
#[cfg(test)]
pub(crate) mod blob_write_tests;
/// ADR-0119 D1-D6: the verified compile cache (in-process).
#[cfg(test)]
pub(crate) mod compile_cache_tests;
/// A conditional read of a binary value loads the bytes only for an answer that needs them.
#[cfg(test)]
mod conditional_binary_read_tests;
/// restact#986: the memory cap bounds the invocation's total, not each memory.
#[cfg(test)]
pub(crate) mod invocation_memory_tests;
#[cfg(test)]
pub(crate) mod link_at_deploy_tests;
#[cfg(test)]
pub(crate) mod object_read_tier_tests;
/// #1159: the `requires` deploy parameter and the `requiresFeatures` descriptor member.
#[cfg(test)]
pub(crate) mod requires_features_1159_tests;
#[cfg(test)]
pub(crate) mod requires_invoke_paths_tests;
/// restactd#1816: a worker's restore reads no deployed code it does not run; every writer records the kind.
#[cfg(test)]
pub(crate) mod restore_blob_read_tests;
/// A guest wasm stack overflow is a resource-limit problem, not `500 trap`.
#[cfg(test)]
pub(crate) mod stack_overflow_tests;
/// restact#204: create-only and verb policy writes across two PostgreSQL nodes.
#[cfg(test)]
pub(crate) mod verb_section_pg_tests;
/// restact#626: a stored verb that no longer links answers 500 `verb-unlinkable`.
#[cfg(test)]
pub(crate) mod verb_unlinkable_tests;
/// The wasm-runner's compiler-memory contract against restactd's own compile child.
#[cfg(test)]
pub(crate) mod wasm_runner_compile_parity_tests;
/// The wasm-runner's import-policy vector against restactd's own import functions.
#[cfg(test)]
pub(crate) mod wasm_runner_policy_tests;
#[cfg(test)]
pub(crate) mod wasm_threads_tests;
/// A damaged object index under process isolation: the worker still opens.
#[cfg(test)]
pub(crate) mod worker_damaged_index_tests;
/// A worker that cannot open the store answers a store fault; a broken spawn, or one without its write locks, does not.
#[cfg(all(test, unix))]
pub(crate) mod worker_start_failure_tests;

/// ADR-0100 B.5 — the span-tree / facade / exfiltration-battery tests.
/// A SIBLING of `http_tests`, not
/// a submodule of it, so it reuses that module's `pub(crate)` state builders
/// (`fresh_state`, `mk_state`, `with_egress`, `with_secrets`,
/// `fresh_state_egress_configured`) the same way `mcp_facet`'s own tests do
/// — see `http_tests.rs`'s doc comments on those functions. `allow(dead_code)`
/// at the module boundary (not inside the pinned file itself, which this
/// task's brief holds unedited): `get_as` is request-plumbing this RED-pinned
/// harness ships ahead of every test that will need a bearer-authenticated
/// GET, not dead scaffolding to trim.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod spans_tests;

#[cfg(test)]
pub(crate) mod store_children_tests;

#[cfg(test)]
pub(crate) mod shape_cost_tests;

#[cfg(test)]
pub(crate) mod shape_wall_tests;

#[cfg(test)]
pub(crate) mod wall_rig;

/// A verb's query page fits the verb's memory.
#[cfg(test)]
pub(crate) mod query_page_memory_tests;
#[cfg(test)]
pub(crate) mod query_prefix_grammar_tests;

#[cfg(test)]
pub(crate) mod query_wall_tests;

#[cfg(test)]
pub(crate) mod store_query_deadline_tests;

/// The worker confinement plan (ADR-0177): the pure ruleset plan, and a re-exec'd probe child under the real kernel domain.
#[cfg(test)]
pub(crate) mod confine_tests;

/// ADR-0173: pairwise caller identity: derivation vectors, the key and its id, the boot matrix, the settings.
#[cfg(test)]
pub(crate) mod identity_key_tests;

/// ADR-0233: events that only the streams open at that moment receive, and that the host never stores.
#[cfg(test)]
pub(crate) mod ephemeral_event_tests;
/// ADR-0175: the blocking-read limiter, its parse and the covered surfaces.
#[cfg(test)]
pub(crate) mod read_limiter_tests;
/// ADR-0181: `set-subject` needs the caller's consent unless the frame is on an owner-rooted chain.
#[cfg(test)]
pub(crate) mod set_subject_consent_tests;
/// ADR-0173 D7: `set-subject` / `set-subject-at` write the real subject; the anonymous differential.
#[cfg(test)]
pub(crate) mod set_subject_tests;
pub(crate) mod sse_event_gate_tests;
/// ADR-0144: one account's and the anonymous callers' shares of the open event streams.
#[cfg(test)]
pub(crate) mod sse_share_tests;
/// `If-Match` on `POST /act/modules` against the `deploymentTag`.
#[cfg(test)]
pub(crate) mod verb_conditional_deployment_tests;
/// ADR-0206: the `meta` body (route/verb equal the discovery entry, grants, limits, owner) and `HEAD` on verb properties.
#[cfg(test)]
pub(crate) mod verb_meta_2229_tests;

/// ADR-0187: the invocation write scope across the isolation worker, an async operation and an idempotent replay.
#[cfg(test)]
pub(crate) mod write_scope_wire_tests;

/// restact#1511 B5: the framed query/answer channel between an isolation parent and its worker.
#[cfg(test)]
pub(crate) mod frames_tests;

/// A stored blob read with no bound, for tests that inspect what a store holds. Production reads always pass a
/// class ceiling, so this exists only here.
#[cfg(test)]
pub(crate) trait BlobUnbounded {
    fn blob_unbounded(&self, sha256: &str) -> std::io::Result<Option<Vec<u8>>>;
}

#[cfg(test)]
impl<T: crate::store::Store + ?Sized> BlobUnbounded for T {
    fn blob_unbounded(&self, sha256: &str) -> std::io::Result<Option<Vec<u8>>> {
        Ok(match self.get_blob_bounded(sha256, u64::MAX)? {
            crate::store::BlobRead::Found(b) => Some(b),
            crate::store::BlobRead::Missing => None,
            crate::store::BlobRead::TooLarge { .. } => unreachable!("no blob exceeds u64::MAX"),
        })
    }
}
/// The object index log's format (#2357).
#[cfg(test)]
pub(crate) mod object_log_tests;
// `FsStore` on the object index log (#2357).
#[cfg(test)]
pub(crate) mod fs_object_log_tests;
// The path set a listing holds (ADR-0218).
#[cfg(test)]
pub(crate) mod path_set_tests;
// Characterisation of the upload and PUT refusals the seeding validators share (ADR-0193 D15).
#[cfg(test)]
pub(crate) mod write_rules_char_tests;
// The lists of an object `$policy`: refusals, the read-backs and stored records.
#[cfg(test)]
pub(crate) mod policy_list_tests;
// `prop:` over a list, and the write ban on a list the object's own `$policy` names (ADR-0042).
#[cfg(test)]
pub(crate) mod member_list_tests;
// The lists a `$policy` on somebody else's object names (ADR-0031).
#[cfg(test)]
pub(crate) mod foreign_policy_tests;
/// An object with a `$policy` and no `$owner` obeys its own rule (ADR-0111).
#[cfg(test)]
pub(crate) mod ownerless_policy_tests;
// The write core's `$policy` rule, as an embedder's route meets it.
#[cfg(test)]
pub(crate) mod policy_core_tests;
// The seed apply's order, ownership, hashing and log targets (ADR-0193 D3, D7, D12).
#[cfg(test)]
pub(crate) mod seed_apply_tests;

/// `Allow` on a verb path names the methods the path serves.
#[cfg(test)]
mod allow_head_tests;
/// Who may create below a folder (`$policy.create`).
#[cfg(test)]
mod create_permission_tests;
mod creation_allow_tests;
/// What a creator may do below a folder (`$policy` matcher `creator`).
#[cfg(test)]
mod creator_permission_tests;
/// Which forms of `$policy.inherit` a write may carry.
#[cfg(test)]
mod inherit_form_tests;
/// The `@shared` state a delete clears at its object's path and at the patterns anchored there.
#[cfg(test)]
pub(crate) mod leftover_state_tests;
/// Who finds an object, apart from who reads it (`$policy.list`).
#[cfg(test)]
mod list_permission_tests;
/// Whom a deployment asks an embedder's secret lookup for (ADR-0087).
#[cfg(test)]
mod lookup_gate_tests;
/// A policy write refused for its stored code answers as a deploy does, not as a store fault.
#[cfg(test)]
mod policy_write_graph_tests;
/// Who may read an object without a rule, one table over every read interface.
#[cfg(test)]
mod read_resolver_tests;
mod registration_allow_tests;
/// Secrets at /secrets/<name> (ADR-0087).
#[cfg(test)]
pub(crate) mod secrets_rig;
#[cfg(test)]
pub(crate) mod secrets_tests;

/// A read of two rows takes both from one save, on every coordinator.
#[cfg(test)]
mod lock_mark_read_tests;
#[cfg(test)]
mod lock_mark_tests;
