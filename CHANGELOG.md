# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versioning: [SemVer](https://semver.org/)
(pre-1.0: minor versions may contain breaking changes).

## [Unreleased]

## [0.4.1] - 2026-12-07

### Fixed
- Studio chat execution, handoff context and project reattachment.
- Output digest is hex-encoded explicitly (sha2 0.11 has no `LowerHex`).

### Changed
- Dependencies: rusqlite 0.43, sha2 0.11; CI actions bumped (setup-node v7, upload-artifact v7).
- CI: Windows smoke job that builds and starts the real binaries.
- Documentation: Markdown is English-only.

## [0.4.0] - 2026-12-07

### Added
- CI workflow (`ci.yml`) on pull requests and pushes: rustfmt, clippy `-D warnings`, `cargo test --locked`
  on Linux/macOS/Windows, UI syntax check, cargo-audit, cargo-deny, gitleaks.
- Release workflow gated on CI, building with `--locked`, publishing `SHA256SUMS` and build-provenance
  attestations; least-privilege job permissions.
- `deny.toml`, `rust-toolchain.toml`, `rustfmt.toml`, `.editorconfig`, Dependabot config, CODEOWNERS template,
  issue and pull-request templates, CONTRIBUTING and this changelog.
- Accessibility improvements in the Studio UI: AA text contrast, global focus indicators, modal focus
  management, ARIA roles/labels and live regions, reduced-motion support, keyboard access for interactive rows.

- One-click provider connection: `POST /api/v1/providers/:id/connect` runs install, sign-in and
  verification as a background job (`GET /api/v1/providers/:id/job` with phases
  `installing` / `signing_in` / `verifying` / `done` / `failed`, `DELETE` cancels it and ends the
  sign-in process). Local mode only (hub: 403), one flow per provider (409). Finishing a sign-in
  forces model discovery for that provider; the 10 s limit now applies only to refreshes a person triggers.
- Provider listing carries the three-state sign-in (`auth_state`: authenticated / not_authenticated /
  unknown), `needs_setup`, `model_hint`; install / sign-in answers carry `next_step`. No account
  identity is ever returned.
- Studio: Connect shows the real job phases (Installing…, Waiting for sign-in…, Verifying…,
  Connected · N models) with cancel and retry; identity badges (Not installed / Needs sign-in /
  Signed in / Status unknown — usable); Gemini models are marked "From Gemini CLI" and an old CLI
  shows "Update Gemini CLI to list all models".

### Changed
- Installers are pinned to a release tag, use `--locked`, verify SHA256 checksums of downloaded binaries,
  no longer install Rust without confirmation, and are in English.
- README, SECURITY.md and docs now describe the implemented behavior and mark planned or stub components
  (Tauri packaging, PostgreSQL, Devsly OAuth/MCP, SDK dispatcher, signed approvals) as such; the
  self-assigned "97.6/100" and "WCAG AAA / 100/100" scores were withdrawn.
- Workspace license identifier is now the explicit SPDX `GPL-3.0-only`; added repository metadata, a release
  profile (thin LTO, stripped) and clippy lint settings.
- `.gitleaks.toml` allow-lists are scoped to source paths instead of the whole repository.
- `apps/studio/src-tauri/tauri.conf.json` (unused scaffold): version aligned to the workspace, CSP aligned to
  the daemon's policy, bundling disabled.

### Security
- Provider install / sign-in no longer asks for a confirmation dialog or `X-Mirk-Confirm`; instead they are
  local-mode only, locked per provider and audit-logged (see SECURITY.md). Disconnecting a provider no longer
  deletes its imported chats.
- Documented known limitations: unauthenticated hub/tunnel, unsigned approvals, best-effort redaction.
  Fixes for these are tracked in `MIRK_ANALIZ_RAPORU.md`.

## [0.3.1]
- Claude app integration: native Claude Code install, session resume, open in Claude Desktop, Claude export import.

## [0.3.0]
- Security hardening, English UI, code block copy, Windows icon and version info.

## [0.2.2]
- Disconnect removes imported histories, desktop app detection, reconnect fix, model usage limits.

## [0.2.1]
- Replace stale background instance, reliable window controls.

## [0.2.0]
- Native frameless desktop window, company SDK connections, real sessions.

[Unreleased]: https://github.com/wapisocom/mirk/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/wapisocom/mirk/compare/v0.3.1...v0.4.0
