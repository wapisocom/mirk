//! Tools on another computer, through the `ssh` program and the ssh settings the person already has.
//! Nothing here asks for a password: `BatchMode` lets ssh fail instead. A computer that asks gets a key
//! of Mirk's own once the person has signed in, see [`crate::ssh_sign_in`].
//!
//! A program there has an address, `ssh://<host>/usr/local/bin/codex`, that fits wherever a program's
//! path fits: in reports, in the names of running servers and in comparisons. Only this module knows
//! the form, and nothing starts such an address as a program of this computer
//! ([`crate::sdk_bin::check_launch_args`] refuses it).

use crate::agents::child::{API_KEY_PREFIX, API_KEY_VARS};
use crate::agents::AgentError;
use crate::provider_setup::strip_ansi;
use crate::sdk_bin::{self, CliRun, RunError};
use crate::session_importer::redact_sensitive_text;
use crate::ssh_sign_in::no_answers;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const SCHEME: &str = "ssh://";
/// The command there ends with this code when its folder does not exist.
pub const NO_FOLDER: i32 = 74;
/// ssh's own exit code when it could not connect, or lost the connection.
pub const SSH_FAILED: i32 = 255;

/// A name of the person's ssh settings or `user@address`, and behind it `:port` where it is not the
/// usual one. An address with colons then stands in brackets.
pub fn is_host(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._@:%-".contains(c);
    let (host, _) = split_port(name);
    let (user, address) = host.rsplit_once('@').unwrap_or(("", host));
    let address = match address.strip_prefix('[') {
        Some(rest) => rest.strip_suffix(']').unwrap_or("["),
        None => address,
    };
    (1..=255).contains(&name.len())
        && !address.is_empty()
        && !address.starts_with('-')
        && user.chars().chain(address.chars()).all(plain)
        && !name.starts_with(['-', '@'])
}

/// The name for ssh, and the port behind it.
fn split_port(host: &str) -> (&str, Option<&str>) {
    let whole = (host, None);
    let Some((name, port)) = host.rsplit_once(':') else {
        return whole;
    };
    let is_port =
        port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0);
    let address = name.rsplit_once('@').map_or(name, |(_, address)| address);
    let is_whole = !address.contains(':') || (address.starts_with('[') && address.ends_with(']'));
    if is_port && is_whole {
        (name, Some(port))
    } else {
        whole
    }
}

/// What a person types or pastes for a computer, as [`is_host`] wants it: also the whole command
/// (`ssh root@host -p 2222`) and `ssh://root@host:2222`.
pub fn typed_host(text: &str) -> Result<String, String> {
    let wrong = || {
        "Type the computer as you type it after ssh, for example me@example.com or \
         me@example.com:2222."
            .to_string()
    };
    let mut words = text.split_whitespace().peekable();
    if words.peek().is_some_and(|word| *word == "ssh") {
        words.next();
    }
    let (mut name, mut port, mut user) = (None, None, None);
    while let Some(word) = words.next() {
        let option = |short: &str| word.strip_prefix(short).map(str::to_string);
        if let Some(value) = option("-p") {
            port = Some(if value.is_empty() {
                words.next().unwrap_or("").to_string()
            } else {
                value
            });
        } else if let Some(value) = option("-l") {
            user = Some(if value.is_empty() {
                words.next().unwrap_or("").to_string()
            } else {
                value
            });
        } else if word.starts_with('-') {
            return Err(format!(
                "Mirk does not take the option {word} here. Put it into your ssh settings, or leave it out."
            ));
        } else if name.replace(word).is_some() {
            return Err(wrong());
        }
    }
    let name = name.ok_or_else(wrong)?;
    let name = name
        .strip_prefix(SCHEME)
        .unwrap_or(name)
        .trim_end_matches('/');
    let mut host = match user {
        Some(user) if !name.contains('@') => format!("{user}@{name}"),
        _ => name.to_string(),
    };
    if let Some(port) = port {
        let (name, _) = split_port(&host);
        let address = name.rsplit_once('@').map_or(name, |(_, address)| address);
        host = if address.contains(':') && !address.starts_with('[') {
            let user = &name[..name.len() - address.len()];
            format!("{user}[{address}]:{port}")
        } else {
            format!("{name}:{port}")
        };
        if split_port(&host).1.is_none() {
            return Err(format!("{port} is not a port."));
        }
    }
    // With more colons it is an IPv6 address.
    if let Some((_, port)) = host.split_once(':').filter(|(_, rest)| !rest.contains(':')) {
        if split_port(&host).1.is_none() {
            return Err(format!("{port} is not a port."));
        }
    }
    is_host(&host).then_some(host).ok_or_else(wrong)
}

pub fn address(host: &str, path: &str) -> PathBuf {
    PathBuf::from(format!("{SCHEME}{host}{path}"))
}

/// The computer and the path there.
pub fn parse(program: &Path) -> Option<(&str, &str)> {
    let rest = program.to_str()?.strip_prefix(SCHEME)?;
    let (host, path) = rest.split_at(rest.find('/')?);
    is_host(host).then_some((host, path))
}

pub fn is_address(program: &Path) -> bool {
    program.to_str().is_some_and(|p| p.starts_with(SCHEME))
}

/// A folder or file of another computer. Its names must not reach into other lines.
pub fn is_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 4096 && !path.chars().any(char::is_control)
}

