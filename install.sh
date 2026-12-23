#!/bin/sh
# Cockpit Code installer (Linux, macOS, and Windows via WSL).
#
# Downloads a prebuilt release archive from GitHub Releases, verifies its
# SHA-256 against the release's SHA256SUMS (fail closed), and atomically
# installs `cockpit-code` into ~/.local/bin (no sudo required).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh -s -- --version 1.1.3
#   curl -fsSL https://raw.githubusercontent.com/FlyCockpit/cockpit-code/master/install.sh | sh -s -- --dir /usr/local/bin
#
# Environment overrides:
#   COCKPIT_CODE_VERSION        Version to install (e.g. 1.1.3 or v1.1.3; default: latest)
#   COCKPIT_CODE_INSTALL_DIR    Install directory (default: $HOME/.local/bin)
#   COCKPIT_CODE_DOWNLOAD_BASE  HTTPS base URL serving SHA256SUMS and release tarballs
#   COCKPIT_CODE_REPO           GitHub owner/repo (default: FlyCockpit/cockpit-code)
set -eu
umask 022

BIN="cockpit-code"
REPO="${COCKPIT_CODE_REPO:-FlyCockpit/cockpit-code}"
VERSION="${COCKPIT_CODE_VERSION:-}"
INSTALL_DIR="${COCKPIT_CODE_INSTALL_DIR:-}"
DOWNLOAD_BASE="${COCKPIT_CODE_DOWNLOAD_BASE:-}"

tmp=""
staged=""

