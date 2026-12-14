# Etalink security design

Status: threat model and proposed controls, not a security audit. None of these
controls has been implemented or tested for this service.

## 1. Security claim and limits

The intended claim is narrow: only authorized clients can upload; only permitted
viewers can retrieve restricted versions; uploaded code cannot use application
administration authority. The service does not certify uploaded content as safe.

There is no claim of zero vulnerabilities. Safe Rust helps prevent classes of
memory errors. It does not prove correct access control or contain JavaScript
running in a viewer's browser. Native dependencies and browser engines can have
vulnerabilities independent of the application language.

Initial use is a single Owner sharing reviewed, non-sensitive outputs. Do not
use this first release for credentials, regulated data, confidential business
records, or public multi-tenant hosting. Confidential use requires completed
gates, an independent review, and explicit acceptance of remaining risks.

## 2. Assets and threat actors

Protect restricted content, viewing permissions, publisher credentials, storage
credentials, metadata, server availability, the Owner's other services, and the
Viewer's browser authority.

Assume an attacker can:

- Request every public route with arbitrary paths, headers, and request bodies.
- Discover artifact and version identifiers without possessing a grant.
- Submit malicious files through a compromised authorized agent.
- Control every script, link, and visible instruction inside a web artifact.
- Forward a valid share link or attempt to replay a viewing ticket.
- Cause concurrent uploads, restarts, interrupted writes, and storage failures.

A stolen publisher credential has its granted authority until revoked. An agent
with read access to local secrets can attempt to upload them. A compromised host
administrator can read the service's plaintext. These risks cannot be removed by
manifest validation or browser isolation.

## 3. Threats and required controls

| Threat | Required control | Remaining risk |
| --- | --- | --- |
| Cross-artifact script access | Separate origin per immutable version; strict CORS; no shared content cookies | Browser defects and side channels remain |
| Access to administration from an artifact | Private authenticated API; no browser publisher credentials; separate registered content domain | One-process server compromise can reach service state |
| Missing authorization on an asset route | Central authorization before every response path, including HEAD, Range, and 304 | Must be verified with negative tests |
| Leaked or forwarded link | Random bearer secrets, expiry, revocation, secret-free logs, no referrer | A legitimate recipient can forward the link or files |
| Stale access after revocation | Check grant and session state on each request; fail closed; no restricted shared caching | Bytes already delivered and accepted streams cannot be recalled |
| Unsafe uploads | Canonical path validation, allowlisted media handling, quotas, bounded streaming | A valid HTML file can still contain malicious logic |
| Server-side request forgery | No URL imports, remote screenshot fetches, or arbitrary storage endpoints | Browser egress needs separate restrictions |
| Denial of service | Admission limits, byte/range limits, timeouts, rate limits, connection limits | A large attack can exhaust VPS bandwidth |
| Metadata or preview leak | Escape metadata; generic restricted previews; no pre-auth file metadata; link previews only for public links, opt-in by configuration, drawn from text only (API contract 11.4) | Public publication deliberately discloses content, including the title, description, and preview image shown on a link preview; unfurl crawlers and platform caches receive them and can keep a card after the link is withdrawn. Which requests receive the preview page is a convenience built from the `User-Agent`, the `Sec-Fetch-Mode` and `Sec-Fetch-Dest` headers, and whether a plain HTTP client reads an HTML root; it is not a boundary. No real platform crawler was tested |
| Data viewer profile (`data-viewer-v1`) | Opt-in by configuration; Parquet recognized from bounded byte checks and never decoded on the host; `blob:` workers and WebAssembly compilation without JavaScript `eval`; version routes authorized on every request; narrow preflight; no cross-origin isolation (API contract 11.5) | A reader can still mis-decode hostile data in the Viewer's browser; CSP cannot bound worker count, CPU, or memory; a page can still navigate the context it was opened in. Tested in Playwright builds of Chromium, Firefox, and WebKit only |
| SVG image in a `web` bundle | Recognized from the root element only; served with a policy of its own without `allow-scripts`, script sources, or network sources; never an entrypoint, preview image, or `media` file; generic XML refused (API contract 11.3) | The image is not parsed or sanitized, so the policy is the only control when a viewer opens the file directly; an engine that ignored the response policy would ignore its `sandbox` too and run the script in the origin of the public base URL, exactly as it would for an HTML page of the same publication. A viewer can still follow a link out of the document. Tested in Playwright builds of Chromium, Firefox, and WebKit only |
| Agent prompt injection | Narrow credentials and explicit input paths; separate sharing authority | An agent with disclosure authority can misuse it |
| Supply-chain compromise | Pinned dependencies, advisory/license checks, reproducible Nix builds where feasible | Review and tooling do not prove absence of defects |
| Recovery resurrects old access | Offline restore, revoke restored grants/sessions/keys, test before reopening | Backups retain bytes until their retention period ends |

## 4. Browser and origin boundaries

Use three separate trust surfaces:

