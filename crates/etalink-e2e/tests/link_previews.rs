//! Link previews end to end: the real server answers unfurl crawlers with Open
//! Graph tags and a generated card, the real CLI reports the image URL, and a
//! browser still gets the uploaded files. No real platform crawler is involved;
//! the crawler is a `User-Agent` header.

use std::time::Duration;

use etalink_e2e::{OWNER, Options, Stack, http, run_server_with_link_preview, sleep_until_after};
use serde_json::Value;
use tempfile::TempDir;

const BOT: &str = "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)";
const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";
const OLD_BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
const PHONE: &str = "Mozilla/5.0 (Linux; Android 11; CUBOT NOTE 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36";
const VARY: &str = "User-Agent, Sec-Fetch-Dest, Sec-Fetch-Mode";
const PAGE: &[u8] = b"<!doctype html><title>Page</title><p>the uploaded entrypoint</p>";
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Preview fetchers and search crawlers: each gets the preview page for any root.
const CRAWLERS: &[&str] = &[
    "Mozilla/5.0 (compatible; Twitterbot/1.0)",
    "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)",
    "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)",
    "WhatsApp/2.23.20 A",
    "TelegramBot (like TwitterBot)",
    "LinkedInBot/1.0 (compatible; Mozilla/5.0)",
    "Mozilla/5.0 (compatible; Mastodon/4.2)",
    "Bluesky Cardyb/1.0",
    "SLACKBOT",
    "Googlebot/2.1",
    "bingbot/2.0",
];

/// Testers and plain HTTP clients: each gets the preview page for a web root.
const TESTERS: &[&str] = &[
    "Iframely/1.3.1 (+https://iframely.com/docs/about)",
    "Mozilla/5.0 (compatible; OpenGraphBot/1.0)",
    "python-requests/2.32.3",
    "Go-http-client/2.0",
    "curl/8.5.0",
    "slack",
    "",
];

/// AI assistants that read a link for a person: each gets the uploaded page.
const READERS: &[&str] = &[
    "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; ChatGPT-User/1.0; +https://openai.com/bot",
    "Claude-User/1.0",
    "Perplexity-User/1.0",
];

// ---------------------------------------------------------------------------
// Fixtures

/// CRC-32 (ISO 3309) of `bytes`.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1_u32, 0_u32);
    for byte in bytes {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut body = kind.to_vec();
    body.extend_from_slice(data);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
}

/// A valid 8-bit grayscale PNG of one shade, written with stored (uncompressed)
/// deflate blocks so the test needs no compression library.
fn png(width: u32, height: u32, shade: u8) -> Vec<u8> {
    let mut raw = Vec::new();
    for _ in 0..height {
        raw.push(0); // filter: none
        raw.extend(std::iter::repeat_n(shade, width as usize));
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (index, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(index + 1 == blocks.len()));
        zlib.extend_from_slice(&(block.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 0, 0, 0, 0]);
    let mut out = PNG_SIGNATURE.to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn on(body: &str) -> Stack {
    Stack::start_with(&Options {
        link_preview: Some(body.to_owned()),
        ..Options::default()
    })
}

// ---------------------------------------------------------------------------
// Helpers

struct Published {
    json: Value,
    /// `/p/{segment}/`
    path: String,
    publication_id: String,
}

fn publish(stack: &mut Stack, files: &[(&str, &[u8])], extra: &[&str]) -> Published {
    let bundle = stack.bundle(files);
    publish_input(stack, bundle.to_str().unwrap(), &["--directory"], extra)
}

/// Publishes one file of `kind` as a public single-file artifact.
fn publish_file(
    stack: &mut Stack,
    name: &str,
    bytes: &[u8],
    kind: &str,
    extra: &[&str],
) -> Published {
    let bundle = stack.bundle(&[(name, bytes)]);
    let input = bundle.join(name);
    let mut selection = vec!["--kind", kind];
    selection.extend_from_slice(extra);
    publish_input(stack, input.to_str().unwrap(), &[], &selection)
}

fn publish_input(stack: &Stack, input: &str, selection: &[&str], extra: &[&str]) -> Published {
    let mut args = vec!["publish", input];
    args.extend_from_slice(selection);
    args.push("--public");
    args.extend_from_slice(extra);
    let json = stack.cli(OWNER, &args).json();
    let path = stack.url_path(json["url"].as_str().expect("url"));
    let publication_id = path[path.rfind("pub_").expect("publication id")..]
        .trim_end_matches('/')
        .to_owned();
    Published {
        json,
        path,
        publication_id,
    }
}

fn bot_get(stack: &Stack, target: &str) -> http::Response {
    stack.public_request("GET", target, &[("User-Agent", BOT)])
}

/// Requires the preview page: `200`, the stub's content type, and an Open Graph
/// image. `what` names the request in a failure message.
fn assert_stub(response: &http::Response, what: &str) {
    assert_eq!(response.status, 200, "{what}");
    assert_eq!(
        response.header("content-type"),
        Some("text/html; charset=utf-8"),
        "{what}"
    );
    assert_ne!(response.body, PAGE, "{what}");
    assert!(
        meta(&String::from_utf8_lossy(&response.body), "og:image").is_some(),
        "{what}"
    );
}

/// The `content` of the first `<meta>` tag with this `property` or `name`.
fn meta(html: &str, key: &str) -> Option<String> {
    for attribute in ["property", "name"] {
        let needle = format!("<meta {attribute}=\"{key}\" content=\"");
        if let Some(start) = html.find(&needle) {
            let rest = &html[start + needle.len()..];
            return Some(rest[..rest.find('"').expect("closing quote")].to_owned());
        }
    }
    None
}

fn vary(response: &http::Response) -> String {
    response
        .header_values("vary")
        .collect::<Vec<_>>()
        .join(", ")
}

fn assert_uniform_404(response: &http::Response, what: &str) {
    assert_eq!(response.status, 404, "{what}");
    assert!(response.header("location").is_none(), "{what}");
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8"),
        "{what}"
    );
    assert_eq!(response.body, b"Not found", "{what}");
}

fn dimensions(png: &[u8]) -> (u32, u32) {
    assert!(png.starts_with(&PNG_SIGNATURE), "not a PNG");
    assert_eq!(&png[12..16], b"IHDR");
    let read = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    (read(16), read(20))
}

fn target_of<'a>(stack: &Stack, url: &'a str) -> &'a str {
    url.strip_prefix(&stack.public_base())
        .unwrap_or_else(|| panic!("{url} is not under the public base"))
}

