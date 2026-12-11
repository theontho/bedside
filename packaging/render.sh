#!/usr/bin/env bash
# Writes the package-manager manifests for one published release, with the
# checksums from its SHA256SUMS:
#
#   packaging/render.sh 0.2.0 OUTDIR
#
#   OUTDIR/homebrew/Formula/bedside.rb          -> github.com/theontho/homebrew-tap
#   OUTDIR/scoop/bucket/bedside.json            -> github.com/theontho/scoop-bucket
#   OUTDIR/winget/manifests/t/theontho/bedside/VERSION/*.yaml -> microsoft/winget-pkgs
#   OUTDIR/aur/bedside-bin/{PKGBUILD,.SRCINFO}  -> aur.archlinux.org/bedside-bin.git
#
# SHA256SUMS is read from the release, or from $SUMS if set (a local file).
set -euo pipefail

version=${1:?usage: render.sh VERSION OUTDIR}
out=${2:?usage: render.sh VERSION OUTDIR}
repo=theontho/bedside
base="https://github.com/$repo/releases/download/v$version"
desc="System monitor with history: a daemon, time-series store, TUI and fleet view"
homepage="https://theontho.github.io/bedside/"

sums=$(if [[ -n "${SUMS:-}" ]]; then cat "$SUMS"; else curl -fsSL "$base/SHA256SUMS"; fi)
sha() {
	local h
	h=$(awk -v f="$1" '$2 == f || $2 == "*" f { print $1 }' <<<"$sums")
	[[ -n "$h" ]] || { echo "no checksum for $1" >&2; exit 1; }
	echo "$h"
}
art() { echo "bedside-$version-$1"; }

mac_arm=$(art aarch64-apple-darwin) mac_x86=$(art x86_64-apple-darwin)
lin_arm=$(art aarch64-unknown-linux-gnu) lin_x86=$(art x86_64-unknown-linux-gnu)
win_x86=$(art x86_64-pc-windows-msvc) win_arm=$(art aarch64-pc-windows-msvc)

# ------------------------------------------------------------------ Homebrew
mkdir -p "$out/homebrew/Formula"
cat >"$out/homebrew/Formula/bedside.rb" <<EOF
class Bedside < Formula
  desc "$desc"
  homepage "$homepage"
  license "MIT"

  on_macos do
    on_arm do
      url "$base/$mac_arm.tar.gz"
      sha256 "$(sha "$mac_arm.tar.gz")"
    end
    on_intel do
      url "$base/$mac_x86.tar.gz"
      sha256 "$(sha "$mac_x86.tar.gz")"
    end
  end

  on_linux do
    on_arm do
      url "$base/$lin_arm.tar.gz"
      sha256 "$(sha "$lin_arm.tar.gz")"
    end
    on_intel do
      url "$base/$lin_x86.tar.gz"
      sha256 "$(sha "$lin_x86.tar.gz")"
    end
  end

  def install
    bin.install "bedside"
    # releases made before the helper existed ship none
    bin.install "bedside-rapl" if OS.linux? && File.exist?("bedside-rapl")
    doc.install "README.md", "INSTALL.md"
  end

  service do
    run [opt_bin/"bedside", "daemon"]
    keep_alive true
    process_type :background
  end

  test do
    assert_match "bedside #{version}", shell_output("#{bin}/bedside --version")
  end
end
EOF

# --------------------------------------------------------------------- Scoop
mkdir -p "$out/scoop/bucket"
cat >"$out/scoop/bucket/bedside.json" <<EOF
{
    "version": "$version",
    "description": "$desc",
    "homepage": "$homepage",
    "license": "MIT",
    "architecture": {
        "64bit": {
            "url": "$base/$win_x86.zip",
            "hash": "$(sha "$win_x86.zip")",
            "extract_dir": "$win_x86"
        },
        "arm64": {
            "url": "$base/$win_arm.zip",
            "hash": "$(sha "$win_arm.zip")",
            "extract_dir": "$win_arm"
        }
    },
    "bin": "bedside.exe",
    "checkver": "github",
    "autoupdate": {
        "architecture": {
            "64bit": {
                "url": "https://github.com/$repo/releases/download/v\$version/bedside-\$version-x86_64-pc-windows-msvc.zip",
                "extract_dir": "bedside-\$version-x86_64-pc-windows-msvc"
            },
            "arm64": {
                "url": "https://github.com/$repo/releases/download/v\$version/bedside-\$version-aarch64-pc-windows-msvc.zip",
                "extract_dir": "bedside-\$version-aarch64-pc-windows-msvc"
            }
        },
        "hash": {
            "url": "\$baseurl/SHA256SUMS"
        }
    }
}
EOF