/// One word for the shell there. sh, bash, zsh and fish read it the same way.
pub fn quote(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('\'');
    for c in word.chars() {
        match c {
            '\'' => out.push_str(r"'\''"),
            '\\' => out.push_str(r"'\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn find_ssh() -> Result<PathBuf, AgentError> {
    if let Some(path) = std::env::var_os("MIRK_SSH_BIN") {
        return Ok(path.into());
    }
    let name = format!("ssh{}", std::env::consts::EXE_SUFFIX);
    let folders = std::env::var_os("PATH").unwrap_or_default();
    let mut folders: Vec<PathBuf> = std::env::split_paths(&folders).collect();
    if let Some(windows) = std::env::var_os("SystemRoot") {
        folders.push(Path::new(&windows).join("System32").join("OpenSSH"));
    }
    let mut programs = folders.iter().map(|folder| folder.join(&name));
    programs.find(|path| path.is_file()).ok_or_else(|| {
        AgentError::Unreachable("This computer has no ssh program. Install OpenSSH.".to_string())
    })
}

/// Which sign-in a call of ssh uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SignIn<'a> {
    /// Without a question: with Mirk's own key where it has let Mirk in, else as the person set it up.
    Quiet,
    /// With this key of Mirk only.
    Key(&'a Path),
    /// The same, but ssh may ask whether this is the right computer.
    KeyAsking(&'a Path),
    /// ssh asks whatever it needs.
    Asking,
}

/// How ssh is called for one `command` there. Which address belongs to `host`, and whether its key is
/// trusted, stays with the person's own ssh settings.
fn ssh_args(host: &str, command: &str, sign_in: SignIn<'_>) -> Vec<String> {
    const OPTIONS: [&str; 8] = [
        "ConnectTimeout=15",
        // Notices a dead connection within a minute.
        "ServerAliveInterval=15",
        "ServerAliveCountMax=4",
        "ControlMaster=no",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "RemoteCommand=none",
        "LogLevel=ERROR",
    ];
    // Nothing there may use the keys or the screen of this computer.
    let mut args: Vec<String> = ["-T", "-a", "-x"].map(String::from).to_vec();
    let mut add = |words: &[&str]| args.extend(words.iter().map(ToString::to_string));
    if let Ok(settings) = std::env::var("MIRK_SSH_CONFIG") {
        add(&["-F", &settings]);
    }
    let own_key = own_key_folder(host).join(KEY);
    match sign_in {
        SignIn::Quiet | SignIn::Key(_) => add(&["-o", "BatchMode=yes"]),
        SignIn::Asking | SignIn::KeyAsking(_) => {
            for option in ASKING_OPTIONS {
                add(&["-o", option]);
            }
        }
    }
    // Of an option that comes twice ssh takes the first.
    for option in OPTIONS {
        add(&["-o", option]);
    }
    let key = match sign_in {
        SignIn::Key(key) | SignIn::KeyAsking(key) => {
            add(&["-o", "ControlPath=none"]);
            Some(key)
        }
        SignIn::Quiet => is_own_key_good(host).then_some(own_key.as_path()),
        SignIn::Asking => None,
    };
    if let Some(key) = key {
        // Also where the settings of the person say that this computer takes only a password.
        add(&["-o", "PubkeyAuthentication=yes"]);
        add(&["-o", "PreferredAuthentications=publickey"]);
        add(&["-o", "IdentitiesOnly=yes", "-i", &key.to_string_lossy()]);
    }
    let (name, port) = split_port(host);
    if let Some(port) = port {
        add(&["-p", port]);
    }
    // ssh takes an address in brackets only in its own form for addresses.
    let name = name.replace(['[', ']'], "");
    add(&["--", &name, command]);
    args
}

/// Whatever the settings say: the person is asked, and nothing is taken for granted.
const ASKING_OPTIONS: [&str; 6] = [
    // With ERROR the ssh of Windows does not say why it could not connect.
    "LogLevel=INFO",
    "BatchMode=no",
    "StrictHostKeyChecking=ask",
    "PasswordAuthentication=yes",
    "KbdInteractiveAuthentication=yes",
    "ControlPath=none",
];

fn ssh_command(
    host: &str,
    command: &str,
    sign_in: SignIn<'_>,
) -> Result<tokio::process::Command, AgentError> {
    let args = ssh_args(host, command, sign_in);
    let mut cmd = sdk_bin::cli_command_owned(&find_ssh()?, &args)
        .map_err(|err| AgentError::Failed(err.to_string()))?;
    cmd.envs(no_answers());
    Ok(cmd)
}

/// The keys that ssh may use while it asks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    /// Mirk's own, and no password.
    Own,
    /// Those of the person.
    All,
    None,
}

/// ssh that may ask, see [`crate::ssh_sign_in`].
pub(crate) fn asking_command(
    host: &str,
    command: &str,
    keys: Keys,
) -> Result<tokio::process::Command, AgentError> {
    let key = own_key_folder(host).join(KEY);
    let sign_in = match keys {
        Keys::Own => SignIn::KeyAsking(&key),
        Keys::All | Keys::None => SignIn::Asking,
    };
    let mut args = ssh_args(host, command, sign_in);
    if keys == Keys::None {
        args.splice(0..0, ["-o", "PubkeyAuthentication=no"].map(String::from));
    }
    let ssh = find_ssh()?;
    // Versions before 8.4 ask in the terminal that Mirk was started from, unless there is none.
    let setsid = Path::new("/usr/bin/setsid");
    let program = match cfg!(target_os = "linux") && setsid.is_file() {
        true => {
            args.insert(0, ssh.to_string_lossy().into_owned());
            setsid.to_path_buf()
        }
        false => ssh,
    };
    sdk_bin::cli_command_owned(&program, &args).map_err(|err| AgentError::Failed(err.to_string()))
}

// ---------------------------------------------------------------------------------------------
// Mirk's own keys: one for each computer that asks for a password

const KEY: &str = "key";
/// Lies next to a key that has let Mirk in.
const GOOD: &str = "works";
/// What the key may be used for there: commands, and nothing else.
const KEY_LIMITS: &str = "no-port-forwarding,no-agent-forwarding,no-X11-forwarding,no-pty";

fn own_key_folder(host: &str) -> PathBuf {
    use sha2::Digest;
    // A host may have characters that no file name can have.
    let hash = sha2::Sha256::digest(host.as_bytes());
    let name: String = hash.iter().take(12).map(|b| format!("{b:02x}")).collect();
    let mirk = sdk_bin::user_home_dir().join(".mirk");
    mirk.join("ssh").join(name)
}

fn is_own_key_good(host: &str) -> bool {
    own_key_folder(host).join(GOOD).is_file()
}

/// The line for `authorized_keys` there, if Mirk has a key for `host`.
pub(crate) fn own_key_line(host: &str) -> Option<String> {
    let text =
        std::fs::read_to_string(own_key_folder(host).join(KEY).with_extension("pub")).ok()?;
    let mut words = text.split_whitespace();
    let (kind, key) = (words.next()?, words.next()?);
    let is_plain = |word: &str| {
        word.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=-".contains(c))
    };
    (is_plain(kind) && is_plain(key)).then(|| format!("{KEY_LIMITS} {kind} {key} mirk"))
}

/// Makes the key for `host` unless there is one, and returns its [`own_key_line`]. Blocks.
pub(crate) fn make_own_key(host: &str) -> Result<String, AgentError> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|err| err.into_inner());
    let folder = own_key_folder(host);
    let key = folder.join(KEY);
    if key.is_file() {
        if let Some(line) = own_key_line(host) {
            return Ok(line);
        }
    }
    let failed = |err: std::io::Error| {
        AgentError::Failed(format!(
            "Mirk cannot save its key in {}: {err}",
            folder.display()
        ))
    };
    // Half a key, from a Mirk that was ended meanwhile.
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).map_err(failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let own = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&folder, own).map_err(failed)?;
    }
    keygen(&[
        "-q",
        "-t",
        "ed25519",
        "-N",
        "",
        "-C",
        "mirk",
        "-f",
        &key.to_string_lossy(),
    ])?;
    own_key_line(host)
        .ok_or_else(|| AgentError::Failed("ssh-keygen made no key for Mirk.".to_string()))
}

