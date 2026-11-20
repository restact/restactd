# Poll inventory (ADR-0182, #1349)

Every loop or bulk call in the vendored QuickJS that the patch series audited, with its status. Line numbers are at the base commit
(rquickjs-sys 0.14.0, quickjs-ng 0.16.2, as pinned in `SOURCE`); the patched tree has moved them. Classes: V (unbounded virtual
length), Q (quadratic or worse in a heap-bounded input), L (linear in a heap-bounded input), P (already polled), C (constant-bounded).
Status words: "polled by NNNN" (the loop reaches the handler within bounded work), "charged after the call" (a leaf that cannot return
an error debits the counter and the enclosing loop polls), "constant-bounded", "follow-up #N" (open issue). Every polled row names its
test cells in `host/tests/js_runner_builtin_deadline.rs`; `host/tests/data/quickjs-differential/` and `js_runner_cost.rs` cover results and cost.

| Site | File:line (base) | Patch | Class | Status | Test cells |
|---|---|---|---|---|---|
| js_array_includes / indexOf / lastIndexOf fast arrays | quickjs.c:43774 | 0003, 0006 | L | polled by 0003 (backport #1791), weighted by 0006 | `array_includes_long_strings_in_a_loop`, `array_includes_mixed_strings_in_a_loop`, `array_indexof_long_strings_in_a_loop`, `array_lastindexof_long_strings_in_a_loop` |
| js_array_copyWithin, js_array_reverse, js_array_join, js_array_sort | quickjs.c:44030 | 0004, 0006 | L | polled by 0004 (backport #1756) | `array_join_in_a_loop`, `arraylike_copywithin`, `arraylike_reverse`, `arraylike_splice`, `arraylike_splice_delete_in_a_loop`, `join_long_strings_in_a_loop` (+15) |
| js_array_slice (slice and splice, fast path) | quickjs.c:44323 | 0004 | L | polled by 0004 | `arraylike_splice`, `arraylike_splice_delete_in_a_loop`, `fast_slice_in_a_loop` |
| js_json_parse / json_parse_value | quickjs.c:51317 | 0005 | Q | polled by 0005 (backport #1857) | `json_parse_33_long_strings_in_a_loop`, `json_parse_in_a_loop`, `json_parse_long_keys_in_a_loop`, `json_parse_long_strings_in_a_loop`, `json_parse_rope_in_a_loop`, `json_parse_small_in_a_loop` |
| JS_JSONStringify, js_json_to_str | quickjs.c:51693 | 0005, 0015 | Q | polled by 0005 and 0015 (replacer list) | `json_stringify_empty_replacer_array_in_a_loop`, `json_stringify_long_similar_keys_in_a_loop`, `json_stringify_property_list_members`, `json_stringify_property_list_walk`, `json_stringify_replacer_array_tiny_in_a_loop`, `json_stringify_replacer_keys_in_a_loop` (+1) |
| js_typed_array_set_internal (from an array-like), js_typed_array_sort | quickjs.c:59981 | 0005 | L | polled by 0005 | `sort_of_100k_denormal_doubles`, `sort_of_100k_doubles`, `sort_of_100k_huge_doubles`, `sort_of_100k_numbers`, `sort_of_100k_short_strings`, `sort_of_100k_tiny_doubles` (+2) |
| js_string_indexOf, lastIndexOf, includes, startsWith/endsWith | quickjs.c:47355 | 0007 | Q | polled by 0007 (chunked search, weighted) | `string_includes_quadratic`, `string_includes_tiny_in_a_loop`, `string_includes_wide_char_in_ascii_in_a_loop`, `string_indexof_absent_in_a_loop`, `string_indexof_char_absent_in_a_loop`, `string_indexof_char_found_in_a_loop` (+16) |
| js_string_split, js_string_replace (string pattern), replaceAll | quickjs.c:47787 | 0007 | Q | polled by 0007 | `string_replace_dense_in_a_loop`, `string_replace_dense_wide_in_a_loop`, `string_replace_quadratic`, `string_replace_tiny_in_a_loop`, `string_replace_wide_char_in_ascii_in_a_loop`, `string_replaceall_empty_in_a_loop` (+16) |
| js_string_compare, js_string_rope_compare, js_string_eq (long operands) | quickjs.c:5162 | 0008 | V | debited by 0008 (a leaf cannot return an error: one compare of two strings over about 450 KB is still one stretch, #1489) | `string_compare_long_in_a_loop`, `string_compare_mixed_in_a_loop`, `string_equals_long_in_a_loop`, `string_equals_mixed_in_a_loop`, `string_equals_tiny_in_a_loop`, `string_less_tiny_in_a_loop` (+2) |
| js_string_repeat | quickjs.c:48038 | 0009 | L | polled by 0009 | `string_repeat_in_a_loop`, `string_repeat_long_wide_in_a_loop`, `string_repeat_one_char_in_a_loop`, `string_repeat_tiny_in_a_loop`, `string_repeat_two_chars_in_a_loop`, `string_repeat_wide_in_a_loop` |
| js_string_pad | quickjs.c:47967 | 0009 | L | polled by 0009 | `string_padend_1m_wide_this_in_a_loop`, `string_padend_huge_this_into_wide_in_a_loop`, `string_padend_long_filler_into_wide_in_a_loop`, `string_padend_long_this_in_a_loop`, `string_padend_long_this_into_wide_in_a_loop`, `string_padend_long_wide_this_in_a_loop` (+19) |
| js_bigint_mul, js_bigint_divrem, js_bigint_to_string1, js_bigint_from_string, JS_StringToBigInt | quickjs.c:12890 | 0010 | Q | polled by 0010 (limb steps windowed; a power-of-two text a chunk of 2,048 digits at a time); BigInt(string) over about 400k characters and Number(text) stay single stretches | `bigint_divide`, `bigint_divide_negatives_small_by_huge`, `bigint_divide_one_limb`, `bigint_divide_small_by_huge`, `bigint_divide_small_by_two_limbs`, `bigint_divide_tiny_in_a_loop` (+33) |
| unicode_normalize, sort_cc (libunicode.c), js_string_localeCompare, js_string_normalize | libunicode.c:1049 | 0011 | L | polled by 0011 | `string_locale_compare_long_latin1`, `string_locale_compare_marks`, `string_locale_compare_tiny_in_a_loop`, `string_locale_compare_very_long_latin1`, `string_normalize`, `string_normalize_ascii_tiny_in_a_loop` (+14) |
| JS_IteratorNext2 fast path (every native consumer of a builtin iterator) | quickjs.c:16982 | 0012 | V | polled by 0012 (one weighted poll per step) | `for_of_tiny_in_a_loop`, `iterator_drop_arraylike`, `iterator_drop_tiny_in_a_loop`, `iterator_includes_arguments`, `iterator_includes_arraylike`, `iterator_includes_fast_array` (+15) |
| lre_exec steps, back-reference compares (libregexp.c), JS_RegExpDelete, the Symbol.match/split/replace collect loops | libregexp.c:3386 | 0013 | Q | polled by 0013; short back-references and long literal runs are uncharged (#1504) | `control_regexp_backtracking`, `regexp_back_reference`, `regexp_back_reference_tiny_in_a_loop`, `regexp_match_all_tiny_in_a_loop`, `regexp_match_collect_loop`, `regexp_match_global_tiny_in_a_loop` (+10) |
| js_string___GetSubstitution, the `$<` rescan | quickjs.c:47566 | 0014 | Q | polled by 0014; value copies are charged after the copy (heap-bounded) | `substitution_long_copy_short_pattern`, `substitution_named_group_dense`, `substitution_named_group_tiny_in_a_loop`, `substitution_no_dollar_long`, `substitution_per_match_output`, `substitution_per_match_tiny_in_a_loop` (+9) |
| js_regexp_Symbol_replace, the loop that builds the output | quickjs.c:50365 | 0014, 0019 | Q | polled by 0014 per 32 results; 0019 weights each result at 12 units (4,000 to 11,000 fuel a result, a function replacer the dearest) | `regexp_replace_global_plain_in_a_loop`, `regexp_replace_global_tiny_in_a_loop`, `regexp_replace_collect_loop`, `regexp_replace_global_over_a_growing_heap`, `regexp_replace_global_function_over_a_growing_heap` |
| js_arena_free (a block freed, an arena emptied): every builtin that allocates and frees one small block a step | quickjs.c:1843 | 0020 | L | each size class keeps one empty arena, so the loop no longer builds and releases a 4 KiB arena (about 2,300 fuel) a pass at some counts of live blocks; steps stay as cheap as their work | `set_of_wide_string_over_a_growing_heap`, `regexp_replace_global_over_a_growing_heap` |
| js_proxy_get_own_property_names (duplicate and invariant checks) | quickjs.c:52694 | 0016 | Q | polled by 0016 | `proxy_own_keys_duplicate_check`, `proxy_own_keys_invariant_check`, `proxy_own_keys_invariant_tiny_in_a_loop`, `proxy_own_keys_lookup_of_extensible_target`, `proxy_own_keys_tiny_in_a_loop` |
| JS_GetOwnPropertyNames2 / Object.keys of a plain object | quickjs.c:41535 | 0016 | L | linear leaf, charged by 0016 for proxies only; a plain object is heap-bounded (about 1,750 fuel a key) | `object_keys_of_a_large_object` |
| js_array_buffer_constructor3 (the zeroing of a new buffer) | quickjs.c:59062 | 0017 | L | charged by 0017 a piece of 1 MiB at a time (see Residuals) | `arraybuffer_resize_in_a_loop`, `arraybuffer_resize_tiny_in_a_loop`, `typedarray_fill_in_a_loop`, `typedarray_fill_tiny_in_a_loop`, `typedarray_fill_wide_elements_in_a_loop`, `typedarray_set_typedarray_in_a_loop` (+1) |
| js_array_buffer_slice, js_array_buffer_resize, js_array_buffer_transfer | quickjs.c:59519 | 0017 | L | charged by 0017: before the work where it can be refused, after it where the buffers are consistent only then; a grow is zeroed in pieces of 1 MiB (the source of a transfer keeps its length meanwhile); the allocator's own copy is not charged (#1578) | `arraybuffer_resize_in_a_loop`, `arraybuffer_resize_tiny_in_a_loop`, `arraybuffer_slice_in_a_loop`, `arraybuffer_slice_tiny_in_a_loop`, `arraybuffer_transfer_in_a_loop`, `arraybuffer_transfer_tiny_in_a_loop` |
| js_typed_array_fill | quickjs.c:60456 | 0017 | L | polled by 0017 (a chunk of 2,048 elements, charged by elements stored) | `typedarray_fill_in_a_loop`, `typedarray_fill_tiny_in_a_loop`, `typedarray_fill_wide_elements_in_a_loop`, `typedarray_fill_then_includes_in_a_loop`, `typedarray_new_then_indexof_in_a_loop` |
| js_typed_array_indexOf / lastIndexOf / includes | quickjs.c:60616 | 0017 | L | polled by 0017 (a chunk of 2,048 elements, charged up to the hit; memchr for bytes) | `typedarray_includes_in_a_loop`, `typedarray_includes_tiny_in_a_loop`, `typedarray_indexof_in_a_loop`, `typedarray_indexof_tiny_in_a_loop`, `typedarray_lastindexof_in_a_loop`, `typedarray_lastindexof_tiny_in_a_loop` |
| js_typed_array_reverse | quickjs.c:60999 | 0017 | L | polled by 0017 (out of line in chunks of swaps from 262,144 elements; a shorter one is charged once) | `typedarray_reverse_in_a_loop`, `typedarray_reverse_tiny_in_a_loop` |
| js_typed_array_with, js_typed_array_constructor_ta (same type: `new T(ta)`, `toReversed`, `toSorted`) | quickjs.c:60124, 61732 | 0017 | L | charged by 0017 by bytes copied, in pieces of 1 MiB; the element loops of a constructor from another type and of `with`'s write are follow-up #1474 | `typedarray_with_one_call_at_the_heap_maximum`, `typedarray_with_in_a_loop`, `typedarray_new_from_typedarray_one_call_at_the_heap_maximum`, `typedarray_new_from_typedarray_in_a_loop`, `typedarray_to_reversed_one_call_at_the_heap_maximum` |
| js_typed_array_copyWithin, set (same type), slice | quickjs.c:60413, 59981, 61082 | 0017 | L | charged by 0017 by bytes moved, in pieces of 1 MiB (see Residuals) | `typedarray_copywithin_in_a_loop`, `typedarray_copywithin_tiny_in_a_loop`, `typedarray_set_typedarray_in_a_loop`, `typedarray_set_typedarray_tiny_in_a_loop`, `typedarray_slice_in_a_loop`, `typedarray_slice_tiny_in_a_loop` |
| js_string_isWellFormed, js_string_toWellFormed | quickjs.c:47280 | 0018 | L | polled by 0018 (chunks of 2,048; the copy of toWellFormed over 32,768 characters is chunked too; a lone surrogate it replaces is charged beside the character) | `string_is_well_formed_tiny_in_a_loop`, `string_is_well_formed_wide_long`, `string_to_well_formed_tiny_in_a_loop`, `string_to_well_formed_wide_long`, `string_to_well_formed_lone_lead_long`, `string_to_well_formed_lone_trail_long` |
| js_string_trim (trimStart, trimEnd, trim) | quickjs.c:48082 | 0018 | L | polled by 0018 (first chunk charged once; a longer run in js_string_trim_run; a white space of U+0100 or above is charged five times an 8-bit one) | `string_trim_end_long`, `string_trim_start_long`, `string_trim_tiny_in_a_loop`, `string_trim_one_chunk_in_a_loop`, `string_trim_start_wide_space_long`, `string_trim_end_wide_space_long`, `string_trim_end_line_separator_long` |
| js_string_toLowerCase / toUpperCase | quickjs.c:48237 | 0018 | L | polled by 0018 (150 fuel a character, 640 when the chunk holds a character that is not ASCII: the table search and up to three characters out) | `string_to_lower_case_tiny_in_a_loop`, `string_to_lower_case_wide_long`, `string_to_upper_case_long`, `string_to_upper_case_tiny_in_a_loop`, `string_to_upper_case_latin1_long`, `string_to_lower_case_latin1_long`, `string_to_upper_case_sharp_s_long`, `string_to_upper_case_ligature_long`, `string_to_upper_case_three_wide_long`, `string_to_lower_case_kelvin_long` |
| test_final_sigma (the final-sigma test of a U+03A3 in toLowerCase) | quickjs.c:48133 | 0018 | L | polled by 0018: 3,000 fuel a call, and the case-ignorable characters it skips either side (1,500 fuel each) in chunks of 512 | `string_to_lower_case_sigma_pairs_long`, `string_to_lower_case_sigmas_long`, `string_to_lower_case_sigma_after_marks_long`, `string_to_lower_case_sigma_after_apostrophes_long`, `string_to_lower_case_sigma_before_apostrophes_long` |
| js_global_escape, js_global_unescape | quickjs.c:57163 | 0018 | L | polled by 0018 (escape: 590 fuel a character, the memchr over its 69-byte set at its worst; unescape: a `%` it cannot decode is charged beside the character) | `global_escape_long`, `global_escape_tiny_in_a_loop`, `global_unescape_long`, `global_unescape_tiny_in_a_loop`, `global_escape_end_of_the_set_long`, `global_escape_wide_long`, `global_escape_latin1_long`, `global_unescape_bad_sequences_long`, `global_unescape_lone_percent_long` |
| js_global_encodeURI / encodeURIComponent, js_global_decodeURI / decodeURIComponent | quickjs.c:57098 | 0018 | L | polled by 0018 (encode: a character below U+0100 that is not a letter or digit is charged beside the read, for the memchr scans) | `decode_uri_component_long`, `decode_uri_component_tiny_in_a_loop`, `decode_uri_long`, `decode_uri_tiny_in_a_loop`, `encode_uri_component_long`, `encode_uri_component_tiny_in_a_loop` (+2), `encode_uri_component_marks_long`, `encode_uri_reserved_long`, `encode_uri_latin1_long` |
| js_regexp_escape, js_regexp_get_source | quickjs.c:49620 | 0018 | L | polled by 0018 (RegExp.escape in chunks of 512, since a character it writes through snprintf costs up to 2,900 fuel; the `\x`, `\u`, underscore and wide-character classes are weighted separately) | `regexp_escape_in_a_loop`, `regexp_escape_long`, `regexp_escape_tiny_in_a_loop`, `regexp_source_long_in_a_loop`, `regexp_source_tiny_in_a_loop`, `regexp_escape_wide_long`, `regexp_escape_wide_mid_long`, `regexp_escape_cjk_long`, `regexp_escape_wide_space_long`, `regexp_escape_hex_long`, `regexp_escape_underscore_long` |
| js_linearize_string_rope (flattening a rope) | quickjs.c:5391 | 0018 | L | charged by 0018 after the copy (heap-bounded) at the rate of its width: 1 fuel a character of 8-bit text, 36 of wide text (measured 16 when every leaf is wide, 36 when an 8-bit leaf is widened). A loop of flattens is therefore bounded; one flatten is still a single stretch, past 10M at about 256 Ki characters of mixed width or 512 Ki of wide text (#1489); the weight 36 leaves a thin margin for an 8-bit leaf of 64-128 Ki widened by one wide character (about 42 a character) | `rope_flatten_8_bit_in_a_loop`, `rope_flatten_wide_in_a_loop`, `rope_flatten_mixed_width_in_a_loop`, `string_to_upper_case_long`, `string_trim_end_long`, `string_trim_start_long` |

## Found by the audit and not polled (follow-ups)

| Site | File:line (base) | Class | Status |
|---|---|---|---|
| `string_buffer_widen`, in every StringBuffer builtin (a late wide character widens the whole buffer in one copy: `unescape('a'.repeat(4 << 20) + '%u0100')` 137.7M fuel, `decodeURIComponent` of the same 137.9M, `('a' + 'b'.repeat(3 << 20) + 'Σ').toLowerCase()` 95.5M) | quickjs.c:4412 | L | follow-up [#1489](https://github.com/stackumi/restactd/issues/1489) |
| The allocator's copy when a realloc moves a block: `resize` and `transfer` of an ArrayBuffer, `string_buffer_realloc` (quickjs.c:4432) | quickjs.c:59519, 59603, 4432 | L | follow-up [#1578](https://github.com/stackumi/restactd/issues/1578) (numbers under Residuals) |
| Array `from`, `concat`, `flat`, `with`, `toSpliced`, `toSorted`; `String.raw`; TypedArray `from`, `join`, `slice` (the generic loop) and the constructors from an array-like; the `JSON.stringify` property loop | quickjs.c:43066, 43376, 43318, 44429, 44809, 46999, 60291, 60920, 61082, 61678 | L | follow-up [#1474](https://github.com/stackumi/restactd/issues/1474): `new Uint8Array({ length: 4 << 20 })` is 1,469M fuel with no handler call, and `new Float64Array(u8)` of 2 Mi elements 384M |
| One huge JSON token, text conversion, a wide join element | quickjs.c:51317, 46573 | L | follow-up [#1472](https://github.com/stackumi/restactd/issues/1472) |
| Converting a denormal number to a string (dtoa): about 900k fuel, so formatting is not constant-bounded | dtoa.c | C, wrongly | follow-up [#1471](https://github.com/stackumi/restactd/issues/1471) |
| `BigInt(string)` and `Number(text)` of a long text | quickjs.c:13460, 15067 | L | follow-up [#1496](https://github.com/stackumi/restactd/issues/1496) |
| The tail of a comparator-less or comparator `TypedArray.prototype.sort`: the `memcpy` and the permutation pass after the sort | quickjs.c:61380 | L | follow-up to be filed (task H) |
| The interpreter's flat concatenation (`JS_ConcatString2`): `a + 'y'` of a 4,000-character `a` is 29.5M fuel a tick, 235.6M with a wide right operand; the pristine runner is identical | quickjs.c:5450 | | L | follow-up [#1490](https://github.com/stackumi/restactd/issues/1490) |
| Hash flooding (design F3): an unseeded string hash for the atom table and Map/Set, so crafted colliding keys share one chain; a poll cannot reach the chain walk | quickjs.c:3224 | Q | follow-ups [#1491](https://github.com/stackumi/restactd/issues/1491) (a long key) and [#1571](https://github.com/stackumi/restactd/issues/1571) (small integer keys); the seeded hash itself to be filed (task H) |
| A long prototype chain (design F4): the walk in `JS_GetPropertyInternal` and the `setPrototypeOf` cycle check are O(chain length), on the interpreter's property-access path | quickjs.c:9101, 8726 | L | follow-up to be filed (task H) |

## Constant-bounded and already polled (no patch)

- `build_arg_list` (at most 65,535), argc loops (`fromCharCode`, `fromCodePoint`, `concat`, `Math.*`), `build_backtrace` (64 frames), `js_atod` (digit-capped): constant-bounded. dtoa formatting is not (#1471, above).
- Map/Set constructors (adder via `JS_Call`), `Promise.all`/`race`, the iterator helpers `filter`/`map`/`flatMap`, `groupBy`, `Iterator.zip`, `Array.fromAsync`: polled by the interpreter through the calls they make.
- `Atomics.wait`: compiled out under `__wasi__` (`CONFIG_ATOMICS`).

## Follow-ups (open issues)

| Row | Issue |
|---|---|
| Rope flattening, `string_buffer_widen`, long string compares, huge frees: single unpolled stretches. Flattening is charged by 0018 for the characters it writes, by width, after the copy, which closes the loop-scale part for every width; one flatten past about 256 Ki mixed-width or 512 Ki wide characters (36M fuel for 1 Mi characters of mixed width), the widening copy of `string_buffer_widen` and the free cascade remain | [#1489](https://github.com/stackumi/restactd/issues/1489), [#1473](https://github.com/stackumi/restactd/issues/1473) |
| Allocating interpreted loops: 20M-69M fuel between polls | [#1490](https://github.com/stackumi/restactd/issues/1490) |
| Hashing a long string key in a Map or Set | [#1491](https://github.com/stackumi/restactd/issues/1491) |
| Short back-references and long literal runs in a regexp | [#1504](https://github.com/stackumi/restactd/issues/1504) |
| Compiling a script or a regexp reads no clock | [#1505](https://github.com/stackumi/restactd/issues/1505) |
| Map or Set with small integer keys: bucket chain walks | [#1571](https://github.com/stackumi/restactd/issues/1571) |
| A property lookup with a long rope key | [#1488](https://github.com/stackumi/restactd/issues/1488) |
| A garbage-collection pass grows with live objects | [#1473](https://github.com/stackumi/restactd/issues/1473) |

## Residuals the cells do not close

- `ownKeys` scans of a plain object and of a large target: heap-bounded (about 1,750 fuel a key), one call.
- Value copies in GetSubstitution and the copy of 256 to 4,095 characters in the delete fast path are charged after the copy (heap-bounded).
- **Single bulk libc calls** (`memmove`, `memcpy`, `memset`, the zeroing of a new buffer) cost about 1 fuel a byte in the wasm runner (measured:
  `fill`, `copyWithin` and `new Uint8Array(n)` of 4,194,304 bytes are 4.19M fuel; `slice` and `ArrayBuffer.prototype.slice` 8.39M, a zeroing plus
  a copy), so they are loops in the libc, not `memory.copy`/`memory.fill` instructions; a toolchain that turned on bulk memory would drop them
  below the fuel cells' floor, which is the alarm. 0017 splits a call over 1 MiB into pieces of 1 MiB with a charge and a poll before each
  (`js_memmove_chunks`, `js_memset_chunks`, and the chunked zeroing of `resize` and `transfer`), so the largest stretch is one piece (1.05M fuel) and
  a piece plus the tick it lands in (8M) stays under the 10M ceiling. The byte-by-byte copy of an overlapping `slice` species (17 fuel a byte
  measured) polls every 32 bytes (`JS_POLL_GENERIC_CHUNK`, 544 fuel).
  Cells: `typedarray_{fill,copywithin,new}_one_call_at_the_heap_maximum`, `arraybuffer_{resize,transfer}_grow_one_call_at_the_heap_maximum`,
  `typedarray_slice_overlapping_species_in_a_loop`, `typedarray_fill_below_the_piece_in_a_loop`, `typedarray_fill_then_includes_in_a_loop`,
  `typedarray_new_then_indexof_in_a_loop`.
- **The allocator's realloc copy** cannot be split from the series (follow-up [#1578](https://github.com/stackumi/restactd/issues/1578)): `realloc_func` in
  `resize` and `transfer`, and the realloc of a string buffer, run inside the allocator, and it copies at 1 fuel a byte when the block moves. A block
  moves whenever something is allocated after it, so it almost always does. Measured in the wasm runner:
  `new ArrayBuffer(8 MiB, { maxByteLength: 16 MiB }).resize(16 MiB)` costs 16.8M fuel, the 8.39M zeroing plus an 8.39M copy, in a gap of 19.1M
  (the same with 32 blockers of 64 KiB); `transfer` of an 11 MiB buffer to 11 MiB + 4 KiB on a filled heap 21.3M against 6.1M unmoved;
  `transferToFixedLength` from 8 to 12 MiB 17.0M. A moved `string_buffer_realloc` adds 2M to 5M to the last gaps of every builtin that grows its
  output: `decodeURI('a'.repeat(4 << 20))` 10.9M, `unescape` of the same 11.2M, `encodeURIComponent('é'.repeat(1 << 20))` 11.3M,
  `decodeURI('%2F'.repeat(2 << 20))` 13.2M, `unescape('%zz'.repeat(1 << 20))` 13.6M. The cells above grow from a few bytes, so they cannot see it, and
  the 0018 cells keep their growing outputs small for the same reason. Splitting the copy needs the old and the new block at once, which the heap
  limit counts twice where a realloc counts the difference: a `resize` from 12 to 13 MiB that completes today would answer out-of-memory, so the fix is
  a decision (ADR-0182 D9), not a patch; options are in the issue.
- Other heap-sized single copies not split: the leaf copies of a rope flatten (`string_buffer_concat_value`), and the widening in `string_buffer_widen`.
  `JS_ToCStringLen` and `string_buffer_realloc` have no debit or poll of their own.
- Single-limb `BigInt` division and `BigInt(string)` over about 400k characters; `Number(text)` of a long text.

## Not audited

`Date.parse`, the bytecode emitter and optimizer beyond variable lookup, modules, WeakRef/FinalizationRegistry, GC internals (#1473), libunicode
case-conversion internals beyond the loops the cells cover; the compiler (`find_global_var`, `find_lexical_decl`, the tokenizer, `js_parse_skip_parens_token`)
and regexp compile (#1505); the prototype walk in `JS_GetPropertyInternal`; string and atom hashing.

## Keeping it true

A row with no cell is incomplete. When the series changes (a bump, a new patch), list the `for`/`while` loops added or changed in the three C files
between the two upstream commits and give each a row. `scripts/quickjs-vendor.sh --check` guards the tree, not this file.
