# Configuration

`etalink-server` reads one TOML file. It chooses where stored files live
(local disk, any S3-compatible service, or Cloudflare R2) and, optionally, the
listeners. Command-line flags override the file.

## Where the file is

The first match wins:

1. `--config <path>`
2. `ETALINK_CONFIG=<path>`
3. `$XDG_CONFIG_HOME/etalink/config.toml` (usually
   `~/.config/etalink/config.toml`)
4. `/etc/etalink/config.toml` (system service)

### Names from before the rename

The project was called "artifact sharing" until 2026-11-15. An installation
set up under that name keeps working without changes:

| Current | Still read when the current one is absent |
| --- | --- |
| `ETALINK_CONFIG` | `ARTIFACT_SHARING_CONFIG` |
| `~/.config/etalink/config.toml` and `/etc/etalink/config.toml` | `~/.config/artifact-sharing/config.toml`, then `/etc/artifact-sharing/config.toml`, after both current files |
| Any other `ETALINK_*` variable, such as `ETALINK_TOKEN` or `ETALINK_S3_BUCKET` | The same name with `ARTIFACT_` |
| `etalink`, `etalink-server` | `artifact`, `artifact-server`: links in the Nix package only |

The current name always wins. A variable that is set but unusable is an error
under either name; the programs do not go on to the other one. The default
data directory `./artifact-data`, the `art_` and `pub_` identifiers, the
HTTP API, and stored data did not change.

Without a file, the server uses the filesystem under `--data-dir` (default
`./artifact-data`), as before.

## File format

```toml
[server]                      # optional
data_dir = "~/.local/share/etalink"   # metadata.sqlite lives here
bind = "127.0.0.1:8787"       # loopback or a literal tailnet address
allowed_authorities = []      # optional; for example ["node.tail1234.ts.net:8787"]

[limits]                      # optional; only the limits you change
max_file_bytes = 4294967296   # 4 GiB

[public]                      # optional public viewer
bind = "127.0.0.1:8788"
base_url = "https://share.example.com"
presentation_profiles = []    # optional; for example ["data-viewer-v1"]
site_base_url = "https://example.page"   # optional; needed by "direct-v1"

[public.link_preview]         # optional; its presence turns link previews on
site_name = "Example"

[public.view_counts]          # optional; its presence turns view counts on
client_ip_header = "Artifact-Client-IP"   # optional

[storage]
type = "r2"                   # "filesystem" | "s3" | "r2"
# ...keys for the type, see below

[storage.credentials]         # s3 and r2 only
source = "file"               # "file" | "env" | "systemd" | "command"
path = "~/.config/etalink/r2.credentials.toml"
```

Unknown keys and keys that do not belong to the storage type are errors.

### Presentation profiles

`presentation_profiles` in `[public]` lists the Presentation Profiles this
server approves. This build has two:

- `"data-viewer-v1"`: a `web` bundle that queries its own Parquet files in the
  browser with a WebAssembly engine (`docs/DATA_VIEWER.md`,
  `docs/API_CONTRACT.md` section 11.5).
- `"direct-v1"`: a `web` bundle served without the sandbox from an origin of
  its own, with browser storage and workers. It needs `site_base_url`; see
  "Site base" below and `docs/DIRECT_SITES.md`.

Absent or empty, only the default profile exists and every response is exactly
as before.

```toml
[public]
bind = "127.0.0.1:8788"
base_url = "https://share.example.com"
presentation_profiles = ["data-viewer-v1"]
```

- An unknown or repeated name stops startup and `storage check`; the value is
  not echoed in the message. A value of the wrong type is a TOML error.
- The key needs a public listener. In a file it can only appear inside
  `[public]`, which declares one; a configuration assembled without one is
  refused with `presentation profiles need a public listener`. Like the link-preview table,
  the key applies when `--public-bind` and `--public-base-url` override `bind`
  and `base_url`, and it has no command-line flag.
- Admission (`POST /v1/uploads`) refuses a manifest that requests a profile
  this list does not name, and `GET /v1/capabilities` reports the list.
- Admission is checked when the upload is reserved. An upload reserved before
  the profile was removed can still be stored and finalized; its version is
  then committed and answers `503` like the others.
- Removing a profile from the list does not change committed versions: their
  publications (every route, the redirects to them, and the link-preview card)
  answer `503 Unavailable` until the profile is enabled again or the links are
  withdrawn. The default policy is never substituted.
