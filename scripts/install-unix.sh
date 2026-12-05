#!/bin/sh
# Install or safely update WING PhotoVault CLI (`wingpv`) into the current user's local directories.
# Supports FreeBSD, Linux, and macOS without root privileges.
#
# Layout:
#   Binaries : ~/.local/bin/wingpv
#   Config   : ${XDG_CONFIG_HOME:-~/.config}/wing-photovault/wing-photovault.toml
#   Data/DB  : ${XDG_DATA_HOME:-~/.local/share}/wing-photovault/wing-photovault.db
#   Backups  : ${XDG_DATA_HOME:-~/.local/share}/wing-photovault/backups/
#
# Usage:
#   ./scripts/install-unix.sh [--skip-build]

set -eu

SKIP_BUILD=0
for arg in "$@"; do
    case "$arg" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            echo "Usage: $0 [--skip-build]"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REPO_ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"

BIN_DIR="$HOME/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/wing-photovault"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/wing-photovault"
BACKUP_DIR="$DATA_DIR/backups"

PROD_CLI="$BIN_DIR/wingpv"
PROD_CONFIG="$CONFIG_DIR/wing-photovault.toml"

echo "=== WING PhotoVault Unix Installer / Updater ==="
echo "Repository : $REPO_ROOT"
echo "Binary dir : $BIN_DIR"
echo "Config dir : $CONFIG_DIR"
echo "Data dir   : $DATA_DIR"
echo ""

mkdir -p "$BIN_DIR" "$CONFIG_DIR" "$DATA_DIR" "$BACKUP_DIR"

# 1. Auto-backup existing production DB before replacing binaries
if [ -x "$PROD_CLI" ] && [ -f "$PROD_CONFIG" ]; then
    echo "[1/4] Taking automatic WAL-safe snapshot of existing production DB..."
    if ! "$PROD_CLI" --config "$PROD_CONFIG" db backup && ! "$PROD_CLI" --config "$PROD_CONFIG" db-backup; then
        echo "Warning: pre-update db backup failed (DB may not be initialized yet). Continuing." >&2
    fi
else
    echo "[1/4] No existing production DB/config detected (fresh install)."
fi

# 2. Build release binary unless --skip-build
if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "[2/4] Building release CLI (wingpv)..."
    (cd "$REPO_ROOT" && cargo build --release -p wing-photovault-cli)
else
    echo "[2/4] Skipping cargo build (--skip-build)."
fi

BUILT_CLI="$REPO_ROOT/target/release/wingpv"
if [ ! -f "$BUILT_CLI" ]; then
    echo "Error: built binary not found: $BUILT_CLI" >&2
    exit 1
fi

# 3. Install atomically
echo "[3/4] Installing wingpv to $PROD_CLI..."
TMP_BIN="$BIN_DIR/.wingpv.install.$$"
cp "$BUILT_CLI" "$TMP_BIN"
chmod 755 "$TMP_BIN"
mv -f "$TMP_BIN" "$PROD_CLI"

# 4. Smoke check
echo "[4/4] Verifying installed binary..."
"$PROD_CLI" --version

if [ -f "$PROD_CONFIG" ]; then
    "$PROD_CLI" --config "$PROD_CONFIG" db status || true
else
    echo ""
    echo "Next step for first-time production setup:"
    echo "  1. Ensure \"$BIN_DIR\" is in your PATH."
    echo "  2. Run: wingpv --config \"$PROD_CONFIG\" setup"
    echo "  3. Set general.db_path = \"$DATA_DIR/wing-photovault.db\""
fi

echo ""
echo "Done."
