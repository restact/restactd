//! Loose comparison of a rope (the string `+` builds when its right operand passes 512 characters or its left passes
//! 8192) against a flat string or a BigInt (restact/restactd#2118). Each case runs a global script on the runner's
//! engine in a child process (see qjs_fork_fix_tests). The flat-only and strict cases are controls that hold on an
//! unfixed engine, so a red elsewhere names the rope path and not the harness.

use super::qjs_fork_fix_tests::case_with_stack;

/// `rope(head, tail)` joins with `+`, `flat(head, tail)` with concat(), which builds a flat string when both operands have the same width.
const HELPERS: &str = r##"
function rope(head, tail) { return head + tail; }
function flat(head, tail) { return head.concat(tail); }
function eqBoth(a, b, expected, what) {
    assert(a == b, expected, what + ": a == b");
    assert(b == a, expected, what + ": b == a");
    assert(a != b, !expected, what + ": a != b");
    assert(b != a, !expected, what + ": b != a");
}
"##;

macro_rules! rope_case {
    ($name:ident, $script:expr) => {
        #[test]
        fn $name() {
            let path = module_path!().split_once("::").map(|(_, rest)| rest).unwrap_or(module_path!());
            case_with_stack(&format!("{path}::{}", stringify!($name)), format!("{HELPERS}\n{}", $script), false);
        }
    };
}

// The right operand's length decides rope or flat: 512 stays flat, 513 is a rope.
rope_case!(
    right_operand_512_flat_control_equals_its_flat_twin,
    r##"
var head = "x", tail = "a".repeat(512);
eqBoth(rope(head, tail), flat(head, tail), true, "512");
"##
);
rope_case!(
    right_operand_513_rope_equals_its_flat_twin,
    r##"
var head = "x", tail = "a".repeat(513);
eqBoth(rope(head, tail), flat(head, tail), true, "513");
"##
);
rope_case!(
    left_operand_8192_equals_its_flat_twin,
    r##"
var head = "x".repeat(8192), tail = "a";
eqBoth(rope(head, tail), flat(head, tail), true, "8192");
"##
);
rope_case!(
    left_operand_8193_rope_equals_its_flat_twin,
    r##"
var head = "x".repeat(8193), tail = "a";
eqBoth(rope(head, tail), flat(head, tail), true, "8193");
"##
);
rope_case!(
    an_append_loop_past_8192_equals_the_flat_string,
    r##"
var s = "", f = "";
for (var i = 0; i < 9000; i++) { s = s + "k"; f = f.concat("k"); }
eqBoth(s, f, true, "append loop");
eqBoth(s, "k".repeat(9000), true, "append loop vs repeat");
"##
);
// concat() builds a flat string only when both operands have the same width; a mixed pair goes through the same
// rope-building concatenation as `+`, so a mixed twin is joined instead.
rope_case!(
    a_wide_rope_equals_its_flat_twin,
    r##"
var tail = "€".repeat(600);
eqBoth(rope("€", tail), flat("€", tail), true, "wide head and tail");
"##
);
rope_case!(
    a_narrow_head_and_a_wide_tail_rope_equals_its_flat_twin,
    r##"
var tail = "€".repeat(600);
eqBoth(rope("x", tail), ["x", tail].join(""), true, "narrow head, wide tail");
"##
);
rope_case!(
    a_wide_head_and_a_narrow_tail_rope_equals_its_flat_twin,
    r##"
var tail = "a".repeat(600);
eqBoth(rope("€", tail), ["€", tail].join(""), true, "wide head, narrow tail");
"##
);
rope_case!(
    a_wide_head_past_8192_rope_equals_its_flat_twin,
    r##"
var head = "€".repeat(8193);
eqBoth(rope(head, "€"), flat(head, "€"), true, "wide head past 8192");
"##
);
rope_case!(
    a_narrow_rope_with_an_empty_head_equals_its_flat_twin,
    r##"
var tail = "ab".repeat(600);
eqBoth(rope("", tail), flat("", tail), true, "empty head");
"##
);
rope_case!(
    a_rope_equals_a_rope_of_the_same_content,
    r##"
var tail = "a".repeat(600);
eqBoth(rope("x", tail), rope("x", tail), true, "rope vs rope");
"##
);
rope_case!(
    flat_equals_flat_control,
    r##"
var tail = "a".repeat(600);
eqBoth(flat("x", tail), flat("x", tail), true, "flat vs flat");
eqBoth(flat("x", tail), flat("y", tail), false, "flat differs");
"##
);
rope_case!(
    strict_equality_of_a_rope_and_a_flat_string_control,
    r##"
var tail = "a".repeat(600);
assert(rope("x", tail) === flat("x", tail), true);
assert(flat("x", tail) === rope("x", tail), true);
assert(rope("x", tail) !== flat("x", tail), false);
"##
);
rope_case!(
    a_string_object_wrapping_a_flat_string_equals_a_rope,
    r##"
var tail = "a".repeat(600), r = rope("x", tail), f = flat("x", tail);
eqBoth(r, new String(f), true, "new String(flat)");
"##
);
rope_case!(
    an_array_holding_a_flat_string_equals_a_rope,
    r##"
var tail = "a".repeat(600), r = rope("x", tail), f = flat("x", tail);
eqBoth(r, [f], true, "[flat]");
"##
);
rope_case!(
    an_object_whose_to_string_returns_a_rope_equals_a_flat_string,
    r##"
var tail = "a".repeat(600), r = rope("x", tail), f = flat("x", tail);
eqBoth({ toString() { return r; } }, f, true, "toString rope");
"##
);
rope_case!(
    a_rope_that_differs_in_content_stays_unequal,
    r##"
var tail = "a".repeat(600), r = rope("x", tail), f = flat("x", tail);
eqBoth(r, f + "x", false, "longer");
eqBoth(r, flat("y", tail), false, "different head");
eqBoth(r, flat("x", "a".repeat(599) + "b"), false, "different last character");
eqBoth(r, rope("x", "a".repeat(599) + "b"), false, "rope vs different rope");
eqBoth(r, "x", false, "shorter");
"##
);