/// Runs the ssh-keygen that belongs to the ssh in use.
pub(crate) fn keygen(args: &[&str]) -> Result<(), AgentError> {
    let name = format!("ssh-keygen{}", std::env::consts::EXE_SUFFIX);
    let next_to_ssh = find_ssh()?.with_file_name(&name);
    let program = match next_to_ssh.is_file() {
        true => next_to_ssh,
        false => PathBuf::from(name),
    };
    let failed = |why: String| AgentError::Failed(format!("ssh-keygen did not work. {why}"));
    let run =
        sdk_bin::run_blocking_with_input(&program, args, Duration::from_secs(20), None, &[], None)
            .map_err(|err| failed(err.to_string()))?;
    match run.code {
        Some(0) => Ok(()),
        _ => Err(failed(strip_ansi(&run.stderr).trim().to_string())),
    }
}

/// From now on ssh uses Mirk's own key for `host`, or not any more.
pub(crate) fn set_own_key_good(host: &str, is_good: bool) -> Result<(), AgentError> {
    let mark = own_key_folder(host).join(GOOD);
    if !is_good {
        let _ = std::fs::remove_file(mark);
        return Ok(());
    }
    try_again(host);
    std::fs::write(mark, "")
        .map_err(|err| AgentError::Failed(format!("Mirk cannot save its key: {err}")))
}

/// Whether Mirk's own key alone opens `host`; then ssh uses it from now on. Blocks.
pub(crate) fn prove_own_key(host: &str) -> Result<(), AgentError> {
    let key = own_key_folder(host).join(KEY);
    let limit = Duration::from_secs(40);
    let answer = run_as(host, "return 0", limit, SignIn::Key(&key));
    match answer {
        Ok(_) => set_own_key_good(host, true),
        Err(why) => {
            if matches!(why, AgentError::SignIn(_)) && !is_on_the_way(&why) {
                set_own_key_good(host, false)?;
            }
            Err(why)
        }
    }
}

/// Deletes Mirk's own key for `host`, there as well if it can be reached. Blocks.
pub fn drop_own_key(host: &str) {
    let folder = own_key_folder(host);
    let was_good = is_own_key_good(host);
    let line = own_key_line(host);
    // Out of the way first: the person may connect the computer again meanwhile.
    let old = folder.with_extension(uuid::Uuid::new_v4().simple().to_string());
    if std::fs::rename(&folder, &old).is_err() {
        let _ = std::fs::remove_dir_all(&folder);
        return;
    }
    if let (true, Some(line)) = (was_good, line) {
        let key = line.split(' ').nth(2).unwrap_or_default();
        let script = format!(
            "cd \"$HOME\" && f=.ssh/authorized_keys && [ -f \"$f\" ] || return 0\n\
             umask 077; t=$(mktemp) || return 1\n\
             grep -vF {} \"$f\" >\"$t\"; [ $? -le 1 ] && cat \"$t\" >\"$f\"; rm -f \"$t\"",
            quote(key)
        );
        let limit = Duration::from_secs(25);
        let _ = run_as(host, &script, limit, SignIn::Key(&old.join(KEY)));
    }
    let _ = std::fs::remove_dir_all(old);
    try_again(host);
}

// ---------------------------------------------------------------------------------------------
// Computers that did not let Mirk in

/// Servers shut out an address that fails to sign in again and again. So Mirk does not try it again
/// by itself, until the person does something or this time is over.
const REFUSED_FOR: Duration = Duration::from_secs(30 * 60);

type Refusals = std::collections::BTreeMap<String, (std::time::Instant, String)>;
static REFUSED: std::sync::Mutex<Refusals> = std::sync::Mutex::new(Refusals::new());

/// Why the last connection was refused, as long as Mirk does not try it again by itself.
pub fn refusal(host: &str) -> Option<String> {
    refused(host).map(|why| why.to_string())
}

