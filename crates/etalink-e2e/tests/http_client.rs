//! The raw HTTP client must observe what a server actually sends. Several
//! suites assert `body.is_empty()` for `HEAD` and `304`; these tests show that
//! such an assertion fails when a server sends bytes it must not.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};

use etalink_e2e::http;

/// Serves one canned response to the first connection, then exits.
fn serve_once(response: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        stream.write_all(response).expect("write");
    });
    address
}

#[test]
fn bytes_after_a_head_response_are_recorded() {
    let address = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nillic");
    let response = http::request(address, "HEAD", "/", &[]);
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"illic", "the extra body bytes were dropped");
}

#[test]
fn bytes_after_a_304_and_a_204_are_recorded() {
    for (head, name) in [
        (
            &b"HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\n\r\noops"[..],
            304,
        ),
        (&b"HTTP/1.1 204 No Content\r\n\r\noops"[..], 204),
    ] {
        let leaked: &'static [u8] = Box::leak(head.to_vec().into_boxed_slice());
        let address = serve_once(leaked);
        let response = http::get(address, "/");
        assert_eq!(response.status, name);
        assert_eq!(
            response.body, b"oops",
            "{name}: the extra bytes were dropped"
        );
    }
}

#[test]
fn a_clean_no_body_response_has_an_empty_body() {
    let address = serve_once(b"HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\n\r\n");
    let response = http::get(address, "/");
    assert_eq!(response.status, 304);
    assert!(response.body.is_empty());
}
