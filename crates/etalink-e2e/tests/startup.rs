//! The server refuses unsafe configuration at startup, before it binds
//! anything: no wildcard, LAN, or public bind, no insecure public base URL, no
//! invalid limits.

use std::net::TcpListener;

use std::time::Duration;

use etalink_e2e::{Run, run_server_once, run_server_with_config};

/// Removes terminal colors from tracing output.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The server must exit nonzero with `expected` in its diagnostics.
///
/// Any failure would pass a bare exit-code check, including an operating
/// system bind error on an address this machine does not have. So the message
/// must be the configuration rejection itself, and the server must never have
/// reached the point of binding a listener.
fn refused(args: &[&str], expected: &str) -> Run {
    let run = run_server_once(args, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("the server kept running with {args:?} instead of refusing"));
    assert_ne!(run.code, 0, "{args:?} was accepted: {}", run.stderr);
    let stderr = plain(&run.stderr);
    assert!(
        stderr.contains(expected),
        "{args:?} was refused for another reason (wanted {expected:?}): {stderr}"
    );
    assert!(
        !stderr.contains("cannot bind listener") && !stderr.contains("listener started"),
        "{args:?} reached the bind step: {stderr}"
    );
    run
}

const PRIVATE_BIND: &str = "unsupported: a private bind address outside loopback and the tailnet is not implemented in this build";
const PUBLIC_BIND: &str =
    "unsupported: a non-loopback public listener is not implemented in this build";

/// The control for every refusal below: a valid configuration keeps running.
fn assert_runs(args: &[&str]) {
    assert!(
        run_server_once(args, Duration::from_millis(1500)).is_none(),
        "the server exited with a valid configuration {args:?}"
    );
}

fn free_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("free port");
    listener.local_addr().expect("address").port().to_string()
}

/// [`assert_runs`] for a configuration that names a concrete public port.
///
/// `free_port` releases its probe listener before the server binds, so another
/// process, or the server's own private `127.0.0.1:0` listener, can take the
/// port first. A failure that is only a listener bind error is retried with a
/// fresh port; any other exit (such as a validation refusal) fails at once.
fn assert_runs_on_a_free_port(make_args: impl Fn(&str) -> Vec<String>) {
    const ATTEMPTS: usize = 5;
    for _ in 0..ATTEMPTS {
        let args = make_args(&free_port());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let Some(run) = run_server_once(&args, Duration::from_millis(1500)) else {
            return;
        };
        let stderr = plain(&run.stderr);
        if !stderr.contains("cannot bind listener") {
            panic!("the server exited with a valid configuration {args:?}: {stderr}");
        }
    }
    panic!("no free public port after {ATTEMPTS} attempts");
}

#[test]
fn a_private_listener_outside_loopback_and_tailnet_is_refused() {
    assert_runs(&["--bind", "127.0.0.1:0"]);
    assert_runs(&["--bind", "[::1]:0"]);
    for bind in [
        "0.0.0.0:0",
        "[::]:0",
        "192.168.1.10:8787",
        "10.0.0.1:80",
        "[::ffff:192.168.1.10]:8787",
        "[fd00::1]:8787",
        "1.1.1.1:8787",
    ] {
        refused(&["--bind", bind], PRIVATE_BIND);
    }
}