// ---------------------------------------------------------------------------
// Feature on

#[test]
fn a_crawler_gets_open_graph_tags_and_a_browser_gets_the_upload() {
    let mut stack = on("site_name = \"Example Site\"\ntwitter_site = \"example_1\"");
    let description = "A short summary of the report, shown before anyone opens the link.";
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Quarterly Report", "--description", description],
    );
    let image_url = link.json["previewImageUrl"]
        .as_str()
        .expect("previewImageUrl")
        .to_owned();
    assert_eq!(
        image_url,
        format!("{}/og/{}.png", stack.public_base(), link.publication_id)
    );
    let url = link.json["url"].as_str().unwrap();

    let stub = bot_get(&stack, &link.path);
    assert_eq!(stub.status, 200);
    assert_eq!(
        stub.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        stub.header("x-robots-tag"),
        Some("noindex, nofollow, noarchive")
    );
    assert_eq!(vary(&stub), VARY);
    assert_eq!(
        stub.header("content-security-policy"),
        Some("sandbox allow-downloads; default-src 'none'")
    );
    assert!(stub.header("etag").is_none());
    let html = stub.text().to_owned();
    assert_ne!(stub.body, PAGE);
    assert_eq!(meta(&html, "og:image"), Some(image_url.clone()));
    assert_eq!(meta(&html, "twitter:image"), Some(image_url.clone()));
    assert_eq!(meta(&html, "og:title").as_deref(), Some("Quarterly Report"));
    assert_eq!(
        meta(&html, "twitter:title").as_deref(),
        Some("Quarterly Report")
    );
    assert_eq!(meta(&html, "og:description").as_deref(), Some(description));
    assert_eq!(meta(&html, "og:url").as_deref(), Some(url));
    assert_eq!(meta(&html, "og:type").as_deref(), Some("website"));
    assert_eq!(meta(&html, "og:site_name").as_deref(), Some("Example Site"));
    // The handle is given with one leading `@`.
    assert_eq!(meta(&html, "twitter:site").as_deref(), Some("@example_1"));
    assert_eq!(
        meta(&html, "twitter:card").as_deref(),
        Some("summary_large_image")
    );
    assert_eq!(
        meta(&html, "robots").as_deref(),
        Some("noindex, nofollow, noarchive")
    );
    assert_eq!(meta(&html, "og:image:width").as_deref(), Some("1200"));
    assert_eq!(meta(&html, "og:image:height").as_deref(), Some("630"));
    assert_eq!(meta(&html, "og:image:type").as_deref(), Some("image/png"));
    assert!(html.contains("<title>Quarterly Report</title>"), "{html}");

    // HEAD answers the same headers without a body.
    let head = stack.public_request("HEAD", &link.path, &[("User-Agent", BOT)]);
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(vary(&head), VARY);
    // Conditional and range headers do not change the stub.
    let conditional = stack.public_request(
        "GET",
        &link.path,
        &[
            ("User-Agent", BOT),
            ("If-None-Match", "*"),
            ("Range", "bytes=0-3"),
        ],
    );
    assert_eq!(conditional.status, 200);
    assert_eq!(conditional.body, stub.body);

    // The same URL for a browser: the uploaded entrypoint, now with Vary.
    let page = stack.public_request("GET", &link.path, &[("User-Agent", BROWSER)]);
    assert_eq!(page.status, 200);
    assert_eq!(page.body, PAGE);
    assert_eq!(vary(&page), VARY);
    // No User-Agent is a plain HTTP client, which reads the page for its metadata.
    assert_stub(&stack.public_get(&link.path), "no User-Agent");
    // Only the root answers by crawler.
    let file = stack.public_request(
        "GET",
        &format!("{}index.html", link.path),
        &[("User-Agent", BOT)],
    );
    assert_eq!(file.status, 200);
    assert_eq!(file.body, PAGE);

    // The card.
    let card = stack.public_get(target_of(&stack, &image_url));
    assert_eq!(card.status, 200);
    assert_eq!(card.header("content-type"), Some("image/png"));
    assert_eq!(dimensions(&card.body), (1200, 630));
    assert_eq!(
        card.header("content-length"),
        Some(card.body.len().to_string().as_str())
    );
    assert_eq!(
        card.header("cross-origin-resource-policy"),
        Some("cross-origin")
    );
    assert_eq!(
        card.header("content-security-policy"),
        Some("sandbox; default-src 'none'")
    );
    assert_eq!(
        card.header("x-robots-tag"),
        Some("noindex, nofollow, noarchive")
    );
    let etag = card.header("etag").expect("etag").to_owned();
    let target = target_of(&stack, &image_url).to_owned();
    let revalidated = stack.public_request("GET", &target, &[("If-None-Match", &etag)]);
    assert_eq!(revalidated.status, 304);
    assert!(revalidated.body.is_empty());
    let head = stack.public_request("HEAD", &target, &[]);
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-type"), Some("image/png"));
    // A second request gets the same bytes (cache or re-render alike).
    assert_eq!(stack.public_get(&target).body, card.body);

    // Identifiers are matched as sent: nothing else is a card.
    let id = &link.publication_id;
    for bad in [
        format!("/og/{}.png", "pub_00000000000000000000000000000000"),
        format!("/og/slug-{id}.png"),
        format!("/og/{id}"),
        format!("/og/{id}.PNG"),
        format!("/og/{id}.png/more"),
        format!("/og/%70{}.png", &id[1..]),
        "/og/x.png".to_owned(),
        "/og/".to_owned(),
    ] {
        assert_uniform_404(&stack.public_get(&bad), &bad);
    }
}

