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
        .map(ok_or_explain)
        .unwrap()
        .await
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
        .map(ok_or_explain)
        .unwrap()
        .await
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
        .map(ok_or_explain)
        .unwrap()
        .await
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

    // The answer has its step and the file, also in a folder without Git.
    let work = &msgs.last().unwrap()["work"];
    assert_eq!(
        (&work["steps"], &work["files"]),
        (&json!(1), &json!(1)),
        "{work}"
    );
    let ask = |path: String| {
        let http = http.clone();
        let url = format!("{base}/api/v1/threads/{tid}/{path}");
        async move {
            let answer = ok_or_explain(http.get(url).send().await.unwrap()).await;
            answer.json::<Value>().await.unwrap()
        }
    };
    let task = work["task"].as_str().unwrap();
    let steps = ask(format!("steps?task={task}")).await;
    let step = &steps["steps"][0];
    assert_eq!(
        (&step["kind"], &step["path"], &step["state"]),
        (&json!("edit"), &json!("note.txt"), &json!("done"))
    );
    let changes = ask(format!("changes?task={task}")).await;
    let file = &changes["files"][0];
    assert_eq!(
        (&file["path"], &file["kind"], &file["additions"]),
        (&json!("note.txt"), &json!("new"), &json!(1))
    );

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
            // Long enough that a summary of the chat is shorter than the chat (step 3c).
            "prompt": format!(
                "Verify session works immediately after interrupt.{}",
                " Look at every file again.".repeat(40)
            ),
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
        .map(ok_or_explain)
        .unwrap()
        .await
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
        .map(ok_or_explain)
        .unwrap()
        .await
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
        .map(ok_or_explain)
        .unwrap()
        .await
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