// A string against a BigInt converts with StringToBigInt, never through a Number; every comparison is false when
// that fails. Trailing spaces are legal in the string form and push the right operand past 512.
macro_rules! bigint_case {
    ($name:ident, $body:expr) => {
        rope_case!(
            $name,
            concat!(
                r##"
function checkBigInt(text, big, lt, eq, gt) {
    const pad = " ".repeat(600);
    for (const s of [text.concat(pad), text + pad]) {
        assert(s < big, lt, text + " < " + big);
        assert(big > s, lt, big + " > " + text);
        assert(s == big, eq, text + " == " + big);
        assert(big == s, eq, big + " == " + text);
        assert(s > big, gt, text + " > " + big);
        assert(big < s, gt, big + " < " + text);
        assert(s <= big, lt || eq, text + " <= " + big);
        assert(s >= big, gt || eq, text + " >= " + big);
    }
}
"##,
                $body
            )
        );
    };
}
bigint_case!(a_rope_below_a_bigint, r##"checkBigInt("42", 43n, true, false, false);"##);
bigint_case!(a_rope_equal_to_a_bigint, r##"checkBigInt("42", 42n, false, true, false);"##);
bigint_case!(a_rope_above_a_bigint, r##"checkBigInt("42", 41n, false, false, true);"##);
bigint_case!(
    a_rope_just_past_the_double_precision_limit_is_above_a_bigint,
    r##"
checkBigInt("9007199254740993", 9007199254740992n, false, false, true);
"##
);
bigint_case!(
    a_rope_of_four_hundred_digits_equals_the_bigint_it_spells,
    r##"
checkBigInt("1" + "0".repeat(400), 10n ** 400n, false, true, false);
checkBigInt("1" + "0".repeat(400), 10n ** 400n + 1n, true, false, false);
"##
);
bigint_case!(
    a_fractional_rope_is_neither_below_equal_nor_above_a_bigint,
    r##"checkBigInt("1.5", 1n, false, false, false);"##
);
bigint_case!(
    an_exponent_rope_is_neither_below_equal_nor_above_a_bigint,
    r##"checkBigInt("1e3", 1000n, false, false, false);"##
);
