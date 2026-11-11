//! A test-only verb. The input is `<command> <args...>`; every command answers with a plain-text
//! rendering of what the host (or WASI) handed back, so a test can compare a direct run with a run
//! through the wasm-runner byte for byte.
use restact_sdk::object::{self, PropertyValue};
use restact_sdk::{caller, compose, export_verb, log, publish, Error, ErrorExt, LogLevel, Payload, Verb};

struct Probe;

fn pv(v: &PropertyValue) -> String {
    match v {
        PropertyValue::Text(t) => format!("text:{t}"),
        PropertyValue::Json(j) => format!("json:{j}"),
    }
}

fn opt<T>(v: Option<T>, f: impl Fn(&T) -> String) -> String {
    v.as_ref().map(f).unwrap_or_else(|| "none".into())
}

fn unit(r: Result<(), Error>) -> Result<Payload, Error> {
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

impl Verb for Probe {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let text = String::from_utf8(input).map_err(|_| Error::invalid_input("input is not UTF-8"))?;
        let mut it = text.splitn(4, ' ');
        let cmd = it.next().unwrap_or("");
        let (a, b, c) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
        let out = match cmd {
            // The runner's own codes, raised by the verb itself.
            "forge" => return Err(Error::new(a, format!("{b} {c}").trim_end())),
            // Call out first, then raise `<code> <message>` whatever the call answered.
            "compose-forge" => {
                let _ = compose(a, b"");
                let (code, message) = b.split_once(' ').unwrap_or((b, ""));
                return Err(Error::new(code, format!("{message} {c}").trim_end()));
            }
            "log" => {
                log(level(a), &format!("{b} {c}").trim_end().to_string());
                "ok".into()
            }
            "compose" => return compose(a, format!("{b} {c}").trim_end().as_bytes()),
            "publish" => return unit(publish(a, b, c)),
            "obj-path" => opt(object::path(), |s| s.clone()),
            "obj-get" => opt(object::get(a), pv),
            "obj-set" => return unit(object::set(a, PropertyValue::Text(format!("{b} {c}").trim_end().into()))),
            "obj-get-at" => opt(object::get_at(a, b), pv),
            "obj-set-at" => return unit(object::set_at(a, b, PropertyValue::Text(c.into()))),
            "obj-remove" => return unit(object::remove(a)),
            "obj-remove-at" => return unit(object::remove_at(a, b)),
            "obj-shape" => {
                let s = object::shape();
                format!("{:?}|{:?}|{:?}", s.properties, s.children, s.verbs)
            }
            "obj-get-bytes" => opt(object::get_bytes(), |(ct, d)| format!("{ct}:{}", d.len())),
            "subject" => opt(caller::subject(), |s| s.clone()),
            "anonymous" => caller::is_anonymous().to_string(),
            "roles" => caller::roles().join(","),
            "scopes" => caller::scopes().join(","),
            "groups" => caller::groups().join(","),
            "claim" => opt(caller::claim(a), |s| s.clone()),
            "invoker" => opt(restact_sdk::bindings::rest_act::plugin::identity::invoker(), |s| s.clone()),
            "actor" => opt(restact_sdk::bindings::rest_act::plugin::identity::actor(), |s| s.clone()),
            // Inner WASI.
            "env" => format!("{}|{}", std::env::vars().count(), std::env::args().count()),
            "clock" => {
                let w = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let m = std::time::Instant::now();
                format!("{w}|{}", m.elapsed().as_nanos() == m.elapsed().as_nanos())
            }
            "random" => {
                let n: usize = a.parse().unwrap_or(8);
                let mut buf = vec![0u8; n];
                // std has no direct `getrandom`; hashing a fresh RandomState draws from the same WASI source.
                use std::hash::{BuildHasher, Hasher};
                for chunk in buf.chunks_mut(8) {
                    let h = std::collections::hash_map::RandomState::new().build_hasher().finish().to_le_bytes();
                    chunk.copy_from_slice(&h[..chunk.len()]);
                }
                buf.iter().map(|b| format!("{b:02x}")).collect()
            }
            "stdout" => {
                use std::io::Write;
                let n: usize = a.parse().unwrap_or(0);
                let r = std::io::stdout().write_all(&vec![b'x'; n]).and_then(|()| std::io::stdout().flush());
                format!("{}", r.is_ok())
            }
            "poll" => {
                std::thread::sleep(std::time::Duration::from_millis(a.parse().unwrap_or(1)));
                "ok".into()
            }
            "exit" => std::process::exit(a.parse().unwrap_or(0)),
            "echo" => format!("{a} {b} {c}").trim_end().to_string(),
            other => return Err(Error::invalid_input(format!("unknown probe command '{other}'"))),
        };
        Ok(out.into_bytes())
    }
}

export_verb!(Probe);
