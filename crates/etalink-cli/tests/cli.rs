//! CLI surface tests: version output, usage errors, credential handling, and
//! the rules that keep credentials and local paths out of diagnostics.
//!
//! Every test here runs the real binary. The stub server is disposable and
//! in-process; nothing contacts a real endpoint, and the token used is a fixed
//! string that only the stub ever sees.

mod common;

use common::{TOKEN, envelope, exit_code, stderr, stdout};

/// A path that must never appear in diagnostics. It looks like the operator's
/// private output directory, and it does not exist.
const PRIVATE_PATH: &str = "/home/owner/private-output/report.html";

#[test]
fn version_flag_matches_the_package_version() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["--version"]).run(&stub);
    assert!(output.status.success());
    assert_eq!(
        stdout(&output).trim(),
        format!("etalink {}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(stub.requests().len(), 0, "version contacted the network");
}

#[test]
fn version_command_reports_the_wire_schema_version() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["version", "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json["name"], "etalink");
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(json["apiSchemaVersion"], 1);
    assert!(stderr(&output).is_empty());
}

#[test]
fn version_command_has_human_output() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["version"]).run(&stub);
    assert!(output.status.success());
    assert_eq!(
        stdout(&output).trim(),
        format!("etalink {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(stderr(&output).is_empty());
}

#[test]
fn help_lists_every_documented_command_and_no_credential_option() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["--help"]).run(&stub);
    assert!(output.status.success());
    let help = stdout(&output);
    for command in ["version", "publish", "inspect", "download", "delete"] {
        assert!(help.contains(command), "help omitted {command}: {help}");
    }
    // The credential is a variable or a file, never a command-line value.
    for forbidden in ["--token ", "--token=", "--secret", "--password"] {
        assert!(
            !help.contains(forbidden),
            "help offered a credential argument {forbidden:?}"
        );
    }
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn unknown_commands_are_usage_errors() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["frobnicate"]).run(&stub);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    assert!(stderr(&output).contains("Usage"), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn an_extra_positional_argument_is_never_echoed() {
    let stub = common::Stub::start();
    // Human mode: the usage error must not repeat the unexpected argument.
    let output = common::Invocation::new(&["publish", PRIVATE_PATH, PRIVATE_PATH]).run(&stub);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    let message = stderr(&output);
    assert!(!message.contains(PRIVATE_PATH), "{message}");
    assert!(!message.contains("private-output"), "{message}");
    assert!(message.contains("Usage"), "{message}");

    // JSON mode: stderr carries exactly one shared envelope, still redacted.
    let output =
        common::Invocation::new(&["publish", PRIVATE_PATH, PRIVATE_PATH, "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["schemaVersion"], 1);
    assert_eq!(failure["error"]["code"], "invalid_request");
    let text = stderr(&output);
    assert!(!text.contains(PRIVATE_PATH), "{text}");
    assert!(!text.contains("private-output"), "{text}");
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert_eq!(
        stub.requests().len(),
        0,
        "a usage error contacted the network"
    );
}

/// A value that must never be repeated by a diagnostic: it looks like a live
/// secret, and the operator passed it on the command line by mistake.
const COMMAND_LINE_SECRET: &str = "sk-live-0123456789abcdef0123456789abcdef";

#[test]
fn a_secret_on_the_command_line_is_never_echoed() {
    let stub = common::Stub::start();
    // Each case is rejected before any request: the credential and the file
    // selection are only reached by a command line that parsed.
    let cases: Vec<(Vec<&str>, i32)> = vec![
        (
            vec!["publish", "--token", COMMAND_LINE_SECRET, "index.html"],
            2,
        ),
        (
            vec!["publish", "index.html", "--bearer", COMMAND_LINE_SECRET],
            2,
        ),
        (vec!["inspect", "--secret", COMMAND_LINE_SECRET], 2),
        (
            vec!["publish", "index.html", COMMAND_LINE_SECRET, "--json"],
            2,
        ),
        (
            vec![
                "--json",
                "publish",
                "--token",
                COMMAND_LINE_SECRET,
                "index.html",
            ],
            2,
        ),
    ];
    for (args, expected_exit) in cases {
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(
            exit_code(&output),
            expected_exit,
            "{args:?}: {}",
            stderr(&output)
        );
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            !text.contains(COMMAND_LINE_SECRET),
            "{args:?} echoed the secret: {text}"
        );
        assert!(stdout(&output).is_empty(), "{args:?}: {}", stdout(&output));
        if args.contains(&"--json") {
            // Exactly one shared envelope, not clap's own multi-line text.
            let failure = envelope(&output);
            assert_eq!(failure["schemaVersion"], 1, "{args:?}");
            assert_eq!(failure["error"]["code"], "invalid_request", "{args:?}");
        } else {
            assert!(
                stderr(&output).contains("Usage"),
                "{args:?}: {}",
                stderr(&output)
            );
        }
    }
    assert_eq!(
        stub.requests().len(),
        0,
        "a rejected command line reached the server"
    );

    // A known option whose role is to carry a value: the value is rejected
    // locally and must still not come back. The stub endpoint is supplied
    // through the environment so that this is the only `--endpoint`.
    let output = common::Invocation::new(&[
        "publish",
        "index.html",
        "--endpoint",
        COMMAND_LINE_SECRET,
        "--json",
    ])
    .endpoint_from_environment()
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "invalid_request");
    assert!(
        !stderr(&output).contains(COMMAND_LINE_SECRET),
        "the endpoint value was echoed: {}",
        stderr(&output)
    );
    assert_eq!(
        stub.requests().len(),
        0,
        "an invalid endpoint reached the server"
    );
}

#[test]
fn a_missing_subcommand_is_a_usage_error_that_honours_json() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["--json"]).run(&stub);
    assert_eq!(exit_code(&output), 2, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "invalid_request");

    let output = common::Invocation::new(&[]).run(&stub);
    assert_eq!(exit_code(&output), 2);
    assert!(stderr(&output).contains("Usage"), "{}", stderr(&output));
}