- `init --force` keeps the key, or refuses without the public values, as for
  `[public.link_preview]`.
- The list is read once, at startup.
- The profile adds migration `0008` to the metadata database. A server built
  before it refuses the migrated directory, so a downgrade means restoring a
  copy of the data directory taken before the upgrade: stop the server, copy
  the metadata database and the storage root, then upgrade.

### Site base

`site_base_url` in `[public]` names the domain that `direct-v1` Publications
are served under, one host each: `pub_<32 hex>` at
`https://<32 hex>.example.page`. See `docs/DIRECT_SITES.md`.

```toml
[public]
bind = "127.0.0.1:8788"
base_url = "https://share.example.com"
site_base_url = "https://example.page"
presentation_profiles = ["direct-v1"]
```

- Use a registered domain kept for published sites only. A site can set
  cookies for its parent domain, so a subdomain of a domain that hosts
  anything else is unsafe. Startup refuses a site base equal to the host of
  `base_url`, inside it, or containing it, and only warns when the two end in
  the same two labels.
- The value is an `https` origin with a DNS name: no path, query, fragment,
  user information, or IP address. `http` is accepted only for `localhost`
  and names under it, for local use.
- `"direct-v1"` in `presentation_profiles` without `site_base_url` stops
  startup and `storage check`. A site base without the profile is valid and
  serves nothing.
- With a site base, the public listener answers every host inside that domain
  as a site: the share routes (`/p/…`, `/og/…`, `/healthz`) do not exist
  there. The reverse proxy must forward the `Host` header unchanged and send
  `*.<site domain>` to the public listener with a wildcard certificate.
- Like `presentation_profiles`, the key has no command-line flag, applies when
  flags override `bind` and `base_url`, is read once at startup, and is kept
  by `init --force` (or the command refuses without the public values).
- Removing the key while `direct-v1` versions are published is refused if the
  profile stays enabled. With the profile removed too, their links answer
  `503` on the share origin.

### Limits

The server enforces the limits of `docs/API_CONTRACT.md` section 7. Without
configuration it uses the built-in defaults. A `[limits]` table changes the
ones it names; every other limit keeps its default:

```toml
[limits]
max_upload_bytes = 4294967296   # 4 GiB for a whole upload
max_file_bytes = 4294967296     # 4 GiB per file
max_files = 2000
```

| Key | Default | Ceiling |
| --- | --- | --- |
| `max_upload_bytes` | 1073741824 (1 GiB) | 1099511627776 (1 TiB) |
| `max_file_bytes` | 1073741824 (1 GiB) | 1099511627776 (1 TiB) |
| `max_files` | 512 | 65536 |
| `max_path_bytes` | 1024 | 4096 |
| `max_manifest_bytes` | 65536 (64 KiB) | 16777216 (16 MiB) |
| `max_title_chars` | 200 | 4096 |
| `max_entrypoint_bytes` | 512 | 4096 |
| `upload_expiry_seconds` | 3600 | 604800 (7 days) |
| `max_upload_duration_seconds` | 1800 | 86400 (1 day) |
| `max_concurrent_uploads_per_credential` | 4 | 64 |
| `max_range_bytes` | 16777216 (16 MiB) | 1073741824 (1 GiB) |
| `max_publication_expiry_seconds` | 31536000 (365 days) | 315360000 (3650 days) |
| `request_head_timeout_seconds` | 30 | 600 |
| `transfer_idle_timeout_seconds` | 60 | 3600 |

Rules:

- Values are whole numbers of bytes, files, characters, or seconds. Zero, a
  value above the ceiling, and an unknown key stop startup.
- The limits are checked together: `max_file_bytes` and `max_manifest_bytes`
  must not exceed `max_upload_bytes`, `max_range_bytes` must not exceed
  `max_file_bytes`, and `max_entrypoint_bytes` must not exceed
  `max_path_bytes`. A table that lowers one limit below a related default
  fails too: `max_file_bytes = 1048576` alone stops startup with
  `limits.max_range_bytes must not exceed limits.max_file_bytes`, because the
  default `max_range_bytes` is 16 MiB. Nothing is clamped.
- The other way to set limits is `server.limits`, the path of a JSON limits
  document that names every limit in camel case (`maxFiles`), or the
  `--limits` flag with such a path. A document must name every limit, so a
  limit added in a later release stops a server whose document predates it; a
  table does not have that problem. A file may use `server.limits` or
  `[limits]`, not both. `--limits` overrides both.
