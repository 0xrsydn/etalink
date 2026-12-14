//! Optional view counts of public links (`[public.view_counts]`).
//!
//! What counts. Only an open of a publication's root (`/p/{canonical}/`) with
//! `GET` that the viewer answers with the page, a `304`, or the redirect of a
//! data-viewer version. Files under the root, `HEAD`, range requests,
//! redirects to the canonical segment, failures, and prefetches are not
//! counted. [`crate::preview::classify_opener`] then sorts the request: a
//! browser is a view, a known link preview service is a preview, and any other
//! automated client is not counted.
//!
//! Visitors. Distinct visitors are estimated in memory: the background task
//! keeps, for the current UTC day, a random salt and the set of
//! `sha256(salt ‖ publication ‖ address ‖ user agent)` it has seen. At the day
//! change both are dropped, so neither a hash, an address, nor a user agent is
//! ever written anywhere. A restart forgets the day's set, so a visitor seen
//! before it counts again after it. The address is the peer address, or, from
//! a loopback peer only, the header named by `client_ip_header`.
//!
//! Never on the request path. A handler only offers an event to a bounded
//! channel and drops it when the channel is full. The background task adds the
//! counts to the metadata store in batches; a failed batch is logged without
//! any identifier and dropped. A publication identifier is a bearer capability,
//! so nothing here logs one.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

use etalink_core::{FileId, PublicationId, Timestamp};
use etalink_db::{MetadataStore, ViewTally};

use crate::preview::{self, Opener};
use crate::umami::{self, Forwarder, Page, UmamiConfig};

/// Validated `[public.view_counts]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewCountConfig {
    /// Header that carries the visitor's address from a loopback proxy.
    pub client_ip_header: Option<HeaderName>,
    /// `[public.view_counts.umami]`: also post every counted view to Umami.
    pub umami: Option<UmamiConfig>,
}

/// Events waiting for the background task. Beyond this, events are dropped.
const QUEUE: usize = 4096;

/// How often pending counts are written.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Visitor keys kept for one day. Beyond this, further visitors that day are
/// not counted as distinct, so the estimate errs low instead of using more
/// memory.
const MAX_VISITOR_KEYS: usize = 1_000_000;

/// Longest `User-Agent` prefix that enters a visitor key.
const MAX_AGENT_BYTES: usize = 512;

/// Seconds in a UTC day.
const DAY_SECONDS: i64 = 86_400;

/// The TCP peer of a request, when the connection loop recorded it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Peer(pub(crate) Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(address)| *address),
        ))
    }
}

/// The handle the public viewer counts through.
pub(crate) struct ViewCounter {
    sender: mpsc::Sender<Message>,
    client_ip_header: Option<HeaderName>,
    forwarder: Option<Forwarder>,
}

enum Message {
    Open(Open),
    Flush(oneshot::Sender<()>),
}

struct Open {
    publication_id: PublicationId,
    at: Timestamp,
    who: Who,
}

enum Who {
    Person {
        address: Option<IpAddr>,
        agent: Vec<u8>,
    },
    Preview,
}

impl ViewCounter {
    /// Starts the background task, and the Umami sender when configured.
    /// Needs a Tokio runtime. `hostname` is the public origin's host.
    pub(crate) fn start(
        config: &ViewCountConfig,
        metadata: Arc<dyn MetadataStore>,
        hostname: &str,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE);
        tokio::spawn(run(metadata, receiver));
        Self {
            sender,
            client_ip_header: config.client_ip_header.clone(),
            forwarder: config
                .umami
                .as_ref()
                .map(|umami| umami::Forwarder::start(umami, hostname.to_owned())),
        }
    }

    /// Offers one answered request for a publication root. Decides whether it
    /// counts and never waits. A counted view is also forwarded to Umami when
    /// that is configured.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe(
        &self,
        method: &Method,
        headers: &HeaderMap,
        peer: Peer,
        publication_id: &PublicationId,
        page: &Page<'_>,
        status: StatusCode,
        at: Timestamp,
    ) {
        if *method != Method::GET
            || headers.contains_key(header::RANGE)
            || !matches!(
                status,
                StatusCode::OK | StatusCode::NOT_MODIFIED | StatusCode::TEMPORARY_REDIRECT
            )
            || preview::is_prefetch(headers)
        {
            return;
        }
        let who = match preview::classify_opener(headers) {
            Opener::Person => {
                let address = self.client_address(headers, peer);
                if let Some(forwarder) = &self.forwarder {
                    forwarder.forward(page, publication_id, headers, address, at);
                }
                Who::Person {
                    address,
                    agent: headers
                        .get(header::USER_AGENT)
                        .map(|agent| {
                            let bytes = agent.as_bytes();
                            bytes[..bytes.len().min(MAX_AGENT_BYTES)].to_vec()
                        })
                        .unwrap_or_default(),
                }
            }
            Opener::Preview => Who::Preview,
            Opener::Automated => return,
        };
        // A full queue drops the event: counting must never slow a response.
        let _ = self.sender.try_send(Message::Open(Open {
            publication_id: publication_id.clone(),
            at,
            who,
        }));
    }

    /// Writes every pending count and waits until it is written. Used at
    /// shutdown and by tests.
    pub(crate) async fn flush(&self) {
        let (ack, done) = oneshot::channel();
        if self.sender.send(Message::Flush(ack)).await.is_ok() {
            let _ = done.await;
        }
    }

    /// The visitor's address: from the configured header when the peer is a
    /// loopback proxy and the header holds one address, else the peer's.
    fn client_address(&self, headers: &HeaderMap, peer: Peer) -> Option<IpAddr> {
        let peer = peer.0?.ip();
        if let Some(name) = &self.client_ip_header
            && etalink_core::net::is_loopback(peer)
            && let Some(address) = headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.trim().parse::<IpAddr>().ok())
        {
            return Some(address);
        }
        Some(peer)
    }
}