#[test]
fn help_and_version_keep_their_exit_codes() {
    let stub = common::Stub::start();
    // `help` is not a subcommand in this surface: only `--help`.
    for args in [
        vec!["--help"],
        vec!["--version"],
        vec!["publish", "--help"],
        vec!["download", "--help"],
    ] {
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(exit_code(&output), 0, "{args:?}: {}", stderr(&output));
        assert!(!stdout(&output).is_empty(), "{args:?} printed nothing");
    }
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_missing_credential_is_rejected_without_a_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    let output = common::Invocation::new(&["publish", file.to_str().unwrap(), "--json"])
        .without_token()
        .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "unauthorized");
    let text = stderr(&output);
    // The message names the variable an operator must set, and nothing else.
    assert!(text.contains("ETALINK_TOKEN"), "{text}");
    assert!(!text.contains(TOKEN), "a secret leaked: {text}");
    assert!(!text.contains(directory.path().to_str().unwrap()), "{text}");
    assert_eq!(
        stub.requests().len(),
        0,
        "a missing credential reached the server"
    );
}

#[test]
fn a_world_readable_credential_file_is_refused() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();
    let token = common::token_file(directory.path(), 0o644);

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--token-file",
        token.to_str().unwrap(),
        "--json",
    ])
    .without_token()
    .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "unauthorized");
    let text = stderr(&output);
    assert!(text.contains("group or others"), "{text}");
    assert!(
        !text.contains(TOKEN),
        "the token leaked into stderr: {text}"
    );
    assert!(
        !text.contains(token.to_str().unwrap()),
        "a local path leaked without --verbose: {text}"
    );
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn a_credential_file_in_owner_only_mode_is_used_and_never_printed() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();
    let token = common::token_file(directory.path(), 0o600);

    let output = common::Invocation::new(&[
        "publish",
        file.to_str().unwrap(),
        "--token-file",
        token.to_str().unwrap(),
        "--json",
    ])
    .without_token()
    .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let diagnostics = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        !diagnostics.contains(TOKEN),
        "the token was printed: {diagnostics}"
    );
    assert!(!diagnostics.contains("Bearer"), "{diagnostics}");
    assert!(
        !diagnostics.contains("authorization"),
        "a header name reached the output: {diagnostics}"
    );

    let create = stub
        .state()
        .last_exact("POST", "/v1/uploads")
        .expect("the stub received no create request")
        .clone();
    assert_eq!(
        create.header("authorization").as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[test]
fn link_sharing_flags_fail_closed_with_exit_three_and_no_side_effect() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    for extra in [
        vec!["--visibility", "link"],
        vec!["--share"],
        vec!["--share", "--public"],
    ] {
        let mut args = vec!["publish", file.to_str().unwrap(), "--json"];
        args.extend(extra.iter().copied());
        let output = common::Invocation::new(&args).run(&stub);
        assert_eq!(exit_code(&output), 3, "{extra:?}: {}", stderr(&output));
        let failure = envelope(&output);
        assert_eq!(failure["error"]["code"], "unsupported", "{extra:?}");
        let diagnostics = format!("{}{}", stdout(&output), stderr(&output));
        for forbidden in ["http://", "https://", "shareUrl", "token"] {
            assert!(
                !diagnostics.contains(forbidden),
                "{extra:?} produced {forbidden:?}: {diagnostics}"
            );
        }
        assert!(stdout(&output).is_empty(), "{extra:?}");
    }
    assert_eq!(
        stub.requests().len(),
        0,
        "a sharing request reached the server"
    );
}