1. Private publishing API: Tailscale-only access plus scoped API credentials.
2. Trusted share broker: `share.example.com`, serving only application-owned UI.
3. Untrusted content: one HTTPS origin per immutable version on a separate
   registered domain, such as `<version-id>.usercontent.example.net`.

The example domain is a placeholder. Selecting and configuring the real content
domain is a public-release blocker. A version ID is not an access credential.

The implemented `direct-v1` profile (`docs/DIRECT_SITES.md`) is a first form of
the third surface. It differs in two recorded ways: its origin belongs to a
Publication, not to an immutable version, and it allows service workers.

Different paths under one hostname are not separate origins. Different subdomains
under one registered domain are usually still the same site for cookie policy.
Do not rely on SameSite cookies alone to protect sibling services.

Use host-only cookies with Secure, HttpOnly, and the `__Host-` prefix when cookies
are required. Never set a broad Domain attribute. Check Origin on browser state
changes, and reject inappropriate cross-origin requests. Do not enable credentialed
cross-origin resource sharing (CORS) between arbitrary artifact origins.

Prefer top-level viewing initially, not embedding. This avoids depending on
third-party cookies across the broker and content domains. It also makes the
browser authorization sequence easier to test. Embedding is a later feature.

The content gateway owns response headers. Required policy includes:

- Content Security Policy (CSP) with approved script and asset sources.
- Response-level sandbox restrictions that also apply to direct raw HTML visits.
- `frame-ancestors 'none'` for initial top-level viewing.
- `Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff`.
- A Permissions Policy denying camera, microphone, location, and other unnecessary APIs.
- No service workers or persistent workers in initial profiles.
- No popups, form submission, or privileged navigation capabilities by default.

The first general web profile may need `allow-scripts` and `allow-same-origin`
for modules and local browser state. That is acceptable only on its dedicated
version origin, never in a same-origin frame containing the trusted broker.
A stricter opaque-origin profile can be added for self-contained reports, but
must not claim compatibility with modules, storage, or authenticated asset loads
without browser testing.

Allow local bundle resources as needed; deny external connections and assets by
default. Inline scripts can be permitted because uploaded code is already
untrusted; the isolation boundary is not a claim to sanitize JavaScript. Do not
enable general `eval` merely to make an unsupported build work. WebAssembly,
fullscreen, pointer lock, downloads, and external APIs require separately tested
capabilities and explicit operator approval.

CSP is defense in depth, not a complete data-loss prevention system. Navigation,
phishing, browser bugs, and capabilities approved later can still leak information.
Never place service secrets or privileged API tokens in an artifact. Do not
present a user-authored password prompt as trusted application authentication.

Escape all titles and metadata in the trusted broker. Do not inline user HTML,
SVG, or Markdown there. Show a clear untrusted-content notice before launching
active content. Initial unknown files, PDFs, and archives download as attachments.
Do not execute them to produce previews. The optional link preview card of a
public link is drawn from the title and description text only; it never renders
or parses upload content.

## 5. Proposed link-sharing protocol

This sequence is a candidate for browser testing, not a finalized protocol.
If it fails, revise the design; do not fall back to exposing long-lived secrets
in asset URLs or using a public bucket.

1. An authorized private API call creates a version-pinned Share Grant.
2. The server generates at least 256 bits of random secret material and stores
   only a cryptographic hash of the bearer secret.
3. The CLI receives a link shaped like
   `https://share.example.com/s/<grant-id>#<secret>`.
4. The broker serves a generic trusted page without disclosing artifact metadata.
5. Its fixed script removes the fragment from browser history. After an explicit
   Viewer action, it posts the secret to the same-origin redemption endpoint.
6. The server verifies the grant, version state, expiry, and request limits.
7. The server returns a short-lived, single-use activation ticket bound to the
   exact version origin and grant. The long-lived share secret is not forwarded.
8. The browser navigates to a reserved trusted activation page on that version
   origin, with the ticket in a fragment.
9. The activation page consumes the ticket through a same-origin POST and sets a
   host-only, HttpOnly viewing-session cookie. It clears the fragment and uses a
   fixed local redirect to the entrypoint.
10. Every content request checks that session, its grant, and the version state
    before returning bytes or metadata.

Fragments normally stay out of HTTP request URLs, but they can remain visible to
browser extensions, clipboard tools, screenshots, and chat services receiving the
full link. This reduces leakage; it does not make a bearer secret non-transferable.
Do not redeem a grant automatically on page load. An explicit action limits
accidental preview redemption, but cannot stop automation that holds the secret.
Use no analytics, external scripts, third-party images, or link-shortening service
on redemption pages. Disable request-body and credential logging throughout.

Reserve the activation path namespace outside the bundle inventory. User files
must not replace its page or script. Restrict redirect destinations to the bound
version and validated entrypoint. Bind ticket consumption to its intended Host
and Origin, reject replay atomically, and rate-limit redemption without revealing
whether a grant exists.

