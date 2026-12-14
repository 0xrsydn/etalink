//! Public links end to end: the CLI creates them, the public listener serves
//! them, and every response is judged as a browser would see it.

use etalink_e2e::{OWNER, Stack, http};
use serde_json::Value;

/// A minimal HTML page that contains `label`.
fn html(label: &str) -> Vec<u8> {
    format!("<!doctype html><title>{label}</title><p>{label}</p>").into_bytes()
}

const INDEX: &[u8] = b"<!doctype html><title>Demo</title><script src=\"app.js\"></script>";
const SCRIPT: &[u8] = b"document.body.dataset.ran = '1';\n";
const STYLE: &[u8] = b"body { color: #123456; }\n";
const DATA: &[u8] = b"{\"answer\":42}";
/// A WebAssembly module that exports `add(i32, i32) -> i32`.
const ADD_WASM: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic, version 1
    0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // type: (i32, i32) -> i32
    0x03, 0x02, 0x01, 0x00, // function 0 has type 0
    0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, 0x00, // export "add"
    0x0a, 0x09, 0x01, 0x07, 0x00, // code: one body, no locals
    0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b, // local.get 0; local.get 1; i32.add; end
];
const WASM_INDEX: &[u8] = b"<!doctype html><title>Add</title><script type=\"module\">\
const { instance } = await WebAssembly.instantiateStreaming(fetch(\"pkg/add.wasm\"));\
document.title = \"sum=\" + instance.exports.add(40, 2);\
</script>";

/// What the CLI printed for a public publish.
struct Link {
    artifact_id: String,
    version_id: String,
    url: String,
    /// `/p/{segment}/`
    path: String,
    /// `{slug}-{pub_id}` or the bare `pub_id`.
    segment: String,
    /// `pub_…`
    publication_id: String,
}

fn link_from(stack: &Stack, json: &Value) -> Link {
    assert_eq!(json["accessState"], "public", "{json}");
    let url = json["url"].as_str().expect("url").to_owned();
    let path = stack.url_path(&url);
    let segment = path
        .strip_prefix("/p/")
        .and_then(|rest| rest.strip_suffix('/'))
        .unwrap()
        .to_owned();
    let publication_id = segment
        .rfind("pub_")
        .map(|at| segment[at..].to_owned())
        .expect("publication id");
    assert_eq!(publication_id.len(), 36, "{segment}");
    Link {
        artifact_id: json["artifactId"].as_str().unwrap().to_owned(),
        version_id: json["versionId"].as_str().unwrap().to_owned(),
        url,
        path,
        segment,
        publication_id,
    }
}

fn publish_public(stack: &mut Stack, files: &[(&str, &[u8])], title: &str) -> Link {
    let bundle = stack.bundle(files);
    let json = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
                "--title",
                title,
            ],
        )
        .json();
    link_from(stack, &json)
}

fn demo(stack: &mut Stack) -> Link {
    publish_public(
        stack,
        &[
            ("index.html", INDEX),
            ("app.js", SCRIPT),
            ("assets/style.css", STYLE),
            ("data/answer.json", DATA),
        ],
        "Demo",
    )
}

/// The uniform failure: plain text `404 Not found`, no redirect, no hint.
fn assert_uniform_404(response: &http::Response, what: &str) {
    assert_eq!(response.status, 404, "{what}");
    assert!(
        response.header("location").is_none(),
        "{what}: Location on a 404"
    );
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8"),
        "{what}"
    );
    assert_eq!(response.body, b"Not found", "{what}");
}