#[test]
fn a_credential_echoed_by_the_server_is_redacted() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.path.starts_with("/v1/artifacts/") {
            // A broken or hostile server echoes the credential it received and
            // advertises a capability URL in a header. Neither may reach the
            // operator's terminal, a log, or a transcript.
            return common::Reply::envelope(
                401,
                "unauthorized",
                &format!("credential {TOKEN} is not valid"),
            )
            .with_header(
                "x-share-url",
                "https://example.invalid/share/capability-value",
            );
        }
        common::default_handler(state, request)
    });

    for arguments in [
        vec!["inspect", common::ARTIFACT_ID, "--json"],
        vec!["delete", common::ARTIFACT_ID],
    ] {
        let output = common::Invocation::new(&arguments).run(&stub);
        assert_eq!(exit_code(&output), 4, "{arguments:?}: {}", stderr(&output));
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            !text.contains(TOKEN),
            "{arguments:?} printed the credential: {text}"
        );
        assert!(
            !text.contains("example.invalid"),
            "{arguments:?} printed a response header: {text}"
        );
        assert!(
            !text.contains("capability-value"),
            "{arguments:?} printed a capability: {text}"
        );
        assert!(text.contains("[redacted]"), "{arguments:?}: {text}");
    }
}

#[test]
fn a_non_loopback_endpoint_is_refused_before_any_request() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    for endpoint in [
        "http://example.com:8787",
        "https://127.0.0.1:8787",
        "http://localhost:8787",
    ] {
        // The harness endpoint is passed through the environment so that the
        // explicit argument under test is the only `--endpoint`.
        let output = common::Invocation::new(&[
            "--endpoint",
            endpoint,
            "publish",
            file.to_str().unwrap(),
            "--json",
        ])
        .endpoint_from_environment()
        .run(&stub);
        assert_eq!(exit_code(&output), 3, "{endpoint}: {}", stderr(&output));
        let failure = envelope(&output);
        assert_eq!(failure["error"]["code"], "unsupported", "{endpoint}");
        assert!(
            !stderr(&output).contains("example.com"),
            "the endpoint was echoed: {}",
            stderr(&output)
        );
    }
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn json_errors_carry_no_token_and_no_absolute_path() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("report.html");
    std::fs::write(&target, b"<html>report</html>").unwrap();
    let link = directory.path().join("link.html");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let output = common::Invocation::new(&["publish", link.to_str().unwrap(), "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "invalid_path");
    let text = stderr(&output);
    assert!(!text.contains(TOKEN), "the token leaked: {text}");
    assert!(!text.contains("Bearer"), "{text}");
    assert!(
        !text.contains(directory.path().to_str().unwrap()),
        "an absolute path leaked without --verbose: {text}"
    );
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn local_paths_appear_only_under_verbose() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("report.html");
    std::fs::write(&target, b"<html>report</html>").unwrap();
    let link = directory.path().join("link.html");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let quiet = common::Invocation::new(&["publish", link.to_str().unwrap()]).run(&stub);
    assert!(
        !stderr(&quiet).contains(directory.path().to_str().unwrap()),
        "{}",
        stderr(&quiet)
    );

    let verbose =
        common::Invocation::new(&["publish", link.to_str().unwrap(), "--verbose"]).run(&stub);
    assert!(
        stderr(&verbose).contains(directory.path().to_str().unwrap()),
        "--verbose did not report the local path: {}",
        stderr(&verbose)
    );
}

#[test]
fn the_endpoint_variable_selects_the_endpoint_and_loses_to_the_argument() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    // `ETALINK_ENDPOINT` is used when `--endpoint` is absent.
    let output = common::Invocation::new(&["publish", file.to_str().unwrap()])
        .endpoint_from_environment()
        .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count_exact("POST", "/v1/uploads"), 1);

    // An explicit `--endpoint` wins over the variable, so a port nothing
    // listens on in the environment cannot redirect the request.
    let other = common::Stub::start();
    let output = common::Invocation::new(&["publish", file.to_str().unwrap()])
        .env("ETALINK_ENDPOINT", "http://127.0.0.1:1")
        .run(&other);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count_exact("POST", "/v1/uploads"), 1);
    assert_eq!(other.state().count_exact("POST", "/v1/uploads"), 1);
}

