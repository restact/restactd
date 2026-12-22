//! `bytes-sdk` — an SDK verb that WRITES binary values with `object::set_bytes` and `set_bytes_at`.
//! A small command language over the input payload; a host refusal comes back with its own code.
//!
//!   set <ct> <text...>                 -> object::set_bytes                 -> "ok"
//!   setat <path> <ct> <text...>        -> object::set_bytes_at              -> "ok"
//!   setn <ct> <n>                      -> set_bytes of n bytes of 0xAB      -> "ok"
//!   thumb <path>                       -> read <path>'s bytes, write its first 8 bytes to the bound object
//!                                         with the same type (a thumbnail)  -> "len=<n>"
use restact_sdk::{export_verb, object, Error, ErrorExt, Payload, Verb};

struct BytesSdk;

fn bad_command() -> Error {
    Error::invalid_input("commands: set|setat|setn|thumb")
}

impl Verb for BytesSdk {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let s = String::from_utf8(input).map_err(|_| Error::invalid_input("not UTF-8"))?;
        let (cmd, rest) = s.split_once(' ').unwrap_or((s.as_str(), ""));
        match cmd {
            "set" => {
                let (ct, text) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set_bytes(ct, text.as_bytes())?;
                Ok(b"ok".to_vec())
            }
            "setat" => {
                let mut p = rest.splitn(3, ' ');
                let (path, ct, text) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
                object::set_bytes_at(path, ct, text.as_bytes())?;
                Ok(b"ok".to_vec())
            }
            "setn" => {
                let (ct, n) = rest.split_once(' ').unwrap_or((rest, "0"));
                let n: usize = n.trim().parse().map_err(|_| Error::invalid_input("setn <ct> <n>"))?;
                object::set_bytes(ct, &vec![0xAB; n])?;
                Ok(b"ok".to_vec())
            }
            "thumb" => {
                let (ct, bytes) = object::get_bytes_at(rest.trim())
                    .ok_or_else(|| Error::invalid_input("no binary value at that path"))?;
                let head = &bytes[..bytes.len().min(8)];
                object::set_bytes(&ct, head)?;
                Ok(format!("len={}", head.len()).into_bytes())
            }
            _ => Err(bad_command()),
        }
    }
}

export_verb!(BytesSdk);
