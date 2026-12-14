//! `publish`: validate a local bundle and upload it privately.
//!
//! Order of work, and why:
//!
//! 1. Link-sharing flags are refused first, so a request for an unimplemented
//!    feature has no side effect at all.
//! 2. The local input is selected and the manifest validated with
//!    `etalink-core`, so a bundle the server would refuse is reported without a
//!    request and without streaming a byte.
//! 3. The credential is read only once the request is known to be well formed,
//!    and only after the local checks have passed. A manifest that requires a
//!    Presentation Profile is then compared with `GET /v1/capabilities`; a
//!    server that predates the route or does not enable the profile stops the
//!    command before any reservation (exit 3). A bundle with more files than
//!    the default `maxFiles` is compared with the server's `maxFiles` the same
//!    way (exit 4 when it has too many).
//! 4. The upload is created, every declared file is streamed with its declared
//!    exact length, the digest of the bytes that were sent is compared against
//!    the digest recorded when the file was selected, the stored length and
//!    digest are compared against what this client sent, and only then is the
//!    upload finalized. Up to `--transfers` files (default 8) are in flight at
//!    once, each through the same checks in the same order; the first failure
//!    drops the transfers in flight, starts no other, and skips finalization.
//! 5. With `--public`, the artifact gets (or keeps) its link that follows the
//!    newest version, and the server's URL is checked before it is printed. A
//!    publication failure leaves the version committed. With `--update`, the
//!    upload becomes a new version of that artifact, so an existing artifact
//!    link shows it immediately, even without `--public`.
//!
//! With `--trial D` the same input is published as a separate artifact with a
//! public link that expires, and a deletion scheduled, after `D`: the steps
//! above for a new artifact with `--temporary D`. `--update`, `--expires-in`,
//! and `--delete-after` describe the real publish and are not applied; the
//! artifact `--update` names appears in no request. The trial copy is served
//! by the same server under the same policy, at another URL.
//!
//! There is no automatic retry: a retry of a create-upload would be answered
//! from the idempotency record, but a retry of a partially completed upload is a
//! decision an operator should make with the failure in hand. A failed upload is
//! never finalized, and an unfinalized upload is invisible. When the upload
//! fails, or SIGINT or SIGTERM stops the command during it, the command asks
//! the server to release the reservation; if that request does not arrive, the
//! reservation expires.

use std::collections::HashMap;
use std::pin::Pin;
use std::task::Poll;

use etalink_core::{
    AccessState, ArtifactId, CreateUploadRequest, DeclaredFile, PublicationRequest, Sha256Digest,
    StoredFile, Timestamp, UploadFile, UploadState, VersionId,
};

use crate::capabilities;
use crate::cli::PublishArgs;
use crate::client::{ABORT_TIMEOUT, ApiClient, new_idempotency_key};
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::duration::format_utc;
use crate::failure::{CliError, CliResult};
use crate::manifest;
use crate::report::{Executed, PublishReport};
use crate::selection::{self, InputPolicy, SelectedFile, SelectionOptions};
use crate::settings::Settings;
use crate::visibility::{checked_expiry, checked_preview_image_url, checked_public_url};
use etalink_core::Error;

/// How a caller stops a publish while its upload is in flight.
///
/// Between the reservation and the commit, a stop releases the reservation
/// before the publish ends. The CLI stops on SIGINT and SIGTERM
/// ([`Signals`]); another caller can stop on its own cancellation.
pub trait Interrupt: Send {
    /// Resolves, with the signal number or `0`, when the caller asks the
    /// publish to stop. It is polled in more than one `select!`, so it must
    /// be resumable: a stop that arrives between two polls is not lost.
    fn requested(&mut self) -> impl Future<Output = i32> + Send + '_;

    /// Ends a publish stopped before its commit. `released` says whether the
    /// reservation was released. Returns the failure to report.
    fn stopped(self, signal: i32, released: bool) -> CliError;

    /// The version is committed: nothing remains to release, and the rest of
    /// the publish is not interrupted through this value.
    fn committed(self);
}

/// The CLI's [`Interrupt`]: SIGINT and SIGTERM.
///
/// The handlers are installed when the stop is first polled, so every step
/// before the reservation stops as it always did. Once installed they stay for
/// the life of the process, so after the commit a signal still ends the
/// process, as it did before them.
pub struct Signals {
    stop: Pin<Box<dyn Future<Output = i32> + Send>>,
}

