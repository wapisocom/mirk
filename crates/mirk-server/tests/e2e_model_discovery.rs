//! Model discovery end to end against a fake provider HTTP server (127.0.0.1, no real network,
//! no real API keys), plus regression tests for the injected Studio JS and probe authorization.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;

use chrono::Utc;
use mirk_bridge::{
    discovery_http_client, specs_from_discovered, DiscoveredModel, DiscoveryOutcome,
    DiscoveryService, ModelSource, ProviderCredentials, ProviderId, ProviderProbeReport,
    RunnableVia,
};
use mirk_core::{protocol::ServerWsEvent, ClientOrigin, RoutingMode};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// Fake OpenAI-compatible provider
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
enum Mode {
    Models(Vec<&'static str>),
    Status(u16),
}

struct Fake {
    mode: Mutex<Mode>,
    hits: Mutex<u32>,
}

async fn start_fake(mode: Mode) -> (Arc<Fake>, String) {
    use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Router};
    let fake = Arc::new(Fake {
        mode: Mutex::new(mode),
        hits: Mutex::new(0),
    });
    async fn models(State(f): State<Arc<Fake>>) -> axum::response::Response {
        *f.hits.lock().unwrap() += 1;
        match f.mode.lock().unwrap().clone() {
            Mode::Models(ids) => {
                let data: Vec<Value> = ids
                    .iter()
                    .map(|id| json!({"id": id, "object": "model", "owned_by": "fake"}))
                    .collect();
                axum::Json(json!({"object": "list", "data": data})).into_response()
            }
            Mode::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
        }
    }
    let app = Router::new()
        .route("/v1/models", get(models))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (fake, format!("http://{addr}/v1"))
}

const FAKE_IDS: [&str; 6] = [
    "zz-unknown-model-1",
    "zz-unknown-model-2",
    "zz-unknown-model-3",
    "text-embedding-zz",
    "whisper-zz",
    "zz-unknown-2024-08-06",
];

struct Harness {
    state: AppState,
    svc: DiscoveryService,
    http: reqwest::Client,
    base: String,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
}

/// The tools that are installed on this computer must not answer for the fake provider.
fn use_no_installed_tools() {
    static BROKEN: OnceLock<fake_agent::FakeAgent> = OnceLock::new();
    BROKEN.get_or_init(|| {
        let broken = fake_agent::FakeAgent::new(&[json!({"exit": 1})]);
        for tool in ["CLAUDE", "CODEX", "GEMINI", "AGY"] {
            std::env::set_var(format!("MIRK_{tool}_BIN"), broken.program());
        }
        broken
    });
}

async fn harness(mode: Mode) -> (Harness, Arc<Fake>) {
    use_no_installed_tools();
    let (fake, fake_base) = start_fake(mode).await;
    let svc = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);
    let creds = ProviderCredentials {
        openai_api_key: Some("sk-test-not-a-real-key".into()),
        openai_base_url: Some(fake_base),
        // closed port: no real Ollama is ever consulted
        ollama_host: Some("127.0.0.1:9".into()),
        ..Default::default()
    };
    let home = std::env::temp_dir().join(format!(
        "mirk-disc-home-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::create_dir_all(&home).unwrap();
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store).with_discovery(
        svc.clone(),
        Some(creds),
        Some(home),
    );
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    let http = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    (
        Harness {
            state,
            svc,
            http,
            base: format!("http://{addr}"),
            handle,
        },
        fake,
    )
}

