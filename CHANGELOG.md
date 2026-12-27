# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versioning: [SemVer](https://semver.org/)
(pre-1.0: minor versions may contain breaking changes).

## [Unreleased]

## [0.8.2] - 2026-12-27

### Added
- **Token saver** (*On* by default, *Strong*, *Off*) next to the message box:
  - Long chats with Claude Code and Codex are summed up by the tool itself at about 200,000 tokens. A size that
    you have set in the tool's own settings stays.
  - The Judge reads with Claude without tools, which made the start of such a call about nine times smaller.
  - Corrections after the Judge go on in the session of the answer with only the findings, and remarks of low
    weight alone cause no further round.
  - A session that goes on gets only the new commands of the terminal.
  - *Strong* also chooses cheaper models, asks for short answers, and trusts passing tests instead of the
    automatic Judge for small changes.
- Token counts for each answer, for a chat and for the last 30 days (*Providers*), by purpose and model;
  `GET /api/v1/tokens` and `GET /api/v1/threads/:id/tokens`. Tools that report no numbers are not counted.

### Changed
- The database has a new version (11). Mirk 0.8.1 and older cannot open it any more.
- *Compact* is now *Summarize this chat now* in the menu of the token saver.

## [0.8.1] - 2026-12-26

### Added
- *Connect* shows the questions of ssh (password, passphrase, one-time code, unknown computer) and leaves a key
  of its own on the other computer after a sign-in with a password.

### Fixed
- Open chats and the task list show what is new at once.
- A key whose path ssh cuts is found, and an ssh that hangs is ended.

## [0.8.0] - 2026-12-26

### Added
- *Connect*: chats that work on another computer over your own ssh.
- The task list of the agent in the *Workflow* tab, while it works.

### Changed
- An answer says when a test failed or the Judge asks for changes, instead of counting as finished.

## [0.7.9] - 2026-12-24

### Changed
- Far less work in the background. Remote sessions look like the local chats.

## [0.7.8] - 2026-12-23

### Added
- All Claude sessions of the account in *Remote*.

## [0.7.7] - 2026-12-23

### Added
- Remote sessions in a list like the local chats; accounts are connected in *Providers*.

## [0.7.6] - 2026-12-23

### Added
- Claude, Codex and Antigravity chats run in the tool's own sessions with its own sign-in.

## [0.7.5] - 2026-12-22

### Added
- Cloud chats, and automatic setup of the tools that are missing.

### Changed
- A much faster app. CI never publishes unsigned Windows programs.

## [0.7.4] - 2026-12-22

### Fixed
- Dependable routing, chat turns, stops and tool runs; drafts are kept.

## [0.7.3] - 2026-12-21

### Added
- Cloud sessions inside Mirk; packaging for the Microsoft Store and winget.

### Fixed
- Studio waits for the local service and explains a failed start.

## [0.7.2] - 2026-12-21

### Added
- *Local* and *Cloud* tabs for the chat history. Windows programs are signed from this version on.

## [0.7.1] - 2026-12-21

### Fixed
- Live terminal output no longer makes chat replies get lost.

## [0.7.0] - 2026-12-21

### Added
- Devsly skills with one-click install, WHOIS/DNS/IP lookups, a Judge with rubric scores and graded findings,
  and a Live Stage that shows real work.

### Fixed
- Provider setup on Windows, honest diffs of a turn, maths goes to deep reasoning.

## [0.6.0 - 0.6.9] - 2026-12-18

### Added
- Morse API agent, terminal dock with live output, context compaction, Auto-Finish, workspace permissions,
  and queue controls.

## [0.5.0] - 2026-12-08

### Added
- Self-calibrating router, relays of several models, the Judge, and history sync with the installed tools.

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

[Unreleased]: https://github.com/wapisocom/mirk/compare/v0.8.2...HEAD
[0.8.2]: https://github.com/wapisocom/mirk/compare/v0.8.1...v0.8.2
[0.4.0]: https://github.com/wapisocom/mirk/compare/v0.3.1...v0.4.0
