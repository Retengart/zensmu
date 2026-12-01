#!/bin/sh
set -eu

_zensmu_dkms_installed_version() (
    status="$(dkms status -m ryzen_smu -k "$1" 2>/dev/null)" || exit 1
    printf '%s\n' "$status" | awk -F '[, :]+' '
        /^ryzen_smu\// && $4 == "installed" { sub(/^ryzen_smu\//, "", $1); print $1; exit }
        $1 == "ryzen_smu" && $5 == "installed" { print $2; exit }
    '
)

# Remove a failed registration we added, keeping versions used by other kernels.
_zensmu_dkms_discard_candidate() (
    [ "$1" = 1 ] || exit 0
    candidate_status="$(dkms status -m ryzen_smu -v "$2" 2>/dev/null)" || exit 0
    if printf '%s\n' "$candidate_status" | grep -Eq ': installed([[:space:]]|$)'; then
        exit 0
    fi
    if dkms remove -m ryzen_smu -v "$2" --all; then
        rm -rf "$3"
    else
        echo "zensmu: could not discard unused DKMS candidate $2." >&2
    fi
)

# Remove older zensmu-managed DKMS versions once the new version is active,
# keeping any version still installed on another kernel.
_zensmu_dkms_prune_unused() (
    active_ver="$1"
    for dir in /usr/src/ryzen_smu-*; do
        [ -f "${dir}/.zensmu-managed" ] || continue
        old_ver="${dir#/usr/src/ryzen_smu-}"
        [ "${old_ver}" != "${active_ver}" ] || continue
        _zensmu_dkms_discard_candidate 1 "${old_ver}" "${dir}"
    done
)

# 1. Reload systemd units when systemd is active.
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi

# 2. First-class DKMS lifecycle for the bundled ryzen_smu kernel module.
#    - Never conflicts with an externally installed ryzen_smu DKMS package (e.g.
#      ryzen_smu-dkms-git on Arch or standalone ryzen-smu-dkms) or a built-in module.
#    - Never fails the package transaction if kernel headers / dkms are missing or
#      Secure Boot blocks unsigned modules; prints an actionable next step instead.
BUNDLED_DIR="/usr/share/zensmu/ryzen_smu-dkms"
MODLOAD_CONF="/etc/modules-load.d/ryzen_smu.conf"

if [ ! -f "${BUNDLED_DIR}/dkms.conf" ] || [ ! -f "${BUNDLED_DIR}/VERSION" ]; then
    exit 0
fi

SMU_VER="$(tr -d ' \t\r\n' < "${BUNDLED_DIR}/VERSION")"
if [ -z "${SMU_VER}" ]; then
    exit 0
fi

# Check whether an external (non-zensmu-managed) ryzen_smu DKMS tree exists.
external_dkms=0
for dir in /usr/src/ryzen_smu-*; do
    [ -d "${dir}" ] || continue
    if [ ! -f "${dir}/.zensmu-managed" ]; then
        external_dkms=1
    fi
done

if [ "${external_dkms}" = "1" ]; then
    if command -v modprobe >/dev/null 2>&1; then
        modprobe ryzen_smu >/dev/null 2>&1 || true
    fi
    exit 0
fi

