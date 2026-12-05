use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use crate::router::TaskCategory;

pub const EMBEDDING_DIM: usize = 128;

/// Pluggable vector embedder trait (supports local BGE-M3 ONNX runtime or built-in
/// zero-dependency deterministic semantic projection).
pub trait EmbeddingProvider: Send + Sync {
    fn embed(&self, text: &str) -> Vec<f64>;
}

/// Zero-dependency $L_2$-normalized semantic n-gram & domain synonym projection.
/// Produces deterministic 128-dimensional unit vectors in $< 50 \mu\text{s}$ offline.
#[derive(Debug, Default, Clone)]
pub struct DeterministicSemanticEmbedder;

impl DeterministicSemanticEmbedder {
    fn expand_bilingual_synonyms(text: &str) -> String {
        let lower = text.to_lowercase();
        let mut extra = String::new();
        let map = [
            ("tasarım", " design ui audit css page contrast layout "),
            ("sayfa", " page design ui audit discover landing "),
            ("denetim", " audit design security check inspect "),
            ("arayüz", " ui design page layout audit "),
            ("güvenlik", " security headers http ssl ssrf dns "),
            ("başlık", " headers http security hsts csp "),
            ("alan adı", " domain dns lookup record mx txt "),
            ("filigran", " watermark video remove notebooklm gemini "),
            ("kanca", " webhook create requests callback endpoint "),
            ("yetenek", " skill search install kit repository "),
            ("paket", " devsly kit stack install "),
            ("yayınla", " publish skill repository github "),
        ];
        for (tr, en) in map {
            if lower.contains(tr) {
                extra.push_str(en);
            }
        }
        format!("{lower} {extra}")
    }

    fn project_feature(vec: &mut [f64], token: &str, weight: f64) {
        let digest = Sha256::digest(token.as_bytes());
        for i in 0..4 {
            let idx = (digest[i * 2] as usize) % EMBEDDING_DIM;
            let sign = if digest[i * 2 + 1] & 1 == 0 {
                1.0
            } else {
                -1.0
            };
            vec[idx] += sign * weight;
        }
    }
}

impl EmbeddingProvider for DeterministicSemanticEmbedder {
    fn embed(&self, text: &str) -> Vec<f64> {
        let normalized = Self::expand_bilingual_synonyms(text);
        let mut vec = vec![0.0_f64; EMBEDDING_DIM];

        let words: Vec<&str> = normalized
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| w.len() >= 2)
            .collect();

        for w in &words {
            Self::project_feature(&mut vec, w, 1.8);
            let chars: Vec<char> = w.chars().collect();
            if chars.len() >= 3 {
                for win in chars.windows(3) {
                    let trigram: String = win.iter().collect();
                    Self::project_feature(&mut vec, &trigram, 0.45);
                }
            }
        }

        for pair in words.windows(2) {
            let bigram = format!("{}_{}", pair[0], pair[1]);
            Self::project_feature(&mut vec, &bigram, 1.2);
        }

        let norm = vec.iter().map(|x| x * x).sum::<f64>().sqrt();
        if norm > f64::EPSILON {
            for x in &mut vec {
                *x /= norm;
            }
        }
        vec
    }
}

pub fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na <= f64::EPSILON || nb <= f64::EPSILON {
        0.0
    } else {
        (dot / (na * nb)).clamp(-1.0, 1.0)
    }
}

/// MCP safety annotations exposed by `https://devsly.io/mcp`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct McpSafetyHints {
    pub read_only: bool,
    pub destructive: bool,
    pub open_world: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub id: String,
    pub mcp_tool_name: String,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    pub schema_tokens: usize,
    pub safety: McpSafetyHints,
    #[serde(skip)]
    pub embedding: Vec<f64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct SkillTelemetryStats {
    pub successes: u64,
    pub failures: u64,
}

