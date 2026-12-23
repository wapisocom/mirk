//! Sets up the official command-line tools (Claude Code, Codex, Antigravity, Gemini) by itself:
//! no terminal window, no question, no Node.js needed beforehand.
//!
//! Mirk downloads the vendor's own file over HTTPS, compares it with the checksum the vendor
//! publishes and puts it where the vendor's installer would. It does not run the vendors'
//! `irm … | iex` scripts: a hidden PowerShell that runs downloaded text is what antivirus
//! programs are built to stop.
//!
//! * Claude Code: `claude install` of the downloaded program, into `~/.local/bin`.
//! * Antigravity: `%LOCALAPPDATA%\agy\bin` on Windows, `~/.local/bin` elsewhere.
//! * Codex: `~/.mirk/tools/codex/<version>`.
//! * Gemini: npm package, in Mirk's own copy of Node.js at `~/.mirk/tools/node/<version>`.
//!
//! `PATH`, shell profiles and an existing installation are never changed.

use crate::agents::{self, AgentKind};
use crate::providers::ProviderId;
use crate::sdk_bin::{self, ProcessTreeGuard};
use serde::Deserialize;
use sha2::{Digest, Sha256, Sha512};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Nothing Mirk installs is bigger than this.
const MAX_DOWNLOAD_BYTES: u64 = 1_200_000_000;
/// For unpacking and installers. Installers run behind everything else, so a busy computer makes
/// them very slow, and `claude install` alone makes up to three downloads of at most 10 minutes each.
const SETUP_TIMEOUT: Duration = Duration::from_secs(35 * 60);
/// Antivirus programs read a new 200 MB program completely before it may start.
const FIRST_START_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Claude,
    Codex,
    Antigravity,
    Gemini,
}

impl Tool {
    /// In the order they are set up: the ones without Node.js first.
    pub const ALL: [Tool; 4] = [Tool::Claude, Tool::Codex, Tool::Antigravity, Tool::Gemini];

