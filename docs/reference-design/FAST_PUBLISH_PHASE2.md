# Fast publish, phase 2: reuse unchanged files

Status: design only; nothing here is implemented. Phase 1 (concurrent file
transfers, `docs/API_CONTRACT.md` sections 4 and 8) hides object-store latency
but still sends every byte. Phase 2 lets `publish --update` skip files that an
earlier Artifact Version already holds.

## Protocol

The client declares `sha256` for each file in `POST /v1/uploads` (5.1), and
the reservation marks each file `needed: true` or `false`. A file marked
`false` is already recorded as stored, and finalize (5.3) treats it as
transferred. The client sends the member only after `GET /v1/capabilities`
(5.11a) advertises the feature, because an older server refuses unknown
members. The digests join the idempotency fingerprint (section 3) only when
present. Sections 4, 5.2, 5.4, 6, 6.1, and 8 change too.

## Server rules

- **Scope.** A digest matches only a committed file of the target artifact in
  the caller's namespace. Global reuse would let a credential confirm that
  someone stored a file, or claim content it never held and read it back.
  Within one artifact, a tombstone still removes every version together.
- **Evidence.** Only a digest the server computed counts (`version_files.sha256`
  of a committed inventory). The declared digest only selects a candidate.
- **Media type.** The kind may change between versions, so the committed type
  proves nothing for the new reservation. The server re-inspects the stored
  object with `get_range` (prefix, and the footer for Parquet), then runs
  `prepare_stored_file` and `record_stored_file` as for a PUT. A refused type
  means the file is `needed`.
- **Quota.** The reservation still declares every size, so the quota counts
  reused bytes once per version, as now. It overstates storage, never
  understates it.

## Object keys

Keep `versions/{versionId}/{fileId}` and copy reused objects server side (a hard
link on the filesystem store, `CopyObject` on Garage) through a new
`ObjectStore::copy`. Cleanup, the storage migration tool (5.10a), and reads stay
unchanged. A key that points at an earlier version saves the copy but needs a
new `version_files` column and reference-aware cleanup.

## Migration risk

One migration at most (the source of a reused file in `upload_files`, for
audit); after it, older binaries refuse the database. A copy that fails must
leave the file `needed`, never recorded. Copies lengthen the reservation request
for large bundles, so they run concurrently. A client must not take
`needed: false` on trust: it reads the committed version and compares digests.
