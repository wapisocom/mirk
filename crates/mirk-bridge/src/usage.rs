//! What is left of the usage limits, as the tools tell it themselves. Mirk reads no sign-in of a tool
//! for this and asks no provider in its name.
//!
//! * Claude Code: `rate_limit_event` in its own chats, kept until the window is over.
//! * OpenAI Codex: its app-server when it is asked, else the newest
//!   `~/.codex/sessions/**/rollout-*.jsonl`, `token_count.rate_limits`.
//! * Antigravity and Gemini CLI: Mirk cannot read them. A limit is known once a message was refused.
//! * Morse: the balance, with the key that the person gave to Mirk.
//! * Ollama: local, no limit.

use crate::agents::{child, AgentKind};
use crate::auth_detect::{self, AuthEnv, ANTIGRAVITY_TOO_OLD};
use crate::providers::{ProviderId, ProviderModelSpec, ProviderProbeReport};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageWindow {
    /// Stable key, e.g. `five_hour`, `seven_day`, `seven_day_opus`.
    pub key: String,
    /// Human label, e.g. `5h`, `Weekly`.
    pub label: String,
    pub used_percent: f64,
    /// Unix seconds when this window resets.
    pub resets_at: Option<i64>,
    /// If set, the window only applies to models whose id/name contains this (lowercase) text.
    pub scope: Option<String>,
}

impl UsageWindow {
    /// What is used of the next window, e.g. in a terminal, nobody has told.
    fn lasts(&self, now: i64) -> bool {
        self.resets_at.is_none_or(|end| end > now)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub provider_id: ProviderId,
    pub windows: Vec<UsageWindow>,
    /// Live credit balance in USD when reported by a prepaid API key (`GET /v1/key` on Morse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    pub source: String,
    pub unlimited: bool,
    pub note: Option<String>,
    /// When the tool told it.
    pub fetched_at: i64,
}

impl ProviderUsage {
    fn empty(provider_id: ProviderId, source: &str) -> Self {
        Self {
            provider_id,
            windows: Vec::new(),
            balance_usd: None,
            source: source.to_string(),
            unlimited: false,
            note: None,
            fetched_at: Utc::now().timestamp(),
        }
    }
}

/// A model refused a message because of a limit.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    /// Until then Mirk leaves the model out.
    pub until: i64,
    /// When the limit ends, if the tool said so.
    pub told: Option<i64>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelLimitStatus {
    pub slug: String,
    pub exhausted: bool,
    pub remaining_pct: Option<f64>,
    pub resets_at: Option<i64>,
    pub reason: Option<String>,
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_iso_to_unix(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc).timestamp())
}

fn http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .ok()
}

/* ------------------------------ Claude ------------------------------ */

/// Key, label and scope of the windows that Claude Code knows.
const CLAUDE_WINDOWS: [(&str, &str, Option<&str>); 5] = [
    ("five_hour", "5h", None),
    ("seven_day", "Weekly", None),
    ("seven_day_opus", "Weekly · Opus", Some("opus")),
    ("seven_day_sonnet", "Weekly · Sonnet", Some("sonnet")),
    (
        "seven_day_overage_included",
        "Weekly · Fable",
        Some("fable"),
    ),
];

/// Shown for a window that is full although the tool has not refused, or not lately: Mirk leaves out
/// what is used up, and then nobody would ask the tool again.
const ALMOST_FULL: f64 = 99.0;
/// A refusal can end before its window does, with another plan or usage credits. So after this time, in
/// seconds, a message may find out.
pub const REFUSAL_HOLDS: i64 = 3600;

/// Usage credits pay for what goes past a full window, so that is no refusal.
fn is_refused(info: &Value) -> bool {
    info["status"] == "rejected" && info["isUsingOverage"] != true
}

/// The windows in a `rate_limit_info`: all of them in `unifiedWindows`, or from an older Claude Code
/// only the one that is closest to its end. Without a subscription there are none.
fn claude_windows(info: &Value) -> Vec<UsageWindow> {
    let window = |(key, label, scope): &(&str, &str, Option<&str>)| {
        let is_closest = info["rateLimitType"] == *key;
        let own = &info["unifiedWindows"][*key];
        let told = if own.is_object() { own } else { info };
        if !own.is_object() && !is_closest {
            return None;
        }
        let used_percent = if is_refused(info) && (is_closest || own["status"] == "rejected") {
            100.0
        } else {
            (told["utilization"].as_f64()? * 100.0).clamp(0.0, ALMOST_FULL)
        };
        Some(UsageWindow {
            key: (*key).to_string(),
            label: (*label).to_string(),
            used_percent,
            resets_at: Some(told["resetsAt"].as_i64()?),
            scope: scope.map(str::to_string),
        })
    };
    CLAUDE_WINDOWS.iter().filter_map(window).collect()
}

#[derive(Serialize, Deserialize)]
struct ToldWindow {
    window: UsageWindow,
    told_at: i64,
}

/// What Claude Code said last about the account that is signed in on this computer.
#[derive(Default, Serialize, Deserialize)]
struct ClaudeLimits {
    /// Whose limits these are: [`auth_detect::claude_account`].
    account: Option<u64>,
    windows: Vec<ToldWindow>,
    /// Where it stays for the next start, if anywhere.
    #[serde(skip)]
    file: Option<PathBuf>,
}

static CLAUDE_LIMITS: LazyLock<Mutex<ClaudeLimits>> = LazyLock::new(Mutex::default);

fn claude_limits() -> MutexGuard<'static, ClaudeLimits> {
    CLAUDE_LIMITS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ClaudeLimits {
    /// The person can sign in with another account outside Mirk. `None` says nothing: Claude Code writes the
    /// file with the account often, and for a moment it cannot be read.
    fn belong_to(&mut self, account: Option<u64>) {
        if account.is_some() && self.account != account {
            self.account = account;
            self.windows.clear();
            self.save();
        }
    }

    fn note(&mut self, info: &Value, now: i64) {
        if !is_refused(info) {
            // It answers, so no limit for all models is used up, and not the one it names.
            let named = &info["rateLimitType"];
            self.ask_again(|window| window.scope.is_none() || *named == *window.key);
        }
        let news = claude_windows(info);
        self.windows
            .retain(|old| news.iter().all(|new| new.key != old.window.key));
        self.windows
            .extend(news.into_iter().map(|window| ToldWindow {
                window,
                told_at: now,
            }));
        let place = |told: &ToldWindow| CLAUDE_WINDOWS.iter().position(|w| w.0 == told.window.key);
        self.windows.sort_by_key(place);
        self.save();
    }

    fn ask_again(&mut self, which: impl Fn(&UsageWindow) -> bool) {
        for told in self.windows.iter_mut().filter(|told| which(&told.window)) {
            told.window.used_percent = told.window.used_percent.min(ALMOST_FULL);
        }
    }

    fn save(&self) {
        if let (Some(file), Ok(text)) = (&self.file, serde_json::to_string(self)) {
            // Without the file they are known again after the next answer.
            let _ = std::fs::write(file, text);
        }
    }

    fn usage(&self, now: i64) -> ProviderUsage {
        let mut usage = ProviderUsage::empty(ProviderId::ClaudeCode, "claude_code");
        let lasts = |told: &&ToldWindow| told.window.lasts(now);
        for told in self.windows.iter().filter(lasts) {
            let mut window = told.window.clone();
            if now - told.told_at >= REFUSAL_HOLDS {
                window.used_percent = window.used_percent.min(ALMOST_FULL);
            }
            usage.windows.push(window);
        }
        match self.windows.iter().filter(lasts).map(|t| t.told_at).max() {
            Some(told_at) => usage.fetched_at = told_at,
            None => usage.note = Some("Known after the next answer of Claude Code".to_string()),
        }
        usage
    }
}

/// The limits, when they are those of the account that is signed in now.
fn own_claude_limits() -> MutexGuard<'static, ClaudeLimits> {
    let home = home_dir();
    let account = auth_detect::claude_account(&AuthEnv::real(&home));
    let mut limits = claude_limits();
    limits.belong_to(account);
    limits
}

/// Claude Code told a limit of the account on this computer.
pub(crate) fn note_claude_limits(info: &Value) {
    own_claude_limits().note(info, Utc::now().timestamp());
}

pub(crate) fn claude_usage() -> ProviderUsage {
    own_claude_limits().usage(Utc::now().timestamp())
}

