//! Signing in to a computer that has no key for Mirk yet.
//!
//! Everything else goes through ssh without a question ([`crate::ssh`]). Here ssh may ask, once: it
//! starts this program as its `SSH_ASKPASS` helper, the helper passes the question to the Mirk that
//! began the sign-in, and the person answers it in the window. So ssh itself decides what it needs:
//! whether the computer is the right one, a password, the passphrase of a key, a one-time code.
//!
//! The same connection leaves a key there that belongs to Mirk alone and to this one computer. The
//! answers are passed on and forgotten: they are never written to a file or a log.

use crate::agents::AgentError;
use crate::provider_setup::strip_ansi;
use crate::sdk_bin;
use crate::ssh::{self, Keys};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

/// Where the helper finds the Mirk that waits for it: a port of this computer and a secret.
const HELPER_VARIABLE: &str = "MIRK_ASKPASS";
/// Servers usually wait two minutes for a sign-in.
const PATIENCE: Duration = Duration::from_secs(150);
/// For everything between two questions.
const STEP_LIMIT: Duration = Duration::from_secs(60);
/// The ssh of Windows sometimes does not end after a command that failed at once, as long as it could
/// still get input.
const SILENCE: Duration = Duration::from_secs(if cfg!(windows) { 12 } else { 3600 });
const LONGEST_MESSAGE: u64 = 16 * 1024;
const LONGEST_TEXT: usize = 600;
const LONGEST_OUTPUT: usize = 256 * 1024;
const SIGNED_IN: &str = "mirk-signed-in";
const ADDED: &str = "mirk-key-added";
const NOT_WRITTEN: i32 = 73;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Asks {
    /// Whether this is the right computer. The answer is "yes".
    Trust,
    Password,
    /// Of a key on this computer.
    Passphrase,
    /// A one-time code, or whatever else the server wants to know.
    Other,
}

/// What ssh wants to know. Dropping `reply` ends the sign-in.
#[derive(Debug)]
pub struct Question {
    pub kind: Asks,
    /// In the words of ssh or of the server.
    pub text: String,
    /// The user and the computer that the question is about, as ssh names them.
    pub from: Option<String>,
    pub fingerprint: Option<String>,
    /// The same was asked before, so that answer was wrong.
    pub again: bool,
    pub reply: oneshot::Sender<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailedAs {
    /// The computer has another key than the one ssh knows.
    Changed,
    /// Neither a password nor a key was accepted. A key can be added there by hand.
    Refused,
    Other,
}

/// The entry of a computer in the list of the known ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownKey {
    file: PathBuf,
    name: String,
}

#[derive(Debug, Clone)]
pub struct Failed {
    pub kind: FailedAs,
    pub message: String,
    /// Of the key that the computer has now.
    pub fingerprint: Option<String>,
    /// What [`forget`] takes when the person says that the new key is right.
    pub known: Option<KnownKey>,
}

impl Failed {
    fn new(kind: FailedAs, message: String) -> Self {
        Self {
            kind,
            message,
            fingerprint: None,
            known: None,
        }
    }

    fn other(message: impl Into<String>) -> Self {
        Self::new(FailedAs::Other, message.into())
    }
}

