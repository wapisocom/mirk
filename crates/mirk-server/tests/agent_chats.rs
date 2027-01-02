//! Chats that go on in the sessions of Claude Code and Codex, over HTTP, as a page does it.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use fake_agent::FakeAgent;
use mirk_bridge::ProviderId;
use mirk_core::protocol::ServerWsEvent;
use mirk_store::MirkStore;
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude, claude_with, codex, new_id, says, until, App};

const CLAUDE: &[ProviderId] = &[ProviderId::ClaudeCode];

// ---------------------------------------------------------------------------------------------
// What Claude Code says

/// Only Mirk's chats have this argument.
fn chat_part(words: &[&str]) -> Vec<Value> {
    let words = [&["--permission-prompt-tool"], words].concat();
    vec![json!({ "args": words })]
}

fn no_other_windows() -> Vec<Value> {
    says(&["agents"], "[]")
}

fn greeting() -> Vec<Value> {
    vec![
        json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}},
        }}}),
    ]
}

fn begin(session: &str) -> Vec<Value> {
    vec![
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
    ]
}

fn said(text: &str) -> Value {
    json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
        "message": {"content": [{"type": "text", "text": text}]}}})
}

fn answer(text: &str) -> Vec<Value> {
    let result = json!({"send": {
        "type": "result", "subtype": "success", "is_error": false, "result": text,
        "terminal_reason": "completed", "num_turns": 1, "user_message_uuids": ["$message/uuid"],
        "usage": {"input_tokens": 3, "output_tokens": 7},
    }});
    vec![said(text), result]
}

fn may_i(id: &str, tool: &str, input: Value) -> Value {
    json!({"send": {"type": "control_request", "request_id": id, "request": {
        "subtype": "can_use_tool", "tool_use_id": "toolu_1", "tool_name": tool, "input": input}}})
}

fn answered(id: &str, response: Value) -> Value {
    json!({"expect": {"type": "control_response", "response": {
        "subtype": "success", "request_id": id, "response": response}}})
}

/// What the person wrote, as it reached the tool.
fn prompts(tool: &FakeAgent) -> Vec<String> {
    let lines = tool.received().into_iter();
    lines
        .filter(|line| line["type"] == "user")
        .map(|line| line["message"]["content"].as_str().unwrap().to_owned())
        .collect()
}

fn chat_starts(tool: &FakeAgent) -> Vec<Vec<String>> {
    let starts = tool.starts().into_iter().map(|start| start.args);
    starts
        .filter(|args| args.iter().any(|a| a == "--permission-prompt-tool"))
        .collect()
}

// ---------------------------------------------------------------------------------------------

/// The text of a running answer, put together as the page does it from what the connection for events
/// says. Ends with `last`. Returns how many bytes of text came.
async fn heard_as_page(app: &App, chat: &str, last: &str) -> usize {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let at = app.base.replace("http://", "ws://");
    let at = at.replace("/api/v1", "/ws/client?parts=1");
    let mut request = at.into_client_request().unwrap();
    let token = format!("Bearer {}", app.state.auth_token());
    let headers = request.headers_mut();
    headers.insert("authorization", token.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let session = app.store.get_thread(chat).unwrap().unwrap().session_id;
    let opens = json!({"op": "subscribe", "session_id": session, "origin": "desktop_studio"});
    socket.send(Message::Text(opens.to_string())).await.unwrap();
    let (mut text, mut bytes) = (Vec::new(), 0);
    loop {
        let Some(Ok(Message::Text(event))) = socket.next().await else {
            panic!("it ended with {:?}", String::from_utf16_lossy(&text));
        };
        let event: Value = serde_json::from_str(&event).unwrap();
        if event["event"] != "agent_stream_chunk" {
            continue;
        }
        let line = event["line"].as_str().unwrap();
        bytes += line.len();
        text.truncate(event["from"].as_u64().unwrap_or(0) as usize);
        text.extend(line.encode_utf16());
        if String::from_utf16_lossy(&text) == last {
            return bytes;
        }
    }
}

#[tokio::test]
async fn a_chat_is_one_session_with_live_text() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![said("Let me look."), json!({"wait_ms": 500})],
        answer("All good."),
        begin(&id),
        answer("Still good."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let whole = "Let me look.\n\nAll good.";
    let heard = heard_as_page(&app, &chat, whole);
    let (reply, bytes) = tokio::join!(app.ask(&chat, "Say how it looks"), heard);
    assert_eq!(reply, whole);
    assert_eq!(bytes, whole.len(), "nothing came twice");
    let drafts = app.drafts();
    assert!(drafts.contains(&"Let me look.".to_string()), "{drafts:?}");
    assert_eq!(drafts.last(), Some(&reply));
    let linked = app.store.agent_session_of(&chat, "claude").unwrap();
    assert_eq!(linked.as_deref(), Some(id.as_str()));

    assert_eq!(app.ask(&chat, "And now?").await, "Still good.");
    assert_eq!(chat_starts(&app.claude).len(), 1, "{}", app.what_happened());
    let sent = prompts(&app.claude);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1], "And now?", "Claude knows the rest itself");
    let expected = [
        ("user", "Say how it looks"),
        ("assistant", reply.as_str()),
        ("user", "And now?"),
        ("assistant", "Still good."),
    ];
    let messages = app.messages(&chat).await;
    let messages: Vec<_> = messages
        .iter()
        .map(|(role, text)| (role.as_str(), text.as_str()))
        .collect();
    assert_eq!(messages, expected);

    // Claude's own files hold this session and another one: only the other one is new to Mirk.
    let other = new_id();
    let files = app.root.join("home/.claude/projects/demo");
    std::fs::create_dir_all(&files).unwrap();
    for session in [&id, &other] {
        let line = |role: &str, text: &str| {
            json!({"type": role, "sessionId": session, "uuid": new_id(),
                "cwd": app.root.join("demo"), "timestamp": "2026-12-20T10:00:00.000Z",
                "message": {"role": role, "content": text}})
            .to_string()
        };
        let lines = [line("user", "Say how it looks"), line("assistant", "Fine.")];
        std::fs::write(files.join(format!("{session}.jsonl")), lines.join("\n")).unwrap();
    }
    let scan = "/external-sessions/scan";
    for _ in 0..2 {
        let (status, body) = app.call(Method::POST, scan, json!({})).await;
        assert_eq!(status, 200, "{body}");
    }
    let mut chats = app.chats().await;
    chats.retain(|c| *c != chat);
    assert_eq!(chats.len(), 1, "one chat for the other session");
    let imported = app.store.thread_of_agent_session(&other).unwrap();
    assert_eq!(imported.as_ref(), chats.first());
    assert_eq!(app.messages(&chat).await.len(), 4);
}

