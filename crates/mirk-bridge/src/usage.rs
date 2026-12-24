//! Real usage / rate-limit information for connected company SDKs (no API keys).
//!
//! * Claude Code  → `GET https://api.anthropic.com/api/oauth/usage` with the local OAuth token
//!   (`~/.claude/.credentials.json`), 5-hour + weekly windows.
//! * OpenAI Codex → newest `~/.codex/sessions/**/rollout-*.jsonl` `token_count.rate_limits`.
//! * Gemini CLI   → `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota` (best effort,
//!   only while the cached OAuth access token is still valid; never refreshes tokens).
//! * Antigravity  → inherits live quotas from the underlying Claude Code & Gemini CLI runtimes
//!   plus runtime limit detection.
//! * Ollama       → local, unlimited.

use crate::providers::{ProviderId, ProviderProbeReport};
use chrono::{DateTime, FixedOffset, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

/// Parses the Claude OAuth usage payload (`five_hour`, `seven_day`, `seven_day_opus`, ...).
pub fn parse_claude_usage_payload(val: &Value) -> Vec<UsageWindow> {
    let specs: [(&str, &str, Option<&str>); 4] = [
        ("five_hour", "5h", None),
        ("seven_day", "Weekly", None),
        ("seven_day_opus", "Weekly · Opus", Some("opus")),
        ("seven_day_sonnet", "Weekly · Sonnet", Some("sonnet")),
    ];
    let mut out = Vec::new();
    for (key, label, scope) in specs {
        let Some(w) = val.get(key).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = w.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        out.push(UsageWindow {
            key: key.to_string(),
            label: label.to_string(),
            used_percent: used.clamp(0.0, 100.0),
            resets_at: w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_iso_to_unix),
            scope: scope.map(str::to_string),
        });
    }
    out
}

async fn fetch_claude_usage(home: &Path) -> ProviderUsage {
    let mut usage = ProviderUsage::empty(ProviderId::ClaudeCode, "claude_oauth_usage");
    let creds_path = home.join(".claude").join(".credentials.json");
    let Some(creds) = std::fs::read_to_string(&creds_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    else {
        usage.note = Some("Could not read Claude OAuth credentials".to_string());
        return usage;
    };
    let oauth = creds.get("claudeAiOauth").unwrap_or(&Value::Null);
    let Some(token) = oauth.get("accessToken").and_then(Value::as_str) else {
        usage.note = Some("Could not read Claude OAuth credentials".to_string());
        return usage;
    };
    if let Some(exp_ms) = oauth.get("expiresAt").and_then(Value::as_i64) {
        if exp_ms / 1000 <= Utc::now().timestamp() {
            usage.note =
                Some("Claude session token needs a refresh (run Claude Code once)".to_string());
            return usage;
        }
    }
    let Some(client) = http_client() else {
        return usage;
    };
    match client
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(val) = resp.json::<Value>().await {
                usage.windows = parse_claude_usage_payload(&val);
            }
        }
        Ok(resp) => {
            usage.note = Some(format!(
                "Claude usage service responded: HTTP {}",
                resp.status().as_u16()
            ));
        }
        Err(_) => {
            usage.note = Some("Could not reach the Claude usage service".to_string());
        }
    }
    usage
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
        let Some(mut used) = w.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = w.get("window_minutes").and_then(Value::as_i64).unwrap_or(0);
        let resets_at = w.get("resets_at").and_then(Value::as_i64).or_else(|| {
            w.get("resets_in_seconds")
                .and_then(Value::as_i64)
                .map(|s| event_ts + s)
        });
        if let Some(r) = resets_at {
            if r <= now {
                used = 0.0; // window already rolled over since the last recorded turn
            }
        }
        out.push(UsageWindow {
            key: if minutes >= 10_000 {
                "weekly".to_string()
            } else {
                format!("{key}_{minutes}m")
            },
            label: codex_window_label(minutes),
            used_percent: used.clamp(0.0, 100.0),
            resets_at: resets_at.filter(|r| *r > now),
            scope: None,
        });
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

/* ------------------------------ Gemini ------------------------------ */

