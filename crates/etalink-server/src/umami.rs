//! Optional forwarding of counted link opens to Umami
//! (`[public.view_counts.umami]`).
//!
//! What is sent. Every open that [`crate::views`] counts as a view (a browser,
//! never a preview service or another automated client) becomes one Umami
//! page view, posted to a loopback `/api/send` endpoint with the visitor's
//! address and user agent, so Umami can derive location, device, and its own
//! session. The address is not stored by Umami, only what it derives.
//!
//! What is not sent. A publication identifier is a bearer capability, so the
//! page URL carries a short hash of it instead: `/p/{slug}-{tag}/`. Of the
//! query only the five `utm_*` parameters pass. The referrer is cut to its
//! origin and path, and dropped when it is this site or not an absolute
//! `http(s)` URL. A referrer or `utm_*` value that holds anything shaped like
//! a publication identifier is dropped too: an uploaded page can loosen its
//! own referrer policy, and anyone can put a link into a tag.
//!
//! Never on the request path. A handler only offers an event to a bounded
//! channel and drops it when the channel is full. One background task posts
//! the events in order over one kept-alive connection, each with a deadline.
//! A failed post is dropped and logged without any identifier, once per
//! outage; events dropped from a full queue are logged as a count.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Request, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use etalink_core::{PublicationId, Timestamp};

/// Validated `[public.view_counts.umami]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UmamiConfig {
    /// Loopback socket of the Umami server.
    pub address: SocketAddr,
    /// Path of the collect endpoint, normally `/api/send`.
    pub path: String,
    /// Umami website ID, a lowercase UUID.
    pub website_id: String,
}

impl UmamiConfig {
    /// Parses and validates the table's values.
    ///
    /// The endpoint must be a plain `http` URL whose host is a literal
    /// loopback address: the posts carry visitor addresses, so they must not
    /// leave the machine, and a literal needs no resolver.
    pub fn parse(endpoint: &str, website_id: &str) -> Result<Self, String> {
        let uri: Uri = endpoint
            .parse()
            .map_err(|_| "public.view_counts.umami.endpoint must be a URL".to_owned())?;
        let loopback = || {
            "public.view_counts.umami.endpoint must be http:// on a literal loopback address \
             with a port, for example http://127.0.0.1:3003/api/send"
                .to_owned()
        };
        if uri.scheme_str() != Some("http") || uri.query().is_some() {
            return Err(loopback());
        }
        let authority = uri.authority().ok_or_else(loopback)?;
        let host = authority.host();
        let ip: IpAddr = host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host)
            .parse()
            .map_err(|_| loopback())?;
        let port = authority.port_u16().ok_or_else(loopback)?;
        if !etalink_core::net::is_loopback(ip) || authority.as_str().contains('@') {
            return Err(loopback());
        }
        let path = match uri.path() {
            "" | "/" => "/api/send".to_owned(),
            path => path.to_owned(),
        };
        if !is_uuid(website_id) {
            return Err(
                "public.view_counts.umami.website_id must be a lowercase UUID, as Umami shows it"
                    .to_owned(),
            );
        }
        Ok(Self {
            address: SocketAddr::new(ip, port),
            path,
            website_id: website_id.to_owned(),
        })
    }
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
        })
}

/// Events waiting for the sender. Beyond this, events are dropped.
const QUEUE: usize = 1024;

/// Deadline of one post, connection included.
const SEND_TIMEOUT: Duration = Duration::from_secs(3);

/// Longest `User-Agent` sent, like the visitor key in [`crate::views`].
const MAX_AGENT_BYTES: usize = 512;

/// Longest referrer and `utm_*` value sent.
const MAX_REFERRER_BYTES: usize = 500;
const MAX_UTM_VALUE_BYTES: usize = 200;

/// Longest public host Umami accepts as `hostname`.
pub(crate) const MAX_HOSTNAME_BYTES: usize = 100;

/// The query parameters Umami reads for campaigns.
const UTM_KEYS: [&str; 5] = [
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
];

/// What the public viewer knows about the opened page.
pub(crate) struct Page<'a> {
    /// The canonical `{slug}-{publicationId}` segment.
    pub(crate) canonical: &'a str,
    /// Title the link was created with.
    pub(crate) title: &'a str,
    /// The request URI, for its query.
    pub(crate) uri: &'a Uri,
}

