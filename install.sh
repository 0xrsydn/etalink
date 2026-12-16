#!/bin/sh
# shellcheck shell=sh
# Etalink installer — https://github.com/0xrsydn/etalink
#
# Installs prebuilt Etalink binaries from GitHub Releases with mandatory SHA-256
# verification, or routes automatically to Nix on NixOS and native toolchains
# when requested.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh -s -- --dry-run
#   curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh -s -- --version v0.0.1 --component cli

set -eu

REPO="${ETALINK_REPO:-0xrsydn/etalink}"
GITHUB_BASE="${ETALINK_GITHUB_BASE:-https://github.com}"
VERSION="${ETALINK_VERSION:-latest}"
METHOD="${ETALINK_INSTALL_METHOD:-auto}"
COMPONENT="${ETALINK_COMPONENT:-auto}"
BIN_DIR="${ETALINK_INSTALL_DIR:-}"
DRY_RUN=0
COMPAT_LINKS=0
QUIET=0
TMP_DIR=""

# Override hooks for deterministic testing.
OVERRIDE_OS="${ETALINK_TEST_OS:-}"
OVERRIDE_ARCH="${ETALINK_TEST_ARCH:-}"
OVERRIDE_NIXOS="${ETALINK_TEST_NIXOS:-}"
OVERRIDE_MUSL="${ETALINK_TEST_MUSL:-}"

log() {
    if [ "$QUIET" -eq 0 ]; then
        printf '%s\n' "$*" >&2
    fi
}

info() {
    log "> $*"
}

warn() {
    log "! $*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

has() {
    command -v "$1" >/dev/null 2>&1
}

cleanup() {
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}

trap cleanup EXIT INT TERM

usage() {
    cat <<EOF
Etalink installer (https://github.com/${REPO})

USAGE:
    install.sh [OPTIONS]

OPTIONS:
    -v, --version <TAG>         Release tag to install (e.g. v0.0.1) [default: latest]
    -m, --method <METHOD>       Install method: auto, binary, nix, cargo [default: auto]
    -c, --component <PART>      Component: auto, cli, server, all
                                [default: all on Linux, cli on macOS]
    -b, --bin-dir <DIR>         Target bin directory
                                [default: \$XDG_BIN_HOME or \$HOME/.local/bin]
        --compat-links          Also create legacy 'artifact' / 'artifact-server' symlinks
        --dry-run               Print resolved plan without downloading or installing
    -q, --quiet                 Reduce log output
    -h, --help                  Show this help message

ENVIRONMENT:
    ETALINK_VERSION             Same as --version
    ETALINK_INSTALL_METHOD      Same as --method
    ETALINK_COMPONENT           Same as --component
    ETALINK_INSTALL_DIR         Same as --bin-dir
    GITHUB_TOKEN                Optional token for GitHub requests

NOTES:
    - Installs to user-space (~/.local/bin) by default; never invokes sudo.
    - Verifies SHA-256 against the release SHA256SUMS before extracting.
    - On NixOS, --method auto routes to 'nix profile install'.
    - macOS supports the CLI ('etalink'); the server ('etalink-server') is Linux-only.
EOF
}

parse_args() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -v|--version)
                [ "$#" -ge 2 ] || err "--version requires an argument"
                VERSION="$2"
                shift 2
                ;;
            --version=*)
                VERSION="${1#*=}"
                shift
                ;;
            -m|--method)
                [ "$#" -ge 2 ] || err "--method requires an argument"
                METHOD="$2"
                shift 2
                ;;
            --method=*)
                METHOD="${1#*=}"
                shift
                ;;
            -c|--component)
                [ "$#" -ge 2 ] || err "--component requires an argument"
                COMPONENT="$2"
                shift 2
                ;;
            --component=*)
                COMPONENT="${1#*=}"
                shift
                ;;
            -b|--bin-dir)
                [ "$#" -ge 2 ] || err "--bin-dir requires an argument"
                BIN_DIR="$2"
                shift 2
                ;;
            --bin-dir=*)
                BIN_DIR="${1#*=}"
                shift
                ;;
            --compat-links)
                COMPAT_LINKS=1
                shift
                ;;
            --dry-run)
                DRY_RUN=1
                shift
                ;;
            -q|--quiet)
                QUIET=1
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                err "unknown option: $1 (run with --help)"
                ;;
        esac
    done

    case "$METHOD" in
        auto|binary|nix|cargo) ;;
        *) err "unsupported --method '$METHOD' (expected: auto, binary, nix, cargo)" ;;
    esac

    case "$COMPONENT" in
        auto|cli|server|all) ;;
        *) err "unsupported --component '$COMPONENT' (expected: auto, cli, server, all)" ;;
    esac
}

