//! Server configuration and its fail-closed startup validation.
//!
//! Startup validates before it binds: a private address outside loopback and
//! the tailnet, a public listener outside loopback, a malformed public base URL,
//! an invalid limit, or a relative storage path stops the process instead of
//! silently widening the service. Nothing here has a permissive fallback — a
//! missing value is a configuration error, not a default.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::http::Uri;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use etalink_core::{Error, Limits, PresentationProfile};
use etalink_db::SqliteMetadataStore;
use etalink_store::{FilesystemObjectStore, ObjectStore, S3Config, S3ObjectStore, StoreLimits};

use crate::AppState;
use crate::authority::Authority;
use crate::card::CardStyle;
use crate::site_origin::SiteBase;
use crate::views::ViewCountConfig;

/// Default bind address: loopback only, IPv4 loopback port 8787.
pub const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787);

/// The public read-only listener.
///
/// It serves published versions only and is meant to sit behind a TLS reverse
/// proxy on the same host, so it binds loopback only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicConfig {
    /// Loopback address the public listener binds.
    pub bind_addr: SocketAddr,
    /// Origin viewers use, for example `https://share.example.com`. Publication
    /// URLs and the content security policy are built from it.
    pub base_url: String,
    /// The site base (`[public] site_base_url`), for example
    /// `https://example.page`: the separate domain `direct-v1` publications
    /// are served under, each from a host of its own. `None`: no site origins.
    pub site_base_url: Option<String>,
}

impl PublicConfig {
    /// Validates the bind address and normalizes the base URL.
    ///
    /// The base URL must be an `https` origin with no user information, path,
    /// query, or fragment. Plain `http` is accepted only for a loopback host, so a
    /// local test can run without TLS while a deployment cannot.
    ///
    /// The site base, when set, must parse ([`SiteBase::parse`]) and name a
    /// domain separate from the base URL's host.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_loopback(self.bind_addr.ip()) {
            return Err(Error::unsupported("a non-loopback public listener"));
        }
        parse_base_url(&self.base_url)?;
        self.site_base().map(|_| ())
    }

    /// The validated site base, when one is configured.
    pub fn site_base(&self) -> Result<Option<SiteBase>, Error> {
        let Some(text) = &self.site_base_url else {
            return Ok(None);
        };
        let site_base = SiteBase::parse(text)?;
        site_base.check_separate_from(&parse_base_url(&self.base_url)?)?;
        Ok(Some(site_base))
    }
}