    /// The command name.
    pub fn program(self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Antigravity => "agy",
            Tool::Gemini => "gemini",
        }
    }

    pub fn from_program(program: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.program() == program)
    }

    pub fn provider(self) -> ProviderId {
        match self {
            Tool::Claude => ProviderId::ClaudeCode,
            Tool::Codex => ProviderId::OpenAiCodex,
            Tool::Antigravity => ProviderId::Antigravity,
            Tool::Gemini => ProviderId::GoogleGemini,
        }
    }

    pub fn from_provider(provider: ProviderId) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.provider() == provider)
    }

    fn override_var(self) -> &'static str {
        match self {
            Tool::Claude => "MIRK_CLAUDE_BIN",
            Tool::Codex => "MIRK_CODEX_BIN",
            Tool::Antigravity => "MIRK_AGY_BIN",
            Tool::Gemini => "MIRK_GEMINI_BIN",
        }
    }

    /// The person points Mirk at a program of their own.
    pub fn is_overridden(self) -> bool {
        std::env::var_os(self.override_var()).is_some_and(|v| !v.is_empty())
    }

    /// The real program, not a leftover data folder or the desktop app. Blocking.
    pub fn find(self) -> Option<PathBuf> {
        self.find_with(false)
    }

    /// [`Self::find`] with file checks only.
    pub fn find_quick(self) -> Option<PathBuf> {
        self.find_with(true)
    }

    fn find_with(self, quick: bool) -> Option<PathBuf> {
        let mut extra: Vec<PathBuf> = std::env::var_os(self.override_var())
            .map(PathBuf::from)
            .into_iter()
            .collect();
        if self == Tool::Antigravity {
            // Older versions of the desktop app put a launcher of the same name on the PATH that
            // only opens a window.
            extra.push(InstallPlaces::default().agy_path());
            extra.push(PathBuf::from(
                "/Applications/Antigravity.app/Contents/Resources/app/bin/agy",
            ));
        }
        if quick {
            sdk_bin::locate_sdk_binary_quick(&[self.program()], &extra)
        } else {
            sdk_bin::locate_sdk_binary(&[self.program()], &extra)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolInstallErrorCode {
    /// The server could not be reached or the download broke off.
    Network,
    DiskFull,
    /// Windows, antivirus or a company rule refused the file.
    Blocked,
    /// The vendor has no build for this computer.
    Unsupported,
    /// A step did not end within its limit.
    TimedOut,
    Other,
}

impl ToolInstallErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::DiskFull => "disk_full",
            Self::Blocked => "blocked",
            Self::Unsupported => "unsupported",
            Self::TimedOut => "timed_out",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{detail}")]
pub struct ToolInstallError {
    pub code: ToolInstallErrorCode,
    /// For the log. What a person reads comes from [`Self::message`].
    pub detail: String,
}

impl ToolInstallError {
    fn new(code: ToolInstallErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    fn other(detail: impl Into<String>) -> Self {
        Self::new(ToolInstallErrorCode::Other, detail)
    }

    fn http(what: &str, e: &reqwest::Error) -> Self {
        Self::new(
            ToolInstallErrorCode::Network,
            format!(
                "{what}: {}",
                e.to_string().chars().take(300).collect::<String>()
            ),
        )
    }

    fn io(what: &str, e: &std::io::Error) -> Self {
        let code = match (e.kind(), e.raw_os_error()) {
            // ENOSPC; ERROR_DISK_FULL and ERROR_HANDLE_DISK_FULL
            (_, Some(28)) if cfg!(unix) => ToolInstallErrorCode::DiskFull,
            (_, Some(112 | 39)) if cfg!(windows) => ToolInstallErrorCode::DiskFull,
            // ERROR_VIRUS_INFECTED, ERROR_VIRUS_DELETED, ERROR_ACCESS_DISABLED_BY_POLICY
            (_, Some(225 | 226 | 1260)) if cfg!(windows) => ToolInstallErrorCode::Blocked,
            (ErrorKind::PermissionDenied, _) => ToolInstallErrorCode::Blocked,
            _ => ToolInstallErrorCode::Other,
        };
        Self::new(code, format!("{what}: {e}"))
    }

    /// One plain sentence.
    pub fn message(&self, name: &str) -> String {
        match self.code {
            ToolInstallErrorCode::Network => {
                "No internet connection. Setup goes on when you are online.".to_string()
            }
            ToolInstallErrorCode::DiskFull => {
                format!("There is not enough free disk space to set up {name}.")
            }
            ToolInstallErrorCode::Blocked => format!(
                "This computer's security settings did not allow {name} to be set up. Mirk will try again."
            ),
            ToolInstallErrorCode::Unsupported => {
                format!("{name} is not available for this kind of computer.")
            }
            ToolInstallErrorCode::TimedOut | ToolInstallErrorCode::Other => {
                format!("{name} could not be set up yet. Mirk will try again.")
            }
        }
    }
}

type Outcome<T> = Result<T, ToolInstallError>;

/// Where the files come from and go to; tests use their own.
#[derive(Debug, Clone)]
pub struct InstallPlaces {
    pub claude_base: String,
    pub agy_manifests: String,
    pub codex_base: String,
    pub node_base: String,
    pub home: PathBuf,
    /// `%LOCALAPPDATA%` (Windows only).
    pub local_app_data: Option<PathBuf>,
    /// Plain HTTP is for tests on this computer.
    pub allow_http: bool,
}

impl Default for InstallPlaces {
    fn default() -> Self {
        Self {
            claude_base: "https://downloads.claude.ai/claude-code-releases".to_string(),
            agy_manifests:
                "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests"
                    .to_string(),
            codex_base: "https://releases.openai.com/codex".to_string(),
            node_base: "https://nodejs.org/dist".to_string(),
            home: sdk_bin::user_home_dir(),
            local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            allow_http: false,
        }
    }
}

impl InstallPlaces {
    fn tools_dir(&self) -> PathBuf {
        self.home.join(".mirk").join("tools")
    }

    fn agy_path(&self) -> PathBuf {
        match &self.local_app_data {
            Some(local) if cfg!(windows) => local.join("agy").join("bin").join("agy.exe"),
            _ => self.home.join(".local").join("bin").join("agy"),
        }
    }

    fn client(&self) -> Outcome<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .https_only(!self.allow_http)
            .user_agent("mirk")
            .build()
            .map_err(|e| ToolInstallError::http("starting the download", &e))
    }
}

/// Downloads and sets up the newest official `tool`. The caller makes sure only one runs at once.
pub async fn install_tool(tool: Tool, places: &InstallPlaces) -> Outcome<()> {
    let client = places.client()?;
    let work = WorkDir::create(&places.tools_dir())?;
    // Windows does not replace the file of a running program.
    end_waiting_programs(tool).await;
    match tool {
        Tool::Claude => install_claude(places, &client, &work.0).await,
        Tool::Codex => install_codex(places, &client, &work.0).await,
        Tool::Antigravity => install_agy(places, &client, &work.0).await,
        Tool::Gemini => install_gemini(places, &client, &work.0).await,
    }?;
    // They may have been needed meanwhile, and would go on with the old version.
    end_waiting_programs(tool).await;
    Ok(())
}

/// Mirk's own programs of `tool`; see [`agents::restart`].
async fn end_waiting_programs(tool: Tool) {
    let Some(kind) = AgentKind::from_provider(tool.provider()) else {
        return;
    };
    let program = tokio::task::spawn_blocking(move || tool.find_quick()).await;
    if let Ok(Some(program)) = program {
        agents::restart(kind, &program).await;
    }
}

/// Whether the servers for `tool` can be reached right now.
pub async fn tool_source_reachable(tool: Tool, places: &InstallPlaces) -> bool {
    let url = match tool {
        Tool::Claude => format!("{}/latest", places.claude_base),
        Tool::Codex => format!("{}/channels/latest", places.codex_base),
        Tool::Antigravity => format!("{}/{}.json", places.agy_manifests, agy_platform()),
        Tool::Gemini => format!("{}/index.json", places.node_base),
    };
    let Ok(client) = places.client() else {
        return false;
    };
    // Any answer at all means there is a connection.
    client
        .head(url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .is_ok()
}

/// A folder for one setup, deleted when it is over.
struct WorkDir(PathBuf);

const WORK_PREFIX: &str = ".setup-";

/// Clears away what a setup left in `tools` when Mirk was closed in the middle of it.
pub fn remove_old_work(tools: &Path) {
    WorkDir::remove_old(tools);
}

impl WorkDir {
    fn remove_old(tools: &Path) {
        for entry in std::fs::read_dir(tools).into_iter().flatten().flatten() {
            let ours = entry.file_name().to_string_lossy().starts_with(WORK_PREFIX);
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(3 * 3600));
            if ours && old {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn create(tools: &Path) -> Outcome<Self> {
        Self::remove_old(tools);
        let dir = tools.join(format!("{WORK_PREFIX}{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| ToolInstallError::io("creating the setup folder", &e))?;
        Ok(Self(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // A program that ran from here can keep its file open for a moment.
        for _ in 0..5 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------------------------

enum Checksum<'a> {
    Sha256(&'a str),
    Sha512(&'a str),
}

impl Checksum<'_> {
    fn is_valid(&self) -> bool {
        let (hex, len) = match self {
            Self::Sha256(h) => (h, 64),
            Self::Sha512(h) => (h, 128),
        };
        hex.len() == len && hex.chars().all(|c| c.is_ascii_hexdigit())
    }
}

async fn get_text(client: &reqwest::Client, url: &str) -> Outcome<String> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| ToolInstallError::http("reading the version list", &e))?;
    if !response.status().is_success() {
        return Err(ToolInstallError::other(format!(
            "{url} answered {}",
            response.status()
        )));
    }
    response
        .text()
        .await
        .map_err(|e| ToolInstallError::http("reading the version list", &e))
}

fn parse_json<T: for<'de> Deserialize<'de>>(text: &str, what: &str) -> Outcome<T> {
    serde_json::from_str(text).map_err(|e| ToolInstallError::other(format!("{what}: {e}")))
}

/// Writes `url` to `dest`; the file only stays when its checksum is the published one.
async fn download(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected: Checksum<'_>,
) -> Outcome<()> {
    if !expected.is_valid() {
        return Err(ToolInstallError::other(
            "the published checksum is unusable",
        ));
    }
    let result = download_unchecked(client, url, dest, &expected).await;
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

async fn download_unchecked(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected: &Checksum<'_>,
) -> Outcome<()> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| ToolInstallError::http("downloading", &e))?;
    if !response.status().is_success() {
        return Err(ToolInstallError::other(format!(
            "{url} answered {}",
            response.status()
        )));
    }
    let mut file =
        std::fs::File::create(dest).map_err(|e| ToolInstallError::io("saving the download", &e))?;
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();
    let mut size = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ToolInstallError::http("downloading", &e))?
    {
        size += chunk.len() as u64;
        if size > MAX_DOWNLOAD_BYTES {
            return Err(ToolInstallError::other("the download is far too big"));
        }
        match expected {
            Checksum::Sha256(_) => sha256.update(&chunk),
            Checksum::Sha512(_) => sha512.update(&chunk),
        }
        file.write_all(&chunk)
            .map_err(|e| ToolInstallError::io("saving the download", &e))?;
    }
    file.sync_all()
        .map_err(|e| ToolInstallError::io("saving the download", &e))?;
    let same = match expected {
        Checksum::Sha256(want) => hex::encode(sha256.finalize()).eq_ignore_ascii_case(want),
        Checksum::Sha512(want) => hex::encode(sha512.finalize()).eq_ignore_ascii_case(want),
    };
    if same {
        Ok(())
    } else {
        Err(ToolInstallError::other(
            "the download does not match its published checksum",
        ))
    }
}

/// `1.2.3` or `1.2.3-beta.1`: safe as a folder name and in an address.
fn checked_version(text: &str) -> Outcome<&str> {
    let v = text.trim();
    let mut numbers = v.splitn(3, '.');
    let plain = |s: Option<&str>| {
        s.is_some_and(|s| !s.is_empty() && s.len() < 8 && s.chars().all(|c| c.is_ascii_digit()))
    };
    let ok = plain(numbers.next())
        && plain(numbers.next())
        && numbers.next().is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_ascii_digit())
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                && !rest.contains("..")
        });
    if ok && v.len() < 60 {
        Ok(v)
    } else {
        Err(ToolInstallError::other(format!(
            "not a version: {}",
            v.chars().take(60).collect::<String>()
        )))
    }
}

fn unsupported() -> ToolInstallError {
    ToolInstallError::new(
        ToolInstallErrorCode::Unsupported,
        format!(
            "no official build for {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    )
}

/// `x64` or `arm64`; `None` for processors none of the vendors build for.
fn arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

fn is_musl() -> bool {
    cfg!(target_os = "linux")
        && ["x86_64", "aarch64"]
            .iter()
            .any(|a| Path::new(&format!("/lib/libc.musl-{a}.so.1")).exists())
}

fn make_executable(path: &Path) -> Outcome<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| ToolInstallError::io("marking the program as runnable", &e))?;
    }
    let _ = path;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Running the downloaded programs
// ---------------------------------------------------------------------------------------------

/// A file for what a step prints. Its name goes away at once, its contents with the last handle.
///
/// Not a pipe: a helper that an installer leaves running keeps the pipe open, and waiting for its
/// end then lasts until the time limit although the installer is done.
fn output_file() -> std::io::Result<std::fs::File> {
    let path = std::env::temp_dir().join(format!("mirk-step-{}.log", uuid::Uuid::new_v4()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .open(&path)?;
    let _ = std::fs::remove_file(&path);
    Ok(file)
}

/// Runs a program without a window; ends the whole process tree when it takes too long. Returns
/// what it printed.
///
/// At normal priority: these steps need only seconds of work, but with a lower priority a fully
/// used processor stretched them to ten minutes.
async fn run_step(
    bin: &Path,
    args: &[&str],
    dir: &Path,
    path_first: Option<&Path>,
    limit: Duration,
) -> Outcome<String> {
    let mut cmd =
        sdk_bin::cli_command(bin, args).map_err(|e| ToolInstallError::other(e.to_string()))?;
    let save = |e: std::io::Error| ToolInstallError::io("saving what a step prints", &e);
    let mut printed = output_file().map_err(save)?;
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(printed.try_clone().map_err(save)?)
        .stderr(printed.try_clone().map_err(save)?)
        // npm then also trusts certificates that a company or antivirus added to this computer.
        .env("NODE_USE_SYSTEM_CA", "1")
        .kill_on_drop(true);
    if let Some(first) = path_first {
        cmd.env("PATH", path_with_first(first));
    }
    sdk_bin::apply_no_window_tokio(&mut cmd);
    let name = bin
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolInstallError::io(&format!("starting {name}"), &e))?;
    // Declared after the child, so it runs before the child handle goes away.
    let mut guard = ProcessTreeGuard::new(child.id());
    let status = match tokio::time::timeout(limit, child.wait()).await {
        Err(_) => {
            return Err(ToolInstallError::new(
                ToolInstallErrorCode::TimedOut,
                format!("{name} did not finish within {} s", limit.as_secs()),
            ))
        }
        Ok(Err(e)) => return Err(ToolInstallError::io(&format!("running {name}"), &e)),
        Ok(Ok(status)) => status,
    };
    guard.disarm();
    let mut raw = Vec::new();
    // Only for the log, so a problem here is no failure. Nothing prints this much.
    let _ = printed
        .rewind()
        .and_then(|()| printed.take(1_000_000).read_to_end(&mut raw));
    let text = String::from_utf8_lossy(&raw).to_string();
    if status.success() {
        return Ok(text);
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(4)..].join(" ");
    Err(ToolInstallError::other(format!(
        "{name} ended with {status}: {}",
        tail.chars().take(400).collect::<String>()
    )))
}

fn path_with_first(first: &Path) -> std::ffi::OsString {
    let rest = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(first.to_path_buf()).chain(std::env::split_paths(&rest)))
        .unwrap_or(rest)
}

/// Starts a new program once. Its checksum is already proven, so a computer that is only too slow
/// to answer in time does not count against it.
async fn check_first_start(program: &Path, dir: &Path, limit: Duration) -> Outcome<()> {
    match run_step(program, &["--version"], dir, None, limit).await {
        Err(e) if e.code == ToolInstallErrorCode::TimedOut => {
            tracing::info!("{e}; kept, its checksum is right");
            Ok(())
        }
        other => other.map(drop),
    }
}

/// Unpacks with the system's own `tar` (part of Windows since 2018). `into` must be next to the
/// archive: Windows' `tar` cannot open a full path with letters outside the system's code page.
async fn untar(archive: &Path, into: &Path) -> Outcome<()> {
    std::fs::create_dir_all(into).map_err(|e| ToolInstallError::io("unpacking", &e))?;
    let tar = match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => PathBuf::from(root).join("System32").join("tar.exe"),
        _ => PathBuf::from("tar"),
    };
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let archive = format!("../{name}");
    run_step(&tar, &["-xzf", &archive], into, None, SETUP_TIMEOUT)
        .await
        .map(drop)
}

/// Renames; on Windows it waits up to 30 s for another program (often antivirus) that still has
/// one of the new files open.
async fn rename_patiently(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            // 32: ERROR_SHARING_VIOLATION
            Err(e)
                if cfg!(windows)
                    && tries < 60
                    && (e.kind() == ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(32)) =>
            {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            done => return done,
        }
    }
}

/// Puts the finished folder `from` at `<root>/<version>` and clears away the ones it replaces.
async fn put_in_place(from: &Path, root: &Path, version: &str, work: &Path) -> Outcome<PathBuf> {
    let what = "putting the files in place";
    std::fs::create_dir_all(root).map_err(|e| ToolInstallError::io(what, &e))?;
    let target = root.join(version);
    // Moving first: a folder whose program is running cannot be moved, and then stays whole.
    let retire = |dir: &Path, n: usize| std::fs::rename(dir, work.join(format!("old-{n}")));
    if target.exists() {
        retire(&target, 0).map_err(|e| ToolInstallError::io(what, &e))?;
    }
    if let Err(e) = rename_patiently(from, &target).await {
        // The version that worked before goes back; without one this does nothing.
        let _ = rename_patiently(&work.join("old-0"), &target).await;
        return Err(ToolInstallError::io(what, &e));
    }
    let others = std::fs::read_dir(root).into_iter().flatten().flatten();
    for (n, entry) in others.filter(|e| e.path() != target).enumerate() {
        let _ = retire(&entry.path(), n + 1);
    }
    Ok(target)
}

// ---------------------------------------------------------------------------------------------
// The four tools
// ---------------------------------------------------------------------------------------------

fn claude_platform() -> Option<String> {
    let arch = arch()?;
    Some(match std::env::consts::OS {
        "windows" => format!("win32-{arch}"),
        "macos" => format!("darwin-{arch}"),
        "linux" if is_musl() => format!("linux-{arch}-musl"),
        "linux" => format!("linux-{arch}"),
        _ => return None,
    })
}

async fn install_claude(
    places: &InstallPlaces,
    client: &reqwest::Client,
    work: &Path,
) -> Outcome<()> {
    #[derive(Deserialize)]
    struct Manifest {
        platforms: std::collections::HashMap<String, Build>,
    }
    #[derive(Deserialize)]
    struct Build {
        checksum: String,
    }
    let platform = claude_platform().ok_or_else(unsupported)?;
    let base = &places.claude_base;
    let latest = get_text(client, &format!("{base}/latest")).await?;
    let version = checked_version(&latest)?;
    let text = get_text(client, &format!("{base}/{version}/manifest.json")).await?;
    let manifest: Manifest = parse_json(&text, "the Claude Code version list")?;
    let build = manifest.platforms.get(&platform).ok_or_else(unsupported)?;
    let file = if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    };
    let program = work.join(file);
    download(
        client,
        &format!("{base}/{version}/{platform}/{file}"),
        &program,
        Checksum::Sha256(&build.checksum),
    )
    .await?;
    make_executable(&program)?;
    run_step(&program, &["install", "latest"], work, None, SETUP_TIMEOUT)
        .await
        .map(drop)
}

fn agy_platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = if arch() == Some("arm64") {
        "arm64"
    } else {
        "amd64"
    };
    format!("{os}_{arch}")
}

