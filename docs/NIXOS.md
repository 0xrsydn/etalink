# NixOS module

The flake exports `nixosModules.etalink` (also `nixosModules.default`). It runs
the server as a hardened systemd service, registers declared publisher
credentials, schedules the offline cleanup pass, and can put Caddy in front of
the public viewer. `checks.<system>.nixos-module` boots it in a VM
([`nix/test.nix`](../nix/test.nix)); that check needs KVM.

## Use it

```nix
# flake.nix of your system configuration
{
  inputs.etalink.url = "github:<owner>/etalink";

  outputs = { nixpkgs, etalink, ... }: {
    nixosConfigurations.server = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        etalink.nixosModules.etalink
        ./etalink.nix
      ];
    };
  };
}
```

```nix
# etalink.nix
{
  services.etalink = {
    enable = true;
    settings = {
      server.bind = "100.64.0.10:8787";          # this machine's tailnet address
      public = {
        bind = "127.0.0.1:8788";
        base_url = "https://share.example.com";
        link_preview.site_name = "Example";
      };
      limits.max_file_bytes = 4294967296;        # 4 GiB; see docs/CONFIGURATION.md
    };
    credentials.laptop = {
      namespace = "owner";
      secretFile = "/run/secrets/etalink-laptop-token";
    };
    privateInterfaces = [ "tailscale0" ];   # the private API port, tailnet only
    caddy.enable = true;                     # also opens 80 and 443
  };
}
```

On the laptop: `ETALINK_ENDPOINT=http://100.64.0.10:8787` and the same secret
in `ETALINK_TOKEN` (or `--token-file`), then `etalink publish ./site
--directory --public`.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `enable` | `false` | Run the service. |
| `package` | this flake's package | Provides `etalink-server` and `etalink`. |
| `user`, `group` | `etalink` | Service account; created when left at the default. |
| `settings` | `{}` | The configuration file as Nix values: every table and key of [`CONFIGURATION.md`](CONFIGURATION.md), in the same names. `server.data_dir` defaults to `/var/lib/etalink` and `server.bind` to `127.0.0.1:8787`. It is rendered to the Nix store, so it never holds a secret. |
| `credentials.<name>` | `{}` | Publisher credentials, registered before every start: `namespace`, `scopes` (default: all four), `secretFile`, `maxTotalBytes` (default: no quota), `revoked` (default: `false`; revoke instead of registering). |
| `revokedCredentialIds` | `[]` | Credentials to revoke before every start, by identifier (`cred_…`). |
| `credentialFiles.<name>` | `{}` | Further files handed to the service with `LoadCredential=`, for storage keys. |
| `privateInterfaces` | `[]` | Interfaces on which the firewall opens the port of `settings.server.bind`, for example `[ "tailscale0" ]`. |
| `cleanup.enable` | `true` | The offline cleanup pass on a timer. |
| `cleanup.schedule` | `*-*-* 04:00:00` | Its `OnCalendar=` expression (with up to 10 minutes of random delay). |
| `cleanup.limit` | `1000` | Most candidates of each kind one pass handles. |
| `caddy.enable` | `false` | A Caddy virtual host for `public.base_url`, and one for `*.<site domain>` when `public.site_base_url` is set. |
| `caddy.openFirewall` | `true` | Open TCP ports 80 and 443 for Caddy. |
| `caddy.extraConfig` | `""` | Added to each virtual host, for example the DNS challenge of a wildcard certificate. |
| `caddy.reverseProxyExtraConfig` | `""` | Added inside `reverse_proxy`, for example the visitor address header of view counts. |

The module also installs `etalink-admin`, which runs any `etalink-server`
subcommand as the service user with the service's configuration:
`sudo etalink-admin storage check`.

## Credentials

Each `credentials.<name>.secretFile` is read by systemd (`LoadCredential=`), so
it can be owned by root with mode `0400`; the service account never reads the
original. Before each start the unit runs `etalink-server provision
--secret-from … --if-missing` for every entry: a secret already registered is
left alone. A secret is at least 32 bytes long; generate one with
`head -c 32 /dev/urandom | base64`. Keep it out of the Nix store: the module
refuses a `secretFile` under `/nix/store`. sops-nix, agenix, and clan vars all
provide suitable paths.

A registered credential keeps its namespace, scopes, and quota. To change
them, give the entry a new secret, and revoke the old one.

To revoke a declared credential, set `revoked = true` on its entry and keep
the entry and its `secretFile`: before the next start the unit runs
`etalink-server credentials revoke --secret-from … --if-present`. Removing an
entry does not unregister it. A credential provisioned by hand is revoked by
identifier with `revokedCredentialIds`; `sudo etalink-admin credentials list`
shows the identifiers while the service is stopped. Revocation is repeatable,
and the revoked credential is refused from the restart on.

## Storage credentials

For S3 or R2 storage, hand the keys to the service with `credentialFiles` and
point the configuration at them with `source = "systemd"`:

```nix
services.etalink = {
  settings.storage = {
    type = "r2";
    account_id = "<account id>";
    bucket = "etalink";
    credentials = {
      source = "systemd";
      access_key_id_name = "r2-access-key";
      secret_access_key_name = "r2-secret-key";
    };
  };
  credentialFiles = {
    r2-access-key = "/run/secrets/r2-access-key-id";
    r2-secret-key = "/run/secrets/r2-secret-access-key";
  };
};
```

## Caddy

With `caddy.enable`, each public host proxies to `public.bind`, answers
methods other than `GET`, `HEAD`, and `OPTIONS` with `405`, and forwards the
`Host` header unchanged, as the server requires. Caddy gets the certificate for
the share host by itself. A site domain (`public.site_base_url`) needs a
wildcard certificate, which takes a DNS challenge and a Caddy build with the
DNS provider's plugin:

```nix
services.caddy.package = pkgs.caddy.withPlugins {
  plugins = [ "github.com/caddy-dns/cloudflare@<version>" ];
  hash = "<hash>";
};
services.etalink.caddy.extraConfig = ''
  tls {
    dns cloudflare {env.CLOUDFLARE_API_TOKEN}
  }
'';
```

To front the viewer with something else (Cloudflare Tunnel, `tailscale serve`,
nginx), leave `caddy.enable` off; [`DEPLOYMENT.md`](DEPLOYMENT.md) has the
requirements and recipes.

## Notes

- The private listener binds `server.bind`. A tailnet address may not exist
  yet when the unit starts; the bind then fails and the unit tries again every
  five seconds. Open its port on the tailnet interface only
  (`privateInterfaces`).
- The cleanup pass needs the data directory to itself: the cleanup unit stops
  `etalink.service`, runs the pass as the service user, and starts the
  listener again even when the pass fails.
- `restartTriggers` restarts the service when the rendered configuration
  changes.
