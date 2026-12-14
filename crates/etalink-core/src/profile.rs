//! Presentation Profiles: named, versioned browser policies a manifest may
//! request.
//!
//! A manifest without `presentationProfile` uses the default profile, which is
//! what every version committed before profiles existed uses. A requested
//! profile is not a permission: the server enables profiles by configuration
//! and refuses any other value at admission. A profile name is immutable — a
//! changed policy is a new name — so a committed version keeps the policy it
//! was published under.
//!
//! This module holds the names and the per-profile admission rules (kinds and
//! data types). The browser policy itself belongs to the public viewer.

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::manifest::ArtifactKind;
use crate::parquet;

/// A non-default Presentation Profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PresentationProfile {
    /// A `web` bundle that may query its own Parquet files with a WebAssembly
    /// engine in one `blob:` worker. See `docs/DATA_VIEWER.md`.
    #[serde(rename = "data-viewer-v1")]
    DataViewerV1,
    /// A `web` bundle served from an origin of its own, on a separate site
    /// domain, without the sandbox: it may use browser storage and workers.
    /// See `docs/DIRECT_SITES.md`.
    #[serde(rename = "direct-v1")]
    DirectV1,
}

impl PresentationProfile {
    /// Every profile this build knows, in wire-name order.
    pub const ALL: [Self; 2] = [Self::DataViewerV1, Self::DirectV1];

    /// The wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DataViewerV1 => "data-viewer-v1",
            Self::DirectV1 => "direct-v1",
        }
    }

    /// The artifact kinds that may request this profile.
    pub const fn kinds(self) -> &'static [ArtifactKind] {
        match self {
            Self::DataViewerV1 | Self::DirectV1 => &[ArtifactKind::Web],
        }
    }

    /// Media types this profile admits in addition to its kind's allowlist.
    pub const fn data_media_types(self) -> &'static [&'static str] {
        match self {
            Self::DataViewerV1 => &[parquet::MEDIA_TYPE],
            Self::DirectV1 => &[],
        }
    }
}

impl std::fmt::Display for PresentationProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Maps a wire profile name onto a known profile.
///
/// Only the exact spellings are accepted. Anything else — another case, a
/// version this build does not know, the empty string — is
/// [`ErrorCode::Unsupported`](crate::ErrorCode::Unsupported), as an unknown
/// kind is; nothing falls back to the default profile. The text is not echoed.
pub fn parse_presentation_profile(text: &str) -> Result<PresentationProfile, Error> {
    PresentationProfile::ALL
        .into_iter()
        .find(|profile| profile.as_str() == text)
        .ok_or(Error::Unsupported {
            feature: "presentation profile other than \"data-viewer-v1\" or \"direct-v1\"",
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    #[test]
    fn only_exact_names_parse() {
        assert_eq!(
            parse_presentation_profile("data-viewer-v1").unwrap(),
            PresentationProfile::DataViewerV1
        );
        assert_eq!(
            parse_presentation_profile("direct-v1").unwrap(),
            PresentationProfile::DirectV1
        );
        for rejected in [
            "",
            "default",
            "data-viewer",
            "data-viewer-v2",
            "Data-Viewer-V1",
            "data-viewer-v1 ",
            " data-viewer-v1",
            "data_viewer_v1",
            "data-viewer-v1\u{0}",
            "direct",
            "direct-v2",
            "Direct-v1",
            "direct-v1 ",
            "sandboxed",
        ] {
            assert_eq!(
                parse_presentation_profile(rejected).unwrap_err().code(),
                ErrorCode::Unsupported,
                "{rejected:?}"
            );
        }
    }

    #[test]
    fn wire_names_round_trip_through_serde() {
        for profile in PresentationProfile::ALL {
            let json = serde_json::to_string(&profile).unwrap();
            assert_eq!(json, format!("\"{}\"", profile.as_str()));
            assert_eq!(
                serde_json::from_str::<PresentationProfile>(&json).unwrap(),
                profile
            );
        }
        assert!(serde_json::from_str::<PresentationProfile>("\"data-viewer-v2\"").is_err());
    }
}