fn refused(host: &str) -> Option<AgentError> {
    let refused = REFUSED.lock().unwrap_or_else(|err| err.into_inner());
    let (at, why) = refused.get(host)?;
    (at.elapsed() < REFUSED_FOR).then(|| AgentError::SignIn(why.clone()))
}

/// The person wants it, or something has changed: the next call connects again.
pub fn try_again(host: &str) {
    let mut refused = REFUSED.lock().unwrap_or_else(|err| err.into_inner());
    refused.remove(host);
}

/// Removes there what [`crate::agents::child::use_own_sign_in`] and [`sdk_bin::cli_command`] remove here.
pub(crate) fn clean_variables() -> String {
    let names = [API_KEY_VARS, sdk_bin::PARENT_SESSION_VARS].concat();
    let names = names.join("|");
    let starts = [&[API_KEY_PREFIX], sdk_bin::PARENT_SESSION_PREFIXES].concat();
    let starts = starts.join("*|");
    format!(
        "for v in $(env | cut -d= -f1); do case $v in *[!A-Za-z0-9_]*) ;; \
         {names}|{starts}*) unset \"$v\";; esac; done"
    )
}

/// The search path of the person's own shell on each computer. A command over ssh gets a shorter one,
/// often without the `node` that a tool needs.
static SEARCH_PATHS: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

pub fn set_search_path(host: &str, path: &str) {
    let mut paths = SEARCH_PATHS.lock().unwrap_or_else(|err| err.into_inner());
    paths.insert(host.to_string(), usable_search_path(path));
}

/// Ends with a colon unless it is empty.
pub(crate) fn search_path(host: &str) -> String {
    let paths = SEARCH_PATHS.lock().unwrap_or_else(|err| err.into_inner());
    paths.get(host).cloned().unwrap_or_default()
}

/// Only whole paths, and none of the Windows folders that WSL adds.
fn usable_search_path(path: &str) -> String {
    let is_windows = |folder: &str| {
        let drive = folder.strip_prefix("/mnt/").unwrap_or_default();
        drive
            .split('/')
            .next()
            .is_some_and(|drive| drive.len() == 1)
    };
    let mut out = String::new();
    for folder in path.split(':') {
        if is_path(folder) && !is_windows(folder) && out.len() + folder.len() < 4_000 {
            out.push_str(folder);
            out.push(':');
        }
    }
    out
}

/// The command that starts a tool there in `cwd`. It first tells its process id, so that Mirk can
/// end it when the connection is gone, and then becomes the tool.
fn start_command(path: &str, args: &[&str], cwd: Option<&str>, search: &str) -> String {
    let script = format!(
        "echo \"{PID_LINE}$$ $(LC_ALL=C ps -o lstart= -p $$ 2>/dev/null | tr \" \" _)\" >&2; \
         cd -- \"${{1:-$HOME}}\" || exit {NO_FOLDER}; \
         PATH=\"${{2%/*}}:\"{}\"$PATH\"; export PATH; {}; shift; exec \"$@\"",
        quote(search),
        clean_variables()
    );
    let mut words = vec!["mirk", cwd.unwrap_or_default(), path];
    words.extend(args);
    let words: Vec<String> = words.into_iter().map(quote).collect();
    format!("exec sh -c {} {}", quote(&script), words.join(" "))
}

/// Starts a tool there. The person's words must not be in `args`: they go through stdin.
pub(crate) fn tool_command(
    program: &Path,
    args: &[&str],
    cwd: Option<&Path>,
) -> Result<tokio::process::Command, AgentError> {
    let refused = |why: &str| AgentError::Failed(why.to_string());
    let Some((host, path)) = parse(program).filter(|(_, path)| is_path(path)) else {
        return Err(refused("This is not a program of another computer."));
    };
    let cwd = match cwd {
        Some(cwd) => Some(cwd.to_str().filter(|cwd| is_path(cwd)).ok_or_else(|| {
            refused(&format!(
                "This is not a folder of {host}: {}",
                cwd.display()
            ))
        })?),
        None => None,
    };
    if args.iter().any(|arg| arg.chars().any(char::is_control)) {
        return Err(refused("An option with a line break cannot be passed on."));
    }
    if let Some(why) = self::refused(host) {
        return Err(why);
    }
    let command = start_command(path, args, cwd, &search_path(host));
    ssh_command(host, &command, SignIn::Quiet)
}

/// A shell reads its script while it runs. As a function it is there completely before anything in it
/// can take the rest of the input.
pub(crate) fn whole_script(script: &str) -> String {
    format!("mirk() {{\n{script}\n}}\nmirk </dev/null\n")
}

/// Runs a short script there with `sh`. It may print what it likes, also to stderr; an exit code
/// other than ssh's own is the script's.
pub fn run(host: &str, script: &str, limit: Duration) -> Result<CliRun, AgentError> {
    match refused(host) {
        Some(why) => Err(why),
        None => run_as(host, script, limit, SignIn::Quiet),
    }
}

fn run_as(
    host: &str,
    script: &str,
    limit: Duration,
    sign_in: SignIn<'_>,
) -> Result<CliRun, AgentError> {
    if !is_host(host) {
        return Err(AgentError::Unreachable(format!(
            "\"{host}\" is not a name for ssh."
        )));
    }
    let args = ssh_args(host, "exec sh -s", sign_in);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let script = Some(whole_script(script));
    let env = no_answers();
    let env: Vec<_> = env.iter().map(|(k, v)| (*k, Some(v.as_str()))).collect();
    let run =
        sdk_bin::run_blocking_with_input(&find_ssh()?, &args, limit, None, &env, script.as_deref());
    match run {
        Ok(run) => match problem(host, run.code, &run.stderr) {
            Some(why) => Err(why),
            None => Ok(run),
        },
        Err(RunError::Timeout) => Err(AgentError::Unreachable(format!(
            "{host} did not answer in time."
        ))),
        Err(err) => Err(AgentError::Unreachable(format!("ssh: {err}"))),
    }
}

