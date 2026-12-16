#!/usr/bin/env bash
set -euo pipefail

TAG="${1:?Usage: $0 <tag> <tarball-sha256> <output-dir>}"
SHA256="${2:?Usage: $0 <tag> <tarball-sha256> <output-dir>}"
OUT_DIR="${3:?Usage: $0 <tag> <tarball-sha256> <output-dir>}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

PKGVER="${TAG#v}"
PKGVER_SAFE="${PKGVER//-/_}"
URL="https://github.com/colonelpanic8/freefall"
TARBALL_URL="${URL}/releases/download/${TAG}/freefall-${TAG}-linux-x86_64.tar.gz"

mkdir -p "${OUT_DIR}"

sed \
  -e "s|^pkgver=.*|pkgver=${PKGVER_SAFE}|" \
  -e "s|^source=.*|source=(\"${TARBALL_URL}\")|" \
  -e "s|^sha256sums=.*|sha256sums=('${SHA256}')|" \
  -e "s|freefall-v\${pkgver}-linux-x86_64|freefall-${TAG}-linux-x86_64|g" \
  "${REPO_ROOT}/packaging/aur/PKGBUILD" > "${OUT_DIR}/PKGBUILD"

cat > "${OUT_DIR}/.SRCINFO" <<EOF
pkgbase = freefall-bin
	pkgdesc = Native Linux WebRTC client and click-through ink overlay for OpenAI Skydive
	pkgver = ${PKGVER_SAFE}
	pkgrel = 1
	url = ${URL}
	arch = x86_64
	license = MIT
	depends = pipewire
	depends = opus
	depends = libxkbcommon
	depends = libxkbcommon-x11
	depends = mesa
	depends = libxcb
	optdepends = pipewire-pulse: microphone and audio playback via pacat
	optdepends = grim: Wayland screen capture on Hyprland, Sway and Niri
	optdepends = wtype: Wayland text typing on Hyprland, Sway and Niri
	optdepends = ydotool: fallback input injection on generic Wayland compositors
	optdepends = espeak-ng: optional local speech readback (--speak-labels)
	provides = freefall
	conflicts = freefall
	conflicts = freefall-git
	source = ${TARBALL_URL}
	sha256sums = ${SHA256}

pkgname = freefall-bin
EOF
