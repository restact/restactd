//! A test-only verb. The input is `<command> <args...>`; every command answers with a plain-text
//! rendering of what the host (or WASI) handed back, so a test can compare a direct run with a run
//! through the wasm-runner byte for byte.
wit_bindgen::generate!({
    world: "plugin-object-compose-event-llm",
    path: "../../../../../wit",
});

use rest_act::plugin::object::{PropertyValue, QueryCursor};
use rest_act::plugin::types::LogLevel;
use rest_act::plugin::{compose, event, host, identity, llm, object};

struct Probe;

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.into(), message: message.into() }
}

fn pv(v: &PropertyValue) -> String {
    match v {
        PropertyValue::Text(t) => format!("text:{t}"),
        PropertyValue::Json(j) => format!("json:{j}"),
    }
}

fn opt<T>(v: Option<T>, f: impl Fn(&T) -> String) -> String {
    v.as_ref().map(f).unwrap_or_else(|| "none".into())
}

/// `json:<text>` is a JSON value, anything else is text.
fn value(s: &str) -> PropertyValue {
    s.strip_prefix("json:").map_or_else(|| PropertyValue::Text(s.into()), |j| PropertyValue::Json(j.into()))
}

/// `<fuel>,<wall-ms>`, `-` for a member that is not given.
fn limits(s: &str) -> compose::CallLimits {
    let (fuel, wall) = s.split_once(',').unwrap_or((s, "-"));
    compose::CallLimits { fuel: fuel.parse().ok(), wall_ms: wall.parse().ok() }
}

fn page(p: object::QueryPage) -> String {
    let objs: Vec<String> = p
        .objects
        .iter()
        .map(|o| {
            let props: Vec<String> = o.properties.iter().map(|(k, v)| format!("{k}={}", pv(v))).collect();
            format!("{}[{}]@{}", o.path, props.join(","), pv(&o.order_value))
        })
        .collect();
    format!("{}|{}", objs.join(";"), opt(p.cursor, |c| format!("{}:{}", c.order_value, c.path)))
}

fn unit(r: Result<(), InvocationError>) -> Result<Payload, InvocationError> {
    r.map(|()| b"ok".to_vec())
}

