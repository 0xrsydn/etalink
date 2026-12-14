//! `inspect`: show the committed metadata of one artifact.
//!
//! Identifiers are validated before the request, so a malformed identifier is a
//! local `invalid_request` rather than a round trip. The response is decoded
//! into the shared DTO, which ignores unknown fields, so a newer server can add
//! fields without breaking this client.

use etalink_core::ArtifactId;

use crate::cli::InspectArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::CliError;
use crate::report::{Executed, InspectReport};
use crate::settings::Settings;

/// Runs `inspect`.
pub async fn execute(
    args: &InspectArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<InspectReport> {
    let artifact_id = ArtifactId::parse(&args.artifact_id).map_err(CliError::local)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let detail = client.artifact(&artifact_id).await?;
    Ok(InspectReport::from(detail))
}