/// [`run`] for async code.
pub async fn ask(host: &str, script: String, limit: Duration) -> Result<CliRun, AgentError> {
    let host = host.to_string();
    tokio::task::spawn_blocking(move || run(&host, &script, limit))
        .await
        .map_err(|err| AgentError::Failed(err.to_string()))?
}

pub(crate) fn too_large(host: &str) -> AgentError {
    AgentError::Failed(format!("This session on {host} is too large for Mirk."))
}

/// Copies what follows the line `mark`. Before it may stand what the shell there prints when it
/// starts. Returns whether the mark came, and how much was copied.
fn copy_behind(
    from: impl std::io::Read,
    mark: &str,
    most: u64,
    to: &mut impl std::io::Write,
) -> std::io::Result<(bool, u64)> {
    use std::io::{BufRead, Read};
    let mut from = std::io::BufReader::new(from);
    let mut greeting = from.by_ref().take(64 * 1024);
    let mut line = Vec::new();
    while greeting.read_until(b'\n', &mut line)? > 0 {
        if line.strip_suffix(b"\n") == Some(mark.as_bytes()) {
            return Ok((true, std::io::copy(&mut from.take(most), to)?));
        }
        line.clear();
    }
    Ok((false, 0))
}

/// Adds what `script` prints behind the line `mark` to the end of `file`, `most` bytes at most.
/// Returns the exit code of the script.
pub fn append_output(
    host: &str,
    script: &str,
    mark: &str,
    file: &mut std::fs::File,
    most: u64,
    limit: Duration,
) -> Result<Option<i32>, AgentError> {
    let failed = |err: std::io::Error| AgentError::Failed(err.to_string());
    if let Some(why) = refused(host) {
        return Err(why);
    }
    let command = format!("exec sh -c {}", quote(script));
    let args = ssh_args(host, &command, SignIn::Quiet);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = sdk_bin::cli_std_command(&find_ssh()?, &args)
        .map_err(|err| AgentError::Failed(err.to_string()))?;
    // Not the file itself: not every ssh on Windows can write to one that it was given.
    cmd.envs(no_answers())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sdk_bin::apply_no_window_std(&mut cmd);
    let mut to = file.try_clone().map_err(failed)?;
    let mut child = cmd.spawn().map_err(failed)?;
    let from = child.stdout.take();
    let errors = child.stderr.take();
    let errors = std::thread::spawn(move || {
        use std::io::Read;
        let mut text = Vec::new();
        if let Some(mut errors) = errors {
            let _ = errors.by_ref().take(64 << 10).read_to_end(&mut text);
            // The rest must go somewhere, or ssh waits.
            let _ = std::io::copy(&mut errors, &mut std::io::sink());
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let mark = mark.to_string();
    let copying = std::thread::spawn(move || match from {
        Some(from) => copy_behind(from, &mark, most, &mut to),
        None => Ok((false, 0)),
    });
    let until = std::time::Instant::now() + limit;
    loop {
        match child.try_wait().map_err(failed)? {
            Some(status) => {
                let copied = copying.join().unwrap_or(Ok((false, 0)));
                let (began, copied) = copied.map_err(failed)?;
                if copied >= most {
                    return Err(too_large(host));
                }
                let errors = match status.code() {
                    Some(SSH_FAILED) => errors.join().unwrap_or_default(),
                    _ => String::new(),
                };
                if let Some(why) = problem(host, status.code(), &errors) {
                    return Err(why);
                }
                if status.code() == Some(0) && !began {
                    return Err(AgentError::Unreachable(format!(
                        "{host} gave no answer that Mirk understands."
                    )));
                }
                return Ok(status.code());
            }
            None if std::time::Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AgentError::Unreachable(format!(
                    "{host} did not answer in time."
                )));
            }
        }
    }
}

/// Why ssh itself failed, for the person. `None`: ssh worked. A computer that did not let Mirk in is
/// left alone from now on, see [`try_again`].
pub(crate) fn problem(host: &str, code: Option<i32>, stderr: &str) -> Option<AgentError> {
    if code != Some(SSH_FAILED) {
        return None;
    }
    let why = connection_problem(host, stderr);
    if let AgentError::SignIn(text) = &why {
        let mut refused = REFUSED.lock().unwrap_or_else(|err| err.into_inner());
        refused.insert(host.to_string(), (std::time::Instant::now(), text.clone()));
    }
    Some(why)
}

const ON_THE_WAY: &str = "On the way to ";

/// The computer in between (`ProxyJump`) that refused, as ssh names it. The one behind it was not
/// reached then. Blocks for a moment, but does not connect.
pub(crate) fn refused_on_the_way(host: &str, stderr: &str) -> Option<String> {
    let who = who_refused(stderr)?;
    way_to(host).is_before(who).then(|| who.to_string())
}

fn who_refused(stderr: &str) -> Option<&str> {
    let mut lines = stderr.lines();
    let name = lines.find_map(|line| Some(line.split_once(": Permission denied")?.0.trim()))?;
    let is_name = name.contains('@') && name.len() < 200 && !name.contains(char::is_control);
    is_name.then_some(name)
}

/// Whether [`connection_problem`] was about a computer in between.
pub(crate) fn is_on_the_way(why: &AgentError) -> bool {
    matches!(why, AgentError::SignIn(text) if text.starts_with(ON_THE_WAY))
}

/// How ssh gets to a computer.
#[derive(Default)]
struct Way {
    /// The user and the address of the computer itself, as ssh names them in its messages.
    target: Option<String>,
    /// How many other computers are in between.
    others: usize,
}

impl Way {
    /// `settings`: what `ssh -G` prints.
    fn read(settings: &str) -> Self {
        let value = |name: &str| {
            let mut lines = settings.lines().map(|line| line.trim().split_once(' '));
            lines.find_map(|line| line.filter(|(n, _)| *n == name).map(|(_, v)| v.trim()))
        };
        let jump = value("proxyjump").filter(|way| *way != "none");
        let command = value("proxycommand").filter(|command| command.contains("ssh"));
        Self {
            target: value("user")
                .zip(value("hostname"))
                .map(|(user, address)| format!("{user}@{address}")),
            others: jump.map_or(usize::from(command.is_some()), |way| way.split(',').count()),
        }
    }

    fn is_before(&self, who: &str) -> bool {
        let is_other = |target: &String| !target.eq_ignore_ascii_case(who);
        self.others > 0 && self.target.as_ref().is_some_and(is_other)
    }
}

/// Asks ssh for its settings. Blocks, but does not connect.
fn way_to(host: &str) -> Way {
    let (name, port) = split_port(host);
    let name = name.replace(['[', ']'], "");
    let settings = std::env::var("MIRK_SSH_CONFIG").ok();
    let mut args = vec!["-G"];
    args.extend(settings.iter().flat_map(|file| ["-F", file]));
    args.extend(port.iter().flat_map(|port| ["-p", port]));
    args.extend(["--", &name]);
    let limit = Duration::from_secs(10);
    let run = find_ssh()
        .ok()
        .and_then(|ssh| sdk_bin::run_blocking_with_input(&ssh, &args, limit, None, &[], None).ok());
    run.map_or_else(Way::default, |run| Way::read(&run.stdout))
}

pub(crate) fn computers_on_the_way(host: &str) -> usize {
    way_to(host).others
}

pub(crate) fn connection_problem(host: &str, stderr: &str) -> AgentError {
    let has = |words: &[&str]| words.iter().any(|word| stderr.contains(word));
    if has(&["Host key verification failed", "IDENTIFICATION HAS CHANGED"]) {
        return AgentError::SignIn(format!(
            "{host} is new to this computer, or it has another key than before. Press \
             Connect to sign in to it."
        ));
    }
    if let Some(who) = refused_on_the_way(host, stderr) {
        return AgentError::SignIn(format!(
            "{ON_THE_WAY}{host}, {who} asks for a password or a passphrase every time, and Mirk \
             cannot answer that by itself. Add your key for {who} to the ssh agent, or give it one \
             without a passphrase in your ssh settings. Then try again."
        ));
    }
    if has(&["Permission denied", "Too many authentication failures"]) {
        return AgentError::SignIn(format!(
            "{host} does not let Mirk in without a password. Press Connect to sign in to it."
        ));
    }
    AgentError::Unreachable(
        if has(&[
            "Could not resolve hostname",
            "Name or service not known",
            "No such host is known",
        ]) {
            format!("ssh does not know \"{host}\". Check the name, or your ssh settings.")
        } else if has(&["timed out"]) {
            format!(
                "{host} does not answer. Check that it is on, that the address is right and that \
                 its firewall lets this computer in."
            )
        } else if has(&["Connection refused"]) || stderr.trim().is_empty() {
            // The ssh of Windows says nothing at all when nobody answers at the port.
            format!(
                "No ssh server answers at {host}. Check that it is on and that the address is \
                 right. Another port belongs behind the name, for example me@example.com:2222."
            )
        } else {
            let text = strip_ansi(stderr);
            let last = text.lines().map(str::trim).rfind(|line| !line.is_empty());
            let last = redact_sensitive_text(last.unwrap_or_default());
            format!("{host} cannot be reached. {last}")
                .trim_end()
                .to_string()
        },
    )
}

const PID_LINE: &str = "mirk-pid ";

/// A program there, for ending it when the connection does not do that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Far {
    host: String,
    pid: u32,
    /// When it began, as `ps` there says it: a process id is used again.
    began: String,
}