/// Parses a public base URL into its normalized origin, without a trailing `/`.
pub fn parse_base_url(text: &str) -> Result<String, Error> {
    let invalid = |reason: &str| {
        Error::Unavailable(format!(
            "invalid configuration: the public base URL {reason}"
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
    let host = authority.host();
    let host_is_loopback = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(is_loopback);
    match scheme {
        "https" => {}
        "http" if host_is_loopback => {}
        _ => return Err(invalid("must use https")),
    }
    Ok(format!(
        "{scheme}://{}",
        authority.as_str().to_ascii_lowercase()
    ))
}

/// Where stored files live.
#[derive(Debug, Clone, Default)]
pub enum StorageBackend {
    /// The local directory [`ServerConfig::storage_root`].
    #[default]
    Filesystem,
    /// An S3-compatible bucket (Garage, R2, AWS S3), fully configured.
    S3(Box<S3Config>),
}

/// Effective server configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address the private listener binds: loopback or a tailnet address.
    pub bind_addr: SocketAddr,
    /// Names the private listener answers to besides the address it is bound
    /// to (`[server] allowed_authorities`).
    pub allowed_authorities: Vec<Authority>,
    /// The public read-only listener, when publications are enabled.
    pub public: Option<PublicConfig>,
    /// Link-preview cards, when `[public.link_preview]` is configured. Requires
    /// [`Self::public`].
    pub link_preview: Option<CardStyle>,
    /// Enabled Presentation Profiles (`[public] presentation_profiles`).
    /// Requires [`Self::public`]; empty means the default profile only.
    pub presentation_profiles: Vec<PresentationProfile>,
    /// View counts, when `[public.view_counts]` is configured. Requires
    /// [`Self::public`].
    pub view_counts: Option<ViewCountConfig>,
    /// Resource limits; see [`Limits`].
    pub limits: Limits,
    /// File that holds the SQLite metadata database.
    pub metadata_path: PathBuf,
    /// Object storage root for the filesystem backend.
    pub storage_root: PathBuf,
    /// Which object store holds the files.
    pub storage: StorageBackend,
}

impl ServerConfig {
    /// Validates the configuration.
    ///
    /// A failure must prevent startup. Five rules are enforced here:
    ///
    /// - The private bind address must be loopback or a literal tailnet address.
    ///   Bearer secrets travel over plain HTTP, which is acceptable only inside
    ///   an encrypted, authenticated network path. A wildcard, LAN, or public
    ///   address is refused.
    /// - The public listener, when configured, binds loopback only and has a
    ///   valid base URL.
    /// - The `direct-v1` Presentation Profile is enabled only together with a
    ///   site base: without one there is no origin to serve it from.
    /// - Limits must be positive and within the absolute ceilings.
    /// - Both storage paths must be absolute, so the service never depends on the
    ///   working directory it happened to start in.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_private_transport(self.bind_addr.ip()) {
            return Err(Error::unsupported(
                "a private bind address outside loopback and the tailnet",
            ));
        }
        if let Some(public) = &self.public {
            public.validate()?;
            if self
                .view_counts
                .as_ref()
                .is_some_and(|counts| counts.umami.is_some())
            {
                let base = parse_base_url(&public.base_url)?;
                let host = base
                    .split_once("://")
                    .map_or(base.as_str(), |(_, host)| host);
                if host.len() > crate::umami::MAX_HOSTNAME_BYTES {
                    return Err(Error::Unavailable(format!(
                        "invalid configuration: Umami accepts a public host of at most {} bytes",
                        crate::umami::MAX_HOSTNAME_BYTES
                    )));
                }
            }
        } else if self.link_preview.is_some() {
            return Err(Error::Unavailable(
                "invalid configuration: link previews need a public listener".to_owned(),
            ));
        } else if !self.presentation_profiles.is_empty() {
            return Err(Error::Unavailable(
                "invalid configuration: presentation profiles need a public listener".to_owned(),
            ));
        } else if self.view_counts.is_some() {
            return Err(Error::Unavailable(
                "invalid configuration: view counts need a public listener".to_owned(),
            ));
        }
        let has_site_base = self
            .public
            .as_ref()
            .is_some_and(|public| public.site_base_url.is_some());
        if self
            .presentation_profiles
            .contains(&PresentationProfile::DirectV1)
            && !has_site_base
        {
            return Err(Error::Unavailable(
                "invalid configuration: presentation profile \"direct-v1\" needs \
                 public.site_base_url"
                    .to_owned(),
            ));
        }
        self.limits.validate()?;
        require_absolute("metadata database path", &self.metadata_path)?;
        require_absolute("storage root", &self.storage_root)?;
        Ok(())
    }

    /// Builds application state from the real adapters.
    ///
    /// Creates the data directory the metadata database lives in — the store
    /// itself never creates directories — then opens the SQLite metadata store
    /// (applying migrations) and the configured object store.
    pub async fn build_state(&self) -> Result<AppState, Error> {
        self.validate()?;
        if let Some(data_directory) = self.metadata_path.parent() {
            std::fs::create_dir_all(data_directory).map_err(|error| {
                Error::Unavailable(format!(
                    "invalid configuration: cannot create the data directory: {error}"
                ))
            })?;
        }
        let metadata = SqliteMetadataStore::open(&self.metadata_path, self.limits).await?;
        let objects = self.object_store()?;
        let state = AppState::new(Arc::new(metadata), objects, self.limits)?;
        let state = match &self.public {
            Some(public) => {
                let base = parse_base_url(&public.base_url)?;
                let site_base = public.site_base()?;
                let state = state.with_public_base(base.clone());
                match site_base {
                    Some(site_base) => {
                        if site_base.shares_parent_with(&base) {
                            tracing::warn!(
                                "public.site_base_url and public.base_url end in the same two \
                                 labels; unless that is a public suffix, published sites can set \
                                 cookies for the share origin's domain. Use a domain kept for \
                                 published sites only"
                            );
                        }
                        state.with_site_base(site_base)
                    }
                    None => state,
                }
            }
            None => state,
        };
        let state = state.with_presentation_profiles(&self.presentation_profiles);
        let state = match &self.view_counts {
            Some(view_counts) => state.with_view_counts(view_counts),
            None => state,
        };
        match &self.link_preview {
            Some(style) => Ok(state.with_link_preview(style.clone())),
            None => Ok(state),
        }
    }
}

impl ServerConfig {
    /// The authorities the private listener answers, once it is bound to
    /// `local_addr`: that address, then the configured ones.
    pub fn private_authorities(&self, local_addr: SocketAddr) -> Vec<Authority> {
        let mut authorities = vec![Authority::from_socket(local_addr)];
        authorities.extend(self.allowed_authorities.iter().cloned());
        authorities
    }

    /// Opens the configured object store. Opening makes no network request.
    pub fn object_store(&self) -> Result<Arc<dyn ObjectStore>, Error> {
        let limits = StoreLimits::from_limits(&self.limits)?;
        match &self.storage {
            StorageBackend::Filesystem => Ok(Arc::new(FilesystemObjectStore::new(
                &self.storage_root,
                limits,
            )?)),
            StorageBackend::S3(config) => Ok(Arc::new(S3ObjectStore::new(
                config.as_ref().clone(),
                limits,
            )?)),
        }
    }
}

fn require_absolute(name: &'static str, path: &Path) -> Result<(), Error> {
    if !path.is_absolute() {
        return Err(Error::Unavailable(format!(
            "invalid configuration: the {name} must be an absolute path"
        )));
    }
    Ok(())
}

