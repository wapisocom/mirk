use anyhow::{Context, Result};
use mirk_core::EngineId;
use serde::{Deserialize, Serialize};

use crate::devsly_mcp::DynamicMcpToolSchema;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedSdkRequest {
    pub engine: EngineId,
    pub model_id: String,
    /// Byte-stable canonical system prefix for KV-cache reuse (90% input discount on Anthropic/Gemini).
    pub canonical_system_prefix: String,
    /// Multi-tier knapsack-packed repository context (`<= B_step`).
    pub packed_context: String,
    pub user_prompt: String,
    /// Strictly pruned Top-$k$ Devsly MCP tool schemas.
    pub tools: Vec<DynamicMcpToolSchema>,
    pub max_output_tokens: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsageMetrics {
    pub fresh_input_tokens: usize,
    pub cached_input_tokens: usize,
    pub output_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedSdkResponse {
    pub model_id: String,
    pub text: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub usage: TokenUsageMetrics,
}

/// Builds an Anthropic Messages API (`/v1/messages`) JSON payload with `cache_control: {"type": "ephemeral"}`
/// pinned on both the canonical system prefix and repository context block for maximum token cost reduction.
pub fn build_anthropic_payload(req: &UnifiedSdkRequest) -> serde_json::Value {
    let tools_json: Vec<serde_json::Value> = req
        .tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect();

    let mut body = serde_json::json!({
        "model": req.model_id,
        "max_tokens": req.max_output_tokens,
        "system": [
            {
                "type": "text",
                "text": req.canonical_system_prefix,
                "cache_control": { "type": "ephemeral" }
            },
            {
                "type": "text",
                "text": req.packed_context,
                "cache_control": { "type": "ephemeral" }
            }
        ],
        "messages": [
            {
                "role": "user",
                "content": req.user_prompt
            }
        ]
    });

    if !tools_json.is_empty() {
        body["tools"] = serde_json::Value::Array(tools_json);
    }
    body
}

/// Builds a Gemini `generateContent` JSON payload (`systemInstruction` + `tools.functionDeclarations`).
pub fn build_gemini_payload(req: &UnifiedSdkRequest) -> serde_json::Value {
    let func_decls: Vec<serde_json::Value> = req
        .tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            })
        })
        .collect();

    let mut body = serde_json::json!({
        "systemInstruction": {
            "parts": [
                { "text": format!("{}\n\n{}", req.canonical_system_prefix, req.packed_context) }
            ]
        },
        "contents": [
            {
                "role": "user",
                "parts": [{ "text": req.user_prompt }]
            }
        ],
        "generationConfig": {
            "maxOutputTokens": req.max_output_tokens
        }
    });

    if !func_decls.is_empty() {
        body["tools"] = serde_json::json!([{ "functionDeclarations": func_decls }]);
    }
    body
}

/// Builds an OpenAI / Codex / DeepSeek / OpenRouter compatible `/v1/chat/completions` JSON payload
/// ordered with static prefix messages first so automatic prefix KV-caching hits reliably.
pub fn build_openai_compatible_payload(req: &UnifiedSdkRequest) -> serde_json::Value {
    let tools_json: Vec<serde_json::Value> = req
        .tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                }
            })
        })
        .collect();

    let mut body = serde_json::json!({
        "model": req.model_id,
        "max_completion_tokens": req.max_output_tokens,
        "messages": [
            {
                "role": "system",
                "content": format!("{}\n\n{}", req.canonical_system_prefix, req.packed_context)
            },
            {
                "role": "user",
                "content": req.user_prompt
            }
        ]
    });

    if !tools_json.is_empty() {
        body["tools"] = serde_json::Value::Array(tools_json);
    }
    body
}

/// Multi-provider HTTP SDK dispatcher supporting Anthropic, Gemini, OpenAI/DeepSeek/OpenRouter, and local Ollama.
#[derive(Clone)]
pub struct MultiProviderSdkDispatcher {
    http: reqwest::Client,
}

