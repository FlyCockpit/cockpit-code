#!/bin/sh
# Print the Homebrew formula for cockpit-code release <version>,
# pinning each archive's SHA-256 from that release's SHA256SUMS:
#   packaging/homebrew/formula.sh 1.0.0 SHA256SUMS > cockpit-code.rb
# The release workflow attaches the result to the GitHub release and pushes
# it to FlyCockpit/homebrew-tap as Formula/cockpit-code.rb.
set -eu

if [ "$#" -ne 2 ]; then
  echo "usage: $0 <version> <checksums-file>" >&2
  exit 1
fi

version=$1
sums=$2

case "$version" in
  [0-9]*) ;;
  *)
    echo "formula.sh: version must start with a digit (omit leading v): $version" >&2
    exit 1
    ;;
esac

case "$version" in
  *[!0-9A-Za-z._+-]*)
    echo "formula.sh: invalid version: $version" >&2
    exit 1
    ;;
esac

if [ ! -r "$sums" ]; then
  echo "formula.sh: cannot read checksums file: $sums" >&2
  exit 1
fi

sum() {
  awk -v f="cockpit-code-$version-$1.tar.gz" '
    NF == 2 && ($2 == f || $2 == "*" f) && length($1) == 64 && $1 ~ /^[0-9a-fA-F]+$/ {
      h = tolower($1)
      found++
    }
    END {
      if (found != 1) exit 1
      print h
    }
  ' "$sums" || {
    echo "formula.sh: expected one valid SHA-256 checksum for cockpit-code-$version-$1.tar.gz" >&2
    exit 1
  }
}

base="https://github.com/FlyCockpit/cockpit-code/releases/download/v$version"
# Looked up first, so a missing or malformed entry stops the script (set -e).
mac_arm=$(sum aarch64-apple-darwin)
mac_intel=$(sum x86_64-apple-darwin)
linux_arm=$(sum aarch64-unknown-linux-musl)
linux_intel=$(sum x86_64-unknown-linux-musl)

cat <<RUBY
class CockpitCode < Formula
  desc "Terminal coding agent with TUI, headless mode, and ACP server"
  homepage "https://github.com/FlyCockpit/cockpit-code"
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
      url "$base/cockpit-code-$version-aarch64-apple-darwin.tar.gz"
      sha256 "$mac_arm"
    end
    on_intel do
      url "$base/cockpit-code-$version-x86_64-apple-darwin.tar.gz"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_arm do
      url "$base/cockpit-code-$version-aarch64-unknown-linux-musl.tar.gz"
      sha256 "$linux_arm"
    end
    on_intel do
      url "$base/cockpit-code-$version-x86_64-unknown-linux-musl.tar.gz"
      sha256 "$linux_intel"
    end
  end

  def install
    bin.install "cockpit-code"
    doc.install "THIRD_PARTY_LICENSES.html"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/cockpit-code --version")
  end
end
RUBY