#[tokio::test]
async fn questions_are_answered_on_the_page() {
    let id = new_id();
    let input = json!({"questions": [{"question": "Which color?", "header": "Color",
        "multiSelect": false, "options": [
            {"label": "Red", "description": "Warm"}, {"label": "Blue", "description": "Cold"}]}]});
    let command = json!({"command": "git push"});
    let tool = claude(&[
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![
            may_i("a", "Bash", command.clone()),
            answered("a", json!({"behavior": "allow", "updatedInput": command})),
            may_i("b", "Bash", json!({"command": "rm -rf build"})),
            answered("b", json!({"behavior": "deny"})),
            may_i("c", "AskUserQuestion", input),
            json!({"expect": {"response": {"request_id": "c", "response": {
                "behavior": "allow",
                "updatedInput": {"answers": {"Which color?": "Blue"}}}}}}),
        ],
        answer("Pushed."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let message = json!({"prompt": "git push the branch", "permission_mode": "ask"});
    let path = format!("{}/threads/{chat}/messages", app.base);
    let sending = tokio::spawn(app.http.post(path).json(&message).send());

    let first = app.question().await;
    assert_eq!(first["title"], "Run a command");
    assert!(first["detail"].as_str().unwrap().contains("git push"));
    let number = first["id"].as_str().unwrap().to_owned();
    // A page that was loaded just now sees it too.
    let open = app.open_questions(&chat).await;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["approval"], first);
    assert_eq!(open[0]["provider_id"], "claude_code");
    let other_chat = app.chat().await;
    assert!(app.open_questions(&other_chat).await.is_empty());
    let all = app.get("/approvals").await;
    assert_eq!(all["approvals"], json!(open));
    assert_eq!(open[0]["thread_id"], *chat);
    assert_eq!(
        app.decide(&other_chat, &number, json!("allow")).await.0,
        409
    );
    assert_eq!(app.decide(&chat, &number, json!("allow")).await.0, 200);
    assert_eq!(app.decide(&chat, &number, json!("allow")).await.0, 409);

    let second = app.question().await;
    let number = second["id"].as_str().unwrap();
    assert_eq!(app.decide(&chat, number, json!("deny")).await.0, 200);

    let third = app.question().await;
    let question = &third["questions"][0];
    assert_eq!(question["text"], "Which color?");
    let answers = json!({"answers": {question["id"].as_str().unwrap(): ["Blue"]}});
    let number = third["id"].as_str().unwrap();
    let (status, body) = app.decide(&chat, number, answers).await;
    assert_eq!(status, 200, "{body}");

    let reply = sending.await.unwrap().unwrap();
    assert_eq!(reply.status(), 200, "{}", app.what_happened());
    assert!(app.open_questions(&chat).await.is_empty());
    let messages = app.messages(&chat).await;
    assert_eq!(
        messages.len(),
        2,
        "no other question came first: {messages:?}"
    );
    assert_eq!(messages[1].1, "Pushed.");
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn stop_works_at_every_moment() {
    let id = new_id();
    let mut starts_slowly = chat_part(&[]);
    starts_slowly[0]["once"] = true.into();
    starts_slowly.push(json!({"wait_ms": 600_000}));
    let interrupted = vec![
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}},
            "skip_others": true}),
        json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
            "terminal_reason": "aborted_streaming", "user_message_uuids": ["$message/uuid"]}}),
    ];
    let tool = claude(&[
        no_other_windows(),
        starts_slowly,
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![may_i("a", "Bash", json!({"command": "npm test"}))],
        interrupted,
        begin(&id),
        answer("Back again."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let send = |prompt: &str| {
        let body = json!({"prompt": prompt, "permission_mode": "ask"});
        tokio::spawn(app.http.post(&path).json(&body).send())
    };

    let first = send("Say one");
    until("the start", || chat_starts(&app.claude).len() == 1).await;
    app.stop(&chat).await;
    first.await.unwrap().unwrap();
    assert!(prompts(&app.claude).is_empty());
    let only = [("user".to_string(), "Say one".to_string())];
    assert_eq!(app.messages(&chat).await, only, "nothing had arrived");

    let second = send("Say two");
    let question = app.question().await;
    app.stop(&chat).await;
    second.await.unwrap().unwrap();
    // The question goes away with the turn.
    let gone = json!([]);
    let mut open = json!(app.open_questions(&chat).await);
    while open != gone {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        open = json!(app.open_questions(&chat).await);
    }
    let number = question["id"].as_str().unwrap();
    assert_eq!(app.decide(&chat, number, json!("allow")).await.0, 409);

    let (status, body) = app
        .send(
            &chat,
            json!({"prompt": "Say three", "permission_mode": "ask"}),
        )
        .await;
    assert_eq!(status, 200, "{body}\n{}", app.what_happened());
    let messages = app.messages(&chat).await;
    let texts: Vec<_> = messages.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(
        texts,
        ["Say one", "Say two", STOPPED, "Say three", "Back again."]
    );
    assert_eq!(app.chats().await.len(), 1);
    // Claude has seen the second message, so the third one goes alone.
    assert_eq!(prompts(&app.claude).last().unwrap(), "Say three");
}

#[tokio::test]
async fn an_open_question_does_not_outlive_mirk() {
    let denied = json!({"expect": {"type": "control_response", "response": {
        "request_id": "a", "response": {"behavior": "deny"}}}});
    let tool = claude(&[
        chat_part(&[]),
        greeting(),
        begin(&new_id()),
        vec![may_i("a", "Bash", json!({"command": "npm test"})), denied],
        vec![json!({"note": "denied"})],
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Say how", "permission_mode": "ask"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    app.question().await;
    app.close().await;
    let _ = sending.await.unwrap();
    until("the answer", || app.claude.notes() == ["denied"]).await;
}

/// A chat whose first answer came from a session that is not open in Mirk any more.
async fn chat_with_session(app: &App, session: &str) -> String {
    let chat = app.chat().await;
    let message = |id: &str, role: &str, text: &str, name: Option<&str>| {
        let record = json!({"message_id": format!("{chat}-{id}"), "thread_id": chat, "seq": 0,
            "role": role, "content": text, "model_slug": null, "model_name": name,
            "effort": null, "selection_reason": null, "saved_tokens_pct": null,
            "code_diff": null, "handoff": null, "arbiter": null, "needs_approval": false,
            "created_at": "2026-12-20T10:00:00Z"});
        let record = serde_json::from_value(record).unwrap();
        app.store.append_message(&record).unwrap();
    };
    message("1", "user", "The word is pelican", None);
    message("2", "assistant", "Noted.", Some("Claude Opus"));
    let command = format!("claude --resume {session}");
    app.store
        .link_agent_session(&chat, "claude", session, Some(&command), true)
        .unwrap();
    chat
}

#[tokio::test]
async fn a_session_open_elsewhere_goes_on_as_a_copy() {
    let (open, copy) = (new_id(), new_id());
    let windows = json!([{"pid": 7, "kind": "interactive", "cwd": "/a/shop", "startedAt": 5,
        "sessionId": open, "status": "idle"}]);
    let tool = claude(&[
        says(&["agents"], &windows.to_string()),
        chat_part(&["--fork-session"]),
        greeting(),
        begin(&copy),
        answer("Copied."),
        begin(&copy),
        answer("Same copy."),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = chat_with_session(&app, &open).await;
    let reply = app.ask(&chat, "Go on").await;
    assert!(reply.contains("goes on here as a copy"), "{reply}");
    assert!(reply.ends_with("Copied."), "{reply}");
    assert_eq!(app.ask(&chat, "And on").await, "Same copy.");
    let starts = chat_starts(&app.claude);
    // On a busy computer a start of the open session may be there too; it is ended unused.
    let copies: Vec<_> = starts
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "--fork-session"))
        .collect();
    assert_eq!(copies.len(), 1);
    assert!(copies[0].contains(&open));
    // Neither the old nor the new session may be imported as another chat.
    for session in [&open, &copy] {
        let owner = app.store.thread_of_agent_session(session).unwrap();
        assert_eq!(owner.as_deref(), Some(chat.as_str()));
    }
}

#[tokio::test]
async fn a_lost_session_starts_again_with_the_conversation() {
    let (gone, new) = (new_id(), new_id());
    let why = format!("No conversation found with session ID: {gone}");
    let tool = claude(&[
        no_other_windows(),
        chat_part(&["--resume"]),
        vec![
            json!({"send": {"type": "result", "subtype": "error_during_execution",
                "is_error": true, "errors": [why],
                "startup_failure_reason": "resume_target_not_found"}}),
            json!({"exit": 1}),
        ],
        chat_part(&[]),
        greeting(),
        begin(&new),
        answer("Pelican."),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = chat_with_session(&app, &gone).await;
    assert_eq!(app.ask(&chat, "Which word?").await, "Pelican.");
    let sent = prompts(&app.claude);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("The word is pelican"), "{}", sent[0]);
    assert!(sent[0].contains("Which word?"));
    let linked = app.store.agent_session_of(&chat, "claude").unwrap();
    assert_eq!(linked, Some(new));
}

#[tokio::test]
async fn a_message_that_may_have_arrived_is_never_repeated() {
    let part = [
        chat_part(&[]),
        greeting(),
        vec![json!({"expect": {"type": "user"}}), json!({"exit": 3})],
    ];
    // The other model is ready to take over, and must not.
    let tool = claude_with(&["claude-opus-4-8", "claude-sonnet-4-6"], &part);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let providers = app.get("/providers").await;
    let list = providers["providers"].as_array().unwrap();
    let claude = list.iter().find(|p| p["provider_id"] == "claude_code");
    let models = claude.unwrap()["models"].as_array().unwrap().len();
    assert!(models >= 2, "{providers}");
    let chat = app.chat().await;
    let (status, body) = app.send(&chat, json!({"prompt": "Add one line"})).await;
    assert!(status >= 400, "{body}");
    assert_eq!(prompts(&app.claude).len(), 1, "{}", app.what_happened());
    let messages = app.messages(&chat).await;
    let last = &messages.last().unwrap().1;
    assert!(last.contains("does not send it again"), "{messages:?}");
}

#[tokio::test]
async fn an_old_claude_code_answers_the_old_way() {
    let old = "error: unknown option '--permission-prompt-tool'\n";
    let tool = claude(&[
        [
            chat_part(&[]),
            vec![json!({ "stderr": old }), json!({"exit": 1})],
        ]
        .concat(),
        vec![
            json!({"args": ["--output-format", "json"]}),
            json!({"read_text": true}),
            json!({"raw": json!({"type": "result", "subtype": "success", "is_error": false,
                "result": "Old way.", "session_id": new_id()}).to_string()}),
            json!({"exit": 0}),
        ],
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    assert_eq!(app.ask(&chat, "Say how").await, "Old way.");
    assert_eq!(app.ask(&chat, "Once more").await, "Old way.");
    // With the option for summaries, which could have been the unknown one, and without it.
    let tried = chat_starts(&app.claude).len();
    assert_eq!(tried, 2, "the new way is not tried again");
}

#[tokio::test]
async fn sessions_of_this_computer_open_as_one_chat() {
    let session = new_id();
    let root = std::env::current_dir().unwrap();
    let windows = json!([{"pid": 7, "kind": "interactive", "cwd": root, "startedAt": 5,
        "sessionId": session, "name": "Fix the shop", "status": "busy"}]);
    let tool = claude(&[says(&["agents"], &windows.to_string())]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let mut list = app.get("/agent-sessions").await;
    let waiting = async {
        while list["sessions"] == json!([]) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            list = app.get("/agent-sessions").await;
        }
    };
    let waited = tokio::time::timeout(tools_app::LIMIT, waiting).await;
    waited.unwrap_or_else(|_| panic!("no sessions: {}", app.what_happened()));
    let row = &list["sessions"][0];
    assert_eq!(row["kind"], "claude");
    assert_eq!(row["id"], *session);
    assert_eq!(row["state"], "working");
    assert_eq!(row["open_elsewhere"], true);
    assert_eq!(row["thread_id"], Value::Null);
    let asked = |app: &App| {
        let starts = app.claude.starts();
        starts.iter().filter(|s| s.args[0] == "agents").count()
    };
    app.get("/agent-sessions").await;
    assert_eq!(asked(&app), 1, "the list comes from memory");

    let open = json!({"kind": "claude", "id": session});
    let path = "/agent-sessions/open";
    let (one, two) = tokio::join!(
        app.call(Method::POST, path, open.clone()),
        app.call(Method::POST, path, open)
    );
    assert_eq!(one.0, 200, "{}", one.1);
    assert_eq!(one, two);
    assert_eq!(app.chats().await.len(), 1);
    let list = app.get("/agent-sessions").await;
    assert_eq!(list["sessions"][0]["thread_id"], one.1["thread_id"]);
    let unknown = json!({"kind": "claude", "id": new_id()});
    assert_eq!(app.call(Method::POST, path, unknown).await.0, 404);
}

/// What stands below an answer that the person stopped.
const STOPPED: &str = "> You stopped this answer. Files may already have been changed.";

fn uses(tool: &str) -> Value {
    json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
        "message": {"content": [{"type": "tool_use", "id": "toolu_1", "name": tool,
            "input": {"command": "npm test"}}]}}})
}

fn fails(why: &str) -> Value {
    json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
        "result": why, "user_message_uuids": ["$message/uuid"]}})
}

#[tokio::test]
async fn a_message_that_was_worked_on_goes_to_nobody_else() {
    let two = ["claude-opus-4-8", "claude-sonnet-4-6"];
    for (work, takes_over) in [
        (uses("Bash"), false),
        (said("I begin."), false),
        (json!({"wait_ms": 1}), true),
    ] {
        let failing = vec![
            work,
            fails("API Error: the server broke down"),
            json!({"exit": 1}),
        ];
        let mut first = chat_part(&[]);
        first[0]["once"] = true.into();
        let tool = claude_with(
            &two,
            &[
                [first, greeting(), begin(&new_id()), failing].concat(),
                chat_part(&[]),
                greeting(),
                begin(&new_id()),
                answer("I took over."),
            ],
        );
        let app = App::start(tool, codex(&[]), CLAUDE).await;
        let chat = app.chat().await;
        let (status, body) = app.send(&chat, json!({"prompt": "Add one line"})).await;
        let sent = prompts(&app.claude).len();
        assert_eq!(
            sent,
            if takes_over { 2 } else { 1 },
            "{}",
            app.what_happened()
        );
        assert_eq!(status < 300, takes_over, "{body}");
        if !takes_over {
            let last = app.messages(&chat).await.pop().unwrap().1;
            assert!(last.contains("the server broke down"), "{last}");
            let error = body["error"].as_str().unwrap();
            assert!(
                last.ends_with(error) && !error.contains("I begin."),
                "{body}"
            );
            let begun = body["error"] != *last;
            assert_eq!(begun, last.starts_with("I begin.\n\n---\n\n"), "{last}");
        }
    }
}

/// Answers a Stop as Claude Code does.
fn interrupted() -> Vec<Value> {
    vec![
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}},
            "skip_others": true}),
        json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
            "terminal_reason": "aborted_streaming", "user_message_uuids": ["$message/uuid"]}}),
    ]
}

