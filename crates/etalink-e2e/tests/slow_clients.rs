//! Clients that stall: the server must close the connection or answer, within
//! the configured time limits, instead of waiting for as long as the client
//! likes.
//!
//! Every test runs the real server with `requestHeadTimeoutSeconds` and
//! `transferIdleTimeoutSeconds` set to two seconds, and talks to it over a raw
//! TCP connection. A client-side read timeout of fifteen seconds turns a server
//! that never closes into a test failure rather than a hang.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use etalink_e2e::{OWNER, Options, Stack};
use serde_json::{Value, json};

/// Both limits under test, in seconds.
const LIMIT_SECONDS: u64 = 2;
/// The earliest the server may act: the limit, less scheduling slack.
const EARLIEST: Duration = Duration::from_millis(1_500);
/// The latest the server may act before the test calls it a failure.
const LATEST: Duration = Duration::from_secs(10);
/// Large enough that the kernel's socket buffers cannot absorb the response.
const LARGE_BYTES: usize = 32 << 20;

fn stack() -> Stack {
    Stack::start_with(&Options {
        limits: Some(json!({
            "maxUploadBytes": 1_u64 << 30,
            "maxFileBytes": 1_u64 << 30,
            "maxFiles": 512,
            "maxPathBytes": 1_024,
            "maxManifestBytes": 64 << 10,
            "maxTitleChars": 200,
            "maxEntrypointBytes": 512,
            "uploadExpirySeconds": 3_600,
            "maxUploadDurationSeconds": 1_800,
            "maxConcurrentUploadsPerCredential": 4,
            "maxRangeBytes": 16 << 20,
            "maxPublicationExpirySeconds": 31_536_000,
            "requestHeadTimeoutSeconds": LIMIT_SECONDS,
            "transferIdleTimeoutSeconds": LIMIT_SECONDS,
        })),
        ..Options::default()
    })
}

fn connect(address: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("write timeout");
    stream
}

/// Reads until the server closes the connection; returns what it sent and how
/// long it took. A reset counts as a close: the server may drop a connection
/// that still has unread request bytes.
fn read_until_closed(stream: &mut TcpStream) -> (Vec<u8>, Duration) {
    let started = Instant::now();
    let mut received = Vec::new();
    let mut chunk = [0_u8; 64 << 10];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => received.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
            Err(error) => {
                panic!("the server did not close the connection within the client timeout: {error}")
            }
        }
    }
    (received, started.elapsed())
}

fn assert_within_the_limit(elapsed: Duration, what: &str) {
    assert!(
        elapsed >= EARLIEST && elapsed <= LATEST,
        "{what}: the server acted after {elapsed:?}, expected about {LIMIT_SECONDS}s"
    );
}

fn status_of(response: &[u8]) -> u16 {
    let text = String::from_utf8_lossy(response);
    text.split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {text:?}"))
}

#[test]
fn a_connection_that_sends_no_request_is_closed_on_both_listeners() {
    let stack = stack();
    for address in [stack.private_addr(), stack.public_addr()] {
        let mut stream = connect(address);
        let (received, elapsed) = read_until_closed(&mut stream);
        assert!(
            received.is_empty(),
            "{:?}",
            String::from_utf8_lossy(&received)
        );
        assert_within_the_limit(elapsed, "silent connection");
    }
}

#[test]
fn a_request_head_that_never_completes_is_closed_even_when_it_keeps_arriving() {
    let stack = stack();

    // Stalled: the head stops before its terminating blank line.
    let mut stalled = connect(stack.public_addr());
    stalled
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: example\r\n")
        .unwrap();
    let (_, elapsed) = read_until_closed(&mut stalled);
    assert_within_the_limit(elapsed, "stalled head");

    // Dripped: one header byte every 200 ms never stalls, and is still cut off,
    // because the limit covers the whole head and not the gap between bytes.
    let mut dripped = connect(stack.public_addr());
    dripped.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
    let started = Instant::now();
    let closed_after = loop {
        // A failed write means the server already closed the connection.
        if dripped.write_all(b"X").is_err() {
            break started.elapsed();
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            started.elapsed() <= LATEST,
            "the server kept accepting a dripped head"
        );
    };
    assert!(closed_after >= EARLIEST, "{closed_after:?}");
}

#[test]
fn an_idle_connection_is_closed_after_its_response() {
    let stack = stack();
    let mut stream = connect(stack.public_addr());
    // No `Connection: close`: the client asks to keep the connection.
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: example\r\n\r\n")
        .unwrap();
    let (received, elapsed) = read_until_closed(&mut stream);
    assert_eq!(status_of(&received), 200);
    assert_within_the_limit(elapsed, "idle connection");
}

