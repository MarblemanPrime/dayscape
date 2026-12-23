# Security Policy

## Security Design

Dayscape is designed with a minimal attack surface:

- **Memory safety**: `#![forbid(unsafe_code)]` is enforced across the entire crate (`src/lib.rs` and `src/main.rs`).
- **No telemetry** and no third-party analytics.
- **Strict HTTPS, port, & CDN allowlisting**: Wallpaper metadata and images are fetched only over HTTPS (port 443) from `bing.com`, `bing.net`, and `bingapis.com`, with every redirect hop validated before connecting and concurrent downloads deduplicated.
- **Image & text validation**: Downloaded payloads are streamed with strict size limits and magic-byte header verification before being saved. Remote feed metadata strips ANSI/terminal escape sequences, control characters, and Unicode bidi overrides.
- **Path confinement, ownership, & private permissions**: State files and cache lookups are bounded, reject symlinks and path traversal sequences, and live in `0700` directories verified to be owned by the current user. Control sockets are acquired atomically without unlinking live instances and restricted to `0600`.
- **Safe desktop integration**: External URL opening and parsed links enforce `https://` on `bing.com` / `*.bing.com`; wallpaper subprocesses run with 5s timeouts; desktop scripting and `.desktop` entries escape special characters (including `%` field codes and control characters) and write atomically.
- **Isolated tray binary & minimal dependencies**: `dayscape-tray` links no GTK4/libadwaita/GLib libraries; builds also support `--no-default-features` for headless environments. Sibling executable resolution checks ownership and non-world-writable permissions.
- **Automated auditing**: CI runs `cargo audit`, `cargo test --locked`, `cargo test --no-default-features --locked`, `cargo clippy --all-targets -- -D warnings`, and `bash -n install.sh uninstall.sh` on every push and pull request.

## Reporting a Vulnerability

If you discover a security issue, please report it privately using **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab) rather than opening a public issue.

Please include:

- A description of the vulnerability and its potential impact.
- Steps to reproduce or a proof of concept.
- Your OS, desktop environment, and Dayscape version.