fn level(s: &str) -> LogLevel {
    match s {
        "trace" => LogLevel::Trace,
        "debug" => LogLevel::Debug,
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        _ => LogLevel::Info,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn shape(s: &object::ObjectShape) -> String {
    format!("{:?}|{:?}|{:?}", s.properties, s.children, s.verbs)
}

impl Guest for Probe {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let text = String::from_utf8(input).map_err(|_| err("invalid-input", "input is not UTF-8"))?;
        let mut it = text.splitn(4, ' ');
        let cmd = it.next().unwrap_or("");
        let (a, b, c) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
        let bc = format!("{b} {c}").trim_end().to_string();
        let out = match cmd {
            // The verb raises `<code> <message>` itself.
            "forge" => return Err(err(a, bc)),
            // Calls out, then raises `<code> <message>` whatever the call answered.
            "compose-forge" => {
                let _ = compose::invoke(a, b"");
                return Err(err(b, c));
            }
            "log" => {
                host::log(level(a), &bc);
                "ok".into()
            }
            "api-root" => host::api_root(),
            "compose" => return compose::invoke(a, bc.as_bytes()),
            // `compose-limited <verb> <fuel>,<wall-ms> [input]`
            "compose-limited" => return compose::invoke_limited(a, c.as_bytes(), limits(b)),
            // `compose-limited-burn <verb> <fuel>,<wall-ms> <n> [input]`: answers the call, then works for `n` turns.
            "compose-limited-burn" => {
                let (n, input) = c.split_once(' ').unwrap_or((c, "x"));
                let answer = match compose::invoke_limited(a, input.as_bytes(), limits(b)) {
                    Ok(out) => format!("ok:{}", String::from_utf8_lossy(&out)),
                    Err(e) => format!("err:{}:{}", e.code, e.message),
                };
                for i in 0..n.parse().unwrap_or(0u64) {
                    core::hint::black_box(i);
                }
                format!("{answer}|done")
            }
            "publish" => return unit(event::publish(a, b, c)),
            "publish-ephemeral" => return unit(event::publish_ephemeral(a, b, c)),
            "obj-path" => opt(object::path(), |s| s.clone()),
            "obj-get" => opt(object::get(a), pv),
            "obj-set" => return unit(object::set(a, &PropertyValue::Text(bc))),
            "obj-get-at" => opt(object::get_at(a, b), pv),
            // `obj-get-many-at <path> <name,name|->`, `-` asks for nothing.
            "obj-get-many-at" => {
                let names: Vec<String> = b.split(',').filter(|n| *n != "-").map(String::from).collect();
                let pairs = object::get_many_at(a, &names);
                pairs.iter().map(|(n, v)| format!("{n}={}", pv(v))).collect::<Vec<_>>().join(";")
            }
            "obj-set-at" => return unit(object::set_at(a, b, &PropertyValue::Text(c.into()))),
            // `obj-set-at-if <path> <name> <expected|-> <value>`
            "obj-set-at-if" => {
                let (exp, val) = c.split_once(' ').unwrap_or((c, ""));
                let expected = (exp != "-").then(|| PropertyValue::Text(exp.into()));
                return unit(object::set_at_if(a, b, &PropertyValue::Text(val.into()), expected.as_ref()));
            }
            "obj-update-at" => return unit(object::update_at(a, b, &value(c))),
            // `obj-update-at-if <path> <name> <expected|-> <compare|-> <value>`
            "obj-update-at-if" => {
                let mut rest = c.splitn(3, ' ');
                let (exp, cmp, val) = (rest.next().unwrap_or("-"), rest.next().unwrap_or("-"), rest.next().unwrap_or(""));
                let expected = (exp != "-").then(|| value(exp));
                let compare = (cmp != "-").then_some(cmp);
                return unit(object::update_at_if(a, b, &value(val), expected.as_ref(), compare));
            }
            "obj-remove" => return unit(object::remove(a)),
            "obj-remove-at" => return unit(object::remove_at(a, b)),
            // `obj-remove-at-if <path> <name> <expected|-> <compare|->`
            "obj-remove-at-if" => {
                let (exp, cmp) = c.split_once(' ').unwrap_or((c, "-"));
                let expected = (!exp.is_empty() && exp != "-").then(|| value(exp));
                let compare = (cmp != "-").then_some(cmp);
                return unit(object::remove_at_if(a, b, expected.as_ref(), compare));
            }
            "obj-delete" => return unit(object::delete()),
            "obj-delete-at" => return unit(object::delete_at(a)),
            "obj-remove-bytes" => return unit(object::remove_bytes()),
            "obj-remove-bytes-at" => return unit(object::remove_bytes_at(a)),
            "obj-set-subject" => return unit(object::set_subject(a)),
            "obj-set-subject-at" => return unit(object::set_subject_at(a, b)),
            "obj-shape" => shape(&object::shape()),
            "obj-shape-at" => shape(&object::shape_at(a)),
            "obj-get-bytes" => opt(object::get_bytes(), |(ct, d)| format!("{ct}:{}", hex(d))),
            "obj-get-bytes-at" => opt(object::get_bytes_at(a), |(ct, d)| format!("{ct}:{}", hex(d))),
            "obj-set-bytes" => return unit(object::set_bytes(a, bc.as_bytes())),
            "obj-set-bytes-at" => return unit(object::set_bytes_at(a, b, c.as_bytes())),
            // `obj-query <prefix> <limit> [<cursor-order> <cursor-path>]`
            "obj-query" => {
                let cursor = c.split_once(' ').map(|(o, p)| QueryCursor { order_value: o.into(), path: p.into() });
                page(object::query(a, Some("rank"), true, Some(("kind", "doc")), b.parse().unwrap_or(10), cursor.as_ref()))
            }
            // `obj-query-select <prefix> <limit> <name,name|-> [<cursor-order> <cursor-path>]`, `-` selects nothing.
            "obj-query-select" => {
                let (names, rest) = c.split_once(' ').unwrap_or((c, ""));
                let names: Vec<String> = names.split(',').filter(|n| *n != "-").map(String::from).collect();
                let cursor = rest.split_once(' ').map(|(o, p)| QueryCursor { order_value: o.into(), path: p.into() });
                let limit = b.parse().unwrap_or(10);
                page(object::query_select(a, Some("rank"), true, Some(("kind", "doc")), limit, cursor.as_ref(), &names))
            }
            // The same call with every optional argument absent.
            "obj-query-select-bare" => {
                page(object::query_select(a, None, false, None, b.parse().unwrap_or(10), None, &[c.to_string()]))
            }
            "subject" => opt(identity::subject(), |s| s.clone()),
            "anonymous" => identity::is_anonymous().to_string(),
            "roles" => identity::roles().join(","),
            "scopes" => identity::scopes().join(","),
            "groups" => identity::groups().join(","),
            "claim" => opt(identity::claim(a), |s| s.clone()),
            "invoker" => opt(identity::invoker(), |s| s.clone()),
            "actor" => opt(identity::actor(), |s| s.clone()),
            "subject-kind" => format!("{:?}", identity::subject_kind()),
            // `llm <connector> <prompt>`
            "llm" => {
                let req = llm::CompletionRequest {
                    connector: a.into(),
                    system: Some("system text".into()),
                    messages: vec![llm::Message { role: "user".into(), content: bc.clone() }],
                    model: Some("model-x".into()),
                    max_output_tokens: Some(64),
                    temperature: Some(0.5),
                };
                let r = llm::complete(&req)?;
                format!(
                    "{}|{}|{}|{}|{}/{}/{}/{:?}/{}",
                    r.text,
                    r.stop_reason,
                    r.dropped_content,
                    r.model,
                    r.usage.input_tokens,
                    r.usage.output_tokens,
                    r.usage.cache_read_tokens,
                    r.usage.estimated_usd_micros,
                    r.usage.meter_tier
                )
            }
            // `llm-bare <connector> <prompt>`: every optional request field absent.
            "llm-bare" => {
                let req = llm::CompletionRequest {
                    connector: a.into(),
                    system: None,
                    messages: vec![llm::Message { role: "user".into(), content: bc.clone() }],
                    model: None,
                    max_output_tokens: None,
                    temperature: None,
                };
                llm::complete(&req)?.text
            }
            // Inner WASI.
            "env" => format!("{}|{}", std::env::vars().count(), std::env::args().count()),
            "clock" => {
                let w = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let m0 = wasip2::clocks::monotonic_clock::now();
                let res = wasip2::clocks::monotonic_clock::resolution();
                format!("{w}|{m0}|{res}")
            }
            // Exactly n bytes from the WASI random interface in one call.
            "random" => hex(&wasip2::random::random::get_random_bytes(a.parse().unwrap_or(8))),
            "insecure-random" => hex(&wasip2::random::insecure::get_insecure_random_bytes(a.parse().unwrap_or(8))),
            // `random-u64 [n]`: n draws, so a cached value shows.
            "random-u64" => (0..a.parse().unwrap_or(1))
                .map(|_| wasip2::random::random::get_random_u64().to_string())
                .collect::<Vec<_>>()
                .join(","),
            "insecure-random-u64" => (0..a.parse().unwrap_or(1))
                .map(|_| wasip2::random::insecure::get_insecure_random_u64().to_string())
                .collect::<Vec<_>>()
                .join(","),
            "insecure-seed" => {
                let (a, b) = wasip2::random::insecure_seed::insecure_seed();
                format!("{a}:{b}")
            }
            // Waits `<ms>` on an absolute instant (`subscribe-instant`) read off the monotonic clock.
            "poll-until" => {
                let ms: u64 = a.parse().unwrap_or(1);
                let when = wasip2::clocks::monotonic_clock::now() + ms * 1_000_000;
                wasip2::clocks::monotonic_clock::subscribe_instant(when).block();
                "ok".into()
            }
            "stdout" => {
                use std::io::Write;
                let n: usize = a.parse().unwrap_or(0);
                let r = std::io::stdout().write_all(&vec![b'x'; n]).and_then(|()| std::io::stdout().flush());
                format!("{}", r.is_ok())
            }
            // Bytes read from stdin until end-of-file.
            "stdin" => {
                use std::io::Read;
                let mut buf = Vec::new();
                match std::io::stdin().read_to_end(&mut buf) {
                    Ok(n) => n.to_string(),
                    Err(e) => format!("err:{e}"),
                }
            }
            "stderr" => {
                use std::io::Write;
                let n: usize = a.parse().unwrap_or(0);
                let r = std::io::stderr().write_all(&vec![b'x'; n]).and_then(|()| std::io::stderr().flush());
                format!("{}", r.is_ok())
            }
            "preopens" => wasip2::filesystem::preopens::get_directories().len().to_string(),
            // Whether the path opens for reading.
            "open" => std::fs::File::open(a).is_ok().to_string(),
            "poll" => {
                std::thread::sleep(std::time::Duration::from_millis(a.parse().unwrap_or(1)));
                "ok".into()
            }
            "exit" => std::process::exit(a.parse().unwrap_or(0)),
            "echo" => format!("{a} {b} {c}").trim_end().to_string(),
            other => return Err(err("invalid-input", format!("unknown probe command '{other}'"))),
        };
        Ok(out.into_bytes())
    }
}

export!(Probe);
