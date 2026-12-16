#!/usr/bin/env bash
set -euo pipefail

# Prepare the patched webrtc-sctp dependency in .deps/webrtc-sctp for Cargo
# builds outside the Nix flake development shell.

readonly CRATE_NAME="webrtc-sctp"
readonly CRATE_VERSION="0.17.4"
readonly CRATE_URL="https://static.crates.io/crates/${CRATE_NAME}/${CRATE_NAME}-${CRATE_VERSION}.crate"
# Matches sha256-Y2Y+1XP2DvJubPnmzPDxNQ2roewOn8E/m1UhWc7sj5o= in flake.nix.
readonly CRATE_SHA256="63663ed573f60ef26e6cf9e6ccf0f1350daba1ec0e9fc13f9b552159ceec8f9a"

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST_DIR="${ROOT_DIR}/.deps/${CRATE_NAME}"
PATCH_FILE="${ROOT_DIR}/reserve-stream-zero.patch"

FORCE=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [--force] [--dest <dir>]

Download ${CRATE_NAME} ${CRATE_VERSION}, verify its SHA-256 checksum, extract it
into .deps/${CRATE_NAME} (or --dest), apply reserve-stream-zero.patch, and
normalize file timestamps deterministically for Cargo caching.

Options:
  -f, --force       Recreate the destination even if it is already patched.
  -d, --dest <dir>  Write the patched crate into <dir> instead of .deps/${CRATE_NAME}.
  -h, --help        Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -f|--force)
      FORCE=1
      shift
      ;;
    -d|--dest)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "error: --dest requires a directory path" >&2
        usage >&2
        exit 2
      fi
      DEST_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command not found: $1" >&2
    exit 1
  fi
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is installed" >&2
    exit 1
  fi
}

sha256_string() {
  if command -v sha256sum >/dev/null 2>&1; then
    printf '%s' "$1" | sha256sum | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    printf '%s' "$1" | shasum -a 256 | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is installed" >&2
    exit 1
  fi
}

deterministic_epoch() {
  local patch_sha combined_sha hex_prefix
  patch_sha="$(sha256_file "${PATCH_FILE}")"
  combined_sha="$(sha256_string "${CRATE_SHA256}:${patch_sha}")"
  hex_prefix="${combined_sha:0:6}"
  printf '%d\n' $((1700000000 + (16#${hex_prefix} % 10000000)))
}

normalize_mtimes() {
  local target_dir="$1"
  local epoch="$2"
  if touch -d "@${epoch}" "${target_dir}" 2>/dev/null; then
    find "${target_dir}" -exec touch -d "@${epoch}" {} +
  else
    local stamp
    stamp="$(TZ=UTC date -r "${epoch}" +%Y%m%d%H%M.%S)"
    find "${target_dir}" -exec touch -t "${stamp}" {} +
  fi
}

is_prepared() {
  [[ -f "${DEST_DIR}/Cargo.toml" ]] || return 1
  grep -Fq "version = \"${CRATE_VERSION}\"" "${DEST_DIR}/Cargo.toml" || return 1
  [[ -f "${DEST_DIR}/src/association/mod.rs" ]] || return 1
  patch -d "${DEST_DIR}" -p1 -R --dry-run --batch --silent < "${PATCH_FILE}" >/dev/null 2>&1
}

if [[ ! -f "${PATCH_FILE}" ]]; then
  echo "error: missing patch file: ${PATCH_FILE}" >&2
  exit 1
fi

require_cmd patch

if [[ "${FORCE}" -eq 0 ]] && is_prepared; then
  echo "${DEST_DIR} is already prepared and patched (${CRATE_NAME} ${CRATE_VERSION})."
  exit 0
fi

require_cmd curl
require_cmd tar

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/freefall-prepare-deps.XXXXXX")"
cleanup() {
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

ARCHIVE="${TMP_DIR}/${CRATE_NAME}-${CRATE_VERSION}.crate"

echo "Downloading ${CRATE_NAME} ${CRATE_VERSION}..."
curl -fsSL -o "${ARCHIVE}" "${CRATE_URL}"

ACTUAL_SHA256="$(sha256_file "${ARCHIVE}")"
if [[ "${ACTUAL_SHA256}" != "${CRATE_SHA256}" ]]; then
  echo "error: SHA-256 mismatch for ${ARCHIVE}" >&2
  echo "  expected: ${CRATE_SHA256}" >&2
  echo "  actual:   ${ACTUAL_SHA256}" >&2
  exit 1
fi

tar -xzf "${ARCHIVE}" -C "${TMP_DIR}"

EXTRACTED_DIR="${TMP_DIR}/${CRATE_NAME}-${CRATE_VERSION}"
if [[ ! -f "${EXTRACTED_DIR}/Cargo.toml" ]]; then
  echo "error: expected extracted crate directory not found: ${EXTRACTED_DIR}" >&2
  exit 1
fi

echo "Applying $(basename "${PATCH_FILE}")..."
patch -d "${EXTRACTED_DIR}" -p1 --batch < "${PATCH_FILE}"

mkdir -p "$(dirname "${DEST_DIR}")"
rm -rf "${DEST_DIR}"
mv "${EXTRACTED_DIR}" "${DEST_DIR}"
normalize_mtimes "${DEST_DIR}" "$(deterministic_epoch)"

echo "Prepared ${DEST_DIR} (${CRATE_NAME} ${CRATE_VERSION})."