/// The background task: tallies events and writes them in batches.
async fn run(metadata: Arc<dyn MetadataStore>, mut receiver: mpsc::Receiver<Message>) {
    let mut tally = Tally::new();
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            message = receiver.recv() => match message {
                Some(Message::Open(open)) => tally.add(open),
                Some(Message::Flush(ack)) => {
                    write(&*metadata, &mut tally).await;
                    let _ = ack.send(());
                }
                None => {
                    write(&*metadata, &mut tally).await;
                    return;
                }
            },
            _ = ticker.tick() => write(&*metadata, &mut tally).await,
        }
    }
}

async fn write(metadata: &dyn MetadataStore, tally: &mut Tally) {
    let batch = tally.take();
    if batch.is_empty() {
        return;
    }
    if let Err(error) = metadata.record_publication_views(&batch).await {
        // The counts are dropped: they are an estimate, and holding them
        // would let a broken store grow this task without bound.
        tracing::warn!(code = %error.code(), "view counts could not be written");
    }
}

#[derive(Default)]
struct Pending {
    views: u64,
    visitors: u64,
    previews: u64,
    last_viewed_at: Option<Timestamp>,
}

/// Counts not yet written, and the current day's visitor keys.
struct Tally {
    pending: HashMap<(PublicationId, i64), Pending>,
    day: Option<i64>,
    salt: [u8; 32],
    seen: HashSet<[u8; 32]>,
    full_reported: bool,
}

impl Tally {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            day: None,
            salt: new_salt(),
            seen: HashSet::new(),
            full_reported: false,
        }
    }

    fn add(&mut self, open: Open) {
        let day = open.at.unix_seconds().div_euclid(DAY_SECONDS) * DAY_SECONDS;
        // A new day forgets the previous day's visitors and salt. An event
        // stamped before the current day (a race at midnight) still counts as
        // an open, but never as a new visitor.
        let current = match self.day {
            Some(current) if day < current => false,
            Some(current) if day == current => true,
            _ => {
                self.day = Some(day);
                self.salt = new_salt();
                self.seen = HashSet::new();
                self.full_reported = false;
                true
            }
        };
        let new_visitor = match &open.who {
            Who::Person { address, agent } if current => {
                let key = visitor_key(&self.salt, &open.publication_id, *address, agent);
                if self.seen.contains(&key) {
                    false
                } else if self.seen.len() >= MAX_VISITOR_KEYS {
                    if !self.full_reported {
                        tracing::warn!(
                            "too many visitors today to tell apart; the estimate is low"
                        );
                        self.full_reported = true;
                    }
                    false
                } else {
                    self.seen.insert(key);
                    true
                }
            }
            _ => false,
        };
        let pending = self.pending.entry((open.publication_id, day)).or_default();
        match open.who {
            Who::Person { .. } => {
                pending.views += 1;
                pending.visitors += u64::from(new_visitor);
                pending.last_viewed_at = Some(
                    pending
                        .last_viewed_at
                        .map_or(open.at, |last| last.max(open.at)),
                );
            }
            Who::Preview => pending.previews += 1,
        }
    }

    fn take(&mut self) -> Vec<ViewTally> {
        let mut batch = Vec::with_capacity(self.pending.len());
        for ((publication_id, day), pending) in self.pending.drain() {
            let Ok(day) = Timestamp::from_unix_seconds(day) else {
                continue;
            };
            batch.push(ViewTally {
                publication_id,
                day,
                views: pending.views,
                visitors: pending.visitors,
                previews: pending.previews,
                last_viewed_at: pending.last_viewed_at,
            });
        }
        batch
    }
}

