//! Link previews: the `[public.link_preview]` configuration, the stub served to
//! unfurl crawlers, and the generated card.

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};

use etalink_core::{ErrorCode, Scope};
use etalink_server::card::{CardFont, CardStyle, Rgb, TitleSize};
use etalink_server::settings::{self, LinkPreviewSection};
use support::{DATA_JSON, INDEX_HTML, PNG, PUBLIC_BASE, TestCredential, TestResponse, TestServer};

const OWNER_SCOPES: &[Scope] = &[
    Scope::Upload,
    Scope::ReadPrivate,
    Scope::Delete,
    Scope::PublishPublic,
];

const BOT: &str = "Mozilla/5.0 (compatible; Twitterbot/1.0)";
const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64) Firefox/130.0";
const CHROME: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
const ANDROID: &str = "Mozilla/5.0 (Linux; Android 11; CUBOT NOTE 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Mobile Safari/537.36";
const TELEGRAM: &str = "TelegramBot (like TwitterBot)";
const IFRAMELY: &str = "Iframely/1.3.1 (+https://iframely.com/docs/about)";
const CHATGPT: &str = "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; ChatGPT-User/1.0; +https://openai.com/bot";
/// The `Vary` value of a publication root that answers by client.
const VARY: &str = "User-Agent, Sec-Fetch-Dest, Sec-Fetch-Mode";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00";

// ---------------------------------------------------------------- configuration

fn section(toml: &str) -> Result<LinkPreviewSection, etalink_core::Error> {
    let file = settings::parse(&format!(
        "[public]\nbind = \"127.0.0.1:8788\"\nbase_url = \"https://share.example.com\"\n\
         [public.link_preview]\n{toml}"
    ))?;
    Ok(file
        .public
        .unwrap()
        .link_preview
        .expect("a link_preview table"))
}

fn resolved(toml: &str) -> Result<CardStyle, etalink_core::Error> {
    section(toml)?.resolve()
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![40_u8; (width * height * 3) as usize])
            .unwrap();
        writer.finish().unwrap();
    }
    out
}

fn write_template(directory: &std::path::Path, name: &str, bytes: &[u8]) -> String {
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    // TOML literal string: no escapes to worry about.
    format!("template = '{}'\n", path.display())
}

#[test]
fn without_the_table_the_feature_is_off() {
    let file = settings::parse(
        "[public]\nbind = \"127.0.0.1:8788\"\nbase_url = \"https://share.example.com\"\n",
    )
    .unwrap();
    assert!(file.public.unwrap().link_preview.is_none());
    assert!(settings::parse("").unwrap().public.is_none());
}

#[test]
fn an_empty_table_turns_it_on_with_the_default_look() {
    assert_eq!(resolved("").unwrap(), CardStyle::default());
}

#[test]
fn a_valid_table_resolves() {
    let directory = tempfile::tempdir().unwrap();
    let template = write_template(directory.path(), "card.png", &png_bytes(1200, 630));
    let style = resolved(&format!(
        "{template}title_color = \"#FFEEDD\"\ndescription_color = \"#000000\"\n\
         background_color = \"#0a0b0c\"\nsite_name = \"Example\"\n"
    ))
    .unwrap();
    assert_eq!(style.title_color.0, [0xff, 0xee, 0xdd]);
    assert_eq!(style.description_color.0, [0, 0, 0]);
    assert_eq!(style.background_color.0, [10, 11, 12]);
    assert_eq!(style.site_name.as_deref(), Some("Example"));
    assert!(style.template.is_some());
}

#[test]
fn the_text_box_resolves_with_defaults() {
    let default = resolved("").unwrap();
    assert_eq!(
        (default.text_left, default.text_top, default.text_width),
        (80, 80, 1040)
    );
    assert!(default.draw_site_name);

    let style =
        resolved("text_left = 79\ntext_top = 165\ntext_width = 520\ndraw_site_name = false\n")
            .unwrap();
    assert_eq!(
        (style.text_left, style.text_top, style.text_width),
        (79, 165, 520)
    );
    assert!(!style.draw_site_name);

    // Without a width the box ends 80 pixels from the right edge, and is never
    // narrower than the minimum.
    assert_eq!(resolved("text_left = 0\n").unwrap().text_width, 1120);
    assert_eq!(resolved("text_left = 500\n").unwrap().text_width, 620);
    assert_eq!(resolved("text_left = 1000\n").unwrap().text_width, 200);
    // The widest box reaches the right edge.
    assert_eq!(
        resolved("text_left = 0\ntext_width = 1200\n")
            .unwrap()
            .text_width,
        1200
    );
    // The default type scale draws at most 289 pixels of text.
    assert!(resolved("text_top = 0\n").is_ok());
    assert!(resolved("text_top = 341\n").is_ok());
}

const SCALE: &str = "title_sizes = [{ size = 88, lines = 1 }, { size = 44, lines = 4 }]\n\
     title_line_height = 122\ntitle_tracking = -2\ndescription_size = 26\n\
     description_lines = 3\ndescription_line_height = 150\ndescription_gap = 20\n\
     site_name_size = 30\n";

#[test]
fn the_type_scale_resolves_with_defaults() {
    let default = resolved("").unwrap();
    assert_eq!(default.title_sizes, [TitleSize { size: 56, lines: 3 }]);
    assert_eq!(
        (default.title_line_height, default.title_tracking),
        (120, 0)
    );
    assert_eq!(
        (
            default.description_size,
            default.description_lines,
            default.description_line_height,
            default.description_gap,
            default.site_name_size,
        ),
        (28, 2, 130, 16, 24)
    );
    assert_eq!(default.title_font, CardFont::bold());
    assert_eq!(default.description_font, CardFont::regular());

    let style = resolved(SCALE).unwrap();
    assert_eq!(
        style.title_sizes,
        [
            TitleSize { size: 88, lines: 1 },
            TitleSize { size: 44, lines: 4 }
        ]
    );
    assert_eq!((style.title_line_height, style.title_tracking), (122, -2));
    assert_eq!(
        (
            style.description_size,
            style.description_lines,
            style.description_line_height,
            style.description_gap,
            style.site_name_size,
        ),
        (26, 3, 150, 20, 30)
    );
    assert_eq!(style.tallest_text(), 4 * 54 + 20 + 3 * 39);

    // The same sizes as an array of tables.
    let tables = resolved(
        "[[public.link_preview.title_sizes]]\nsize = 88\nlines = 1\n\
         [[public.link_preview.title_sizes]]\nsize = 44\nlines = 4\n",
    )
    .unwrap();
    assert_eq!(tables.title_sizes, style.title_sizes);

    // The bounds themselves are valid.
    for good in [
        "title_sizes = [{ size = 8, lines = 1 }]\n",
        "title_sizes = [{ size = 200, lines = 1 }]\n",
        "title_sizes = [{ size = 8, lines = 8 }]\n",
        "title_line_height = 80\n",
        "title_line_height = 300\ntext_top = 0\n",
        "title_tracking = -20\n",
        "title_tracking = 20\n",
        "description_size = 8\n",
        "description_size = 200\ndescription_lines = 1\ntext_top = 0\n",
        "description_lines = 8\ntext_top = 0\n",
        "description_line_height = 80\n",
        "description_line_height = 300\ntext_top = 0\n",
        "description_gap = 0\n",
        "description_gap = 200\n",
        "site_name_size = 8\n",
        "site_name_size = 200\n",
    ] {
        assert!(resolved(good).is_ok(), "{good}");
    }
    let eight = format!(
        "title_sizes = [{}]\n",
        ["{ size = 20, lines = 1 }"; 8].join(", ")
    );
    assert_eq!(resolved(&eight).unwrap().title_sizes.len(), 8);
}

