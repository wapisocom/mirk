# Security & Privacy

Mirk is a local-first desktop app. Your chats, project paths and provider sessions stay on
your computer. This document explains what Mirk stores, what leaves your machine, and how
to report a vulnerability.

## What stays on your computer

| Data | Where | Notes |
| --- | --- | --- |
| Chat history, tasks, imported sessions | `~/.mirk/mirk.db` (SQLite) | Only readable by your user account (0600 on macOS/Linux, profile ACLs on Windows). Deleted rows are zeroed (`secure_delete`) and the WAL is truncated after deletions. |
| WebView data (Windows) | `%LOCALAPPDATA%\MirkStudio\WebView2` | Theme and UI preferences only. |
| Provider sign-ins (Claude Code, Codex, Gemini CLI, Antigravity) | Each tool's own folder (`~/.claude`, `~/.codex`, `~/.gemini`, …) | Mirk never copies, uploads or logs these tokens. It reads them only to check sign-in status and limits. |

- **Disconnecting a provider** removes every chat history imported from it from the Mirk
  database. The original files of that tool are not touched.
- **Secrets are redacted before storage.** Imported transcripts and SDK replies go through
  a redactor that removes API keys and tokens (OpenAI/Anthropic `sk-…`, GitHub, GitLab,
  Slack, npm, Hugging Face, PyPI, Stripe, AWS key ids, Google OAuth tokens, JWTs),
  `password=` / `api_key:` style values, `Authorization: Bearer|Basic` credentials and PEM
  private keys.

## What leaves your computer

Mirk itself has no telemetry, analytics or crash reporting, and the UI loads no
third-party fonts, scripts or images. The only outbound connections are:

- **The AI provider you chose to run a prompt with**, through that provider's own official
  CLI/SDK and your own account (no API keys are stored by Mirk).
- **Usage-limit checks** sent to the same provider's servers (e.g. Anthropic, Google) with
  the token that provider's CLI already holds.
- **BenchLM.ai** public model-benchmark data (no user data is sent).
- **The official Claude Code installer** (`https://claude.ai/install.ps1` / `install.sh`),
  only when you click *Install Claude Code*.
- **Ollama** on `127.0.0.1:11434`, if installed.

## Claude app chats

Mirk never reads the Claude desktop app's cookies or session storage and never talks to
claude.ai on your behalf. Regular Claude app chats are imported only from the official
export file you download yourself (Settings → Privacy → Export data); the file is parsed
locally and secrets in it are redacted before storage. Messages sent from Mirk go through
Claude Code, signed in with your own Claude account, and can be continued in the Claude
desktop app with *Open in Claude* (`claude --desktop --resume <session>`).

## Local server hardening

The desktop window talks to a small server that only listens on `127.0.0.1`. It:

- rejects requests whose `Host` is not a loopback name (blocks DNS-rebinding attacks),
- rejects cross-origin and cross-site requests, including WebSocket upgrades, so web pages
  you visit in a browser cannot read or control Mirk,
- sends a strict Content-Security-Policy and `nosniff`, `X-Frame-Options: DENY`,
  `Referrer-Policy: no-referrer` and cross-origin isolation headers.

The Windows window only displays the local app; links to other sites open in your default
browser, and `file:` / `javascript:` navigations are refused. Developer tools are disabled
in release builds.

## Publishing this repository

The repository contains no credentials. `.gitignore` excludes databases (`*.db*`), `.env`
files and the `.mirk/` folder, and CI runs a secret scan on every push. Test fixtures only
contain obviously fake tokens.

## Known limitations

- Other programs running under **your own user account** can reach `127.0.0.1` like any
  local app; protect your account with a password and keep your OS up to date.
- Provider tokens are stored by the providers' own tools, not by Mirk.
- Chats you have with the Claude or Gemini desktop apps are stored in those vendors'
  clouds; Mirk only reads what their local tools keep on disk.

## Reporting a vulnerability

Please open a private security advisory on GitHub
(**Security → Report a vulnerability**) instead of a public issue. We aim to respond
within a few days.
