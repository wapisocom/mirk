<div align="center">

<img src="apps/studio/public/assets/logo-mark.svg" alt="Mirk logo" width="72" />

# Mirk

**One local workspace for all your AI coding agents.**

Mirk sits on top of the AI coding CLIs you already use (Claude Code, Codex, Gemini CLI, Ollama), keeps every
chat and project in one place, routes each task to a suitable model, and keeps a strict, auditable record of
what each session did.

[Why Mirk](#why-mirk) · [Screenshots](#screenshots) · [Features](#features) · [Install](#install) ·
[Quick start](#quick-start) · [Architecture](#architecture) · [Security](#security) ·
[Status](#status-of-features) · [Contributing](#contributing)

</div>

> **Status: early / pre-1.0 (v0.8.x).** Some documented components are specified but not wired up yet
> (see [Status of features](#status-of-features)). Run the daemon on `127.0.0.1` only. Hub mode is for
> trusted networks behind TLS. See [SECURITY.md](./SECURITY.md).

---

## Why Mirk

Working with several AI coding tools means working with several silos: Claude Code keeps its history under
`~/.claude`, Codex under `~/.codex`, Gemini CLI somewhere else, and none of them know about each other.
Picking the right model for a task is manual, and there is no single place to see what an agent actually
did to your repository.

Mirk's goals:

- **One workspace.** Projects, chats and task lists from all your agents in a single three-pane UI.
- **No new accounts.** Mirk uses the vendors' own programs and the sign-ins they already have on your machine.
  Claude, Codex and Antigravity need no API key. Mirk does not ask for your provider passwords and does not
  run a cloud service.
- **Deterministic sessions.** Every session is a state machine with explicit states and transitions
  (planning, executing, verifying, waiting for approval, completed, needs changes, failed), stored in SQLite.
  A saved answer is not a finished task: when a test that ran during the turn fails, or the Judge asks for
  changes, the task stays open whatever the agent says. Without a test, or
  when a file changed after the last one, the answer is marked "Not verified".
- **Right model for the job.** A heuristic router scores your *connected* models against the task
  (using public [BenchLM.ai](https://benchlm.ai) benchmark data) and picks a model and an effort level. You can
  always override it.
- **Local first.** Your chats and history stay on your computer. Your prompts go only to the provider you use,
  through its own CLI or, for API-key providers, its API. Mirk also downloads missing provider
  tools and public benchmark data; see [SECURITY.md](./SECURITY.md).

Mirk is for developers who use more than one AI coding agent and want one place to resume, review and
steer them.

---

## Screenshots

All screenshots are taken from the real UI served by `mirkd` (dark and light theme). The chat shown was
imported from a small sample Claude Code transcript.

<p align="center">
  <img src="docs/images/studio-home.png" alt="Mirk Studio home screen: projects and history on the left, a new chat in the middle, task list on the right" width="900" />
</p>
<p align="center"><em>Three-pane Studio: projects &amp; history, chat, tasks/workflow.</em></p>

<p align="center">
  <img src="docs/images/studio-chat-history.png" alt="An imported Claude Code chat shown in Mirk with an Open in Claude button and a resume command" width="900" />
</p>
<p align="center"><em>Imported agent history. Each chat keeps its source, resume command and an "Open in Claude" action.</em></p>

<p align="center">
  <img src="docs/images/studio-workflow.png" alt="Workflow tab showing a job split into four steps, each routed to a model and effort level" width="900" />
</p>
<p align="center"><em>Workflow tab: a job split into steps, each routed to a model and effort level.</em></p>

<p align="center">
  <img src="docs/images/studio-light.png" alt="Mirk Studio in the light theme" width="900" />
</p>
<p align="center"><em>Light theme.</em></p>

---

## Features

### Workspace
- **Three-pane Studio** served by the local daemon: project folders and chat history, the chat itself, and a
  task / workflow panel. Dark and light themes, keyboard-accessible, reduced-motion aware.
- **Open a project** by typing a few letters of its name: Mirk lists the projects it finds on your computer. On
  Windows, Mirk Studio also opens the folder window of the system and takes a folder that you drop on it.
- **Search all chats** with Ctrl+K (⌘K), by name and by what was said. **Find in a chat** with Ctrl+F (⌘F), also in
  the earlier messages of a long chat.
- **Name a file with `@`** in a message: a few letters are enough, and what you worked on last comes first.
- **Agent history import.** *Sync* scans this computer for Claude Code, Codex, Gemini CLI, Antigravity and
  Cursor histories; *Import* accepts a `.jsonl` / `.json` transcript or a Claude export file. Imported chats
  keep their original working directory and a ready-to-run resume command.
- **One row per conversation.** The tools keep several files for one conversation: older copies, forks, parts from
  before a new session. Mirk shows the conversation once, with its forks and earlier parts below it. Names and
  the archive come from the Claude app; chats can be renamed (double-click) and archived in Mirk too.
- **Pin a chat** of any tool, and it stays at the top of the list. The right mouse button shows what else can be done with a
  chat, a project, a message or code.
- **Talk to the agent while it works.** Enter hands a message to Claude or Codex during the answer; Alt+Enter sends it
  afterwards. Pictures can go with a message.
- **See every step.** Each answer has a line such as "14 steps, 3 commands, 1 failed". Open it to see what was done,
  with the output of commands, also while the agent works and after a restart.
- **Work in the background.** A dev server that Claude starts goes on for up to an hour after its answer, with a *Stop*
  button above the message box.
- **Preview.** Pages, pictures, PDFs and documents that a chat made, and dev servers that run on this computer,
  open beside the chat and follow every change.
- **Changes.** See file by file what an answer or a whole chat changed, line by line. Comment on lines and send all
  comments as one message. Mirk keeps the lines for up to 30 days.
- **Restore files.** Every message of yours can take the files back to how they were before it, with a list first and an
  *Undo* afterwards. What you or something else changed stays, unless you say otherwise. Needs Git.
- **Edit a message** and send it again. What came after it stays as an earlier version that you can use again.
- **Plan first.** The agent says what it would do, and begins when you say so.
- **Two agents, one project.** A chat can work in its own copy of the project, a Git worktree, so that two agents do not
  change the same files. *Add to the project* brings its work in, beside your own changes and without a commit.
- **Open in Claude / resume.** Jump back into the original tool with the right session id.

### Sessions and tasks
- **Authoritative session state machine** written in safe Rust (`unsafe_code = "forbid"` workspace lint):
  `S(t+1) = delta(S(t), E(t))`. Illegal transitions are rejected, not ignored.
- **Strict FIFO task queue** per session, persisted in SQLite (WAL).
- **Verification gate.** A session only completes after a verification score of at least 95/100; low scores
  loop back for a bounded number of retries and then escalate to a human. Scores that are `NaN` or outside
  `0..=100` are rejected.
- **Human approval** for risky actions (pushes, destructive shell commands, installs) with a single-use,
  server-issued nonce.

### Routing and cost control
- **Model and effort router.** A heuristic router ranks the models you have connected for the task category
  (frontend, debugging, refactoring, research, ...) and scales effort with task complexity. Short messages
  such as "apply it now" keep the model and effort of the task they continue. A chat also stays with its model:
  another one has to read all of it anew, so *Auto* changes only when the work gets harder than the model is good
  for, or when its last try failed. After a longer break (about an hour with Claude, half an hour with Codex) or
  after *Compact context* it chooses anew for the next real task, because the chat has to be read again anyway.
- **Tests first, then a second model.** With *Judge: Auto*, when a test fails at the end of an answer that changed
  files, the agent gets one chance to correct it. Tests that prove a small change take the place of the Judge. Other
  changes and hard tasks go to a model that only reads, security work at once: it knows the task, the answer, the
  changed lines and the test results. Plain questions, answers of Morse (it checks its own work) and changes whose
  tests still fail after the correction do not go there. Mirk sees changes only in a git project. *Token saver: Off*
  turns the part with the tests off.
- **Live benchmark data** from BenchLM.ai (24 h cache, embedded fallback marked as stale).
- **Token saver.** Most tokens of a coding agent are spent on reading a long chat again at every step. *On*
  (default) has Claude Code and Codex sum up long chats in time, lets the Judge read without tools, and sends
  nothing twice. *Strong* also chooses cheaper models and asks for short answers; *Off* leaves the tools as they
  are. Each answer shows its tokens, and *Providers* shows the last 30 days by purpose and model, how long
  answers take, how often Auto changed the model and what the Judge did.
- **Token engine.** A multi-stage compressor (skeletonisation, dedup, budget packing) for large contexts
  under a per-step token budget.
- **Workflow DAG.** Split a job into steps; each step is routed on its own.

### Providers
- **Local CLIs:** Claude Code, Codex, Gemini CLI, Ollama (child processes with time limits and output caps).
- **Tools set themselves up.** When Mirk opens, it sets up the tools that are missing (Claude Code, Codex,
  Antigravity, Gemini) in the background, one at a time, from the vendors' own download servers and with
  their published checksums. Nothing that is already there is changed, and signing in stays with you. Set
  `MIRK_AUTO_INSTALL=0` to switch this off; *Connect* then sets up a tool when you press it.
- **Questions in the chat.** When Claude, Codex or Antigravity asks for permission or has a question during a
  turn, a card in the chat shows the exact command or change and its folder, with *Allow*, *Allow for this
  chat* and *Deny*. The sidebar and the window title show which chats wait for you. With the access *Auto*, Claude and
  Codex check commands themselves and ask only when they are not sure.
- **Notices.** On Windows, a notice says which chat is done or needs you while you are in another window.
- **Sessions that run elsewhere.** The *Local* tab marks chats that are working, need you, or are open in
  another program on this computer, and lists running sessions that are not in Mirk yet.
- **Remote.** The *Remote* tab lists the sessions of your account that you can use from another device, in the
  groups *Needs you*, *Working*, *Recent* and *Archived*. Each row says where the session runs and what it does.

  | | What the tab lists |
  | --- | --- |
  | Claude | All sessions of your account: in the cloud, on this computer, and on your other computers |
  | Codex | Chats started from the ChatGPT phone app on this computer, and Codex cloud chats started or added in Mirk |
  | Antigravity | Chats used through Remote Control on this computer |

  - A Claude session in the cloud opens in Mirk with its messages, and you can answer there.
  - A session on this computer opens as the local chat that it is.
  - A session on another computer opens as a normal Mirk chat when you have connected that computer (see
    *Connect* below). Otherwise Mirk shows what it knows about the session and offers to connect the computer;
    Claude gives other apps only a recent part of such messages, or none. Claude's own page of the session is
    one click away and never opens by itself.

  Mirk asks the installed Claude Code for the list, which uses its own sign-in. The requests for the list and
  the messages are not documented, so an update of Claude Code can break them; the tab then says so. Codex and
  Antigravity give other apps no list. Signing in happens in *Providers*.
- **Connect: work on another computer.** Press *Connect* and type a computer as you type it after `ssh`. Mirk
  finds the Claude Code, Codex and Antigravity that are installed and signed in there, and you choose a folder
  or continue a session that was begun there. The chat then works as it does here: the router chooses among the
  models of that computer, questions come to you, the answer shows what changed in the folder there, and the
  Judge of this computer looks at it.
  - Mirk uses your own `ssh` with its settings and keys, and installs no program there. You can type
    `root@example.com`, `root@example.com:2222`, `ssh root@example.com -p 2222` or a name of your ssh settings.
  - If ssh has a question, the dialog shows it: whether the computer is the right one, its password, the
    passphrase of your key or a one-time code. The answer goes to ssh and is not saved. After a sign-in with a
    password, Mirk leaves a key of its own in `~/.ssh/authorized_keys` there, so that you sign in only once.
    *Disconnect* removes the key again. A computer that takes only keys gets a command to run there once.
  - The other computer must run Linux or macOS. Terminal, skill installation and usage meters are only for this
    computer.
  - An open chat follows its session: what is written in a terminal or on the phone, the task list and what the
    agent is doing appear within seconds.
  - While a computer is connected, Mirk keeps copies of the transcripts of its chats in `~/.mirk/computers`.
- **Codex cloud chats.** Start one in the *Remote* tab, or add one by its link or ID on the *OpenAI (Codex)*
  card in *Providers*, and continue it as a normal chat.
  This uses the Codex CLI and your ChatGPT sign-in, and works on the project's GitHub repository. Mirk cannot
  load a chat's earlier messages or answer a question that Codex asks in the cloud: use the Codex page for
  that. *Stop* ends the wait in Mirk; the task may still run in the cloud.
- **Older cloud chats** that used an API key (Claude, Antigravity, Jules) stay readable, and a model on this
  computer can continue them.
- **Cross-OS paths.** Windows, Git Bash, WSL and POSIX paths are normalised and quoted for the target shell.

### Operations
- **`mirk` CLI** (single binary) and **`mirkd` daemon** with REST + WebSocket API.
- **Hub mode and agent tunnel (experimental):** run `mirkd --mode hub` on a server and connect workstations
  with `mirk agent`. Token required. Put it behind TLS.
- **Graceful shutdown, rate limits and body limits** on the daemon.

---

## Install

### Windows

Download **Mirk-Studio-Windows-x64.exe** from the [latest release](https://github.com/wapisocom/mirk/releases/latest)
with your browser and open it. It is one signed file and needs no installation. For the command line there is
`mirk-cli-windows-x64.exe`.

Prefer the browser to a PowerShell script that downloads and starts Mirk: antivirus programs can take that
pattern for an attack, whatever the program is (Norton and Avast call it `IDP.HELU.PSD11`).

### macOS and Linux

The installer is **pinned to a release tag** and verifies what it downloads. It prefers the prebuilt
binary from the GitHub release (checked against `SHA256SUMS`) and otherwise builds the same tag with
`cargo install --locked`. Rust is only installed after you confirm.

Recommended (download, read, then run):

```bash
curl -fsSLO https://raw.githubusercontent.com/wapisocom/mirk/v0.12.0/scripts/install.sh
less install.sh
bash install.sh
```

One-liner pinned to the same tag (only if you trust the repository and the tag):

```bash
curl -fsSL https://raw.githubusercontent.com/wapisocom/mirk/v0.12.0/scripts/install.sh | bash
```

Options: `--version <tag>`, `--from-source`, `--web`, `--service`, `--yes`.

There are prebuilt programs for Macs with Apple silicon and for Linux on x64 and arm64 with glibc 2.28 or newer
(Ubuntu 20.04, Debian 10, RHEL 8, Fedora 29, Amazon Linux 2023 or later). On other systems the installer says so and
builds from source, which takes a while and needs a C compiler (`build-essential`).

### A Linux server in any browser

Mirk runs on the server, and you use it at an address of its own, on any computer or phone, with a password. Sign in to
the server with ssh once and run:

```bash
curl -fsSL https://raw.githubusercontent.com/wapisocom/mirk/v0.12.0/scripts/install.sh | sudo bash -s -- --web
```

It sets Mirk up so that it keeps running and starts with the server, gets a free certificate from Let's Encrypt, and
ends with an address and a password. Open the address, type the password, and press *Sign in to Claude*. You need no
domain. Mirk is installed already? Then `mirk web on` is enough.

| Command | What it does |
|---|---|
| `mirk web on` | opens the page, or repairs it; `mirk web on mirk.example.org` uses a domain |
| `mirk web status` | says whether it is open, and who is signed in |
| `mirk web password` | makes a new password and signs everybody out |
| `mirk web off` | closes the page; Mirk goes on |

- Whoever has the password can do on the server what Mirk can do. As root, that is everything.
- The server needs an address on the internet, and the ports 443 and 80 open in the firewall of your provider.
- If websites or a control panel use these ports, they keep them. Mirk then takes port 8443, and the address ends with
  `:8443`.
- Every certificate is listed in public, so strangers find the address and try passwords. Mirk makes the password
  itself, and lets nobody try many.
- At home behind a router, let the router pass the two ports on to the computer.

### A Linux server, only through ssh

Mirk runs on the server, and you use it in the browser of the computer you sit at. Sign in to the server with ssh as
the person whose projects Mirk should work with, and run:

```bash
curl -fsSLO https://raw.githubusercontent.com/wapisocom/mirk/v0.12.0/scripts/install.sh
bash install.sh --service
```

Mirk then runs in the background and starts with the server. The installer prints the command that opens it. It looks
like this, and you run it on your own computer:

```bash
ssh -L 7421:127.0.0.1:7420 you@your-server
```

While it is connected, open `http://localhost:7421`. To sign in to Claude, Codex or Antigravity, press *Connect* in
*Providers*.

| Command | What it does |
|---|---|
| `mirk service status` | says whether Mirk runs and how to open it |
| `mirk service restart` | starts it again, for example after an update |
| `mirk service remove` | stops it; your chats stay |
| `journalctl --user-unit mirk` | shows its log (as root `journalctl -u mirk`) |

- It needs systemd. Without it, start `mirk daemon` with what starts services on your server.
- It can work in your home folder, `/srv`, `/var/www` and `/opt`. To allow others, name them and set it up again:
  `MIRK_ALLOWED_ROOTS=/data:/projects mirk service install`. Settings that it has already stay.
- Behind a proxy, set `HTTPS_PROXY` in the terminal before `mirk service install`, which takes it over.
- Mirk only listens on the server itself. Do not open its port to the network; ssh is the way in, or `mirk web on`.
- Other users of the server and their websites cannot use your Mirk. When Mirk does not know who asks, its page
  asks for the key and says where to find it.
- To work on a server without installing Mirk there, use *Connect a computer* in the Mirk on your own computer.

The Windows x64 programs are code-signed (Authenticode, `CN=WAPI Solutions LLC`, since v0.7.2) and listed in
`SHA256SUMS.txt`. SmartScreen may still warn until a new version is widely used. The macOS arm64, Linux x64 and
Linux arm64 files are built by GitHub: they are listed in `SHA256SUMS`, have a build-provenance
attestation (`gh attestation verify <file> --repo wapisocom/mirk`) and are not notarized, so Gatekeeper may warn.

### Going back to an older version

An older Mirk cannot open a database that a newer one has changed. Since v0.8.4, Mirk saves a copy next to the
database before such a change and keeps it for 30 days, for example `~/.mirk/mirk.db.backup-v11-20261228T005912Z`
(`v11` is the version of the database, not of Mirk). Mirk 0.8.3 changed the database without a copy.

1. Look for the copy in `~/.mirk` (Windows: `%USERPROFILE%\.mirk`). Without one you cannot take your chats to the
   older version. If there are several, take the newest; when the older Mirk says that the database is too new for
   it, take the one before.
2. Quit Mirk. If it runs as a service, run `mirk service remove`. Windows: choose *Quit Mirk* in the menu of its icon next to the clock. macOS and Linux: press Ctrl+C
   in the terminal where it runs; it is not enough to close the browser tab.
3. Move `mirk.db`, `mirk.db-wal` and `mirk.db-shm` to another folder. The last two are often not there. Do not leave
   them: they belong to the newer database.
4. Rename the copy to `mirk.db` and start the older Mirk.

What was written in Mirk after the update is not in the copy, and chats that you deleted since then are there again.
Chats of Claude Code, Codex and the other tools are read again from their own files.

### Build from source

Requires a recent stable Rust toolchain (see `rust-toolchain.toml`).

```bash
git clone https://github.com/wapisocom/mirk.git
cd mirk
cargo test --workspace --locked
cargo run --release -p mirk-cli          # starts the local daemon and opens the Studio
```

---

## Quick start

```bash
mirk                       # start the daemon and open Studio (http://127.0.0.1:7420)
mirk daemon                # daemon only
mirk service install       # Linux server: keep it running and start it with the computer
mirk web on                # Linux server: open it in any browser, with a password
mirk models                # list known models and benchmark axes
mirk route "fix the failing login test"   # preview which model and effort would be chosen
mirk workflow              # compile and preview the default workflow DAG
mirk session status <id>   # inspect a live session
mirk session send <id> "go on" --model <slug> --effort high   # same choices as in Studio
mirk session approve <id>  # approve a pending action (fetches the approval nonce for you)
mirk session watch <id>    # stream session events
mirk compress <path>       # pack a file or directory under a token budget
mirk normalize-path 'C:\Users\me\proj'   # convert between Windows / WSL / POSIX
```

In the Studio:

1. **Connect providers** in the bottom-left card. Mirk detects the CLIs installed on your machine.
2. **Sync** to import existing agent history, or **Import** a transcript.
3. **Open a project** (the folder button beside the search) and start a chat. Model and effort are chosen automatically; use the model
   selector to pin one.

### Access token

`mirkd` generates a random access token on first start and stores it in `~/.mirk/token` (mode `0600`).
The Studio page served by the daemon receives it automatically. For scripts:

```bash
curl -H "Authorization: Bearer $(cat ~/.mirk/token)" http://127.0.0.1:7420/api/v1/threads
```

Hub mode requires an explicit token (`MIRK_HUB_TOKEN`, 24+ characters).

---

## Architecture

```text
mirk/
├── apps/
│   └── studio/
│       ├── public/         # Zero-dependency ES-module web UI (served by mirkd)
│       └── src-tauri/      # Experimental, UNUSED Tauri v2 config (no Rust shell, not built in CI)
├── crates/
│   ├── mirk-core/          # Session state machine, router, skill scoring, token engine,
│   │                       # workflow DAG compiler, arbiter rubric (library)
│   ├── mirk-adapters/      # Provider adapters, BenchLM sync, plus stub SDK / Devsly MCP /
│   │                       # orchestrator modules that are not used by the running app yet
│   ├── mirk-store/         # SQLite (WAL) store, versioned migrations and FIFO queue
│   ├── mirk-bridge/        # Cross-OS path normaliser, session importers, handoff capsule,
│   │                       # CLI executor and (experimental) tunnel
│   ├── mirk-server/        # `mirkd` daemon: embedded Studio UI + WS/REST API
│   └── mirk-cli/           # `mirk` CLI; `Mirk-Studio` (native window on Windows only)
└── docs/
    ├── ARCHITECTURE_AND_MATH_SPEC.md     # Design specification (targets, not a measured audit)
    ├── DESIGN_AND_ANIMATION_SPEC.md      # UI design notes
    └── DEVSLY_PHP_INTEGRATION_SPEC.md    # Proposal for a Devsly-side API (not implemented)
```

```text
 Studio UI / mirk CLI ──REST + WS (token)──▶ mirkd ──▶ session state machine ──▶ SQLite (WAL)
                                              │
                                              ├──▶ router (BenchLM data) ──▶ model + effort
                                              └──▶ bridge ──▶ claude / codex / gemini / ollama (child processes)
                                                      ▲
                                      mirk agent ─────┘  (experimental WebSocket tunnel to a hub)
```

---

## Security

- The daemon binds to loopback by default; a non-loopback bind is only accepted in hub mode.
- Every `/api` and `/ws` request needs the access token (constant-time comparison). Local mode additionally
  checks `Host`, `Origin` and `Sec-Fetch-Site`.
- Clients cannot forge verification results: security-critical events (`VerificationPassed`,
  `PlanReady`, ...) are rejected from REST and WebSocket clients, and approvals need a single-use nonce.
- Working directories are validated, canonicalised and restricted (credential folders are refused). A folder outside
  your home folder can be used only after you chose it in the folder window or dropped it on Mirk Studio. On Linux,
  `/srv`, `/var/www`, `/opt` and what `MIRK_ALLOWED_ROOTS` names can be used too.
- *Preview* serves files of a chat's folder without the access token, below an address that cannot be guessed:
  only pages, pictures, documents, styles, scripts, fonts and media, never hidden files or files outside of the
  folder. A page runs in a sandbox with an origin of its own and cannot call Mirk or read the folder. What it
  puts into `localStorage` or cookies there is gone when it is loaded again.
- Child processes have time and output limits; secrets are redacted from streamed output.

This is not a substitute for a security review of your own setup. Only the page of `mirk web on` has TLS. For a hub,
use a reverse proxy. Read [SECURITY.md](./SECURITY.md) for the full threat model and
the known limitations before exposing hub mode anywhere.

---

## Status of features

| Area | State |
| --- | --- |
| Session state machine, FIFO queue, SQLite (WAL) store | Implemented and covered by the workspace test suite |
| Local daemon + embedded Studio web UI, `mirk` CLI | Implemented |
| Provider integration via local CLIs (Claude Code, Codex, Gemini CLI, Ollama) | Implemented (via child processes) |
| Session import (Claude Code / Codex / Gemini / Claude export file) | Implemented; known gaps are tracked in the changelog |
| Model/effort router and BenchLM sync | Implemented as a heuristic. It learns from tests, the Judge and your word that something still does not work, from five results with tests on for a model and a kind of work, or about twelve reviews without tests |
| "Arbiter" scoring (`mirk audit`) | Measures only what can be measured; unmeasured dimensions are labelled `[NOT MEASURED]`. Not a full quality gate yet |
| Signed human approval | **Planned.** Approval uses a server-issued single-use nonce, not a cryptographic signature |
| Hub mode / remote agent tunnel (`mirkd --mode hub`, `mirk agent`) | **Experimental.** Token auth, no built-in TLS |
| Direct provider SDK dispatcher, Devsly MCP client / OAuth, Phase 4 orchestrator | **Planned / stub code**, not used by the running app |
| PostgreSQL | **Planned.** Only SQLite is supported. `crates/mirk-store/migrations/001_init_postgres.sql` is an unused draft |
| Tauri packaging (.dmg / .AppImage / .deb / .msi) | **Planned.** Not built or released. See `apps/studio/src-tauri/` |

---

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](./CONTRIBUTING.md) and [CHANGELOG.md](./CHANGELOG.md).
Report vulnerabilities as described in [SECURITY.md](./SECURITY.md).

### Authorship

This project is developed and published under the maintainer's own account. **AI tools are not listed as
contributors or co-authors.** Commits are authored by the person who made them, and no `Co-Authored-By`
trailer for an AI assistant is added to the history. Please keep it that way in your pull requests: submit
changes under your own name and take responsibility for them.

---

## Attribution & License

- Benchmark and pricing data from [BenchLM.ai](https://benchlm.ai), licensed `CC BY-NC 4.0` for its public
  exports. Embedded snapshots of that data carry the non-commercial restriction; this is not covered by
  the GPL grant for the source code. Take legal advice before commercial redistribution.
- Devsly MCP integration ([Devsly.io](https://devsly.io/mcp-tools)) is a planned feature.
- Source code licensed under GPL-3.0-only. See [LICENSE](./LICENSE).
