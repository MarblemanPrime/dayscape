#!/usr/bin/env bash
set -euo pipefail

PREFIX="${HOME}/.local"
PURGE=false

usage() {
    cat <<EOF
Uninstall Dayscape.

Usage:
  ./uninstall.sh [options]

Options:
  --prefix <dir>   Remove binary from <dir>/bin (default: ~/.local)
  --purge          Also delete config and cached wallpapers/thumbnails
  -h, --help       Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)
            if [[ $# -lt 2 ]]; then
                echo "Error: --prefix requires a directory argument." >&2
                exit 1
            fi
            PREFIX="$2"
            shift 2
            ;;
        --purge)
            PURGE=true
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

CONFIG_HOME="${XDG_CONFIG_HOME:-${HOME}/.config}"
DATA_HOME="${XDG_DATA_HOME:-${HOME}/.local/share}"

if [[ -x "${PREFIX}/bin/dayscape" ]]; then
    "${PREFIX}/bin/dayscape" quit >/dev/null 2>&1 || true
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now dayscape.timer >/dev/null 2>&1 || true
fi

rm -f "${PREFIX}/bin/dayscape"
rm -f "${PREFIX}/bin/dayscape-tray"
rm -f "${DATA_HOME}/applications/io.github.marblemanprime.Dayscape.desktop"
rm -f "${DATA_HOME}/applications/dayscape.desktop"
rm -f "${DATA_HOME}/icons/hicolor/scalable/apps/io.github.marblemanprime.Dayscape.svg"
rm -f "${DATA_HOME}/icons/hicolor/scalable/apps/dayscape.svg"
rm -f "${CONFIG_HOME}/autostart/dayscape.desktop"
rm -f "${CONFIG_HOME}/systemd/user/dayscape.service"
rm -f "${CONFIG_HOME}/systemd/user/dayscape.timer"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

if [[ "$PURGE" == true ]]; then
    rm -rf "${CONFIG_HOME}/dayscape"
    rm -rf "${DATA_HOME}/dayscape"
    echo "Removed binary, desktop integration, systemd units, config, and cached wallpapers."
else
    echo "Removed binary, desktop integration, and systemd units (kept config and cached wallpapers)."
fi

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DATA_HOME}/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -q -t "${DATA_HOME}/icons/hicolor" >/dev/null 2>&1 || true
fi
