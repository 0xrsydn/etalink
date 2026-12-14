//! `views`: view counts of one artifact's public links.
//!
//! The server counts only when its configuration turns view counts on; a
//! server that does not answers `unsupported` (exit 3).

use etalink_core::ArtifactId;

use crate::cli::ViewsArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::CliError;
use crate::report::{Executed, ViewsReport};
use crate::settings::Settings;

/// Runs `views`.
pub async fn execute(
    args: &ViewsArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<ViewsReport> {
    let artifact_id = ArtifactId::parse(&args.artifact_id).map_err(CliError::local)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let views = client.views(&artifact_id).await?;
    Ok(ViewsReport(views))
}
