//! `inspect` and `delete` tests against a disposable stub server.

mod common;

use common::{envelope, exit_code, stderr, stdout};

#[test]
fn inspect_reports_the_artifact_detail() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let detail: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(detail["artifactId"], common::ARTIFACT_ID);
    assert_eq!(detail["title"], "Physics demo");
    assert_eq!(detail["kind"], "file");
    assert_eq!(detail["state"], "active");
    assert_eq!(detail["accessState"], "private");
    assert_eq!(detail["createdAt"], 1_800_000_000);
    assert_eq!(detail["versionCount"], 1);
    assert_eq!(stub.state().count("GET", "/v1/artifacts/"), 1);

    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("title: Physics demo"), "{text}");
    assert!(text.contains("accessState: private"), "{text}");
}

#[test]
fn a_server_title_cannot_inject_terminal_sequences_through_inspect() {
    let hostile = "evil\u{1b}[31m red\u{7} bell\u{0}nul\u{7f}del\u{85}nel";
    let stub = common::Stub::with_handler(move |state, request| {
        if request.method == "GET" && request.path.starts_with("/v1/artifacts/") {
            return common::Reply::json(
                200,
                &serde_json::json!({
                    "artifactId": common::ARTIFACT_ID,
                    "title": hostile,
                    "kind": "file",
                    "state": "active",
                    "accessState": "private",
                    "createdAt": 1_800_000_000,
                    "versionCount": 1,
                }),
            );
        }
        common::default_handler(state, request)
    });

    // The human view never carries a control byte, but keeps the readable text.
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    for control in ['\u{1b}', '\u{7}', '\u{0}', '\u{7f}', '\u{85}'] {
        assert!(
            !text.contains(control),
            "{control:?} reached the terminal: {text:?}"
        );
    }
    assert!(text.contains("title: evil"), "{text:?}");
    assert!(text.contains("red"), "{text:?}");

    // The JSON view keeps the exact value, with the controls escaped.
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let raw = stdout(&output);
    assert!(!raw.contains('\u{1b}') && !raw.contains('\u{7}'), "{raw:?}");
    let detail: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(detail["title"], hostile);
}

#[test]
fn control_characters_in_a_server_error_message_never_reach_the_terminal() {
    let hostile = "manifest failed\u{1b}[31m red\u{7} bell\u{0}nul\u{7f}del\u{85}nel";
    let stub = common::Stub::with_handler(move |state, request| {
        if request.path.starts_with("/v1/artifacts/") {
            return common::Reply::envelope(400, "invalid_manifest", hostile);
        }
        common::default_handler(state, request)
    });
    let controls = ['\u{1b}', '\u{7}', '\u{0}', '\u{7f}', '\u{85}'];

    for arguments in [
        vec!["inspect", common::ARTIFACT_ID],
        vec!["inspect", common::ARTIFACT_ID, "--json"],
        vec!["delete", common::ARTIFACT_ID],
        vec!["delete", common::ARTIFACT_ID, "--json"],
    ] {
        let output = common::Invocation::new(&arguments).run(&stub);
        assert_eq!(exit_code(&output), 4, "{arguments:?}: {}", stderr(&output));
        let text = format!("{}{}", stdout(&output), stderr(&output));
        for control in controls {
            assert!(
                !text.contains(control),
                "{arguments:?}: {control:?} reached the terminal: {text:?}"
            );
        }
        // The readable part of the message and the code survive.
        assert!(text.contains("manifest failed"), "{arguments:?}: {text:?}");
        assert!(text.contains("nel"), "{arguments:?}: {text:?}");
    }

    // The JSON envelope is still the shared envelope with the server's code.
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "invalid_manifest");
    assert_eq!(failure["schemaVersion"], 1);
}

#[test]
fn inspect_refuses_a_malformed_identifier_locally() {
    let stub = common::Stub::start();
    for identifier in ["art_0", "ART_00000000000000000000000000000011", "art_x"] {
        let output = common::Invocation::new(&["inspect", identifier, "--json"]).run(&stub);
        assert_eq!(exit_code(&output), 4, "{identifier}: {}", stderr(&output));
        assert_eq!(envelope(&output)["error"]["code"], "invalid_request");
    }
    assert_eq!(stub.requests().len(), 0);
}

#[test]
fn delete_reports_the_committed_tombstone() {
    let stub = common::Stub::start();
    let output = common::Invocation::new(&["delete", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert!(output.status.success(), "{}", stderr(&output));
    let tombstone: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(tombstone["artifactId"], common::ARTIFACT_ID);
    assert_eq!(tombstone["state"], "tombstoned");
    assert_eq!(tombstone["deletedAt"], 1_800_000_100);
    let delete = stub
        .state()
        .last("DELETE", "/v1/artifacts/")
        .expect("no delete request")
        .clone();
    assert!(
        delete.header("authorization").is_some(),
        "no credential was sent"
    );
}

#[test]
fn a_failure_envelope_is_forwarded_with_its_code() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.starts_with("/v1/artifacts/") {
            return common::Reply::failure("forbidden", "forbidden");
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "forbidden");
    assert_eq!(failure["error"]["message"], "forbidden");
}

#[test]
fn an_envelope_with_another_schema_version_is_refused() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.starts_with("/v1/artifacts/") {
            return common::Reply::json(
                404,
                &serde_json::json!({
                    "schemaVersion": 2,
                    "error": {"code": "not_found", "message": "not found"},
                }),
            );
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["schemaVersion"], 1);
    assert_eq!(failure["error"]["code"], "unavailable");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("schemaVersion 2")),
        "{failure}"
    );
}

#[test]
fn a_body_that_is_not_an_envelope_is_reported_by_status_only() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.starts_with("/v1/artifacts/") {
            return common::Reply::bytes(
                500,
                "text/plain",
                b"internal detail that must not be echoed".to_vec(),
            );
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    let failure = envelope(&output);
    assert_eq!(failure["error"]["code"], "unavailable");
    assert!(
        !stderr(&output).contains("must not be echoed"),
        "the response body was echoed: {}",
        stderr(&output)
    );
}

#[test]
fn a_redirect_is_not_followed_and_not_reported_as_success() {
    let stub = common::Stub::with_handler(|state, request| {
        if request.method == "GET" && request.path.starts_with("/v1/artifacts/") {
            return common::Reply::bytes(302, "text/plain", Vec::new())
                .with_header("location", "/v1/elsewhere");
        }
        common::default_handler(state, request)
    });
    let output = common::Invocation::new(&["inspect", common::ARTIFACT_ID, "--json"]).run(&stub);
    assert_eq!(exit_code(&output), 4, "{}", stderr(&output));
    assert_eq!(envelope(&output)["error"]["code"], "unavailable");
    assert_eq!(
        stub.state().count("GET", "/v1/elsewhere"),
        0,
        "the client followed a redirect"
    );
}
