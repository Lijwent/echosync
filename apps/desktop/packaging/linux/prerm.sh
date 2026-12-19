#!/bin/sh
# Closes the port again. Not on an upgrade.
set -e
[ "$1" = remove ] || exit 0

if command -v ufw >/dev/null 2>&1 && LC_ALL=C ufw status 2>/dev/null | grep -q "^Status: active"; then
    ufw delete allow EchoSync >/dev/null 2>&1 || true
fi

if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
    { firewall-cmd --permanent --remove-service=echosync && firewall-cmd --reload; } \
        >/dev/null 2>&1 || true
fi
