//! ADR-0240: `maxBytes` on `getManyAt`, `query` and `querySelect`, and the refusal of members that an options or request
//! object does not have.
use super::host_double::{arm, set_many, set_page, take_calls};
use super::object::{PropertyValue, QueryObject};
use super::run;

fn text(v: &str) -> PropertyValue {
    PropertyValue::Text(v.into())
}

fn json(v: &str) -> PropertyValue {
    PropertyValue::Json(v.into())
}

fn pairs(properties: &[(&str, PropertyValue)]) -> Vec<(String, PropertyValue)> {
    properties.iter().map(|(n, v)| ((*n).to_string(), v.clone())).collect()
}

fn row(path: &str, properties: &[(&str, PropertyValue)], order_value: PropertyValue) -> QueryObject {
    QueryObject { path: path.into(), properties: pairs(properties), order_value }
}

/// `JSON.stringify` of what `body` returns.
fn returned(body: &str) -> String {
    let script = format!("function invoke(){{ return JSON.stringify((function () {{ {body} }})()); }}");
    let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{body}: {}: {}", e.code, e.message));
    String::from_utf8(out).unwrap()
}

const FUNCTIONS: [&str; 3] = ["getManyAt", "query", "querySelect"];

/// A call of `function` whose options also hold `extra` (members, or nothing).
fn call(function: &str, extra: &str) -> String {
    match function {
        "getManyAt" => format!("obj.getManyAt('p', ['a'], {{ {extra} }})"),
        "query" => format!("obj.query({{ {extra} }})"),
        _ => format!("obj.querySelect({{ properties: ['a'], {extra} }})"),
    }
}

/// `[properties, tooLarge]` of the one answer or row that `function` gives for `values`.
fn read(function: &str, values: &[(&str, PropertyValue)], max: usize) -> String {
    set_many(pairs(values));
    set_page(vec![row("t/1", values, text("t/1"))], None);
    let got = match function {
        "getManyAt" => format!("obj.getManyAt('p', ['a'], {{ maxBytes: {max} }})"),
        "query" => format!("obj.query({{ maxBytes: {max} }}).objects[0]"),
        _ => format!("obj.querySelect({{ properties: ['a'], maxBytes: {max} }}).objects[0]"),
    };
    returned(&format!("var a = {got}; return [a.properties, a.tooLarge];"))
}