impl Signals {
    /// A stop on SIGINT or SIGTERM, not yet installed.
    pub fn new() -> Self {
        Self {
            stop: Box::pin(interrupted()),
        }
    }
}

impl Default for Signals {
    fn default() -> Self {
        Self::new()
    }
}

impl Interrupt for Signals {
    fn requested(&mut self) -> impl Future<Output = i32> + Send + '_ {
        &mut self.stop
    }

    fn stopped(self, signal: i32, released: bool) -> CliError {
        stopped(signal, released)
    }

    fn committed(self) {
        let stop = self.stop;
        tokio::spawn(async move {
            let signal = stop.await;
            std::process::exit(128 + signal);
        });
    }
}

/// Runs `publish`.
pub async fn execute(
    args: &PublishArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
    policy: Option<&dyn InputPolicy>,
    mut interrupt: impl Interrupt,
) -> Executed<PublishReport> {
    // Resolved first, so a bad value sends nothing.
    let concurrent = args.transfers()?;
    // --temporary D is --public --expires-in D --delete-after D.
    let requested = requested_visibility(args)?;
    let public = args.temporary.is_some() || requested == AccessState::Public;
    let expires_in = args.temporary.or(args.expires_in);
    let delete_in = args.temporary.or(args.delete_after);
    // A trial ignores --expires-in (below), so it needs no --public either.
    if expires_in.is_some() && !public && args.trial.is_none() {
        return Err(CliError::local(Error::InvalidRequest(
            "--expires-in applies to a public link; add --public".to_owned(),
        ))
        .into());
    }
    let target = args
        .update
        .as_deref()
        .map(ArtifactId::parse)
        .transpose()
        .map_err(CliError::local)?;
    // --trial D publishes the same input as a separate artifact, as
    // --temporary D would, whatever the other flags say about the real
    // publish. The artifact named by --update is validated above and then
    // never sent to the server: no request of a trial names it.
    let trial_of = args.trial.and(target.clone());
    let mut trial_note = None;
    let (public, expires_in, delete_in, target) = match args.trial {
        Some(seconds) => {
            let unused: Vec<&str> = [
                ("--update", target.is_some()),
                ("--expires-in", args.expires_in.is_some()),
                ("--delete-after", args.delete_after.is_some()),
            ]
            .into_iter()
            .filter_map(|(flag, given)| given.then_some(flag))
            .collect();
            if !unused.is_empty() {
                trial_note = Some(format!(
                    "--trial publishes a separate copy; {} not applied",
                    match unused.as_slice() {
                        [one] => format!("{one} was"),
                        many => format!("{} were", many.join(", ")),
                    }
                ));
            }
            (true, Some(seconds), Some(seconds), None)
        }
        None => (public, expires_in, delete_in, target),
    };
    let limits = capabilities::local_limits();
    let options = SelectionOptions {
        directory: args.directory,
        allow_repository_layout: args.allow_repository_layout,
        policy,
    };
    let selection = selection::select(&args.path, &options, &limits, diagnostics)?;
    let choice = manifest::choose(args)?;
    let prepared = manifest::prepare(&selection, &choice, &limits, policy, diagnostics)?;
    // Said once the input is known to be publishable, not before a refusal.
    if let Some(note) = trial_note {
        diagnostics.note(note);
    }
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    // A manifest that requires a Presentation Profile, or a bundle with more
    // files than the default `maxFiles`, is compared with the server's
    // capabilities before anything with a side effect: an older server, one
    // without the profile, or one with a lower file limit stops the command
    // here.
    capabilities::require_admissible(&client, &prepared.manifest, prepared.declared.len()).await?;

    // An update's artifact exists already, and an existing artifact link would
    // serve the new version the moment it commits. So its deletion is
    // scheduled before the upload starts: a credential without the delete
    // scope fails before any new content exists, let alone becomes public.
    let scheduled_early = match (&target, delete_in) {
        (Some(artifact_id), Some(seconds)) => Some(
            schedule_deletion(
                &client,
                artifact_id,
                seconds,
                diagnostics,
                "nothing was uploaded",
            )
            .await?,
        ),
        _ => None,
    };

    let request = CreateUploadRequest {
        artifact_id: target.clone(),
        manifest: prepared.manifest.clone(),
        files: prepared.declared.clone(),
    };
    // A stop from here until the upload is finalized releases the
    // reservation before the command ends.
    let key = new_idempotency_key()?;
    let reservation = tokio::select! {
        biased;
        signal = interrupt.requested() => {
            // The server may have made the reservation although its answer
            // never arrived. The same key names it again, or makes it now;
            // either way the reservation has an identifier to release.
            let replay = tokio::time::timeout(ABORT_TIMEOUT, client.create_upload(&request, &key));
            let released = match replay.await {
                Ok(Ok(reservation)) => client.abort_upload(&reservation.upload_id).await.is_ok(),
                // The server refused it, so there is no reservation.
                Ok(Err(CliError::Remote(_))) => true,
                _ => false,
            };
            return Err(interrupt.stopped(signal, released).into());
        }
        reservation = client.create_upload(&request, &key) => reservation?,
    };
    if reservation.state != UploadState::Pending {
        return Err(CliError::local(Error::Conflict(format!(
            "the server answered the upload reservation with state {:?} instead of pending",
            reservation.state
        )))
        .into());
    }

    // From here the reservation holds one of the credential's upload slots
    // until it is finalized. A failure or an interrupt gives the slot back
    // instead of leaving it to expire.
    let upload = async {
        // Indexed once, so matching each file to its identifier does not rescan
        // the reservation.
        let assigned_by_path: HashMap<&str, &UploadFile> = reservation
            .files
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();
        let selected_by_path: HashMap<&str, &SelectedFile> = selection
            .files
            .iter()
            .map(|file| (file.bundle_path.as_str(), file))
            .collect();
        // Every file is matched to its identifier before the first byte is sent, so
        // a reservation that lacks one fails without a transfer.
        let transfers = prepared
            .declared
            .iter()
            .map(|declared| {
                let selected = selected_file(&selected_by_path, declared)?;
                let assigned = assigned_by_path
                    .get(declared.path.as_str())
                    .copied()
                    .ok_or_else(|| {
                        CliError::local(Error::Unavailable(format!(
                            "the server did not assign a file identifier for {}",
                            declared.path
                        )))
                    })?;
                Ok((declared, selected, assigned))
            })
            .collect::<CliResult<Vec<_>>>()?;
        let upload_id = &reservation.upload_id;
        let api = &client;
        run_bounded(
            transfers
                .into_iter()
                .map(|(declared, selected, assigned)| async move {
                    let file = selected.open_for_transfer(diagnostics)?;
                    let (stored, local_digest) = api
                        .upload_file(upload_id, &assigned.file_id, file, declared.size_bytes)
                        .await?;
                    // The bytes that were sent must be the bytes that were validated
                    // at selection. This is the decisive check against a path swap:
                    // an inode number can be recycled and a coarse clock can report
                    // the same modification time, so identity and timestamps can
                    // agree for two different files while their content does not.
                    selected.verify_sent_content(local_digest, diagnostics)?;
                    verify_stored_file(&stored, local_digest, declared)?;
                    // A writer that touched the file during the transfer could have
                    // changed what was read; refuse to finalize instead of
                    // committing uncertain content.
                    selected.verify_unchanged(diagnostics)
                }),
            usize::from(concurrent),
        )
        .await?;

        client.finalize_upload(&reservation.upload_id).await
    };
    let finalized = tokio::select! {
        biased;
        signal = interrupt.requested() => {
            let released = client.abort_upload(&reservation.upload_id).await.is_ok();
            return Err(interrupt.stopped(signal, released).into());
        }
        outcome = upload => match outcome {
            Ok(finalized) => finalized,
            Err(error) => {
                // Best effort, and silent: the failure above is what the
                // operator needs. An older server has no such request, and a
                // finalization whose answer was lost refuses it.
                let _ = client.abort_upload(&reservation.upload_id).await;
                return Err(error.into());
            }
        },
    };
    interrupt.committed();
    if let Some(target) = &target
        && &finalized.artifact_id != target
    {
        return Err(CliError::local(Error::Unavailable(
            "the server committed the update to a different artifact".to_owned(),
        ))
        .into());
    }
    if finalized.access_state != AccessState::Private && target.is_none() {
        return Err(CliError::local(Error::Unavailable(
            "the server committed a new version with a disclosure state other than private"
                .to_owned(),
        ))
        .into());
    }
    let mut schedule_unknown = false;
    // A new artifact exists only now. Its deletion is scheduled before any
    // link is created, so a credential without the delete scope fails before
    // anything becomes public.
    let delete_after = match (scheduled_early, delete_in) {
        (Some(delete_after), _) => Some(delete_after),
        (None, Some(seconds)) => Some(
            schedule_deletion(
                &client,
                &finalized.artifact_id,
                seconds,
                diagnostics,
                &format!(
                    "committed {} as {}; no new public link was created{}",
                    finalized.version_id,
                    finalized.artifact_id,
                    if args.trial.is_some() {
                        "; the trial copy remains, private, until it is deleted"
                    } else {
                        ""
                    }
                ),
            )
            .await?,
        ),
        // An update keeps the artifact's schedule; report it. A failed read
        // (for example without read_private) proves nothing, so the schedule
        // is reported as unknown rather than absent.
        (None, None) if target.is_some() => match client.artifact(&finalized.artifact_id).await {
            Ok(detail) => detail.delete_after,
            Err(_) => {
                schedule_unknown = true;
                None
            }
        },
        (None, None) => None,
    };
    let request = PublicationRequest {
        expires_in_seconds: expires_in,
    };
    let (url, preview_image_url, expires_at) = if public {
        let publication = match client
            .publish_artifact(&finalized.artifact_id, &request)
            .await
        {
            Ok(publication) => publication,
            Err(error) => {
                if diagnostics.wants_human_notes() {
                    // An update is committed before the link request, so an
                    // artifact link that already exists serves it now, with
                    // whatever expiry it had. Say so rather than "private".
                    // A check that fails proves nothing, so it is reported as
                    // unknown, never as private.
                    let serving = match &target {
                        Some(_) => {
                            existing_link(&client, &finalized.artifact_id, &finalized.version_id)
                                .await
                                .map(|(url, _)| url)
                        }
                        None => Ok(None),
                    };
                    diagnostics.human_note(match serving {
                        Ok(Some(url)) => format!(
                            "committed {} as {}; the artifact's existing public link already \
                             serves it, unchanged by this request: {url}",
                            finalized.version_id, finalized.artifact_id
                        ),
                        Ok(None) => format!(
                            "uploaded privately as {} ({}); the public link was not created",
                            finalized.artifact_id, finalized.version_id
                        ),
                        Err(_) => format!(
                            "committed {} as {}; whether an existing public link serves it \
                             could not be checked",
                            finalized.version_id, finalized.artifact_id
                        ),
                    });
                }
                return Err(error.into());
            }
        };
        let url = checked_public_url(
            &publication,
            &finalized.artifact_id,
            Some(&finalized.version_id),
        )?;
        let preview_image_url =
            checked_preview_image_url(&publication, &url, |note| diagnostics.note(note));
        (
            Some(url),
            preview_image_url,
            checked_expiry(&publication, &request)?,
        )
    } else if target.is_some() {
        // An update without --public: an existing artifact link already shows
        // this version, so report it instead of claiming the upload is private.
        // The listing and the version carry no preview image URL, so none is
        // reported here.
        let (url, expires_at) =
            existing_link(&client, &finalized.artifact_id, &finalized.version_id).await?;
        (url, None, expires_at)
    } else {
        (None, None, None)
    };
    // A trial sets both from one duration in two requests, so a second's
    // difference between them is not worth a note.
    if args.trial.is_none()
        && let (Some(delete_after), Some(expires_at)) = (delete_after, expires_at)
        && expires_at > delete_after
    {
        diagnostics.human_note(
            "the link expiry is after the scheduled deletion; the link stops working when the \
             artifact is deleted",
        );
    }
    Ok(PublishReport {
        artifact_id: finalized.artifact_id,
        version_id: finalized.version_id,
        access_state: if url.is_some() {
            AccessState::Public
        } else {
            AccessState::Private
        },
        url,
        preview_image_url,
        expires_at,
        delete_after,
        delete_after_unknown: schedule_unknown,
        trial: args.trial.is_some(),
        trial_of,
    })
}

