# Etalink: agent instructions

Etalink is a Rust server and CLI that publish finished files and share them
through read-only links. Read `docs/API_CONTRACT.md` before changing behavior;
it defines what is supported. `docs/reference-design/` holds requirements, not
evidence that the code meets them.

If `AGENTS.local.md` exists, read it too: it holds the maintainer's rules for
this checkout, and they take precedence.

## Scope

- Accept finished files only. Never execute uploads, run builds supplied by
  uploaders, import arbitrary URLs, or add screenshot or transcoding workers.
- Anything unsupported fails explicitly, with the contract's error.
- Update the contract, `docs/CONFIGURATION.md`, and `docs/TEST_STRATEGY.md` in
  the same change that alters what they describe. A change to the contract or
  a new dependency needs the maintainer's approval.

## Compatibility

Deployed clients and servers depend on the names from before the rename
(binaries, `ARTIFACT_*` variables, configuration paths) and on stored
identifiers, wire fields, and data paths. Do not remove or rename any of them
unless asked. A change to the wire format, the manifest, or the data directory
must pass `tests/compat/run.sh`.

## Security

- Treat uploaded paths, manifests, media types, titles, and scripts as
  untrusted. Validation never normalizes an unsafe path into a permitted one.
- Authorize every private route before disclosing data or metadata.
- Unfinished uploads stay private and unreadable. Fail closed on state errors.
- Never put a bearer secret in a log, an error, or a diagnostic.
- Tests and local runs use synthetic fixtures and disposable local storage,
  never real buckets, credentials, or deployed servers.

## Working

- Use the development shell (`nix develop`); install nothing globally.
- Run formatting, clippy, and the focused tests; `docs/DEVELOPMENT.md` lists
  the commands, and `nix flake check` runs them all. Test negative cases: code
  that compiles is not done.
- Never discard changes you did not make; another session may share the
  checkout.
- Give each change a clear description.
- Report what changed, the tests run and their results, what could not run,
  and the assumptions that remain. Automated review is not a security audit.

## Writing

Concise English, active voice, specific terms. Preserve exact identifiers and
error messages. Use the glossary in `docs/reference-design/CONTEXT.md`.