#[test]
fn a_type_scale_outside_its_bounds_is_refused() {
    let nine = format!(
        "title_sizes = [{}]\n",
        ["{ size = 20, lines = 1 }"; 9].join(", ")
    );
    for (bad, key) in [
        ("title_sizes = []\n", "public.link_preview.title_sizes"),
        (nine.as_str(), "public.link_preview.title_sizes"),
        (
            "title_sizes = [{ size = 7, lines = 1 }]\n",
            "public.link_preview.title_sizes size",
        ),
        (
            "title_sizes = [{ size = 56, lines = 1 }, { size = 201, lines = 1 }]\n",
            "public.link_preview.title_sizes size",
        ),
        (
            "title_sizes = [{ size = 56, lines = 0 }]\n",
            "public.link_preview.title_sizes lines",
        ),
        (
            "title_sizes = [{ size = 56, lines = 9 }]\n",
            "public.link_preview.title_sizes lines",
        ),
        (
            "title_line_height = 79\n",
            "public.link_preview.title_line_height",
        ),
        (
            "title_line_height = 301\n",
            "public.link_preview.title_line_height",
        ),
        (
            "title_tracking = -21\n",
            "public.link_preview.title_tracking",
        ),
        (
            "title_tracking = 21\n",
            "public.link_preview.title_tracking",
        ),
        (
            "description_size = 7\n",
            "public.link_preview.description_size",
        ),
        (
            "description_size = 201\n",
            "public.link_preview.description_size",
        ),
        (
            "description_lines = 0\n",
            "public.link_preview.description_lines",
        ),
        (
            "description_lines = 9\n",
            "public.link_preview.description_lines",
        ),
        (
            "description_line_height = 79\n",
            "public.link_preview.description_line_height",
        ),
        (
            "description_line_height = 301\n",
            "public.link_preview.description_line_height",
        ),
        (
            "description_gap = 201\n",
            "public.link_preview.description_gap",
        ),
        ("site_name_size = 7\n", "public.link_preview.site_name_size"),
        (
            "site_name_size = 201\n",
            "public.link_preview.site_name_size",
        ),
        // The fullest card must end inside the card.
        ("text_top = 342\n", "public.link_preview.text_top"),
        (
            "title_sizes = [{ size = 100, lines = 6 }]\n",
            "public.link_preview.text_top",
        ),
        (
            "description_size = 100\ndescription_lines = 4\n",
            "public.link_preview.text_top",
        ),
        ("text_top = 4294967295\n", "public.link_preview.text_top"),
    ] {
        let error = resolved(bad).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unavailable, "{bad}");
        assert!(error.to_string().contains(key), "{bad}: {error}");
    }
    // Wrong shapes and types: the file does not parse.
    for bad in [
        "title_sizes = 56\n",
        "title_sizes = [56]\n",
        "title_sizes = [{ size = 56 }]\n",
        "title_sizes = [{ lines = 2 }]\n",
        "title_sizes = [{ size = 56, lines = 2, weight = 800 }]\n",
        "title_sizes = [{ size = 56.5, lines = 2 }]\n",
        "title_sizes = [{ size = -56, lines = 2 }]\n",
        "title_line_height = 1.2\n",
        "title_tracking = -1.5\n",
        "title_tracking = 2147483648\n",
        "description_size = \"big\"\n",
        "description_lines = -1\n",
        "description_gap = nan\n",
        "site_name_size = inf\n",
    ] {
        assert!(resolved(bad).is_err(), "{bad}");
    }
}

#[test]
fn fonts_are_read_and_checked_at_startup() {
    const REGULAR: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");
    const BOLD: &[u8] = include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf");
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let write = |key: &str, name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        format!("{key} = '{}'\n", path.display())
    };

    // Each key takes its own file: here the two embedded faces, swapped.
    let style = resolved(&format!(
        "{}{}",
        write("title_font", "title.ttf", REGULAR),
        write("description_font", "text.ttf", BOLD)
    ))
    .unwrap();
    assert_eq!(style.title_font, CardFont::regular());
    assert_eq!(style.description_font, CardFont::bold());
    assert_ne!(style, CardStyle::default());

    for key in ["title_font", "description_font"] {
        let missing = format!("{key} = '{}'\n", dir.join("none.ttf").display());
        let error = resolved(&missing).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unavailable);
        assert!(
            error
                .to_string()
                .contains("cannot read the link-preview font"),
            "{error}"
        );

        let folder = format!("{key} = '{}'\n", dir.display());
        let error = resolved(&folder).unwrap_err();
        assert!(
            error.to_string().contains("is not a regular file"),
            "{error}"
        );

        for (name, bytes) in [
            ("empty.ttf", &b""[..]),
            ("text.ttf", &b"hunter2 hunter2"[..]),
            ("png.ttf", &png_bytes(1200, 630)[..]),
            ("zeros.ttf", &[0_u8; 4096][..]),
        ] {
            let error = resolved(&write(key, name, bytes)).unwrap_err();
            let text = error.to_string();
            assert!(text.contains("the link-preview font"), "{name}: {text}");
            // Errors name the path, never the content.
            assert!(!text.contains("hunter2"), "{text}");
        }

        // Over 32 MiB, even though the leading bytes are a valid font.
        let mut big = REGULAR.to_vec();
        big.resize(32 * 1024 * 1024 + 1, 0);
        let error = resolved(&write(key, "big.ttf", &big)).unwrap_err();
        assert!(error.to_string().contains("is larger than"), "{error}");
    }

    // Another error is reported without reading a font file.
    let error = resolved(&format!(
        "title_font = '{}'\ndescription_size = 7\n",
        dir.join("none.ttf").display()
    ))
    .unwrap_err();
    assert!(error.to_string().contains("description_size"), "{error}");
}

#[test]
fn a_text_box_outside_the_card_is_refused() {
    for (bad, key) in [
        ("text_left = 1001\n", "public.link_preview.text_left"),
        ("text_left = 4294967295\n", "public.link_preview.text_left"),
        ("text_width = 199\n", "public.link_preview.text_width"),
        ("text_width = 0\n", "public.link_preview.text_width"),
        ("text_width = 1121\n", "public.link_preview.text_width"),
        (
            "text_left = 700\ntext_width = 501\n",
            "public.link_preview.text_width",
        ),
    ] {
        let error = resolved(bad).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unavailable, "{bad}");
        assert!(error.to_string().contains(key), "{bad}: {error}");
    }
    // Not an unsigned integer, or not a boolean: the file does not parse.
    for bad in [
        "text_left = -1\n",
        "text_top = 1.5\n",
        "text_width = \"wide\"\n",
        "text_left = 4294967296\n",
        "draw_site_name = \"no\"\n",
        "draw_site_name = 0\n",
    ] {
        assert!(resolved(bad).is_err(), "{bad}");
    }
}

#[test]
fn unknown_keys_and_a_missing_public_viewer_are_refused() {
    let error = settings::parse(
        "[public]\nbind = \"127.0.0.1:8788\"\nbase_url = \"https://share.example.com\"\n\
         [public.link_preview]\ncolour = \"#ffffff\"\n",
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Unavailable);
    // The table lives under [public]: without a viewer there is nothing to
    // attach it to.
    for text in [
        "[public.link_preview]\nsite_name = \"x\"\n",
        "[public]\n[public.link_preview]\n",
        "[link_preview]\nsite_name = \"x\"\n",
    ] {
        assert!(settings::parse(text).is_err(), "{text}");
    }
}

#[test]
fn bad_colours_are_refused() {
    for key in ["title_color", "description_color", "background_color"] {
        for bad in [
            "fff", "#fff", "#ffff", "#fffffff", "#gggggg", "red", "", "ffffff",
        ] {
            let error = resolved(&format!("{key} = \"{bad}\"\n")).unwrap_err();
            assert_eq!(error.code(), ErrorCode::Unavailable, "{key} {bad}");
        }
    }
}

