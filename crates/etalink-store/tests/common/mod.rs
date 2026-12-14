//! Shared helpers for the `etalink-store` integration tests.
//!
//! Each integration test crate compiles this module separately, so helpers used
//! by only one test file are still public here.
#![allow(dead_code)]

use std::path::PathBuf;

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use etalink_core::{Error, FileId, Sha256Digest, VersionId};
use etalink_store::{ByteStream, FilesystemObjectStore, ObjectKey, StoreLimits};

/// A filesystem adapter rooted in a temporary directory that is deleted on drop.
pub struct TestStorage {
    /// The temporary root; dropped at the end of the test.
    pub directory: TempDir,
    /// The adapter under test.
    pub store: FilesystemObjectStore,
}

impl TestStorage {
    /// Builds a store with explicit streaming bounds.
    pub fn with_limits(max_object_bytes: u64, max_range_bytes: u64) -> Self {
        let directory = tempfile::tempdir().expect("temporary directory");
        let limits = StoreLimits::new(max_object_bytes, max_range_bytes).expect("store limits");
        let store =
            FilesystemObjectStore::new(directory.path().to_path_buf(), limits).expect("store");
        Self { directory, store }
    }

    /// Builds a store with 1 MiB object and 64 KiB range bounds.
    pub fn new() -> Self {
        Self::with_limits(1 << 20, 64 << 10)
    }

    /// The temporary root path.
    pub fn path(&self) -> PathBuf {
        self.directory.path().to_path_buf()
    }
}

/// Builds a version identifier from a seed.
pub fn version_id(seed: u32) -> VersionId {
    VersionId::parse(&format!("ver_{seed:032x}")).expect("version id")
}

/// Builds a file identifier from a seed.
pub fn file_id(seed: u32) -> FileId {
    FileId::parse(&format!("fl_{seed:032x}")).expect("file id")
}

/// Builds a server-generated object key from two seeds.
pub fn key(version_seed: u32, file_seed: u32) -> ObjectKey {
    ObjectKey::for_version_file(&version_id(version_seed), &file_id(file_seed))
}

/// Deterministic test bytes.
pub fn pattern(len: usize) -> Bytes {
    Bytes::from(
        (0..len)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<u8>>(),
    )
}

/// Splits data into chunks of at most `chunk` bytes.
pub fn chunked(data: &Bytes, chunk: usize) -> Vec<Bytes> {
    data.chunks(chunk.max(1))
        .map(Bytes::copy_from_slice)
        .collect()
}

/// A stream that yields the given chunks.
pub fn stream(chunks: Vec<Bytes>) -> ByteStream {
    Box::pin(futures_util::stream::iter(
        chunks.into_iter().map(Ok::<Bytes, Error>),
    ))
}

/// A stream that yields one buffer.
pub fn stream_of(data: Bytes) -> ByteStream {
    stream(vec![data])
}

/// A body that fails the test if the adapter polls it.
pub fn unpolled_stream() -> ByteStream {
    Box::pin(
        futures_util::stream::once(async {
            panic!("the adapter polled a body it should have rejected up front");
        })
        .map(|()| -> Result<Bytes, Error> { unreachable!() }),
    )
}

/// A body that yields `data` and then never produces another item.
///
/// It models a stalled transfer: the adapter has consumed the chunk and is
/// waiting for more bytes when the caller cancels the write.
pub fn stalled_stream(data: Bytes) -> ByteStream {
    Box::pin(
        futures_util::stream::once(async move { Ok(data) })
            .chain(futures_util::stream::pending::<Result<Bytes, Error>>()),
    )
}

/// The names of the entries directly inside `directory`, in ascending order.
///
/// Panics when the directory cannot be read, so a test cannot pass by accident
/// because a missing directory looked empty.
pub fn entry_names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// Reads a stream fully. Test bodies are small; adapters are what must not buffer.
pub async fn read_all(mut stream: ByteStream) -> Result<Bytes, Error> {
    let mut collected = BytesMut::new();
    while let Some(item) = stream.next().await {
        collected.extend_from_slice(&item?);
    }
    Ok(collected.freeze())
}

/// The SHA-256 digest of `data`.
pub fn digest(data: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(data).into())
}