#[test]
fn a_custom_preview_image_replaces_the_generated_card() {
    let mut stack = on("");
    let image = png(16, 9, 0x80);
    let link = publish(
        &mut stack,
        &[("index.html", PAGE), ("og.png", &image)],
        &[
            "--title",
            "With Image",
            "--description",
            "Has its own image.",
            "--preview-image",
            "og.png",
        ],
    );
    let expected = format!("{}{}og.png", stack.public_base(), link.path);
    assert_eq!(link.json["previewImageUrl"], expected.as_str());
    let html = bot_get(&stack, &link.path).text().to_owned();
    assert_eq!(meta(&html, "og:image"), Some(expected.clone()));
    assert_eq!(meta(&html, "twitter:image"), Some(expected.clone()));
    assert!(
        meta(&html, "og:image:width").is_none(),
        "the size of the generated card does not describe a custom image: {html}"
    );
    let fetched = stack.public_get(target_of(&stack, &expected));
    assert_eq!(fetched.status, 200);
    assert_eq!(fetched.body, image);
    assert_eq!(fetched.header("content-type"), Some("image/png"));
    // The generated card is still available under its own address.
    let card = stack.public_get(&format!("/og/{}.png", link.publication_id));
    assert_eq!(dimensions(&card.body), (1200, 630));
}

#[test]
fn bad_preview_images_stop_before_any_upload() {
    let mut stack = on("");
    let fake = b"GIF89a not a png";
    let bundle = stack.bundle(&[("index.html", PAGE), ("fake.png", fake)]);
    let input = bundle.to_str().unwrap();
    for (image, why) in [
        ("fake.png", "content is not an image signature"),
        ("index.html", "an HTML file"),
        ("missing.png", "not in the upload"),
        ("../og.png", "not a canonical path"),
    ] {
        let run = stack.cli(
            OWNER,
            &["publish", input, "--directory", "--preview-image", image],
        );
        assert_eq!(run.code, 4, "{why}: {}", run.stderr);
        assert!(
            run.stderr.contains("\"code\":\"invalid_"),
            "{why}: {}",
            run.stderr
        );
    }
    let listing = stack.cli(OWNER, &["list"]).json();
    assert_eq!(
        listing["artifacts"].as_array().unwrap().len(),
        0,
        "{listing}"
    );

    // A description the manifest rules refuse.
    stack
        .cli(
            OWNER,
            &["publish", input, "--directory", "--description", ""],
        )
        .failed(4, "invalid_manifest");
    let long = "x".repeat(301);
    stack
        .cli(
            OWNER,
            &["publish", input, "--directory", "--description", &long],
        )
        .failed(4, "limit_exceeded");
    // The bound counts characters, not bytes: 300 two-byte characters pass.
    let ok = "é".repeat(300);
    stack
        .cli(
            OWNER,
            &["publish", input, "--directory", "--description", &ok],
        )
        .ok();
}

