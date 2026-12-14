# NixOS VM test of nix/module.nix: `checks.<system>.nixos-module`.
#
# One machine runs the service with a declared credential, a `[limits]` table,
# the public viewer, a site domain, and Caddy with its internal CA (no network
# access is needed). The test publishes through the CLI and reads the links
# back through Caddy.
{ self }:
{
  name = "etalink-nixos-module";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.etalink ];

      # A synthetic secret, copied (not linked) out of the store so it is a
      # regular file, as a secret manager would provide.
      environment.etc."etalink-test/retired-token" = {
        text = "synthetic-vm-test-retired-token-0123456789abcdef";
        mode = "0600";
      };
      environment.etc."etalink-test/owner-token" = {
        text = "synthetic-vm-test-owner-token-0123456789abcdef";
        mode = "0600";
      };
      environment.systemPackages = [
        pkgs.curl
        pkgs.jq
      ];
      networking.hosts."127.0.0.1" = [ "share.test" ];

      services.etalink = {
        enable = true;
        settings = {
          public = {
            bind = "127.0.0.1:8788";
            base_url = "https://share.test";
            site_base_url = "https://sites.test";
            presentation_profiles = [ "direct-v1" ];
          };
          limits.max_files = 600;
        };
        credentials.owner = {
          namespace = "owner";
          secretFile = "/etc/etalink-test/owner-token";
        };
        credentials.retired = {
          namespace = "owner";
          scopes = [ "read_private" ];
          secretFile = "/etc/etalink-test/retired-token";
        };
        privateInterfaces = [ "eth1" ];
        caddy = {
          enable = true;
          extraConfig = "tls internal";
        };
      };
      virtualisation.memorySize = 1024;

      # The same machine after an operator marks `retired` as revoked.
      specialisation.revoked.configuration.services.etalink.credentials.retired.revoked = true;
    };

  # The plain recipe of docs/DEPLOYMENT.md, without the module: the unit files
  # from deploy/systemd, binaries under /usr/local/bin, and the configuration
  # an operator writes.
  nodes.plain =
    { pkgs, ... }:
    let
      package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
    in
    {
      users.users.etalink = {
        isSystemUser = true;
        group = "etalink";
      };
      users.groups.etalink = { };
      systemd.tmpfiles.rules = [
        "d /var/lib/etalink 0700 etalink etalink - -"
        "L+ /usr/local/bin/etalink-server - - - - ${package}/bin/etalink-server"
        "L+ /usr/local/bin/etalink - - - - ${package}/bin/etalink"
        # The unit files call systemctl where most distributions keep it.
        "L+ /usr/bin/systemctl - - - - /run/current-system/sw/bin/systemctl"
      ];
      environment.etc."etalink/config.toml".text = ''
        [server]
        data_dir = "/var/lib/etalink"
        bind = "127.0.0.1:8787"

        [public]
        bind = "127.0.0.1:8788"
        base_url = "http://127.0.0.1:8788"
      '';
      environment.systemPackages = [
        pkgs.caddy
        pkgs.cloudflared
        pkgs.curl
      ];
      virtualisation.memorySize = 1024;
    };

  testScript = ''
    import json
    from urllib.parse import urlparse

    cli = "ETALINK_TOKEN=$(cat /etc/etalink-test/owner-token) etalink --endpoint http://127.0.0.1:8787 --json"

    def capabilities():
        return json.loads(machine.succeed(f"{cli} capabilities"))

    machine.wait_for_unit("etalink.service")
    machine.wait_for_open_port(8787)
    machine.wait_for_open_port(8788)
    machine.wait_for_unit("caddy.service")
    machine.wait_for_open_port(443)

    with subtest("the firewall opens the private port on the listed interface and 443 for Caddy"):
        rules = machine.succeed("iptables -S nixos-fw")
        assert "-i eth1 -p tcp -m tcp --dport 8787 -j nixos-fw-accept" in rules, rules
        assert "--dport 443 -j nixos-fw-accept" in rules, rules
        assert "--dport 8787 -j nixos-fw-accept" not in rules.replace("-i eth1 -p tcp -m tcp --dport 8787 -j nixos-fw-accept", ""), rules

    with subtest("the declared credential and the [limits] table are in force"):
        report = capabilities()
        assert report["limits"]["maxFiles"] == 600, report["limits"]
        assert report["limits"]["maxPathBytes"] == 1024, report["limits"]
        machine.fail("ETALINK_TOKEN=wrong etalink --endpoint http://127.0.0.1:8787 --json list")

    with subtest("a sandboxed link is served through Caddy, and writes are refused there"):
        machine.succeed("mkdir -p /tmp/page && printf '<!doctype html><title>vm</title><p>hello from the vm\\n' > /tmp/page/index.html")
        published = json.loads(machine.succeed(f"{cli} publish /tmp/page --directory --public"))
        path = urlparse(published["url"]).path
        assert published["url"].startswith("https://share.test/p/"), published
        body = machine.succeed(f"curl -fsSk https://share.test{path}")
        assert "hello from the vm" in body, body
        status = machine.succeed(f"curl -sk -o /dev/null -w '%{{http_code}}' -X POST https://share.test{path}")
        assert status == "405", status

    with subtest("a direct site is served on its own host under the site domain"):
        machine.succeed("mkdir -p /tmp/site && printf '<!doctype html><title>site</title><p>hello from the site\\n' > /tmp/site/index.html")
        published = json.loads(machine.succeed(f"{cli} publish /tmp/site --directory --public --mode direct"))
        path = urlparse(published["url"]).path
        location = machine.succeed(
            f"curl -sk -o /dev/null -w '%{{redirect_url}}' -H 'Sec-Fetch-Dest: document' https://share.test{path}"
        ).strip()
        site = urlparse(location).hostname
        assert site is not None and site.endswith(".sites.test"), location
        body = machine.succeed(f"curl -fsSk --resolve {site}:443:127.0.0.1 {location}")
        assert "hello from the site" in body, body

    with subtest("provisioning is repeatable: a restart keeps the credential"):
        machine.succeed("systemctl restart etalink.service")
        machine.wait_for_open_port(8787)
        assert capabilities()["limits"]["maxFiles"] == 600
        assert len(json.loads(machine.succeed(f"{cli} list"))["artifacts"]) == 2

    with subtest("etalink-admin runs server commands as the service user"):
        machine.succeed("etalink-admin storage check")
        machine.fail("su -s /bin/sh nobody -c 'etalink-admin storage check'")

    with subtest("a credential marked revoked is refused after the switch"):
        retired = "ETALINK_TOKEN=$(cat /etc/etalink-test/retired-token) etalink --endpoint http://127.0.0.1:8787 --json"
        machine.succeed(f"{retired} list")
        machine.succeed("/run/current-system/specialisation/revoked/bin/switch-to-configuration test")
        machine.wait_for_unit("etalink.service")
        machine.wait_for_open_port(8787)
        machine.fail(f"{retired} list")
        assert len(json.loads(machine.succeed(f"{cli} list"))["artifacts"]) == 2
        machine.succeed("systemctl stop etalink.service")
        listing = json.loads(machine.succeed("etalink-admin --json credentials list"))
        revoked = [c for c in listing["credentials"] if c["revokedAt"] is not None]
        assert len(revoked) == 1 and revoked[0]["scopes"] == ["read_private"], listing
        machine.succeed("systemctl start etalink.service")
        machine.wait_for_open_port(8787)

    with subtest("the cleanup pass stops and restarts the listener"):
        machine.succeed("systemctl list-timers etalink-cleanup.timer | grep -q etalink-cleanup")
        machine.succeed("systemctl start etalink-cleanup.service")
        machine.wait_for_unit("etalink.service")
        machine.wait_for_open_port(8787)
        assert len(json.loads(machine.succeed(f"{cli} list"))["artifacts"]) == 2

    server = "runuser -u etalink -- /usr/local/bin/etalink-server --config /etc/etalink/config.toml"
    plain_cli = "ETALINK_TOKEN=$(cat /root/etalink-owner-token) /usr/local/bin/etalink --endpoint http://127.0.0.1:8787 --json"

    with subtest("the plain recipe: deploy/systemd units, provisioning to standard output"):
        plain.wait_for_unit("multi-user.target")
        plain.succeed("install -m 0644 ${../deploy/systemd}/* /run/systemd/system/ && systemctl daemon-reload")
        plain.succeed(f"{server} storage check")
        plain.succeed(
            "runuser -u etalink -- /usr/local/bin/etalink-server provision --data-dir /var/lib/etalink"
            " --namespace owner --scope upload --scope read_private --scope delete --scope publish_public"
            " > /root/etalink-owner-token"
        )
        plain.succeed("test $(wc -c < /root/etalink-owner-token) -ge 32")
        plain.succeed("systemctl start etalink.service etalink-cleanup.timer")
        plain.wait_for_open_port(8787)
        plain.wait_for_open_port(8788)
        plain.succeed("mkdir -p /tmp/page && printf '<!doctype html><title>plain</title><p>hello from plain\\n' > /tmp/page/index.html")
        published = json.loads(plain.succeed(f"{plain_cli} publish /tmp/page --directory --public"))
        assert "hello from plain" in plain.succeed(f"curl -fsS {published['url']}")
        plain.succeed("systemctl list-timers etalink-cleanup.timer | grep -q etalink-cleanup")

    with subtest("the plain cleanup unit stops the listener and starts it again"):
        plain.succeed("systemctl start etalink-cleanup.service")
        plain.wait_for_unit("etalink.service")
        plain.wait_for_open_port(8787)
        assert len(json.loads(plain.succeed(f"{plain_cli} list"))["artifacts"]) == 1

    with subtest("the documented revocation: stop, list, revoke, start"):
        plain.succeed("systemctl stop etalink.service")
        listing = json.loads(plain.succeed(f"{server} --json credentials list"))
        assert len(listing["credentials"]) == 1, listing
        credential = listing["credentials"][0]["credentialId"]
        plain.succeed(f"{server} credentials revoke --credential-id {credential}")
        plain.succeed("systemctl start etalink.service")
        plain.wait_for_open_port(8787)
        plain.fail(f"{plain_cli} list")

    with subtest("the Caddyfile and the tunnel configuration in deploy/ are valid"):
        plain.succeed("caddy validate --config ${../deploy/caddy/Caddyfile} --adapter caddyfile")
        tunnel = "cd /tmp && HOME=/tmp cloudflared tunnel --config ${../deploy/cloudflared/config.yml}"
        plain.succeed(f"{tunnel} ingress validate")
        assert "Matched rule #0" in plain.succeed(f"{tunnel} ingress rule https://share.example.com/p/x/")
        assert "Matched rule #1" in plain.succeed(f"{tunnel} ingress rule https://abc.example.page/")
        assert "Matched rule #2" in plain.succeed(f"{tunnel} ingress rule https://other.example.com/")
  '';
}