Set grant lifetime ceilings and shorter ticket/session lifetimes. Sessions cannot
outlive grants. Revocation must invalidate existing sessions on their next request,
not merely prevent new redemption. Database failure denies restricted access.
No positive authorization cache is allowed in the initial single-instance service.

Detailed endpoint schemas, cookie SameSite settings, replay behavior after a lost
response, and browser navigation policy remain pre-implementation review items.
Test Chromium, Firefox, and WebKit, including mobile video and range requests.
Do not silently expose capability values in CLI debug output or MCP traces.

## 6. Publisher permissions and local files

Separate upload, update, share, publish-public, revoke, and delete permissions.
Scope credentials to an owner namespace and, where practical, specific artifacts.
Upload-only credentials are the default for autonomous clients. Grant sharing
permissions only when the Owner authorizes that automation.

A stolen upload key must not read other artifacts, list grants, mint new keys,
change storage configuration, or publish publicly. API authorization must enforce
these restrictions independently of CLI prompts and MCP tool annotations.

Accept explicit output paths. Do not recursively upload a working directory by
default. Reject symlinks and special files. Warn about likely secrets and hidden
files, but do not describe pattern-based scanning as proof of safety. A hostile
agent can disguise a secret as ordinary content. Use safe file-opening semantics
and inspect opened file handles; a pre-check alone cannot prevent a symlink swap
between validation and reading.

For server paths, define one canonical decoding and normalization contract. Reject
absolute paths, traversal, separators that normalize differently, control bytes,
ambiguous percent encodings, duplicate normalized names, and reserved routes.
Do not use archive extraction for initial uploads. An archive can be an attachment.

An MCP file allowlist is meaningful only when enforced by the adapter or a sandbox.
Agents with arbitrary shell access under one Unix account can bypass client-only
restrictions and read credentials available to that account. Stronger separation
requires distinct users, containers, or external approval authority.

## 7. Storage, caching, and removal

The dedicated bucket must remain private. Disable anonymous reads, public website
serving, and public object aliases. Grant the service only the necessary bucket
permissions. Test the real Garage endpoint for direct unauthenticated access.

Authorize before handling every response branch. Cache validators must not leak
metadata through an unauthenticated 304 response. Never cache restricted responses
or their session-dependent redirects at a public proxy. Cache keys alone are not
an adequate substitute for authorization.

Removing an Artifact first commits a tombstone and revokes its grants and public
publications. Subsequent requests deny access, even if object deletion fails.
Object cleanup follows asynchronously with retries. Grant revocation does not
require deleting a version used by another valid grant.

Revocation applies to requests authorized after its commit. An already accepted
stream may continue until it closes; define and test cancellation behavior before
claiming stronger revocation. A request already served to a browser cannot be
recalled. Public caches, third-party mirrors, and viewer downloads can retain copies.

Backups, future R2 copies, and CDN caches require explicit retention and deletion
policies. Object storage replication is not a backup. Do not promise secure erase
or immediate global deletion when the underlying storage cannot prove it.

## 8. Availability and operations

Apply bounded request sizes before parsing, upload reservations, per-credential
quotas, per-IP rate limits, connection ceilings, idle timeouts, maximum transfer
duration, and bounded Range processing. Enforce limits while streaming, even
without Content-Length. Abort abandoned multipart uploads.

Trusted proxy configuration must prevent forged forwarded-IP headers from
bypassing rate limits. Do not expose the private listener through an alternate
hostname, origin IP route, or default Caddy virtual host.

Caddy and application limits cannot prevent every volumetric attack. Decide
whether Cloudflare edge protection or another upstream control is required before
broad public access. Tailscale protects publishing connectivity, not public viewing.

Run under an unprivileged service account. Limit filesystem writes and outbound
connectivity to required services where feasible. Keep Garage admin access,
deployment identities, host secret keys, and unrelated service secrets unavailable.
Log IDs, result codes, and byte counts, not content or credentials.

Incident procedure: disable affected public delivery, revoke grants and publisher
keys, rotate compromised storage credentials, preserve secret-free audit evidence,
patch and test, then reopen deliberately. Do not delete Owner data automatically
as an incident response shortcut.

## 9. References

- [MDN: CSP sandbox](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Content-Security-Policy/sandbox)
- [MDN: Set-Cookie](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie)
- [MDN: same-origin policy](https://developer.mozilla.org/en-US/docs/Web/Security/Same-origin_policy)
- [OWASP: authorization guidance](https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html)
- [OWASP: file upload guidance](https://cheatsheetseries.owasp.org/cheatsheets/File_Upload_Cheat_Sheet.html)
- [RustSec advisory database](https://rustsec.org/)
- [Cloudflare R2 S3 compatibility](https://developers.cloudflare.com/r2/api/s3/api/)
- [Cloudflare R2 presigned URLs](https://developers.cloudflare.com/r2/api/s3/presigned-urls/)

R2 presigned URLs use its S3 API endpoint, not a custom domain. Future custom-domain
restricted delivery still needs an authorization gateway or Worker. It must not
bypass the revocation and caching rules above.