/// Keeps the limits of Claude in `file`, and begins with what is there.
pub fn keep_claude_limits(file: PathBuf) {
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let known: ClaudeLimits = serde_json::from_str(&text).unwrap_or_default();
    *claude_limits() = ClaudeLimits {
        file: Some(file),
        ..known
    };
}

/// The person signs in anew.
pub fn forget_claude_limits() {
    let mut limits = claude_limits();
    limits.windows.clear();
    limits.save();
}

/// The person wants to know whether Claude answers again: the next message may ask it.
pub fn try_claude_again() {
    let mut limits = claude_limits();
    limits.ask_again(|_| true);
    limits.save();
}

/* ------------------------------ Codex ------------------------------ */

fn codex_window_label(minutes: i64) -> String {
    if minutes <= 0 {
        "Limit".to_string()
    } else if minutes >= 10_000 {
        "Weekly".to_string()
    } else if minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// The same field has one name in the answers of the app-server and another one in the files of the chats.
fn either<'a>(value: &'a Value, in_answers: &str, in_files: &str) -> &'a Value {
    value.get(in_answers).unwrap_or(&value[in_files])
}

/// Whether these limits count for all models. Others have a name, and which models it means nobody tells.
fn is_general(snapshot: &Value) -> bool {
    let name = either(snapshot, "limitId", "limit_id").as_str();
    snapshot.is_object() && name.is_none_or(|name| name == "codex")
}

/// The windows of one `RateLimitSnapshot`, told at `told_at`. A window is at 100 only when Codex would
/// refuse a message now. `allowed`: what Codex itself says about that, if it does.
fn codex_windows(snapshot: &Value, allowed: Option<bool>, told_at: i64) -> Vec<UsageWindow> {
    let window = |key: &str| {
        let told = &snapshot[key];
        let minutes = either(told, "windowDurationMins", "window_minutes");
        let minutes = minutes.as_i64().unwrap_or(0);
        let wait = told["resets_in_seconds"].as_i64();
        let end = either(told, "resetsAt", "resets_at").as_i64();
        Some(UsageWindow {
            key: if minutes >= 10_000 {
                "weekly".to_string()
            } else {
                format!("{key}_{minutes}m")
            },
            label: codex_window_label(minutes),
            used_percent: either(told, "usedPercent", "used_percent")
                .as_f64()?
                .clamp(0.0, 100.0),
            resets_at: end.or(wait.map(|seconds| told_at + seconds)),
            scope: None,
        })
    };
    let windows = ["primary", "secondary"].into_iter().filter_map(window);
    let mut windows: Vec<UsageWindow> = windows.collect();
    let is_full = |window: &UsageWindow| window.used_percent >= 100.0;

    let credits = &snapshot["credits"];
    let pays = [
        &credits["unlimited"],
        either(credits, "hasCredits", "has_credits"),
    ];
    let pays = pays.into_iter().any(|yes| *yes == true);
    let reached = either(snapshot, "rateLimitReachedType", "rate_limit_reached_type");
    let is_over = allowed == Some(false) || reached.is_string() || windows.iter().any(is_full);
    // A cap of the workspace holds for credits too.
    let is_refused = *either(snapshot, "spendControlReached", "spend_control_reached") == true
        || (is_over && !pays && allowed != Some(true));

    if is_refused && windows.is_empty() {
        windows.push(UsageWindow {
            key: "limit".to_string(),
            label: "Limit".to_string(),
            used_percent: 100.0,
            resets_at: None,
            scope: None,
        });
    }
    if is_refused && !windows.iter().any(is_full) {
        let used = |window: &&mut UsageWindow| window.used_percent;
        let fullest = windows
            .iter_mut()
            .max_by(|a, b| used(a).total_cmp(&used(b)));
        if let Some(window) = fullest {
            window.used_percent = 100.0;
        }
    }
    for window in &mut windows {
        if !(is_refused && is_full(window)) {
            window.used_percent = window.used_percent.min(ALMOST_FULL);
        }
    }
    windows
}

/// The limits in an answer to `account/rateLimits/read`.
fn codex_answer(answer: &Value, told_at: i64) -> Option<Vec<UsageWindow>> {
    let general = &answer["rateLimitsByLimitId"]["codex"];
    let snapshot = if general.is_object() {
        general
    } else {
        &answer["rateLimits"]
    };
    let allowed = answer["ordinaryUsageAllowed"].as_bool();
    is_general(snapshot).then(|| codex_windows(snapshot, allowed, told_at))
}

/// Limits of Codex, and when it told them.
type ToldByCodex = (Vec<UsageWindow>, i64);

/// The limits in one line of a chat, if there are any. `file_time` counts for a line without a time.
fn codex_line(line: &str, file_time: i64) -> Option<ToldByCodex> {
    let line: Value = serde_json::from_str(line).ok()?;
    if line["type"] != "event_msg" || line["payload"]["type"] != "token_count" {
        return None;
    }
    let told_at = line["timestamp"].as_str().and_then(parse_iso_to_unix);
    let told_at = told_at.unwrap_or(file_time);
    let snapshot = &line["payload"]["rate_limits"];
    let windows = is_general(snapshot).then(|| codex_windows(snapshot, None, told_at))?;
    (!windows.is_empty()).then_some((windows, told_at))
}

/// Why the tools are asked for their limits now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitQuestion {
    /// A turn is over. No program starts for this.
    AfterTurn,
    /// A message is about to pass over what counts as used up.
    BeforeTurn,
    /// The person looks at the models or at the providers.
    Look,
    /// A message was refused, or the person wants to try again.
    Now,
}

/// How old the limits may be, in seconds, before a look starts a program for new ones.
const OLD: i64 = 30 * 60;
/// The pause between two questions that cannot wait, in seconds.
const PAUSE: i64 = 60;

/// What Codex said last about the account on this computer. The files of its chats outlive Mirk, so
/// this is only in memory.
#[derive(Default)]
pub(crate) struct CodexLimits {
    windows: Vec<UsageWindow>,
    /// 0: it has told nothing yet.
    told_at: i64,
    /// When a program was last allowed to start for this.
    asked_at: i64,
    /// The last sign-in. What was told before may be of another account.
    not_before: i64,
}

static CODEX_LIMITS: LazyLock<Mutex<CodexLimits>> = LazyLock::new(Mutex::default);

fn codex_limits() -> MutexGuard<'static, CodexLimits> {
    CODEX_LIMITS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl CodexLimits {
    fn note(&mut self, windows: Vec<UsageWindow>, told_at: i64) {
        if told_at >= self.told_at.max(self.not_before) {
            self.windows = windows;
            self.told_at = told_at;
        }
    }

    /// A chat in a terminal can be newer than what Mirk was told. In the same second the answer of the
    /// server counts, which says more.
    fn note_chat(&mut self, (windows, told_at): ToldByCodex) {
        if told_at > self.told_at {
            self.note(windows, told_at);
        }
    }

    fn forget(&mut self, now: i64) {
        *self = Self {
            not_before: now,
            ..Self::default()
        };
    }

    /// `at`: when the sign-in was written. What was told before may be of another account. Codex
    /// also writes it to renew it, and is then only asked once more.
    fn signed_in(&mut self, at: i64) {
        if at > self.told_at {
            if at > self.not_before {
                self.forget(at);
            }
        } else {
            self.not_before = self.not_before.max(at);
        }
    }

    fn usage(&self, now: i64) -> ProviderUsage {
        let mut usage = ProviderUsage::empty(ProviderId::OpenAiCodex, "codex");
        if self.told_at == 0 {
            usage.note = Some("Known after the next answer of Codex".to_string());
            return usage;
        }
        usage.fetched_at = self.told_at;
        let windows = self.windows.iter().filter(|window| window.lasts(now));
        usage.windows = windows.cloned().collect();
        if now - self.told_at >= REFUSAL_HOLDS {
            for window in &mut usage.windows {
                window.used_percent = window.used_percent.min(ALMOST_FULL);
            }
        }
        usage
    }

    /// Whether it is time to ask, and then whether the server may start for it.
    fn next_question(&mut self, why: LimitQuestion, now: i64) -> Option<bool> {
        let is_old = now - self.told_at.max(self.asked_at) >= OLD;
        let is_time = match why {
            LimitQuestion::AfterTurn => return Some(false),
            LimitQuestion::Look => is_old,
            LimitQuestion::BeforeTurn => {
                let usage = self.usage(now);
                is_old && usage.windows.iter().any(|w| w.used_percent >= 100.0)
            }
            LimitQuestion::Now => now - self.asked_at >= PAUSE,
        };
        is_time.then(|| {
            self.asked_at = now;
            true
        })
    }
}

