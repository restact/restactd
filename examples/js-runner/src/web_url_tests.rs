//! URL and URLSearchParams (restactd#2198): the WHATWG URL Standard subset a verb can rely on. The URL cells are a curated set
//! of web-platform-tests urltestdata cases written out here, not a vendored data file. IDNA is ASCII-only (a non-ASCII host is a
//! TypeError, an xn-- host works) and an input over 16 KiB of UTF-8 is a TypeError.
use super::web_text_tests::{js, js_heap, js_ticks};

fn ok(body: &str) {
    assert_eq!(js(body), "ok");
}

fn stopped(r: Result<String, (String, String)>, code: &str, what: &str) {
    match r {
        Err((c, m)) => assert_eq!(c, code, "{what}: {m}"),
        Ok(v) => panic!("{what}: expected {code}, the call answered {v:?}"),
    }
}

const MIB: usize = 1024 * 1024;

/// The URL components a case compares, read in one string.
const URL_PRELUDE: &str = r#"
function parts(u) {
    return [u.href, u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash].join(' | ');
}
function fails(input, base) { try { new URL(input, base); return 'parsed'; } catch (e) { return e instanceof TypeError ? 'TypeError' : 'wrong:' + (e && e.name); } }
function msgOf(f) { try { f(); return 'none'; } catch (e) { return e.name + ': ' + e.message; } }
function qs(p) { return p.toString(); }
function pairs(p) { var o = []; p.forEach(function (v, k) { o.push(k + '=' + v); }); return o.join('&'); }
"#;

fn oku(body: &str) {
    ok(&format!("{URL_PRELUDE}\n{body}"));
}