/// Reports an interrupt during the upload and ends the process with the
/// conventional status of one that a signal stopped.
fn stopped(signal: i32, released: bool) -> ! {
    eprintln!(
        "etalink: interrupted; nothing was published, and the unfinished upload {}",
        if released {
            "was released"
        } else {
            "expires on the server by itself"
        }
    );
    std::process::exit(128 + signal)
}

/// Resolves with the signal number when the operator or a supervisor asks the
/// command to stop (SIGINT, SIGTERM). Never resolves if the handlers cannot be
/// installed; the signals then stop the process as they did before.
async fn interrupted() -> i32 {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = interrupt.recv() => SignalKind::interrupt().as_raw_value(),
        _ = terminate.recv() => SignalKind::terminate().as_raw_value(),
    }
}

/// Schedules an artifact's deletion and returns the scheduled time.
///
/// When the request fails, its effect is unknown: the server may have applied
/// it before the response was lost, and a rejected replacement leaves an
/// earlier schedule in force. So the schedule is read back and reported as it
/// actually is, or as unknown when that read fails too; `context` says what
/// happened to the rest of the command.
async fn schedule_deletion(
    client: &ApiClient,
    artifact_id: &ArtifactId,
    seconds: u64,
    diagnostics: Diagnostics,
    context: &str,
) -> CliResult<Timestamp> {
    match client.set_retention(artifact_id, seconds).await {
        Ok(response) if &response.artifact_id == artifact_id => {
            response.delete_after.ok_or_else(|| {
                CliError::local(Error::Unavailable(
                    "the server did not report the scheduled deletion".to_owned(),
                ))
            })
        }
        Ok(_) => Err(CliError::local(Error::Unavailable(
            "the server scheduled the deletion of a different artifact".to_owned(),
        ))),
        Err(error) => {
            if diagnostics.wants_human_notes() {
                let state = match client.artifact(artifact_id).await {
                    Ok(detail) => match detail.delete_after {
                        Some(at) => format!("its deletion is scheduled for {}", format_utc(at)),
                        None => "its deletion is not scheduled".to_owned(),
                    },
                    Err(_) => "whether its deletion is scheduled could not be checked".to_owned(),
                };
                diagnostics.human_note(format!("{context}; {state}"));
            }
            Err(error)
        }
    }
}