/// The person has signed in to Codex, perhaps with another account.
pub(crate) fn forget_codex_limits() {
    codex_limits().forget(Utc::now().timestamp());
}

/// Asks the tools that tell their limits when they are asked: today that is Codex. This can start a
/// program and take a while, so no message may wait for it. Returns only what is new, and
/// [`fetch_provider_usage`] knows it from then on.
pub async fn ask_for_limits(
    reports: &[ProviderProbeReport],
    why: LimitQuestion,
) -> Vec<ProviderUsage> {
    let is_codex =
        |rep: &ProviderProbeReport| rep.ready && rep.provider_id == ProviderId::OpenAiCodex;
    if !reports.iter().any(is_codex) {
        return Vec::new();
    }
    let asked_at = Utc::now().timestamp();
    let Some(may_start) = codex_limits().next_question(why, asked_at) else {
        return Vec::new();
    };
    // As a chat finds it, so that this is the same server.
    let Ok(program) = child::find_program(AgentKind::Codex, None).await else {
        return Vec::new();
    };
    let answer = CodexLimits::ask(&program, may_start).await;
    let Some(windows) = answer.and_then(|answer| codex_answer(&answer, asked_at)) else {
        return Vec::new();
    };
    let mut limits = codex_limits();
    limits.signed_in(codex_sign_in(&codex_home()));
    limits.note(windows, asked_at);
    vec![limits.usage(Utc::now().timestamp())]
}

fn collect_rollout_files(
    dir: &Path,
    depth: usize,
    out: &mut Vec<(std::time::SystemTime, PathBuf)>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if depth > 0 {
                collect_rollout_files(&p, depth - 1, out);
            }
        } else if p
            .file_name()
            .map(|n| {
                let n = n.to_string_lossy();
                n.starts_with("rollout-") && n.ends_with(".jsonl")
            })
            .unwrap_or(false)
        {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            out.push((mtime, p));
        }
    }
}

/// The limits stand after every answer, so the end of a chat has them. A chat can have over 100 MB.
const CHAT_END: u64 = 256 * 1024;
/// The second try, when a very long output of a command came last. Only for the newest chat.
const LONG_CHAT_END: u64 = 4 * 1024 * 1024;

/// The last whole lines of a file, up to `limit` bytes.
fn read_end(path: &Path, limit: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let begin = file.metadata()?.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(begin))?;
    let mut end = Vec::new();
    file.take(limit).read_to_end(&mut end)?;
    if begin > 0 {
        let first_line = end.iter().position(|b| *b == b'\n');
        end.drain(..first_line.map_or(end.len(), |at| at + 1));
    }
    Ok(String::from_utf8_lossy(&end).into_owned())
}

fn limits_in_chat(path: &Path, limit: u64, file_time: i64) -> Option<ToldByCodex> {
    let end = read_end(path, limit).ok()?;
    end.lines()
        .rev()
        .filter(|line| line.contains("rate_limits"))
        .find_map(|line| codex_line(line, file_time))
}

/// The limits in the newest chat that has some.
fn limits_in_chats(codex_home: &Path) -> Option<ToldByCodex> {
    let mut files = Vec::new();
    collect_rollout_files(&codex_home.join("sessions"), 4, &mut files);
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut files = files.into_iter().take(10).enumerate();
    files.find_map(|(place, (time, path))| {
        let file_time = DateTime::<Utc>::from(time).timestamp();
        let found = limits_in_chat(&path, CHAT_END, file_time);
        found.or_else(|| {
            let is_newest = place == 0;
            is_newest.then(|| limits_in_chat(&path, LONG_CHAT_END, file_time))?
        })
    })
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").map_or_else(|| home_dir().join(".codex"), PathBuf::from)
}

/// When Codex last wrote its sign-in, or 0 when that is not in a file.
fn codex_sign_in(codex_home: &Path) -> i64 {
    let meta = std::fs::metadata(codex_home.join("auth.json"));
    let written = meta.and_then(|meta| meta.modified()).ok();
    written.map_or(0, |time| DateTime::<Utc>::from(time).timestamp())
}

fn codex_usage(codex_home: &Path) -> ProviderUsage {
    let found = limits_in_chats(codex_home);
    let mut limits = codex_limits();
    limits.signed_in(codex_sign_in(codex_home));
    if let Some(told) = found {
        limits.note_chat(told);
    }
    limits.usage(Utc::now().timestamp())
}

/* ------------------------------ Morse ------------------------------ */

async fn fetch_morse_usage(home: &Path) -> ProviderUsage {
    let mut usage = ProviderUsage::empty(ProviderId::MorseApi, "morse_key_api");
    let creds = crate::model_discovery::credentials_from_env_and_home(home);
    let Some(token) = creds.morse_api_key.as_deref() else {
        usage.note = Some("Morse API key not configured".to_string());
        return usage;
    };
    let base = crate::morse_agent::normalize_morse_base_url(creds.morse_base_url.as_deref());
    let Some(client) = http_client() else {
        return usage;
    };
    match client
        .get(format!("{base}/key"))
        .bearer_auth(token)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(val) = resp.json::<Value>().await {
                let spend_limit_micros = val
                    .get("spend_limit")
                    .and_then(|s| s.get("limit_micros").or_else(|| s.get("micros")))
                    .and_then(Value::as_i64)
                    .filter(|&l| l > 0);
                let spend_rem_micros = val
                    .get("spend_remaining")
                    .and_then(|s| s.get("micros"))
                    .and_then(Value::as_i64);
                let account_micros = val
                    .get("account")
                    .and_then(|a| a.get("balance_micros"))
                    .and_then(Value::as_i64);

                if let (Some(limit_m), Some(rem_m)) = (spend_limit_micros, spend_rem_micros) {
                    let usd = (rem_m.max(0) as f64) / 1_000_000.0;
                    usage.balance_usd = Some((usd * 100.0).round() / 100.0);
                    usage.note = Some(format!("Key budget ${usd:.2} remaining"));
                    let used_pct =
                        ((1.0 - (rem_m.max(0) as f64 / limit_m as f64)) * 100.0).clamp(0.0, 100.0);
                    usage.windows.push(UsageWindow {
                        key: "spend_limit".to_string(),
                        label: "Budget".to_string(),
                        used_percent: used_pct,
                        resets_at: None,
                        scope: None,
                    });
                } else if let Some(m) = spend_rem_micros.or(account_micros).filter(|&m| m > 0) {
                    let usd = (m as f64) / 1_000_000.0;
                    usage.balance_usd = Some((usd * 100.0).round() / 100.0);
                    usage.note = Some(format!("Balance ${usd:.2}"));
                } else {
                    // Ultra / Unlimited subscription accounts have `balance_micros == 0` with an
                    // active key and no prepaid balance deduction: never mark them exhausted!
                    usage.unlimited = true;
                    usage.balance_usd = None;
                    usage.note = Some("Active subscription · Unlimited".to_string());
                }
            }
        }
        Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
            usage.note = Some("Morse API key rejected".to_string());
        }
        _ => {
            usage.unlimited = true;
            usage.note = Some("Morse active".to_string());
        }
    }
    usage
}

/// The usage of every provider that is ready, as far as it is known. Messages wait for this, so it asks
/// no tool; see [`ask_for_limits`].
pub async fn fetch_provider_usage(reports: &[ProviderProbeReport]) -> Vec<ProviderUsage> {
    let home = home_dir();
    let mut out = Vec::new();
    let mut ready: Vec<_> = reports.iter().filter(|r| r.ready).collect();
    // Morse is asked over the network. What is known about the others must not grow old meanwhile.
    ready.sort_by_key(|rep| rep.provider_id != ProviderId::MorseApi);
    for rep in ready {
        let id = rep.provider_id;
        let usage = match id {
            ProviderId::ClaudeCode => claude_usage(),
            ProviderId::OpenAiCodex => tokio::task::spawn_blocking(|| codex_usage(&codex_home()))
                .await
                .unwrap_or_else(|_| ProviderUsage::empty(id, "codex")),
            ProviderId::GoogleGemini => {
                let mut usage = ProviderUsage::empty(id, "gemini_cli");
                usage.note = Some("Gemini CLI does not tell how much is left".to_string());
                usage
            }
            ProviderId::MorseApi => {
                if balance_checks_disabled(std::env::var("MIRK_USAGE_CHECKS").ok().as_deref()) {
                    ProviderUsage::empty(id, "disabled")
                } else {
                    fetch_morse_usage(&home).await
                }
            }
            ProviderId::OllamaLocal => {
                let mut usage = ProviderUsage::empty(id, "local");
                usage.unlimited = true;
                usage.note = Some("Local model · no limit".to_string());
                usage
            }
            ProviderId::Antigravity => {
                let mut usage = ProviderUsage::empty(id, "antigravity");
                let note =
                    "Mirk cannot read the limits of Antigravity. It knows one after a refusal";
                usage.note = Some(note.to_string());
                usage
            }
        };
        out.push(usage);
    }
    out
}

