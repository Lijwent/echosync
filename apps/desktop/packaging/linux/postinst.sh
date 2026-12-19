#!/bin/sh
# Opens EchoSync's port in the firewall, if one is active. Most desktops have
# none, and then nothing is changed.
set -e
[ "$1" = configure ] || exit 0

if command -v ufw >/dev/null 2>&1 && LC_ALL=C ufw status 2>/dev/null | grep -q "^Status: active"; then
    ufw app update EchoSync >/dev/null 2>&1 || true
    ufw allow EchoSync >/dev/null || echo "EchoSync: could not open its port in ufw" >&2
fi

if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
    # Reload first: it has to learn about the new service.
    { firewall-cmd --reload && firewall-cmd --permanent --add-service=echosync &&
        firewall-cmd --reload; } >/dev/null ||
        echo "EchoSync: could not open its port in firewalld" >&2
fi