#[test]
fn the_x_account_is_a_handle_kept_with_one_at_sign() {
    assert_eq!(resolved("").unwrap().twitter_site, None);
    for (given, kept) in [
        ("example", "@example"),
        ("@example", "@example"),
        ("0xAbc_9", "@0xAbc_9"),
        ("a", "@a"),
        ("@fifteen_chars_x", "@fifteen_chars_x"),
    ] {
        let style = resolved(&format!("twitter_site = \"{given}\"\n")).unwrap();
        assert_eq!(style.twitter_site.as_deref(), Some(kept), "{given}");
    }
    for bad in [
        "",
        "@",
        "@@example",
        "two words",
        "sixteen_chars_xx",
        "@sixteen_chars_xx",
        "dash-ed",
        "dot.ted",
        "n\u{e4}me",
        "https://x.com/example",
        "<script>",
        "a\"b",
    ] {
        let toml = format!("twitter_site = {}\n", support::json_text(bad));
        let error = resolved(&toml).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unavailable, "{bad:?}");
        assert!(
            error
                .to_string()
                .contains("public.link_preview.twitter_site"),
            "{bad:?}: {error}"
        );
    }
    // Not a string: the file does not parse.
    assert!(resolved("twitter_site = 5\n").is_err());
}

#[tokio::test]
async fn the_preview_page_names_the_x_account_when_configured() {
    let server = TestServer::with_link_preview(CardStyle {
        twitter_site: Some("@example".to_owned()),
        ..CardStyle::default()
    })
    .await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let v = version(&server, &owner, "k1", "Page", None, None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let page = get_as(&server, &link.path, Some(BOT)).await;
    assert_eq!(meta(&page.text(), "twitter:site"), Some("@example"));

    // Without the setting the tag is absent.
    let (plain, owner) = on_server().await;
    let v = version(&plain, &owner, "k1", "Page", None, None, None).await;
    let link = publish_version_link(&plain, &owner, &v).await;
    let page = get_as(&plain, &link.path, Some(BOT)).await;
    assert_eq!(meta(&page.text(), "twitter:site"), None);
}

#[test]
fn site_names_are_bounded_and_printable() {
    assert!(resolved(&format!("site_name = \"{}\"\n", "n".repeat(60))).is_ok());
    assert!(resolved(&format!("site_name = \"{}\"\n", "é".repeat(60))).is_ok());
    for bad in [
        String::new(),
        "n".repeat(61),
        "é".repeat(61),
        "a\nb".to_owned(),
        "a\tb".to_owned(),
        "a\u{7f}b".to_owned(),
        "a\u{0}b".to_owned(),
    ] {
        let toml = format!("site_name = {}\n", support::json_text(&bad));
        assert!(resolved(&toml).is_err(), "{bad:?}");
    }
}

#[test]
fn templates_are_checked_at_startup() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();

    let missing = format!("template = '{}'\n", dir.join("none.png").display());
    assert!(resolved(&missing).is_err());

    let folder = format!("template = '{}'\n", dir.display());
    assert!(resolved(&folder).is_err());

    assert!(resolved(&write_template(dir, "text.png", b"not a png")).is_err());
    assert!(resolved(&write_template(dir, "wrong.png", &png_bytes(1200, 631))).is_err());
    assert!(resolved(&write_template(dir, "small.png", &png_bytes(10, 10))).is_err());

    let good = png_bytes(1200, 630);
    assert!(resolved(&write_template(dir, "cut.png", &good[..good.len() / 2])).is_err());

    // Over 8 MiB, even though the leading bytes are a valid PNG.
    let mut big = good.clone();
    big.resize(8 * 1024 * 1024 + 1, 0);
    assert!(resolved(&write_template(dir, "big.png", &big)).is_err());
    // Exactly 8 MiB of valid PNG plus trailing zeros is read, then judged as a PNG.
    let mut exact = good.clone();
    exact.resize(8 * 1024 * 1024, 0);
    let _ = resolved(&write_template(dir, "exact.png", &exact));

    // A symlink to a folder is not a regular file either.
    std::os::unix::fs::symlink(dir, dir.join("link")).unwrap();
    assert!(resolved(&format!("template = '{}'\n", dir.join("link").display())).is_err());

    // Errors name the path, never the content.
    let error = resolved(&write_template(dir, "secretish.png", b"hunter2 hunter2")).unwrap_err();
    assert!(!error.to_string().contains("hunter2"));
    assert!(resolved(&write_template(dir, "ok.png", &good)).is_ok());
}

#[test]
fn link_previews_need_a_public_listener() {
    use etalink_server::ServerConfig;
    let config = ServerConfig {
        bind_addr: "127.0.0.1:8787".parse().unwrap(),
        allowed_authorities: Vec::new(),
        public: None,
        link_preview: Some(CardStyle::default()),
        presentation_profiles: Vec::new(),
        view_counts: None,
        limits: etalink_core::Limits::conservative_defaults(),
        metadata_path: "/tmp/metadata.sqlite".into(),
        storage_root: "/tmp/storage".into(),
        storage: etalink_server::StorageBackend::Filesystem,
    };
    assert_eq!(
        config.validate().unwrap_err().code(),
        ErrorCode::Unavailable
    );
}

// ---------------------------------------------------------------------- routes