impl Default for MultiProviderSdkDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiProviderSdkDispatcher {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(90))
            .build()
            .unwrap_or_default();
        Self { http }
    }

    pub async fn execute(&self, req: &UnifiedSdkRequest) -> Result<UnifiedSdkResponse> {
        match req.engine {
            EngineId::ClaudeCode => self.call_anthropic(req).await,
            EngineId::Gemini => self.call_gemini(req).await,
            EngineId::Codex => self.call_openai_compatible(req).await,
            EngineId::LocalLlm => self.call_ollama_local(req).await,
        }
    }

    async fn call_anthropic(&self, req: &UnifiedSdkRequest) -> Result<UnifiedSdkResponse> {
        let api_key =
            std::env::var("ANTHROPIC_API_KEY").context("ANTHROPIC_API_KEY is not configured")?;
        let body = build_anthropic_payload(req);
        let resp: serde_json::Value = self
            .http
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let mut text = String::new();
        let mut tool_calls = Vec::new();
        if let Some(arr) = resp["content"].as_array() {
            for item in arr {
                match item["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = item["text"].as_str() {
                            text.push_str(t);
                        }
                    }
                    Some("tool_use") => {
                        tool_calls.push(ToolCallRequest {
                            id: item["id"].as_str().unwrap_or("call").to_string(),
                            name: item["name"].as_str().unwrap_or("").to_string(),
                            arguments: item["input"].clone(),
                        });
                    }
                    _ => {}
                }
            }
        }

        let usage = TokenUsageMetrics {
            fresh_input_tokens: resp["usage"]["input_tokens"].as_u64().unwrap_or(0) as usize,
            cached_input_tokens: resp["usage"]["cache_read_input_tokens"]
                .as_u64()
                .unwrap_or(0) as usize,
            output_tokens: resp["usage"]["output_tokens"].as_u64().unwrap_or(0) as usize,
        };

        Ok(UnifiedSdkResponse {
            model_id: req.model_id.clone(),
            text,
            tool_calls,
            usage,
        })
    }

    async fn call_gemini(&self, req: &UnifiedSdkRequest) -> Result<UnifiedSdkResponse> {
        let api_key =
            std::env::var("GEMINI_API_KEY").context("GEMINI_API_KEY is not configured")?;
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={api_key}",
            req.model_id
        );
        let body = build_gemini_payload(req);
        let resp: serde_json::Value = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let mut text = String::new();
        let mut tool_calls = Vec::new();
        if let Some(parts) = resp["candidates"][0]["content"]["parts"].as_array() {
            for (idx, p) in parts.iter().enumerate() {
                if let Some(t) = p["text"].as_str() {
                    text.push_str(t);
                }
                if let Some(fc) = p.get("functionCall") {
                    tool_calls.push(ToolCallRequest {
                        id: format!("gem-call-{idx}"),
                        name: fc["name"].as_str().unwrap_or("").to_string(),
                        arguments: fc["args"].clone(),
                    });
                }
            }
        }

        let total_prompt = resp["usageMetadata"]["promptTokenCount"]
            .as_u64()
            .unwrap_or(0) as usize;
        let cached = resp["usageMetadata"]["cachedContentTokenCount"]
            .as_u64()
            .unwrap_or(0) as usize;
        let out = resp["usageMetadata"]["candidatesTokenCount"]
            .as_u64()
            .unwrap_or(0) as usize;

        Ok(UnifiedSdkResponse {
            model_id: req.model_id.clone(),
            text,
            tool_calls,
            usage: TokenUsageMetrics {
                fresh_input_tokens: total_prompt.saturating_sub(cached),
                cached_input_tokens: cached,
                output_tokens: out,
            },
        })
    }

    async fn call_openai_compatible(&self, req: &UnifiedSdkRequest) -> Result<UnifiedSdkResponse> {
        let base = std::env::var("OPENAI_BASE_URL")
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
        let api_key =
            std::env::var("OPENAI_API_KEY").context("OPENAI_API_KEY is not configured")?;
        let url = format!("{}/chat/completions", base.trim_end_matches('/'));
        let body = build_openai_compatible_payload(req);

        let resp: serde_json::Value = self
            .http
            .post(url)
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let msg = &resp["choices"][0]["message"];
        let text = msg["content"].as_str().unwrap_or("").to_string();
        let mut tool_calls = Vec::new();
        if let Some(arr) = msg["tool_calls"].as_array() {
            for tc in arr {
                let args_raw = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let args = serde_json::from_str(args_raw).unwrap_or(serde_json::json!({}));
                tool_calls.push(ToolCallRequest {
                    id: tc["id"].as_str().unwrap_or("call").to_string(),
                    name: tc["function"]["name"].as_str().unwrap_or("").to_string(),
                    arguments: args,
                });
            }
        }

        let prompt_toks = resp["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as usize;
        let cached_toks = resp["usage"]["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0) as usize;
        let out_toks = resp["usage"]["completion_tokens"].as_u64().unwrap_or(0) as usize;

        Ok(UnifiedSdkResponse {
            model_id: req.model_id.clone(),
            text,
            tool_calls,
            usage: TokenUsageMetrics {
                fresh_input_tokens: prompt_toks.saturating_sub(cached_toks),
                cached_input_tokens: cached_toks,
                output_tokens: out_toks,
            },
        })
    }

    async fn call_ollama_local(&self, req: &UnifiedSdkRequest) -> Result<UnifiedSdkResponse> {
        let base =
            std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
        let url = format!("{}/api/chat", base.trim_end_matches('/'));
        let body = serde_json::json!({
            "model": req.model_id,
            "stream": false,
            "messages": [
                { "role": "system", "content": format!("{}\n\n{}", req.canonical_system_prefix, req.packed_context) },
                { "role": "user", "content": req.user_prompt }
            ]
        });
        let resp: serde_json::Value = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        Ok(UnifiedSdkResponse {
            model_id: req.model_id.clone(),
            text: resp["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            tool_calls: Vec::new(),
            usage: TokenUsageMetrics {
                fresh_input_tokens: resp["prompt_eval_count"].as_u64().unwrap_or(0) as usize,
                cached_input_tokens: 0,
                output_tokens: resp["eval_count"].as_u64().unwrap_or(0) as usize,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_cache_pinned_anthropic_gemini_and_openai_payloads() {
        let req = UnifiedSdkRequest {
            engine: EngineId::ClaudeCode,
            model_id: "claude-sonnet-5-5".to_string(),
            canonical_system_prefix: "Mirk Core v1".to_string(),
            packed_context: "// src/lib.rs :: exports [Router]".to_string(),
            user_prompt: "Check security headers".to_string(),
            tools: vec![DynamicMcpToolSchema {
                name: "devsly__http_headers".to_string(),
                description: "HTTP Security Headers Check".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                read_only_hint: true,
            }],
            max_output_tokens: 1024,
        };

        let anth = build_anthropic_payload(&req);
        assert_eq!(anth["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(anth["tools"][0]["name"], "devsly__http_headers");

        let gem = build_gemini_payload(&req);
        assert_eq!(
            gem["tools"][0]["functionDeclarations"][0]["name"],
            "devsly__http_headers"
        );

        let oai = build_openai_compatible_payload(&req);
        assert_eq!(oai["tools"][0]["function"]["name"], "devsly__http_headers");
    }
}