impl Far {
    /// Reads the line that [`start_command`] writes first.
    pub fn from_line(host: &str, line: &str) -> Option<Self> {
        let (pid, began) = line
            .strip_prefix(PID_LINE)?
            .trim_end_matches(['\r', '\n'])
            .split_once(' ')?;
        let plain = |c: char| c.is_ascii_alphanumeric() || c == ':' || c == '_';
        let pid = pid.parse().ok().filter(|pid| *pid > 1)?;
        began.chars().all(plain).then(|| Self {
            host: host.to_string(),
            pid,
            began: began.to_string(),
        })
    }

    /// Ends the program and what it started; ssh gives each command a process group of its own.
    /// Goes on in the background when the computer cannot be reached right now.
    pub fn end(self) {
        if self.try_to_end() {
            return;
        }
        std::thread::spawn(move || {
            for pause in [15, 60] {
                std::thread::sleep(Duration::from_secs(pause));
                if self.try_to_end() {
                    return;
                }
            }
        });
    }

    fn try_to_end(&self) -> bool {
        let Self { host, pid, began } = self;
        let script = format!(
            "[ \"$(LC_ALL=C ps -o lstart= -p {pid} 2>/dev/null | tr \" \" _)\" = {} ] || return 0\n\
             kill -s TERM -- -{pid} 2>/dev/null || kill -s TERM {pid} 2>/dev/null || return 0\n\
             for i in 1 2 3; do kill -0 {pid} 2>/dev/null || return 0; sleep 1; done\n\
             kill -s KILL -- -{pid} 2>/dev/null || kill -s KILL {pid} 2>/dev/null\n\
             return 0",
            quote(began)
        );
        run(host, &script, Duration::from_secs(25)).is_ok()
    }
}

/// Names of computers in the person's ssh settings, as suggestions. Only `Host` lines are read.
pub fn known_hosts_of(settings: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for line in settings.lines() {
        let line = line.trim().replacen('=', " ", 1);
        let mut words = line.split_whitespace();
        if words.next().is_some_and(|w| w.eq_ignore_ascii_case("host")) {
            for name in words.filter(|name| is_host(name)) {
                if !hosts.iter().any(|host| host == name) {
                    hosts.push(name.to_string());
                }
            }
        }
    }
    hosts
}