async fn upload(
    server: &TestServer,
    credential: &TestCredential,
    key: &str,
    manifest: &str,
    artifact_id: Option<&str>,
    files: &[(&str, &[u8])],
) -> String {
    let artifact = artifact_id
        .map(|id| format!(r#""artifactId":"{id}","#))
        .unwrap_or_default();
    let declared: Vec<String> = files
        .iter()
        .map(|(path, bytes)| {
            format!(
                r#"{{"path":{},"sizeBytes":{}}}"#,
                support::json_text(path),
                bytes.len()
            )
        })
        .collect();
    let body = format!(
        r#"{{{artifact}"manifest":{manifest},"files":[{}]}}"#,
        declared.join(",")
    );
    let created = server.create_upload(credential, key, &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let json = created.json();
    let upload_id = json["uploadId"].as_str().unwrap().to_owned();
    for (index, (_, bytes)) in files.iter().enumerate() {
        let file_id = json["files"][index]["fileId"].as_str().unwrap();
        let stored = server
            .put_file(credential, &upload_id, file_id, bytes)
            .await;
        assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    }
    let finalized = server.finalize(credential, &upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    json["versionId"].as_str().unwrap().to_owned()
}

fn manifest(title: &str, description: Option<&str>, image: Option<&str>) -> String {
    let mut text = format!(
        r#"{{"schemaVersion":1,"title":{},"kind":"web","entrypoint":"index.html""#,
        support::json_text(title)
    );
    if let Some(description) = description {
        text.push_str(&format!(
            r#","description":{}"#,
            support::json_text(description)
        ));
    }
    if let Some(image) = image {
        text.push_str(&format!(r#","previewImage":{}"#, support::json_text(image)));
    }
    text.push('}');
    text
}

/// One version of a new (or existing) artifact; returns its version id.
async fn version(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    title: &str,
    description: Option<&str>,
    image: Option<(&str, &[u8])>,
    artifact_id: Option<&str>,
) -> String {
    let manifest = manifest(title, description, image.map(|(path, _)| path));
    let mut files: Vec<(&str, &[u8])> = vec![("index.html", INDEX_HTML)];
    if let Some((path, bytes)) = image {
        files.push((path, bytes));
    }
    upload(server, owner, key, &manifest, artifact_id, &files).await
}

struct Link {
    /// `/p/{segment}/`
    path: String,
    /// `pub_…`
    id: String,
    /// The publication response body.
    json: serde_json::Value,
}

async fn publish_version_link(
    server: &TestServer,
    owner: &TestCredential,
    version_id: &str,
) -> Link {
    link_from(
        server
            .request(
                Method::POST,
                &format!("/v1/versions/{version_id}/publication"),
                Some(owner),
                &[],
                Body::empty(),
            )
            .await,
    )
}

fn link_from(response: TestResponse) -> Link {
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let json = response.json();
    let path = json["url"]
        .as_str()
        .unwrap()
        .strip_prefix(PUBLIC_BASE)
        .unwrap()
        .to_owned();
    Link {
        path,
        id: json["publicationId"].as_str().unwrap().to_owned(),
        json,
    }
}

async fn get_as(server: &TestServer, uri: &str, agent: Option<&str>) -> TestResponse {
    match agent {
        Some(agent) => server.get_public(uri, &[("user-agent", agent)]).await,
        None => server.get_public(uri, &[]).await,
    }
}

async fn on_server() -> (TestServer, TestCredential) {
    let server = TestServer::with_link_preview(CardStyle {
        site_name: Some("Example Site".to_owned()),
        ..CardStyle::default()
    })
    .await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    (server, owner)
}

fn meta<'a>(html: &'a str, key: &str) -> Option<&'a str> {
    for attribute in ["property", "name"] {
        let marker = format!("<meta {attribute}=\"{key}\" content=\"");
        if let Some(start) = html.find(&marker) {
            let rest = &html[start + marker.len()..];
            return rest.split('"').next();
        }
    }
    None
}

/// Whether a publication root answered with the preview page.
fn is_preview_page(response: &TestResponse) -> bool {
    response.text().contains("property=\"og:title\"")
}

#[tokio::test]
async fn a_crawler_gets_the_stub_with_every_tag() {
    let (server, owner) = on_server().await;
    let v = version(
        &server,
        &owner,
        "k1",
        "Quarterly Report",
        Some("The numbers"),
        None,
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;

    let response = get_as(&server, &link.path, Some(BOT)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header("content-type"),
        "text/html; charset=utf-8"
    );
    // `allow-downloads`: a person who follows the body link to an attachment
    // must get the download.
    assert_eq!(
        response.required_header("content-security-policy"),
        "sandbox allow-downloads; default-src 'none'"
    );
    assert_eq!(response.required_header("vary"), VARY);
    assert_eq!(
        response.required_header("x-robots-tag"),
        "noindex, nofollow, noarchive"
    );
    assert_eq!(response.required_header("cache-control"), "no-cache");
    assert_eq!(
        response.required_header("x-content-type-options"),
        "nosniff"
    );
    assert_eq!(response.required_header("referrer-policy"), "no-referrer");
    assert!(response.header("etag").is_none());
    assert_eq!(
        response.required_header("content-length"),
        response.body.len().to_string()
    );

    let html = response.text();
    let image = format!("{PUBLIC_BASE}/og/{}.png", link.id);
    assert!(html.contains("<title>Quarterly Report</title>"), "{html}");
    assert_eq!(meta(&html, "og:title"), Some("Quarterly Report"));
    assert_eq!(meta(&html, "twitter:title"), Some("Quarterly Report"));
    assert_eq!(meta(&html, "og:description"), Some("The numbers"));
    assert_eq!(meta(&html, "og:type"), Some("website"));
    assert_eq!(meta(&html, "og:site_name"), Some("Example Site"));
    assert_eq!(meta(&html, "twitter:card"), Some("summary_large_image"));
    assert_eq!(
        meta(&html, "og:url"),
        Some(format!("{PUBLIC_BASE}{}", link.path).as_str())
    );
    assert_eq!(meta(&html, "og:image"), Some(image.as_str()));
    assert_eq!(meta(&html, "twitter:image"), Some(image.as_str()));
    assert_eq!(meta(&html, "og:image:width"), Some("1200"));
    assert_eq!(meta(&html, "og:image:height"), Some("630"));
    assert_eq!(meta(&html, "og:image:type"), Some("image/png"));
    assert_eq!(meta(&html, "robots"), Some("noindex, nofollow, noarchive"));
}

#[tokio::test]
async fn a_version_without_a_description_has_no_description_lines() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Plain", None, None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert!(!html.contains("name=\"description\""), "{html}");
    assert!(!html.contains("og:description"), "{html}");
    assert!(!html.contains("twitter:description"), "{html}");
    // The only paragraph is the link to the artifact.
    assert!(
        html.lines()
            .all(|line| !line.starts_with("<p>") || line.starts_with("<p><a href=")),
        "{html}"
    );
}

#[tokio::test]
async fn browsers_get_the_artifact_and_missing_agents_get_the_page_with_vary() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Page", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let response = get_as(&server, &link.path, Some(BROWSER)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), INDEX_HTML);
    assert_eq!(response.required_header("vary"), VARY);
    assert!(response.header("etag").is_some());
    assert!(
        response
            .header("content-security-policy")
            .unwrap()
            .contains("allow-scripts")
    );
    for agent in [None, Some(""), Some("Googlebot/2.1")] {
        let response = get_as(&server, &link.path, agent).await;
        assert_eq!(response.status, StatusCode::OK, "{agent:?}");
        assert!(is_preview_page(&response), "{agent:?}");
        assert_eq!(response.required_header("vary"), VARY, "{agent:?}");
    }
}

#[tokio::test]
async fn head_matches_get_without_a_body() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Head", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    for uri in [link.path.clone(), format!("/og/{}.png", link.id)] {
        let get = get_as(&server, &uri, Some(BOT)).await;
        let request = server.build(
            Method::HEAD,
            &uri,
            None,
            &[("user-agent", BOT)],
            Body::empty(),
        );
        let head = server.send_public(request).await;
        assert_eq!(head.status, get.status, "{uri}");
        assert!(head.body.is_empty(), "{uri}");
        let mut expected: Vec<_> = get.headers.iter().collect();
        let mut actual: Vec<_> = head.headers.iter().collect();
        expected.sort_by_key(|(name, _)| name.as_str());
        actual.sort_by_key(|(name, _)| name.as_str());
        assert_eq!(actual, expected, "{uri}");
    }
}

#[tokio::test]
async fn a_crawler_ignores_conditional_and_range_headers() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Cond", None, None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    // The preview page has no entity tag, so the artifact supplies one.
    let page = get_as(&server, &link.path, Some(BROWSER)).await;
    let etag = page.required_header("etag");
    for extra in [
        ("if-none-match", etag.as_str()),
        ("if-none-match", "*"),
        ("range", "bytes=0-3"),
    ] {
        let response = server
            .get_public(&link.path, &[("user-agent", BOT), extra])
            .await;
        assert_eq!(response.status, StatusCode::OK, "{extra:?}");
        assert!(response.text().contains("og:title"));
    }
}

#[tokio::test]
async fn a_crawler_on_another_segment_is_redirected_as_before() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Redirect", None, None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    for uri in [
        format!("/p/{}/", link.id),
        format!("/p/{}", link.id),
        format!("/p/other-{}/", link.id),
    ] {
        let response = get_as(&server, &uri, Some(BOT)).await;
        assert_eq!(response.status, StatusCode::PERMANENT_REDIRECT, "{uri}");
        assert_eq!(response.required_header("location"), link.path, "{uri}");
        assert!(response.header("vary").is_none(), "{uri}");
    }
    // Files are not crawled: a bot asking for a file gets the file.
    let file = get_as(&server, &format!("{}index.html", link.path), Some(BOT)).await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.body.as_ref(), INDEX_HTML);
    assert!(file.header("vary").is_none());
}

