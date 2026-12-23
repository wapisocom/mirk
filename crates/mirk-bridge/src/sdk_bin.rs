//! Finding and starting the provider CLIs (`claude`, `codex`, `gemini`, `npm`, ...).
//!
//! The lookup logic is written as pure functions over an injected environment and an explicit
//! [`Platform`], so the Windows rules (npm's extension-less POSIX shim must never be chosen,
//! `.cmd` / `.exe` follow `PATHEXT`) are unit-tested on every OS.
//!
//! Start-up of `.cmd` / `.bat` scripts (every npm-installed CLI on Windows) goes through
//! [`cli_command`]: Rust hands such files to `cmd.exe`, which cannot carry line breaks, `%`
//! expansions or shell metacharacters safely, so arguments are validated first and a bad one is
//! an error instead of a mangled or injectable command line.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    pub fn path_separator(self) -> char {
        if self == Self::Windows {
            ';'
        } else {
            ':'
        }
    }
}

/// Environment lookup used by the pure helpers (real process env or a test map).
pub type EnvGet<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn real_env(key: &str) -> Option<String> {
    std::env::var_os(key)
        .map(|v| v.to_string_lossy().to_string())
        .filter(|v| !v.is_empty())
}

pub fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------------------------------------
// PATH / PATHEXT helpers
// ---------------------------------------------------------------------------------------------

/// Extensions Windows can start directly (a bare npm shim has none of them).
const LAUNCHABLE_EXTS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// `PATHEXT` reduced to the launchable extensions, in `PATHEXT` order, lower-cased. Falls back
/// to the Windows default order when the variable is missing or has nothing usable.
pub fn pathext_from(raw: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.unwrap_or("").split(';') {
        let ext = part.trim().to_ascii_lowercase();
        if LAUNCHABLE_EXTS.contains(&ext.as_str()) && !out.contains(&ext) {
            out.push(ext);
        }
    }
    if out.is_empty() {
        out = LAUNCHABLE_EXTS.iter().map(|s| (*s).to_string()).collect();
    } else {
        // npm's shims are `.cmd`; make sure a customised PATHEXT cannot hide them.
        for ext in [".exe", ".cmd"] {
            if !out.iter().any(|e| e == ext) {
                out.push(ext.to_string());
            }
        }
    }
    out
}

/// Splits a `PATH` value with the platform's separator, dropping empty parts and the quotes
/// Windows allows around an entry.
pub fn split_path_list(raw: &str, plat: Platform) -> Vec<PathBuf> {
    raw.split(plat.path_separator())
        .map(|p| p.trim().trim_matches('"'))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Expands `%VAR%` references (registry `PATH` values are `REG_EXPAND_SZ`). Unknown variables
/// are left as written.
pub fn expand_percent_vars(raw: &str, get: EnvGet) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match get(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(unix)]
fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(p: &Path) -> bool {
    p.is_file()
}

fn has_launchable_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| LAUNCHABLE_EXTS.contains(&format!(".{}", e.to_ascii_lowercase()).as_str()))
        .unwrap_or(false)
}

/// Whether `p` is something Mirk may start on `plat`. Windows: an existing file with a launchable
/// extension (never an extension-less npm shim). Unix: an executable file.
pub fn is_launchable_file(p: &Path, plat: Platform) -> bool {
    match plat {
        Platform::Windows => p.is_file() && has_launchable_ext(p),
        _ => is_executable_file(p),
    }
}

