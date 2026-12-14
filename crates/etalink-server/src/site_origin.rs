//! Site origins: the origin of its own that a `direct-v1` publication is
//! served from.
//!
//! The site base (`[public] site_base_url`, for example `https://example.page`)
//! names a domain kept for published sites only. The publication
//! `pub_<32 hex>` is served from `https://<32 hex>.example.page/`, so every
//! publication is an origin of its own: a browser keeps its storage, its
//! service workers, and its cookies apart from every other publication's.
//!
//! This module holds the two pure rules everything else relies on:
//!
//! - [`SiteBase::parse`] and [`SiteBase::check_separate_from`] decide which
//!   site base a configuration may name.
//! - [`SiteBase::classify`] decides, from the `Host` header alone, whether a
//!   request belongs to a site origin. The public viewer serves the `/p/…`
//!   routes only to a request this function calls [`HostClass::Other`], and a
//!   `direct-v1` version only to one it calls [`HostClass::Site`].
//!
//! The label is the identifier's 32 hexadecimal characters as sent. Nothing is
//! normalized into a valid label: another case, a trailing dot, an extra
//! label, or a port that the base does not name is a site host with no
//! publication, which answers the uniform `404`.

use std::net::IpAddr;

use axum::http::{HeaderValue, Uri};

use etalink_core::{Error, PublicationId};

/// The longest host name DNS allows.
const MAX_HOST_BYTES: usize = 253;

/// The length of a site label: the hexadecimal part of a publication
/// identifier.
const LABEL_BYTES: usize = 32;

/// A validated site base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteBase {
    /// `https`, or `http` for a `localhost` base.
    scheme: &'static str,
    /// The base host name, lowercase, without a port or a trailing dot.
    host: String,
    /// The port the base URL names, when it names one.
    port: Option<u16>,
}

/// What the `Host` header of a public request names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostClass {
    /// A host outside the site domain: the share origin, or any other name
    /// the reverse proxy forwards. It gets the `/p/…` routes.
    Other,
    /// A host inside the site domain. `None` names no publication: the bare
    /// site domain, or a label that is not exactly an identifier.
    Site(Option<PublicationId>),
}