/// Parses `retrieveUserQuota` buckets into `model_id → (remaining %, reset)`.
pub fn parse_gemini_quota_buckets(val: &Value) -> Vec<(String, f64, Option<i64>)> {
    let mut out = Vec::new();
    for b in val
        .get("buckets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(model) = b.get("modelId").and_then(Value::as_str) else {
            continue;
        };
        let Some(frac) = b.get("remainingFraction").and_then(Value::as_f64) else {
            continue;
        };
        let reset = b
            .get("resetTime")
            .and_then(Value::as_str)
            .and_then(parse_iso_to_unix);
        out.push((model.to_string(), (frac * 100.0).clamp(0.0, 100.0), reset));
    }
    out
}

async fn fetch_gemini_usage(home: &Path) -> ProviderUsage {
    let mut usage = ProviderUsage::empty(ProviderId::GoogleGemini, "gemini_code_assist_quota");
    let creds = std::fs::read_to_string(home.join(".gemini").join("oauth_creds.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let Some(creds) = creds else {
        usage.note = Some("Could not read Gemini OAuth credentials".to_string());
        return usage;
    };
    let Some(token) = creds.get("access_token").and_then(Value::as_str) else {
        usage.note = Some("Could not read Gemini OAuth credentials".to_string());
        return usage;
    };
    let expiry_ms = creds
        .get("expiry_date")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if expiry_ms / 1000 <= Utc::now().timestamp() {
        usage.note = Some("Run the Gemini CLI once to see limits".to_string());
        return usage;
    }
    let Some(client) = http_client() else {
        return usage;
    };
    let base = "https://cloudcode-pa.googleapis.com/v1internal";
    let project = match client
        .post(format!("{base}:loadCodeAssist"))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "metadata": {
                "ideType": "IDE_UNSPECIFIED",
                "platform": "PLATFORM_UNSPECIFIED",
                "pluginType": "GEMINI"
            }
        }))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.ok().and_then(|v| {
            let p = v.get("cloudaicompanionProject")?;
            p.as_str()
                .map(str::to_string)
                .or_else(|| p.get("id").and_then(Value::as_str).map(str::to_string))
        }),
        _ => None,
    };
    let body = match &project {
        Some(p) => serde_json::json!({ "project": p }),
        None => serde_json::json!({}),
    };
    match client
        .post(format!("{base}:retrieveUserQuota"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            if let Ok(val) = r.json::<Value>().await {
                for (model, remaining, reset) in parse_gemini_quota_buckets(&val) {
                    let entry = usage.model_remaining.entry(model.clone()).or_insert(100.0);
                    if remaining < *entry {
                        *entry = remaining;
                    }
                    if let Some(rs) = reset {
                        usage.model_resets.insert(model, rs);
                    }
                }
            }
        }
        _ => {
            usage.note = Some("Could not reach the Gemini quota service".to_string());
        }
    }
    usage
}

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

