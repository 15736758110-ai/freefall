#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${1:?Usage: $0 <bin-dir> <output-appimage>}"
OUT_APPIMAGE="${2:?Usage: $0 <bin-dir> <output-appimage>}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

APPDIR="$(mktemp -d)"
trap 'rm -rf "${APPDIR}"' EXIT

mkdir -p "${APPDIR}/usr/bin" "${APPDIR}/usr/lib" \
  "${APPDIR}/usr/share/applications" \
  "${APPDIR}/usr/share/icons/hicolor/scalable/apps"

for bin in freefall freefall-rtc freefall-wayland; do
  install -m 0755 "${BIN_DIR}/${bin}" "${APPDIR}/usr/bin/${bin}"
done

# Bundle libopus if available so freefall-rtc runs even without distro opus installed.
# Leave libc, libpipewire, libgbm, libxcb, libxkbcommon, and GL/EGL to the host so
# PipeWire SPA plugins and host Mesa/NVIDIA GPU drivers work across distributions.
OPUS_PATH="$(ldd "${BIN_DIR}/freefall-rtc" | awk '/libopus\.so/ {print $3; exit}')"
if [[ -n "${OPUS_PATH}" && -r "${OPUS_PATH}" ]]; then
  cp -L "${OPUS_PATH}" "${APPDIR}/usr/lib/libopus.so.0"
fi

install -m 0644 "${REPO_ROOT}/packaging/freefall.desktop" "${APPDIR}/freefall.desktop"
install -m 0644 "${REPO_ROOT}/packaging/freefall.desktop" "${APPDIR}/usr/share/applications/freefall.desktop"
install -m 0644 "${REPO_ROOT}/packaging/freefall.png" "${APPDIR}/freefall.png"
install -m 0644 "${REPO_ROOT}/packaging/freefall.png" "${APPDIR}/.DirIcon"
install -m 0644 "${REPO_ROOT}/packaging/freefall.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/freefall.svg"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env sh
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="${HERE}/usr/bin:${PATH}"
export LD_LIBRARY_PATH="${HERE}/usr/lib${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}"
exec "${HERE}/usr/bin/freefall" "$@"
EOF
chmod -R a+rX "${APPDIR}"
chmod 0755 "${APPDIR}/AppRun"

APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"
if ! command -v "${APPIMAGETOOL}" >/dev/null 2>&1; then
  TOOL_PATH="${APPDIR}/../appimagetool-x86_64.AppImage"
  curl -fsSL -o "${TOOL_PATH}" \
    "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
  chmod 0755 "${TOOL_PATH}"
  APPIMAGETOOL="${TOOL_PATH}"
fi

mkdir -p "$(dirname "${OUT_APPIMAGE}")"
ARCH=x86_64 "${APPIMAGETOOL}" --appimage-extract-and-run "${APPDIR}" "${OUT_APPIMAGE}"
chmod 0755 "${OUT_APPIMAGE}"