#[tokio::test]
async fn a_stopped_answer_stays_and_the_queue_goes_on() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![said("The first half.")],
        interrupted(),
        begin(&id),
        answer("The next answer."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let http = app.http.clone();
    let send = |prompt: &str| {
        let body = json!({ "prompt": prompt });
        tokio::spawn(http.post(&path).json(&body).send())
    };
    let first = send("Write it");
    let mut shown = Vec::new();
    while !shown.contains(&"The first half.".to_string()) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        shown.extend(app.drafts());
    }
    let second = send("And then");
    until("the queue", || {
        let thread = app.store.get_thread(&chat).unwrap().unwrap();
        let session = app.store.get_or_create_session(&thread.session_id);
        !session.unwrap().pending_queue.is_empty()
    })
    .await;
    let stop = format!("/threads/{chat}/cancel");
    let (status, body) = app.call(Method::POST, &stop, json!({})).await;
    assert_eq!(status, 200, "{body}");
    let kept = format!("The first half.\n\n{STOPPED}");
    let row = &body["messages"][1];
    assert_eq!(row["content"], *kept, "{body}");
    assert_eq!(row["model_slug"], "claude-opus-4-8");
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    until("the next answer", || {
        app.store.list_messages(&chat).unwrap().len() >= 4
    })
    .await;
    let messages = app.messages(&chat).await;
    let texts: Vec<_> = messages.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(texts, ["Write it", &kept, "And then", "The next answer."]);
    assert_eq!(prompts(&app.claude)[1], "And then");
}

fn lifecycle(message: &str, state: &str) -> Value {
    json!({"send": {"type": "command_lifecycle",
        "command_uuid": format!("${message}/uuid"), "state": state}})
}

fn rows(app: &App, chat: &str) -> Vec<(String, Option<String>)> {
    let messages = app.store.list_messages(chat).unwrap();
    messages
        .into_iter()
        .map(|m| (m.content, m.selection_reason.filter(|_| m.role == "user")))
        .collect()
}

fn waiting(app: &App, chat: &str) -> Vec<mirk_core::state_machine::PendingCommand> {
    let thread = app.store.get_thread(chat).unwrap().unwrap();
    let session = app.store.get_or_create_session(&thread.session_id);
    session.unwrap().pending_queue.into()
}