/// Looks for `name` inside one directory. Windows tries `name` + each `PATHEXT` extension in
/// order (a bare `name` file is the npm POSIX shim and is skipped on purpose); Unix wants an
/// executable file called `name`.
pub fn find_in_dir(dir: &Path, name: &str, plat: Platform, pathext: &[String]) -> Option<PathBuf> {
    match plat {
        Platform::Windows => {
            if has_launchable_ext(Path::new(name)) {
                let direct = dir.join(name);
                if direct.is_file() {
                    return Some(direct);
                }
            }
            for ext in pathext {
                let p = dir.join(format!("{name}{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
            None
        }
        _ => {
            let p = dir.join(name);
            is_executable_file(&p).then_some(p)
        }
    }
}

fn version_key(name: &str) -> Vec<u64> {
    name.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// Directory of the newest Claude Code build bundled inside the Claude desktop app
/// (`%APPDATA%\Claude\claude-code\<version>\claude.exe`,
/// macOS `~/Library/Application Support/Claude/claude-code/<version>/claude`).
pub fn claude_desktop_bundled_cli_dir(get: EnvGet, home: &Path) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(appdata) = get("APPDATA") {
        roots.push(PathBuf::from(appdata).join("Claude").join("claude-code"));
    }
    roots.push(home.join("Library/Application Support/Claude/claude-code"));
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        let best = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("claude.exe").is_file() || p.join("claude").is_file())
            .max_by_key(|p| {
                version_key(
                    &p.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                )
            });
        if best.is_some() {
            return best;
        }
    }
    None
}

/// Every `<root>/<version>/bin` directory, newest first (nvm layout
/// `~/.nvm/versions/node/vX.Y.Z/bin`): a tool may be installed under one version only.
fn versioned_bins(root: &Path, subdir: &str) -> Vec<PathBuf> {
    let mut versions: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort_by_cached_key(|p| {
        std::cmp::Reverse(version_key(
            &p.file_name().unwrap_or_default().to_string_lossy(),
        ))
    });
    versions
        .into_iter()
        .map(|p| if subdir.is_empty() { p } else { p.join(subdir) })
        .collect()
}

fn newest_versioned_bin(root: &Path, subdir: &str) -> Option<PathBuf> {
    versioned_bins(root, subdir).into_iter().next()
}

/// Every directory a provider CLI may live in, in priority order, **without** consulting `PATH`
/// alone: package-manager prefixes and the usual per-user bin folders are included so a CLI
/// installed after Mirk started (or by a GUI-launched Mirk with a stripped `PATH`) is found.
pub fn candidate_dirs(
    plat: Platform,
    get: EnvGet,
    home: &Path,
    npm_prefix: Option<&Path>,
    names: &[&str],
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = get("PATH").or_else(|| get("Path")) {
        dirs.extend(split_path_list(&path, plat));
    }
    if let Some(p) = npm_prefix {
        dirs.push(p.to_path_buf());
        dirs.push(p.join("bin"));
    }
    if let Some(p) = get("NPM_CONFIG_PREFIX").or_else(|| get("npm_config_prefix")) {
        let p = PathBuf::from(p);
        dirs.push(p.clone());
        dirs.push(p.join("bin"));
    }

    match plat {
        Platform::Windows => {
            if let Some(appdata) = get("APPDATA") {
                let base = PathBuf::from(appdata);
                dirs.push(base.join("npm"));
                let fnm = get("FNM_DIR").map_or_else(|| base.join("fnm"), PathBuf::from);
                dirs.extend(versioned_bins(&fnm.join("node-versions"), "installation"));
            }
            if let Some(local) = get("LOCALAPPDATA") {
                let base = PathBuf::from(local);
                // Where Google's own `agy` installer puts it. Before the desktop app, whose older
                // versions have a launcher of the same name that only opens a window.
                dirs.push(base.join("agy").join("bin"));
                dirs.push(base.join("Programs").join("Antigravity").join("bin"));
                dirs.push(base.join("Programs").join("Ollama"));
                dirs.push(base.join("Programs").join("claude-code"));
                dirs.push(
                    base.join("Programs")
                        .join("OpenAI")
                        .join("Codex")
                        .join("bin"),
                );
                dirs.push(base.join("Volta").join("bin"));
                dirs.push(base.join("pnpm"));
                dirs.push(base.join("fnm_multishells"));
            }
            for var in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(pf) = get(var) {
                    dirs.push(PathBuf::from(pf).join("nodejs"));
                }
            }
            for var in ["NVM_SYMLINK", "NVM_HOME", "VOLTA_HOME", "PNPM_HOME"] {
                if let Some(v) = get(var) {
                    let v = PathBuf::from(v);
                    if var == "VOLTA_HOME" {
                        dirs.push(v.join("bin"));
                    } else {
                        dirs.push(v);
                    }
                }
            }
        }
        Platform::Macos | Platform::Linux => {
            if let Some(v) = get("VOLTA_HOME") {
                dirs.push(PathBuf::from(v).join("bin"));
            }
            dirs.push(home.join(".volta").join("bin"));
            // nvm
            if let Some(nvm_bin) = get("NVM_BIN") {
                dirs.push(PathBuf::from(nvm_bin));
            }
            let nvm_dir = get("NVM_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".nvm"));
            dirs.extend(versioned_bins(
                &nvm_dir.join("versions").join("node"),
                "bin",
            ));
            // fnm
            if let Some(v) = get("FNM_MULTISHELL_PATH") {
                dirs.push(PathBuf::from(v).join("bin"));
            }
            if let Some(v) = get("FNM_DIR") {
                dirs.push(PathBuf::from(v).join("aliases").join("default").join("bin"));
            }
            for rel in [
                ".local/share/fnm/aliases/default/bin",
                "Library/Application Support/fnm/aliases/default/bin",
                ".fnm/aliases/default/bin",
            ] {
                dirs.push(home.join(rel));
            }
            for rel in [
                ".local/share/fnm/node-versions",
                "Library/Application Support/fnm/node-versions",
                ".fnm/node-versions",
            ] {
                dirs.extend(versioned_bins(&home.join(rel), "installation/bin"));
            }
            dirs.push(home.join(".asdf").join("shims"));
            dirs.push(home.join(".local/share/mise/shims"));
            if let Some(v) = get("PNPM_HOME") {
                dirs.push(PathBuf::from(v));
            }
            dirs.push(home.join("Library").join("pnpm"));
            dirs.push(home.join(".local").join("share").join("pnpm"));
            if let Some(v) = get("BUN_INSTALL") {
                dirs.push(PathBuf::from(v).join("bin"));
            }
            dirs.push(home.join(".bun").join("bin"));
            dirs.push(home.join(".npm-global").join("bin"));
            dirs.push(PathBuf::from("/opt/homebrew/bin"));
            dirs.push(PathBuf::from("/usr/local/bin"));
            dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
        }
    }
    dirs.push(home.join(".local").join("bin"));
    dirs.push(home.join(".claude").join("local"));
    if plat == Platform::Windows {
        dirs.push(home.join(".npm-global"));
    }
    // What Mirk set up itself comes last, so the person's own installation wins.
    let tools = home.join(".mirk").join("tools");
    if names.contains(&"codex") {
        dirs.extend(newest_versioned_bin(&tools.join("codex"), "bin"));
    }
    let node_bin = if plat == Platform::Windows { "" } else { "bin" };
    dirs.extend(newest_versioned_bin(&tools.join("node"), node_bin));
    if names.contains(&"claude") {
        if let Some(d) = claude_desktop_bundled_cli_dir(get, home) {
            dirs.push(d);
        }
    }

    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

/// One pass of the lookup: explicit paths first, then every candidate directory.
pub fn locate_in(
    names: &[&str],
    extra_paths: &[PathBuf],
    plat: Platform,
    pathext: &[String],
    dirs: &[PathBuf],
) -> Option<PathBuf> {
    for p in extra_paths {
        if is_launchable_file(p, plat) {
            return Some(p.clone());
        }
    }
    for dir in dirs {
        for name in names {
            if let Some(found) = find_in_dir(dir, name, plat, pathext) {
                return Some(found);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Slow fallbacks: `npm prefix -g`, login-shell PATH, Windows machine/user PATH
// ---------------------------------------------------------------------------------------------

type Cached<T> = Mutex<Option<(Instant, T)>>;

static NPM_PREFIX_CACHE: Cached<Option<PathBuf>> = Mutex::new(None);
static REFRESHED_PATH_CACHE: Cached<Option<String>> = Mutex::new(None);

/// Returns the cached value while fresh; otherwise computes it **while holding the lock**, so
/// concurrent probes share one slow lookup (one `npm prefix -g`, one login-shell run).
fn cached_or<T: Clone>(
    cache: &Cached<T>,
    ttl_ok: impl Fn(&T) -> Duration,
    compute: impl FnOnce() -> T,
) -> T {
    let mut g = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, v)) = g.as_ref() {
        if at.elapsed() < ttl_ok(v) {
            return v.clone();
        }
    }
    let v = compute();
    *g = Some((Instant::now(), v.clone()));
    v
}

/// Forgets the cached slow lookups (after an install: a new prefix / PATH may exist).
pub fn forget_lookup_caches() {
    if let Ok(mut g) = NPM_PREFIX_CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = REFRESHED_PATH_CACHE.lock() {
        *g = None;
    }
}

/// Runs a short command with a wall-clock limit and returns its stdout when it exited 0.
fn run_capture(mut cmd: std::process::Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    apply_no_window_std(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(256 * 1024).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let buf = reader.join().ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&buf).to_string())
}

pub fn apply_no_window_std(cmd: &mut std::process::Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

pub fn apply_no_window_tokio(cmd: &mut tokio::process::Command) {
    #[cfg(target_os = "windows")]
    {
        #[allow(unused_imports)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

/// Global npm prefix (`npm prefix -g`): covers custom prefixes, nvm-windows, Volta, ... that are
/// not on Mirk's (possibly stale) `PATH`. Cached for a few minutes.
pub fn npm_global_prefix() -> Option<PathBuf> {
    cached_or(
        &NPM_PREFIX_CACHE,
        |v| {
            // After an install `forget_lookup_caches` starts over at once.
            if v.is_some() {
                Duration::from_secs(600)
            } else {
                Duration::from_secs(300)
            }
        },
        || {
            let npm = locate_sdk_binary_quick(&["npm"], &[])?;
            let mut cmd = cli_std_command(&npm, &["prefix", "-g"]).ok()?;
            cmd.current_dir(user_home_dir());
            let out = run_capture(cmd, Duration::from_secs(6))?;
            let line = out.lines().map(str::trim).find(|l| !l.is_empty())?;
            let p = PathBuf::from(line);
            p.is_dir().then_some(p)
        },
    )
}

/// The machine and user `PATH` saved in the Windows registry, read directly: starting a hidden
/// PowerShell for two values was slow, and antivirus programs take that for an attack.
#[cfg(target_os = "windows")]
fn registry_path_value() -> Option<String> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    let read = |root, key: &str| -> Option<String> {
        winreg::RegKey::predef(root)
            .open_subkey_with_flags(key, KEY_READ)
            .ok()?
            .get_value::<String, _>("Path")
            .ok()
            .map(|v| v.trim_matches(|c| c == ';' || c == '\0').to_string())
            .filter(|v| !v.is_empty())
    };
    let parts: Vec<String> = [
        read(
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
        read(HKEY_CURRENT_USER, "Environment"),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(";"))
}

#[cfg(not(target_os = "windows"))]
fn registry_path_value() -> Option<String> {
    None
}

/// `PATH` as a fresh login shell (Unix) / the registry (Windows) would see it. Only used when
/// the normal lookup found nothing; cached for a minute on Unix, where it starts a shell.
pub fn refreshed_path_value() -> Option<String> {
    if Platform::current() == Platform::Windows {
        return registry_path_value().map(|p| expand_percent_vars(&p, &real_env));
    }
    cached_or(
        &REFRESHED_PATH_CACHE,
        |_| Duration::from_secs(60),
        || {
            let shell = real_env("SHELL")
                .filter(|s| Path::new(s).is_file())
                .unwrap_or_else(|| "/bin/sh".to_string());
            let mut cmd = std::process::Command::new(shell);
            cmd.args(["-lc", "printf %s \"$PATH\""]);
            let out = run_capture(cmd, Duration::from_secs(3))?;
            // A noisy profile may print banners: the PATH is the last line.
            let line = out.lines().map(str::trim).rfind(|l| !l.is_empty())?;
            (line.len() < 32 * 1024 && !line.contains('\0')).then(|| line.to_string())
        },
    )
}

/// Lookup without the slow fallbacks (no child processes, only file-system checks).
pub fn locate_sdk_binary_quick(names: &[&str], extra_paths: &[PathBuf]) -> Option<PathBuf> {
    let plat = Platform::current();
    let home = user_home_dir();
    let pathext = pathext_from(real_env("PATHEXT").as_deref());
    let dirs = candidate_dirs(plat, &real_env, &home, None, names);
    locate_in(names, extra_paths, plat, &pathext, &dirs)
}

/// Finds an executable: explicit paths (`MIRK_*_BIN`), `PATH`, the usual per-user and
/// package-manager folders (npm global prefix, nvm, Volta, fnm, pnpm, bun, Homebrew, ...), and
/// finally the `PATH` a fresh login shell / the registry would provide.
///
/// On Windows only `.exe` / `.cmd` / `.bat` / `.com` files (in `PATHEXT` order) are returned, never
/// npm's extension-less POSIX shim. On Unix a file must be executable.
pub fn locate_sdk_binary(names: &[&str], extra_paths: &[PathBuf]) -> Option<PathBuf> {
    if let Some(p) = locate_sdk_binary_quick(names, extra_paths) {
        return Some(p);
    }
    let plat = Platform::current();
    let home = user_home_dir();
    let pathext = pathext_from(real_env("PATHEXT").as_deref());
    // Pass 2: the npm global prefix (not needed to find npm itself).
    if !names.iter().any(|n| matches!(*n, "npm" | "node" | "npx")) {
        if let Some(prefix) = npm_global_prefix() {
            let dirs = candidate_dirs(plat, &real_env, &home, Some(&prefix), names);
            if let Some(p) = locate_in(names, &[], plat, &pathext, &dirs) {
                return Some(p);
            }
        }
    }
    // Pass 3: a PATH that changed after Mirk started.
    let fresh = refreshed_path_value()?;
    let dirs = split_path_list(&fresh, plat);
    locate_in(names, &[], plat, &pathext, &dirs)
}

// ---------------------------------------------------------------------------------------------
// Starting CLIs safely
// ---------------------------------------------------------------------------------------------

/// `true` for files Windows runs through `cmd.exe`.
pub fn is_cmd_script(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false)
}

/// Why an argument cannot be passed to a CLI.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArgError {
    #[error("argument contains a line break, which a .cmd launcher cannot carry")]
    LineBreak,
    #[error("argument contains a NUL byte")]
    Nul,
    #[error("argument contains a character that cmd.exe would interpret (`{0}`)")]
    CmdMeta(char),
}

/// Characters that stay active for `cmd.exe` even in a quoted argument (`%` expansion) or that
/// could end the quoting (`"`), plus the statement separators / redirections.
const CMD_META: [char; 7] = ['%', '"', '&', '|', '<', '>', '^'];

/// Validates one argument for the given launcher kind. Line breaks and NUL are never allowed
/// when the target is a `.cmd` / `.bat` script (Rust refuses them too, with a vague error).
pub fn validate_arg(arg: &str, via_cmd_script: bool) -> Result<(), ArgError> {
    if arg.contains('\0') {
        return Err(ArgError::Nul);
    }
    if !via_cmd_script {
        return Ok(());
    }
    if arg.contains('\r') || arg.contains('\n') {
        return Err(ArgError::LineBreak);
    }
    if let Some(c) = arg.chars().find(|c| CMD_META.contains(c)) {
        return Err(ArgError::CmdMeta(c));
    }
    Ok(())
}

/// Validates `args` for starting `bin` on `plat` (the Windows rule is testable everywhere).
pub fn check_launch_args(bin: &Path, args: &[&str], plat: Platform) -> Result<(), ArgError> {
    let via_cmd = plat == Platform::Windows && is_cmd_script(bin);
    args.iter().try_for_each(|a| validate_arg(a, via_cmd))
}

/// Variables that describe a running Claude Code session, not the user's own setup.
pub fn is_parent_session_var(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_PID",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
        "CLAUDE_CODE_TERMINAL_MCP_TOOLS",
        "CLAUDE_CODE_ACCOUNT_UUID",
        "CLAUDE_CODE_ORGANIZATION_UUID",
        "CLAUDE_CODE_USER_EMAIL",
        "CLAUDE_CODE_DESKTOP_APP_VERSION",
    ];
    const PREFIXES: &[&str] = &[
        "CLAUDE_CODE_HOST_",
        "CLAUDE_CODE_CHILD_",
        "CLAUDE_CODE_MESSAGING_",
        "CLAUDE_AGENT_SDK_",
    ];
    EXACT.contains(&key) || PREFIXES.iter().any(|p| key.starts_with(p))
}

/// The names of those variables that are set right now.
fn parent_session_vars() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .filter(|key| is_parent_session_var(key))
        .collect()
}

/// `std::process::Command` for a CLI after argument validation.
pub fn cli_std_command(bin: &Path, args: &[&str]) -> Result<std::process::Command, ArgError> {
    check_launch_args(bin, args, Platform::current())?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    if let Some(path) = path_with_mirk_node(bin) {
        cmd.env("PATH", path);
    }
    Ok(cmd)
}

pub(crate) fn is_mirk_node_dir(dir: &Path) -> bool {
    dir.starts_with(user_home_dir().join(".mirk").join("tools").join("node"))
}

/// The `PATH` for a launcher in Mirk's own Node.js folder: it starts `node` by name.
fn path_with_mirk_node(bin: &Path) -> Option<std::ffi::OsString> {
    let dir = bin.parent().filter(|d| is_mirk_node_dir(d))?;
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let all = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&rest));
    std::env::join_paths(all).ok()
}

