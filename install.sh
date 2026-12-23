#!/usr/bin/env bash
set -euo pipefail

PREFIX="${HOME}/.local"
ENABLE_AUTOSTART=false
INSTALL_DEPS=false
ENABLE_SYSTEMD_TIMER=false

usage() {
    cat <<EOF
Install Dayscape across Linux distributions.

Usage:
  ./install.sh [options]

Options:
  --prefix <dir>     Install binary into <dir>/bin (default: ~/.local)
  --autostart        Enable login autostart (minimized to system tray)
  --systemd-timer    Install and enable a systemd --user daily timer
  --install-deps     Attempt to install GTK4/libadwaita build deps via system package manager
  -h, --help         Show this help message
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
        --autostart)
            ENABLE_AUTOSTART=true
            shift
            ;;
        --systemd-timer)
            ENABLE_SYSTEMD_TIMER=true
            shift
            ;;
        --install-deps)
            INSTALL_DEPS=true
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

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

if [[ -d "${HOME}/.cargo/bin" && ":$PATH:" != *":${HOME}/.cargo/bin:"* ]]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

run_privileged() {
    if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    elif command -v doas >/dev/null 2>&1; then
        doas "$@"
    else
        echo "Error: root privileges required to install packages (install sudo or run as root)." >&2
        exit 1
    fi
}

install_system_deps() {
    echo "==> Detecting package manager to install GTK4 and libadwaita build dependencies..."
    if command -v apt-get >/dev/null 2>&1; then
        run_privileged apt-get update
        run_privileged apt-get install -y libgtk-4-dev libadwaita-1-dev pkg-config build-essential
    elif command -v dnf >/dev/null 2>&1; then
        run_privileged dnf install -y gtk4-devel libadwaita-devel pkgconf-pkg-config gcc
    elif command -v pacman >/dev/null 2>&1; then
        run_privileged pacman -S --needed --noconfirm gtk4 libadwaita pkgconf base-devel
    elif command -v zypper >/dev/null 2>&1; then
        run_privileged zypper --non-interactive install gtk4-devel libadwaita-devel pkg-config gcc
    elif command -v xbps-install >/dev/null 2>&1; then
        run_privileged xbps-install -Sy gtk4-devel libadwaita-devel pkg-config base-devel
    elif command -v apk >/dev/null 2>&1; then
        run_privileged apk add --no-cache gtk4.0-dev libadwaita-dev pkgconf build-base
    else
        echo "Error: unsupported package manager. Install GTK4 and libadwaita dev packages manually." >&2
        exit 1
    fi
}

if [[ "$INSTALL_DEPS" == true ]]; then
    install_system_deps
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: Rust 'cargo' was not found. Install Rust via https://rustup.rs (or your distro package) and re-run." >&2
    exit 1
fi

if ! command -v pkg-config >/dev/null 2>&1 || ! pkg-config --exists gtk4 libadwaita-1; then
    DISTRO_ID="linux"
    if [[ -r /etc/os-release ]]; then
        # shellcheck disable=SC1091
        DISTRO_ID="$(. /etc/os-release && printf '%s' "${ID:-linux}")"
    fi
    cat >&2 <<EOF
Error: GTK4 and libadwaita development headers are required to build (detected distro: ${DISTRO_ID}).
Re-run with --install-deps, or install manually:
  Ubuntu / Debian / Mint / Pop!_OS:
    sudo apt install libgtk-4-dev libadwaita-1-dev pkg-config build-essential
  Fedora / RHEL / Rocky / Alma:
    sudo dnf install gtk4-devel libadwaita-devel pkgconf-pkg-config gcc
  Arch / Manjaro / EndeavourOS:
    sudo pacman -S gtk4 libadwaita pkgconf base-devel
  openSUSE Tumbleweed / Leap:
    sudo zypper install gtk4-devel libadwaita-devel pkg-config gcc
  Void Linux:
    sudo xbps-install -S gtk4-devel libadwaita-devel pkg-config base-devel
  Alpine Linux:
    sudo apk add gtk4.0-dev libadwaita-dev pkgconf build-base
  Gentoo:
    sudo emerge gui-libs/gtk gui-libs/libadwaita virtual/pkgconfig
  NixOS / Nix:
    nix build .#default  (or nix develop)
