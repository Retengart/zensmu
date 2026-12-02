#!/bin/sh
set -eu

# 1. Reload systemd units when systemd is active.
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi

# 2. Delegate bundled ryzen_smu DKMS sync/rollback/pruning to zensmu itself
#    (single Rust implementation; --hook never fails package transactions).
if [ -x /usr/bin/zensmu ]; then
    /usr/bin/zensmu driver sync --hook || true
fi