/// The checked URL and expiry of the artifact link that serves `version_id`,
/// the version just committed, when one is active.
///
/// The listing reports one link per artifact, which may be a pinned link to an
/// older version. A freshly committed version cannot have a pinned link yet, so
/// it is public only through the artifact link, and the listing prefers that
/// link whenever it exists. The version's own access state therefore decides
/// whether the listed URL is the one that serves it.
///
/// The listing is read first. A link can stop (expire or be withdrawn) between
/// the two reads but not come back, so a version that is still public at the
/// second read had its artifact link active, and listed, at the first.
async fn existing_link(
    client: &ApiClient,
    artifact_id: &ArtifactId,
    version_id: &VersionId,
) -> CliResult<(Option<String>, Option<Timestamp>)> {
    let listing = client
        .list_artifacts(&etalink_core::ArtifactListQuery::default())
        .await?;
    let version = client.version_detail(artifact_id, version_id).await?;
    if version.access_state != AccessState::Public {
        return Ok((None, None));
    }
    let Some(entry) = listing
        .artifacts
        .into_iter()
        .find(|entry| &entry.artifact_id == artifact_id)
    else {
        return Ok((None, None));
    };
    let url = entry.url.as_deref().and_then(crate::list::checked_url);
    let expires_at = url.as_ref().and(entry.expires_at);
    Ok((url, expires_at))
}