async fn install_agy(places: &InstallPlaces, client: &reqwest::Client, work: &Path) -> Outcome<()> {
    #[derive(Deserialize)]
    struct Manifest {
        url: String,
        sha512: String,
    }
    if arch().is_none() || is_musl() {
        return Err(unsupported());
    }
    let url = format!("{}/{}.json", places.agy_manifests, agy_platform());
    let manifest: Manifest = parse_json(
        &get_text(client, &url).await?,
        "the Antigravity version list",
    )?;
    let packed = manifest.url.ends_with(".tar.gz");
    let file = work.join(if packed { "agy.tar.gz" } else { "agy.download" });
    download(
        client,
        &manifest.url,
        &file,
        Checksum::Sha512(&manifest.sha512),
    )
    .await?;
    let program = if packed {
        let into = work.join("agy");
        untar(&file, &into).await?;
        into.join("antigravity")
    } else {
        file
    };
    make_executable(&program)?;
    let target = places.agy_path();
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ToolInstallError::io("creating the Antigravity folder", &e))?;
    }
    // Not a rename: the home folder and the program folder can be on different drives.
    let half = target.with_extension("mirk-new");
    let saved = match std::fs::copy(&program, &half) {
        Ok(_) => rename_patiently(&half, &target).await,
        Err(e) => Err(e),
    };
    saved.map_err(|e| {
        let _ = std::fs::remove_file(&half);
        ToolInstallError::io("saving Antigravity", &e)
    })
}