#[test]
fn a_supplied_manifest_cannot_be_combined_with_the_preview_flags() {
    let mut stack = on("");
    let bundle = stack.bundle(&[
        ("index.html", PAGE),
        ("og.png", &png(4, 4, 1)),
        (
            "artifact.json",
            br#"{"schemaVersion":1,"title":"Manifest","kind":"web","entrypoint":"index.html","description":"From the manifest.","previewImage":"og.png"}"#,
        ),
    ]);
    let input = bundle.to_str().unwrap();
    for flag in [["--description", "Other"], ["--preview-image", "og.png"]] {
        let mut args = vec!["publish", input, "--directory"];
        args.extend(flag);
        let run = stack.cli(OWNER, &args);
        run.failed(4, "invalid_request");
        assert!(run.stderr.contains(flag[0]), "{}", run.stderr);
    }
    // The manifest itself carries both members.
    let json = stack
        .cli(OWNER, &["publish", input, "--directory", "--public"])
        .json();
    let path = stack.url_path(json["url"].as_str().unwrap());
    let html = bot_get(&stack, &path).text().to_owned();
    assert_eq!(meta(&html, "og:title").as_deref(), Some("Manifest"));
    assert_eq!(
        meta(&html, "og:description").as_deref(),
        Some("From the manifest.")
    );
    assert_eq!(
        meta(&html, "og:image"),
        Some(format!("{}{path}og.png", stack.public_base()))
    );
}

#[test]
fn a_new_version_updates_the_card_text_and_keeps_the_url() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "First Title", "--description", "First text."],
    );
    let id = link.json["artifactId"].as_str().unwrap().to_owned();
    let before = bot_get(&stack, &link.path).text().to_owned();
    assert_eq!(meta(&before, "og:title").as_deref(), Some("First Title"));
    let first_card = stack.public_get(&format!("/og/{}.png", link.publication_id));

    let bundle = stack.bundle(&[("index.html", b"<!doctype html><p>v2</p>")]);
    let updated = stack
        .cli(
            OWNER,
            &[
                "publish",
                bundle.to_str().unwrap(),
                "--directory",
                "--update",
                &id,
                "--title",
                "Second Title",
                "--description",
                "Second text.",
            ],
        )
        .json();
    assert_eq!(updated["url"], link.json["url"]);
    assert!(
        updated.get("previewImageUrl").is_none(),
        "an update without --public does not report it: {updated}"
    );
    // The link keeps its address (its slug is frozen); the card shows the new
    // title and description of the version served now.
    let after = bot_get(&stack, &link.path).text().to_owned();
    assert_eq!(meta(&after, "og:title").as_deref(), Some("Second Title"));
    assert_eq!(
        meta(&after, "og:description").as_deref(),
        Some("Second text.")
    );
    let second_card = stack.public_get(&format!("/og/{}.png", link.publication_id));
    assert_eq!(second_card.status, 200);
    assert_ne!(second_card.header("etag"), first_card.header("etag"));
    assert_ne!(second_card.body, first_card.body);
    // make-public reports the same image URL the stub names.
    let again = stack.cli(OWNER, &["make-public", &id]).json();
    assert_eq!(again["url"], link.json["url"]);
    assert_eq!(
        meta(&after, "og:image").as_deref(),
        again["previewImageUrl"].as_str()
    );
}

fn assert_gone(stack: &Stack, path: &str, publication_id: &str) {
    for method in ["GET", "HEAD"] {
        let stub = stack.public_request(method, path, &[("User-Agent", BOT)]);
        assert_eq!(stub.status, 404, "{method} stub");
        let card = stack.public_request(method, &format!("/og/{publication_id}.png"), &[]);
        assert_eq!(card.status, 404, "{method} card");
    }
    assert_uniform_404(&bot_get(stack, path), "stub");
    assert_uniform_404(
        &stack.public_get(&format!("/og/{publication_id}.png")),
        "card",
    );
    assert_uniform_404(
        &stack.public_request(
            "GET",
            &format!("/og/{publication_id}.png"),
            &[("User-Agent", BOT), ("If-None-Match", "*")],
        ),
        "conditional card",
    );
}

