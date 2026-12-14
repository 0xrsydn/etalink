//! Link previews for public links.
//!
//! When the operator configures `[public.link_preview]`, the public viewer
//! answers a link preview fetch on the root of a publication with a small
//! server-written HTML page that carries Open Graph tags, and serves a
//! generated card at `/og/{publicationId}.png`. [`wants_stub`] decides from
//! the request headers which request is a preview fetch: a browser navigation
//! is not; a known fetcher, a client that names itself as automated, or a
//! plain HTTP client or a script that fetches an HTML root is. That choice is a
//! heuristic and a convenience, not a boundary: the page shows only what the
//! link preview is meant to show, and its body links to the artifact. Everything here runs only after
//! the publication identifier has resolved, so a viewer without the capability
//! learns nothing: every failure is the uniform plain `404` of the public
//! viewer.
//!
//! The card is drawn from text only (see [`crate::card`]). Rendering runs on the
//! blocking pool, at most [`MAX_CONCURRENT_RENDERS`] at a time, and finished
//! cards sit in a cache bounded by [`CACHE_BYTES`]. Nothing here logs a
//! publication identifier or a `User-Agent`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use etalink_core::{Error, InventoryEntry, PublicationId, VersionDetail};

use crate::card::{self, CARD_HEIGHT, CARD_WIDTH, CardError, CardStyle};
use crate::download::if_none_match_matches;
use crate::error::ApiResult;
use crate::public::{base_headers, escape_html, percent_encode};

/// Renders that may run at the same time.
pub(crate) const MAX_CONCURRENT_RENDERS: usize = 2;

/// Total bytes of cached cards.
pub(crate) const CACHE_BYTES: usize = 32 * 1024 * 1024;

/// `User-Agent` fragments of link preview fetchers that rule 3 of
/// [`wants_stub`] does not select, matched ASCII case-insensitively.
const PREVIEW_FRAGMENTS: &[&str] = &[
    "slackbot",
    "twitterbot",
    "facebookexternalhit",
    "facebot",
    "discordbot",
    "whatsapp",
    "telegrambot",
    "linkedinbot",
    "mastodon",
    "bluesky",
    "pleroma",
    "akkoma",
    "misskey",
    "lemmy",
    "iframely",
    "vkshare",
    "kakaotalk-scrap",
    "googlemessages",
    "pinterest/0.2",
    "skypeuripreview",
    "microsoftpreview",
];

/// `User-Agent` fragments of fetchers that read the artifact for a person.
const READER_FRAGMENTS: &[&str] = &["chatgpt-user", "claude-user", "perplexity-user"];

/// Words that mark an automated fetcher of any kind, matched ASCII
/// case-insensitively.
const GENERIC_FRAGMENTS: &[&str] = &[
    "bot",
    "crawler",
    "spider",
    "preview",
    "unfurl",
    "embed",
    "opengraph",
    "metatag",
];

/// `Sec-Fetch-Mode` values of a navigation: a browser opens the address for a
/// person, in a tab or in a frame.
const NAVIGATION_MODES: &[&str] = &["navigate", "nested-navigate"];

/// `Sec-Fetch-Dest` values of a document that a browser shows.
const DOCUMENT_DESTINATIONS: &[&str] = &[
    "document",
    "iframe",
    "frame",
    "embed",
    "object",
    "fencedframe",
];

/// What a crawler adds to a browser-like `User-Agent` that starts with
/// `Mozilla/`: the word `compatible;` or an address after a plus sign. A
/// browser on a device whose name holds a generic word (a "CUBOT" phone) has
/// neither.
const CRAWLER_MARKS: &[&str] = &["compatible;", "+http"];

/// The content security policy of the stub. The page has no script and loads
/// nothing. `allow-downloads` lets a person follow a body link to a file that
/// is served as an attachment; a sandbox without it blocks that download.
const STUB_POLICY: &str = "sandbox allow-downloads; default-src 'none'";

/// The `Vary` value of a publication root that answers by client.
const VARY_VALUE: &str = "User-Agent, Sec-Fetch-Dest, Sec-Fetch-Mode";

/// Longest `User-Agent` prefix inspected.
const MAX_AGENT_BYTES: usize = 1024;

type RenderFn = fn(&CardStyle, &str, Option<&str>) -> Result<Vec<u8>, CardError>;

/// The configured link-preview state: the look, the cache, and the render gate.
pub(crate) struct LinkPreview {
    style: CardStyle,
    style_digest: [u8; 32],
    cache: Arc<Mutex<Cache>>,
    permits: Arc<Semaphore>,
    render: RenderFn,
}

impl LinkPreview {
    /// State for `style`.
    pub(crate) fn new(style: CardStyle) -> Self {
        Self::with_renderer(style, card::render)
    }

    fn with_renderer(style: CardStyle, render: RenderFn) -> Self {
        let style_digest = digest_style(&style);
        Self {
            style,
            style_digest,
            cache: Arc::new(Mutex::new(Cache::default())),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_RENDERS)),
            render,
        }
    }

    /// The site name, when configured.
    pub(crate) fn site_name(&self) -> Option<&str> {
        self.style.site_name.as_deref()
    }

    /// The X account of the site as `@` and the handle, when configured.
    pub(crate) fn twitter_site(&self) -> Option<&str> {
        self.style.twitter_site.as_deref()
    }

    /// The theme colour of the preview page: the card background as `#` and six
    /// lowercase hexadecimal digits.
    pub(crate) fn theme_color(&self) -> String {
        let [red, green, blue] = self.style.background_color.0;
        format!("#{red:02x}{green:02x}{blue:02x}")
    }

    fn key(&self, title: &str, description: Option<&str>) -> [u8; 32] {
        let mut hasher = Sha256::new();
        // The label keeps the project's former name, so cached cards stay
        // valid across the rename.
        hasher.update(b"artifact-sharing link-preview card");
        hasher.update(card::RENDER_VERSION.to_be_bytes());
        hasher.update(self.style_digest);
        hasher.update((title.len() as u64).to_be_bytes());
        hasher.update(title.as_bytes());
        match description {
            Some(text) => {
                hasher.update([1]);
                hasher.update((text.len() as u64).to_be_bytes());
                hasher.update(text.as_bytes());
            }
            None => hasher.update([0]),
        }
        hasher.finalize().into()
    }

    /// The entity tag of the card for this text: derived from the style and the
    /// text, so it needs no rendering.
    pub(crate) fn etag(&self, title: &str, description: Option<&str>) -> String {
        format!("\"og-{}\"", hex(&self.key(title, description)))
    }

    /// The PNG for this text, from the cache or freshly rendered.
    ///
    /// A render that panics or fails is `Unavailable`, never a crash.
    pub(crate) async fn png(&self, title: &str, description: Option<&str>) -> ApiResult<Bytes> {
        let key = self.key(title, description);
        if let Some(found) = self.cached(&key) {
            return Ok(found);
        }
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Arc::clone(&self.permits).acquire_owned(),
        )
        .await
        .map_err(|_| Error::Unavailable("link preview rendering is busy".to_owned()))?
        .map_err(|_| Error::Unavailable("link previews are unavailable".to_owned()))?;
        // Another request may have rendered it while this one waited.
        if let Some(found) = self.cached(&key) {
            return Ok(found);
        }
        let style = self.style.clone();
        let title = title.to_owned();
        let description = description.map(str::to_owned);
        let render = self.render;
        let cache = Arc::clone(&self.cache);
        // The task owns the permit and fills the cache itself, so a request that
        // is dropped (client gone, timeout) neither frees a permit while the
        // render still runs nor loses a finished card.
        let bytes = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = Bytes::from(render(&style, &title, description.as_deref())?);
            cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, bytes.clone());
            Ok::<_, CardError>(bytes)
        })
        .await
        .map_err(|_| Error::Unavailable("link preview rendering failed".to_owned()))?
        .map_err(|_| Error::Unavailable("link preview rendering failed".to_owned()))?;
        Ok(bytes)
    }

    fn cached(&self, key: &[u8; 32]) -> Option<Bytes> {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .get(key)
            .cloned()
    }
}

