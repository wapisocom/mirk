//! Codex chats in the cloud, and the chats of earlier versions' cloud agents, over HTTP.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use fake_agent::FakeAgent;
use mirk_bridge::ProviderId;
use mirk_store::{CloudThread, MirkStore};
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude, codex, new_id, says, until, App};

const CODEX: &[ProviderId] = &[ProviderId::OpenAiCodex];

fn started(words: &[&str], session: &str) -> Vec<Value> {
    vec![
        json!({ "args": words }),
        json!({"read_text": true}),
        json!({"send": {"type": "thread.started", "thread_id": session}}),
    ]
}

fn said(text: &str) -> Value {
    json!({"send": {"type": "item.completed",
        "item": {"id": new_id(), "type": "agent_message", "text": text}}})
}

fn done() -> Vec<Value> {
    let usage = json!({"input_tokens": 9, "cached_input_tokens": 4, "output_tokens": 2});
    vec![
        json!({"send": {"type": "turn.completed", "usage": usage}}),
        json!({"exit": 0}),
    ]
}

fn cloud_starts(tool: &FakeAgent) -> Vec<Vec<String>> {
    let starts = tool.starts().into_iter().map(|start| start.args);
    starts
        .filter(|args| args.iter().any(|a| a == "--cloud"))
        .collect()
}

async fn new_cloud_chat(app: &App, body: Value) -> String {
    let path = "/remote/codex/threads";
    let (status, answer) = app.call(Method::POST, path, body).await;
    assert!(status < 300, "{answer}");
    answer["thread_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn codex_starts_and_continues_a_cloud_chat() {
    let session = new_id();
    let mut waits = started(&["resume", "--cloud"], &session);
    waits[0]["once"] = true.into();
    waits.extend([said("Half an"), json!({"wait_ms": 600_000})]);
    let tool = codex(&[
        waits,
        started(&["resume", "--cloud"], &session),
        vec![said("Goes on.")],
        done(),
        started(&["exec", "--cloud"], &session),
        // Who looks later sees only the later text.
        vec![said("I look."), json!({"wait_ms": 500}), said("Done.")],
        done(),
    ]);
    let mut app = App::start(claude(&[]), tool, CODEX).await;
    let status = app.get("/remote/status").await;
    let expected = json!({"codex_cloud": {"available": true, "reason": null}});
    assert_eq!(status, expected, "{}", app.what_happened());

    let chat = new_cloud_chat(&app, json!({})).await;
    let detail = app.get(&format!("/threads/{chat}")).await;
    assert_eq!(detail["thread"]["source_agent"], "codex_cloud");
    assert_eq!(detail["thread"]["origin"], "cloud");
    assert_eq!(app.ask(&chat, "Fix the test").await, "I look.\n\nDone.");
    assert!(app.drafts().contains(&"I look.".to_string()));
    // Mirk does not see what was done there, and claims nothing.
    let detail = app.get(&format!("/threads/{chat}")).await;
    assert!(detail["messages"][1].get("work").is_none(), "{detail}");
    let changes = app.get(&format!("/threads/{chat}/changes")).await;
    assert_eq!(
        (&changes["count"], &changes["sight"]),
        (&json!(0), &json!("none"))
    );

    // Stopped here, it goes on there: what had arrived stays, with a note.
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "A long task"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let draft = || {
        let record = app.store.get_cloud_thread(&chat).unwrap().unwrap();
        record.reference.contains("Half an")
    };
    until("the first words", draft).await;
    app.stop(&chat).await;
    sending.await.unwrap().unwrap();
    let messages = app.messages(&chat).await;
    let last = &messages.last().unwrap().1;
    assert!(last.starts_with("Half an\n\n> "), "{messages:?}");
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());

    assert_eq!(app.ask(&chat, "Go on").await, "Goes on.");
    let starts = cloud_starts(&app.codex);
    assert_eq!(starts.len(), 3, "{starts:?}");
    assert!(!starts[0].contains(&session));
    assert!(starts[1].contains(&session) && starts[2].contains(&session));
    assert_eq!(app.codex.texts().last().unwrap(), "Go on");

    // The same cloud chat never becomes two.
    let link = format!("https://chatgpt.com/codex/tasks/{session}");
    let again = new_cloud_chat(&app, json!({ "session_id": link })).await;
    assert_eq!(again, chat);
    let elsewhere = new_id();
    let other = new_cloud_chat(&app, json!({ "session_id": elsewhere })).await;
    let record = app.store.get_cloud_thread(&other).unwrap().unwrap();
    assert!(record.reference.contains(&elsewhere));
    let path = "/remote/codex/threads";
    let wrong = json!({"session_id": "https://example.com/x"});
    assert_eq!(app.call(Method::POST, path, wrong).await.0, 400);
    let unknown = json!({"folder_id": "nowhere"});
    assert_eq!(app.call(Method::POST, path, unknown).await.0, 404);
}

#[tokio::test]
async fn an_uncertain_cloud_message_is_not_sent_again() {
    let session = new_id();
    let mut part = started(&["exec", "--cloud"], &session);
    let check = format!("Error: Check Cloud thread {session} before retrying submission\n");
    part.extend([json!({ "stderr": check }), json!({"exit": 1})]);
    let app = App::start(claude(&[]), codex(&[part]), CODEX).await;
    let chat = new_cloud_chat(&app, json!({})).await;
    let (status, body) = app.send(&chat, json!({"prompt": "Fix it"})).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(cloud_starts(&app.codex).len(), 1);
    let record = app.store.get_cloud_thread(&chat).unwrap().unwrap();
    assert!(record.reference.contains(&session), "the chat is known");
    assert_eq!(record.run_id, None);
}

