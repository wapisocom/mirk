//! What is left of the usage limits, as the tools tell it themselves. Mirk reads no sign-in of a tool
//! for this and asks no provider in its name.
//!
//! * Claude Code: `rate_limit_event` in its own chats, kept until the window is over.
//! * OpenAI Codex: the newest `~/.codex/sessions/**/rollout-*.jsonl`, `token_count.rate_limits`.
//! * Antigravity: its Claude models share the limits of Claude Code.
//! * Gemini CLI: does not tell. A limit is known once a message was refused for it.
//! * Morse: the balance, with the key that the person gave to Mirk.
//! * Ollama: local, no limit.

use crate::auth_detect::{self, AuthEnv};
use crate::providers::{ProviderId, ProviderProbeReport};
use chrono::{DateTime, FixedOffset, Local, TimeZone, Utc};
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
    /// As it is `now`: after its end nothing is used yet.
    fn at(mut self, now: i64) -> Self {
        if self.resets_at.is_some_and(|end| end <= now) {
            self.used_percent = 0.0;
            self.resets_at = None;
        }
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub provider_id: ProviderId,
    pub windows: Vec<UsageWindow>,
    /// `api_model_id` → remaining percent (0-100) for per-model quotas (Gemini).
    pub model_remaining: HashMap<String, f64>,
    /// `api_model_id` → reset time (unix seconds) for per-model quotas.
    pub model_resets: HashMap<String, i64>,
    /// Live credit balance in USD when reported by a prepaid API key (`GET /v1/key` on Morse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    pub source: String,
    pub unlimited: bool,
    pub note: Option<String>,
    pub fetched_at: i64,
}

