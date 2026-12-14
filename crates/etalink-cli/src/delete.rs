//! `delete`: tombstone one or more artifacts.
//!
//! Deletion is idempotent in the API: repeating it returns the stored tombstone
//! with `200`, which this command reports unchanged. Object deletion happens
//! asynchronously server-side and is not waited for.

use etalink_core::ArtifactId;

use crate::cli::DeleteArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::CliError;
use crate::report::{DeleteManyReport, DeleteOutcome, DeleteReport, Executed, Failed};
use crate::settings::Settings;

/// Runs `delete`.
pub async fn execute(
    args: &DeleteArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<DeleteOutcome> {
    // Every identifier is checked before the first deletion, so a typo in the
    // list deletes nothing. Repeats are deleted once.
    let mut artifact_ids: Vec<ArtifactId> = Vec::with_capacity(args.artifact_ids.len());
    for text in &args.artifact_ids {
        let artifact_id = ArtifactId::parse(text).map_err(CliError::local)?;
        if !artifact_ids.contains(&artifact_id) {
            artifact_ids.push(artifact_id);
        }
    }
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;

    if let [artifact_id] = artifact_ids.as_slice() {
        let response = client.delete_artifact(artifact_id).await?;
        return Ok(DeleteOutcome::One(DeleteReport::from(response)));
    }
    let mut deleted = Vec::with_capacity(artifact_ids.len());
    for artifact_id in &artifact_ids {
        match client.delete_artifact(artifact_id).await {
            Ok(response) => deleted.push(DeleteReport::from(response)),
            Err(error) => {
                // Report what was deleted before the failure, then fail.
                return Err(Failed::after(
                    DeleteOutcome::Many(DeleteManyReport { deleted }),
                    error,
                ));
            }
        }
    }
    Ok(DeleteOutcome::Many(DeleteManyReport { deleted }))
}
