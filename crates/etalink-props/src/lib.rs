//! Property-based and stateful model tests for Etalink.
//!
//! This crate is test-only and excluded from the packaged server and CLI
//! binaries. Its integration tests live under `tests/` and use Hegel
//! (`hegeltest`) to verify parser invariants, security boundaries, and the
//! SQLite + object-storage lifecycle state machine.

#![forbid(unsafe_code)]