/// The headers every public response carries, successes and redirects alike.
fn assert_isolation_headers(response: &http::Response, scope: Option<&str>) {
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(response.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(response.header("access-control-allow-origin"), Some("*"));
    assert_eq!(
        response.header("cross-origin-resource-policy"),
        Some("cross-origin")
    );
    assert_eq!(
        response.header("x-robots-tag"),
        Some("noindex, nofollow, noarchive")
    );
    let csp = response.header("content-security-policy").expect("CSP");
    assert!(
        csp.starts_with("sandbox allow-scripts allow-downloads;"),
        "{csp}"
    );
    assert!(!csp.contains("allow-same-origin"), "{csp}");
    for forbidden in ["allow-forms", "allow-popups", "allow-top-navigation"] {
        assert!(!csp.contains(forbidden), "{forbidden} in {csp}");
    }
    // No fetch directive may name a wildcard source.
    assert!(!csp.contains('*'), "wildcard source in {csp}");
    for directive in [
        "default-src 'none'",
        "worker-src 'none'",
        "frame-src 'none'",
        "object-src 'none'",
        "form-action 'none'",
        "base-uri 'none'",
        "frame-ancestors 'none'",
    ] {
        assert!(csp.contains(directive), "{directive} missing from {csp}");
    }
    if let Some(scope) = scope {
        assert!(csp.contains(&format!("connect-src {scope} ")), "{csp}");
        assert!(csp.contains(&format!("script-src {scope} ")), "{csp}");
    }
}

#[test]
fn a_public_link_serves_files_under_a_sandboxing_policy() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    assert_eq!(
        link.url,
        format!("{}/p/demo-{}/", stack.public_base(), link.publication_id),
        "the canonical URL is the slug of the title, then the identifier"
    );
    let scope = format!("{}{}", stack.public_base(), link.path);

    // Entrypoint.
    let root = stack.public_get(&link.path);
    assert_eq!(root.status, 200);
    assert_eq!(root.body, INDEX);
    assert_eq!(
        root.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(root.header("cache-control"), Some("no-cache"));
    assert!(
        root.header("etag")
            .is_some_and(|tag| tag.contains("sha256")),
        "{:?}",
        root.header("etag")
    );
    assert!(
        root.header("content-disposition")
            .is_none_or(|v| v.starts_with("inline"))
    );
    assert_isolation_headers(&root, Some(&scope));

    // Files, with the types the contract allows: the committed type, plus
    // `text/javascript` and `text/css` for `.js` and `.css` committed as text.
    for (file, body, media_type) in [
        ("app.js", SCRIPT, "text/javascript; charset=utf-8"),
        ("assets/style.css", STYLE, "text/css; charset=utf-8"),
        ("data/answer.json", DATA, "application/json; charset=utf-8"),
    ] {
        let response = stack.public_get(&format!("{}{file}", link.path));
        assert_eq!(response.status, 200, "{file}");
        assert_eq!(response.body, body, "{file}");
        assert_eq!(response.header("content-type"), Some(media_type), "{file}");
        assert_isolation_headers(&response, Some(&scope));
    }
    // The same bytes through the private download route.
    let output = stack.scratch("check");
    stack
        .cli(
            OWNER,
            &[
                "download",
                &link.artifact_id,
                "--output",
                output.to_str().unwrap(),
            ],
        )
        .ok();
    assert_eq!(std::fs::read(output.join("app.js")).unwrap(), SCRIPT);

    // HEAD: same headers, no body.
    let head = stack.public_request("HEAD", &format!("{}app.js", link.path), &[]);
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(
        head.header("content-length"),
        Some(SCRIPT.len().to_string().as_str())
    );
    assert_isolation_headers(&head, Some(&scope));

    // Conditional and range requests.
    let etag = root.header("etag").unwrap().to_owned();
    let not_modified = stack.public_request("GET", &link.path, &[("If-None-Match", &etag)]);
    assert_eq!(not_modified.status, 304);
    assert!(not_modified.body.is_empty());
    assert_isolation_headers(&not_modified, Some(&scope));
    let range = stack.public_request(
        "GET",
        &format!("{}app.js", link.path),
        &[("Range", "bytes=0-7")],
    );
    assert_eq!(range.status, 206);
    assert_eq!(range.body, &SCRIPT[..8]);
    assert_eq!(
        range.header("content-range"),
        Some(format!("bytes 0-7/{}", SCRIPT.len()).as_str())
    );

    // Unknown paths and traversal attempts: the uniform 404.
    for path in [
        "missing.js",
        "data/",
        "../index.html",
        "%2e%2e/index.html",
        "assets/%2e%2e/app.js",
    ] {
        let response = stack.public_get(&format!("{}{path}", link.path));
        assert_uniform_404(&response, path);
    }
    // Credentials are neither required nor honored on the public listener.
    let with_header = stack.public_request(
        "GET",
        &link.path,
        &[("Authorization", &format!("Bearer {}", stack.secret(OWNER)))],
    );
    assert_eq!(with_header.status, 200);
    assert_eq!(with_header.body, INDEX);
}

#[test]
fn a_public_link_serves_a_webassembly_module_for_streaming_compilation() {
    let mut stack = Stack::start();
    let link = publish_public(
        &mut stack,
        &[("index.html", WASM_INDEX), ("pkg/add.wasm", ADD_WASM)],
        "Add",
    );
    let scope = format!("{}{}", stack.public_base(), link.path);

    // `WebAssembly.instantiateStreaming` accepts exactly `application/wasm`,
    // on a response the opaque-origin page may read. The policy is the one
    // every public response carries: no worker, storage, or third-party host.
    let module = stack.public_get(&format!("{}pkg/add.wasm", link.path));
    assert_eq!(module.status, 200);
    assert_eq!(module.body, ADD_WASM);
    assert_eq!(module.header("content-type"), Some("application/wasm"));
    assert!(
        module
            .header("content-disposition")
            .is_none_or(|v| v.starts_with("inline"))
    );
    assert_isolation_headers(&module, Some(&scope));

    // The private download returns the same bytes.
    let output = stack.scratch("wasm");
    stack
        .cli(
            OWNER,
            &[
                "download",
                &link.artifact_id,
                "--output",
                output.to_str().unwrap(),
            ],
        )
        .ok();
    assert_eq!(
        std::fs::read(output.join("pkg/add.wasm")).unwrap(),
        ADD_WASM
    );
}

#[test]
fn the_two_listeners_serve_disjoint_routes() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    let private = stack.private_addr();

    // The private API is not reachable from the public listener...
    for path in [
        "/v1/artifacts".to_owned(),
        format!("/v1/artifacts/{}", link.artifact_id),
        "/v1/uploads".to_owned(),
    ] {
        assert_uniform_404(&stack.public_get(&path), &path);
    }
    let post = stack.public_request("POST", "/v1/uploads", &[]);
    assert!(matches!(post.status, 404 | 405), "{}", post.status);
    // ...and public pages are not served by the private listener.
    assert_eq!(http::get(private, &link.path).status, 404);
    // Both answer the liveness probe.
    assert_eq!(stack.public_get("/healthz").status, 200);
    assert_eq!(http::get(private, "/healthz").status, 200);
}

