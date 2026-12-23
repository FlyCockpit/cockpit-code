#!/bin/sh
# Hermetic tests for ../install.sh using a stub curl in PATH (no network).
set -eu

REPO_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
INSTALLER="$REPO_ROOT/install.sh"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Syntax checks.
sh -n "$INSTALLER"
if command -v dash >/dev/null 2>&1; then
    dash -n "$INSTALLER"
fi

# Detect current host target so the test mirrors what install.sh selects.
case "$(uname -s)" in
    Linux)
        case "$(uname -m)" in
            x86_64 | amd64) TARGET="x86_64-unknown-linux-musl" ;;
            aarch64 | arm64) TARGET="aarch64-unknown-linux-musl" ;;
            *) echo "skip: unsupported host arch" >&2; exit 0 ;;
        esac
        ;;
    Darwin)
        arch_name=$(uname -m)
        if [ "$arch_name" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
            arch_name="arm64"
        fi
        case "$arch_name" in
            arm64 | aarch64) TARGET="aarch64-apple-darwin" ;;
            x86_64 | amd64) TARGET="x86_64-apple-darwin" ;;
            *) echo "skip: unsupported host arch" >&2; exit 0 ;;
        esac
        ;;
    *) echo "skip: unsupported host os" >&2; exit 0 ;;
esac

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print tolower($1) }'
    else
        shasum -a 256 "$1" | awk '{ print tolower($1) }'
    fi
}

make_release() {
    ver="$1"
    dir="$2"
    mode="${3:-ok}"
    mkdir -p "$dir"
    pkg="cockpit-code-$ver-$TARGET"
    stage="$tmp/stage-$ver-$mode"
    rm -rf "$stage"
    mkdir -p "$stage/$pkg"
    if [ "$mode" = "symlink" ]; then
        printf '#!/bin/sh\necho real\n' > "$stage/$pkg/real-bin"
        ln -s real-bin "$stage/$pkg/cockpit-code"
    else
        cat > "$stage/$pkg/cockpit-code" <<EOF
#!/bin/sh
if [ "\${1:-}" = "--version" ]; then
    echo "cockpit-code $ver"
else
    echo "ran cockpit-code $ver"
fi
EOF
        chmod 0755 "$stage/$pkg/cockpit-code"
    fi
    tar -C "$stage" -czf "$dir/$pkg.tar.gz" "$pkg"
    sum=$(sha256_of "$dir/$pkg.tar.gz")
    case "$mode" in
        ok | symlink)
            printf '%s  %s.tar.gz\n' "$sum" "$pkg" > "$dir/SHA256SUMS"
            ;;
        mismatch)
            printf '0000000000000000000000000000000000000000000000000000000000000000  %s.tar.gz\n' "$pkg" > "$dir/SHA256SUMS"
            ;;
        missing)
            printf '%s  other-file.tar.gz\n' "$sum" > "$dir/SHA256SUMS"
            ;;
        duplicate)
            printf '%s  %s.tar.gz\n%s  %s.tar.gz\n' "$sum" "$pkg" "$sum" "$pkg" > "$dir/SHA256SUMS"
            ;;
        malformed)
            printf '%s  %s.tar.gz\n%s  %s.tar.gz extra\n' "$sum" "$pkg" "$sum" "$pkg" > "$dir/SHA256SUMS"
            ;;
    esac
}

# Build stub curl + optional uname wrapper dir.
STUB_BIN="$tmp/stub-bin"
mkdir -p "$STUB_BIN"
cat > "$STUB_BIN/curl" <<'EOF'
#!/bin/sh
set -eu
out=""
write_out=""
url=""
proto_ok=0
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -w) write_out="$2"; shift 2 ;;
        --proto)
            [ "$2" = "=https" ] && proto_ok=1
            shift 2
            ;;
        --max-time) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