/// The person thinks of something else while Claude works.
#[tokio::test]
async fn a_message_reaches_the_tool_while_it_works() {
    let id = new_id();
    let all = json!({"send": {
        "type": "result", "subtype": "success", "is_error": false, "result": "All done.",
        "terminal_reason": "completed", "num_turns": 3,
        "user_message_uuids": ["$message/uuid", "$more/uuid", "$docs/uuid"],
        "usage": {"input_tokens": 3, "output_tokens": 7},
    }});
    let mut judge = verdict(97, "low");
    judge.insert(1, json!({"read_text": true}));
    let parts = [
        no_other_windows(),
        only_once(chat_part(&[])),
        greeting(),
        begin(&id),
        vec![
            lifecycle("message", "started"),
            said("Let me look."),
            json!({"expect": {"type": "user"}, "as": "more"}),
            json!({"expect": {"type": "user"}, "as": "docs"}),
            json!({"wait_ms": 1500}),
            lifecycle("more", "started"),
            lifecycle("docs", "started"),
            said("All done."),
            json!({"wait_ms": 500}),
            lifecycle("more", "completed"),
            lifecycle("docs", "completed"),
            all,
        ],
        begin(&id),
        answer("The last one."),
        judge,
    ];
    let app = App::start(claude_with(&TWO_MODELS, &parts), codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let first = json!({"prompt": "Write it", "arbiter_mode": "always", "auto_finish": false,
        "model_override": "claude-opus-4-8"});
    assert_eq!(app.call(Method::POST, &path, first).await.0, 202);
    // One that is to wait for the end of the answer.
    let later = json!({"prompt": "Then the docs"});
    let (_, body) = app.call(Method::POST, &path, later).await;
    assert_eq!(body["status"], "queued", "{body}");
    let docs = body["session"]["pending_queue"][0]["queue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    until("Claude works", || prompts(&app.claude).len() == 1).await;
    // The person looks for themself, and says something about it.
    let terminal = format!("/threads/{chat}/terminal");
    let look = json!({"command": "echo seen-by-the-person"});
    app.call(Method::POST, &format!("{terminal}/exec"), look)
        .await;
    for _ in 0..200 {
        let (_, body) = app.call(Method::GET, &terminal, Value::Null).await;
        if body["running_cmd_id"].is_null() && body["entries"][0].is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let now = json!({"prompt": "In English, please", "now": true});
    app.call(Method::POST, &path, now).await;
    let has = |prompt: &str| {
        let queue = waiting(&app, &chat);
        queue
            .into_iter()
            .find(|next| next.handed && next.prompt == prompt)
    };
    until("Claude has it before the one that waits", || {
        has("In English, please").is_some()
    })
    .await;
    // Nobody can take it back now.
    let queue_id = has("In English, please").map(|next| next.queue_id);
    let stop = format!("/threads/{chat}/cancel");
    let (_, body) = app
        .call(Method::POST, &stop, json!({"queue_id": queue_id}))
        .await;
    assert_eq!(body["removed"], false, "{body}");
    // The other one is to go now too.
    let send_now = format!("/threads/{chat}/queue/{docs}/now");
    let (status, body) = app.call(Method::POST, &send_now, json!({})).await;
    assert_eq!(status, 200, "{body}");
    until("Claude has both", || has("Then the docs").is_some()).await;
    let last = json!({"prompt": "And at the end this", "arbiter_mode": "off",
        "model_override": "claude-opus-4-8"});
    app.call(Method::POST, &path, last).await;
    until("everything is answered", || rows(&app, &chat).len() == 6).await;
    let read = Some("Read during the answer".to_string());
    let expected = [
        ("Write it".to_string(), None),
        ("In English, please".to_string(), read.clone()),
        ("Then the docs".to_string(), read),
        ("Let me look.\n\nAll done.".to_string(), None),
        ("And at the end this".to_string(), None),
        ("The last one.".to_string(), None),
    ];
    assert_eq!(rows(&app, &chat), expected);
    let prompts = prompts(&app.claude);
    let (news, prompt) = prompts[1].split_once("\n[USER REQUEST]\n").unwrap();
    assert!(news.contains("seen-by-the-person"), "{news}");
    assert_eq!(prompt, "In English, please");
    // The same news come once.
    let others = [&prompts[0], &prompts[2], &prompts[3]];
    assert_eq!(others[..2], ["Write it", "Then the docs"]);
    assert_eq!(prompts.len(), 4);
    // The Judge goes by what the person said, not by what Mirk told the tool with it.
    let judged = app.claude.texts();
    assert_eq!(judged.len(), 1, "{}", app.what_happened());
    let said = "[Added by the person while the answer was being written]\nIn English, please";
    assert!(judged[0].contains(said), "{judged:?}");
    assert!(!judged[0].contains("seen-by-the-person"), "{judged:?}");
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot more than its first bytes";
const PNG_IN_BASE64: &str = "iVBORw0KGgpub3QgbW9yZSB0aGFuIGl0cyBmaXJzdCBieXRlcw==";

/// The pictures that a message to Claude has, in Base64.
fn pictures_to_claude(line: &Value) -> Vec<&str> {
    let parts = line["message"]["content"].as_array().into_iter().flatten();
    parts
        .filter(|part| part["type"] == "image")
        .map(|part| part["source"]["data"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_picture_goes_with_its_message() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![
            lifecycle("message", "started"),
            said("I see a shop."),
            json!({"expect": {"type": "user"}, "as": "more"}),
            lifecycle("more", "started"),
            lifecycle("more", "completed"),
        ],
        vec![json!({"send": {
            "type": "result", "subtype": "success", "is_error": false, "result": "Both.",
            "terminal_reason": "completed", "num_turns": 2,
            "user_message_uuids": ["$message/uuid", "$more/uuid"],
            "usage": {"input_tokens": 3, "output_tokens": 7},
        }})],
        begin(&id),
        answer("Without one."),
    ]);
    // The pictures lie beside the database.
    let data = std::env::temp_dir().join(format!("mirk-pictures-{}", new_id()));
    std::fs::create_dir(&data).unwrap();
    let store = MirkStore::open(data.join("m.db")).unwrap();
    let app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let other = app.chat().await;

    // What is no picture, or belongs to no chat, is refused.
    assert_eq!(app.add_picture(&chat, b"<svg onload=x>").await.0, 415);
    assert_eq!(app.add_picture("th-nowhere", PNG).await.0, 404);
    assert_eq!(app.add_picture("..%2F..", PNG).await.0, 404);
    // The service does not read all of it, so the answer can get lost with the connection.
    let too_large = [PNG, &vec![0; 9 * 1024 * 1024]].concat();
    let url = format!("{}/threads/{chat}/pictures", app.base);
    let refused = app.http.post(url).body(too_large).send().await;
    assert!(refused.map_or(true, |answer| answer.status() == 413));

    // A session that was once opened on a phone still works on this computer.
    let mark = mirk_store::RemoteMark {
        tool: "claude".to_string(),
        id: "on-a-phone".to_string(),
        names: Vec::new(),
    };
    let store = &app.store;
    let linked = store.link_agent_session(&chat, "claude", "on-a-phone", None, true);
    linked.unwrap();
    store.mark_remote_sessions(&[mark]).unwrap();
    assert!(store.get_thread(&chat).unwrap().unwrap().remote);

    let mut names = Vec::new();
    for _ in 0..3 {
        let (status, body) = app.add_picture(&chat, PNG).await;
        assert_eq!(status, 201, "{body}");
        names.push(body["name"].as_str().unwrap().to_owned());
    }
    let shown = |chat: &str, name: &str| {
        let url = format!("{}/threads/{chat}/pictures/{name}", app.base);
        app.http.get(url).send()
    };
    let answer = shown(&chat, &names[0]).await.unwrap();
    assert_eq!(answer.headers()["content-type"], "image/png");
    assert_eq!(answer.bytes().await.unwrap(), PNG);
    assert_eq!(shown(&other, &names[0]).await.unwrap().status(), 404);
    for away in ["..%2F..%2Fm.db", "a.png", "%2E%2E"] {
        let status = shown(&chat, away).await.unwrap().status();
        assert_eq!(status, 404, "{away}");
    }

    // A message names pictures of its own chat, and not too many.
    let path = format!("/threads/{chat}/messages?wait=false");
    let with = |pictures: &[String]| json!({"prompt": "What is this?", "pictures": pictures});
    let foreign = format!("/threads/{other}/messages?wait=false");
    let (status, body) = app.call(Method::POST, &foreign, with(&names[..1])).await;
    assert_eq!(status, 400, "{body}");
    let many = vec![names[0].clone(); 11];
    assert_eq!(app.call(Method::POST, &path, with(&many)).await.0, 400);

    let (status, body) = app.call(Method::POST, &path, with(&names[..2])).await;
    assert_eq!(status, 202, "{body}");
    let more = json!({"prompt": "And this?", "pictures": names[2..], "now": true});
    let (_, body) = app.call(Method::POST, &path, more).await;
    assert_eq!(body["status"], "queued", "{body}");
    until("the answer", || rows(&app, &chat).len() == 3).await;
    until("the end", || waiting(&app, &chat).is_empty()).await;
    assert_eq!(app.ask(&chat, "And now?").await, "Without one.");

    let lines = app.claude.received();
    let messages = lines.iter().filter(|line| line["type"] == "user");
    let seen: Vec<_> = messages.map(pictures_to_claude).collect();
    assert_eq!(seen, [&[PNG_IN_BASE64; 2][..], &[PNG_IN_BASE64], &[]]);
    let detail = app.get(&format!("/threads/{chat}")).await;
    let kept = detail["messages"].as_array().unwrap().iter();
    let kept: Vec<_> = kept.map(|row| row["pictures"].clone()).collect();
    let none = Value::Null;
    assert_eq!(kept[..2], [json!(names[..2]), json!(names[2..])]);
    assert_eq!(kept[2..], [none.clone(), none.clone(), none]);

    // They go with the chat, and only its own.
    let (_, body) = app.add_picture(&other, PNG).await;
    let stays = body["name"].as_str().unwrap().to_owned();
    let (status, body) = app
        .call(Method::DELETE, &format!("/threads/{chat}"), json!({}))
        .await;
    assert!(status < 300, "{body}");
    let folder = data.join("m.db.pictures");
    until("the pictures are gone", || !folder.join(&chat).exists()).await;
    let stays = folder.join(&other).join(stays);
    assert!(stays.is_file());

    // A Mirk with another database, here one without a file, does not know the chat.
    drop(app);
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    assert_eq!(app.add_picture(&chat, PNG).await.0, 409);
    assert!(stays.is_file());
    drop(app);
    let _ = std::fs::remove_dir_all(data);
}

/// Whatever moment a message arrives at: the tool gets it once, and the chat shows it once.
#[tokio::test]
async fn no_message_is_lost_or_doubled_at_the_end_of_an_answer() {
    const ROUNDS: usize = 30;
    let is_stopped = |round: usize| round % 10 == 9;
    let id = new_id();
    let listen = json!({"listen": {"session": id, "seed": 7}});
    let tool = claude(&[no_other_windows(), chat_part(&[]), greeting(), vec![listen]]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let mut sent = Vec::new();
    for round in 0..ROUNDS {
        for (part, wait) in [("a", 0), ("b", round * 7 % 90), ("c", round * 3 % 11)] {
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
            let prompt = format!("Look at {part}{round}.");
            let body = json!({"prompt": prompt, "now": true});
            let (status, body) = app.call(Method::POST, &path, body).await;
            assert_eq!(status, 202, "{body}");
            sent.push((prompt, round));
        }
        // Now and then the person stops it.
        if is_stopped(round) {
            app.stop(&chat).await;
        }
        until("the answer", || {
            let thread = app.store.get_thread(&chat).unwrap().unwrap();
            let session = app.store.get_or_create_session(&thread.session_id);
            let session = session.unwrap();
            session.pending_queue.is_empty() && !session.state.is_locked()
        })
        .await;
    }
    let shown: Vec<String> = rows(&app, &chat).into_iter().map(|row| row.0).collect();
    let worked_on = app.claude.answered();
    let mut together = 0;
    for (prompt, round) in &sent {
        let count = |texts: &[String]| texts.iter().filter(|text| text.contains(prompt)).count();
        assert_eq!(count(&shown), 1, "{prompt} in the chat");
        let times: usize = worked_on.iter().map(|texts| count(texts)).sum();
        // A stopped one has no answer, so it can run again.
        let is_right = times == 1 || (is_stopped(*round) && times > 0);
        assert!(is_right, "{prompt} reached the tool {times} times");
    }
    for texts in &worked_on {
        together += usize::from(texts.len() > 1);
    }
    // Both kinds of ends have come up.
    assert!(together > ROUNDS / 10, "{together}");
    assert!(
        worked_on.len() > ROUNDS + ROUNDS / 10,
        "{}",
        worked_on.len()
    );
}

#[tokio::test]
async fn a_server_of_the_agent_goes_on_after_the_answer_until_it_is_stopped() {
    let id = new_id();
    let secret = format!("sk-ant-{}", "a1B2".repeat(12));
    let command = format!("KEY={secret} npm run dev");
    let runs = |task: &str| {
        let tasks = json!([{"task_id": task, "task_type": "local_bash", "description": "Shop"}]);
        json!({"send": {"type": "system", "subtype": "background_tasks_changed",
            "session_id": id, "tasks": tasks}})
    };
    let begun = |task: &str| {
        vec![
            json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
                "message": {"content": [{"type": "tool_use", "id": "step", "name": "Bash",
                    "input": {"command": command, "run_in_background": true}}]}}}),
            json!({"send": {"type": "system", "subtype": "task_started", "session_id": id,
                "task_id": task, "tool_use_id": "step", "task_type": "local_bash"}}),
            runs(task),
        ]
    };
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        begun("one"),
        answer("It runs."),
        vec![
            json!({"expect": {"request": {"subtype": "stop_task", "task_id": "one"}}}),
            json!({"send": {"type": "system", "subtype": "background_tasks_changed",
                "session_id": id, "tasks": []}}),
        ],
        begin(&id),
        begun("two"),
        answer("It runs again."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let (chat, other) = (app.chat().await, app.chat().await);
    assert_eq!(app.ask(&chat, "Start the shop").await, "It runs.");

    let detail = app.get(&format!("/threads/{chat}")).await;
    let work = &detail["background_work"][0];
    assert_eq!(
        (&work["id"], &work["title"]),
        (&json!("one"), &json!("Shop"))
    );
    let shown = work["command"].as_str().unwrap();
    assert!(shown.ends_with("npm run dev") && !shown.contains(&secret));
    let told = async {
        loop {
            if let Ok(ServerWsEvent::BackgroundWork {
                thread_id, tasks, ..
            }) = app.events.recv().await
            {
                return (thread_id, tasks);
            }
        }
    };
    let (thread_id, tasks) = told.await;
    assert_eq!((&thread_id, &tasks[0]), (&chat, work));

    // Only its own chat can stop it.
    let stop = |chat: &str| format!("/threads/{chat}/background/one/stop");
    let (status, body) = app.call(Method::POST, &stop(&other), json!({})).await;
    assert_eq!((status, &body["found"]), (200, &json!(false)));
    let status = app.call(Method::POST, &stop("th-0"), json!({})).await.0;
    assert_eq!(status, 404);
    let (status, body) = app.call(Method::POST, &stop(&chat), json!({})).await;
    assert_eq!((status, &body["found"]), (200, &json!(true)));
    let running = || mirk_bridge::agents::background_tasks(&id).len();
    until("the end of the server", || running() == 0).await;

    // It ends with its chat.
    assert_eq!(app.ask(&chat, "And again").await, "It runs again.");
    assert_eq!((running(), app.claude.off_script().len()), (1, 0));
    let path = format!("/threads/{chat}");
    assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 200);
    until("the end of the program", || running() == 0).await;
}

/// The answer to a request can get lost on its way, and then the page or the browser asks again.
#[tokio::test]
async fn a_message_and_a_stop_that_arrive_twice_run_once() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![said("The first half.")],
        interrupted(),
        begin(&id),
        answer("The next answer."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let names: Vec<String> = (0..3).map(|n| n.to_string().repeat(32)).collect();
    let first = json!({"prompt": "Write it"});
    let (one, two) = tokio::join!(
        app.post_as(&names[0], &path, first.clone()),
        app.post_as(&names[0], &path, first.clone())
    );
    assert_eq!(one.0, 202, "{one:?}");
    assert_eq!(one.1["task_id"], format!("t-{}", names[0]));
    assert_eq!(one, two);
    let mut shown = Vec::new();
    while !shown.contains(&"The first half.".to_string()) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        shown.extend(app.drafts());
    }
    let next = json!({"prompt": "And then", "knows_chat": true});
    for _ in 0..2 {
        let (_, body) = app.post_as(&names[1], &path, next.clone()).await;
        assert_eq!(body["status"], "queued", "{body}");
        assert!(body["messages"].is_null(), "the page has them: {body}");
        let waiting = body["session"]["pending_queue"].as_array().unwrap();
        assert_eq!(waiting.len(), 1, "{body}");
    }
    // The second one would hit the message that begins with the first.
    let stop = format!("/threads/{chat}/cancel");
    let detail = app.get(&format!("/threads/{chat}")).await;
    let have = json!({"have": detail["messages"][0]["mark"]});
    for _ in 0..2 {
        let (status, body) = app.post_as(&names[2], &stop, have.clone()).await;
        assert_eq!((status, &body["status"]), (200, &json!("cancelled")));
        let known = json!({"message_id": detail["messages"][0]["message_id"], "is_known": true});
        assert_eq!(body["messages"][0], known);
        let stopped = body["messages"][1]["content"].as_str().unwrap();
        assert!(stopped.starts_with("The first half."), "{body}");
    }
    until("the next answer", || {
        app.store.list_messages(&chat).unwrap().len() >= 4
    })
    .await;
    let kept = format!("The first half.\n\n{STOPPED}");
    let expected = ["Write it", &kept, "And then", "The next answer."];
    let texts = |app: &App| -> Vec<String> {
        let messages = app.store.list_messages(&chat).unwrap();
        messages.into_iter().map(|m| m.content).collect()
    };
    assert_eq!(texts(&app), expected);
    let messages = app.store.list_messages(&chat).unwrap();
    assert_eq!(messages[2].message_id, format!("user-t-{}", names[1]));

    // Also after a restart.
    let store = app.store.clone();
    drop(app);
    let app = App::start_with(store, claude(&[]), codex(&[]), CLAUDE).await;
    let (status, body) = app.post_as(&names[1], &path, next).await;
    assert_eq!((status, &body["status"]), (202, &json!("started")));
    assert_eq!(texts(&app), expected);
    assert!(prompts(&app.claude).is_empty());
}

/// The connection hangs, the person presses Stop, and then the message arrives after all.
#[tokio::test]
async fn a_message_that_comes_after_its_stop_does_not_run() {
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let (message, stop) = ("a".repeat(32), "b".repeat(32));
    let body = json!({ "message_request": message });
    let path = format!("/threads/{chat}/cancel");
    let (status, _) = app.post_as(&stop, &path, body).await;
    assert_eq!(status, 200);
    let path = format!("/threads/{chat}/messages?wait=false");
    let (status, body) = app.post_as(&message, &path, json!({"prompt": "Hi"})).await;
    assert_eq!((status, &body["code"]), (409, &json!("message_stopped")));
    assert!(app.messages(&chat).await.is_empty());
    assert!(prompts(&app.claude).is_empty());
}

#[tokio::test]
async fn a_refusal_that_names_no_time_gets_none() {
    let refused = json!({"type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "result": "You've hit your weekly limit"});
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&new_id()),
        vec![json!({ "send": refused })],
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let (_, body) = app.send(&chat, json!({"prompt": "Hi"})).await;
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("(Mirk tries it again after "), "{body}");
    assert!(!error.contains("resets"), "{body}");
}

/// Mirk tries again after an hour, for new usage credits can end a limit early. It still shows what
/// Claude said.
#[tokio::test]
async fn a_refusal_of_claude_shows_when_its_limit_ends() {
    let id = new_id();
    let later = chrono::Utc::now() + chrono::Duration::hours(5);
    let why = format!(
        "You've hit your weekly limit · resets {} (UTC)",
        later.format("%-I%P")
    );
    let refused = json!({"type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "result": why});
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![json!({ "send": refused })],
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let (_, body) = app.send(&chat, json!({"prompt": "Hi"})).await;
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("usage limit reached** (resets "), "{body}");
    let now = chrono::Utc::now().timestamp();
    let told = mirk_bridge::detect_limit_error(&why, now).unwrap();
    assert!(told > now + 3 * 3600, "{why}");
    let known = app.get("/providers/usage").await["model_status"].clone();
    let mut models = known.as_object().unwrap().values();
    let opus = models
        .find(|one| one["exhausted"] == true && one["slug"].as_str().unwrap().contains("opus"))
        .unwrap_or_else(|| panic!("{known}"));
    assert_eq!(opus["resets_at"], told, "{opus}");
}

/// Mirk was closed before the message ran, and the page still has its text and its id.
#[tokio::test]
async fn a_message_that_a_restart_interrupted_runs_under_its_old_id() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        answer("Hello."),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let name = "c".repeat(32);
    let session = app.store.get_thread(&chat).unwrap().unwrap().session_id;
    let turn = mirk_core::state_machine::ChatTurn {
        thread_id: chat.clone(),
        request: json!({"prompt": "Hi"}),
        approval: Default::default(),
        claimed: false,
        needs_resubmission: false,
    };
    let (task, from) = (format!("t-{name}"), mirk_core::ClientOrigin::DesktopStudio);
    app.store
        .submit_with_chat(&session, &task, "Hi", from, false, Some(turn))
        .unwrap();
    app.store.recover_interrupted_sessions_on_boot().unwrap();
    let path = format!("/threads/{chat}/messages");
    let (status, body) = app.post_as(&name, &path, json!({"prompt": "Hi"})).await;
    assert_eq!(status, 200, "{body}");
    let messages = app.messages(&chat).await;
    let texts: Vec<_> = messages.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!((texts[0], texts[2], texts[3]), ("Hi", "Hi", "Hello."));
}

/// A message from the queue leaves it when its turn begins, and is written down a moment later.
#[tokio::test]
async fn the_page_hears_when_the_message_of_a_turn_is_in_the_chat() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        answer("Hello."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    while app.events.try_recv().is_ok() {}
    app.ask(&chat, "Hi").await;
    let mut told = Vec::new();
    while let Ok(event) = app.events.try_recv() {
        match event {
            ServerWsEvent::StateTransitioned { state, .. } => told.push(state.as_str().to_string()),
            ServerWsEvent::ChatChanged { thread_id, .. } => told.push(thread_id),
            _ => {}
        }
    }
    let begins = ["PLANNING", chat.as_str(), "EXECUTING"];
    assert_eq!(told[..3], begins, "{told:?}");
}

#[tokio::test]
async fn stop_during_the_judge_keeps_the_answer() {
    let mut first = chat_part(&[]);
    first[0]["once"] = true.into();
    let two = ["claude-opus-4-8", "claude-sonnet-4-6"];
    let tool = claude_with(
        &two,
        &[
            no_other_windows(),
            first,
            greeting(),
            begin(&new_id()),
            answer("The whole answer."),
            // The Judge reads and says nothing.
            vec![json!({"args": ["--output-format", "json"]})],
            vec![json!({"note": "judge"}), json!({"wait_ms": 60_000})],
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Check it", "arbiter_mode": "always",
        "model_override": "claude-opus-4-8"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    until("the Judge", || app.claude.notes().contains(&"judge".into())).await;
    app.stop(&chat).await;
    sending.await.unwrap().unwrap();
    let kept = format!("The whole answer.\n\n{STOPPED}");
    assert_eq!(texts(&app, &chat), ["Check it", &kept]);
}

const CLOSED: &str =
    "> Mirk was closed before this answer was done. Files may already have been changed.";

/// The answer stands in the chat, and the Judge has begun to read it.
async fn in_review() -> (App, String, tokio::task::JoinHandle<()>) {
    let tool = claude_with(
        &TWO_MODELS,
        &[
            no_other_windows(),
            only_once(chat_part(&[])),
            greeting(),
            begin(&new_id()),
            answer("The whole answer."),
            vec![json!({"args": ["--output-format", "json"]})],
            vec![json!({"note": "judge"}), json!({"wait_ms": 60_000})],
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let sending = app.http.post(path).json(&check_it("on")).send();
    let sending = tokio::spawn(async move { drop(sending.await) });
    until("the Judge", || app.claude.notes().contains(&"judge".into())).await;
    (app, chat, sending)
}

#[tokio::test]
async fn closing_during_the_judge_saves_the_whole_answer() {
    let (mut app, chat, sending) = in_review().await;
    app.close().await;
    // The Judge itself would need twice as long.
    let limit = std::time::Duration::from_secs(30);
    let ended = tokio::time::timeout(limit, sending).await;
    ended.expect("nobody waits for the Judge").unwrap();
    assert_eq!(texts(&app, &chat), ["Check it", "The whole answer."]);
    app.store.recover_interrupted_sessions_on_boot().unwrap();
    assert_eq!(texts(&app, &chat).len(), 2, "nothing was lost, so no note");
}

#[tokio::test]
async fn a_crash_during_the_judge_keeps_the_answer() {
    let (app, chat, _sending) = in_review().await;
    // What the next start finds, when this Mirk had no time for anything.
    app.store.recover_interrupted_sessions_on_boot().unwrap();
    let kept = format!("The whole answer.\n\n{CLOSED}");
    assert_eq!(texts(&app, &chat), ["Check it", &kept]);
}

/// The window waits 3 seconds for the running work and then drops it.
#[test]
fn closing_keeps_what_a_tool_that_does_not_stop_had_written() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (app, chat) = runtime.block_on(async {
        let tool = claude(&[
            no_other_windows(),
            chat_part(&[]),
            greeting(),
            begin(&new_id()),
            vec![said("The first half."), json!({"wait_ms": 60_000})],
        ]);
        let mut app = App::start(tool, codex(&[]), CLAUDE).await;
        let chat = app.chat().await;
        for prompt in ["Write it", "And then"] {
            let path = format!("{}/threads/{chat}/messages", app.base);
            let body = json!({"prompt": prompt, "arbiter_mode": "off"});
            tokio::spawn(app.http.post(path).json(&body).send());
            let mut shown = Vec::new();
            while prompt == "Write it" && !shown.contains(&"The first half.".to_string()) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                shown.extend(app.drafts());
            }
        }
        until("the queue", || {
            let thread = app.store.get_thread(&chat).unwrap().unwrap();
            let session = app.store.get_or_create_session(&thread.session_id);
            !session.unwrap().pending_queue.is_empty()
        })
        .await;
        app.state.request_shutdown();
        (app, chat)
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(4));
    app.store.recover_interrupted_sessions_on_boot().unwrap();
    let found = texts(&app, &chat);
    let kept = format!("The first half.\n\n{CLOSED}");
    assert_eq!(found[..3], ["Write it", &kept, "And then"]);
    assert!(found[3].contains("so it did not run"), "{found:?}");
    assert_eq!(found.len(), 4);
}

#[tokio::test]
async fn a_chat_is_not_summarized_in_the_middle_of_an_answer() {
    let (app, chat, sending) = in_review().await;
    let compact = format!("/threads/{chat}/compact");
    let (status, body) = app.call(Method::POST, &compact, json!({})).await;
    assert_eq!(status, 409, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Wait for the answer"));
    let (status, body) = app.send(&chat, json!({"prompt": "/compact"})).await;
    assert_eq!(status, 409, "{body}");
    app.stop(&chat).await;
    sending.await.unwrap();
    let (status, body) = app.call(Method::POST, &compact, json!({})).await;
    assert_eq!(status, 200, "{body}");
}

/// What the Judge says, as `claude -p --output-format json` prints it.
fn verdict(score: u32, severity: &str) -> Vec<Value> {
    let review = json!({"verdict": "advisory", "score": score, "summary": "One thing.",
        "issues": [{"severity": severity, "text": "The name is wrong"}]});
    let printed = json!({"type": "result", "is_error": false, "result": review.to_string(),
        "usage": {"input_tokens": 40, "output_tokens": 5}});
    vec![
        json!({"args": ["--output-format", "json"], "once": true}),
        json!({"raw": printed.to_string()}),
        json!({"exit": 0}),
    ]
}

fn only_once(mut part: Vec<Value>) -> Vec<Value> {
    part[0]["once"] = true.into();
    part
}

const TWO_MODELS: [&str; 2] = ["claude-opus-4-8", "claude-sonnet-4-6"];

fn check_it(saver: &str) -> Value {
    json!({"prompt": "Check it", "arbiter_mode": "always", "token_saver": saver,
        "model_override": "claude-opus-4-8", "auto_finish": false})
}

#[tokio::test]
async fn the_judges_findings_go_to_the_session_that_answered() {
    let id = new_id();
    let tool = claude_with(
        &TWO_MODELS,
        &[
            no_other_windows(),
            only_once(chat_part(&[])),
            greeting(),
            begin(&id),
            answer("The first answer."),
            begin(&id),
            answer("The better answer."),
            begin(&id),
            answer("More."),
            verdict(85, "medium"),
            verdict(97, "low"),
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let (status, reply) = app.send(&chat, check_it("on")).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    assert_eq!(texts(&app, &chat), ["Check it", "The better answer."]);

    // Only the findings went there, not the whole conversation again.
    let sent = prompts(&app.claude);
    assert!(sent[1].contains("The name is wrong"), "{sent:?}");
    assert!(!sent[1].contains("The first answer."), "{sent:?}");
    let judge = app.claude.starts().into_iter().map(|start| start.args);
    let judge: Vec<_> = judge.filter(|a| a.contains(&"json".to_string())).collect();
    assert!(judge
        .iter()
        .all(|args| args.contains(&"--tools=".to_string())));
    assert!(!judge.is_empty());

    // The session has the better answer, so it is not sent there once more.
    let more = json!({"prompt": "More", "arbiter_mode": "off", "auto_finish": false,
        "model_override": "claude-opus-4-8"});
    let (status, reply) = app.send(&chat, more).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(prompts(&app.claude)[2], "More");

    let used = app.get(&format!("/threads/{chat}/tokens")).await;
    let messages = app.store.list_messages(&chat).unwrap();
    let first = &used["messages"][&messages[1].message_id];
    // Twice the model (3 and 7 tokens) and twice the Judge (40 and 5).
    let sums = json!({"calls": 4, "fresh": 86, "cached": 0, "output": 24});
    assert_eq!(*first, sums, "{used}");
    assert_eq!(used["total"]["calls"], 5);
    let report = app.get("/tokens?days=7").await["report"].clone();
    let names = report["by_purpose"].as_array().unwrap().iter();
    let names: std::collections::BTreeSet<_> = names.map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["answer", "review", "rework"].into());
    let judge = work(&app).await["judge"].clone();
    assert!(judge["check_ms"].is_u64(), "{judge}");
    // Twice the Judge and once the model that corrected.
    let judge = [&judge["answers"], &judge["corrected"], &judge["tokens"]];
    assert_eq!(judge, [1, 1, 100]);
}

/// The person sees the first answer, and the session has another one as its last.
#[tokio::test]
async fn a_rejected_correction_is_put_right_with_the_next_message() {
    let id = new_id();
    let tool = claude_with(
        &TWO_MODELS,
        &[
            no_other_windows(),
            only_once(chat_part(&[])),
            greeting(),
            begin(&id),
            answer("The first answer."),
            begin(&id),
            answer("The worse answer."),
            begin(&id),
            answer("More."),
            verdict(85, "medium"),
            verdict(70, "medium"),
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let (status, reply) = app.send(&chat, check_it("on")).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    assert_eq!(texts(&app, &chat), ["Check it", "The first answer."]);
    let judge = work(&app).await["judge"].clone();
    assert_eq!([&judge["answers"], &judge["corrected"]], [1, 0]);
    let more = json!({"prompt": "More", "arbiter_mode": "off", "auto_finish": false,
        "model_override": "claude-opus-4-8"});
    app.send(&chat, more).await;
    let last = prompts(&app.claude).pop().unwrap();
    assert!(last.contains("The first answer."), "{last}");
}

#[tokio::test]
async fn a_remark_of_low_weight_costs_no_further_round() {
    for (saver, rounds) in [("on", 1), ("off", 2)] {
        let id = new_id();
        let tool = claude_with(
            &TWO_MODELS,
            &[
                no_other_windows(),
                chat_part(&[]),
                greeting(),
                begin(&id),
                answer("The answer."),
                verdict(85, "low"),
                verdict(85, "low"),
            ],
        );
        let app = App::start(tool, codex(&[]), CLAUDE).await;
        let chat = app.chat().await;
        let (status, reply) = app.send(&chat, check_it(saver)).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(prompts(&app.claude).len(), rounds, "{saver}");
        let window = chat_starts(&app.claude)[0]
            .join(" ")
            .contains("--autocompact 200000");
        assert_eq!(window, saver == "on");
        // The person sees the remark either way.
        assert!(reply["messages"][1]["arbiter"]
            .to_string()
            .contains("The name is wrong"));
    }
}

#[tokio::test]
async fn a_handoff_takes_the_choices_of_the_page() {
    let tool = claude_with(
        &["claude-opus-4-8", "claude-sonnet-4-6"],
        &[
            no_other_windows(),
            chat_part(&[]),
            greeting(),
            begin(&new_id()),
            answer("I go on."),
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let body = json!({"target_model_slug": "claude-sonnet-4-6", "continuation_prompt": "Go on",
        "permission_mode": "ask", "arbiter_mode": "off", "auto_finish": false});
    let path = format!("/threads/{chat}/handoff");
    let (status, reply) = app.call(Method::POST, &path, body).await;
    assert_eq!(status, 200, "{reply}");
    let args = chat_starts(&app.claude).pop().unwrap().join(" ");
    assert!(args.contains("--permission-mode default"), "{args}");
    assert!(args.contains("--model claude-sonnet-4-6"), "{args}");
}

/// Claude Code's own file of a session.
struct Transcript {
    path: std::path::PathBuf,
    cwd: std::path::PathBuf,
    session: String,
}

impl Transcript {
    fn of(app: &App, session: &str) -> Self {
        let folder = app.root.join("home/.claude/projects/demo");
        std::fs::create_dir_all(&folder).unwrap();
        Self {
            path: folder.join(format!("{session}.jsonl")),
            cwd: app.root.join("demo"),
            session: session.to_string(),
        }
    }

    /// Written `ago` milliseconds before now.
    fn write(&self, ago: i64, role: &str, text: &str) {
        let time = chrono::Utc::now() - chrono::Duration::milliseconds(ago);
        let line = json!({"type": role, "sessionId": self.session, "uuid": new_id(),
            "cwd": self.cwd, "timestamp": time.to_rfc3339(),
            "message": {"role": role, "content": text}});
        self.add(&line);
    }

    fn add(&self, line: &Value) {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        let mut file = options.create(true).append(true).open(&self.path).unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

async fn remote_total(app: &App) -> Value {
    app.get("/threads?origin=remote").await["remote_total"].clone()
}

#[tokio::test]
async fn sessions_opened_for_another_device_are_marked() {
    let (imported, listed) = (new_id(), new_id());
    let windows = json!([{"pid": 7, "kind": "interactive", "cwd": std::env::current_dir().unwrap(),
        "startedAt": 5, "sessionId": listed, "name": "On the phone", "status": "idle"}]);
    let tool = claude(&[says(&["agents"], &windows.to_string())]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let note = |session: &str| json!({"type": "bridge-session", "sessionId": session, "bridgeSessionId": "cse_secret"});

    // One that only Claude Code has, and one in which a chat of Mirk goes on.
    let file = Transcript::of(&app, &imported);
    file.write(9_000, "user", "Fix the shop");
    file.add(&note(&imported));
    let linked = new_id();
    let own = chat_with_session(&app, &linked).await;
    let theirs = Transcript::of(&app, &linked);
    theirs.write(60_000, "user", "[Sent from Mirk]\nThe word is pelican");
    theirs.add(&note(&linked));
    let copy = new_id();
    let file = Transcript::of(&app, &copy);
    file.write(9_000, "user", "Fix the door");
    file.add(&note(&imported));
    let chat_of = |id: &str| app.store.thread_of_agent_session(id).unwrap();
    scan(&app).await;
    let first = chat_of(&imported).unwrap();
    let plain = chat_of(&copy).unwrap();
    let thread = |id: &str| app.store.get_thread(id).unwrap().unwrap();
    assert!(thread(&first).remote && thread(&own).remote);
    assert!(!thread(&plain).remote);
    let time = thread(&first).updated_at;

    let answer = app
        .call(Method::POST, "/external-sessions/scan", json!({}))
        .await
        .1;
    assert_eq!(answer["remote_total"], 2);
    assert_eq!(answer["cloud_total"], 0);
    assert_eq!(answer["updated_count"], 0);
    assert_eq!(thread(&first).updated_at, time);
    let ids = |page: Value| -> Vec<String> {
        let threads = page["threads"].as_array().unwrap().iter();
        let mut ids: Vec<String> = threads
            .map(|t| t["thread_id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    let page = app.get("/threads?origin=remote").await;
    assert!(page["threads"][0]["remote"] == true && page["threads"][0]["origin"] == "local");
    assert!(!page.to_string().contains("cse_secret"));
    assert_eq!(ids(page), sorted(vec![first.clone(), own.clone()]));
    let page = app.get("/threads?origin=local").await;
    assert_eq!(ids(page), sorted(vec![first.clone(), own, plain]));

    // One that runs says it in Claude's record of its program, also before Mirk has a chat for it.
    let records = app.root.join("home/.claude/sessions");
    std::fs::create_dir_all(&records).unwrap();
    let record = json!({"pid": 7, "sessionId": listed, "bridgeSessionId": "session_secret"});
    std::fs::write(records.join("7.json"), record.to_string()).unwrap();
    std::fs::write(records.join("8.json"), "half").unwrap();
    let mut list = app.get("/agent-sessions").await;
    while list["sessions"] == json!([]) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        list = app.get("/agent-sessions").await;
    }
    let row = &list["sessions"][0];
    assert_eq!(
        (&row["remote"], &row["deleted"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(row["thread_id"], Value::Null);
    assert!(!list.to_string().contains("session_secret"));
    let open = json!({"kind": "claude", "id": listed});
    let (status, body) = app.call(Method::POST, "/agent-sessions/open", open).await;
    assert_eq!(status, 200, "{body}");
    let opened = body["thread_id"].as_str().unwrap();
    assert!(thread(opened).remote);
    assert_eq!(remote_total(&app).await, 3);

    let path = format!("/threads/{opened}");
    assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 200);
    let list = app.get("/agent-sessions").await;
    assert_eq!(list["sessions"][0]["deleted"], true);
    assert_eq!(list["sessions"][0]["remote"], true);
    assert_eq!(remote_total(&app).await, 2);
}

#[tokio::test]
async fn a_known_chat_is_marked_without_changing_its_time() {
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    let session = new_id();
    let file = Transcript::of(&app, &session);
    file.write(9_000, "user", "Fix the shop");
    scan(&app).await;
    let chat = app.chats().await.pop().unwrap();
    let before = app.store.get_thread(&chat).unwrap().unwrap();
    assert!(!before.remote);
    // The messages are the same as before, so only the mark is new.
    file.add(&json!({"type": "bridge-session", "sessionId": session, "bridgeSessionId": "cse_1"}));
    scan(&app).await;
    let after = app.store.get_thread(&chat).unwrap().unwrap();
    assert!(after.remote);
    assert_eq!(after.updated_at, before.updated_at);
}

#[tokio::test]
async fn an_unchanged_session_marks_the_chat_that_took_it_over() {
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    let session = new_id();
    let file = Transcript::of(&app, &session);
    file.write(9_000, "user", "Fix the shop");
    file.add(&json!({"type": "bridge-session", "sessionId": session, "bridgeSessionId": "cse_1"}));
    scan(&app).await;
    let chat = app.chat().await;
    // The imported chat goes, and its mark with it. The session sync does not follow a session in
    // which the chat does not go on, so only the scan can mark the other chat.
    app.store
        .link_agent_session(&chat, "claude", &session, None, true)
        .unwrap();
    assert_eq!(app.chats().await, std::slice::from_ref(&chat));
    let is_marked = || app.store.get_thread(&chat).unwrap().unwrap().remote;
    assert!(!is_marked());
    scan(&app).await;
    assert!(is_marked());
}

#[tokio::test]
async fn a_transcript_takes_the_place_of_the_prompt_history() {
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    let session = new_id();
    let file = Transcript::of(&app, &session);
    let now = chrono::Utc::now().timestamp_millis();
    let history: String = [(9_000, "First question"), (7_000, "Second question")]
        .iter()
        .map(|(ago, text)| {
            let prompt = json!({"display": text, "project": file.cwd, "sessionId": session,
                "timestamp": now - ago});
            format!("{prompt}\n")
        })
        .collect();
    std::fs::write(app.root.join("home/.claude/history.jsonl"), history).unwrap();
    scan(&app).await;
    let chat = app.chats().await.pop().unwrap();
    assert_eq!(texts(&app, &chat), ["First question", "Second question"]);

    file.write(9_000, "user", "First question");
    file.write(8_000, "assistant", "First answer");
    file.write(7_000, "user", "Second question");
    file.write(6_000, "assistant", "Second answer");
    let whole = [
        "First question",
        "First answer",
        "Second question",
        "Second answer",
    ];
    scan(&app).await;
    assert_eq!(texts(&app, &chat), whole);
    // Claude deletes old transcripts, but not its history.
    std::fs::remove_file(&file.path).unwrap();
    scan(&app).await;
    assert_eq!(texts(&app, &chat), whole);
    assert_eq!(app.chats().await, [chat]);
}

async fn scan(app: &App) {
    let scan = "/external-sessions/scan";
    let (status, body) = app.call(Method::POST, scan, json!({})).await;
    assert_eq!(status, 200, "{body}");
}

fn texts(app: &App, chat: &str) -> Vec<String> {
    let messages = app.store.list_messages(chat).unwrap();
    messages.into_iter().map(|m| m.content).collect()
}

/// Scans until the chat has so many messages: the end of a turn is noted shortly after its answer.
async fn scan_until(app: &App, chat: &str, count: usize) {
    let scanning = async {
        while texts(app, chat).len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            scan(app).await;
        }
    };
    let done = tokio::time::timeout(tools_app::LIMIT, scanning).await;
    done.unwrap_or_else(|_| panic!("still {:?}", texts(app, chat)));
}

#[tokio::test]
async fn what_is_written_in_a_terminal_appears_in_the_chat() {
    let id = new_id();
    let ask = json!({"command": "npm test"});
    let mut first = chat_part(&[]);
    first[0]["once"] = true.into();
    let tool = claude(&[
        no_other_windows(),
        first,
        greeting(),
        begin(&id),
        answer("From Mirk."),
        chat_part(&["--resume"]),
        greeting(),
        begin(&id),
        vec![
            may_i("a", "Bash", ask.clone()),
            answered("a", json!({"behavior": "allow", "updatedInput": ask})),
        ],
        answer("From Mirk again."),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    app.ask(&chat, "In Mirk").await;
    let file = Transcript::of(&app, &id);
    // Claude Code writes these two lines a little late.
    file.write(60_000, "user", "In Mirk");
    file.write(59_000, "assistant", "From Mirk.");
    scan(&app).await;
    assert_eq!(texts(&app, &chat).len(), 2);

    file.write(0, "user", "In the terminal");
    file.write(0, "assistant", "From the terminal.");
    scan_until(&app, &chat, 4).await;
    scan(&app).await;
    app.get(&format!("/threads/{chat}")).await;
    let expected = [
        "In Mirk",
        "From Mirk.",
        "In the terminal",
        "From the terminal.",
    ];
    assert_eq!(texts(&app, &chat), expected);
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    assert_eq!(thread.title, "In Mirk");

    // A turn that runs, and one more message in the terminal just before it.
    file.write(0, "user", "One more");
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Test it", "permission_mode": "ask"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let question = app.question().await;
    file.write(0, "user", "Test it");
    file.write(0, "assistant", "I ask first.");
    scan(&app).await;
    assert_eq!(texts(&app, &chat)[4..], ["One more", "Test it"]);
    let number = question["id"].as_str().unwrap();
    assert_eq!(app.decide(&chat, number, json!("allow")).await.0, 200);
    let reply = sending.await.unwrap().unwrap();
    assert_eq!(reply.status(), 200, "{}", app.what_happened());
    let sent = prompts(&app.claude);
    assert!(sent[1].ends_with("Test it"), "{sent:?}");
    assert!(!sent[1].contains("From the terminal."), "{sent:?}");
    file.write(0, "user", "Last one");
    scan_until(&app, &chat, 8).await;
    let end = ["One more", "Test it", "From Mirk again.", "Last one"];
    assert_eq!(texts(&app, &chat)[4..], end);
    assert_eq!(app.chats().await.len(), 1);

    // A deleted chat does not come back.
    let (status, _) = app
        .call(Method::DELETE, &format!("/threads/{chat}"), json!({}))
        .await;
    assert_eq!(status, 200);
    file.write(0, "user", "Too late");
    scan(&app).await;
    assert!(app.chats().await.is_empty());
}

#[tokio::test]
async fn a_stopped_turn_is_not_read_from_the_transcript() {
    let id = new_id();
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&id),
        vec![may_i("a", "Bash", json!({"command": "npm test"}))],
        interrupted(),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Begin", "permission_mode": "ask"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    app.question().await;
    let file = Transcript::of(&app, &id);
    file.write(0, "user", "Begin");
    // Said during the turn, and in the file only after it.
    let said = std::time::Instant::now();
    app.stop(&chat).await;
    file.write(
        said.elapsed().as_millis() as i64,
        "assistant",
        "I had begun.",
    );
    sending.await.unwrap().unwrap();
    scan(&app).await;
    assert_eq!(texts(&app, &chat), ["Begin", STOPPED]);
    // Written after Claude has ended the turn.
    let turn_is_noted = || {
        let session = app.store.linked_sessions().unwrap().pop().unwrap();
        app.store.covered(&session).unwrap().unwrap().turn.is_some()
    };
    until("the end of the turn", || !turn_is_noted()).await;
    file.write(0, "user", "In the terminal");
    scan_until(&app, &chat, 3).await;
    assert_eq!(texts(&app, &chat), ["Begin", STOPPED, "In the terminal"]);
}

#[tokio::test]
async fn sessions_from_before_are_followed_from_now_on() {
    let app = App::start(claude(&[]), codex(&[]), CLAUDE).await;
    // Linked by an older version, which noted nothing.
    let old = new_id();
    let chat = chat_with_session(&app, &old).await;
    let file = Transcript::of(&app, &old);
    file.write(60_000, "user", "The word is pelican");
    file.write(59_000, "assistant", "Noted.");
    file.write(9_000, "user", "Nobody knows whether the chat has this");
    scan(&app).await;
    assert_eq!(texts(&app, &chat).len(), 2);
    file.write(-5, "user", "New");
    scan_until(&app, &chat, 3).await;

    // Mirk ended in the middle of a turn.
    let broken = new_id();
    let chat = chat_with_session(&app, &broken).await;
    let session = app.store.linked_sessions().unwrap();
    let session = session.into_iter().find(|s| s.id == broken).unwrap();
    let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    app.store
        .change_covered(&session, |covered| {
            covered.until = Some(hour_ago);
            covered.turn = Some(mirk_store::OwnTurn {
                mirk: "an earlier one".into(),
                number: 0,
                since: hour_ago,
            });
        })
        .unwrap();
    let mut row = app.store.list_messages(&chat).unwrap().remove(0);
    row.message_id = "user-task-9".into();
    row.content = "Which word?".into();
    app.store.append_message(&row).unwrap();
    let file = Transcript::of(&app, &broken);
    file.write(50_000, "user", "Context\n\n[New request]: Which word?");
    file.write(40_000, "assistant", "It is");
    file.write(30_000, "user", "In the terminal");
    scan_until(&app, &chat, 4).await;
    let expected = [
        "The word is pelican",
        "Noted.",
        "Which word?",
        "In the terminal",
    ];
    assert_eq!(texts(&app, &chat), expected);
}

#[tokio::test]
async fn a_session_of_a_deleted_chat_opens_with_its_messages() {
    let session = new_id();
    let root = std::env::current_dir().unwrap();
    let windows = json!([{"pid": 7, "kind": "interactive", "cwd": root, "startedAt": 5,
        "sessionId": session, "name": "Fix the shop", "status": "idle"}]);
    let tool = claude(&[says(&["agents"], &windows.to_string())]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let file = Transcript::of(&app, &session);
    let wrapped = "Below are the previous conversation turns in this project. Go on:\n\n\
        [User]: Hi\n\n[New request]: Fix the shop";
    file.write(9_000, "user", wrapped);
    file.write(8_000, "assistant", "Fixed.");
    scan(&app).await;
    let first = app.chats().await.pop().unwrap();
    let (status, _) = app
        .call(Method::DELETE, &format!("/threads/{first}"), json!({}))
        .await;
    assert_eq!(status, 200);
    scan(&app).await;
    assert!(app.chats().await.is_empty());

    let mut list = app.get("/agent-sessions").await;
    while list["sessions"] == json!([]) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        list = app.get("/agent-sessions").await;
    }
    let open = json!({"kind": "claude", "id": session});
    let (status, body) = app.call(Method::POST, "/agent-sessions/open", open).await;
    assert_eq!(status, 200, "{body}");
    let chat = body["thread_id"].as_str().unwrap().to_owned();
    assert_eq!(texts(&app, &chat), ["Fix the shop", "Fixed."]);
    file.write(0, "user", "And the door");
    scan_until(&app, &chat, 3).await;
    assert_eq!(app.chats().await, [chat]);
}

// ---------------------------------------------------------------------------------------------
// Codex

#[tokio::test]
async fn codex_works_in_its_own_thread() {
    let reply = |result: Value| json!({"send": {"id": "$last/id", "result": result}});
    let note = |method: &str, params: Value| json!({"send": {"method": method, "params": params}});
    let session = new_id();
    let thread = json!({"id": session, "status": {"type": "idle"}});
    let turn = |status: &str| json!({"id": "u1", "status": status, "items": [], "error": null});
    let said = json!({"id": "m1", "type": "agentMessage", "text": "Hello from Codex."});
    let part = vec![
        json!({"args": ["app-server"]}),
        json!({"expect": {"method": "initialize"}}),
        reply(json!({"userAgent": "mirk/0.179.0"})),
        json!({"expect": {"method": "initialized"}}),
        json!({"expect": {"method": "account/read"}}),
        reply(
            json!({"account": {"type": "chatgpt", "email": "a@example.com",
            "planType": "plus"}, "requiresOpenaiAuth": true}),
        ),
        json!({"expect": {"method": "thread/start"}}),
        reply(json!({"thread": thread, "sandbox": {"type": "workspaceWrite"}})),
        json!({"expect": {"method": "turn/start"}}),
        reply(json!({"turn": turn("inProgress")})),
        note(
            "item/completed",
            json!({"threadId": session, "turnId": "u1", "item": said}),
        ),
        note(
            "turn/completed",
            json!({"threadId": session, "turn": turn("completed")}),
        ),
        json!({"expect": {"method": "thread/unsubscribe"}}),
        reply(json!({"status": "unsubscribed"})),
    ];
    let app = App::start(claude(&[]), codex(&[part]), &[ProviderId::OpenAiCodex]).await;
    let chat = app.chat().await;
    assert_eq!(app.ask(&chat, "Say hello").await, "Hello from Codex.");
    let linked = app.store.agent_session_of(&chat, "codex").unwrap();
    assert_eq!(linked, Some(session));
}

// ---------------------------------------------------------------------------------------------
// What is noted about an answer

/// The task of the message with this text.
fn task_of(app: &App, chat: &str, prompt: &str) -> String {
    let messages = app.store.list_messages(chat).unwrap();
    let sent = messages.iter().find(|m| m.content == prompt).unwrap();
    sent.message_id.strip_prefix("user-").unwrap().to_owned()
}

async fn work(app: &App) -> Value {
    app.get("/tokens?days=7").await["work"].clone()
}

#[tokio::test]
async fn the_report_tells_how_long_answers_take() {
    let id = new_id();
    let mut parts = vec![no_other_windows(), chat_part(&[]), greeting()];
    for _ in 0..5 {
        let trouble = json!({"send": {"type": "system", "subtype": "api_retry", "attempt": 1,
            "max_retries": 10, "session_id": id}});
        // Only the text is a sign of the model.
        let slowly = vec![
            trouble,
            json!({"wait_ms": 300}),
            said("Let me look."),
            json!({"wait_ms": 300}),
        ];
        parts.extend([begin(&id), slowly, answer("Done.")]);
    }
    let app = App::start(claude(&parts), codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    for i in 0..5 {
        assert!(work(&app).await["models"].as_array().unwrap().is_empty());
        app.ask(&chat, &format!("Say number {i}")).await;
    }
    let work = work(&app).await;
    let model = &work["models"][0];
    let time = |name: &str| model[name].as_u64().unwrap();
    assert!(time("first_ms") >= 300, "{work}");
    assert!(time("done_ms") >= time("first_ms") + 300, "{work}");
    assert_eq!(model["answers"], 5);
    assert_eq!((&work["chosen"], &work["changed"]), (&json!(4), &json!(0)));
    assert_eq!(work["judge"]["answers"], 0);
}

#[tokio::test]
async fn the_time_of_the_person_is_not_that_of_the_model() {
    let id = new_id();
    let command = json!({"command": "git push"});
    let mut parts = vec![chat_part(&[]), greeting()];
    for _ in 0..5 {
        let asks = vec![
            may_i("a", "Bash", command.clone()),
            answered("a", json!({"behavior": "allow"})),
        ];
        parts.extend([begin(&id), asks, answer("Pushed.")]);
    }
    let mut app = App::start(claude(&parts), codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    for i in 0..5 {
        let prompt = format!("git push the branch {i}");
        let body = json!({"prompt": prompt, "permission_mode": "ask"});
        let sending = tokio::spawn(app.http.post(&path).json(&body).send());
        let question = app.question().await;
        let number = question["id"].as_str().unwrap();
        assert_eq!(app.decide(&chat, number, json!("allow")).await.0, 200);
        assert_eq!(sending.await.unwrap().unwrap().status(), 200);
    }
    let model = work(&app).await["models"][0].clone();
    assert_eq!(model["answers"], 5);
    assert!(model["first_ms"].is_u64(), "{model}");
    assert!(model["done_ms"].is_null(), "{model}");
}

#[tokio::test]
async fn the_model_that_took_over_is_the_one_that_is_noted() {
    let failing = vec![fails("API Error: broken"), json!({"exit": 1})];
    let tool = claude_with(
        &TWO_MODELS,
        &[
            [
                only_once(chat_part(&[])),
                greeting(),
                begin(&new_id()),
                failing,
            ]
            .concat(),
            chat_part(&[]),
            greeting(),
            begin(&new_id()),
            answer("I took over."),
        ],
    );
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    app.ask(&chat, "Add one line").await;
    let answered = app.store.list_messages(&chat).unwrap().pop().unwrap();
    let task = task_of(&app, &chat, "Add one line");
    let noted = app.store.note_still_wrong(&task).unwrap().unwrap();
    assert_eq!(Some(noted.model), answered.model_slug);
    assert_eq!((noted.steps, noted.ended.as_str()), (1, "completed"));
}

#[tokio::test]
async fn an_answer_that_was_stopped_is_not_noted() {
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&new_id()),
        vec![said("I begin."), json!({"note": "works"})],
        interrupted(),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Say one"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    until("the work", || app.claude.notes().contains(&"works".into())).await;
    app.stop(&chat).await;
    sending.await.unwrap().unwrap();
    let task = task_of(&app, &chat, "Say one");
    assert_eq!(app.store.note_still_wrong(&task).unwrap(), None);
}

#[tokio::test]
async fn a_message_that_waits_for_approval_is_noted_when_it_ran() {
    let tool = claude(&[
        no_other_windows(),
        chat_part(&[]),
        greeting(),
        begin(&new_id()),
        answer("Pushed."),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    let prompt = "git push the branch";
    let (status, body) = app.send(&chat, json!({ "prompt": prompt })).await;
    assert_eq!(body["status"], "waiting_approval", "{status} {body}");
    let task = task_of(&app, &chat, prompt);
    assert_eq!(app.store.note_still_wrong(&task).unwrap(), None);

    let session = app.store.get_thread(&chat).unwrap().unwrap().session_id;
    let nonce = app.get(&format!("/sessions/{session}")).await["approval_nonce"].clone();
    let approve = json!({"type": "approve_action", "approver": "me", "origin": "desktop_studio",
        "nonce": nonce});
    let events = format!("/sessions/{session}/events");
    let (status, body) = app.call(Method::POST, &events, approve).await;
    assert_eq!(status, 200, "{body}");
    until("the answer", || {
        texts(&app, &chat).contains(&"Pushed.".to_string())
    })
    .await;
    // The note is written right after the answer.
    let mut noted = None;
    until("the note", || {
        noted = app.store.note_still_wrong(&task).unwrap();
        noted.is_some()
    })
    .await;
    assert_eq!(noted.unwrap().ended, "completed");
}