/// The handle the view counter forwards through.
pub(crate) struct Forwarder {
    sender: mpsc::Sender<Vec<u8>>,
    website_id: String,
    /// The public origin's authority, which Umami files page views under.
    hostname: String,
    /// The same without a port, to recognize this site in a referrer.
    own_host: String,
    /// Events dropped because the queue was full, not yet logged.
    dropped: Arc<AtomicU64>,
}

impl Forwarder {
    /// Starts the sender task. Needs a Tokio runtime. `hostname` is the
    /// public origin's authority (host, and port when it has one).
    pub(crate) fn start(config: &UmamiConfig, hostname: String) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(run(config.clone(), receiver, dropped.clone()));
        Self::new(sender, config.website_id.clone(), hostname, dropped)
    }

    fn new(
        sender: mpsc::Sender<Vec<u8>>,
        website_id: String,
        hostname: String,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        let own_host = hostname.parse::<axum::http::uri::Authority>().map_or_else(
            |_| hostname.clone(),
            |authority| authority.host().to_owned(),
        );
        Self {
            sender,
            website_id,
            hostname,
            own_host,
            dropped,
        }
    }

    /// Offers one counted view. Never waits.
    pub(crate) fn forward(
        &self,
        page: &Page<'_>,
        publication_id: &PublicationId,
        headers: &HeaderMap,
        address: Option<IpAddr>,
        at: Timestamp,
    ) {
        let Some(agent) = headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|agent| truncate(agent, MAX_AGENT_BYTES))
            .filter(|agent| !agent.is_empty())
        else {
            // Umami refuses an event without a user agent.
            return;
        };
        let mut payload = serde_json::json!({
            "website": self.website_id,
            "hostname": self.hostname,
            "url": page_url(page, publication_id),
            "title": page.title,
            "userAgent": agent,
            "timestamp": at.unix_seconds(),
        });
        let fields = payload.as_object_mut().expect("an object literal");
        if let Some(referrer) = referrer(headers, &self.own_host) {
            fields.insert("referrer".to_owned(), referrer.into());
        }
        if let Some(language) = language(headers) {
            fields.insert("language".to_owned(), language.into());
        }
        // A loopback address is the proxy's, not the visitor's.
        if let Some(address) = address.filter(|ip| !etalink_core::net::is_loopback(*ip)) {
            fields.insert("ip".to_owned(), address.to_string().into());
        }
        let event = serde_json::json!({ "type": "event", "payload": payload });
        // A full queue drops the event: forwarding must never slow a response.
        if self
            .sender
            .try_send(event.to_string().into_bytes())
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `/p/{slug}-{tag}/`, plus the `utm_*` parameters of the request.
fn page_url(page: &Page<'_>, publication_id: &PublicationId) -> String {
    let tag = page_tag(publication_id);
    let slug = page
        .canonical
        .strip_suffix(publication_id.as_str())
        .unwrap_or("");
    let mut url = format!("/p/{slug}{tag}/");
    let utm = utm_query(page.uri);
    if !utm.is_empty() {
        url.push('?');
        url.push_str(&utm);
    }
    url
}