#[test]
fn bare_identifiers_and_other_slugs_redirect_to_the_canonical_url() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    let canonical = link.path.clone();
    let id = &link.publication_id;

    // Bare identifier, with and without the trailing slash, a file path, a query.
    for (from, to) in [
        (format!("/p/{id}"), canonical.clone()),
        (format!("/p/{id}/"), canonical.clone()),
        (format!("/p/{id}/app.js"), format!("{canonical}app.js")),
        (
            format!("/p/{id}/data/answer.json?x=1&y=%20"),
            format!("{canonical}data/answer.json?x=1&y=%20"),
        ),
        (format!("/p/another-title-{id}/"), canonical.clone()),
        (format!("/p/another-title-{id}"), canonical.clone()),
    ] {
        let response = stack.public_get(&from);
        assert_eq!(response.status, 308, "{from}");
        assert_eq!(response.header("location"), Some(to.as_str()), "{from}");
        assert_eq!(
            response.header("access-control-allow-origin"),
            Some("*"),
            "{from}"
        );
        assert_eq!(
            response.header("cross-origin-resource-policy"),
            Some("cross-origin")
        );
        assert_eq!(
            response.header("x-content-type-options"),
            Some("nosniff"),
            "{from}"
        );
        assert!(
            response.body.is_empty()
                || response
                    .header("content-type")
                    .is_some_and(|t| t.starts_with("text/plain")),
            "{from}"
        );
        let head = stack.public_request("HEAD", &from, &[]);
        assert_eq!(head.status, 308, "HEAD {from}");
        assert_eq!(head.header("location"), Some(to.as_str()), "HEAD {from}");
        // Following the redirect by hand reaches the file.
        let target = stack.public_get(&to);
        assert_eq!(target.status, 200, "{to}");
    }

    // A segment is parsed as sent: no decoding into a valid spelling, no
    // malformed identifier, no wrong case, and no redirect without a capability.
    let upper = id.to_uppercase();
    let truncated = &id[..id.len() - 1];
    for segment in [
        format!("demo%2D{id}"),
        format!("demo-{upper}"),
        format!("%70ub_{}", &id[4..]),
        truncated.to_owned(),
        format!("demo-{id}0"),
        "pub_00000000000000000000000000000000".to_owned(),
        "demo-pub_00000000000000000000000000000000".to_owned(),
        format!("-{id}"),
        format!("demo--{id}"),
    ] {
        for suffix in ["", "/", "/app.js"] {
            let from = format!("/p/{segment}{suffix}");
            assert_uniform_404(&stack.public_get(&from), &from);
        }
    }
}

