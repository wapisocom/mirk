//! End-to-end integration test for Morse Private Inference API Mode (`ProviderId::MorseApi`):
//! 1. Rejecting an invalid `sk_morse_...` key without storing it.
//! 2. Connecting via `POST /api/v1/providers/morse_api/api-key` (only API key needed).
//! 3. Live `/v1/models` discovery (including `deepseek/deepseek-v4.1-flash-1017-abliterated`)
//!    without ever leaking the raw API key in `/api/v1/providers`.
//! 4. Executing a full Mirk chat turn through Morse's native workspace-sandboxed Agentic Tool
//!    Runtime (`write_file` tool call -> real file created in thread `working_dir` -> final reply).
//! 5. Disconnecting cleanly via `DELETE /api/v1/providers/morse_api/api-key`.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use mirk_bridge::{discovery_http_client, DiscoveryService};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VALID_KEY: &str = "sk_morse_9aBc1234567890abcdef";

#[derive(Default)]
struct MockMorseState {
    chat_requests: Mutex<Vec<Value>>,
}

fn check_bearer(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h == format!("Bearer {VALID_KEY}"))
}

async fn start_mock_morse() -> (Arc<MockMorseState>, String) {
    let st = Arc::new(MockMorseState::default());

    let app = Router::new()
        .route(
            "/v1/key",
            get(|headers: HeaderMap| async move {
                if !check_bearer(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "error": {
                                "code": "invalid_api_key",
                                "message": "Unknown or revoked Morse API key"
                            }
                        })),
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "object": "key",
                        "prefix": "sk_morse_9aBc",
                        "status": "active",
                        "min_privacy": "private",
                        "spend_limit": null,
                        "spend_remaining": null,
                        "account": {
                            "balance_micros": 0,
                            "rate_limit_rpm": 600
                        }
                    })),
                )
                    .into_response()
            }),
        )
        .route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                if !check_bearer(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({
                    "object": "list",
                    "data": [
                        {
                            "id": "deepseek/deepseek-v4.1-flash-1017-abliterated",
                            "object": "model",
                            "type": "chat",
                            "label": "DeepSeek V4.1 Flash 1017 Uncensored",
                            "uncensored": true,
                            "method": "abliterated",
                            "reasoning_efforts": ["none", "low", "high", "max"],
                            "context_length": 1_048_576,
                            "max_output_tokens": 131_072
                        },
                        {
                            "id": "z-ai/glm-5.3-flash",
                            "object": "model",
                            "type": "chat",
                            "label": "GLM 5.3 Flash",
                            "reasoning_efforts": ["low", "high"],
                            "context_length": 1_048_576
                        }
                    ]
                }))
                .into_response()
            }),
        )
        .route(
            "/v1/chat/completions",
            post(
                |State(st): State<Arc<MockMorseState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    if !check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let mut guard = st.chat_requests.lock().unwrap();
                    guard.push(body.clone());
                    let turn_num = guard.len();
                    drop(guard);

                    // Turn 1: model invokes `write_file` tool inside Mirk's workspace
                    let has_tool_reply = body["messages"]
                        .as_array()
                        .is_some_and(|msgs| msgs.iter().any(|m| m["role"] == "tool"));

                    if !has_tool_reply && turn_num == 1 {
                        Json(json!({
                            "id": "chatcmpl-morse-1",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "reasoning_content": "Creating note.txt in the active workspace.",
                                    "tool_calls": [{
                                        "id": "call_write_1",
                                        "type": "function",
                                        "function": {
                                            "name": "write_file",
                                            "arguments": "{\"path\":\"note.txt\",\"content\":\"Morse agent works natively in Mirk!\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }))
                        .into_response()
                    } else {
                        Json(json!({
                            "id": "chatcmpl-morse-2",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "Created `note.txt` via Morse Private Inference API."
                                },
                                "finish_reason": "stop"
                            }]
                        }))
                        .into_response()
                    }
                },
            ),
        )
        .with_state(st.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (st, format!("http://{addr}/v1"))
}

#[tokio::test]
async fn morse_api_key_connects_discovers_models_and_executes_agentic_workspace_turns() {
    let (_mock, morse_base) = start_mock_morse().await;
    let home = std::env::temp_dir().join(format!("mirk-e2e-morse-home-{}", uuid::Uuid::new_v4()));
    let project_dir =
        std::env::temp_dir().join(format!("mirk-e2e-morse-proj-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();

    let svc = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);
    let store = MirkStore::open_in_memory().unwrap();
    // Disable any host CLIs so only Morse runs when connected
    for p in mirk_bridge::ProviderId::ALL {
        store.set_provider_enabled(p.as_str(), false).unwrap();
    }

    // `creds_override = None` so `AppState` reads `<home>/.mirk/credentials.json` live!
    let state = AppState::new(DaemonMode::Local, store.clone())
        .with_allowed_root(&project_dir)
        .with_discovery(svc, None, Some(home.clone()));
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let base = format!("http://{addr}");

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    let http = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();

    // 0. Even before entering an API key, `GET /api/v1/providers` exposes Morse's built-in
    //    model catalog (including `deepseek/deepseek-v4.1-flash-1017-abliterated`) for the Models picker.
    let initial_provs: Value = http
        .get(format!("{base}/api/v1/providers"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let initial_morse = initial_provs["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "morse_api")
        .expect("morse_api present before key entry");
    assert_eq!(initial_morse["ready"], false);
    assert!(initial_morse["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["api_model_id"] == "deepseek/deepseek-v4.1-flash-1017-abliterated"));

    // 1. Wrong API key is rejected with 401 and never saved
    let bad_res = http
        .post(format!("{base}/api/v1/providers/morse_api/api-key"))
        .json(&json!({
            "api_key": "sk_morse_bad01234567890abcdef",
            "base_url": morse_base,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_res.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. Valid Morse API key connects immediately, verifies balance, and discovers live models
    let ok_res = http
        .post(format!("{base}/api/v1/providers/morse_api/api-key"))
        .json(&json!({
            "api_key": VALID_KEY,
            "base_url": morse_base,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_res.status(), reqwest::StatusCode::OK);
    let body_txt = ok_res.text().await.unwrap();
    assert!(
        !body_txt.contains(VALID_KEY),
        "Raw Morse API key must NEVER appear in API responses"
    );
    let ok_json: Value = serde_json::from_str(&body_txt).unwrap();
    assert_eq!(ok_json["ok"], true);
    assert!(
        ok_json["balance_usd"].is_null(),
        "0-balance Ultra subscription must not report $0.00 balance"
    );

    let morse_prov = ok_json["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "morse_api")
        .expect("morse_api provider present");
    assert_eq!(morse_prov["ready"], true);
    assert_eq!(morse_prov["has_api_key"], true);
    let morse_models = morse_prov["models"].as_array().unwrap();
    let deepseek_slug = morse_models
        .iter()
        .find(|m| m["api_model_id"] == "deepseek/deepseek-v4.1-flash-1017-abliterated")
        .expect("deepseek abliterated model discovered")["slug"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        ok_json["model_status"][&deepseek_slug]["exhausted"],
        Value::Bool(true),
        "Ultra subscription Morse models must NEVER be marked Unavailable"
    );

    // 3. Create a thread in `project_dir` and run an agentic turn using DeepSeek Abliterated
    let thread_res: Value = http
        .post(format!("{base}/api/v1/threads"))
        .json(&json!({
            "folder": "morse-proj",
            "title": "Morse Agent Test",
            "working_dir": project_dir.to_string_lossy(),
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let tid = thread_res["thread_id"].as_str().unwrap();

    let turn_res: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "Create note.txt in the workspace",
            "model_override": deepseek_slug,
            "arbiter_mode": "off",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(turn_res["thread"]["source_agent"], "morse_api");
    let msgs = turn_res["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    let last_reply = msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(last_reply.contains("Created `note.txt`"));
    let disk_content = std::fs::read_to_string(project_dir.join("note.txt")).unwrap();
    assert_eq!(disk_content, "Morse agent works natively in Mirk!");

    // Verify durable local JSONL session backup was persisted to `<home>/.mirk/morse_sessions/<tid>.jsonl`
    let vault_dir = mirk_bridge::morse_sessions_dir(&home);
    assert!(vault_dir.join(format!("{tid}.jsonl")).is_file());
    let parsed_vault = mirk_bridge::parse_morse_sessions_dir(&vault_dir, 50);
    assert_eq!(parsed_vault.len(), 1);
    assert_eq!(
        parsed_vault[0].source,
        mirk_bridge::ExternalAgentSource::MorseApi
    );
    assert_eq!(parsed_vault[0].turns.len(), 2);

    // 3b. Simulate an interrupted/crashed pre-reboot session wedged in `EXECUTING` with zero active
    // worker in memory: sending a new chat message must self-heal immediately (HTTP 200, NEVER stuck in `queued`).
    let thread_session_id = turn_res["thread"]["session_id"].as_str().unwrap();
    store
        .submit_command(
            thread_session_id,
            "t-zombie-pre-reboot",
            "Interrupted turn before reboot",
            mirk_core::ClientOrigin::DesktopStudio,
            false,
        )
        .unwrap();
    store
        .apply_event(
            thread_session_id,
            mirk_core::SessionEvent::PlanReady {
                selected_engine: mirk_bridge::ProviderId::MorseApi.engine_family(),
                recommended_skills: vec![],
                skills_need_confirm: false,
            },
        )
        .unwrap();
    assert_eq!(
        store
            .get_or_create_session(thread_session_id)
            .unwrap()
            .state,
        mirk_core::SessionState::Executing
    );

    let healed_http = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "Verify session works immediately after interrupt",
            "model_override": deepseek_slug,
            "arbiter_mode": "off",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        healed_http.status(),
        reqwest::StatusCode::OK,
        "Stranded session must self-heal and execute immediately instead of returning 202 queued"
    );
    let healed_json: Value = healed_http.json().await.unwrap();
    assert_ne!(healed_json["status"], "queued");
    assert_eq!(healed_json["messages"].as_array().unwrap().len(), 4);

    // 3c. Explicit Context Compaction (`POST /api/v1/threads/:id/compact`) summarizes the thread cleanly
    let compact_res: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/compact"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compact_res["status"], "compacted");
    assert_eq!(compact_res["messages"].as_array().unwrap().len(), 5);

    // 4. Removing the key disconnects Morse cleanly while KEEPING all Morse chat history intact!
    let del_res: Value = http
        .delete(format!("{base}/api/v1/providers/morse_api/api-key"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let morse_after = del_res["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "morse_api")
        .unwrap();
    assert_eq!(morse_after["ready"], false);

    let kept_detail: Value = http
        .get(format!("{base}/api/v1/threads/{tid}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(kept_detail["thread"]["source_agent"], "morse_api");
    assert_eq!(kept_detail["messages"].as_array().unwrap().len(), 5);
    assert!(vault_dir.join(format!("{tid}.jsonl")).is_file());

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project_dir);
}