/// The output of several commands of one script, each between lines that nothing else can print.
pub(crate) struct Sections {
    mark: String,
}

impl Sections {
    pub fn new() -> Self {
        Self {
            mark: format!("mirk-{}", uuid::Uuid::new_v4().simple()),
        }
    }

    pub fn mark(&self) -> &str {
        &self.mark
    }

    /// Shell functions: `part <name> <command…>` runs a command and marks its output, and
    /// `limited <seconds> <command…>` ends one that takes too long. Its input is `$IN`.
    pub fn functions(&self) -> String {
        let mark = &self.mark;
        format!(
            "IN=/dev/null\n\
             part() {{ printf '\\n%s begin %s\\n' {mark} \"$1\"; shift; \"$@\"; \
             printf '\\n%s end %s\\n' {mark} \"$?\"; }}\n\
             limited() {{ s=$1; shift; \"$@\" <\"$IN\" & p=$!; \
             ( trap 'kill $!; exit' TERM; sleep \"$s\" & wait $!; kill \"$p\"; \
             sleep 2 & wait $!; kill -s KILL \"$p\" ) \
             >/dev/null 2>&1 </dev/null & k=$!; \
             wait \"$p\"; c=$?; kill \"$k\" 2>/dev/null; return $c; }}"
        )
    }

    /// Name, exit code and output of each part that came to its end.
    pub fn read(&self, output: &str) -> std::collections::HashMap<String, (i32, String)> {
        let mut parts = std::collections::HashMap::new();
        let mut open: Option<(&str, Vec<&str>)> = None;
        for line in output.split('\n') {
            let words = line
                .strip_prefix(&self.mark)
                .and_then(|rest| rest.trim().split_once(' '));
            match (words, &mut open) {
                (Some(("begin", name)), _) => open = Some((name, Vec::new())),
                (Some((_, code)), _) => {
                    if let (Some((name, lines)), Ok(code)) = (open.take(), code.parse()) {
                        parts.insert(name.to_string(), (code, lines.join("\n")));
                    }
                }
                (None, Some((_, lines))) => lines.push(line),
                (None, None) => {}
            }
        }
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn only_whole_paths_are_searched() {
        let path = "/opt/homebrew/bin:.:/mnt/c/Windows:/mnt/data/bin::rel/bin:/usr/bin";
        let wanted = "/opt/homebrew/bin:/mnt/data/bin:/usr/bin:";
        assert_eq!(usable_search_path(path), wanted);
        assert_eq!(usable_search_path(""), "");
    }

    #[test]
    fn a_greeting_of_the_shell_is_not_part_of_the_copy() {
        let copy = |text: &str, most: u64| {
            let mut to = Vec::new();
            let said = copy_behind(text.as_bytes(), "mark-1", most, &mut to).unwrap();
            (said, String::from_utf8(to).unwrap())
        };
        let hello = "Welcome!\nmark-1\n{\"a\":1}\nmark-1\n";
        assert_eq!(copy(hello, 99), ((true, 15), "{\"a\":1}\nmark-1\n".into()));
        assert_eq!(copy(hello, 3), ((true, 3), "{\"a".into()));
        assert_eq!(copy("mark-1\n", 99), ((true, 0), String::new()));
        assert_eq!(copy("Welcome!\n", 99), ((false, 0), String::new()));
    }

    #[test]
    fn a_host_is_never_an_option_or_a_path() {
        for good in [
            "devbox",
            "me@10.0.0.5",
            "a-b.example.com",
            "me@fe80::1%eth0",
            "me@10.0.0.5:2222",
            "me@[fe80::1]:2222",
        ] {
            assert!(is_host(good), "{good}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "@x",
            "a b",
            "a/b",
            "a;b",
            "$(x)",
            "a\nb",
            "ş",
            "me@-oX",
            "me@",
            "[x",
            "a[b]",
        ] {
            assert!(!is_host(bad), "{bad}");
        }
    }

    #[test]
    fn a_computer_on_the_way_is_not_taken_for_the_one_behind_it() {
        let way =
            Way::read("host inner\nuser root\nhostname Inner.test\nport 22\nproxyjump a@b,c\n");
        assert_eq!(way.others, 2);
        let who = |stderr: &str| who_refused(stderr).map(str::to_string);
        let gate = "Permission denied, please try again.\r\n\
                    root@gate: Permission denied (publickey,password).\r\n";
        let gate = who(gate).unwrap();
        assert_eq!(gate, "root@gate");
        assert!(way.is_before(&gate));
        let inner = who("root@inner.test: Permission denied (publickey).").unwrap();
        assert!(!way.is_before(&inner));
        assert_eq!(who("Connection closed by UNKNOWN port 65535"), None);

        let way = Way::read("user root\nhostname gate\nproxycommand ssh -W %h:%p x\n");
        assert_eq!(way.others, 1);
        let way = Way::read("user root\nhostname 10.0.0.5\nproxyjump none\n");
        assert_eq!(way.others, 0);
        assert!(!way.is_before("root@gate"));
    }

    #[test]
    fn a_computer_can_be_typed_in_many_ways() {
        for (typed, host) in [
            ("root@10.0.0.5", "root@10.0.0.5"),
            ("  ssh root@10.0.0.5 ", "root@10.0.0.5"),
            ("ssh root@10.0.0.5 -p 2222", "root@10.0.0.5:2222"),
            ("ssh -p2222 -l root 10.0.0.5", "root@10.0.0.5:2222"),
            ("ssh://root@10.0.0.5:2222/", "root@10.0.0.5:2222"),
            ("root@10.0.0.5:22 -p 2222", "root@10.0.0.5:2222"),
            ("me@fe80::1", "me@fe80::1"),
            ("ssh me@fe80::1 -p 2222", "me@[fe80::1]:2222"),
            ("devbox", "devbox"),
        ] {
            assert_eq!(typed_host(typed).as_deref(), Ok(host), "{typed}");
        }
        for wrong in [
            "",
            "ssh",
            "a b",
            "x -p",
            "x -p 0",
            "x -p 70000",
            "x:99999",
            "x; rm",
        ] {
            assert!(typed_host(wrong).is_err(), "{wrong}");
        }
        let option = typed_host("ssh -i key.pem root@x").unwrap_err();
        assert!(option.contains("-i"), "{option}");
    }

    #[test]
    fn the_port_is_an_option_of_its_own() {
        let end = |host: &str| {
            let args = ssh_args(host, "true", SignIn::Quiet);
            let at = args.iter().position(|arg| arg == "--").unwrap();
            let port = args
                .iter()
                .position(|arg| arg == "-p")
                .map(|at| args[at + 1].clone());
            (args[at + 1].clone(), port)
        };
        assert_eq!(end("me@devbox"), ("me@devbox".into(), None));
        assert_eq!(end("me@devbox:22"), ("me@devbox".into(), Some("22".into())));
        assert_eq!(end("me@[::1]:2222"), ("me@::1".into(), Some("2222".into())));
        assert_eq!(end("me@fe80::1"), ("me@fe80::1".into(), None));
    }

    #[test]
    fn a_computer_that_did_not_let_mirk_in_is_left_alone() {
        let why = problem(
            "refusing",
            Some(255),
            "me@refusing: Permission denied (password).",
        );
        assert!(matches!(why, Some(AgentError::SignIn(_))));
        let left = Instant::now();
        assert_eq!(run("refusing", "true", Duration::from_secs(9)).err(), why);
        assert!(
            left.elapsed() < Duration::from_secs(1),
            "ssh was not started"
        );
        try_again("refusing");
        assert!(refused("refusing").is_none());
        problem("away", Some(255), "Connection refused");
        assert!(refused("away").is_none(), "it may be back at any time");
    }

    #[test]
    fn addresses_keep_computers_apart() {
        let codex = address("me@devbox", "/usr/local/bin/codex");
        assert_eq!(parse(&codex), Some(("me@devbox", "/usr/local/bin/codex")));
        assert_ne!(codex, address("other", "/usr/local/bin/codex"));
        assert!(is_address(&codex));
        for here in ["/usr/local/bin/codex", "C:\\codex.exe", "ssh"] {
            assert!(!is_address(Path::new(here)) && parse(Path::new(here)).is_none());
        }
        assert_eq!(parse(Path::new("ssh://-oX=1/bin/sh")), None);
        let refused = sdk_bin::check_launch_args(&codex, &[], sdk_bin::Platform::current());
        assert_eq!(refused, Err(sdk_bin::ArgError::OtherComputer));
    }

    #[test]
    fn words_are_quoted_for_every_shell() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(r"a\b"), r"'a'\\'b'");
        assert_eq!(quote("$(x) `y` \"z\""), "'$(x) `y` \"z\"'");
    }