#[test]
fn a_title_without_letters_or_digits_has_the_bare_identifier_as_its_url() {
    let mut stack = Stack::start();
    let link = publish_public(&mut stack, &[("index.html", INDEX)], "\u{62a5}\u{544a}");
    assert_eq!(link.segment, link.publication_id, "{}", link.url);
    assert_eq!(stack.public_get(&link.path).status, 200);

    let link = publish_public(&mut stack, &[("index.html", INDEX)], "Zoë's  Plan -- v2!!");
    assert_eq!(
        link.segment,
        format!("zo-s-plan-v2-{}", link.publication_id),
        "{}",
        link.url
    );
    // The slug is cosmetic: only the identifier selects the publication.
    let other = format!("/p/zo-s-plan-v2-{}/", link.publication_id);
    assert_eq!(stack.public_get(&other).status, 200);
}

#[test]
fn an_update_keeps_the_url_and_serves_the_new_version() {
    let mut stack = Stack::start();
    let first = publish_public(
        &mut stack,
        &[
            ("index.html", html("first").as_slice()),
            ("only-v1.txt", b"v1"),
        ],
        "First Title",
    );
    assert_eq!(
        first.segment,
        format!("first-title-{}", first.publication_id)
    );
    let before = stack.public_get(&first.path);
    assert_eq!(before.body, html("first"));
    let first_etag = before.header("etag").unwrap().to_owned();

    // Update without --public: the existing artifact link is reported.
    let bundle = stack.bundle(&[("index.html", html("second").as_slice())]);
    let updated = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &first.artifact_id,
                "--title",
                "Second Title",
            ],
        )
        .json();
    assert_eq!(updated["artifactId"], first.artifact_id.as_str());
    assert_ne!(updated["versionId"], first.version_id.as_str());
    assert_eq!(updated["accessState"], "public", "{updated}");
    assert_eq!(
        updated["url"],
        first.url.as_str(),
        "the URL must not change: {updated}"
    );

    // The same URL now serves the newer version.
    let after = stack.public_get(&first.path);
    assert_eq!(after.status, 200);
    assert_eq!(after.body, html("second"));
    assert_ne!(after.header("etag").unwrap(), first_etag);
    assert_isolation_headers(&after, None);
    // Files of the old version are gone from the link.
    assert_uniform_404(
        &stack.public_get(&format!("{}only-v1.txt", first.path)),
        "old file",
    );

    // The new title does not change the slug; its spelling redirects.
    let retitled = format!("/p/second-title-{}/", first.publication_id);
    let redirect = stack.public_get(&retitled);
    assert_eq!(redirect.status, 308);
    assert_eq!(redirect.header("location"), Some(first.path.as_str()));

    // `--public` on an update reuses the link: still one URL, listing agrees.
    let bundle = stack.bundle(&[("index.html", html("third").as_slice())]);
    let third = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &first.artifact_id,
                "--title",
                "Third Title",
                "--public",
            ],
        )
        .json();
    assert_eq!(third["url"], first.url.as_str(), "{third}");
    assert_eq!(stack.public_get(&first.path).body, html("third"));
    let listing = stack.cli(OWNER, &["list", "--public"]).json();
    let entries = listing["artifacts"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["url"], first.url.as_str());
    assert_eq!(entries[0]["title"], "Third Title");
    let inspected = stack.cli(OWNER, &["inspect", &first.artifact_id]).json();
    assert_eq!(inspected["versionCount"], 3);
    assert_eq!(inspected["accessState"], "public");
}

#[test]
fn a_private_update_of_a_private_artifact_stays_private() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", html("v1").as_slice())]);
    let first = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--title",
                "Quiet",
            ],
        )
        .json();
    let id = first["artifactId"].as_str().unwrap();
    let bundle = stack.bundle(&[("index.html", html("v2").as_slice())]);
    let second = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                id,
            ],
        )
        .json();
    assert_eq!(second["accessState"], "private", "{second}");
    assert!(second.get("url").is_none());
}

