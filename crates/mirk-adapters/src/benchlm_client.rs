use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use mirk_core::benchlm::{
    embedded_benchlm_catalog, parse_context_window, slugify_model_name, BenchLmLeaderboardPayload,
    BenchLmModelProfile,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

pub const BENCHLM_LEADERBOARD_URL: &str = "https://benchlm.ai/api/data/leaderboard?limit=200";
pub const BENCHLM_PRICING_URL: &str = "https://benchlm.ai/api/data/pricing?limit=200";
pub const BENCHLM_ATTRIBUTION: &str = "Data from BenchLM.ai (https://benchlm.ai)";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PricingPayload {
    models: Vec<PricingRow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PricingRow {
    model: String,
    input_price: Option<f64>,
    output_price: Option<f64>,
    context_window: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchLmSnapshot {
    pub attribution: String,
    pub source_last_updated: String,
    pub synced_at: DateTime<Utc>,
    pub models: Vec<BenchLmModelProfile>,
}

impl BenchLmSnapshot {
    pub fn embedded_default() -> Self {
        Self {
            attribution: BENCHLM_ATTRIBUTION.to_string(),
            source_last_updated: "December 4, 2026".to_string(),
            synced_at: Utc::now(),
            models: embedded_benchlm_catalog(),
        }
    }

    pub fn is_fresh_within_24h(&self) -> bool {
        Utc::now().signed_duration_since(self.synced_at) < Duration::hours(24)
    }
}

/// Synchronizes live 8-axis model benchmarks, 90% confidence intervals, context windows,
/// and API token prices from `https://benchlm.ai`, caching locally for 24 hours as recommended by BenchLM.
#[derive(Clone)]
pub struct BenchLmSyncClient {
    http: reqwest::Client,
    api_key: Option<String>,
}

impl Default for BenchLmSyncClient {
    fn default() -> Self {
        Self::new(std::env::var("BENCHLM_API_KEY").ok())
    }
}

impl BenchLmSyncClient {
    pub fn new(api_key: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("mirk-router/0.1 (+https://github.com/wapisocom/mirk)")
            .connect_timeout(std::time::Duration::from_millis(1500))
            .timeout(std::time::Duration::from_millis(2500))
            .build()
            .unwrap_or_default();
        Self { http, api_key }
    }

    /// Loads cached snapshot if `< 24h` old; otherwise fetches live from `benchlm.ai` and updates cache.
    /// Gracefully falls back to cached/embedded December 2026 snapshot if offline.
    pub async fn load_or_sync(&self, cache_file: &Path, force_refresh: bool) -> BenchLmSnapshot {
        if !force_refresh {
            if let Ok(raw) = std::fs::read_to_string(cache_file) {
                if let Ok(snap) = serde_json::from_str::<BenchLmSnapshot>(&raw) {
                    if snap.is_fresh_within_24h() && !snap.models.is_empty() {
                        return snap;
                    }
                }
            }
        }

        match self.fetch_live_snapshot().await {
            Ok(snap) => {
                if let Some(parent) = cache_file.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Ok(json) = serde_json::to_string_pretty(&snap) {
                    let _ = std::fs::write(cache_file, json);
                }
                snap
            }
            Err(_) => {
                if let Ok(raw) = std::fs::read_to_string(cache_file) {
                    if let Ok(snap) = serde_json::from_str::<BenchLmSnapshot>(&raw) {
                        if !snap.models.is_empty() {
                            return snap;
                        }
                    }
                }
                BenchLmSnapshot::embedded_default()
            }
        }
    }

    pub async fn fetch_live_snapshot(&self) -> Result<BenchLmSnapshot> {
        let mut lb_req = self.http.get(BENCHLM_LEADERBOARD_URL);
        if let Some(ref key) = self.api_key {
            lb_req = lb_req.bearer_auth(key);
        }
        let lb_text = lb_req
            .send()
            .await
            .context("Failed to reach benchlm.ai leaderboard endpoint")?
            .error_for_status()?
            .text()
            .await?;

        let pricing_text = match self.http.get(BENCHLM_PRICING_URL).send().await {
            Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
            _ => None,
        };

        Self::parse_and_merge(&lb_text, pricing_text.as_deref())
    }

    pub fn parse_and_merge(
        leaderboard_json: &str,
        pricing_json: Option<&str>,
    ) -> Result<BenchLmSnapshot> {
        let lb: BenchLmLeaderboardPayload = serde_json::from_str(leaderboard_json)
            .context("Failed to parse BenchLM leaderboard JSON")?;

        let mut price_map: HashMap<String, PricingRow> = HashMap::new();
        if let Some(pjson) = pricing_json {
            if let Ok(pp) = serde_json::from_str::<PricingPayload>(pjson) {
                for row in pp.models {
                    price_map.insert(slugify_model_name(&row.model), row);
                }
            }
        }

        let mut models: Vec<BenchLmModelProfile> = lb
            .models
            .into_iter()
            .map(|row| {
                let mut profile = row.into_profile();
                if let Some(pr) = price_map.get(&profile.slug) {
                    if let Some(inp) = pr.input_price {
                        profile.input_price_per_m = inp;
                        profile.cached_input_price_per_m = (inp * 0.15).max(0.0);
                    }
                    if let Some(outp) = pr.output_price {
                        profile.output_price_per_m = outp;
                    }
                    if let Some(ref cw) = pr.context_window {
                        profile.context_window_tokens = parse_context_window(cw);
                    }
                }
                profile
            })
            .collect();

        // Always keep at least one zero-cost local Ollama profile available for offline/local steps
        if !models
            .iter()
            .any(|m| m.engine_family == mirk_core::EngineId::LocalLlm)
        {
            if let Some(local_default) = embedded_benchlm_catalog()
                .into_iter()
                .find(|m| m.engine_family == mirk_core::EngineId::LocalLlm)
            {
                models.push(local_default);
            }
        }

        Ok(BenchLmSnapshot {
            attribution: BENCHLM_ATTRIBUTION.to_string(),
            source_last_updated: lb
                .last_updated
                .unwrap_or_else(|| Utc::now().date_naive().to_string()),
            synced_at: Utc::now(),
            models,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_benchlm_leaderboard_and_pricing_json() {
        let lb_json = r#"{
            "lastUpdated": "December 4, 2026",
            "models": [
                {
                    "rank": 1,
                    "model": "Claude Fable 5.2",
                    "creator": "Anthropic",
                    "sourceType": "Proprietary",
                    "overallScore": 93.2,
                    "interval90": [88.5, 98.0],
                    "categoryScores": {
                        "agentic": 92.7,
                        "coding": 92.3,
                        "reasoning": 93.6,
                        "multimodalGrounded": 87.0,
                        "knowledge": 92.4,
                        "multilingual": 87.7,
                        "instructionFollowing": 87.6,
                        "math": 87.2
                    },
                    "inputPrice": 8.0,
                    "outputPrice": 40.0
                }
            ]
        }"#;

        let pricing_json = r#"{
            "lastUpdated": "December 4, 2026",
            "models": [
                {
                    "model": "Claude Fable 5.2",
                    "creator": "Anthropic",
                    "inputPrice": 7.5,
                    "outputPrice": 38.0,
                    "contextWindow": "1M",
                    "sourceType": "Proprietary"
                }
            ]
        }"#;

        let snap = BenchLmSyncClient::parse_and_merge(lb_json, Some(pricing_json)).unwrap();
        assert_eq!(snap.source_last_updated, "December 4, 2026");
        let m = &snap.models[0];
        assert_eq!(m.slug, "claude-fable-5-2");
        assert_eq!(m.input_price_per_m, 7.5);
        assert_eq!(m.output_price_per_m, 38.0);
        assert_eq!(m.context_window_tokens, 1_000_000);
        assert_eq!(m.categories.coding, Some(92.3));
    }
}
