//! What the scripted server itself owes the runner.

use crate::stub::{serve, Reply, Req};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// The runner sends a `POST` without input as an empty chunked body. A server that answers and closes with the
/// ending chunk unread resets the connection, and the reset can discard an answer still being sent.
#[test]
fn a_chunked_request_is_read_to_its_end_before_the_answer() {
    let srv = serve(|req: &Req| Reply {
        content_type: "text/plain",
        body: String::from_utf8_lossy(&req.body).into_owned(),
        ..Reply::empty(200)
    });
    let mut s = TcpStream::connect(srv.base.trim_start_matches("http://")).expect("connect");
    s.write_all(b"POST /x HTTP/1.1\r\nhost: h\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n").expect("send");

    s.set_read_timeout(Some(Duration::from_millis(300))).expect("timeout");
    let mut early = [0u8; 1024];
    match s.read(&mut early) {
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        other => panic!("answered before the request ended: {other:?} {}", String::from_utf8_lossy(&early)),
    }

    s.write_all(b"2;x=y\r\nde\r\n0\r\ntrailer: t\r\n\r\n").expect("send the rest");
    s.set_read_timeout(Some(Duration::from_secs(20))).expect("timeout");
    let mut answer = String::new();
    s.read_to_string(&mut answer).expect("the answer ends without a reset");
    assert!(answer.starts_with("HTTP/1.1 200 ") && answer.ends_with("\r\n\r\nabcde"), "{answer}");
}