#[test]
fn a_withdrawn_link_shows_nothing_to_a_crawler() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Withdrawn"],
    );
    let id = link.json["artifactId"].as_str().unwrap().to_owned();
    assert_eq!(bot_get(&stack, &link.path).status, 200);
    assert_eq!(
        stack
            .public_get(&format!("/og/{}.png", link.publication_id))
            .status,
        200
    );
    stack.cli(OWNER, &["make-private", &id]).ok();
    assert_gone(&stack, &link.path, &link.publication_id);
}

#[test]
fn an_expired_link_shows_nothing_to_a_crawler() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Short Lived", "--expires-in", "2s"],
    );
    let expires_at = link.json["expiresAt"].as_u64().expect("expiresAt");
    sleep_until_after(expires_at, Duration::from_millis(300));
    assert_gone(&stack, &link.path, &link.publication_id);
}

#[test]
fn hostile_text_is_escaped_in_the_stub_and_drawn_on_the_card() {
    let mut stack = on("site_name = \"Café <b>\"");
    let title = "\"><script>alert(1)</script> Ünïcödé 日本語 مرحبا 🎉 e\u{301}";
    let description = "<img src=x onerror=alert(1)> & 'quotes' \"too\"";
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", title, "--description", description],
    );
    let stub = bot_get(&stack, &link.path);
    assert_eq!(stub.status, 200);
    let html = stub.text();
    assert!(!html.contains("<script"), "{html}");
    assert!(!html.contains("<img"), "{html}");
    assert!(!html.contains("<b>"), "{html}");
    assert!(html.contains("&quot;&gt;&lt;script&gt;alert(1)"), "{html}");
    assert!(
        html.contains("&lt;img src=x onerror=alert(1)&gt; &amp;"),
        "{html}"
    );
    assert!(html.contains("Ünïcödé 日本語 مرحبا 🎉"), "{html}");
    assert!(html.contains("Café &lt;b&gt;"), "{html}");
    // Ten property tags and eight name tags: the description is set, so its tags
    assert_eq!(html.matches("<meta property=").count(), 10, "{html}");
    assert_eq!(html.matches("<meta name=").count(), 8, "{html}");
    let card = stack.public_get(&format!("/og/{}.png", link.publication_id));
    assert_eq!(card.status, 200);
    assert_eq!(dimensions(&card.body), (1200, 630));
}

#[test]
fn known_crawlers_and_search_bots_receive_the_preview_page() {
    let mut stack = on("");
    let link = publish(&mut stack, &[("index.html", PAGE)], &["--title", "Agents"]);
    for agent in CRAWLERS {
        let response = stack.public_request("GET", &link.path, &[("User-Agent", agent)]);
        assert_stub(&response, agent);
    }
}

/// Requires the file `bytes` with `content_type` for `curl`, `python-requests`,
/// `Go-http-client`, and a request without `User-Agent`.
fn assert_bytes_for_plain_clients(stack: &Stack, path: &str, bytes: &[u8], content_type: &str) {
    for agent in ["curl/8.5.0", "python-requests/2.32.3", "Go-http-client/2.0"] {
        let response = stack.public_request("GET", path, &[("User-Agent", agent)]);
        assert_eq!(response.status, 200, "{agent}");
        assert_eq!(response.body, bytes, "{agent}");
        assert_eq!(
            response.header("content-type"),
            Some(content_type),
            "{agent}"
        );
    }
    let response = stack.public_get(path);
    assert_eq!(response.body, bytes, "no User-Agent");
    assert_eq!(
        response.header("content-type"),
        Some(content_type),
        "no User-Agent"
    );
}

/// Requires the preview page for `TelegramBot`, with the Open Graph title `title`.
fn assert_telegram_preview(stack: &Stack, path: &str, title: &str) {
    let response = stack.public_request(
        "GET",
        path,
        &[("User-Agent", "TelegramBot (like TwitterBot)")],
    );
    assert_stub(&response, "TelegramBot");
    assert_eq!(meta(response.text(), "og:title").as_deref(), Some(title));
}

// ---------------------------------------------------------------------------
// Who gets the preview page

#[test]
fn a_browser_with_fetch_metadata_gets_the_uploaded_page() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Browsers"],
    );
    let page = stack.public_request(
        "GET",
        &link.path,
        &[("User-Agent", BROWSER), ("Sec-Fetch-Mode", "navigate")],
    );
    assert_eq!(page.status, 200);
    assert_eq!(page.body, PAGE);
    assert_eq!(vary(&page), VARY);
    // A phone whose model name holds "bot" is still a browser.
    let phone = stack.public_request(
        "GET",
        &link.path,
        &[("User-Agent", PHONE), ("Sec-Fetch-Mode", "navigate")],
    );
    assert_eq!(phone.body, PAGE);
}

