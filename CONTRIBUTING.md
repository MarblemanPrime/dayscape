# Contributing to Dayscape

Thanks for your interest in contributing to Dayscape!

## Prerequisites

- Rust stable toolchain (edition 2024)
- GTK 4.10+ and libadwaita 1.4+ development headers (`pkg-config`)

You can install build dependencies on common Linux distributions with `./install.sh --install-deps`, or enter a reproducible shell with `nix develop`.

## Development Checks

Before opening a pull request, please make sure the following checks pass:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Pull Request Guidelines

- Keep changes focused and well-tested.
- Add unit or integration tests for new logic or bug fixes.
- Do **not** commit copyrighted wallpaper images into the repository.
- Maintain compatibility with Wayland, X11, and multiple Linux desktop environments.
- Never introduce telemetry, tracking, or unnecessary network calls.
