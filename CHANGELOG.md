# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versioning: [SemVer](https://semver.org/)
(pre-1.0: minor versions may contain breaking changes).

## [Unreleased]

## [0.12.0] - 2027-01-02

### Added
- **Mirk on a server, in any browser.** `mirk web on` opens the page of Mirk at the address of a Linux server, for every
  computer and phone: with https, a certificate that Mirk gets and renews itself, and a password. No domain and no ssh
  are needed afterwards. `mirk web status`, `password` and `off` belong to it. Other web servers and control panels on
  the same server keep their ports.
- `install.sh --web` does all of it with one command on a new server.
- **Signing in to Claude, ChatGPT (Codex) and Antigravity on the page** of a server: open the page of the company, and
  bring the code back or type the one that Mirk shows. No command on the server is needed any more.
- The start page offers *Sign in to Claude* when nothing is connected yet.
- *Providers* shows who is signed in with the password, and signs out there or everywhere.
- **A layout for phones.** The choices under the message box stand in one row that a finger moves, buttons and rows are
  large enough for a finger, and the message box moves up when the keyboard opens. A finger that stays on a chat
  opens its menu. Enter begins a new line on a phone; the arrow sends.

### Changed
- *Reconnect* uses the same steps as *Connect*, and goes on when the page was closed or loaded again meanwhile.

### Fixed
- **Long answers no longer fill the memory.** While an answer was written, Mirk kept thousands of copies of its whole
  text and sent all of it to every page several times a second. Now a page gets only the new words, and messages that it
  has already do not come again. On a phone this saves most of the data.
- Long chats are sent packed to browsers elsewhere.
- Mirk as a service on Linux gives memory back sooner.

## [0.11.1] - 2027-01-02

### Added
- **Mirk on a Linux server.** `mirk service install`, or the installer with `--service`, runs Mirk in the background and
  starts it with the server (Linux with systemd). `mirk service status`, `restart` and `remove` belong to it. Without a
  screen, Mirk prints the ssh command that opens it on the computer you sit at.
- A prebuilt program for Linux on arm64.
- On Linux, chats can work in `/srv`, `/var/www` and `/opt`, where the projects of a server usually are. For a folder
  elsewhere, Mirk shows the command that allows it.

### Changed
- The Linux programs start on older systems: they need glibc 2.28 (Ubuntu 20.04, Debian 10, RHEL 8 or later). The one
  of 0.11.0 needed glibc 2.39 (Ubuntu 24.04, Debian 13).
- The installer tries the new program before it replaces the old one. If it does not start, the installer says why and
  builds from source. For root it installs to `/usr/local/bin`. It also says when another `mirk` is found first.
- On Linux, only the user of Mirk gets a page that can work with it, also through ssh. Before, every other user and
  every website on the same computer could ask for that page. Whoever is not known is asked for the key.
- `mirk daemon` says so when Mirk already runs, also as a service at another address, and `mirk` no longer starts a text browser on a
  Linux without a screen.

### Fixed
- A link to Mirk, for example in a chat or in a mail, opens it. Before, the page only said "Forbidden".

## [0.11.0] - 2027-01-02

### Added
- **Restore files.** Every message of yours has *Restore files*: the files go back to how they were before that message.
  Mirk shows the list first and keeps what lies there now, so you can undo it for 30 days. It leaves a file alone, or asks
  you about it, when you, a command or another chat may have changed it too. It knows the changes of its own answers
  since 0.10.0, in projects with Git on this computer.
- **Edit a message and send it again.** The corrected message stands in its place, and the files can go back with it.
  What came after it stays as an earlier version that you can read, and use again together with its files.
- **Plan first.** With the switch next to the message box, the agent only looks and says what it would do. You discuss the
  plan, and the work begins with *Start* or when you answer "ok". It works with Claude, Codex, Antigravity, Gemini and
  Morse, not with Ollama. Mirk starts the tools so that they only read, but a tool can still make a mistake. In a project
  with Git, the plan says so if files changed.