impl From<AgentError> for Failed {
    fn from(err: AgentError) -> Self {
        Self::other(err.to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// The helper

#[derive(Serialize, Deserialize)]
struct Asked {
    secret: String,
    #[serde(default)]
    hint: String,
    prompt: String,
}

#[derive(Serialize, Deserialize)]
struct Answered {
    answer: String,
}

/// Call this first in every program of Mirk. `Some`: ssh started it to ask something, and it has to
/// end with this code right away.
pub fn help_ssh() -> Option<i32> {
    let place = std::env::var(HELPER_VARIABLE).ok()?;
    let words = std::env::args_os().skip(1);
    let words: Vec<String> = words.map(|w| w.to_string_lossy().into_owned()).collect();
    let hint = std::env::var("SSH_ASKPASS_PROMPT").unwrap_or_default();
    let answer = pass_on(&place, words.join(" "), hint);
    Some(match answer {
        Some(answer) => {
            use std::io::Write;
            let mut out = std::io::stdout();
            let printed = writeln!(out, "{answer}").and_then(|()| out.flush());
            i32::from(printed.is_err())
        }
        None => 1,
    })
}

/// Only until Mirk is reached: a question that is sent twice would look like a wrong answer.
fn reach_mirk(port: u16) -> Option<std::net::TcpStream> {
    let mirk = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    (0..5).find_map(|tries| {
        std::thread::sleep(std::time::Duration::from_millis(tries * 150));
        std::net::TcpStream::connect_timeout(&mirk, std::time::Duration::from_secs(2)).ok()
    })
}

fn pass_on(place: &str, prompt: String, hint: String) -> Option<String> {
    use std::io::{BufRead, Read, Write};
    let (port, secret) = place.split_once(':')?;
    let port: u16 = port.parse().ok()?;
    let mut mirk = reach_mirk(port)?;
    let asked = Asked {
        secret: secret.to_string(),
        hint,
        prompt,
    };
    writeln!(mirk, "{}", serde_json::to_string(&asked).ok()?).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(mirk.take(LONGEST_MESSAGE))
        .read_line(&mut line)
        .ok()?;
    let answered: Answered = serde_json::from_str(&line).ok()?;
    Some(answered.answer)
}

/// For an ssh that may not ask. It does not, but one that it starts itself on the way (`ProxyJump`)
/// would wait for an answer in a terminal that nobody sees. This helper refuses at once.
pub(crate) fn no_answers() -> Vec<(&'static str, String)> {
    let Ok(helper) = helper() else {
        return Vec::new();
    };
    vec![
        (HELPER_VARIABLE, "none".to_string()),
        ("SSH_ASKPASS", helper.to_string_lossy().into_owned()),
        ("SSH_ASKPASS_REQUIRE", "force".to_string()),
    ]
}

/// This program, which ssh starts as the helper.
fn helper() -> Result<PathBuf, Failed> {
    if let Some(program) = std::env::var_os("MIRK_ASKPASS_BIN") {
        return Ok(program.into());
    }
    std::env::current_exe().map_err(|err| Failed::other(format!("Mirk cannot ask: {err}")))
}

// ---------------------------------------------------------------------------------------------
// Words of ssh

fn plain(text: &str) -> String {
    let text = strip_ansi(text).replace("\r\n", "\n");
    let visible = text.chars().filter(|c| *c == '\n' || !c.is_control());
    let visible: String = visible.take(LONGEST_TEXT).collect();
    visible.trim().to_string()
}

fn fingerprint_in(text: &str) -> Option<String> {
    let is_part = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
    let found = text.split("SHA256:").nth(1)?;
    let end = found.find(|c| !is_part(c)).unwrap_or(found.len());
    (end >= 20).then(|| format!("SHA256:{}", &found[..end]))
}

/// Who asks: `root@10.0.0.5`, or the address alone when it is about the computer itself. `None`: ssh
/// does not say it. On the way to a computer others can ask as well (`ProxyJump`).
fn asker(prompt: &str) -> Option<String> {
    let text = prompt.trim_start();
    let named = if let Some(rest) = text.strip_prefix("The authenticity of host '") {
        let host = rest.split_once("' can't be")?.0;
        // ssh adds the address, also when that is what the person typed.
        match host
            .strip_suffix(')')
            .and_then(|both| both.split_once(" ("))
        {
            Some((name, address)) if name == address => name,
            _ => host,
        }
    } else if let Some(rest) = text.strip_prefix('(') {
        rest.split_once(") ")?.0
    } else {
        text.split_once("'s password:")?.0
    };
    let is_name = !named.is_empty() && !named.chars().any(char::is_control);
    (is_name && (named.contains('@') || text.starts_with("The auth"))).then(|| named.to_string())
}

/// ssh names no more than the first 100 bytes of a key in its question.
fn is_key_here(key: &str) -> bool {
    let path = windows_path(key);
    if path.is_file() {
        return true;
    }
    let begin = path.file_name().and_then(|name| name.to_str());
    let (Some(folder), Some(begin), true) = (path.parent(), begin, key.len() >= 100) else {
        return false;
    };
    let mut files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    files.any(|file| file.file_name().to_string_lossy().starts_with(begin))
}

/// Only what is certainly such a question. Everything else, also a new password that a server wants, is
/// shown in the words of the server.
fn kind_of(prompt: &str) -> Asks {
    let text = prompt.trim();
    if text.contains("(yes/no") || text.contains("Please type 'yes'") {
        return Asks::Trust;
    }
    // A question of a server can look the same, but the key would not be here.
    if let Some(rest) = text.strip_prefix("Enter passphrase for key '") {
        let is_here = rest
            .rsplit_once('\'')
            .is_some_and(|(key, _)| is_key_here(key));
        return if is_here {
            Asks::Passphrase
        } else {
            Asks::Other
        };
    }
    let question = match text
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(") "))
    {
        Some((_, question)) => question,
        None => text,
    };
    let is_password = question.eq_ignore_ascii_case("password:")
        || (question.ends_with("'s password:") && question.contains('@'));
    if is_password {
        Asks::Password
    } else {
        Asks::Other
    }
}

/// The entry that ssh complains about, which it names itself.
fn known_key_in(stderr: &str) -> Option<KnownKey> {
    let place = stderr.lines().find(|line| line.starts_with("Offending "))?;
    let (file, line) = place.split_once(" key in ")?.1.trim().rsplit_once(':')?;
    line.parse::<u32>().ok()?;
    // `C:\\Users\\me/.ssh/known_hosts`
    let file = windows_path(&file.replace("\\\\", "\\"));
    let name = stderr.lines().find_map(|line| {
        let name = line.trim().strip_prefix("Host key for ")?;
        Some(name.split_once(" has changed")?.0.to_string())
    })?;
    let is_name = !name.starts_with('-') && !name.chars().any(|c| c.is_control() || c == ' ');
    (is_name && file.is_absolute() && file.is_file()).then_some(KnownKey { file, name })
}

/// The ssh of Git for Windows writes `/c/Users` for `C:\Users`.
fn windows_path(path: &str) -> PathBuf {
    let drive = path.strip_prefix('/').and_then(|rest| rest.split_once('/'));
    match drive.filter(|(drive, _)| cfg!(windows) && drive.len() == 1) {
        Some((drive, rest)) => PathBuf::from(format!("{drive}:/{rest}")),
        None => PathBuf::from(path),
    }
}

fn failed_as(host: &str, stderr: &str, asked: bool) -> Failed {
    let has = |word: &str| stderr.contains(word);
    if has("IDENTIFICATION HAS CHANGED") {
        return Failed {
            fingerprint: fingerprint_in(stderr),
            known: known_key_in(stderr),
            ..Failed::new(
                FailedAs::Changed,
                format!(
                    "{host} has another key than before. That is so when the server was set up \
                     anew, but also when somebody else answers in its place."
                ),
            )
        };
    }
    if let Some(who) = ssh::refused_on_the_way(host, stderr) {
        return Failed::other(format!(
            "On the way to {host}, {who} did not let you in. Check its password, or set up a key for \
             it in your ssh settings."
        ));
    }
    if has("Permission denied") || has("Too many authentication failures") {
        let methods = stderr.rsplit_once("Permission denied (");
        let methods = methods.map_or("", |(_, rest)| rest.split(')').next().unwrap_or(""));
        let takes_words = methods.contains("password") || methods.contains("keyboard-interactive");
        let message = if asked {
            format!(
                "{host} did not accept that. Check the name before the @ and the password. Some \
                 servers never let this user in with a password: then add Mirk's key there yourself."
            )
        } else if takes_words {
            format!("{host} did not let Mirk sign in.")
        } else if methods.is_empty() {
            format!("{host} did not let Mirk sign in. Add Mirk's key there, then try again.")
        } else {
            format!("{host} takes no passwords, only keys. Add Mirk's key there, then try again.")
        };
        return Failed::new(FailedAs::Refused, message);
    }
    if asked && (has("Connection closed") || has("Connection reset") || has("timed out")) {
        return Failed::other(format!(
            "{host} ended the connection before the sign-in was through. Try it again."
        ));
    }
    if has("Host key verification failed") {
        return Failed::other(format!(
            "{host} was not confirmed, so Mirk did not sign in."
        ));
    }
    ssh::connection_problem(host, stderr).into()
}

// ---------------------------------------------------------------------------------------------
// The sign-in

/// Adds `line` to the keys that may sign in. Nothing that is there already changes.
fn add_key_script(line: &str, key: &str) -> String {
    let (line, key) = (ssh::quote(line), ssh::quote(key));
    format!(
        "umask 077\n\
         cd \"$HOME\" && mkdir -p .ssh || return {NOT_WRITTEN}\n\
         f=.ssh/authorized_keys\n\
         if ! grep -qF {key} \"$f\" 2>/dev/null; then\n\
         if [ -s \"$f\" ] && [ -n \"$(tail -c 1 \"$f\")\" ]; then echo >>\"$f\" || return {NOT_WRITTEN}; fi\n\
         printf '%s\\n' {line} >>\"$f\" || return {NOT_WRITTEN}\n\
         fi\n\
         chmod go-w .ssh \"$f\" 2>/dev/null\n\
         if command -v restorecon >/dev/null 2>&1; then restorecon -F .ssh \"$f\" >/dev/null 2>&1; fi\n\
         echo {ADDED}\n\
         return 0"
    )
}

/// What the person can run there to let Mirk in without a password.
pub fn command_by_hand(host: &str) -> Option<String> {
    let line = ssh::own_key_line(host)?;
    Some(format!(
        "mkdir -p ~/.ssh && printf '\\n%s\\n' {} >> ~/.ssh/authorized_keys && chmod 700 ~/.ssh && \
         chmod 600 ~/.ssh/authorized_keys",
        ssh::quote(&line)
    ))
}

async fn blocking<T: Send + 'static>(
    does: impl FnOnce() -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    let done = tokio::task::spawn_blocking(does).await;
    done.map_err(|err| AgentError::Failed(err.to_string()))?
}

/// A question that was answered, without the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Secret {
    kind: Asks,
    text: String,
    from: Option<String>,
}

