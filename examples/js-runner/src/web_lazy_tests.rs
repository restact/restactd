//! The web globals are lazy and their native loops are chunked (restactd#2198): a name nobody reads is never built, and a
//! decode or encode longer than one native step is converted in pieces, so every piece is charged and a stop lands inside the
//! call. The cells that compare output across piece boundaries use a reference written in the script itself.
use super::web;
use super::web_text_tests::{js, js_ticks};

fn built_by(body: &str) -> usize {
    let before = web::built();
    let _ = js(body);
    web::built() - before
}

#[test]
fn a_call_that_reads_no_web_name_builds_none() {
    assert_eq!(built_by("return 'x';"), 0);
    // The names are listed without being built.
    let out = js("var n = Object.getOwnPropertyNames(globalThis); return ['TextEncoder', 'TextDecoder', 'crypto'].map(function (k) { return n.indexOf(k) >= 0; }).join();");
    assert_eq!(out, "true,true,true");
    assert_eq!(built_by("Object.getOwnPropertyNames(globalThis); for (var k in globalThis) {} return 'x';"), 0);
}

#[test]
fn reading_a_name_builds_that_name_once() {
    assert_eq!(built_by("typeof TextEncoder; typeof TextEncoder; globalThis.TextEncoder; return 'x';"), 1);
    assert_eq!(built_by("new TextDecoder().decode(new Uint8Array(0)); return 'x';"), 1);
    assert_eq!(built_by("crypto.randomUUID(); crypto.randomUUID(); return 'x';"), 1);
    assert_eq!(built_by("new TextEncoder(); new TextDecoder(); typeof crypto; return 'x';"), 3);
}

#[test]
fn a_deleted_name_is_never_built_and_an_assigned_one_is_built_first() {
    assert_eq!(built_by("delete globalThis.crypto; return typeof crypto;"), 0);
    assert_eq!(js("delete globalThis.crypto; return typeof crypto;"), "undefined");
    assert_eq!(built_by("globalThis.TextEncoder = 1; return 'x';"), 1);
    assert_eq!(js("globalThis.TextEncoder = 1; return String(TextEncoder);"), "1");
}

#[test]
fn a_descriptor_read_builds_the_name_with_the_builtin_attributes() {
    let body = "var d = Object.getOwnPropertyDescriptor(globalThis, 'TextDecoder'); \
        return [typeof d.value, d.writable, d.configurable, d.enumerable].join();";
    assert_eq!(js(body), "function,true,true,false");
    assert_eq!(built_by(body), 1);
}

const REF: &str = r#"
function refEncode(s) {
    var o = [];
    for (var i = 0; i < s.length; i++) {
        var c = s.charCodeAt(i), cp = c;
        if (c >= 0xD800 && c <= 0xDBFF && i + 1 < s.length && s.charCodeAt(i + 1) >= 0xDC00 && s.charCodeAt(i + 1) <= 0xDFFF) {
            cp = 0x10000 + ((c - 0xD800) << 10) + (s.charCodeAt(i + 1) - 0xDC00); i++;
        } else if (c >= 0xD800 && c <= 0xDFFF) { cp = 0xFFFD; }
        if (cp < 0x80) o.push(cp);
        else if (cp < 0x800) o.push(0xC0 | (cp >> 6), 0x80 | (cp & 63));
        else if (cp < 0x10000) o.push(0xE0 | (cp >> 12), 0x80 | ((cp >> 6) & 63), 0x80 | (cp & 63));
        else o.push(0xF0 | (cp >> 18), 0x80 | ((cp >> 12) & 63), 0x80 | ((cp >> 6) & 63), 0x80 | (cp & 63));
    }
    return o;
}
function firstDiff(a, b) {
    if (a.length !== b.length) return 'length ' + a.length + ' want ' + b.length;
    for (var i = 0; i < a.length; i++) if (a[i] !== b[i]) return 'at ' + i + ': ' + a[i] + ' want ' + b[i];
    return '';
}
"#;

#[test]
fn an_encode_longer_than_one_step_matches_a_reference_at_every_cut() {
    // A step is 32,768 chars; a pair, a lone surrogate and a wide char sit on and around each cut.
    let body = format!(
        r#"{REF}
        var e = new TextEncoder(), bad = [];
        var edges = ['\u{{1F600}}', '\ud83d', '\ude00', '\ud83dx', '\u20ac', '\ude00\ud83d'];
        [32766, 32767, 32768, 32769, 65534, 65535, 65536, 65537].forEach(function (k) {{
            edges.forEach(function (x, j) {{
                var s = 'a'.repeat(k) + x + 'b'.repeat(70000 - k);
                var d = firstDiff(e.encode(s), refEncode(s));
                if (d) bad.push(k + '/' + j + ' ' + d);
            }});
        }});
        return bad.length ? bad.join(' | ') : 'ok';"#
    );
    assert_eq!(js(&body), "ok");
}

#[test]
fn an_encode_into_longer_than_one_step_stops_at_a_whole_character() {
    let body = format!(
        r#"{REF}
        var e = new TextEncoder(), bad = [];
        var s = 'a'.repeat(32767) + '\u{{1F600}}' + '\u20ac'.repeat(40000), want = refEncode(s);
        [0, 1, 32767, 32768, 32770, 32771, 32772, 32773, 100000, want.length, want.length + 5].forEach(function (n) {{
            var u = new Uint8Array(n), r = e.encodeInto(s, u);
            if (firstDiff(Array.prototype.slice.call(u, 0, r.written), want.slice(0, r.written))) bad.push(n + ' bytes differ');
            // The next character must not have fit: written is within one character of the room.
            if (r.written > n || (r.written < want.length && n - r.written >= 4)) bad.push(n + ' written ' + r.written);
            var units = 0, bytes = 0;
            for (var i = 0; i < s.length && bytes < r.written; i++) {{
                var c = s.charCodeAt(i), w = c < 0x80 ? 1 : c < 0x800 ? 2 : (c >= 0xD800 && c <= 0xDBFF) ? 4 : 3;
                if (w === 4) {{ i++; units++; }}
                bytes += w; units++;
            }}
            if (units !== r.read) bad.push(n + ' read ' + r.read + ' want ' + units);
        }});
        return bad.length ? bad.join(' | ') : 'ok';"#
    );
    assert_eq!(js(&body), "ok");
}