/// The visibility the command line asks for.
///
/// Link sharing has no implementation in this build, so it is refused before
/// any request is made and no URL is invented. `--public` and
/// `--visibility public` are the same request.
pub fn requested_visibility(args: &PublishArgs) -> CliResult<AccessState> {
    if args.share {
        return Err(Error::unsupported("link sharing (--share)").into());
    }
    match (args.visibility.as_str(), args.public) {
        ("private", false) => Ok(AccessState::Private),
        ("private" | "public", true) | ("public", false) => Ok(AccessState::Public),
        ("link", _) => Err(Error::unsupported("link visibility (--visibility link)").into()),
        _ => Err(Error::unsupported("a visibility other than private or public").into()),
    }
}

/// Runs `jobs` with at most `limit` of them in flight, and stops at the first
/// failure.
///
/// A job is created, and so starts, only when a slot is free: with a limit of 1
/// each job starts after the previous one succeeded, which is the sequential
/// order. When a job fails, the jobs in flight are dropped — their requests end
/// unfinished, so the server records nothing for them — no further job starts,
/// and the failure is returned. The caller finalizes only after `Ok`, so a
/// failed transfer never reaches finalization.
///
/// Every job in flight is polled on each wake. The limit is small (at most
/// [`crate::cli::MAX_TRANSFERS`]), so this costs less than a task per job and
/// needs neither `'static` jobs nor another dependency.
async fn run_bounded<F>(jobs: impl IntoIterator<Item = F>, limit: usize) -> CliResult<()>
where
    F: Future<Output = CliResult<()>>,
{
    let limit = limit.max(1);
    let mut pending = jobs.into_iter();
    let mut running: Vec<Pin<Box<F>>> = Vec::with_capacity(limit);
    std::future::poll_fn(|context| {
        loop {
            while running.len() < limit {
                match pending.next() {
                    Some(job) => running.push(Box::pin(job)),
                    None => break,
                }
            }
            if running.is_empty() {
                return Poll::Ready(Ok(()));
            }
            let mut finished = false;
            let mut index = 0;
            while index < running.len() {
                match running[index].as_mut().poll(context) {
                    Poll::Ready(Ok(())) => {
                        // The order of the remaining jobs does not matter:
                        // every one is polled before this call returns.
                        drop(running.swap_remove(index));
                        finished = true;
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => index += 1,
                }
            }
            // A finished job freed a slot: start the next ones and poll them
            // now, so each registers its waker before this call returns.
            if !finished {
                return Poll::Pending;
            }
        }
    })
    .await
}

/// Finds the selected file that declares `declared`.
fn selected_file<'a>(
    selected_by_path: &HashMap<&str, &'a SelectedFile>,
    declared: &DeclaredFile,
) -> CliResult<&'a SelectedFile> {
    selected_by_path
        .get(declared.path.as_str())
        .copied()
        .ok_or_else(|| {
            CliError::local(Error::Internal(format!(
                "the declared file {} is missing from the selection",
                declared.path
            )))
        })
}

