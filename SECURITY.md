# Security & Privacy

Mirk is a local-first app (pre-1.0). Your chats, project paths and provider sessions are kept on
your computer. This document describes what Mirk stores, what leaves your machine, the
**current security limitations**, and how to report a vulnerability. It is written to match
the code; where a protection is planned but not implemented it says so.

> **Read the limitations first:** hub mode and the agent tunnel are protected by one shared
> access token only, and approval events are not signed (see
> [Known limitations](#known-limitations)). Use Mirk in its default local mode.

## What stays on your computer

| Data | Where | Notes |
| --- | --- | --- |
| Chat history, tasks, imported sessions | SQLite database `~/.mirk/mirk.db`. `mirk studio`, `mirk daemon` and `mirkd` use another file when `--db` / `MIRK_DB_PATH` is set. | File permissions are restricted to your user on macOS/Linux (0600/0700); on Windows the file inherits the profile ACLs. Deleted rows are zeroed (`secure_delete`) and the WAL is truncated after deletions. Note: deleting a chat currently removes the chat record but may leave its session/queue/transition rows in the database. |
| Numbers about your answers | In the same database | Tokens, times, model, effort, kind of work, and whether tests, the Judge or you found something wrong. No text. They stay when a chat is deleted. |
| Steps of the answers | In the same database | What the tools did for an answer: commands, names of files, searches, addresses of pages, how each step ended and how long it took. They stay as long as the chat and are deleted with it. Of commands, other tools, helpers and failed steps also what they returned, at most 8,000 characters each, for 30 days. All of it is cleaned by the redactor below before it is stored, **which does not find every secret**. What a tool read from files and pages is not kept, but a command that prints a file (such as `cat .env`) has it in its output. |
| Copy of the database from before an update | Next to the database, for example `~/.mirk/mirk.db.backup-v11-20261228T005912Z` | Made when a new version of Mirk changes the form of the database, so that you can go back. It has the same permissions as the database. **Chats that you delete in Mirk after that are still in the copy.** Mirk removes it after 30 days; you can delete it earlier. |
| Copies of changed files | Next to the database, for example `~/.mirk/mirk.db.changes`, one folder per chat | The text files that an answer changed, before and after, so that you can review them. They are **not cleaned**: a secret that stood in such a file is in the copy. What Mirk shows is cleaned. Files that Git ignores are copied only when Morse changed or deleted them itself: then the text from before is in the copy too, also of a deleted file. Of files over 1 MB (2 MB when Morse wrote them) and of files on other computers mostly only the changed lines are kept, and those are cleaned; of a new file over 1 MB only its name. Only your user can read the copies on macOS/Linux (0600/0700); on Windows they have the profile ACLs. Mirk removes them after 30 days, earlier when they take more than 1 GB, and together with the chat. Names of files and numbers of lines stay in the database with the chat. *Restore files* and *Add to the project* keep the files that they write over in the same place, also those of up to 30 days ago that you changed yourself. |
| Copies of projects for chats | `mirk-copies` in your home folder, one folder per copy | A Git worktree with the files of the project when the copy was made, also those that you had not committed. Of the files that Git ignores, `.env` and `.env.*` are copied, because the work mostly does not run without them, and what a `.worktreeinclude` file in the project names. So a copy can hold the same secrets as the project. New files that Git does **not** ignore are copied too, with anything secret in them. To compare and to bring a copy back, Mirk keeps its files, without those that Git ignores, as objects in the `.git` folder of the project, under `refs/mirk`. They are not pushed by `git push`, but `git push --mirror` sends them. A removed copy lies in `mirk-copies/.trash` for 30 days (2 days when everything was in the project), also when its chat was deleted. |
| WebView data (Windows) | `%LOCALAPPDATA%\MirkStudio\WebView2` | Theme, preferences, and what you have not sent yet: messages and comments. A comment quotes up to 12 lines of code. With Mirk in a browser, this is in the storage of that browser. |
| Pages of the *Remote* tab (Windows) | `%LOCALAPPDATA%\MirkStudio\RemotePages` | A browser profile of its own for claude.ai, chatgpt.com and antigravity.google.com: cookies, sign-ins and cache, written by WebView2. Mirk does not read it. Sign out on the page, or delete the folder while Mirk is closed, to remove it. |
| Transcripts of connected computers | `~/.mirk/computers` | Copies of the transcripts of the chats that you open or continue there, so that Mirk can show them. Deleting a chat removes its copy, and *Disconnect* removes all copies of that computer; its chats stay in Mirk until you delete them. |
| Keys for connected computers | `~/.mirk/ssh` | One ed25519 key for each computer that asked for a password. The private key has no passphrase and never leaves this computer; only your user can read it on macOS/Linux (0600), on Windows the file has the profile ACLs. *Disconnect* deletes it here and, if the computer can be reached, there. So does Mirk itself ten minutes after a sign-in when the computer was not connected by then. If Mirk is closed before that, the key stays until you connect and disconnect the computer. |
| The page of a server (only after `mirk web on`) | `~/.mirk/web` | The certificate with its private key, the key of the account at Let's Encrypt, and for the password and every signed-in device only a hash, with the kind of browser, the address and the time. Only your user can read it (0600/0700). `mirk web off` signs everybody out and keeps the certificate and the password. |
| Provider sign-ins (Claude Code, Codex, Gemini CLI, Antigravity) | Each tool's own folder (`~/.claude`, `~/.codex`, `~/.gemini`, …) | Mirk never copies, uploads, logs or uses these tokens. It reads these files only to see whether you are signed in. |
| API keys you enter | `~/.mirk/credentials.json` | Plain text. Readable only by your user on macOS/Linux (0600); on Windows the file inherits the profile ACLs. Keys for cloud chats from earlier versions are no longer used, but they stay in this file until you delete them; revoke them at the vendor if you do not need them. |

- **Questions of the tools** (permissions and answers in the chat) go to the tool that asked. A
  question that is still open is kept in memory only, and an answer to a secret question is never
  stored, logged or sent to other windows.
- **Disconnecting a provider** keeps its imported chat history; only the connection is
  switched off. Deleting the imported history is a separate, explicit action ("Remove imported
  chats…"). The original files of that tool are never touched.
- **One-click Connect** (`POST /api/v1/providers/:id/connect`, followed with `GET` and cancelled
  with `DELETE …/job`) runs install, sign-in and verification as one server-side job. It has no
  confirmation dialog: it only works in local mode (a hub answers 403), needs the daemon token
  and a same-origin request like every other call, allows one flow per provider at a time (a
  second request gets 409), installs only the fixed official package of that provider (nothing
  a client sends reaches a command line) and is audit-logged. The job status contains no
  account identity: sign-in is reported as signed in / not signed in / unknown, never as an
  e-mail address or account id.
- **A best-effort redactor runs on imported transcripts, provider replies and the steps of answers
  before they are stored.** It targets common API keys and tokens (OpenAI/Anthropic `sk-…`, GitHub,
  GitLab, Slack, npm, Hugging Face, PyPI, Stripe, AWS key ids, Google OAuth tokens, JWTs),
  `password=` / `api_key:` style values, `Authorization: Bearer|Basic` credentials and PEM
  private keys. **It is not exhaustive.** Known gaps: credentials inside URLs
  (`postgres://user:pass@host`), `Cookie:` headers, some unquoted passwords and some
  `sk-` tokens without digits. Output streamed through the agent tunnel and daemon logs is
  not guaranteed to be redacted. Do not paste secrets into chats.

## What leaves your computer

Mirk itself has no telemetry, analytics or crash reporting, and the UI loads no
third-party fonts, scripts or images. The outbound connections made by the code are:

- **The AI provider you chose to run a prompt with**, through that provider's own official
  CLI and your own account. Chats with Claude, Codex and Antigravity use only the sign-in of
  their own tool, never an API key. Provider keys you add yourself are stored in `~/.mirk/credentials.json` and sent only to the service they belong to.
- **The Judge**, a second model that reads an answer, can be one of another company. It gets your
  message, the task it belongs to with what you added since, the answer before, the new answer, the
  changed lines and the test results, through its own tool and your sign-in there. *Judge: Off* sends
  nothing to a second model.
- **Codex cloud chats**, only when you start or add one: the Codex CLI sends your messages to
  OpenAI with your ChatGPT sign-in, and Codex works on the project's GitHub repository.
- **Computers you connect** (*Connect*), only after you typed or chose one: Mirk starts your own `ssh`
  program with your own settings and keys, and asks it never to prompt (`BatchMode`) and not to forward
  ports, agents or displays. Only the sign-in in the *Connect* dialog may ask: ssh starts Mirk as its
  `SSH_ASKPASS` helper, which passes the question to the running Mirk over a loopback port with a one-time
  secret. Your answer goes to ssh the same way and is never written to a file or a log. When ssh needed a
  password, passphrase or code, Mirk adds its own public key to `~/.ssh/authorized_keys` there, without
  forwarding and terminal rights; *Disconnect* removes it. A changed host key is never accepted by itself.
  After a refused sign-in Mirk waits for you, or 30 minutes, before it tries that computer again.
  Through ssh Mirk runs read-only checks and the tools that are installed
  there. Your messages go to the tool there, and that tool sends them to its provider with the sign-in
  of that computer. Mirk sends no sign-in, key or environment variable of this computer. An agent that
  works there can do on that computer whatever your user can do there.
- **Pages of the *Remote* tab**, only when you ask for one: `claude.ai`, `chatgpt.com`,
  `antigravity.google.com` and what these sites load. They are ordinary websites with the
  vendor's own terms, cookies and analytics.
- **Morse** (`inference.trymorse.ai`), only with a key you add: your prompts, and the project
  text its tools read for them, go directly to its API.
- **Usage limits.** Claude Code tells them in the chats that Mirk runs, and Mirk keeps the last
  numbers in `~/.mirk/claude-limits.json` with a fingerprint of the account, so that they are not shown for
  another one. Codex writes them into its own files, and Mirk asks the Codex program for them: after an
  answer while that program runs, after Codex refused a message, when you press *Verify*, and when they are
  over 30 minutes old and you look at the models or providers or Codex counts as used up. The program
  then asks its own service with its own sign-in. Mirk reads no token for this and does not save the
  numbers. Mirk itself only asks Morse for the balance of your key; `MIRK_USAGE_CHECKS=off` turns that off.
- **BenchLM.ai** (`benchlm.ai/api/data/leaderboard` and `/pricing`) public benchmark data
  (no user data is sent).
- **GitHub** (`github.com/wapisocom/mirk`): the local download endpoint for the Windows
  app redirects your browser to the GitHub Releases page when no local copy is found. The
  BenchLM client also sends `github.com/wapisocom/mirk` in its User-Agent string.
- **Devsly** (`devsly.io`): the *Devsly connect* action only builds an OAuth authorization
  URL and opens it in your browser; the OAuth flow is not completed and no tokens are
  stored. No Devsly MCP/API traffic is sent by the app.
- **Let's Encrypt** (`acme-v02.api.letsencrypt.org`), only after `mirk web on` and your yes to its terms: the address or
  domain of the server, for a certificate that Mirk renews every few days. **Every certificate is listed in public.**
  When the server does not know its own address on the internet, `mirk web on` asks `1.1.1.1` for it.
- **Provider tool downloads**, by themselves at start and when you click *Connect*: see
  [Tools Mirk sets up](#tools-mirk-sets-up).
- **Ollama** on `127.0.0.1:11434`, if installed.
- The pointer to the Ollama download page is a link opened in your browser, not a request made
  by Mirk.

## Claude app chats

Mirk never reads the Claude desktop app's cookies or session storage and never talks to
claude.ai on your behalf. The *Remote* tab only shows you the page; Mirk does not read or
control what is on it. Regular Claude app chats are imported only from the official
export file you download yourself (Settings → Privacy → Export data); the file is parsed
locally and secrets in it are redacted before storage. Messages sent from Mirk go through
Claude Code, signed in with your own Claude account, and can be continued in the Claude
desktop app with *Open in Claude* (`claude --desktop --resume <session>`).

## Local server hardening

The Studio window talks to a small server. By default it listens on `127.0.0.1:7420`. The
address is configurable (`--bind` / `MIRK_BIND`), but **local mode refuses to listen on a
non-loopback address**; only hub mode can. Every request to `/api/` and `/ws/` needs the access
token of the server, in both modes. In local mode the server also:

- rejects requests whose `Host` is not a loopback name (blocks DNS-rebinding attacks),
- rejects cross-origin and cross-site requests, including WebSocket upgrades, so web pages
  you visit in a browser cannot read or control Mirk,
- sends a strict Content-Security-Policy and `nosniff`, `X-Frame-Options: DENY`,
  `Referrer-Policy: no-referrer`, `Cross-Origin-Opener-Policy` and
  `Cross-Origin-Resource-Policy` headers (COEP is not sent).

The `Host` and origin checks rely on request headers and run only in **local mode**. There the
page receives the access token from the server itself. The token therefore keeps websites out, but
not the other programs on your computer: they can load the page too and read the token from it. On
Linux, Mirk looks up whose connection it is, and only programs of its own user and of root get the token.

The native Windows window displays the local app; its links to other sites open in your
default browser, and `file:` / `javascript:` navigations are refused. The *Remote* tab is the one
exception: it shows the Claude, Codex or Antigravity page in a separate WebView2 with its own
profile. Mirk gives the page no message channel and no token, so it cannot reach the local API. Mirk
reads the page's title and address to show them, and asks it for its protocol (`location.protocol`)
to notice a failed load; it adds no script that stays in the page. The toolbar above it shows which
site you are on: check it before you type a password. Developer tools are
disabled in release builds. On macOS and Linux the `Mirk-Studio` binary only starts the
daemon and opens your default browser. `apps/studio/src-tauri/tauri.conf.json` is an unused
scaffold; no Tauri build is produced.

## The page of a server

On a Linux server, `mirk web on` opens the page to the internet. This is separate from the address on
`127.0.0.1`, which stays as it is, and it is closed until you open it.

- **Whoever has the password can do on the server what Mirk can do.** If Mirk runs as root, that is everything.
  There is one password and no second factor. If that is too much for your server, use ssh, or set Mirk up as an
  ordinary user.
- Mirk makes the password itself (80 random bits), shows it once in the terminal and keeps only a hash. After
  ten wrong ones an address (IPv6: its /64 network) waits for a quarter of an hour.
- The connection uses TLS with a certificate from Let's Encrypt. Without a valid one the page does not answer.
- A device stays signed in for 30 days after its last use and for 90 days at most. It has a cookie (`Secure`,
  `HttpOnly`, `SameSite=Strict`) and a key in the storage of the page, and needs both: another program with a page at
  the same address gets the cookie, but not the key. Browsers can only tell ports apart, not programs, so whoever
  can take over the port of Mirk while Mirk is not running could show a page of their own there.
- Without signing in there is only the page to sign in. The access token of the server never leaves the server,
  and it opens nothing from outside. Settings of the page itself can be changed only on the server.
- Files of a *Preview* are loaded without a cookie. They are given to addresses from which somebody who is signed in
  came in the last half hour, and only below an address that cannot be guessed.
- `mirk web status` shows who is signed in, `mirk web password` makes a new password and signs everybody out at
  once, `mirk web off` closes the page.

## Tools Mirk sets up

The local app downloads missing provider tools by itself: Claude Code from
`downloads.claude.ai`, Codex from `releases.openai.com`, Antigravity from Google's release
server and Gemini CLI from npm with its own copy of Node.js from `nodejs.org`. Downloads use
HTTPS and are kept only when they match the checksum the vendor publishes. Files go to the
vendor's usual per-user folder or to `~/.mirk/tools`; `PATH`, shell profiles and existing
installations are not changed, no administrator rights are used and the vendors' install scripts
are not run. `MIRK_AUTO_INSTALL=0` switches it off. A hub never does this.

## Publishing this repository

The repository is intended to contain no credentials. `.gitignore` excludes databases
(`*.db*`), `.env` files and the `.mirk/` folder, and CI runs a gitleaks secret scan on pull
requests and pushes to `main` and before every release. Test fixtures only contain
obviously fake tokens (allow-listed in `.gitleaks.toml` for source files only).

Release hygiene: CI runs `cargo fmt`, `clippy -D warnings`, the test suite, `cargo audit`
and `cargo deny`; releases are built from version tags with `--locked`. The Windows
programs are code-signed (`CN=WAPI Solutions LLC`, since v0.7.2), uploaded by the maintainer
and listed in `SHA256SUMS.txt`. macOS and Linux files are built by GitHub, listed in
`SHA256SUMS` with a build-provenance attestation, and **not** signed.
Installers are pinned to a release tag and verify checksums (see README).

## Known limitations

- **Hub mode (`mirkd --mode hub`) has one shared access token and no TLS of its own.** The API,
  `/ws/agent` and `mirk agent` need this token, but there are no separate users or rights: anyone
  who has it can register as an agent and can send commands (including a verification shell
  command) that a connected agent executes with that user's privileges. `mirk agent` refuses an
  unencrypted connection to another computer, so a hub needs a TLS proxy in front of it. Do not
  expose a hub or connect `mirk agent` to one you do not fully control.
- **Approval is not cryptographically signed.** Approving needs the access token and a single-use
  code, but any client with the token can get that code; the "arbiter" score and human-approval gate are
  not a security boundary. `mirk audit` uses placeholder inputs and is a demo.
- **The CLI-spawned child processes have no timeout** yet; a hung provider CLI can leave a
  session stuck in `EXECUTING`.
- Prompts are passed to provider CLIs as command-line arguments in some paths, so they
  may be visible to other local users via the process list.
- Path hygiene checks are lexical and not a sandbox.
- Other programs running on your computer can reach `127.0.0.1` and get the access token from the
  page, on Linux only those of your own user and of root (see [Local server hardening](#local-server-hardening)); protect your account with a password and keep your OS up to date.
- Provider sign-in tokens are stored by the providers' own tools; API keys you enter are stored
  by Mirk.
- Chats you have with the Claude or Gemini desktop apps are stored in those vendors'
  clouds; Mirk only reads what their local tools keep on disk.

## Reporting a vulnerability

Please open a private security advisory on GitHub
(**Security → Report a vulnerability** in this repository) instead of a public issue. Include
the affected version/tag, steps to reproduce and impact. Do not include real credentials.

- **Supported versions:** only the latest released `0.x` version receives fixes (pre-1.0).
- **Response:** this is a volunteer-maintained project. We aim to acknowledge reports
  within about 7 days and to agree a disclosure timeline with you; there is no guaranteed
  SLA and no bug bounty.
- **Disclosure:** please allow a reasonable time to fix before public disclosure; credit is
  given in the release notes unless you prefer otherwise.
- No PGP key or dedicated security e-mail address is published; use the GitHub advisory
  channel.
