//! Endpoint and credential-source resolution.
//!
//! The endpoint is restricted to a literal loopback or Tailscale address over
//! plain HTTP: this build has no TLS, so a bearer secret may travel only over
//! this machine's loopback interface or a tailnet's encrypted, authenticated
//! WireGuard tunnel. A host name is refused even when it currently resolves to
//! such an address, because DNS and `/etc/hosts` are outside this process's
//! control.

use std::net::IpAddr;

use etalink_core::Error;
use etalink_core::net::is_private_transport;
use reqwest::Url;

use crate::cli::Cli;
use crate::credential::CredentialSource;
use crate::failure::{CliError, CliResult};

/// Endpoint used when neither `--endpoint` nor the environment variable is set.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8787";

/// Environment variable that carries the endpoint.
pub const ENDPOINT_VARIABLE: &str = "ETALINK_ENDPOINT";

/// Resolved settings shared by every command that talks to the API.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Validated base URL, always ending in `/`.
    pub endpoint: Url,
    /// Where the bearer secret is read from.
    pub credential: CredentialSource,
}

/// Resolves the endpoint and the credential source.
///
/// The credential is not read here: a command that never reaches the network
/// must not touch the secret. Precedence for the credential source is
/// `--token-file`, then [`crate::credential::TOKEN_VARIABLE`].
pub fn resolve(cli: &Cli) -> CliResult<Settings> {
    // `--endpoint` and [`ENDPOINT_VARIABLE`] arrive through the parser. The
    // variable's name from before the rename is read only when both are absent.
    let raw = cli
        .endpoint
        .clone()
        .or_else(legacy_endpoint)
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
    let endpoint = parse_endpoint(&raw)?;
    let credential = match &cli.token_file {
        Some(path) => CredentialSource::File(path.clone()),
        None => CredentialSource::Environment,
    };
    Ok(Settings {
        endpoint,
        credential,
    })
}

/// The endpoint from the variable's name before the rename, when it is set.
fn legacy_endpoint() -> Option<String> {
    let name = etalink_core::legacy::legacy_variable(ENDPOINT_VARIABLE)?;
    std::env::var(name).ok()
}

/// Parses and validates an endpoint.
///
/// The raw text is deliberately never echoed in a failure: an operator pasting
/// the wrong value may paste a token into it.
pub fn parse_endpoint(raw: &str) -> CliResult<Url> {
    if raw.trim().is_empty() {
        return Err(Error::InvalidRequest("the endpoint is empty".to_owned()).into());
    }
    let url = Url::parse(raw).map_err(|_| {
        CliError::local(Error::InvalidRequest(
            "the endpoint is not a valid URL".to_owned(),
        ))
    })?;
    if url.scheme() != "http" {
        return Err(Error::unsupported(
            "an endpoint scheme other than http (TLS is not enabled in this build)",
        )
        .into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::InvalidRequest(
            "the endpoint must not carry user information".to_owned(),
        )
        .into());
    }
    let host = url.host_str().ok_or_else(|| {
        CliError::local(Error::InvalidRequest("the endpoint has no host".to_owned()))
    })?;
    // `Url::host_str` renders an IPv6 literal in brackets.
    let literal = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    let Ok(address) = literal.parse::<IpAddr>() else {
        return Err(Error::unsupported(
            "an endpoint host that is not a literal loopback or tailnet address (this build does \
             not resolve names, and a name could point anywhere)",
        )
        .into());
    };
    if !is_private_transport(address) {
        return Err(Error::unsupported("an endpoint outside loopback and the tailnet").into());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(Error::InvalidRequest(
            "the endpoint must not include a path, a query, or a fragment".to_owned(),
        )
        .into());
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_core::ErrorCode;

    fn failure(raw: &str) -> CliError {
        parse_endpoint(raw).expect_err("endpoint was accepted")
    }

    #[test]
    fn accepts_loopback_http_endpoints() {
        for accepted in [
            "http://127.0.0.1:8787",
            "http://127.0.0.1",
            "http://127.0.0.1:1",
            "http://[::1]:8787",
            "http://100.64.0.1:8787",
            "http://[fd7a:115c:a1e0::1]:8787",
        ] {
            let url = parse_endpoint(accepted).unwrap();
            assert_eq!(url.path(), "/", "{accepted}");
        }
    }

    #[test]
    fn refuses_remote_hosts_and_tls() {
        for remote in [
            "http://example.com:8787",
            // A name that usually resolves to loopback is still not a literal
            // address, and DNS is not controlled by this process.
            "http://localhost:8787",
            "http://192.168.1.10:8787",
            // A tailnet name is refused like any other name; only the literal
            // tailnet address is accepted.
            "http://remote-host:8787",
            "http://100.128.0.1:8787",
            "http://0.0.0.0:8787",
        ] {
            let error = failure(remote);
            assert_eq!(error.code(), ErrorCode::Unsupported, "{remote}");
            assert_eq!(error.exit_code(), 3, "{remote}");
            assert!(!error.detail().contains(remote), "{}", error.detail());
        }

        let error = failure("https://127.0.0.1:8787");
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert_eq!(error.exit_code(), 3);

        let error = failure("http://user:secret@127.0.0.1:8787");
        assert_eq!(error.code(), ErrorCode::InvalidRequest);
        assert!(!error.detail().contains("secret"), "{}", error.detail());
    }

    #[test]
    fn refuses_paths_queries_and_empty_endpoints() {
        for rejected in [
            "http://127.0.0.1:8787/v1",
            "http://127.0.0.1:8787/?x=1",
            "http://127.0.0.1:8787/#fragment",
            "",
            "   ",
            "127.0.0.1:8787",
        ] {
            assert_eq!(
                failure(rejected).code(),
                ErrorCode::InvalidRequest,
                "{rejected:?} was accepted"
            );
        }
    }
}