- `etalink-server storage check` validates the table and the document like
  startup does, and `init --force` keeps the table.
- The server reports the limits in force in `GET /v1/capabilities`, and the
  CLI reads them from there, so a raised limit needs no client change.

### Allowed authorities

The private listener answers only requests whose `Host` header names it: the
address it is bound to (`bind` after binding, for example `127.0.0.1:8787`),
plus each `host:port` in `allowed_authorities`. Every other request, including
one without a `Host` header, gets an empty `403` before routing or
authentication (`docs/API_CONTRACT.md` section 2.1). The check stops DNS
rebinding: a web page that points its own name at this listener still sends
that name in `Host`.

```toml
[server]
bind = "100.101.102.103:8787"
allowed_authorities = ["node.tail1234.ts.net:8787"]
```

- The list adds names; it does not replace the bound address, change where the
  server listens, or grant access. The bearer credential still decides what a
  request may do, and a client that is not a browser can send any `Host`.
- Add a name only when a client reaches the private API by it, for example a
  MagicDNS name used by `curl` or a monitor. The CLI accepts only literal
  addresses, so it needs no entry. `localhost` is a separate name from
  `127.0.0.1` and is refused unless listed.
- Each entry is `host:port` with an explicit port. The host is a DNS name, an
  IPv4 address, or an IPv6 address in brackets. Wildcards, trailing dots,
  IPv6 zones, shortened IPv4 forms, user information, and paths are refused.
  Names are compared without regard to case; nothing is resolved through DNS.
- An invalid or repeated entry stops startup and `storage check`. A value of
  the wrong type is a TOML error.
- A request whose `Host` has no port means port 80. A request with an
  absolute target (`GET http://host/path`) must name the same authority as its
  `Host`. `X-Forwarded-Host` is ignored.
- `init --force` keeps the key. It has no command-line flag, and it is read
  once, at startup.
- The public listener does not apply the list.

### Link previews

`[public.link_preview]` turns on Open Graph link previews for public links:
link preview fetchers (Slack, Discord, and others) and other automated clients
that fetch a link receive a small page with the title, description, and an
image, and the server draws a card
image for links that have none. Without the table the feature is off and every
public response is exactly as before. The behavior is specified in
`docs/API_CONTRACT.md` section 11.4.

```toml
[public]
bind = "127.0.0.1:8788"
base_url = "https://share.example.com"

[public.link_preview]
template = "/etc/etalink/card.png"   # optional
title_color = "#ffffff"         # optional, default "#ffffff"
description_color = "#c0c8d0"   # optional, default "#c0c8d0"
background_color = "#101418"    # optional, default "#101418"
site_name = "Example"           # optional
draw_site_name = true           # optional, default true
twitter_site = "example"        # optional
text_left = 80                  # optional, default 80
text_top = 80                   # optional, default 80
text_width = 1040               # optional, default 1200 - text_left - 80
title_font = "/etc/etalink/title.ttf"        # optional
description_font = "/etc/etalink/text.ttf"   # optional
title_sizes = [{ size = 56, lines = 3 }]              # optional, this default
title_line_height = 120         # optional, default 120 (percent)
title_tracking = 0              # optional, default 0
description_size = 28           # optional, default 28
description_lines = 2           # optional, default 2
description_line_height = 130   # optional, default 130 (percent)
description_gap = 16            # optional, default 16
site_name_size = 24             # optional, default 24
```

