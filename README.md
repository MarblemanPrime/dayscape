# Dayscape

[![CI](https://github.com/MarblemanPrime/dayscape/actions/workflows/ci.yml/badge.svg)](https://github.com/MarblemanPrime/dayscape/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](src/lib.rs)

A fast, lightweight daily desktop wallpaper app for Linux built in **Rust** with **GTK4**, **libadwaita**, and a responsive **StatusNotifierItem** system tray icon.

Dayscape automatically fetches the daily Bing Image of the Day in UHD directly onto your machine, displays full photo descriptions and photographer attribution, caches your wallpaper history for offline use, and works across major Linux distributions and desktop environments — with zero telemetry, ads, or nagging.

> [!NOTE]
> This project is **100% vibe-coded** — designed, written, and iterated end-to-end with AI assistance under human direction and tested on Linux. Please review the source code yourself before running it in sensitive or high-assurance environments.

## Features

- **Daily UHD Wallpapers**: Fetches Bing Image of the Day in UHD (with automatic fallback to `HPImageArchive.aspx`), respects Bing's downloadable wallpaper (`wp`) flag, validates HTTPS/CDN allowlists on every redirect, and checks image magic bytes.
- **Pure-Rust Headless Tray Daemon (`dayscape-tray`) + On-Demand GUI**:
  - `dayscape --minimized` (or `dayscape-tray` directly) runs as a pure-Rust `ksni` + `ureq` tray daemon with **zero GTK4/libadwaita/Vulkan/GLib linked or loaded**, zero idle polling timers, and zero retained TLS buffers.
  - Spawns the GUI window (`dayscape --window`) only when opened; closing the window reclaims 100% of GUI memory immediately.
  - Can also be built headless without GTK4/libadwaita via `cargo build --release --no-default-features`.
  - Instant menu opening on left-click (`ItemIsMenu = true`, no double-click delay on GNOME/Ubuntu AppIndicator).
  - Middle-click opens the main window; non-blocking coalesced D-Bus updates keep interactions snappy.
  - Quick actions for **Next Wallpaper**, **Previous Wallpaper**, **Refresh Now**, **Learn More About This Photo**, **Daily Auto-Refresh**, and **Quit**.
- **GTK4 + libadwaita UI**:
  - **Home**: High-resolution wallpaper preview (decoded asynchronously off the main thread), Previous/Next stepping, pip indicators, `Set as Wallpaper`, `Save Copy…`, photo description, photographer copyright, `Learn More on Bing`, and `Bing Homepage Quiz` links.
  - **Library**: Browse recent daily wallpapers with scaled thumbnails, or toggle **Downloaded** for offline browsing.
  - **Settings**: Daily auto-refresh toggle, region/market selector, wallpaper fit mode, lock screen sync, login autostart (`--minimized`), and cache size pruning.
- **Smart Caching & Prefetch**: Bidirectional background prefetching for instant Next/Previous switching, LRU cache pruning, and orphaned thumbnail cleanup.
- **No Notifications / No Telemetry**: Quiet background operation with no desktop notification spam and zero tracking.

## Supported Distros & Desktop Environments

- **Distributions**: Tested on Ubuntu; built and tested in CI against **Fedora**, **Arch Linux**, and **Debian Testing**. Compatible with **Ubuntu / Debian / Mint / Pop!_OS**, **Fedora / RHEL / Rocky / Alma**, **Arch / Manjaro / EndeavourOS**, **openSUSE**, **Void Linux**, **Alpine Linux**, **Gentoo**, and **NixOS** (GTK 4.10+ and libadwaita 1.4+, with Flatpak/Snap sandbox-aware tray support).
- **Desktop Environments & Window Managers**:
  - **GNOME** (including Ubuntu, Budgie, Unity, Pantheon) — fast in-process atomic `gio::Settings` with `gsettings` CLI fallback (plus optional lock screen sync)
  - **KDE Plasma** (5 & 6) — `plasma-apply-wallpaperimage` with `qdbus6` / `qdbus-qt6` / `qdbus-qt5` / `qdbus` fallback
  - **XFCE** — `xfconf-query` (`/last-image` + `/image-style`)
  - **COSMIC** — native RON config at `~/.config/cosmic/com.system76.CosmicBackground/v1/all`
  - **Cinnamon / MATE / LXQt / LXDE / Deepin** — native `gsettings`, `pcmanfm-qt`, `pcmanfm`, and `qdbus` backends
  - **Wayland Compositors** (Hyprland, Sway, Niri, River, Wayfire, Labwc, Weston) — `swww`, `awww`, `hyprpaper`, `swaymsg`, `wbg`, `swaybg`
  - **X11 Window Managers** (i3, bspwm, Openbox, Awesome, dwm, XMonad) — `feh`, `nitrogen`, `xwallpaper`, `hsetroot`

## Easy Install

Clone and run `./install.sh` (pass `--install-deps` to auto-install GTK4/libadwaita dev packages via `apt`, `dnf`, `pacman`, `zypper`, `xbps-install`, or `apk`):

```bash
git clone https://github.com/MarblemanPrime/dayscape.git
cd dayscape
./install.sh --install-deps
```

Optional flags:

```bash
# Also enable login autostart (minimized to tray)
./install.sh --autostart

# Also enable a daily systemd --user timer (great for tiling WMs / headless CLI updates)
./install.sh --systemd-timer

# Install to a custom prefix (e.g. /usr/local)
sudo ./install.sh --prefix /usr/local
```

### NixOS / Nix Flake

```bash
nix run github:MarblemanPrime/dayscape
# or locally:
nix build .#default
```

### Arch Linux (`PKGBUILD`)

```bash
cd packaging/arch && makepkg -si
```

### Uninstall

```bash
./uninstall.sh         # keep config & cached wallpapers
./uninstall.sh --purge # remove everything including config & cache
```

## Usage

Launch the GUI and system tray:

```bash
dayscape
```

Start hidden in the system tray:

```bash
dayscape --minimized
```

### CLI Subcommands

```bash
# Download and apply today's wallpaper (or use --dry-run to download without applying)
dayscape apply
dayscape apply --dry-run

# Cycle to next / previous wallpaper
dayscape next
dayscape prev

# Show distro, display session, desktop environment, config, and cache stats
dayscape status

# Install desktop launcher (.desktop) and SVG icon into ~/.local/share
dayscape install-desktop

# Stop the background system tray daemon if running
dayscape quit
```

## Development & Testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for more details.

## Paths

- Config: `~/.config/dayscape/config.toml`
- Downloaded UHD wallpapers & thumbnails: `~/.local/share/dayscape/`
- Autostart entry (when enabled): `~/.config/autostart/dayscape.desktop`
- User systemd units (when `--systemd-timer` used): `~/.config/systemd/user/dayscape.{service,timer}`

## Disclaimer & Image Copyright

Dayscape is an **unofficial, independent open-source project**. It is **not** affiliated with, endorsed by, or sponsored by Microsoft or Bing.

All wallpaper images remain the copyright of their respective photographers, agencies, and owners. Dayscape does **not** bundle, mirror, host, or redistribute any wallpaper images — it fetches them directly onto your own computer from Bing's servers strictly for **personal, non-commercial desktop wallpaper use**, while displaying the original attribution and links.

## License

Licensed under either of:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this repository by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
