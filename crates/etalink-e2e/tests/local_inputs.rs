//! What `etalink publish` accepts from the local filesystem, judged against a
//! real server: unsafe or ambiguous inputs are refused before anything is
//! uploaded, and manifests are generated or validated as documented.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use etalink_e2e::{OWNER, Run, Stack};

const PAGE: &[u8] = b"<!doctype html><title>page</title><p>page</p>";

fn message(run: &Run, code: &str, exit_code: i32) -> String {
    run.failed(exit_code, code)["error"]["message"]
        .as_str()
        .expect("error message")
        .to_owned()
}

fn nothing_was_created(stack: &Stack) {
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(
        listing["artifacts"].as_array().unwrap().len(),
        0,
        "{listing}"
    );
}

#[test]
fn unsafe_inputs_are_refused_and_nothing_reaches_the_server() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[
        ("real.html", PAGE),
        (".env", b"SECRET=1"),
        ("index.html", PAGE),
    ]);
    let file = |name: &str| bundle.join(name).to_str().unwrap().to_owned();
    let publish = |stack: &Stack, args: &[&str]| {
        let mut full = vec!["publish"];
        full.extend_from_slice(args);
        stack.cli(OWNER, &full)
    };

    // A symlink, a hidden file, a device.
    std::os::unix::fs::symlink("real.html", bundle.join("link.html")).unwrap();
    let text = message(&publish(&stack, &[&file("link.html")]), "invalid_path", 4);
    assert!(text.contains("symlink"), "{text}");
    assert!(
        !text.contains("real.html"),
        "the link target was echoed: {text}"
    );
    let text = message(&publish(&stack, &[&file(".env")]), "invalid_path", 4);
    assert!(text.contains("hidden file"), "{text}");
    let text = message(&publish(&stack, &["/dev/zero"]), "invalid_path", 4);
    assert!(text.contains("character device"), "{text}");

    // A directory needs --directory.
    let text = message(
        &publish(&stack, &[bundle.to_str().unwrap()]),
        "invalid_request",
        4,
    );
    assert!(text.contains("--directory"), "{text}");

    // A symlink inside a directory is refused, not followed.
    let text = message(
        &publish(&stack, &[bundle.to_str().unwrap(), "--directory"]),
        "invalid_path",
        4,
    );
    assert!(text.contains("symlink"), "{text}");
    std::fs::remove_file(bundle.join("link.html")).unwrap();

    // A name outside the canonical alphabet is refused, not skipped or repaired.
    std::fs::write(bundle.join("notes with spaces.txt"), b"x").unwrap();
    let text = message(
        &publish(&stack, &[bundle.to_str().unwrap(), "--directory"]),
        "invalid_path",
        4,
    );
    assert!(
        text.contains("outside the canonical path alphabet"),
        "{text}"
    );
    std::fs::remove_file(bundle.join("notes with spaces.txt")).unwrap();

    // A reserved name is refused rather than shadowing a server route.
    std::fs::write(bundle.join("_activate"), b"shadow").unwrap();
    let text = message(
        &publish(&stack, &[bundle.to_str().unwrap(), "--directory"]),
        "invalid_path",
        4,
    );
    assert!(text.contains("reserved"), "{text}");
    std::fs::remove_file(bundle.join("_activate")).unwrap();

    // A name that is not UTF-8 is refused, as a file and inside a directory.
    let odd = bundle.join(OsStr::from_bytes(b"report-\xff.html"));
    std::fs::write(&odd, PAGE).unwrap();
    let run = stack.cli_os(OWNER, &[OsStr::new("publish"), odd.as_os_str()]);
    let text = message(&run, "invalid_path", 4);
    assert!(text.contains("file name"), "{text}");
    let run = stack.cli(OWNER, &["publish", bundle.to_str().unwrap(), "--directory"]);
    let text = message(&run, "invalid_path", 4);
    assert!(text.contains("UTF-8"), "{text}");
    std::fs::remove_file(&odd).unwrap();

    // A filesystem root and the operator's home directory are too broad.
    let text = message(
        &publish(&stack, &["/", "--directory"]),
        "invalid_request",
        4,
    );
    assert!(text.contains("filesystem root"), "{text}");
    let home = stack.home_dir();
    let text = message(
        &publish(&stack, &[home.to_str().unwrap(), "--directory"]),
        "invalid_request",
        4,
    );
    assert!(text.contains("home directory"), "{text}");

    // A directory that looks like a repository needs an explicit override.
    let repository = stack.bundle(&[
        ("index.html", PAGE),
        (".git/HEAD", b"ref"),
        ("target/x.txt", b"x"),
    ]);
    let text = message(
        &publish(&stack, &[repository.to_str().unwrap(), "--directory"]),
        "invalid_request",
        4,
    );
    assert!(text.contains(".git") && text.contains("target"), "{text}");
    assert!(text.contains("--allow-repository-layout"), "{text}");

    nothing_was_created(&stack);

    // With the override the directory publishes, and the hidden repository
    // metadata is skipped.
    let published = publish(
        &stack,
        &[
            repository.to_str().unwrap(),
            "--directory",
            "--allow-repository-layout",
        ],
    )
    .json();
    let id = published["artifactId"].as_str().unwrap();
    let output = stack.scratch("repository");
    let downloaded = stack
        .cli(
            OWNER,
            &["download", id, "--output", output.to_str().unwrap()],
        )
        .json();
    assert_eq!(
        downloaded["paths"],
        serde_json::json!(["index.html", "target/x.txt"])
    );
}