#[test]
fn a_browser_user_agent_without_fetch_metadata_gets_the_uploaded_page() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Old Browsers"],
    );
    for agent in [BROWSER, OLD_BROWSER] {
        let response = stack.public_request("GET", &link.path, &[("User-Agent", agent)]);
        assert_eq!(response.body, PAGE, "{agent}");
    }
}

#[test]
fn a_preview_fetcher_name_with_fetch_destination_gets_the_uploaded_page() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Destinations"],
    );
    for headers in [
        [
            ("User-Agent", "TelegramBot (like TwitterBot)"),
            ("Sec-Fetch-Dest", "document"),
        ],
        [
            ("User-Agent", "Slackbot-LinkExpanding 1.0"),
            ("Sec-Fetch-Mode", "navigate"),
        ],
    ] {
        let response = stack.public_request("GET", &link.path, &headers);
        assert_eq!(response.body, PAGE, "{headers:?}");
    }
}

#[test]
fn a_script_that_claims_to_be_a_browser_gets_the_preview_page_for_a_web_page() {
    let mut stack = on("");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Scripted"],
    );
    // The request of a server-side `fetch` behind a link preview tester: a
    // Chrome `User-Agent` with `Sec-Fetch-Mode: cors`.
    let chrome = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
                  Gecko) Chrome/144.0.0.0 Safari/537.36";
    let scripted = stack.public_request(
        "GET",
        &link.path,
        &[
            ("User-Agent", chrome),
            ("Accept", "*/*"),
            ("Accept-Language", "*"),
            ("Sec-Fetch-Mode", "cors"),
        ],
    );
    assert_stub(&scripted, "a scripted fetch");
    assert_eq!(
        meta(scripted.text(), "og:title").as_deref(),
        Some("Scripted")
    );
    // A person who opens the same address with the same browser string.
    let visit = stack.public_request(
        "GET",
        &link.path,
        &[
            ("User-Agent", chrome),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Dest", "document"),
        ],
    );
    assert_eq!(visit.body, PAGE);
    // And an old browser that sends no fetch metadata.
    let old = stack.public_request("GET", &link.path, &[("User-Agent", chrome)]);
    assert_eq!(old.body, PAGE);
}

#[test]
fn testers_and_plain_clients_get_the_preview_page_for_a_web_page() {
    let mut stack = on("");
    let link = publish(&mut stack, &[("index.html", PAGE)], &["--title", "Testers"]);
    for agent in TESTERS {
        let response = stack.public_request("GET", &link.path, &[("User-Agent", agent)]);
        assert_stub(&response, agent);
    }
    assert_stub(&stack.public_get(&link.path), "no User-Agent");
}

#[test]
fn a_media_publication_serves_its_bytes_to_plain_clients_and_its_preview_to_telegram() {
    let mut stack = on("");
    let image = png(4, 4, 7);
    let link = publish_file(
        &mut stack,
        "picture.png",
        &image,
        "media",
        &["--title", "Picture"],
    );
    assert_bytes_for_plain_clients(&stack, &link.path, &image, "image/png");
    assert_telegram_preview(&stack, &link.path, "Picture");
}

#[test]
fn a_file_publication_serves_its_bytes_to_plain_clients_and_its_preview_to_telegram() {
    let mut stack = on("");
    let bytes: &[u8] = b"\x00\x01\x02binary";
    let link = publish_file(&mut stack, "blob.bin", bytes, "file", &["--title", "Blob"]);
    assert_bytes_for_plain_clients(&stack, &link.path, bytes, "application/octet-stream");
    assert_telegram_preview(&stack, &link.path, "Blob");
}

#[test]
fn ai_assistants_that_read_a_link_for_a_person_get_the_uploaded_page() {
    let mut stack = on("");
    let link = publish(&mut stack, &[("index.html", PAGE)], &["--title", "Readers"]);
    for agent in READERS {
        let response = stack.public_request("GET", &link.path, &[("User-Agent", agent)]);
        assert_eq!(response.body, PAGE, "{agent}");
    }
}

// ---------------------------------------------------------------------------
// Preview page tags and card