    #[test]
    fn ssh_problems_are_said_in_plain_words() {
        let said = |stderr: &str| connection_problem("devbox", stderr).to_string();
        assert!(said("ssh: Could not resolve hostname devbox: x").contains("does not know"));
        assert!(said("Host key verification failed.").contains("another key"));
        assert!(said("me@devbox: Permission denied (publickey).").contains("sign in to it"));
        assert!(said("connect to host devbox port 22: Connection refused").contains(":2222"));
        assert!(said("\n").contains("No ssh server answers"));
        assert!(said("connect to host devbox port 22: Connection timed out").contains("firewall"));
        assert_eq!(
            said("ssh: connect to host devbox port 22: No route to host\n"),
            "devbox cannot be reached. ssh: connect to host devbox port 22: No route to host"
        );
        assert_eq!(problem("devbox", Some(1), "Permission denied"), None);
        assert_eq!(problem("devbox", None, ""), None);
    }

    #[test]
    fn a_program_there_is_known_by_its_first_line() {
        let far = Far::from_line("devbox", "mirk-pid 4711 Fri_Dec_25_10:00:00_2026\n").unwrap();
        assert_eq!(
            (far.pid, far.began.as_str()),
            (4711, "Fri_Dec_25_10:00:00_2026")
        );
        // A small system has no such `ps`.
        assert_eq!(Far::from_line("devbox", "mirk-pid 9 ").unwrap().began, "");
        for bad in [
            "mirk-pid 1 x",
            "mirk-pid -5 x",
            "mirk-pid 7 $(x)",
            "hello",
            "mirk-pid 7",
        ] {
            assert_eq!(Far::from_line("devbox", bad), None, "{bad}");
        }
    }

    #[test]
    fn only_plain_names_of_the_settings_are_offered() {
        let settings = "# Host no\nHost devbox build-1\n  HostName 10.0.0.5\nHost *\nhost=web\nHost devbox !x\n";
        assert_eq!(known_hosts_of(settings), ["devbox", "build-1", "web"]);
    }

    #[test]
    fn parts_of_an_output_are_told_apart() {
        let sections = Sections::new();
        let mark = &sections.mark;
        let output = format!(
            "Welcome!\n{mark} begin a\nfirst\nmirk-0 begin b\n\n{mark} end 0\nnoise\n\
             {mark} begin c\n{mark} end 3\n{mark} begin cut\nx"
        );
        let parts = sections.read(&output);
        assert_eq!(parts["a"], (0, "first\nmirk-0 begin b\n".to_string()));
        assert_eq!(parts["c"], (3, String::new()));
        assert_eq!(parts.len(), 2, "the last one did not end");
    }
}
