//! Multipart listing cursor regression tests against a synthetic loopback S3.
//!
//! The S3 adapter lists uploads under their logical destination keys, but
//! provider continuation markers name physical staging keys and can differ
//! from listed upload identifiers. This endpoint requires its returned
//! markers, so deriving a cursor from the last upload skips same-key uploads.
//!
//! Nothing here contacts a real S3 or Garage endpoint; the endpoint is a
//! `TcpListener` on loopback that answers exactly the request shapes the adapter
//! sends.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use etalink_core::Timestamp;
use etalink_store::{
    CleanupPolicy, MultipartUploadId, ObjectKey, ObjectKeyPrefix, ObjectStore, ReferencedObjects,
    S3Config, S3Credentials, S3ObjectStore, StoreLimits, cleanup,
};

/// The two destination keys the fake endpoint holds uploads for.
const KEY_ONE: &str =
    "versions/ver_00000000000000000000000000000001/fl_00000000000000000000000000000001";
const KEY_TWO: &str =
    "versions/ver_00000000000000000000000000000001/fl_00000000000000000000000000000002";

/// `initiated` values ordered so one fixture upload is recent.
const RECENT: &str = "2020-03-03T00:00:00.000Z";
const OLDER: &str = "2020-02-02T00:00:00.000Z";
const OLDEST: &str = "2020-01-01T00:00:00.000Z";
/// The cleanup cutoff (2020-02-15T00:00:00Z): after `OLDEST` and `OLDER`,
/// before `RECENT`.
const CUTOFF: i64 = 1_581_724_800;

#[derive(Clone)]
struct FakeUpload {
    /// Physical key the service lists, i.e. the staging key.
    key: String,
    upload_id: String,
    initiated: String,
}

#[derive(Default)]
struct FakeState {
    uploads: Mutex<Vec<FakeUpload>>,
}

/// A loopback S3 endpoint that serves `ListMultipartUploads`, an empty
/// `ListObjectsV2`, and `AbortMultipartUpload`.
struct FakeS3 {
    addr: SocketAddr,
    state: Arc<FakeState>,
}

impl FakeS3 {
    fn start(uploads: Vec<FakeUpload>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback endpoint");
        let addr = listener.local_addr().expect("endpoint address");
        let state = Arc::new(FakeState {
            uploads: Mutex::new(uploads),
        });
        let connection_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let state = Arc::clone(&connection_state);
                std::thread::spawn(move || {
                    let _ = serve(stream, &state);
                });
            }
        });
        Self { addr, state }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn remaining_upload_ids(&self) -> Vec<String> {
        self.state
            .uploads
            .lock()
            .expect("uploads")
            .iter()
            .map(|upload| upload.upload_id.clone())
            .collect()
    }
}

/// Suffix the adapter appends to a destination key to form its staging key.
const STAGING_SUFFIX: &str = "/_staging";

fn staging(key: &str) -> String {
    format!("{key}{STAGING_SUFFIX}")
}

fn fixture_uploads() -> Vec<FakeUpload> {
    vec![
        FakeUpload {
            key: staging(KEY_ONE),
            upload_id: "upload-1".to_owned(),
            initiated: RECENT.to_owned(),
        },
        FakeUpload {
            key: staging(KEY_ONE),
            upload_id: "upload-2".to_owned(),
            initiated: OLDER.to_owned(),
        },
        FakeUpload {
            key: staging(KEY_TWO),
            upload_id: "upload-3".to_owned(),
            initiated: OLDEST.to_owned(),
        },
    ]
}

fn store(endpoint: &str) -> S3ObjectStore {
    let credentials =
        S3Credentials::new("GK0123456789", "secret-value", None).expect("credentials");
    let config = S3Config::new(endpoint, "garage", "artifact-storage", credentials)
        .expect("s3 configuration");
    let limits = StoreLimits::new(1 << 20, 64 << 10).expect("store limits");
    S3ObjectStore::new(config, limits).expect("store")
}