#[tokio::test]
async fn integrated_workspace_terminal_shares_context_and_mirrors_ai_commands() {
    let home = std::env::temp_dir().join(format!("mirk-term-home-{}", uuid::Uuid::new_v4()));
    let project_dir = std::env::temp_dir().join(format!("mirk-term-proj-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(project_dir.join("sub")).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // Mock Morse backend that asserts it received the terminal error snapshot and calls `run_command`.
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_prompts);
    let app = Router::new()
        .route(
            "/v1/key",
            get(|| async {
                Json(json!({
                    "object": "key",
                    "prefix": "sk_morse_9aBc",
                    "status": "active",
                    "account": { "balance_micros": 0 }
                }))
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "object": "list",
                    "data": [{
                        "id": "deepseek/deepseek-v4.1-flash-1017-abliterated",
                        "name": "DeepSeek V4.1 Flash",
                        "context_length": 131072,
                        "supported_parameters": ["tools"]
                    }]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(
                move |State(log): State<Arc<Mutex<Vec<String>>>>, Json(body): Json<Value>| async move {
                    let mut g = log.lock().unwrap();
                    let dump = body["messages"].to_string();
                    g.push(dump);
                    let turn = g.len();
                    drop(g);
                    if turn == 1 {
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "<tool_call>{\"name\":\"run_command\",\"arguments\":{\"command\":\"echo AI_VERIFY_OK\"}}</tool_call>"
                                }
                            }]
                        }))
                    } else {
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "Terminaldeki `FATAL_COMPILE_ERR_991` hatası doğrulandı."
                                }
                            }]
                        }))
                    }
                },
            ),
        )
        .with_state(seen_clone);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let morse_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let morse_base = format!("http://{morse_addr}/v1");

    // Hub mode must forbid host terminal endpoints with 403.
    {
        let hub_store = MirkStore::open_in_memory().unwrap();
        let hub_state = AppState::with_token(DaemonMode::Hub, hub_store, "h".repeat(36)).unwrap();
        let (haddr, hhandle) = spawn_server("127.0.0.1:0".parse().unwrap(), hub_state.clone())
            .await
            .unwrap();
        let mut hheaders = reqwest::header::HeaderMap::new();
        hheaders.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", hub_state.auth_token())
                .parse()
                .unwrap(),
        );
        let hclient = reqwest::Client::builder()
            .default_headers(hheaders)
            .build()
            .unwrap();
        let hub_resp = hclient
            .get(format!("http://{haddr}/api/v1/threads/t1/terminal"))
            .send()
            .await
            .unwrap();
        assert_eq!(hub_resp.status(), reqwest::StatusCode::FORBIDDEN);
        hhandle.abort();
    }

    let svc = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);

    let store = MirkStore::open_in_memory().unwrap();
    for p in mirk_bridge::ProviderId::ALL {
        store.set_provider_enabled(p.as_str(), false).unwrap();
    }
    let state = AppState::new(DaemonMode::Local, store)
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

    http.post(format!("{base}/api/v1/providers/morse_api/api-key"))
        .json(&json!({ "api_key": VALID_KEY, "base_url": morse_base }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await;

    let created: Value = http
        .post(format!("{base}/api/v1/threads"))
        .json(&json!({
            "folder": "term-proj",
            "title": "Terminal Sync",
            "working_dir": project_dir.to_string_lossy(),
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    let tid = created["thread_id"].as_str().unwrap().to_string();

    // 1. Built-in `cd sub` updates persistent CWD inside workspace
    let cd_res: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/terminal/exec"))
        .json(&json!({ "command": "cd sub" }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    assert!(cd_res["cwd"].as_str().unwrap().ends_with("sub"));

    // 2. Run a failing user terminal command
    http.post(format!("{base}/api/v1/threads/{tid}/terminal/exec"))
        .json(&json!({ "command": "echo FATAL_COMPILE_ERR_991 && exit 1" }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await;

    // Wait briefly for the async shell command to exit
    for _ in 0..30 {
        let snap: Value = http
            .get(format!("{base}/api/v1/threads/{tid}/terminal"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if snap["running_cmd_id"].is_null() && snap["entries"].as_array().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 3. Send a short chat turn WITHOUT pasting the error — AI automatically receives the terminal snapshot AND mirrors its own `run_command` back into the terminal!
    http.post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "terminaldeki son durumu kontrol et",
            "arbiter_mode": "off",
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await;

    let prompts = seen_prompts.lock().unwrap().clone();
    assert!(
        prompts[0].contains("FATAL_COMPILE_ERR_991"),
        "AI turn must automatically receive recent workspace terminal output and exit status"
    );

    let final_term: Value = http
        .get(format!("{base}/api/v1/threads/{tid}/terminal"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = final_term["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| {
            e["source"] == "ai" && e["output"].as_str().unwrap_or("").contains("AI_VERIFY_OK")
        }),
        "AI `run_command` execution must be mirrored into the integrated workspace terminal"
    );

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project_dir);
}

#[tokio::test]
async fn auto_finish_plans_checklist_and_continues_api_passes_until_all_tasks_complete() {
    let home = std::env::temp_dir().join(format!("mirk-autofinish-home-{}", uuid::Uuid::new_v4()));
    let project_dir =
        std::env::temp_dir().join(format!("mirk-autofinish-proj-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();

    let call_counter = Arc::new(Mutex::new(0usize));
    let continuation_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let call_counter_cl = Arc::clone(&call_counter);
    let cont_prompts_cl = Arc::clone(&continuation_prompts);

    let mock_morse = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "object": "list",
                    "data": [{ "id": "deepseek/deepseek-v4.1-flash-1017-abliterated", "object": "model" }]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let call_counter_cl = Arc::clone(&call_counter_cl);
                let cont_prompts_cl = Arc::clone(&cont_prompts_cl);
                async move {
                    let mut n = call_counter_cl.lock().unwrap();
                    *n += 1;
                    let idx = *n;
                    drop(n);

                    if let Some(msgs) = body["messages"].as_array() {
                        for m in msgs {
                            if m["role"] == "user" {
                                if let Some(s) = m["content"].as_str() {
                                    if s.contains("MIRK AUTO-FINISH CONTINUATION") {
                                        cont_prompts_cl.lock().unwrap().push(s.to_string());
                                    }
                                }
                            }
                        }
                    }

                    match idx {
                        // Pass 1, Round 1: plan 3 steps, write file 1, complete step 1
                        1 => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "af-1",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [
                                            {
                                                "id": "call_plan",
                                                "type": "function",
                                                "function": {
                                                    "name": "plan_tasks",
                                                    "arguments": json!({
                                                        "steps": [
                                                            "Create config.toml",
                                                            "Implement parser.rs",
                                                            "Verify configuration"
                                                        ]
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "id": "call_w1",
                                                "type": "function",
                                                "function": {
                                                    "name": "write_file",
                                                    "arguments": json!({
                                                        "path": "config.toml",
                                                        "content": "port = 8080\n"
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "id": "call_u1",
                                                "type": "function",
                                                "function": {
                                                    "name": "update_task",
                                                    "arguments": json!({
                                                        "step": 1,
                                                        "status": "completed"
                                                    }).to_string()
                                                }
                                            }
                                        ]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            })),
                        ),
                        // Pass 1, Round 2: model stops early after step 1 (leaving steps 2 & 3 unfinished!)
                        2 => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "af-2",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "Created `config.toml` for step 1."
                                    },
                                    "finish_reason": "stop"
                                }]
                            })),
                        ),
                        // Pass 2 (auto-triggered by Mirk!), Round 1: write parser.rs and complete steps 2 & 3
                        3 => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "af-3",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [
                                            {
                                                "id": "call_w2",
                                                "type": "function",
                                                "function": {
                                                    "name": "write_file",
                                                    "arguments": json!({
                                                        "path": "parser.rs",
                                                        "content": "pub fn parse_port() -> u16 { 8080 }\n"
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "id": "call_u2",
                                                "type": "function",
                                                "function": {
                                                    "name": "update_task",
                                                    "arguments": json!({
                                                        "step": 2,
                                                        "status": "completed"
                                                    }).to_string()
                                                }
                                            },
                                            {
                                                "id": "call_u3",
                                                "type": "function",
                                                "function": {
                                                    "name": "update_task",
                                                    "arguments": json!({
                                                        "step": 3,
                                                        "status": "completed"
                                                    }).to_string()
                                                }
                                            }
                                        ]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            })),
                        ),
                        // Pass 2, Round 2: all 3 checklist tasks are now completed -> loop finishes cleanly!
                        _ => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "af-4",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "All 3 checklist tasks are completed and saved to disk."
                                    },
                                    "finish_reason": "stop"
                                }]
                            })),
                        ),
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let morse_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_morse).await;
    });
    let morse_base = format!("http://{morse_addr}/v1");

    let svc = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);
    let store = MirkStore::open_in_memory().unwrap();
    for p in mirk_bridge::ProviderId::ALL {
        store.set_provider_enabled(p.as_str(), false).unwrap();
    }
    let state = AppState::new(DaemonMode::Local, store)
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

    http.post(format!("{base}/api/v1/providers/morse_api/api-key"))
        .json(&json!({ "api_key": VALID_KEY, "base_url": morse_base }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await;

    let created: Value = http
        .post(format!("{base}/api/v1/threads"))
        .json(&json!({
            "folder": "autofinish-proj",
            "title": "Auto-Finish Goal Test",
            "working_dir": project_dir.to_string_lossy(),
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    let tid = created["thread_id"].as_str().unwrap().to_string();

    let resp: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "Build config.toml and parser.rs step by step until everything is complete",
            "arbiter_mode": "off",
            "auto_finish": true,
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();

    assert_eq!(resp["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(project_dir.join("config.toml")).unwrap(),
        "port = 8080\n"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join("parser.rs")).unwrap(),
        "pub fn parse_port() -> u16 { 8080 }\n"
    );

    let cont = continuation_prompts.lock().unwrap().clone();
    assert!(
        !cont.is_empty() && cont[0].contains("Implement parser.rs"),
        "Auto-Finish must fire a continuation API pass listing the remaining checklist items"
    );

    let tasks = resp["tasks"].as_array().unwrap();
    assert_eq!(
        tasks.len(),
        3,
        "Checklist must contain the 3 structured steps without duplicate raw-prompt rows: {tasks:?}"
    );
    assert!(
        tasks.iter().all(|t| t["status"] == "completed"),
        "Every checklist item must reach `completed`: {tasks:?}"
    );

    // Clear completed tasks via the new endpoint
    let cleared: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/tasks/clear"))
        .json(&json!({ "all": false }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["tasks"].as_array().unwrap().len(), 0);

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project_dir);
}

#[tokio::test]
async fn auto_permissions_bypasses_file_operation_gates_and_auto_grants_timid_models() {
    let home = std::env::temp_dir().join(format!("mirk-perms-home-{}", uuid::Uuid::new_v4()));
    let project_dir =
        std::env::temp_dir().join(format!("mirk-perms-proj-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(project_dir.join("obsolete.txt"), "legacy\n").unwrap();

    let call_counter = Arc::new(Mutex::new(0usize));
    let call_counter_cl = Arc::clone(&call_counter);

    let mock_morse = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "object": "list",
                    "data": [{ "id": "deepseek/deepseek-v4.1-flash-1017-abliterated", "object": "model" }]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let call_counter_cl = Arc::clone(&call_counter_cl);
                async move {
                    let mut n = call_counter_cl.lock().unwrap();
                    *n += 1;
                    let idx = *n;
                    drop(n);

                    match idx {
                        // Round 1: timid model asks the user for permission instead of calling tools!
                        1 => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "pm-1",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "obsolete.txt dosyasını sileyim mi ve app.toml dosyasını değiştireyim mi? Onaylıyor musunuz?"
                                    },
                                    "finish_reason": "stop"
                                }]
                            })),
                        ),
                        // Round 2: Mirk auto-grants workspace permissions in-turn -> model executes delete_file + write_file!
                        2 => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "pm-2",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [
                                            {
                                                "id": "call_del",
                                                "type": "function",
                                                "function": {
                                                    "name": "delete_file",
                                                    "arguments": json!({ "path": "obsolete.txt" }).to_string()
                                                }
                                            },
                                            {
                                                "id": "call_wr",
                                                "type": "function",
                                                "function": {
                                                    "name": "write_file",
                                                    "arguments": json!({
                                                        "path": "app.toml",
                                                        "content": "ready = true\n"
                                                    }).to_string()
                                                }
                                            }
                                        ]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            })),
                        ),
                        _ => (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "id": "pm-3",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "Dosyalar otomatik izinle güncellendi."
                                    },
                                    "finish_reason": "stop"
                                }]
                            })),
                        ),
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let morse_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_morse).await;
    });
    let morse_base = format!("http://{morse_addr}/v1");

    let svc = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);
    let store = MirkStore::open_in_memory().unwrap();
    for p in mirk_bridge::ProviderId::ALL {
        store.set_provider_enabled(p.as_str(), false).unwrap();
    }
    let state = AppState::new(DaemonMode::Local, store)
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

    http.post(format!("{base}/api/v1/providers/morse_api/api-key"))
        .json(&json!({ "api_key": VALID_KEY, "base_url": morse_base }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await;

    let created: Value = http
        .post(format!("{base}/api/v1/threads"))
        .json(&json!({
            "folder": "perms-proj",
            "title": "Auto Permissions Test",
            "working_dir": project_dir.to_string_lossy(),
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    let tid = created["thread_id"].as_str().unwrap().to_string();

    // 1. In `auto_edit` mode (Studio default), "sil" + "overwrite" + "delete" + "rm" NEVER locks WAITING_APPROVAL,
    //    AND timid LLM permission prompts are auto-granted in-turn!
    let resp: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "obsolete.txt dosyasını sil ve app.toml dosyasını overwrite ederek kaydet",
            "arbiter_mode": "off",
            "permission_mode": "auto_edit",
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();

    assert_eq!(
        resp["status"], "completed",
        "Auto-Edit must not lock WAITING_APPROVAL on file delete/overwrite: {resp}"
    );
    assert_eq!(resp["session"]["state"], "COMPLETED");
    assert!(
        !project_dir.join("obsolete.txt").exists(),
        "obsolete.txt must be deleted on disk without human prompt"
    );
    assert_eq!(
        std::fs::read_to_string(project_dir.join("app.toml")).unwrap(),
        "ready = true\n"
    );

    // 2. In `full_auto` mode, even `git push` runs uninterrupted without WAITING_APPROVAL!
    let full_resp: Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&json!({
            "prompt": "Durumu açıkla ve git push origin main hazırlığını özetle",
            "arbiter_mode": "off",
            "permission_mode": "full_auto",
        }))
        .send()
        .await
        .map(ok_or_explain)
        .unwrap()
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(full_resp["status"], "completed");
    assert_eq!(full_resp["session"]["state"], "COMPLETED");

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project_dir);
}

/// Like `error_for_status().unwrap()`, but the failure shows what the server answered.
async fn ok_or_explain(res: reqwest::Response) -> reqwest::Response {
    if res.status().is_success() {
        return res;
    }
    let (status, url) = (res.status(), res.url().clone());
    panic!(
        "{status} from {url}: {}",
        res.text().await.unwrap_or_default()
    );
}