/// How one connection that may ask came to its end.
struct Ended {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// The secrets that ssh asked for.
    asked: Vec<Secret>,
    is_in: bool,
}

/// Signs in to `host` with the answers of the person. Where ssh wanted a secret, Mirk's key is left
/// there. Afterwards ssh gets in without a question. Dropping the future ends it at once.
pub async fn sign_in(host: &str, questions: mpsc::Sender<Question>) -> Result<(), Failed> {
    let name = host.to_string();
    let had_key = ssh::own_key_line(host).is_some();
    let line = blocking(move || ssh::make_own_key(&name)).await?;
    let key = line.split(' ').nth(2).unwrap_or_default();
    let script = ssh::whole_script(&add_key_script(&line, key));
    let connect = |with: Keys| {
        let cmd = ssh::asking_command(host, "exec sh -s", with);
        let (script, questions) = (&script, &questions);
        async move { ask(host, cmd?, script, questions).await }
    };
    if had_key {
        // It may be there already, also because the person has added it. Then only the computer itself
        // may be new.
        let ended = connect(Keys::Own).await?;
        if ended.is_in {
            return finish(host, ended, true).await;
        }
        let failed = failed_as(host, &ended.stderr, !ended.asked.is_empty());
        if failed.kind != FailedAs::Refused {
            // That says nothing about the key.
            return Err(failed);
        }
        ssh::set_own_key_good(host, false)?;
    }
    let mut ended = connect(Keys::All).await?;
    if ended.asked.is_empty() && ended.stderr.contains("Too many authentication failures") {
        // An agent with many keys uses up all attempts before the password has its turn.
        ended = connect(Keys::None).await?;
    }
    finish(host, ended, false).await
}

