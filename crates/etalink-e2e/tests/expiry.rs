//! Publication expiry end to end. The only sleeping test uses the shortest
//! duration (`2s`) and waits only until the server's own deadline has passed.

use std::time::Duration;

use etalink_e2e::{OWNER, Stack, sleep_until_after, unix_now};

/// A minimal HTML page that contains `label`.
fn html(label: &str) -> Vec<u8> {
    format!("<!doctype html><title>{label}</title><p>{label}</p>").into_bytes()
}

const BODY: &[u8] = b"<!doctype html><title>short lived</title>";

fn assert_gone(stack: &Stack, path: &str, publication_id: &str) {
    let spellings = [
        path.to_owned(),
        format!("{path}index.html"),
        format!("/p/{publication_id}"),
        format!("/p/{publication_id}/"),
        format!("/p/other-slug-{publication_id}/"),
    ];
    for from in &spellings {
        for method in ["GET", "HEAD"] {
            let response = stack.public_request(method, from, &[]);
            assert_eq!(response.status, 404, "{method} {from}");
            assert!(response.header("location").is_none(), "{method} {from}");
            if method == "GET" {
                assert_eq!(response.body, b"Not found", "{from}");
            }
        }
    }
    let conditional = stack.public_request(
        "GET",
        path,
        &[("If-None-Match", "*"), ("Range", "bytes=0-3")],
    );
    assert_eq!(conditional.status, 404);
    assert_eq!(conditional.body, b"Not found");
}

#[test]
fn a_link_with_a_two_second_expiry_stops_being_served() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", BODY)]);
    let started = unix_now();
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
                "--expires-in",
                "2s",
                "--title",
                "Short Lived",
            ],
        )
        .json();
    let finished = unix_now();
    let expires_at = published["expiresAt"].as_u64().expect("expiresAt");
    // The server adds two seconds to its own clock, which read between the two
    // timestamps taken here. Every deadline below comes from `expiresAt`.
    assert!(
        (started + 2..=finished + 2).contains(&expires_at),
        "expiresAt {expires_at} is not two seconds after the server's clock \
         (between {started} and {finished})"
    );
    let url = published["url"].as_str().unwrap();
    let path = stack.url_path(url);
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let publication_id = path
        .rsplit_once("-pub_")
        .map(|(_, tail)| format!("pub_{}", tail.trim_end_matches('/')))
        .unwrap();

    // While the deadline has certainly not passed, the link is served and
    // listed with its expiry. A request that finished before `expiresAt` was
    // judged before it, so it must have seen a live link; a scheduling delay
    // that pushes the request past the deadline skips the check instead of
    // failing it. (The 1 h link in the next test makes this assertion
    // unconditionally.)
    let live = stack.public_get(&path);
    if unix_now() < expires_at {
        assert_eq!(live.status, 200);
        assert_eq!(live.body, BODY);
    }
    let listing = stack.cli(OWNER, &["list", "--public"]).json();
    if unix_now() < expires_at {
        assert_eq!(
            listing["artifacts"][0]["expiresAt"], expires_at,
            "{listing}"
        );
        assert_eq!(listing["artifacts"][0]["url"], url);
    }

    // Past the deadline: the uniform 404 for every request shape.
    sleep_until_after(expires_at, Duration::from_millis(300));
    assert_gone(&stack, &path, &publication_id);

    // Nothing was deleted: the artifact is private and fully readable, and the
    // listing no longer offers the expired link.
    let inspected = stack.cli(OWNER, &["inspect", &id]).json();
    assert_eq!(inspected["state"], "active");
    assert_eq!(inspected["accessState"], "private");
    let listing = stack.cli(OWNER, &["list"]).json();
    let entry = &listing["artifacts"][0];
    assert_eq!(entry["accessState"], "private", "{listing}");
    assert!(
        entry.get("url").is_none() && entry.get("expiresAt").is_none(),
        "{entry}"
    );
    let output = stack.scratch("after-expiry");
    stack
        .cli(
            OWNER,
            &["download", &id, "--output", output.to_str().unwrap()],
        )
        .ok();
    assert_eq!(
        std::fs::read(&output).unwrap(),
        BODY,
        "a one-file artifact downloads to a file"
    );

    // An expired link never comes back; publishing again makes a new one
    // that does not expire.
    let renewed = stack.cli(OWNER, &["make-public", &id]).json();
    let new_url = renewed["url"].as_str().unwrap();
    assert_ne!(new_url, url);
    assert!(renewed.get("expiresAt").is_none(), "{renewed}");
    assert_eq!(stack.public_get(&stack.url_path(new_url)).status, 200);
    assert_eq!(stack.public_get(&path).status, 404);
}

