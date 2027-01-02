//! Mirk with scripted stand-ins for Claude Code, Codex and Antigravity, over HTTP.

#![allow(dead_code)] // Not every test uses every part.

use super::fake_agent::FakeAgent;
use mirk_bridge::{DiscoveryService, ProviderCredentials, ProviderId};
use mirk_core::protocol::{ServerWsEvent, StreamChannel};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use reqwest::Method;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex, MutexGuard};
use tokio::task::JoinSet;

type Texts = Arc<std::sync::Mutex<Vec<String>>>;

/// Ending the programs of a turn can take long on a busy computer.
pub const LIMIT: Duration = Duration::from_secs(120);

/// The programs and the home are found through variables of the whole process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A tool that answers what Mirk asks before a chat, and then plays `parts`.
fn tool(before: Vec<Value>, parts: &[Vec<Value>]) -> FakeAgent {
    let rest = vec![json!({"args": []}), json!({"exit": 1})];
    FakeAgent::new(&[before, parts.concat(), rest].concat())
}

pub fn says(words: &[&str], text: &str) -> Vec<Value> {
    vec![
        json!({ "args": words }),
        json!({ "raw": text }),
        json!({"exit": 0}),
    ]
}

/// Claude Code, signed in. Each part of the script begins with its own `args`. It has one model, so
/// that all messages of a chat go to the same one.
pub fn claude(parts: &[Vec<Value>]) -> FakeAgent {
    claude_with(&["claude-opus-4-8"], parts)
}

pub fn claude_with(models: &[&str], parts: &[Vec<Value>]) -> FakeAgent {
    let model = |id: &&str| json!({"value": id, "displayName": id});
    claude_menu(models.iter().map(model).collect(), parts)
}

