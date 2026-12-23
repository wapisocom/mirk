#![cfg(unix)] // the mock CLIs are POSIX shell scripts

use futures_util::{SinkExt, StreamExt};
use mirk_bridge::{
    run_bridge_connection_with_token, BridgeConfig, DiscoveryService, ProviderCredentials,
};
use mirk_core::{
    protocol::{ClientWsRequest, ServerWsEvent},
    ClientOrigin, EngineId, RoutingMode, SessionEvent, SessionState,
};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens a WebSocket with the daemon's bearer token.
async fn ws_connect(url: &str, token: &str) -> Ws {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    connect_async(req).await.unwrap().0
}

/// HTTP client that always presents the token.
fn http_client(token: &str) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

/// Phase 1 Validation Test:
/// Verifies that on a single `session_id` over live WebSocket connections (PC Studio + Mobile),
/// 1) Direct `EXECUTING -> COMPLETED` transition is rejected,
/// 2) Concurrent commands arriving while `EXECUTING` or `VERIFYING` is active are locked into FIFO `PENDING_QUEUE`,
/// 3) Completing via `VERIFYING` (Arbiter >= 95) automatically drains `PENDING_QUEUE` in strict FIFO order.
#[tokio::test]
async fn phase1_websocket_hub_enforces_state_machine_and_fifo_lock() {
    let store = MirkStore::open_in_memory().unwrap();
    let app_state = AppState::new(DaemonMode::Local, store.clone());
    let token = app_state.auth_token().to_string();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), app_state.clone())
        .await
        .unwrap();

    let ws_url = format!("ws://{addr}/ws/client");
    let mut pc_ws = ws_connect(&ws_url, &token).await;
    let mut mobile_ws = ws_connect(&ws_url, &token).await;

    // Subscribe both PC and Mobile to `sess-phase1`
    for (ws, origin) in [
        (&mut pc_ws, ClientOrigin::DesktopStudio),
        (&mut mobile_ws, ClientOrigin::Mobile),
    ] {
        let sub = ClientWsRequest::Subscribe {
            session_id: "sess-phase1".to_string(),
            origin,
        };
        ws.send(Message::Text(serde_json::to_string(&sub).unwrap()))
            .await
            .unwrap();
        let _snapshot = ws.next().await.unwrap().unwrap();
    }

    // 1. PC submits first task -> enters PLANNING
    let submit_1 = ClientWsRequest::SubmitTask {
        session_id: "sess-phase1".to_string(),
        task_id: "task-1".to_string(),
        prompt: "Edit src/lib.rs and run cargo test".to_string(),
        origin: ClientOrigin::DesktopStudio,
        mode: RoutingMode::CriticalCode,
        requires_approval_on_commit: false,
    };
    pc_ws
        .send(Message::Text(serde_json::to_string(&submit_1).unwrap()))
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        store.get_or_create_session("sess-phase1").unwrap().state,
        SessionState::Planning
    );

    // Advance PLANNING -> EXECUTING. PlanReady is a daemon-internal fact: clients cannot send it.
    let plan_ready = ClientWsRequest::ApplyEvent {
        session_id: "sess-phase1".to_string(),
        event: SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        },
    };
    pc_ws
        .send(Message::Text(serde_json::to_string(&plan_ready).unwrap()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        store.get_or_create_session("sess-phase1").unwrap().state,
        SessionState::Planning,
        "a client must not be able to push the session into EXECUTING"
    );
    app_state
        .handle_apply_event(
            "sess-phase1",
            SessionEvent::PlanReady {
                selected_engine: EngineId::ClaudeCode,
                recommended_skills: vec![],
                skills_need_confirm: false,
            },
        )
        .unwrap();
    assert_eq!(
        store.get_or_create_session("sess-phase1").unwrap().state,
        SessionState::Executing
    );

    // 2. Attempt illegal EXECUTING -> COMPLETED direct transition: must be rejected!
    let illegal = ClientWsRequest::ApplyEvent {
        session_id: "sess-phase1".to_string(),
        event: SessionEvent::AttemptDirectComplete,
    };
    pc_ws
        .send(Message::Text(serde_json::to_string(&illegal).unwrap()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        store.get_or_create_session("sess-phase1").unwrap().state,
        SessionState::Executing
    );

    // 3. While EXECUTING is locked, Mobile and PC send task-2 and task-3 -> must enter FIFO PENDING_QUEUE!
    for (ws, tid, orig) in [
        (&mut mobile_ws, "task-2-mobile", ClientOrigin::Mobile),
        (&mut pc_ws, "task-3-cli", ClientOrigin::Cli),
    ] {
        let req = ClientWsRequest::SubmitTask {
            session_id: "sess-phase1".to_string(),
            task_id: tid.to_string(),
            prompt: format!("Follow-up {tid}"),
            origin: orig,
            mode: RoutingMode::Balanced,
            requires_approval_on_commit: false,
        };
        ws.send(Message::Text(serde_json::to_string(&req).unwrap()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let mid_snapshot = store.get_or_create_session("sess-phase1").unwrap();
    assert_eq!(mid_snapshot.state, SessionState::Executing);
    assert_eq!(mid_snapshot.pending_queue.len(), 2);
    assert_eq!(mid_snapshot.pending_queue[0].task_id, "task-2-mobile");
    assert_eq!(mid_snapshot.pending_queue[1].task_id, "task-3-cli");

    // 4. Complete properly via VERIFYING (Arbiter 98.0 >= 95.0) -> auto-pops `task-2-mobile` first!
    // Execution and verification results are produced by the daemon itself (internal path).
    for evt in [
        SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "sha256:ok".to_string(),
            touched_files: vec!["src/lib.rs".to_string()],
        },
        SessionEvent::VerificationPassed {
            arbiter_score: 98.0,
            needs_human_approval: false,
            summary: "Verified".to_string(),
        },
    ] {
        app_state.handle_apply_event("sess-phase1", evt).unwrap();
    }

    let after_drain = store.get_or_create_session("sess-phase1").unwrap();
    assert_eq!(after_drain.state, SessionState::Planning);
    assert_eq!(
        after_drain.active_task.as_ref().unwrap().task_id,
        "task-2-mobile"
    );
    assert_eq!(after_drain.pending_queue.len(), 1);
    assert_eq!(after_drain.pending_queue[0].task_id, "task-3-cli");

    server_handle.abort();
}

/// Phase 2 Validation Test:
/// Verifies that `mirk-bridge` connects outbound over WebSocket to `mirkd`, receives a server job,
/// triggers a local `claude` CLI executable, streams live output chunks over WebSocket to subscribed
/// clients, runs verification, passes the >=95.0 Arbiter gate, and transitions `EXECUTING -> VERIFYING -> COMPLETED`.
#[tokio::test]
async fn phase2_local_bridge_triggers_claude_cli_and_streams_live_output() {
    let temp_dir = std::env::temp_dir().join(format!("mirk-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Create deterministic mock `claude` CLI binary emitting stream-json lines
    #[cfg(unix)]
    let (mock_claude, verify) = {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir.join("mock-claude.sh");
        std::fs::write(
            &path,
            "#!/bin/sh\necho '{\"type\":\"assistant\",\"chunk\":\"Analyzing workspace...\"}'\necho '{\"type\":\"result\",\"status\":\"ok\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (path, "test -f mock-claude.sh")
    };
    #[cfg(windows)]
    let (mock_claude, verify) = {
        let path = temp_dir.join("mock-claude.cmd");
        std::fs::write(
            &path,
            "@echo off\r\necho {\"type\":\"assistant\",\"chunk\":\"Analyzing workspace...\"}\r\necho {\"type\":\"result\",\"status\":\"ok\"}\r\nexit /b 0\r\n",
        )
        .unwrap();
        (
            path,
            "if (!(Test-Path -LiteralPath mock-claude.cmd)) { exit 1 }",
        )
    };

    std::env::set_var("MIRK_CLAUDE_BIN", &mock_claude);

    let store = MirkStore::open_in_memory().unwrap();
    let app_state = AppState::new(DaemonMode::Hub, store.clone());
    let token = app_state.auth_token().to_string();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), app_state.clone())
        .await
        .unwrap();

    // Start outbound `mirk-bridge` agent connecting to Hub (Authorization: Bearer)
    let bridge_cfg = BridgeConfig {
        agent_id: "win-mac-linux-node-1".to_string(),
        hub_ws_url: format!("ws://{addr}/ws/agent"),
    };
    let bridge_token = token.clone();
    let bridge_handle = tokio::spawn(async move {
        let _ = run_bridge_connection_with_token(&bridge_cfg, Some(&bridge_token)).await;
    });

    tokio::time::timeout(Duration::from_secs(10), async {
        while app_state.connected_agents().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the mock bridge should register with the hub");

    // Connect watcher client on `/ws/client`
    let mut client_ws = ws_connect(&format!("ws://{addr}/ws/client"), &token).await;
    client_ws
        .send(Message::Text(
            serde_json::to_string(&ClientWsRequest::Subscribe {
                session_id: "sess-bridge".to_string(),
                origin: ClientOrigin::Mobile,
            })
            .unwrap(),
        ))
        .await
        .unwrap();

    let snapshot = tokio::time::timeout(Duration::from_secs(5), client_ws.next())
        .await
        .expect("the hub should acknowledge the subscription")
        .expect("the client websocket should remain open")
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<ServerWsEvent>(snapshot.to_text().unwrap()).unwrap(),
        ServerWsEvent::SessionSnapshot { session_id, .. } if session_id == "sess-bridge"
    ));

    // Submit task and dispatch to local `claude` CLI bridge with shell verification gate
    app_state
        .handle_submit_task(
            "sess-bridge",
            "t-bridge-1",
            "Refactor state handler via local Claude CLI",
            ClientOrigin::Mobile,
            RoutingMode::CriticalCode,
            false,
        )
        .unwrap();

    app_state
        .dispatch_job_to_bridge(
            "sess-bridge",
            "job-1",
            EngineId::ClaudeCode,
            temp_dir.to_str().unwrap(),
            "Refactor state handler",
            Some(verify.to_string()),
        )
        .unwrap();

    // Collect streamed WebSocket events until session reaches COMPLETED
    let mut streamed_lines = Vec::new();
    let mut arbiter_score = None;
    let mut reached_completed = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !reached_completed {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(500), client_ws.next()).await
        {
            if let Ok(evt) = serde_json::from_str::<ServerWsEvent>(&txt) {
                match evt {
                    ServerWsEvent::AgentStreamChunk { line, .. } => {
                        streamed_lines.push(line);
                    }
                    ServerWsEvent::ArbiterEvaluated { report, .. } => {
                        arbiter_score = Some(report.total_score);
                    }
                    ServerWsEvent::StateTransitioned {
                        state: SessionState::Completed,
                        ..
                    } => {
                        reached_completed = true;
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(
        reached_completed,
        "Session should reach COMPLETED after VERIFYING"
    );
    assert!(
        streamed_lines
            .iter()
            .any(|l| l.contains("Analyzing workspace...")),
        "Expected live Claude CLI stream chunk, got: {streamed_lines:?}"
    );
    assert!(
        arbiter_score.unwrap_or(0.0) >= 95.0,
        "Arbiter score must be >= 95.0, got: {arbiter_score:?}"
    );

    let final_session = store.get_or_create_session("sess-bridge").unwrap();
    assert_eq!(final_session.state, SessionState::Completed);
    // Verify history passed explicitly through VERIFYING before COMPLETED
    let states: Vec<SessionState> = final_session.history.iter().map(|h| h.to).collect();
    assert_eq!(
        states,
        vec![
            SessionState::Planning,
            SessionState::Executing,
            SessionState::Verifying,
            SessionState::Completed,
        ]
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
    bridge_handle.abort();
    server_handle.abort();
}

/// Phase 5 Studio IDE HTTP + WebSocket E2E Validation Test:
/// Verifies zero sample seed threads, real Company SDK probing & toggling, real folder creation,
/// background Devsly skill recommendations, real SDK CLI execution, and `WAITING_APPROVAL` FIFO locking.
#[tokio::test]
async fn phase5_studio_threads_messages_and_connections_e2e() {
    let temp_dir = std::env::temp_dir().join(format!("mirk-phase5-sdk-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();

    #[cfg(unix)]
    let mock_gemini = {
        use std::os::unix::fs::PermissionsExt;
        let p = temp_dir.join("gemini");
        std::fs::write(
            &p,
            concat!(
                "#!/bin/sh\n",
                // The prompt arrives on stdin (never argv).
                "prompt=$(cat)\n",
                "case \"$prompt\" in *'MIRK CROSS-AGENT STATE CAPSULE'*)\n",
                "  printf '%s' \"$prompt\" > handoff-argument.txt\n",
                "  echo 'Gemini SDK: received handoff context'; exit 0 ;;\n",
                "esac\n",
                "echo 'Gerçek Gemini SDK çıktısı doğrulandı'\n",
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let mock_gemini = {
        let p = temp_dir.join("gemini.cmd");
        std::fs::write(
            &p,
            "@echo off\r\necho Gercek Gemini SDK ciktisi dogrulandi\r\n",
        )
        .unwrap();
        p
    };

    std::env::set_var("MIRK_GEMINI_BIN", &mock_gemini);
    #[cfg(unix)]
    let mock_codex = {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_dir.join("codex");
        std::fs::write(
            &path,
            r#"#!/bin/sh
case "$1" in --version) echo fixture-codex; exit 0;; esac
case "$1" in app-server) echo "error: unrecognized subcommand 'app-server'" >&2; exit 2;; esac
case "$2" in --help) echo '-c, --config <key=value>'; exit 0;; esac
printf '%s\n' "$@" > codex-args.txt
cat >/dev/null
echo 'Codex SDK: queued reply'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    #[cfg(windows)]
    let mock_codex = {
        let path = temp_dir.join("codex.cmd");
        std::fs::write(&path, "@echo off\r\nif \"%~1\"==\"--version\" (echo fixture-codex & exit /b 0)\r\nif \"%~1\"==\"app-server\" (echo error: unrecognized subcommand 'app-server' 1>&2 & exit /b 2)\r\nif \"%~2\"==\"--help\" (echo -c, --config & exit /b 0)\r\necho Codex SDK: queued reply\r\n").unwrap();
        path
    };
    std::env::set_var("MIRK_CODEX_BIN", &mock_codex);

    // A real sign-in, found by the real detection code: a Gemini CLI home with OAuth
    // credentials and a selected sign-in method (nothing is forced to "authenticated").
    let gemini_home = temp_dir.join("gemini-cli-home");
    let gemini_dir = gemini_home.join(".gemini");
    std::fs::create_dir_all(&gemini_dir).unwrap();
    std::fs::write(
        gemini_dir.join("oauth_creds.json"),
        r#"{"access_token":"test-access","refresh_token":"test-refresh"}"#,
    )
    .unwrap();
    std::fs::write(
        gemini_dir.join("settings.json"),
        r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
    )
    .unwrap();
    std::env::set_var("GEMINI_CLI_HOME", &gemini_home);

    let store = MirkStore::open_in_memory().unwrap();
    let app_state = AppState::new(DaemonMode::Local, store.clone())
        .with_allowed_root(&temp_dir)
        .with_discovery(
            DiscoveryService::default(),
            Some(ProviderCredentials::default()),
            Some(temp_dir.clone()),
        );
    let token = app_state.auth_token().to_string();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), app_state)
        .await
        .unwrap();

    let base = format!("http://{addr}");
    let http = http_client(&token);

    let mut studio_ws = ws_connect(&format!("ws://{addr}/ws/client"), &token).await;

    // 1. Verify zero legacy sample seed threads exist
    let threads_json: serde_json::Value = http
        .get(format!("{base}/api/v1/threads"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let threads = threads_json["threads"].as_array().unwrap();
    for sample_id in [
        "th-core-router",
        "th-cc-webhook",
        "th-devsly-mcp",
        "th-win-bridge",
        "th-ag-sync-live",
    ] {
        assert!(
            !threads.iter().any(|t| t["thread_id"] == sample_id),
            "Sample thread {sample_id} must NOT exist"
        );
    }

    // 2. Verify Company SDK provider probe detects our real Gemini SDK binary & models
    let prov_json: serde_json::Value = http
        .get(format!("{base}/api/v1/providers"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let providers = prov_json["providers"].as_array().unwrap();
    assert_eq!(providers.len(), mirk_bridge::ProviderId::ALL.len());
    let gemini_prov = providers
        .iter()
        .find(|p| p["provider_id"] == "google_gemini")
        .unwrap();
    assert_eq!(gemini_prov["ready"], true);
    assert_eq!(gemini_prov["authenticated"], true);
    assert_eq!(gemini_prov["auth_state"], "authenticated");
    // no account identity or token ever leaves the daemon
    assert!(!gemini_prov["auth_detail"].as_str().unwrap().contains('@'));
    assert!(!gemini_prov.to_string().contains("test-refresh"));
    assert!(!prov_json["active_models"].as_array().unwrap().is_empty());

    // 3. Attach a real project folder & create a real thread
    let proj_dir = temp_dir.join("real-app");
    std::fs::create_dir_all(&proj_dir).unwrap();
    http.post(format!("{base}/api/v1/folders"))
        .json(&serde_json::json!({
            "folder_name": "real-app",
            "working_dir": proj_dir.to_str().unwrap()
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let created_thread: serde_json::Value = http
        .post(format!("{base}/api/v1/threads"))
        .json(&serde_json::json!({
            "folder": "real-app",
            "title": "Gerçek SDK Testi"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let tid = created_thread["thread_id"].as_str().unwrap().to_string();

    // Exercise the full importer. The correction is still unanswered and the file
    // name occurs only in a tool call, never in a text turn.
    let transcript = [
        serde_json::json!({"type":"user", "sessionId":"review", "cwd":proj_dir,
            "message":{"content":"Publish the report in English"}}),
        serde_json::json!({"type":"assistant", "sessionId":"review", "message":{"content":[
            {"type":"text","text":"I prepared the draft."},
            {"type":"tool_use","name":"Edit","input":{"file_path":"src/review_probe.rs"}}
        ]}}),
        serde_json::json!({"type":"user", "sessionId":"review",
            "message":{"content":"Son düzeltme: raporu Türkçe yayımla."}}),
    ]
    .map(|row| row.to_string())
    .join("\n");
    let import: serde_json::Value = http
        .post(format!("{base}/api/v1/external-sessions/import-raw"))
        .json(
            &serde_json::json!({"source":"claude_code","folder":"real-app",
            "filename":"review.jsonl","content":transcript}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let imported = import["thread_id"].as_str().unwrap();
    let handoff_url = format!("{base}/api/v1/threads/{imported}/handoff");
    http.post(format!("{base}/api/v1/threads/{imported}/tasks"))
        .json(&serde_json::json!({"title": "Review release notes"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let unavailable = http
        .post(&handoff_url)
        .json(&serde_json::json!({"target_model_slug": "missing-handoff-model"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), 503);
    assert!(store
        .get_thread(imported)
        .unwrap()
        .unwrap()
        .handoff_from
        .is_none());
    let target = gemini_prov["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["runnable_via"] != "api")
        .unwrap()["slug"]
        .as_str()
        .unwrap();
    let handed: serde_json::Value = http
        .post(&handoff_url)
        .json(&serde_json::json!({
            "target_model_slug": target,
            "continuation_prompt": "Review the notes"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(handed["status"], "handed_off");
    let reply = handed["messages"].as_array().unwrap().last().unwrap();
    assert!(reply["content"].as_str().unwrap().contains("Gemini SDK"));
    let capsule = &handed["capsule"];
    assert_eq!(capsule["objective"], "Son düzeltme: raporu Türkçe yayımla.");
    assert_eq!(
        capsule["touched_files"],
        serde_json::json!(["src/review_probe.rs"])
    );
    #[cfg(unix)]
    {
        assert_eq!(reply["content"], "Gemini SDK: received handoff context");
        let arg = std::fs::read_to_string(proj_dir.join("handoff-argument.txt")).unwrap();
        for required in [
            "Publish the report in English",
            "I prepared the draft.",
            "Son düzeltme: raporu Türkçe yayımla.",
            "src/review_probe.rs",
            "Review the notes",
        ] {
            assert!(
                arg.contains(required),
                "missing {required:?} in the actual provider prompt"
            );
        }
    }
    assert_eq!(reply["model_slug"], target);
    assert_eq!(reply["handoff"]["from_source"], "Claude Code");
    assert_eq!(handed["thread"]["handoff_from"], "Claude Code");
    let tasks = store.list_thread_tasks(imported).unwrap();
    assert_eq!(
        tasks
            .iter()
            .find(|t| t.title == "Review release notes")
            .unwrap()
            .status,
        "pending"
    );

    // 4. Preview Devsly design + security prompt -> auto-recommends Devsly MCP skills
    let preview: serde_json::Value = http
        .post(format!("{base}/api/v1/route/preview"))
        .json(&serde_json::json!({
            "prompt": "devsly.io için sayfa tasarımını ve HTTP güvenlik başlıklarını denetle"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let rec_skills = preview["skills"]["recommended"].as_array().unwrap();
    assert!(
        !rec_skills.is_empty(),
        "Expected Devsly skill recommendations"
    );

    // 5. Send live message -> invokes real `MIRK_GEMINI_BIN` SDK binary and stores real stdout
    let msg_resp: serde_json::Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&serde_json::json!({
            "prompt": "Modül yapısını analiz et",
            "model_override": target,
            "effort_override": null,
            "attached_skills": ["http_headers"]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(msg_resp["status"], "completed");
    let msgs = msg_resp["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert!(msgs[1]["content"].as_str().unwrap().contains("Gemini SDK"));
    assert_eq!(msg_resp["session"]["state"], "COMPLETED");
    assert_eq!(msgs[1]["effort"], "Provider default");

    // 6. Send `git push` task -> locks thread session in WAITING_APPROVAL, queues concurrent follow-up
    let approval_resp: serde_json::Value = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&serde_json::json!({
            "prompt": "Cargo test çalıştır ve değişiklikleri git push origin main ile gönder",
            "model_override": target
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(approval_resp["session"]["state"], "WAITING_APPROVAL");
    let gate_tasks = approval_resp["tasks"].as_array().unwrap();
    assert_eq!(
        gate_tasks.len(),
        2,
        "requesting approval must keep earlier tasks"
    );
    assert_eq!(gate_tasks[0]["status"], "completed");
    assert_eq!(gate_tasks[1]["status"], "waiting_approval");
    let gated_task_id = gate_tasks[1]["task_id"].clone();

    let codex = providers
        .iter()
        .find(|p| p["provider_id"] == "open_ai_codex")
        .unwrap();
    let queued_model = codex["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["supports_effort"] == true && m["runnable_via"] != "api")
        .unwrap();
    let queued_http = http
        .post(format!("{base}/api/v1/threads/{tid}/messages"))
        .json(&serde_json::json!({
            "prompt": "Ardından sürüm notlarını oluştur",
            "model_override": queued_model["slug"],
            "effort_override": "high"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(queued_http.status(), reqwest::StatusCode::ACCEPTED);
    let queued_json: serde_json::Value = queued_http.json().await.unwrap();
    assert_eq!(queued_json["status"], "queued");
    assert_eq!(
        queued_json["session"]["pending_queue"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Approval starts the waiting provider turn, then automatically runs the FIFO head.
    // The approval needs the single-use nonce the daemon issues for this very approval.
    let sess_id = format!("sess-{tid}");
    let sess_json: serde_json::Value = http
        .get(format!("{base}/api/v1/sessions/{sess_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nonce = sess_json["approval_nonce"].as_str().unwrap().to_string();
    http.post(format!("{base}/api/v1/sessions/{sess_id}/events"))
        .json(&serde_json::json!({
            "type": "approve_action",
            "approver": "M. Y.",
            "origin": "desktop_studio",
            "nonce": nonce
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let tasks = store.list_thread_tasks(&tid).unwrap();
            let session = store.get_or_create_session(&sess_id).unwrap();
            if session.state == mirk_core::SessionState::Completed && tasks.len() == 3 {
                assert!(session.pending_queue.is_empty());
                assert!(tasks.iter().all(|task| task.status == "completed"));
                assert_eq!(tasks[1].task_id, gated_task_id.as_str().unwrap());
                assert!(tasks[2].title.contains("sürüm notlarını"));
                assert_eq!(tasks[2].effort, "High");
                let messages = store.list_messages(&tid).unwrap();
                assert_eq!(messages.iter().filter(|m| m.role == "user").count(), 3);
                let replies = messages.iter().filter(|m| {
                    m.role == "assistant"
                        && m.content.contains("Gemini SDK")
                        && !m.content.contains("Critical action")
                });
                assert_eq!(replies.count(), 2);
                let last = messages.last().unwrap();
                assert_eq!(last.model_slug.as_deref(), queued_model["slug"].as_str());
                assert!(last.content.contains("Codex SDK: queued reply"));
                #[cfg(unix)]
                {
                    let args = std::fs::read_to_string(proj_dir.join("codex-args.txt")).unwrap();
                    assert!(args
                        .lines()
                        .any(|arg| arg == "model_reasoning_effort='high'"));
                }
                assert!(!messages.iter().any(|m| m.needs_approval));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the approved turn and queued turn must both finish");

    for level in ["low", "high"] {
        let rejected = http.post(format!("{base}/api/v1/threads/{tid}/messages"))
            .json(&serde_json::json!({
                "prompt": "Describe the project", "model_override": target, "effort_override": level,
            }))
            .send().await.unwrap();
        assert_eq!(rejected.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let messages = store.list_messages(&tid).unwrap();
        assert!(messages.last().unwrap().content.contains("Select Auto"));
    }

    // 7. Toggle off Gemini company SDK -> verify Gemini models leave active_models
    let toggled: serde_json::Value = http
        .put(format!("{base}/api/v1/providers/google_gemini/toggle"))
        .json(&serde_json::json!({ "enabled": false }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!toggled["active_models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["provider_id"] == "google_gemini"));

    std::env::remove_var("MIRK_GEMINI_BIN");
    std::env::remove_var("GEMINI_CLI_HOME");
    std::env::remove_var("MIRK_CODEX_BIN");
    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = studio_ws.close(None).await;
    server_handle.abort();
}

/// Phase 6 Validation Test:
/// Verifies scanning real Claude Code / Antigravity JSONL transcripts into Mirk project folders
/// with `working_dir` preservation and `.jsonl` file upload import.
#[tokio::test]
async fn phase6_external_jsonl_import_and_cross_agent_handoff_e2e() {
    let temp_dir = std::env::temp_dir().join(format!("mirk-phase6-{}", uuid::Uuid::new_v4()));
    let cc_proj = temp_dir.join("-Users-dev-billing-service");
    std::fs::create_dir_all(&cc_proj).unwrap();
    std::fs::write(
        cc_proj.join("cc-bill-77.jsonl"),
        concat!(
            r#"{"type":"user","sessionId":"cc-bill-77","cwd":"/Users/dev/billing-service","message":{"role":"user","content":"Stripe fatura mutabakat kuyruğunu ekle"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"cc-bill-77","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Kuyruk şeması yazıldı, test adımı kaldı."}]}}"#,
            "\n"
        ),
    )
    .unwrap();

    let store = MirkStore::open_in_memory().unwrap();
    let app_state = AppState::new(DaemonMode::Local, store).with_allowed_root(&temp_dir);
    let token = app_state.auth_token().to_string();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), app_state)
        .await
        .unwrap();

    let base = format!("http://{addr}");
    let http = http_client(&token);

    // 1. Scan temporary Claude Code JSONL directory -> imports `billing-service` thread with real `working_dir`
    let scan_url = format!("{base}/api/v1/external-sessions/scan");
    let scan_request = serde_json::json!({ "path": temp_dir, "source": "claude_code" });
    let scan_resp: serde_json::Value = http
        .post(&scan_url)
        .json(&scan_request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scan_resp["imported_count"], 1);
    let imported = scan_resp["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["folder"] == "billing-service")
        .expect("Expected billing-service imported folder");
    assert_eq!(imported["source_agent"], "claude_code");
    assert_eq!(imported["working_dir"], "/Users/dev/billing-service");
    assert_eq!(imported["resume_cmd"], "claude --resume cc-bill-77");

    // The original transcript still records the old cwd after a local reattachment.
    let relocated = temp_dir.join("relocated");
    std::fs::create_dir(&relocated).unwrap();
    http.post(format!("{base}/api/v1/folders"))
        .json(&serde_json::json!({ "folder_name": "billing-service", "working_dir": relocated }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.post(&scan_url)
        .json(&scan_request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let tid = imported["thread_id"].as_str().unwrap();
    let detail: serde_json::Value = http
        .get(format!("{base}/api/v1/threads/{tid}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let stored = std::path::Path::new(detail["thread"]["working_dir"].as_str().unwrap());
    assert_eq!(
        stored.canonicalize().unwrap(),
        relocated.canonicalize().unwrap()
    );

    // 2. Direct `.jsonl` file upload import (`POST /api/v1/external-sessions/import-raw`)
    let raw_upload: serde_json::Value = http
        .post(format!("{base}/api/v1/external-sessions/import-raw"))
        .json(&serde_json::json!({
            "filename": "antigravity-session.jsonl",
            "content": "{\"role\":\"user\",\"content\":\"Mobil onay akışını test et\"}\n{\"role\":\"assistant\",\"content\":\"Test tamamlandı.\"}\n",
            "folder": "mobile-bridge",
            "source": "antigravity"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(raw_upload["thread_id"]
        .as_str()
        .unwrap()
        .starts_with("th-ext-"));

    let _ = std::fs::remove_dir_all(&temp_dir);
    server_handle.abort();
}

/// Claude app export upload: chats are imported once into the "Claude app" folder,
/// re-uploading the same export adds nothing, and junk uploads are rejected.
#[tokio::test]
async fn claude_app_export_upload_imports_chats_once() {
    let store = MirkStore::open_in_memory().unwrap();
    let app_state = AppState::new(DaemonMode::Local, store.clone());
    let token = app_state.auth_token().to_string();
    let (addr, server_handle) = spawn_server("127.0.0.1:0".parse().unwrap(), app_state)
        .await
        .unwrap();

    let export = r#"[{"uuid":"0b7e3c1a-1111-4222-8333-944455556666","name":"Trip plan",
        "chat_messages":[
          {"sender":"human","text":"Plan a trip","content":[{"type":"text","text":"Plan a trip"}]},
          {"sender":"assistant","text":"","content":[{"type":"text","text":"Day 1: museums"}]}
        ]}]"#;
    let client = http_client(&token);
    let url = format!("http://{addr}/api/v1/import/claude-export");

    let first: serde_json::Value = client
        .post(&url)
        .header("Content-Type", "application/octet-stream")
        .body(export)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["total"], 1);
    assert_eq!(first["imported_count"], 1);
    let threads = first["threads"].as_array().unwrap();
    let t = threads
        .iter()
        .find(|t| t["source_agent"] == "claude_app")
        .expect("imported thread");
    assert_eq!(t["folder"], "Claude app");
    assert_eq!(t["title"], "Trip plan");

    let again: serde_json::Value = client
        .post(&url)
        .body(export)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["imported_count"], 0);

    let bad = client
        .post(&url)
        .body("not an export")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);

    // No Claude session yet → cannot hand over to the desktop app
    let tid = t["thread_id"].as_str().unwrap();
    let open = client
        .post(format!("http://{addr}/api/v1/threads/{tid}/open-in-claude"))
        .send()
        .await
        .unwrap();
    assert_eq!(open.status(), reqwest::StatusCode::BAD_REQUEST);

    server_handle.abort();
}