#[test]
fn expiry_is_kept_by_updates_and_replaced_by_make_public() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", html("v1").as_slice())]);
    let started = unix_now();
    let published = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--public",
                "--expires-in",
                "1h",
                "--title",
                "Hour",
            ],
        )
        .json();
    let finished = unix_now();
    let id = published["artifactId"].as_str().unwrap().to_owned();
    let url = published["url"].as_str().unwrap().to_owned();
    let expires_at = published["expiresAt"].as_u64().unwrap();
    // The server added one hour to its own clock, which read between the two
    // timestamps taken around the command.
    assert!(
        (started + 3_600..=finished + 3_600).contains(&expires_at),
        "expiresAt {expires_at} is not an hour after the server's clock \
         (between {started} and {finished}): {published}"
    );

    // A new version never changes the link's expiry.
    let bundle = stack.bundle(&[("index.html", html("v2").as_slice())]);
    let updated = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &id,
            ],
        )
        .json();
    assert_eq!(updated["url"], url.as_str());
    let listing = stack.cli(OWNER, &["list", "--public"]).json();
    assert_eq!(
        listing["artifacts"][0]["expiresAt"], expires_at,
        "{listing}"
    );

    // make-public with a new duration replaces the expiry of the same URL.
    let before = unix_now();
    let replaced = stack
        .cli(OWNER, &["make-public", &id, "--expires-in", "2h"])
        .json();
    let after = unix_now();
    assert_eq!(replaced["url"], url.as_str());
    let new_expiry = replaced["expiresAt"].as_u64().unwrap();
    assert!(
        (before + 7_200..=after + 7_200).contains(&new_expiry),
        "expiresAt {new_expiry} is not two hours after the server's clock \
         (between {before} and {after}): {replaced}"
    );
    // Without --expires-in the expiry is unchanged.
    let same = stack.cli(OWNER, &["make-public", &id]).json();
    assert_eq!(same["expiresAt"], new_expiry);
    let live = stack.public_get(&stack.url_path(&url));
    assert_eq!(live.status, 200);
    assert_eq!(live.body, html("v2"));
    let listing = stack.cli(OWNER, &["list", "--public"]).json();
    assert_eq!(listing["artifacts"][0]["url"], url.as_str(), "{listing}");
    assert_eq!(
        listing["artifacts"][0]["expiresAt"], new_expiry,
        "{listing}"
    );
}

#[test]
fn unusable_durations_are_refused_and_create_no_link() {
    let mut stack = Stack::start();
    let bundle = stack.bundle(&[("index.html", html("x").as_slice())]);
    let dir = bundle.to_str().unwrap();

    // Malformed durations fail locally as usage errors (exit 2) before any request.
    for duration in [
        "0s",
        "-5s",
        "1.5h",
        "10",
        "1h30m",
        "5x",
        "",
        " 5s",
        "99999999999999999999s",
    ] {
        let run = stack.cli(
            OWNER,
            &[
                "publish",
                dir,
                "--directory",
                "--public",
                "--expires-in",
                duration,
            ],
        );
        assert_eq!(run.code, 2, "{duration:?}: {}", run.stderr);
    }
    let without_public = stack.cli(
        OWNER,
        &["publish", dir, "--directory", "--expires-in", "1h"],
    );
    without_public.failed(4, "invalid_request");
    assert_eq!(
        stack.cli(OWNER, &["list"]).json()["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Above the server's ceiling the version commits but the link is refused.
    let run = stack.cli(
        OWNER,
        &[
            "publish",
            dir,
            "--directory",
            "--public",
            "--expires-in",
            "5000w",
            "--title",
            "Too long",
        ],
    );
    run.failed(4, "limit_exceeded");
    let listing = stack.cli(OWNER, &["list"]).json();
    let entry = &listing["artifacts"][0];
    assert_eq!(entry["accessState"], "private", "{listing}");
    let id = entry["artifactId"].as_str().unwrap().to_owned();
    stack
        .cli(OWNER, &["make-public", &id, "--expires-in", "5000w"])
        .failed(4, "limit_exceeded");
    assert_eq!(
        stack.cli(OWNER, &["inspect", &id]).json()["accessState"],
        "private"
    );
}
