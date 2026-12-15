{
  description = "Etalink: private upload API, public read-only links, and CLI";

  # nixpkgs stays pinned to the nixos-26.05 revision the development shell has
  # always used. Update deliberately with `nix flake update nixpkgs` and record
  # the new revision in docs/DEVELOPMENT.md.
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/13043924aaa7375ce482ebe2494338e058282925";
    crane.url = "github:ipetkov/crane";
    # RustSec advisories, read by the `audit` check. The lock pins the database,
    # so the check is reproducible and only as current as the pin: refresh it
    # with `nix flake update advisory-db`.
    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      advisory-db,
      ...
    }:
    let
      inherit (nixpkgs) lib;
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      systems = linuxSystems ++ [
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # Everything the build reads, and nothing else: `target/`, `.jj/`, and the
      # docs never enter the store. Migrations are embedded with `include_str!`,
      # so the whole `crates/` tree is kept rather than only `.rs` files.
      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./crates
        ];
      };

      # What the advisory check reads.
      lockFiles = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
        ];
      };

      # Workspace members, found on disk so a new crate needs no edit here.
      crateNames = lib.attrNames (
        lib.filterAttrs (_: type: type == "directory") (builtins.readDir ./crates)
      );

      # Workspace crates that `crate` depends on, transitively and including
      # itself, read from the crates' own manifests (dependencies,
      # dev-dependencies, build-dependencies).
      crateClosure =
        crate:
        let
          manifest = builtins.fromTOML (builtins.readFile (./crates + "/${crate}/Cargo.toml"));
          declared = lib.concatMap (table: lib.attrNames (manifest.${table} or { })) [
            "dependencies"
            "dev-dependencies"
            "build-dependencies"
          ];
          local = lib.filter (name: lib.elem name crateNames) declared;
        in
        lib.unique ([ crate ] ++ lib.concatMap crateClosure local);

      # The e2e and property-test crates are test-only. Everything else is what
      # the package is built from.
      packageCrates = lib.filter (
        crate: crate != "etalink-e2e" && crate != "etalink-props"
      ) crateNames;

      build =
        pkgs:
        let
          craneLib = crane.mkLib pkgs;
          commonArgs = {
            inherit src;
            pname = "etalink";
            version = "0.0.1";
            strictDeps = true;
            # aws-lc-sys (TLS for the S3 adapter) builds C code with CMake.
            nativeBuildInputs = [
              pkgs.cmake
              pkgs.perl
            ];
          };
          # Dependencies build once into their own derivation, so a change to
          # this workspace's crates rebuilds only those crates. It depends on
          # the manifests and Cargo.lock alone.
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          # Vendored dependencies come from the full tree once, so the
          # per-crate sources below never have to be read at evaluation time.
          cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };

          # Stub crates: manifests only, with placeholder sources.
          dummySrc = craneLib.mkDummySrc { inherit src; };
          rootFiles = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
            ];
          };
          crateFiles =
            crate:
            lib.fileset.toSource {
              root = ./.;
              fileset = ./crates + "/${crate}";
            };

          # A workspace that holds the real sources of `crates` and stubs of
          # every other member. A derivation built from it changes only when
          # one of those crates, the root manifest, or Cargo.lock changes, so
          # an edit to one crate leaves the checks of unrelated crates cached.
          srcFor =
            name: crates:
            pkgs.runCommand "etalink-src-${name}" { } ''
              mkdir -p $out/crates
              cp ${rootFiles}/Cargo.toml ${rootFiles}/Cargo.lock $out/
              ${lib.concatMapStringsSep "\n" (
                crate:
                if lib.elem crate crates then
                  "cp -r ${crateFiles crate}/crates/${crate} $out/crates/${crate}"
                else
                  "cp -r ${dummySrc}/crates/${crate} $out/crates/${crate}"
              ) crateNames}
              chmod -R u+w $out
            '';

          package = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts cargoVendorDir;
              src = srcFor "package" packageCrates;
              # Tests run as separate checks.
              doCheck = false;
              # Reported as `build.revision` by GET /v1/capabilities. Empty
              # (not reported) for a tree that is not a Git checkout.
              ETALINK_BUILD_REVISION = self.rev or self.dirtyRev or "";
              # The names from before the rename to Etalink, so a service unit
              # or a script that still calls them keeps working.
              postInstall = ''
                ln -s etalink $out/bin/artifact
                ln -s etalink-server $out/bin/artifact-server
              '';
              meta = {
                description = "Etalink server (etalink-server) and CLI (etalink)";
                homepage = "https://github.com/0xrsydn/etalink";
                license = lib.licenses.mit;
                mainProgram = "etalink";
                platforms = systems;
              };
            }
          );

          # `cargo test -p <crate>` on that crate's closure only.
          crateTests =
            crate:
            craneLib.cargoTest (
              commonArgs
              // {
                inherit cargoArtifacts cargoVendorDir;
                src = srcFor crate (crateClosure crate);
                pname = crate;
                doInstallCargoArtifacts = false;
                cargoTestExtraArgs = "-p ${crate} --no-fail-fast";
              }
              // lib.optionalAttrs (crate == "etalink-props") {
                # Keep property tests deterministic and read-only inside the Nix sandbox.
                HEGEL_DERANDOMIZE = "1";
                HEGEL_DATABASE = "disabled";
              }
            );

          # The same suite as `cargo test -p etalink-e2e`, but against the
          # binaries of `package`, so nothing is rebuilt to run it.
          e2e = craneLib.cargoTest (
            commonArgs
            // {
              inherit cargoArtifacts cargoVendorDir;
              src = srcFor "etalink-e2e" (crateClosure "etalink-e2e");
              pname = "etalink-e2e";
              doInstallCargoArtifacts = false;
              cargoTestExtraArgs = "-p etalink-e2e --no-fail-fast";
              ETALINK_SERVER_BIN = "${package}/bin/etalink-server";
              ETALINK_BIN = "${package}/bin/etalink";
              # A failed test keeps its whole server log here. The directory
              # outlives the build only under `nix build --keep-failed`.
              preCheck = ''
                export ETALINK_E2E_LOG_DIR="$NIX_BUILD_TOP/e2e-server-logs"
              '';
            }
          );
        in
        {
          inherit
            craneLib
            commonArgs
            cargoArtifacts
            package
            crateTests
            e2e
            ;
        };

      # Browser test tooling (tests/browser). Nothing here is part of the
      # package or the checks: the browser suite runs separately because it
      # needs a display-less browser and real network sockets.
      browserTools =
        pkgs:
        let
          # Published npm tarballs, pinned by the registry's SRI digests.
          duckdbWasm = pkgs.fetchurl {
            url = "https://registry.npmjs.org/@duckdb/duckdb-wasm/-/duckdb-wasm-1.32.0.tgz";
            hash = "sha512-IewXTNYEjsZCPE9weUWgtjGxUlMRo7qhX0GF6tq/KjK8bnY+RAl4cyUdYUfcdzbyb4b9ZxPC+FOsCcxgaKFWMg==";
          };
          # DuckDB-WASM 1.32.0 is DuckDB 1.4.3 (source d1dc88f950). Its `eh`
          # build has no Parquet reader built in: the signed extension is
          # loaded from a repository, which the bundle carries itself.
          parquetExtension = pkgs.fetchurl {
            url = "https://extensions.duckdb.org/v1.4.3/wasm_eh/parquet.duckdb_extension.wasm";
            sha256 = "22765c8f7dc741cda2b571a66ac7bb355295d7d69a6c37e5315b265672984f55";
          };
          apacheArrow = pkgs.fetchurl {
            url = "https://registry.npmjs.org/apache-arrow/-/apache-arrow-17.0.0.tgz";
            hash = "sha512-X0p7auzdnGuhYMVKYINdQssS4EcKec9TCXyez/qtJt32DrIMGbzqiaMiQ0X6fQlQpw8Fl0Qygcv4dfRAr5Gu9Q==";
          };
        in
        {
          # The files a data-viewer bundle ships: the single-threaded `eh`
          # build of DuckDB-WASM (module, worker, Wasm), the signed Parquet
          # extension laid out as an extension repository, and the UMD build of
          # Apache Arrow its module imports, with their licences.
          viewerRuntime = pkgs.runCommand "data-viewer-runtime-duckdb-1.32.0" { } ''
            mkdir -p $out/vendor $out/licenses $out/ext/v1.4.3/wasm_eh
            cp ${parquetExtension} $out/ext/v1.4.3/wasm_eh/parquet.duckdb_extension.wasm
            tar -xzf ${duckdbWasm}
            cp package/dist/duckdb-browser.mjs package/dist/duckdb-browser-eh.worker.js \
              package/dist/duckdb-eh.wasm $out/vendor/
            # The npm tarball has no licence file; its package.json declares
            # MIT and records the version.
            cp package/package.json $out/licenses/duckdb-wasm.package.json
            rm -rf package
            tar -xzf ${apacheArrow}
            cp package/Arrow.es2015.min.js $out/vendor/
            cp package/LICENSE.txt $out/licenses/apache-arrow.LICENSE
            cp package/NOTICE.txt $out/licenses/apache-arrow.NOTICE
          '';
          python = pkgs.python3.withPackages (ps: [ ps.playwright ]);
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          built = build pkgs;
        in
        {
          etalink = built.package;
          # The package's name before the rename.
          artifact-sharing = built.package;
          default = built.package;
        }
      );

      checks = forAllSystems (
        pkgs:
        let
          built = build pkgs;
          inherit (built) craneLib commonArgs cargoArtifacts;
        in
        {
          package = built.package;
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
            }
          );
          # Every doc comment, private items included, with broken or private
          # intra-doc links failing the build.
          doc = craneLib.cargoDoc (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoDocExtraArgs = "--workspace --no-deps --document-private-items";
              RUSTDOCFLAGS = "-D warnings";
            }
          );
          fmt = craneLib.cargoFmt { inherit (commonArgs) src pname version; };
          # Known vulnerabilities in Cargo.lock, from the pinned advisory
          # database. Nothing is compiled.
          audit = craneLib.cargoAudit {
            inherit (commonArgs) pname version;
            inherit advisory-db;
            src = lockFiles;
          };
          # Licences, wildcard requirements, and crate sources; see deny.toml.
          deny = craneLib.cargoDeny {
            inherit (commonArgs) pname version;
            # crane's stub sources drop `publish = false`, which the policy
            # relies on, so this check reads the real tree.
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./deny.toml
                ./crates
              ];
            };
          };
          # The binaries driven over loopback HTTP; see crates/etalink-e2e.
          e2e = built.e2e;
        }
        # The NixOS module in a VM (Linux with KVM only); see nix/test.nix.
        // lib.optionalAttrs pkgs.stdenv.isLinux {
          nixos-module = pkgs.testers.runNixOSTest (import ./nix/test.nix { inherit self; });
        }
        # One cached test derivation per crate: `tests-etalink-core`, ...
        // lib.listToAttrs (
          map (crate: lib.nameValuePair "tests-${crate}" (built.crateTests crate)) (
            lib.filter (crate: crate != "etalink-e2e") crateNames
          )
        )
      );

      devShells = forAllSystems (pkgs: rec {
        # `nix develop .#browser`: the default shell plus Playwright with its
        # pinned browsers, the DuckDB CLI (to write fixtures), and the pinned
        # DuckDB-WASM runtime. See tests/browser/run.sh.
        browser =
          let
            tools = browserTools pkgs;
          in
          pkgs.mkShell {
            inputsFrom = [ default ];
            packages = [
              tools.python
              pkgs.duckdb
            ];
            shellHook = default.shellHook + ''
              export PLAYWRIGHT_BROWSERS_PATH=${pkgs.playwright-driver.browsers}
              export PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=true
              export DATA_VIEWER_RUNTIME=${tools.viewerRuntime}
            '';
          };
        # `nix develop .#bench`: the default shell plus the load generator and
        # the static file server the benchmark compares against. See
        # tests/bench/run.sh.
        bench = pkgs.mkShell {
          inputsFrom = [ default ];
          packages = [
            pkgs.oha
            pkgs.caddy
            pkgs.python3
          ];
          inherit (default) shellHook;
        };
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            clippy
            rustfmt
            pkg-config
            sqlite
            cacert
            cmake
            perl
          ];

          # Cargo downloads dependencies over HTTPS. The pinned CA bundle keeps
          # that working without relying on host state.
          shellHook = ''
            export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
            export NIX_SSL_CERT_FILE="$SSL_CERT_FILE"
            echo "etalink dev shell: $(rustc --version), $(cargo --version)"
          '';
        };
      });

      # `services.etalink`; see docs/NIXOS.md.
      nixosModules = {
        etalink = import ./nix/module.nix { inherit self; };
        default = self.nixosModules.etalink;
      };

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
