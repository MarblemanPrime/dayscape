# Security Policy

## Security Design

Dayscape is designed with a minimal attack surface:

- **Memory safety & panic hygiene**: `#![forbid(unsafe_code)]` is enforced crate-wide alongside Clippy denials for `unwrap_used`, `expect_used`, `dbg_macro`, and `todo` in production code.
- **No telemetry** and no third-party analytics.
- **Strict HTTPS, port, DNS-rebinding/SSRF, & CDN allowlisting**: Wallpaper metadata and images are fetched only over HTTPS (port 443, `rustls` + `ring`) from `bing.com`, `bing.net`, and `bingapis.com`, with strict RFC 1123 hostname validation (rejecting backslashes and malformed labels) on every redirect hop. A custom resolver blocks loopback, RFC 1918 private, link-local/IMDS (`169.254.0.0/16`), CGNAT, unique-local/link-local IPv6, and IPv4-mapped IPv6 addresses right before connect.
- **Image, length, & text validation**: Declared `Content-Length` bounds are enforced before reading bodies, truncated transfers are rejected before caching, and payloads undergo magic-byte header verification. Remote and persisted feed metadata strip ANSI/terminal escape sequences, control characters, and Unicode bidi overrides.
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
