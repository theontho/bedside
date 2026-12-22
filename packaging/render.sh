#!/usr/bin/env bash
# Writes the package-manager manifests for one published release, with the
# checksums from its SHA256SUMS:
#
#   packaging/render.sh 0.4.0 OUTDIR
#
#   OUTDIR/homebrew/Formula/bedside.rb                     -> github.com/theontho/homebrew-tap
#   OUTDIR/scoop/bucket/bedside.json                       -> github.com/theontho/scoop-bucket
#   OUTDIR/winget/manifests/t/theontho/bedside/VERSION/    -> github.com/microsoft/winget-pkgs
#   OUTDIR/pacman/bedside-bin/PKGBUILD                     -> packaging/repos.sh (our pacman repository)
#
# SHA256SUMS is read from the release, or from $SUMS if set (a local file).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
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
    # releases made before the helpers existed ship none
    bin.install "bedside-read" if OS.linux? && File.exist?("bedside-read")
    bin.install "bedside-smart" if OS.linux? && File.exist?("bedside-smart")
    bin.install "bedside-vcio" if OS.linux? && File.exist?("bedside-vcio")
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
sha_win_x86=$(sha "$win_x86.zip")
sha_win_arm=$(sha "$win_arm.zip")
sha_win_x86_upper=$(printf '%s' "$sha_win_x86" | tr '[:lower:]' '[:upper:]')
sha_win_arm_upper=$(printf '%s' "$sha_win_arm" | tr '[:lower:]' '[:upper:]')

render_template() {
	sed \
		-e "s|@VERSION@|$version|g" \
		-e "s|@DESC@|$desc|g" \
		-e "s|@HOMEPAGE@|$homepage|g" \
		-e "s|@REPO@|$repo|g" \
		-e "s|@SHA256_X64@|$sha_win_x86|g" \
		-e "s|@SHA256_ARM64@|$sha_win_arm|g" \
		-e "s|@SHA256_X64_UPPER@|$sha_win_x86_upper|g" \
		-e "s|@SHA256_ARM64_UPPER@|$sha_win_arm_upper|g" \
		"$1" >"$2"
}

mkdir -p "$out/scoop/bucket"
render_template "$here/scoop/bedside.json" "$out/scoop/bucket/bedside.json"

# -------------------------------------------------------------------- Winget
wdir="$out/winget/manifests/t/theontho/bedside/$version"
mkdir -p "$wdir"
for f in theontho.bedside.yaml theontho.bedside.installer.yaml theontho.bedside.locale.en-US.yaml; do
	render_template "$here/winget/$f" "$wdir/$f"
done

# -------------------------------------------------------------------- pacman
# built into the signed pacman repository by packaging/repos.sh
adir="$out/pacman/bedside-bin"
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
  # releases made before the helpers existed ship none
  if [ -e bedside-read ]; then install -Dm755 bedside-read "\$pkgdir/usr/bin/bedside-read"; fi
  if [ -e bedside-smart ]; then install -Dm755 bedside-smart "\$pkgdir/usr/bin/bedside-smart"; fi
  if [ -e bedside-vcio ]; then install -Dm755 bedside-vcio "\$pkgdir/usr/bin/bedside-vcio"; fi
  install -Dm644 LICENSE "\$pkgdir/usr/share/licenses/\$pkgname/LICENSE"
  install -Dm644 README.md INSTALL.md -t "\$pkgdir/usr/share/doc/\$pkgname"
  sed 's|%h/.local/bin/bedside|/usr/bin/bedside|' contrib/bedside.service |
    install -Dm644 /dev/stdin "\$pkgdir/usr/lib/systemd/user/bedside.service"
}
EOF
echo "wrote $out/{homebrew,scoop,winget,pacman}"