#[tokio::test]
async fn hostile_text_is_escaped_in_the_stub() {
    let (server, owner) = on_server().await;
    let title = "\"><script>alert('t')</script>&";
    let description = "\"><img src=x onerror=alert(1)> '&'";
    let v = version(&server, &owner, "k1", title, Some(description), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert!(!html.contains("<script>"), "{html}");
    assert!(!html.contains("<img"), "{html}");
    assert!(
        html.contains("&quot;&gt;&lt;script&gt;alert(&#39;t&#39;)&lt;/script&gt;&amp;"),
        "{html}"
    );
    assert!(
        html.contains("&quot;&gt;&lt;img src=x onerror=alert(1)&gt; &#39;&amp;&#39;"),
        "{html}"
    );
}

#[tokio::test]
async fn a_png_preview_image_is_named_by_its_file_url() {
    let (server, owner) = on_server().await;
    let v = version(
        &server,
        &owner,
        "k1",
        "With Image",
        Some("d"),
        Some(("img/my-card.png", PNG)),
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;
    let expected = format!("{PUBLIC_BASE}{}img/my-card.png", link.path);
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert_eq!(meta(&html, "og:image"), Some(expected.as_str()));
    assert_eq!(meta(&html, "twitter:image"), Some(expected.as_str()));
    assert!(!html.contains("og:image:width"), "{html}");
    assert!(!html.contains("og:image:height"), "{html}");
    assert!(!html.contains("og:image:type"), "{html}");
    assert_eq!(link.json["previewImageUrl"], expected);
    // The file URL is the ordinary file route.
    let file = get_as(&server, expected.strip_prefix(PUBLIC_BASE).unwrap(), None).await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.required_header("content-type"), "image/png");
}

#[tokio::test]
async fn a_jpeg_preview_image_is_accepted() {
    let (server, owner) = on_server().await;
    let v = version(
        &server,
        &owner,
        "k1",
        "Jpeg",
        None,
        Some(("photo.jpg", JPEG)),
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;
    let expected = format!("{PUBLIC_BASE}{}photo.jpg", link.path);
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert_eq!(meta(&html, "og:image"), Some(expected.as_str()));
    assert_eq!(link.json["previewImageUrl"], expected);
}

#[tokio::test]
async fn the_artifact_link_follows_the_newest_version() {
    let (server, owner) = on_server().await;
    let first = version(
        &server,
        &owner,
        "k1",
        "First Title",
        Some("first text"),
        None,
        None,
    )
    .await;
    let versions = server.get("/v1/artifacts", Some(&owner)).await.json();
    let artifact_id = versions["artifacts"][0]["artifactId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = first;
    let link = link_from(
        server
            .request(
                Method::POST,
                &format!("/v1/artifacts/{artifact_id}/publication"),
                Some(&owner),
                &[],
                Body::empty(),
            )
            .await,
    );
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert_eq!(meta(&html, "og:title"), Some("First Title"));
    assert_eq!(meta(&html, "og:description"), Some("first text"));
    let generated = format!("{PUBLIC_BASE}/og/{}.png", link.id);
    assert_eq!(meta(&html, "og:image"), Some(generated.as_str()));
    let first_card = get_as(&server, &format!("/og/{}.png", link.id), None).await;

    version(
        &server,
        &owner,
        "k2",
        "Second Title",
        Some("second text"),
        Some(("cover.png", PNG)),
        Some(&artifact_id),
    )
    .await;
    // The URL does not change; the title and the image do.
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert_eq!(meta(&html, "og:title"), Some("Second Title"));
    assert_eq!(meta(&html, "og:description"), Some("second text"));
    let custom = format!("{PUBLIC_BASE}{}cover.png", link.path);
    assert_eq!(meta(&html, "og:image"), Some(custom.as_str()));
    // The same link, asked for again through the private API, names the same image.
    let again = link_from(
        server
            .request(
                Method::POST,
                &format!("/v1/artifacts/{artifact_id}/publication"),
                Some(&owner),
                &[],
                Body::empty(),
            )
            .await,
    );
    assert_eq!(again.json["previewImageUrl"], custom);
    // The generated card follows the newest text too.
    let second_card = get_as(&server, &format!("/og/{}.png", link.id), None).await;
    assert_ne!(
        first_card.required_header("etag"),
        second_card.required_header("etag")
    );
}

#[tokio::test]
async fn the_generated_card_is_a_cacheable_png() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Card", Some("Text"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let uri = format!("/og/{}.png", link.id);
    // No User-Agent rule applies to the image route.
    for agent in [None, Some(BOT), Some(BROWSER)] {
        let response = get_as(&server, &uri, agent).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.required_header("content-type"), "image/png");
        assert_eq!(
            response.required_header("content-length"),
            response.body.len().to_string()
        );
        assert_eq!(&response.body[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&response.body[12..16], b"IHDR");
        assert_eq!(
            u32::from_be_bytes(response.body[16..20].try_into().unwrap()),
            1200
        );
        assert_eq!(
            u32::from_be_bytes(response.body[20..24].try_into().unwrap()),
            630
        );
        assert_eq!(
            response.required_header("cross-origin-resource-policy"),
            "cross-origin"
        );
        assert_eq!(
            response.required_header("content-security-policy"),
            "sandbox; default-src 'none'"
        );
        assert_eq!(
            response.required_header("x-robots-tag"),
            "noindex, nofollow, noarchive"
        );
        assert_eq!(
            response.required_header("x-content-type-options"),
            "nosniff"
        );
    }
    let first = get_as(&server, &uri, None).await;
    let etag = first.required_header("etag");
    assert_eq!(get_as(&server, &uri, None).await.body, first.body);

    for matching in [
        etag.clone(),
        format!("W/{etag}"),
        "*".to_owned(),
        format!("\"x\", {etag}"),
    ] {
        let response = server
            .get_public(&uri, &[("if-none-match", &matching)])
            .await;
        assert_eq!(response.status, StatusCode::NOT_MODIFIED, "{matching}");
        assert!(response.body.is_empty());
        assert_eq!(response.required_header("etag"), etag);
    }
    let other = server
        .get_public(&uri, &[("if-none-match", "\"nope\"")])
        .await;
    assert_eq!(other.status, StatusCode::OK);
}

#[tokio::test]
async fn malformed_card_paths_are_not_found() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Paths", None, None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let id = &link.id;
    assert_eq!(
        get_as(&server, &format!("/og/{id}.png"), None).await.status,
        StatusCode::OK
    );
    for uri in [
        format!("/og/{id}.png/extra"),
        format!("/og/{id}.png/"),
        format!("/og/paths-{id}.png"),
        format!("/og/{id}.PNG"),
        format!("/og/{id}"),
        format!("/og/{id}.jpg"),
        format!("/og/{id}.png.png"),
        format!("/og/{id}%2epng"),
        format!("/og/{id}.%70ng"),
        format!("/og/%70ub_{}.png", &id[4..]),
        format!("/og/{}.png", id.to_uppercase()),
        format!("/og//{id}.png"),
        format!("/og/../og/{id}.png"),
        "/og/".to_owned(),
        "/og".to_owned(),
        "/og/.png".to_owned(),
        "/og/pub_00000000000000000000000000000000.png".to_owned(),
        format!("/og/pub_{}.png", "0".repeat(31)),
        format!("/og/pub_{}.png", "0".repeat(33)),
    ] {
        let response = get_as(&server, &uri, Some(BOT)).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.text(), "Not found", "{uri}");
        assert!(response.header("location").is_none(), "{uri}");
        assert!(response.header("etag").is_none(), "{uri}");
    }
}

