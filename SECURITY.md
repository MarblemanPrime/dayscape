# Security Policy

## Security Design

Dayscape is designed with a minimal attack surface:

- **No telemetry** and no third-party analytics.
- **Strict HTTPS & CDN allowlisting**: Wallpaper metadata and images are fetched only over HTTPS from allowlisted Bing/Microsoft CDN domains, with redirect hops validated individually before connecting.
- **Image validation**: Downloaded payloads are streamed with strict size limits and magic-byte header verification before being saved.
- **Path confinement**: Cache lookups and file operations are confined to Dayscape's XDG data directories and reject symlinks and path traversal sequences.
- **Safe desktop integration**: URL opening enforces an `http`/`https` scheme allowlist; desktop scripting and `.desktop` entries escape special characters.
- **Private config/library permissions**: State files are created atomically with `0600` permissions on Unix.
- **Automated auditing**: CI runs `cargo audit` on every push and pull request.

## Reporting a Vulnerability

If you discover a security issue, please report it privately using **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab) rather than opening a public issue.

Please include:

- A description of the vulnerability and its potential impact.
- Steps to reproduce or a proof of concept.
- Your OS, desktop environment, and Dayscape version.
