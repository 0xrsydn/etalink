//! Concurrent file transfers within one reservation.
//!
//! Transfers of different files of one reservation run at the same time; two
//! transfers of the same file, and a transfer and finalization, do not. These
//! tests hold request bodies open to put the server in each of those states and
//! check what may be committed:
//!
//! - every file of a reservation can be in flight at once, and finalization
//!   then commits each file's own digest;
//! - a second transfer of a file waits for the first, so the record describes
//!   the bytes at the object key;
//! - finalization waits for every transfer in flight, and a transfer that
//!   arrives while it waits sees the committed reservation and publishes
//!   nothing;
//! - one failed transfer among concurrent ones leaves the reservation
//!   incomplete and the artifact unreadable.
//!
//! Every assertion is made through the real router, the real SQLite store, and
//! the real filesystem object store; nothing is mocked.

mod support;

use std::future::Future;
use std::pin::Pin;

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use etalink_core::Scope;
use futures_util::future::join_all;
use futures_util::{StreamExt, stream};
use sha2::{Digest, Sha256};
use support::{TestCredential, TestResponse, TestServer, manifest, upload_body};
use tokio::sync::oneshot;
use tokio::time::{Duration, timeout};

/// How long a request that must be waiting is given to finish anyway.
const MUST_WAIT: Duration = Duration::from_millis(200);

/// How long the test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(10);

type Pending<'a> = Pin<Box<dyn Future<Output = TestResponse> + 'a>>;