impl SiteBase {
    /// Parses `[public] site_base_url`.
    ///
    /// The value is an `https` origin whose host is a DNS name: no user
    /// information, path, query, or fragment, and no IP address, because an
    /// address has no subdomains. Plain `http` is accepted only for
    /// `localhost` and names under it, which browsers resolve to loopback, so
    /// a local test can run without TLS while a deployment cannot.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let invalid = |reason: &str| {
            Error::Unavailable(format!(
                "invalid configuration: public.site_base_url {reason}"
            ))
        };
        let uri: Uri = text.parse().map_err(|_| invalid("is not a URL"))?;
        let scheme = uri.scheme_str().ok_or_else(|| invalid("has no scheme"))?;
        let authority = uri.authority().ok_or_else(|| invalid("has no host"))?;
        if authority.as_str().contains('@') {
            return Err(invalid("must not carry user information"));
        }
        if !matches!(uri.path(), "" | "/") || uri.query().is_some() || text.contains('#') {
            return Err(invalid("must not include a path, a query, or a fragment"));
        }
        let host = authority.host().to_ascii_lowercase();
        if host.starts_with('[') || host.parse::<IpAddr>().is_ok() {
            return Err(invalid("must name a domain, not an address"));
        }
        if !is_dns_name(&host) {
            return Err(invalid(
                "must name a domain of letters, digits, and hyphens",
            ));
        }
        // A numeric last label is how an address is spelled, and no public
        // domain ends in one.
        if host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(invalid("must name a domain, not an address"));
        }
        if LABEL_BYTES + 1 + host.len() > MAX_HOST_BYTES {
            return Err(invalid("is too long to carry a site label"));
        }
        let local = host == "localhost" || host.ends_with(".localhost");
        let scheme = match scheme {
            "https" => "https",
            "http" if local => "http",
            _ => return Err(invalid("must use https")),
        };
        Ok(Self {
            scheme,
            host,
            port: authority.port_u16(),
        })
    }

    /// Refuses a site base that shares a name with the share origin.
    ///
    /// `public_base` is the normalized `[public] base_url`. The two hosts must
    /// differ, and neither may be a subdomain of the other: a site inside the
    /// share domain could set cookies for it, and a share host inside the site
    /// domain would be answered as a site.
    ///
    /// This check cannot tell that two different names belong to one
    /// registrable domain (`share.example.com` and `sites.example.com`). The
    /// operator must choose a site domain that is used for nothing else; see
    /// `docs/DIRECT_SITES.md`.
    pub fn check_separate_from(&self, public_base: &str) -> Result<(), Error> {
        let share = host_from_base(public_base);
        let site = self.host.as_str();
        let nested = |inner: &str, outer: &str| {
            inner
                .strip_suffix(outer)
                .is_some_and(|rest| rest.ends_with('.'))
        };
        if share == site || nested(&share, site) || nested(site, &share) {
            return Err(Error::Unavailable(
                "invalid configuration: public.site_base_url must name a domain separate from \
                 public.base_url, neither inside the other"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// True when the site base and `public_base` end in the same two labels,
    /// which usually means one registrable domain. A hint for a startup
    /// warning only: it is wrong for suffixes such as `co.uk`.
    pub fn shares_parent_with(&self, public_base: &str) -> bool {
        let share = host_from_base(public_base);
        let parent = |host: &str| {
            let mut labels = host.rsplit('.');
            match (labels.next(), labels.next()) {
                (Some(last), Some(before)) => Some(format!("{before}.{last}")),
                _ => None,
            }
        };
        match (parent(&share), parent(&self.host)) {
            (Some(share), Some(site)) => share == site,
            _ => false,
        }
    }

    /// The base host name, without a port.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The origin of `publication_id`, without a trailing `/`.
    pub fn origin(&self, publication_id: &PublicationId) -> String {
        let label = label_of(publication_id);
        match self.port {
            Some(port) => format!("{}://{label}.{}:{port}", self.scheme, self.host),
            None => format!("{}://{label}.{}", self.scheme, self.host),
        }
    }

    /// Classifies a request by its `Host` headers.
    ///
    /// `hosts` is every `Host` header of the request. The decision uses the
    /// host name only, compared without case and without one trailing dot, so
    /// no spelling of a name inside the site domain is classified
    /// [`HostClass::Other`]. Inside the domain, a publication is named only by
    /// the exact form `<32 lowercase hex>.<base host>`, with the base's port
    /// or none; anything else is `Site(None)`.
    ///
    /// A request with no `Host` header, an address, or bytes that are not a
    /// host name cannot come from a page of a site origin, so it is `Other`.
    /// More than one `Host` header is `Site(None)`: a proxy and this server
    /// could disagree about which one counts.
    pub fn classify<'a>(&self, hosts: impl IntoIterator<Item = &'a HeaderValue>) -> HostClass {
        let mut hosts = hosts.into_iter();
        let Some(first) = hosts.next() else {
            return HostClass::Other;
        };
        if hosts.next().is_some() {
            return HostClass::Site(None);
        }
        let Ok(sent) = first.to_str() else {
            return HostClass::Other;
        };
        if sent.starts_with('[') {
            return HostClass::Other;
        }
        let name = host_without_port(sent);
        let folded = name.to_ascii_lowercase();
        let folded = folded.strip_suffix('.').unwrap_or(&folded);
        let inside = folded == self.host
            || folded
                .strip_suffix(self.host.as_str())
                .is_some_and(|rest| rest.ends_with('.'));
        if !inside {
            return HostClass::Other;
        }
        HostClass::Site(self.exact_publication(sent))
    }

    /// The publication `sent` names when it is exactly a site authority.
    fn exact_publication(&self, sent: &str) -> Option<PublicationId> {
        let name = match (sent.rsplit_once(':'), self.port) {
            (Some((name, port)), Some(expected)) if port == expected.to_string() => name,
            (None, None) => sent,
            // A port the base does not name, or none where it names one.
            _ => return None,
        };
        let label = name.strip_suffix(self.host.as_str())?.strip_suffix('.')?;
        if label.len() != LABEL_BYTES {
            return None;
        }
        // The identifier parser accepts lowercase hexadecimal only, so an
        // uppercase or dotted label names nothing.
        PublicationId::parse(&format!("{}{label}", PublicationId::PREFIX)).ok()
    }
}

/// The site label of a publication: its identifier without the prefix.
fn label_of(publication_id: &PublicationId) -> &str {
    let text = publication_id.as_str();
    text.strip_prefix(PublicationId::PREFIX).unwrap_or(text)
}

/// Extracts the lowercase host from a base URL (ignoring scheme, path, and port).
fn host_from_base(base: &str) -> String {
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    host_without_port(authority).to_ascii_lowercase()
}

/// `authority` without a trailing `:port`. An IPv6 literal is returned whole.
fn host_without_port(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority;
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// True for dot-separated labels of lowercase letters, digits, and inner
/// hyphens, each 1 to 63 bytes.
fn is_dns_name(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "pub_9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a";
    const LABEL: &str = "9f2c1d7a4b6e8f0a1c3d5e7f9b1d3f5a";

    fn base(text: &str) -> SiteBase {
        SiteBase::parse(text).unwrap()
    }

    fn classify(base: &SiteBase, host: &str) -> HostClass {
        let value = HeaderValue::from_str(host).unwrap();
        base.classify([&value])
    }

    fn publication() -> PublicationId {
        PublicationId::parse(ID).unwrap()
    }

    #[test]
    fn site_bases_are_https_domains() {
        for (accepted, origin) in [
            (
                "https://example.page",
                format!("https://{LABEL}.example.page"),
            ),
            (
                "https://Example.Page/",
                format!("https://{LABEL}.example.page"),
            ),
            (
                "https://sites.example.page:8443",
                format!("https://{LABEL}.sites.example.page:8443"),
            ),
            (
                "http://localhost:8788",
                format!("http://{LABEL}.localhost:8788"),
            ),
            (
                "http://sites.localhost:8788",
                format!("http://{LABEL}.sites.localhost:8788"),
            ),
        ] {
            assert_eq!(base(accepted).origin(&publication()), origin, "{accepted}");
        }
        for refused in [
            "",
            "example.page",
            "http://example.page",
            "ftp://example.page",
            "https://example.page/sites",
            "https://example.page/?q",
            "https://example.page/#f",
            "https://user@example.page",
            "https://127.0.0.1",
            "http://127.0.0.1:8788",
            "https://[::1]",
            "https://example.123",
            "https://-example.page",
            "https://example-.page",
            "https://exa_mple.page",
            "https://example..page",
            "https://.example.page",
            "https://*.example.page",
            "http://localhost.example.page",
        ] {
            assert!(SiteBase::parse(refused).is_err(), "{refused}");
        }
        // A long name that still leaves room for the label and its dot.
        let longest = format!("https://{}.{}.page", "a".repeat(63), "b".repeat(63));
        assert!(SiteBase::parse(&longest).is_ok());
        let too_long = format!(
            "https://{}.{}.{}.{}.page",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(30)
        );
        assert!(SiteBase::parse(&too_long).is_err());
    }

    #[test]
    fn the_site_domain_must_be_separate_from_the_share_origin() {
        let site = base("https://example.page");
        for separate in [
            "https://share.example.com",
            "https://example.pages",
            "https://notexample.page",
            "http://127.0.0.1:8788",
        ] {
            site.check_separate_from(separate).unwrap();
        }
        for refused in [
            "https://example.page",
            "https://example.page/",
            "https://EXAMPLE.page",
            "https://EXAMPLE.page/",
            "https://example.page:8443",
            "https://example.page:8443/",
            "https://share.example.page",
            "https://share.example.page/",
        ] {
            assert!(site.check_separate_from(refused).is_err(), "{refused}");
        }
        // A site base inside the share domain.
        assert!(
            base("https://sites.share.example.com")
                .check_separate_from("https://share.example.com")
                .is_err()
        );
        // Siblings pass the check but are reported as sharing a parent.
        let sibling = base("https://sites.example.com");
        sibling
            .check_separate_from("https://share.example.com")
            .unwrap();
        assert!(sibling.shares_parent_with("https://share.example.com"));
        assert!(!site.shares_parent_with("https://share.example.com"));
        assert!(!base("http://localhost:1").shares_parent_with("http://127.0.0.1:2"));
    }

    #[test]
    fn only_the_exact_label_names_a_publication() {
        let site = base("https://example.page");
        assert_eq!(
            classify(&site, &format!("{LABEL}.example.page")),
            HostClass::Site(Some(publication()))
        );
        for nothing in [
            "example.page".to_owned(),
            "example.page.".to_owned(),
            "EXAMPLE.page".to_owned(),
            "www.example.page".to_owned(),
            format!("{LABEL}.example.page."),
            format!("{LABEL}.EXAMPLE.page"),
            format!("{}.example.page", LABEL.to_ascii_uppercase()),
            format!("pub_{LABEL}.example.page"),
            format!("{}.example.page", &LABEL[1..]),
            format!("{LABEL}0.example.page"),
            format!("a.{LABEL}.example.page"),
            format!("{LABEL}.a.example.page"),
            format!("demo-{LABEL}.example.page"),
            format!("{LABEL}.example.page:443"),
            format!("{LABEL}.example.page:8443"),
            format!("{LABEL}.example.page:"),
            format!("{}g.example.page", &LABEL[1..]),
        ] {
            assert_eq!(
                classify(&site, &nothing),
                HostClass::Site(None),
                "{nothing}"
            );
        }
    }

    #[test]
    fn hosts_outside_the_site_domain_are_not_sites() {
        let site = base("https://example.page");
        for other in [
            "share.example.com",
            "127.0.0.1:8788",
            "[::1]:8788",
            "localhost",
            "notexample.page",
            "example.pages",
            "example.page.evil.test",
            "page",
            "",
        ] {
            assert_eq!(classify(&site, other), HostClass::Other, "{other:?}");
        }
        assert_eq!(site.classify([]), HostClass::Other);
        // Bytes that are not text name no browser origin.
        let opaque = HeaderValue::from_bytes(b"\xffexample.page").unwrap();
        assert_eq!(site.classify([&opaque]), HostClass::Other);
    }

    #[test]
    fn a_configured_port_is_part_of_the_site_authority() {
        let site = base("http://localhost:8788");
        assert_eq!(
            classify(&site, &format!("{LABEL}.localhost:8788")),
            HostClass::Site(Some(publication()))
        );
        for nothing in [
            format!("{LABEL}.localhost"),
            format!("{LABEL}.localhost:8789"),
            format!("{LABEL}.localhost:08788"),
            "localhost:8788".to_owned(),
        ] {
            assert_eq!(
                classify(&site, &nothing),
                HostClass::Site(None),
                "{nothing}"
            );
        }
    }

    #[test]
    fn two_host_headers_name_no_publication() {
        let site = base("https://example.page");
        let share = HeaderValue::from_static("share.example.com");
        let label = HeaderValue::from_str(&format!("{LABEL}.example.page")).unwrap();
        assert_eq!(site.classify([&share, &label]), HostClass::Site(None));
        assert_eq!(site.classify([&label, &share]), HostClass::Site(None));
        assert_eq!(site.classify([&share, &share]), HostClass::Site(None));
    }

    /// Every spelling of a name inside the site domain is a site host, so the
    /// share routes never answer one. The spellings vary case, a trailing dot,
    /// a port, and the labels in front.
    #[test]
    fn no_spelling_inside_the_site_domain_is_classified_as_other() {
        let site = base("https://example.page");
        let prefixes = [
            "",
            "a.",
            "A.",
            "a.b.",
            "-.",
            "_.",
            "p.",
            &format!("{LABEL}."),
        ];
        let domains = ["example.page", "EXAMPLE.PAGE", "Example.Page"];
        let dots = ["", "."];
        let ports = ["", ":80", ":443", ":8788", ":"];
        for prefix in prefixes {
            for domain in domains {
                for dot in dots {
                    for port in ports {
                        let host = format!("{prefix}{domain}{dot}{port}");
                        assert!(
                            matches!(classify(&site, &host), HostClass::Site(_)),
                            "{host}"
                        );
                    }
                }
            }
        }
    }
}