[ "$proto_ok" -eq 1 ] || { echo "stub curl: missing --proto =https" >&2; exit 22; }
case "$url" in
    https://github.com/*/releases/latest)
        if [ -n "$write_out" ]; then
            printf '%s' "${STUB_REDIRECT_URL}"
        fi
        exit 0
        ;;
    https://*)
        fname="${url##*/}"
        src="${STUB_RELEASE_DIR}/${fname}"
        [ -f "$src" ] || { echo "stub curl: 404 $fname" >&2; exit 22; }
        cp "$src" "$out"
        exit 0
        ;;
    *)
        echo "stub curl: non-https url $url" >&2
        exit 22
        ;;
esac
EOF
chmod 0755 "$STUB_BIN/curl"

assert_fail() {
    desc="$1"
    shift
    if "$@" >"$tmp/out" 2>"$tmp/err"; then
        echo "FAIL: expected failure for: $desc" >&2
        cat "$tmp/out" "$tmp/err" >&2
        exit 1
    fi
    echo "PASS (expected fail): $desc"
}

assert_pass() {
    desc="$1"
    shift
    if ! "$@" >"$tmp/out" 2>"$tmp/err"; then
        echo "FAIL: unexpected failure for: $desc" >&2
        cat "$tmp/out" "$tmp/err" >&2
        exit 1
    fi
    echo "PASS: $desc"
}

# 1. --help exits 0
assert_pass "--help" sh "$INSTALLER" --help

# 2. Unknown option fails
assert_fail "unknown option" sh "$INSTALLER" --bogus

# 3. Happy path: latest redirect + checksum verification + install into dir with spaces
REL_OK="$tmp/rel-ok"
make_release "1.1.3" "$REL_OK" ok
DEST1="$tmp/install dir/bin"
assert_pass "latest redirect install" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_REDIRECT_URL="https://github.com/FlyCockpit/cockpit-code/releases/tag/v1.1.3" \
    STUB_RELEASE_DIR="$REL_OK" \
    sh "$INSTALLER" --dir "$DEST1"
[ "$("$DEST1/cockpit-code" --version)" = "cockpit-code 1.1.3" ]
grep -q "is not on your PATH" "$tmp/out"

# 4. Upgrade atomically replaces existing binary + explicit --version with leading v
REL_UP="$tmp/rel-up"
make_release "1.2.0" "$REL_UP" ok
assert_pass "upgrade with --version v1.2.0" env \
    PATH="$STUB_BIN:$PATH:$DEST1" \
    STUB_RELEASE_DIR="$REL_UP" \
    sh "$INSTALLER" --version v1.2.0 --dir "$DEST1"
[ "$("$DEST1/cockpit-code" --version)" = "cockpit-code 1.2.0" ]
if grep -q "is not on your PATH" "$tmp/out"; then
    echo "FAIL: should not print PATH warning when dir is in PATH" >&2
    exit 1
fi

# 5. Checksum mismatch fails closed and preserves existing binary
REL_BAD="$tmp/rel-bad"
make_release "1.3.0" "$REL_BAD" mismatch
assert_fail "checksum mismatch" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_BAD" \
    sh "$INSTALLER" --version 1.3.0 --dir "$DEST1"
[ "$("$DEST1/cockpit-code" --version)" = "cockpit-code 1.2.0" ]

# 6. Missing entry in SHA256SUMS fails closed
REL_MISS="$tmp/rel-miss"
make_release "1.3.1" "$REL_MISS" missing
assert_fail "missing checksum entry" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_MISS" \
    sh "$INSTALLER" --version 1.3.1 --dir "$DEST1"

# 7. Duplicate and malformed entries in SHA256SUMS fail closed
REL_DUP="$tmp/rel-dup"
make_release "1.3.2" "$REL_DUP" duplicate
assert_fail "duplicate checksum entry" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_DUP" \
    sh "$INSTALLER" --version 1.3.2 --dir "$DEST1"