/* --------------------------- Runtime detection --------------------------- */

/// `MIRK_USAGE_CHECKS=off|0|false|no|disabled`: Morse is not asked for the balance.
fn balance_checks_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        )
    })
}

/// Parses clock reset hints like `"resets 5am (Etc/GMT-3)"`, `"resets 5:30pm (UTC+2)"`, or
/// `"resets 17:00"` into the next future Unix timestamp.
/// Note POSIX `Etc/GMT-3` sign inversion: `Etc/GMT-3` means 3 hours AHEAD of UTC (`UTC+3`)!
fn parse_clock_reset_ts(lower: &str, now: i64) -> Option<i64> {
    let idx = lower.find("resets ").or_else(|| lower.find("reset at "))?;
    let after = if lower[idx..].starts_with("reset at ") {
        &lower[idx + "reset at ".len()..]
    } else {
        &lower[idx + "resets ".len()..]
    }
    .trim_start();

    if after.starts_with("in ") {
        return None;
    }
    let token_end = after
        .find(|c: char| c.is_whitespace() || c == '(' || c == '·' || c == ',')
        .unwrap_or(after.len());
    let time_tok =
        after[..token_end].trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':');
    if time_tok.is_empty() {
        return None;
    }

    let (is_pm, is_am, hm_str) = if let Some(s) = time_tok.strip_suffix("pm") {
        (true, false, s)
    } else if let Some(s) = time_tok.strip_suffix("am") {
        (false, true, s)
    } else {
        (false, false, time_tok)
    };

    let (mut hour, minute): (u32, u32) = if let Some((h, m)) = hm_str.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if is_am || is_pm {
        (hm_str.parse().ok()?, 0)
    } else {
        return None;
    };

    if is_am || is_pm {
        if !(1..=12).contains(&hour) {
            return None;
        }
        if is_am && hour == 12 {
            hour = 0;
        } else if is_pm && hour < 12 {
            hour += 12;
        }
    }
    if hour > 23 || minute > 59 {
        return None;
    }

    // Optional timezone in parentheses, e.g. `(etc/gmt-3)` or `(utc+3)`
    let tz_offset: Option<FixedOffset> = after[token_end..].find('(').and_then(|open| {
        let sub = &after[token_end + open + 1..];
        let close = sub.find(')')?;
        let tz = sub[..close].trim();
        if let Some(rest) = tz.strip_prefix("etc/gmt") {
            if rest.is_empty() || rest == "0" {
                return FixedOffset::east_opt(0);
            }
            let hrs: i32 = rest.parse().ok()?;
            // POSIX Etc/GMT-3 == UTC+3 (east +3h)
            FixedOffset::east_opt((-hrs).clamp(-14, 14) * 3600)
        } else if let Some(rest) = tz.strip_prefix("utc").or_else(|| tz.strip_prefix("gmt")) {
            if rest.is_empty() {
                return FixedOffset::east_opt(0);
            }
            let hrs: i32 = rest.parse().ok()?;
            FixedOffset::east_opt(hrs.clamp(-14, 14) * 3600)
        } else {
            None
        }
    });

    let base_utc = DateTime::from_timestamp(now, 0)?;
    let offset = tz_offset.unwrap_or_else(|| *base_utc.with_timezone(&Local).offset());
    let local_now = base_utc.with_timezone(&offset);
    let today = local_now.date_naive();
    let naive_dt = today.and_hms_opt(hour, minute, 0)?;
    let mut candidate = offset.from_local_datetime(&naive_dt).single()?.timestamp();
    if candidate <= now {
        candidate += 86_400;
    }
    Some(candidate)
}

/// Codex: "try again at 9:00 pm" or "try again at jan 3rd, 2027 9:00 pm", in the time of this computer.
fn parse_try_again_at(lower: &str, now: i64) -> Option<i64> {
    const MARKER: &str = "try again at ";
    let after = &lower[lower.find(MARKER)? + MARKER.len()..];
    let words: Vec<&str> = after.split_whitespace().take(5).collect();
    let time = |words: &[&str]| {
        let text = words.join(" ");
        NaiveTime::parse_from_str(text.trim_end_matches(['.', ',']), "%I:%M %p").ok()
    };
    let local = |date: NaiveDate, time| {
        let there = Local.from_local_datetime(&date.and_time(time)).earliest();
        there.map(|there| there.timestamp())
    };
    if let Some(time) = words.get(..2).and_then(time) {
        let now_here = DateTime::from_timestamp(now, 0)?.with_timezone(&Local);
        let today = now_here.date_naive();
        let next = local(today, time).filter(|then| *then > now);
        return next.or_else(|| local(today.succ_opt()?, time));
    }
    let [month, day, year, ..] = words[..] else {
        return None;
    };
    let day = day.trim_end_matches(|c: char| !c.is_ascii_digit());
    let date = NaiveDate::parse_from_str(&format!("{month} {day} {year}"), "%b %d %Y").ok()?;
    local(date, time(words.get(3..)?)?).filter(|then| *then > now)
}

/// "37 minutes", "12.5s", "1h30m", "2 hours 5 min": the parts are added up.
fn parse_wait_seconds(text: &str) -> Option<i64> {
    let mut rest = text;
    let mut total = 0.0;
    let mut found = false;
    loop {
        rest = rest.trim_start();
        let num: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let Ok(n) = num.trim_end_matches('.').parse::<f64>() else {
            break;
        };
        rest = rest[num.len()..].trim_start();
        let unit: String = rest.chars().take_while(|c| c.is_alphabetic()).collect();
        let secs = match unit.as_str() {
            u if u.starts_with("ms") => 0.001,
            u if u.starts_with("saat") || u.starts_with('h') => 3_600.0,
            u if u.starts_with("dk") || u.starts_with("dak") => 60.0,
            u if u.starts_with("gün") || u.starts_with('d') => 86_400.0,
            u if u.starts_with('s') => 1.0,
            u if u.is_empty() && found => break,
            _ => 60.0,
        };
        total += n * secs;
        found = true;
        rest = &rest[unit.len()..];
    }
    found.then_some(total.ceil() as i64)
}

/// Detects a usage-limit / quota error in SDK output. Returns the reset time (unix seconds)
/// when it can be parsed, otherwise `now + 1h`.
pub fn detect_limit_error(text: &str, now: i64) -> Option<i64> {
    let lower = text.to_lowercase();
    const NEEDLES: &[&str] = &[
        "usage limit",
        "limit reached",
        "rate limit",
        "rate_limit",
        "ratelimit",
        "quota",
        "resource_exhausted",
        "resource exhausted",
        "hit your limit",
        "hit your weekly limit",
        "hit your daily limit",
        "hit your 5-hour limit",
        "weekly limit",
        "daily limit",
        "5-hour limit",
        "session limit",
        "too many requests",
        "429",
        "limit exceeded",
        "out of credits",
        "out of usage credits",
        "usage credits",
        "insufficient_balance",
        "key_spend_limit_reached",
        "credit balance is too low",
        "billing_hard_limit",
        "spend cap",
    ];
    let hit_needle = NEEDLES.iter().any(|n| lower.contains(n))
        || (lower.contains("hit your ") && lower.contains(" limit"));
    hit_needle.then(|| limit_reset_told(text, now).unwrap_or(now + 3600))
}