/// A server and a credential that holds every private scope in `owner-a`.
async fn owner() -> (TestServer, TestCredential) {
    let server = TestServer::start().await;
    let owner = server
        .credential(
            "owner-a",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    (server, owner)
}

/// A reservation of a `file` bundle.
struct Reservation {
    upload_id: String,
    artifact_id: String,
    version_id: String,
    file_ids: Vec<String>,
}

impl Reservation {
    fn file_path(&self, index: usize) -> String {
        format!(
            "/v1/uploads/{}/files/{}",
            self.upload_id, self.file_ids[index]
        )
    }

    fn download_path(&self, index: usize) -> String {
        format!(
            "/v1/artifacts/{}/versions/{}/files/{}",
            self.artifact_id, self.version_id, self.file_ids[index]
        )
    }
}

/// Reserves a `file` bundle whose files have the lengths of `contents`.
async fn reserve(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    contents: &[Vec<u8>],
) -> Reservation {
    let paths: Vec<String> = (0..contents.len())
        .map(|index| format!("part-{index}.bin"))
        .collect();
    let files: Vec<(&str, u64)> = paths
        .iter()
        .zip(contents)
        .map(|(path, content)| (path.as_str(), content.len() as u64))
        .collect();
    let created = server
        .create_upload(
            owner,
            key,
            &upload_body(&manifest("file", key, None), &files),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    Reservation {
        upload_id: created["uploadId"].as_str().unwrap().to_owned(),
        artifact_id: created["artifactId"].as_str().unwrap().to_owned(),
        version_id: created["versionId"].as_str().unwrap().to_owned(),
        file_ids: created["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["fileId"].as_str().unwrap().to_owned())
            .collect(),
    }
}

/// A body that sends `content` in two halves and waits between them until the
/// test releases it. `started` fires when the server reads the first half,
/// which happens only once the transfer holds its locks.
struct HeldBody {
    body: Body,
    started: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

fn held_body(content: &[u8]) -> HeldBody {
    let (first, second) = content.split_at(content.len() / 2);
    let (first, second) = (
        Bytes::copy_from_slice(first),
        Bytes::copy_from_slice(second),
    );
    let (started_tx, started) = oneshot::channel();
    let (release, release_rx) = oneshot::channel::<()>();
    let body = stream::once(async move {
        let _ = started_tx.send(());
        Ok::<_, std::io::Error>(first)
    })
    .chain(stream::once(async move {
        release_rx.await.expect("the body was released");
        Ok::<_, std::io::Error>(second)
    }));
    HeldBody {
        body: Body::from_stream(body),
        started,
        release,
    }
}

/// `sha256:` and the lowercase hexadecimal digest of `content`.
fn digest(content: &[u8]) -> String {
    let hex: String = Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// Distinct content for `count` files, each long enough to arrive in two
/// halves.
fn contents(count: usize, label: &str) -> Vec<Vec<u8>> {
    (0..count)
        .map(|index| format!("{label} file {index}: {}", "x".repeat(index * 7)).into_bytes())
        .collect()
}

/// The `storedFiles` array a reservation currently reports.
async fn stored_files(
    server: &TestServer,
    owner: &TestCredential,
    upload_id: &str,
) -> Vec<serde_json::Value> {
    let status = server
        .get(&format!("/v1/uploads/{upload_id}"), Some(owner))
        .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    status.json()["storedFiles"].as_array().cloned().unwrap()
}

/// Asserts that each committed file serves exactly `contents[index]` and
/// carries its digest.
async fn assert_committed(
    server: &TestServer,
    owner: &TestCredential,
    reservation: &Reservation,
    contents: &[Vec<u8>],
) {
    for (index, content) in contents.iter().enumerate() {
        let download = server
            .get(&reservation.download_path(index), Some(owner))
            .await;
        assert_eq!(download.status, StatusCode::OK, "{}", download.text());
        assert_eq!(
            download.body.as_ref(),
            content.as_slice(),
            "file {index} serves other bytes"
        );
        assert_eq!(
            download.required_header("etag"),
            format!("\"{}\"", digest(content)),
            "file {index} was committed with another digest"
        );
    }
}

#[tokio::test]
async fn every_file_of_a_reservation_can_be_in_flight_and_finalize_commits_each_digest() {
    let (server, owner) = owner().await;
    let contents = contents(6, "concurrent");
    let reservation = reserve(&server, &owner, "concurrent", &contents).await;

    let mut started = Vec::new();
    let mut releases = Vec::new();
    let mut puts: Vec<Pending<'_>> = Vec::new();
    for (index, content) in contents.iter().enumerate() {
        let held = held_body(content);
        started.push(held.started);
        releases.push(held.release);
        let path = reservation.file_path(index);
        let server = &server;
        let owner = &owner;
        puts.push(Box::pin(async move {
            server.put(&path, Some(owner), &[], held.body).await
        }));
    }
    // Every transfer reads its first half while the others are still open:
    // none waits for another file of the same reservation.
    let mut puts = join_all(puts);
    tokio::select! {
        responses = &mut puts => panic!(
            "a transfer ended before it was released: {:?}",
            responses.iter().map(TestResponse::text).collect::<Vec<_>>()
        ),
        all = timeout(DEADLINE, join_all(started)) => {
            all.expect("transfers of different files waited for each other");
        }
    }
    for release in releases {
        release.send(()).expect("release a transfer");
    }
    let responses = puts.await;
    for (index, response) in responses.iter().enumerate() {
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        assert_eq!(response.json()["sha256"], digest(&contents[index]));
    }
    assert_eq!(
        stored_files(&server, &owner, &reservation.upload_id)
            .await
            .len(),
        contents.len()
    );

    let finalized = server.finalize(&owner, &reservation.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    assert_eq!(finalized.json()["fileCount"], contents.len());
    assert_committed(&server, &owner, &reservation, &contents).await;
}

#[tokio::test]
async fn a_second_transfer_of_the_same_file_waits_and_the_record_matches_the_stored_bytes() {
    let (server, owner) = owner().await;
    let first = b"first transfer of the file".to_vec();
    let second = first.to_ascii_uppercase();
    assert_ne!(first, second);
    let reservation = reserve(&server, &owner, "same-file", std::slice::from_ref(&first)).await;
    let path = reservation.file_path(0);

    let held = held_body(&first);
    let mut first_put = Box::pin(server.put(&path, Some(&owner), &[], held.body));
    tokio::select! {
        response = &mut first_put => panic!("the first transfer ended early: {}", response.text()),
        started = held.started => started.expect("the first transfer started"),
    }

    // The second transfer has its whole body, yet must not clear, publish, or
    // record anything while the first one is open.
    let mut second_put = Box::pin(server.put_file(
        &owner,
        &reservation.upload_id,
        &reservation.file_ids[0],
        &second,
    ));
    assert!(
        timeout(MUST_WAIT, &mut second_put).await.is_err(),
        "two transfers of the same file overlapped"
    );

    held.release.send(()).expect("release the first transfer");
    let first_response = first_put.await;
    assert_eq!(
        first_response.status,
        StatusCode::OK,
        "{}",
        first_response.text()
    );
    assert_eq!(first_response.json()["sha256"], digest(&first));
    let second_response = timeout(DEADLINE, second_put)
        .await
        .expect("the second transfer never ran");
    assert_eq!(
        second_response.status,
        StatusCode::OK,
        "{}",
        second_response.text()
    );
    assert_eq!(second_response.json()["sha256"], digest(&second));

    // The later transfer wrote both the object and the record.
    let files = stored_files(&server, &owner, &reservation.upload_id).await;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["sha256"], digest(&second));
    let finalized = server.finalize(&owner, &reservation.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    assert_committed(&server, &owner, &reservation, &[second]).await;
}

#[tokio::test]
async fn finalize_waits_for_every_transfer_in_flight_and_a_later_transfer_publishes_nothing() {
    let (server, owner) = owner().await;
    let original = contents(3, "original");
    let reservation = reserve(&server, &owner, "finalize-race", &original).await;
    for (index, content) in original.iter().enumerate() {
        let stored = server
            .put_file(
                &owner,
                &reservation.upload_id,
                &reservation.file_ids[index],
                content,
            )
            .await;
        assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    }

    // Two replacements of different files are in flight at once.
    let replaced: Vec<Vec<u8>> = original
        .iter()
        .map(|content| content.to_ascii_uppercase())
        .collect();
    let held_0 = held_body(&replaced[0]);
    let held_1 = held_body(&replaced[1]);
    let (path_0, path_1) = (reservation.file_path(0), reservation.file_path(1));
    let mut put_0 = Box::pin(server.put(&path_0, Some(&owner), &[], held_0.body));
    let mut put_1 = Box::pin(server.put(&path_1, Some(&owner), &[], held_1.body));
    let both_started = async {
        held_0.started.await.expect("replacement 0 started");
        held_1.started.await.expect("replacement 1 started");
    };
    tokio::select! {
        response = &mut put_0 => panic!("replacement 0 ended early: {}", response.text()),
        response = &mut put_1 => panic!("replacement 1 ended early: {}", response.text()),
        started = timeout(DEADLINE, both_started) => {
            started.expect("transfers of different files waited for each other");
        }
    }

    let mut finalize = Box::pin(server.finalize(&owner, &reservation.upload_id));
    assert!(
        timeout(MUST_WAIT, &mut finalize).await.is_err(),
        "finalize passed two transfers in flight"
    );

    // A transfer that arrives while finalize waits queues behind it. Its body
    // has the declared length, so only the lock can keep it out.
    let late = vec![b'L'; original[2].len()];
    let mut late_put = Box::pin(server.put_file(
        &owner,
        &reservation.upload_id,
        &reservation.file_ids[2],
        &late,
    ));
    assert!(
        timeout(MUST_WAIT, &mut late_put).await.is_err(),
        "a transfer passed a waiting finalize"
    );

    // One replacement done is not enough.
    held_0.release.send(()).expect("release replacement 0");
    let response_0 = put_0.await;
    assert_eq!(response_0.status, StatusCode::OK, "{}", response_0.text());
    assert!(
        timeout(MUST_WAIT, &mut finalize).await.is_err(),
        "finalize passed the remaining transfer in flight"
    );

    held_1.release.send(()).expect("release replacement 1");
    let response_1 = put_1.await;
    assert_eq!(response_1.status, StatusCode::OK, "{}", response_1.text());
    let finalized = timeout(DEADLINE, finalize)
        .await
        .expect("finalize never ran");
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());

    // The late transfer ran after the commit decided: it is refused and the
    // committed third file keeps its bytes.
    let late_response = timeout(DEADLINE, late_put)
        .await
        .expect("the late transfer never ran");
    assert_eq!(
        late_response.status,
        StatusCode::CONFLICT,
        "{}",
        late_response.text()
    );
    assert_eq!(late_response.error_code(), "conflict");
    let committed = vec![
        replaced[0].clone(),
        replaced[1].clone(),
        original[2].clone(),
    ];
    assert_committed(&server, &owner, &reservation, &committed).await;
}

#[tokio::test]
async fn one_failed_transfer_among_concurrent_ones_leaves_the_reservation_unreadable() {
    let (server, owner) = owner().await;
    let contents = contents(4, "partial");
    let reservation = reserve(&server, &owner, "partial", &contents).await;

    // File 2's body dies halfway, as a dropped connection does; the others
    // complete at the same time.
    let broken = {
        let half = Bytes::copy_from_slice(&contents[2][..contents[2].len() / 2]);
        Body::from_stream(stream::iter(vec![
            Ok::<_, std::io::Error>(half),
            Err(std::io::Error::other("the client went away")),
        ]))
    };
    let mut puts: Vec<Pending<'_>> = Vec::new();
    let mut broken = Some(broken);
    for (index, content) in contents.iter().enumerate() {
        let path = reservation.file_path(index);
        let body = match index {
            2 => broken.take().unwrap(),
            _ => Body::from(content.clone()),
        };
        let server = &server;
        let owner = &owner;
        puts.push(Box::pin(async move {
            server.put(&path, Some(owner), &[], body).await
        }));
    }
    let responses = join_all(puts).await;
    for (index, response) in responses.iter().enumerate() {
        if index == 2 {
            assert_eq!(
                response.status,
                StatusCode::BAD_REQUEST,
                "{}",
                response.text()
            );
            assert_eq!(response.error_code(), "invalid_request");
        } else {
            assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        }
    }

    let files = stored_files(&server, &owner, &reservation.upload_id).await;
    assert_eq!(files.len(), 3, "the failed transfer left a record");
    assert!(
        files
            .iter()
            .all(|file| file["fileId"] != reservation.file_ids[2].as_str()),
        "the failed file is reported as stored"
    );
    let refused = server.finalize(&owner, &reservation.upload_id).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.error_code(), "invalid_request");
    let artifact = server
        .get(
            &format!("/v1/artifacts/{}", reservation.artifact_id),
            Some(&owner),
        )
        .await;
    assert_eq!(
        artifact.status,
        StatusCode::NOT_FOUND,
        "an incomplete reservation became readable"
    );
    assert_eq!(
        server
            .get(&reservation.download_path(0), Some(&owner))
            .await
            .status,
        StatusCode::NOT_FOUND,
        "a stored file of an incomplete reservation became readable"
    );

    // Resending the failed file completes the reservation.
    let retried = server
        .put_file(
            &owner,
            &reservation.upload_id,
            &reservation.file_ids[2],
            &contents[2],
        )
        .await;
    assert_eq!(retried.status, StatusCode::OK, "{}", retried.text());
    let finalized = server.finalize(&owner, &reservation.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    assert_committed(&server, &owner, &reservation, &contents).await;
}
