# Security Policy

## Reporting a Vulnerability

Do **not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately through GitHub's Private Vulnerability
Reporting ("Report a vulnerability" under the repository's **Security** tab).

Include, where possible:

- Affected component (`etalink-server`, `etalink` CLI / MCP, NixOS module,
  Docker image, or deploy templates)
- Exact reproduction steps or a minimal proof of concept
- Expected versus observed security boundary behavior

## Scope and Threat Model

Etalink's design goals and explicit non-goals are documented in
[`docs/API_CONTRACT.md`](docs/API_CONTRACT.md) and
[`docs/reference-design/SECURITY.md`](docs/reference-design/SECURITY.md).

Key boundaries to keep in mind when self-hosting:

- **Finished files only:** The server never executes uploaded code, runs builds,
  imports remote URLs, or spawns browser/transcoding workers.
- **Public links are non-sensitive:** Anyone holding a `pub_…` URL can read the
  published version, and downloaded copies cannot be recalled.
- **Private API exposure:** The private API carries bearer tokens over HTTP/1.1
  and intentionally refuses binds outside loopback and Tailscale address ranges
  (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). Never expose the private listener to
  the public internet or behind a reverse proxy without reviewing the threat
  model.
- **Direct sites (`direct-v1`):** Requires a dedicated registrable domain used
  for nothing else. Sibling publications on a non-PSL domain can still set
  domain-wide cookies visible to each other; see
  [`docs/DIRECT_SITES.md`](docs/DIRECT_SITES.md#6-what-this-does-not-protect).
- **AI agents & MCP (`etalink mcp`):** Scope agent credentials narrowly (e.g.,
  `upload` only when public publishing should stay human-approved) and confine
  uploads with explicit `--root` directories. A prompt is not a security
  boundary.
- **Independent audit status:** Automated tests, property-based tests, and
  static analysis are not a substitute for an independent security audit.