/// Fetches real usage information for every ready provider (and propagates underlying Claude /
/// Gemini CLI quotas onto Antigravity so exhausted accounts are skipped automatically on startup).
pub async fn fetch_provider_usage(reports: &[ProviderProbeReport]) -> Vec<ProviderUsage> {
    let home = home_dir();
    let network_checks =
        !network_usage_checks_disabled(std::env::var("MIRK_USAGE_CHECKS").ok().as_deref());

    let need_claude = reports.iter().any(|r| {
        r.ready
            && matches!(
                r.provider_id,
                ProviderId::ClaudeCode | ProviderId::Antigravity
            )
    });
    let need_gemini = reports.iter().any(|r| {
        r.ready
            && matches!(
                r.provider_id,
                ProviderId::GoogleGemini | ProviderId::Antigravity
            )
    });

    let claude_shared = if need_claude && network_checks {
        Some(fetch_claude_usage(&home).await)
    } else {
        None
    };
    let gemini_shared = if need_gemini && network_checks {
        Some(fetch_gemini_usage(&home).await)
    } else {
        None
    };

    let mut out = Vec::new();
    for rep in reports.iter().filter(|r| r.ready) {
        let u = match rep.provider_id {
            // These two read another tool's OAuth token and call an undocumented provider
            // endpoint with it; `MIRK_USAGE_CHECKS=off` switches that off entirely.
            ProviderId::ClaudeCode | ProviderId::GoogleGemini if !network_checks => {
                let mut u = ProviderUsage::empty(rep.provider_id, "disabled");
                u.note = Some("Usage checks are disabled (MIRK_USAGE_CHECKS=off)".to_string());
                u
            }
            ProviderId::ClaudeCode => claude_shared.clone().unwrap_or_else(|| {
                ProviderUsage::empty(ProviderId::ClaudeCode, "claude_oauth_usage")
            }),
            ProviderId::OpenAiCodex => {
                let home = home.to_path_buf();
                let codex_home = std::env::var_os("CODEX_HOME")
                    .map_or_else(|| home.join(".codex"), PathBuf::from);
                tokio::task::spawn_blocking(move || fetch_codex_usage(&codex_home))
                    .await
                    .unwrap_or_else(|_| {
                        ProviderUsage::empty(ProviderId::OpenAiCodex, "codex_rollout")
                    })
            }
            ProviderId::GoogleGemini => gemini_shared
                .clone()
                .unwrap_or_else(|| ProviderUsage::empty(ProviderId::GoogleGemini, "gemini_quota")),
            ProviderId::MorseApi => {
                if network_checks {
                    fetch_morse_usage(&home).await
                } else {
                    ProviderUsage::empty(ProviderId::MorseApi, "disabled")
                }
            }
            ProviderId::OllamaLocal => {
                let mut u = ProviderUsage::empty(ProviderId::OllamaLocal, "local");
                u.unlimited = true;
                u.note = Some("Local model · no limit".to_string());
                u
            }
            ProviderId::Antigravity => {
                let mut u = ProviderUsage::empty(ProviderId::Antigravity, "shared_sdk_quota");
                if let Some(cu) = &claude_shared {
                    for w in &cu.windows {
                        let mut scoped = w.clone();
                        scoped.scope = Some(match &w.scope {
                            Some(s) => s.clone(),
                            None => "claude".to_string(),
                        });
                        u.windows.push(scoped);
                    }
                }
                if let Some(gu) = &gemini_shared {
                    u.model_remaining.extend(gu.model_remaining.clone());
                    u.model_resets.extend(gu.model_resets.clone());
                }
                if u.windows.is_empty() && u.model_remaining.is_empty() {
                    u.note = Some("Synced with local SDK quotas".to_string());
                }
                u
            }
        };
        out.push(u);
    }
    out
}

/* --------------------------- Runtime detection --------------------------- */

/// `MIRK_USAGE_CHECKS=off|0|false|no|disabled` opts out of the network usage checks that reuse
/// the Claude / Gemini CLI OAuth tokens.
fn network_usage_checks_disabled(value: Option<&str>) -> bool {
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

    #[test]
    fn parses_claude_usage_windows() {
        let v: Value = serde_json::json!({
            "five_hour": {"utilization": 33.0, "resets_at": "2030-01-01T10:00:00Z"},
            "seven_day": {"utilization": 100.0, "resets_at": "2030-01-03T10:00:00Z"},
            "seven_day_opus": null
        });
        let w = parse_claude_usage_payload(&v);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].key, "five_hour");
        assert!((w[0].used_percent - 33.0).abs() < f64::EPSILON);
        assert!(w[1].resets_at.is_some());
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
        let mut cu = ProviderUsage::empty(ProviderId::ClaudeCode, "claude_oauth_usage");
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
    fn parses_gemini_buckets() {
        let v = serde_json::json!({"buckets":[
            {"modelId":"gemini-2.5-pro","tokenType":"REQUESTS","remainingFraction":0.0,"resetTime":"2030-01-01T00:00:00Z"},
            {"modelId":"gemini-2.5-flash","tokenType":"REQUESTS","remainingFraction":0.62}
        ]});
        let b = parse_gemini_quota_buckets(&v);
        assert_eq!(b.len(), 2);
        assert!(b[0].1.abs() < f64::EPSILON);
        assert!((b[1].1 - 62.0).abs() < 1e-9);
    }

    #[test]
    fn usage_checks_can_be_disabled_by_env_value() {
        assert!(network_usage_checks_disabled(Some("off")));
        assert!(network_usage_checks_disabled(Some(" FALSE ")));
        assert!(network_usage_checks_disabled(Some("0")));
        assert!(!network_usage_checks_disabled(Some("on")));
        assert!(!network_usage_checks_disabled(None));
    }
}