/// Looks at how the connection went, and makes sure that Mirk gets in by itself from now on.
async fn finish(host: &str, ended: Ended, with_own_key: bool) -> Result<(), Failed> {
    match ended.code {
        Some(ssh::SSH_FAILED) => {
            return Err(failed_as(host, &ended.stderr, !ended.asked.is_empty()))
        }
        // Without a secret ssh gets in by itself. The key that opened is the one of the settings, or
        // Mirk's own.
        _ if ended.is_in && ended.asked.is_empty() => {
            ssh::try_again(host);
            return Ok(ssh::set_own_key_good(host, with_own_key)?);
        }
        Some(0) if ended.stdout.lines().any(|line| line == ADDED) => {}
        Some(NOT_WRITTEN) => {
            return Err(Failed::other(format!(
                "You are signed in to {host}, but Mirk cannot write ~/.ssh/authorized_keys there."
            )))
        }
        _ if is_expired(&(ended.stdout + &ended.stderr)) => {
            return Err(Failed::other(format!(
                "The password on {host} has expired. Sign in once in a terminal and change it."
            )))
        }
        _ => {
            return Err(Failed::other(format!(
                "{host} answers, but Mirk can only work with Linux and macOS there."
            )))
        }
    }
    let name = host.to_string();
    let Err(why) = blocking(move || ssh::prove_own_key(&name)).await else {
        return Ok(());
    };
    if !matches!(why, AgentError::SignIn(_)) || ssh::is_on_the_way(&why) {
        return Err(why.into());
    }
    Err(Failed::new(
        FailedAs::Refused,
        format!(
            "The password was right, but {host} does not let anybody in with a key alone. Mirk \
             needs that for its work: allow PubkeyAuthentication in the ssh settings there."
        ),
    ))
}

