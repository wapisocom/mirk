# Contributing to Mirk

Thanks for helping. Mirk is pre-1.0; please open an issue before large changes.

## Security issues

Do **not** open a public issue for vulnerabilities. Follow [SECURITY.md](./SECURITY.md).

## Development setup

The Rust toolchain is pinned in `rust-toolchain.toml` (rustup installs it automatically).

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
node --check apps/studio/public/app.js     # if you touched the UI
cargo run -p mirk-cli                      # launches the local daemon and UI
```

CI runs exactly these checks (plus `cargo audit`, `cargo deny` and a gitleaks scan) on every pull request.
Keep `Cargo.lock` committed and builds `--locked`.

## Guidelines

- No `unsafe` (the workspace forbids it). Avoid `unwrap`/`expect` in non-test code.
- Add or update tests for behavior changes; the state machine and queue have end-to-end tests.
- Do not add secrets, real tokens or personal paths to code, fixtures or docs. Test fixtures must use
  obviously fake values.
- UI changes (`apps/studio/public`): no third-party scripts/fonts (the CSP forbids them); escape every
  interpolated value with `escapeHtml`; keep keyboard access, visible focus, ARIA labels and
  `prefers-reduced-motion` support; text contrast must meet WCAG 2.1 AA (4.5:1).
- Documentation must describe what is implemented. Mark anything not yet working as planned.
  Do not add self-assigned scores.
- Update `CHANGELOG.md` for user-visible changes.
- All Markdown files in this repository are written in English. Do not add Turkish (or any other
  non-English) `.md` files; keep working notes and analysis reports out of the repository.

## Pull requests

Use the PR template. Keep PRs focused; explain security impact for anything touching authentication,
command execution, paths, networking or stored data.

## Releases (maintainers)

1. Bump `version` in the root `Cargo.toml` (and the default `MIRK_VERSION` in `scripts/install.sh` /
   `scripts/install.ps1`, and the tag in the README install commands), update `CHANGELOG.md`.
2. Tag `vX.Y.Z` on `main`. The release workflow verifies the tag matches `Cargo.toml`, runs the CI gate,
   builds with `--locked`, and publishes binaries, `SHA256SUMS` and a provenance attestation.

## License

By contributing you agree that your contributions are licensed under GPL-3.0-only (see LICENSE).