#[tokio::test]
async fn codex_without_cloud_says_what_is_missing() {
    let old = FakeAgent::new(
        &[
            says(&["--version"], "codex-cli 0.100.0"),
            says(&["login", "status"], "Logged in using ChatGPT"),
            says(&["exec", "--help"], "  --json  Print events"),
            vec![json!({"args": []}), json!({"exit": 1})],
        ]
        .concat(),
    );
    let app = App::start(claude(&[]), old, CODEX).await;
    let status = app.get("/remote/status").await;
    assert_eq!(status["codex_cloud"]["available"], false);
    let reason = status["codex_cloud"]["reason"].as_str().unwrap();
    assert!(reason.contains("Update Codex"), "{reason}");
    drop(app);

    let app = App::start(claude(&[]), codex(&[]), &[]).await;
    let status = app.get("/remote/status").await;
    let reason = status["codex_cloud"]["reason"].as_str().unwrap();
    assert!(reason.contains("switched off"), "{reason}");
}

fn cloud_chat(store: &MirkStore, id: &str, agent: &str, awaited: bool) {
    let source = format!("{agent}_cloud");
    store
        .create_thread_full(id, "webapp", None, "Slow job", &source, None, None, 0)
        .unwrap();
    let reference = json!({"session_id": new_id(), "draft": "Half an"}).to_string();
    store
        .save_cloud_thread(&CloudThread {
            thread_id: id.into(),
            engine: agent.into(),
            repo: None,
            reference,
            run_id: awaited.then(|| format!("run-{id}")),
            task_id: awaited.then(|| format!("task-{id}")),
            url: Some("https://example.com/job".into()),
        })
        .unwrap();
}

#[tokio::test]
async fn answers_awaited_at_the_end_of_mirk_are_settled() {
    let store = MirkStore::open_in_memory().unwrap();
    cloud_chat(&store, "t1", "codex", true);
    cloud_chat(&store, "t2", "jules", true);
    let app = App::start_with(store, claude(&[]), codex(&[]), CODEX).await;
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());
    let codex = app.messages("t1").await;
    assert_eq!(codex.len(), 1);
    assert!(codex[0].1.starts_with("Half an\n\n> "), "{codex:?}");
    let jules = app.messages("t2").await;
    assert_eq!(jules.len(), 1);
    assert!(jules[0].1.contains("https://example.com/job"), "{jules:?}");
}

#[tokio::test]
async fn chats_of_former_cloud_agents_are_read_only_until_handed_over() {
    let store = MirkStore::open_in_memory().unwrap();
    for (id, agent) in [("t1", "claude"), ("t2", "antigravity"), ("t3", "jules")] {
        cloud_chat(&store, id, agent, false);
    }
    let session = new_id();
    let tool = claude(&[vec![
        json!({"args": ["--permission-prompt-tool"]}),
        json!({"expect": {"type": "control_request"}}),
        json!({"send": {"type": "control_response", "response": {"subtype": "success",
            "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}}}}}),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
        json!({"send": {"type": "result", "subtype": "success", "is_error": false,
            "result": "I take over.", "terminal_reason": "completed", "num_turns": 1,
            "user_message_uuids": ["$message/uuid"], "usage": {}}}),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
        json!({"send": {"type": "result", "subtype": "success", "is_error": false,
            "result": "Here I am.", "terminal_reason": "completed", "num_turns": 1,
            "user_message_uuids": ["$message/uuid"], "usage": {}}}),
    ]]);
    let app = App::start_with(store, tool, codex(&[]), &[ProviderId::ClaudeCode]).await;
    for id in ["t1", "t2", "t3"] {
        for prompt in ["Go on", "/compact"] {
            let (status, body) = app.send(id, json!({ "prompt": prompt })).await;
            assert_eq!(status, 409, "{body}");
            assert_eq!(body["code"], "cloud_chat_read_only");
        }
        assert!(app.messages(id).await.is_empty(), "nothing was added");
    }
    let dir = json!({"working_dir": app.root.join("demo")});
    let (status, body) = app.call(Method::PATCH, "/threads/t1", dir).await;
    assert_eq!(status, 204, "{body}");
    let hand_over = json!({"continuation_prompt": "Say what is left"});
    let (status, body) = app
        .call(Method::POST, "/threads/t1/handoff", hand_over)
        .await;
    assert_eq!(status, 200, "{body}\n{}", app.what_happened());
    let messages = app.messages("t1").await;
    assert_eq!(messages.last().unwrap().1, "I take over.");
    assert_eq!(app.ask("t1", "Still there?").await, "Here I am.");
}

#[tokio::test]
async fn the_key_routes_are_gone() {
    let app = App::start(claude(&[]), codex(&[]), &[]).await;
    for (method, path) in [
        (Method::GET, "/cloud/status"),
        (Method::POST, "/cloud/threads"),
        (Method::PUT, "/cloud/jules/key"),
        (Method::DELETE, "/cloud/claude/key"),
    ] {
        let (status, _) = app.call(method, path, json!({"api_key": "x"})).await;
        assert_eq!(status, 404, "{path}");
    }
}
