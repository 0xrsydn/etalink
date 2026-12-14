# NixOS module for Etalink: the server, declared credentials, the offline
# cleanup timer, and optionally a Caddy front for the public viewer.
# See docs/NIXOS.md.
#
# The flake exports it as `nixosModules.etalink` (and `nixosModules.default`),
# with `self` bound so that `services.etalink.package` defaults to this flake's
# package.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.etalink;
  toml = pkgs.formats.toml { };
  configFile = toml.generate "etalink-config.toml" cfg.settings;
  server = lib.getExe' cfg.package "etalink-server";
  dataDir = cfg.settings.server.data_dir;
  public = cfg.settings.public or null;

  # The port of a `host:port` or `[v6]:port` address.
  portOf = address: lib.toInt (lib.last (lib.splitString ":" address));

  # `https://host[:port][/]` -> `host[:port]`.
  authorityOf =
    url: lib.head (lib.splitString "/" (lib.removePrefix "https://" (lib.removePrefix "http://" url)));

  scopes = [
    "upload"
    "read_private"
    "delete"
    "publish_public"
  ];

  credentialType = lib.types.submodule {
    options = {
      namespace = lib.mkOption {
        type = lib.types.strMatching "[a-z0-9][a-z0-9_-]{0,62}";
        example = "owner";
        description = "Namespace the credential acts in. Its artifacts are invisible to other namespaces.";
      };
      scopes = lib.mkOption {
        type = lib.types.nonEmptyListOf (lib.types.enum scopes);
        default = scopes;
        description = "Scopes the credential holds.";
      };
      secretFile = lib.mkOption {
        type = lib.types.str;
        example = "/run/secrets/etalink-owner-token";
        description = ''
          File that holds the bearer secret, outside the Nix store. systemd
          passes it to the service with `LoadCredential=`, so the service user
          needs no access to it. The same secret goes to the client as
          `ETALINK_TOKEN` or `--token-file`.
        '';
      };
      maxTotalBytes = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = "Byte quota for the credential's pending and committed content. `null` is no quota.";
      };
      revoked = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Revoke this credential before the next start instead of registering
          it. Keep the entry, and its `secretFile`, for as long as the data
          directory may still hold the credential: removing an entry does not
          unregister it.
        '';
      };
    };
  };

  # Before every start: revoke what is marked revoked, then register the
  # rest. Both steps change nothing when they have already been done, so the
  # script is safe to repeat. A registered credential keeps its namespace,
  # scopes, and quota; changing them needs a new secret (see docs/NIXOS.md).
  revoke =
    flags:
    lib.escapeShellArgs (
      [
        server
        "--config"
        configFile
        "credentials"
        "revoke"
        "--data-dir"
        dataDir
        "--if-present"
      ]
      ++ flags
    );
  register =
    credential:
    lib.escapeShellArgs (
      [
        server
        "--config"
        configFile
        "provision"
        "--data-dir"
        dataDir
        "--namespace"
        credential.namespace
      ]
      ++ lib.concatMap (scope: [
        "--scope"
        scope
      ]) credential.scopes
      ++ lib.optionals (credential.maxTotalBytes != null) [
        "--max-total-bytes"
        (toString credential.maxTotalBytes)
      ]
      ++ [ "--if-missing" ]
    );
  prepareCredentials = pkgs.writeShellScript "etalink-credentials" (
    ''
      set -euo pipefail
    ''
    + lib.concatMapStrings (
      id:
      revoke [
        "--credential-id"
        id
      ]
      + "\n"
    ) cfg.revokedCredentialIds
    + lib.concatStrings (
      lib.mapAttrsToList (
        name: credential:
        (if credential.revoked then revoke [ ] else register credential)
        + " --secret-from \"$CREDENTIALS_DIRECTORY/token-${name}\"\n"
      ) cfg.credentials
    )
  );

  hardening = {
    User = cfg.user;
    Group = cfg.group;
    NoNewPrivileges = true;
    PrivateDevices = true;
    PrivateTmp = true;
    ProtectClock = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectHostname = true;
    ProtectKernelLogs = true;
    ProtectKernelModules = true;
    ProtectKernelTunables = true;
    ProtectProc = "invisible";
    ProtectSystem = "strict";
    ReadWritePaths = [ dataDir ];
    RestrictAddressFamilies = [
      "AF_INET"
      "AF_INET6"
      "AF_UNIX"
    ];
    RestrictNamespaces = true;
    RestrictRealtime = true;
    RestrictSUIDSGID = true;
    LockPersonality = true;
    MemoryDenyWriteExecute = true;
    SystemCallArchitectures = "native";
    CapabilityBoundingSet = "";
    UMask = "0077";
  };

  loadCredentials =
    lib.mapAttrsToList (name: credential: "token-${name}:${credential.secretFile}") cfg.credentials
    ++ lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentialFiles;

  # Runs any `etalink-server` subcommand as the service user, with the
  # service's configuration: `sudo etalink-admin storage check`.
  admin = pkgs.writeShellApplication {
    name = "etalink-admin";
    text = ''
      if [ "$(id -u)" != 0 ]; then
        echo "etalink-admin must run as root" >&2
        exit 1
      fi
      exec ${pkgs.util-linux}/bin/runuser -u ${cfg.user} -- ${server} --config ${configFile} "$@"
    '';
  };

  caddyProxy = ''
    # Etalink answers only GET, HEAD, and OPTIONS on public hosts.
    @write not method GET HEAD OPTIONS
    respond @write 405
    reverse_proxy ${if public == null then "" else public.bind} {
      ${cfg.caddy.reverseProxyExtraConfig}
    }
    ${cfg.caddy.extraConfig}
  '';