/// `tokio::process::Command` for a CLI after argument validation.
pub fn cli_command(bin: &Path, args: &[&str]) -> Result<tokio::process::Command, ArgError> {
    check_launch_args(bin, args, Platform::current())?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args);
    // A Mirk started from a Claude Code session would otherwise start every CLI "inside" it, and
    // Claude refuses to run nested.
    for key in parent_session_vars() {
        cmd.env_remove(key);
    }
    if let Some(path) = path_with_mirk_node(bin) {
        cmd.env("PATH", path);
    }
    Ok(cmd)
}

/// Owned-argument variant of [`cli_command`].
pub fn cli_command_owned(bin: &Path, args: &[String]) -> Result<tokio::process::Command, ArgError> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    cli_command(bin, &refs)
}

/// Ends a CLI together with everything it started, unless [`ProcessTreeGuard::disarm`] was called.
///
/// npm-installed CLIs are `.cmd` launchers on Windows: killing only the direct child ends
/// `cmd.exe` and leaves the real agent editing files. Declare the guard *after* the child, so it
/// drops first: once the launcher is gone, its children can no longer be found.
pub struct ProcessTreeGuard {
    pid: Option<u32>,
}

impl ProcessTreeGuard {
    pub fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    /// The process ended by itself; its id may already belong to another program.
    pub fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
    }
}