fn serve(stream: TcpStream, state: &FakeState) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }
    let mut fields = request_line.split_whitespace();
    let method = fields.next().unwrap_or_default().to_owned();
    let target = fields.next().unwrap_or("/").to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target.as_str(), ""),
    };
    let params = parse_query(query);
    let path = percent_decode(path);
    let (status, body) = respond(&method, &path, &params, state);
    write_response(stream, status, &body)
}

fn respond(
    method: &str,
    path: &str,
    params: &BTreeMap<String, String>,
    state: &FakeState,
) -> (&'static str, String) {
    if method == "GET" && params.contains_key("uploads") {
        return ("200 OK", list_multipart_uploads(params, state));
    }
    if method == "GET" && params.get("list-type").map(String::as_str) == Some("2") {
        let xml = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
            "<Name>artifact-storage</Name><KeyCount>0</KeyCount>",
            "<MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
            "</ListBucketResult>"
        );
        return ("200 OK", xml.to_owned());
    }
    if method == "DELETE" && params.contains_key("uploadId") {
        let upload_id = params
            .get("uploadId")
            .map(String::as_str)
            .unwrap_or_default();
        state.uploads.lock().expect("uploads").retain(|upload| {
            upload.upload_id != upload_id || path != format!("/artifact-storage/{}", upload.key)
        });
        return ("204 No Content", String::new());
    }
    ("404 Not Found", String::new())
}

/// Emulates the service's documented key-marker/upload-id-marker ordering.
fn list_multipart_uploads(params: &BTreeMap<String, String>, state: &FakeState) -> String {
    let max = params
        .get("max-uploads")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1_000);
    let key_marker = params.get("key-marker").map(String::as_str).unwrap_or("");
    let upload_id_marker = params
        .get("upload-id-marker")
        .map(String::as_str)
        .unwrap_or("");
    let uploads = state.uploads.lock().expect("uploads").clone();
    let mut entries: Vec<&FakeUpload> = uploads
        .iter()
        .filter(|upload| after_marker(upload, key_marker, upload_id_marker))
        .collect();
    let truncated = entries.len() > max;
    entries.truncate(max);

    let mut xml = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<ListMultipartUploadsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        "<Bucket>artifact-storage</Bucket>"
    ));
    xml.push_str(&format!("<KeyMarker>{}</KeyMarker>", escape(key_marker)));
    xml.push_str(&format!(
        "<UploadIdMarker>{}</UploadIdMarker>",
        escape(upload_id_marker)
    ));
    xml.push_str(&format!("<MaxUploads>{max}</MaxUploads>"));
    xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
    if let Some(last) = entries.last() {
        xml.push_str(&format!(
            "<NextKeyMarker>{}</NextKeyMarker><NextUploadIdMarker>{}</NextUploadIdMarker>",
            escape(&last.key),
            escape(&format!("marker-{}", last.upload_id))
        ));
    }
    for upload in entries {
        xml.push_str(&format!(
            "<Upload><Key>{}</Key><UploadId>{}</UploadId><Initiated>{}</Initiated></Upload>",
            escape(&upload.key),
            escape(&upload.upload_id),
            upload.initiated
        ));
    }
    xml.push_str("</ListMultipartUploadsResult>");
    xml
}

/// True when `upload` sorts strictly after the `(key, upload-id)` marker.
fn after_marker(upload: &FakeUpload, key_marker: &str, upload_id_marker: &str) -> bool {
    if key_marker.is_empty() {
        return true;
    }
    // The provider's continuation token is not the listed upload identifier.
    // An unrecognized marker advances past the whole key, as R2 does.
    let upload_id_marker = upload_id_marker.strip_prefix("marker-").unwrap_or("");
    match upload.key.as_str().cmp(key_marker) {
        std::cmp::Ordering::Greater => true,
        // With no upload-id marker the service returns only keys strictly
        // greater than `key_marker`.
        std::cmp::Ordering::Equal => {
            !upload_id_marker.is_empty() && upload.upload_id.as_str() > upload_id_marker
        }
        std::cmp::Ordering::Less => false,
    }
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        params.insert(percent_decode(name), percent_decode(value));
    }
    params
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn write_response(mut stream: TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let response = if status.starts_with("204") {
        format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    };
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    stream.shutdown(Shutdown::Write)
}

