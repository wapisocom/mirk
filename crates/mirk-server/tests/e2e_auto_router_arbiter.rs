//! End-to-end integration test for the background specialist Auto-Router and read-only Judge / Arbiter (`Hakem`).
//!
//! Exercises `/api/v1/route/preview`, `/api/v1/providers/probe`, and `/api/v1/threads/:id/messages`
//! against a local mock provider HTTP server (`127.0.0.1:0`) with zero external network traffic.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use mirk_bridge::{
    discoverer_for, discovery_http_client, DiscoveryService, ProviderCredentials, ProviderId,
};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[tokio::test]
async fn specialist_auto_router_and_fable_arbiter_end_to_end() {
    let root = std::env::temp_dir().join(format!("mirk-autorouter-e2e-{}", uuid::Uuid::new_v4()));
    let project = root.join("workspace");
    std::fs::create_dir_all(&project).unwrap();

    let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_ref = Arc::clone(&calls);

    let judge_queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let judge_queue_ref = Arc::clone(&judge_queue);

    let fail_once_model: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
    let fail_once_ref = Arc::clone(&fail_once_model);

    let exposed_models: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(vec![
        "claude-fable-5-2",
        "claude-sonnet-5-0",
        "claude-opus-5-5",
        "gemini-4-neon",
        "gemini-4-carbon",
    ]));
    let exposed_ref = Arc::clone(&exposed_models);

    let mock = Router::new()
        .route(
            "/api/tags",
            get(move || {
                let list: Vec<Value> = exposed_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|name| json!({"name": name}))
                    .collect();
                async move { Json(json!({ "models": list })) }
            }),
        )
        .route(
            "/api/show",
            post(|| async { Json(json!({"capabilities": ["completion"]})) }),
        )
        .route(
            "/api/chat",
            post(move |Json(req): Json<Value>| {
                let model = req["model"].as_str().unwrap_or("unknown").to_string();
                let last_prompt = req["messages"]
                    .as_array()
                    .and_then(|arr| arr.last())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("")
                    .to_string();
                calls_ref
                    .lock()
                    .unwrap()
                    .push((model.clone(), last_prompt.clone()));

                let should_fail_429 = {
                    let mut guard = fail_once_ref.lock().unwrap();
                    if guard.is_some_and(|target| target == model) {
                        *guard = None;
                        true
                    } else {
                        false
                    }
                };
                let queued_judge = if last_prompt.contains("read-only Arbiter (Judge)") {
                    judge_queue_ref.lock().unwrap().pop_front()
                } else {
                    None
                };

                async move {
                    if should_fail_429 {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"error": "rate limit exceeded, resets in 30m"})),
                        )
                            .into_response();
                    }
                    if last_prompt.contains("read-only Arbiter (Judge)") {
                        let content = queued_judge.unwrap_or_else(|| {
                            "{\"verdict\":\"approved\",\"score\":96,\"summary\":\"Verified parameterized query, interface continuity, and bounds checks.\",\"issues\":[]}".to_string()
                        });
                        Json(json!({
                            "message": {
                                "role": "assistant",
                                "content": content
                            }
                        }))
                        .into_response()
                    } else {
                        Json(json!({
                            "message": {
                                "role": "assistant",
                                "content": format!(
                                    "Handled by specialist `{model}`.\n```rust\npub struct StepContract {{\n    pub specialist: &'static str,\n}}\npub fn compute_step_contract() -> usize {{\n    let internal_weight = 21;\n    internal_weight * 2\n}}\n```"
                                )
                            }
                        }))
                        .into_response()
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_url = format!("http://{}", listener.local_addr().unwrap());
    let mock_handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let previous_host = std::env::var_os("OLLAMA_HOST");
    std::env::set_var("OLLAMA_HOST", &provider_url);

    let store = MirkStore::open_in_memory().unwrap();
    for provider in ProviderId::ALL {
        store
            .set_provider_enabled(provider.as_str(), provider == ProviderId::OllamaLocal)
            .unwrap();
    }

    let credentials = ProviderCredentials {
        ollama_host: Some(provider_url),
        ..Default::default()
    };
    let discovery =
        DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
            .with_min_force_interval(Duration::ZERO);
    let ollama = discoverer_for(ProviderId::OllamaLocal, &credentials);
    let outcome = discovery.discover(ollama.as_ref(), &root, false).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.models.len(), 5);

    let state = AppState::new(DaemonMode::Local, store.clone())
        .with_allowed_root(&root)
        .with_discovery(discovery, Some(credentials), Some(root.clone()));
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    let http = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let base = format!("http://{addr}/api/v1");

    // 1. Route preview: Simple software -> Sonnet, Fable reserved as Judge (standby, arbiter_will_run == false), target >= 95.0
    let simple_prev: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Write a simple helper function to format dates", "arbiter_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(simple_prev["task_profile"]["category"], "fast_edit");
    assert_eq!(
        simple_prev["routing"]["selected_model_slug"],
        "ollama-claude-sonnet-5-0"
    );
    assert_eq!(
        simple_prev["routing"]["recommended_arbiter"]["slug"],
        "ollama-claude-fable-5-2"
    );
    assert_eq!(simple_prev["arbiter_will_run"], false);
    assert_eq!(simple_prev["target_arbiter_score"], 95.0);
    assert_eq!(simple_prev["decomposition"]["is_multi_agent"], false);

    // 2. Route preview: Graphics / drawing -> Gemini Neon, Fable reserved as Judge
    let gfx_prev: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Draw an interactive SVG canvas vector chart with Bezier curves"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(gfx_prev["task_profile"]["category"], "graphics_visual");
    assert_eq!(
        gfx_prev["routing"]["selected_model_slug"],
        "ollama-gemini-4-neon"
    );
    assert_eq!(
        gfx_prev["routing"]["recommended_arbiter"]["slug"],
        "ollama-claude-fable-5-2"
    );

    // 3. Route preview: Security scan & fix -> Claude Opus, Fable armed as Judge (arbiter_will_run == true)
    //    Also verify false-split immunity when a security scan mentions "SVG" as an object noun!
    let sec_prev: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Run a security scan on the SVG parser for SQL injection and XSS vulnerabilities and patch them"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sec_prev["task_profile"]["category"], "security_audit");
    assert_eq!(
        sec_prev["routing"]["selected_model_slug"],
        "ollama-claude-opus-5-5"
    );
    assert_eq!(
        sec_prev["routing"]["recommended_arbiter"]["slug"],
        "ollama-claude-fable-5-2"
    );
    assert_eq!(sec_prev["arbiter_will_run"], true);
    assert_eq!(sec_prev["decomposition"]["is_multi_agent"], false);

    // 4. Route preview: Algorithms -> Opus or Carbon (never Fable), Fable armed as Judge
    let algo_prev: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Implement Tarjan strongly connected components graph algorithm with O(V+E) complexity"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(algo_prev["task_profile"]["category"], "algorithms");
    let algo_slug = algo_prev["routing"]["selected_model_slug"]
        .as_str()
        .unwrap();
    assert!(
        matches!(
            algo_slug,
            "ollama-claude-opus-5-5" | "ollama-gemini-4-carbon"
        ),
        "unexpected algorithm worker: {algo_slug}"
    );
    assert_eq!(algo_prev["arbiter_will_run"], true);

    // 5. Real chat turn: Simple prompt in Auto mode invokes ONLY Sonnet (zero extra LLM calls)
    //    while attaching Mirk's deterministic >= 95.0 internal quality scorecard across execution, routing, and data flow.
    http.post(format!("{base}/folders"))
        .json(&json!({"folder_name": "demo", "working_dir": project}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let thread: Value = http
        .post(format!("{base}/threads"))
        .json(&json!({"folder": "demo", "working_dir": project}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let tid = thread["thread_id"].as_str().unwrap();

    let simple_turn: Value = http
        .post(format!("{base}/threads/{tid}/messages"))
        .json(&json!({"prompt": "Write a simple helper function to format dates", "arbiter_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    {
        let recorded_models: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(recorded_models, vec!["claude-sonnet-5-0"]);
    }
    let last_msg = simple_turn["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["model_slug"], "ollama-claude-sonnet-5-0");
    assert_eq!(
        last_msg["arbiter"]["judge_model_slug"],
        "mirk-internal-arbiter"
    );
    assert_eq!(last_msg["arbiter"]["min_required"], 95.0);
    // No judge reviewed this turn, so it must never be reported as verified.
    assert_eq!(last_msg["arbiter"]["verdict"], "unverified");
    assert!(
        last_msg["arbiter"]["score"].as_f64().unwrap() >= 95.0,
        "expected >= 95.0 internal arbiter score: {last_msg}"
    );
    assert!(last_msg["arbiter"]["execution_score"].as_f64().unwrap() >= 95.0);
    assert!(last_msg["arbiter"]["routing_score"].as_f64().unwrap() >= 95.0);
    assert!(last_msg["arbiter"]["data_flow_score"].as_f64().unwrap() >= 95.0);
    assert!(
        simple_turn["session"]["last_arbiter_score"]
            .as_f64()
            .unwrap()
            >= 95.0
    );

    // 6. Real chat turn: Security scan & fix in Auto mode invokes Opus worker THEN Fable Judge,
    //    and persists the Judge verdict card + 95.0 sub-scores on the assistant message.
    calls.lock().unwrap().clear();
    let sec_turn: Value = http
        .post(format!("{base}/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "Run a security scan for SQL injection and XSS vulnerabilities and patch them",
            "arbiter_mode": "auto"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    {
        let recorded_models: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(recorded_models, vec!["claude-opus-5-5", "claude-fable-5-2"]);
    }
    let sec_msg = sec_turn["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(sec_msg["model_slug"], "ollama-claude-opus-5-5");
    assert_eq!(
        sec_msg["arbiter"]["judge_model_slug"],
        "ollama-claude-fable-5-2"
    );
    assert_eq!(sec_msg["arbiter"]["verdict"], "approved");
    assert_eq!(sec_msg["arbiter"]["score"], 96.0);
    assert_eq!(sec_msg["arbiter"]["min_required"], 95.0);
    assert!(sec_msg["arbiter"]["execution_score"].as_f64().unwrap() >= 95.0);
    assert!(sec_msg["arbiter"]["routing_score"].as_f64().unwrap() >= 95.0);
    assert!(sec_msg["arbiter"]["data_flow_score"].as_f64().unwrap() >= 95.0);

    // 6b. Multi-Agent Mathematical Decomposition + Seamless AST-Skeletonized Context Relay Baton:
    //     Compound 3-domain prompt splits across 3 specialist stages (Algorithms -> SVG Visual -> Security Audit)
    //     plus Fable Judge, passing upstream public Rust interfaces seamlessly via the Relay Baton!
    let compound_prompt = "1. Implement Dijkstra shortest path graph algorithm with O((V+E) log V) priority queue\n\
                           2. Draw an interactive SVG canvas vector visualization of the shortest path\n\
                           3. Run a security scan for XSS injection vulnerabilities and harden the output";
    let multi_prev: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": compound_prompt, "arbiter_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(multi_prev["decomposition"]["is_multi_agent"], true);
    let prev_steps = multi_prev["decomposition"]["steps"].as_array().unwrap();
    assert_eq!(prev_steps.len(), 3, "{multi_prev}");
    assert!(
        multi_prev["decomposition"]["net_utility_gain"]
            .as_f64()
            .unwrap()
            > 0.004
    );
    assert_eq!(
        prev_steps[1]["routing"]["selected_model_slug"],
        "ollama-gemini-4-neon"
    );
    assert_eq!(
        prev_steps[2]["routing"]["selected_model_slug"],
        "ollama-claude-opus-5-5"
    );
    for st in prev_steps {
        assert_ne!(
            st["routing"]["selected_model_slug"], "ollama-claude-fable-5-2",
            "Fable Judge must never be assigned as a worker step"
        );
    }
    assert_eq!(multi_prev["arbiter_will_run"], true);

    calls.lock().unwrap().clear();
    let multi_turn: Value = http
        .post(format!("{base}/threads/{tid}/messages"))
        .json(&json!({"prompt": compound_prompt, "arbiter_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    {
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            4,
            "expected 3 specialist workers + 1 Fable Judge: {:?}",
            recorded.iter().map(|(m, _)| m).collect::<Vec<_>>()
        );
        assert!(matches!(
            recorded[0].0.as_str(),
            "claude-opus-5-5" | "gemini-4-carbon"
        ));
        assert_eq!(recorded[1].0, "gemini-4-neon");
        assert_eq!(recorded[2].0, "claude-opus-5-5");
        assert_eq!(recorded[3].0, "claude-fable-5-2");

        // Verify seamless Context Relay Baton: Step 2 (Neon) received Step 1's AST-skeletonized Rust signatures,
        // and Step 3 (Opus) received both upstream steps!
        assert!(
            recorded[1]
                .1
                .contains("[COMPLETED UPSTREAM STEPS — LIVE CONTEXT BATON]"),
            "Step 2 missing live context baton: {}",
            recorded[1].1
        );
        assert!(
            recorded[1]
                .1
                .contains("pub fn compute_step_contract() -> usize"),
            "Step 2 baton missing AST-skeletonized upstream contract: {}",
            recorded[1].1
        );
        assert!(
            recorded[2].1.contains("Step 1/3") && recorded[2].1.contains("Step 2/3"),
            "Step 3 baton must carry both Step 1 and Step 2 summaries: {}",
            recorded[2].1
        );
    }
    let multi_msg = multi_turn["messages"].as_array().unwrap().last().unwrap();
    let summary_steps = multi_msg["arbiter"]["pipeline_steps"].as_array().unwrap();
    assert_eq!(summary_steps.len(), 3);
    assert!(summary_steps[1]["relay_tokens"].as_u64().unwrap() > 0);
    assert!(summary_steps[2]["relay_tokens"].as_u64().unwrap() > 0);
    assert_eq!(
        multi_msg["arbiter"]["judge_model_slug"],
        "ollama-claude-fable-5-2"
    );
    assert!(multi_msg["arbiter"]["execution_score"].as_f64().unwrap() >= 95.0);
    assert!(multi_msg["arbiter"]["routing_score"].as_f64().unwrap() >= 95.0);
    assert!(multi_msg["arbiter"]["data_flow_score"].as_f64().unwrap() >= 95.0);

    // 6c. Mid-pipeline rate-limit failover + 95.0 Self-Healing Judge Refinement:
    //     - Simulate HTTP 429 on `gemini-4-neon` during Step 2 -> Mirk preserves Step 1's work and fails over seamlessly!
    //     - Simulate Fable Judge scoring 78/100 (< 95.0 gate) with an actionable issue on first review ->
    //       Mirk runs 1 bounded worker self-healing refinement pass and re-verifies with Fable to reach 98/100 (>= 95.0)!
    *fail_once_model.lock().unwrap() = Some("gemini-4-neon");
    {
        let mut jq = judge_queue.lock().unwrap();
        jq.push_back(
            "{\"verdict\":\"needs_changes\",\"score\":78,\"summary\":\"Unescaped SVG node label allows XSS.\",\"issues\":[\"Escape SVG text labels before DOM insertion\"]}"
                .to_string(),
        );
        jq.push_back(
            "{\"verdict\":\"approved\",\"score\":98,\"summary\":\"SVG text labels properly escaped; >= 95 gate satisfied.\",\"issues\":[]}"
                .to_string(),
        );
    }
    calls.lock().unwrap().clear();
    let healed_turn: Value = http
        .post(format!("{base}/threads/{tid}/messages"))
        .json(&json!({"prompt": compound_prompt, "arbiter_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let healed_msg = healed_turn["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(healed_msg["arbiter"]["refinement_applied"], true);
    assert_eq!(healed_msg["arbiter"]["score"], 98.0);
    assert_eq!(healed_msg["arbiter"]["verdict"], "approved");
    let healed_steps = healed_msg["arbiter"]["pipeline_steps"].as_array().unwrap();
    assert_eq!(healed_steps.len(), 3);
    assert!(
        healed_steps[1]["failover_from"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("neon"),
        "expected Step 2 failover_from Neon after 429: {healed_steps:?}"
    );
    assert_ne!(healed_steps[1]["model_slug"], "ollama-gemini-4-neon");
    assert!(healed_msg["arbiter"]["execution_score"].as_f64().unwrap() >= 95.0);
    assert!(healed_msg["arbiter"]["routing_score"].as_f64().unwrap() >= 95.0);
    assert!(healed_msg["arbiter"]["data_flow_score"].as_f64().unwrap() >= 95.0);

    // 7. Dynamic degradation when Neon, Opus, and Fable are absent on the user's machine:
    *exposed_models.lock().unwrap() = vec!["claude-sonnet-5-0", "gemini-4-carbon"];
    http.post(format!("{base}/providers/probe"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let degraded_sec: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Run a security scan for SQL injection and patch them"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // With Opus & Fable absent, Carbon steps in for Security; no lower-tier model judges a higher-tier worker in Auto mode.
    assert_eq!(
        degraded_sec["routing"]["selected_model_slug"],
        "ollama-gemini-4-carbon"
    );

    let degraded_gfx: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Draw an SVG canvas vector diagram"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    // With Neon absent, Sonnet (BalancedCoder) steps in for GraphicsVisual and Carbon serves as frontier fallback Judge!
    assert_eq!(
        degraded_gfx["routing"]["selected_model_slug"],
        "ollama-claude-sonnet-5-0"
    );
    assert_eq!(
        degraded_gfx["routing"]["recommended_arbiter"]["slug"],
        "ollama-gemini-4-carbon"
    );

    // 8. Single-model degradation: only Sonnet exists -> handles every task cleanly without failing!
    *exposed_models.lock().unwrap() = vec!["claude-sonnet-5-0"];
    http.post(format!("{base}/providers/probe"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let single_sec: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": "Run a security scan for SQL injection and patch them"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        single_sec["routing"]["selected_model_slug"],
        "ollama-claude-sonnet-5-0"
    );
    assert!(single_sec["routing"]["recommended_arbiter"].is_null());

    let single_compound: Value = http
        .post(format!("{base}/route/preview"))
        .json(&json!({"prompt": compound_prompt}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(single_compound["decomposition"]["is_multi_agent"], false);

    server_handle.abort();
    mock_handle.abort();
    match previous_host {
        Some(val) => std::env::set_var("OLLAMA_HOST", val),
        None => std::env::remove_var("OLLAMA_HOST"),
    }
    let _ = std::fs::remove_dir_all(&root);
}