/// Runs ssh and passes its questions on. Where it asked for a secret, the shell there gets `script`.
async fn ask(
    host: &str,
    mut cmd: tokio::process::Command,
    script: &str,
    questions: &mpsc::Sender<Question>,
) -> Result<Ended, Failed> {
    let failed = |err: std::io::Error| Failed::other(format!("Mirk cannot start ssh: {err}"));
    let too_late = || Failed::other(format!("{host} did not answer in time."));
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(failed)?;
    let port = listener.local_addr().map_err(failed)?.port();
    let secret = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    cmd.env(HELPER_VARIABLE, format!("{port}:{secret}"))
        .env("SSH_ASKPASS", helper()?)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if std::env::var_os("DISPLAY").is_none() {
        // Without one, older versions do not ask through a helper.
        cmd.env("DISPLAY", ":0");
    }
    sdk_bin::apply_no_window_tokio(&mut cmd);
    let mut child = cmd.spawn().map_err(failed)?;
    let mut guard = sdk_bin::ProcessTreeGuard::new(child.id());
    let mut input = child.stdin.take();
    if let Some(input) = &mut input {
        // The shell there reads it as soon as ssh is in. An ssh that has ended already says why.
        // What the shell prints at its start may have no line break at its end.
        let hello = format!("echo; echo {SIGNED_IN}\n");
        let _ = input.write_all(hello.as_bytes()).await;
    }
    let mut output = child
        .stdout
        .take()
        .map(|out| BufReader::new(out).split(b'\n'));
    let (says, mut said) = mpsc::channel(1);
    let stderr = tokio::spawn(read_all(child.stderr.take(), says));

    // Since when nothing followed on what was said there after the last answer.
    let mut silent: Option<Instant> = None;
    let mut asked: Vec<Secret> = Vec::new();
    let mut stdout = String::new();
    let mut is_in = false;
    let status = loop {
        tokio::select! {
            line = next_line(&mut output) => match line {
                Some(line) if line == SIGNED_IN => {
                    is_in = true;
                    silent = None;
                    // Without the script the shell there comes to its end.
                    match input.take() {
                        Some(mut input) if !asked.is_empty() => {
                            let _ = input.write_all(script.as_bytes()).await;
                        }
                        // The shell came after the silence.
                        None => return Err(too_late()),
                        _ => {}
                    }
                }
                Some(line) if stdout.len() < LONGEST_OUTPUT => {
                    stdout.push_str(&line);
                    stdout.push('\n');
                }
                Some(_) => {}
                None => {
                    output = None;
                    // Nothing listens there any more.
                    input = None;
                }
            },
            Some(()) = said.recv() => silent = Some(Instant::now()),
            status = child.wait(), if output.is_none() => break status.map_err(failed)?,
            helper = listener.accept() => {
                if let Ok((helper, _)) = helper {
                    answer(host, helper, &secret, questions, &mut asked).await?;
                    // What was said before this answer does not count.
                    while said.try_recv().is_ok() {}
                    silent = None;
                }
            }
            () = wait_for_silence(silent), if input.is_some() && !asked.is_empty() => {
                input = None;
                silent = None;
            }
            () = tokio::time::sleep(STEP_LIMIT) => return Err(too_late()),
        }
    };
    guard.disarm();
    Ok(Ended {
        code: status.code(),
        stdout,
        stderr: stderr.await.unwrap_or_default(),
        asked,
        is_in,
    })
}

fn is_expired(output: &str) -> bool {
    let output = output.to_lowercase();
    output.contains("password change required") || output.contains("password has expired")
}