fn digest_style(style: &CardStyle) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(style.title_color.0);
    hasher.update(style.description_color.0);
    hasher.update(style.background_color.0);
    match &style.template {
        Some(template) => {
            hasher.update([1]);
            hasher.update(Sha256::digest(template.rgba()));
        }
        None => hasher.update([0]),
    }
    match &style.site_name {
        Some(name) => {
            hasher.update([1]);
            hasher.update((name.len() as u64).to_be_bytes());
            hasher.update(name.as_bytes());
        }
        None => hasher.update([0]),
    }
    hasher.update(style.text_left.to_be_bytes());
    hasher.update(style.text_top.to_be_bytes());
    hasher.update(style.text_width.to_be_bytes());
    hasher.update([u8::from(style.draw_site_name)]);
    // `twitter_site` is not drawn, so it is not part of the look.
    hasher.update(Sha256::digest(style.title_font.bytes()));
    hasher.update(Sha256::digest(style.description_font.bytes()));
    hasher.update((style.title_sizes.len() as u64).to_be_bytes());
    for step in &style.title_sizes {
        hasher.update(step.size.to_be_bytes());
        hasher.update(step.lines.to_be_bytes());
    }
    hasher.update(style.title_line_height.to_be_bytes());
    hasher.update(style.title_tracking.to_be_bytes());
    hasher.update(style.description_size.to_be_bytes());
    hasher.update(style.description_lines.to_be_bytes());
    hasher.update(style.description_line_height.to_be_bytes());
    hasher.update(style.description_gap.to_be_bytes());
    hasher.update(style.site_name_size.to_be_bytes());
    hasher.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A byte-bounded cache that evicts the oldest card first.
#[derive(Default)]
struct Cache {
    map: HashMap<[u8; 32], Bytes>,
    order: VecDeque<[u8; 32]>,
    bytes: usize,
}

impl Cache {
    fn insert(&mut self, key: [u8; 32], value: Bytes) {
        if value.len() > CACHE_BYTES || self.map.contains_key(&key) {
            return;
        }
        while self.bytes + value.len() > CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&oldest) {
                self.bytes -= removed.len();
            }
        }
        self.bytes += value.len();
        self.order.push_back(key);
        self.map.insert(key, value);
    }
}

/// Whether this request for a publication root gets the preview page.
/// `html_root` is true when the root would otherwise answer an HTML page.
///
/// The rules run in order: a browser navigation never gets it; a known preview
/// fetcher does; a known reader does not; an automated client that names
/// itself with a generic word does; on an HTML root, a plain HTTP client does,
/// and so does a script that fetches the page (a heuristic; a text browser is
/// a plain client too). A browser too old to send fetch metadata passes the
/// first rule and is judged by its `User-Agent` like any client.
pub(crate) fn wants_stub(headers: &HeaderMap, html_root: bool) -> bool {
    let fetch = FetchMetadata::of(headers);
    // Current browsers and in-app web views send this on every page visit.
    if fetch == FetchMetadata::Navigation {
        return false;
    }
    let agent = headers
        .get(header::USER_AGENT)
        .map_or(&[][..], HeaderValue::as_bytes);
    let agent = &agent[..agent.len().min(MAX_AGENT_BYTES)];
    let lower = agent.to_ascii_lowercase();
    if contains_any(&lower, PREVIEW_FRAGMENTS) {
        return true;
    }
    // These fetchers read the artifact for a person, so they must not get the page.
    if contains_any(&lower, READER_FRAGMENTS) {
        return false;
    }
    let browser_like = agent.starts_with(b"Mozilla/");
    // A browser-like string must also carry a crawler mark, or a device name
    // that holds a generic word would cost a person the artifact.
    if contains_any(&lower, GENERIC_FRAGMENTS)
        && (!browser_like || contains_any(&lower, CRAWLER_MARKS))
    {
        return true;
    }
    // A heuristic: most plain HTTP clients read the page for its metadata, and
    // so does a script that fetches it (a server-side `fetch` sends
    // `Sec-Fetch-Mode: cors` whatever `User-Agent` it claims). A text browser
    // is the exception; the body of the stub links to the files.
    html_root && (!browser_like || fetch == FetchMetadata::Scripted)
}

/// Who opened a publication root, for view counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Opener {
    /// A browser, for a person.
    Person,
    /// A known link preview service.
    Preview,
    /// Any other automated client, or a script: not counted.
    Automated,
}

/// `User-Agent` fragments of automation and plain HTTP clients, matched ASCII
/// case-insensitively. Unlike [`GENERIC_FRAGMENTS`], these count even in a
/// browser-like string: a headless browser sends navigation metadata.
const AUTOMATION_FRAGMENTS: &[&str] = &[
    "headless",
    "phantomjs",
    "puppeteer",
    "playwright",
    "selenium",
    "webdriver",
    "lighthouse",
    "curl/",
    "wget/",
    "python-",
    "python/",
    "aiohttp",
    "httpx",
    "go-http-client",
    "java/",
    "okhttp",
    "axios",
    "node-fetch",
    "undici",
    "libwww",
    "scrapy",
    "httpclient",
];