#[test]
fn hidden_and_secret_looking_files_in_a_bundle_are_warned_about_and_sorted() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[
        ("index.html", PAGE),
        ("assets/app.js", b"console.log(1)\n"),
        ("assets/.env", b"SECRET=1"),
        (".DS_Store", b"junk"),
        ("credentials.json", b"{}"),
    ]);
    let run = stack.cli(OWNER, &["publish", bundle.to_str().unwrap(), "--directory"]);
    let published = run.json();
    assert!(
        run.stderr.contains(".env"),
        "no warning for a hidden file: {}",
        run.stderr
    );
    assert!(
        run.stderr.contains("credentials.json"),
        "no warning for a secret-looking name: {}",
        run.stderr
    );
    let id = published["artifactId"].as_str().unwrap();
    let output = stack.scratch("sorted");
    let downloaded = stack
        .cli(
            OWNER,
            &["download", id, "--output", output.to_str().unwrap()],
        )
        .json();
    // Sorted by path; the hidden file that cannot be a bundle path (.DS_Store)
    // is skipped, the other hidden file is kept.
    assert_eq!(
        downloaded["paths"],
        serde_json::json!([
            "assets/.env",
            "assets/app.js",
            "credentials.json",
            "index.html"
        ])
    );
    assert_eq!(
        std::fs::read(output.join("assets/.env")).unwrap(),
        b"SECRET=1"
    );
}

#[test]
fn manifests_are_generated_from_the_input_or_validated_when_supplied() {
    let mut stack = Stack::start();
    let inspect = |stack: &Stack, run: Run| {
        let id = run.json()["artifactId"].as_str().unwrap().to_owned();
        stack.cli(OWNER, &["inspect", &id]).json()
    };

    // A directory with index.html is a web artifact titled after the directory.
    let site = stack.bundle(&[("index.html", PAGE), ("js/app.js", b"let a = 1;\n")]);
    let name = site.file_name().unwrap().to_str().unwrap().to_owned();
    let detail = inspect(
        &stack,
        stack.cli(OWNER, &["publish", site.to_str().unwrap(), "--directory"]),
    );
    assert_eq!(
        (detail["kind"].as_str(), detail["title"].as_str()),
        (Some("web"), Some(name.as_str()))
    );
    // A directory without index.html is a bundle of files.
    let files = stack.bundle(&[("a.bin", b"a"), ("b.bin", b"b")]);
    let detail = inspect(
        &stack,
        stack.cli(
            OWNER,
            &[
                "publish",
                files.to_str().unwrap(),
                "--directory",
                "--title",
                "Two files",
            ],
        ),
    );
    assert_eq!(
        (detail["kind"].as_str(), detail["title"].as_str()),
        (Some("file"), Some("Two files"))
    );
    // A single HTML file is a web artifact titled after the file.
    let single = stack.bundle(&[("report.html", PAGE)]);
    let detail = inspect(
        &stack,
        stack.cli(
            OWNER,
            &["publish", single.join("report.html").to_str().unwrap()],
        ),
    );
    assert_eq!(
        (detail["kind"].as_str(), detail["title"].as_str()),
        (Some("web"), Some("report.html"))
    );
    let before = stack.cli(OWNER, &["list"]).json()["artifacts"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(before, 3);

    // Refusals leave no artifact behind.
    let rejected_site = stack.bundle(&[("a.html", PAGE)]);
    let dir = rejected_site.to_str().unwrap();
    // An unknown kind is unsupported (exit 3), never downgraded.
    stack
        .cli(OWNER, &["publish", dir, "--directory", "--kind", "wasm"])
        .failed(3, "unsupported");
    // An empty title.
    stack
        .cli(OWNER, &["publish", dir, "--directory", "--title", ""])
        .failed(4, "invalid_manifest");
    // web and media need an entrypoint that can be inferred or declared.
    for kind in ["web", "media"] {
        let text = message(
            &stack.cli(OWNER, &["publish", dir, "--directory", "--kind", kind]),
            "invalid_manifest",
            4,
        );
        assert!(text.contains("artifact.json"), "{kind}: {text}");
    }

    // Supplied manifests: validated, unknown members refused, the entrypoint
    // must be one of the declared files.
    let manifest = |stack: &mut Stack, body: &str| {
        stack
            .bundle(&[("manifest.json", body.as_bytes())])
            .join("manifest.json")
    };
    let no_entrypoint = manifest(
        &mut stack,
        r#"{"schemaVersion":1,"title":"t","kind":"web"}"#,
    );
    let unknown_member = manifest(
        &mut stack,
        r#"{"schemaVersion":1,"title":"t","kind":"file","access":"public"}"#,
    );
    let missing_entrypoint = manifest(
        &mut stack,
        r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"other.html"}"#,
    );
    let future_version = manifest(
        &mut stack,
        r#"{"schemaVersion":2,"title":"t","kind":"file"}"#,
    );
    let good = manifest(
        &mut stack,
        r#"{"schemaVersion":1,"title":"Explicit","kind":"web","entrypoint":"index.html"}"#,
    );
    let input = site.join("index.html");
    let input = input.to_str().unwrap();
    for bad in [
        &no_entrypoint,
        &unknown_member,
        &missing_entrypoint,
        &future_version,
    ] {
        stack
            .cli(
                OWNER,
                &["publish", input, "--manifest", bad.to_str().unwrap()],
            )
            .failed(4, "invalid_manifest");
    }
    // Generation flags do not combine with a supplied manifest.
    for flag in [["--title", "A title"], ["--kind", "web"]] {
        let mut args = vec!["publish", input, "--manifest", good.to_str().unwrap()];
        args.extend(flag);
        let text = message(&stack.cli(OWNER, &args), "invalid_request", 4);
        assert!(text.contains(flag[0]), "{text}");
    }
    assert_eq!(
        stack.cli(OWNER, &["list"]).json()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        before
    );

    // An explicit manifest wins over artifact.json in the directory root, and
    // artifact.json itself is not part of the bundle.
    let rooted = stack.bundle(&[
        ("index.html", PAGE),
        (
            "artifact.json",
            br#"{"schemaVersion":1,"title":"Root","kind":"web","entrypoint":"index.html"}"#,
        ),
    ]);
    // Generation flags do not combine with the implicit artifact.json of the
    // directory root either, and the refusal creates nothing.
    for flag in [["--title", "A title"], ["--kind", "web"]] {
        let mut args = vec!["publish", rooted.to_str().unwrap(), "--directory"];
        args.extend(flag);
        let text = message(&stack.cli(OWNER, &args), "invalid_request", 4);
        assert!(text.contains("only to a generated manifest"), "{text}");
    }
    assert_eq!(
        stack.cli(OWNER, &["list"]).json()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        before
    );
    let published = stack
        .cli(OWNER, &["publish", rooted.to_str().unwrap(), "--directory"])
        .json();
    let id = published["artifactId"].as_str().unwrap();
    assert_eq!(stack.cli(OWNER, &["inspect", id]).json()["title"], "Root");
    let output = stack.scratch("rooted");
    let downloaded = stack
        .cli(
            OWNER,
            &["download", id, "--output", output.to_str().unwrap()],
        )
        .json();
    assert_eq!(
        downloaded["fileCount"], 1,
        "artifact.json is not a bundle file: {downloaded}"
    );
    let explicit = stack
        .cli(
            OWNER,
            &[
                "publish",
                rooted.to_str().unwrap(),
                "--directory",
                "--manifest",
                good.to_str().unwrap(),
            ],
        )
        .json();
    assert_eq!(
        stack
            .cli(
                OWNER,
                &["inspect", explicit["artifactId"].as_str().unwrap()]
            )
            .json()["title"],
        "Explicit"
    );
}