#[test]
fn the_preview_page_names_every_tag_of_the_specification() {
    let mut stack = on("site_name = \"Example Site\"\nbackground_color = \"#1A2B3C\"");
    let description = "A short summary of the report, shown before anyone opens the link.";
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Quarterly Report", "--description", description],
    );
    let url = link.json["url"].as_str().unwrap().to_owned();
    let image = link.json["previewImageUrl"].as_str().unwrap().to_owned();
    let artifact = format!("{url}index.html");

    let stub = bot_get(&stack, &link.path);
    assert_stub(&stub, "Slackbot");
    assert_eq!(vary(&stub), VARY);
    let html = stub.text().to_owned();
    assert!(html.contains("<title>Quarterly Report</title>"), "{html}");
    assert_eq!(meta(&html, "description").as_deref(), Some(description));
    assert!(
        html.contains(&format!("<link rel=\"canonical\" href=\"{url}\">")),
        "{html}"
    );
    assert_eq!(
        meta(&html, "robots").as_deref(),
        Some("noindex, nofollow, noarchive")
    );
    assert_eq!(meta(&html, "theme-color").as_deref(), Some("#1a2b3c"));
    assert_eq!(meta(&html, "og:type").as_deref(), Some("website"));
    assert_eq!(meta(&html, "og:title").as_deref(), Some("Quarterly Report"));
    assert_eq!(meta(&html, "og:description").as_deref(), Some(description));
    assert_eq!(meta(&html, "og:url").as_deref(), Some(url.as_str()));
    assert_eq!(meta(&html, "og:site_name").as_deref(), Some("Example Site"));
    assert_eq!(meta(&html, "og:image").as_deref(), Some(image.as_str()));
    assert_eq!(meta(&html, "og:image:width").as_deref(), Some("1200"));
    assert_eq!(meta(&html, "og:image:height").as_deref(), Some("630"));
    assert_eq!(meta(&html, "og:image:type").as_deref(), Some("image/png"));
    assert_eq!(
        meta(&html, "og:image:alt").as_deref(),
        Some("Quarterly Report")
    );
    assert_eq!(
        meta(&html, "twitter:card").as_deref(),
        Some("summary_large_image")
    );
    assert_eq!(
        meta(&html, "twitter:title").as_deref(),
        Some("Quarterly Report")
    );
    assert_eq!(
        meta(&html, "twitter:description").as_deref(),
        Some(description)
    );
    assert_eq!(
        meta(&html, "twitter:image").as_deref(),
        Some(image.as_str())
    );
    assert_eq!(
        meta(&html, "twitter:image:alt").as_deref(),
        Some("Quarterly Report")
    );
    assert!(html.contains("<h1>Quarterly Report</h1>"), "{html}");
    assert!(html.contains(&format!("<p>{description}</p>")), "{html}");
    assert!(
        html.contains(&format!("<p><a href=\"{artifact}\">{artifact}</a></p>")),
        "{html}"
    );

    // The link names the entrypoint file, which answers the uploaded bytes.
    let entry = stack.public_request(
        "GET",
        &format!("{}index.html", link.path),
        &[("User-Agent", "curl/8.5.0")],
    );
    assert_eq!(entry.body, PAGE);
}

#[test]
fn the_generated_card_is_a_1200_by_630_png_under_300_kilobytes() {
    let mut stack = on("");
    let description = (1..=40)
        .map(|number| format!("word{number}"))
        .collect::<Vec<_>>()
        .join(" ");
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &[
            "--title",
            "Quarterly Report 2026: Operations, Finance, and Risk Review",
            "--description",
            description.as_str(),
        ],
    );
    let stub = bot_get(&stack, &link.path);
    let image = meta(stub.text(), "og:image").expect("og:image");
    let card = stack.public_get(target_of(&stack, &image));
    assert_eq!(card.status, 200);
    assert_eq!(card.header("content-type"), Some("image/png"));
    assert_eq!(dimensions(&card.body), (1200, 630));
    assert!(
        card.body.len() < 300_000,
        "the card is {} bytes",
        card.body.len()
    );
}

// ---------------------------------------------------------------------------
// Template and configuration