#[test]
fn url_and_search_params_are_classes_with_global_property_attributes() {
    ok(r#"
        need('URL'); need('URLSearchParams');
        ['URL', 'URLSearchParams'].forEach(function (n) {
            var d = Object.getOwnPropertyDescriptor(globalThis, n);
            eq(n + ' is a data property', d && typeof d.value, 'function');
            eq(n + ' writable', d.writable, true);
            eq(n + ' configurable', d.configurable, true);
            eq(n + ' enumerable', d.enumerable, false);
            eq(n + ' name', globalThis[n].name, n);
            eq(n + ' called without new', thrown(function () { globalThis[n](); }), 'TypeError');
        });
        eq('url tag', Object.prototype.toString.call(new URL('http://a/')), '[object URL]');
        eq('params tag', Object.prototype.toString.call(new URLSearchParams()), '[object URLSearchParams]');
        eq('canParse', typeof URL.canParse, 'function');
        eq('parse', typeof URL.parse, 'function');
        eq('no createObjectURL without Blob', typeof URL.createObjectURL, 'undefined');
        eq('no revokeObjectURL', typeof URL.revokeObjectURL, 'undefined');
        eq('a getter on the wrong receiver', thrown(function () { Object.getOwnPropertyDescriptor(URL.prototype, 'href').get.call({}); }), 'TypeError');
        eq('a method on the wrong receiver', thrown(function () { URLSearchParams.prototype.get.call({}, 'a'); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn absolute_urls_parse_to_the_whatwg_components() {
    oku(r#"
        need('URL');
        var cases = [
            ['http://example.com/a/b?x=1#h', undefined, 'http://example.com/a/b?x=1#h | http://example.com | http: |  |  | example.com | example.com |  | /a/b | ?x=1 | #h'],
            ['HTTP://EXAMPLE.COM:80/', undefined, 'http://example.com/ | http://example.com | http: |  |  | example.com | example.com |  | / |  | '],
            ['http://example.com:8080', undefined, 'http://example.com:8080/ | http://example.com:8080 | http: |  |  | example.com:8080 | example.com | 8080 | / |  | '],
            ['https://user:pa%20ss@host.test:444/p', undefined, 'https://user:pa%20ss@host.test:444/p | https://host.test:444 | https: | user | pa%20ss | host.test:444 | host.test | 444 | /p |  | '],
            ['https://u@h/', undefined, 'https://u@h/ | https://h | https: | u |  | h | h |  | / |  | '],
            ['ws://a:80/x', undefined, 'ws://a/x | ws://a | ws: |  |  | a | a |  | /x |  | '],
            ['wss://a:443/x', undefined, 'wss://a/x | wss://a | wss: |  |  | a | a |  | /x |  | '],
            ['ftp://a:21/x', undefined, 'ftp://a/x | ftp://a | ftp: |  |  | a | a |  | /x |  | '],
            ['http://a/b/../c/./d', undefined, 'http://a/c/d | http://a | http: |  |  | a | a |  | /c/d |  | '],
            ['http://a/b/%2e%2E/c', undefined, 'http://a/c | http://a | http: |  |  | a | a |  | /c |  | '],
            ['http://a/%7Efoo', undefined, 'http://a/%7Efoo | http://a | http: |  |  | a | a |  | /%7Efoo |  | '],
            ['http://a/ b', undefined, 'http://a/%20b | http://a | http: |  |  | a | a |  | /%20b |  | '],
            ['http://a/?q=a b', undefined, 'http://a/?q=a%20b | http://a | http: |  |  | a | a |  | / | ?q=a%20b | '],
            ["http://a/?q='x'", undefined, 'http://a/?q=%27x%27 | http://a | http: |  |  | a | a |  | / | ?q=%27x%27 | '],
            ['http://a/#a b', undefined, 'http://a/#a%20b | http://a | http: |  |  | a | a |  | / |  | #a%20b'],
            ['http://a/\\b\\c', undefined, 'http://a//b/c | http://a | http: |  |  | a | a |  | //b/c |  | '],
            ['ht\ttp://a\n/b\r', undefined, 'http://a/b | http://a | http: |  |  | a | a |  | /b |  | '],
            ['  http://a/  ', undefined, 'http://a/ | http://a | http: |  |  | a | a |  | / |  | '],
            ['http://[::1]:3000/', undefined, 'http://[::1]:3000/ | http://[::1]:3000 | http: |  |  | [::1]:3000 | [::1] | 3000 | / |  | '],
            ['http://[0:0:0:0:0:0:0:1]/', undefined, 'http://[::1]/ | http://[::1] | http: |  |  | [::1] | [::1] |  | / |  | '],
            ['http://[2001:DB8::1]/', undefined, 'http://[2001:db8::1]/ | http://[2001:db8::1] | http: |  |  | [2001:db8::1] | [2001:db8::1] |  | / |  | '],
            ['http://0x7f.1/', undefined, 'http://127.0.0.1/ | http://127.0.0.1 | http: |  |  | 127.0.0.1 | 127.0.0.1 |  | / |  | '],
            ['http://3232235777/', undefined, 'http://192.168.1.1/ | http://192.168.1.1 | http: |  |  | 192.168.1.1 | 192.168.1.1 |  | / |  | '],
            ['http://a.com./', undefined, 'http://a.com./ | http://a.com. | http: |  |  | a.com. | a.com. |  | / |  | '],
            ['HTTP://A.B.example/', undefined, 'http://a.b.example/ | http://a.b.example | http: |  |  | a.b.example | a.b.example |  | / |  | '],
            ['http://xn--nxasmq6b.example/', undefined, 'http://xn--nxasmq6b.example/ | http://xn--nxasmq6b.example | http: |  |  | xn--nxasmq6b.example | xn--nxasmq6b.example |  | / |  | '],
            ['http://EXAMPLE.XN--NXASMQ6B/', undefined, 'http://example.xn--nxasmq6b/ | http://example.xn--nxasmq6b | http: |  |  | example.xn--nxasmq6b | example.xn--nxasmq6b |  | / |  | '],
            ['data:text/plain,hi there', undefined, 'data:text/plain,hi there | null | data: |  |  |  |  |  | text/plain,hi there |  | '],
            ['mailto:a@b.c?subject=x', undefined, 'mailto:a@b.c?subject=x | null | mailto: |  |  |  |  |  | a@b.c | ?subject=x | '],
            ['javascript:alert(1)', undefined, 'javascript:alert(1) | null | javascript: |  |  |  |  |  | alert(1) |  | '],
            ['blob:https://a.com/uuid-1', undefined, 'blob:https://a.com/uuid-1 | https://a.com | blob: |  |  |  |  |  | https://a.com/uuid-1 |  | '],
            ['file:///C:/a/../b', undefined, 'file:///C:/b | null | file: |  |  |  |  |  | /C:/b |  | '],
            ['file://host/share/x', undefined, 'file://host/share/x | null | file: |  |  | host | host |  | /share/x |  | '],
            ['foo://h:9/p?q#f', undefined, 'foo://h:9/p?q#f | null | foo: |  |  | h:9 | h | 9 | /p | ?q | #f'],
            ['foo:/a/../b', undefined, 'foo:/b | null | foo: |  |  |  |  |  | /b |  | ']
        ];
        cases.forEach(function (c) {
            var got;
            try { got = parts(new URL(c[0], c[1])); } catch (e) { got = 'threw ' + e.name; }
            eq('parse ' + JSON.stringify(c[0]), got, c[2]);
        });
        return done();
    "#);
}

#[test]
fn relative_references_resolve_against_a_base() {
    oku(r#"
        need('URL');
        var base = 'http://a/b/c/d?x=1#frag';
        var cases = [
            ['g', 'http://a/b/c/g'], ['./g', 'http://a/b/c/g'], ['g/', 'http://a/b/c/g/'], ['/g', 'http://a/g'], ['//g', 'http://g/'],
            ['?y', 'http://a/b/c/d?y'], ['g?y', 'http://a/b/c/g?y'], ['#s', 'http://a/b/c/d?x=1#s'], ['g#s', 'http://a/b/c/g#s'],
            ['', 'http://a/b/c/d?x=1'], ['.', 'http://a/b/c/'], ['./', 'http://a/b/c/'], ['..', 'http://a/b/'], ['../', 'http://a/b/'],
            ['../g', 'http://a/b/g'], ['../..', 'http://a/'], ['../../g', 'http://a/g'], ['../../../g', 'http://a/g'], ['/./g', 'http://a/g'],
            ['g.', 'http://a/b/c/g.'], ['..g', 'http://a/b/c/..g'], ['g/../h', 'http://a/b/c/h'], ['https:g', 'https://g/'],
            ['x:y', 'x:y'], ['https://other/p', 'https://other/p'], ['//o:81/q', 'http://o:81/q'], ['\\\\o/q', 'http://o/q']
        ];
        cases.forEach(function (c) {
            var got;
            try { got = new URL(c[0], base).href; } catch (e) { got = 'threw ' + e.name; }
            eq('resolve ' + JSON.stringify(c[0]), got, c[1]);
        });
        eq('base given as a URL object', new URL('x', new URL('http://a/b/c')).href, 'http://a/b/x');
        eq('base given as an object with toString', new URL('x', { toString: function () { return 'http://q/r/s'; } }).href, 'http://q/r/x');
        eq('an unparseable base fails even for an absolute input', fails('http://a/', 'nonsense'), 'TypeError');
        eq('undefined base', fails('http://a/', undefined), 'parsed');
        eq('a relative input needs a base', fails('/x'), 'TypeError');
        eq('an opaque-path base cannot resolve a relative path', fails('b', 'mailto:a@b.c'), 'TypeError');
        eq('but a fragment can', new URL('#f', 'mailto:a@b.c').href, 'mailto:a@b.c#f');
        eq('file base', new URL('../x', 'file:///a/b/c').href, 'file:///a/x');
        return done();
    "#);
}

#[test]
fn invalid_urls_throw_a_type_error_with_a_fixed_message() {
    oku(r#"
        need('URL');
        ['', ' ', 'http://', 'http:///', 'http://a b/', 'http://a:99999/', 'http://a:b/', 'http://[::1/', 'http://[::g]/', 'http://1.2.3.256/',
         'http://a%/', 'http://%zz/', 'http://exa<mple/', 'http://a@/', 'http://:80/', 'https://', 'a', '//a/b', '/p', '?q', '#f', 'http://[1:2:3:4:5:6:7:8:9]/',
         'http://a\u0001b/', 'ws://[::1', 'http://\u00ad/'].forEach(function (s) {
            eq('invalid ' + JSON.stringify(s), fails(s), 'TypeError');
        });
        var e;
        try { new URL('http://'); } catch (x) { e = x; }
        eq('message', e.message, 'Invalid URL');
        var echo;
        try { new URL('http://secret-host-name b/'); } catch (x) { echo = x; }
        eq('message echoes no input', /secret/.test(echo.message), false);
        eq('no argument', thrown(function () { new URL(); }), 'TypeError');
        eq('undefined argument', fails(undefined), 'TypeError');
        eq('a symbol is not converted', thrown(function () { new URL(Symbol('s')); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn a_host_with_non_ascii_characters_is_refused_and_xn_hosts_work() {
    oku(r#"
        need('URL');
        eq('latin', fails('http://caf\u00e9.example/'), 'TypeError');
        eq('cjk', fails('http://\u65e5\u672c.jp/'), 'TypeError');
        eq('emoji', fails('http://\ud83d\ude00.example/'), 'TypeError');
        eq('a non-ASCII host in a base', fails('/p', 'http://caf\u00e9.example/'), 'TypeError');
        eq('fullwidth', fails('http://\uff41.example/'), 'TypeError');
        eq('xn-- host', new URL('http://xn--caf-dma.example/').hostname, 'xn--caf-dma.example');
        eq('xn-- host, upper case', new URL('http://XN--CAF-DMA.example/').hostname, 'xn--caf-dma.example');
        eq('non-ASCII in the path is percent-encoded', new URL('http://a/caf\u00e9').pathname, '/caf%C3%A9');
        eq('non-ASCII in the query', new URL('http://a/?q=\u20ac').search, '?q=%E2%82%AC');
        eq('non-ASCII in the fragment', new URL('http://a/#\u20ac').hash, '#%E2%82%AC');
        eq('non-ASCII in userinfo', new URL('http://\u00e9@a/').username, '%C3%A9');
        eq('a lone surrogate in the path becomes U+FFFD', new URL('http://a/\ud800').pathname, '/%EF%BF%BD');
        eq('a host setter refuses non-ASCII too', (function () { var u = new URL('http://a/'); u.host = 'caf\u00e9.example'; return u.host; })(), 'a');
        return done();
    "#);
}

#[test]
fn every_component_has_a_setter_that_follows_the_url_standard() {
    oku(r#"
        need('URL');
        var u = new URL('http://user:pw@example.com:8080/a/b?x=1#h');
        u.protocol = 'https'; eq('protocol', u.href, 'https://user:pw@example.com:8080/a/b?x=1#h');
        u.protocol = 'ftp:'; eq('special to special', u.protocol, 'ftp:');
        u.protocol = 'mailto'; eq('special to non-special is ignored', u.protocol, 'ftp:');
        u.protocol = '1bad'; eq('an invalid scheme is ignored', u.protocol, 'ftp:');
        u.protocol = 'http';
        u.username = 'a b'; eq('username', u.username, 'a%20b');
        u.password = 'p:@'; eq('password', u.password, 'p%3A%40');
        u.username = ''; u.password = ''; eq('credentials removed', u.href, 'http://example.com:8080/a/b?x=1#h');
        u.host = 'other.test:99'; eq('host with port', u.host, 'other.test:99');
        u.host = 'third.test'; eq('host without a port keeps the port', u.host, 'third.test:99');
        u.hostname = 'fourth.test'; eq('hostname', u.hostname, 'fourth.test');
        u.hostname = 'bad host'; eq('an invalid hostname is ignored', u.hostname, 'fourth.test');
        u.hostname = ''; eq('an empty hostname is ignored on a special URL', u.hostname, 'fourth.test');
        u.port = '81'; eq('port', u.port, '81');
        u.port = ''; eq('an empty port clears', u.port, '');
        u.port = '99999'; eq('an out-of-range port is ignored', u.port, '');
        u.port = 'abc'; eq('a non-numeric port is ignored', u.port, '');
        u.port = '8x'; eq('leading digits count', u.port, '8');
        u.port = '80'; eq('the default port is dropped', u.port, '');
        u.pathname = '/x y/../z'; eq('pathname', u.pathname, '/z');
        u.pathname = 'rel'; eq('a relative pathname is rooted', u.pathname, '/rel');
        u.search = 'q=1 2'; eq('search without ?', u.search, '?q=1%202');
        u.search = '?r=3'; eq('search with ?', u.search, '?r=3');
        u.search = ''; eq('an empty search clears', u.href.indexOf('?'), -1);
        u.hash = 'f g'; eq('hash', u.hash, '#f%20g');
        u.hash = '#h2'; eq('hash with #', u.hash, '#h2');
        u.hash = ''; eq('an empty hash clears', u.href.indexOf('#'), -1);
        u.href = 'https://new.test/p?q#f'; eq('href', u.href + ' ' + u.hash, 'https://new.test/p?q#f #f');
        eq('an invalid href throws', thrown(function () { u.href = 'nope'; }), 'TypeError');
        eq('and leaves the URL as it was', u.href, 'https://new.test/p?q#f');
        var m = new URL('mailto:a@b.c');
        m.pathname = 'x@y.z'; eq('an opaque path has no setter', m.pathname, 'a@b.c');
        m.host = 'h'; eq('and no host', m.host, '');
        var f = new URL('file:///a');
        f.port = '80'; eq('a file URL has no port', f.port, '');
        f.username = 'u'; eq('and no credentials', f.username, '');
        eq('origin is read-only', (function () { var x = new URL('http://a/'); try { x.origin = 'http://b'; } catch (e) { if (!(e instanceof TypeError)) return 'wrong:' + e; } return x.origin; })(), 'http://a');
        eq('searchParams is read-only', (function () { var x = new URL('http://a/?z=1'); var p = x.searchParams; try { x.searchParams = 'q=2'; } catch (e) { if (!(e instanceof TypeError)) return 'wrong:' + e; } return x.searchParams === p; })(), true);
        return done();
    "#);
}

#[test]
fn can_parse_and_parse_report_without_throwing() {
    oku(r#"
        need('URL');
        eq('canParse true', URL.canParse('http://a/'), true);
        eq('canParse false', URL.canParse('nope'), false);
        eq('canParse with base', URL.canParse('/p', 'http://a/'), true);
        eq('canParse with a bad base', URL.canParse('/p', 'bad'), false);
        eq('canParse without arguments', thrown(function () { URL.canParse(); }), 'TypeError');
        eq('canParse undefined base', URL.canParse('http://a/', undefined), true);
        var p = URL.parse('/p?q', 'http://a/b');
        eq('parse', p instanceof URL && p.href, 'http://a/p?q');
        eq('parse failure is null', URL.parse('nope'), null);
        eq('parse with a bad base is null', URL.parse('/p', 'bad'), null);
        eq('parse without arguments', thrown(function () { URL.parse(); }), 'TypeError');
        eq('a throwing toString propagates', (function () { try { URL.canParse({ toString: function () { throw new RangeError('x'); } }); } catch (e) { return e.name; } })(), 'RangeError');
        eq('a non-ASCII host', URL.canParse('http://caf\u00e9.example/'), false);
        return done();
    "#);
}

#[test]
fn serialization_conversions_and_json() {
    oku(r#"
        need('URL');
        var u = new URL('http://a/b?c#d');
        eq('toString', u.toString(), 'http://a/b?c#d');
        eq('String', String(u), 'http://a/b?c#d');
        eq('toJSON', u.toJSON(), 'http://a/b?c#d');
        eq('JSON.stringify', JSON.stringify({ u: u }), '{"u":"http://a/b?c#d"}');
        eq('template literal', u + '', 'http://a/b?c#d');
        eq('a URL as the input of another', new URL(u).href, 'http://a/b?c#d');
        eq('a URL as the base of another', new URL('x', u).href, 'http://a/x');
        eq('no own enumerable properties', Object.keys(u).length, 0);
        eq('searchParams is the same object every time', u.searchParams === u.searchParams, true);
        eq('searchParams class', u.searchParams instanceof URLSearchParams, true);
        eq('toJSON is a method of the prototype', typeof URL.prototype.toJSON, 'function');
        return done();
    "#);
}

#[test]
fn the_input_cap_is_16_kib_of_utf8_counted_once() {
    oku(r#"
        need('URL');
        var prefix = 'http://a/';
        var atCap = prefix + 'a'.repeat(16384 - prefix.length);
        eq('exactly 16 KiB', atCap.length, 16384);
        eq('at the cap', new URL(atCap).pathname.length, 16384 - 8);
        eq('one byte over', fails(atCap + 'a'), 'TypeError');
        eq('canParse over the cap', URL.canParse(atCap + 'a'), false);
        eq('parse over the cap', URL.parse(atCap + 'a'), null);
        eq('16,384 ASCII bytes against a base', new URL('a'.repeat(16384), prefix).pathname.length, 16385);
        eq('and one more', fails('a'.repeat(16385), prefix), 'TypeError');
        eq('5,461 three-byte characters', new URL('\u20ac'.repeat(5461), prefix).pathname.length, 1 + 9 * 5461);
        eq('5,462 three-byte characters', fails('\u20ac'.repeat(5462), prefix), 'TypeError');
        eq('canParse at the byte limit', URL.canParse('\u20ac'.repeat(5461), prefix), true);
        eq('canParse over the byte limit', URL.canParse('\u20ac'.repeat(5462), prefix), false);
        eq('parse over the byte limit', URL.parse('\u20ac'.repeat(5462), prefix), null);
        eq('padded to the limit with ASCII', new URL('\u20ac'.repeat(5461) + 'a', prefix).pathname.length, 1 + 9 * 5461 + 1);
        eq('one byte more', fails('\u20ac'.repeat(5461) + 'ab', prefix), 'TypeError');
        eq('8,192 two-byte characters', new URL('\xe9'.repeat(8192), prefix).pathname.length, 1 + 6 * 8192);
        eq('8,193 two-byte characters', fails('\xe9'.repeat(8193), prefix), 'TypeError');
        var rocket = String.fromCodePoint(0x1f600);
        eq('4,096 astral characters', new URL(rocket.repeat(4096), prefix).pathname.length, 1 + 12 * 4096);
        eq('4,097 astral characters', fails(rocket.repeat(4097), prefix), 'TypeError');
        eq('5,461 lone surrogates', new URL('\ud800'.repeat(5461), prefix).pathname.length, 1 + 9 * 5461);
        eq('5,462 lone surrogates count three bytes each', fails('\ud800'.repeat(5462), prefix), 'TypeError');
        eq('a base over the limit', fails('x', 'http://a/' + 'b'.repeat(16384)), 'TypeError');
        eq('a base of 5,462 three-byte characters', fails('x', 'http://a/' + '\u20ac'.repeat(5462)), 'TypeError');
        eq('a setter over the limit is refused and leaves the URL as it was', (function () { var u = new URL('http://a/p'); var m = msgOf(function () { u.pathname = '\u20ac'.repeat(5462); }); return m + ' ' + u.pathname; })(), 'TypeError: The URL is too long /p');
        eq('a base at the cap', new URL('x', atCap.slice(0, -1) + '/').pathname.length, 16384 - 8 + 1);
        return done();
    "#);
}
#[test]
fn search_params_and_url_are_linked_in_both_directions() {
    oku(r#"
        need('URL'); need('URLSearchParams');
        var u = new URL('http://a/p?x=1&y=2#h');
        var sp = u.searchParams;
        eq('initial', pairs(sp), 'x=1&y=2');
        sp.append('z', '3 4');
        eq('append updates the URL', u.search, '?x=1&y=2&z=3+4');
        eq('href follows', u.href, 'http://a/p?x=1&y=2&z=3+4#h');
        sp.set('x', '9'); eq('set', u.search, '?x=9&y=2&z=3+4');
        sp.delete('y'); eq('delete', u.search, '?x=9&z=3+4');
        sp.sort(); eq('sort', u.search, '?x=9&z=3+4');
        u.search = '?k=v&k=w'; eq('setting search re-parses the list', pairs(sp), 'k=v&k=w');
        eq('the same object', u.searchParams === sp, true);
        u.search = ''; eq('an empty search empties the list', sp.size, 0);
        u.href = 'http://b/?m=1'; eq('setting href re-parses the list', pairs(sp), 'm=1');
        sp.delete('m'); eq('an emptied list removes the query', u.href, 'http://b/');
        u.hash = 'f'; sp.append('n', '1');
        eq('the fragment is kept', u.href, 'http://b/?n=1#f');
        var e = new URL('http://a/?');
        eq('an empty query is kept until the list is touched', e.href, 'http://a/?');
        eq('and has no pairs', e.searchParams.size, 0);
        var twice = new URL('http://a/?a=%20b+c');
        eq('parsed pairs', pairs(twice.searchParams), 'a= b c');
        twice.searchParams.append('d', 'e');
        eq('the whole query is reserialized after a change', twice.search, '?a=+b+c&d=e');
        var untouched = new URL('http://a/?a=%20b+c');
        untouched.searchParams.get('a');
        eq('a read does not rewrite the query', untouched.search, '?a=%20b+c');
        var saved = globalThis.URLSearchParams;
        delete globalThis.URLSearchParams;
        var v = new URL('http://a/?q=1');
        eq('the params object does not depend on the global', v.searchParams.get('q'), '1');
        eq('and is an instance of the original class', v.searchParams instanceof saved, true);
        globalThis.URLSearchParams = function Fake() { throw new Error('hijacked'); };
        eq('even after the global is replaced', new URL('http://a/?w=2').searchParams.get('w'), '2');
        globalThis.URLSearchParams = saved;
        return done();
    "#);
}

#[test]
fn search_params_init_forms() {
    oku(r#"
        need('URLSearchParams');
        eq('no argument', qs(new URLSearchParams()), '');
        eq('undefined', qs(new URLSearchParams(undefined)), '');
        eq('empty string', qs(new URLSearchParams('')), '');
        eq('null is the string null', qs(new URLSearchParams(null)), 'null=');
        eq('number', qs(new URLSearchParams(5)), '5=');
        eq('string', pairs(new URLSearchParams('a=1&b=2')), 'a=1&b=2');
        eq('leading question mark', pairs(new URLSearchParams('?a=1&b=2')), 'a=1&b=2');
        eq('only one question mark is dropped', pairs(new URLSearchParams('??a=1')), '?a=1');
        eq('sequence of pairs', pairs(new URLSearchParams([['a', '1'], ['b', '2'], ['a', '3']])), 'a=1&b=2&a=3');
        eq('a pair of the wrong length (1)', thrown(function () { new URLSearchParams([['a']]); }), 'TypeError');
        eq('a pair of the wrong length (3)', thrown(function () { new URLSearchParams([['a', 'b', 'c']]); }), 'TypeError');
        eq('a pair that is not iterable', thrown(function () { new URLSearchParams([5]); }), 'TypeError');
        eq('record', pairs(new URLSearchParams({ a: '1', b: 2 })), 'a=1&b=2');
        eq('another URLSearchParams', pairs(new URLSearchParams(new URLSearchParams('a=1&a=2'))), 'a=1&a=2');
        eq('a Map', pairs(new URLSearchParams(new Map([['m', 'n']]))), 'm=n');
        eq('a generator of pairs', pairs(new URLSearchParams((function* () { yield ['g', 'h']; yield ['i', 'j']; })())), 'g=h&i=j');
        eq('an iterable of strings is not pairs', thrown(function () { new URLSearchParams(['ab']); }), 'TypeError');
        eq('values are converted with ToString', pairs(new URLSearchParams([['a', { toString: function () { return 'z'; } }], ['b', null], ['c', undefined]])), 'a=z&b=null&c=undefined');
        eq('a Symbol value is refused', thrown(function () { new URLSearchParams([['a', Symbol('s')]]); }), 'TypeError');
        eq('a Symbol init is refused', thrown(function () { new URLSearchParams(Symbol('s')); }), 'TypeError');
        eq('an object with toString is a record, not a string', pairs(new URLSearchParams({ toString: function () { return 'a=1'; } })).indexOf('toString='), 0);
        var sym = { a: '1' }; sym[Symbol('s')] = '2';
        eq('symbol keys are skipped', pairs(new URLSearchParams(sym)), 'a=1');
        var hidden = { a: '1' }; Object.defineProperty(hidden, 'h', { value: '2', enumerable: false });
        eq('non-enumerable keys are skipped', pairs(new URLSearchParams(hidden)), 'a=1');
        var inherited = Object.create({ p: '1' }); inherited.own = '2';
        eq('inherited keys are skipped', pairs(new URLSearchParams(inherited)), 'own=2');
        eq('integer keys come first', pairs(new URLSearchParams({ b: 'x', 2: 'y', 1: 'z' })), '1=z&2=y&b=x');
        eq('an own __proto__ key is a pair', pairs(new URLSearchParams(JSON.parse('{"__proto__":"p"}'))), '__proto__=p');
        eq('a lone surrogate becomes U+FFFD', new URLSearchParams([['a', '\ud800']]).get('a'), '\ufffd');
        eq('a lone surrogate in a key', new URLSearchParams([['\udc00', 'v']]).has('\ufffd'), true);
        return done();
    "#);
}

#[test]
fn record_init_converts_in_webidl_order_and_getters_propagate() {
    oku(r#"
        need('URLSearchParams');
        var log = [];
        var target = { a: '1', b: '2' };
        var p = new Proxy(target, {
            get: function (t, k, r) { log.push('get:' + String(k)); return Reflect.get(t, k, r); },
            ownKeys: function (t) { log.push('ownKeys'); return Reflect.ownKeys(t); },
            getOwnPropertyDescriptor: function (t, k) { log.push('gopd:' + String(k)); return Reflect.getOwnPropertyDescriptor(t, k); },
            has: function (t, k) { log.push('has:' + String(k)); return Reflect.has(t, k); }
        });
        var sp = new URLSearchParams(p);
        eq('result', pairs(sp), 'a=1&b=2');
        eq('trap order', log.join(' '), 'get:Symbol(Symbol.iterator) ownKeys gopd:a get:a gopd:b get:b');
        var order = [];
        var rec = { get a() { order.push('a'); return '1'; }, get b() { order.push('b'); return '2'; } };
        new URLSearchParams(rec);
        eq('getters run in key order', order.join(','), 'a,b');
        var boom = new RangeError('boom'), ran = [];
        var thrower = { get a() { throw boom; }, get b() { ran.push('b'); return '2'; } };
        var caught;
        try { new URLSearchParams(thrower); } catch (e) { caught = e; }
        eq('a throwing getter propagates the same error', caught === boom, true);
        eq('and later getters do not run', ran.length, 0);
        var bad = { get [Symbol.iterator]() { throw boom; } };
        var c2;
        try { new URLSearchParams(bad); } catch (e) { c2 = e; }
        eq('a throwing @@iterator getter propagates', c2 === boom, true);
        var vs = { a: { toString: function () { throw boom; } } };
        var c3;
        try { new URLSearchParams(vs); } catch (e) { c3 = e; }
        eq('a throwing value conversion propagates', c3 === boom, true);
        var revoked = Proxy.revocable({}, {}); revoked.revoke();
        eq('a revoked proxy', thrown(function () { new URLSearchParams(revoked.proxy); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn string_parsing_follows_application_x_www_form_urlencoded() {
    oku(r#"
        need('URLSearchParams');
        function one(s) { var p = new URLSearchParams(s); var o = []; p.forEach(function (v, k) { o.push(JSON.stringify([k, v])); }); return o.join(''); }
        eq('plus is a space', one('a=b+c'), '["a","b c"]');
        eq('percent-decoding', one('a=%41%e2%82%ac'), '["a","A\u20ac"]');
        eq('key decoding', one('%61+b=1'), '["a b","1"]');
        eq('an invalid escape is kept', one('a=%zz%4'), '["a","%zz%4"]');
        eq('invalid UTF-8 becomes U+FFFD', one('a=%ff'), '["a","\ufffd"]');
        eq('a truncated sequence', one('a=%e2%82'), '["a","\ufffd"]');
        eq('a name without a value', one('a'), '["a",""]');
        eq('an empty value', one('a='), '["a",""]');
        eq('an empty name', one('=v'), '["","v"]');
        eq('a second equals belongs to the value', one('a=b=c'), '["a","b=c"]');
        eq('empty segments are skipped', one('&&a=1&&b=2&'), '["a","1"]["b","2"]');
        eq('semicolons are not separators', one('a=1;b=2'), '["a","1;b=2"]');
        eq('a fragment character is data', one('a=x#b'), '["a","x#b"]');
        eq('NUL', one('a=%00'), '["a","\\u0000"]');
        eq('duplicates are kept in order', one('a=1&b=2&a=3'), '["a","1"]["b","2"]["a","3"]');
        eq('non-ASCII input', one('k=\u00e9'), '["k","\u00e9"]');
        eq('a very long value', new URLSearchParams('a=' + 'x'.repeat(100000)).get('a').length, 100000);
        return done();
    "#);
}

#[test]
fn serialization_encodes_the_urlencoded_byte_set() {
    oku(r#"
        need('URLSearchParams');
        function ser(v) { var p = new URLSearchParams(); p.append('k', v); return p.toString().slice(2); }
        eq('space is plus', ser('a b'), 'a+b');
        eq('unreserved kept', ser('*-._09azAZ'), '*-._09azAZ');
        eq('tilde', ser('~'), '%7E');
        eq('apostrophe', ser("'"), '%27');
        eq('parentheses', ser('()'), '%28%29');
        eq('bang', ser('!'), '%21');
        eq('delimiters', ser('&=+%#;/?:@,$'), '%26%3D%2B%25%23%3B%2F%3F%3A%40%2C%24');
        eq('euro', ser('\u20ac'), '%E2%82%AC');
        eq('astral', ser('\ud83d\ude00'), '%F0%9F%98%80');
        eq('a lone surrogate', ser('\ud800'), '%EF%BF%BD');
        eq('control characters', ser('\u0001\n'), '%01%0A');
        eq('NUL', ser('\u0000'), '%00');
        var p = new URLSearchParams(); p.append('a b', '1'); p.append('\u00e9', '2');
        eq('names are encoded too', p.toString(), 'a+b=1&%C3%A9=2');
        eq('empty list', new URLSearchParams().toString(), '');
        eq('a round trip', new URLSearchParams(new URLSearchParams('a=%26&b=+').toString()).get('a'), '&');
        return done();
    "#);
}

#[test]
fn the_methods_follow_the_spec() {
    oku(r#"
        need('URLSearchParams');
        var p = new URLSearchParams('a=1&b=2&a=3&c=4');
        eq('size', p.size, 4);
        eq('get returns the first', p.get('a'), '1');
        eq('get of a missing name', p.get('z'), null);
        eq('getAll', JSON.stringify(p.getAll('a')), '["1","3"]');
        eq('getAll of a missing name', JSON.stringify(p.getAll('z')), '[]');
        eq('has', p.has('b'), true);
        eq('has missing', p.has('z'), false);
        eq('has with a matching value', p.has('a', '3'), true);
        eq('has with a different value', p.has('a', '9'), false);
        eq('has with an undefined value ignores it', p.has('a', undefined), true);
        eq('has with an empty value is a value', p.has('a', ''), false);
        var d = new URLSearchParams('a=1&b=2&a=3&a=1');
        d.delete('a', '1'); eq('delete with a value removes only matching pairs', pairs(d), 'b=2&a=3');
        d.delete('a', undefined); eq('delete with an undefined value removes all', pairs(d), 'b=2');
        d.delete('missing'); eq('delete of a missing name', pairs(d), 'b=2');
        var s = new URLSearchParams('a=1&b=2&a=3');
        s.set('a', 'x'); eq('set replaces the first and drops the rest in place', pairs(s), 'a=x&b=2');
        s.set('new', 'y'); eq('set appends a new name', pairs(s), 'a=x&b=2&new=y');
        eq('append returns undefined', new URLSearchParams().append('a', 'b'), undefined);
        eq('set returns undefined', new URLSearchParams().set('a', 'b'), undefined);
        eq('size is live', (function () { var q = new URLSearchParams(); q.append('a', '1'); q.append('a', '2'); var n = q.size; q.delete('a'); return n + '/' + q.size; })(), '2/0');
        eq('size is an accessor', typeof Object.getOwnPropertyDescriptor(URLSearchParams.prototype, 'size').get, 'function');
        eq('size has no setter effect', (function () { var q = new URLSearchParams('a=1'); try { q.size = 9; } catch (e) { if (!(e instanceof TypeError)) return 'wrong:' + e; } return q.size; })(), 1);
        eq('append with one argument', thrown(function () { new URLSearchParams().append('a'); }), 'TypeError');
        eq('get without arguments', thrown(function () { new URLSearchParams().get(); }), 'TypeError');
        eq('set with one argument', thrown(function () { new URLSearchParams().set('a'); }), 'TypeError');
        eq('delete without arguments', thrown(function () { new URLSearchParams().delete(); }), 'TypeError');
        eq('has without arguments', thrown(function () { new URLSearchParams().has(); }), 'TypeError');
        eq('names are converted with ToString', (function () { var q = new URLSearchParams(); q.append(1, 2); return q.get('1'); })(), '2');
        eq('a Symbol name is refused', thrown(function () { new URLSearchParams().append(Symbol('s'), 'v'); }), 'TypeError');
        eq('a throwing conversion propagates', (function () { try { new URLSearchParams().append({ toString: function () { throw new RangeError('x'); } }, 'v'); } catch (e) { return e.name; } })(), 'RangeError');
        return done();
    "#);
}

#[test]
fn sort_is_stable_and_orders_names_by_utf16_code_units() {
    oku(r#"
        need('URLSearchParams');
        var p = new URLSearchParams([['b', '2'], ['a', '1'], ['b', '1'], ['a', '0']]);
        p.sort();
        eq('stable by name', pairs(p), 'a=1&a=0&b=2&b=1');
        var u = new URLSearchParams([['\ufffd', 'bmp'], ['\ud83d\ude00', 'astral']]);
        u.sort();
        eq('UTF-16 order puts a surrogate pair before U+FFFD', pairs(u), '\ud83d\ude00=astral&\ufffd=bmp');
        var c = new URLSearchParams([['B', '1'], ['a', '2'], ['_', '3'], ['1', '4'], ['', '5']]);
        c.sort();
        eq('code unit order', pairs(c), '=5&1=4&B=1&_=3&a=2');
        var many = new URLSearchParams();
        for (var i = 0; i < 200; i++) many.append(i % 2 ? 'x' : 'y', String(i));
        many.sort();
        var vals = []; many.forEach(function (v, k) { vals.push(k + v); });
        var xs = vals.filter(function (s) { return s[0] === 'x'; }).map(function (s) { return +s.slice(1); });
        eq('stability across many equal names', xs.every(function (v, j) { return j === 0 || xs[j - 1] < v; }), true);
        eq('x before y', vals[0][0] + vals[199][0], 'xy');
        eq('sort returns undefined', new URLSearchParams('b=1&a=2').sort(), undefined);
        eq('sort of an empty list', qs((function () { var q = new URLSearchParams(); q.sort(); return q; })()), '');
        var lone = new URLSearchParams([['\ud800', '1'], ['\ufffd', '2'], ['a', '3']]);
        lone.sort();
        eq('lone surrogates were replaced before ordering', pairs(lone), 'a=3&\ufffd=1&\ufffd=2');
        return done();
    "#);
}

#[test]
fn iteration_is_live_and_iterators_are_iterator_helpers_compatible() {
    oku(r#"
        need('URLSearchParams');
        var p = new URLSearchParams('a=1&b=2&c=3');
        var seen = [];
        for (var e of p) { seen.push(e[0]); if (e[0] === 'a') p.delete('a'); }
        eq('deleting the current pair skips the next one', seen.join(','), 'a,c');
        var q = new URLSearchParams('a=1');
        var grown = [], guard = 0;
        q.forEach(function (v, k) { grown.push(k); if (guard++ < 2) q.append('n' + guard, 'x'); });
        eq('forEach visits pairs appended during the walk', grown.join(','), 'a,n1,n2');
        var args;
        new URLSearchParams('k=v').forEach(function () { args = Array.prototype.slice.call(arguments); });
        eq('forEach arguments', args[0] + '/' + args[1] + '/' + (args[2] instanceof URLSearchParams), 'v/k/true');
        var self = {};
        new URLSearchParams('k=v').forEach(function () { self.t = this; }, self);
        eq('forEach thisArg', self.t === self, true);
        eq('forEach needs a function', thrown(function () { new URLSearchParams().forEach(5); }), 'TypeError');
        var it = new URLSearchParams('x=1&y=2').entries();
        eq('tag', Object.prototype.toString.call(it), '[object URLSearchParams Iterator]');
        eq('iterator is its own iterator', it[Symbol.iterator]() === it, true);
        var first = it.next();
        eq('entry shape', JSON.stringify(first), '{"value":["x","1"],"done":false}');
        it.next();
        var end = it.next();
        eq('exhausted', end.done + '/' + end.value, 'true/undefined');
        eq('stays exhausted', it.next().done, true);
        var all = new URLSearchParams('x=1&y=2');
        eq('keys', Array.from(all.keys()).join(','), 'x,y');
        eq('values', Array.from(all.values()).join(','), '1,2');
        eq('entries', JSON.stringify(Array.from(all.entries())), '[["x","1"],["y","2"]]');
        eq('@@iterator is entries', URLSearchParams.prototype[Symbol.iterator] === URLSearchParams.prototype.entries, true);
        eq('spread', JSON.stringify([...all]), '[["x","1"],["y","2"]]');
        eq('Object.fromEntries', JSON.stringify(Object.fromEntries(all)), '{"x":"1","y":"2"}');
        eq('iterator helpers', all.keys().toArray().join(','), 'x,y');
        eq('the iterator sees an append', (function () { var z = new URLSearchParams('a=1'); var i2 = z.keys(); i2.next(); z.append('b', '2'); return i2.next().value; })(), 'b');
        eq('next on the wrong receiver', thrown(function () { new URLSearchParams().entries().next.call({}); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn names_are_entries_never_property_keys() {
    oku(r#"
        need('URLSearchParams'); need('URL');
        var hits = '', keys = ['__proto__', 'constructor', 'toString', 'hasOwnProperty', 'href', '0', 'a', 'size'];
        keys.forEach(function (k) {
            Object.defineProperty(Object.prototype, k, { set: function () { hits += k + ','; }, get: function () { return undefined; }, configurable: true });
        });
        var p = new URLSearchParams('__proto__=1&constructor=2&toString=3&href=4&0=5');
        var g = [p.get('__proto__'), p.get('constructor'), p.get('toString'), p.size];
        var r = new URLSearchParams(JSON.parse('{"__proto__":"x","a":"y"}'));
        var rg = r.getAll('__proto__').join();
        var s = new URLSearchParams([['a', '1']]); s.append('__proto__', 'z'); s.set('constructor', 'w');
        var u = new URL('http://h/?__proto__=1&a=2'); u.searchParams.append('href', 'v');
        // The hooks come off before any assertion: a failing eq pushes onto an array, which would run the index setter.
        keys.forEach(function (k) { delete Object.prototype[k]; });
        eq('names that are Object.prototype members are pairs', g.join('|'), '1|2|3|5');
        eq('a record with an own __proto__ key', rg, 'x');
        eq('no setter on Object.prototype ran', hits, '');
        eq('the params objects gained no own keys', Object.keys(p).length + Object.keys(r).length + Object.keys(s).length, 0);
        eq('the URL gained none', Object.keys(u).length, 0);
        return done();
    "#);
}

#[test]
fn replacing_what_a_native_could_call_changes_nothing() {
    oku(r#"
        need('URL'); need('URLSearchParams');
        var u = new URL('http://a/p?x=1'), sp = new URLSearchParams('a=1&b=2');
        var TA = Object.getPrototypeOf(Uint8Array.prototype);
        Array.prototype[Symbol.iterator] = function () { throw new Error('hijacked iterator'); };
        Array.prototype.push = function () { throw new Error('hijacked push'); };
        Array.prototype.sort = function () { throw new Error('hijacked sort'); };
        Array.prototype.slice = function () { throw new Error('hijacked slice'); };
        String.prototype.split = function () { throw new Error('hijacked split'); };
        String.prototype.replace = function () { throw new Error('hijacked replace'); };
        String.prototype.indexOf = function () { throw new Error('hijacked indexOf'); };
        String.prototype.slice = function () { throw new Error('hijacked slice'); };
        String.prototype.toString = function () { throw new Error('hijacked toString'); };
        Object.defineProperty(TA, 'length', { get: function () { throw new Error('hijacked length'); }, configurable: true });
        encodeURIComponent = function () { throw new Error('hijacked encodeURIComponent'); };
        decodeURIComponent = function () { throw new Error('hijacked decodeURIComponent'); };
        Object.keys = function () { throw new Error('hijacked keys'); };
        eq('parse and getters', new URL('../q?z=2#f', u).href, 'http://a/q?z=2#f');
        sp.append('c', '3 4'); sp.sort(); sp.delete('a');
        eq('params methods', sp.toString(), 'b=2&c=3+4');
        eq('iteration', (function () { var n = 0; for (var e of sp) n++; return n; })(), 2);
        eq('a record init', new URLSearchParams({ k: 'v' }).toString(), 'k=v');
        eq('linkage', (function () { u.searchParams.append('y', '2'); return u.search; })(), '?x=1&y=2');
        return done();
    "#);
}

#[test]
fn a_long_url_or_query_ends_the_call_with_memory_limit_not_a_catchable_error() {
    let keep = |n: usize| {
        format!(
            "var kept = []; try {{ for (var k = 0; k < {n}; k++) kept.push(new URL('http://a/' + '\\u20ac'.repeat(5000) + k)); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;"
        )
    };
    assert_eq!(js_heap(&keep(1), 8 * MIB), Ok("kept 1".to_string()), "control: one 144 KB URL fits an 8 MiB heap");
    stopped(js_heap(&keep(200), 8 * MIB), "memory-limit", "two hundred retained 144 KB URLs under 8 MiB");
    let params = |n: usize| {
        format!(
            "var s = 'k=' + 'v'.repeat(1000000); var kept = []; try {{ for (var k = 0; k < {n}; k++) kept.push(new URLSearchParams(s)); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;"
        )
    };
    assert_eq!(js_heap(&params(2), 8 * MIB), Ok("kept 2".to_string()), "control: two 1 MB parameter lists fit");
    stopped(js_heap(&params(40), 8 * MIB), "memory-limit", "forty retained 1 MB parameter lists under 8 MiB");
    let ser = "var p = new URLSearchParams(); var v = 'x'.repeat(200000); var kept = []; \
               try { for (var k = 0; k < 400; k++) { p.append('k' + k, v); kept.push(p.toString()); } } catch (e) { return 'caught ' + e; } return 'kept ' + kept.length;";
    stopped(js_heap(ser, 24 * MIB), "memory-limit", "serialized lists that grow past the cap");
}
#[test]
fn a_url_cannot_grow_past_the_input_cap_through_its_linked_params() {
    oku(r#"
        need('URL'); need('URLSearchParams');
        var u = new URL('http://a/?x=1');
        var before = u.href;
        var unchanged = function (what) {
            eq(what + ': the URL is unchanged', u.href, before);
            eq(what + ': so is the list', u.searchParams.toString(), 'x=1');
        };
        eq('append of 64 KiB', thrown(function () { u.searchParams.append('a', 'v'.repeat(65536)); }), 'TypeError');
        unchanged('append of 64 KiB');
        eq('append of 32 Ki two-byte characters', thrown(function () { u.searchParams.append('a', '\xe9'.repeat(32768)); }), 'TypeError');
        unchanged('append of 32 Ki two-byte characters');
        eq('set of 64 KiB', thrown(function () { u.searchParams.set('x', 'v'.repeat(65536)); }), 'TypeError');
        unchanged('set of 64 KiB');
        u.searchParams.append('b', 'w'.repeat(10000));
        eq('a query that fits goes through', u.search.length, 1 + 'x=1&b='.length + 10000);
        eq('one that no longer fits is refused', thrown(function () { u.searchParams.append('c', 'w'.repeat(15000)); }), 'TypeError');
        eq('the list keeps its two pairs', u.searchParams.size, 2);
        eq('and the URL its query', u.search.length, 1 + 'x=1&b='.length + 10000);
        return done();
    "#);
}
#[test]
fn every_limit_refusal_has_one_text_and_invalid_input_keeps_its_own() {
    oku(r#"
        need('URL'); need('URLSearchParams');
        var LONG = 'TypeError: The URL is too long', BAD = 'TypeError: Invalid URL';
        var prefix = 'http://a/';
        eq('an input over the limit', msgOf(function () { new URL(prefix + 'a'.repeat(32768)); }), LONG);
        eq('an input over the byte limit', msgOf(function () { new URL('\u20ac'.repeat(5462), prefix); }), LONG);
        eq('a base over the limit', msgOf(function () { new URL('x', prefix + 'b'.repeat(32768)); }), LONG);
        eq('a base over the byte limit', msgOf(function () { new URL('x', prefix + '\u20ac'.repeat(5462)); }), LONG);
        eq('a parse that passes the href limit', msgOf(function () { new URL('\u20ac'.repeat(5461), prefix + 'p'.repeat(12000) + '/'); }), LONG);
        eq('a malformed input', msgOf(function () { new URL('http://'); }), BAD);
        eq('a malformed base', msgOf(function () { new URL('x', 'http://'); }), BAD);
        eq('a relative input with no base', msgOf(function () { new URL('x'); }), BAD);
        eq('canParse stays false', URL.canParse(prefix + 'a'.repeat(32768)), false);
        eq('parse stays null', URL.parse(prefix + 'a'.repeat(32768)), null);
        eq('href over the limit', msgOf(function () { new URL(prefix).href = prefix + 'a'.repeat(32768); }), LONG);
        eq('href malformed', msgOf(function () { new URL(prefix).href = 'http://'; }), BAD);
        var big = 'q'.repeat(40000), wide = '\u20ac'.repeat(5462);
        ['href', 'protocol', 'username', 'password', 'host', 'hostname', 'port', 'pathname', 'search', 'hash'].forEach(function (name) {
            [big, wide].forEach(function (v) {
                var u = new URL('http://user:pw@a:81/p?q=1#h'), before = u.href;
                eq(name + ' set to ' + v.length + ' units', msgOf(function () { u[name] = v; }), LONG);
                eq(name + ' leaves the URL as it was', u.href, before);
            });
        });
        var u = new URL('http://a/?x=1');
        var sp = u.searchParams;
        u.pathname = '\u20ac'.repeat(4500);
        eq('a rewrite of the linked list that could pass the href limit', msgOf(function () { sp.append('k', 'w'.repeat(14000)); }), LONG);
        eq('the list is as it was', sp.size, 1);
        eq('a linked list past the query limit', msgOf(function () { new URL('http://a/').searchParams.append('k', 'v'.repeat(40000)); }), LONG);
        eq('a standalone list is not a URL', msgOf(function () { new URLSearchParams().append('k', 'v'.repeat(40000)); }), 'none');
        return done();
    "#);
}
#[test]
fn the_origin_of_a_blob_url_is_null_when_its_inner_url_is_refused_and_is_unchanged_otherwise() {
    oku(r#"
        need('URL');
        var one = 'blob:http://xn--9ca' + 'a'.repeat(1997) + '/';
        var many = 'blob:http://' + Array(12).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/';
        eq('one long punycode label', new URL(one).origin, 'null');
        eq('12 labels of 1,000 digits', new URL(many).origin, 'null');
        eq('an escaped prefix', new URL('blob:http://%78n--' + 'a'.repeat(64) + '/').origin, 'null');
        eq('a host of 256 characters', new URL('blob:http://' + 'a'.repeat(256) + '/').origin, 'null');
        eq('an ordinary http inner URL', new URL('blob:http://example.com/x').origin, 'http://example.com');
        eq('a port is kept', new URL('blob:https://example.com:8443/x').origin, 'https://example.com:8443');
        eq('a valid xn-- label of 63 characters', new URL('blob:http://xn--9ca' + 'a'.repeat(56) + '/').origin, 'http://xn--9ca' + 'a'.repeat(56));
        eq('a host of 255 characters', new URL('blob:http://' + 'a'.repeat(63) + ('.' + 'a'.repeat(63)).repeat(3) + '/').origin.length, 'http://'.length + 255);
        eq('an inner URL that does not parse', new URL('blob:nope').origin, 'null');
        eq('an inner URL that is not http or https is opaque', new URL('blob:foo://a/').origin, 'null');
        eq('an inner ws, wss, ftp or file URL is opaque', ['blob:ws://a/', 'blob:wss://a:81/', 'blob:ftp://a/x', 'blob:file:///x'].map(function (s) { return new URL(s).origin; }).join(' '), 'null null null null');
        eq('a nested blob is opaque', new URL('blob:blob:http://a/').origin, 'null');
        eq('a path past the input limit', new URL('blob:http://a/' + '\u20ac'.repeat(4000)).origin, 'null');
        eq('a path of 40,500 characters once percent-encoded', new URL('blob:http://a/' + '\u20ac'.repeat(4500)).origin, 'null');
        eq('a path just inside the limit keeps its origin', new URL('blob:http://a/' + 'p'.repeat(16000)).origin, 'http://a');
        eq('the origin of a URL that is not a blob is not changed', [new URL('https://a.example:8443/').origin, new URL('file:///x').origin, new URL('foo://a/').origin, new URL('ws://a:81/').origin].join(' '), 'https://a.example:8443 null null ws://a:81');
        eq('origin is still read-only', (function () { var x = new URL('blob:http://a/'); try { x.origin = 'http://b'; } catch (e) { if (!(e instanceof TypeError)) return 'wrong:' + e; } return x.origin; })(), 'http://a');
        return done();
    "#);
}

#[test]
fn reading_the_origin_of_a_long_blob_url_is_charged_to_the_cpu_budget() {
    let control = looped("var u = new URL('blob:http://a/' + 'p'.repeat(16000));", "k = k;", 500);
    assert_eq!(js_ticks(&control, CAP).as_deref(), Ok("ran"));
    let body = looped("var u = new URL('blob:http://a/' + 'p'.repeat(16000));", "u.origin;", 500);
    stopped(js_ticks(&body, CAP), "cpu-budget", "500 reads of the origin of a blob URL with a 32 K path");
}

#[test]
fn a_special_scheme_host_the_parser_would_spend_quadratic_time_on_is_refused_before_it_is_parsed() {
    oku(r#"
        need('URL');
        var LONG = 'TypeError: The URL is too long';
        var bs = String.fromCharCode(92), tab = String.fromCharCode(9);
        function notLong(f) { return msgOf(f) !== LONG; }
        var big = 'xn--9ca' + 'a'.repeat(1997);
        eq('one 2,011-character xn-- label', msgOf(function () { new URL('http://' + big + '/'); }), LONG);
        eq('canParse answers false', URL.canParse('http://' + big + '/'), false);
        eq('parse answers null', URL.parse('http://' + big + '/'), null);
        eq('12 labels of 1,000 digits', msgOf(function () { new URL('http://' + Array(12).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/'); }), LONG);
        eq('an escaped xn-- prefix', msgOf(function () { new URL('http://%78n--' + 'a'.repeat(64) + '/'); }), LONG);
        eq('an upper-case prefix', msgOf(function () { new URL('http://XN--9CA' + 'A'.repeat(1997) + '/'); }), LONG);
        eq('a tab inside the prefix', msgOf(function () { new URL('http://xn-' + tab + '-' + 'a'.repeat(100) + '/'); }), LONG);
        eq('an xn-- label of 64 characters', msgOf(function () { new URL('http://xn--' + 'a'.repeat(60) + '/'); }), LONG);
        eq('an xn-- label of 63 characters passes the scan', notLong(function () { new URL('http://xn--9ca' + 'a'.repeat(56) + '/'); }), true);
        eq('and a valid one parses', new URL('http://xn--9ca/').hostname, 'xn--9ca');
        var l63 = function (c) { return c.repeat(63); };
        var h255 = [l63('a'), l63('b'), l63('c'), l63('d')].join('.') + '.'.repeat(0);
        eq('a host of 255 characters', h255.length, 255);
        eq('is accepted', notLong(function () { new URL('http://' + h255 + '/'); }), true);
        eq('a host of 256 characters', msgOf(function () { new URL('http://' + h255 + 'e/'); }), LONG);
        eq('a host followed by a port is measured without it', notLong(function () { new URL('http://' + h255 + ':8080/'); }), true);
        eq('a long host before the port is refused', msgOf(function () { new URL('http://' + big + ':8080/'); }), LONG);
        eq('a long user name is not a host', notLong(function () { new URL('http://' + 'u'.repeat(3000) + ':' + 'p'.repeat(3000) + '@a/'); }), true);
        eq('the host is what follows the last at sign', msgOf(function () { new URL('http://u@v@' + big + '/'); }), LONG);
        eq('a long xn-- path is not a host', notLong(function () { new URL('http://a/xn--' + 'a'.repeat(100)); }), true);
        eq('nor a query', notLong(function () { new URL('http://a/?xn--' + 'a'.repeat(100)); }), true);
        eq('nor a fragment', notLong(function () { new URL('http://a/#xn--' + 'a'.repeat(100)); }), true);
        eq('nor a relative path', notLong(function () { new URL('xn--' + 'a'.repeat(100), 'http://a/b'); }), true);
        eq('an IPv6 host is exempt', new URL('http://[::1]:80/').hostname, '[::1]');
        eq('a backslash ends the host', notLong(function () { new URL('http://a' + bs + 'xn--' + 'a'.repeat(100)); }), true);
        eq('a scheme without slashes still has a host', msgOf(function () { new URL('http:' + big); }), LONG);
        eq('and so does a run of backslashes', msgOf(function () { new URL('http:' + bs + bs + bs + big); }), LONG);
        eq('the other special schemes', ['https', 'ws', 'wss', 'ftp', 'file'].map(function (s) { return msgOf(function () { new URL(s + '://' + big + '/'); }); }).join('|'), [LONG, LONG, LONG, LONG, LONG].join('|'));
        eq('a file path is not a host', notLong(function () { new URL('file:///xn--' + 'a'.repeat(100)); }), true);
        eq('a scheme that is not special has an opaque host', notLong(function () { new URL('foo://' + big + '/'); }), true);
        eq('a relative reference with its own authority', msgOf(function () { new URL('//' + big + '/', 'http://a/'); }), LONG);
        eq('and with backslashes', msgOf(function () { new URL(bs + bs + big, 'http://a/'); }), LONG);
        eq('against a file base', msgOf(function () { new URL('//' + big + '/', 'file:///c/'); }), LONG);
        eq('a same-scheme reference with no slashes is a path', notLong(function () { new URL('http:xn--' + 'a'.repeat(100), 'http://a/b'); }), true);
        eq('a same-scheme reference with slashes has a host', msgOf(function () { new URL('http://' + big, 'http://a/b'); }), LONG);
        eq('a long base host', msgOf(function () { new URL('x', 'http://' + big + '/'); }), LONG);
        eq('a base that is not special is not scanned', notLong(function () { new URL('//' + big, 'foo://a/'); }), true);
        eq('href is scanned', msgOf(function () { new URL('http://a/').href = 'http://' + big; }), LONG);
        var u = new URL('http://user@a.example:81/p?q#h'), before = u.href;
        eq('the host setter is scanned', msgOf(function () { u.host = big; }), LONG);
        eq('and leaves the URL as it was', u.href, before);
        eq('the hostname setter is scanned', msgOf(function () { u.hostname = big; }), LONG);
        eq('and leaves the URL as it was', u.href, before);
        eq('a host setter value of 256 characters', msgOf(function () { u.host = h255 + 'e'; }), LONG);
        eq('and one of 255', notLong(function () { u.host = h255; }), true);
        var f = new URL('file:///c/');
        eq('the host setter of a file URL is scanned', msgOf(function () { f.host = big; }), LONG);
        eq('a host setter of a URL that is not special is not', notLong(function () { new URL('foo://a/').host = big; }), true);
        return done();
    "#);
}
#[test]
fn setters_cannot_grow_a_url_past_the_limit_and_leave_it_unchanged() {
    oku(r#"
        need('URL');
        var u = new URL('http://a/');
        u.pathname = '\u20ac'.repeat(5461);
        eq('one input at the cap goes through', u.pathname.length, 1 + 9 * 5461);
        var before = u.href;
        eq('a setter that could pass the href limit is refused', thrown(function () { u.search = '\u20ac'.repeat(1000); }), 'TypeError');
        eq('and leaves the URL as it was', u.href === before, true);
        u.search = 'q=1';
        eq('a small setter still works', u.search, '?q=1');
        eq('href too large is refused', thrown(function () { u.href = 'http://a/' + '\u20ac'.repeat(5461); }), 'TypeError');
        eq('and leaves the URL as it was', u.search, '?q=1');
        return done();
    "#);
}
#[test]
fn urls_are_held_by_the_memory_their_parse_needs_not_by_their_length() {
    // Each URL is 45 KB of serialization out of 5,000 characters of input. The serialization is held by what it takes, so a few
    // hundred of them end the call at the script heap's cap, never at the host's outer limit.
    let keep = |n: usize| {
        format!("var us = []; for (var k = 0; k < {n}; k++) us.push(new URL('http://a/' + '\\u20ac'.repeat(5000) + k)); return 'kept ' + us.length;")
    };
    assert_eq!(js_heap(&keep(40), 24 * MIB), Ok("kept 40".to_string()), "control: forty fit");
    stopped(js_heap(&keep(1000), 24 * MIB), "memory-limit", "a thousand 45 KB URLs");
    let setter = "var u = new URL('http://a/' + '\\u20ac'.repeat(5000)); u.hash = 'h'; return String(u.href.length);";
    assert_eq!(js_heap(setter, 24 * MIB), Ok((9 + 9 * 5000 + 2).to_string()), "a setter on one fits");
}
#[test]
fn the_linked_rewrite_cannot_take_a_url_past_the_limit() {
    oku(r#"
        need('URL'); need('URLSearchParams');
        var u = new URL('http://a/');
        u.pathname = '\u20ac'.repeat(5461);
        var before = u.href, sp = u.searchParams;
        eq('a query that fits the query limit but not the href limit is refused', thrown(function () { sp.append('q', 'v'.repeat(12000)); }), 'TypeError');
        eq('the URL is unchanged', u.href === before, true);
        eq('so is the list', sp.size, 0);
        sp.append('q', 'v');
        eq('a small change still goes through', u.search, '?q=v');
        return done();
    "#);
}
#[test]
fn search_params_iterators_do_not_read_the_iterator_global() {
    // The class slot the runner reads is the one the global names: this pins the engine's class-id offset.
    oku(r#"
        need('URLSearchParams');
        eq('the parent is Iterator.prototype', Object.getPrototypeOf(Object.getPrototypeOf(new URLSearchParams().keys())) === Iterator.prototype, true);
        return done();
    "#);
    oku(r#"
        globalThis.Iterator = undefined;
        need('URLSearchParams');
        var p = new URLSearchParams('a=1&b=2');
        eq('keys', p.keys().toArray().join(), 'a,b');
        eq('values', p.values().toArray().join(), '1,2');
        eq('entries', p.entries().toArray().length, 2);
        return done();
    "#);
}

/// The interrupt cap of the loop cells: small enough that a call charging the engine's counter cannot finish the loop.
const CAP: u32 = 20;

fn looped(setup: &str, call: &str, n: usize) -> String {
    format!("{setup} try {{ for (var k = 0; k < {n}; k++) {{ {call} }} }} catch (e) {{ return 'caught ' + e; }} return 'ran';")
}

const PARSE_SETUP: &str = "var s = 'k=' + 'v'.repeat(262142);";
const LIST_SETUP: &str = "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));";
const URL_SETUP: &str = "var s = 'http://a/' + 'p'.repeat(16000);";

/// Without the call the loops finish inside the cap, so a stop in the cells below is the call's own.
#[test]
fn the_cpu_cell_loops_finish_within_the_cap_without_the_call() {
    for (setup, n) in [(PARSE_SETUP, 500), (LIST_SETUP, 500), (URL_SETUP, 500)] {
        assert_eq!(js_ticks(&looped(setup, "k = k;", n), CAP).as_deref(), Ok("ran"), "{setup}");
    }
}

#[test]
fn long_parses_serializations_and_sorts_are_cut_by_the_cpu_budget_and_not_catchable() {
    for (what, body) in [
        ("500 parses of a 256 KiB query", looped(PARSE_SETUP, "new URLSearchParams(s);", 500)),
        ("500 sorts of 40000 pairs", looped(LIST_SETUP, "p.sort();", 500)),
        ("500 serializations of 40000 pairs", looped(LIST_SETUP, "p.toString();", 500)),
        ("500 parses of a 32 K URL", looped(URL_SETUP, "new URL(s);", 500)),
        ("500 URL.canParse of a 32 K URL", looped(URL_SETUP, "URL.canParse(s);", 500)),
    ] {
        stopped(js_ticks(&body, CAP), "cpu-budget", what);
    }
}

#[test]
fn a_getter_that_trips_the_cpu_cap_leaves_no_effect_and_no_value() {
    let spin = "__absorb(function () { while (true) {} })";
    let rec = format!("try {{ new URLSearchParams({{ get a() {{ {spin}; return '1'; }}, get b() {{ return '2'; }} }}); }} catch (e) {{ return 'caught ' + e; }} return 'ran';");
    stopped(js_ticks(&rec, CAP), "cpu-budget", "a record getter that spins");
    let val = format!("var u = new URL('http://a/'); try {{ u.pathname = {{ toString: function () {{ {spin}; return '/x'; }} }}; }} catch (e) {{ return 'caught ' + e; }} return 'ran ' + u.pathname;");
    stopped(js_ticks(&val, CAP), "cpu-budget", "a setter value whose toString spins");
    let base = format!("try {{ new URL('x', {{ toString: function () {{ {spin}; return 'http://a/'; }} }}); }} catch (e) {{ return 'caught ' + e; }} return 'ran';");
    stopped(js_ticks(&base, CAP), "cpu-budget", "a base whose toString spins");
}

#[test]
fn comparing_long_equal_length_names_is_charged_by_length_not_by_pair_count() {
    // Six names of 1 MiB that differ from the needle only in the last character: every compare runs to the end.
    let setup = "var p = new URLSearchParams(); var stem = 'a'.repeat(1048575); \
                 for (var q = 0; q < 6; q++) p.append(stem + q, ''); var near = stem + 'z'; var far = stem + 'zz';";
    for (what, call) in [
        ("has", "p.has(near);"),
        ("get", "p.get(near);"),
        ("getAll", "p.getAll(near);"),
        ("delete", "p.delete(near);"),
        ("set", "p.set(near, '');"),
    ] {
        // Without the compare the loop finishes inside the cap (a needle one character longer is refused by its length).
        let n = if what == "set" { 3 } else { 6 };
        let control = looped(setup, &call.replace("near", "far"), n);
        assert_eq!(js_ticks(&control, LONG_CAP).as_deref(), Ok("ran"), "control for {what}");
        stopped(js_ticks(&looped(setup, call, n), LONG_CAP), "cpu-budget", what);
    }
}

/// The cap of the long-name cells: the setup and the conversions of three needles fit, six 1 MiB compares a call do not.
const LONG_CAP: u32 = 550;

#[test]
fn a_list_that_grows_by_doubling_is_held_by_its_capacity() {
    let appends = |n: usize| {
        format!("var p = new URLSearchParams(); var v = 'v'.repeat(1048576); for (var k = 0; k < {n}; k++) p.append('a', v); return 'size ' + p.size;")
    };
    assert_eq!(js_heap(&appends(4), 24 * MIB), Ok("size 4".to_string()), "control: four 1 MiB values fit");
    stopped(
        js_heap(&appends(16), 24 * MIB),
        "memory-limit",
        "sixteen 1 MiB values, which the list's capacity cannot fit beside the script's",
    );
}

#[test]
fn a_hold_refused_for_a_small_block_ends_the_call_and_never_reaches_a_catch_clause() {
    // The list's first hold is under 512 bytes, which the engine's arenas would serve without asking the cap. Across every heap
    // size from the smallest that runs the script upward, the call answers its value or the heap stop, never a caught error.
    let body = "try { new URLSearchParams(); } catch (e) { return 'caught'; } return 'ok';";
    let runs = |h: usize| js_heap(body, h);
    let (mut lo, mut hi) = (64 * 1024, 8 * 1024 * 1024);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if runs(mid).is_ok() {
            hi = mid
        } else {
            lo = mid
        }
    }
    let mut refused = 0;
    for heap in (hi.saturating_sub(64)..hi + 4096).step_by(2) {
        match runs(heap) {
            Ok(v) => assert_eq!(v, "ok", "heap {heap}: the script's own error handler ran"),
            Err((code, _)) => {
                assert_eq!(code, "memory-limit", "heap {heap}");
                refused += 1;
            }
        }
    }
    assert!(refused > 0, "the sweep never reached a refusal");
}