REL_MAL="$tmp/rel-mal"
make_release "1.3.4" "$REL_MAL" malformed
assert_fail "malformed checksum record alongside valid entry" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_MAL" \
    sh "$INSTALLER" --version 1.3.4 --dir "$DEST1"

# 7b. Directory destination (and symlink to directory) rejected with no leftover staged files
DIR_DEST="$tmp/dir-dest"
mkdir -p "$DIR_DEST/cockpit-code"
assert_fail "directory at target binary path" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_OK" \
    sh "$INSTALLER" --version 1.1.3 --dir "$DIR_DEST"
[ -z "$(find "$DIR_DEST" -maxdepth 2 -name '.cockpit-code.*')" ]

SYM_DIR_DEST="$tmp/sym-dir-dest"
REAL_SUBDIR="$tmp/real-subdir"
mkdir -p "$SYM_DIR_DEST" "$REAL_SUBDIR"
ln -s "$REAL_SUBDIR" "$SYM_DIR_DEST/cockpit-code"
assert_fail "symlink-to-directory at target binary path" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_OK" \
    sh "$INSTALLER" --version 1.1.3 --dir "$SYM_DIR_DEST"
[ -z "$(find "$SYM_DIR_DEST" "$REAL_SUBDIR" -maxdepth 2 -name '.cockpit-code.*')" ]

# 7c. Relative install directory starting with a hyphen succeeds safely
HYPHEN_ROOT="$tmp/hyphen-root"
mkdir -p "$HYPHEN_ROOT"
assert_pass "leading-hyphen relative install dir" sh -c '
    cd "$1"
    PATH="$2" STUB_RELEASE_DIR="$3" sh "$4" --version 1.1.3 --dir -bin-dir
' _ "$HYPHEN_ROOT" "$STUB_BIN:$PATH" "$REL_OK" "$INSTALLER"
[ "$("$HYPHEN_ROOT/-bin-dir/cockpit-code" --version)" = "cockpit-code 1.1.3" ]

# 8. Symlink binary inside archive fails closed
REL_SYM="$tmp/rel-sym"
make_release "1.3.3" "$REL_SYM" symlink
assert_fail "symlink binary inside archive" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_RELEASE_DIR="$REL_SYM" \
    sh "$INSTALLER" --version 1.3.3 --dir "$DEST1"

# 9. Invalid versions rejected
assert_fail "path traversal version" sh "$INSTALLER" --version "../1.0.0" --dir "$DEST1"
assert_fail "slash in version" sh "$INSTALLER" --version "1.0.0/evil" --dir "$DEST1"
assert_fail "leading hyphen version" sh "$INSTALLER" --version "-1.0.0" --dir "$DEST1"

# 10. Non-HTTPS download base rejected
assert_fail "non-https download base" env \
    COCKPIT_CODE_DOWNLOAD_BASE="http://evil.example.com" \
    sh "$INSTALLER" --version 1.1.3 --dir "$DEST1"

# 11. Unexpected latest redirect fails closed
assert_fail "unexpected latest redirect" env \
    PATH="$STUB_BIN:$PATH" \
    STUB_REDIRECT_URL="https://github.com/FlyCockpit/cockpit-code/releases" \
    STUB_RELEASE_DIR="$REL_OK" \
    sh "$INSTALLER" --dir "$DEST1"

# 12. Windows/MINGW uname gives helpful WSL message
WIN_BIN="$tmp/win-bin"
mkdir -p "$WIN_BIN"
cat > "$WIN_BIN/uname" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "-m" ]; then echo "x86_64"; else echo "MINGW64_NT-10.0"; fi
EOF
chmod 0755 "$WIN_BIN/uname"
assert_fail "MINGW Windows returns WSL guidance" env \
    PATH="$WIN_BIN:$STUB_BIN:$PATH" \
    sh "$INSTALLER" --version 1.1.3 --dir "$DEST1"
grep -q "WSL" "$tmp/err"

echo "ALL_INSTALL_TESTS_PASSED=OK"
