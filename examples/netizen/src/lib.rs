//! `netizen` — a verb that attempts outbound networking.
//!
//! Its only purpose is to be REJECTED at upload: using `std::net` forces the
//! component to import `wasi:sockets`, which is NOT on the host's allow-list.
//! A correct REST:ACT host refuses to deploy it.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(_input: Payload) -> Result<Payload, InvocationError> {
        match std::net::TcpStream::connect("127.0.0.1:9") {
            Ok(_) => Ok(b"connected".to_vec()),
            Err(e) => Ok(format!("connect failed: {e}").into_bytes()),
        }
    }
}

bindings::export!(Component with_types_in bindings);
