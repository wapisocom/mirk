//! Tools on another computer, through the `ssh` program and the ssh settings the person already has.
//! Mirk never asks for a password and never reads a key: `BatchMode` lets ssh fail instead of asking.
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
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const SCHEME: &str = "ssh://";
/// The command there ends with this code when its folder does not exist.
pub const NO_FOLDER: i32 = 74;
/// ssh's own exit code when it could not connect, or lost the connection.
pub const SSH_FAILED: i32 = 255;

/// What the person types after `ssh`: a name of their ssh settings, or `user@address`.
pub fn is_host(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._@:%-".contains(c);
    (1..=255).contains(&name.len()) && name.chars().all(plain) && !name.starts_with(['-', '@'])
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

/// How ssh is called for one `command` there. Which key and which address belong to `host`, and
/// whether its key is trusted, stays with the person's own ssh settings.
fn ssh_args<'a>(host: &'a str, command: &'a str) -> Vec<&'a str> {
    const OPTIONS: [&str; 9] = [
        "BatchMode=yes",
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
    let mut args = vec!["-T", "-a", "-x"];
    args.extend(OPTIONS.iter().flat_map(|option| ["-o", option]));
    args.extend(["--", host, command]);
    args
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
    let command = start_command(path, args, cwd, &search_path(host));
    sdk_bin::cli_command(&find_ssh()?, &ssh_args(host, &command))
        .map_err(|err| refused(&err.to_string()))
}

/// Runs a short script there with `sh`. It may print what it likes, also to stderr; an exit code
/// other than ssh's own is the script's.
pub fn run(host: &str, script: &str, limit: Duration) -> Result<CliRun, AgentError> {
    if !is_host(host) {
        return Err(AgentError::Unreachable(format!(
            "\"{host}\" is not a name for ssh."
        )));
    }
    // A shell reads its script while it runs. As a function it is there completely before anything
    // in it can take the rest of the input.
    let script = format!("mirk() {{\n{script}\n}}\nmirk </dev/null\n");
    let run = sdk_bin::run_blocking_with_input(
        &find_ssh()?,
        &ssh_args(host, "exec sh -s"),
        limit,
        None,
        &[],
        Some(&script),
    );
    match run {
        Ok(run) => match problem(host, run.code, &run.stderr) {
            Some(why) => Err(AgentError::Unreachable(why)),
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
    let command = format!("exec sh -c {}", quote(script));
    let mut cmd = sdk_bin::cli_std_command(&find_ssh()?, &ssh_args(host, &command))
        .map_err(|err| AgentError::Failed(err.to_string()))?;
    // Not the file itself: not every ssh on Windows can write to one that it was given.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    sdk_bin::apply_no_window_std(&mut cmd);
    let mut to = file.try_clone().map_err(failed)?;
    let mut child = cmd.spawn().map_err(failed)?;
    let from = child.stdout.take();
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
                if let Some(why) = problem(host, status.code(), "") {
                    return Err(AgentError::Unreachable(why));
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

/// What to tell the person when ssh itself failed. `None`: ssh worked.
pub fn problem(host: &str, code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(SSH_FAILED) {
        return None;
    }
    let has = |words: &[&str]| words.iter().any(|word| stderr.contains(word));
    Some(
        if has(&["Could not resolve hostname", "Name or service not known"]) {
            format!("ssh does not know \"{host}\". Check the name, or your ssh settings.")
        } else if has(&["Host key verification failed", "IDENTIFICATION HAS CHANGED"]) {
            format!(
                "You have not confirmed {host} yet, or its key has changed. Run `ssh {host}` once \
                 in a terminal, then try again."
            )
        } else if has(&["Permission denied", "Too many authentication failures"]) {
            format!(
                "ssh cannot sign in to {host} without asking for a password. Set up a key for it \
                 (or add yours to the ssh agent), then try again."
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
        ] {
            assert!(!is_host(bad), "{bad}");
        }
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
        let said = |stderr: &str| problem("devbox", Some(255), stderr).unwrap();
        assert!(said("ssh: Could not resolve hostname devbox: x").contains("does not know"));
        assert!(said("Host key verification failed.").contains("`ssh devbox` once"));
        assert!(said("me@devbox: Permission denied (publickey).").contains("Set up a key"));
        assert_eq!(
            said("ssh: connect to host devbox port 22: Connection refused\n"),
            "devbox cannot be reached. ssh: connect to host devbox port 22: Connection refused"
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
