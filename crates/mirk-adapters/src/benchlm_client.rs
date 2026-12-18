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
    /// `true` when this snapshot is NOT backed by a successful live sync (the embedded fallback,
    /// or a cache that could not be refreshed). Never persisted as `true`.
    #[serde(default)]
    pub stale: bool,
}

impl BenchLmSnapshot {
    pub fn embedded_default() -> Self {
        Self {
            attribution: BENCHLM_ATTRIBUTION.to_string(),
            source_last_updated: "December 4, 2026".to_string(),
            synced_at: Utc::now(),
            models: embedded_benchlm_catalog(),
            stale: true,
        }
    }

    pub fn is_fresh_within_24h(&self) -> bool {
        !self.stale && Utc::now().signed_duration_since(self.synced_at) < Duration::hours(24)
    }
}

/// Writes `snapshot` to `cache_file` via a temp file in the same directory followed by an atomic
/// rename, so a crash or concurrent reader never observes a half-written (corrupt) cache.
fn write_cache_atomically(cache_file: &Path, snapshot: &BenchLmSnapshot) -> Result<()> {
    use std::io::Write;
    let parent = cache_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let json = serde_json::to_string_pretty(snapshot)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        cache_file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("benchlm"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, cache_file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Synchronizes live 8-axis model benchmarks, 90% confidence intervals, context windows,
/// and API token prices from `https://benchlm.ai`, caching locally for 24 hours as recommended by BenchLM.
#[derive(Clone)]
pub struct BenchLmSyncClient {
    http: reqwest::Client,
    api_key: Option<String>,
    leaderboard_url: String,
    pricing_url: String,
}

impl Default for BenchLmSyncClient {
    fn default() -> Self {
        Self::new(std::env::var("BENCHLM_API_KEY").ok())
    }
}

impl BenchLmSyncClient {
    pub fn new(api_key: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("mirk-router/0.5 (+https://github.com/wapisocom/mirk)")
            .connect_timeout(std::time::Duration::from_millis(4000))
            .timeout(std::time::Duration::from_millis(14000))
            .build()
            .unwrap_or_default();
        Self {
            http,
            api_key,
            leaderboard_url: BENCHLM_LEADERBOARD_URL.to_string(),
            pricing_url: BENCHLM_PRICING_URL.to_string(),
        }
    }

    /// Overrides the leaderboard/pricing endpoints (mirrors, tests).
    pub fn with_endpoints(
        mut self,
        leaderboard_url: impl Into<String>,
        pricing_url: impl Into<String>,
    ) -> Self {
        self.leaderboard_url = leaderboard_url.into();
        self.pricing_url = pricing_url.into();
        self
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
                // Best effort: a failed cache write must never break the sync result.
                let _ = write_cache_atomically(cache_file, &snap);
                snap
            }
            Err(_) => {
                if let Ok(raw) = std::fs::read_to_string(cache_file) {
                    if let Ok(mut snap) = serde_json::from_str::<BenchLmSnapshot>(&raw) {
                        if !snap.models.is_empty() {
                            // Served past its freshness window because the live sync failed.
                            snap.stale = true;
                            return snap;
                        }
                    }
                }
                BenchLmSnapshot::embedded_default()
            }
        }
    }

    pub async fn fetch_live_snapshot(&self) -> Result<BenchLmSnapshot> {
        let mut lb_req = self.http.get(&self.leaderboard_url);
        let mut pr_req = self.http.get(&self.pricing_url);
        if let Some(ref key) = self.api_key {
            lb_req = lb_req.bearer_auth(key);
            pr_req = pr_req.bearer_auth(key);
        }
        let lb_text = lb_req
            .send()
            .await
            .context("Failed to reach benchlm.ai leaderboard endpoint")?
            .error_for_status()?
            .text()
            .await?;

        let pricing_text = match pr_req.send().await {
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
        // An empty/garbage leaderboard must never overwrite a good cache (the local Ollama
        // profile appended below would otherwise make the empty result look valid).
        if lb.models.is_empty() {
            anyhow::bail!("BenchLM leaderboard response contained no models");
        }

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
            stale: false,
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
                },
                {
                    "rank": 19,
                    "model": "Step 5",
                    "creator": "StepFun",
                    "sourceType": "Proprietary",
                    "overallScore": 72.4,
                    "evidenceStatus": "estimated",
                    "interval90": {
                        "lower": 59.94,
                        "upper": 84.82,
                        "scope": "posterior-calibrated-90-estimated"
                    },
                    "categoryScores": { "agentic": 72.5, "coding": 76.3 }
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

        let step = &snap.models[1];
        assert_eq!(step.slug, "step-5");
        assert_eq!(step.interval_90, Some((59.94, 84.82)));
        assert_eq!(step.evidence, mirk_core::EvidenceConfidence::Estimated);
    }

    #[test]
    fn empty_leaderboard_is_rejected_instead_of_becoming_a_local_only_catalog() {
        let err = BenchLmSyncClient::parse_and_merge(r#"{"lastUpdated":"x","models":[]}"#, None)
            .unwrap_err();
        assert!(err.to_string().contains("no models"));
    }

    #[test]
    fn atomic_cache_write_roundtrips_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("mirk-benchlm-{}", uuid::Uuid::new_v4()));
        let cache = dir.join("snap.json");
        let snap = BenchLmSnapshot::embedded_default();
        write_cache_atomically(&cache, &snap).unwrap();
        // Overwrite works too.
        write_cache_atomically(&cache, &snap).unwrap();
        let back: BenchLmSnapshot =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(back.models.len(), snap.models.len());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serves `body` with `status` to every connection on a loopback port.
    async fn spawn_static_server(status: u16, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn temp_cache_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mirk-benchlm-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn empty_live_response_does_not_overwrite_good_cache_and_is_marked_stale() {
        let dir = temp_cache_dir();
        let cache = dir.join("snap.json");
        let mut old = BenchLmSnapshot::embedded_default();
        old.stale = false;
        old.synced_at = Utc::now() - Duration::hours(48);
        old.source_last_updated = "cached-marker".to_string();
        write_cache_atomically(&cache, &old).unwrap();

        let base = spawn_static_server(200, r#"{"lastUpdated":"x","models":[]}"#).await;
        let client = BenchLmSyncClient::new(None)
            .with_endpoints(format!("{base}/lb"), format!("{base}/pricing"));
        let snap = client.load_or_sync(&cache, false).await;

        assert!(
            snap.stale,
            "fallback to an expired cache must be flagged stale"
        );
        assert_eq!(snap.source_last_updated, "cached-marker");
        let on_disk: BenchLmSnapshot =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(on_disk.source_last_updated, "cached-marker");
        assert!(!on_disk.stale);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn valid_live_response_is_cached_and_not_stale() {
        let dir = temp_cache_dir();
        let cache = dir.join("snap.json");
        let base = spawn_static_server(
            200,
            r#"{"lastUpdated":"live-marker","models":[{"rank":1,"model":"Claude X","creator":"Anthropic","sourceType":"Proprietary","overallScore":90.0,"interval90":[80.0,95.0],"categoryScores":{}}]}"#,
        )
        .await;
        let client = BenchLmSyncClient::new(None)
            .with_endpoints(format!("{base}/lb"), format!("{base}/pricing"));
        let snap = client.load_or_sync(&cache, true).await;
        assert!(!snap.stale);
        assert_eq!(snap.source_last_updated, "live-marker");
        let on_disk: BenchLmSnapshot =
            serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
        assert_eq!(on_disk.source_last_updated, "live-marker");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