- **A copy of the project for a chat.** When another chat works in the same folder, Mirk asks: *Wait*, *Use a copy* or
  *Send anyway*. In a copy the chat works beside the others, with your files as they are now. *Add to the project* shows
  what comes in, leaves your own changes alone, commits nothing, and can be undone. When both sides changed the same
  lines, or one moved a file that the other changed, the chat joins them in its copy first. The name of the project
  above the chat shows where a chat works.
  - It needs a project with Git 2.38 or newer and at least one commit, without submodules. What Git ignores, such as
    `node_modules`, is not in the copy, except `.env` files and what a `.worktreeinclude` file in the project names.
    Copies lie in `mirk-copies` in your home folder.
  - A removed copy can be put back for 30 days (2 days when everything was in the project), as long as the chat has no
    newer one. On Windows and macOS a name that only got other capital letters stays as it is in the project; Mirk
    names it.
- **Pin a chat.** Pinned chats stay at the top of the list, however old they are and whatever they came from: Claude, Codex,
  Gemini, Antigravity, Cursor, Mirk itself or, under *Remote*, a session in the cloud or on another computer. A pin stays
  when the chat goes on in a new session.
- **The right mouse button shows what Mirk can do** with the chat, the project, the message, the code or the text field
  under the pointer. The menu also opens with Shift+F10.

### Changed
- Mirk changes the form of its database. It keeps a copy of the old one, as before every such change.
- The browser's own menu with *Save as*, *Print* and *Back* does not open in Mirk any more. On Claude's own pages it stays
  only in text fields. Inside a preview the right button does nothing; copy and paste there with the keys.
- A chat is not deleted together with work that is only in its copy before you have seen what that is. When you remove all
  imported chats of a tool at once, chats with such work stay, and so do chats whose copy is in use.

## [0.10.0] - 2027-01-01

### Added
- **Every step of an answer.** A line such as "14 steps, 3 commands, 1 failed" stands at each answer. Opened, it shows all
  steps with the output of the commands, also those of helpers and, in a relay, whose step it was. It stays after the
  answer and after a restart. Outputs are cleaned of secrets that Mirk knows, shortened, and kept for 30 days.
- **The new tab *Changes*** shows file by file what an answer or the whole chat changed, with all lines: a change of a
  thousand lines is there from the first to the last. The project folder has to use Git, and files that Git ignores are
  not looked at. Of files over 1 MB and of files on other computers Mirk may only show a part. It keeps the lines for up
  to 30 days, and the names and numbers as long as the chat.
- **Comment on changed lines** there. All comments go out as one message, and they wait until you send them, also when
  Mirk is closed in between.

### Changed
- The live line can be opened to see the steps so far.

### Fixed
- The card of an answer also shows files that a model changed before it failed.
- A message that waited behind a stopped answer no longer gets its changes.
- Changes in files between 256 KB and 1 MB are told apart from what was there before.
- On a connected computer Mirk also sees work that the agent staged or committed.
- A command that Claude moves to the background because it takes too long no longer counts as passed.

## [0.9.2] - 2026-12-31

### Added
- **How long answers take.** *Providers* shows, next to the tokens of the last 30 days, when an answer gives its first
  sign of work and when it is done, how often Auto changed the model within a chat, and what the Judge did.
- **What is left of your Codex plan.** Mirk asks the Codex program for its limits: after an answer, and when you look at
  the models and the numbers are older than 30 minutes. So they are right also when you use Codex elsewhere.
- Auto learns from what happened: from tests, from the Judge, and when you say that something still does not work. It
  counts for a model and a kind of work from five results with tests on, or about twelve reviews without tests.

### Changed
- **A chat keeps its model.** Another model first has to read the whole chat anew, which takes time and uses up your plan.
  Auto now changes only for work that is clearly harder than the model is good for, or when its last try failed. In five
  chats that we played through with the Claude models, the model changed once instead of 15 times in 48 messages. After
  a longer break (about an hour with Claude, half an hour with Codex) or after *Compact context* it chooses anew for the
  next real task. A task of several parts in a longer chat is done by the model that knows the chat.
- **The Judge knows what you asked for.** After "apply it now" it saw only these three words. Now it gets the task, what
  you added later, the answer before, and the test results. It answers in a fixed form where the program supports that.
- **Tests before the Judge.** With *Judge: Auto*, when a test fails at the end of an answer, the agent corrects it once,
  before anybody looks at it. Tests that prove a small change take the place of the Judge. Security work still goes to
  the Judge at once, and Morse checks its own work. *Token saver: Off* turns this off.
- An answer says when passed tests took the place of the Judge, and when the Judge did not answer.
- Models of Antigravity no longer judge.