cleanup() {
    if [ -n "$staged" ]; then
        rm -f "$staged"
    fi
    if [ -n "$tmp" ]; then
        rm -rf "$tmp"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

die() {
    printf 'install.sh: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Install Cockpit Code (Linux, macOS, and Windows via WSL).

Usage:
  install.sh [--version <version>] [--dir <install-dir>] [--help]

Options:
  --version <version>   Install a specific release (e.g. 1.1.3 or v1.1.3).
  --dir <install-dir>   Install directory (default: $HOME/.local/bin).
  -h, --help            Show this help message.

Environment variables:
  COCKPIT_CODE_VERSION        Same as --version.
  COCKPIT_CODE_INSTALL_DIR    Same as --dir.
  COCKPIT_CODE_DOWNLOAD_BASE  HTTPS base URL for SHA256SUMS and archives.
  COCKPIT_CODE_REPO           GitHub repository (default: FlyCockpit/cockpit-code).
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || die "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
            shift
            ;;
        --dir)
            [ $# -ge 2 ] || die "--dir requires a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --dir=*)
            INSTALL_DIR="${1#--dir=}"
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (use --help)"
            ;;
    esac
done

validate_repo() {
    case "$1" in
        */*/* | "" | /* | */ | *..* | *[!A-Za-z0-9._/-]*)
            die "invalid repository: $1"
            ;;
        */*) ;;
        *)
            die "invalid repository: $1"
            ;;
    esac
}

validate_version() {
    v="${1#v}"
    case "$v" in
        "" | *..* | -* | *- | *[!0-9A-Za-z.-]*)
            die "invalid version: $1"
            ;;
    esac
    if ! printf '%s\n' "$v" | awk '/^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$/ { ok = 1 } END { exit(ok ? 0 : 1) }'; then
        die "invalid version: $1"
    fi
    VERSION="$v"
}

validate_repo "$REPO"

if [ -z "$INSTALL_DIR" ]; then
    [ -n "${HOME:-}" ] || die "HOME is not set; pass --dir <install-dir>"
    INSTALL_DIR="$HOME/.local/bin"
fi
case "$INSTALL_DIR" in
    *"
"*)
        die "invalid install directory"
        ;;
esac
case "$INSTALL_DIR" in
    /*) ;;
    *)
        INSTALL_DIR="$PWD/$INSTALL_DIR"
        ;;
esac
while [ "$INSTALL_DIR" != "/" ] && [ "${INSTALL_DIR%/}" != "$INSTALL_DIR" ]; do
    INSTALL_DIR="${INSTALL_DIR%/}"
done

if [ -n "$DOWNLOAD_BASE" ]; then
    case "$DOWNLOAD_BASE" in
        https://*) ;;
        *)
            die "COCKPIT_CODE_DOWNLOAD_BASE must use https://"
            ;;
    esac
    case "$DOWNLOAD_BASE" in
        *[[:space:]]*)
            die "COCKPIT_CODE_DOWNLOAD_BASE must not contain whitespace"
            ;;
    esac
    DOWNLOAD_BASE="${DOWNLOAD_BASE%/}"
fi

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar >/dev/null 2>&1 || die "tar is required"
command -v awk >/dev/null 2>&1 || die "awk is required"

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print tolower($1) }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{ print tolower($1) }'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{ print tolower($NF) }'
    else
        die "a SHA-256 tool (sha256sum, shasum, or openssl) is required"
    fi
}

# Verify a SHA-256 tool is available before downloading.
if ! command -v sha256sum >/dev/null 2>&1 &&
   ! command -v shasum >/dev/null 2>&1 &&
   ! command -v openssl >/dev/null 2>&1; then
    die "a SHA-256 tool (sha256sum, shasum, or openssl) is required"
fi

os_name=$(uname -s)
arch_name=$(uname -m)

case "$os_name" in
    Linux)
        case "$arch_name" in
            x86_64 | amd64) target="x86_64-unknown-linux-musl" ;;
            aarch64 | arm64) target="aarch64-unknown-linux-musl" ;;
            *) die "unsupported Linux architecture: $arch_name" ;;
        esac
        ;;
    Darwin)
        if [ "$arch_name" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
            arch_name="arm64"
        fi
        case "$arch_name" in
            arm64 | aarch64) target="aarch64-apple-darwin" ;;
            x86_64 | amd64) target="x86_64-apple-darwin" ;;
            *) die "unsupported macOS architecture: $arch_name" ;;
        esac
        ;;
    MINGW* | MSYS* | CYGWIN*)
        die "native Windows release binaries are not published yet; install inside WSL (run 'wsl --install', then re-run this script in your WSL shell) or build from source"
        ;;
    *)
        die "unsupported operating system: $os_name (Linux and macOS are supported; on Windows, use WSL)"
        ;;
esac

if [ -z "$VERSION" ]; then
    latest_url="https://github.com/$REPO/releases/latest"
    resolved_url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' --proto '=https' --tlsv1.2 --max-time 60 "$latest_url") ||
        die "failed to resolve latest release from $latest_url (pass --version <version> to pin a release)"
    tag_prefix="https://github.com/$REPO/releases/tag/"
    case "$resolved_url" in
        "$tag_prefix"*)
            raw_tag="${resolved_url#"$tag_prefix"}"
            raw_tag="${raw_tag%%\?*}"
            raw_tag="${raw_tag%%\#*}"
            validate_version "$raw_tag"
            ;;
        *)
            die "unexpected redirect while resolving latest release: $resolved_url"
            ;;
    esac
else
    validate_version "$VERSION"
fi

if [ -z "$DOWNLOAD_BASE" ]; then
    DOWNLOAD_BASE="https://github.com/$REPO/releases/download/v$VERSION"
fi

archive_dir="$BIN-$VERSION-$target"
asset="$archive_dir.tar.gz"
member="$archive_dir/$BIN"

tmp=$(mktemp -d)
mkdir -p "$tmp/extract"

fetch() {
    curl -fsSL --proto '=https' --tlsv1.2 --max-time 300 -o "$tmp/$1" "$DOWNLOAD_BASE/$1" ||
        die "download failed: $DOWNLOAD_BASE/$1"
}

printf 'Downloading %s (v%s) for %s...\n' "$BIN" "$VERSION" "$target"
fetch SHA256SUMS
fetch "$asset"

# SHA256SUMS lines are "<64-hex>  <name>" (or "<64-hex> *<name>").
# Validate every non-empty record and fail closed on malformed, duplicate, or missing entries.
expected=$(awk -v f="$asset" '
    {
        sub(/\r$/, "")
        if ($0 ~ /^[[:space:]]*$/) next
        if (NF != 2 || length($1) != 64 || $1 !~ /^[0-9a-fA-F]+$/) {
            malformed = 1
            exit
        }
        name = $2
        if (substr(name, 1, 1) == "*") name = substr(name, 2)
        if (name == "") {
            malformed = 1
            exit
        }
        if (seen[name]++) {
            duplicate = 1
            exit
        }
        if (name == f) {
            hash = tolower($1)
            found = 1
        }
    }
    END {
        if (malformed) print "MALFORMED"
        else if (duplicate) print "DUPLICATE"
        else if (found) print hash
    }
' "$tmp/SHA256SUMS")

case "$expected" in
    MALFORMED)
        die "SHA256SUMS contains a malformed entry; refusing to install"
        ;;
    DUPLICATE)
        die "SHA256SUMS contains duplicate entries; refusing to install"
        ;;
    "" | *[!0-9a-f]*)
        die "$asset is not listed in SHA256SUMS; refusing to install"
        ;;
esac
[ "${#expected}" -eq 64 ] || die "invalid checksum for $asset in SHA256SUMS; refusing to install"

actual=$(sha256_file "$tmp/$asset")
case "$actual" in
    "" | *[!0-9a-f]*)
        die "failed to compute SHA-256 for $asset"
        ;;
esac
[ "${#actual}" -eq 64 ] || die "failed to compute SHA-256 for $asset"
[ "$expected" = "$actual" ] || die "checksum mismatch for $asset (expected $expected, got $actual)"

tar -xzf "$tmp/$asset" -C "$tmp/extract" "$member" ||
    die "failed to extract $member from $asset"

extracted="$tmp/extract/$member"
[ -f "$extracted" ] && [ ! -L "$extracted" ] && [ -s "$extracted" ] ||
    die "archive did not contain a valid $member binary"

mkdir -p -- "$INSTALL_DIR"
[ ! -d "$INSTALL_DIR/$BIN" ] || die "$INSTALL_DIR/$BIN is a directory; refusing to overwrite"
staged=$(mktemp "$INSTALL_DIR/.$BIN.XXXXXX")
cp -- "$extracted" "$staged"
chmod -- 0755 "$staged"
mv -f -- "$staged" "$INSTALL_DIR/$BIN"
staged=""

installed_version=$("$INSTALL_DIR/$BIN" --version 2>/dev/null || echo "$BIN $VERSION")
printf 'Installed %s (%s)\n' "$INSTALL_DIR/$BIN" "$installed_version"

case ":${PATH:-}:" in
    *":$INSTALL_DIR:"* | *":$INSTALL_DIR/:"*) ;;
    *)
        printf '\n%s is not on your PATH. Add it to your shell profile:\n' "$INSTALL_DIR"
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
        ;;
esac

printf '\nGet started:\n'
printf '  cockpit-code init --provider openrouter --default-model openrouter/anthropic/claude-sonnet-5.5\n'
printf '  cockpit-code doctor\n'
printf '  cockpit-code\n'