#[test]
fn a_valid_template_is_used_and_bad_ones_stop_the_server() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        format!("template = {:?}", path.display().to_string())
    };
    let good = write("good.png", &png(1200, 630, 0x30));
    let small = write("small.png", &png(100, 100, 0x30));
    let text = write("text.png", b"this is not a PNG file");
    let font_text = write("text.ttf", b"this is not a font file").replace("template", "title_font");

    // A valid template and type scale: the server keeps running and serves
    // 1200x630 cards.
    let mut stack = on(&format!(
        "{good}\nbackground_color = \"#ff0000\"\ntext_left = 79\ntext_top = 165\n\
         text_width = 520\ndraw_site_name = false\ntitle_line_height = 122\n\
         title_tracking = -2\ndescription_size = 26\ndescription_lines = 3\n\
         description_line_height = 150\ndescription_gap = 20\n\
         title_sizes = [{{ size = 88, lines = 1 }}, {{ size = 44, lines = 4 }}]"
    ));
    let link = publish(
        &mut stack,
        &[("index.html", PAGE)],
        &["--title", "Templated"],
    );
    let card = stack.public_get(&format!("/og/{}.png", link.publication_id));
    assert_eq!(card.status, 200);
    assert_eq!(dimensions(&card.body), (1200, 630));
    drop(stack);
    assert!(
        run_server_with_link_preview(&good, Duration::from_millis(1500)).is_none(),
        "a valid template must not stop the server"
    );

    for (body, expected) in [
        (small.as_str(), "exactly 1200x630 pixels"),
        (text.as_str(), "not a valid PNG"),
        (
            "template = \"/nonexistent/card.png\"",
            "cannot read the link-preview template",
        ),
        ("bogus_key = 1", "bogus_key"),
        ("title_color = \"white\"", "public.link_preview.title_color"),
        (
            "background_color = \"#12345\"",
            "public.link_preview.background_color",
        ),
        ("site_name = \"\"", "public.link_preview.site_name"),
        (
            "twitter_site = \"not a handle\"",
            "public.link_preview.twitter_site",
        ),
        ("text_left = 1001", "public.link_preview.text_left"),
        ("text_top = 342", "public.link_preview.text_top"),
        ("title_sizes = []", "public.link_preview.title_sizes"),
        (
            "title_sizes = [{ size = 300, lines = 1 }]",
            "public.link_preview.title_sizes size",
        ),
        (
            "description_lines = 0",
            "public.link_preview.description_lines",
        ),
        (
            "title_font = \"/nonexistent/title.ttf\"",
            "cannot read the link-preview font",
        ),
        (font_text.as_str(), "the link-preview font"),
        ("text_width = 100", "public.link_preview.text_width"),
    ] {
        let run = run_server_with_link_preview(body, Duration::from_secs(10))
            .unwrap_or_else(|| panic!("the server kept running with {body:?}"));
        assert_ne!(run.code, 0, "{body}");
        let stderr = strip_colors(&run.stderr);
        assert!(
            stderr.contains(expected),
            "{body}: wanted {expected:?} in {stderr}"
        );
        assert!(!stderr.contains("listener started"), "{body}: {stderr}");
    }
}

fn strip_colors(text: &str) -> String {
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

// ---------------------------------------------------------------------------
// Feature off

#[test]
fn without_the_table_nothing_changes() {
    let mut stack = Stack::start();
    let image = png(4, 4, 7);
    let link = publish(
        &mut stack,
        &[("index.html", PAGE), ("og.png", &image)],
        &["--title", "Plain", "--description", "Stored, not shown."],
    );
    assert!(link.json.get("previewImageUrl").is_none(), "{}", link.json);
    let again = stack
        .cli(
            OWNER,
            &["make-public", link.json["artifactId"].as_str().unwrap()],
        )
        .json();
    assert!(again.get("previewImageUrl").is_none(), "{again}");

    let bot = bot_get(&stack, &link.path);
    assert_eq!(bot.status, 200);
    assert_eq!(bot.body, PAGE);
    assert!(bot.header("vary").is_none(), "{:?}", bot.header("vary"));
    assert!(bot.header("etag").is_some());
    let browser = stack.public_request("GET", &link.path, &[("User-Agent", BROWSER)]);
    assert_eq!(browser.body, PAGE);
    assert!(browser.header("vary").is_none());
    assert_uniform_404(
        &stack.public_get(&format!("/og/{}.png", link.publication_id)),
        "card",
    );
    assert_uniform_404(
        &bot_get(&stack, &format!("/og/{}.png", link.publication_id)),
        "card for a crawler",
    );
}

#[test]
fn without_the_table_every_client_gets_the_upload_and_no_response_has_vary() {
    let mut stack = Stack::start();
    let link = publish(&mut stack, &[("index.html", PAGE)], &["--title", "Plain"]);
    for agent in CRAWLERS
        .iter()
        .chain(TESTERS)
        .chain(READERS)
        .chain(&[BROWSER])
        .copied()
    {
        let response = stack.public_request("GET", &link.path, &[("User-Agent", agent)]);
        assert_eq!(response.body, PAGE, "{agent}");
        assert!(response.header("vary").is_none(), "{agent}");
    }
    let plain = stack.public_get(&link.path);
    assert_eq!(plain.body, PAGE, "no User-Agent");
    assert!(plain.header("vary").is_none(), "no User-Agent");
}

// ---------------------------------------------------------------------------
// Methods

#[test]
fn other_methods_on_og_get_the_uniform_404_with_the_feature_on_and_off() {
    for enabled in [true, false] {
        let mut stack = if enabled { on("") } else { Stack::start() };
        let link = publish(&mut stack, &[("index.html", PAGE)], &["--title", "Methods"]);
        let valid = format!("/og/{}.png", link.publication_id);
        for target in ["/og/x", valid.as_str()] {
            for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
                let response = stack.public_request(method, target, &[]);
                assert_uniform_404(&response, &format!("{method} (feature on: {enabled})"));
                assert!(response.header("allow").is_none(), "{method}");
            }
        }
        // The read methods still behave as before.
        let head = stack.public_request("HEAD", &valid, &[]);
        assert_eq!(head.status, if enabled { 200 } else { 404 });
    }
}