### Fixed
- A used-up plan of Claude Code no longer blocks the Claude models of Antigravity, and the other way round. Antigravity
  does not tell its limits: Mirk says so, and knows of one only after a refused message.
- The reset times that Codex and Google name are understood. When none was named, Mirk says when it tries again instead
  of inventing one.
- Codex stays available while credits that you bought pay for it. After you sign in with another account, the numbers of
  the one before are gone.
- Mirk finds the Claude Code of the Claude app again, which now lies one folder deeper.
- A file that a command changed after the tests makes their result old, also when no tool told of the change.

## [0.9.1] - 2026-12-31

### Added
- **Name a file with @.** Type `@` in the message box and a few letters, and Mirk lists the files and folders of the
  project; what you worked on last comes first. Enter puts the path into the message, Tab goes into a folder.
  - It shows what git counts as part of the project, and also works in projects on a connected computer.
- **Search in all chats.** The search of the sidebar (Ctrl+K) also looks through the messages. It shows the place, and
  a click opens the chat there with the words marked.

### Changed
- Mirk opens faster: the last chat is fetched together with the lists, and the start picture goes as soon as the chat is
  there. With a very long last chat the page opened after 0.45 instead of 0.67 seconds in our test.
- A search with several words finds chats that have all of them, in any order. *Find in a chat* does the same when no
  message has the words side by side, and it no longer minds accents.

## [0.9.0] - 2026-12-31

### Added
- **Talk to the agent while it works.** Enter hands your message to Claude or Codex at once, and it takes it into
  account at its next step. Alt+Enter, or the button with the clock, sends it after the answer as before. A message
  that waits has *Send now*.
- **Pictures in a message.** Paste a picture, drop it on the window or choose a file: Claude and Codex see it. Up to ten
  for one message; Mirk makes large ones smaller.
- **Servers and long commands go on after the answer.** What Claude starts in the background, for example a dev server,
  used to end two minutes after its answer at the latest. Now it runs for up to an hour, and a line above the message
  box shows it with a *Stop* button. When a command ends, *Go on* asks the agent to look at the result.
  - This works for Claude on this computer. Claude Code itself may end a command earlier, usually after 30 minutes.
- **Access "Auto".** Claude and Codex check each command themselves, and ask you only when they are not sure. Where the
  tool or the model cannot do that, *Auto* works like *Auto-Edit*.
- Mirk Studio on Windows: a notice of Windows says which chat is done or needs your answer while you are in another
  window or Mirk runs next to the clock. A click opens the chat. The menu of the icon next to the clock turns it off.

### Changed
- Another model, effort or access for a chat with Claude takes milliseconds. Claude Code is not started again for it, so
  what runs in the background goes on. Only a change to *Full Auto* still needs a new start.
- *Full Auto* is no longer the recommended choice, *Auto* is: *Full Auto* runs everything without a check, and Anthropic
  recommends that only for isolated computers.

### Fixed
- When Claude gives work to helpers, the answer waits until they are done. Mirk ended it too early, and what they had
  found was lost.

## [0.8.6] - 2026-12-30

### Added
- **Open a project without copying paths.** One small window shows the projects that Mirk finds on this computer. You
  type a few letters of the name and press Enter, step into folders, or make a new one.
  - Mirk Studio on Windows also opens the folder window of Windows, and takes a folder that you drop on it.
  - A folder outside your home folder, such as one on another drive, can be used once you chose it there yourself.
- **Find in a chat** with Ctrl+F (⌘F): it also searches messages that are not on the screen yet.
- The card with the changed files says how many lines it does not show, and shows up to 180.
- Mirk Studio on Windows: Ctrl with + and - makes everything larger or smaller, Ctrl+0 sets it back. The button in the
  taskbar lights up when an answer is there or a chat asks something while you are in another window.

### Changed
- Long chats are fast. A chat opens with its last 150 messages, and earlier ones come as you scroll up. With 4,900
  messages it opens in a quarter of a second, not in more than one, and typing and scrolling no longer stutter.
- The first words of an answer appear at once, and the end of an answer loads only the last messages again.
- *Auto* chooses the effort from the kind of the work. The length of a message alone no longer leads to the highest
  level, which used up your plan quickly. When you say that something still does not work, it goes one level up.
- *Auto* looks at the whole chat when it chooses the model, not only at the last message.
- Choosing the model for a long text takes a moment instead of seconds: 60 milliseconds, not 13 seconds, for 190,000
  characters. Suggestions while you type come sooner too.