/// Stops process `pid` and, on Windows, its descendants.
pub fn kill_process_tree(pid: u32) {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let said = kill_known_tree(pid);
    if cfg!(target_os = "windows") {
        let stopped = pids_in_taskkill_output(&said, std::process::id());
        // One process alone was not waiting for another one, so nothing can have followed it.
        if stopped.len() > 1 {
            std::thread::spawn(move || stop_late_starters(&stopped, since));
        }
    }
}

/// Runs the system's own stop command and returns what it printed.
fn kill_known_tree(pid: u32) -> String {
    let pid = pid.to_string();
    let mut cmd;
    if cfg!(target_os = "windows") {
        cmd = std::process::Command::new("taskkill");
        cmd.args(["/F", "/T", "/PID", &pid]);
    } else {
        cmd = std::process::Command::new("kill");
        cmd.args(["-9", &pid]);
    }
    apply_no_window_std(&mut cmd);
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// The process ids `taskkill` names. Its sentences are translated, the numbers are not. It also
/// names the parent of the first process, which is Mirk (`own_pid`).
fn pids_in_taskkill_output(said: &str, own_pid: u32) -> std::collections::BTreeSet<u32> {
    said.split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .filter(|&n| n != own_pid && n != 0)
        .collect()
}

/// Stops, from the outside in, every program that a process in `PARENTS` started after `SINCE`. The
/// order matters: a shell whose current command is ended first goes on with its next one.
/// Each round works on one list of all processes, so parents and children are from the same moment.
/// A program without threads has ended and is only still listed.
const STOP_LATE_STARTERS: &str = r"
$since = [DateTimeOffset]::FromUnixTimeMilliseconds(SINCE).LocalDateTime
$stopped = @{}
foreach ($id in @(PARENTS)) { $stopped[[int]$id] = $true }
for ($round = 0; $round -lt 5; $round++) {
  $all = @(Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,CreationDate,ThreadCount |
    Where-Object { $_.ThreadCount -gt 0 })
  $running = @{}
  foreach ($p in $all) { $running[[int]$p.ProcessId] = $p }
  $found = @(foreach ($c in $all) {
    if (-not $stopped[[int]$c.ParentProcessId] -or -not ($c.CreationDate -ge $since)) { continue }
    $p = $running[[int]$c.ParentProcessId]
    if ($p -and -not ($p.CreationDate -gt $c.CreationDate)) { continue }
    $c
  })
  if ($found.Count -eq 0) { break }
  for ($i = 0; $i -lt $found.Count; $i++) {
    $c = $found[$i]
    Stop-Process -Id $c.ProcessId -Force -ErrorAction SilentlyContinue
    $stopped[[int]$c.ProcessId] = $true
    $found += @($all | Where-Object {
      $_.ParentProcessId -eq $c.ProcessId -and $_.CreationDate -ge $c.CreationDate })
  }
}
";

/// `taskkill /T` ends the innermost program first. A shell that was waiting for it goes on for a
/// moment and may start its next command, which is not on taskkill's list. This finds and stops
/// such programs. Windows reuses process ids, so only a program that started after `since` (Unix
/// milliseconds) and whose parent is really gone is stopped. A process that now has the parent's
/// id but is younger than the program is not its parent.
fn stop_late_starters(stopped: &std::collections::BTreeSet<u32>, since: u128) {
    let parents: Vec<String> = stopped.iter().map(u32::to_string).collect();
    let script = STOP_LATE_STARTERS
        .replace("SINCE", &since.to_string())
        .replace("PARENTS", &parents.join(","));
    let args = ["-NoProfile", "-NonInteractive", "-Command", &script];
    // PowerShell can take long to start on a busy computer; nobody waits for this.
    let limit = Duration::from_secs(60);
    if let Err(err) = run_blocking(Path::new("powershell.exe"), &args, limit, None) {
        tracing::warn!("Looking for programs started during a stop: {err}");
    }
}

/// Result of a short blocking CLI run.
#[derive(Debug, Clone)]
pub struct CliRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    #[error("could not start the program: {0}")]
    Spawn(String),
    #[error("the program did not finish in time and was stopped")]
    Timeout,
    #[error("{0}")]
    BadArgs(#[from] ArgError),
}

const RUN_OUTPUT_CAP: u64 = 4 * 1024 * 1024;

/// Runs a CLI to completion with a hard wall-clock limit (child killed on timeout), stdin closed,
/// both output streams captured (capped). Safe for `.cmd` launchers (arguments are validated).
pub fn run_blocking(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    cwd: Option<&Path>,
) -> Result<CliRun, RunError> {
    run_blocking_with(bin, args, timeout, cwd, &[])
}

/// [`run_blocking`] with explicit environment overrides (`Some` sets, `None` removes), so a
/// status check can be pinned to one home directory instead of the real user's.
pub fn run_blocking_with(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    cwd: Option<&Path>,
    envs: &[(&str, Option<&str>)],
) -> Result<CliRun, RunError> {
    run_blocking_with_input(bin, args, timeout, cwd, envs, None)
}

/// Like [`run_blocking_with`], but writes `input` to the child's stdin and then closes it.
pub fn run_blocking_with_input(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    cwd: Option<&Path>,
    envs: &[(&str, Option<&str>)],
    input: Option<&str>,
) -> Result<CliRun, RunError> {
    use std::io::{Read, Write};
    let mut cmd = cli_std_command(bin, args)?;
    for (k, v) in envs {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    if let Some(d) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    apply_no_window_std(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| RunError::Spawn(e.to_string()))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let bytes = text.as_bytes().to_vec();
        // Written from a thread so a child that does not read cannot block the timeout loop;
        // dropping the handle closes stdin.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = stdout.as_mut() {
            let _ = o.by_ref().take(RUN_OUTPUT_CAP).read_to_end(&mut buf);
        }
        buf
    });
    let err_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.by_ref().take(RUN_OUTPUT_CAP).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(15)),
            Ok(None) => {
                kill_process_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Timeout);
            }
            Err(e) => return Err(RunError::Spawn(e.to_string())),
        }
    };
    Ok(CliRun {
        code: status.code(),
        stdout: String::from_utf8_lossy(&out_t.join().unwrap_or_default()).to_string(),
        stderr: String::from_utf8_lossy(&err_t.join().unwrap_or_default()).to_string(),
    })
}

