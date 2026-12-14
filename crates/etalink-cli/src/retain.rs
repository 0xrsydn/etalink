//! `retain`: schedule or cancel an artifact's deletion.
//!
//! `--delete-after 30d` asks the server to delete the artifact 30 days after
//! it handles the request, replacing any earlier schedule; `--keep` cancels a
//! schedule that has not passed. Both need the `delete` scope. From the
//! scheduled second on, the server treats the artifact as deleted; its
//! objects are removed by the next `etalink-server cleanup`.

use etalink_core::{ArtifactId, Error};

use crate::cli::RetainArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::CliError;
use crate::report::{Executed, RetentionReport};
use crate::settings::Settings;

/// Runs `retain`.
pub async fn execute(
    args: &RetainArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<RetentionReport> {
    let artifact_id = ArtifactId::parse(&args.artifact_id).map_err(CliError::local)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let response = match args.delete_after {
        Some(seconds) => {
            let response = client.set_retention(&artifact_id, seconds).await?;
            if response.delete_after.is_none() {
                return Err(CliError::local(Error::Unavailable(
                    "the server did not report the scheduled deletion".to_owned(),
                ))
                .into());
            }
            response
        }
        None => client.clear_retention(&artifact_id).await?,
    };
    if response.artifact_id != artifact_id {
        return Err(CliError::local(Error::Unavailable(
            "the server answered for a different artifact".to_owned(),
        ))
        .into());
    }
    Ok(RetentionReport {
        artifact_id,
        delete_after: response.delete_after,
    })
}