impl SkillTelemetryStats {
    /// Laplace-smoothed historical approval/success rate $R_{\text{hist}}(s, c_T) \in (0, 1)$.
    pub fn rate(self) -> f64 {
        (self.successes as f64 + 1.0) / (self.successes as f64 + self.failures as f64 + 2.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoredSkill {
    pub id: String,
    pub mcp_tool_name: String,
    pub title: String,
    pub score: f64,
    pub cosine_sim: f64,
    pub r_hist: f64,
    pub token_penalty: f64,
    pub schema_tokens: usize,
    pub requires_confirmation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSelectionReport {
    pub recommended: Vec<ScoredSkill>,
    pub total_pool_count: usize,
    pub total_pool_schema_tokens: usize,
    pub selected_schema_tokens: usize,
    pub saved_schema_tokens: usize,
    pub requires_skill_confirm_state: bool,
}

/// Devsly MCP Skill Search & Recommendation Engine computing:
/// $\text{Score}(s, T) = \alpha \cos(\vec{v}_T, \vec{v}_s) + \beta R_{\text{hist}}(s, c_T) - \gamma \frac{\tau_s}{\tau_{\max}}$
pub struct SkillEngine {
    pub alpha: f64,
    pub beta: f64,
    pub gamma: f64,
    pub theta_threshold: f64,
    pub top_k: usize,
    pub skills: Vec<SkillDefinition>,
    pub telemetry: HashMap<(String, TaskCategory), SkillTelemetryStats>,
    embedder: Box<dyn EmbeddingProvider>,
}

impl Default for SkillEngine {
    fn default() -> Self {
        Self::with_devsly_catalog()
    }
}

impl SkillEngine {
    /// Initializes the engine with the 16 live production MCP tools from `https://devsly.io/mcp`.
    pub fn with_devsly_catalog() -> Self {
        let embedder = Box::new(DeterministicSemanticEmbedder);
        let raw_catalog = vec![
            (
                "devsly/skills_search",
                "skills_search",
                "Find Agent Skills",
                "Search 16,900+ GitHub repositories of SKILL.md agent skills ranked by fit and star momentum",
                vec!["skill", "search", "claude", "gemini", "cursor", "repository", "rising"],
                310,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/skill_details",
                "skill_details",
                "Skill Repository Details",
                "Inspect every SKILL.md path, license, star growth, and clone command inside a repository",
                vec!["skill", "details", "license", "skill.md", "github", "inspect"],
                195,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/devsly_kit",
                "devsly_kit",
                "Get Devsly Install Kit",
                "Generate ready-to-run Devsly install kit, target agent directories, and AI stack blueprint",
                vec!["install", "kit", "stack", "devsly_kit", "setup", "agent"],
                235,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/skill_publish",
                "skill_publish",
                "Publish Skill Repository",
                "Publish a public GitHub repository containing SKILL.md to devsly.io/best-skills",
                vec!["publish", "submit", "skill", "listing", "public", "repository"],
                220,
                McpSafetyHints { read_only: false, destructive: false, open_world: true },
            ),
            (
                "devsly/skill_submissions",
                "skill_submissions",
                "My Skill Submissions",
                "Check status of submitted skill repositories (published, review, rejected)",
                vec!["submissions", "status", "published", "review", "account"],
                130,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/dns_lookup",
                "dns_lookup",
                "DNS Lookup",
                "Resolve live A, AAAA, MX, NS, TXT, CNAME, and SOA DNS records for a domain",
                vec!["dns", "domain", "mx", "txt", "cname", "nameserver", "network"],
                145,
                McpSafetyHints { read_only: true, destructive: false, open_world: true },
            ),
            (
                "devsly/ip_info",
                "ip_info",
                "IP Info Lookup",
                "Geolocation, ISP, ASN, organization, and reverse DNS hostname for IPv4/IPv6",
                vec!["ip", "asn", "isp", "geolocation", "network", "rdns"],
                140,
                McpSafetyHints { read_only: true, destructive: false, open_world: true },
            ),
            (
                "devsly/http_headers",
                "http_headers",
                "HTTP Security Headers Check",
                "Fetch HTTP response status and analyze security headers HSTS CSP X-Frame-Options",
                vec!["http", "headers", "security", "hsts", "csp", "status", "ssl"],
                165,
                McpSafetyHints { read_only: true, destructive: false, open_world: true },
            ),
            (
                "devsly/webhook_create",
                "webhook_create",
                "Create Test Webhook",
                "Create a private capture webhook endpoint URL that records incoming HTTP requests",
                vec!["webhook", "create", "endpoint", "capture", "callback", "http"],
                140,
                McpSafetyHints { read_only: false, destructive: false, open_world: false },
            ),
            (
                "devsly/webhook_requests",
                "webhook_requests",
                "Read Webhook Requests",
                "Inspect method, headers, query parameters, and payload body of captured webhook hits",
                vec!["webhook", "requests", "payload", "inspect", "headers", "body"],
                160,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/webhook_list",
                "webhook_list",
                "List Active Webhooks",
                "List open test webhook endpoints on your Devsly account with request counts",
                vec!["webhook", "list", "endpoints", "active"],
                125,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/webhook_delete",
                "webhook_delete",
                "Delete Webhook Endpoint",
                "Permanently delete a webhook endpoint and all captured HTTP requests",
                vec!["webhook", "delete", "remove", "cleanup"],
                140,
                McpSafetyHints { read_only: false, destructive: true, open_world: false },
            ),
            (
                "devsly/remove_video_watermark",
                "remove_video_watermark",
                "Remove Video Watermark",
                "Remove NotebookLM or Gemini Veo watermarks from MP4/MOV video frames and trim end card",
                vec!["video", "watermark", "notebooklm", "gemini", "veo", "mp4", "remove"],
                260,
                McpSafetyHints { read_only: false, destructive: false, open_world: false },
            ),
            (
                "devsly/watermark_status",
                "watermark_status",
                "Watermark Job Status",
                "Check video watermark removal progress and retrieve single-use cleaned download URL",
                vec!["watermark", "status", "job", "video", "download"],
                155,
                McpSafetyHints { read_only: true, destructive: false, open_world: false },
            ),
            (
                "devsly/audit_page_design",
                "audit_page_design",
                "Audit Page Design Quality",
                "Audit web page for AI-template tells, contrast, alignment, typography, and WCAG accessibility",
                vec!["audit", "design", "ui", "landing", "page", "wcag", "contrast", "css"],
                340,
                McpSafetyHints { read_only: true, destructive: false, open_world: true },
            ),
            (
                "devsly/discover_site_pages",
                "discover_site_pages",
                "Discover Site Pages",
                "Discover up to 20 page URLs from sitemap.xml or homepage navigation before design auditing",
                vec!["sitemap", "discover", "urls", "pages", "crawl", "site"],
                185,
                McpSafetyHints { read_only: true, destructive: false, open_world: true },
            ),
        ];

        let skills = raw_catalog
            .into_iter()
            .map(|(id, name, title, desc, tags, tokens, safety)| {
                let tag_vec: Vec<String> = tags.into_iter().map(String::from).collect();
                let corpus = format!("{name} {title} {desc} {}", tag_vec.join(" "));
                let embedding = embedder.embed(&corpus);
                SkillDefinition {
                    id: id.to_string(),
                    mcp_tool_name: name.to_string(),
                    title: title.to_string(),
                    description: desc.to_string(),
                    tags: tag_vec,
                    schema_tokens: tokens,
                    safety,
                    embedding,
                }
            })
            .collect();

        Self {
            alpha: 0.68,
            beta: 0.25,
            gamma: 0.07,
            theta_threshold: 0.22,
            top_k: 3,
            skills,
            telemetry: HashMap::new(),
            embedder,
        }
    }

    pub fn recommend(&self, task_prompt: &str, category: TaskCategory) -> SkillSelectionReport {
        let task_vec = self.embedder.embed(task_prompt);
        let tau_max = self
            .skills
            .iter()
            .map(|s| s.schema_tokens)
            .max()
            .unwrap_or(1)
            .max(1) as f64;
        let total_pool_schema_tokens: usize = self.skills.iter().map(|s| s.schema_tokens).sum();

        let mut scored: Vec<ScoredSkill> = self
            .skills
            .iter()
            .map(|skill| {
                let cos = cosine_similarity(&task_vec, &skill.embedding).max(0.0);
                let r_hist = self
                    .telemetry
                    .get(&(skill.id.clone(), category))
                    .copied()
                    .unwrap_or_default()
                    .rate();
                let token_ratio = skill.schema_tokens as f64 / tau_max;
                let score =
                    self.alpha * cos + self.beta * r_hist - self.gamma * token_ratio;
                let requires_confirmation = !skill.safety.read_only || skill.safety.destructive;

                ScoredSkill {
                    id: skill.id.clone(),
                    mcp_tool_name: skill.mcp_tool_name.clone(),
                    title: skill.title.clone(),
                    score,
                    cosine_sim: cos,
                    r_hist,
                    token_penalty: self.gamma * token_ratio,
                    schema_tokens: skill.schema_tokens,
                    requires_confirmation,
                }
            })
            .filter(|s| s.score >= self.theta_threshold && s.cosine_sim >= 0.12)
            .collect();

        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(self.top_k);

        let selected_schema_tokens: usize = scored.iter().map(|s| s.schema_tokens).sum();
        let requires_skill_confirm_state = scored.iter().any(|s| s.requires_confirmation);

        SkillSelectionReport {
            recommended: scored,
            total_pool_count: self.skills.len(),
            total_pool_schema_tokens,
            selected_schema_tokens,
            saved_schema_tokens: total_pool_schema_tokens.saturating_sub(selected_schema_tokens),
            requires_skill_confirm_state,
        }
    }

    pub fn record_telemetry(
        &mut self,
        skill_id: &str,
        category: TaskCategory,
        approved_and_succeeded: bool,
    ) {
        let entry = self
            .telemetry
            .entry((skill_id.to_string(), category))
            .or_default();
        if approved_and_succeeded {
            entry.successes += 1;
        } else {
            entry.failures += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_relevant_top_3_devsly_skills_and_saves_tokens() {
        let engine = SkillEngine::with_devsly_catalog();
        let report = engine.recommend(
            "Check the HTTP security headers and DNS records on example.com",
            TaskCategory::DevOpsNetwork,
        );

        assert!(!report.recommended.is_empty());
        assert!(report.recommended.len() <= 3);
        let names: Vec<&str> = report
            .recommended
            .iter()
            .map(|s| s.mcp_tool_name.as_str())
            .collect();
        assert!(names.contains(&"http_headers") || names.contains(&"dns_lookup"));
        assert!(report.saved_schema_tokens > 2_000);
    }

    #[test]
    fn flags_confirmation_for_write_or_destructive_mcp_tools() {
        let engine = SkillEngine::with_devsly_catalog();
        let report = engine.recommend(
            "Delete webhook endpoint and cleanup captured webhook requests",
            TaskCategory::DevOpsNetwork,
        );
        assert!(
            report
                .recommended
                .iter()
                .any(|s| s.mcp_tool_name == "webhook_delete")
        );
        assert!(report.requires_skill_confirm_state);
    }
}