/// A snapshot of environment variables as a lookup closure source (tests).
pub fn env_from_map(map: &HashMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
    move |k| map.get(k).cloned().filter(|v| !v.is_empty())
}

/// [`locate_sdk_binary`] on the blocking pool: the slow fallbacks start child processes, which
/// must never run on an async worker thread.
pub async fn locate_sdk_binary_async(names: &[&str], extra: &[PathBuf]) -> Option<PathBuf> {
    let names: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    let extra = extra.to_vec();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        locate_sdk_binary(&refs, &extra)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn the_saved_windows_path_is_read_without_starting_a_program() {
        let started = Instant::now();
        let path = refreshed_path_value().expect("Windows always has a machine PATH");
        assert!(path.to_lowercase().contains("system32"), "{path}");
        assert!(!path.to_lowercase().contains("%systemroot%"), "{path}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-sdkbin-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: &Path, exec: bool) {
        std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if exec { 0o755 } else { 0o644 };
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = exec;
    }

    #[test]
    fn the_antigravity_desktop_app_does_not_hide_its_command_line_tool() {
        let local = tmp("agy");
        let app = local.join("Programs").join("Antigravity");
        let tool = local.join("agy").join("bin");
        for dir in [&app.join("bin"), &tool] {
            std::fs::create_dir_all(dir).unwrap();
        }
        touch(&app.join("Antigravity.exe"), true);
        // Of an older app: opens a window instead of answering.
        touch(&app.join("bin").join("agy.cmd"), true);
        let map = HashMap::from([(
            "LOCALAPPDATA".to_string(),
            local.to_string_lossy().to_string(),
        )]);
        let find = || {
            let get = env_from_map(&map);
            let dirs = candidate_dirs(Platform::Windows, &get, &local, None, &["agy"]);
            locate_in(&["agy"], &[], Platform::Windows, &pathext_from(None), &dirs)
        };
        touch(&tool.join("agy.exe"), true);
        let found = find().unwrap();
        assert!(found.starts_with(&tool), "{}", found.display());

        // The app alone is not the tool.
        std::fs::remove_dir_all(&tool).unwrap();
        std::fs::remove_dir_all(app.join("bin")).unwrap();
        assert_eq!(find(), None);
        let _ = std::fs::remove_dir_all(&local);
    }

    #[test]
    fn windows_never_picks_the_extensionless_npm_shim() {
        let d = tmp("shim");
        // What npm writes into %APPDATA%\npm: a POSIX shim, a .cmd and a .ps1.
        touch(&d.join("gemini"), true);
        touch(&d.join("gemini.cmd"), true);
        touch(&d.join("gemini.ps1"), true);
        let pathext = pathext_from(Some(".COM;.EXE;.BAT;.CMD;.VBS;.JS"));
        let found = find_in_dir(&d, "gemini", Platform::Windows, &pathext).unwrap();
        assert_eq!(found.file_name().unwrap(), "gemini.cmd");

        // Only the bare shim present: nothing is selected at all.
        let only_shim = tmp("onlyshim");
        touch(&only_shim.join("codex"), true);
        assert!(find_in_dir(&only_shim, "codex", Platform::Windows, &pathext).is_none());
        assert!(!is_launchable_file(
            &only_shim.join("codex"),
            Platform::Windows
        ));
        assert!(is_launchable_file(&d.join("gemini.cmd"), Platform::Windows));
    }

    #[test]
    fn windows_follows_pathext_order_and_npm_script_is_not_chosen() {
        let d = tmp("order");
        touch(&d.join("tool.cmd"), true);
        touch(&d.join("tool.exe"), true);
        let exe_first = pathext_from(Some(".EXE;.CMD"));
        assert_eq!(
            find_in_dir(&d, "tool", Platform::Windows, &exe_first)
                .unwrap()
                .file_name()
                .unwrap(),
            "tool.exe"
        );
        let cmd_first = pathext_from(Some(".CMD;.EXE"));
        assert_eq!(
            find_in_dir(&d, "tool", Platform::Windows, &cmd_first)
                .unwrap()
                .file_name()
                .unwrap(),
            "tool.cmd"
        );
        // The extension-less `npm` script next to `npm.cmd` (Node install dir).
        let node = tmp("node");
        touch(&node.join("npm"), true);
        touch(&node.join("npm.cmd"), true);
        assert_eq!(
            find_in_dir(&node, "npm", Platform::Windows, &pathext_from(None))
                .unwrap()
                .file_name()
                .unwrap(),
            "npm.cmd"
        );
    }

    #[test]
    fn pathext_parsing_keeps_only_launchable_and_has_a_default() {
        assert_eq!(
            pathext_from(Some(".VBS;.CMD;.PS1;.EXE;.cmd")),
            vec![".cmd".to_string(), ".exe".to_string()]
        );
        assert_eq!(
            pathext_from(None),
            vec![".com", ".exe", ".bat", ".cmd"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
        // .cmd / .exe can never be hidden by an odd PATHEXT.
        assert!(pathext_from(Some(".BAT")).contains(&".cmd".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn unix_requires_the_executable_bit() {
        let d = tmp("exec");
        touch(&d.join("noexec"), false);
        touch(&d.join("ok"), true);
        let pe = pathext_from(None);
        assert!(find_in_dir(&d, "noexec", Platform::Linux, &pe).is_none());
        assert!(find_in_dir(&d, "ok", Platform::Linux, &pe).is_some());
        assert!(locate_in(&["noexec"], &[d.join("noexec")], Platform::Linux, &pe, &[]).is_none());
    }

    #[test]
    fn candidate_dirs_cover_package_managers_without_path() {
        let home = tmp("home");
        let nvm = home.join(".nvm/versions/node");
        for v in ["v18.19.0", "v20.11.1", "v9.0.0"] {
            std::fs::create_dir_all(nvm.join(v).join("bin")).unwrap();
        }
        let env: HashMap<String, String> = HashMap::new();
        let get = env_from_map(&env);
        let dirs = candidate_dirs(
            Platform::Linux,
            &get,
            &home,
            Some(Path::new("/custom/npm-prefix")),
            &["gemini"],
        );
        let has = |p: PathBuf| dirs.contains(&p);
        assert!(has(PathBuf::from("/custom/npm-prefix/bin")));
        // Every nvm version counts, the newest first (v9 < v20).
        let place = |v: &str| {
            let bin = nvm.join(v).join("bin");
            dirs.iter().position(|d| *d == bin).unwrap()
        };
        assert!(place("v20.11.1") < place("v18.19.0"));
        assert!(place("v18.19.0") < place("v9.0.0"));
        assert!(has(home.join(".volta/bin")));
        assert!(has(home.join(".local/bin")));
        assert!(has(home.join(".npm-global/bin")));
        assert!(has(home.join(".bun/bin")));
        assert!(has(PathBuf::from("/opt/homebrew/bin")));

        let mut wenv = HashMap::new();
        wenv.insert(
            "APPDATA".to_string(),
            r"C:\Users\A\AppData\Roaming".to_string(),
        );
        wenv.insert("PATH".to_string(), r#"C:\Windows;"C:\Tools";"#.to_string());
        let wget = env_from_map(&wenv);
        let wdirs = candidate_dirs(Platform::Windows, &wget, &home, None, &["gemini"]);
        assert_eq!(wdirs[0], PathBuf::from(r"C:\Windows"));
        assert_eq!(wdirs[1], PathBuf::from(r"C:\Tools"));
        assert!(wdirs.contains(&PathBuf::from(r"C:\Users\A\AppData\Roaming").join("npm")));
    }

    #[test]
    fn locate_in_finds_a_cli_that_is_only_in_a_package_manager_dir() {
        let prefix = tmp("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        touch(&prefix.join("bin").join("gemini"), true);
        let home = tmp("home2");
        let env: HashMap<String, String> = HashMap::new();
        let get = env_from_map(&env);
        #[cfg(unix)]
        let dirs = candidate_dirs(Platform::Linux, &get, &home, Some(&prefix), &["gemini"]);
        let pe = pathext_from(None);
        #[cfg(unix)]
        assert_eq!(
            locate_in(&["gemini"], &[], Platform::Linux, &pe, &dirs),
            Some(prefix.join("bin").join("gemini"))
        );
        // Windows layout: the prefix itself holds the shims.
        touch(&prefix.join("codex.cmd"), true);
        touch(&prefix.join("codex"), true);
        let wdirs = candidate_dirs(Platform::Windows, &get, &home, Some(&prefix), &["codex"]);
        assert_eq!(
            locate_in(&["codex"], &[], Platform::Windows, &pe, &wdirs),
            Some(prefix.join("codex.cmd"))
        );
    }

    #[test]
    fn percent_variables_are_expanded_and_unknown_ones_kept() {
        let mut env = HashMap::new();
        env.insert("SystemRoot".to_string(), r"C:\Windows".to_string());
        let get = env_from_map(&env);
        assert_eq!(
            expand_percent_vars(r"%SystemRoot%\system32;%NOPE%\x;100%", &get),
            r"C:\Windows\system32;%NOPE%\x;100%"
        );
    }

    #[test]
    fn cmd_scripts_reject_line_breaks_and_shell_metacharacters() {
        let cmd = Path::new(r"C:\Users\A\AppData\Roaming\npm\gemini.cmd");
        let exe = Path::new(r"C:\Users\A\.local\bin\claude.exe");
        // The Gemini prompt problem: a multi-line argument must never reach a .cmd file.
        assert_eq!(
            check_launch_args(cmd, &["--prompt=a\nb"], Platform::Windows),
            Err(ArgError::LineBreak)
        );
        assert_eq!(
            check_launch_args(cmd, &["--prompt=a\r\nb"], Platform::Windows),
            Err(ArgError::LineBreak)
        );
        assert_eq!(
            check_launch_args(cmd, &["%PATH%"], Platform::Windows),
            Err(ArgError::CmdMeta('%'))
        );
        assert_eq!(
            check_launch_args(cmd, &["x & calc"], Platform::Windows),
            Err(ArgError::CmdMeta('&'))
        );
        assert!(check_launch_args(
            cmd,
            &[
                "--prompt= ",
                "-m",
                "gemini-2.5-pro",
                "models",
                "list",
                "-o",
                "json"
            ],
            Platform::Windows
        )
        .is_ok());
        // Real executables and POSIX hosts are not subject to the cmd.exe rules.
        assert!(check_launch_args(exe, &["--prompt=a\nb"], Platform::Windows).is_ok());
        assert!(check_launch_args(cmd, &["a\nb"], Platform::Linux).is_ok());
        // NUL is refused everywhere.
        assert_eq!(
            check_launch_args(exe, &["a\0b"], Platform::Linux),
            Err(ArgError::Nul)
        );
        assert!(is_cmd_script(cmd) && is_cmd_script(Path::new("x.BAT")) && !is_cmd_script(exe));
    }

    #[test]
    fn stopped_processes_are_read_in_any_language() {
        let said = "SUCCESS: The process with PID 22328 (child process of PID 17928) has been terminated.\r\n\
                    BAŞARILI: PID 17928 işlemi (PID 99 alt işlemi) sonlandırıldı.\r\n";
        let pids: Vec<u32> = pids_in_taskkill_output(said, 99).into_iter().collect();
        assert_eq!(pids, [17928, 22328], "Mirk itself (99) is not one of them");
        assert!(pids_in_taskkill_output("", 99).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn only_a_program_started_after_the_stop_is_a_late_starter() {
        let wait_until = |done: &dyn Fn() -> bool| {
            (0..100).any(|_| {
                let is_done = done();
                if !is_done {
                    std::thread::sleep(Duration::from_millis(100));
                }
                is_done
            })
        };
        let dir = std::env::temp_dir().join(format!("mirk-late-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = || {
            let since_epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            since_epoch.unwrap().as_millis()
        };
        // A launcher that ends at once and leaves a program behind, which keeps a file open.
        let leave_behind = |file: &str| {
            let script = dir.join(format!("{file}.cmd"));
            let line = format!("ping -n 900 127.0.0.1 > {file}.txt");
            std::fs::write(&script, format!("@start \"\" /b cmd /c \"{line}\"\r\n")).unwrap();
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.arg("/c").arg(&script).current_dir(&dir);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            apply_no_window_std(&mut cmd);
            let mut launcher = cmd.spawn().unwrap();
            let _ = launcher.wait();
            wait_until(&|| dir.join(format!("{file}.txt")).exists());
            launcher.id()
        };
        // Windows does not delete a file that a running program keeps open.
        let has_ended = |file: &str| std::fs::remove_file(dir.join(format!("{file}.txt"))).is_ok();
        let before = now();
        let older = leave_behind("older");
        std::thread::sleep(Duration::from_millis(50));
        let since = now();
        let late = leave_behind("late");
        assert!(before < since);
        stop_late_starters(&[older, late].into(), since);
        assert!(wait_until(&|| has_ended("late")), "the late one is stopped");
        assert!(!has_ended("older"), "the older one is not ours");
        stop_late_starters(&[older].into(), before);
        assert!(wait_until(&|| has_ended("older")), "nothing stays behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_returns_stdout_and_gives_up_on_a_hung_command() {
        let mut ok = std::process::Command::new("sh");
        ok.args(["-c", "printf '/some/prefix\\n'"]);
        assert_eq!(
            run_capture(ok, Duration::from_secs(5)).as_deref(),
            Some("/some/prefix\n")
        );
        let mut hung = std::process::Command::new("sh");
        hung.args(["-c", "sleep 20"]);
        let started = Instant::now();
        assert!(run_capture(hung, Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
        let mut fail = std::process::Command::new("sh");
        fail.args(["-c", "echo x; exit 3"]);
        assert!(run_capture(fail, Duration::from_secs(5)).is_none());
    }
}