#[test]
fn the_public_listener_binds_loopback_with_an_https_origin() {
    assert_runs_on_a_free_port(|port| {
        [
            "--bind",
            "127.0.0.1:0",
            "--public-bind",
            &format!("127.0.0.1:{port}"),
            "--public-base-url",
            "https://share.example.com",
        ]
        .map(str::to_owned)
        .to_vec()
    });
    assert_runs_on_a_free_port(|port| {
        [
            "--bind",
            "127.0.0.1:0",
            "--public-bind",
            &format!("127.0.0.1:{port}"),
            "--public-base-url",
            &format!("http://127.0.0.1:{port}"),
        ]
        .map(str::to_owned)
        .to_vec()
    });
    // The refusals below happen before anything binds (`refused` asserts it),
    // so a fixed loopback address is enough.
    let public_bind = "127.0.0.1:8788".to_owned();
    // A public bind that is not loopback.
    for bind in ["100.64.0.1:8788", "0.0.0.0:8788", "[::]:8788"] {
        refused(
            &[
                "--bind",
                "127.0.0.1:0",
                "--public-bind",
                bind,
                "--public-base-url",
                "https://share.example.com",
            ],
            PUBLIC_BIND,
        );
    }
    // A base URL that is not an https origin (http only for loopback hosts).
    for (base, expected) in [
        (
            "http://share.example.com",
            "the public base URL must use https",
        ),
        (
            "ftp://share.example.com",
            "the public base URL must use https",
        ),
        ("share.example.com", "the public base URL has no scheme"),
        (
            "https://share.example.com/p",
            "the public base URL must not include a path, a query, or a fragment",
        ),
        (
            "https://share.example.com/?q",
            "the public base URL must not include a path, a query, or a fragment",
        ),
        (
            "https://share.example.com/#f",
            "the public base URL must not include a path, a query, or a fragment",
        ),
        (
            "https://user@share.example.com",
            "the public base URL must not carry user information",
        ),
        (
            "http://100.64.0.1:8788",
            "the public base URL must use https",
        ),
        ("", "the public base URL is not a URL"),
    ] {
        refused(
            &[
                "--bind",
                "127.0.0.1:0",
                "--public-bind",
                &public_bind,
                "--public-base-url",
                base,
            ],
            &format!("unavailable: invalid configuration: {expected}"),
        );
    }
    // Each public flag needs the other.
    refused(
        &["--public-bind", &public_bind],
        "the following required arguments were not provided",
    );
    refused(
        &["--public-base-url", "https://share.example.com"],
        "the following required arguments were not provided",
    );
}

#[test]
fn unusable_limits_files_are_refused() {
    let dir = tempfile::tempdir().expect("temporary directory");
    // Every limit is required, so a partial file is a refusal; the control is
    // the built-in default. (Zero and over-ceiling values are table-tested in
    // etalink-core.)
    assert_runs(&["--bind", "127.0.0.1:0"]);
    for (name, document, expected) in [
        (
            "partial.json",
            r#"{"maxFiles":1}"#,
            "missing field `maxUploadBytes`",
        ),
        (
            "unknown.json",
            r#"{"maxEverythingBytes":1}"#,
            "unknown field `maxEverythingBytes`",
        ),
        ("garbage.json", "not json", "expected ident"),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, document).expect("limits file");
        refused(
            &["--bind", "127.0.0.1:0", "--limits", path.to_str().unwrap()],
            &format!("unavailable: invalid configuration: {expected}"),
        );
    }
}

#[test]
fn unusable_limits_tables_are_refused_by_their_key() {
    let args = ["--bind", "127.0.0.1:0"];
    // The control: a partial table is valid.
    assert!(
        run_server_with_config(
            "\n[limits]\nmax_files = 600\n",
            &args,
            Duration::from_millis(1500)
        )
        .is_none(),
        "the server exited with a valid [limits] table"
    );
    for (table, expected) in [
        (
            "max_files = 0",
            "limits.max_files must be greater than zero",
        ),
        (
            "max_file_bytes = 1099511627777",
            "limits.max_file_bytes must not exceed the absolute ceiling",
        ),
        (
            // Lowering one limit below a related default is refused, not
            // clamped: the default maxRangeBytes is 16 MiB.
            "max_file_bytes = 1048576",
            "limits.max_range_bytes must not exceed limits.max_file_bytes",
        ),
        (
            "max_upload_bytes = 1048576",
            "limits.max_file_bytes must not exceed limits.max_upload_bytes",
        ),
        (
            "max_everything_bytes = 1",
            "unknown field `max_everything_bytes`",
        ),
        // A value of the wrong type is a TOML decoding error, as for every
        // other key.
        ("max_files = -1", "expected u32"),
    ] {
        let run = run_server_with_config(
            &format!("\n[limits]\n{table}\n"),
            &args,
            Duration::from_secs(10),
        )
        .unwrap_or_else(|| panic!("the server kept running with [limits] {table}"));
        assert_ne!(run.code, 0, "{table}");
        let stderr = plain(&run.stderr);
        assert!(
            stderr.contains(expected),
            "{table}: wanted {expected:?}: {stderr}"
        );
        assert!(!stderr.contains("listener started"), "{table}: {stderr}");
        assert!(
            !stderr.contains("maxFile") && !stderr.contains("maxRange"),
            "{table}: {stderr}"
        );
    }
}