/// Sorts a request for a publication root for view counts.
///
/// A known preview service is a preview, unless the request is a browser
/// navigation (an in-app browser can name its app). Any other automated client, a reader that fetches the page for a person
/// ([`READER_FRAGMENTS`]), a script or element fetch, a missing `User-Agent`,
/// and a client that does not claim to be a browser are not counted. What
/// remains, a browser-like client that navigates or sends no fetch metadata,
/// is a person. A crawler that copies a browser exactly is counted as one.
pub(crate) fn classify_opener(headers: &HeaderMap) -> Opener {
    let agent = headers
        .get(header::USER_AGENT)
        .map_or(&[][..], HeaderValue::as_bytes);
    let agent = &agent[..agent.len().min(MAX_AGENT_BYTES)];
    let lower = agent.to_ascii_lowercase();
    let fetch = FetchMetadata::of(headers);
    if fetch != FetchMetadata::Navigation && contains_any(&lower, PREVIEW_FRAGMENTS) {
        return Opener::Preview;
    }
    let browser_like = agent.starts_with(b"Mozilla/");
    if !browser_like
        || contains_any(&lower, READER_FRAGMENTS)
        || contains_any(&lower, AUTOMATION_FRAGMENTS)
        || (contains_any(&lower, GENERIC_FRAGMENTS) && contains_any(&lower, CRAWLER_MARKS))
    {
        return Opener::Automated;
    }
    match fetch {
        FetchMetadata::Navigation | FetchMetadata::Absent => Opener::Person,
        FetchMetadata::Scripted => Opener::Automated,
    }
}

/// True for a speculative load: a prefetch or prerender that no person may
/// ever see (`Sec-Purpose`, or the older `Purpose` and `X-Moz`).
pub(crate) fn is_prefetch(headers: &HeaderMap) -> bool {
    ["sec-purpose", "purpose", "x-moz"].iter().any(|name| {
        headers.get(*name).is_some_and(|value| {
            let lower = value.as_bytes().to_ascii_lowercase();
            contains_any(&lower, &["prefetch", "prerender"])
        })
    })
}

/// What the fetch metadata headers say about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchMetadata {
    /// A browser opens the address for a person.
    Navigation,
    /// A script or an element fetches the address: `fetch`, a media element, a
    /// prefetch. Also any header value that is not a navigation.
    Scripted,
    /// Neither header is present.
    Absent,
}

impl FetchMetadata {
    fn of(headers: &HeaderMap) -> Self {
        let mode = headers.get(header::HeaderName::from_static("sec-fetch-mode"));
        let destination = headers.get(header::HeaderName::from_static("sec-fetch-dest"));
        // Header values are bytes. Surrounding whitespace and case do not count.
        let is_one_of = |value: Option<&HeaderValue>, names: &[&str]| {
            value.is_some_and(|value| {
                let value = value.as_bytes().trim_ascii();
                names
                    .iter()
                    .any(|name| value.eq_ignore_ascii_case(name.as_bytes()))
            })
        };
        if is_one_of(mode, NAVIGATION_MODES) || is_one_of(destination, DOCUMENT_DESTINATIONS) {
            Self::Navigation
        } else if mode.is_some() || destination.is_some() {
            Self::Scripted
        } else {
            Self::Absent
        }
    }
}

/// True when `lower` contains one of `fragments`. `lower` is already lowercase.
fn contains_any(lower: &[u8], fragments: &[&str]) -> bool {
    fragments.iter().any(|fragment| {
        let needle = fragment.as_bytes();
        lower.windows(needle.len()).any(|window| window == needle)
    })
}

/// The `og:image` URL of a publication: the custom image when the served
/// version names one that its inventory holds as `image/png` or `image/jpeg`,
/// else the generated card.
///
/// The stub and the private API both call this, so they cannot disagree.
/// `segment` is the canonical `{slug}-{publicationId}` segment.
pub(crate) fn image_url(
    base: &str,
    segment: &str,
    publication_id: &PublicationId,
    version: &VersionDetail,
) -> String {
    match custom_image(version) {
        Some(entry) => format!("{base}/p/{segment}/{}", percent_encode(&entry.path, true)),
        None => generated_image_url(base, publication_id),
    }
}

fn generated_image_url(base: &str, publication_id: &PublicationId) -> String {
    format!("{base}/og/{publication_id}.png")
}

fn custom_image(version: &VersionDetail) -> Option<&InventoryEntry> {
    let wanted = version.preview_image.as_deref()?;
    version.inventory.entries().iter().find(|entry| {
        entry.path == wanted && matches!(entry.media_type.as_str(), "image/png" | "image/jpeg")
    })
}

/// True when [`image_url`] names the generated card for this version.
fn uses_generated_card(version: &VersionDetail) -> bool {
    custom_image(version).is_none()
}

/// The HTML stub a crawler receives instead of the entrypoint.
pub(crate) fn stub_response(
    preview: &LinkPreview,
    base: &str,
    segment: &str,
    publication_id: &PublicationId,
    version: &VersionDetail,
    artifact_urls: &[String],
    include_body: bool,
) -> Response {
    let title = escape_html(&version.title);
    let description = version.description.as_deref().map(escape_html);
    let url = escape_html(&format!("{base}/p/{segment}/"));
    let image = escape_html(&image_url(base, segment, publication_id, version));
    let theme = preview.theme_color();
    let mut page =
        String::from("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\n");
    let mut tag = |line: String| {
        page.push_str(&line);
        page.push('\n');
    };
    tag(format!("<title>{title}</title>"));
    if let Some(description) = &description {
        tag(format!(
            "<meta name=\"description\" content=\"{description}\">"
        ));
    }
    tag(format!("<link rel=\"canonical\" href=\"{url}\">"));
    tag("<meta name=\"robots\" content=\"noindex, nofollow, noarchive\">".to_owned());
    tag(format!("<meta name=\"theme-color\" content=\"{theme}\">"));
    tag("<meta property=\"og:type\" content=\"website\">".to_owned());
    tag(format!("<meta property=\"og:title\" content=\"{title}\">"));
    if let Some(description) = &description {
        tag(format!(
            "<meta property=\"og:description\" content=\"{description}\">"
        ));
    }
    tag(format!("<meta property=\"og:url\" content=\"{url}\">"));
    if let Some(site) = preview.site_name() {
        tag(format!(
            "<meta property=\"og:site_name\" content=\"{}\">",
            escape_html(site)
        ));
    }
    tag(format!("<meta property=\"og:image\" content=\"{image}\">"));
    if uses_generated_card(version) {
        tag(format!(
            "<meta property=\"og:image:width\" content=\"{CARD_WIDTH}\">"
        ));
        tag(format!(
            "<meta property=\"og:image:height\" content=\"{CARD_HEIGHT}\">"
        ));
        tag("<meta property=\"og:image:type\" content=\"image/png\">".to_owned());
    }
    tag(format!(
        "<meta property=\"og:image:alt\" content=\"{title}\">"
    ));
    tag("<meta name=\"twitter:card\" content=\"summary_large_image\">".to_owned());
    if let Some(site) = preview.twitter_site() {
        tag(format!(
            "<meta name=\"twitter:site\" content=\"{}\">",
            escape_html(site)
        ));
    }
    tag(format!("<meta name=\"twitter:title\" content=\"{title}\">"));
    if let Some(description) = &description {
        tag(format!(
            "<meta name=\"twitter:description\" content=\"{description}\">"
        ));
    }
    tag(format!("<meta name=\"twitter:image\" content=\"{image}\">"));
    tag(format!(
        "<meta name=\"twitter:image:alt\" content=\"{title}\">"
    ));
    tag("</head><body>".to_owned());
    tag(format!("<h1>{title}</h1>"));
    if let Some(description) = &description {
        tag(format!("<p>{description}</p>"));
    }
    for artifact in artifact_urls {
        let artifact = escape_html(artifact);
        tag(format!("<p><a href=\"{artifact}\">{artifact}</a></p>"));
    }
    tag("</body></html>".to_owned());

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, page.len())
        .body(if include_body {
            Body::from(page)
        } else {
            Body::empty()
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    let headers = response.headers_mut();
    base_headers(headers);
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STUB_POLICY),
    );
    add_vary(&mut response);
    response
}

