//! Real usage / rate-limit information for connected company SDKs (no API keys).
//!
//! * Claude Code  → `GET https://api.anthropic.com/api/oauth/usage` with the local OAuth token
//!   (`~/.claude/.credentials.json`), 5-hour + weekly windows.
//! * OpenAI Codex → newest `~/.codex/sessions/**/rollout-*.jsonl` `token_count.rate_limits`.
//! * Gemini CLI   → `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota` (best effort,
//!   only while the cached OAuth access token is still valid; never refreshes tokens).
//! * Antigravity  → no public usage API; limits are learned at runtime from SDK errors.
//! * Ollama       → local, unlimited.

use crate::providers::{ProviderId, ProviderProbeReport};
use chrono::{DateTime, Utc};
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

fn fetch_codex_usage(home: &Path) -> ProviderUsage {
    let mut usage = ProviderUsage::empty(ProviderId::OpenAiCodex, "codex_rollout");
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let mut files = Vec::new();
    collect_rollout_files(&codex_home.join("sessions"), 4, &mut files);
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let now = Utc::now().timestamp();
    for (_, path) in files.into_iter().take(10) {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(windows) = raw
            .lines()
            .rev()
            .find_map(|l| parse_codex_rate_limits_line(l, now))
        {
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

/// Fetches real usage information for every ready provider.
pub async fn fetch_provider_usage(reports: &[ProviderProbeReport]) -> Vec<ProviderUsage> {
    let home = home_dir();
    let network_checks =
        !network_usage_checks_disabled(std::env::var("MIRK_USAGE_CHECKS").ok().as_deref());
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
            ProviderId::ClaudeCode => fetch_claude_usage(&home).await,
            ProviderId::OpenAiCodex => fetch_codex_usage(&home),
            ProviderId::GoogleGemini => fetch_gemini_usage(&home).await,
            ProviderId::OllamaLocal => {
                let mut u = ProviderUsage::empty(ProviderId::OllamaLocal, "local");
                u.unlimited = true;
                u.note = Some("Local model · no limit".to_string());
                u
            }
            ProviderId::Antigravity => {
                let mut u = ProviderUsage::empty(ProviderId::Antigravity, "runtime");
                u.note = Some("Limits are detected during use".to_string());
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

/// Detects a usage-limit / quota error in SDK output. Returns the reset time (unix seconds)
/// when it can be parsed, otherwise `now + 1h`.
pub fn detect_limit_error(text: &str, now: i64) -> Option<i64> {
    let lower = text.to_lowercase();
    const NEEDLES: [&str; 13] = [
        "usage limit",
        "limit reached",
        "rate limit",
        "rate_limit",
        "ratelimit",
        "quota",
        "resource_exhausted",
        "resource exhausted",
        "hit your limit",
        "too many requests",
        "429",
        "limit exceeded",
        "out of credits",
    ];
    if !NEEDLES.iter().any(|n| lower.contains(n)) {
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
            let rest = &lower[pos + marker.len()..];
            let num: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = num.parse::<i64>() {
                let unit = rest[num.len()..].trim_start();
                let secs = if unit.starts_with('h') || unit.starts_with("saat") {
                    n * 3600
                } else if unit.starts_with('d') && !unit.starts_with("dk")
                    || unit.starts_with("gün")
                {
                    n * 86_400
                } else if unit.starts_with('s') && !unit.starts_with("saat") {
                    n
                } else {
                    n * 60
                };
                return Some(now + secs.max(60));
            }
        }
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
pub fn compute_model_limit_status(
    reports: &[ProviderProbeReport],
    usage: &[ProviderUsage],
    runtime: &HashMap<String, (i64, String)>,
    now: i64,
) -> HashMap<String, ModelLimitStatus> {
    let mut out = HashMap::new();
    for rep in reports.iter().filter(|r| r.ready) {
        let pu = usage.iter().find(|u| u.provider_id == rep.provider_id);
        for m in &rep.models {
            let haystack = format!("{} {} {}", m.slug, m.api_model_id, m.name).to_lowercase();
            let mut remaining: Option<f64> = None;
            let mut blocking_reset: Option<i64> = None;
            let mut reason = None;
            if let Some(pu) = pu {
                for w in pu.windows.iter().filter(|w| window_applies(w, &haystack)) {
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
                if let Some(rem) = pu.model_remaining.get(&m.api_model_id).copied() {
                    let reset = pu.model_resets.get(&m.api_model_id).copied();
                    if !reset.map(|r| r <= now).unwrap_or(false) {
                        remaining = Some(remaining.map_or(rem, |r: f64| r.min(rem)));
                        if rem <= 0.5 {
                            blocking_reset = blocking_reset.max(reset);
                            reason = Some("Model quota exhausted".to_string());
                        }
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
    fn detects_limit_errors() {
        let now = 1_900_000_000;
        assert_eq!(
            detect_limit_error("Claude AI usage limit reached|1900007200", now),
            Some(1_900_007_200)
        );
        assert_eq!(
            detect_limit_error("Rate limit hit, try again in 30 minutes", now),
            Some(now + 1800)
        );
        assert!(detect_limit_error("RESOURCE_EXHAUSTED: quota", now).is_some());
        assert!(detect_limit_error("Here is your refactored function", now).is_none());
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
