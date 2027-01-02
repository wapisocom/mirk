//! Security regression tests: authentication, 403 guard, hub auth, event forgery,
//! agent impersonation, honest arbiter, limits and graceful shutdown.

use futures_util::{SinkExt, StreamExt};
use mirk_core::{
    protocol::{ClientWsRequest, ServerWsEvent},
    ClientOrigin, EngineId, RoutingMode, SessionEvent, SessionState,
};
use mirk_server::{spawn_server, spawn_server_with_shutdown, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn start(
    mode: DaemonMode,
) -> (
    AppState,
    std::net::SocketAddr,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(mode, store);
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    (state, addr, handle)
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

async fn ws_with_bearer(url: &str, token: &str) -> Ws {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", bearer(token).parse().unwrap());
    connect_async(req).await.unwrap().0
}

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("timed out waiting for a frame")
            .expect("stream ended")
            .expect("ws error");
        if let Message::Text(t) = msg {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// Waits for an `error` event with `code`, ignoring unrelated broadcasts.
async fn expect_error_code(ws: &mut Ws, code: &str) {
    for _ in 0..10 {
        let v = next_json(ws).await;
        if v["event"] == "error" && v["code"] == code {
            return;
        }
    }
    panic!("never saw error code {code}");
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string())).await.unwrap();
}

/// Minimal protocol-speaking bridge agent (no process execution).
async fn raw_agent(addr: std::net::SocketAddr, token: &str, agent_id: &str) -> Ws {
    let mut ws = ws_with_bearer(&format!("ws://{addr}/ws/agent"), token).await;
    send(
        &mut ws,
        json!({"op":"register","agent_id":agent_id,"os":"linux","arch":"x86_64","default_shell":"posix","detected_clis":["claude"]}),
    )
    .await;
    let reg = next_json(&mut ws).await;
    assert_eq!(reg["op"], "registered", "{reg}");
    ws
}

#[tokio::test]
async fn local_http_requires_token_and_guard_returns_403() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let http = reqwest::Client::new();
    let base = format!("http://{addr}");

    // no token / wrong token -> 401
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .header("authorization", bearer("not-the-token-not-the-token-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // right token -> 200
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // DNS rebinding style Host -> 403 even WITH the token
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .header("authorization", bearer(&token))
        .header("host", "evil.example:7420")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // cross-origin browser request -> 403 even WITH the token
    let r = http
        .post(format!("{base}/api/v1/threads"))
        .header("authorization", bearer(&token))
        .header("origin", "https://evil.example")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .header("authorization", bearer(&token))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // A link on a website may open the page in a tab, and nothing else.
    let from_elsewhere = |path: &str, mode: &str, dest: &str, host: &str| {
        let asked = http.get(format!("{base}{path}"));
        let asked = asked.header("sec-fetch-site", "cross-site");
        let asked = asked.header("sec-fetch-mode", mode);
        asked.header("sec-fetch-dest", dest).header("host", host)
    };
    let own = base.trim_start_matches("http://");
    for (path, mode, dest, host, expected) in [
        ("/", "navigate", "document", own, 200),
        ("/", "navigate", "iframe", own, 403),
        ("/", "no-cors", "document", own, 403),
        ("/", "navigate", "document", "evil.example:7420", 403),
        ("/app.js", "navigate", "document", own, 403),
        ("/app.js", "no-cors", "script", own, 403),
        ("/api/v1/threads", "navigate", "document", own, 403),
    ] {
        let asked = from_elsewhere(path, mode, dest, host).header("authorization", bearer(&token));
        let status = asked.send().await.unwrap().status();
        assert_eq!(status, expected, "{path} {mode} {dest} {host}");
    }
    let posted = http
        .post(format!("{base}/"))
        .header("sec-fetch-site", "cross-site");
    let posted = posted
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document");
    assert_eq!(posted.send().await.unwrap().status(), 403);

    // /health is public but never lists agents without the token
    let h: Value = http
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["app"], "mirk");
    assert!(h["connected_agents"].as_array().unwrap().is_empty());

    // security headers are on every response, including errors
    let r = http
        .get(format!("{base}/api/v1/threads"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
    handle.abort();
}

#[tokio::test]
async fn studio_script_embeds_the_token_only_in_local_mode() {
    let (local, laddr, lh) = start(DaemonMode::Local).await;
    let js = reqwest::get(format!("http://{laddr}/app.js"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        js.contains(local.auth_token()),
        "local studio gets the token from its own origin"
    );
    assert!(js.contains("mirk.token."));
    lh.abort();

    let (hub, haddr, hh) = start(DaemonMode::Hub).await;
    let js = reqwest::get(format!("http://{haddr}/app.js"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !js.contains(hub.auth_token()),
        "a hub must never publish its token"
    );
    assert!(js.contains("localStorage"));
    hh.abort();
}

#[tokio::test]
async fn websocket_requires_token_origin_guard_and_accepts_subprotocol() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let url = format!("ws://{addr}/ws/client");

    // no token -> handshake refused
    let err = connect_async(url.as_str()).await.unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");

    // foreign Origin -> refused with 403 even with a valid token
    let mut req = url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", bearer(&token).parse().unwrap());
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    let err = connect_async(req).await.unwrap_err();
    assert!(err.to_string().contains("403"), "{err}");

    // browser style: token as sub-protocol, same origin
    let mut req = url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("origin", format!("http://{addr}").parse().unwrap());
    req.headers_mut().insert(
        "sec-websocket-protocol",
        format!("mirk.token.{token}").parse().unwrap(),
    );
    let (mut ws, resp) = connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers()["sec-websocket-protocol"].to_str().unwrap(),
        format!("mirk.token.{token}")
    );
    send(&mut ws, json!({"op":"ping"})).await;
    assert_eq!(next_json(&mut ws).await["event"], "pong");

    // agent endpoint: a token in the URL is NOT accepted (it would leak into logs); the header is
    let err = connect_async(format!("ws://{addr}/ws/agent?token={token}"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");
    let _agent = ws_with_bearer(&format!("ws://{addr}/ws/agent"), &token).await;
    handle.abort();
}

#[tokio::test]
async fn hub_mode_rejects_unauthenticated_clients_and_agents() {
    let (state, addr, handle) = start(DaemonMode::Hub).await;
    let http = reqwest::Client::new();
    assert_eq!(
        http.get(format!("http://{addr}/api/v1/sessions"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert!(connect_async(format!("ws://{addr}/ws/client"))
        .await
        .is_err());
    assert!(connect_async(format!("ws://{addr}/ws/agent"))
        .await
        .is_err());

    // an unauthenticated client cannot dispatch work to an agent
    let mut agent = raw_agent(addr, state.auth_token(), "node-a").await;
    assert!(connect_async(format!("ws://{addr}/ws/client"))
        .await
        .is_err());
    // authenticated client can (verify_cmd is harmless, nothing executes: the agent is a stub)
    let mut client = ws_with_bearer(&format!("ws://{addr}/ws/client"), state.auth_token()).await;
    state
        .handle_submit_task(
            "sess-hub",
            "t1",
            "do work",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    send(
        &mut client,
        json!({"op":"dispatch_to_bridge","session_id":"sess-hub","job_id":"job-hub","engine":"claude_code",
               "working_dir":"/tmp","prompt_or_cmd":"do work","verify_cmd":"true"}),
    )
    .await;
    let job = next_json(&mut agent).await;
    assert_eq!(job["op"], "execute_job");
    assert_eq!(job["job_id"], "job-hub");
    handle.abort();
}

#[tokio::test]
async fn non_loopback_bind_requires_hub_mode() {
    let store = MirkStore::open_in_memory().unwrap();
    let local = AppState::new(DaemonMode::Local, store.clone());
    let err = spawn_server("0.0.0.0:0".parse().unwrap(), local)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("loopback"), "{err}");

    // hub mode (token mandatory) may listen on a network address
    let hub = AppState::new(DaemonMode::Hub, store);
    let (addr, handle) = spawn_server("0.0.0.0:0".parse().unwrap(), hub)
        .await
        .unwrap();
    assert!(!addr.ip().is_loopback());
    handle.abort();
}

#[tokio::test]
async fn clients_cannot_forge_verification_or_approval() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let http = reqwest::Client::new();
    let base = format!("http://{addr}");
    let mut ws = ws_with_bearer(&format!("ws://{addr}/ws/client"), &token).await;

    state
        .handle_submit_task(
            "sess-forge",
            "t1",
            "edit a file",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            true,
        )
        .unwrap();

    // WS: forging PlanReady / ExecutionFinished / VerificationPassed is refused
    for evt in [
        json!({"type":"plan_ready","selected_engine":"claude_code","recommended_skills":[],"skills_need_confirm":false}),
        json!({"type":"execution_finished","exit_code":0,"output_digest":"x","touched_files":[]}),
        json!({"type":"verification_passed","arbiter_score":100.0,"needs_human_approval":false,"summary":"forged"}),
        json!({"type":"verification_failed","error_code":"x","error_message":"x","circuit_tripped":false,"escalate_to_approval":false}),
    ] {
        send(
            &mut ws,
            json!({"op":"apply_event","session_id":"sess-forge","event":evt}),
        )
        .await;
        expect_error_code(&mut ws, "EVENT_FORBIDDEN").await;
    }
    assert_eq!(
        state
            .store
            .get_or_create_session("sess-forge")
            .unwrap()
            .state,
        SessionState::Planning
    );

    // REST: same events -> 403
    for evt in [
        json!({"type":"verification_passed","arbiter_score":100.0,"needs_human_approval":false,"summary":"forged"}),
        json!({"type":"plan_ready","selected_engine":"claude_code","recommended_skills":[],"skills_need_confirm":false}),
    ] {
        let r = http
            .post(format!("{base}/api/v1/sessions/sess-forge/events"))
            .header("authorization", bearer(&token))
            .json(&evt)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
    }

    // drive the session to WAITING_APPROVAL through the daemon-internal path
    for evt in [
        SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        },
        SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "d".into(),
            touched_files: vec![],
        },
        SessionEvent::VerificationPassed {
            arbiter_score: 99.0,
            needs_human_approval: false,
            summary: "ok".into(),
        },
    ] {
        state.handle_apply_event("sess-forge", evt).unwrap();
    }
    assert_eq!(
        state
            .store
            .get_or_create_session("sess-forge")
            .unwrap()
            .state,
        SessionState::WaitingApproval
    );

    // approving without / with a wrong nonce is refused (REST and WS)
    let approve = json!({"type":"approve_action","approver":"mallory","origin":"voice_gate"});
    let r = http
        .post(format!("{base}/api/v1/sessions/sess-forge/events"))
        .header("authorization", bearer(&token))
        .json(&approve)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 428);
    let mut wrong = approve.clone();
    wrong["nonce"] = json!("0000000000000000000000000000000000000000000000000000000000000000");
    let r = http
        .post(format!("{base}/api/v1/sessions/sess-forge/events"))
        .header("authorization", bearer(&token))
        .json(&wrong)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 428);
    send(
        &mut ws,
        json!({"op":"apply_event","session_id":"sess-forge","event":approve}),
    )
    .await;
    expect_error_code(&mut ws, "APPROVAL_NONCE_REQUIRED").await;
    assert_eq!(
        state
            .store
            .get_or_create_session("sess-forge")
            .unwrap()
            .state,
        SessionState::WaitingApproval
    );

    // the real nonce (from the session read) works exactly once
    let sess: Value = http
        .get(format!("{base}/api/v1/sessions/sess-forge"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nonce = sess["approval_nonce"].as_str().unwrap().to_string();
    let mut good = approve.clone();
    good["nonce"] = json!(nonce);
    let r = http
        .post(format!("{base}/api/v1/sessions/sess-forge/events"))
        .header("authorization", bearer(&token))
        .json(&good)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let after = state.store.get_or_create_session("sess-forge").unwrap();
    assert_eq!(after.state, SessionState::Completed);
    // the claimed origin was replaced by the connection's real origin (script -> Cli)
    let last = after.history.last().unwrap();
    assert!(
        last.note.contains("Cli"),
        "origin must be derived server side: {}",
        last.note
    );

    // replaying the same approval does nothing
    let r = http
        .post(format!("{base}/api/v1/sessions/sess-forge/events"))
        .header("authorization", bearer(&token))
        .json(&good)
        .send()
        .await
        .unwrap();
    assert!(r.status() == 428 || r.status() == 409, "{}", r.status());
    handle.abort();
}

/// The page marks every chat that needs the person, not only the open one.
#[tokio::test]
async fn a_page_hears_of_every_chat_that_waits_for_approval() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let mut request = format!("ws://{addr}/ws/client")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("authorization", bearer(state.auth_token()).parse().unwrap());
    headers.insert("origin", format!("http://{addr}").parse().unwrap());
    let mut page = connect_async(request).await.unwrap().0;
    let waiting = state
        .store
        .create_thread("waiting", "demo", "Push")
        .unwrap();
    let open = state.store.create_thread("open", "demo", "Docs").unwrap();
    send(
        &mut page,
        json!({"op": "subscribe", "session_id": open.session_id, "origin": "desktop_studio"}),
    )
    .await;
    assert_eq!(next_json(&mut page).await["event"], "session_snapshot");

    let session = waiting.session_id.as_str();
    let origin = ClientOrigin::DesktopStudio;
    state
        .handle_submit_task(
            session,
            "t1",
            "push it",
            origin,
            RoutingMode::Balanced,
            true,
        )
        .unwrap();
    for step in [
        SessionEvent::PlanReady {
            selected_engine: EngineId::ClaudeCode,
            recommended_skills: vec![],
            skills_need_confirm: false,
        },
        SessionEvent::ExecutionFinished {
            exit_code: 0,
            output_digest: "d".into(),
            touched_files: vec![],
        },
        SessionEvent::VerificationPassed {
            arbiter_score: 99.0,
            needs_human_approval: true,
            summary: "ok".into(),
        },
    ] {
        state.handle_apply_event(session, step).unwrap();
    }
    // The first news of that chat: its other steps are not for this page.
    let news = next_json(&mut page).await;
    assert_eq!(news["event"], "state_transitioned", "{news}");
    assert_eq!(news["session_id"], session);
    assert_eq!(news["state"], "WAITING_APPROVAL");

    let listed: Value = reqwest::Client::new()
        .get(format!("http://{addr}/api/v1/approvals"))
        .header("authorization", bearer(state.auth_token()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, json!({"approvals": [], "gates": ["waiting"]}));
    handle.abort();
}

#[tokio::test]
async fn agent_cannot_hijack_ids_or_complete_foreign_jobs() {
    let (state, addr, handle) = start(DaemonMode::Hub).await;
    let token = state.auth_token().to_string();

    let mut agent_a = raw_agent(addr, &token, "node-a").await;
    assert_eq!(state.connected_agents().len(), 1);

    // a second connection claiming the same id is refused and does not replace node-a
    let mut intruder = ws_with_bearer(&format!("ws://{addr}/ws/agent"), &token).await;
    send(
        &mut intruder,
        json!({"op":"register","agent_id":"node-a","os":"x","arch":"x","default_shell":"x","detected_clis":[]}),
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(3), intruder.next())
        .await
        .unwrap();
    assert!(matches!(
        closed,
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
    assert_eq!(state.connected_agents().len(), 1);

    // an agent id with junk characters is refused
    let mut junk = ws_with_bearer(&format!("ws://{addr}/ws/agent"), &token).await;
    send(
        &mut junk,
        json!({"op":"register","agent_id":"../../evil agent","os":"x","arch":"x","default_shell":"x","detected_clis":[]}),
    )
    .await;
    let closed = tokio::time::timeout(Duration::from_secs(3), junk.next())
        .await
        .unwrap();
    assert!(matches!(
        closed,
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));

    // a second legitimate agent can register; dispatch can target it explicitly
    let mut agent_b = raw_agent(addr, &token, "node-b").await;
    assert_eq!(state.connected_agents().len(), 2);

    state
        .handle_submit_task(
            "sess-j",
            "t1",
            "build it",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    state
        .dispatch_job_to_agent(
            "sess-j",
            "job-1",
            EngineId::ClaudeCode,
            "/tmp",
            "build it",
            Some("true".into()),
            Some("node-b"),
        )
        .unwrap();
    let job = next_json(&mut agent_b).await;
    assert_eq!(job["op"], "execute_job");
    assert_eq!(
        state.store.get_or_create_session("sess-j").unwrap().state,
        SessionState::Executing
    );

    // node-a was not given the job: its (forged) completion is ignored
    send(
        &mut agent_a,
        json!({"op":"job_completed","session_id":"sess-j","job_id":"job-1","exec_exit_code":0,"verify_exit_code":0,"output_digest":"forged","touched_files":[]}),
    )
    .await;
    // a completion for a job that never existed is ignored as well
    send(
        &mut agent_a,
        json!({"op":"job_completed","session_id":"sess-j","job_id":"nope","exec_exit_code":0,"verify_exit_code":0,"output_digest":"forged","touched_files":[]}),
    )
    .await;
    // right connection, wrong session -> ignored
    send(
        &mut agent_b,
        json!({"op":"job_completed","session_id":"sess-other","job_id":"job-1","exec_exit_code":0,"verify_exit_code":0,"output_digest":"x","touched_files":[]}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        state.store.get_or_create_session("sess-j").unwrap().state,
        SessionState::Executing
    );

    // forged stream chunks from a non-owner are not broadcast
    let mut watcher = ws_with_bearer(&format!("ws://{addr}/ws/client"), &token).await;
    send(
        &mut watcher,
        json!({"op":"subscribe","session_id":"sess-j","origin":"cli"}),
    )
    .await;
    let _snapshot = next_json(&mut watcher).await;
    send(
        &mut agent_a,
        json!({"op":"stream_chunk","session_id":"sess-j","job_id":"job-1","stream":"stdout","line":"FORGED"}),
    )
    .await;
    send(
        &mut agent_b,
        json!({"op":"stream_chunk","session_id":"sess-j","job_id":"job-1","stream":"stdout","line":"genuine"}),
    )
    .await;
    let chunk = next_json(&mut watcher).await;
    assert_eq!(chunk["event"], "agent_stream_chunk");
    assert_eq!(chunk["line"], "genuine");

    // the owner completes it: only the measured dimensions count, session completes via VERIFYING
    send(
        &mut agent_b,
        json!({"op":"job_completed","session_id":"sess-j","job_id":"job-1","exec_exit_code":0,"verify_exit_code":0,"output_digest":"ok","touched_files":["/tmp/src/lib.rs"]}),
    )
    .await;
    let mut report = None;
    for _ in 0..10 {
        let v = next_json(&mut watcher).await;
        if v["event"] == "arbiter_evaluated" {
            report = Some(v["report"].clone());
            break;
        }
    }
    let report = report.expect("arbiter report broadcast");
    assert_eq!(report["passed"], true);
    let dims = report["dimensions"].as_array().unwrap();
    assert!(
        dims.iter()
            .filter(|d| d["name"].as_str().unwrap().contains("[NOT MEASURED]"))
            .count()
            >= 2,
        "unmeasured dimensions must be labelled, got {report}"
    );
    assert_eq!(
        state.store.get_or_create_session("sess-j").unwrap().state,
        SessionState::Completed
    );

    // a finished job cannot be completed twice
    send(
        &mut agent_b,
        json!({"op":"job_completed","session_id":"sess-j","job_id":"job-1","exec_exit_code":0,"verify_exit_code":0,"output_digest":"again","touched_files":[]}),
    )
    .await;
    handle.abort();
}

#[tokio::test]
async fn failed_verification_or_escaping_files_never_pass_the_gate() {
    let (state, addr, handle) = start(DaemonMode::Hub).await;
    let token = state.auth_token().to_string();
    let mut agent = raw_agent(addr, &token, "node-x").await;

    // verification command failed -> not completed
    state
        .handle_submit_task(
            "sess-f1",
            "t1",
            "run tests",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    state
        .dispatch_job_to_bridge(
            "sess-f1",
            "job-f1",
            EngineId::ClaudeCode,
            "/tmp",
            "run tests",
            Some("false".into()),
        )
        .unwrap();
    let _ = next_json(&mut agent).await;
    send(
        &mut agent,
        json!({"op":"job_completed","session_id":"sess-f1","job_id":"job-f1","exec_exit_code":0,"verify_exit_code":1,"output_digest":"d","touched_files":[]}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(
        state.store.get_or_create_session("sess-f1").unwrap().state,
        SessionState::Completed
    );

    // touching files outside the job's directory fails the (measured) hygiene dimension
    state
        .handle_submit_task(
            "sess-f2",
            "t1",
            "edit",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    state
        .dispatch_job_to_bridge(
            "sess-f2",
            "job-f2",
            EngineId::ClaudeCode,
            "/tmp/proj",
            "edit",
            Some("true".into()),
        )
        .unwrap();
    let _ = next_json(&mut agent).await;
    send(
        &mut agent,
        json!({"op":"job_completed","session_id":"sess-f2","job_id":"job-f2","exec_exit_code":0,"verify_exit_code":0,"output_digest":"d","touched_files":["/etc/passwd"]}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(
        state.store.get_or_create_session("sess-f2").unwrap().state,
        SessionState::Completed
    );

    // destructive commands are not auto-dispatched at all (approval comes BEFORE running)
    state
        .handle_submit_task(
            "sess-f3",
            "t1",
            "push",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    let err = state
        .dispatch_job_to_bridge(
            "sess-f3",
            "job-f3",
            EngineId::ClaudeCode,
            "/tmp",
            "git push origin main",
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("approval"), "{err}");
    // and path traversal in the job directory is refused
    let err = state
        .dispatch_job_to_bridge(
            "sess-f3",
            "job-f4",
            EngineId::ClaudeCode,
            "/home/u/../../etc",
            "ls",
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains(".."), "{err}");
    handle.abort();
}

#[tokio::test]
async fn disconnecting_agent_does_not_leave_the_session_locked() {
    let (state, addr, handle) = start(DaemonMode::Hub).await;
    let token = state.auth_token().to_string();
    let mut agent = raw_agent(addr, &token, "node-d").await;
    state
        .handle_submit_task(
            "sess-d",
            "t1",
            "work",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    state
        .dispatch_job_to_bridge(
            "sess-d",
            "job-d",
            EngineId::ClaudeCode,
            "/tmp",
            "work",
            None,
        )
        .unwrap();
    let _ = next_json(&mut agent).await;
    drop(agent);
    for _ in 0..30 {
        if state.store.get_or_create_session("sess-d").unwrap().state
            == SessionState::WaitingApproval
        {
            handle.abort();
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("session must leave EXECUTING when its agent disappears");
}

#[tokio::test]
async fn dispatch_without_agent_does_not_strand_the_session() {
    let (state, _addr, handle) = start(DaemonMode::Hub).await;
    state
        .handle_submit_task(
            "sess-n",
            "t1",
            "work",
            ClientOrigin::Cli,
            RoutingMode::Balanced,
            false,
        )
        .unwrap();
    assert!(state
        .dispatch_job_to_bridge(
            "sess-n",
            "job-n",
            EngineId::ClaudeCode,
            "/tmp",
            "work",
            None
        )
        .is_err());
    assert_eq!(
        state.store.get_or_create_session("sess-n").unwrap().state,
        SessionState::Planning
    );
    handle.abort();
}

#[tokio::test]
async fn input_validation_limits_and_consent() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let http = reqwest::Client::new();
    let base = format!("http://{addr}");
    let auth = |rb: reqwest::RequestBuilder| rb.header("authorization", bearer(&token));

    // working_dir: traversal, system dirs and files are refused; no thread is created
    for wd in ["/home/u/../../etc", "/etc", "relative/dir", "/proc"] {
        let r = auth(http.post(format!("{base}/api/v1/threads")))
            .json(&json!({"working_dir": wd}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "working_dir {wd}");
    }
    let r = auth(http.post(format!("{base}/api/v1/folders")))
        .json(&json!({"folder_name":"x","working_dir":"/etc"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // scan paths too
    let r = auth(http.post(format!("{base}/api/v1/external-sessions/scan")))
        .json(&json!({"path":"/etc","source":"claude_code"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // ids are full UUIDs now
    let r: Value = auth(http.post(format!("{base}/api/v1/threads")))
        .json(&json!({"title":"t"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["thread_id"].as_str().unwrap().len(), "th-".len() + 32);

    // malformed ids
    let r = auth(http.get(format!("{base}/api/v1/sessions/bad%20id")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // body limit (2 MiB default)
    let big = "a".repeat(3 * 1024 * 1024);
    let r = auth(http.post(format!("{base}/api/v1/threads")))
        .json(&json!({"title": big}))
        .send()
        .await;
    match r {
        Ok(r) => assert_eq!(r.status(), 413),
        // Windows may reset the socket while the client is still uploading the refused body;
        // the request was rejected all the same.
        Err(e) => assert!(
            cfg!(windows) && (e.is_request() || e.is_connect() || e.is_body()),
            "unexpected transport error: {e}"
        ),
    }

    // installers / sign-in: unknown providers are refused before anything runs
    let r = auth(http.post(format!("{base}/api/v1/providers/nope/install")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    handle.abort();
}

#[tokio::test]
async fn request_rate_limit_returns_429() {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store).with_rate_limit(5, Duration::from_secs(30));
    let token = state.auth_token().to_string();
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let mut statuses = Vec::new();
    for _ in 0..8 {
        statuses.push(
            http.get(format!("http://{addr}/api/v1/sessions"))
                .header("authorization", bearer(&token))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
        );
    }
    assert!(statuses.contains(&429), "{statuses:?}");
    assert_eq!(statuses[0], 200);
    handle.abort();
}

#[tokio::test]
async fn repeated_bad_tokens_lock_the_client_out() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let http = reqwest::Client::new();
    let mut last = 0;
    for _ in 0..40 {
        last = http
            .get(format!("http://{addr}/api/v1/sessions"))
            .header("authorization", bearer("definitely-not-the-token-123"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
    }
    assert_eq!(last, 429, "brute force must be throttled");
    // even the right token is locked out for the cool-down window
    let r = http
        .get(format!("http://{addr}/api/v1/sessions"))
        .header("authorization", bearer(state.auth_token()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    // but the page on the internet can always be closed: others here have the same address
    for (token, is_locked) in [(state.auth_token(), false), ("not-the-token", true)] {
        let r = http
            .get(format!("http://{addr}/api/v1/web"))
            .header("authorization", bearer(token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status() == 429, is_locked, "{}", r.status());
    }
    handle.abort();
}

#[tokio::test]
async fn oversized_websocket_messages_are_refused() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let mut ws = ws_with_bearer(&format!("ws://{addr}/ws/client"), state.auth_token()).await;
    let huge = json!({"op":"submit_task","session_id":"s","task_id":"t","prompt":"x".repeat(2 * 1024 * 1024),
        "origin":"cli","mode":"balanced","requires_approval_on_commit":false});
    let _ = ws.send(Message::Text(huge.to_string())).await;
    let next = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap();
    assert!(matches!(
        next,
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
    handle.abort();
}

#[tokio::test]
async fn graceful_shutdown_closes_websockets_and_finishes() {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store);
    let token = state.auth_token().to_string();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (addr, handle) =
        spawn_server_with_shutdown("127.0.0.1:0".parse().unwrap(), state, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    let mut ws = ws_with_bearer(&format!("ws://{addr}/ws/client"), &token).await;
    send(&mut ws, json!({"op":"ping"})).await;
    assert_eq!(next_json(&mut ws).await["event"], "pong");

    tx.send(()).unwrap();
    // the server announces the close to the open socket ...
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "websocket must be closed on shutdown");
    // ... and the server task ends by itself, without being aborted
    let done = tokio::time::timeout(Duration::from_secs(15), handle).await;
    assert!(done.is_ok(), "server must stop after a shutdown request");
}

#[tokio::test]
async fn request_shutdown_stops_a_running_server() {
    let (state, _addr, handle) = start(DaemonMode::Local).await;
    state.request_shutdown();
    let done = tokio::time::timeout(Duration::from_secs(15), handle).await;
    assert!(done.is_ok());
}

#[tokio::test]
async fn ws_submit_ignores_claimed_origin() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let mut ws = ws_with_bearer(&format!("ws://{addr}/ws/client"), state.auth_token()).await;
    let req = ClientWsRequest::SubmitTask {
        session_id: "sess-o".into(),
        task_id: "t1".into(),
        prompt: "hello".into(),
        origin: ClientOrigin::VoiceGate,
        mode: RoutingMode::Balanced,
        requires_approval_on_commit: false,
    };
    ws.send(Message::Text(serde_json::to_string(&req).unwrap()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let sess = state.store.get_or_create_session("sess-o").unwrap();
    assert_eq!(sess.active_task.unwrap().origin, ClientOrigin::Cli);
    // an event frame typed as ServerWsEvent still parses on the client side
    let _ = serde_json::from_str::<ServerWsEvent>(r#"{"event":"pong"}"#).unwrap();
    handle.abort();
}

#[tokio::test]
async fn threads_may_reuse_their_folders_stored_directory() {
    // the studio echoes a folder's stored working_dir (e.g. from an imported transcript,
    // possibly not present on this machine): that must keep working, anything else is validated
    let (state, addr, handle) = start(DaemonMode::Local).await;
    state
        .store
        .upsert_project_folder("imported", Some("/Users/dev/billing-service"))
        .unwrap();
    let http = reqwest::Client::new();
    let url = format!("http://{addr}/api/v1/threads");
    let auth = bearer(state.auth_token());
    let r = http
        .post(&url)
        .header("authorization", &auth)
        .json(&json!({"folder":"imported","working_dir":"/Users/dev/billing-service"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = http
        .post(&url)
        .header("authorization", &auth)
        .json(&json!({"folder":"imported","working_dir":"/Users/dev/other"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    handle.abort();
}

fn fake_runner(
    delay: Duration,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> mirk_server::ProviderActionRunner {
    std::sync::Arc::new(move |pid, action| {
        let calls = calls.clone();
        Box::pin(async move {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            Ok(mirk_bridge::SdkActionOutcome {
                provider_id: pid,
                action: action.to_string(),
                ok: true,
                message: "fake".to_string(),
            })
        })
    })
}

#[tokio::test]
async fn provider_setup_needs_no_confirmation_locally_is_403_on_hub_and_locks_per_provider() {
    use std::sync::{atomic::AtomicUsize, atomic::Ordering, Arc};
    let calls = Arc::new(AtomicUsize::new(0));

    // Local: no X-Mirk-Confirm header needed; the flow runs
    let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
        .with_provider_action_runner(fake_runner(Duration::from_millis(600), calls.clone()));
    let token = state.auth_token().to_string();
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let url = |action: &str, p: &str| format!("http://{addr}/api/v1/providers/{p}/{action}");
    let post = |u: String| http.post(u).header("authorization", bearer(&token));

    let r = post(url("install", "google_gemini")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["outcome"]["ok"], true);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // concurrent second request for the same provider -> 409; another provider is fine
    let first = {
        let req = post(url("install", "google_gemini"));
        tokio::spawn(async move { req.send().await.unwrap().status().as_u16() })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    let second = post(url("login", "google_gemini")).send().await.unwrap();
    assert_eq!(second.status(), 409);
    let other = post(url("install", "openai_codex")).send().await.unwrap();
    assert_eq!(other.status(), 200);
    assert_eq!(first.await.unwrap(), 200);
    // the lock is released afterwards
    let again = post(url("login", "google_gemini")).send().await.unwrap();
    assert_eq!(again.status(), 200);

    // token / Origin protections still apply
    let r = http
        .post(url("install", "google_gemini"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = post(url("install", "google_gemini"))
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    handle.abort();

    // Hub: 403, the launcher never runs
    let calls = Arc::new(AtomicUsize::new(0));
    let hub = AppState::with_token(
        DaemonMode::Hub,
        MirkStore::open_in_memory().unwrap(),
        "h".repeat(40),
    )
    .unwrap()
    .with_provider_action_runner(fake_runner(Duration::ZERO, calls.clone()));
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), hub)
        .await
        .unwrap();
    for action in ["install", "login"] {
        let r = http
            .post(format!(
                "http://{addr}/api/v1/providers/google_gemini/{action}"
            ))
            .header("authorization", bearer(&"h".repeat(40)))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{action} on a hub");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    handle.abort();
}

#[tokio::test]
async fn disconnecting_a_provider_keeps_chat_history() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let http = reqwest::Client::new();
    let r = http
        .put(format!("http://{addr}/api/v1/providers/claude_code/toggle"))
        .header("authorization", bearer(&token))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert!(body.get("removed_threads").is_none());
    // the explicit delete action is separate
    let r = http
        .delete(format!(
            "http://{addr}/api/v1/providers/claude_code/history"
        ))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    handle.abort();
}

#[tokio::test]
async fn deleting_a_project_folder_is_guarded_and_never_drops_chats() {
    let (state, addr, handle) = start(DaemonMode::Local).await;
    let token = state.auth_token().to_string();
    let http = reqwest::Client::new();
    let base = format!("http://{addr}");
    state.store.upsert_project_folder("empty", None).unwrap();
    state
        .store
        .create_thread("th-busy", "busy", "Chat")
        .unwrap();

    // no token -> 401, cross-origin browser request -> 403 even WITH the token
    let r = http
        .delete(format!("{base}/api/v1/folders/empty"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .delete(format!("{base}/api/v1/folders/empty"))
        .header("authorization", bearer(&token))
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let has = |name: &str| {
        state
            .store
            .list_project_folders()
            .unwrap()
            .iter()
            .any(|f| f.folder_name == name)
    };
    assert!(has("empty"));

    // a folder with chats is refused and keeps its chats
    let r = http
        .delete(format!("{base}/api/v1/folders/busy"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert!(state.store.get_thread("th-busy").unwrap().is_some());

    // an empty folder is removed, a second attempt is a 404
    let r = http
        .delete(format!("{base}/api/v1/folders/empty"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = http
        .delete(format!("{base}/api/v1/folders/empty"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = http
        .get(format!("{base}/api/v1/folders"))
        .header("authorization", bearer(&token))
        .send()
        .await
        .unwrap();
    let names: Vec<String> = r.json::<Value>().await.unwrap()["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["folder_name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"busy".to_string()) && !names.contains(&"empty".to_string()));
    handle.abort();
}