# If ryzen_smu is already provided directly by the running kernel (not via DKMS), just load it.
mod_path=""
if command -v modinfo >/dev/null 2>&1 && modinfo -n ryzen_smu >/dev/null 2>&1; then
    mod_path="$(modinfo -n ryzen_smu 2>/dev/null || true)"
    case "${mod_path}" in
        */dkms/*|*/extra/*) ;;
        "") ;;
        *)
            if command -v modprobe >/dev/null 2>&1; then
                modprobe ryzen_smu >/dev/null 2>&1 || true
            fi
            exit 0
            ;;
    esac
fi

if ! command -v dkms >/dev/null 2>&1; then
    echo "zensmu: 'dkms' not found; install dkms + kernel headers and run 'sudo zensmu driver install' to build ryzen_smu." >&2
    exit 0
fi

kernel="$(uname -r)"
previous="$(_zensmu_dkms_installed_version "$kernel")" || previous=""
was_loaded=0
[ ! -d /sys/kernel/ryzen_smu_drv ] || was_loaded=1
if [ -z "$previous" ] && { [ "$was_loaded" = 1 ] || [ -n "$mod_path" ]; }; then
    echo "zensmu: keeping the existing module for $kernel; no installed DKMS version available for rollback." >&2
    exit 0
fi

if [ ! -f "${MODLOAD_CONF}" ]; then
    mkdir -p /etc/modules-load.d
    printf '# Managed by zensmu\nryzen_smu\n' > "${MODLOAD_CONF}"
fi

TARGET_DIR="/usr/src/ryzen_smu-${SMU_VER}"
if [ -f "${TARGET_DIR}/.zensmu-managed" ] && [ "$previous" = "$SMU_VER" ]; then
    if [ ! -d /sys/kernel/ryzen_smu_drv ] && command -v modprobe >/dev/null 2>&1; then
        modprobe ryzen_smu >/dev/null 2>&1 || true
    fi
    exit 0
fi

mkdir -p "${TARGET_DIR}"
for f in drv.c smu.c smu.h Makefile LICENSE dkms.conf VERSION; do
    if [ -f "${BUNDLED_DIR}/${f}" ]; then
        cp -f "${BUNDLED_DIR}/${f}" "${TARGET_DIR}/${f}"
    fi
done
printf '%s\n' "${SMU_VER}" > "${TARGET_DIR}/.zensmu-managed"

added=0
if ! dkms status -m ryzen_smu -v "${SMU_VER}" 2>/dev/null | grep -q "ryzen_smu" &&
    dkms add -m ryzen_smu -v "${SMU_VER}"; then
    added=1
fi

if ! dkms build -m ryzen_smu -v "${SMU_VER}" -k "$kernel"; then
    echo "zensmu: DKMS build failed for $kernel; previous builds were kept. Check matching kernel headers." >&2
    _zensmu_dkms_discard_candidate "$added" "${SMU_VER}" "${TARGET_DIR}"
    exit 0
fi

attempted_load=0
if dkms install -m ryzen_smu -v "${SMU_VER}" -k "$kernel" --force; then
    if [ "$was_loaded" = 0 ] || modprobe -r ryzen_smu; then
        attempted_load=1
        if modprobe ryzen_smu && [ -d /sys/kernel/ryzen_smu_drv ]; then
            _zensmu_dkms_prune_unused "${SMU_VER}"
            exit 0
        fi
    fi
fi

if [ -z "$previous" ] && [ "$attempted_load" = 1 ]; then
    echo "zensmu: built & installed ryzen_smu/${SMU_VER} via DKMS, but 'modprobe ryzen_smu' did not load (check Secure Boot / MOK signing with 'zensmu driver status')." >&2
    exit 0
fi
echo "zensmu: could not activate ryzen_smu/${SMU_VER} for $kernel." >&2
if [ -z "$previous" ] || [ "$previous" = "${SMU_VER}" ]; then
    _zensmu_dkms_discard_candidate "$added" "${SMU_VER}" "${TARGET_DIR}"
    exit 0
fi
candidate_unloaded=1
if [ "$attempted_load" = 1 ] && ! modprobe -r ryzen_smu >/dev/null 2>&1; then
    candidate_unloaded=0
fi
current="$(_zensmu_dkms_installed_version "$kernel")" || current=""
if [ "$current" != "$previous" ] &&
    ! dkms install -m ryzen_smu -v "$previous" -k "$kernel" --force; then
    echo "zensmu: could not restore previous DKMS version $previous." >&2
elif [ "$candidate_unloaded" = 0 ]; then
    echo "zensmu: previous version $previous is on disk, but the failed candidate could not be unloaded." >&2
elif [ "$attempted_load" = 1 ] && [ "$was_loaded" = 1 ] &&
    { ! modprobe ryzen_smu || [ ! -d /sys/kernel/ryzen_smu_drv ]; }; then
    echo "zensmu: previous version $previous was reinstalled but could not be loaded." >&2
else
    echo "zensmu: preserved previous ryzen_smu/$previous for $kernel." >&2
fi
_zensmu_dkms_discard_candidate "$added" "${SMU_VER}" "${TARGET_DIR}"
exit 0
