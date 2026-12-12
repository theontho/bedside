#!/usr/bin/env bash
# Builds signed apt, dnf/yum and pacman repositories from release packages,
# for GitHub Pages to serve under https://theontho.github.io/bedside/:
#
#   packaging/repos.sh ASSETS OUT
#
#   ASSETS  the .deb, .rpm and Linux .tar.gz files of one or more releases,
#           and each release's SHA256SUMS as SHA256SUMS-<version>
#   OUT     receives bedside.asc (the public key), apt/, rpm/ and arch/
#
# The signing key must already be in gpg's keyring; KEY names it (a
# fingerprint). Needs apt-ftparchive (apt-utils), createrepo_c, rpmsign
# (rpm) and docker (an Arch container builds and indexes the pacman
# packages).
set -euo pipefail

assets=$(cd "${1:?usage: repos.sh ASSETS OUT}" && pwd)
mkdir -p "${2:?usage: repos.sh ASSETS OUT}"
out=$(cd "$2" && pwd)
key=${KEY:?KEY: the signing key fingerprint}
here=$(cd "$(dirname "$0")" && pwd)

gpg --armor --export "$key" >"$out/bedside.asc"

# ---------------------------------------------------------------- apt (flat)
# deb [signed-by=/etc/apt/keyrings/bedside.asc] https://theontho.github.io/bedside/apt ./
apt=$out/apt
mkdir -p "$apt"
cp "$assets"/*.deb "$apt/"
(
	cd "$apt"
	apt-ftparchive packages . >Packages
	gzip -9kf Packages
	apt-ftparchive \
		-o APT::FTPArchive::Release::Origin=bedside \
		-o APT::FTPArchive::Release::Label=bedside \
		-o APT::FTPArchive::Release::Description="bedside packages" \
		release . >Release
	gpg --batch --yes --local-user "$key" --clearsign -o InRelease Release
	gpg --batch --yes --local-user "$key" --armor --detach-sign -o Release.gpg Release
)

# ----------------------------------------------------------------------- rpm
rpm=$out/rpm
mkdir -p "$rpm"
cp "$assets"/*.rpm "$rpm/"
rpmsign --define "_gpg_name $key" --define "__gpg $(command -v gpg)" --addsign "$rpm"/*.rpm
createrepo_c --quiet "$rpm"
gpg --batch --yes --local-user "$key" --armor --detach-sign -o "$rpm/repodata/repomd.xml.asc" "$rpm/repodata/repomd.xml"
cat >"$rpm/bedside.repo" <<'EOF'
[bedside]
name=bedside
baseurl=https://theontho.github.io/bedside/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://theontho.github.io/bedside/bedside.asc
EOF

# -------------------------------------------------------------------- pacman
# [bedside]
# Server = https://theontho.github.io/bedside/arch/$arch
arch=$out/arch
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# the build user in the container is not this user: it must be able to enter
chmod 755 "$work"
for sums in "$assets"/SHA256SUMS-*; do
	version=${sums##*/SHA256SUMS-}
	SUMS=$sums "$here/render.sh" "$version" "$work/render-$version" >/dev/null
	mkdir -p "$work/pkg-$version"
	cp "$work/render-$version/pacman/bedside-bin/PKGBUILD" "$work/pkg-$version/"
	cp "$assets"/bedside-"$version"-*-unknown-linux-gnu.tar.gz "$work/pkg-$version/"
done
mkdir -p "$arch/x86_64" "$arch/aarch64"
# makepkg packages the prebuilt binaries for both architectures in one
# x86_64 container: nothing is compiled, CARCH only picks the source
docker run --rm --platform linux/amd64 -v "$work:/w" -v "$arch:/out" archlinux:latest bash -euo pipefail -c '
	pacman -Sy --noconfirm --needed --disable-sandbox fakeroot > /dev/null
	useradd -m b
	for d in /w/pkg-*; do
		chown -R b "$d"
		for a in x86_64 aarch64; do
			sed "s/^CARCH=.*/CARCH=\"$a\"/" /etc/makepkg.conf > /tmp/makepkg-$a.conf
			su b -c "cd $d && PKGDEST=$d/$a makepkg --config /tmp/makepkg-$a.conf --nodeps --noconfirm --clean -f" > /dev/null
		done
	done
	for a in x86_64 aarch64; do cp /w/pkg-*/$a/*.pkg.tar.zst /out/$a/; done
	# hand everything back, so this user can sign and clean up
	chown -R '"$(id -u):$(id -g)"' /w /out
'
for a in x86_64 aarch64; do
	for p in "$arch/$a"/*.pkg.tar.zst; do
		gpg --batch --yes --local-user "$key" --detach-sign -o "$p.sig" "$p"
	done
done
# repo-add signs the database with the same key, so the key travels into the
# container too (its own throwaway keyring)
gpg --armor --export-secret-keys "$key" >"$work/key.asc"
docker run --rm --platform linux/amd64 -v "$work:/w" -v "$arch:/out" -e KEY="$key" archlinux:latest bash -euo pipefail -c '
	export GNUPGHOME=$(mktemp -d)
	gpg --batch --quiet --import /w/key.asc
	for a in x86_64 aarch64; do
		cd /out/$a
		repo-add --quiet --sign --key "$KEY" bedside.db.tar.gz *.pkg.tar.zst
		# GitHub Pages serves no symlinks: the plain names are copies
		for f in bedside.db bedside.files bedside.db.sig bedside.files.sig; do
			[ -L "$f" ] && cp --remove-destination "$(readlink "$f")" "$f"
		done
	done
	chown -R '"$(id -u):$(id -g)"' /out
'
rm -f "$work/key.asc"

echo "repositories in $out: apt/ rpm/ arch/ (key $key)"