EOF
    exit 1
fi

echo "==> Building release binary..."
cargo build --release --locked

BIN_DIR="${PREFIX}/bin"
BIN_PATH="${BIN_DIR}/dayscape"
echo "==> Installing binaries to ${BIN_DIR}..."
mkdir -p "$BIN_DIR"
install -m 755 "target/release/dayscape" "$BIN_PATH"
install -m 755 "target/release/dayscape-tray" "${BIN_DIR}/dayscape-tray"

echo "==> Installing desktop launcher and icon..."
"$BIN_PATH" install-desktop

CONFIG_HOME="${XDG_CONFIG_HOME:-${HOME}/.config}"

if [[ "$ENABLE_AUTOSTART" == true ]]; then
    AUTOSTART_DIR="${CONFIG_HOME}/autostart"
    AUTOSTART_FILE="${AUTOSTART_DIR}/dayscape.desktop"
    mkdir -p "$AUTOSTART_DIR"
    QUOTED_BIN="$BIN_PATH"
    if [[ "$QUOTED_BIN" =~ [[:space:]\"\`\$\\] ]]; then
        QUOTED_BIN="${QUOTED_BIN//\\/\\\\}"
        QUOTED_BIN="${QUOTED_BIN//\"/\\\"}"
        QUOTED_BIN="${QUOTED_BIN//\$/\\\$}"
        QUOTED_BIN="${QUOTED_BIN//\`/\\\`}"
        QUOTED_BIN="\"${QUOTED_BIN}\""
    fi
    cat > "$AUTOSTART_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=Dayscape
Comment=Daily desktop wallpapers for Linux
Exec=${QUOTED_BIN} --minimized
Icon=io.github.marblemanprime.Dayscape
Terminal=false
Categories=Utility;DesktopSettings;GTK;
StartupNotify=false
StartupWMClass=io.github.marblemanprime.Dayscape
X-GNOME-Autostart-enabled=true
EOF
    echo "==> Enabled autostart at ${AUTOSTART_FILE}"
fi

if [[ "$ENABLE_SYSTEMD_TIMER" == true ]]; then
    if command -v systemctl >/dev/null 2>&1; then
        UNIT_DIR="${CONFIG_HOME}/systemd/user"
        mkdir -p "$UNIT_DIR"
        SYS_BIN="$BIN_PATH"
        if [[ "$SYS_BIN" =~ [[:space:]\"\\] ]]; then
            SYS_BIN="${SYS_BIN//\\/\\\\}"
            SYS_BIN="${SYS_BIN//\"/\\\"}"
            SYS_BIN="\"${SYS_BIN}\""
        fi
        SERVICE_TPL="$(<packaging/systemd/dayscape.service)"
        printf '%s\n' "${SERVICE_TPL//@BIN_PATH@/${SYS_BIN}}" > "${UNIT_DIR}/dayscape.service"
        cp packaging/systemd/dayscape.timer "${UNIT_DIR}/dayscape.timer"
        systemctl --user daemon-reload
        systemctl --user enable --now dayscape.timer
        echo "==> Enabled systemd user timer at ${UNIT_DIR}/dayscape.timer"
    else
        echo "Warning: systemctl not found; skipping --systemd-timer setup." >&2
    fi
fi

DATA_HOME="${XDG_DATA_HOME:-${HOME}/.local/share}"
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DATA_HOME}/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -q -t "${DATA_HOME}/icons/hicolor" >/dev/null 2>&1 || true
fi

if [[ ":$PATH:" != *":${BIN_DIR}:"* ]]; then
    echo ""
    echo "Note: ${BIN_DIR} is not currently in your PATH."
    echo "Add it to your shell profile: export PATH=\"${BIN_DIR}:\$PATH\""
fi

echo ""
echo "Installation complete!"
echo "  Run GUI + tray:  ${BIN_PATH}"
echo "  Run minimized:   ${BIN_PATH} --minimized"
echo "  CLI help:        ${BIN_PATH} --help"
