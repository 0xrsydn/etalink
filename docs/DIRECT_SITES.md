# Direct sites (`direct-v1`)

Status: implemented, off by default. No independent security audit yet.

`direct-v1` is a Presentation Profile for a `web` Artifact Bundle that needs
what the sandbox withholds: browser storage (localStorage, IndexedDB, the
Cache API, cookies), workers, service workers, and `SharedArrayBuffer`. The
server serves such a version without the sandbox, from an origin that belongs
to its Publication alone, on a domain kept for published sites.

The default profile is unchanged. A server without a site base behaves exactly
as before.

## 1. What a Viewer sees

```text
 sandboxed (default)             direct-v1

 share.example.com/p/<seg>/      share.example.com/p/<seg>/
        |                               |  307
        v                               v
 the page, in an opaque origin   <32 hex>.example.page/
                                 the page, in its own origin
```

The share link stays the link to give out. For a direct version it redirects;
the address bar ends on the site origin.

## 2. Origins

`[public] site_base_url` names the site base, for example
`https://example.page`. The Publication `pub_<32 hex>` has the site origin
`https://<32 hex>.example.page`. The label is the identifier without its
prefix, so the host is the capability, as the path segment is on the share
origin.

One origin per Publication, not per Artifact Version:

- An update keeps the origin, so the site keeps its stored data.
- Withdrawing a link and creating another gives a new origin with empty
  storage. The old origin answers `404`.
- Two Publications never share an origin, so a browser keeps their storage,
  cookies, and service workers apart.

### The site domain must be used for nothing else

A page on `a.example.page` can set a cookie for `example.page`, which the
browser then sends to every host under it. Browser safety lists also flag a
whole registrable domain when one host under it serves something harmful. So:

- Register a separate domain for sites. Do not use a subdomain of a domain
  that hosts anything else, including the share origin.
- Startup refuses a site base equal to the share host, inside it, or
  containing it. It cannot tell that `sites.example.com` and
  `share.example.com` are one registrable domain; it logs a warning when both
  end in the same two labels. That check is a hint, not a control.
- Serve the wildcard `*.<site domain>` and nothing else from that domain.

## 3. Routing

The public listener classifies each request by its `Host` header before any
route is matched (`site_origin::SiteBase::classify`):

| Host | Routes |
| --- | --- |
| Inside the site domain (compared without case, without one trailing dot, any port) | Site routes only. `/p/…`, `/og/…`, and `/healthz` do not exist there. |
| Anything else, or no `Host` | Share routes only (`docs/API_CONTRACT.md` section 11.1). |
| More than one `Host` header | Uniform `404`. |

Inside the site domain, only the exact host `<32 lowercase hex>.<site host>`,
with the site base's port or none, names a Publication. Another case, a
trailing dot, an extra label, another port, or the bare site domain answers
the uniform `404`. Nothing is normalized into a valid label.

Site routes, `GET` and `HEAD` only:

| Route | Result |
| --- | --- |
| `/` | The committed entrypoint; else the only file; else `index.html`; else a generated file listing. |
| `/{path}` | The file with that exact committed path. A path ending in `/` names its `index.html`. `Range`, `If-Range`, and `If-None-Match` work. |

Every failure is the plain-text `404 Not found`: a host that names nothing, an
unknown or withdrawn Publication, a version of another profile, an unknown
path, another method. A version whose profile the configuration no longer
enables answers `503 Unavailable` on both origins.

Only a version committed with `direct-v1` is served on a site origin. A
Publication whose current version has another profile has no site origin, so
content admitted for the sandbox never receives an origin with storage.

On the share origin, a direct version serves no file. Every stable path that
names a committed file answers `307` with `Cache-Control: no-store` to the
same path and query on the site origin. The link preview stub still answers
crawlers at the root, the card stays at `/og/{publicationId}.png`, and there
is no version route (`404`).

## 4. Browser policy

Responses on a site origin carry this policy (`{own}` is the site origin):

```text
default-src 'none';
script-src {own} 'unsafe-inline' 'unsafe-eval' blob: data:;
style-src {own} 'unsafe-inline' blob: data:;
img-src {own} blob: data:;
media-src {own} blob: data:;
font-src {own} data:;
connect-src {own} blob: data:;
worker-src {own} blob:; manifest-src {own};
frame-src 'none'; object-src 'none';
form-action {own}; base-uri 'none'; frame-ancestors 'none'
```

It is the default policy without `sandbox`, with workers and a web app
manifest from the site itself, and with forms that may submit to the site. A
page still cannot load from, connect to, or frame any other host, and no other
site can frame it.

Other headers:

- `Cross-Origin-Resource-Policy: same-origin`, and no
  `Access-Control-Allow-Origin`: no other origin may read or embed its files.
- `Cross-Origin-Opener-Policy: same-origin` and
  `Cross-Origin-Embedder-Policy: require-corp`: the page is cross-origin
  isolated, so `SharedArrayBuffer` is available.
- `Cache-Control: no-cache`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `X-Robots-Tag`, and the same
  `Permissions-Policy` as every public response.
- An SVG file keeps its own script-free policy.