#[test]
fn make_private_withdraws_every_spelling_and_make_public_issues_a_new_link() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    assert_eq!(stack.public_get(&link.path).status, 200);

    let withdrawn = stack
        .cli(OWNER, &["make-private", &link.artifact_id])
        .json();
    assert_eq!(withdrawn["accessState"], "private", "{withdrawn}");
    assert!(withdrawn.get("url").is_none());
    for from in [
        link.path.clone(),
        format!("{}app.js", link.path),
        format!("/p/{}", link.publication_id),
        format!("/p/{}/", link.publication_id),
        format!("/p/other-{}/", link.publication_id),
    ] {
        assert_uniform_404(&stack.public_get(&from), &from);
        let head = stack.public_request("HEAD", &from, &[]);
        assert_eq!(head.status, 404, "HEAD {from}");
        assert!(head.header("location").is_none());
    }
    let conditional = stack.public_request(
        "GET",
        &link.path,
        &[("If-None-Match", "*"), ("Range", "bytes=0-1")],
    );
    assert_uniform_404(&conditional, "conditional on a withdrawn link");
    // Withdrawing again is idempotent, and the private data is still there.
    stack.cli(OWNER, &["make-private", &link.artifact_id]).ok();
    let listing = stack.cli(OWNER, &["list", "--private"]).json();
    assert_eq!(listing["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(
        stack.cli(OWNER, &["list", "--public"]).json()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // A new link has a new identifier; the withdrawn URL never works again.
    let renewed = stack.cli(OWNER, &["make-public", &link.artifact_id]).json();
    let renewed = link_from(&stack, &renewed);
    assert_ne!(renewed.publication_id, link.publication_id);
    assert_eq!(
        renewed.path.replace(&renewed.publication_id, ""),
        link.path.replace(&link.publication_id, "")
    );
    assert_eq!(stack.public_get(&renewed.path).body, INDEX);
    assert_eq!(stack.public_get(&link.path).status, 404);
    // make-public is idempotent while the link is active.
    let again = stack.cli(OWNER, &["make-public", &link.artifact_id]).json();
    assert_eq!(again["url"], renewed.url.as_str());
}

#[test]
fn a_pinned_link_serves_one_version_and_is_withdrawn_alone() {
    let mut stack = Stack::start();
    let first = publish_public(
        &mut stack,
        &[("index.html", html("v1").as_slice())],
        "Pinned",
    );
    let bundle = stack.bundle(&[("index.html", html("v2").as_slice())]);
    let second = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &first.artifact_id,
            ],
        )
        .json();
    let second_version = second["versionId"].as_str().unwrap().to_owned();
    assert_eq!(
        stack.public_get(&first.path).body,
        html("v2"),
        "the artifact link follows the newest"
    );

    let pinned = stack
        .cli(
            OWNER,
            &[
                "make-public",
                &first.artifact_id,
                "--version",
                &first.version_id,
            ],
        )
        .json();
    let pinned = link_from(&stack, &pinned);
    assert_ne!(pinned.publication_id, first.publication_id);
    assert_eq!(pinned.version_id, first.version_id);
    assert_eq!(stack.public_get(&pinned.path).body, html("v1"));
    assert_eq!(stack.public_get(&first.path).body, html("v2"));

    // Withdrawing the pinned link leaves the artifact link alone.
    stack
        .cli(
            OWNER,
            &[
                "make-private",
                &first.artifact_id,
                "--version",
                &first.version_id,
            ],
        )
        .ok();
    assert_uniform_404(&stack.public_get(&pinned.path), "pinned link");
    assert_eq!(stack.public_get(&first.path).body, html("v2"));
    // A version that does not belong to the artifact is not found.
    stack
        .cli(
            OWNER,
            &[
                "make-public",
                &first.artifact_id,
                "--version",
                "ver_00000000000000000000000000000000",
            ],
        )
        .failed(4, "not_found");
    let _ = second_version;
}

