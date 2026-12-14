# Deployment

Etalink is one binary, `etalink-server`, with two listeners:

- The **private API** (`server.bind`), where the `etalink` CLI uploads and
  manages artifacts with a bearer secret. It binds loopback or a literal
  tailnet address, has no TLS of its own, and the CLI connects only to such
  addresses. Reach it over the tailnet, or over an SSH tunnel to loopback.
- The **public viewer** (`public.bind`, loopback only), which serves public
  links. A TLS front (Caddy, nginx, Cloudflare Tunnel, `tailscale serve`)
  publishes it under `public.base_url`.

On NixOS, use the module: [`NIXOS.md`](NIXOS.md). The rest of this page
covers Docker, systemd on any Linux host, and recipes for the common fronts.

## Docker

The repository ships a multi-stage [`Dockerfile`](../Dockerfile) (unprivileged
UID `10001`, minimal Debian runtime with CA certificates only) and a hardened
Compose template at [`deploy/docker/compose.yml`](../deploy/docker/compose.yml).

Because `etalink-server` intentionally refuses wildcard and bridge-network binds
(it binds only loopback or a literal Tailscale address), run the container with
`network_mode: host` (or share a Tailscale sidecar's network namespace) so the
public listener on `127.0.0.1:8788` is reachable by your host reverse proxy and
the private listener can bind loopback or your tailnet address:

```bash
docker build -t etalink:local .

# 1. Create a config file in ./deploy/docker/config.toml (server.data_dir = "/var/lib/etalink")
# 2. Provision a publisher credential while the server is stopped:
docker compose -f deploy/docker/compose.yml run --rm etalink \
  provision --data-dir /var/lib/etalink --namespace owner \
  --scope upload --scope read_private --scope delete --scope publish_public \
  > ./owner-token && chmod 0600 ./owner-token

# 3. Start the service:
docker compose -f deploy/docker/compose.yml up -d
```

For scheduled offline cleanup in Docker, stop the service briefly, run
`docker compose -f deploy/docker/compose.yml run --rm etalink cleanup --config /etc/etalink/config.toml --limit 1000`,
and start it again.

## What any front must do

- Forward the `Host` header unchanged. The server answers only its own hosts
  and ignores `X-Forwarded-Host`.
- Terminate TLS for the share host and, with direct sites, for every name
  under the site domain (a wildcard certificate).
- Pass `GET`, `HEAD`, and `OPTIONS`. Other methods may be refused at the front;
  the server answers them with `404` anyway.
- Not rewrite bodies. Script or tag injection (analytics beacons, "email
  obfuscation", HTML minification) breaks the sandbox policy or the page. On
  Cloudflare, turn off Web Analytics automatic setup (RUM) for the share host
  and the site domain, for example with a Configuration Rule that sets
  `disable_rum`. Compression is fine.
- Optionally, for view counts, set one request header unconditionally to the
  visitor's address and name it in `public.view_counts.client_ip_header`. Never
  point `client_ip_header` at a header a client can supply directly without the
  front overwriting it (use `CF-Connecting-IP` only when origin traffic is
  restricted to Cloudflare, or Caddy's `{http.request.remote.host}` when Caddy
  terminates client connections directly).
- Bound concurrent public connections and request rates at the front or edge:
  `etalink-server` bounds per-connection head/idle timeouts, not the total
  number of open public connections.

The private API needs no front: never publish it on the internet.

## Any Linux host with systemd

The files under [`deploy/`](../deploy) are tested in a VM
(`checks.<system>.nixos-module`), so copy them rather than retyping them.

1. Install the binaries (`nix build`, or `cargo build --release`) as
   `/usr/local/bin/etalink-server` and `/usr/local/bin/etalink`.
2. Create a service account `etalink` and a data directory it owns with mode
   `0700`, for example `/var/lib/etalink`.
3. Write `/etc/etalink/config.toml` (`etalink-server init` writes one; see
   [`CONFIGURATION.md`](CONFIGURATION.md)) with `server.data_dir =
   "/var/lib/etalink"`, and check it as the service account:
   `sudo -u etalink etalink-server --config /etc/etalink/config.toml storage check`.
4. Provision a credential as the service account. Without `--secret-file`,
   the secret is the only thing on standard output, so the root shell can
   keep it where the account cannot read it:

   ```bash
   sudo -u etalink etalink-server provision --data-dir /var/lib/etalink \
     --namespace owner --scope upload --scope read_private --scope delete \
     --scope publish_public > /root/etalink-owner-token
   ```

   Give the secret to the publisher (`ETALINK_TOKEN` or `--token-file`).
5. Install [`deploy/systemd/etalink.service`](../deploy/systemd/etalink.service),
   [`etalink-cleanup.service`](../deploy/systemd/etalink-cleanup.service), and
   [`etalink-cleanup.timer`](../deploy/systemd/etalink-cleanup.timer) into
   `/etc/systemd/system/`, then
   `systemctl daemon-reload && systemctl enable --now etalink.service etalink-cleanup.timer`.

The cleanup pass frees the storage of deleted and expired artifacts and of
abandoned uploads; access already ends on time without it. It needs the data
directory to itself, so its unit stops the listener and starts it again, even
when the pass fails. Each pass handles at most `--limit` candidates of each
kind (at most 1000); a backlog drains over later runs.

### Credentials

`provision`, `credentials list`, and `credentials revoke` take the
data-directory lock, so run them with the listener stopped:

```bash
systemctl stop etalink.service
sudo -u etalink etalink-server --config /etc/etalink/config.toml credentials list
sudo -u etalink etalink-server --config /etc/etalink/config.toml \
  credentials revoke --credential-id cred_…
systemctl start etalink.service
```

A revoked credential is refused from the next request on. It stays in the
list with its revocation time; nothing deletes it.

## Fronts

### Caddy

[`deploy/caddy/Caddyfile`](../deploy/caddy/Caddyfile) proxies the share host
and the site domain, and refuses writes. Drop `*.example.page` without direct
sites. The wildcard name needs a DNS challenge (`tls { dns <provider> … }`
with that provider's Caddy plugin). Behind Cloudflare, add the visitor address
for view counts inside `reverse_proxy`:
`header_up Artifact-Client-IP {http.request.header.CF-Connecting-IP}`, with
`client_ip_header = "Artifact-Client-IP"`.

### Cloudflare Tunnel

`cloudflared` connects out to Cloudflare, so the host needs no open port and
no certificate. [`deploy/cloudflared/config.yml`](../deploy/cloudflared/config.yml)
is a locally managed tunnel for the share host and the site domain; check a
copy with `cloudflared tunnel --config config.yml ingress validate`.

Route `share.example.com` and `*.example.page` to the tunnel (proxied CNAME
records to `<tunnel id>.cfargotunnel.com`). `cloudflared` keeps the `Host`
header unless `httpHostHeader` is set: leave it unset. Cloudflare's universal
certificate covers one level of subdomain, so a site domain should be a zone
of its own (`*.example.page`), not `*.sites.example.com`, which needs an
advanced certificate. For view counts, set
`client_ip_header = "CF-Connecting-IP"`; Cloudflare sets it on every request.

### Tailnet only

To share only with devices on your tailnet, run a separate server instance
(its own data directory and configuration) whose `public.base_url` is the
machine's tailnet HTTPS name, and publish it with
`tailscale serve --bg --https=443 http://127.0.0.1:8788`. Links still need
their unguessable path, but only tailnet devices can open them, and sandboxed
links work as they do in public. Direct sites need a wildcard name, which a
tailnet name does not provide, so leave `site_base_url` unset there.

### Cloudflare Access and other login gates

A login gate in front of the viewer keeps its session in a cookie. A sandboxed
page has an opaque origin, and browsers send that cookie with few of its
requests: tested in Chromium, Firefox, and WebKit behind a cookie gate, module
scripts, `fetch`, range reads, and (except in WebKit) web fonts went without it
for every `SameSite` value, and with `Lax` or `Strict` so did images,
stylesheets, and classic scripts. So behind a gate:

- Direct sites work: each runs in an origin of its own, and every request
  carries the cookie.
- Self-contained sandboxed pages work (one HTML file with inline scripts,
  styles, fonts, and images; images and PDFs).
- Multi-file sandboxed builds (Vite, Astro, the data viewer) break.

Gate a separate share host and site domain, and keep the instance behind the
gate reachable only through it: the server does not check the gate's
identity headers.

## The private API from elsewhere

- **Tailnet:** bind `server.bind` to the machine's tailnet address and allow
  the port on the tailnet interface only. Clients set
  `ETALINK_ENDPOINT=http://<tailnet address>:8787`; the CLI takes literal
  addresses only, not MagicDNS names. Other clients that use a name (`curl`,
  a monitor) need it in `server.allowed_authorities`.
- **SSH:** keep `server.bind` on loopback and forward the same port:
  `ssh -N -L 8787:127.0.0.1:8787 server`, then
  `ETALINK_ENDPOINT=http://127.0.0.1:8787` on the client. The private listener
  answers only the `Host` it is bound to, so a different local port (say
  `9000`) needs `"127.0.0.1:9000"` in `server.allowed_authorities`.