fn codex_target() -> Option<String> {
    let arch = match arch()? {
        "x64" => "x86_64",
        _ => "aarch64",
    };
    Some(match std::env::consts::OS {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "macos" => format!("{arch}-apple-darwin"),
        "linux" => format!("{arch}-unknown-linux-musl"),
        _ => return None,
    })
}

async fn install_codex(
    places: &InstallPlaces,
    client: &reqwest::Client,
    work: &Path,
) -> Outcome<()> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        #[serde(default)]
        digest: String,
    }
    let target = codex_target().ok_or_else(unsupported)?;
    let base = &places.codex_base;
    let text = get_text(client, &format!("{base}/channels/latest")).await?;
    let release: Release = parse_json(&text, "the Codex version list")?;
    let version = checked_version(release.tag_name.trim_start_matches("rust-v"))?;
    let name = format!("codex-package-{target}.tar.gz");
    let digest = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .and_then(|a| a.digest.strip_prefix("sha256:"))
        .ok_or_else(unsupported)?;
    let archive = work.join("codex.tar.gz");
    download(
        client,
        &format!("{base}/releases/{version}/{name}"),
        &archive,
        Checksum::Sha256(digest),
    )
    .await?;
    let unpacked = work.join("codex");
    untar(&archive, &unpacked).await?;
    let program = unpacked
        .join("bin")
        .join(if cfg!(windows) { "codex.exe" } else { "codex" });
    if !program.is_file() || !unpacked.join("codex-package.json").is_file() {
        return Err(ToolInstallError::other(
            "the Codex package is not laid out as expected",
        ));
    }
    make_executable(&program)?;
    check_first_start(&program, work, FIRST_START_TIMEOUT).await?;
    put_in_place(&unpacked, &places.tools_dir().join("codex"), version, work)
        .await
        .map(drop)
}