/// A fresh random salt, from two operating-system random identifiers.
fn new_salt() -> [u8; 32] {
    let mut hasher = Sha256::new();
    for _ in 0..2 {
        // An identifier is 128 random bits. Without randomness the salt is
        // still unknown outside this process, but predictable: log it.
        match FileId::generate() {
            Ok(id) => hasher.update(id.as_str().as_bytes()),
            Err(_) => {
                tracing::warn!("operating-system randomness unavailable for the visitor salt")
            }
        }
    }
    hasher.finalize().into()
}

fn visitor_key(
    salt: &[u8; 32],
    publication_id: &PublicationId,
    address: Option<IpAddr>,
    agent: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    // Length prefixes keep the fields from running into each other.
    for field in [
        publication_id.as_str().as_bytes(),
        address
            .map(|address| address.to_string())
            .unwrap_or_default()
            .as_bytes(),
        agent,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLICATION: &str = "pub_0123456789abcdef0123456789abcdef";

    fn open(at: i64, who: Who) -> Open {
        Open {
            publication_id: PublicationId::parse(PUBLICATION).unwrap(),
            at: Timestamp::from_unix_seconds(at).unwrap(),
            who,
        }
    }

    fn person(address: &str, agent: &str) -> Who {
        Who::Person {
            address: Some(address.parse().unwrap()),
            agent: agent.as_bytes().to_vec(),
        }
    }

    fn totals(tally: &mut Tally) -> Vec<(i64, u64, u64, u64, Option<i64>)> {
        let mut rows: Vec<_> = tally
            .take()
            .into_iter()
            .map(|row| {
                (
                    row.day.unix_seconds(),
                    row.views,
                    row.visitors,
                    row.previews,
                    row.last_viewed_at.map(Timestamp::unix_seconds),
                )
            })
            .collect();
        rows.sort_unstable();
        rows
    }

    #[test]
    fn a_visitor_counts_once_a_day_and_again_the_next_day() {
        let day = 1_800_000_000 / DAY_SECONDS * DAY_SECONDS;
        let mut tally = Tally::new();
        tally.add(open(day + 10, person("203.0.113.7", "Browser A")));
        tally.add(open(day + 20, person("203.0.113.7", "Browser A")));
        tally.add(open(day + 30, person("203.0.113.7", "Browser B")));
        tally.add(open(day + 40, person("198.51.100.1", "Browser A")));
        tally.add(open(day + 50, Who::Preview));
        assert_eq!(totals(&mut tally), vec![(day, 4, 3, 1, Some(day + 40))]);
        // Written batches do not forget the day's visitors.
        tally.add(open(day + 60, person("203.0.113.7", "Browser A")));
        assert_eq!(totals(&mut tally), vec![(day, 1, 0, 0, Some(day + 60))]);
        // The next day starts a new set with a new salt.
        let next = day + DAY_SECONDS;
        tally.add(open(next + 1, person("203.0.113.7", "Browser A")));
        assert_eq!(totals(&mut tally), vec![(next, 1, 1, 0, Some(next + 1))]);
        // A late event of the previous day counts as an open only.
        tally.add(open(day + 70, person("192.0.2.9", "Browser C")));
        assert_eq!(totals(&mut tally), vec![(day, 1, 0, 0, Some(day + 70))]);
    }

    #[test]
    fn a_preview_day_has_no_last_view() {
        let mut tally = Tally::new();
        tally.add(open(DAY_SECONDS * 3 + 5, Who::Preview));
        assert_eq!(totals(&mut tally), vec![(DAY_SECONDS * 3, 0, 0, 1, None)]);
    }

    #[test]
    fn visitor_keys_differ_by_salt_and_field() {
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let address = Some("203.0.113.7".parse().unwrap());
        let salt = new_salt();
        let key = visitor_key(&salt, &id, address, b"agent");
        assert_eq!(key, visitor_key(&salt, &id, address, b"agent"));
        assert_ne!(key, visitor_key(&new_salt(), &id, address, b"agent"));
        assert_ne!(key, visitor_key(&salt, &id, None, b"agent"));
        assert_ne!(key, visitor_key(&salt, &id, address, b"agent2"));
    }

    fn test_counter(header: Option<&str>) -> (ViewCounter, mpsc::Receiver<Message>) {
        let (sender, receiver) = mpsc::channel(8);
        (
            ViewCounter {
                sender,
                client_ip_header: header
                    .map(|name| HeaderName::from_bytes(name.as_bytes()).unwrap()),
                forwarder: None,
            },
            receiver,
        )
    }

    #[test]
    fn the_address_header_is_trusted_only_from_loopback() {
        let (counter, _receiver) = test_counter(Some("artifact-client-ip"));
        let mut headers = HeaderMap::new();
        headers.insert("artifact-client-ip", "203.0.113.7".parse().unwrap());
        let loopback = Peer(Some("127.0.0.1:40000".parse().unwrap()));
        let remote = Peer(Some("198.51.100.1:40000".parse().unwrap()));
        assert_eq!(
            counter.client_address(&headers, loopback),
            Some("203.0.113.7".parse().unwrap())
        );
        assert_eq!(
            counter.client_address(&headers, remote),
            Some("198.51.100.1".parse().unwrap())
        );
        // Not one address: the peer's.
        headers.insert(
            "artifact-client-ip",
            "203.0.113.7, 10.0.0.1".parse().unwrap(),
        );
        assert_eq!(
            counter.client_address(&headers, loopback),
            Some("127.0.0.1".parse().unwrap())
        );
        // Without a configured header it is never read.
        let (plain, _receiver) = test_counter(None);
        headers.insert("artifact-client-ip", "203.0.113.7".parse().unwrap());
        assert_eq!(
            plain.client_address(&headers, loopback),
            Some("127.0.0.1".parse().unwrap())
        );
        assert_eq!(plain.client_address(&headers, Peer(None)), None);
    }

    #[test]
    fn only_successful_page_opens_are_offered() {
        let (counter, mut receiver) = test_counter(None);
        let id = PublicationId::parse(PUBLICATION).unwrap();
        let at = Timestamp::from_unix_seconds(1_800_000_000).unwrap();
        let browser = |extra: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/140.0"
                    .parse()
                    .unwrap(),
            );
            headers.insert("sec-fetch-mode", "navigate".parse().unwrap());
            headers.insert("sec-fetch-dest", "document".parse().unwrap());
            for (name, value) in extra {
                headers.insert(*name, value.parse().unwrap());
            }
            headers
        };
        let peer = Peer(None);
        let uri: axum::http::Uri = format!("/p/{PUBLICATION}/").parse().unwrap();
        let page = Page {
            canonical: PUBLICATION,
            title: "",
            uri: &uri,
        };
        let mut offered = |method: Method, headers: HeaderMap, status: StatusCode| {
            counter.observe(&method, &headers, peer, &id, &page, status, at);
            receiver.try_recv().is_ok()
        };
        assert!(offered(Method::GET, browser(&[]), StatusCode::OK));
        assert!(offered(Method::GET, browser(&[]), StatusCode::NOT_MODIFIED));
        assert!(offered(
            Method::GET,
            browser(&[]),
            StatusCode::TEMPORARY_REDIRECT
        ));
        assert!(!offered(Method::HEAD, browser(&[]), StatusCode::OK));
        assert!(!offered(
            Method::GET,
            browser(&[("range", "bytes=0-")]),
            StatusCode::PARTIAL_CONTENT
        ));
        assert!(!offered(
            Method::GET,
            browser(&[("range", "bytes=0-")]),
            StatusCode::OK
        ));
        assert!(!offered(Method::GET, browser(&[]), StatusCode::NOT_FOUND));
        assert!(!offered(
            Method::GET,
            browser(&[]),
            StatusCode::PERMANENT_REDIRECT
        ));
        assert!(!offered(
            Method::GET,
            browser(&[("sec-purpose", "prefetch")]),
            StatusCode::OK
        ));
        assert!(!offered(
            Method::GET,
            browser(&[("purpose", "prefetch")]),
            StatusCode::OK
        ));
        let mut curl = HeaderMap::new();
        curl.insert(header::USER_AGENT, "curl/8.9.1".parse().unwrap());
        assert!(!offered(Method::GET, curl, StatusCode::OK));
        let mut unfurl = HeaderMap::new();
        unfurl.insert(
            header::USER_AGENT,
            "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)"
                .parse()
                .unwrap(),
        );
        assert!(offered(Method::GET, unfurl, StatusCode::OK));
    }
}
