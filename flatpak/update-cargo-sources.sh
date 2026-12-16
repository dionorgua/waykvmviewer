#!/bin/bash
set -euo pipefail

# Regenerate flatpak/cargo-sources.json from Cargo.lock using a pinned copy of
# Flathub's flatpak-cargo-generator.py.
#
# Usage:
#   flatpak/update-cargo-sources.sh          # regenerate in place
#   flatpak/update-cargo-sources.sh --check  # fail if cargo-sources.json is stale

GENERATOR_COMMIT="9d86d336a39b9af38b86f114b6ce5820fe260f91"
GENERATOR_SHA256="0a2db6be87d75910facef28ab46d4d6460802e8419ab850d0caa6a364d26b380"
GENERATOR_URL="https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/${GENERATOR_COMMIT}/cargo/flatpak-cargo-generator.py"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
LOCK_FILE="${REPO_ROOT}/Cargo.lock"
OUTPUT_FILE="${SCRIPT_DIR}/cargo-sources.json"

usage() {
    echo "Usage: $0 [--check]" >&2
}

check_mode=false
case "${1:-}" in
    "") ;;
    --check) check_mode=true ;;
    -h|--help)
        usage
        exit 0
        ;;
    *)
        usage
        exit 2
        ;;
esac
if [[ $# -gt 1 ]]; then
    usage
    exit 2
fi

if [[ ! -f "${LOCK_FILE}" ]]; then
    echo "error: Cargo.lock not found at ${LOCK_FILE}" >&2
    exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
    echo "error: python3 is required" >&2
    exit 1
fi

if ! python3 -c 'import aiohttp, tomlkit' >/dev/null 2>&1; then
    echo "error: missing Python dependencies (install python3-aiohttp and python3-tomlkit)" >&2
    exit 1
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT
generator="${tmp_dir}/flatpak-cargo-generator.py"
generated="${tmp_dir}/cargo-sources.json"

if command -v curl >/dev/null 2>&1; then
    curl --fail --location --silent --show-error --retry 3 \
        "${GENERATOR_URL}" -o "${generator}"
elif command -v wget >/dev/null 2>&1; then
    wget --quiet --output-document="${generator}" "${GENERATOR_URL}"
else
    echo "error: curl or wget is required to download the generator" >&2
    exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
    actual_sha256="$(sha256sum "${generator}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    actual_sha256="$(shasum -a 256 "${generator}" | awk '{print $1}')"
else
    echo "error: sha256sum or shasum is required to verify the generator" >&2
    exit 1
fi

if [[ "${actual_sha256}" != "${GENERATOR_SHA256}" ]]; then
    echo "error: flatpak-cargo-generator.py checksum mismatch" >&2
    echo "expected: ${GENERATOR_SHA256}" >&2
    echo "actual:   ${actual_sha256}" >&2
    exit 1
fi

(
    cd "${REPO_ROOT}"
    python3 "${generator}" Cargo.lock -o "${generated}"
)

if [[ "${check_mode}" == true ]]; then
    if [[ ! -f "${OUTPUT_FILE}" ]]; then
        echo "error: ${OUTPUT_FILE} does not exist; run $0" >&2
        exit 1
    fi
    if ! cmp -s "${generated}" "${OUTPUT_FILE}"; then
        echo "error: ${OUTPUT_FILE} is out of date; run $0" >&2
        exit 1
    fi
    echo "${OUTPUT_FILE} is up to date"
else
    install -m 0644 "${generated}" "${OUTPUT_FILE}"
    echo "Updated ${OUTPUT_FILE}"
fi
