//! A minimal HTTP/1.1 client over `std::net`, for the public and private listeners.
//!
//! It exists so the tests see exactly what a browser or `curl` sees: no
//! redirect following, no proxies, no header normalization, and the request
//! target sent byte for byte. Every request carries `Connection: close`, so the
//! response ends at EOF or at its declared length.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// One parsed HTTP response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Header fields in wire order, names as sent.
    pub headers: Vec<(String, String)>,
    /// Decoded body. For `HEAD`, `204`, and `304` (which have none) it holds
    /// any bytes that arrived anyway, so a correct response leaves it empty.
    pub body: Vec<u8>,
}

impl Response {
    /// The only value of a header, by case-insensitive name.
    ///
    /// # Panics
    ///
    /// Panics when the header occurs more than once.
    pub fn header<'a>(&'a self, name: &str) -> Option<&'a str> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        let first = values.next();
        assert!(values.next().is_none(), "duplicate header {name}");
        first
    }

    /// Every value of a header, by case-insensitive name.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body as UTF-8 text.
    ///
    /// # Panics
    ///
    /// Panics when the body is not UTF-8.
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).expect("body is not UTF-8")
    }
}

/// Sends one request and reads the whole response.
///
/// `target` is written into the request line unchanged. `headers` are added to
/// `Host` and `Connection`.
///
/// # Panics
///
/// Panics on any transport or framing error: the tests expect a well-formed
/// answer from a local server.
pub fn request(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
) -> Response {
    send(address, method, target, headers, &[])
}

/// Like [`request`], with a request body (`Content-Length` is added when the
/// body is not empty or the method carries one).
///
/// # Panics
///
/// Panics on any transport or framing error.
pub fn send(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    send_with_hosts(
        address,
        &[&address.to_string()],
        method,
        target,
        headers,
        body,
    )
}

/// The body of a request that [`abandon`] sends, and when it disconnects.
#[derive(Debug, Clone, Copy)]
pub struct Abandoned<'a> {
    /// The `Content-Length` the head declares.
    pub declared: usize,
    /// The body bytes sent. Fewer than `declared` is a body cut off part-way.
    pub sent: &'a [u8],
    /// How long the connection stays open after the last byte, which moves
    /// the disconnect across the time the server spends on the request.
    pub linger: Duration,
}

impl<'a> Abandoned<'a> {
    /// The whole of `body`, then a disconnect after `linger`.
    pub const fn whole(body: &'a [u8], linger: Duration) -> Self {
        Self {
            declared: body.len(),
            sent: body,
            linger,
        }
    }
}

/// Sends a request and disconnects without reading the answer, as a client
/// that crashes or loses its network does.
///
/// # Panics
///
/// Panics when the server cannot be reached. A failure to write is not one:
/// the server may refuse the request and close first.
pub fn abandon(
    address: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Abandoned<'_>,
) {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .unwrap_or_else(|error| panic!("cannot connect to {address}: {error}"));
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("write timeout");
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {address}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.declared));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.sent);
    let _ = stream.flush();
    std::thread::sleep(body.linger);
    drop(stream);
}

/// Like [`send`], with the given `Host` headers in place of the address: none,
/// one, or several.
///
/// # Panics
///
/// Panics on any transport or framing error.
pub fn send_with_hosts(
    address: SocketAddr,
    hosts: &[&str],
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .unwrap_or_else(|error| panic!("cannot connect to {address}: {error}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("write timeout");
    let mut head = format!("{method} {target} HTTP/1.1\r\n");
    for host in hosts {
        head.push_str(&format!("Host: {host}\r\n"));
    }
    head.push_str("Connection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("write request");
    stream.write_all(body).expect("write request body");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    parse(&raw, method == "HEAD")
}

/// `GET target` with no extra headers.
pub fn get(address: SocketAddr, target: &str) -> Response {
    request(address, "GET", target, &[])
}

fn parse(raw: &[u8], head_only: bool) -> Response {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response has no header terminator");
    let head = std::str::from_utf8(&raw[..split]).expect("response head is not UTF-8");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let mut parts = status_line.splitn(3, ' ');
    assert_eq!(parts.next(), Some("HTTP/1.1"), "{status_line}");
    let status: u16 = parts
        .next()
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("bad status line {status_line:?}"));
    let headers: Vec<(String, String)> = lines
        .map(|line| {
            let (name, value) = line
                .split_once(':')
                .unwrap_or_else(|| panic!("bad header line {line:?}"));
            (name.to_owned(), value.trim().to_owned())
        })
        .collect();
    let mut response = Response {
        status,
        headers,
        body: Vec::new(),
    };
    let payload = &raw[split + 4..];
    if head_only || status == 204 || status == 304 || (100..200).contains(&status) {
        // These responses have no body. Whatever arrives after the head before
        // the server closes the connection is recorded rather than dropped, so
        // an illegal body shows up in `body` and fails an `is_empty` assertion.
        response.body = payload.to_vec();
        return response;
    }
    let chunked = response
        .header_values("transfer-encoding")
        .any(|value| value.eq_ignore_ascii_case("chunked"));
    response.body = if chunked {
        decode_chunked(payload)
    } else if let Some(length) = response.header("content-length") {
        let length: usize = length.parse().expect("content-length");
        assert!(payload.len() >= length, "truncated body");
        payload[..length].to_vec()
    } else {
        payload.to_vec()
    };
    response
}

fn decode_chunked(mut payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let line_end = payload
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk size line");
        let size_text = std::str::from_utf8(&payload[..line_end]).expect("chunk size");
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .expect("chunk size");
        payload = &payload[line_end + 2..];
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&payload[..size]);
        payload = &payload[size + 2..];
    }
}