/// `node-v…` archive name part for this computer, and the archive's ending.
fn node_platform() -> Option<(String, &'static str)> {
    let arch = arch()?;
    if is_musl() {
        return None;
    }
    Some(match std::env::consts::OS {
        "windows" => (format!("win-{arch}"), "zip"),
        "macos" => (format!("darwin-{arch}"), "tar.gz"),
        "linux" => (format!("linux-{arch}"), "tar.gz"),
        _ => return None,
    })
}

async fn install_gemini(
    places: &InstallPlaces,
    client: &reqwest::Client,
    work: &Path,
) -> Outcome<()> {
    #[derive(Deserialize)]
    struct NodeVersion {
        version: String,
        /// `false`, or the name of the long-term line.
        lts: serde_json::Value,
    }
    let (platform, ending) = node_platform().ok_or_else(unsupported)?;
    let base = &places.node_base;
    let versions: Vec<NodeVersion> = parse_json(
        &get_text(client, &format!("{base}/index.json")).await?,
        "the Node.js version list",
    )?;
    let tag = versions
        .iter()
        .find(|v| v.lts.is_string())
        .map(|v| v.version.trim_start_matches('v'))
        .ok_or_else(|| ToolInstallError::other("no long-term Node.js version is listed"))?;
    let version = checked_version(tag)?;
    let folder = format!("node-v{version}-{platform}");
    let file = format!("{folder}.{ending}");
    let sums = get_text(client, &format!("{base}/v{version}/SHASUMS256.txt")).await?;
    let digest = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim() == file)
        .map(|(digest, _)| digest)
        .ok_or_else(unsupported)?;
    let archive = work.join(&file);
    download(
        client,
        &format!("{base}/v{version}/{file}"),
        &archive,
        Checksum::Sha256(digest),
    )
    .await?;
    let unpacked = work.join("node");
    if ending == "zip" {
        let into = unpacked.clone();
        tokio::task::spawn_blocking(move || unzip(&archive, &into))
            .await
            .map_err(|e| ToolInstallError::other(e.to_string()))??;
    } else {
        untar(&archive, &unpacked).await?;
    }
    let node_dir = unpacked.join(&folder);
    let (bin_dir, npm) = if cfg!(windows) {
        (node_dir.clone(), "node_modules/npm/bin/npm-cli.js")
    } else {
        (node_dir.join("bin"), "lib/node_modules/npm/bin/npm-cli.js")
    };
    let node = bin_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    let npm = node_dir.join(npm);
    // Next to node itself, where the `gemini` launcher looks for it first. Without install
    // scripts: one of them compiles an optional part, which needs Python and Visual Studio.
    run_step(
        &node,
        &[
            &npm.to_string_lossy(),
            "install",
            "-g",
            "--no-fund",
            "--no-audit",
            "--ignore-scripts",
            "--prefix",
            &node_dir.to_string_lossy(),
            "@google/gemini-cli@latest",
        ],
        work,
        Some(&bin_dir),
        SETUP_TIMEOUT,
    )
    .await?;
    put_in_place(&node_dir, &places.tools_dir().join("node"), version, work)
        .await
        .map(drop)
}