/// Adds the `Vary` value of the client headers that [`wants_stub`] reads, because
/// the root answers by client.
pub(crate) fn add_vary(response: &mut Response) {
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static(VARY_VALUE));
}

/// The `/og/{publicationId}.png` identifier of a request path, parsed as sent:
/// exactly `pub_` and 32 lowercase hexadecimal digits, then `.png`. Nothing is
/// percent-decoded or normalised.
pub(crate) fn og_identifier(path: &str) -> Option<PublicationId> {
    let name = path.strip_prefix("/og/")?.strip_suffix(".png")?;
    PublicationId::parse(name).ok()
}

/// The generated card of the version a publication serves now.
pub(crate) async fn card_response(
    preview: &LinkPreview,
    headers: &HeaderMap,
    version: &VersionDetail,
    include_body: bool,
) -> ApiResult<Response> {
    let description = version.description.as_deref();
    let etag = preview.etag(&version.title, description);
    let mut response = if if_none_match_matches(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let png = preview.png(&version.title, description).await?;
        let length = png.len();
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CONTENT_LENGTH, length)
            .body(if include_body {
                Body::from(png)
            } else {
                Body::empty()
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    };
    let response_headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response_headers.insert(header::ETAG, value);
    }
    base_headers(response_headers);
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    response_headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::Rgb;

    const PUBLICATION: &str = "pub_0123456789abcdef0123456789abcdef";

    fn headers(agent: Option<&[u8]>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(agent) = agent {
            headers.insert(header::USER_AGENT, HeaderValue::from_bytes(agent).unwrap());
        }
        headers
    }

    /// A request with an optional `User-Agent` and the given extra headers.
    fn request(agent: Option<&[u8]>, extra: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = headers(agent);
        for (name, value) in extra {
            map.insert(
                header::HeaderName::from_static(name),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn openers_are_sorted_for_view_counts() {
        const NAVIGATE: &[(&str, &str)] = &[
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ];
        const SCRIPT: &[(&str, &str)] = &[("sec-fetch-mode", "cors"), ("sec-fetch-dest", "empty")];
        let firefox = "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";
        let threads_app = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) \
                           AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 Barcelona 350.0";
        let in_app_whatsapp = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 WhatsApp/2.24";
        let headless = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 HeadlessChrome/131.0";
        let googlebot = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
        let cubot = "Mozilla/5.0 (Linux; Android 13; CUBOT KingKong) AppleWebKit/537.36 Chrome/120";
        for (agent, extra, expected) in [
            (Some(firefox), NAVIGATE, Opener::Person),
            (Some(firefox), &[][..], Opener::Person),
            (Some(firefox), SCRIPT, Opener::Automated),
            (Some(threads_app), NAVIGATE, Opener::Person),
            (Some(cubot), NAVIGATE, Opener::Person),
            (Some(in_app_whatsapp), NAVIGATE, Opener::Person),
            (Some("WhatsApp/2.23.20.0"), &[][..], Opener::Preview),
            (
                Some("facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)"),
                &[][..],
                Opener::Preview,
            ),
            (
                Some("Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)"),
                SCRIPT,
                Opener::Preview,
            ),
            (Some(headless), NAVIGATE, Opener::Automated),
            (Some(googlebot), NAVIGATE, Opener::Automated),
            (
                Some("Mozilla/5.0 AppleWebKit/537.36 ChatGPT-User/1.0"),
                &[][..],
                Opener::Automated,
            ),
            (Some("curl/8.9.1"), &[][..], Opener::Automated),
            (Some("python-requests/2.32"), &[][..], Opener::Automated),
            (
                Some("Mozilla/5.0 python-httpx/0.27"),
                &[][..],
                Opener::Automated,
            ),
            (Some("Go-http-client/2.0"), &[][..], Opener::Automated),
            (None, NAVIGATE, Opener::Automated),
            (Some(""), &[][..], Opener::Automated),
        ] {
            let headers = request(agent.map(str::as_bytes), extra);
            assert_eq!(classify_opener(&headers), expected, "{agent:?} {extra:?}");
        }
    }

    #[test]
    fn speculative_loads_are_recognized() {
        assert!(is_prefetch(&request(None, &[("sec-purpose", "prefetch")])));
        assert!(is_prefetch(&request(
            None,
            &[("sec-purpose", "prefetch;prerender")]
        )));
        assert!(is_prefetch(&request(None, &[("purpose", "Prefetch")])));
        assert!(is_prefetch(&request(None, &[("x-moz", "prefetch")])));
        assert!(!is_prefetch(&request(None, &[])));
        assert!(!is_prefetch(&request(None, &[("sec-purpose", "other")])));
    }

    #[test]
    fn the_request_table_decides_who_gets_the_preview_page() {
        let firefox = "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";
        let chrome = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                      Chrome/130.0 Safari/537.36";
        let android = "Mozilla/5.0 (Linux; Android 11; CUBOT NOTE 9) AppleWebKit/537.36 \
                       (KHTML, like Gecko) Chrome/120.0 Mobile Safari/537.36";
        let chatgpt_user = "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; \
                            ChatGPT-User/1.0; +https://openai.com/bot";
        let navigate: &[(&str, &str)] = &[("sec-fetch-mode", "navigate")];
        let document: &[(&str, &str)] = &[("sec-fetch-dest", "document")];
        // The User-Agent, the extra headers, the result when `html_root` is true,
        // and the result when it is false.
        type Row<'a> = (Option<&'a str>, &'a [(&'a str, &'a str)], bool, bool);
        let rows: [Row; 19] = [
            (Some(firefox), navigate, false, false),
            (Some("TelegramBot (like TwitterBot)"), &[], true, true),
            (
                Some("TelegramBot (like TwitterBot)"),
                document,
                false,
                false,
            ),
            (
                Some("Mozilla/5.0 (compatible; OpenGraphBot/1.0)"),
                &[],
                true,
                true,
            ),
            (Some("Googlebot/2.1"), &[], true, true),
            (Some("bingbot/2.0"), &[], true, true),
            (
                Some("Iframely/1.3.1 (+https://iframely.com/docs/about)"),
                &[],
                true,
                true,
            ),
            (Some("curl/8.5.0"), &[], true, false),
            (Some("python-requests/2.32.3"), &[], true, false),
            (Some("Go-http-client/2.0"), &[], true, false),
            (Some("axios/1.7.7"), &[], true, false),
            (Some("node"), &[], true, false),
            (None, &[], true, false),
            (Some(""), &[], true, false),
            (Some(chrome), &[], false, false),
            (Some(android), navigate, false, false),
            (Some(chatgpt_user), &[], false, false),
            (Some("Claude-User/1.0"), &[], false, false),
            (Some("Perplexity-User/1.0"), &[], false, false),
        ];
        for (agent, extra, on_root, off_root) in rows {
            let request = request(agent.map(str::as_bytes), extra);
            assert_eq!(wants_stub(&request, true), on_root, "{agent:?} {extra:?}");
            assert_eq!(wants_stub(&request, false), off_root, "{agent:?} {extra:?}");
        }
    }

    #[test]
    fn a_generic_word_in_a_browser_like_agent_needs_a_crawler_mark() {
        // A phone whose model name holds `bot`, on a browser too old to send
        // fetch metadata, and web views that name an embedding or a preview.
        for agent in [
            "Mozilla/5.0 (Linux; Android 8.1.0; CUBOT POWER) AppleWebKit/537.36 (KHTML, like \
             Gecko) Chrome/70.0 Mobile Safari/537.36",
            "Mozilla/5.0 (iPhone; CPU iPhone OS 15_8 like Mac OS X) AppleWebKit/605.1.15 \
             EmbeddedBrowser/3.1",
            "Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 QuickLookPreview/5.0",
            "Mozilla/5.0 (X11; Linux x86_64) Spiderfoot Robotics Kiosk/2.0",
        ] {
            let request = headers(Some(agent.as_bytes()));
            assert!(!wants_stub(&request, true), "{agent}");
            assert!(!wants_stub(&request, false), "{agent}");
        }
        // The same words with a crawler mark, in either form and any case.
        for agent in [
            "Mozilla/5.0 (compatible; OpenGraphBot/1.0)",
            "Mozilla/5.0 (COMPATIBLE; SomePreview/2.0)",
            "Mozilla/5.0 (Linux; Android 6.0.1; Nexus 5X) AppleWebKit/537.36 (KHTML, like \
             Gecko) Chrome/130.0 Mobile Safari/537.36 (compatible; Googlebot/2.1; \
             +http://www.google.com/bot.html)",
            "Mozilla/5.0 LinkUnfurl/1.0 (+https://example.test/about)",
        ] {
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
        // Without the `Mozilla/` prefix the word alone decides.
        for agent in ["Googlebot/2.1", "ExampleCrawler", "linkpreview/1.0"] {
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
        // Preview fetchers that carry no mark are named in the list.
        for agent in [
            "Mozilla/5.0 (Windows NT 6.1; WOW64) SkypeUriPreview Preview/0.5",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_11_1) AppleWebKit/601.2.4 (KHTML, \
             like Gecko) Version/9.0.1 Safari/601.2.4 facebookexternalhit/1.1 Facebot \
             Twitterbot/1.0",
        ] {
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
    }

    #[tokio::test]
    async fn the_x_account_is_given_as_twitter_site_when_configured() {
        let version = version(Some("D"), &[]);
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let page = |preview: LinkPreview| {
            body_text(stub_response(
                &preview,
                "https://x.test",
                "seg",
                &id,
                &version,
                &[],
                true,
            ))
        };
        let plain = LinkPreview::new(CardStyle::default());
        let named = LinkPreview::new(CardStyle {
            twitter_site: Some("@example_1".to_owned()),
            ..CardStyle::default()
        });
        // The account does not change the card, so not its entity tag either.
        assert_eq!(plain.etag("T", Some("D")), named.etag("T", Some("D")));

        assert!(!page(plain).await.contains("twitter:site"));
        let page = page(named).await;
        // Right after the card type, once.
        assert!(
            page.contains(
                "<meta name=\"twitter:card\" content=\"summary_large_image\">\n\
                 <meta name=\"twitter:site\" content=\"@example_1\">\n\
                 <meta name=\"twitter:title\""
            ),
            "{page}"
        );
        assert_eq!(page.matches("twitter:site").count(), 1);
    }

    #[tokio::test]
    async fn the_body_links_to_every_file_it_is_given() {
        let version = version(None, &[]);
        let preview = stub_preview(None);
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let links = [
            "https://x.test/p/seg/a.txt".to_owned(),
            "https://x.test/p/seg/dir/b%20c.txt".to_owned(),
        ];
        let page = body_text(stub_response(
            &preview,
            "https://x.test",
            "seg",
            &id,
            &version,
            &links,
            true,
        ))
        .await;
        for link in &links {
            assert!(
                page.contains(&format!("<p><a href=\"{link}\">{link}</a></p>\n")),
                "{page}"
            );
        }
        assert_eq!(page.matches("<a ").count(), 2);
        // In the order given, inside the body.
        let body = page.split_once("<body>").unwrap().1;
        assert!(body.find("a.txt").unwrap() < body.find("b%20c.txt").unwrap());
    }

    #[test]
    fn a_navigation_wins_over_every_user_agent() {
        for (name, value) in [
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-mode", "nested-navigate"),
            ("sec-fetch-mode", " Navigate "),
            ("sec-fetch-dest", "document"),
            ("sec-fetch-dest", "iframe"),
            ("sec-fetch-dest", "frame"),
            ("sec-fetch-dest", "embed"),
            ("sec-fetch-dest", "object"),
            ("sec-fetch-dest", "fencedframe"),
            ("sec-fetch-dest", "DOCUMENT"),
        ] {
            for agent in [&b"TelegramBot"[..], b"curl/8.5.0", b"Googlebot/2.1"] {
                let request = request(Some(agent), &[(name, value)]);
                assert!(!wants_stub(&request, true), "{name}: {value}");
                assert!(!wants_stub(&request, false), "{name}: {value}");
            }
        }
        // Both headers of a real page visit, and a navigation that also names
        // a script-like destination: the navigation decides.
        let visit = request(
            Some(b"TelegramBot"),
            &[
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "document"),
            ],
        );
        assert!(!wants_stub(&visit, true));
        let mixed = request(
            Some(b"TelegramBot"),
            &[("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "empty")],
        );
        assert!(!wants_stub(&mixed, true));
    }

    #[test]
    fn a_script_that_fetches_an_html_root_gets_the_preview_page() {
        // A server-side `fetch` that claims to be Chrome: the headers that the
        // opengraph.xyz tester sent.
        let chrome = b"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like \
                       Gecko) Chrome/144.0.0.0 Safari/537.36";
        for extra in [
            &[("sec-fetch-mode", "cors")][..],
            &[("sec-fetch-mode", "no-cors")],
            &[("sec-fetch-mode", "same-origin")],
            &[("sec-fetch-mode", "CORS")],
            &[("sec-fetch-mode", "")],
            &[("sec-fetch-mode", "anything else")],
            &[("sec-fetch-dest", "empty")],
            &[("sec-fetch-dest", "")],
            &[("sec-fetch-mode", "cors"), ("sec-fetch-dest", "empty")],
            &[("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "video")],
        ] {
            let request = request(Some(chrome), extra);
            assert_eq!(FetchMetadata::of(&request), FetchMetadata::Scripted);
            // The page for an HTML root; the bytes for a media or file root, so
            // a media element and a scripted download keep working.
            assert!(wants_stub(&request, true), "{extra:?}");
            assert!(!wants_stub(&request, false), "{extra:?}");
        }
        // A known limit: Firefox saves a link or a page as "HTML only" with a
        // fetch that is not a navigation, so the saved file is the stub.
        let firefox = b"Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";
        let save = request(
            Some(firefox),
            &[("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "empty")],
        );
        assert!(wants_stub(&save, true));
        assert!(!wants_stub(&save, false));
        // Without fetch metadata the same string is an old browser.
        let old = request(Some(chrome), &[]);
        assert_eq!(FetchMetadata::of(&old), FetchMetadata::Absent);
        assert!(!wants_stub(&old, true));
        // A reader stays a reader, and a known fetcher a fetcher, either way.
        let reader = request(Some(b"Claude-User/1.0"), &[("sec-fetch-mode", "cors")]);
        assert!(!wants_stub(&reader, true));
        let fetcher = request(Some(b"TelegramBot"), &[("sec-fetch-mode", "cors")]);
        assert!(wants_stub(&fetcher, false));
        // Header bytes that are not text do not match a navigation.
        let mut odd = request(Some(chrome), &[]);
        odd.insert(
            header::HeaderName::from_static("sec-fetch-mode"),
            HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
        );
        assert_eq!(FetchMetadata::of(&odd), FetchMetadata::Scripted);
    }

    #[test]
    fn preview_fragments_match_in_any_case() {
        for fragment in PREVIEW_FRAGMENTS {
            let agent = fragment.to_ascii_uppercase();
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
    }

    #[test]
    fn reader_fragments_get_the_artifact_in_any_case() {
        for fragment in READER_FRAGMENTS {
            let agent = fragment.to_ascii_uppercase();
            assert!(
                !wants_stub(&headers(Some(agent.as_bytes())), true),
                "{agent}"
            );
        }
    }

    #[test]
    fn a_preview_fragment_is_checked_before_a_reader_fragment() {
        let agent = "Slackbot ChatGPT-User/1.0";
        assert!(wants_stub(&headers(Some(agent.as_bytes())), false));
    }

    #[test]
    fn generic_fragments_match_in_any_case() {
        for fragment in GENERIC_FRAGMENTS {
            let agent = fragment.to_ascii_uppercase();
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
    }

    #[test]
    fn near_misses_do_not_match_without_an_html_root() {
        for agent in [
            "slack",
            "twitter",
            "Firefox/130.0",
            "curl/8.5.0",
            "Mozilla 5.0 Chrome/130",
        ] {
            assert!(
                !wants_stub(&headers(Some(agent.as_bytes())), false),
                "{agent}"
            );
        }
    }

    #[test]
    fn the_mozilla_prefix_is_exact_and_case_sensitive() {
        assert!(!wants_stub(&headers(Some(b"Mozilla/5.0".as_slice())), true));
        for agent in ["mozilla/5.0", "Mozilla 5.0", "xMozilla/5.0"] {
            assert!(
                wants_stub(&headers(Some(agent.as_bytes())), true),
                "{agent}"
            );
        }
    }

    #[test]
    fn a_non_utf8_agent_is_matched_as_bytes() {
        assert!(wants_stub(
            &headers(Some(b"\xff\xfe Slackbot".as_slice())),
            false
        ));
        // Not a `Mozilla/` prefix, so a plain client reading an HTML root gets the page.
        assert!(wants_stub(&headers(Some(b"\xff\xfe".as_slice())), true));
        assert!(!wants_stub(&headers(Some(b"\xff\xfe".as_slice())), false));
        // A navigation wins over it; other fetch metadata does not.
        let visit = request(
            Some(b"\xff\xfe".as_slice()),
            &[("sec-fetch-dest", "document")],
        );
        assert!(!wants_stub(&visit, true));
        let fetch = request(Some(b"\xff\xfe".as_slice()), &[("sec-fetch-dest", "")]);
        assert!(wants_stub(&fetch, true));
    }

    #[test]
    fn only_the_first_1024_bytes_of_the_agent_are_inspected() {
        // "Slackbot" ends at byte 1024: inspected.
        let inside = format!("{}Slackbot", "x".repeat(MAX_AGENT_BYTES - 8));
        assert!(wants_stub(&headers(Some(inside.as_bytes())), false));
        // "Slackbo" is all that fits: not inspected.
        let outside = format!("{}Slackbot", "x".repeat(MAX_AGENT_BYTES - 7));
        assert!(!wants_stub(&headers(Some(outside.as_bytes())), false));
        assert!(wants_stub(&headers(Some(outside.as_bytes())), true));
    }

    #[test]
    fn og_paths_are_matched_as_sent() {
        let id = "pub_0123456789abcdef0123456789abcdef";
        assert!(og_identifier(&format!("/og/{id}.png")).is_some());
        for bad in [
            format!("/og/{id}.png/extra"),
            format!("/og/slug-{id}.png"),
            format!("/og/{id}.PNG"),
            format!("/og/{id}"),
            format!("/og/{id}.png.png"),
            format!("/og/{id}%2epng"),
            "/og/%70ub_0123456789abcdef0123456789abcdef.png".to_owned(),
            format!("/og/{}.png", id.to_uppercase()),
            "/og/.png".to_owned(),
            "/og/".to_owned(),
            format!("/og//{id}.png"),
            format!("/og/{id}.png "),
            format!("/other/{id}.png"),
        ] {
            assert!(og_identifier(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_cache_stays_within_its_byte_bound() {
        let mut cache = Cache::default();
        let block = Bytes::from(vec![0_u8; CACHE_BYTES / 4 + 1]);
        for index in 0..10_u8 {
            cache.insert([index; 32], block.clone());
            assert!(cache.bytes <= CACHE_BYTES);
        }
        assert!(cache.map.len() <= 3);
        assert!(cache.map.contains_key(&[9; 32]));
        assert!(!cache.map.contains_key(&[0; 32]));
        // A single entry larger than the bound is not kept.
        let huge = Bytes::from(vec![0_u8; CACHE_BYTES + 1]);
        cache.insert([99; 32], huge);
        assert!(!cache.map.contains_key(&[99; 32]));
        assert_eq!(
            cache.bytes,
            cache.map.values().map(|value| value.len()).sum::<usize>()
        );
    }

    #[test]
    fn the_entity_tag_follows_the_text_and_the_style() {
        let plain = LinkPreview::new(CardStyle::default());
        let named = LinkPreview::new(CardStyle {
            site_name: Some("Example".to_owned()),
            ..CardStyle::default()
        });
        let tag = plain.etag("Title", Some("Text"));
        assert_eq!(tag, plain.etag("Title", Some("Text")));
        assert_ne!(tag, plain.etag("Title", None));
        assert_ne!(tag, plain.etag("Other", Some("Text")));
        assert_ne!(tag, named.etag("Title", Some("Text")));
        // Every layout setting is part of the look.
        let defaults = CardStyle::default();
        for style in [
            CardStyle {
                text_left: defaults.text_left + 1,
                ..defaults.clone()
            },
            CardStyle {
                text_top: defaults.text_top + 1,
                ..defaults.clone()
            },
            CardStyle {
                text_width: defaults.text_width - 1,
                ..defaults.clone()
            },
            CardStyle {
                draw_site_name: false,
                ..defaults.clone()
            },
            CardStyle {
                title_font: crate::card::CardFont::regular(),
                ..defaults.clone()
            },
            CardStyle {
                description_font: crate::card::CardFont::bold(),
                ..defaults.clone()
            },
            CardStyle {
                title_sizes: vec![defaults.title_sizes[0]; 2],
                ..defaults.clone()
            },
            CardStyle {
                title_sizes: vec![crate::card::TitleSize {
                    size: defaults.title_sizes[0].size,
                    lines: defaults.title_sizes[0].lines + 1,
                }],
                ..defaults.clone()
            },
            CardStyle {
                title_line_height: defaults.title_line_height + 1,
                ..defaults.clone()
            },
            CardStyle {
                title_tracking: defaults.title_tracking - 1,
                ..defaults.clone()
            },
            CardStyle {
                description_size: defaults.description_size + 1,
                ..defaults.clone()
            },
            CardStyle {
                description_lines: defaults.description_lines + 1,
                ..defaults.clone()
            },
            CardStyle {
                description_line_height: defaults.description_line_height + 1,
                ..defaults.clone()
            },
            CardStyle {
                description_gap: defaults.description_gap + 1,
                ..defaults.clone()
            },
            CardStyle {
                site_name_size: defaults.site_name_size + 1,
                ..defaults.clone()
            },
        ] {
            assert_ne!(tag, LinkPreview::new(style).etag("Title", Some("Text")));
        }
        // Length prefixes keep the title and the description apart.
        assert_ne!(plain.etag("ab", Some("c")), plain.etag("a", Some("bc")));
    }

    #[tokio::test]
    async fn a_panicking_render_is_unavailable_not_a_crash() {
        fn boom(_: &CardStyle, _: &str, _: Option<&str>) -> Result<Vec<u8>, CardError> {
            panic!("renderer bug");
        }
        let preview = LinkPreview::with_renderer(CardStyle::default(), boom);
        let error = preview.png("T", None).await.unwrap_err();
        assert_eq!(error.error().code(), etalink_core::ErrorCode::Unavailable);
        // The gate is released: a second call also fails cleanly rather than hangs.
        let error = preview.png("T2", None).await.unwrap_err();
        assert_eq!(error.error().code(), etalink_core::ErrorCode::Unavailable);
    }

    #[tokio::test]
    async fn dropped_requests_neither_free_permits_nor_lose_the_card() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        fn slow(_: &CardStyle, _: &str, _: Option<&str>) -> Result<Vec<u8>, CardError> {
            let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
            PEAK.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![7; 16])
        }
        let preview = Arc::new(LinkPreview::with_renderer(CardStyle::default(), slow));
        let mut doomed = Vec::new();
        for title in ["a", "b"] {
            let preview = Arc::clone(&preview);
            doomed.push(tokio::spawn(async move { preview.png(title, None).await }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for task in &doomed {
            task.abort();
        }
        // Both renders still run; later requests must wait for their permits.
        let mut kept = Vec::new();
        for title in ["c", "d", "e", "f", "g", "h"] {
            let preview = Arc::clone(&preview);
            kept.push(tokio::spawn(async move { preview.png(title, None).await }));
        }
        for task in kept {
            task.await.unwrap().unwrap();
        }
        assert!(PEAK.load(Ordering::SeqCst) <= MAX_CONCURRENT_RENDERS);
        // The aborted requests' cards were cached anyway.
        for title in ["a", "b"] {
            assert!(
                preview.cached(&preview.key(title, None)).is_some(),
                "{title}"
            );
        }
    }

    #[tokio::test]
    async fn rendered_cards_are_cached() {
        let preview = LinkPreview::new(CardStyle::default());
        let first = preview.png("Cached", Some("Text")).await.unwrap();
        let second = preview.png("Cached", Some("Text")).await.unwrap();
        // Both handles share one allocation: a response clones the handle, not
        // the PNG.
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(first, second);
    }

    fn version(preview_image: Option<&str>, entries: &[(&str, &str)]) -> VersionDetail {
        use etalink_core::{
            AccessState, ArtifactId, ArtifactInventory, ArtifactKind, FileId, LifecycleState,
            MediaType, Sha256Digest, Timestamp, VersionId,
        };
        let entries = entries
            .iter()
            .map(|(path, media_type)| InventoryEntry {
                file_id: FileId::generate().unwrap(),
                path: (*path).to_owned(),
                size_bytes: 1,
                sha256: Sha256Digest::parse(&format!("sha256:{}", "0".repeat(64))).unwrap(),
                media_type: MediaType::parse(media_type).unwrap(),
            })
            .collect();
        VersionDetail {
            artifact_id: ArtifactId::generate().unwrap(),
            version_id: VersionId::generate().unwrap(),
            title: "T".to_owned(),
            kind: ArtifactKind::Web,
            entrypoint: None,
            description: None,
            preview_image: preview_image.map(str::to_owned),
            presentation_profile: None,
            state: LifecycleState::Active,
            access_state: AccessState::Public,
            created_at: Timestamp::from_unix_seconds(1).unwrap(),
            size_bytes: 1,
            inventory: ArtifactInventory::new(entries),
        }
    }

    #[test]
    fn the_custom_image_needs_an_exact_png_or_jpeg_inventory_entry() {
        let id = PublicationId::parse("pub_0123456789abcdef0123456789abcdef").unwrap();
        let generated = format!("https://x.test/og/{id}.png");
        let custom = |path: &str| format!("https://x.test/p/seg/{path}");
        for (image, entries, expected) in [
            (
                Some("img/a b.png"),
                vec![("img/a b.png", "image/png")],
                custom("img/a%20b.png"),
            ),
            (
                Some("c.jpg"),
                vec![("c.jpg", "image/jpeg")],
                custom("c.jpg"),
            ),
            // Not an approved type: the generated card.
            (
                Some("c.gif"),
                vec![("c.gif", "image/gif")],
                generated.clone(),
            ),
            (
                Some("t.txt"),
                vec![("t.txt", "text/plain")],
                generated.clone(),
            ),
            // Not in the inventory, or only under another spelling.
            (
                Some("missing.png"),
                vec![("a.png", "image/png")],
                generated.clone(),
            ),
            (
                Some("A.png"),
                vec![("a.png", "image/png")],
                generated.clone(),
            ),
            (None, vec![("a.png", "image/png")], generated.clone()),
        ] {
            let version = version(image, &entries);
            assert_eq!(image_url("https://x.test", "seg", &id, &version), expected);
            assert_eq!(uses_generated_card(&version), expected == generated);
        }
    }

    /// The preview of the stub tests: a fixed theme colour and an optional site name.
    fn stub_preview(site_name: Option<&str>) -> LinkPreview {
        LinkPreview::new(CardStyle {
            background_color: Rgb([0x12, 0x34, 0xab]),
            site_name: site_name.map(str::to_owned),
            ..CardStyle::default()
        })
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The stub body for the test publication, served under `https://x.test`.
    async fn stub_page(
        preview: &LinkPreview,
        version: &VersionDetail,
        artifact_url: Option<&str>,
    ) -> String {
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let links: Vec<String> = artifact_url.map(str::to_owned).into_iter().collect();
        let response = stub_response(preview, "https://x.test", "seg", &id, version, &links, true);
        body_text(response).await
    }

    #[test]
    fn the_theme_colour_is_six_lowercase_digits() {
        let preview = LinkPreview::new(CardStyle {
            background_color: Rgb([0x00, 0x0f, 0xAB]),
            ..CardStyle::default()
        });
        assert_eq!(preview.theme_color(), "#000fab");
    }

    #[tokio::test]
    async fn the_stub_page_with_every_optional_tag() {
        let mut version = version(None, &[]);
        version.description = Some("D".to_owned());
        let page = stub_page(
            &stub_preview(Some("S")),
            &version,
            Some("https://x.test/p/seg/index.html"),
        )
        .await;
        let expected = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>T</title>
<meta name="description" content="D">
<link rel="canonical" href="https://x.test/p/seg/">
<meta name="robots" content="noindex, nofollow, noarchive">
<meta name="theme-color" content="#1234ab">
<meta property="og:type" content="website">
<meta property="og:title" content="T">
<meta property="og:description" content="D">
<meta property="og:url" content="https://x.test/p/seg/">
<meta property="og:site_name" content="S">
<meta property="og:image" content="IMAGE">
<meta property="og:image:width" content="1200">
<meta property="og:image:height" content="630">
<meta property="og:image:type" content="image/png">
<meta property="og:image:alt" content="T">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="T">
<meta name="twitter:description" content="D">
<meta name="twitter:image" content="IMAGE">
<meta name="twitter:image:alt" content="T">
</head><body>
<h1>T</h1>
<p>D</p>
<p><a href="https://x.test/p/seg/index.html">https://x.test/p/seg/index.html</a></p>
</body></html>
"##
        .replace("IMAGE", &format!("https://x.test/og/{PUBLICATION}.png"));
        assert_eq!(page, expected);
    }

    #[tokio::test]
    async fn the_stub_page_without_the_optional_tags() {
        let version = version(None, &[]);
        let page = stub_page(&stub_preview(None), &version, None).await;
        let expected = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>T</title>
<link rel="canonical" href="https://x.test/p/seg/">
<meta name="robots" content="noindex, nofollow, noarchive">
<meta name="theme-color" content="#1234ab">
<meta property="og:type" content="website">
<meta property="og:title" content="T">
<meta property="og:url" content="https://x.test/p/seg/">
<meta property="og:image" content="IMAGE">
<meta property="og:image:width" content="1200">
<meta property="og:image:height" content="630">
<meta property="og:image:type" content="image/png">
<meta property="og:image:alt" content="T">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="T">
<meta name="twitter:image" content="IMAGE">
<meta name="twitter:image:alt" content="T">
</head><body>
<h1>T</h1>
</body></html>
"##
        .replace("IMAGE", &format!("https://x.test/og/{PUBLICATION}.png"));
        assert_eq!(page, expected);
    }

    #[tokio::test]
    async fn a_custom_image_drops_the_card_size_lines_and_keeps_the_alt() {
        let version = version(Some("c.png"), &[("c.png", "image/png")]);
        let page = stub_page(&stub_preview(None), &version, None).await;
        assert!(
            page.contains("<meta property=\"og:image\" content=\"https://x.test/p/seg/c.png\">")
        );
        for line in ["og:image:width", "og:image:height", "og:image:type"] {
            assert!(!page.contains(line), "{line}\n{page}");
        }
        assert!(page.contains("<meta property=\"og:image:alt\" content=\"T\">"));
    }

    #[tokio::test]
    async fn the_stub_escapes_every_text() {
        let mut version = version(None, &[]);
        version.title = "T \"<a>\" & Z".to_owned();
        version.description = Some("D \"<i>\" & Y".to_owned());
        let page = stub_page(
            &stub_preview(Some("S \"<s>\" & X")),
            &version,
            Some("https://x.test/p/seg/\"<f>\"&.html"),
        )
        .await;
        for raw in ["<a>", "<i>", "<s>", "<f>"] {
            assert!(!page.contains(raw), "{raw}\n{page}");
        }
        for escaped in [
            "T &quot;&lt;a&gt;&quot; &amp; Z",
            "D &quot;&lt;i&gt;&quot; &amp; Y",
            "S &quot;&lt;s&gt;&quot; &amp; X",
            "https://x.test/p/seg/&quot;&lt;f&gt;&quot;&amp;.html",
        ] {
            assert!(page.contains(escaped), "{escaped}\n{page}");
        }
    }

    #[tokio::test]
    async fn the_stub_response_keeps_the_public_headers() {
        let version = version(None, &[]);
        let preview = stub_preview(None);
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let response = stub_response(&preview, "https://x.test", "seg", &id, &version, &[], true);
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(
            headers[header::CONTENT_SECURITY_POLICY],
            "sandbox allow-downloads; default-src 'none'"
        );
        assert_eq!(headers[header::VARY], VARY_VALUE);
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert!(headers.get(header::ETAG).is_none());
        let length = headers[header::CONTENT_LENGTH].to_str().unwrap().to_owned();
        let body = body_text(response).await;
        assert_eq!(length, body.len().to_string());
    }

    #[tokio::test]
    async fn a_head_request_sends_the_length_without_a_body() {
        let version = version(None, &[]);
        let preview = stub_preview(None);
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let response = stub_response(&preview, "https://x.test", "seg", &id, &version, &[], false);
        let length = response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .to_owned();
        let full = stub_page(&preview, &version, None).await;
        assert_eq!(length, full.len().to_string());
        assert!(body_text(response).await.is_empty());
    }
}