- Below 1,080 pixels, the panel on the right opens over the chat; until now its button did nothing there. The title bar
  and the Live Stage fit narrow windows.
- Projects that you folded in the list stay folded after a restart.
- Mirk Studio on Windows: because a folder can be dropped on the window now, text and pictures that are not a file can
  no longer be dragged into it. Copy and paste them.

### Fixed
- After a first start, the models of Claude could stay switched off for *Auto*. Models that only Mirk itself had
  switched off go on; the ones that you switched off stay off.
- *Auto* no longer takes a local model that nobody knows, such as one for customer service, while there are others.
  You can still choose it.
- Models of Google for pictures, music, speech, robots and live talk are no longer offered for a chat.
- The card with the changed files shows exactly what the agent did in its turn: also work that it staged, committed or
  took back and new files that it deleted, and not the lines that you had changed before in the same file. A pull, a
  merge, a rebase or another branch adds nothing of others to it. A moved file stands there once, with what is
  different in it, and files are named from the folder of the project. A turn that made only pictures or other files
  without lines has a card too.
- The content of a private key no longer stands on that card or goes to the Judge. Passwords and keys are hidden in
  removed lines too, and where they are given as an option, such as `--password=`.
- A review by Mirk's own checks is no longer shown as one by the Judge.
- When a project folder was moved, choosing the new place in one of its chats moves the whole project.
- A name for a new project that Windows does not allow is refused with the reason, instead of making a folder with
  another name.
- What you selected or unfolded in an answer stays so when the answer is finished.
- Keyboard shortcuts no longer work on the page behind an open window, and the keyboard keeps its place in lists that
  are drawn again.
- A second command in the terminal says that the first one still runs. It disappeared without a word.
- The note about a message that is too long says how long it is and what to do.

## [0.8.5] - 2026-12-29

### Changed
- The usage limits of Claude come from Claude Code itself: it tells them in the chats that Mirk runs, and Mirk
  remembers them until their time is over or another account signs in. They are known after the first answer. The
  limits of the Gemini CLI are known only after it refused a message, because it does not tell them.
- A refused limit blocks Claude in Mirk for one hour at most, not until the end of the week. Then the next message
  may ask again, because a new plan or usage credits can end the limit early. *Verify* does so at once.
- When only the limit of one model family is used up (Opus, Sonnet or Fable), the others stay available.
- `MIRK_USAGE_CHECKS=off` now turns off only the question for the balance of your Morse key.

### Fixed
- Connections within the computer can break or hang, for example because of other software. Mirk now lives with it:
  - The page asks again when an answer does not come, and one request without an answer no longer holds up others.
  - A message, a Stop or a command that arrives twice runs once, also when Mirk was restarted in between.
  - A message that did not reach Mirk does not start after you pressed Stop, and its text comes back.
  - The messages of a chat arrive in the order in which you wrote them.
  - The answer and the text that is being written appear after a lost connection without a click.
  - A new chat or a sync that comes late no longer takes you away from what you are writing, and a message for a
    new chat goes to that chat, whatever you clicked before it was there.
  - A message without an answer is in the box again when you close the page and come back, if it did not arrive.
  - The window loads its page again when the start did not succeed, instead of showing the start picture for good.
  - Mirk Studio and `mirk studio` no longer start a second Mirk beside a running one because one question to it got
    lost. The second one ended the work of the first.
  - Local models, `mirk session` and the sign-in for a computer over SSH try again. A connection to a local model
    that hangs holds up the answer for a second, not for up to 15.
- What you write while a new chat is being made is no longer erased when you click another chat meanwhile.
- A text that waited in the box of a chat is no longer sent together with a new one before you have seen it.
- A first message that you stopped stays in the box, also when you send one in another chat meanwhile.
- Windows: a usage limit that was reached in the first hour after the computer was started broke off the running
  message without a reason. It is now noted like any other limit.

### Security
- Mirk no longer uses the sign-in tokens of Claude Code and the Gemini CLI, and no longer calls internal addresses
  of Anthropic and Google to read usage limits.

## [0.8.4] - 2026-12-28

### Added
- Before Mirk changes the database for a new version, it saves a copy of it in the same folder, for example
  `~/.mirk/mirk.db.backup-v11-20261228T005912Z`. With the copy you can go back to an older Mirk: see *Going back
  to an older version* in the README. Copies are removed after 30 days. If the copy cannot be written, Mirk changes
  nothing and says so.