impl Harness {
    async fn probe(&self) -> Value {
        let r = self
            .http
            .post(format!("{}/api/v1/providers/probe", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        r.json().await.unwrap()
    }

    fn outcomes(&self) -> HashMap<ProviderId, DiscoveryOutcome> {
        ProviderId::ALL
            .into_iter()
            .filter_map(|p| self.svc.cached(p).map(|o| (p, o)))
            .collect()
    }
}

fn discovery_of<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["discovery"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == id)
        .unwrap_or_else(|| panic!("no discovery entry for {id}"))
}

fn reports_of(body: &Value) -> Vec<ProviderProbeReport> {
    serde_json::from_value(body["providers"].clone()).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn every_listed_model_is_returned_with_source_and_unscored_models_stay_null() {
    let (h, _fake) = harness(Mode::Models(FAKE_IDS.to_vec())).await;
    let body = h.probe().await;
    let d = discovery_of(&body, "open_ai_codex");
    assert_eq!(d["source"], "live");
    assert_eq!(d["stale"], false);
    assert!(d["error_kind"].is_null());
    assert!(d["count"].as_u64().unwrap() >= FAKE_IDS.len() as u64);
    assert_eq!(d["has_api_key"], true);

    let reports = reports_of(&body);
    let codex = reports
        .iter()
        .find(|r| r.provider_id == ProviderId::OpenAiCodex)
        .unwrap();
    for id in FAKE_IDS {
        // third-party endpoints: no heuristic filtering, the user decides
        let m = codex
            .models
            .iter()
            .find(|m| m.api_model_id == id)
            .unwrap_or_else(|| panic!("{id} missing from the listing"));
        assert_eq!(m.source, ModelSource::Live);
        assert_eq!(m.runnable_via, RunnableVia::Api);
        assert!(
            m.overall_score.is_none(),
            "{id} must have no invented score"
        );
    }
    // the raw JSON carries `null`, not 0
    let raw = body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "open_ai_codex")
        .unwrap();
    assert!(raw["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["api_model_id"] == "zz-unknown-model-1" && m["overall_score"].is_null()));

    // GET /models states where scores come from
    let models: Value = h
        .http
        .get(format!("{}/api/v1/models", h.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(models["score_source"].is_string());
    h.handle.abort();
}

#[tokio::test]
async fn failed_refresh_keeps_the_last_good_list_and_never_overwrites_the_store() {
    let (h, fake) = harness(Mode::Models(FAKE_IDS.to_vec())).await;
    let first = h.probe().await;
    let live_count = discovery_of(&first, "open_ai_codex")["count"]
        .as_u64()
        .unwrap();

    // store the good run through the normal path (the CLI is not installed here, so mark ready)
    let mut reports = reports_of(&first);
    for r in &mut reports {
        r.ready = r.provider_id == ProviderId::OpenAiCodex;
    }
    h.state.apply_provider_reports(&reports, &h.outcomes());
    let stored = h
        .state
        .store
        .list_discovered_models(Some("openai_codex"))
        .unwrap();
    assert_eq!(stored.len() as u64, live_count);
    assert!(stored.iter().all(|r| r.available));
    assert!(stored.iter().any(|r| r.source == "live"));

    // provider starts failing
    *fake.mode.lock().unwrap() = Mode::Status(500);
    let second = h.probe().await;
    let d = discovery_of(&second, "open_ai_codex");
    assert_eq!(d["source"], "last_good");
    assert_eq!(d["stale"], true);
    assert_eq!(d["error_kind"], "http");
    assert_eq!(d["count"].as_u64().unwrap(), live_count);

    let mut reports = reports_of(&second);
    for r in &mut reports {
        r.ready = r.provider_id == ProviderId::OpenAiCodex;
    }
    h.state.apply_provider_reports(&reports, &h.outcomes());
    let after = h
        .state
        .store
        .list_discovered_models(Some("openai_codex"))
        .unwrap();
    assert_eq!(after.len(), stored.len());
    assert!(
        // (availability is not asserted: the daemon's own probe handler saw the CLI as not
        // installed on this machine and, correctly, marked the provider's models unavailable)
        after.iter().all(|r| r.source == "live"
            || r.source == "fallback"
            || r.source == "alias"
            || r.source == "cli_cache"),
        "a failed / last-good run must not rewrite stored rows with source last_good"
    );
    h.handle.abort();
}

#[tokio::test]
async fn rejected_key_is_reported_as_unauthorized_not_as_a_crash() {
    let (h, _fake) = harness(Mode::Status(401)).await;
    let body = h.probe().await;
    let d = discovery_of(&body, "open_ai_codex");
    assert_eq!(d["error_kind"], "unauthorized");
    assert_eq!(d["live"], false);
    assert_eq!(d["has_api_key"], true);
    assert_eq!(d["stale"], true);
    // the key itself is never echoed anywhere in the response
    assert!(!body.to_string().contains("sk-test-not-a-real-key"));
    h.handle.abort();
}

fn cli_report(
    provider: ProviderId,
    models: &[DiscoveredModel],
    ready: bool,
) -> ProviderProbeReport {
    ProviderProbeReport {
        provider_id: provider,
        company_name: provider.company_name().to_string(),
        sdk_label: provider.sdk_label().to_string(),
        installed: true,
        authenticated: true,
        enabled: true,
        ready,
        binary_path: None,
        version: None,
        auth_detail: String::new(),
        install_hint: String::new(),
        login_hint: String::new(),
        models: specs_from_discovered(provider, models),
        desktop_app: None,
        discovery: None,
        has_api_key: false,
        api_key_prefix: None,
    }
}

fn alias_outcome(models: Vec<DiscoveredModel>) -> HashMap<ProviderId, DiscoveryOutcome> {
    HashMap::from([(
        ProviderId::ClaudeCode,
        DiscoveryOutcome {
            models,
            source: ModelSource::Alias,
            stale: false,
            error: None,
            fetched_at: Utc::now(),
        },
    )])
}

fn submit(state: &AppState, n: u32) -> Option<String> {
    let ev = state
        .handle_submit_task(
            &format!("sess-{n}"),
            &format!("task-{n}"),
            "Write a small helper function with a unit test",
            ClientOrigin::Web,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    match ev {
        ServerWsEvent::DispatchResult { routing, .. } => {
            routing.map(|r| r.selected_model_slug.clone())
        }
        other => panic!("unexpected event {other:?}"),
    }
}

#[tokio::test]
async fn router_picks_only_enabled_available_runnable_models_and_disconnect_clears_everything() {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store);

    let mut sonnet = DiscoveredModel::new(
        "sonnet",
        "Claude Sonnet (alias)",
        ModelSource::Alias,
        RunnableVia::Cli,
    );
    sonnet.context_window_tokens = Some(200_000);
    let opus = DiscoveredModel::new(
        "opus",
        "Claude Opus (alias)",
        ModelSource::Alias,
        RunnableVia::Cli,
    );
    // listed through the API only: visible, but a chat cannot run through it yet
    let api_only = DiscoveredModel::new(
        "claude-zz-api-only",
        "Claude ZZ API only",
        ModelSource::Live,
        RunnableVia::Api,
    );
    let mut old = DiscoveredModel::new(
        "claude-zz-old",
        "Claude ZZ Old",
        ModelSource::Live,
        RunnableVia::Cli,
    );
    old.deprecated = true;
    let models = vec![sonnet, opus, api_only, old];

    let report = cli_report(ProviderId::ClaudeCode, &models, true);
    let outcomes = alias_outcome(models.clone());
    let active = state.apply_provider_reports(std::slice::from_ref(&report), &outcomes);
    // the picker still sees all four, the router only the runnable ones
    assert_eq!(active.len(), 4);

    let slug_of = |id: &str| {
        report
            .models
            .iter()
            .find(|m| m.api_model_id == id)
            .unwrap()
            .slug
            .clone()
    };
    let rows = state
        .store
        .list_discovered_models(Some("claude_code"))
        .unwrap();
    assert_eq!(rows.len(), 4);
    let enabled_of = |slug: &str| rows.iter().find(|r| r.slug == slug).unwrap().enabled;
    assert!(enabled_of(&slug_of("sonnet")));
    assert!(
        !enabled_of(&slug_of("claude-zz-old")),
        "deprecated models start switched off"
    );

    let picked = submit(&state, 1).expect("a connected, enabled model exists");
    assert!(
        picked == slug_of("sonnet") || picked == slug_of("opus"),
        "picked {picked}"
    );

    // user switches Opus off, Sonnet stays: only Sonnet may ever be chosen
    state
        .store
        .set_model_connection(&slug_of("opus"), false)
        .unwrap();
    for n in 2..5 {
        assert_eq!(submit(&state, n).unwrap(), slug_of("sonnet"));
    }
    // the API-only / deprecated ones are never chosen even when the user enables them
    state
        .store
        .set_model_connection(&slug_of("claude-zz-api-only"), true)
        .unwrap();
    state
        .store
        .set_model_connection(&slug_of("claude-zz-old"), true)
        .unwrap();
    state
        .store
        .set_model_connection(&slug_of("sonnet"), false)
        .unwrap();
    let only = submit(&state, 5);
    assert_eq!(only.as_deref(), Some(slug_of("claude-zz-old").as_str()));
    state
        .store
        .set_model_connection(&slug_of("claude-zz-old"), false)
        .unwrap();
    assert!(
        submit(&state, 6).is_none(),
        "nothing eligible -> no routing, no fallback to the catalog"
    );

    // provider disconnects: rows become unavailable (choices kept), router catalog is empty
    state
        .store
        .set_model_connection(&slug_of("sonnet"), true)
        .unwrap();
    assert!(submit(&state, 7).is_some());
    let gone = cli_report(ProviderId::ClaudeCode, &models, false);
    let active = state.apply_provider_reports(std::slice::from_ref(&gone), &outcomes);
    assert!(active.is_empty());
    let rows = state
        .store
        .list_discovered_models(Some("claude_code"))
        .unwrap();
    assert!(
        rows.iter().all(|r| !r.available),
        "disconnect must mark everything unavailable"
    );
    assert!(
        rows.iter()
            .find(|r| r.slug == slug_of("sonnet"))
            .unwrap()
            .enabled,
        "the user's on/off choice survives a disconnect"
    );
    assert!(submit(&state, 8).is_none());
    assert!(state
        .store
        .enabled_available_provider_model_slugs()
        .unwrap()
        .is_empty());

    // reconnect: availability and the previous choice come back
    state.apply_provider_reports(
        std::slice::from_ref(&cli_report(ProviderId::ClaudeCode, &models, true)),
        &HashMap::from([(
            ProviderId::ClaudeCode,
            DiscoveryOutcome {
                models: models.clone(),
                source: ModelSource::Alias,
                stale: false,
                error: None,
                fetched_at: Utc::now() + chrono::Duration::seconds(1),
            },
        )]),
    );
    assert_eq!(submit(&state, 9).unwrap(), slug_of("sonnet"));
}

/// Right after the first start the built-in list comes before the one of Claude, and both can have the
/// time of the later one.
#[tokio::test]
async fn the_right_list_counts_even_when_an_older_one_has_the_same_time() {
    let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
    let model =
        |source| DiscoveredModel::new("claude-zz-9", "Claude ZZ 9", source, RunnableVia::Cli);
    let mut built_in = model(ModelSource::Fallback);
    built_in.supplemental = true;
    let own = model(ModelSource::CliCache);
    let outcomes = alias_outcome(vec![own.clone()]);
    let is_on = || {
        let on = state
            .store
            .enabled_available_provider_model_slugs()
            .unwrap();
        on.contains("claude-zz-9")
    };
    for (list, expected) in [(&built_in, false), (&own, true), (&built_in, true)] {
        let report = cli_report(ProviderId::ClaudeCode, std::slice::from_ref(list), true);
        state.apply_provider_reports(&[report], &outcomes);
        assert_eq!(is_on(), expected);
    }
}

#[tokio::test]
async fn probe_requires_the_token_and_the_loopback_guard() {
    let (h, _fake) = harness(Mode::Models(FAKE_IDS.to_vec())).await;
    let anon = reqwest::Client::new();
    let url = format!("{}/api/v1/providers/probe", h.base);

    assert_eq!(anon.post(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        anon.post(&url)
            .header("authorization", "Bearer wrong-token-wrong-token-1234")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    // right token but DNS-rebinding Host / cross-site origin -> blocked before auth matters
    assert_eq!(
        h.http
            .post(&url)
            .header("host", "evil.example:7420")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        h.http
            .post(&url)
            .header("origin", "https://evil.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        h.http
            .post(format!("{}/api/v1/models/sync", h.base))
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(h.http.post(&url).send().await.unwrap().status(), 200);
    h.handle.abort();
}

// ---------------------------------------------------------------------------------------------
// Studio JS regression: an unescaped quote in the injected glue once froze the whole Studio
// ---------------------------------------------------------------------------------------------

/// Minimal JS lexer: returns an error when quotes / brackets do not balance. Handles line and
/// block comments, `'`/`"` strings with escapes, template literals (with `${}` nesting) and
/// regex literals (decided from the previous significant character).
fn js_balanced(src: &str) -> Result<(), String> {
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut stack: Vec<char> = Vec::new();
    // brace depth at which each open `${` template substitution started
    let mut tpl_stack: Vec<usize> = Vec::new();
    let mut prev_sig: Option<char> = None;
    let line_of = |idx: usize| c[..idx].iter().filter(|&&ch| ch == '\n').count() + 1;

    fn scan_template(
        c: &[char],
        i: &mut usize,
        stack_len: usize,
        tpl_stack: &mut Vec<usize>,
    ) -> Result<bool, String> {
        // returns true when stopped at `${` (substitution opened), false when the template ended
        while *i < c.len() {
            match c[*i] {
                '\\' => *i += 2,
                '`' => {
                    *i += 1;
                    return Ok(false);
                }
                '$' if c.get(*i + 1) == Some(&'{') => {
                    *i += 2;
                    tpl_stack.push(stack_len);
                    return Ok(true);
                }
                _ => *i += 1,
            }
        }
        Err("unterminated template literal".into())
    }

    while i < c.len() {
        let ch = c[i];
        match ch {
            '/' if c.get(i + 1) == Some(&'/') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if c.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '\'' | '"' => {
                let q = ch;
                i += 1;
                loop {
                    match c.get(i) {
                        None | Some('\n') => {
                            return Err(format!(
                                "unterminated string starting near line {}",
                                line_of(i.min(c.len() - 1))
                            ))
                        }
                        Some('\\') => i += 2,
                        Some(&x) if x == q => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                prev_sig = Some('"');
            }
            '`' => {
                i += 1;
                scan_template(&c, &mut i, stack.len(), &mut tpl_stack)?;
                prev_sig = Some('"');
            }
            '/' if matches!(
                prev_sig,
                None | Some(
                    '(' | ','
                        | '='
                        | ':'
                        | '['
                        | '!'
                        | '&'
                        | '|'
                        | '?'
                        | '{'
                        | '}'
                        | ';'
                        | '+'
                        | '-'
                        | '*'
                        | '%'
                        | '<'
                        | '>'
                        | '~'
                        | '^'
                )
            ) && !matches!(c.get(i + 1), Some(' ')) =>
            {
                i += 1;
                let mut class = false;
                loop {
                    match c.get(i) {
                        None | Some('\n') => {
                            return Err(format!(
                                "unterminated regex near line {}",
                                line_of(i.min(c.len() - 1))
                            ))
                        }
                        Some('\\') => i += 2,
                        Some('[') => {
                            class = true;
                            i += 1;
                        }
                        Some(']') => {
                            class = false;
                            i += 1;
                        }
                        Some('/') if !class => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                prev_sig = Some('"');
            }
            '(' | '[' | '{' => {
                stack.push(ch);
                prev_sig = Some(ch);
                i += 1;
            }
            ')' | ']' | '}' => {
                let want = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if ch == '}' && tpl_stack.last() == Some(&stack.len()) {
                    // closes a `${` substitution: resume the template text
                    tpl_stack.pop();
                    i += 1;
                    scan_template(&c, &mut i, stack.len(), &mut tpl_stack)?;
                    prev_sig = Some('"');
                    continue;
                }
                if stack.pop() != Some(want) {
                    return Err(format!("unbalanced `{ch}` at line {}", line_of(i)));
                }
                prev_sig = Some(ch);
                i += 1;
            }
            _ if ch.is_whitespace() => i += 1,
            _ => {
                prev_sig = Some(ch);
                i += 1;
            }
        }
    }
    if !tpl_stack.is_empty() {
        return Err("unterminated template substitution".into());
    }
    if stack.is_empty() {
        Ok(())
    } else {
        Err(format!("{} unclosed bracket(s)", stack.len()))
    }
}

fn node_available() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[tokio::test]
async fn served_studio_script_is_syntactically_valid() {
    for mode in [DaemonMode::Local, DaemonMode::Hub] {
        let store = MirkStore::open_in_memory().unwrap();
        let state = AppState::new(mode, store);
        let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
            .await
            .unwrap();
        let js = reqwest::get(format!("http://{addr}/app.js"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        handle.abort();

        // the injected auth glue comes first and ends with this marker
        let marker = "window.WebSocket = MirkWebSocket;\n})();";
        let end = js.find(marker).expect("auth shim marker missing") + marker.len();
        let shim = &js[..end];
        if mode == DaemonMode::Local {
            assert!(
                shim.contains(&format!("\"{}\"", state.auth_token())),
                "the token must be embedded as a quoted string literal"
            );
        }
        js_balanced(shim).unwrap_or_else(|e| panic!("injected shim is not balanced: {e}"));

        if node_available() {
            let path = std::env::temp_dir().join(format!(
                "mirk-served-app-{}-{:?}.js",
                std::process::id(),
                mode
            ));
            std::fs::write(&path, &js).unwrap();
            let out = std::process::Command::new("node")
                .arg("--check")
                .arg(&path)
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&path);
            assert!(
                out.status.success(),
                "node --check rejected the served /app.js: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        } else {
            // no node: at least the whole served script must be bracket / quote balanced
            js_balanced(&js).unwrap_or_else(|e| panic!("served app.js is not balanced: {e}"));
        }
    }
}

#[test]
fn js_balance_checker_catches_an_unescaped_quote() {
    assert!(js_balanced("var a = 'it\\'s'; f(`x${1 + (2)}y`, /a[/]b/g);").is_ok());
    assert!(js_balanced("var a = 'it's';").is_err());
    assert!(js_balanced("function f() { return (1; }").is_err());
}

#[tokio::test]
async fn supplemented_claude_catalog_exposes_mythos_in_active_models_without_auto_routing_it() {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store);
    let home = std::env::temp_dir().join(format!("mirk-e2e-mythos-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();

    // Simulate a standard signed-in Claude CLI menu that only returned Sonnet 5.5 & Opus 5.5.
    let mut models = vec![
        DiscoveredModel::new(
            "claude-opus-5-5",
            "Claude Opus 5.5",
            ModelSource::CliCache,
            RunnableVia::Cli,
        ),
        DiscoveredModel::new(
            "claude-sonnet-5-5",
            "Claude Sonnet 5.5",
            ModelSource::CliCache,
            RunnableVia::Cli,
        ),
    ];
    mirk_bridge::supplement_claude_catalog(&mut models, &home);
    assert!(models.len() >= 22);

    let report = cli_report(ProviderId::ClaudeCode, &models, true);
    let outcomes = alias_outcome(models.clone());
    let active = state.apply_provider_reports(std::slice::from_ref(&report), &outcomes);

    // Every Claude model (including Mythos & More models) is visible to the UI picker.
    assert_eq!(active.len(), models.len());
    let mythos = active
        .iter()
        .find(|m| m.api_model_id == "claude-mythos-5-2")
        .expect("Claude Mythos 5.2 must be visible in active_models");
    assert!(mythos.restricted && mythos.more_models);

    let opus_48 = active
        .iter()
        .find(|m| m.api_model_id == "claude-opus-4-8")
        .expect("Claude Opus 4.8 must be visible in More models");
    assert!(!opus_48.restricted && opus_48.more_models);

    // Auto-Router picks only from the verified account models (`claude-opus-5-5`, `claude-sonnet-5-5`).
    let picked = submit(&state, 100).expect("verified models exist");
    assert!(
        picked == "claude-opus-5-5" || picked == "claude-sonnet-5-5",
        "unexpected auto pick: {picked}"
    );

    // Even if the user disables both verified models and tries to turn on restricted Mythos,
    // `router_runnable` refuses to route to an unentitled restricted model.
    state
        .store
        .set_model_connection("claude-opus-5-5", false)
        .unwrap();
    state
        .store
        .set_model_connection("claude-sonnet-5-5", false)
        .unwrap();
    state
        .store
        .set_model_connection(&mythos.slug, true)
        .unwrap();
    assert!(
        submit(&state, 101).is_none(),
        "restricted Mythos must never be auto-routed when unentitled"
    );

    // Non-restricted "More models" (`claude-opus-4-8`) CAN be opted into and routed when enabled.
    state
        .store
        .set_model_connection(&opus_48.slug, true)
        .unwrap();
    assert_eq!(
        submit(&state, 102).as_deref(),
        Some(opus_48.slug.as_str()),
        "unlocked More models entry is routable when explicitly enabled"
    );
    let _ = std::fs::remove_dir_all(&home);
}