/// Compares what the server stored against the bytes this client sent.
///
/// A mismatch means the upload cannot be trusted, so it is reported as a failed
/// transfer and the upload is not finalized.
fn verify_stored_file(
    stored: &StoredFile,
    local_digest: Sha256Digest,
    declared: &DeclaredFile,
) -> CliResult<()> {
    if stored.size_bytes != declared.size_bytes {
        return Err(CliError::local(Error::Unavailable(format!(
            "the server stored {} bytes for {} but {} were declared and sent",
            stored.size_bytes, declared.path, declared.size_bytes
        ))));
    }
    if stored.sha256 != local_digest {
        return Err(CliError::local(Error::Unavailable(format!(
            "the digest the server reported for {} does not match the digest of the bytes this \
             client sent; the upload is not finalized",
            declared.path
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn publish_args(extra: &[&str]) -> PublishArgs {
        let mut arguments = vec!["etalink", "publish", "index.html"];
        arguments.extend_from_slice(extra);
        let cli = crate::cli::Cli::try_parse_from(arguments).unwrap();
        let crate::cli::Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        args
    }

    #[test]
    fn link_sharing_flags_are_refused_with_unsupported_and_exit_three() {
        for extra in [
            vec!["--visibility", "link"],
            vec!["--visibility", "link", "--public"],
            vec!["--share"],
            vec!["--share", "--public"],
            vec!["--visibility", "secret"],
        ] {
            let error = requested_visibility(&publish_args(&extra)).unwrap_err();
            assert_eq!(
                error.code(),
                etalink_core::ErrorCode::Unsupported,
                "{extra:?}"
            );
            assert_eq!(
                error.exit_code(),
                crate::failure::exit::UNSUPPORTED,
                "{extra:?}"
            );
        }
        assert_eq!(
            requested_visibility(&publish_args(&[])).unwrap(),
            AccessState::Private
        );
        assert_eq!(
            requested_visibility(&publish_args(&["--visibility", "private"])).unwrap(),
            AccessState::Private
        );
        for extra in [
            vec!["--public"],
            vec!["--visibility", "public"],
            vec!["--visibility", "public", "--public"],
            vec!["--visibility", "private", "--public"],
        ] {
            assert_eq!(
                requested_visibility(&publish_args(&extra)).unwrap(),
                AccessState::Public,
                "{extra:?}"
            );
        }
    }
}