impl ProviderUsage {
    fn empty(provider_id: ProviderId, source: &str) -> Self {
        Self {
            provider_id,
            windows: Vec::new(),
            model_remaining: HashMap::new(),
            model_resets: HashMap::new(),
            balance_usd: None,
            source: source.to_string(),
            unlimited: false,
            note: None,
            fetched_at: Utc::now().timestamp(),
        }
    }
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

/// Shown for a window that is full although Claude has not refused, or not lately: Mirk leaves out
/// what is used up, and then nobody would ask Claude again.
const ALMOST_FULL: f64 = 99.0;
/// A refusal can end before its window does, with another plan or usage credits. So after this time, in
/// seconds, a message may find out.
pub const CLAUDE_REFUSAL_HOLDS: i64 = 3600;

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
        // What is used of the next window, e.g. in a terminal, nobody has told.
        let lasts = |told: &&ToldWindow| told.window.resets_at.is_none_or(|end| end > now);
        for told in self.windows.iter().filter(lasts) {
            let mut window = told.window.clone();
            if now - told.told_at >= CLAUDE_REFUSAL_HOLDS {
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

/// Extracts rate-limit windows from one Codex rollout JSONL line, if present.
pub fn parse_codex_rate_limits_line(line: &str, now: i64) -> Option<Vec<UsageWindow>> {
    let val: Value = serde_json::from_str(line).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = val.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let limits = payload.get("rate_limits").filter(|v| v.is_object())?;
    let event_ts = val
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_iso_to_unix)
        .unwrap_or(now);
    let mut out = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(w) = limits.get(key).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = w.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = w.get("window_minutes").and_then(Value::as_i64).unwrap_or(0);
        let resets_at = w.get("resets_at").and_then(Value::as_i64).or_else(|| {
            w.get("resets_in_seconds")
                .and_then(Value::as_i64)
                .map(|s| event_ts + s)
        });
        let window = UsageWindow {
            key: if minutes >= 10_000 {
                "weekly".to_string()
            } else {
                format!("{key}_{minutes}m")
            },
            label: codex_window_label(minutes),
            used_percent: used.clamp(0.0, 100.0),
            resets_at,
            scope: None,
        };
        out.push(window.at(now));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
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

fn codex_limits(path: &Path, limit: u64, now: i64) -> Option<Vec<UsageWindow>> {
    let end = read_end(path, limit).ok()?;
    end.lines()
        .rev()
        .filter(|line| line.contains("rate_limits"))
        .find_map(|line| parse_codex_rate_limits_line(line, now))
}

fn fetch_codex_usage(codex_home: &Path) -> ProviderUsage {
    let mut usage = ProviderUsage::empty(ProviderId::OpenAiCodex, "codex_rollout");
    let mut files = Vec::new();
    collect_rollout_files(&codex_home.join("sessions"), 4, &mut files);
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let now = Utc::now().timestamp();
    for (place, (_, path)) in files.into_iter().take(10).enumerate() {
        let mut found = codex_limits(&path, CHAT_END, now);
        if found.is_none() && place == 0 {
            found = codex_limits(&path, LONG_CHAT_END, now);
        }
        if let Some(windows) = found {
            usage.windows = windows;
            return usage;
        }
    }
    usage.note = Some("No Codex limit data yet (appears after one Codex turn)".to_string());
    usage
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

/// The usage of every provider that is ready.
pub async fn fetch_provider_usage(reports: &[ProviderProbeReport]) -> Vec<ProviderUsage> {
    let home = home_dir();
    let mut out = Vec::new();
    for rep in reports.iter().filter(|r| r.ready) {
        let id = rep.provider_id;
        let usage = match id {
            ProviderId::ClaudeCode => claude_usage(),
            ProviderId::OpenAiCodex => {
                let codex_home = std::env::var_os("CODEX_HOME")
                    .map_or_else(|| home.join(".codex"), PathBuf::from);
                tokio::task::spawn_blocking(move || fetch_codex_usage(&codex_home))
                    .await
                    .unwrap_or_else(|_| ProviderUsage::empty(id, "codex_rollout"))
            }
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
                let mut usage = claude_usage();
                usage.provider_id = id;
                for window in &mut usage.windows {
                    window.scope.get_or_insert_with(|| "claude".to_string());
                }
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
    ];
    let hit_needle = NEEDLES.iter().any(|n| lower.contains(n))
        || (lower.contains("hit your ") && lower.contains(" limit"));
    if !hit_needle {
        return None;
    }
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
    // "try again in 37 minutes" / "resets in 2 hours"
    for marker in ["again in ", "resets in ", "reset in "] {
        if let Some(pos) = lower.find(marker) {
            if let Some(secs) = parse_wait_seconds(&lower[pos + marker.len()..]) {
                return Some(now + secs.max(15));
            }
        }
    }
    // "resets 5am (Etc/GMT-3)" / "resets 5:30pm (UTC+2)"
    if let Some(ts) = parse_clock_reset_ts(&lower, now) {
        return Some(ts);
    }
    Some(now + 3600)
}

/// The family of Claude models that a refusal names, e.g. in "You've hit your Fable limit". `None`: it
/// counts for all of them.
pub fn limited_claude_family(text: &str) -> Option<&'static str> {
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

/* --------------------------- Model status --------------------------- */

fn window_applies(w: &UsageWindow, haystack: &str) -> bool {
    match &w.scope {
        None => true,
        Some(s) => haystack.contains(s.as_str()),
    }
}

/// Combines fetched usage + runtime-detected limits into a per-model status map (keyed by slug).
/// `runtime` maps `model slug → (exhausted until unix secs, reason)`.
/// Also propagates Claude & Gemini quotas onto Antigravity's underlying `claude-*` / `gemini-*`
/// models so Antigravity never selects an exhausted local SDK runtime.
pub fn compute_model_limit_status(
    reports: &[ProviderProbeReport],
    usage: &[ProviderUsage],
    runtime: &HashMap<String, (i64, String)>,
    now: i64,
) -> HashMap<String, ModelLimitStatus> {
    let mut out = HashMap::new();
    let claude_usage = usage
        .iter()
        .find(|u| u.provider_id == ProviderId::ClaudeCode);
    let gemini_usage = usage
        .iter()
        .find(|u| u.provider_id == ProviderId::GoogleGemini);

    for rep in reports.iter().filter(|r| r.ready) {
        let pu = usage.iter().find(|u| u.provider_id == rep.provider_id);
        for m in &rep.models {
            let haystack = format!("{} {} {}", m.slug, m.api_model_id, m.name).to_lowercase();
            let mut remaining: Option<f64> = None;
            let mut blocking_reset: Option<i64> = None;
            let mut reason = None;

            let mut apply_pu = |u: &ProviderUsage| {
                for w in u.windows.iter().filter(|w| window_applies(w, &haystack)) {
                    if w.resets_at.map(|r| r <= now).unwrap_or(false) {
                        continue;
                    }
                    let rem = (100.0 - w.used_percent).max(0.0);
                    remaining = Some(remaining.map_or(rem, |r: f64| r.min(rem)));
                    if rem <= 0.5 {
                        blocking_reset = blocking_reset.max(w.resets_at);
                        reason = Some(format!("{} limit reached", w.label));
                    }
                }
                if let Some(rem) = u.model_remaining.get(&m.api_model_id).copied() {
                    let reset = u.model_resets.get(&m.api_model_id).copied();
                    if !reset.map(|r| r <= now).unwrap_or(false) {
                        remaining = Some(remaining.map_or(rem, |r: f64| r.min(rem)));
                        if rem <= 0.5 {
                            blocking_reset = blocking_reset.max(reset);
                            reason = Some("Model quota exhausted".to_string());
                        }
                    }
                }
            };

            if let Some(pu) = pu {
                apply_pu(pu);
            }
            if rep.provider_id == ProviderId::Antigravity {
                if haystack.contains("claude") {
                    if let Some(cu) = claude_usage {
                        apply_pu(cu);
                    }
                } else if haystack.contains("gemini") {
                    if let Some(gu) = gemini_usage {
                        apply_pu(gu);
                    }
                }
            }

            let mut exhausted = reason.is_some();
            if let Some((until, why)) = runtime.get(&m.slug) {
                if *until > now {
                    exhausted = true;
                    blocking_reset = blocking_reset.max(Some(*until));
                    reason = Some(why.clone());
                    remaining = Some(0.0);
                }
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
        assert_eq!(used(&limits, CLAUDE_REFUSAL_HOLDS)[0].1, 99.0);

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

    #[test]
    fn parses_codex_rollout_rate_limits() {
        let now = 1_900_000_000;
        let line = r#"{"timestamp":"2030-03-17T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":100.0,"window_minutes":300,"resets_at":1900003600},"secondary":{"used_percent":40.5,"window_minutes":10080,"resets_at":1900500000}}}}"#;
        let w = parse_codex_rate_limits_line(line, now).expect("windows");
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].label, "5h");
        assert_eq!(w[1].label, "Weekly");
        assert!((w[0].used_percent - 100.0).abs() < f64::EPSILON);
        // expired window resets to 0
        let w2 = parse_codex_rate_limits_line(line, 1_900_003_700).expect("windows");
        assert!(w2[0].used_percent.abs() < f64::EPSILON);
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
        let used = || {
            let windows = fetch_codex_usage(&dir).windows;
            windows.first().map(|window| window.used_percent)
        };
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
    }

    #[test]
    fn propagates_claude_weekly_exhaustion_to_antigravity_claude_models() {
        use crate::model_discovery::antigravity_fallback_models;
        use crate::providers::specs_from_discovered;

        let agy_models =
            specs_from_discovered(ProviderId::Antigravity, &antigravity_fallback_models());
        let agy_rep = ProviderProbeReport {
            provider_id: ProviderId::Antigravity,
            company_name: "Antigravity".into(),
            sdk_label: "Antigravity".into(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: None,
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: agy_models,
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        };
        let mut cu = ProviderUsage::empty(ProviderId::ClaudeCode, "claude_code");
        cu.windows.push(UsageWindow {
            key: "seven_day".into(),
            label: "Weekly".into(),
            used_percent: 100.0,
            resets_at: Some(2_000_000_000),
            scope: None,
        });

        let st = compute_model_limit_status(&[agy_rep], &[cu], &HashMap::new(), 1_900_000_000);
        assert!(st["agy-claude-sonnet-4-6"].exhausted);
        assert_eq!(st["agy-claude-sonnet-4-6"].remaining_pct, Some(0.0));
        assert!(st["agy-claude-opus-4-6"].exhausted);
        assert!(!st["agy-gemini-3-1-pro-high"].exhausted);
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