in
{
  options.services.etalink = {
    enable = lib.mkEnableOption "the Etalink server: a private upload API and a public read-only viewer";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "etalink.packages.\${system}.default";
      description = "The package that provides `etalink-server` and `etalink`.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "etalink";
      description = "Service account. Created when it is the default.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "etalink";
      description = "Group of the service account. Created when it is the default.";
    };

    settings = lib.mkOption {
      type = lib.types.submodule {
        freeformType = toml.type;
        options.server = lib.mkOption {
          type = lib.types.submodule {
            freeformType = toml.type;
            options = {
              data_dir = lib.mkOption {
                type = lib.types.str;
                default = "/var/lib/etalink";
                description = "Directory of `metadata.sqlite` and, for filesystem storage, `objects/`.";
              };
              bind = lib.mkOption {
                type = lib.types.str;
                default = "127.0.0.1:8787";
                description = "Private API address: loopback or a literal tailnet address.";
              };
            };
          };
          default = { };
          description = "The `[server]` table.";
        };
      };
      default = { };
      example = lib.literalExpression ''
        {
          server.bind = "100.64.0.10:8787";
          public = {
            bind = "127.0.0.1:8788";
            base_url = "https://share.example.com";
            site_base_url = "https://example.page";
            presentation_profiles = [ "direct-v1" ];
            link_preview.site_name = "Example";
          };
          limits.max_file_bytes = 4294967296;
        }
      '';
      description = ''
        The configuration file, as Nix values: every table and key of
        docs/CONFIGURATION.md. The file is rendered to the Nix store, so it
        must not hold a secret; storage credentials come from
        `credentialFiles` with `source = "systemd"`.
      '';
    };

    credentials = lib.mkOption {
      type = lib.types.attrsOf credentialType;
      default = { };
      example = lib.literalExpression ''
        {
          laptop = {
            namespace = "owner";
            secretFile = "/run/secrets/etalink-laptop-token";
          };
        }
      '';
      description = ''
        Publisher credentials to register at every start. The attribute name
        labels the credential; it is not stored.
      '';
    };

    revokedCredentialIds = lib.mkOption {
      type = lib.types.listOf (lib.types.strMatching "cred_[0-9a-f]{32}");
      default = [ ];
      example = [ "cred_0123456789abcdef0123456789abcdef" ];
      description = ''
        Credentials to revoke before every start, by identifier
        (`sudo etalink-admin credentials list` shows them). For credentials
        provisioned by hand; a declared one is revoked with its `revoked`
        option.
      '';
    };

    credentialFiles = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = lib.literalExpression ''
        {
          r2-access-key = "/run/secrets/r2-access-key-id";
          r2-secret-key = "/run/secrets/r2-secret-access-key";
        }
      '';
      description = ''
        Further files for `LoadCredential=`, by name. Point
        `[storage.credentials]` at them with `source = "systemd"` and the
        `*_name` keys.
      '';
    };

    privateInterfaces = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "tailscale0" ];
      description = ''
        Network interfaces on which the firewall opens the port of
        `settings.server.bind`, for clients that reach the private API over
        them. Never list an interface that faces the internet.
      '';
    };

    cleanup = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Run the offline cleanup pass on a timer. It stops the listener for
          the pass and starts it again.
        '';
      };
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "*-*-* 04:00:00";
        description = "systemd `OnCalendar=` expression of the pass.";
      };
      limit = lib.mkOption {
        type = lib.types.ints.positive;
        default = 1000;
        description = "Most items one pass removes.";
      };
    };

    caddy = {
      enable = lib.mkEnableOption ''
        a Caddy virtual host for `public.base_url`, and one for
        `*.<site domain>` when `public.site_base_url` is set
      '';
      openFirewall = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Open TCP ports 80 and 443 for Caddy.";
      };
      extraConfig = lib.mkOption {
        type = lib.types.lines;
        default = "";
        example = ''
          tls {
            dns cloudflare {env.CLOUDFLARE_API_TOKEN}
          }
        '';
        description = ''
          Added to each virtual host. A site domain needs a wildcard
          certificate, which takes a DNS challenge configured here.
        '';
      };
      reverseProxyExtraConfig = lib.mkOption {
        type = lib.types.lines;
        default = "";
        example = "header_up Artifact-Client-IP {http.request.header.CF-Connecting-IP}";
        description = "Added inside the `reverse_proxy` block, for example the client address header of view counts.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.all (credential: !lib.hasPrefix builtins.storeDir credential.secretFile) (
          lib.attrValues cfg.credentials
        );
        message = "services.etalink.credentials: a secretFile must not be in the Nix store, which every user can read.";
      }
      {
        assertion = lib.all (name: builtins.match "[A-Za-z0-9_-]+" name != null) (
          lib.attrNames cfg.credentials ++ lib.attrNames cfg.credentialFiles
        );
        message = "services.etalink: credential names may hold only letters, digits, `_`, and `-`.";
      }
      {
        assertion = !cfg.caddy.enable || public != null;
        message = "services.etalink.caddy needs services.etalink.settings.public (bind and base_url).";
      }
    ];

    users.users = lib.mkIf (cfg.user == "etalink") {
      etalink = {
        isSystemUser = true;
        inherit (cfg) group;
        home = dataDir;
        description = "Etalink service account";
      };
    };
    users.groups = lib.mkIf (cfg.group == "etalink") { etalink = { }; };

    systemd.tmpfiles.rules = [ "d ${dataDir} 0700 ${cfg.user} ${cfg.group} - -" ];

    # The default lookup path, so `etalink-server` subcommands find it too.
    environment.etc."etalink/config.toml".source = configFile;
    environment.systemPackages = [
      cfg.package
      admin
    ];

    systemd.services.etalink = {
      description = "Etalink: private upload API and public viewer";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      restartTriggers = [ configFile ];
      environment.RUST_LOG = lib.mkDefault "info";
      serviceConfig = hardening // {
        Type = "simple";
        LoadCredential = loadCredentials;
        ExecStartPre =
          lib.optional (cfg.credentials != { } || cfg.revokedCredentialIds != [ ])
            "${prepareCredentials}";
        ExecStart = "${server} --config ${configFile}";
        # A tailnet address may not exist yet when the unit starts; binding
        # it fails and the unit tries again.
        Restart = "on-failure";
        RestartSec = "5s";
      };
    };

    # The pass needs the data directory to itself, so it stops the listener
    # (`+` runs those two commands with full privileges) and starts it again
    # even when the pass fails.
    systemd.services.etalink-cleanup = lib.mkIf cfg.cleanup.enable {
      description = "Etalink offline cleanup pass";
      serviceConfig = hardening // {
        Type = "oneshot";
        LoadCredential = loadCredentials;
        ExecStartPre = "+${pkgs.systemd}/bin/systemctl stop etalink.service";
        ExecStart = "${server} --config ${configFile} cleanup --limit ${toString cfg.cleanup.limit}";
        ExecStopPost = "+${pkgs.systemd}/bin/systemctl start --no-block etalink.service";
      };
    };

    systemd.timers.etalink-cleanup = lib.mkIf cfg.cleanup.enable {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.cleanup.schedule;
        Persistent = true;
        RandomizedDelaySec = "10m";
      };
    };

    networking.firewall = {
      interfaces = lib.genAttrs cfg.privateInterfaces (_: {
        allowedTCPPorts = [ (portOf cfg.settings.server.bind) ];
      });
      allowedTCPPorts = lib.mkIf (cfg.caddy.enable && cfg.caddy.openFirewall) [
        80
        443
      ];
    };

    services.caddy = lib.mkIf cfg.caddy.enable {
      enable = true;
      virtualHosts = {
        ${authorityOf public.base_url}.extraConfig = caddyProxy;
      }
      // lib.optionalAttrs ((public.site_base_url or null) != null) {
        "*.${authorityOf public.site_base_url}".extraConfig = caddyProxy;
      };
    };
  };
}