| Key | Meaning | Default |
| --- | --- | --- |
| `template` | Background image of the card: a regular file (not a directory) of at most 8 MiB that decodes as a PNG of exactly 1200x630 pixels. `~/` is expanded; use an absolute path, because a relative one resolves against the server's working directory. The server reads and decodes it once at startup. | none (solid color) |
| `title_color` | Color of the title text. | `#ffffff` |
| `description_color` | Color of the description text. | `#c0c8d0` |
| `background_color` | Solid background color. With a template it shows only through transparent pixels. | `#101418` |
| `site_name` | Name given as `og:site_name` and drawn at the bottom left of the text box. 1 to 60 characters, no control characters. | none |
| `draw_site_name` | `false` leaves `site_name` off the card; `og:site_name` is given either way. | `true` |
| `twitter_site` | The account of the site on X, given as `twitter:site`: 1 to 15 ASCII letters, digits, or underscores, with or without a leading `@`. The card does not show it. | none |
| `text_left` | Left edge of the text box, in pixels from the left edge of the card. | `80` |
| `text_top` | Top edge of the text box: the top of the first title line. | `80` |
| `text_width` | Width of the text box. The title, the description, and the site name wrap or end in `…` inside it. | to 80 pixels from the right edge |
| `title_font` | Font file of the title: a regular TrueType or OpenType file of at most 32 MiB (the first face of a collection). `~/` is expanded; use an absolute path. The server reads and checks it once at startup. | embedded DejaVu Sans Bold |
| `description_font` | Font file of the description and the site name; same rules. | embedded DejaVu Sans |
| `title_sizes` | 1 to 8 title sizes, tried in order. Each has `size` (font size, 8 to 200 pixels) and `lines` (1 to 8). The title is drawn at the first size at which all of it fits within that many lines and no glyph is wider than the text box; a title that fits at none is cut at the last size. | `[{ size = 56, lines = 3 }]` |
| `title_line_height` | Title line pitch in percent of the size, 80 to 300. | `120` |
| `title_tracking` | Pixels added after every title glyph, -20 to 20. A negative value sets the glyphs closer. | `0` |
| `description_size` | Description font size, 8 to 200 pixels. | `28` |
| `description_lines` | Most description lines, 1 to 8. | `2` |
| `description_line_height` | Description line pitch in percent of the size, 80 to 300. | `130` |
| `description_gap` | Pixels between the title block and the description, 0 to 200. | `16` |
| `site_name_size` | Site-name font size, 8 to 200 pixels. | `24` |

Rules:

- Every color is `#` followed by exactly six hexadecimal digits (either case).
  Names, three-digit forms, and alpha values are errors.
- Unknown keys in the table are errors, like everywhere in the file.
- Any violation stops startup with `invalid configuration:` and the key or
  file concerned (for example `public.link_preview.title_color must be #
  followed by six hexadecimal digits`, or `the link-preview template …
  must be exactly 1200x630 pixels`). There is no fallback to the default look.
  `etalink-server storage check` (and the check `init` runs)
  validates the table the same way, including reading the template, so a bad
  table fails there before a restart. `cleanup` and `migrate` do not read it.
  A template that declares another size is refused from its header; surplus
  image data after the declared 1200x630 pixels is read and discarded in
  bounded buffers.
- The table sits inside `[public]`, which needs both `bind` and `base_url` in
  the file: a file with `[public.link_preview]` and no `[public]` values stops
  with `missing field `bind``, even when the flags give the public listener.
  The flags `--public-bind` and `--public-base-url` may still override those
  two values, and the table then still applies. Without any public viewer,
  startup fails with `link previews need a public listener`. The table has no
  command-line flag.
- The table is read once, at startup. Changing the table, the template file, or
  a color needs a restart. Cards already cached by platforms keep the old look.
- The card text comes only from the title, the description, and these settings.
  Without `title_font` and `description_font`, the bundled DejaVu Sans fonts
  draw it (`crates/etalink-server/assets/fonts/`, licence in the `LICENSE`
  file there). The characters a font lacks appear as boxes: use a font that
  covers the scripts of your titles.
- A font file is trusted like this configuration file and the server binary.
  A file that does not parse as a font, or that declares no em square, line
  height, or glyph, stops startup with `the link-preview font … is not a valid
  font` or `… is not a usable font`. These checks catch a wrong file. They do
  not defend against a font file that is crafted to cost much memory or time
  when the server draws one of its glyphs: use only font files from a source
  you trust. Keep the licence of a font with its file.
- Every number is a whole number: sizes and the gap in pixels, line heights in
  percent. A fraction, a negative size, or a text value is an error.
- `text_left`, `text_top`, and `text_width` are whole pixels. `text_left` is 0
  to 1000, and `text_width` is 200 to 1200 minus `text_left`. Without
  `text_width` the text box ends 80 pixels from the right edge, and is at least
  200 pixels wide. The server changes no pixel left of, above, or right of the
  box, so a template can keep artwork beside it.