resolve_home() {
    if [ -n "${HOME:-}" ]; then
        printf '%s' "$HOME"
    elif has id && has getent; then
        getent passwd "$(id -un)" | cut -d: -f6
    else
        err "cannot determine HOME directory; pass --bin-dir"
    fi
}

resolve_bin_dir() {
    if [ -n "$BIN_DIR" ]; then
        printf '%s' "$BIN_DIR"
    elif [ -n "${XDG_BIN_HOME:-}" ]; then
        printf '%s' "$XDG_BIN_HOME"
    else
        printf '%s/.local/bin' "$(resolve_home)"
    fi
}

detect_os() {
    if [ -n "$OVERRIDE_OS" ]; then
        printf '%s' "$OVERRIDE_OS"
        return
    fi
    raw_os="$(uname -s 2>/dev/null || printf 'unknown')"
    case "$raw_os" in
        Linux*) printf 'linux' ;;
        Darwin*) printf 'darwin' ;;
        MINGW*|MSYS*|CYGWIN*)
            err "Windows is not supported directly; use WSL2 or Docker (https://github.com/${REPO}#self-hosting)"
            ;;
        *)
            err "unsupported operating system: $raw_os"
            ;;
    esac
}

detect_arch() {
    if [ -n "$OVERRIDE_ARCH" ]; then
        printf '%s' "$OVERRIDE_ARCH"
        return
    fi
    raw_arch="$(uname -m 2>/dev/null || printf 'unknown')"
    case "$raw_arch" in
        x86_64|amd64)
            # Detect Apple Silicon running under Rosetta 2.
            if [ "$OS" = "darwin" ] && has sysctl; then
                rosetta="$(sysctl -n sysctl.proc_translated 2>/dev/null || printf '0')"
                if [ "$rosetta" = "1" ]; then
                    printf 'aarch64'
                    return
                fi
            fi
            printf 'x86_64'
            ;;
        aarch64|arm64)
            printf 'aarch64'
            ;;
        *)
            err "unsupported CPU architecture: $raw_arch (supported: x86_64, aarch64)"
            ;;
    esac
}

is_nixos() {
    if [ -n "$OVERRIDE_NIXOS" ]; then
        [ "$OVERRIDE_NIXOS" = "1" ]
        return
    fi
    [ "$OS" = "linux" ] && [ -f /etc/NIXOS ]
}

is_musl() {
    if [ -n "$OVERRIDE_MUSL" ]; then
        [ "$OVERRIDE_MUSL" = "1" ]
        return
    fi
    if [ "$OS" != "linux" ]; then
        return 1
    fi
    if [ -f /etc/alpine-release ]; then
        return 0
    fi
    if has ldd && ldd --version 2>&1 | grep -qi musl; then
        return 0
    fi
    return 1
}

curl_is_snap() {
    curl_path="$(command -v curl 2>/dev/null || true)"
    case "$curl_path" in
        /snap/*) return 0 ;;
        *) return 1 ;;
    esac
}

download_file() {
    url="$1"
    dest="$2"
    if has curl && ! curl_is_snap; then
        if [ -n "${GITHUB_TOKEN:-}" ]; then
            curl --proto '=https' --tlsv1.2 -fsSL \
                -H "Authorization: Bearer ${GITHUB_TOKEN}" \
                -o "$dest" "$url"
        else
            curl --proto '=https' --tlsv1.2 -fsSL -o "$dest" "$url"
        fi
    elif has wget; then
        if [ -n "${GITHUB_TOKEN:-}" ]; then
            wget --https-only --secure-protocol=TLSv1_2 -q \
                --header="Authorization: Bearer ${GITHUB_TOKEN}" \
                -O "$dest" "$url"
        else
            wget --https-only --secure-protocol=TLSv1_2 -q -O "$dest" "$url"
        fi
    else
        err "need 'curl' or 'wget' to download releases"
    fi
}

resolve_latest_version() {
    # Follow the web redirect on /releases/latest to avoid GitHub API rate limits.
    latest_url="${GITHUB_BASE}/${REPO}/releases/latest"
    if has curl && ! curl_is_snap; then
        effective="$(curl --proto '=https' --tlsv1.2 -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url")" ||
            err "failed to resolve latest release from ${latest_url}"
    elif has wget; then
        effective="$(wget --https-only --secure-protocol=TLSv1_2 --spider -S "$latest_url" 2>&1 |
            awk '/^[[:space:]]*[Ll]ocation:/ { loc=$2 } END { gsub(/\r/, "", loc); print loc }')" ||
            err "failed to resolve latest release from ${latest_url}"
    else
        err "need 'curl' or 'wget' to resolve latest release"
    fi

    tag="${effective##*/}"
    case "$tag" in
        v[0-9]*)
            printf '%s' "$tag"
            ;;
        *)
            err "could not determine latest release tag from '${effective}'; pass --version v0.0.1"
            ;;
    esac
}