#[tokio::test]
async fn ended_links_are_uniformly_not_found_for_the_stub_and_the_card() {
    let (server, owner) = on_server().await;

    // Withdrawn.
    let v = version(&server, &owner, "k1", "Withdrawn", Some("d"), None, None).await;
    let withdrawn = publish_version_link(&server, &owner, &v).await;
    // Expiring.
    let v = version(&server, &owner, "k2", "Expiring", Some("d"), None, None).await;
    let expiring = link_from(
        server
            .request(
                Method::POST,
                &format!("/v1/versions/{v}/publication"),
                Some(&owner),
                &[("content-type", "application/json")],
                Body::from(r#"{"expiresInSeconds":60}"#),
            )
            .await,
    );
    // Tombstoned.
    let v = version(&server, &owner, "k3", "Tombstoned", Some("d"), None, None).await;
    let tombstoned = publish_version_link(&server, &owner, &v).await;
    // Scheduled for deletion.
    let v = version(&server, &owner, "k4", "Scheduled", Some("d"), None, None).await;
    let scheduled = publish_version_link(&server, &owner, &v).await;

    // Everything is served first.
    for link in [&withdrawn, &expiring, &tombstoned, &scheduled] {
        assert_eq!(
            get_as(&server, &link.path, Some(BOT)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            get_as(&server, &format!("/og/{}.png", link.id), None)
                .await
                .status,
            StatusCode::OK
        );
    }

    let artifact_of = |title: &str| {
        let title = title.to_owned();
        let server = &server;
        let owner = &owner;
        async move {
            let listing = server.get("/v1/artifacts", Some(owner)).await.json();
            listing["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["title"] == title.as_str())
                .map(|entry| entry["artifactId"].as_str().unwrap().to_owned())
                .expect("the artifact is listed")
        }
    };

    let v_withdrawn = withdrawn.json["versionId"].as_str().unwrap();
    let response = server
        .delete(
            &format!("/v1/versions/{v_withdrawn}/publication"),
            Some(&owner),
        )
        .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);

    let tombstoned_artifact = artifact_of("Tombstoned").await;
    let response = server
        .delete(
            &format!("/v1/artifacts/{tombstoned_artifact}"),
            Some(&owner),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());

    let scheduled_artifact = artifact_of("Scheduled").await;
    let response = server
        .request(
            Method::PUT,
            &format!("/v1/artifacts/{scheduled_artifact}/retention"),
            Some(&owner),
            &[("content-type", "application/json")],
            Body::from(r#"{"deleteInSeconds":60}"#),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());

    server.clock.advance(60);

    for link in [&withdrawn, &expiring, &tombstoned, &scheduled] {
        let card = format!("/og/{}.png", link.id);
        for (uri, agent) in [
            (link.path.as_str(), Some(BOT)),
            (link.path.as_str(), None),
            (card.as_str(), Some(BOT)),
            (card.as_str(), None),
        ] {
            let response = get_as(&server, uri, agent).await;
            assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(response.text(), "Not found");
            assert_eq!(
                response.required_header("content-type"),
                "text/plain; charset=utf-8"
            );
            assert!(response.header("etag").is_none());
            assert!(response.header("location").is_none());
            assert!(response.header("vary").is_none());
            // HEAD and conditional requests say no more.
            let request = server.build(
                Method::HEAD,
                uri,
                None,
                &[("user-agent", BOT)],
                Body::empty(),
            );
            assert_eq!(
                server.send_public(request).await.status,
                StatusCode::NOT_FOUND
            );
        }
        let conditional = server.get_public(&card, &[("if-none-match", "*")]).await;
        assert_eq!(conditional.status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn private_responses_name_the_same_image_as_the_stub() {
    let (server, owner) = on_server().await;
    let plain = version(&server, &owner, "k1", "Plain Card", None, None, None).await;
    let custom = version(
        &server,
        &owner,
        "k2",
        "Custom Card",
        None,
        Some(("c.png", PNG)),
        None,
    )
    .await;
    for v in [plain, custom] {
        let link = publish_version_link(&server, &owner, &v).await;
        let html = get_as(&server, &link.path, Some(BOT)).await.text();
        let stub_image = meta(&html, "og:image").unwrap();
        assert_eq!(link.json["previewImageUrl"], stub_image);
        // Asking again returns the same.
        let again = publish_version_link(&server, &owner, &v).await;
        assert_eq!(again.json["previewImageUrl"], stub_image);
    }
}

#[tokio::test]
async fn hostile_titles_render_cards() {
    let (server, owner) = on_server().await;
    let long = "w".repeat(180);
    let titles = [
        "x",
        long.as_str(),
        "\"><script>",
        "\u{202e}\u{05d0}\u{05d1}",
        "e\u{0301}\u{0301}",
        "\u{1f600}\u{1f468}\u{200d}\u{1f469}",
        "a\u{200b}b",
    ];
    for (index, title) in titles.iter().enumerate() {
        let v = version(
            &server,
            &owner,
            &format!("k{index}"),
            title,
            Some(title),
            None,
            None,
        )
        .await;
        let link = publish_version_link(&server, &owner, &v).await;
        let response = get_as(&server, &format!("/og/{}.png", link.id), None).await;
        assert_eq!(response.status, StatusCode::OK, "{title:?}");
        assert_eq!(&response.body[..4], b"\x89PNG");
    }
}

// ------------------------------------------------------------- request rules

#[tokio::test]
async fn the_rule_table_sends_each_request_to_the_preview_page_or_the_artifact() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Table", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    // Each row: the request headers, and whether the root answers the preview page.
    let rows: &[(&[(&str, &str)], bool)] = &[
        // A browser navigation: rule 1 wins over every word in the User-Agent.
        (
            &[("user-agent", BROWSER), ("sec-fetch-mode", "navigate")],
            false,
        ),
        (
            &[("user-agent", TELEGRAM), ("sec-fetch-dest", "document")],
            false,
        ),
        // Fetch metadata that is not a navigation does not make a browser.
        (&[("user-agent", TELEGRAM), ("sec-fetch-dest", "")], true),
        // A script that fetches the page while it claims to be Chrome: the
        // headers of a server-side `fetch`.
        (&[("user-agent", CHROME), ("sec-fetch-mode", "cors")], true),
        (
            &[
                ("user-agent", CHROME),
                ("sec-fetch-mode", "no-cors"),
                ("sec-fetch-dest", "empty"),
            ],
            true,
        ),
        // The same string in a frame is a person again.
        (
            &[("user-agent", CHROME), ("sec-fetch-dest", "iframe")],
            false,
        ),
        (
            &[("user-agent", ANDROID), ("sec-fetch-mode", "navigate")],
            false,
        ),
        // An old browser without Sec-Fetch headers: rule 4 never applies to `Mozilla/`.
        (&[("user-agent", CHROME)], false),
        (&[("user-agent", BROWSER)], false),
        // A reader that opens the link for a person: rule 2b.
        (&[("user-agent", CHATGPT)], false),
        (&[("user-agent", "Claude-User/1.0")], false),
        (&[("user-agent", "Perplexity-User/1.0")], false),
        // A known preview fetcher: rule 2.
        (&[("user-agent", TELEGRAM)], true),
        (&[("user-agent", IFRAMELY)], true),
        // A generic automation word: rule 3.
        (
            &[("user-agent", "Mozilla/5.0 (compatible; OpenGraphBot/1.0)")],
            true,
        ),
        (&[("user-agent", "Googlebot/2.1")], true),
        (&[("user-agent", "bingbot/2.0")], true),
        // A plain HTTP client reading the page: rule 4.
        (&[("user-agent", "curl/8.5.0")], true),
        (&[("user-agent", "python-requests/2.32.3")], true),
        (&[("user-agent", "Go-http-client/2.0")], true),
        (&[("user-agent", "axios/1.7.7")], true),
        (&[("user-agent", "node")], true),
        (&[("user-agent", "")], true),
        (&[], true),
    ];
    for (headers, preview) in rows {
        let response = server.get_public(&link.path, headers).await;
        assert_eq!(response.status, StatusCode::OK, "{headers:?}");
        assert_eq!(response.required_header("vary"), VARY, "{headers:?}");
        if *preview {
            assert!(is_preview_page(&response), "{headers:?}");
        } else {
            assert_eq!(response.body.as_ref(), INDEX_HTML, "{headers:?}");
        }
    }
}

#[tokio::test]
async fn a_navigation_gets_the_artifact_even_when_the_agent_names_a_bot() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Navigation", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    for agent in [
        BOT,
        TELEGRAM,
        "Googlebot/2.1",
        "Mozilla/5.0 (compatible; OpenGraphBot/1.0)",
        "curl/8.5.0",
    ] {
        for headers in [
            [("user-agent", agent), ("sec-fetch-mode", "navigate")],
            [("user-agent", agent), ("sec-fetch-dest", "document")],
        ] {
            let response = server.get_public(&link.path, &headers).await;
            assert_eq!(response.status, StatusCode::OK, "{headers:?}");
            assert_eq!(response.body.as_ref(), INDEX_HTML, "{headers:?}");
        }
    }
}

#[tokio::test]
async fn the_reader_fetchers_get_the_artifact_on_an_html_root() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Reader", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    // Matching ignores case, so an upper-case spelling is still a reader.
    for agent in [CHATGPT, "Claude-User/1.0", "PERPLEXITY-USER/1.0"] {
        let response = get_as(&server, &link.path, Some(agent)).await;
        assert_eq!(response.status, StatusCode::OK, "{agent}");
        assert_eq!(response.body.as_ref(), INDEX_HTML, "{agent}");
    }
}

#[tokio::test]
async fn plain_clients_get_the_bytes_of_media_and_files_not_the_preview_page() {
    let (server, owner) = on_server().await;
    let media = server
        .publish(&owner, "media", &["pixel.png"], &[("pixel.png", PNG)])
        .await;
    let file = server.publish_file(&owner, "data.json", DATA_JSON).await;
    // A file artifact is always stored as opaque bytes, whatever its content.
    for (published, bytes, content_type) in [
        (&media, PNG, "image/png"),
        (&file, DATA_JSON, "application/octet-stream"),
    ] {
        let link = publish_version_link(&server, &owner, &published.version_id).await;
        for agent in [Some("curl/8.5.0"), Some("python-requests/2.32.3"), None] {
            let response = get_as(&server, &link.path, agent).await;
            assert_eq!(response.status, StatusCode::OK, "{agent:?}");
            assert_eq!(response.body.as_ref(), bytes, "{agent:?}");
            assert_eq!(
                response.required_header("content-type"),
                content_type,
                "{agent:?}"
            );
        }
        // A known preview fetcher still gets the preview page.
        let preview = get_as(&server, &link.path, Some(BOT)).await;
        assert!(is_preview_page(&preview), "{}", link.path);
    }
}

#[tokio::test]
async fn a_scripted_fetch_gets_the_bytes_of_media_and_files() {
    let (server, owner) = on_server().await;
    let media = server
        .publish(&owner, "media", &["pixel.png"], &[("pixel.png", PNG)])
        .await;
    let file = server.publish_file(&owner, "data.json", DATA_JSON).await;
    for (published, bytes) in [(&media, PNG), (&file, DATA_JSON)] {
        let link = publish_version_link(&server, &owner, &published.version_id).await;
        // An image element, a media element, and a script that downloads.
        for headers in [
            [("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")],
            [("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "video")],
            [("sec-fetch-mode", "cors"), ("sec-fetch-dest", "empty")],
        ] {
            let mut request = vec![("user-agent", CHROME)];
            request.extend(headers);
            let response = server.get_public(&link.path, &request).await;
            assert_eq!(response.status, StatusCode::OK, "{headers:?}");
            assert_eq!(response.body.as_ref(), bytes, "{headers:?}");
        }
    }
}

#[tokio::test]
async fn the_preview_page_of_a_generated_index_links_to_every_file() {
    let (server, owner) = on_server().await;
    // Two opaque files and no `index.html`: the root is the generated index.
    let bundle = server
        .publish(
            &owner,
            "file",
            &["a.txt", "notes/b.txt"],
            &[("a.txt", b"first"), ("notes/b.txt", b"second")],
        )
        .await;
    let link = publish_version_link(&server, &owner, &bundle.version_id).await;
    let base = format!("{PUBLIC_BASE}{}", link.path);

    // A browser gets the index, with or without fetch metadata.
    let index = get_as(&server, &link.path, Some(BROWSER)).await;
    assert!(!is_preview_page(&index));
    assert!(index.text().contains("a.txt"));

    // A text browser that sends no fetch metadata and no `Mozilla/` gets the
    // preview page (rule 4). It must still find both files there.
    for agent in [Some("w3m/0.5.3"), Some(BOT), None] {
        let page = get_as(&server, &link.path, agent).await;
        assert!(is_preview_page(&page), "{agent:?}");
        let text = page.text();
        for path in ["a.txt", "notes/b.txt"] {
            let url = format!("{base}{path}");
            assert!(
                text.contains(&format!("<p><a href=\"{url}\">{url}</a></p>")),
                "{agent:?}: {text}"
            );
        }
        assert_eq!(text.matches("<a ").count(), 2, "{agent:?}");
    }

    // Each link answers its file to the same client, never the preview page.
    for (path, bytes) in [("a.txt", &b"first"[..]), ("notes/b.txt", b"second")] {
        let file = get_as(&server, &format!("{}{path}", link.path), Some("w3m/0.5.3")).await;
        assert_eq!(file.status, StatusCode::OK, "{path}");
        assert_eq!(file.body.as_ref(), bytes, "{path}");
    }
}

#[tokio::test]
async fn a_browser_like_agent_with_a_generic_word_and_no_crawler_mark_gets_the_artifact() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Page", Some("About"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    // An old browser on a phone whose model name holds `bot`: no fetch
    // metadata, so only the `User-Agent` speaks.
    let phone = "Mozilla/5.0 (Linux; Android 8.1.0; CUBOT POWER) AppleWebKit/537.36 (KHTML, \
                 like Gecko) Chrome/70.0 Mobile Safari/537.36";
    let response = get_as(&server, &link.path, Some(phone)).await;
    assert!(!is_preview_page(&response));
    assert_eq!(response.body.as_ref(), INDEX_HTML);
    // The same word with a crawler mark is a crawler.
    let crawler = get_as(
        &server,
        &link.path,
        Some("Mozilla/5.0 (compatible; OpenGraphBot/1.0)"),
    )
    .await;
    assert!(is_preview_page(&crawler));
    // Skype and Teams send no mark; the list names them.
    let skype = get_as(
        &server,
        &link.path,
        Some("Mozilla/5.0 (Windows NT 6.1; WOW64) SkypeUriPreview Preview/0.5"),
    )
    .await;
    assert!(is_preview_page(&skype));
}

#[tokio::test]
async fn the_preview_page_carries_every_tag_with_its_exact_value() {
    let server = TestServer::with_link_preview(CardStyle {
        site_name: Some("Example Site".to_owned()),
        background_color: Rgb([0xab, 0xcd, 0xef]),
        ..CardStyle::default()
    })
    .await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let v = version(
        &server,
        &owner,
        "k1",
        "Quarterly Report",
        Some("The numbers"),
        None,
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;
    let response = get_as(&server, &link.path, Some(BOT)).await;
    assert_eq!(response.status, StatusCode::OK);

    let url = format!("{PUBLIC_BASE}{}", link.path);
    let image = format!("{PUBLIC_BASE}/og/{}.png", link.id);
    let artifact = format!("{url}index.html");
    let expected = vec![
        "<!doctype html>".to_owned(),
        "<html lang=\"en\"><head><meta charset=\"utf-8\">".to_owned(),
        "<title>Quarterly Report</title>".to_owned(),
        "<meta name=\"description\" content=\"The numbers\">".to_owned(),
        format!("<link rel=\"canonical\" href=\"{url}\">"),
        "<meta name=\"robots\" content=\"noindex, nofollow, noarchive\">".to_owned(),
        "<meta name=\"theme-color\" content=\"#abcdef\">".to_owned(),
        "<meta property=\"og:type\" content=\"website\">".to_owned(),
        "<meta property=\"og:title\" content=\"Quarterly Report\">".to_owned(),
        "<meta property=\"og:description\" content=\"The numbers\">".to_owned(),
        format!("<meta property=\"og:url\" content=\"{url}\">"),
        "<meta property=\"og:site_name\" content=\"Example Site\">".to_owned(),
        format!("<meta property=\"og:image\" content=\"{image}\">"),
        "<meta property=\"og:image:width\" content=\"1200\">".to_owned(),
        "<meta property=\"og:image:height\" content=\"630\">".to_owned(),
        "<meta property=\"og:image:type\" content=\"image/png\">".to_owned(),
        "<meta property=\"og:image:alt\" content=\"Quarterly Report\">".to_owned(),
        "<meta name=\"twitter:card\" content=\"summary_large_image\">".to_owned(),
        "<meta name=\"twitter:title\" content=\"Quarterly Report\">".to_owned(),
        "<meta name=\"twitter:description\" content=\"The numbers\">".to_owned(),
        format!("<meta name=\"twitter:image\" content=\"{image}\">"),
        "<meta name=\"twitter:image:alt\" content=\"Quarterly Report\">".to_owned(),
        "</head><body>".to_owned(),
        "<h1>Quarterly Report</h1>".to_owned(),
        "<p>The numbers</p>".to_owned(),
        format!("<p><a href=\"{artifact}\">{artifact}</a></p>"),
        "</body></html>".to_owned(),
    ];
    let html = response.text();
    let lines: Vec<String> = html.lines().map(str::to_owned).collect();
    assert_eq!(lines, expected, "{html}");
}

#[tokio::test]
async fn the_body_link_points_to_the_file_and_the_file_is_never_the_preview() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Linked", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    let artifact = format!("{PUBLIC_BASE}{}index.html", link.path);
    let html = get_as(&server, &link.path, Some(BOT)).await.text();
    assert!(
        html.contains(&format!("<p><a href=\"{artifact}\">{artifact}</a></p>")),
        "{html}"
    );

    let file_uri = format!("{}index.html", link.path);
    for agent in [
        Some(BOT),
        Some("curl/8.5.0"),
        Some("python-requests/2.32.3"),
        None,
    ] {
        let response = get_as(&server, &file_uri, agent).await;
        assert_eq!(response.status, StatusCode::OK, "{agent:?}");
        assert_eq!(response.body.as_ref(), INDEX_HTML, "{agent:?}");
    }
}

#[tokio::test]
async fn a_head_request_for_a_preview_gets_the_length_and_no_body() {
    let (server, owner) = on_server().await;
    let v = version(&server, &owner, "k1", "Head Length", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    for agent in [BOT, "curl/8.5.0"] {
        let get = get_as(&server, &link.path, Some(agent)).await;
        let request = server.build(
            Method::HEAD,
            &link.path,
            None,
            &[("user-agent", agent)],
            Body::empty(),
        );
        let head = server.send_public(request).await;
        assert_eq!(head.status, StatusCode::OK, "{agent}");
        assert!(head.body.is_empty(), "{agent}");
        assert_eq!(
            head.required_header("content-length"),
            get.body.len().to_string(),
            "{agent}"
        );
        assert_eq!(head.required_header("vary"), VARY, "{agent}");
        assert_eq!(
            head.required_header("content-type"),
            "text/html; charset=utf-8",
            "{agent}"
        );
    }
}

#[tokio::test]
async fn with_link_previews_off_no_client_gets_the_preview_page() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let v = version(
        &server,
        &owner,
        "k1",
        "Off",
        Some("The numbers"),
        None,
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;
    for agent in [
        Some(BOT),
        Some(TELEGRAM),
        Some("Googlebot/2.1"),
        Some(IFRAMELY),
        Some(CHATGPT),
        Some("curl/8.5.0"),
        Some("python-requests/2.32.3"),
        None,
    ] {
        let response = get_as(&server, &link.path, agent).await;
        assert_eq!(response.status, StatusCode::OK, "{agent:?}");
        assert_eq!(response.body.as_ref(), INDEX_HTML, "{agent:?}");
        assert!(response.header("vary").is_none(), "{agent:?}");
    }
}

#[tokio::test]
async fn the_generated_card_decodes_as_a_1200_by_630_png_under_300_kilobytes() {
    let server = TestServer::with_link_preview(CardStyle::default()).await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let description = "A description long enough to wrap onto more than one line of the card.";
    let v = version(
        &server,
        &owner,
        "k1",
        "Card Size",
        Some(description),
        None,
        None,
    )
    .await;
    let link = publish_version_link(&server, &owner, &v).await;
    let card = get_as(&server, &format!("/og/{}.png", link.id), None).await;
    assert_eq!(card.status, StatusCode::OK);
    assert!(card.body.len() < 300_000, "{} bytes", card.body.len());
    let mut reader = png::Decoder::new(std::io::Cursor::new(card.body))
        .read_info()
        .unwrap();
    let info = reader.info();
    assert_eq!((info.width, info.height), (1200, 630));
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
}

// ------------------------------------------------------------------ feature off

#[tokio::test]
async fn without_link_previews_everything_is_as_before() {
    let server = TestServer::start().await;
    let owner = server.credential("owner", OWNER_SCOPES).await;
    let v = version(&server, &owner, "k1", "Off", Some("d"), None, None).await;
    let link = publish_version_link(&server, &owner, &v).await;
    assert!(link.json.get("previewImageUrl").is_none(), "{}", link.json);

    for agent in [Some(BOT), Some(BROWSER), None] {
        let response = get_as(&server, &link.path, agent).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body.as_ref(), INDEX_HTML, "{agent:?}");
        assert!(response.header("vary").is_none(), "{agent:?}");
    }
    for uri in [format!("/og/{}.png", link.id), "/og/x.png".to_owned()] {
        let response = get_as(&server, &uri, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(response.text(), "Not found");
    }
    // The artifact link omits it too.
    let listing = server.get("/v1/artifacts", Some(&owner)).await.json();
    let artifact_id = listing["artifacts"][0]["artifactId"].as_str().unwrap();
    let again = server
        .request(
            Method::POST,
            &format!("/v1/artifacts/{artifact_id}/publication"),
            Some(&owner),
            &[],
            Body::empty(),
        )
        .await;
    assert!(again.json().get("previewImageUrl").is_none());
}

// ------------------------------------------------------------ hostile templates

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

/// Rewrites the width and height in the IHDR chunk and fixes its checksum.
fn patch_ihdr(png: &mut [u8], width: u32, height: u32) {
    png[16..20].copy_from_slice(&width.to_be_bytes());
    png[20..24].copy_from_slice(&height.to_be_bytes());
    let crc = crc32(&png[12..29]);
    png[29..33].copy_from_slice(&crc.to_be_bytes());
}

fn grayscale_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![0_u8; (width * height) as usize])
            .unwrap();
        writer.finish().unwrap();
    }
    out
}

#[test]
fn a_template_that_lies_about_its_size_is_refused_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| write_template(dir.path(), name, bytes);

    // A valid 1200x630 header over data that inflates to 50 times the image.
    let mut bomb = grayscale_png(1200, 630 * 50);
    assert!(bomb.len() < 200_000, "the fixture must be small");
    patch_ihdr(&mut bomb, 1200, 630);
    // Huge declared dimensions over a tiny image.
    let mut huge = grayscale_png(4, 4);
    patch_ihdr(&mut huge, 0x7fff_ffff, 0x7fff_ffff);
    let mut tall = grayscale_png(4, 4);
    patch_ihdr(&mut tall, 1200, 0x7fff_ffff);

    // The decoder stops at the end of the declared image and discards the
    // surplus in bounded buffers, so the bomb costs time, not memory: it either
    // loads as exactly the declared image or is refused, and never panics.
    let started = std::time::Instant::now();
    match resolved(&write("bomb.png", &bomb)) {
        Ok(style) => assert_eq!(style.template.unwrap().rgba().len(), 1200 * 630 * 4),
        Err(error) => assert!(error.to_string().contains("link-preview template")),
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    // Declared sizes other than 1200x630 are refused from the header alone.
    for (name, bytes) in [("huge.png", huge), ("tall.png", tall)] {
        let body = write(name, &bytes);
        let started = std::time::Instant::now();
        let error = resolved(&body).expect_err(name);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{name}"
        );
        let message = error.to_string();
        assert!(
            message.contains("link-preview template"),
            "{name}: {message}"
        );
        assert!(!message.contains("template template"), "{name}: {message}");
    }
}