/// Models as Claude Code describes them itself.
pub fn claude_menu(models: Vec<Value>, parts: &[Vec<Value>]) -> FakeAgent {
    let before = [
        says(&["--version"], "2.1.400 (Claude Code)"),
        says(&["auth"], r#"{"loggedIn":true,"authMethod":"claude.ai"}"#),
        says(&["--help"], "  --effort <level>  Effort level"),
    ];
    let menu = json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": "r", "response": {"models": models}}});
    let menu = says(&["--input-format"], &menu.to_string());
    tool(before.concat(), &[parts, &[menu]].concat())
}

/// Codex, signed in with ChatGPT and able to work in the cloud.
pub fn codex(parts: &[Vec<Value>]) -> FakeAgent {
    let before = [
        says(&["--version"], "codex-cli 0.179.0"),
        says(&["login", "status"], "Logged in using ChatGPT"),
        says(&["exec", "--help"], "  --cloud  Run it in the cloud"),
    ];
    tool(before.concat(), parts)
}

pub struct App {
    pub http: reqwest::Client,
    pub base: String,
    pub store: MirkStore,
    pub claude: FakeAgent,
    pub codex: FakeAgent,
    pub state: AppState,
    pub events: broadcast::Receiver<ServerWsEvent>,
    drafts: Texts,
    _listening: JoinSet<()>,
    pub root: PathBuf,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    _others: FakeAgent,
    _alone: MutexGuard<'static, ()>,
}

impl App {
    pub async fn start(claude: FakeAgent, codex: FakeAgent, on: &[ProviderId]) -> Self {
        Self::start_with(MirkStore::open_in_memory().unwrap(), claude, codex, on).await
    }

    pub async fn start_with(
        store: MirkStore,
        claude: FakeAgent,
        codex: FakeAgent,
        on: &[ProviderId],
    ) -> Self {
        let alone = ONE_AT_A_TIME.lock().await;
        let root = std::env::temp_dir().join(format!("mirk-tools-{}", new_id()));
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(root.join("demo")).unwrap();
        let others = FakeAgent::new(&[json!({"exit": 1})]);
        for (name, value) in [
            ("MIRK_CLAUDE_BIN", claude.program()),
            ("MIRK_CODEX_BIN", codex.program()),
            ("MIRK_AGY_BIN", others.program()),
            ("MIRK_GEMINI_BIN", others.program()),
            ("MIRK_AUTO_INSTALL", "0".into()),
            ("HOME", home.clone()),
            ("USERPROFILE", home.clone()),
            ("APPDATA", home.join("roaming")),
            ("LOCALAPPDATA", home.join("local")),
            ("CLAUDE_CONFIG_DIR", home.join(".claude")),
            ("CODEX_HOME", home.join(".codex")),
        ] {
            std::env::set_var(name, value);
        }
        for provider in ProviderId::ALL {
            let is_on = on.contains(&provider);
            let name = provider.as_str();
            store.set_provider_enabled(name, is_on).unwrap();
        }
        let credentials = ProviderCredentials {
            ollama_host: Some("127.0.0.1:9".into()),
            ..Default::default()
        };
        let state = AppState::new(DaemonMode::Local, store.clone())
            .with_allowed_root(&root)
            .with_discovery(DiscoveryService::default(), Some(credentials), Some(home));
        let events = state.events_tx.subscribe();
        let drafts = Texts::default();
        let mut listening = JoinSet::new();
        listening.spawn(note_drafts(state.clone(), Arc::clone(&drafts)));
        let mut headers = reqwest::header::HeaderMap::new();
        let token = format!("Bearer {}", state.auth_token());
        headers.insert(reqwest::header::AUTHORIZATION, token.parse().unwrap());
        let (addr, server) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
            .await
            .unwrap();
        let app = Self {
            http: reqwest::Client::builder()
                .no_proxy()
                // The other tests wait for this one.
                .timeout(LIMIT)
                .default_headers(headers)
                .build()
                .unwrap(),
            base: format!("http://{addr}/api/v1"),
            store,
            claude,
            codex,
            state,
            events,
            drafts,
            _listening: listening,
            root,
            server,
            _others: others,
            _alone: alone,
        };
        // The models of the tools are known from here on.
        let probe = "/providers/probe";
        let (status, body) = app.call(Method::POST, probe, json!({})).await;
        assert_eq!(status, 200, "{body}");
        app
    }

    pub async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        self.answer_to(
            self.http.request(method, format!("{}{path}", self.base)),
            body,
        )
        .await
    }

    /// As a page does it: with a name for the request, so that a repeat of it is known.
    pub async fn post_as(&self, name: &str, path: &str, body: Value) -> (u16, Value) {
        let request = self.http.post(format!("{}{path}", self.base));
        self.answer_to(request.header("x-mirk-request", name), body)
            .await
    }

    async fn answer_to(&self, request: reqwest::RequestBuilder, body: Value) -> (u16, Value) {
        let answer = request.json(&body).send().await.unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    /// Adds a picture for a message that is still written.
    pub async fn add_picture(&self, chat: &str, bytes: &[u8]) -> (u16, Value) {
        let url = format!("{}/threads/{chat}/pictures", self.base);
        let answer = self.http.post(url).body(bytes.to_vec()).send().await;
        let answer = answer.unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    pub async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call(Method::GET, path, json!({})).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// A chat in the project folder.
    pub async fn chat(&self) -> String {
        let body = json!({"folder": "demo", "working_dir": self.root.join("demo")});
        let (status, thread) = self.call(Method::POST, "/threads", body).await;
        assert!(status < 300, "{thread}");
        thread["thread_id"].as_str().unwrap().to_owned()
    }

    pub async fn send(&self, chat: &str, body: Value) -> (u16, Value) {
        let path = format!("/threads/{chat}/messages");
        self.call(Method::POST, &path, body).await
    }

    /// Sends a message that must be answered, and returns the answer.
    pub async fn ask(&self, chat: &str, prompt: &str) -> String {
        let (status, body) = self.send(chat, json!({ "prompt": prompt })).await;
        assert_eq!(status, 200, "{body}\n{}", self.what_happened());
        let last = body["messages"].as_array().unwrap().last().unwrap();
        last["content"].as_str().unwrap().to_owned()
    }

    /// Role and text of every message.
    pub async fn messages(&self, chat: &str) -> Vec<(String, String)> {
        let detail = self.get(&format!("/threads/{chat}")).await;
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        let all = detail["messages"].as_array().unwrap().iter();
        all.map(|m| (text(&m["role"]), text(&m["content"])))
            .collect()
    }

    pub async fn stop(&self, chat: &str) {
        let path = format!("/threads/{chat}/cancel");
        let (status, body) = self.call(Method::POST, &path, json!({})).await;
        assert_eq!(status, 200, "{body}");
    }

    pub async fn chats(&self) -> Vec<String> {
        let threads = self.store.list_threads().unwrap();
        threads.into_iter().map(|t| t.thread_id).collect()
    }

    /// Waits for the next question, as a page does.
    pub async fn question(&mut self) -> Value {
        let found = tokio::time::timeout(LIMIT, async {
            loop {
                match self.events.recv().await {
                    Ok(ServerWsEvent::AgentApproval { approval, .. }) => return approval,
                    Err(broadcast::error::RecvError::Closed) => panic!("closed"),
                    _ => {}
                }
            }
        });
        found.await.unwrap_or_else(|_| {
            panic!("no question came: {}", self.what_happened());
        })
    }

    pub async fn decide(&self, chat: &str, id: &str, decision: Value) -> (u16, Value) {
        let path = format!("/threads/{chat}/approvals/{id}");
        let body = json!({ "decision": decision });
        self.call(Method::POST, &path, body).await
    }

    pub async fn open_questions(&self, chat: &str) -> Vec<Value> {
        let body = self.get(&format!("/threads/{chat}/approvals")).await;
        body["approvals"].as_array().unwrap().clone()
    }

    /// The live answers that a page was shown so far.
    pub fn drafts(&mut self) -> Vec<String> {
        std::mem::take(&mut self.drafts.lock().unwrap())
    }

    /// Closes Mirk as the desktop window does.
    pub async fn close(&mut self) {
        self.state.request_shutdown();
        let ended = tokio::time::timeout(LIMIT, &mut self.server).await;
        ended.expect("Mirk ends").unwrap().unwrap();
    }

    pub fn what_happened(&self) -> String {
        let of = |tool: &FakeAgent| {
            let starts: Vec<_> = tool.starts().into_iter().map(|s| s.args).collect();
            format!("{starts:?} off script: {:?}", tool.off_script())
        };
        format!("claude {}\ncodex {}", of(&self.claude), of(&self.codex))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let waited = tokio::time::timeout(LIMIT, waiting).await;
    waited.unwrap_or_else(|_| panic!("waited too long: {what}"));
}

/// An event only says that there is more text.
async fn note_drafts(state: AppState, drafts: Texts) {
    let mut events = state.events_tx.subscribe();
    while let Ok(event) = events.recv().await {
        if let ServerWsEvent::AgentStreamChunk {
            session_id,
            stream: StreamChannel::AssistantDraft,
            ..
        } = event
        {
            drafts.lock().unwrap().extend(state.live_text(&session_id));
        }
    }
}
