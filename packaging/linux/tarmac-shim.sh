#!/bin/sh
# Tarmac launcher and legacy Electron hook/statusLine command shim (0.3.0 / 0.4.0).
# Scheduled for removal in 0.5.0 once users migrate hooks via the onboarding card.
set -eu

SELF_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if [ "${ELECTRON_RUN_AS_NODE:-}" = "1" ] && [ "$#" -ge 1 ]; then
    case "$1" in
        *cli.cjs)
            shift
            exec "$SELF_DIR/tarmac" "$@"
            ;;
    esac
fi

exec "$SELF_DIR/tarmac-app" "$@"
