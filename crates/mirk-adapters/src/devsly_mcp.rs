use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use mirk_core::skills::SkillSelectionReport;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub const DEVSLY_MCP_ENDPOINT: &str = "https://devsly.io/mcp";
pub const DEVSLY_API_BASE: &str = "https://devsly.io/api/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkceAuthChallenge {
    pub code_verifier: String,
    pub code_challenge_s256: String,
    pub state: String,
    pub authorization_url: String,
}

/// Generates an RFC 7636 OAuth 2.1 + PKCE (`S256`) challenge pair for connecting
/// Mirk CLI or Desktop Studio to a user's `devsly.io` account without client secrets.
pub fn generate_devsly_pkce_challenge(client_id: &str, redirect_uri: &str) -> PkceAuthChallenge {
    let raw_entropy = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let code_verifier = URL_SAFE_NO_PAD.encode(raw_entropy.as_bytes());

    let digest = Sha256::digest(code_verifier.as_bytes());
    let code_challenge_s256 = URL_SAFE_NO_PAD.encode(digest);
    let state = Uuid::new_v4().simple().to_string();

    let authorization_url = format!(
        "https://devsly.io/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={redirect_uri}&code_challenge={code_challenge_s256}&code_challenge_method=S256&state={state}&scope=mcp:read+mcp:write"
    );

    PkceAuthChallenge {
        code_verifier,
        code_challenge_s256,
        state,
        authorization_url,
    }
}

/// Minimal dynamic JSON Schema injected into an AI provider call ONLY for the Top-$k$ selected skills.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamicMcpToolSchema {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub read_only_hint: bool,
}

/// Converts a `SkillSelectionReport` (top-$k$ tools with $\text{Score}(s,T) \ge \theta$)
/// into compact JSON-Schema definitions ready for Anthropic/Gemini/OpenAI tool-use payloads.
pub fn build_dynamic_schemas_for_selection(
    selection: &SkillSelectionReport,
) -> Vec<DynamicMcpToolSchema> {
    selection
        .recommended
        .iter()
        .map(|s| {
            let schema = match s.mcp_tool_name.as_str() {
                "skills_search" => serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "2-6 task keywords in English" },
                        "sort": { "type": "string", "enum": ["best", "rising_today", "rising_week", "popular"] },
                        "limit": { "type": "integer", "default": 5 }
                    },
                    "required": ["query"]
                }),
                "skill_details" | "skill_publish" => serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repository": { "type": "string", "description": "owner/repo on GitHub" }
                    },
                    "required": ["repository"]
                }),
                "devsly_kit" => serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "type": "string", "description": "owner/repo or u/slug stack" },
                        "agent": { "type": "string" }
                    },
                    "required": ["target"]
                }),
                "dns_lookup" => serde_json::json!({
                    "type": "object",
                    "properties": { "domain": { "type": "string" } },
                    "required": ["domain"]
                }),
                "ip_info" => serde_json::json!({
                    "type": "object",
                    "properties": { "ip": { "type": "string" } },
                    "required": ["ip"]
                }),
                "http_headers" | "audit_page_design" | "discover_site_pages" => serde_json::json!({
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "Absolute http(s) URL" }
                    },
                    "required": ["url"]
                }),
                "webhook_requests" | "webhook_delete" => serde_json::json!({
                    "type": "object",
                    "properties": { "webhook_id": { "type": "string" } },
                    "required": ["webhook_id"]
                }),
                _ => serde_json::json!({
                    "type": "object",
                    "properties": {}
                }),
            };

            DynamicMcpToolSchema {
                name: format!("devsly__{}", s.mcp_tool_name),
                description: s.title.clone(),
                input_schema: schema,
                read_only_hint: !s.requires_confirmation,
            }
        })
        .collect()
}

#[derive(Debug, Error)]
pub enum DevslyMcpError {
    #[error("Devsly MCP requires OAuth 2.1 authorization (WWW-Authenticate: {www_authenticate})")]
    OAuthRequired { www_authenticate: String },
    #[error("JSON-RPC error {code}: {message}")]
    RpcError { code: i64, message: String },
    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    result: Option<serde_json::Value>,
    error: Option<JsonRpcErrorObj>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcErrorObj {
    code: i64,
    message: String,
}

/// Streamable HTTP JSON-RPC 2.0 MCP Client (`2025-06-18` spec) for `https://devsly.io/mcp`.
#[derive(Clone)]
pub struct DevslyMcpClient {
    endpoint: String,
    oauth_token: Option<String>,
    http: reqwest::Client,
}

impl Default for DevslyMcpClient {
    fn default() -> Self {
        Self::new(
            DEVSLY_MCP_ENDPOINT.to_string(),
            std::env::var("DEVSLY_OAUTH_TOKEN").ok(),
        )
    }
}

impl DevslyMcpClient {
    pub fn new(endpoint: String, oauth_token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("mirk-mcp-client/0.1")
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        Self {
            endpoint,
            oauth_token,
            http,
        }
    }

    pub async fn rpc_call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, DevslyMcpError> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": Uuid::new_v4().to_string(),
            "method": method,
            "params": params,
        });

        let mut req = self
            .http
            .post(&self.endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body);

        if let Some(ref token) = self.oauth_token {
            req = req.bearer_auth(token);
        }

        let resp = req.send().await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            let www = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("Bearer realm=\"devsly.io\"")
                .to_string();
            return Err(DevslyMcpError::OAuthRequired {
                www_authenticate: www,
            });
        }

        let parsed: JsonRpcResponse = resp.error_for_status()?.json().await?;
        if let Some(err) = parsed.error {
            return Err(DevslyMcpError::RpcError {
                code: err.code,
                message: err.message,
            });
        }
        Ok(parsed.result.unwrap_or(serde_json::Value::Null))
    }

    pub async fn list_remote_tools(&self) -> Result<serde_json::Value, DevslyMcpError> {
        self.rpc_call("tools/list", serde_json::json!({})).await
    }

    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, DevslyMcpError> {
        let clean_name = tool_name.strip_prefix("devsly__").unwrap_or(tool_name);
        self.rpc_call(
            "tools/call",
            serde_json::json!({
                "name": clean_name,
                "arguments": arguments,
            }),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_core::{SkillEngine, TaskCategory};

    #[test]
    fn generates_valid_rfc7636_pkce_s256_challenge_and_dynamic_top_k_schemas() {
        let pkce = generate_devsly_pkce_challenge("mirk-desktop", "http://127.0.0.1:7420/oauth/cb");
        assert!(pkce.code_verifier.len() >= 43);
        assert_eq!(pkce.code_challenge_s256.len(), 43);
        assert!(pkce
            .authorization_url
            .contains("code_challenge_method=S256"));

        let engine = SkillEngine::with_devsly_catalog();
        let selection = engine.recommend(
            "Check DNS records and HTTP security headers on devsly.io",
            TaskCategory::DevOpsNetwork,
        );
        let schemas = build_dynamic_schemas_for_selection(&selection);
        assert!(!schemas.is_empty());
        assert!(schemas.len() <= 3);
        assert!(schemas.iter().all(|s| s.name.starts_with("devsly__")));
    }
}