/// Waits for ever when there is no more output.
async fn next_line<R: tokio::io::AsyncBufRead + Unpin>(
    output: &mut Option<tokio::io::Split<R>>,
) -> Option<String> {
    match output {
        Some(lines) => {
            let line = lines.next_segment().await.ok().flatten()?;
            Some(String::from_utf8_lossy(&line).trim_end().to_string())
        }
        None => std::future::pending().await,
    }
}

async fn wait_for_silence(since: Option<Instant>) {
    match since {
        Some(since) => tokio::time::sleep_until((since + SILENCE).into()).await,
        None => std::future::pending().await,
    }
}

/// Everything until the end. `says` hears of each part.
async fn read_all(
    from: Option<impl tokio::io::AsyncRead + Unpin>,
    says: mpsc::Sender<()>,
) -> String {
    let mut text = Vec::new();
    if let Some(from) = from {
        let mut from = from.take(256 * 1024);
        while from.read_buf(&mut text).await.is_ok_and(|read| read > 0) {
            let _ = says.try_send(());
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// One question of ssh. An error ends the sign-in.
async fn answer(
    host: &str,
    helper: TcpStream,
    secret: &str,
    questions: &mpsc::Sender<Question>,
    asked: &mut Vec<Secret>,
) -> Result<(), Failed> {
    let mut helper = BufReader::new(helper);
    let mut line = String::new();
    let read = (&mut helper)
        .take(LONGEST_MESSAGE)
        .read_line(&mut line)
        .await;
    let request = read
        .ok()
        .and_then(|_| serde_json::from_str::<Asked>(&line).ok());
    let Some(request) = request.filter(|request| request.secret == secret) else {
        // Another program of this computer.
        return Ok(());
    };
    if request.hint == "none" {
        // Only a message, such as "touch your key". ssh does not wait for an answer.
        return Ok(());
    }
    let kind = kind_of(&request.prompt);
    let text = plain(&request.prompt);
    let from = asker(&text);
    let secret = Secret {
        kind,
        text: text.clone(),
        from: from.clone(),
    };
    // A server can ask for the password in two ways, one after the other.
    let is_same = |before: &Secret| {
        *before == secret || (kind == Asks::Password && before.kind == kind && before.from == from)
    };
    let before = asked.iter().filter(|before| is_same(before)).count();
    let again = if before == 0 || secret.from.is_some() {
        before > 0
    } else {
        // Every computer on the way has an ssh of its own, which asks for the same key once more.
        let name = host.to_string();
        let others = blocking(move || Ok(ssh::computers_on_the_way(&name))).await?;
        before > others
    };
    if kind != Asks::Trust {
        asked.push(secret);
    }
    let (reply, answer) = oneshot::channel();
    let question = Question {
        kind,
        fingerprint: fingerprint_in(&text),
        text,
        from,
        again,
        reply,
    };
    let begin = Instant::now();
    let gone = || Failed::other("The sign-in was ended.");
    questions.send(question).await.map_err(|_| gone())?;
    let answer = tokio::time::timeout(PATIENCE, answer).await;
    let Ok(answer) = answer else {
        let minutes = begin.elapsed().as_secs() / 60;
        return Err(Failed::other(format!(
            "Nobody answered for {minutes} minutes, so Mirk ended the sign-in. Try it again."
        )));
    };
    let answer = Answered {
        // A line break would answer the next question as well.
        answer: answer.map_err(|_| gone())?.replace(['\r', '\n'], ""),
    };
    let mut line = serde_json::to_string(&answer).unwrap_or_default();
    line.push('\n');
    let _ = helper.get_mut().write_all(line.as_bytes()).await;
    let _ = helper.get_mut().shutdown().await;
    Ok(())
}

/// Takes the old key of a computer off ssh's list, because the person says that the new one is right.
/// ssh-keygen leaves the list as it was next to it, with the ending `.old`.
pub fn forget(known: &KnownKey) -> Result<(), AgentError> {
    let file = known.file.to_string_lossy();
    ssh::keygen(&["-R", &known.name, "-f", &file])
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNKNOWN: &str = "The authenticity of host 'devbox (10.0.0.5)' can't be established.\n\
        ED25519 key fingerprint is SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU.\n\
        This key is not known by any other names.\n\
        Are you sure you want to continue connecting (yes/no/[fingerprint])? ";

    #[test]
    fn a_key_with_a_long_name_is_found_although_ssh_cuts_it() {
        let folder = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let key = folder.join("k".repeat(100));
        std::fs::write(&key, "").unwrap();
        let cut = &key.to_str().unwrap()[..folder.to_str().unwrap().len() + 40];
        let ask = |key: &str| kind_of(&format!("Enter passphrase for key '{key}': "));
        assert_eq!(ask(key.to_str().unwrap()), Asks::Passphrase);
        let is_cut_by_ssh = cut.len() >= 100;
        assert_eq!(ask(cut) == Asks::Passphrase, is_cut_by_ssh, "{cut}");
        assert_eq!(ask(&cut.replace("kkk", "nnn")), Asks::Other);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_questions_of_ssh_are_told_apart() {
        for (prompt, kind) in [
            (UNKNOWN, Asks::Trust),
            ("Please type 'yes', 'no' or the fingerprint: ", Asks::Trust),
            ("root@10.0.0.5's password: ", Asks::Password),
            ("(root@10.0.0.5) Password: ", Asks::Password),
            ("Password:", Asks::Password),
            (
                "Enter passphrase for key '/no/such/key/id_ed25519': ",
                Asks::Other,
            ),
            (
                "(me@devbox) Enter passphrase for key '/home/me/.ssh/id_ed25519': ",
                Asks::Other,
            ),
            ("(me@devbox) New password: ", Asks::Other),
            ("(me@devbox) Current password: ", Asks::Other),
            ("Password & verification code: ", Asks::Other),
            ("(me@devbox) Verification code: ", Asks::Other),
            ("(me@devbox) One-time password (OATH): ", Asks::Other),
        ] {
            assert_eq!(kind_of(prompt), kind, "{prompt}");
        }
        assert_eq!(
            fingerprint_in(UNKNOWN).unwrap(),
            "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
        );
        assert_eq!(fingerprint_in("SHA256:short."), None);
        for (prompt, from) in [
            (UNKNOWN, Some("devbox (10.0.0.5)")),
            (
                "The authenticity of host '10.0.0.5 (10.0.0.5)' can't be established.",
                Some("10.0.0.5"),
            ),
            ("root@10.0.0.5's password: ", Some("root@10.0.0.5")),
            ("(root@10.0.0.5) New password: ", Some("root@10.0.0.5")),
            ("Password: ", None),
            ("(old) code", None),
        ] {
            assert_eq!(asker(prompt).as_deref(), from, "{prompt}");
        }
        assert_eq!(plain("a\x1b[31mb\u{7}\r\nc \n"), "ab\nc");
    }

    #[test]
    fn a_failed_sign_in_is_said_in_plain_words() {
        let keys_only = failed_as("devbox", "me@devbox: Permission denied (publickey).", false);
        assert_eq!(keys_only.kind, FailedAs::Refused);
        assert!(keys_only.message.contains("only keys"));
        let wrong = "me@devbox: Permission denied (publickey,password).";
        assert!(failed_as("devbox", wrong, true)
            .message
            .contains("did not accept"));
        let closed = failed_as("devbox", "Connection closed by 10.0.0.5 port 22", true);
        assert!(closed.message.contains("Try it again"));
        let away = failed_as("devbox", "ssh: connect to host devbox: timed out", false);
        assert!(away.message.contains("does not answer"), "{away:?}");
    }

    #[test]
    fn the_entry_of_a_changed_key_is_found() {
        let file = std::env::temp_dir().join(format!("mirk-known-{}", uuid::Uuid::new_v4()));
        std::fs::write(&file, "x").unwrap();
        let place = file.to_str().unwrap().replace('\\', "\\\\");
        let said = format!(
            "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n@@@@\n\
             The fingerprint for the ED25519 key sent by the remote host is\n\
             SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU.\n\
             Add correct host key in {place} to get rid of this message.\n\
             Offending ED25519 key in {place}:5\n\
             Host key for [10.0.0.5]:2222 has changed and you have requested strict checking.\n\
             Host key verification failed.\n"
        );
        let failed = failed_as("devbox", &said, false);
        assert_eq!(failed.kind, FailedAs::Changed);
        assert!(failed.fingerprint.unwrap().ends_with("hSuFU"));
        let known = failed.known.unwrap();
        assert_eq!(
            (known.name.as_str(), &known.file),
            ("[10.0.0.5]:2222", &file)
        );
        std::fs::remove_file(&file).unwrap();
        assert_eq!(known_key_in(&said), None, "there is no such file");
    }
}
