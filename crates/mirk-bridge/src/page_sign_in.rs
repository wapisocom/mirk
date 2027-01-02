//! Signs in to a tool on the page of Mirk, for a computer without a screen such as a server.
//!
//! The tool does all of it: it prints an address, and the person opens that wherever they are. Claude
//! and Antigravity then show a code there that belongs here. Codex prints one that belongs there.

use crate::agents::{self, child::AgentChild, AgentKind};
use crate::auth_detect;
use crate::provider_setup::{extract_login_url, strip_ansi, CancelHandle};
use crate::providers::ProviderId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// As long as a code of Codex is good for.
pub const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// A tool on a slow computer needs a while for its first words.
const FIRST_WORDS: Duration = Duration::from_secs(60);
/// The tool asks its maker whether the code is right.
const CHECK: Duration = Duration::from_secs(60);
/// Whoever ends sooner without an answer has a problem of its own.
const SOON: Duration = Duration::from_secs(60);
const MAX_OUTPUT: usize = 64 * 1024;
/// The answer can be a whole address.
const MAX_ANSWER: usize = 4096;

const NOT_ACCEPTED: &str = "That code was not accepted. Open the page again and copy the new one.";
const TOO_OLD: &str = "The code was too old. This is a new one.";
const TOO_LONG: &str = "The sign-in took too long. Press Connect to start again.";

/// What the person has to do now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageSignIn {
    /// To be opened in a browser. `None` while there is nothing to do.
    pub url: Option<String>,
    /// Belongs there.
    pub code: Option<String>,
    /// Another one is shown there, and belongs here.
    pub asks: bool,
    /// The answer is being looked at.
    pub checks: bool,
    /// Why it began again, or why it is over.
    pub trouble: Option<String>,
    /// It is over, and this is whether the tool is signed in.
    pub ended: Option<bool>,
}

impl PageSignIn {
    pub fn words(&self) -> String {
        match (&self.url, &self.code) {
            (Some(_), Some(code)) => {
                format!("Open the sign-in page and enter this code there: {code}")
            }
            (Some(_), None) => "Open the sign-in page, then paste the code that it shows.".into(),
            _ if self.checks => "Checking the code…".into(),
            _ => "Starting the sign-in…".into(),
        }
    }
}

struct Running {
    news: watch::Receiver<PageSignIn>,
    answers: mpsc::Sender<String>,
}

static RUNNING: Mutex<Option<HashMap<ProviderId, Running>>> = Mutex::new(None);

fn running() -> MutexGuard<'static, Option<HashMap<ProviderId, Running>>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sign-in that runs, if there is one.
pub fn page_sign_in(provider: ProviderId) -> Option<watch::Receiver<PageSignIn>> {
    let news = running().as_ref()?.get(&provider)?.news.clone();
    let goes_on = news.borrow().ended.is_none();
    goes_on.then_some(news)
}

/// Hands over the code that the person brings. An error says what is wrong with it.
pub fn answer_page_sign_in(provider: ProviderId, text: &str) -> Result<(), &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Paste the code first.");
    }
    // It must stay one line of the tool's input.
    if text.len() > MAX_ANSWER || text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("This does not look like the code. Copy only the code, and paste it again.");
    }
    let running = running();
    let sign_in = running.as_ref().and_then(|all| all.get(&provider));
    let sign_in = sign_in.filter(|one| one.news.borrow().asks);
    let sent = sign_in.is_some_and(|one| one.answers.try_send(text.to_string()).is_ok());
    sent.then_some(())
        .ok_or("This sign-in waits for no code. Press Connect to start again.")
}

struct Way {
    kind: AgentKind,
    args: &'static [&'static str],
    asks: bool,
}

/// How the tool signs in without a browser of its own.
fn way(provider: ProviderId) -> Option<Way> {
    let (kind, args, asks): (_, &[&str], _) = match provider {
        ProviderId::ClaudeCode => (AgentKind::Claude, &["auth", "login"], true),
        ProviderId::OpenAiCodex => (AgentKind::Codex, &["login", "--device-auth"], false),
        ProviderId::Antigravity => (AgentKind::Antigravity, &["login", "--no-browser"], true),
        _ => return None,
    };
    Some(Way { kind, args, asks })
}

