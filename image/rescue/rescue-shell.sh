#!/bin/sh
# Tiaki OS offline rescue console (runs inside rescue initramfs with zero network and zero AI model).
set -u

echo "============================================================"
echo "  Tiaki OS Offline Rescue Console"
echo "  No network or AI model required."
echo "============================================================"
echo ""

STATE_DIR="${TIAKI_HOME:-/state}"

if [ -x /usr/local/bin/agentd ]; then
    echo "--- Generation status ($STATE_DIR) ---"
    TIAKI_HOME="$STATE_DIR" /usr/local/bin/agentd generation status 2>&1 || true
    echo ""
    echo "--- Staged generations ---"
    TIAKI_HOME="$STATE_DIR" /usr/local/bin/agentd generation list 2>&1 || true
    echo ""
    echo "--- Ledger verification ---"
    TIAKI_HOME="$STATE_DIR" /usr/local/bin/agentd verify 2>&1 || true
    echo ""
    echo "Recovery commands:"
    echo "  TIAKI_HOME=$STATE_DIR agentd --principal system generation rollback"
    echo "  TIAKI_HOME=$STATE_DIR agentd verify"
    echo "  poweroff -f   |   reboot -f"
else
    echo "agentd not found in rescue image; dropping to emergency shell."
fi

echo ""
exec /bin/sh
