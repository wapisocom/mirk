use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use mirk_core::skills::SkillSelectionReport;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub const DEVSLY_MCP_ENDPOINT: &str = "https://devsly.io/mcp";
pub const DEVSLY_API_BASE: &str = "https://devsly.io/api/v1";
pub const DEVSLY_AUTHORIZE_ENDPOINT: &str = "https://devsly.io/oauth/authorize";
pub const DEVSLY_TOKEN_ENDPOINT: &str = "https://devsly.io/oauth/token";
pub const DEVSLY_DEFAULT_SCOPE: &str = "mcp:read mcp:write";

/// Percent-encodes `input` per RFC 3986 (only unreserved characters stay literal), so values such as
/// redirect URIs containing `&`, `#`, `?` or spaces cannot inject or corrupt query parameters.
pub fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3 / 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One in-flight OAuth 2.1 + PKCE authorization request.
///
/// The `code_verifier` is a secret that must stay in-process: it is **never serialized** (so it can
/// not be returned over HTTP) and is redacted from `Debug` output. Keep the struct server-side and
/// hand only `authorization_url` to the user agent.
#[derive(Clone, Serialize, Deserialize)]
pub struct PkceAuthChallenge {
    #[serde(skip_serializing, default)]
    pub code_verifier: String,
    pub code_challenge_s256: String,
    pub state: String,
    pub authorization_url: String,
    /// RFC 8707 resource indicator bound to the authorization request (the MCP endpoint).
    #[serde(default)]
    pub resource: String,
}

impl std::fmt::Debug for PkceAuthChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkceAuthChallenge")
            .field("code_verifier", &"<redacted>")
            .field("code_challenge_s256", &self.code_challenge_s256)
            .field("state", &"<redacted>")
            .field("authorization_url", &self.authorization_url)
            .field("resource", &self.resource)
            .finish()
    }
}

/// `BASE64URL(SHA256(ASCII(verifier)))` (RFC 7636 section 4.2).
pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Generates an RFC 7636 OAuth 2.1 + PKCE (`S256`) challenge pair for connecting
/// Mirk CLI or Desktop Studio to a user's `devsly.io` account without client secrets.
/// Requests the default scope and binds the token to the Devsly MCP resource (RFC 8707).
pub fn generate_devsly_pkce_challenge(client_id: &str, redirect_uri: &str) -> PkceAuthChallenge {
    generate_devsly_pkce_challenge_with(
        client_id,
        redirect_uri,
        DEVSLY_DEFAULT_SCOPE,
        DEVSLY_MCP_ENDPOINT,
    )
}

/// Like [`generate_devsly_pkce_challenge`] but with an explicit (least-privilege) `scope`
/// (space separated, e.g. `"mcp:read"`) and `resource` indicator.
pub fn generate_devsly_pkce_challenge_with(
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    resource: &str,
) -> PkceAuthChallenge {
    // 32 random bytes (two UUIDv4 from the OS RNG) -> 43 base64url chars, RFC 7636 compliant.
    let mut entropy = [0u8; 32];
    entropy[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    entropy[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let code_verifier = URL_SAFE_NO_PAD.encode(entropy);

    let code_challenge_s256 = pkce_s256_challenge(&code_verifier);
    let state = Uuid::new_v4().simple().to_string();

    let authorization_url = format!(
        "{DEVSLY_AUTHORIZE_ENDPOINT}?response_type=code&client_id={}&redirect_uri={}&code_challenge={code_challenge_s256}&code_challenge_method=S256&state={state}&scope={}&resource={}",
        percent_encode_component(client_id),
        percent_encode_component(redirect_uri),
        percent_encode_component(scope),
        percent_encode_component(resource),
    );

    PkceAuthChallenge {
        code_verifier,
        code_challenge_s256,
        state,
        authorization_url,
        resource: resource.to_string(),
    }
}

impl PkceAuthChallenge {
    /// Constant-time check of the `state` echoed by the authorization server (CSRF protection).
    pub fn verify_state(&self, returned_state: &str) -> bool {
        !self.state.is_empty() && constant_time_eq(self.state.as_bytes(), returned_state.as_bytes())
    }

    /// Validates the redirect query string (`code=...&state=...`, or `error=...`) against this
    /// challenge and returns the authorization `code` on success.
    pub fn accept_callback_query(&self, query: &str) -> Result<String, DevslyOAuthError> {
        let url = reqwest::Url::parse(&format!(
            "http://callback.invalid/?{}",
            query.trim_start_matches('?')
        ))
        .map_err(|_| DevslyOAuthError::MalformedCallback)?;
        let mut code = None;
        let mut state = None;
        let mut error = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                "error" => error = Some(v.into_owned()),
                _ => {}
            }
        }
        // State is verified first: an unauthenticated callback must not be able to
        // influence the flow with an attacker-chosen error or code.
        match state {
            Some(ref st) if self.verify_state(st) => {}
            _ => return Err(DevslyOAuthError::StateMismatch),
        }
        if let Some(err) = error {
            return Err(DevslyOAuthError::AuthorizationDenied(truncate(&err, 120)));
        }
        code.filter(|c| !c.is_empty())
            .ok_or(DevslyOAuthError::MalformedCallback)
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[derive(Debug, Error)]
pub enum DevslyOAuthError {
    #[error("OAuth callback state does not match the pending authorization request")]
    StateMismatch,
    #[error("OAuth callback is missing the authorization code")]
    MalformedCallback,
    #[error("Authorization was denied: {0}")]
    AuthorizationDenied(String),
    #[error("Refusing to send OAuth credentials over insecure endpoint `{0}` (https required)")]
    InsecureEndpoint(String),
    #[error("Token endpoint rejected the request (HTTP {status}): {error}")]
    TokenEndpoint { status: u16, error: String },
    #[error("Token endpoint returned an unusable response: {0}")]
    InvalidTokenResponse(String),
    #[error("HTTP transport error: {0}")]
    Transport(String),
}

/// Successful token endpoint response. `Debug` never prints the tokens.
#[derive(Clone, Deserialize)]
pub struct OAuthTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

impl std::fmt::Debug for OAuthTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenResponse")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("scope", &self.scope)
            .finish()
    }
}