verify_sha256() {
    archive_path="$1"
    archive_name="$2"
    sums_path="$3"

    expected="$(awk -v name="$archive_name" '
        $2 == name || $2 == ("*" name) || $2 == ("./" name) { print $1; exit }
    ' "$sums_path")"

    if [ -z "$expected" ]; then
        err "no checksum entry for '${archive_name}' in SHA256SUMS (refusing unverified binary)"
    fi

    if has sha256sum; then
        actual="$(sha256sum "$archive_path" | awk '{ print $1 }')"
    elif has shasum; then
        actual="$(shasum -a 256 "$archive_path" | awk '{ print $1 }')"
    elif has openssl; then
        actual="$(openssl dgst -sha256 "$archive_path" | awk '{ print $NF }')"
    else
        err "no SHA-256 tool found (need sha256sum, shasum, or openssl)"
    fi

    if [ "$actual" != "$expected" ]; then
        err "SHA-256 mismatch for ${archive_name}: expected ${expected}, got ${actual}"
    fi
    info "verified SHA-256 (${archive_name})"
}

install_via_nix() {
    has nix || err "'nix' not found in PATH"
    if [ "$VERSION" = "latest" ]; then
        ref="github:${REPO}"
    else
        ref="github:${REPO}/${VERSION}"
    fi

    info "installing Etalink via Nix (${ref})"
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] nix profile install %s\n' "$ref"
        return 0
    fi
    nix profile install "$ref"
    info "installed via Nix. For declarative NixOS servers, see https://github.com/${REPO}/blob/main/docs/NIXOS.md"
}

install_via_cargo() {
    has cargo || err "'cargo' not found in PATH (install Rust 1.94+ via https://rustup.rs)"
    repo_url="${GITHUB_BASE}/${REPO}.git"

    if [ "$VERSION" = "latest" ]; then
        ref_flag=""
        ref_val=""
    else
        ref_flag="--tag"
        ref_val="$VERSION"
    fi

    run_cargo_pkg() {
        pkg="$1"
        if [ "$DRY_RUN" -eq 1 ]; then
            if [ -n "$ref_flag" ]; then
                printf '[dry-run] cargo install --locked --git %s %s %s %s\n' "$repo_url" "$ref_flag" "$ref_val" "$pkg"
            else
                printf '[dry-run] cargo install --locked --git %s %s\n' "$repo_url" "$pkg"
            fi
            return 0
        fi
        if [ -n "$ref_flag" ]; then
            cargo install --locked --git "$repo_url" "$ref_flag" "$ref_val" "$pkg"
        else
            cargo install --locked --git "$repo_url" "$pkg"
        fi
    }

    info "building from source via Cargo (${COMPONENT})"
    case "$COMPONENT" in
        cli)
            run_cargo_pkg etalink-cli
            ;;
        server)
            run_cargo_pkg etalink-server
            ;;
        all)
            run_cargo_pkg etalink-cli
            run_cargo_pkg etalink-server
            ;;
    esac
}

install_binary_file() {
    src="$1"
    name="$2"
    dest_dir="$3"
    dest="${dest_dir}/${name}"
    tmp_dest="${dest_dir}/.${name}.tmp.$$"

    cp "$src" "$tmp_dest"
    chmod 0755 "$tmp_dest"
    mv -f "$tmp_dest" "$dest"
    info "installed ${dest}"
}

