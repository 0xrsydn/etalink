# Etalink: agent artifact sharing

Status: reference design. The application implements a reduced form of it:
public read-only links inside a sandboxing content security policy, without
share grants or the separate content domain. [Roadmap and gates](ROADMAP.md)
records what is implemented, tested, and deferred. This design is not evidence
that the implementation is secure.

## Direction

Build a small Rust publisher over private Garage S3 object storage. Accept
finished files from Claude, Pi, Codex, or another authorized client.
Return a viewing URL after an explicit sharing decision.

The initial product supports static web bundles, short videos, and downloads.
It does not build uploaded projects or execute their code on the server.
Browser execution remains untrusted and requires a separate security boundary.

Use a CLI first. Add Model Context Protocol (MCP) support through the same API
later. Keep Cloudflare R2 and edge delivery as future, separately tested work.

## Documentation

- [Language](CONTEXT.md): domain terms.
- [System design](SYSTEM_DESIGN.md): Rust components, data model, API, and storage.
- [Security design](SECURITY.md): threat model, browser isolation, and sharing protocol.
- [Roadmap and gates](ROADMAP.md): current status, open decisions, and test evidence.
- [Fast publish, phase 2](FAST_PUBLISH_PHASE2.md): design for reusing unchanged files on update.
- The implementation handoff (repository scope, dispatch prerequisites,
  feature tasks) was not kept here; it is process for the operator's own
  environment and remains in the infrastructure repository at the revision
  this copy was taken from.

## Main decisions

| Topic | Proposed direction |
| --- | --- |
| Implementation language | Rust for the service and CLI; small browser scripts where required |
| Artifact representation | Immutable files plus a versioned manifest |
| Storage | Dedicated private Garage bucket; SQLite for metadata and authorization |
| Default access | Owner-only; uploading does not create a share grant |
| Agent access | Private API over Tailscale, with scoped application credentials |
| Public entrypoint | `share.example.com`, subject to operator approval |
| Active content | Separate registered content domain, with an origin per Artifact Version |
| Initial deployment | Staging host; promote to production host after qualification |
| Future cloud integration | Explicit placement/copying to R2; no initial multi-master replication |

The separate content domain has not been selected. Do not substitute a shared
path under the viewer or administration origin to avoid that decision.

## Security position

This design can support personal sharing, but it cannot eliminate all risks.
Rust reduces memory-safety risks in safe Rust code. It does not prevent
broken authorization, leaked links, malicious browser scripts, or denial of
service. Dependencies and browser engines also remain part of the trust base.

Initial public trials must use non-sensitive test content. Confidential use is
blocked until the security gates pass and an independent review is complete.
Downloaded copies cannot be recalled. A bearer link can be forwarded.

## Existing infrastructure and external context

Any existing S3/Garage or Caddy public assets endpoint on the host should remain
unchanged. The dedicated artifact bucket must not enable anonymous reads or
static website serving.

Existing implementations informed the comparison:

- [anvilnine/artifacts](https://github.com/anvilnine/artifacts): close product fit,
  but its [security model](https://github.com/anvilnine/artifacts/blob/main/SECURITY.md)
  documents cross-artifact access on a shared origin.
- [Open Artifacts](https://github.com/coda0HQ/open-artifacts): a more restricted,
  Cloudflare-based page publisher; not a general media-bundle foundation.
- [Garage website hosting](https://garagehq.deuxfleurs.fr/documentation/cookbook/exposing-websites/):
  useful for public files, but not an authorization layer for restricted artifacts.

The proposed custom layer exists to control authorization, browser isolation,
and artifact lifecycle. It does not replace object storage or introduce a
server-side code execution platform.