#[test]
fn a_decode_longer_than_one_window_matches_the_text_at_every_cut() {
    let body = r#"
        var d = new TextDecoder(), bad = [];
        var cases = [
            [[0xE2, 0x82, 0xAC], '\u20ac'], [[0xF0, 0x9F, 0x98, 0x80], '\u{1F600}'],
            [[0xE2, 0x82], '\ufffd'], [[0xF0, 0x9F, 0x98], '\ufffd'], [[0xFF], '\ufffd'], [[0xC0, 0x80], '\ufffd\ufffd'],
            [[0xED, 0xA0, 0x80], '\ufffd\ufffd\ufffd']
        ];
        [32764, 32765, 32766, 32767, 32768, 32769, 65532, 65533, 65534, 65535, 65536].forEach(function (k) {
            cases.forEach(function (c, j) {
                var u = new Uint8Array(k + c[0].length + 10);
                u.fill(0x61, 0, k); u.set(c[0], k); u.fill(0x7A, k + c[0].length);
                var got = d.decode(u), want = 'a'.repeat(k) + c[1] + 'z'.repeat(10);
                if (got.length !== want.length || got !== want) bad.push(k + '/' + j + ' length ' + got.length + ' want ' + want.length);
            });
        });
        return bad.length ? bad.join(' | ') : 'ok';"#;
    assert_eq!(js(body), "ok");
}

#[test]
fn a_streamed_decode_joins_a_character_cut_inside_a_long_chunk() {
    let body = r#"
        var u = new Uint8Array(70000 * 3), bad = [];
        for (var k = 0; k < u.length; k += 3) { u[k] = 0xE4; u[k + 1] = 0xB8; u[k + 2] = 0xAD; }
        var want = '\u4e2d'.repeat(70000);
        [1, 2, 32767, 32768, 32769, 98304, 98305, 98306].forEach(function (cut) {
            var d = new TextDecoder();
            var got = d.decode(u.subarray(0, cut), { stream: true }) + d.decode(u.subarray(cut));
            if (got.length !== want.length || got !== want) bad.push(cut + ' length ' + got.length);
        });
        return bad.length ? bad.join(' | ') : 'ok';"#;
    assert_eq!(js(body), "ok");
}

#[test]
fn a_byte_order_mark_is_dropped_once_from_a_long_decode() {
    let body = r#"
        var u = new Uint8Array(3 + 70000); u.set([0xEF, 0xBB, 0xBF]); u.fill(0x61, 3);
        var kept = new TextDecoder('utf-8', { ignoreBOM: true }).decode(u), dropped = new TextDecoder().decode(u);
        return [dropped.length, dropped.charCodeAt(0), kept.length, kept.charCodeAt(0)].join();"#;
    assert_eq!(js(body), "70000,97,70001,65279");
}

#[test]
fn a_fatal_decode_of_a_long_input_refuses_an_error_anywhere_in_it() {
    let body = r#"
        var u = new Uint8Array(100000).fill(0x61), d = new TextDecoder('utf-8', { fatal: true }), r = [];
        r.push(d.decode(u).length);
        [0, 32767, 32768, 99999].forEach(function (k) { var v = u.slice(); v[k] = 0xFF; r.push(thrown(function () { d.decode(v); })); });
        return r.join();"#;
    assert_eq!(js(body), "100000,TypeError,TypeError,TypeError,TypeError");
}

fn cut_by_the_budget(body: &str, ticks: u32) {
    let body =
        format!("var trace = ''; try {{ {body} trace += 'ran'; }} catch (e) {{ trace += 'caught'; }} return trace;");
    let r = js_ticks(&body, ticks);
    assert_eq!(r.as_ref().map_err(|e| e.0.as_str()), Err("cpu-budget"), "{body}: {r:?}");
}

#[test]
fn a_long_decode_is_stopped_inside_the_call_by_a_small_tick_cap() {
    // Each call is far past the cap, so only a stop inside it ends the call.
    cut_by_the_budget("var u = new Uint8Array(8 << 20).fill(97); new TextDecoder().decode(u);", 100);
    cut_by_the_budget(
        "var u = new Uint8Array(6 << 20); for (var k = 0; k < u.length; k += 3) { u[k] = 0xe4; u[k + 1] = 0xb8; u[k + 2] = 0xad; } new TextDecoder().decode(u);",
        100,
    );
    cut_by_the_budget("var u = new Uint8Array(1 << 20).fill(0xFF); new TextDecoder().decode(u);", 100);
}

#[test]
fn a_long_encode_is_stopped_inside_the_call_by_a_small_tick_cap() {
    cut_by_the_budget("var s = 'a'.repeat(4 << 20); new TextEncoder().encode(s);", 50);
    cut_by_the_budget("var s = String.fromCharCode(256).repeat(2 << 20); new TextEncoder().encode(s);", 50);
    cut_by_the_budget("var s = 'a'.repeat(4 << 20); new TextEncoder().encodeInto(s, new Uint8Array(4 << 20));", 50);
}