- The tallest text is the tallest title (lines times line pitch, over all
  `title_sizes`), `description_gap`, and every description line. A line pitch
  is the size times the line height, divided by 100 and rounded half up. With
  the defaults the tallest text is 289 pixels. `text_top` plus the tallest text
  must be at most 630, or startup stops with `public.link_preview.text_top = …
  and the tallest text of this type scale (… pixels) must together be at most
  630`. The drawn site name ends 80 pixels above the bottom of the card; a tall
  text can overlap it, so set `draw_site_name = false` then.
- The template must not contain anything private: the card is public.

### View counts

`[public.view_counts]` makes the public viewer count how often each public link
is opened, and the private API report it (`docs/API_CONTRACT.md` sections 5.4a,
5.4b, and 11.6; `etalink views`). Without the table nothing is counted or
written, and every response is exactly as before.

```toml
[public]
bind = "127.0.0.1:8788"
base_url = "https://share.example.com"

[public.view_counts]
client_ip_header = "Artifact-Client-IP"   # optional
```

- Counted: a `GET` of a link's root that succeeds. A browser counts as a
  view, a known link preview service (the fetchers of section 11.4) as a
  preview. Files under the root, `HEAD`, range requests, prefetches, scripts,
  plain HTTP clients, and other automated clients are not counted.
- Visitors are an estimate. For the current UTC day the server keeps, in memory
  only, a random salt and the salted hashes of link, address, and user agent it
  has seen. Both are dropped at the day change. Neither a hash, an address, nor
  a user agent is written anywhere. A restart forgets the day's hashes, so a
  visitor seen before it counts again after it, and a person who returns on
  another day, or opens another link of the same artifact, counts again.
- `client_ip_header` names a request header that carries the visitor's
  address. It is read only when the TCP peer is a loopback address, the
  reverse proxy. The value must be one IP address; anything else, and any
  request from another peer, uses the peer address. Without the key the peer
  address is used, which behind a proxy is the proxy's: visitors are then told
  apart by user agent only. Set the proxy to replace the header on every
  request, so a client cannot supply it. Behind Cloudflare and Caddy, for
  example, inside `reverse_proxy`:
  `header_up Artifact-Client-IP {http.request.header.CF-Connecting-IP}`. A
  client that reaches the proxy without Cloudflare can still choose that
  value; the header only ever affects the visitor estimate.
- Counts are written in batches every few seconds and at shutdown. Counting
  never delays a response: when the queue is full, events are dropped. A batch
  that cannot be written is logged without identifiers and dropped.
- Rows are kept after a link is withdrawn, so the owner keeps its history, and
  are deleted with the artifact's tombstone.
- The table needs a public listener, like the link-preview table, and applies
  when `--public-bind` and `--public-base-url` override `bind` and `base_url`.
  `init --force` keeps it, or refuses without the public values.
- View counts add migration `0009` to the metadata database, whether the table
  is present or not. A server built before it refuses the migrated directory;
  see the downgrade note under presentation profiles.

#### Forwarding views to Umami

`[public.view_counts.umami]` also posts every counted view (never a preview or
another automated client) to a self-hosted [Umami](https://umami.is) as a page
view. Umami then reports referrers, `utm_*` campaigns, countries, devices,
funnels, and journeys for the public links, beside the counts above.

```toml
[public.view_counts.umami]
endpoint = "http://127.0.0.1:3003/api/send"
website_id = "00000000-0000-4000-8000-000000000000"   # from Umami's settings
```

- `endpoint` must be `http://` on a literal loopback address with a port: the
  posts carry visitor addresses, so they never leave the machine. A path of
  `/` or none means `/api/send`.
- Each post carries the visitor's address (from `client_ip_header` as above;
  a loopback address is left out), user agent, first `Accept-Language` tag,
  the link's title, and the time of the open. Umami derives location, device,
  and its own session from them and stores no address.
- A publication identifier is a capability, so it is never sent. The page URL
  is `/p/{slug}-{tag}/`, where `tag` is twelve hex digits of a SHA-256 of the
  identifier: it tells links apart, and the identifier's 128 random bits keep
  it from being reversed. Only the five `utm_*` query parameters are kept. The
  `Referer` is cut to scheme, host, and path, and dropped when it is this site
  or not an absolute `http(s)` URL. A referrer or `utm_*` value that holds
  `pub_` in any case, also percent-encoded, is dropped: an uploaded page can
  loosen its own referrer policy, and anyone can put a link into a tag.
- An open whose `User-Agent` is missing or not valid header text is counted
  but not forwarded; Umami refuses events without one.