#[test]
fn the_variable_names_from_before_the_rename_still_work() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    // `ARTIFACT_ENDPOINT` and `ARTIFACT_TOKEN` alone reach the server with the
    // credential.
    let mut invocation = common::Invocation::new(&["publish", file.to_str().unwrap()])
        .without_token()
        .env("ARTIFACT_ENDPOINT", stub.url())
        .env("ARTIFACT_TOKEN", common::TOKEN);
    invocation.endpoint_argument = false;
    let output = invocation.unset("ETALINK_ENDPOINT").run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count_exact("POST", "/v1/uploads"), 1);
}

#[test]
fn the_new_variable_names_win_over_the_old_ones() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();

    // The old variables name a port nothing listens on and a token that is not
    // a credential. The request still succeeds, so neither was read.
    let output = common::Invocation::new(&["publish", file.to_str().unwrap()])
        .endpoint_from_environment()
        .env("ARTIFACT_ENDPOINT", "http://127.0.0.1:1")
        .env("ARTIFACT_TOKEN", "not a credential")
        .run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stub.state().count_exact("POST", "/v1/uploads"), 1);
}

#[test]
fn an_unusable_old_variable_is_refused_and_named() {
    let stub = common::Stub::start();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("index.html");
    std::fs::write(&file, b"<html></html>").unwrap();
    let args = ["publish", file.to_str().unwrap(), "--json"];

    // An empty old token is a credential error that names the old variable; it
    // is not skipped in favour of "no credential".
    let output = common::Invocation::new(&args)
        .without_token()
        .env("ARTIFACT_TOKEN", "")
        .run(&stub);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("ARTIFACT_TOKEN"),
        "{}",
        stderr(&output)
    );

    // A typo in the old mode variable is refused, not read as the default.
    let output = common::Invocation::new(&args)
        .env("ARTIFACT_MODE", "dirct")
        .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("ARTIFACT_MODE must be"),
        "{}",
        stderr(&output)
    );

    // An old transfer count outside the range is refused without its value.
    let output = common::Invocation::new(&args)
        .env("ARTIFACT_TRANSFERS", "eight")
        .run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("ARTIFACT_TRANSFERS must be"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("eight"), "{}", stderr(&output));

    assert!(
        stub.requests().is_empty(),
        "a refused variable reached the server"
    );
}

#[test]
fn an_ambient_proxy_never_receives_the_request_or_the_credential() {
    let stub = common::Stub::start();
    let body = b"<html>proxied</html>";
    stub.set_inventory(vec![common::InventoryFile::new(
        "fl_00000000000000000000000000000021",
        "index.html",
        body,
        "text/html",
    )]);
    let proxy = common::ProxyRecorder::start();
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("saved.html");

    // Upper- and lower-case proxy variables, with `NO_PROXY` cleared, so the
    // only thing keeping the request off the proxy is the client itself.
    let output = common::Invocation::new(&[
        "download",
        common::ARTIFACT_ID,
        "--output",
        destination.to_str().unwrap(),
    ])
    .env("HTTP_PROXY", &proxy.url())
    .env("http_proxy", &proxy.url())
    .env("ALL_PROXY", &proxy.url())
    .env("all_proxy", &proxy.url())
    .unset("NO_PROXY")
    .unset("no_proxy")
    .run(&stub);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read(&destination).unwrap(), body);
    // The selected loopback server received every request, including the file
    // download, so the ambient proxy was bypassed rather than the request lost.
    assert_eq!(stub.state().count("GET", "/v1/artifacts/"), 3);
    let received = proxy.received();
    assert!(
        received.is_empty(),
        "the proxy received {:?}",
        String::from_utf8_lossy(&received)
    );
    assert!(!String::from_utf8_lossy(&received).contains(TOKEN));
    proxy.stop();
}
