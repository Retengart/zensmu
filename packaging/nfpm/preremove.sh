#!/bin/sh
set -eu

# Only remove the zensmu-managed ryzen_smu DKMS module on full package removal,
# NOT during package upgrades across deb, rpm, or archlinux:
# - deb upgrade passes: upgrade | failed-upgrade | deconfigure
# - rpm upgrade passes: positive integer >= 1 (uninstall passes 0)
case "${1:-}" in
    upgrade|failed-upgrade|deconfigure)
        exit 0
        ;;
esac
case "${1:-}" in
    ""|*[!0-9]*|0) ;;
    *) exit 0 ;;
esac

if [ -x /usr/bin/zensmu ]; then
    /usr/bin/zensmu driver uninstall --hook || true
fi