#[test]
fn a_value_of_the_limit_is_returned_and_one_byte_more_is_not() {
    let _host = arm();
    // Without the option the answer has no `tooLarge` at all.
    set_many(pairs(&[("a", text("abcde"))]));
    set_page(vec![row("t/1", &[("a", text("abcde"))], text("t/1"))], None);
    assert_eq!(returned("var a = obj.getManyAt('p', ['a']); return [Object.keys(a), a.a];"), r#"[["a"],"abcde"]"#);
    for source in ["obj.query()", "obj.querySelect({properties: ['a']})"] {
        let got =
            returned(&format!("var r = {source}.objects[0]; return ['tooLarge' in r, r.properties.a, r.orderValue];"));
        assert_eq!(got, r#"[false,"abcde","t/1"]"#, "{source}");
    }
    for function in FUNCTIONS {
        let ascii = [("exact", text("abcd")), ("over", text("abcde"))];
        assert_eq!(read(function, &ascii, 4), r#"[{"exact":"abcd"},["over"]]"#, "{function}: ASCII");
        // Four bytes in two characters, and five in three.
        let two_byte = [("exact", text("\u{e9}\u{e9}")), ("over", text("\u{e9}\u{e9}x"))];
        assert_eq!(read(function, &two_byte, 4), "[{\"exact\":\"\u{e9}\u{e9}\"},[\"over\"]]", "{function}: 2-byte");
        // The JSON text as handed over is counted, its spaces included.
        let values = [("exact", json("[1,2]")), ("over", json("[1, 2]"))];
        assert_eq!(read(function, &values, 5), r#"[{"exact":[1,2]},["over"]]"#, "{function}: JSON");
        assert_eq!(read(function, &[("a", text("x"))], 1 << 40), r#"[{"a":"x"},[]]"#, "{function}: a large limit");
    }
    // `getManyAt` with the option returns these two members, and `properties` keeps having no prototype.
    set_many(pairs(&[("a", text("x"))]));
    let got = returned(
        "var a = obj.getManyAt('p', ['a'], {maxBytes: 4}); return [Object.keys(a).sort(), Object.getPrototypeOf(a.properties) === null];",
    );
    assert_eq!(got, r#"[["properties","tooLarge"],true]"#);
}

#[test]
fn a_value_that_is_left_out_is_not_parsed() {
    let _host = arm();
    for function in FUNCTIONS {
        let values = [("bad", json("{not json")), ("ok", text("v"))];
        assert_eq!(read(function, &values, 4), r#"[{"ok":"v"},["bad"]]"#, "{function}");
    }
    set_page(vec![row("t/1", &[], json("{not json"))], None);
    for source in
        ["obj.query({orderBy: 'o', maxBytes: 4})", "obj.querySelect({properties: [], orderBy: 'o', maxBytes: 4})"]
    {
        let got = returned(&format!("var r = {source}.objects[0]; return [r.orderValue === undefined, r.tooLarge];"));
        assert_eq!(got, r#"[true,["o"]]"#, "{source}");
    }
}

#[test]
fn too_large_has_each_name_once_in_byte_order() {
    let _host = arm();
    let big = || text("0123456789");
    for function in FUNCTIONS {
        let values = [("b", big()), ("\u{e9}", big()), ("a", big()), ("Z", big())];
        let want = "[{},[\"Z\",\"a\",\"b\",\"\u{e9}\"]]";
        assert_eq!(read(function, &values, 4), want, "{function}");
        assert_eq!(read(function, &[("a", text("x"))], 4), r#"[{"a":"x"},[]]"#, "{function}: all fit");
    }
    // The order value is the value of `m`: not selected, then selected.
    for values in [vec![("z", big()), ("a", big())], vec![("z", big()), ("m", big()), ("a", big())]] {
        set_page(vec![row("t/1", &values, big())], None);
        for source in ["obj.query({", "obj.querySelect({properties: ['a'],"] {
            let got = returned(&format!(
                "var r = {source} orderBy: 'm', maxBytes: 4}}).objects[0];
                 return [r.properties, r.orderValue === undefined, r.tooLarge];"
            ));
            assert_eq!(got, r#"[{},true,["a","m","z"]]"#, "{source}");
        }
    }
}

#[test]
fn only_an_order_value_that_is_a_property_has_the_limit() {
    let _host = arm();
    let path = "t/a-path-that-is-longer-than-the-limit";
    let long = "a-sealed-cursor-that-is-longer-than-the-limit";
    for (source, order_value, order_by, want) in [
        ("obj.query", path, "", path),
        ("obj.querySelect", path, "", path),
        ("obj.query", "", "orderBy: 'e',", ""),
        ("obj.querySelect", "", "orderBy: 'e',", ""),
    ] {
        set_page(vec![row(path, &[], text(order_value))], Some((long, "")));
        let properties = if source == "obj.query" { "" } else { "properties: []," };
        let got = returned(&format!(
            "var p = {source}({{ {properties} {order_by} maxBytes: 4 }}), r = p.objects[0];
             return [r.path, r.orderValue, r.tooLarge, p.cursor.orderValue];"
        ));
        assert_eq!(got, format!(r#"["{path}","{want}",[],"{long}"]"#), "{source} {order_by}");
    }
    // An empty `orderBy` names the property `""`.
    set_page(vec![row(path, &[], text(long))], None);
    for source in ["obj.query({", "obj.querySelect({properties: [],"] {
        let got = returned(&format!(
            "var r = {source} orderBy: '', maxBytes: 4}}).objects[0]; return [r.orderValue === undefined, r.tooLarge];"
        ));
        assert_eq!(got, r#"[true,[""]]"#, "{source}");
    }
    // The host is asked for the same page with and without the option.
    take_calls();
    for source in ["obj.query({prefix: 't/'", "obj.querySelect({properties: ['a'], prefix: 't/'"] {
        returned(&format!("return {source}}}).objects.length;"));
        let without = take_calls();
        returned(&format!("return {source}, maxBytes: 4}}).objects[0].tooLarge.length;"));
        assert_eq!(take_calls(), without, "{source}");
    }
}

/// The code, and what the message names, of a call that must be refused before the host is reached, uncaught and caught.
fn assert_refused(source: &str, names: &[&str]) {
    take_calls();
    let uncaught = format!("function invoke(){{ {source}; return 'no-error'; }}");
    match run(uncaught.as_bytes(), b"") {
        Ok(out) => panic!("{source}: not refused, returned {:?}", String::from_utf8_lossy(&out)),
        Err(e) => {
            assert_eq!(e.code, "invalid-input", "{source}: {}", e.message);
            for name in names {
                assert!(e.message.contains(name), "{source}: the message must name `{name}`: {}", e.message);
            }
        }
    }
    let caught =
        returned(&format!("try {{ {source}; return 'no-error'; }} catch (e) {{ return 'caught:' + e.message; }}"));
    assert!(caught.starts_with("\"caught:") && caught.contains("invalid-input"), "{source}: {caught}");
    assert_eq!(take_calls(), Vec::<String>::new(), "{source}: the host was reached");
}

#[test]
fn a_limit_that_is_not_a_positive_integer_is_refused() {
    let _host = arm();
    for function in FUNCTIONS {
        for bad in ["0", "-1", "1.5", "'4'", "NaN", "Infinity", "true", "null", "undefined", "{}"] {
            assert_refused(&call(function, &format!("maxBytes: {bad}")), &[function, "maxBytes"]);
        }
    }
    for source in
        ["obj.getManyAt('p', ['a'], {})", "obj.getManyAt('p', ['a'], undefined)", "obj.getManyAt('p', ['a'], null)"]
    {
        assert_refused(source, &["getManyAt", "maxBytes"]);
    }
}

const REQUEST: &str = "connector: 'c', messages: [{role: 'user', content: 'x', extra: 1}]";

#[test]
fn a_member_that_the_function_does_not_have_is_refused() {
    let _host = arm();
    for (source, names) in [
        ("obj.query({maxByte: 4})", ["query", "maxByte"]),
        ("obj.query({properties: []})", ["query", "properties"]),
        ("obj.query({orderby: undefined})", ["query", "orderby"]),
        ("obj.query({limit: 1, bogus: null})", ["query", "bogus"]),
        ("obj.querySelect({properties: [], max_bytes: 4})", ["querySelect", "max_bytes"]),
        ("obj.getManyAt('p', ['a'], {maxBytes: 4, names: []})", ["getManyAt", "names"]),
        ("composeLimited('v', 'i', {fuel: 1, wall_ms: 1})", ["composeLimited", "wall_ms"]),
        (&format!("llm.complete({{ {REQUEST}, maxTokens: 5 }})"), ["complete", "maxTokens"]),
    ] {
        assert_refused(source, &names);
    }
}

/// What is not an own enumerable property of the object itself is not checked, and every member that is declared passes.
#[test]
fn only_own_enumerable_members_of_the_object_itself_are_checked() {
    let _host = arm();
    for source in [
        "obj.query({prefix: null, orderBy: null, descending: null, predicate: null, limit: null, cursor: null})",
        "obj.query({predicate: {key: 'k', value: 'v', extra: 1}, cursor: {orderValue: 'o', path: '', extra: 1}, maxBytes: 4})",
        "obj.querySelect({properties: [], prefix: null, orderBy: null, descending: null, predicate: null, limit: null, cursor: null})",
        "obj.query(Object.create({bogus: 1}))",
        "Object.prototype.bogus = 1; obj.query({})",
        "obj.query(Object.defineProperty({}, 'bogus', {value: 1}))",
        "composeLimited('v', 'i', {fuel: null, wallMs: null})",
        "composeLimited('v', 'i', Object.create({bogus: 1}))",
        &format!("try {{ llm.complete({{ {REQUEST}, system: null, model: null, maxOutputTokens: null, temperature: null }}) }} catch (e) {{ if (e.message.indexOf('test double') < 0) throw e; }}"),
    ] {
        take_calls();
        returned(&format!("{source}; return 1;"));
        assert_eq!(take_calls().len(), 1, "{source}");
    }
    // An inherited member passes, and an own unknown one beside it does not.
    assert_refused("obj.query(Object.assign(Object.create({prefix: ''}), {bogus: 1}))", &["query", "bogus"]);
}

#[test]
fn get_and_get_at_refuse_an_options_object() {
    let _host = arm();
    // A callback's index and array are not options.
    assert_eq!(returned("return ['a', 'b'].map(obj.get).length;"), "2");
    assert_eq!(take_calls(), ["get a", "get b"]);
    for source in ["obj.get('n', 1)", "obj.get('n', null)", "obj.get('n', [])", "obj.getAt('p', 'n', [])"] {
        returned(&format!("{source}; return 1;"));
        assert_eq!(take_calls().len(), 1, "{source}");
    }
    assert_refused("obj.getAt('p', 'n', {maxBytes: 5})", &["getAt", "getManyAt"]);
    assert_refused("obj.get('n', {})", &["get", "getManyAt"]);
    assert_refused("obj.get('n', {maxBytes: 5})", &["get", "getManyAt"]);
}

/// A name is repeated in the message only when it is a short token.
#[test]
fn an_unknown_member_with_a_long_or_unprintable_name_is_refused_without_the_name() {
    let _host = arm();
    // An escape, a line feed, a bidi override and a lone surrogate.
    for code in ["0x1b", "0x0a", "0x202e", "0xd800"] {
        let source = format!("obj.query({{['a' + String.fromCharCode({code})]: 1}})");
        assert_refused(&source, &["query", "`(unprintable name)`"]);
    }
    for name in ["''", "'x'.repeat(65)"] {
        assert_refused(&format!("obj.query({{[{name}]: 1}})"), &["query", "`(unprintable name)`"]);
    }
    assert_refused("obj.query({['x'.repeat(64)]: 1})", &[&"x".repeat(64)]);
}

/// A getter that removes itself has still named a limit.
#[test]
fn a_limit_whose_getter_removes_it_is_refused() {
    let _host = arm();
    for function in FUNCTIONS {
        let extra = "get maxBytes() { delete this.maxBytes; return undefined; }";
        assert_refused(&call(function, extra), &[function, "maxBytes"]);
    }
}

/// A Proxy that only answers reads still gives a limit.
#[test]
fn a_limit_that_only_a_read_finds_applies() {
    let _host = arm();
    let values = [("a", text("abcd")), ("over", text("abcde"))];
    set_many(pairs(&values));
    set_page(vec![row("t/1", &values, text("t/1"))], None);
    let options = "new Proxy({}, {get: function (t, k) { return {maxBytes: 4, properties: ['a']}[k]; }})";
    for source in [
        format!("obj.getManyAt('p', ['a'], {options})"),
        format!("obj.query({options}).objects[0]"),
        format!("obj.querySelect({options}).objects[0]"),
    ] {
        let got = returned(&format!("var a = {source}; return [a.properties, a.tooLarge];"));
        assert_eq!(got, r#"[{"a":"abcd"},["over"]]"#, "{source}");
    }
}

#[test]
fn a_setter_on_the_object_prototype_does_not_take_too_large() {
    let _host = arm();
    let hook = "Object.defineProperty(Object.prototype, 'tooLarge', {set: function () {}, configurable: true});";
    set_many(pairs(&[("a", text("abcde"))]));
    set_page(vec![row("t/1", &[("a", text("abcde"))], text("t/1"))], None);
    for function in FUNCTIONS {
        let row = if function == "getManyAt" { "" } else { ".objects[0]" };
        let got = returned(&format!("{hook} return ({}){row}.tooLarge;", call(function, "maxBytes: 4")));
        assert_eq!(got, r#"["a"]"#, "{function}");
    }
}

#[test]
fn a_big_int_limit_is_refused() {
    let _host = arm();
    for function in FUNCTIONS {
        assert_refused(&call(function, "maxBytes: 5n"), &[function, "maxBytes"]);
    }
}

/// Only the refusal of unknown members looks at own members alone: a limit that the object inherits is still a limit.
#[test]
fn a_limit_inherited_from_a_prototype_applies() {
    let _host = arm();
    let values = [("a", text("abcd")), ("over", text("abcde"))];
    set_many(pairs(&values));
    set_page(vec![row("t/1", &values, text("t/1"))], None);
    for source in [
        "obj.getManyAt('p', ['a'], Object.create({maxBytes: 4}))",
        "obj.query(Object.create({maxBytes: 4})).objects[0]",
        "obj.querySelect(Object.assign(Object.create({maxBytes: 4}), {properties: ['a']})).objects[0]",
    ] {
        let got = returned(&format!("var a = {source}; return [a.properties, a.tooLarge];"));
        assert_eq!(got, r#"[{"a":"abcd"},["over"]]"#, "{source}");
    }
}

#[test]
fn an_own_symbol_member_is_refused() {
    let _host = arm();
    let with = |members: &str| format!("Object.assign({{ {members} }}, {{[Symbol('s')]: 1}})");
    for (source, function) in [
        (format!("obj.getManyAt('p', ['a'], {})", with("maxBytes: 4")), "getManyAt"),
        (format!("obj.query({})", with("")), "query"),
        (format!("obj.querySelect({})", with("properties: ['a']")), "querySelect"),
        (format!("composeLimited('v', 'i', {})", with("fuel: 1")), "composeLimited"),
        (format!("llm.complete({})", with(REQUEST)), "complete"),
    ] {
        assert_refused(&source, &[function]);
    }
}

#[test]
fn get_and_get_at_look_only_at_the_argument_after_the_last() {
    let _host = arm();
    assert_refused("obj.get('n', function () {})", &["get", "getManyAt"]);
    assert_refused("obj.getAt('p', 'n', function () {})", &["getAt", "getManyAt"]);
    for source in ["obj.get('n', 1, {})", "obj.getAt('p', 'n', 1, {})"] {
        take_calls();
        returned(&format!("{source}; return 1;"));
        assert_eq!(take_calls().len(), 1, "{source}");
    }
}
