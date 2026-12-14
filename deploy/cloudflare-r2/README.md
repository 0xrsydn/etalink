# Cloudflare R2 bucket

Creates the private R2 bucket that Etalink uses through its existing
S3 adapter. Select `[storage] type = "r2"` in the server configuration; the
account ID supplies the endpoint, and the region is `auto`.

`bucket.json` is the single definition. Choose either path; both create the
same bucket:

| Path | Tool | Best for |
| --- | --- | --- |
| Imperative | `cf.sh` with Cloudflare's `cf` CLI | One-off setup, shell environments, no Node toolchain |
| Declarative | `alchemy.run.ts` with [Alchemy](https://alchemy.run) | Plan/deploy/drift workflow with recorded state |

```json
{
  "name": "etalink-artifacts",
  "locationHint": "wnam",
  "storageClass": "Standard",
  "publicAccess": false,
  "abortIncompleteMultipartUploadsAfterDays": 7
}
```

`publicAccess` must stay `false`. Every file is served through the
Etalink viewer, which enforces withdrawal, deletion, and the sandbox
headers; a public bucket would bypass all three. Both paths refuse `true`.

## Imperative: `cf` CLI

Needs an authenticated `cf` and `jq`.

```bash
./cf.sh plan                 # read only: what would change
./cf.sh apply --dry-run      # print the exact API requests
./cf.sh apply                # create the bucket and set the lifecycle rule
```

Arguments after `apply` go to every command that changes something, for
example `--guard-approve` for a guarded `cf` wrapper. Rerunning is safe: an
existing bucket is kept, and the lifecycle rule is set only when it differs.

## Declarative: Alchemy

Needs Bun (or Node.js 22+) and an Alchemy Cloudflare profile
(`bun alchemy login`, or an API token as described in Alchemy's setup guide).

```bash
bun install
bun alchemy plan      # show the diff
bun alchemy deploy    # apply after approval
```

State is stored on disk in `.alchemy/` (ignored by git). To share state between
machines, replace `State.localState()` with `Cloudflare.state()` in
`alchemy.run.ts`. Versions are pinned in `package.json` because Alchemy 2 and
Effect 4 are pre-releases (`2.0.0-beta.79`, `4.0.0-rc.118`).

## S3 credentials (both paths)

Alchemy's `R2.S3Credentials` mints keys for Workers only, and `cf` has no
equivalent for long-lived keys, so create the key once in the dashboard:

1. R2 → Manage R2 API tokens → Create API token.
2. Permission: **Object Read & Write**; apply to the bucket from `bucket.json`
   only. Use **Object Read** for a backup reader.
3. Keep the Access Key ID and Secret Access Key in your secret store, never in
   this repository.

## Server configuration

Use a protected credentials file rather than credentials in command arguments.
Replace `ACCOUNT_ID` and the file path below:

```bash
etalink-server init --non-interactive --json \
  --storage r2 --account-id ACCOUNT_ID --bucket etalink-artifacts \
  --credentials file --credentials-file /path/to/r2.credentials.toml \
  --output ./r2.toml
etalink-server storage check --config ./r2.toml --json
```

## Qualification

Qualified against a private Standard R2 bucket (default jurisdiction, region
`auto`). The three live S3 tests passed: single-object operations, multipart
completion/abort, and same-key multipart pagination/abort using the provider's
continuation markers.
R2 can return different opaque identifiers for the same upload across create
and list calls. Do not reconstruct a pagination cursor from a listed upload ID.

`init` and `storage check` passed with file-sourced credentials. A scratch
filesystem-to-R2 migration copied and verified six objects, then skipped all six
on the offline `--switch` pass. The restarted server preserved its public URL,
private download bytes, full public reads, and HTTP Range responses.

This qualifies the application's storage operations, not every S3 feature,
other R2 jurisdictions, a production deployment, or independent security.
Repeat the live qualification against disposable storage after adapter or SDK
changes; see `docs/DEVELOPMENT.md`, "Live S3 qualification".