install_via_binary() {
    has tar || err "'tar' is required to unpack release archives"

    case "${OS}-${ARCH}" in
        linux-x86_64) target="x86_64-unknown-linux-gnu" ;;
        linux-aarch64) target="aarch64-unknown-linux-gnu" ;;
        darwin-aarch64) target="aarch64-apple-darwin" ;;
        darwin-x86_64) target="x86_64-apple-darwin" ;;
        *) err "no prebuilt binary target for ${OS}/${ARCH}" ;;
    esac

    if [ "$VERSION" = "latest" ]; then
        if [ "$DRY_RUN" -eq 1 ]; then
            tag="<latest>"
        else
            tag="$(resolve_latest_version)"
        fi
    else
        case "$VERSION" in
            v*) tag="$VERSION" ;;
            *) tag="v${VERSION}" ;;
        esac
    fi

    archive_name="etalink-${tag}-${target}.tar.gz"
    base_dl="${GITHUB_BASE}/${REPO}/releases/download/${tag}"
    archive_url="${base_dl}/${archive_name}"
    sums_url="${base_dl}/SHA256SUMS"
    dest_dir="$(resolve_bin_dir)"

    info "target: ${target} (${COMPONENT}) -> ${dest_dir}"
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] download %s\n' "$archive_url"
        printf '[dry-run] verify   %s\n' "$sums_url"
        printf '[dry-run] install  (%s) -> %s\n' "$COMPONENT" "$dest_dir"
        return 0
    fi

    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/etalink-install.XXXXXX")"
    archive_path="${TMP_DIR}/${archive_name}"
    sums_path="${TMP_DIR}/SHA256SUMS"

    info "downloading ${archive_url}"
    if ! download_file "$archive_url" "$archive_path"; then
        warn "prebuilt archive not found for ${target} at ${tag}."
        if has nix; then
            warn "tip: install with Nix: nix profile install github:${REPO}/${tag}"
        elif has cargo; then
            warn "tip: build from source: sh install.sh --method cargo --version ${tag}"
        fi
        err "failed to download ${archive_url}"
    fi

    download_file "$sums_url" "$sums_path" ||
        err "failed to download ${sums_url} (refusing to install without checksums)"

    verify_sha256 "$archive_path" "$archive_name" "$sums_path"

    extract_dir="${TMP_DIR}/extract"
    mkdir -p "$extract_dir" "$dest_dir"
    tar -xzf "$archive_path" -C "$extract_dir"

    install_one() {
        bin_name="$1"
        legacy_name="$2"
        found="$(find "$extract_dir" -maxdepth 3 -type f -name "$bin_name" | head -n 1)"
        [ -n "$found" ] || err "expected binary '${bin_name}' not found inside ${archive_name}"
        install_binary_file "$found" "$bin_name" "$dest_dir"
        if [ "$COMPAT_LINKS" -eq 1 ]; then
            ln -sf "$bin_name" "${dest_dir}/${legacy_name}"
            info "linked ${dest_dir}/${legacy_name} -> ${bin_name}"
        fi
    }

    case "$COMPONENT" in
        cli)
            install_one etalink artifact
            ;;
        server)
            install_one etalink-server artifact-server
            ;;
        all)
            install_one etalink artifact
            install_one etalink-server artifact-server
            ;;
    esac

    case ":${PATH:-}:" in
        *":${dest_dir}:"*) ;;
        *)
            warn "${dest_dir} is not on your PATH."
            warn "Add this line to your shell profile (~/.zshrc or ~/.bashrc):"
            # shellcheck disable=SC2016
            printf '  export PATH="%s:$PATH"\n' "$dest_dir" >&2
            ;;
    esac

    if [ "$COMPONENT" = "cli" ] || [ "$COMPONENT" = "all" ]; then
        info "done! Run 'etalink --version' or 'etalink setup --help' to configure agent skills."
    else
        info "done! Run 'etalink-server --help' or 'etalink-server init' to configure the server."
    fi
}

main() {
    parse_args "$@"

    OS="$(detect_os)"
    ARCH="$(detect_arch)"

    if [ "$COMPONENT" = "auto" ]; then
        if [ "$OS" = "darwin" ]; then
            COMPONENT="cli"
        else
            COMPONENT="all"
        fi
    fi

    if [ "$OS" = "darwin" ] && [ "$COMPONENT" != "cli" ]; then
        err "etalink-server runs on Linux only; on macOS pass --component cli (or run the server via Docker: https://github.com/${REPO}#self-hosting)"
    fi

    if [ "$METHOD" = "auto" ]; then
        if is_nixos; then
            if has nix; then
                info "detected NixOS — routing to Nix (pass --method binary to override)"
                METHOD="nix"
            else
                err "detected NixOS without 'nix' in PATH; pass --method binary or install via flake"
            fi
        elif is_musl; then
            if has cargo; then
                info "detected musl Linux — prebuilt binaries target glibc; routing to cargo"
                METHOD="cargo"
            else
                err "detected musl Linux (prebuilt binaries target glibc); install via Docker or Rust 1.94+ (--method cargo)"
            fi
        else
            METHOD="binary"
        fi
    fi

    case "$METHOD" in
        binary) install_via_binary ;;
        nix) install_via_nix ;;
        cargo) install_via_cargo ;;
    esac
}

main "$@"