pub use etalink_core::net::{is_loopback, is_private_transport};

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    /// A configuration whose only variable is the bind address. `validate` reads
    /// the two paths but never opens them, so they need not exist.
    fn config(bind: &str) -> ServerConfig {
        ServerConfig {
            bind_addr: addr(bind),
            allowed_authorities: Vec::new(),
            public: None,
            link_preview: None,
            presentation_profiles: Vec::new(),
            view_counts: None,
            limits: Limits::conservative_defaults(),
            metadata_path: PathBuf::from("/nonexistent/prototype-metadata.sqlite"),
            storage_root: PathBuf::from("/nonexistent/prototype-storage"),
            storage: StorageBackend::Filesystem,
        }
    }

    #[test]
    fn view_counts_need_a_public_listener() {
        let mut without_public = config("127.0.0.1:8787");
        without_public.view_counts = Some(ViewCountConfig::default());
        let error = without_public.validate().unwrap_err().to_string();
        assert!(
            error.contains("view counts need a public listener"),
            "{error}"
        );
    }

    #[test]
    fn presentation_profiles_need_a_public_listener() {
        let mut without_public = config("127.0.0.1:8787");
        without_public.presentation_profiles = vec![PresentationProfile::DataViewerV1];
        let error = without_public.validate().unwrap_err().to_string();
        assert!(
            error.contains("presentation profiles need a public listener"),
            "{error}"
        );
    }

    #[test]
    fn the_direct_profile_needs_a_separate_site_base() {
        let public = |site_base_url: Option<&str>| PublicConfig {
            bind_addr: addr("127.0.0.1:8788"),
            base_url: "https://share.example.com".to_owned(),
            site_base_url: site_base_url.map(str::to_owned),
        };
        let mut config = config("127.0.0.1:8787");
        config.presentation_profiles = vec![PresentationProfile::DirectV1];
        config.public = Some(public(None));
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("needs public.site_base_url"), "{error}");

        config.public = Some(public(Some("https://example.page")));
        config.validate().unwrap();
        // A site base without the profile is valid: it serves nothing.
        config.presentation_profiles = Vec::new();
        config.validate().unwrap();

        for refused in [
            "https://share.example.com",
            "https://sites.share.example.com",
            "https://example.com",
            "http://example.page",
            "https://10.0.0.1",
        ] {
            config.public = Some(public(Some(refused)));
            assert!(config.validate().is_err(), "{refused}");
        }
    }

    #[test]
    fn tailnet_addresses_are_accepted_for_the_private_listener() {
        for accepted in ["100.64.0.1:8787", "[fd7a:115c:a1e0::1]:8787"] {
            config(accepted).validate().unwrap();
        }
    }

    #[test]
    fn public_base_urls_are_https_origins() {
        for (accepted, normalized) in [
            ("https://share.example.com", "https://share.example.com"),
            ("https://Share.Example.com/", "https://share.example.com"),
            (
                "https://share.example.com:8443",
                "https://share.example.com:8443",
            ),
            ("http://127.0.0.1:8788", "http://127.0.0.1:8788"),
            ("http://[::1]:8788/", "http://[::1]:8788"),
        ] {
            assert_eq!(parse_base_url(accepted).unwrap(), normalized, "{accepted}");
        }
        for refused in [
            "",
            "share.example.com",
            "http://share.example.com",
            "ftp://share.example.com",
            "https://share.example.com/p",
            "https://share.example.com/?q",
            "https://share.example.com/#f",
            "https://user@share.example.com",
            "http://100.64.0.1:8788",
        ] {
            assert!(parse_base_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn relative_storage_paths_are_refused() {
        let absolute = ServerConfig {
            metadata_path: PathBuf::from("/tmp/metadata.sqlite"),
            storage_root: PathBuf::from("/tmp/storage"),
            storage: StorageBackend::Filesystem,
            ..config("127.0.0.1:8787")
        };
        absolute.validate().unwrap();

        let relative_metadata = ServerConfig {
            metadata_path: PathBuf::from("metadata.sqlite"),
            ..absolute.clone()
        };
        assert_eq!(
            relative_metadata.validate().unwrap_err().code(),
            etalink_core::ErrorCode::Unavailable
        );

        let relative_storage = ServerConfig {
            storage_root: PathBuf::from("storage"),
            storage: StorageBackend::Filesystem,
            ..absolute
        };
        assert_eq!(
            relative_storage.validate().unwrap_err().code(),
            etalink_core::ErrorCode::Unavailable
        );
    }

    #[test]
    fn invalid_limits_are_refused() {
        let config = ServerConfig {
            limits: Limits {
                max_files: 0,
                ..Limits::conservative_defaults()
            },
            ..config("127.0.0.1:8787")
        };
        assert_eq!(
            config.validate().unwrap_err().code(),
            etalink_core::ErrorCode::Unavailable
        );
    }
}