- Forwarding never delays a response. Events wait in a bounded queue and one
  background task posts them in order over one kept-alive connection, each
  within 3 seconds. A failed post drops the event; an outage is logged once,
  without identifiers, and so is the recovery. Events dropped from a full
  queue are logged as a count. Events still queued at shutdown are lost.
- The public host, with its port, must be at most 100 bytes, the most Umami
  accepts; a longer one fails startup.
- Social apps often send no `Referer`. Tag shared links with
  `?utm_source=…&utm_medium=social` to attribute those visits.

### Storage types

| `type` | Keys | Notes |
| --- | --- | --- |
| `filesystem` | `path` (optional) | Default `<data_dir>/objects` |
| `s3` | `endpoint`, `region`, `bucket`, `credentials` | Garage, MinIO, AWS S3, … Path-style addressing |
| `r2` | `account_id`, `bucket`, `credentials`, `jurisdiction` (optional: `default`, `eu`, `fedramp`) | Endpoint `https://<account>.r2.cloudflarestorage.com` and region `auto` are derived |

Cloudflare R2 was qualified on 2026-10-01 against a private Standard bucket in
APAC, with the default jurisdiction and region `auto`. `init`, `storage check`,
and the live S3 suite passed, including multipart completion, abort, and
same-key upload pagination with provider continuation markers. A scratch
filesystem-to-R2 migration copied and verified six objects; after the offline
`--switch`, the original public URL, private download, and HTTP Range responses
returned matching bytes. Other R2 jurisdictions were not exercised. This is
storage compatibility evidence, not production deployment or security certification.

Examples:

```toml
[storage]
type = "s3"
endpoint = "http://100.64.0.20:3900"   # Garage
region = "garage"
bucket = "etalink"
[storage.credentials]
source = "systemd"
access_key_id_name = "s3-access-key"
secret_access_key_name = "s3-secret-key"
```

```toml
[storage]
type = "s3"
endpoint = "https://s3.eu-central-1.amazonaws.com"   # AWS S3
region = "eu-central-1"
bucket = "my-artifacts"
[storage.credentials]
source = "env"
access_key_id_env = "AWS_ACCESS_KEY_ID"
secret_access_key_env = "AWS_SECRET_ACCESS_KEY"
```

## Secrets

The configuration file never holds a secret. A key named `access_key_id`,
`secret_access_key`, `session_token`, `secret`, `password`, or `token`
anywhere in it stops the server, with an error that names the key and never
the value. `[storage.credentials]` names where the secret comes from:

| `source` | Keys | Secret lives in |
| --- | --- | --- |
| `file` | `path` | A TOML file with `access_key_id`, `secret_access_key`, optional `session_token`. It must be a regular file (not a symlink), owned by the server's user, and not readable or writable by group or others (`chmod 600`). |
| `env` | `access_key_id_env`, `secret_access_key_env`, `session_token_env` (all optional; default `ETALINK_S3_*`) | Environment variables |
| `systemd` | `access_key_id_name`, `secret_access_key_name`, `session_token_name` (optional) | Files in `$CREDENTIALS_DIRECTORY` from `LoadCredential=` |
| `command` | `command` (list: program and arguments; no shell) | The command's standard output, in the `file` format. Standard error is discarded. It must finish within 30 seconds. Use it for `sops -d …`, a password manager, or short-lived credentials. |

Reports show the source and the first four characters of the access key ID,
never the secret. Use least privilege:

| Provider | Key |
| --- | --- |
| Cloudflare R2 | R2 API token for one bucket: Object Read & Write (server), Object Read (backups) |
| AWS S3 | IAM policy for `arn:aws:s3:::<bucket>` and `<bucket>/*` only: Get, Put, Delete, List, and multipart actions |
| Garage | One key per role; never the bucket owner |

To rotate: create the new key, update the source, run `etalink-server storage
check`, restart, then revoke the old key at the provider. After a leak, revoke
first: changing the file does not invalidate a leaked key.

## Server log

The server writes its log to standard error. `RUST_LOG` sets the level; the
default is `info`.

Every line written while a request is handled starts with that request:

```text
ERROR request{id=42 listener="private" method=POST route="/v1/uploads/{upload_id}/finalize"}:store{op="finalize_upload"}: metadata database error kind="database" code="5" name="SQLITE_BUSY" constraint="none"
 WARN request{id=42 listener="private" method=POST route="/v1/uploads/{upload_id}/finalize"}: request failed status=503 code=unavailable
```