/// Twelve hex digits of a domain-separated SHA-256: tells links apart in
/// Umami without revealing the capability, which carries 128 random bits.
fn page_tag(publication_id: &PublicationId) -> String {
    // The label keeps the project's former name: changing it would give every
    // Publication a new page in Umami and split its history.
    let digest = Sha256::new()
        .chain_update(b"artifact-sharing umami page\0")
        .chain_update(publication_id.as_str().as_bytes())
        .finalize();
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The request's `utm_*` pairs, still percent-encoded as sent, in order.
fn utm_query(uri: &Uri) -> String {
    let Some(query) = uri.query() else {
        return String::new();
    };
    query
        .split('&')
        .filter(|pair| {
            pair.split_once('=').is_some_and(|(key, value)| {
                UTM_KEYS.contains(&key)
                    && !value.is_empty()
                    && value.len() <= MAX_UTM_VALUE_BYTES
                    && !names_a_publication(value)
            })
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// The `Referer`, cut to scheme, host, and path, when it is an absolute
/// `http(s)` URL of another site.
fn referrer(headers: &HeaderMap, own_host: &str) -> Option<String> {
    let value = headers.get(header::REFERER)?.to_str().ok()?;
    let uri: Uri = value.parse().ok()?;
    let scheme = uri.scheme_str().filter(|s| *s == "https" || *s == "http")?;
    let authority = uri.authority()?;
    if authority.host().eq_ignore_ascii_case(own_host)
        || authority.as_str().contains('@')
        || names_a_publication(uri.path())
    {
        return None;
    }
    let referrer = format!("{scheme}://{}{}", authority.host(), uri.path());
    (referrer.len() <= MAX_REFERRER_BYTES).then_some(referrer)
}

/// True when `text`, percent-decoded and in any case, holds `pub_`: the shape
/// of a publication identifier, from this server or an alias of it.
fn names_a_publication(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                index += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    decoded
        .to_ascii_lowercase()
        .windows(4)
        .any(|w| w == b"pub_")
}

/// The first language of `Accept-Language`, when it looks like a tag.
fn language(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::ACCEPT_LANGUAGE)?.to_str().ok()?;
    let first = value.split([',', ';']).next()?.trim();
    (!first.is_empty()
        && first != "*"
        && first.len() <= 35
        && first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    .then(|| first.to_owned())
}

fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The sender task: posts events one by one over a kept-alive connection.
async fn run(config: UmamiConfig, mut receiver: mpsc::Receiver<Vec<u8>>, dropped: Arc<AtomicU64>) {
    let mut failing = false;
    let mut connection = None;
    while let Some(body) = receiver.recv().await {
        let body = Bytes::from(body);
        let reused = connection
            .as_ref()
            .is_some_and(|open: &Connection| !open.is_closed());
        let mut result = send(&config, &mut connection, body.clone()).await;
        if result.is_err() && reused {
            // A kept-alive connection Umami closed meanwhile: one fresh try.
            connection = None;
            result = send(&config, &mut connection, body).await;
        }
        let error = result.err();
        if error.is_some() {
            connection = None;
        }
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            tracing::warn!(count = lost, "Umami page views dropped: the queue was full");
        }
        match (error, failing) {
            (Some(kind), false) => {
                tracing::warn!(error = kind, "Umami page views are being dropped");
                failing = true;
            }
            (None, true) => {
                tracing::info!("Umami page views are delivered again");
                failing = false;
            }
            _ => {}
        }
    }
}

type Connection = SendRequest<Full<Bytes>>;

/// One `POST` within [`SEND_TIMEOUT`], connecting first when there is no open
/// connection. The error is a short kind, never a URL or a body.
async fn send(
    config: &UmamiConfig,
    connection: &mut Option<Connection>,
    body: Bytes,
) -> Result<(), &'static str> {
    tokio::time::timeout(SEND_TIMEOUT, post(config, connection, body))
        .await
        .unwrap_or(Err("timeout"))
}

async fn post(
    config: &UmamiConfig,
    connection: &mut Option<Connection>,
    body: Bytes,
) -> Result<(), &'static str> {
    if connection.as_ref().is_none_or(SendRequest::is_closed) {
        *connection = Some(connect(config).await?);
    }
    let sender = connection.as_mut().ok_or("connect")?;
    sender.ready().await.map_err(|_| "send")?;
    // Umami reads the visitor's user agent from the payload; this one names us.
    let request = Request::post(config.path.as_str())
        .header(header::HOST, config.address.to_string())
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, "etalink")
        .body(Full::new(body))
        .map_err(|_| "request")?;
    let response = sender.send_request(request).await.map_err(|_| "send")?;
    let ok = response.status().is_success();
    // Reading the small answer to its end frees the connection for the next.
    response.into_body().collect().await.map_err(|_| "body")?;
    if ok { Ok(()) } else { Err("status") }
}