fn unzip(archive: &Path, into: &Path) -> Outcome<()> {
    let file = std::fs::File::open(archive).map_err(|e| ToolInstallError::io("unpacking", &e))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| ToolInstallError::other(format!("unpacking: {e}")))?;
    zip.extract(into).map_err(|e| match e {
        zip::result::ZipError::Io(io) => ToolInstallError::io("unpacking", &io),
        other => ToolInstallError::other(format!("unpacking: {other}")),
    })
}

/// Whether `bin` starts and answers `--version`.
pub async fn tool_answers(bin: &Path) -> bool {
    let dir = std::env::temp_dir();
    run_step(bin, &["--version"], &dir, None, FIRST_START_TIMEOUT)
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse, Router};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mirk-tools-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Serves fixed files on this computer; everything else is 404.
    async fn serve(files: HashMap<String, Vec<u8>>) -> String {
        let files = Arc::new(files);
        let app = Router::new().fallback(move |uri: axum::http::Uri| {
            let files = files.clone();
            async move {
                match files.get(uri.path()) {
                    Some(body) => body.clone().into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn places(base: &str, home: &Path) -> InstallPlaces {
        InstallPlaces {
            claude_base: format!("{base}/claude"),
            agy_manifests: format!("{base}/agy"),
            codex_base: format!("{base}/codex"),
            node_base: format!("{base}/node"),
            home: home.to_path_buf(),
            local_app_data: Some(home.join("local")),
            allow_http: true,
        }
    }

    fn nothing_left_behind(p: &InstallPlaces) {
        let left: Vec<_> = std::fs::read_dir(p.tools_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with(".setup-"))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    #[tokio::test]
    async fn antigravity_is_saved_only_with_the_published_checksum() {
        let program = b"the antigravity program".to_vec();
        let manifest = format!("/agy/{}.json", agy_platform());
        for (sum, works) in [
            (hex::encode(Sha512::digest(&program)), true),
            (hex::encode(Sha512::digest(b"something else")), false),
        ] {
            let home = temp_home("agy");
            // The address is only known once the server runs, so the file has its own server.
            let files = serve(HashMap::from([("/agy.bin".to_string(), program.clone())])).await;
            let json = format!(r#"{{"version":"1.0.0","url":"{files}/agy.bin","sha512":"{sum}"}}"#);
            let base = serve(HashMap::from([(manifest.clone(), json.into_bytes())])).await;
            let p = places(&base, &home);
            let result = install_tool(Tool::Antigravity, &p).await;
            if works {
                result.unwrap();
                assert_eq!(std::fs::read(p.agy_path()).unwrap(), program);
            } else {
                assert_eq!(result.unwrap_err().code, ToolInstallErrorCode::Other);
                assert!(!p.agy_path().exists());
            }
            nothing_left_behind(&p);
            let _ = std::fs::remove_dir_all(home);
        }
    }

    /// A package like OpenAI's, around a small program that really answers `--version`.
    fn codex_archive(dir: &Path) -> Vec<u8> {
        let package = dir.join("package");
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::write(package.join("codex-package.json"), "{}").unwrap();
        #[cfg(windows)]
        let tar = {
            let tar = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32")
                .join("tar.exe");
            std::fs::copy(&tar, package.join("bin").join("codex.exe")).unwrap();
            tar
        };
        #[cfg(not(windows))]
        let tar = {
            let program = package.join("bin").join("codex");
            std::fs::write(&program, "#!/bin/sh\necho codex 1.2.3\n").unwrap();
            make_executable(&program).unwrap();
            PathBuf::from("tar")
        };
        let archive = dir.join("codex.tar.gz");
        let ok = std::process::Command::new(tar)
            .current_dir(&package)
            .args(["-czf", "../codex.tar.gz", "bin", "codex-package.json"])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        std::fs::read(archive).unwrap()
    }

    #[tokio::test]
    async fn codex_replaces_the_older_version_and_is_found_afterwards() {
        // Letters that no single Windows code page has together.
        let home = temp_home("codex-Кир漢ş");
        let archive = codex_archive(&home);
        let name = format!("codex-package-{}.tar.gz", codex_target().unwrap());
        let digest = hex::encode(Sha256::digest(&archive));
        let release = format!(
            r#"{{"tag_name":"rust-v1.2.3","assets":[{{"name":"other"}},{{"name":"{name}","digest":"sha256:{digest}"}}]}}"#
        );
        let base = serve(HashMap::from([
            ("/codex/channels/latest".to_string(), release.into_bytes()),
            (format!("/codex/releases/1.2.3/{name}"), archive),
        ]))
        .await;
        let p = places(&base, &home);
        let root = p.tools_dir().join("codex");
        std::fs::create_dir_all(root.join("1.1.9").join("bin")).unwrap();
        install_tool(Tool::Codex, &p).await.unwrap();
        assert!(!root.join("1.1.9").exists());
        let env = HashMap::new();
        let dirs = sdk_bin::candidate_dirs(
            sdk_bin::Platform::current(),
            &sdk_bin::env_from_map(&env),
            &home,
            None,
            &["codex"],
        );
        assert!(dirs.contains(&root.join("1.2.3").join("bin")));
        nothing_left_behind(&p);
        // Again over the same version, as after a repair.
        install_tool(Tool::Codex, &p).await.unwrap();
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn the_old_version_comes_back_when_the_new_one_cannot_be_moved() {
        let home = temp_home("restore");
        let (root, work) = (home.join("codex"), home.join("work"));
        std::fs::create_dir_all(root.join("1.2.3")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(root.join("1.2.3").join("program"), "old").unwrap();
        let missing = work.join("not-there");
        assert!(put_in_place(&missing, &root, "1.2.3", &work).await.is_err());
        assert!(root.join("1.2.3").join("program").is_file());
        let _ = std::fs::remove_dir_all(home);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_file_that_is_open_for_a_moment_does_not_stop_the_setup() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = temp_home("locked");
        let (new, work) = (home.join("new"), home.join("work"));
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(new.join("program"), "new").unwrap();
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(new.join("program"))
            .unwrap();
        assert!(std::fs::rename(&new, home.join("elsewhere")).is_err());
        let closes = async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            drop(open);
        };
        let root = home.join("codex");
        let (placed, ()) = tokio::join!(put_in_place(&new, &root, "1.2.3", &work), closes);
        assert!(placed.unwrap().join("program").is_file());
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn a_helper_left_running_does_not_hold_up_a_finished_step() {
        let (shell, args) = if cfg!(windows) {
            let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32")
                .join("cmd.exe");
            (cmd, ["/c", "echo done& start /b ping -n 100 127.0.0.1"])
        } else {
            (PathBuf::from("/bin/sh"), ["-c", "echo done; sleep 100 &"])
        };
        let begun = std::time::Instant::now();
        let limit = Duration::from_secs(90);
        let text = run_step(&shell, &args, &std::env::temp_dir(), None, limit)
            .await
            .unwrap();
        assert!(text.contains("done"), "{text}");
        // Generous for a busy computer.
        assert!(begun.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn a_new_program_may_be_slow_but_not_broken() {
        let dir = temp_home("first-start");
        let script = |name: &str, windows: &str, unix: &str| {
            let path = dir.join(format!("{name}.cmd"));
            let text = if cfg!(windows) {
                format!("@{windows}\r\n")
            } else {
                format!("#!/bin/sh\n{unix}\n")
            };
            std::fs::write(&path, text).unwrap();
            make_executable(&path).unwrap();
            path
        };
        let slow = script("slow", "ping -n 60 127.0.0.1", "sleep 60");
        let broken = script("broken", "exit /b 3", "exit 3");
        let second = Duration::from_secs(1);
        check_first_start(&slow, &dir, second).await.unwrap();
        for bad in [broken, dir.join("missing.cmd")] {
            let checked = check_first_start(&bad, &dir, FIRST_START_TIMEOUT).await;
            assert_eq!(checked.unwrap_err().code, ToolInstallErrorCode::Other);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn no_connection_is_told_apart_from_a_refused_download() {
        let home = temp_home("offline");
        // Nothing listens on this port.
        let p = places("http://127.0.0.1:9", &home);
        assert!(!tool_source_reachable(Tool::Claude, &p).await);
        let e = install_tool(Tool::Claude, &p).await.unwrap_err();
        assert_eq!(e.code, ToolInstallErrorCode::Network);
        let base = serve(HashMap::new()).await;
        let p = places(&base, &home);
        assert!(tool_source_reachable(Tool::Claude, &p).await);
        let e = install_tool(Tool::Claude, &p).await.unwrap_err();
        assert_eq!(e.code, ToolInstallErrorCode::Other);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn only_real_versions_become_folder_names() {
        for ok in ["2.1.355\n", "0.179.0", "1.0.0-beta.2"] {
            assert_eq!(checked_version(ok).unwrap(), ok.trim());
        }
        for bad in [
            "", "<html>", "1.2", "../../x", "1.2.3/..", "1.2.3..4", "1.2.x",
        ] {
            assert!(checked_version(bad).is_err(), "{bad}");
        }
    }

    /// Downloads the real tools (hundreds of megabytes) into the folder that the home variables
    /// name. Run it with `HOME`, `USERPROFILE`, `LOCALAPPDATA` and `APPDATA` set to a new folder:
    /// `MIRK_INSTALL_TRIAL=<that folder> cargo test -p mirk-bridge real_tools -- --ignored`.
    #[tokio::test]
    #[ignore = "downloads the real tools"]
    async fn real_tools_are_downloaded_and_answer() {
        let trial = PathBuf::from(std::env::var_os("MIRK_INSTALL_TRIAL").expect("a trial folder"));
        let places = InstallPlaces::default();
        assert!(places.home.starts_with(&trial), "never the real home");
        assert!(places.local_app_data.iter().all(|d| d.starts_with(&trial)));
        let mut failed = Vec::new();
        for tool in Tool::ALL {
            let begun = std::time::Instant::now();
            let result = install_tool(tool, &places).await;
            let found = tool.find_quick();
            let answers = match &found {
                Some(bin) => tool_answers(bin).await,
                None => false,
            };
            println!(
                "{tool:?}: {result:?} in {:?}, {found:?}, answers: {answers}",
                begun.elapsed()
            );
            if result.is_err() || !answers || !found.is_some_and(|b| b.starts_with(&trial)) {
                failed.push(tool);
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }
}
