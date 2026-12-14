//! The `direct-v1` Presentation Profile through the real `etalink-server` and
//! `etalink` binaries over loopback: configuration, `publish --mode direct`,
//! the redirect from the share origin, the site origin chosen by the `Host`
//! header, an update, a withdrawal, and log hygiene.
//!
//! The site base is `http://localhost:<public port>`; the tests send the
//! `Host` header themselves and resolve no name. The browser suite
//! (`tests/browser/direct.sh`) checks what a browser does with the answers.

use std::time::Duration;

use etalink_e2e::{OWNER, Options, Stack, http, run_server_with_profiles};

const PAGE: &[u8] = b"<!doctype html><title>Site</title><script src=\"app.js\"></script>";
const SCRIPT: &[u8] = b"localStorage.setItem('k', 'v');\n";

fn enabled() -> Stack {
    Stack::start_with(&Options {
        presentation_profiles: vec!["direct-v1".to_owned()],
        site_base: true,
        ..Options::default()
    })
}

/// One `GET` to the public listener for `host`.
fn get(stack: &Stack, host: &str, target: &str) -> http::Response {
    http::send_with_hosts(stack.public_addr(), &[host], "GET", target, &[], &[])
}

#[test]
fn the_profile_needs_a_site_base_at_startup() {
    let run = run_server_with_profiles(&["\"direct-v1\""], Duration::from_secs(60))
        .expect("the server exits");
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("site_base_url"), "{}", run.stderr);
}

#[test]
fn a_direct_site_is_served_from_its_own_host_and_nowhere_else() {
    let mut stack = enabled();
    let port = stack.public_addr().port();
    let share_host = stack.public_addr().to_string();
    let bundle = stack.bundle(&[("index.html", PAGE), ("app.js", SCRIPT)]);
    let directory = bundle.to_str().unwrap().to_owned();

    // A plain publish stays sandboxed on the share origin.
    let plain = stack
        .cli(OWNER, &["publish", &directory, "--directory", "--public"])
        .json();
    let plain_path = stack.url_path(plain["url"].as_str().unwrap());
    let page = get(&stack, &share_host, &plain_path);
    assert_eq!(page.status, 200);
    assert!(
        page.header("content-security-policy")
            .unwrap()
            .starts_with("sandbox ")
    );

    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                &directory,
                "--directory",
                "--public",
                "--mode",
                "direct",
            ],
        )
        .json();
    let artifact_id = published["artifactId"].as_str().unwrap().to_owned();
    let path = stack.url_path(published["url"].as_str().unwrap());
    let label = path.trim_end_matches('/').rsplit_once("pub_").unwrap().1;
    let site_host = format!("{label}.localhost:{port}");
    let origin = format!("http://{site_host}");

    // The share origin redirects and serves no byte of the site.
    for (target, location) in [
        (path.clone(), format!("{origin}/")),
        (format!("{path}app.js?v=1"), format!("{origin}/app.js?v=1")),
    ] {
        let moved = get(&stack, &share_host, &target);
        assert_eq!(moved.status, 307, "{target}");
        assert_eq!(moved.header("location"), Some(location.as_str()));
        assert_eq!(moved.header("cache-control"), Some("no-store"));
        assert!(moved.body.is_empty());
    }

    // The site origin serves it without the sandbox.
    let root = get(&stack, &site_host, "/");
    assert_eq!(root.status, 200);
    assert_eq!(root.body, PAGE);
    let policy = root.header("content-security-policy").unwrap();
    assert!(!policy.contains("sandbox"), "{policy}");
    assert!(
        policy.contains(&format!("connect-src {origin} blob: data:")),
        "{policy}"
    );
    assert_eq!(
        root.header("cross-origin-resource-policy"),
        Some("same-origin")
    );
    assert_eq!(root.header("access-control-allow-origin"), None);
    let script = get(&stack, &site_host, "/app.js");
    assert_eq!(script.status, 200);
    assert_eq!(script.body, SCRIPT);

    // A site host has no share route, and no other host form names the site.
    let plain_label = plain_path
        .trim_end_matches('/')
        .rsplit_once("pub_")
        .unwrap()
        .1;
    for (host, target) in [
        (site_host.clone(), "/healthz".to_owned()),
        (site_host.clone(), plain_path.clone()),
        (site_host.clone(), path.clone()),
        (format!("localhost:{port}"), "/".to_owned()),
        (format!("{label}.localhost"), "/".to_owned()),
        (format!("{label}.LOCALHOST:{port}"), "/".to_owned()),
        (format!("{label}.localhost.:{port}"), "/".to_owned()),
        (format!("x.{label}.localhost:{port}"), "/".to_owned()),
        // A sandboxed publication has no site origin.
        (format!("{plain_label}.localhost:{port}"), "/".to_owned()),
    ] {
        let response = get(&stack, &host, &target);
        assert_eq!(response.status, 404, "{host}{target}");
        assert_eq!(response.text(), "Not found", "{host}{target}");
    }
    let two = http::send_with_hosts(
        stack.public_addr(),
        &[&share_host, &site_host],
        "GET",
        "/",
        &[],
        &[],
    );
    assert_eq!(two.status, 404);
    assert_eq!(get(&stack, &share_host, "/healthz").status, 200);

    // An update keeps the host; a sandboxed update closes it.
    let next = stack.bundle(&[("index.html", PAGE), ("app.js", b"// v2\n")]);
    let next_directory = next.to_str().unwrap().to_owned();
    stack
        .cli(
            OWNER,
            &[
                "publish",
                &next_directory,
                "--directory",
                "--mode",
                "direct",
                "--update",
                &artifact_id,
            ],
        )
        .ok();
    assert_eq!(get(&stack, &site_host, "/app.js").body, b"// v2\n");
    stack
        .cli(
            OWNER,
            &[
                "publish",
                &next_directory,
                "--directory",
                "--update",
                &artifact_id,
            ],
        )
        .ok();
    assert_eq!(get(&stack, &site_host, "/").status, 404);
    assert_eq!(get(&stack, &share_host, &path).status, 200);
    stack
        .cli(
            OWNER,
            &[
                "publish",
                &directory,
                "--directory",
                "--mode",
                "direct",
                "--update",
                &artifact_id,
            ],
        )
        .ok();
    assert_eq!(get(&stack, &site_host, "/").status, 200);

    // A withdrawal closes both.
    stack.cli(OWNER, &["make-private", &artifact_id]).ok();
    assert_eq!(get(&stack, &site_host, "/").status, 404);
    assert_eq!(get(&stack, &share_host, &path).status, 404);

    // A server without the profile refuses the mode before any upload.
    let log = stack.server_log();
    assert!(!log.contains(label), "the log names a publication");
    let mut without = Stack::start();
    let other = without.bundle(&[("index.html", PAGE)]);
    let refused = without.cli(
        OWNER,
        &[
            "publish",
            other.to_str().unwrap(),
            "--directory",
            "--mode",
            "direct",
        ],
    );
    refused.failed(3, "unsupported");
    let listed = without.cli(OWNER, &["list"]).json();
    assert_eq!(listed["artifacts"], serde_json::json!([]));
}