/// `true` for `https://` URLs and for plain `http://` only on loopback hosts.
fn is_secure_or_loopback(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => parsed.host_str().is_some_and(is_loopback_host),
        _ => false,
    }
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// OAuth 2.1 token endpoint client (authorization-code exchange with PKCE, and refresh).
#[derive(Clone)]
pub struct DevslyOAuthClient {
    token_endpoint: String,
    http: reqwest::Client,
}

impl Default for DevslyOAuthClient {
    fn default() -> Self {
        Self::new(DEVSLY_TOKEN_ENDPOINT)
    }
}

impl DevslyOAuthClient {
    pub fn new(token_endpoint: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("mirk-oauth-client/0.1")
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            token_endpoint: token_endpoint.into(),
            http,
        }
    }

    /// Exchanges the authorization `code` (obtained via
    /// [`PkceAuthChallenge::accept_callback_query`]) for tokens, proving possession of
    /// `code_verifier` and binding the token to `resource` (RFC 8707).
    pub async fn exchange_code(
        &self,
        client_id: &str,
        redirect_uri: &str,
        code: &str,
        code_verifier: &str,
        resource: &str,
    ) -> Result<OAuthTokenResponse, DevslyOAuthError> {
        self.post_form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code", code),
            ("code_verifier", code_verifier),
            ("resource", resource),
        ])
        .await
    }

    /// Refreshes an access token with a refresh token.
    pub async fn refresh(
        &self,
        client_id: &str,
        refresh_token: &str,
        resource: &str,
    ) -> Result<OAuthTokenResponse, DevslyOAuthError> {
        self.post_form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", resource),
        ])
        .await
    }

    async fn post_form(
        &self,
        form: &[(&str, &str)],
    ) -> Result<OAuthTokenResponse, DevslyOAuthError> {
        if !is_secure_or_loopback(&self.token_endpoint) {
            return Err(DevslyOAuthError::InsecureEndpoint(
                self.token_endpoint.clone(),
            ));
        }
        let resp = self
            .http
            .post(&self.token_endpoint)
            .header("Accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(|e| DevslyOAuthError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| DevslyOAuthError::Transport(e.without_url().to_string()))?;

        if !status.is_success() {
            // RFC 6749 section 5.2 error body; only the short error code is surfaced.
            let code = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(|s| truncate(s, 80)))
                .unwrap_or_else(|| "unknown_error".to_string());
            return Err(DevslyOAuthError::TokenEndpoint {
                status: status.as_u16(),
                error: code,
            });
        }

        let token: OAuthTokenResponse = serde_json::from_str(&body)
            .map_err(|e| DevslyOAuthError::InvalidTokenResponse(e.to_string()))?;
        if token.access_token.is_empty() {
            return Err(DevslyOAuthError::InvalidTokenResponse(
                "empty access_token".into(),
            ));
        }
        if !token.token_type.is_empty() && !token.token_type.eq_ignore_ascii_case("bearer") {
            return Err(DevslyOAuthError::InvalidTokenResponse(format!(
                "unsupported token_type `{}`",
                truncate(&token.token_type, 32)
            )));
        }
        Ok(token)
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
    #[error("Refusing to send the OAuth token to insecure endpoint `{0}` (https required)")]
    InsecureEndpoint(String),
    #[error("HTTP {status} from MCP endpoint: {body}")]
    Http { status: u16, body: String },
    #[error("Invalid JSON-RPC response: {0}")]
    InvalidResponse(String),
    #[error("MCP tool `{tool}` reported an error: {message}")]
    ToolError { tool: String, message: String },
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    #[serde(default)]
    id: serde_json::Value,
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
        if self.oauth_token.is_some() && !is_secure_or_loopback(&self.endpoint) {
            return Err(DevslyMcpError::InsecureEndpoint(self.endpoint.clone()));
        }
        let request_id = Uuid::new_v4().to_string();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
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

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(DevslyMcpError::Http {
                status: status.as_u16(),
                body: truncate(&body, 300),
            });
        }

        let parsed: JsonRpcResponse = resp.json().await?;
        if parsed.id != serde_json::Value::String(request_id) {
            return Err(DevslyMcpError::InvalidResponse(
                "response id does not match the request id".into(),
            ));
        }
        if let Some(err) = parsed.error {
            return Err(DevslyMcpError::RpcError {
                code: err.code,
                message: err.message,
            });
        }
        parsed.result.ok_or_else(|| {
            DevslyMcpError::InvalidResponse("response has neither `result` nor `error`".into())
        })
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
        let result = self
            .rpc_call(
                "tools/call",
                serde_json::json!({
                    "name": clean_name,
                    "arguments": arguments,
                }),
            )
            .await?;
        if result["isError"].as_bool().unwrap_or(false) {
            let message = result["content"][0]["text"]
                .as_str()
                .unwrap_or("tool reported an error");
            return Err(DevslyMcpError::ToolError {
                tool: clean_name.to_string(),
                message: truncate(message, 300),
            });
        }
        Ok(result)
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

    /// Minimal one-shot-per-connection HTTP server for tests. `handler` maps the raw request
    /// text (headers + body) to `(status, json_body)`.
    async fn spawn_fake_server<F>(
        handler: F,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_task = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(pos) = text.find("\r\n\r\n") {
                        let len = text[..pos]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let (status, body) = handler(&req);
                seen_task.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_appendix_b_vector() {
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let pkce = generate_devsly_pkce_challenge("c", "http://127.0.0.1:1/cb");
        assert_eq!(pkce.code_verifier.len(), 43);
        assert_eq!(
            pkce.code_challenge_s256,
            pkce_s256_challenge(&pkce.code_verifier)
        );
    }

    #[test]
    fn authorization_url_is_percent_encoded_and_carries_resource_indicator() {
        let pkce = generate_devsly_pkce_challenge_with(
            "my client&x=1",
            "http://127.0.0.1:7420/cb?a=b&c=d#frag",
            "mcp:read",
            DEVSLY_MCP_ENDPOINT,
        );
        let url = reqwest::Url::parse(&pkce.authorization_url).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["client_id"], "my client&x=1");
        assert_eq!(
            pairs["redirect_uri"],
            "http://127.0.0.1:7420/cb?a=b&c=d#frag"
        );
        assert_eq!(pairs["scope"], "mcp:read");
        assert_eq!(pairs["resource"], DEVSLY_MCP_ENDPOINT);
        assert_eq!(pairs["state"], pkce.state);
        // No parameter smuggled through the client_id / redirect_uri values.
        assert!(!pairs.contains_key("x"));
        assert!(!pairs.contains_key("c"));
        assert_eq!(url.fragment(), None);
    }

    #[test]
    fn code_verifier_is_never_serialized_or_debug_printed() {
        let pkce = generate_devsly_pkce_challenge("mirk-cli", "http://127.0.0.1:7420/cb");
        let json = serde_json::to_string(&pkce).unwrap();
        assert!(!json.contains(&pkce.code_verifier));
        assert!(!json.contains("code_verifier"));
        let dbg = format!("{pkce:?}");
        assert!(!dbg.contains(&pkce.code_verifier));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn callback_state_is_validated_before_anything_else() {
        let pkce = generate_devsly_pkce_challenge("mirk-cli", "http://127.0.0.1:7420/cb");
        let ok = format!("code=abc%20123&state={}", pkce.state);
        assert_eq!(pkce.accept_callback_query(&ok).unwrap(), "abc 123");
        assert!(matches!(
            pkce.accept_callback_query("code=abc&state=forged"),
            Err(DevslyOAuthError::StateMismatch)
        ));
        assert!(matches!(
            pkce.accept_callback_query("code=abc"),
            Err(DevslyOAuthError::StateMismatch)
        ));
        // An error response with a bad state must not be trusted either.
        assert!(matches!(
            pkce.accept_callback_query("error=access_denied&state=forged"),
            Err(DevslyOAuthError::StateMismatch)
        ));
        let denied = format!("error=access_denied&state={}", pkce.state);
        assert!(matches!(
            pkce.accept_callback_query(&denied),
            Err(DevslyOAuthError::AuthorizationDenied(_))
        ));
        let no_code = format!("state={}", pkce.state);
        assert!(matches!(
            pkce.accept_callback_query(&no_code),
            Err(DevslyOAuthError::MalformedCallback)
        ));
    }

    #[tokio::test]
    async fn token_exchange_sends_pkce_verifier_and_resource_to_fake_server() {
        let (base, seen) = spawn_fake_server(|_| {
            (
                200,
                r#"{"access_token":"at-1","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-1","scope":"mcp:read"}"#
                    .to_string(),
            )
        })
        .await;
        let pkce = generate_devsly_pkce_challenge("mirk-cli", "http://127.0.0.1:7420/cb");
        let client = DevslyOAuthClient::new(format!("{base}/oauth/token"));
        let tok = client
            .exchange_code(
                "mirk-cli",
                "http://127.0.0.1:7420/cb",
                "the-code",
                &pkce.code_verifier,
                &pkce.resource,
            )
            .await
            .unwrap();
        assert_eq!(tok.access_token, "at-1");
        assert_eq!(tok.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(tok.expires_in, Some(3600));
        assert!(!format!("{tok:?}").contains("at-1"));

        let req = seen.lock().unwrap()[0].clone();
        assert!(req.starts_with("POST /oauth/token"));
        assert!(req
            .to_ascii_lowercase()
            .contains("application/x-www-form-urlencoded"));
        let body = req.split("\r\n\r\n").nth(1).unwrap();
        let form: std::collections::HashMap<_, _> =
            reqwest::Url::parse(&format!("http://x/?{body}"))
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["code_verifier"], pkce.code_verifier);
        assert_eq!(form["resource"], DEVSLY_MCP_ENDPOINT);
        assert_eq!(form["redirect_uri"], "http://127.0.0.1:7420/cb");
    }

    #[tokio::test]
    async fn token_exchange_surfaces_oauth_errors_without_echoing_body() {
        let (base, _) = spawn_fake_server(|_| {
            (
                400,
                r#"{"error":"invalid_grant","error_description":"secret-detail"}"#.to_string(),
            )
        })
        .await;
        let client = DevslyOAuthClient::new(format!("{base}/token"));
        let err = client
            .exchange_code("c", "http://127.0.0.1/cb", "x", "v", DEVSLY_MCP_ENDPOINT)
            .await
            .unwrap_err();
        match err {
            DevslyOAuthError::TokenEndpoint { status, error } => {
                assert_eq!(status, 400);
                assert_eq!(error, "invalid_grant");
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[tokio::test]
    async fn token_exchange_refuses_plain_http_to_remote_hosts() {
        let client = DevslyOAuthClient::new("http://example.com/oauth/token");
        let err = client
            .exchange_code("c", "http://127.0.0.1/cb", "x", "v", DEVSLY_MCP_ENDPOINT)
            .await
            .unwrap_err();
        assert!(matches!(err, DevslyOAuthError::InsecureEndpoint(_)));
    }

    #[tokio::test]
    async fn mcp_client_validates_ids_tool_errors_and_insecure_endpoints() {
        // Server echoing the id with an `isError` tool result.
        let (base, _) = spawn_fake_server(|req| {
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            (
                200,
                serde_json::json!({"jsonrpc":"2.0","id":v["id"],
                    "result":{"isError":true,"content":[{"type":"text","text":"boom"}]}})
                .to_string(),
            )
        })
        .await;
        let client = DevslyMcpClient::new(format!("{base}/mcp"), Some("tok".into()));
        let err = client
            .call_tool("devsly__dns_lookup", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DevslyMcpError::ToolError { .. }), "{err:?}");

        // Server answering with a foreign id is rejected.
        let (base2, _) = spawn_fake_server(|_| {
            (
                200,
                r#"{"jsonrpc":"2.0","id":"other","result":{}}"#.to_string(),
            )
        })
        .await;
        let client2 = DevslyMcpClient::new(format!("{base2}/mcp"), None);
        assert!(matches!(
            client2.list_remote_tools().await.unwrap_err(),
            DevslyMcpError::InvalidResponse(_)
        ));

        // Bearer tokens are never sent over plain http to non-loopback hosts.
        let client3 = DevslyMcpClient::new("http://example.com/mcp".into(), Some("tok".into()));
        assert!(matches!(
            client3.list_remote_tools().await.unwrap_err(),
            DevslyMcpError::InsecureEndpoint(_)
        ));
    }
}