## 5. Publishing

Server, in `[public]`:

```toml
site_base_url = "https://example.page"
presentation_profiles = ["direct-v1"]
```

Client:

```bash
etalink publish ./site --directory --public --mode direct
```

`--mode sandboxed|direct` applies to a generated manifest. Without the flag,
`ETALINK_MODE` decides; without both, the mode is `sandboxed`. A supplied
manifest (`--manifest` or `artifact.json`) decides for itself with
`"presentationProfile": "direct-v1"`; `--mode` next to it is refused and the
variable does not change it. An unknown mode name is refused, never read as
the default. A server that does not enable the profile refuses before
anything is uploaded (`unsupported`, exit 3).

Only kind `web` may request the profile. It admits the same media types as a
default `web` bundle; Parquet stays a `data-viewer-v1` type.

## 6. What this does not protect

- **The link is less secret than a path link.** The host name appears in DNS
  queries and in the TLS handshake, where a path does not. Use a wildcard
  certificate: a certificate per host would publish every label in the
  certificate transparency logs.
- **A service worker outlives a withdrawal in browsers that already ran it.**
  The server answers `404` at once, but a worker a site registered can keep
  serving what it cached to a Viewer who visited before. The same holds after
  an update to a sandboxed version.
- **Sites can pass cookies to each other.** A site can set a cookie for the
  whole site domain, and every other site under it then sees that cookie in
  `document.cookie` (measured on a registered domain in Chromium, Firefox, and
  WebKit). No site's own data leaks this way, but one site can plant
  a value in another. The server sets and reads no cookie, so only a site that
  trusts cookies is affected; a site should keep its state in localStorage or
  IndexedDB. A hostile site can also fill the domain's cookie allowance with
  large cookies, so that a Viewer's requests to other sites grow past the
  proxy's header limit and fail until that Viewer clears cookies. Cookies stay
  in the Viewer's browser; nothing is stored on the server. Accepted by the
  Owner (2026-11-15) while only the Owner's credentials publish. Listing the
  site domain in the Public Suffix List removes both problems, as it does for
  other site hosts; do that before admitting other publishers.
- **Navigation is not confined.** As in every profile, a page can send its
  Viewer to another site and put data in that URL.
- **Uploaded script is trusted with its own origin only.** Never put a
  credential in a published site.
- **Link preview fetchers given the site URL get the page, not the stub.**
  Share the share link.

## 7. Differences from the reference design

`docs/reference-design/SECURITY.md` section 4 proposes one origin per
immutable version and no service workers in initial profiles. This profile
differs on both, by the Owner's decision:

- One origin per Publication, so stored data survives an update. The cost: a
  later version runs with the data an earlier version stored.
- Service workers are allowed. The cost is the withdrawal caveat above.

## 8. Operation

The reverse proxy must forward the `Host` header unchanged, serve the
wildcard `*.<site domain>` with a wildcard certificate, and forward nothing
else from that domain. View counts file an open of a site's root under the
Publication, once, when the site origin serves it; the redirect from the
share link is not counted.

Local development needs no domain: `site_base_url = "http://localhost:8788"`
is accepted, and browsers resolve `<label>.localhost` to loopback.

## 9. Evidence

- `crates/etalink-server/src/site_origin.rs` unit tests: which site bases
  parse, the separation rule, and host classification, including that no
  tested spelling of a name inside the site domain reaches the share routes.
- `crates/etalink-server/tests/direct_sites.rs`: admission, the redirect, the
  exact policy and headers, the absence of share routes on a site host, hosts
  that name nothing, two `Host` headers, withdrawal, deletion, a change of
  profile between versions, a disabled profile, link previews, view counts.
- `crates/etalink-server/tests/config_cli.rs` and `config.rs`: startup and
  `storage check` refuse an invalid or missing site base; `init --force` keeps
  it.
- `crates/etalink-cli/tests/capabilities.rs`: `--mode` and `ETALINK_MODE`.
- `crates/etalink-e2e/tests/direct_sites.rs`: the same path through the real
  server and CLI binaries.
- `tests/browser/direct.sh`: real binaries and three browser engines. See
  `docs/TEST_STRATEGY.md` section 5.

Production check, 2026-11-15, by hand and not part of the repository's suites:
synthetic probe sites published to the deployed server behind Caddy and
Cloudflare, with a wildcard certificate, then deleted. 117 of 117 checks passed
in Chromium, Firefox, and WebKit:

- The share link answers `307` with `no-store` to the site origin; the site
  host has no share routes; the page arrives byte-identical with the policy of
  section 4.
- Storage, workers, a service worker, WASM, and `SharedArrayBuffer` work, and
  stored data survives a second visit and an update.
- A second site sees none of the first site's localStorage, IndexedDB, or host
  cookies. It does see a cookie the first site set for the whole site domain:
  the limit of section 6.
- Requests to another host and to the share host are refused.
- A deleted site, its files, and its share link answer `404` at once.
- A default publish stays sandboxed on the share origin, without storage.

Not verified: a service worker's behaviour after a withdrawal in a browser
that ran it before (section 6).