async fn connect(config: &UmamiConfig) -> Result<Connection, &'static str> {
    let stream = tokio::net::TcpStream::connect(config.address)
        .await
        .map_err(|_| "connect")?;
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "handshake")?;
    // The connection ends when its sender is dropped or Umami closes it.
    tokio::spawn(connection);
    Ok(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLICATION: &str = "pub_0123456789abcdef0123456789abcdef";
    const WEBSITE: &str = "a0f1138c-9673-480d-8f1e-c26ff2dfe4cb";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn the_endpoint_must_be_plain_http_on_a_loopback_literal() {
        let ok = UmamiConfig::parse("http://127.0.0.1:3003/api/send", WEBSITE).unwrap();
        assert_eq!(ok.address, "127.0.0.1:3003".parse().unwrap());
        assert_eq!(ok.path, "/api/send");
        assert_eq!(
            UmamiConfig::parse("http://[::1]:3003", WEBSITE)
                .unwrap()
                .path,
            "/api/send"
        );
        for bad in [
            "https://127.0.0.1:3003/api/send",
            "http://localhost:3003/api/send",
            "http://203.0.113.7:3003/api/send",
            "http://127.0.0.1/api/send",
            "http://127.0.0.1:3003/api/send?x=1",
            "http://user@127.0.0.1:3003/api/send",
            "not a url",
        ] {
            assert!(UmamiConfig::parse(bad, WEBSITE).is_err(), "{bad}");
        }
        for bad in ["", "A0F1138C-9673-480D-8F1E-C26FF2DFE4CB", "a0f1138c96734"] {
            assert!(
                UmamiConfig::parse("http://127.0.0.1:3003/api/send", bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_page_url_hides_the_capability_and_keeps_only_utm() {
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let canonical = format!("colokan-tebet-{PUBLICATION}");
        let uri: Uri = format!(
            "/p/{canonical}/?utm_source=threads&token=secret&utm_campaign=a%20b&utm_term=&x"
        )
        .parse()
        .unwrap();
        let page = Page {
            canonical: &canonical,
            title: "Colokan Tebet",
            uri: &uri,
        };
        let url = page_url(&page, &id);
        let tag = page_tag(&id);
        assert_eq!(tag.len(), 12);
        assert_eq!(
            url,
            format!("/p/colokan-tebet-{tag}/?utm_source=threads&utm_campaign=a%20b")
        );
        assert!(!url.contains("0123456789abcdef"));
        // A title without a slug.
        let bare = Page {
            canonical: PUBLICATION,
            title: "",
            uri: &"/p/x/".parse().unwrap(),
        };
        assert_eq!(page_url(&bare, &id), format!("/p/{tag}/"));
    }

    #[test]
    fn the_referrer_is_cut_to_origin_and_path() {
        let own = "share.example.com";
        let cut = |value: &str| referrer(&headers(&[("referer", value)]), own);
        assert_eq!(
            cut("https://t.co/abc?amp=1#x").as_deref(),
            Some("https://t.co/abc")
        );
        assert_eq!(
            cut("https://l.threads.com/").as_deref(),
            Some("https://l.threads.com/")
        );
        assert_eq!(cut("https://share.example.com/p/other/"), None);
        assert_eq!(cut("https://SHARE.example.com/"), None);
        assert_eq!(cut("android-app://com.example/"), None);
        assert_eq!(cut("/relative"), None);
        assert_eq!(cut("https://user:pw@example.org/"), None);
        assert_eq!(referrer(&HeaderMap::new(), own), None);
    }

    #[test]
    fn anything_shaped_like_a_publication_is_dropped() {
        assert!(names_a_publication("pub_0123"));
        assert!(names_a_publication(
            "https%3A%2F%2Fshare.example.com%2Fp%2Fx-PUB%5F0123"
        ));
        assert!(names_a_publication("x-Pub_ab"));
        assert!(!names_a_publication("public%20launch"));
        assert!(!names_a_publication("100%"));
        let uri: Uri = "/p/x/?utm_source=threads&utm_content=x-pub_0123&utm_term=pub%5Fab"
            .parse()
            .unwrap();
        assert_eq!(utm_query(&uri), "utm_source=threads");
        let leaked = headers(&[("referer", "https://alias.example.net/p/a-pub_0123/")]);
        assert_eq!(referrer(&leaked, "share.example.com"), None);
    }

    #[test]
    fn a_ported_public_origin_still_recognizes_its_own_referrer() {
        let (sender, mut receiver) = mpsc::channel(4);
        let forwarder = Forwarder::new(
            sender,
            WEBSITE.to_owned(),
            "share.example.com:8443".to_owned(),
            Arc::new(AtomicU64::new(0)),
        );
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let uri: Uri = format!("/p/{PUBLICATION}/").parse().unwrap();
        let page = Page {
            canonical: PUBLICATION,
            title: "",
            uri: &uri,
        };
        forwarder.forward(
            &page,
            &id,
            &headers(&[
                ("user-agent", "Mozilla/5.0"),
                ("referer", "https://share.example.com:8443/p/other/"),
            ]),
            None,
            Timestamp::from_unix_seconds(1_800_000_000).unwrap(),
        );
        let event: serde_json::Value =
            serde_json::from_slice(&receiver.try_recv().unwrap()).unwrap();
        assert!(event["payload"].get("referrer").is_none(), "{event}");
        assert_eq!(event["payload"]["hostname"], "share.example.com:8443");
    }

    #[test]
    fn a_full_queue_is_counted() {
        let (forwarder, _receiver) = forwarder();
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let uri: Uri = format!("/p/{PUBLICATION}/").parse().unwrap();
        let page = Page {
            canonical: PUBLICATION,
            title: "",
            uri: &uri,
        };
        let at = Timestamp::from_unix_seconds(1_800_000_000).unwrap();
        for _ in 0..6 {
            forwarder.forward(
                &page,
                &id,
                &headers(&[("user-agent", "Mozilla/5.0")]),
                None,
                at,
            );
        }
        // The test queue holds four.
        assert_eq!(forwarder.dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn the_language_is_the_first_tag() {
        let first = |value: &str| language(&headers(&[("accept-language", value)]));
        assert_eq!(first("id-ID,id;q=0.9,en;q=0.8").as_deref(), Some("id-ID"));
        assert_eq!(first("en;q=0.5").as_deref(), Some("en"));
        assert_eq!(first("*"), None);
        assert_eq!(first("<script>"), None);
    }

    fn forwarder() -> (Forwarder, mpsc::Receiver<Vec<u8>>) {
        let (sender, receiver) = mpsc::channel(4);
        (
            Forwarder::new(
                sender,
                WEBSITE.to_owned(),
                "share.example.com".to_owned(),
                Arc::new(AtomicU64::new(0)),
            ),
            receiver,
        )
    }

    #[test]
    fn an_event_carries_the_visitor_but_never_the_capability() {
        let (forwarder, mut receiver) = forwarder();
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let canonical = format!("report-{PUBLICATION}");
        let uri: Uri = format!("/p/{canonical}/?utm_source=x").parse().unwrap();
        let page = Page {
            canonical: &canonical,
            title: "Report",
            uri: &uri,
        };
        let at = Timestamp::from_unix_seconds(1_800_000_000).unwrap();
        forwarder.forward(
            &page,
            &id,
            &headers(&[
                ("user-agent", "Mozilla/5.0 Firefox/140.0"),
                ("referer", "https://t.co/abc"),
                ("accept-language", "id-ID,id"),
            ]),
            Some("203.0.113.7".parse().unwrap()),
            at,
        );
        let body = String::from_utf8(receiver.try_recv().unwrap()).unwrap();
        assert!(!body.contains(PUBLICATION), "{body}");
        let event: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(event["type"], "event");
        let payload = &event["payload"];
        assert_eq!(payload["website"], WEBSITE);
        assert_eq!(payload["hostname"], "share.example.com");
        assert_eq!(payload["title"], "Report");
        assert_eq!(payload["ip"], "203.0.113.7");
        assert_eq!(payload["userAgent"], "Mozilla/5.0 Firefox/140.0");
        assert_eq!(payload["referrer"], "https://t.co/abc");
        assert_eq!(payload["language"], "id-ID");
        assert_eq!(payload["timestamp"], 1_800_000_000);
        assert_eq!(
            payload["url"],
            format!("/p/report-{}/?utm_source=x", page_tag(&id))
        );

        // A loopback address is left out; no user agent, no event.
        forwarder.forward(
            &page,
            &id,
            &headers(&[("user-agent", "Mozilla/5.0")]),
            Some("127.0.0.1".parse().unwrap()),
            at,
        );
        let body = receiver.try_recv().unwrap();
        let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(event["payload"].get("ip").is_none());
        forwarder.forward(&page, &id, &HeaderMap::new(), None, at);
        assert!(receiver.try_recv().is_err());
    }
}