/// A file of `bytes` the `web` kind refuses: a PDF head, then binary bytes.
fn refused_document(bytes: usize) -> Vec<u8> {
    let mut content = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut state = 0x2545_f491_4f6c_dd1du64;
    while content.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        content.extend_from_slice(&state.to_le_bytes());
    }
    content.truncate(bytes);
    content
}

#[test]
fn a_refused_file_reports_the_refusal_over_a_real_connection() {
    // The server refuses the file once it has inspected the leading bytes and
    // answers before the rest is sent. The CLI used to report its own
    // unfinished body ("the request ended before the file was fully sent")
    // instead of that answer.
    //
    // Whether the answer or the closed connection reaches the CLI first
    // depends on timing, on a loaded machine even for 4 MiB, so either report
    // is accepted here. The CLI's unit tests (`reason_for`) pin each case.
    let mut stack = Stack::start();
    for size in [4 * 1024 * 1024, 20 * 1024 * 1024] {
        let bundle = stack.bundle(&[
            ("index.html", PAGE),
            ("docs/manual.bin", &refused_document(size)),
        ]);
        let run = stack.cli(OWNER, &["publish", bundle.to_str().unwrap(), "--directory"]);
        let line = run
            .stderr
            .lines()
            .rev()
            .find(|line| line.starts_with('{'))
            .unwrap_or_else(|| panic!("no JSON error on stderr: {}", run.stderr));
        let envelope: serde_json::Value = serde_json::from_str(line).expect("error envelope");
        let code = envelope["error"]["code"].as_str().unwrap_or_default();
        let text = envelope["error"]["message"].as_str().unwrap_or_default();
        assert!(
            (code == "unsupported" && run.code == 3 && text.contains("not implemented"))
                || (code == "unavailable"
                    && run.code == 4
                    && text.contains("may have refused the file")),
            "{size} bytes, exit {}: {code}: {text}",
            run.code
        );
        assert!(
            !text.contains("request ended before the file was fully sent"),
            "{text}"
        );
        nothing_was_created(&stack);
    }
}