/// Starts it, and waits until there is something to do. `None` if that never comes.
pub(crate) async fn start(
    provider: ProviderId,
    program: PathBuf,
    cancel: CancelHandle,
) -> Option<PageSignIn> {
    let way = way(provider)?;
    let (tell, mut news) = watch::channel(PageSignIn::default());
    let (answers, answered) = mpsc::channel(1);
    let (own, answers) = (news.clone(), answers);
    let sign_in = Running { news: own, answers };
    running().get_or_insert_default().insert(provider, sign_in);
    tokio::spawn(sign_in_with(way, program, cancel, tell, answered, PATIENCE));
    let is_ready = |now: &PageSignIn| now.url.is_some() || now.ended.is_some();
    let first = tokio::time::timeout(FIRST_WORDS * 2, news.wait_for(is_ready)).await;
    let first = first.ok()?.ok()?.clone();
    Some(first)
}

async fn sign_in_with(
    way: Way,
    program: PathBuf,
    cancel: CancelHandle,
    tell: watch::Sender<PageSignIn>,
    mut answers: mpsc::Receiver<String>,
    patience: Duration,
) {
    let cancelled = async {
        while !cancel.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    // Giving it up ends the program.
    let ended = tokio::select! {
        ended = until_it_ends(&way, &program, &tell, &mut answers) => ended,
        () = cancelled => Err("Cancelled.".into()),
        () = tokio::time::sleep(patience) => Err(TOO_LONG.into()),
    };
    if ended.is_ok() {
        auth_detect::invalidate_auth_cache();
        // Those that run keep the old sign-in, and would answer the next message with it.
        agents::restart(way.kind, &program).await;
    }
    tell.send_replace(PageSignIn {
        ended: Some(ended.is_ok()),
        trouble: ended.err(),
        ..PageSignIn::default()
    });
}

/// A code is good for one try, so each try begins with a new address.
async fn until_it_ends(
    way: &Way,
    program: &Path,
    tell: &watch::Sender<PageSignIn>,
    answers: &mut mpsc::Receiver<String>,
) -> Result<(), String> {
    loop {
        let why = match once(way, program, tell, answers).await {
            End::SignedIn => return Ok(()),
            End::Again(why) => why,
            End::Broken(why) => return Err(why),
        };
        tell.send_replace(PageSignIn {
            trouble: Some(why.to_string()),
            ..PageSignIn::default()
        });
    }
}

enum End {
    SignedIn,
    Again(&'static str),
    Broken(String),
}

async fn once(
    way: &Way,
    program: &Path,
    tell: &watch::Sender<PageSignIn>,
    answers: &mut mpsc::Receiver<String>,
) -> End {
    let mut child = match AgentChild::spawn(way.kind, program, way.args, None).await {
        Ok(child) => child,
        Err(error) => return End::Broken(error.to_string()),
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.take_stdin(), child.take_stdout()) else {
        return End::Broken("The tool has no input or output.".into());
    };
    let (mut text, mut chunk) = (Vec::new(), [0; 4096]);
    let (mut is_talking, mut shown, mut answered) = (true, None::<Instant>, false);
    let mut until = Instant::now() + FIRST_WORDS;
    loop {
        tokio::select! {
            read = stdout.read(&mut chunk), if is_talking => {
                let length = read.unwrap_or(0);
                is_talking = length > 0 && text.len() < MAX_OUTPUT;
                text.extend_from_slice(&chunk[..length]);
                if shown.is_some() {
                    continue;
                }
                if let Some((url, code)) = found(&text, way.asks) {
                    shown = Some(Instant::now());
                    until = Instant::now() + PATIENCE;
                    // One for the address from before.
                    while answers.try_recv().is_ok() {}
                    tell.send_modify(|now| {
                        now.url = Some(url);
                        now.code = code;
                        now.asks = way.asks;
                    });
                }
            }
            Some(answer) = answers.recv(), if shown.is_some() && !answered => {
                answered = true;
                until = Instant::now() + CHECK;
                tell.send_replace(PageSignIn { checks: true, ..PageSignIn::default() });
                // If it is gone, its end tells the rest.
                let _ = stdin.write_all(format!("{answer}\n").as_bytes()).await;
                let _ = stdin.flush().await;
            }
            status = child.wait() => {
                let status = status.ok();
                return match shown {
                    _ if status.is_some_and(|status| status.success()) => End::SignedIn,
                    Some(_) if answered => End::Again(NOT_ACCEPTED),
                    Some(since) if since.elapsed() > SOON => End::Again(TOO_OLD),
                    _ => {
                        // Its last words can come a moment after its end.
                        let errors = child.errors();
                        for _ in 0..25 {
                            if !errors.text().is_empty() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        End::Broken(errors.ended_message(way.kind, status))
                    }
                };
            }
            () = tokio::time::sleep_until(until) => {
                return match shown {
                    Some(_) if answered => End::Again("There was no answer to the code. Please try once more."),
                    Some(_) => End::Again(TOO_OLD),
                    None => End::Broken(format!("{} did not say how to sign in.", way.kind.name())),
                };
            }
        }
    }
}

/// The address, and the code that belongs there. Only from whole lines: more may still come.
fn found(text: &[u8], asks: bool) -> Option<(String, Option<String>)> {
    let end = text.iter().rposition(|&byte| byte == b'\n')?;
    let text = strip_ansi(&String::from_utf8_lossy(&text[..end]));
    let url = extract_login_url(&text)?;
    if asks {
        return Some((url, None));
    }
    // It stands alone in its line. Other words can look like one.
    let code = text.lines().map(str::trim).find(|line| is_code(line))?;
    Some((url, Some(code.to_string())))
}

/// Like `0EZX-BG50Y`.
fn is_code(word: &str) -> bool {
    let is_part = |part: &str| {
        let is_right = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
        (3..=8).contains(&part.len()) && part.chars().all(is_right)
    };
    let parts = word.split_once('-');
    parts.is_some_and(|(first, second)| is_part(first) && is_part(second))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::fake_agent::FakeAgent;
    use serde_json::{json, Value};

    const ADDRESS: &str = "https://example.org/sign-in?x=1";

    struct Trial {
        news: watch::Receiver<PageSignIn>,
        answers: mpsc::Sender<String>,
        cancel: CancelHandle,
    }

    fn begin(provider: ProviderId, fake: &FakeAgent, patience: Duration) -> Trial {
        let (tell, news) = watch::channel(PageSignIn::default());
        let (answers, answered) = mpsc::channel(1);
        let cancel = CancelHandle::new();
        tokio::spawn(sign_in_with(
            way(provider).unwrap(),
            fake.program(),
            cancel.clone(),
            tell,
            answered,
            patience,
        ));
        Trial {
            news,
            answers,
            cancel,
        }
    }

    impl Trial {
        async fn until(&mut self, is_right: impl Fn(&PageSignIn) -> bool) -> PageSignIn {
            let found = tokio::time::timeout(Duration::from_secs(60), async {
                self.news
                    .wait_for(|now| is_right(now))
                    .await
                    .unwrap()
                    .clone()
            });
            found.await.expect("it never came to that")
        }
    }

    /// A tool that takes one line and then ends like this.
    fn asks(args: &[&str], code: i32) -> Vec<Value> {
        vec![
            json!({"args": args, "once": true}),
            json!({"raw": format!("Open this:\n\n  {ADDRESS}\n")}),
            json!({"read_line": true}),
            json!({"exit": code}),
        ]
    }

    #[tokio::test]
    async fn a_wrong_code_gets_a_new_address_and_the_right_one_signs_in() {
        for (provider, args) in [
            (ProviderId::ClaudeCode, ["auth", "login"]),
            (ProviderId::Antigravity, ["login", "--no-browser"]),
        ] {
            let steps = [asks(&args, 1), asks(&args, 0)].concat();
            let fake = FakeAgent::new(&steps);
            let mut trial = begin(provider, &fake, PATIENCE);
            let first = trial.until(|now| now.url.is_some()).await;
            assert_eq!(first.url.as_deref(), Some(ADDRESS));
            assert!(first.asks && first.code.is_none() && first.trouble.is_none());
            trial.answers.send("wrong".into()).await.unwrap();
            let second = trial.until(|now| now.trouble.is_some() && now.asks).await;
            assert_eq!(second.trouble.as_deref(), Some(NOT_ACCEPTED));
            trial.answers.send("right".into()).await.unwrap();
            let end = trial.until(|now| now.ended.is_some()).await;
            assert_eq!((end.ended, end.trouble), (Some(true), None));
            assert_eq!(fake.texts(), ["wrong", "right"]);
            let keys = fake.starts().into_iter().flat_map(|start| start.api_keys);
            assert_eq!(keys.count(), 0);
        }
    }

    #[tokio::test]
    async fn codex_gives_the_code_itself() {
        let fake = FakeAgent::new(&[
            json!({"args": ["login", "--device-auth"]}),
            json!({"raw": format!("1. Open this link\n   \u{1b}[94m{ADDRESS}\u{1b}[0m")}),
            json!({"wait_ms": 200}),
            json!({"raw": "2. Enter this ONE-TIME code\n   \u{1b}[94m0EZX-BG50Y\u{1b}[0m"}),
            json!({"wait_ms": 300}),
            json!({"exit": 0}),
        ]);
        let mut trial = begin(ProviderId::OpenAiCodex, &fake, PATIENCE);
        let now = trial.until(|now| now.url.is_some()).await;
        assert_eq!(now.url.as_deref(), Some(ADDRESS));
        assert_eq!(now.code.as_deref(), Some("0EZX-BG50Y"));
        assert!(!now.asks);
        assert_eq!(
            trial.until(|now| now.ended.is_some()).await.ended,
            Some(true)
        );
    }

    #[tokio::test]
    async fn what_goes_wrong_is_said() {
        let broken = FakeAgent::new(&[
            json!({"stderr": "no room on the disk"}),
            json!({"wait_ms": 200}),
            json!({"exit": 1}),
        ]);
        let mut trial = begin(ProviderId::ClaudeCode, &broken, PATIENCE);
        let end = trial.until(|now| now.ended.is_some()).await;
        assert_eq!(end.ended, Some(false));
        assert!(end.trouble.unwrap().contains("no room on the disk"));

        let waits = [asks(&["auth"], 0), asks(&["auth"], 0)].concat();
        let fake = FakeAgent::new(&waits);
        let mut trial = begin(ProviderId::ClaudeCode, &fake, Duration::from_secs(3));
        let end = trial.until(|now| now.ended.is_some()).await;
        assert_eq!(end.trouble.as_deref(), Some(TOO_LONG));
        let mut trial = begin(ProviderId::ClaudeCode, &fake, PATIENCE);
        trial.until(|now| now.url.is_some()).await;
        trial.cancel.cancel();
        let end = trial.until(|now| now.ended.is_some()).await;
        assert_eq!(end.ended, Some(false));
    }

    #[test]
    fn only_a_code_is_handed_over_and_only_when_one_is_asked_for() {
        let provider = ProviderId::ClaudeCode;
        for text in [
            "",
            "  ",
            "two words",
            "a\nb",
            "a\u{1b}[1m",
            &"x".repeat(5000),
        ] {
            assert!(answer_page_sign_in(provider, text).is_err(), "{text:?}");
        }
        assert!(answer_page_sign_in(ProviderId::OllamaLocal, "abc#def").is_err());
        let (tell, news) = watch::channel(PageSignIn::default());
        let (answers, mut answered) = mpsc::channel(1);
        let sign_in = Running { news, answers };
        running().get_or_insert_default().insert(provider, sign_in);
        assert!(answer_page_sign_in(provider, "abc#def").is_err());
        tell.send_modify(|now| now.asks = true);
        assert!(page_sign_in(provider).is_some());
        answer_page_sign_in(provider, " abc#def\n").unwrap();
        assert_eq!(answered.try_recv().unwrap(), "abc#def");
        tell.send_modify(|now| now.ended = Some(true));
        assert!(page_sign_in(provider).is_none());
        running().take();
    }

    #[test]
    fn an_address_counts_only_when_it_is_complete() {
        let seen = |text: &str, asks| found(text.as_bytes(), asks);
        assert_eq!(seen("Open https://example.org/a", true), None);
        assert_eq!(seen("Open\nhttps://example.org/a", true), None);
        let whole = "Open\nhttps://example.org/a\nPaste it > ";
        assert_eq!(
            seen(whole, true),
            Some(("https://example.org/a".into(), None))
        );
        assert_eq!(seen(whole, false), None, "the code is not there yet");
        for (word, is_right) in [
            ("0EZX-BG50Y", true),
            ("ABCD-EFGH", true),
            ("one-time", false),
            ("AB-CD", false),
            ("ABCDEFGH", false),
            ("ABCD-EFGH-IJKL", false),
        ] {
            assert_eq!(is_code(word), is_right, "{word}");
        }
    }
}
