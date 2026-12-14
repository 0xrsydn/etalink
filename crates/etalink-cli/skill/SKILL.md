---
name: etalink
description: Publish finished files (HTML reports, static sites, charts, media, datasets) with the `etalink` CLI and share them through read-only links. Use when the user asks to publish, share, host, or send a link to something you made, or to list, update, withdraw, or delete published artifacts.
---

# Etalink

Use the `etalink` CLI to upload finished files and manage read-only links.
Run `etalink --help` and `etalink <command> --help` for the commands, flags,
and exit codes of this version, and `etalink capabilities --json` for server
limits and enabled profiles.

## Configuration

- CLI endpoint: `ETALINK_ENDPOINT` or `--endpoint` (literal loopback or
  Tailscale `http://` address; default `http://127.0.0.1:8787`).
- CLI token: `ETALINK_TOKEN` or `--token-file <path>` (mode `0600`). Never ask
  for, read, print, write, or pass the token as a command-line argument. If
  missing or rejected (`unauthorized`), tell the user and stop.
- Server config (when relevant): `ETALINK_CONFIG`,
  `$XDG_CONFIG_HOME/etalink/config.toml` (`~/.config/etalink/config.toml`), or
  `/etc/etalink/config.toml`.

## Rules

- Publish finished output only (a file or build directory with `--directory`),
  never a source tree. Run `etalink check <path> [--directory] --json` first
  and fix reported problems; sandboxed pages may load files only from their
  own bundle.
- Pass `--json` and give the user the `url` field verbatim. Never build a URL
  yourself.
- Keep uploads private unless the user asked for a public/shareable link
  (`--public`, `make-public`). Run `make-private` and `delete` only when asked.
- Use `--update <artifactId>` to revise an existing artifact while keeping its
  public URL.
- Public links are for non-sensitive content only. Never publish secrets,
  credentials, or personal data.