# -------------------------------------------------------------------- winget
id=theontho.bedside
wdir="$out/winget/manifests/t/theontho/bedside/$version"
mkdir -p "$wdir"
upper() { tr '[:lower:]' '[:upper:]' <<<"$1"; }
cat >"$wdir/$id.yaml" <<EOF
PackageIdentifier: $id
PackageVersion: $version
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.6.0
EOF
cat >"$wdir/$id.installer.yaml" <<EOF
PackageIdentifier: $id
PackageVersion: $version
InstallerType: zip
NestedInstallerType: portable
MinimumOSVersion: 10.0.14393.0
Installers:
- Architecture: x64
  InstallerUrl: $base/$win_x86.zip
  InstallerSha256: $(upper "$(sha "$win_x86.zip")")
  NestedInstallerFiles:
  - RelativeFilePath: $win_x86\\bedside.exe
    PortableCommandAlias: bedside
- Architecture: arm64
  InstallerUrl: $base/$win_arm.zip
  InstallerSha256: $(upper "$(sha "$win_arm.zip")")
  NestedInstallerFiles:
  - RelativeFilePath: $win_arm\\bedside.exe
    PortableCommandAlias: bedside
ManifestType: installer
ManifestVersion: 1.6.0
EOF
cat >"$wdir/$id.locale.en-US.yaml" <<EOF
PackageIdentifier: $id
PackageVersion: $version
PackageLocale: en-US
Publisher: theontho
PublisherUrl: https://github.com/theontho
PackageName: bedside
PackageUrl: $homepage
License: MIT
LicenseUrl: https://github.com/$repo/blob/main/LICENSE
ShortDescription: "$desc"
Description: "A top-style system monitor with history. A background daemon samples CPU, memory, disks, network and battery into a local columnar time-series store; a terminal UI, a multi-host fleet view and CLI queries read it."
Tags:
- monitoring
- system-monitor
- tui
- cli
ReleaseNotesUrl: https://github.com/$repo/releases/tag/v$version
ManifestType: defaultLocale
ManifestVersion: 1.6.0
EOF

# ----------------------------------------------------------------------- AUR
adir="$out/aur/bedside-bin"
mkdir -p "$adir"
cat >"$adir/PKGBUILD" <<EOF
# Maintainer: theontho <theontho@users.noreply.github.com>
pkgname=bedside-bin
pkgver=$version
pkgrel=1
pkgdesc="$desc"
arch=('x86_64' 'aarch64')
url="$homepage"
license=('MIT')
depends=('glibc')
provides=('bedside')
conflicts=('bedside')
# the release binaries are already stripped
options=('!strip' '!debug')
source_x86_64=("$base/$lin_x86.tar.gz")
source_aarch64=("$base/$lin_arm.tar.gz")
sha256sums_x86_64=('$(sha "$lin_x86.tar.gz")')
sha256sums_aarch64=('$(sha "$lin_arm.tar.gz")')

package() {
  cd "bedside-\$pkgver-\$CARCH-unknown-linux-gnu"
  install -Dm755 bedside "\$pkgdir/usr/bin/bedside"
  # releases made before the helper existed ship none
  if [ -e bedside-rapl ]; then install -Dm755 bedside-rapl "\$pkgdir/usr/bin/bedside-rapl"; fi
  install -Dm644 LICENSE "\$pkgdir/usr/share/licenses/\$pkgname/LICENSE"
  install -Dm644 README.md INSTALL.md -t "\$pkgdir/usr/share/doc/\$pkgname"
  sed 's|%h/.local/bin/bedside|/usr/bin/bedside|' contrib/bedside.service |
    install -Dm644 /dev/stdin "\$pkgdir/usr/lib/systemd/user/bedside.service"
}
EOF
# what makepkg --printsrcinfo writes for this PKGBUILD
cat >"$adir/.SRCINFO" <<EOF
pkgbase = bedside-bin
	pkgdesc = $desc
	pkgver = $version
	pkgrel = 1
	url = $homepage
	arch = x86_64
	arch = aarch64
	license = MIT
	depends = glibc
	provides = bedside
	conflicts = bedside
	options = !strip
	options = !debug
	source_x86_64 = $base/$lin_x86.tar.gz
	sha256sums_x86_64 = $(sha "$lin_x86.tar.gz")
	source_aarch64 = $base/$lin_arm.tar.gz
	sha256sums_aarch64 = $(sha "$lin_arm.tar.gz")

pkgname = bedside-bin
EOF

echo "wrote $out/{homebrew,scoop,winget,aur}"