#[test]
fn deleting_the_artifact_withdraws_its_links_and_tombstones_it() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    let pinned = stack
        .cli(
            OWNER,
            &[
                "make-public",
                &link.artifact_id,
                "--version",
                &link.version_id,
            ],
        )
        .json();
    let pinned = link_from(&stack, &pinned);
    assert_eq!(stack.public_get(&pinned.path).status, 200);

    let deleted = stack.cli(OWNER, &["delete", &link.artifact_id]).json();
    assert_eq!(deleted["state"], "tombstoned");
    for from in [
        link.path.clone(),
        format!("{}app.js", link.path),
        format!("/p/{}", link.publication_id),
        pinned.path.clone(),
        format!("/p/{}", pinned.publication_id),
    ] {
        assert_uniform_404(&stack.public_get(&from), &from);
    }
    stack
        .cli(OWNER, &["inspect", &link.artifact_id])
        .failed(4, "not_found");
    stack
        .cli(OWNER, &["make-public", &link.artifact_id])
        .failed(4, "not_found");
    let bundle = stack.bundle(&[("index.html", html("late").as_slice())]);
    stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &link.artifact_id,
            ],
        )
        .failed(4, "not_found");
    assert_eq!(
        stack.cli(OWNER, &["list"]).json()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn a_file_artifact_is_an_attachment_and_a_listing_never_renders_a_title_as_markup() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("blob.bin", b"\x00\x01\x02binary")]);
    let file = bundle.join("blob.bin");
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                file.to_str().unwrap(),
                "--kind",
                "file",
                "--public",
                "--title",
                "Blob",
            ],
        )
        .json();
    let link = link_from(&stack, &published);
    let response = stack.public_get(&link.path);
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"\x00\x01\x02binary");
    assert_eq!(
        response.header("content-type"),
        Some("application/octet-stream")
    );
    assert!(
        response
            .header("content-disposition")
            .is_some_and(|value| value.starts_with("attachment")),
        "{:?}",
        response.header("content-disposition")
    );
    assert_isolation_headers(&response, None);

    // Several files and no entrypoint: a generated listing. A hostile title is
    // never rendered as markup.
    let link = publish_public(
        &mut stack,
        &[("a.txt", b"a"), ("b.txt", b"b")],
        "<script>alert(1)</script>",
    );
    assert_eq!(
        link.segment,
        format!("script-alert-1-script-{}", link.publication_id)
    );
    let response = stack.public_get(&link.path);
    assert_eq!(response.status, 200, "{}", response.text());
    assert!(
        response
            .header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    let text = response.text();
    assert!(text.contains("a.txt") && text.contains("b.txt"), "{text}");
    assert!(!text.contains("<script>"), "{text}");
    assert_isolation_headers(&response, None);
    assert_eq!(stack.public_get(&format!("{}a.txt", link.path)).body, b"a");
}

#[test]
fn public_links_and_private_state_survive_a_server_restart() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    let withdrawn = publish_public(
        &mut stack,
        &[("index.html", html("gone").as_slice())],
        "Withdrawn",
    );
    stack
        .cli(OWNER, &["make-private", &withdrawn.artifact_id])
        .ok();
    stack.restart();
    let response = stack.public_get(&link.path);
    assert_eq!(response.status, 200);
    assert_eq!(response.body, INDEX);
    assert_uniform_404(
        &stack.public_get(&withdrawn.path),
        "withdrawn before restart",
    );
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(listing["artifacts"].as_array().unwrap().len(), 2);
}

#[test]
fn the_server_log_never_contains_a_secret_or_a_publication_identifier() {
    let mut stack = Stack::start();
    let link = demo(&mut stack);
    let _ = stack.public_get(&link.path);
    let _ = stack.public_get(&format!("/p/{}", link.publication_id));
    stack.cli(OWNER, &["make-private", &link.artifact_id]).ok();
    let _ = stack.public_get(&link.path);
    stack
        .cli_with_token(&"f".repeat(43), &["list"])
        .failed(4, "unauthorized");
    stack.stop();
    let log = stack.server_log();
    assert!(log.contains("listener started"), "{log}");
    for secret in ["owner", "other", "upload-only", "no-publish"] {
        assert!(
            !log.contains(stack.secret(secret)),
            "a credential secret is in the log"
        );
    }
    assert!(
        !log.contains(&link.publication_id),
        "a publication id is in the log: {log}"
    );
    assert!(!log.contains("pub_"), "{log}");
}