fn key(value: &str) -> ObjectKey {
    ObjectKey::parse(value).expect("object key")
}

#[tokio::test]
async fn multipart_cursors_advance_through_the_physical_staging_keys() {
    let endpoint = FakeS3::start(fixture_uploads());
    let store = store(&endpoint.endpoint());
    let prefix = ObjectKeyPrefix::versions();

    // Page size one through three uploads: two keys, with two upload ids on the
    // first key, so both the key marker and the upload-id marker have to pair.
    let mut cursor = None;
    let mut seen: Vec<(String, String)> = Vec::new();
    for _ in 0..8 {
        let start = cursor.as_ref().map(|(key, upload)| (key, upload));
        let listing = store
            .list_multipart_uploads(&prefix, start, 1)
            .await
            .expect("list multipart uploads");
        assert!(listing.uploads.len() <= 1, "page exceeded the limit");
        cursor = listing.next_cursor;
        for upload in listing.uploads {
            seen.push((upload.key.as_str().to_owned(), upload.upload.to_string()));
        }
        if cursor.is_none() {
            break;
        }
    }
    assert!(
        cursor.is_none(),
        "pagination did not finish within the page bound"
    );

    assert_eq!(
        seen,
        vec![
            (KEY_ONE.to_owned(), "upload-1".to_owned()),
            (KEY_ONE.to_owned(), "upload-2".to_owned()),
            (KEY_TWO.to_owned(), "upload-3".to_owned()),
        ],
        "pagination repeated or skipped an upload"
    );
}

#[tokio::test]
async fn cleanup_converges_when_the_first_page_item_is_kept() {
    let endpoint = FakeS3::start(fixture_uploads());
    let store = store(&endpoint.endpoint());
    let policy = CleanupPolicy {
        expired_before: Timestamp::from_unix_seconds(CUTOFF).expect("timestamp"),
        abandoned_multipart_before: Timestamp::from_unix_seconds(CUTOFF).expect("timestamp"),
        batch_limit: 1,
    };

    // A one-entry page size forces a cursor between every upload. The first
    // upload is not abandoned yet, so the pass must still move past it.
    let mut cursor = None;
    let mut aborted = Vec::new();
    let mut skipped = 0;
    let mut passes = 0;
    while passes < 8 {
        let outcome = cleanup(&store, &ReferencedObjects::new(), &policy, cursor.as_ref())
            .await
            .expect("cleanup pass");
        aborted.extend(outcome.aborted.iter().map(MultipartUploadId::to_string));
        skipped += outcome.skipped_multipart_unexpired;
        passes += 1;
        cursor = outcome.cursor;
        if cursor.is_none() {
            break;
        }
    }

    assert!(
        cursor.is_none(),
        "cleanup did not converge: cursor repeated after {passes} passes"
    );
    assert_eq!(aborted, vec!["upload-2".to_owned(), "upload-3".to_owned()]);
    assert_eq!(
        skipped, 1,
        "the unexpired upload was skipped more than once"
    );

    assert_eq!(
        endpoint.remaining_upload_ids(),
        vec!["upload-1".to_owned()],
        "abort addressed the wrong physical upload"
    );

    let listing = store
        .list_multipart_uploads(&ObjectKeyPrefix::versions(), None, 8)
        .await
        .expect("list multipart uploads");
    assert_eq!(listing.uploads.len(), 1);
    assert_eq!(listing.uploads[0].key, key(KEY_ONE));
    assert_eq!(listing.uploads[0].upload.to_string(), "upload-1");
}