#[test]
fn a_json_body_that_never_arrives_is_refused() {
    let stack = stack();
    let mut stream = connect(stack.private_addr());
    let head = format!(
        "POST /v1/uploads HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nIdempotency-Key: slow-json-1\r\n\
         Content-Length: 200\r\n\r\n{{",
        stack.private_addr(),
        stack.secret(OWNER)
    );
    stream.write_all(head.as_bytes()).unwrap();
    let (received, elapsed) = read_until_closed(&mut stream);
    assert_within_the_limit(elapsed, "stalled JSON body");
    assert_eq!(status_of(&received), 413);
    let text = String::from_utf8_lossy(&received);
    assert!(text.contains("limit_exceeded"), "{text}");
    assert!(text.contains("requestHeadTimeoutSeconds"), "{text}");
}

#[test]
fn an_upload_that_stalls_is_refused_and_stores_nothing() {
    let stack = stack();
    let reservation = stack.private_request(
        Some(OWNER),
        "POST",
        "/v1/uploads",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "slow-upload-1"),
        ],
        json!({
            "manifest": {"schemaVersion": 1, "title": "Slow", "kind": "file"},
            "files": [{"path": "a.bin", "sizeBytes": 1_000}]
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(reservation.status, 201, "{}", reservation.text());
    let reservation: Value = serde_json::from_slice(&reservation.body).unwrap();
    let upload_id = reservation["uploadId"].as_str().unwrap();
    let file_id = reservation["files"][0]["fileId"].as_str().unwrap();

    let mut stream = connect(stack.private_addr());
    let head = format!(
        "PUT /v1/uploads/{upload_id}/files/{file_id} HTTP/1.1\r\nHost: {}\r\n\
         Authorization: Bearer {}\r\nContent-Length: 1000\r\n\r\n",
        stack.private_addr(),
        stack.secret(OWNER)
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&[0_u8; 100]).unwrap();
    let (received, elapsed) = read_until_closed(&mut stream);
    assert_within_the_limit(elapsed, "stalled upload");
    assert_eq!(status_of(&received), 413);
    let text = String::from_utf8_lossy(&received);
    assert!(text.contains("transferIdleTimeoutSeconds"), "{text}");

    // The file was not recorded, so the upload cannot commit.
    let finalized = stack.private_request(
        Some(OWNER),
        "POST",
        &format!("/v1/uploads/{upload_id}/finalize"),
        &[],
        b"",
    );
    assert_ne!(finalized.status, 200, "{}", finalized.text());
}

#[test]
fn a_reader_that_stops_reading_is_disconnected_and_a_steady_reader_is_not() {
    let mut stack = stack();
    let content = vec![0x5a_u8; LARGE_BYTES];
    let bundle = stack.bundle(&[("large.bin", &content)]);
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.join("large.bin").to_str().unwrap(),
                "--kind",
                "file",
                "--title",
                "Large",
                "--public",
            ],
        )
        .json();
    let url = find_public_url(&published).expect("a public URL in the publish result");
    let target = format!("{}large.bin", stack.url_path(&url));
    let request = format!("GET {target} HTTP/1.1\r\nHost: example\r\nConnection: close\r\n\r\n");

    // Control: a client that reads steadily receives the whole file under the
    // same limits.
    let mut steady = connect(stack.public_addr());
    steady.write_all(request.as_bytes()).unwrap();
    let (received, _) = read_until_closed(&mut steady);
    assert_eq!(status_of(&received), 200);
    assert!(received.len() > LARGE_BYTES, "{}", received.len());

    // A client that reads nothing: once the socket buffers are full the server
    // cannot write, and after the idle limit it gives the connection up. What
    // the client can still read afterwards is only what was buffered.
    let mut stuck = connect(stack.public_addr());
    stuck.write_all(request.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_secs(LIMIT_SECONDS + 3));
    let (received, _) = read_until_closed(&mut stuck);
    assert_eq!(status_of(&received), 200);
    assert!(
        received.len() < LARGE_BYTES,
        "the server kept the transfer open for a reader that had stopped: {} bytes",
        received.len()
    );
}

/// The first public URL anywhere in a CLI result.
fn find_public_url(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if text.contains("/p/") => Some(text.clone()),
        Value::Array(items) => items.iter().find_map(find_public_url),
        Value::Object(members) => members.values().find_map(find_public_url),
        _ => None,
    }
}
