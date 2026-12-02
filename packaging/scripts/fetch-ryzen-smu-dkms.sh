#!/usr/bin/env bash
set -euo pipefail

# Fetch and verify the pinned brauliobo/ryzen_smu staged DKMS source tarball
# declared in packaging/ryzen_smu.lock into build/ryzen_smu_src/.
# Zero hardcoded C/H filenames: the upstream `make dkms-stage` artifact is canonical.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "${ROOT_DIR}"

# shellcheck source=packaging/ryzen_smu.lock
source packaging/ryzen_smu.lock

OUT_DIR="${1:-build/ryzen_smu_src}"
TARBALL_NAME="ryzen-smu-dkms-src-${RYZEN_SMU_VERSION}.tar.gz"
URL="https://github.com/${RYZEN_SMU_REPO}/releases/download/${RYZEN_SMU_TAG}/${TARBALL_NAME}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

curl -fsSL -o "${TMP_DIR}/${TARBALL_NAME}" "${URL}"
printf '%s  %s\n' "${RYZEN_SMU_SRC_SHA256}" "${TMP_DIR}/${TARBALL_NAME}" | sha256sum -c -

rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}"
tar -xzf "${TMP_DIR}/${TARBALL_NAME}" -C "${OUT_DIR}"

test -f "${OUT_DIR}/dkms.conf"
test -f "${OUT_DIR}/VERSION"

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "version=${RYZEN_SMU_VERSION}" >> "${GITHUB_OUTPUT}"
fi

echo "${RYZEN_SMU_VERSION}"
