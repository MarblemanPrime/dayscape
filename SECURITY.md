# Security Policy

## Security Design

Dayscape is designed with a minimal attack surface:

- **Memory safety**: `#![forbid(unsafe_code)]` is enforced across the entire crate (`src/lib.rs` and `src/main.rs`).
- **No telemetry** and no third-party analytics.
- **Strict HTTPS, port, & CDN allowlisting**: Wallpaper metadata and images are fetched only over HTTPS (port 443) from `bing.com`, `bing.net`, and `bingapis.com`, with every redirect hop validated before connecting and concurrent downloads deduplicated.
- **Image validation**: Downloaded payloads are streamed with strict size limits and magic-byte header verification before being saved.
- **Path confinement & private permissions**: Cache lookups and file operations are confined to Dayscape's `0700` XDG data directories and reject symlinks and path traversal sequences.
- **Safe desktop integration**: External URL opening enforces `https://` on `bing.com` / `*.bing.com`; desktop scripting and `.desktop` entries escape special characters and write atomically.
- **Private config/library permissions**: State files and the IPC control socket are created atomically with `0600` permissions on Unix.
- **Automated auditing**: CI runs `cargo audit`, `cargo test --locked`, `cargo clippy --all-targets -- -D warnings`, and `bash -n install.sh uninstall.sh` on every push and pull request.

## Reporting a Vulnerability

If you discover a security issue, please report it privately using **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab) rather than opening a public issue.

Please include:

- A description of the vulnerability and its potential impact.
- Steps to reproduce or a proof of concept.
- Your OS, desktop environment, and Dayscape version.
