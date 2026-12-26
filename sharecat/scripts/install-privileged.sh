#!/bin/sh
# One-time administrator setup for ShareCat's sender.
#
# Sending creates a Wi-Fi Direct group owner (wpa_supplicant), assigns
# 192.168.49.1/24 and runs a small DHCP server (dnsmasq). Those operations
# require root/CAP_NET_ADMIN on Linux. This installs a narrowly scoped
# sudoers rule so ShareCat can run only those exact helper commands without
# asking for a password on every transfer.
#
# Usage:
#   sudo ./install-privileged.sh [username]
#   sudo ./install-privileged.sh --uninstall
set -eu

SUDOERS=/etc/sudoers.d/sharecat

if [ "${1:-}" = "--uninstall" ]; then
    if [ "$(id -u)" -ne 0 ]; then
        echo "Run with sudo: sudo $0 --uninstall" >&2
        exit 1
    fi
    rm -f "$SUDOERS"
    echo "Removed $SUDOERS"
    exit 0
fi

if [ "$(id -u)" -ne 0 ]; then
    echo "Run with sudo: sudo $0 [username]" >&2
    exit 1
fi

TARGET=${1:-${SUDO_USER:-}}
if [ -z "$TARGET" ]; then
    echo "Usage: sudo $0 <username>" >&2
    exit 1
fi
case "$TARGET" in
    *[!A-Za-z0-9_.-]*)
        echo "Invalid username: $TARGET" >&2
        exit 1
        ;;
esac
if ! getent passwd "$TARGET" >/dev/null 2>&1; then
    echo "Unknown user: $TARGET" >&2
    exit 1
fi

TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
cat > "$TMP" <<RULES
# Installed by ShareCat install-privileged.sh
# Allows the logged-in user to create/restore the Wi-Fi Direct hotspot only.
$TARGET ALL=(root) NOPASSWD: /usr/sbin/wpa_cli, /usr/bin/ip, /usr/sbin/ip, /usr/sbin/dnsmasq, /usr/bin/kill, /bin/kill
RULES
if command -v visudo >/dev/null 2>&1; then
    visudo -cf "$TMP" >/dev/null
fi
install -m 0440 "$TMP" "$SUDOERS"
echo "Installed $SUDOERS for $TARGET"