/// The reset time (unix seconds) that the text of a refusal names.
pub fn limit_reset_told(text: &str, now: i64) -> Option<i64> {
    let lower = text.to_lowercase();
    // Claude: "Claude AI usage limit reached|1736200000"
    if let Some(idx) = text.find('|') {
        let digits: String = text[idx + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.len() >= 10 {
            if let Ok(mut ts) = digits.parse::<i64>() {
                if ts > 10_000_000_000 {
                    ts /= 1000;
                }
                if ts > now {
                    return Some(ts);
                }
            }
        }
    }
    // "try again in 37 minutes" / "resets in 2 hours" / "quota will reset after 4h42m9s"
    for marker in ["again in ", "resets in ", "reset in ", "reset after "] {
        if let Some(pos) = lower.find(marker) {
            if let Some(secs) = parse_wait_seconds(&lower[pos + marker.len()..]) {
                return Some(now + secs.max(15));
            }
        }
    }
    // "resets 5am (Etc/GMT-3)" / "resets 5:30pm (UTC+2)"
    parse_try_again_at(&lower, now).or_else(|| parse_clock_reset_ts(&lower, now))
}

/// The family of Claude models that a refusal names, e.g. in "You've hit your Fable limit". `None`: it
/// counts for all of them.
fn limited_claude_family(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    let is_named = |family: &&str| {
        text.contains(&format!("{family} limit"))
            || text.contains(&format!("{family} weekly limit"))
            || (text.contains(*family) && text.contains("requires usage credits"))
    };
    let named = ["opus", "sonnet", "fable", "haiku"]
        .into_iter()
        .find(is_named);
    let is_opus = text.contains("opus") && !text.contains("weekly limit");
    named.or(is_opus.then_some("opus"))
}

/// The program of an outdated `agy` cannot run chats, so Claude Code answers for its Claude models.
fn runs_in_claude_code(rep: &ProviderProbeReport, api_model_id: &str) -> bool {
    match rep.provider_id {
        ProviderId::ClaudeCode => true,
        ProviderId::Antigravity => {
            rep.auth_detail == ANTIGRAVITY_TOO_OLD && api_model_id.to_lowercase().contains("claude")
        }
        _ => false,
    }
}

/// Whether the account of Morse has nothing left, which stops all of its models.
pub fn is_morse_empty(report: &ProviderProbeReport, text: &str) -> bool {
    let text = text.to_lowercase();
    let words = ["insufficient_balance", "key_spend_limit_reached", "credits"];
    report.provider_id == ProviderId::MorseApi && words.iter().any(|word| text.contains(word))
}

/// The limit that Codex names in "You've hit your usage limit for <name>. Switch to another model".
fn limited_codex_name(text: &str) -> Option<&str> {
    const MARKER: &str = "usage limit for ";
    let name = &text[text.find(MARKER)? + MARKER.len()..];
    let name = name.split(". ").next()?.lines().next()?;
    Some(name.trim_end_matches('.'))
}

/// The slugs of all models that a refusal of `model` counts for: models share limits.
pub fn refused_slugs(
    reports: &[ProviderProbeReport],
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    text: &str,
) -> Vec<String> {
    let is_gemini =
        |model: &ProviderModelSpec| model.api_model_id.to_lowercase().contains("gemini");
    let of = |report: &ProviderProbeReport, counts: &dyn Fn(&ProviderModelSpec) -> bool| {
        let models = report.models.iter().filter(|other| counts(other));
        models.map(|other| other.slug.clone()).collect::<Vec<_>>()
    };
    let mut slugs = if runs_in_claude_code(report, &model.api_model_id) {
        let family = limited_claude_family(text);
        let counts = |report: &ProviderProbeReport, other: &ProviderModelSpec| {
            let id = other.api_model_id.to_lowercase();
            runs_in_claude_code(report, &id) && family.is_none_or(|name| id.contains(name))
        };
        let all = reports.iter();
        all.flat_map(|report| of(report, &|other| counts(report, other)))
            .collect()
    } else {
        match report.provider_id {
            ProviderId::OpenAiCodex => {
                let named = limited_codex_name(text);
                of(report, &|other| {
                    named.is_none_or(|name| {
                        let own = [&other.api_model_id, &other.name];
                        own.into_iter().any(|own| own.eq_ignore_ascii_case(name))
                    })
                })
            }
            // Google counts Claude and GPT together there, and says two things about Gemini.
            ProviderId::Antigravity if !is_gemini(model) => of(report, &|other| !is_gemini(other)),
            ProviderId::MorseApi if is_morse_empty(report, text) => of(report, &|_| true),
            _ => Vec::new(),
        }
    };
    if !slugs.contains(&model.slug) {
        slugs.push(model.slug.clone());
    }
    slugs
}

/* --------------------------- Model status --------------------------- */

fn window_applies(w: &UsageWindow, haystack: &str) -> bool {
    match &w.scope {
        None => true,
        Some(s) => haystack.contains(s.as_str()),
    }
}

/// Combines fetched usage + runtime-detected limits into a per-model status map (keyed by slug).
/// `runtime` maps `model slug → (exhausted until unix secs, reason)`.
pub fn compute_model_limit_status(
    reports: &[ProviderProbeReport],
    usage: &[ProviderUsage],
    refused: &HashMap<String, Refusal>,
    now: i64,
) -> HashMap<String, ModelLimitStatus> {
    let mut out = HashMap::new();
    for rep in reports.iter().filter(|r| r.ready) {
        for m in &rep.models {
            let is_claude = runs_in_claude_code(rep, &m.api_model_id);
            let own = usage.iter().filter(|u| {
                u.provider_id == rep.provider_id
                    || (is_claude && u.provider_id == ProviderId::ClaudeCode)
            });
            let haystack = format!("{} {} {}", m.slug, m.api_model_id, m.name).to_lowercase();
            let mut remaining: Option<f64> = None;
            let mut blocking_reset: Option<i64> = None;
            let mut reason = None;

            let windows = own.flat_map(|u| {
                // Bought credits can end a limit early, and only a message finds that out.
                let tells = [ProviderId::ClaudeCode, ProviderId::OpenAiCodex];
                let is_old = tells.contains(&u.provider_id) && now - u.fetched_at >= REFUSAL_HOLDS;
                let most = if is_old { ALMOST_FULL } else { 100.0 };
                u.windows.iter().map(move |w| (w, w.used_percent.min(most)))
            });
            let counts = |w: &UsageWindow| w.lasts(now) && window_applies(w, &haystack);
            for (w, used) in windows.filter(|(w, _)| counts(w)) {
                let rem = (100.0 - used).max(0.0);
                remaining = Some(remaining.map_or(rem, |r: f64| r.min(rem)));
                if rem <= 0.5 {
                    blocking_reset = blocking_reset.max(w.resets_at);
                    reason = Some(format!("{} limit reached", w.label));
                }
            }

            let mut exhausted = reason.is_some();
            if let Some(refusal) = refused.get(&m.slug).filter(|r| r.until > now) {
                exhausted = true;
                blocking_reset = blocking_reset.max(refusal.told);
                reason = Some(refusal.reason.clone());
                remaining = Some(0.0);
            }
            out.insert(
                m.slug.clone(),
                ModelLimitStatus {
                    slug: m.slug.clone(),
                    exhausted,
                    remaining_pct: remaining.map(|r| (r * 10.0).round() / 10.0),
                    resets_at: if exhausted { blocking_reset } else { None },
                    reason,
                },
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Claude Code 2.1.337 sends it.
    fn told(status: &str, five_hours: f64, week: f64) -> Value {
        serde_json::json!({
            "status": status, "resetsAt": 5_000, "rateLimitType": "five_hour",
            "unifiedWindows": {
                "five_hour": {"utilization": five_hours, "resetsAt": 5_000, "status": status},
                "seven_day": {"utilization": week, "resetsAt": 90_000, "status": "allowed"},
            },
        })
    }

    fn used(limits: &ClaudeLimits, now: i64) -> Vec<(String, f64)> {
        let windows = limits.usage(now).windows.into_iter();
        let used = |w: UsageWindow| (w.label, w.used_percent.round());
        windows.map(used).collect()
    }

    #[test]
    fn claude_tells_its_limits_and_they_end_with_their_window() {
        let mut limits = ClaudeLimits::default();
        let is_unknown = |limits: &ClaudeLimits, now| limits.usage(now).note.is_some();
        assert!(is_unknown(&limits, 0));
        limits.note(&serde_json::json!({"status": "allowed"}), 1); // With an API key.
        assert_eq!(used(&limits, 1), []);

        limits.note(&told("allowed", 0.33, 0.12), 10);
        let all = |five: f64, week: f64| [("5h".to_string(), five), ("Weekly".to_string(), week)];
        assert_eq!(used(&limits, 20), all(33.0, 12.0));
        assert_eq!(limits.usage(20).fetched_at, 10);
        assert_eq!(used(&limits, 5_000), all(33.0, 12.0)[1..]);
        assert!(!is_unknown(&limits, 5_000) && is_unknown(&limits, 90_000));

        // An older Claude Code names only one, and the others stay.
        let one = serde_json::json!({"status": "allowed_warning", "resetsAt": 90_000,
            "rateLimitType": "seven_day", "utilization": 0.8});
        limits.note(&one, 30);
        assert_eq!(used(&limits, 40), all(33.0, 80.0));
        let opus = serde_json::json!({"status": "rejected", "resetsAt": 90_000,
            "rateLimitType": "seven_day_opus"});
        limits.note(&opus, 50);
        let last = limits.usage(60).windows.pop().unwrap();
        assert_eq!(
            (last.used_percent, last.scope.as_deref()),
            (100.0, Some("opus"))
        );
    }

    #[test]
    fn a_full_window_stops_only_when_claude_refuses() {
        let five_hours = |info: &Value| claude_windows(info)[0].used_percent;
        assert_eq!(five_hours(&told("rejected", 0.99, 0.5)), 100.0);
        assert_eq!(five_hours(&told("allowed", 1.2, 0.5)), 99.0);
        let mut paid = told("rejected", 1.2, 0.5);
        paid["isUsingOverage"] = true.into();
        assert_eq!(five_hours(&paid), 99.0);
        // The week is almost over as well, but it is not what Claude refuses for.
        assert_eq!(
            claude_windows(&told("rejected", 1.0, 0.997))[1].used_percent,
            99.0
        );
    }

    #[test]
    fn a_refusal_does_not_hold_for_days() {
        let refused = |kind: &str| serde_json::json!({"status": "rejected", "resetsAt": 900_000, "rateLimitType": kind});
        let mut limits = ClaudeLimits::default();
        limits.note(&refused("seven_day"), 0);
        assert_eq!(used(&limits, 60)[0].1, 100.0);
        assert_eq!(used(&limits, REFUSAL_HOLDS)[0].1, 99.0);

        // An older Claude Code names no numbers when it answers again.
        limits.note(&refused("seven_day_opus"), 0);
        let answers = serde_json::json!({"status": "allowed", "rateLimitType": "five_hour"});
        limits.note(&answers, 60);
        let left: Vec<f64> = used(&limits, 61).into_iter().map(|w| w.1).collect();
        assert_eq!(left, [99.0, 100.0], "the week, and Opus alone");
    }

    #[test]
    fn a_refusal_can_name_one_family() {
        let of = limited_claude_family;
        assert_eq!(
            of("You've hit your Fable limit · resets 5am"),
            Some("fable")
        );
        assert_eq!(of("You've hit your Sonnet limit"), Some("sonnet"));
        assert_eq!(of("Fable 5 requires usage credits"), Some("fable"));
        assert_eq!(of("Claude Opus usage limit reached"), Some("opus"));
        assert_eq!(of("You've hit your weekly limit"), None);
        assert_eq!(of("You've hit your 5-hour limit · resets 5pm"), None);
    }

    #[test]
    fn the_limits_of_claude_outlive_mirk_but_not_the_account() {
        let file = std::env::temp_dir().join(format!("mirk-limits-{}", uuid::Uuid::new_v4()));
        let mut limits = ClaudeLimits {
            file: Some(file.clone()),
            ..Default::default()
        };
        limits.belong_to(Some(1));
        limits.note(&told("allowed", 0.33, 0.12), 10);
        let text = std::fs::read_to_string(&file).unwrap();
        let mut later: ClaudeLimits = serde_json::from_str(&text).unwrap();
        later.belong_to(Some(1));
        assert_eq!(used(&later, 20), used(&limits, 20));
        assert_eq!(used(&later, 20).len(), 2);
        later.belong_to(None); // It could not be read at that moment.
        later.belong_to(Some(1));
        assert_eq!(used(&later, 20).len(), 2);
        later.belong_to(Some(2));
        assert_eq!(used(&later, 20), []);
        std::fs::remove_file(&file).unwrap();
    }

    /// One line of a chat of Codex.
    fn chat_line(time: &str, limits: Value) -> String {
        let payload =
            serde_json::json!({"type": "token_count", "info": null, "rate_limits": limits});
        serde_json::json!({"timestamp": time, "type": "event_msg", "payload": payload}).to_string()
    }

    fn labels(windows: &[UsageWindow]) -> Vec<(&str, f64)> {
        let one = |w: &UsageWindow| (w.used_percent * 10.0).round() / 10.0;
        windows.iter().map(|w| (w.label.as_str(), one(w))).collect()
    }

    #[test]
    fn parses_codex_rollout_rate_limits() {
        let line = r#"{"timestamp":"2030-03-17T17:46:40Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":100.0,"window_minutes":300,"resets_at":1900003600},"secondary":{"used_percent":40.5,"window_minutes":10080,"resets_at":1900500000}}}}"#;
        let told = codex_line(line, 7).expect("windows");
        assert_eq!(told.1, 1_900_000_000, "the time of the line");
        assert_eq!(labels(&told.0), [("5h", 100.0), ("Weekly", 40.5)]);
        let mut limits = CodexLimits::default();
        limits.note_chat(told);
        let at = |now| limits.usage(now).windows;
        assert_eq!(labels(&at(1_900_000_010)).len(), 2);
        // What is used of the next five hours nobody has told.
        assert_eq!(labels(&at(1_900_003_600)), [("Weekly", 40.5)]);

        let named = serde_json::json!({"limit_id": "codex_other",
            "primary": {"used_percent": 100, "window_minutes": 300}});
        assert_eq!(codex_line(&chat_line("", named), 7), None);
        let nothing = serde_json::json!({"limit_id": "codex", "primary": null, "secondary": null});
        assert_eq!(codex_line(&chat_line("", nothing), 7), None);
        let old = serde_json::json!({"primary": {"used_percent": 1, "window_minutes": 45,
            "resets_in_seconds": 60}});
        let (windows, told_at) = codex_line(&chat_line("", old), 7).unwrap();
        assert_eq!((windows[0].label.as_str(), told_at), ("45m", 7));
        assert_eq!(windows[0].resets_at, Some(67));
    }

    #[test]
    fn a_window_of_codex_is_full_only_when_codex_refuses() {
        // What Codex tells of five hours and the week, and what counts then.
        for (used, more, expected) in [
            ([100.0, 40.0], "", [100.0, 40.0]),
            ([100.0, 40.0], "allowed", [99.0, 40.0]),
            ([100.0, 40.0], "has credits", [99.0, 40.0]),
            ([100.0, 40.0], "has credits, reached, refused", [99.0, 40.0]),
            ([100.0, 40.0], "has credits, cap, allowed", [100.0, 40.0]),
            ([20.0, 80.0], "refused", [20.0, 100.0]),
            ([20.0, 80.0], "reached", [20.0, 100.0]),
            ([99.8, 99.7], "reached", [100.0, 99.0]),
            ([99.8, 80.0], "", [99.0, 80.0]),
        ] {
            let is = |word: &str| more.contains(word);
            let answer = serde_json::json!({
                "primary": {"usedPercent": used[0], "windowDurationMins": 300, "resetsAt": 5_000},
                "secondary": {"usedPercent": used[1], "windowDurationMins": 10_080, "resetsAt": 90_000},
                "credits": {"hasCredits": is("credits"), "unlimited": false, "balance": null},
                "spendControlReached": is("cap"),
                "rateLimitReachedType": is("reached").then_some("rate_limit_reached"),
            });
            let allowed = is("allowed").then_some(true);
            let allowed = allowed.or(is("refused").then_some(false));
            let mut line = answer.to_string();
            for (in_answers, in_files) in [
                ("usedPercent", "used_percent"),
                ("windowDurationMins", "window_minutes"),
                ("resetsAt", "resets_at"),
                ("hasCredits", "has_credits"),
                ("spendControlReached", "spend_control_reached"),
                ("rateLimitReachedType", "rate_limit_reached_type"),
            ] {
                line = line.replace(in_answers, in_files);
            }
            for snapshot in [answer, serde_json::from_str(&line).unwrap()] {
                let windows = codex_windows(&snapshot, allowed, 0);
                let used: Vec<f64> = windows.iter().map(|w| w.used_percent).collect();
                assert_eq!(used, expected, "{more}: {snapshot}");
                assert_eq!(windows[1].resets_at, Some(90_000));
            }
        }
        let nothing = serde_json::json!({"primary": null, "secondary": null});
        assert_eq!(codex_windows(&nothing, Some(true), 0), []);
        let refused = codex_windows(&nothing, Some(false), 0);
        assert_eq!(labels(&refused), [("Limit", 100.0)]);
        assert_eq!(refused[0].resets_at, None);
    }

    #[test]
    fn only_the_general_limit_of_codex_counts() {
        let limit = |id: Value, used: f64| {
            serde_json::json!({"limitId": id, "normalModelSlug": "gpt-6",
                "primary": {"usedPercent": used, "windowDurationMins": 300}})
        };
        let used = |answer: Value| codex_answer(&answer, 0).map(|w| w[0].used_percent);
        let both = serde_json::json!({"codex": limit("codex".into(), 10.0),
            "codex_reserve": limit("codex_reserve".into(), 100.0)});
        let answer = serde_json::json!({"rateLimits": limit("codex_reserve".into(), 100.0),
            "rateLimitsByLimitId": both});
        assert_eq!(used(answer), Some(10.0));
        for (id, expected) in [
            (Value::Null, Some(20.0)),
            ("codex".into(), Some(20.0)),
            ("codex_reserve".into(), None),
        ] {
            let answer =
                serde_json::json!({"rateLimits": limit(id, 20.0), "rateLimitsByLimitId": null});
            assert_eq!(used(answer), expected);
        }
        assert_eq!(used(serde_json::json!({})), None);
    }

    #[test]
    fn the_newest_word_of_codex_counts_and_a_refusal_holds_for_an_hour() {
        let window = |used: f64| UsageWindow {
            key: "weekly".into(),
            label: "Weekly".into(),
            used_percent: used,
            resets_at: Some(900_000),
            scope: None,
        };
        let mut limits = CodexLimits::default();
        assert!(limits.usage(10).note.is_some());
        limits.note(vec![window(100.0)], 1_000);
        let used = |limits: &CodexLimits, now| limits.usage(now).windows[0].used_percent;
        assert_eq!(used(&limits, 1_000 + REFUSAL_HOLDS - 1), 100.0);
        assert_eq!(used(&limits, 1_000 + REFUSAL_HOLDS), 99.0);
        assert_eq!(limits.usage(9_000).fetched_at, 1_000);

        limits.note_chat((vec![window(50.0)], 1_000));
        assert_eq!(used(&limits, 1_001), 100.0, "the server says more");
        limits.note_chat((vec![window(60.0)], 1_002));
        assert_eq!(used(&limits, 1_003), 60.0);
        limits.note(vec![window(10.0)], 1_001);
        assert_eq!(used(&limits, 1_003), 60.0, "a slow answer");

        limits.forget(2_000);
        limits.note_chat((vec![window(70.0)], 1_999));
        assert!(limits.usage(2_001).note.is_some(), "of the account before");
        limits.note_chat((vec![window(80.0)], 2_001));
        assert_eq!(used(&limits, 2_002), 80.0);
    }

    #[test]
    fn codex_is_asked_when_its_numbers_are_old() {
        use LimitQuestion::{AfterTurn, BeforeTurn, Look, Now};
        let full = |used_percent: f64| UsageWindow {
            key: "weekly".into(),
            label: "Weekly".into(),
            used_percent,
            resets_at: None,
            scope: None,
        };
        let begin = 1_000_000;
        let mut limits = CodexLimits::default();
        assert_eq!(limits.next_question(AfterTurn, begin), Some(false));
        assert_eq!(limits.next_question(Look, begin), Some(true));
        // Nothing came of it, and every further look would start the program again.
        assert_eq!(limits.next_question(Look, begin + OLD - 1), None);
        assert_eq!(limits.next_question(Now, begin + PAUSE - 1), None);
        assert_eq!(limits.next_question(Now, begin + PAUSE), Some(true));

        limits.forget(begin);
        limits.note(vec![full(50.0)], begin);
        assert_eq!(limits.next_question(Look, begin + OLD - 1), None);
        assert_eq!(limits.next_question(BeforeTurn, begin + OLD), None);
        limits.note(vec![full(100.0)], begin);
        assert_eq!(limits.next_question(BeforeTurn, begin + OLD - 1), None);
        assert_eq!(limits.next_question(BeforeTurn, begin + OLD), Some(true));
        assert_eq!(limits.next_question(BeforeTurn, begin + OLD + 1), None);
        limits.forget(begin);
        assert_eq!(limits.next_question(Look, begin + 1), Some(true));
    }

    #[test]
    fn another_sign_in_forgets_what_codex_told_before() {
        let window = || UsageWindow {
            key: "weekly".into(),
            label: "Weekly".into(),
            used_percent: 100.0,
            resets_at: None,
            scope: None,
        };
        let mut limits = CodexLimits::default();
        limits.signed_in(50);
        limits.note(vec![window()], 100);
        limits.signed_in(50);
        assert_eq!(limits.usage(110).windows.len(), 1);
        limits.signed_in(105);
        assert!(limits.usage(110).windows.is_empty());
        // An old chat is still of the account before.
        limits.note_chat((vec![window()], 104));
        assert!(limits.usage(110).windows.is_empty());
        limits.note(vec![window()], 106);
        limits.signed_in(105);
        assert_eq!(limits.usage(110).windows.len(), 1);
    }

    #[test]
    fn codex_limits_come_from_the_end_of_the_newest_chat() {
        let dir = std::env::temp_dir().join(format!("mirk-usage-{}", uuid::Uuid::new_v4()));
        let day = dir.join("sessions/2026/12/24");
        std::fs::create_dir_all(&day).unwrap();
        let limits = |used: f64| {
            let window = serde_json::json!({"used_percent": used, "window_minutes": 300,
                "resets_at": 4_000_000_000_i64});
            let payload = serde_json::json!({"type": "token_count",
                "rate_limits": {"primary": window}});
            format!(
                "{}\n",
                serde_json::json!({"type": "event_msg", "payload": payload})
            )
        };
        let output =
            |kilobytes: usize| format!("{{\"output\": \"{}\"}}\n", "ü".repeat(kilobytes * 512));
        let write = |name: &str, age: u64, text: String| {
            let mut file = std::fs::File::create(day.join(name)).unwrap();
            std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
            let time = std::time::SystemTime::now() - Duration::from_secs(age);
            file.set_modified(time).unwrap();
        };
        let used = || limits_in_chats(&dir).map(|(windows, _)| windows[0].used_percent);
        assert_eq!(used(), None);
        write("rollout-old.jsonl", 60, limits(10.0));
        let text = [limits(1.0), output(300), limits(20.0), output(100)].concat();
        write("rollout-new.jsonl", 0, text);
        assert_eq!(used(), Some(20.0));
        write("rollout-new.jsonl", 0, limits(30.0) + &output(1000));
        assert_eq!(used(), Some(30.0));
        // Too far from the end: the chat before has to do.
        write("rollout-new.jsonl", 0, limits(40.0) + &output(5000));
        assert_eq!(used(), Some(10.0));
        // A line without a time counts as old as its file.
        let told_at = limits_in_chats(&dir).unwrap().1;
        let age = Utc::now().timestamp() - told_at;
        assert!((59..120).contains(&age), "{age}");
        write("rollout-old.jsonl", 60, limits(50.0) + &output(300));
        assert_eq!(used(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detects_limit_errors_including_claude_weekly_limit_and_morse_balance() {
        // 2026-12-18T00:00:00Z => 03:00 in Etc/GMT-3 (UTC+3), so 5am Etc/GMT-3 is 02:00Z (+7200s)
        let now = DateTime::parse_from_rfc3339("2026-12-18T00:00:00Z")
            .unwrap()
            .timestamp();
        let exact_agy_claude_err = "Antigravity SDK error: Claude Code returned an error: You've hit your weekly limit · resets 5am (Etc/GMT-3) · out of usage credits";
        assert_eq!(
            detect_limit_error(exact_agy_claude_err, now),
            Some(now + 7200)
        );

        assert_eq!(
            detect_limit_error("Claude AI usage limit reached|1900007200", 1_900_000_000),
            Some(1_900_007_200)
        );
        assert_eq!(
            detect_limit_error("Rate limit hit, try again in 30 minutes", now),
            Some(now + 1800)
        );
        assert!(detect_limit_error(
            "Morse usage limit reached (insufficient_balance): Out of usage credits",
            now
        )
        .is_some());
        assert!(detect_limit_error("RESOURCE_EXHAUSTED: quota", now).is_some());
        for (wait, secs) in [
            ("62.5s", 63),
            ("1h30m", 5_400),
            ("2 hours", 7_200),
            ("37 minutes.", 2_220),
            ("250ms", 15),
            ("3 days", 259_200),
        ] {
            let text = format!("Rate limit reached, please try again in {wait}");
            assert_eq!(detect_limit_error(&text, now), Some(now + secs), "{wait}");
        }
        assert!(detect_limit_error("Here is your refactored function", now).is_none());
        let cap =
            "You hit your spend cap set in your workspace. Increase your spend cap to continue.";
        assert_eq!(detect_limit_error(cap, now), Some(now + 3600));
    }

    #[test]
    fn a_reset_time_is_told_or_unknown() {
        let here = |y, m, d, hour| {
            let time = Local.with_ymd_and_hms(y, m, d, hour, 0, 0);
            time.single().unwrap().timestamp()
        };
        let noon = here(2026, 12, 31, 12);
        let codex = "You've hit your usage limit. Upgrade to Pro, or try again at";
        for (text, expected) in [
            (format!("{codex} 9:00 PM."), here(2026, 12, 31, 21)),
            (format!("{codex} 9:00 AM."), here(2027, 1, 1, 9)),
            (format!("{codex} 12:00 AM."), here(2027, 1, 1, 0)),
            (format!("{codex} Jan 3rd, 2027 9:00 PM."), here(2027, 1, 3, 21)),
            (format!("{codex} Feb 21st, 2027 1:00 AM."), here(2027, 2, 21, 1)),
            ("Your quota will reset after 2s.".to_string(), noon + 15),
            (
                "You have exhausted your capacity on this model. Your quota will reset after 4h42m9s."
                    .to_string(),
                noon + 4 * 3600 + 42 * 60 + 9,
            ),
        ] {
            assert_eq!(limit_reset_told(&text, noon), Some(expected), "{text}");
            assert_eq!(detect_limit_error(&text, noon), Some(expected), "{text}");
        }
        for text in [
            "RESOURCE_EXHAUSTED: quota",
            "You've hit your usage limit. Try again at Jan 3rd, 2020 9:00 PM.",
            "You've hit your usage limit. Try again at some time.",
            "You've hit your usage limit. Try again at",
        ] {
            assert_eq!(limit_reset_told(text, noon), None, "{text}");
            assert_eq!(detect_limit_error(text, noon), Some(noon + 3600), "{text}");
        }
    }

    fn report(provider_id: ProviderId, models: &[&str]) -> ProviderProbeReport {
        use crate::model_discovery::{DiscoveredModel, ModelSource, RunnableVia};
        let model = |id: &&str| DiscoveredModel::new(id, id, ModelSource::Live, RunnableVia::Cli);
        let models: Vec<_> = models.iter().map(model).collect();
        ProviderProbeReport {
            provider_id,
            company_name: String::new(),
            sdk_label: String::new(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: None,
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: crate::providers::specs_from_discovered(provider_id, &models),
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        }
    }

    const AGY_MODELS: [&str; 5] = [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "gpt-oss-120b",
        "gemini-3.1-pro",
        "gemini-3-flash",
    ];

    #[test]
    fn a_refusal_counts_for_the_models_that_share_the_limit() {
        let claude = report(
            ProviderId::ClaudeCode,
            &["claude-opus-4-8", "claude-sonnet-5"],
        );
        let mut agy = report(ProviderId::Antigravity, &AGY_MODELS);
        let codex = report(ProviderId::OpenAiCodex, &["gpt-6", "gpt-6-mini"]);
        let gemini = report(
            ProviderId::GoogleGemini,
            &["gemini-3-pro", "gemini-3-flash"],
        );
        let morse = report(ProviderId::MorseApi, &["carbon", "steel"]);
        let refused =
            |agy: &ProviderProbeReport, of: &ProviderProbeReport, place: usize, text: &str| {
                let all = [&claude, agy, &codex, &gemini, &morse].map(Clone::clone);
                refused_slugs(&all, of, &of.models[place], text).join(" ")
            };
        let weekly = "You've hit your weekly limit";
        let all_of_claude = "claude-opus-4-8 claude-sonnet-5";
        assert_eq!(refused(&agy, &claude, 0, weekly), all_of_claude);
        let sonnet = "You've hit your Sonnet limit";
        assert_eq!(refused(&agy, &claude, 1, sonnet), "claude-sonnet-5");

        let exhausted = "RESOURCE_EXHAUSTED: quota";
        let no_gemini = "agy-claude-opus-4-6 agy-claude-sonnet-4-6 agy-gpt-oss-120b";
        assert_eq!(refused(&agy, &agy, 0, exhausted), no_gemini);
        assert_eq!(refused(&agy, &agy, 2, exhausted), no_gemini);
        assert_eq!(refused(&agy, &agy, 3, exhausted), "agy-gemini-3-1-pro");
        agy.auth_detail = ANTIGRAVITY_TOO_OLD.to_string();
        let both = format!("{all_of_claude} agy-claude-opus-4-6 agy-claude-sonnet-4-6");
        assert_eq!(refused(&agy, &agy, 0, weekly), both);
        assert_eq!(refused(&agy, &claude, 0, weekly), both);
        assert_eq!(refused(&agy, &agy, 3, exhausted), "agy-gemini-3-1-pro");

        let limit = "You've hit your usage limit";
        let all_of_codex = "codex-gpt-6 codex-gpt-6-mini";
        assert_eq!(refused(&agy, &codex, 0, limit), all_of_codex);
        let mini =
            format!("{limit} for GPT-6-mini. Switch to another model now, or try again later.");
        assert_eq!(refused(&agy, &codex, 1, &mini), "codex-gpt-6-mini");
        assert_eq!(
            refused(&agy, &codex, 0, &mini),
            "codex-gpt-6-mini codex-gpt-6"
        );
        let unknown = format!("{limit} for the reserve.");
        assert_eq!(refused(&agy, &codex, 0, &unknown), "codex-gpt-6");

        assert_eq!(refused(&agy, &gemini, 0, exhausted), "gemini-3-pro");
        assert_eq!(refused(&agy, &morse, 0, "rate limit"), "morse-carbon");
        let empty = "Morse usage limit reached (insufficient_balance)";
        assert_eq!(refused(&agy, &morse, 0, empty), "morse-carbon morse-steel");
    }

    #[test]
    fn the_limits_of_claude_code_stop_antigravity_only_when_it_answers_there() {
        let mut agy_rep = report(ProviderId::Antigravity, &AGY_MODELS);
        let mut cu = ProviderUsage::empty(ProviderId::ClaudeCode, "claude_code");
        cu.fetched_at = 1_900_000_000;
        cu.windows.push(UsageWindow {
            key: "seven_day".into(),
            label: "Weekly".into(),
            used_percent: 100.0,
            resets_at: Some(2_000_000_000),
            scope: None,
        });

        let status_at = |rep: &ProviderProbeReport, now: i64| {
            let (reports, usage) = (std::slice::from_ref(rep), std::slice::from_ref(&cu));
            compute_model_limit_status(reports, usage, &HashMap::new(), now)
        };
        let status = |rep: &ProviderProbeReport| status_at(rep, cu.fetched_at);
        let own = status(&agy_rep);
        assert_eq!(own.len(), AGY_MODELS.len());
        assert!(own
            .values()
            .all(|s| !s.exhausted && s.remaining_pct.is_none()));

        agy_rep.auth_detail = ANTIGRAVITY_TOO_OLD.to_string();
        let st = status(&agy_rep);
        assert!(st["agy-claude-sonnet-4-6"].exhausted);
        assert_eq!(st["agy-claude-sonnet-4-6"].remaining_pct, Some(0.0));
        assert!(st["agy-claude-opus-4-6"].exhausted);
        assert!(!st["agy-gemini-3-1-pro"].exhausted);
        // After an hour a message may try it again, also when nothing new was told.
        let st = status_at(&agy_rep, cu.fetched_at + REFUSAL_HOLDS);
        assert!(!st["agy-claude-opus-4-6"].exhausted);
    }

    #[tokio::test]
    async fn antigravity_shows_no_number_that_it_did_not_tell() {
        let agy = report(ProviderId::Antigravity, &AGY_MODELS);
        let usage = fetch_provider_usage(&[agy]).await;
        assert!(usage[0].windows.is_empty() && usage[0].note.is_some());
    }

    #[test]
    fn balance_checks_can_be_disabled_by_env_value() {
        assert!(balance_checks_disabled(Some("off")));
        assert!(balance_checks_disabled(Some(" FALSE ")));
        assert!(balance_checks_disabled(Some("0")));
        assert!(!balance_checks_disabled(Some("on")));
        assert!(!balance_checks_disabled(None));
    }
}