### Changed
- The database gets its new version as a whole or not at all. When it fails, older versions can still open it.
- When the database cannot be opened, Mirk Studio says so at once and no longer tries it again for each port. A
  large database has the time it needs to get its new version.

### Security
- Linux: a package of the window toolkit (`field-offset`) is updated, because its earlier versions were withdrawn for
  a memory error. The programs for Windows do not contain it.

## [0.8.3] - 2026-12-27

### Added
- *Preview*, a third tab at the right of the chat: pages, pictures, PDFs and documents that the chat made, dev
  servers that run on this computer, and other pages of the folder. A page is shown again when its file changes.
  File names in a message open there. A shown page has no access to Mirk or to the other files of the folder.
- Chats can be renamed and archived. *Archived* is at the end of the list.
- The list shows which chats work, also those that are not open.
- What is typed but not sent stays with its chat, also after a restart, when the chat turns out to be a copy, or
  when it is typed while another chat opens. Files can be pasted or dropped into the message box, and a waiting
  message can be taken back to be changed.

### Changed
- A conversation is one row in the list. Claude and Codex keep several files for one conversation (older copies,
  parts from before a new session, runs of Mirk itself); Mirk listed each of them. Copies are hidden and nothing
  of them is deleted. Forks and earlier parts are below the chat to which they belong. A project is not listed
  when all its chats are archived or stand under a chat of another project.
- Chats have the names that they have in the Claude app and in Claude Code, and chats that are archived there are
  archived in Mirk too, until you decide otherwise in Mirk.
- *New chat* opens the empty chat of the project if there is one.
- The database has a new version (12). Mirk 0.8.2 and older cannot open it any more.

### Fixed
- A message that was taken back or corrected in the tool no longer stays beside its new version.
- Chats that the first versions of Mirk imported no longer hold the conversation twice, once with a row for each
  run of a tool. A message goes only when the source that was read has it: a shorter copy of a transcript, or the
  tool's list of prompts alone, takes nothing away.
- A second Mirk that starts while the database gets its new version waits for it.
- A half-written answer is there again after a look at another chat or a reload, and a second pass no longer
  replaces the text of the first one.
- A long answer no longer depends on one request that stays open for all of its time.
- Tables, nested lists, numbered lists, quotes and links in answers look as they should, also while the answer is
  being written. Code can be copied and wrapped. The chat stays where you read when something new comes.
- When Mirk is closed or fails during an answer, the chat keeps what was written and says what happened. Messages
  that were waiting then do not start by themselves at the next start.
- A message that is sent right after an answer no longer disappears from the chat for a while, and one that could
  not be sent is no longer lost when you have already typed the next one.
- A chat that is deleted in another window while it works no longer stays open as "Working".
- Notices are shown below the title bar and no longer cover the buttons of the message box.
- Imported chats: pictures, long pasted texts, messages typed while Claude worked, and commands are there; runs of
  helpers and the texts that tools send to themselves are not. Messages that an earlier version left out get
  their place. Messages that Claude Code writes twice after a compaction are there once, and answers that ended
  at the same moment as a tool are no longer taken for old ones.
- *Remote* shows each session once, says what is new in it, and follows sessions that end or move.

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

[Unreleased]: https://github.com/wapisocom/mirk/compare/v0.12.0...HEAD
[0.12.0]: https://github.com/wapisocom/mirk/compare/v0.11.1...v0.12.0
[0.11.1]: https://github.com/wapisocom/mirk/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/wapisocom/mirk/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/wapisocom/mirk/compare/v0.9.2...v0.10.0
[0.9.2]: https://github.com/wapisocom/mirk/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/wapisocom/mirk/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/wapisocom/mirk/compare/v0.8.6...v0.9.0
[0.8.6]: https://github.com/wapisocom/mirk/compare/v0.8.5...v0.8.6
[0.8.5]: https://github.com/wapisocom/mirk/compare/v0.8.4...v0.8.5
[0.8.4]: https://github.com/wapisocom/mirk/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/wapisocom/mirk/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/wapisocom/mirk/compare/v0.8.1...v0.8.2
[0.4.0]: https://github.com/wapisocom/mirk/compare/v0.3.1...v0.4.0