| Field | Meaning |
|---|---|
| `id` | A counter of this process's requests. Lines with the same `id` belong to one request. |
| `listener` | `private` or `public`. |
| `route` | The route template, never the path: a path carries identifiers. Absent when no route matched. |
| `op` | The metadata store operation that was running. |
| `kind`, `code`, `name` | The database driver's error kind, the SQLite result code, and that code's name. |

A client that disconnects before the server answers leaves this line, at `info`
for a request that changes state and at `debug` for a read:

```text
 INFO request{id=57 listener="private" method=PUT route="/v1/uploads/{upload_id}/files/{file_id}"}: request dropped before a response elapsed_ms=3
```

A busy database (`SQLITE_BUSY`, `SQLITE_LOCKED`) is logged as a warning and
answered `503 unavailable`, as is a database file that cannot be read or
written. Other database failures are errors and answer `500 internal`.

## Commands

Every command accepts `--json`: one JSON object on stdout for a result, one on
stderr for an error. People and agents use the same commands.

### `etalink-server init`

On a terminal, `init` asks for every missing value. For `credentials = file`,
it asks for the key pair (the secret without echo) and writes it to a new
`0600` file next to the configuration. Then it runs `storage check`.

Without a terminal, or with `--non-interactive`, nothing is asked: a missing
value stops `init` with exit code 2 and lists the flags to pass.

```bash
# person
etalink-server init

# agent / script: secrets are never flags; pass a file, env names, or a command
etalink-server init --non-interactive --json \
  --storage r2 --account-id <account> --bucket etalink \
  --credentials file --credentials-file ~/.config/etalink/r2.credentials.toml
```

The configuration is written with mode `0600` in a `0700` directory, and an
existing file is replaced only with `--force`. `--force` writes a new file from
the flags: an existing `[public.link_preview]` table is carried over when
`--public-bind` and `--public-base-url` are passed, and `init` refuses (exit
code 2, file untouched) when the table exists and those flags are missing,
because the table lives inside `[public]`. `init --force` also refuses (exit
code 2, file untouched) when the existing file cannot be read or parsed, for
example after an unknown key or a syntax error, because it cannot tell whether
the file holds a link-preview table; fix or remove the file first. A file that
does not exist is simply created. `server.allowed_authorities` is carried over
too, as is a `[limits]` table. Other settings of the old file, such as
`server.limits`, are not carried over. Agents may also edit
`config.toml` directly and validate it with `storage check`.

### `etalink-server storage check`

Resolves the backend, then lists, writes, reads back, and deletes a probe
object under a random key (`--read-only` only lists). Exit code 1 when a step
fails.

### `etalink-server credentials list` and `credentials revoke`

List the registered credentials, and revoke one by `--credential-id` or
`--secret-from`. They read `[server] data_dir` unless `--data-dir` is given,
and run with the listener stopped. See `docs/API_CONTRACT.md` section 2.2 and
"Credentials" in `docs/DEPLOYMENT.md`.

### `etalink-server migrate --to <config>`

Copies every stored object from the active backend (or `--from <config>`) to
the `[storage]` of another configuration file. It verifies exact byte counts
and streaming SHA-256 digests before reporting a complete copy or switching.
Existing objects are skipped only when both length and content match; a rerun
repairs same-length corrupt targets as well as copying missing objects.
Read errors fail the command without switching. With `--switch`, the active
configuration gets the target `[storage]` and keeps its other tables,
including `[public.link_preview]`; the old file is kept as `<file>.bak`.
Without `--yes`, it asks on a terminal and refuses otherwise.

Digest comparison uses bounded range reads, not whole-object buffering or
storage-native ETags. Reruns re-read existing source and target objects, so
allow for the additional read traffic on remote storage.

Switching is safe because the metadata never names a backend: object keys are
the same everywhere, stored objects never change, and links point at the
server, not at the bucket. Recommended sequence:

1. `etalink-server migrate --to new.toml --yes` while the server serves
   requests (the long copy).
2. Stop the server.
3. `etalink-server migrate --to new.toml --yes --switch` (copies uploads made
   meanwhile, verifies, switches).
4. Start the server.

The old backend keeps its copy; delete it yourself after checking.
