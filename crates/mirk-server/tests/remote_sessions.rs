//! The Claude sessions that run elsewhere, and the chats that show them, over HTTP. One scripted
//! `claude` answers all requests for lists and messages, in the order of the script; each message
//! starts another one.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use fake_agent::FakeAgent;
use mirk_bridge::ProviderId;
use mirk_core::protocol::ServerWsEvent;
use mirk_store::{ImportedMessageInput, MirkStore, NewRemoteChat};
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude, codex, new_id, says, until, App};

const CLAUDE: &[ProviderId] = &[ProviderId::ClaudeCode];

// ---------------------------------------------------------------------------------------------
// What Claude Code says

/// The program that is asked for lists and messages.
fn helper(steps: &[Vec<Value>]) -> Vec<Value> {
    let mut part = vec![
        json!({"args": ["--no-session-persistence"]}),
        json!({"expect": {"request": {"subtype": "initialize"}}}),
        answer(json!({"account": {"email": "a@example.com"}})),
    ];
    part.extend(steps.concat());
    part
}

fn answer(response: Value) -> Value {
    json!({"send": {"type": "control_response", "response": {
        "subtype": "success", "request_id": "$last/request_id", "response": response}}})
}

fn listed(sessions: &[Value]) -> Vec<Value> {
    vec![
        json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}}),
        answer(json!({"status": "ok", "truncated": false, "sessions": sessions})),
    ]
}

fn list_fails(status: &str) -> Vec<Value> {
    vec![
        json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}}),
        answer(json!({ "status": status })),
    ]
}

fn read(id: &str, entries: &[Value]) -> Vec<Value> {
    let request = json!({"subtype": "get_cloud_session_transcript",
        "session_id": format!("session_{id}")});
    vec![
        json!({"expect": {"request": request}}),
        answer(json!({"status": "ok", "entries": entries})),
    ]
}

fn session(id: &str, title: &str, minute: u32, more: Value) -> Value {
    let mut row = json!({
        "id": format!("session_{id}"), "title": title, "status": "idle", "worker_status": "idle",
        "environment_kind": "anthropic_cloud", "connection_status": "disconnected",
        "last_event_at": format!("2026-12-23T10:{minute:02}:00Z"),
    });
    for (name, value) in more.as_object().unwrap() {
        row[name] = value.clone();
    }
    row
}

fn said(role: &str, id: &str, minute: u32, text: &str) -> Value {
    json!({
        "type": role, "uuid": id, "isSidechain": false, "sessionId": "s",
        "timestamp": format!("2026-12-23T10:{minute:02}:00Z"),
        "message": {"id": id, "role": role, "content": [{"type": "text", "text": text}]},
    })
}

/// One message is handed over.
fn takes(id: &str) -> Vec<Value> {
    let done = json!({"ok": true, "session_id": format!("session_{id}"), "url": "x"});
    vec![
        json!({"args": ["--cloud", format!("session_{id}")]}),
        json!({"read_text": true}),
        json!({"raw": done.to_string()}),
        json!({"exit": 0}),
    ]
}

fn refuses(id: &str, error: &str) -> Vec<Value> {
    let done = json!({"ok": false, "session_id": format!("session_{id}"), "error": error});
    vec![
        json!({"args": ["--cloud", format!("session_{id}")]}),
        json!({"read_text": true}),
        json!({"raw": done.to_string()}),
        json!({"exit": 1}),
    ]
}

// ---------------------------------------------------------------------------------------------
// What a page does

/// What the list says about Claude once it is there.
async fn sessions(app: &mut App, refresh: bool) -> Value {
    while app.events.try_recv().is_ok() {}
    let path = if refresh {
        "/remote/sessions?refresh=1"
    } else {
        "/remote/sessions"
    };
    let before = app.get(path).await["tools"][0].clone();
    if !refresh && before["state"] != "loading" {
        return before;
    }
    list_changed(app).await;
    app.get("/remote/sessions").await["tools"][0].clone()
}

async fn list_changed(app: &mut App) {
    let news = tokio::time::timeout(tools_app::LIMIT, async {
        while !matches!(
            app.events.recv().await,
            Ok(ServerWsEvent::RemoteSessionsChanged)
        ) {}
    });
    let news = news.await;
    news.unwrap_or_else(|_| panic!("no event: {}", app.what_happened()));
}

fn row<'a>(tool: &'a Value, id: &str) -> &'a Value {
    let rows = tool["sessions"].as_array().unwrap();
    let row = rows.iter().find(|row| row["id"] == id);
    row.unwrap_or_else(|| panic!("no {id} in {tool}"))
}

async fn open(app: &App, id: &str) -> (u16, Value) {
    let path = "/remote/claude/open";
    app.call(Method::POST, path, json!({ "id": id })).await
}

async fn opened(app: &App, id: &str) -> String {
    let (status, body) = open(app, id).await;
    assert_eq!(status, 200, "{body}\n{}", app.what_happened());
    body["thread_id"].as_str().unwrap().to_owned()
}

async fn refresh(app: &App, chat: &str) -> (u16, Value) {
    let path = format!("/remote/claude/threads/{chat}/refresh");
    app.call(Method::POST, &path, json!({})).await
}

async fn texts(app: &App, chat: &str) -> Vec<String> {
    let messages = app.messages(chat).await;
    messages.into_iter().map(|(_, text)| text).collect()
}

fn sent(tool: &FakeAgent) -> Vec<String> {
    tool.texts()
}

// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_list_names_place_state_and_chat() {
    let own = "aaaaaaaa-0000-4000-8000-000000000001";
    let running = "aaaaaaaa-0000-4000-8000-000000000002";
    let bridge = |more: Value| {
        let mut row = json!({"environment_kind": "bridge"});
        for (name, value) in more.as_object().unwrap() {
            row[name] = value.clone();
        }
        row
    };
    let rows = [
        session("Old", "Mine", 9, bridge(json!({"status": "archived"}))),
        session(
            "Now",
            "Mine",
            8,
            bridge(json!({"connection_status": "connected", "worker_status": "running"})),
        ),
        session(
            "Run",
            "Runs here",
            7,
            bridge(json!({"connection_status": "connected"})),
        ),
        session("Far", "Elsewhere", 6, bridge(json!({}))),
        session(
            "Cloud",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            5,
            json!({"worker_status": "requires_action", "branch": "main",
                "repository": {"owner": "me", "name": "app"},
                "summary": {"needs_action": "Allow the push?"}}),
        ),
        session("Cloud", "Twice", 5, json!({})),
    ];
    let tool = claude(&[helper(&[listed(&rows)])]);
    let mut app = App::start(
        tool,
        codex(&[]),
        &[CLAUDE, &[ProviderId::OpenAiCodex]].concat(),
    )
    .await;

    // Two sessions of this computer. One has a chat, and was opened to other devices twice.
    let folder = app.root.join("home/.claude");
    std::fs::create_dir_all(folder.join("projects/demo")).unwrap();
    std::fs::create_dir_all(folder.join("sessions")).unwrap();
    let note = |bridge: &str| json!({"type": "bridge-session", "sessionId": own, "bridgeSessionId": bridge});
    let line = |text: &str| {
        json!({"type": "user", "uuid": new_id(), "timestamp": "2026-12-23T10:00:00Z",
            "cwd": app.root.join("demo"), "message": {"role": "user", "content": text}})
    };
    let transcript = |id: &str, lines: &[Value]| {
        let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(folder.join(format!("projects/demo/{id}.jsonl")), lines).unwrap();
    };
    transcript(
        own,
        &[line("Look at this"), note("cse_Old"), note("cse_Now")],
    );
    let scan = json!({"source": "claude_code"});
    let (status, body) = app
        .call(Method::POST, "/external-sessions/scan", scan)
        .await;
    assert_eq!(status, 200, "{body}");
    let chat = app.store.thread_of_agent_session(own).unwrap().unwrap();
    transcript(running, &[line("Another one")]);
    let record = json!({"sessionId": running, "bridgeSessionId": "cse_Run", "pid": 1});
    std::fs::write(folder.join("sessions/1.json"), record.to_string()).unwrap();

    let all = app.get("/remote/sessions").await;
    let first = &all["tools"][0];
    assert_eq!(
        (&first["kind"], &first["state"]),
        (&json!("claude"), &json!("loading"))
    );
    assert_eq!(all["tools"][1]["state"], "ok", "{all}");
    let message = all["tools"][1]["message"].as_str().unwrap();
    assert!(message.starts_with("No Codex cloud chats"), "{message}");
    assert_eq!(all["tools"][2]["state"], "setup");

    list_changed(&mut app).await;
    let tool = sessions(&mut app, false).await;
    assert_eq!(tool["state"], "ok", "{tool}\n{}", app.what_happened());
    assert_eq!(tool["message"], Value::Null);
    assert!(tool["checked_at"].is_string());
    let ids: Vec<_> = tool["sessions"].as_array().unwrap().iter().collect();
    let ids: Vec<_> = ids.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["Now", "Run", "Far", "Cloud"], "one row for one chat");
    let now = row(&tool, "Now");
    assert_eq!(now["place"], "this_computer");
    assert_eq!(now["thread_id"], chat);
    assert_eq!(
        (&now["state"], &now["online"]),
        (&json!("working"), &json!(true))
    );
    let run = row(&tool, "Run");
    assert_eq!(run["place"], "this_computer");
    assert_eq!(
        (&run["thread_id"], &run["readable"]),
        (&Value::Null, &json!(false))
    );
    let far = row(&tool, "Far");
    assert_eq!(
        (&far["place"], &far["online"]),
        (&json!("computer"), &json!(false))
    );
    let cloud = row(&tool, "Cloud");
    assert!(!cloud["title"].as_str().unwrap().contains("abcdefghij"));
    let more = json!({"place": "cloud", "state": "needs_you", "online": true, "readable": true,
        "repository": "me/app", "branch": "main", "detail": "Allow the push?", "thread_id": null,
        "url": "https://claude.ai/code/session_Cloud"});
    for (name, value) in more.as_object().unwrap() {
        assert_eq!(cloud[name], *value, "{name}");
    }

    // A session of this computer opens as the chat that it is, not as a copy.
    let run_chat = opened(&app, "Run").await;
    let thread = app.store.get_thread(&run_chat).unwrap().unwrap();
    assert_eq!(thread.source_agent, "claude_code");
    assert_eq!(opened(&app, "session_Run").await, run_chat);
    assert_eq!(opened(&app, "Now").await, chat);
    let tool = sessions(&mut app, false).await;
    assert_eq!(row(&tool, "Run")["thread_id"], run_chat);

    // One on another computer has no messages to show.
    let far_chat = opened(&app, "Far").await;
    assert!(app.messages(&far_chat).await.is_empty());
    let thread = app.store.get_thread(&far_chat).unwrap().unwrap();
    assert_eq!((&*thread.title, &*thread.folder), ("Elsewhere", "Claude"));
    let (status, news) = refresh(&app, &far_chat).await;
    assert_eq!((status, news), (200, json!({"added": 0, "state": "idle"})));

    // Without its chat it is still a session of this computer, also when it does not run.
    let path = format!("/threads/{chat}");
    assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 200);
    let tool = sessions(&mut app, false).await;
    let ids = tool["sessions"].as_array().unwrap().iter();
    let ids: Vec<_> = ids.map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["Now", "Run", "Far", "Cloud"], "still one row");
    let now = row(&tool, "Now");
    assert_eq!(
        (&now["place"], &now["thread_id"], &now["readable"]),
        (&json!("this_computer"), &Value::Null, &json!(false))
    );
    let again = opened(&app, "Now").await;
    let thread = app.store.get_thread(&again).unwrap().unwrap();
    assert_eq!(thread.source_agent, "claude_code");
    assert_eq!(texts(&app, &again).await, ["Look at this"]);

    assert_eq!(open(&app, "../x").await.0, 400);
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_session_in_the_cloud_is_one_chat_that_follows_it() {
    let repository = json!({"repository": {"owner": "me", "name": "webapp"}});
    let list = |title: &str| listed(&[session("A", title, 5, repository.clone())]);
    let mut entries = vec![
        said("user", "u1", 1, "Fix it"),
        said("assistant", "a1", 2, "I"),
    ];
    let mut steps = vec![list("Fix"), read("A", &entries)];
    entries[1] = said("assistant", "a1", 2, "I have fixed it.");
    entries.push(said("user", "u2", 3, "From the phone"));
    // The second look needs no messages: nothing in the list has changed.
    steps.extend([list("Fix the test"), read("A", &entries)]);
    // Renamed again after the person has chosen a name in Mirk, then deleted and opened again.
    steps.extend([
        list("Something else"),
        read("A", &entries),
        list_fails("failed"),
    ]);
    let mut app = App::start(claude(&[helper(&steps)]), codex(&[]), CLAUDE).await;
    app.store.upsert_project_folder("WebApp", None).unwrap();

    // Two clicks at once, before the page has seen a list.
    let (one, two) = tokio::join!(opened(&app, "A"), opened(&app, "A"));
    assert_eq!(one, two);
    let chat = one;
    assert_eq!(app.chats().await.len(), 1);
    assert_eq!(texts(&app, &chat).await, ["Fix it", "I"]);
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    assert_eq!((&*thread.title, &*thread.folder), ("Fix", "WebApp"));
    assert_eq!(thread.source_agent, "claude_remote");

    let tool = sessions(&mut app, true).await;
    assert_eq!(row(&tool, "A")["thread_id"], chat);
    assert_eq!(row(&tool, "A")["title"], "Fix the test");
    let (status, news) = refresh(&app, &chat).await;
    assert_eq!((status, news), (200, json!({"added": 2, "state": "idle"})));
    let now = ["Fix it", "I have fixed it.", "From the phone"];
    assert_eq!(texts(&app, &chat).await, now);
    assert_eq!(refresh(&app, &chat).await.1["added"], 0);
    let found = app.get("/threads?origin=remote&q=the%20test").await;
    assert_eq!(found["threads"].as_array().unwrap().len(), 1, "{found}");

    app.store.update_thread_title(&chat, "Mine").unwrap();
    let tool = sessions(&mut app, true).await;
    assert_eq!(row(&tool, "A")["title"], "Mine");
    let path = format!("/threads/{chat}");
    assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 200);
    assert_eq!(refresh(&app, &chat).await.0, 404);
    let tool = sessions(&mut app, false).await;
    assert_eq!(
        row(&tool, "A")["thread_id"],
        Value::Null,
        "it does not come back"
    );
    assert_eq!(row(&tool, "A")["title"], "Something else");
    let again = opened(&app, "A").await;
    assert_ne!(again, chat);
    assert_eq!(texts(&app, &again).await, now);

    // The last list stays when there is no new one.
    let tool = sessions(&mut app, true).await;
    assert_eq!(tool["state"], "error");
    assert!(tool["message"].is_string());
    assert_eq!(row(&tool, "A")["thread_id"], again);

    let local = app.chat().await;
    assert_eq!(refresh(&app, &local).await.0, 409);
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_message_goes_to_the_session_and_its_answer_comes_back() {
    let is = |word: &str| listed(&[session("A", "Fix", 5, json!({ "worker_status": word }))]);
    let begin = [
        said("user", "u1", 1, "Fix it"),
        said("assistant", "a1", 2, "Fixed."),
    ];
    // Another device was faster.
    let phone = [
        said("user", "u2", 3, "Thanks"),
        said("assistant", "a2", 4, "Welcome."),
    ];
    let before = [&begin[..], &phone].concat();
    let ours = said("user", "u3", 5, "Now  the docs");
    let first = said("assistant", "a3", 6, "I look.");
    let last = said("assistant", "a4", 7, "The docs are done.");
    let working = [&before[..], &[ours.clone(), first.clone()]].concat();
    let done = [&working[..], &[last]].concat();
    let tool = claude(&[
        helper(&[
            is("idle"),
            read("A", &begin),
            read("A", &before),
            is("running"),
            read("A", &working),
            is("idle"),
            read("A", &done),
            read("A", &done),
        ]),
        takes("A"),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = opened(&app, "A").await;
    assert_eq!(app.ask(&chat, "Now the docs").await, "The docs are done.");
    assert_eq!(sent(&app.claude), ["Now the docs"]);
    assert!(app.drafts().contains(&"I look.".to_string()));
    let expected = [
        "Fix it",
        "Fixed.",
        "Thanks",
        "Welcome.",
        "Now the docs",
        "I look.",
        "The docs are done.",
    ];
    assert_eq!(texts(&app, &chat).await, expected);
    assert_eq!(refresh(&app, &chat).await.1["added"], 0, "nothing doubles");
    assert_eq!(texts(&app, &chat).await, expected);
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    assert_eq!(thread.title, "Fix");
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());
    let (status, body) = app.send(&chat, json!({"prompt": "/compact"})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_message_to_another_computer_or_a_refusing_session_says_so() {
    let far = json!({"environment_kind": "bridge", "connection_status": "connected"});
    let list = [
        session("Far", "Far", 5, far),
        session("A", "Fix", 4, json!({})),
    ];
    let tool = claude(&[
        helper(&[
            listed(&list),
            read("A", &[]),
            read("A", &[]),
            // After the message to the other computer.
            listed(&list),
        ]),
        takes("Far"),
        refuses("A", "Session is archived"),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let cloud = opened(&app, "A").await;
    let (status, body) = app.send(&cloud, json!({"prompt": "Go on"})).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"], "Session is archived");
    let last = app.messages(&cloud).await.pop().unwrap();
    assert_eq!(last.1, "Session is archived");
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());

    let chat = opened(&app, "Far").await;
    let note = app.ask(&chat, "Hello there").await;
    assert!(note.starts_with("Sent. That session"), "{note}");
    assert_eq!(texts(&app, &chat).await, ["Hello there", &note]);
    assert_eq!(sent(&app.claude), ["Go on", "Hello there"]);
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    assert_eq!(thread.title, "Far", "the message does not become the title");
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_stop_ends_only_the_wait() {
    let ours = said("user", "u1", 1, "Work long");
    let done = [ours.clone(), said("assistant", "a1", 2, "At last.")];
    let mut takes_long = vec![json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}})];
    takes_long.push(json!({"note": "waits"}));
    let running = json!({"worker_status": "running"});
    takes_long.push(answer(json!({"status": "ok", "truncated": false,
        "sessions": [session("A", "Fix", 5, running)]})));
    let tool = claude(&[
        helper(&[
            listed(&[session("A", "Fix", 5, json!({}))]),
            read("A", &[]),
            read("A", &[]),
            takes_long,
            read("A", &[ours]),
            // Whatever the stopped wait has not asked for is asked by the page.
            read("A", &done),
        ]),
        takes("A"),
    ]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = opened(&app, "A").await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Work long"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let is_read = || {
        let asked = app.claude.received();
        let reads = asked
            .iter()
            .filter(|line| line["request"]["subtype"] == "get_cloud_session_transcript");
        reads.count() == 3
    };
    until("the first look for an answer", is_read).await;
    // A page that asks meanwhile gets no half of it.
    assert_eq!(
        refresh(&app, &chat).await.1,
        json!({"added": 0, "state": "working"})
    );
    app.stop(&chat).await;
    sending.await.unwrap().unwrap();
    let now = texts(&app, &chat).await;
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now[1].starts_with("You stopped waiting."), "{now:?}");
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());

    assert_eq!(refresh(&app, &chat).await.1["added"], 1);
    let now = texts(&app, &chat).await;
    assert_eq!(now.len(), 3, "the own message is there once: {now:?}");
    assert!(now.contains(&"At last.".to_string()));
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn closing_mirk_does_not_wait_for_an_answer() {
    let running = session("A", "Fix", 5, json!({"worker_status": "running"}));
    let tool = claude(&[
        helper(&[
            listed(&[running]),
            read("A", &[]),
            read("A", &[]),
            // Nothing more is answered.
            vec![json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}})],
        ]),
        takes("A"),
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = opened(&app, "A").await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Work long"});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let is_asked = || app.claude.received().len() == 5;
    until("the first look at the state", is_asked).await;
    app.close().await;
    sending.await.unwrap().unwrap();
    let last = app.store.list_messages(&chat).unwrap().pop().unwrap();
    assert!(last.content.starts_with("Mirk was closed"), "{last:?}");
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());
}

/// A chat with one message that was sent before Mirk was closed.
fn waiting_chat(store: &MirkStore) {
    let reference = json!({"session_id": "A", "title": "Fix", "sent": ["user-t1"]}).to_string();
    let new = NewRemoteChat {
        thread_id: "th-1",
        session_id: "A",
        folder: "Claude",
        title: "Fix",
        reference: &reference,
        url: "https://claude.ai/code/session_A",
    };
    store.open_remote_chat(&new).unwrap();
    let old = ImportedMessageInput {
        message_id: "m-1".into(),
        key: "cc:a0".into(),
        role: "assistant".into(),
        content: "Earlier".into(),
        model_name: None,
        created_at: Some("2026-12-23T09:00:00Z".into()),
    };
    store.merge_remote_messages("th-1", "r", &[old]).unwrap();
    let ours = json!({"message_id": "user-t1", "thread_id": "th-1", "seq": 0, "role": "user",
        "content": "Go on", "needs_approval": false, "created_at": "2026-12-23T10:00:00Z"});
    let ours = serde_json::from_value(ours).unwrap();
    store.append_message(&ours).unwrap();
    let mut record = store.get_cloud_thread("th-1").unwrap().unwrap();
    record.run_id = Some("t1".into());
    record.task_id = Some("t1".into());
    store.save_cloud_thread(&record).unwrap();
}

#[tokio::test]
async fn an_answer_that_came_while_mirk_was_closed_is_read_later() {
    let store = MirkStore::open_in_memory().unwrap();
    waiting_chat(&store);
    let done = [
        said("assistant", "a0", 0, "Earlier"),
        said("user", "u1", 1, "Go on"),
        said("assistant", "a1", 2, "Gone on."),
    ];
    let tool = claude(&[helper(&[
        read("A", &done),
        listed(&[session("A", "Fix", 5, json!({}))]),
    ])]);
    let app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    assert!(app.store.awaited_cloud_threads().unwrap().is_empty());
    let (status, news) = refresh(&app, "th-1").await;
    assert_eq!(
        (status, &news["added"]),
        (200, &json!(1)),
        "{}",
        app.what_happened()
    );
    assert_eq!(texts(&app, "th-1").await, ["Earlier", "Go on", "Gone on."]);
    let asked_for_the_list = || app.claude.received().len() == 3;
    until("the state is asked for", asked_for_the_list).await;
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_provider_that_is_switched_off_or_signed_out_needs_a_setup() {
    let store = MirkStore::open_in_memory().unwrap();
    waiting_chat(&store);
    let app = App::start_with(store, claude(&[]), codex(&[]), &[]).await;
    let all = app.get("/remote/sessions").await;
    for (n, name) in ["Claude Code", "Codex"].iter().enumerate() {
        let tool = &all["tools"][n];
        assert_eq!(tool["state"], "setup", "{tool}");
        assert_eq!(tool["message"], format!("{name} is switched off in Mirk."));
        assert_eq!(tool["sessions"], json!([]));
    }
    // The chat stays readable.
    assert_eq!(app.messages("th-1").await.len(), 2);
    assert_eq!(opened(&app, "A").await, "th-1");
    assert_eq!(open(&app, "B").await.0, 503);
    assert_eq!(refresh(&app, "th-1").await.0, 503);
    let (status, body) = app.send("th-1", json!({"prompt": "Hello"})).await;
    assert_eq!(status, 503, "{body}");
    assert!(!app
        .claude
        .starts()
        .iter()
        .any(|s| s.args.contains(&"--cloud".into())));
    drop(app);

    let tool = claude(&[helper(&[list_fails("signed_out")])]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let tool = sessions(&mut app, false).await;
    assert_eq!(tool["state"], "setup", "{tool}");
    assert!(tool["message"].as_str().unwrap().starts_with("Sign in"));
}

#[tokio::test]
async fn a_model_of_this_computer_can_take_over() {
    let own = new_id();
    let local = vec![
        json!({"args": ["--permission-prompt-tool"]}),
        json!({"expect": {"type": "control_request"}}),
        answer(json!({"account": {"tokenSource": "claude.ai"}})),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": own}}),
        json!({"send": {"type": "result", "subtype": "success", "is_error": false,
            "result": "I take over.", "terminal_reason": "completed", "num_turns": 1,
            "user_message_uuids": ["$message/uuid"], "usage": {}}}),
    ];
    let begin = [
        said("user", "u1", 1, "Fix it"),
        said("assistant", "a1", 2, "Half done."),
    ];
    let more = [&begin[..], &[said("assistant", "a2", 3, "Done.")]].concat();
    let list = |minute: u32| listed(&[session("A", "Fix", minute, json!({}))]);
    let tool = claude(&[
        helper(&[list(5), read("A", &begin), list(6), read("A", &more)]),
        says(&["agents"], "[]"),
        local,
    ]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = opened(&app, "A").await;
    let dir = json!({"working_dir": app.root.join("demo")});
    let path = format!("/threads/{chat}");
    assert_eq!(app.call(Method::PATCH, &path, dir).await.0, 204);
    let hand_over = json!({"continuation_prompt": "Say what is left"});
    let path = format!("/threads/{chat}/handoff");
    let (status, body) = app.call(Method::POST, &path, hand_over).await;
    assert_eq!(status, 200, "{body}\n{}", app.what_happened());
    let now = texts(&app, &chat).await;
    assert_eq!(now.last().unwrap(), "I take over.");
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    assert_eq!((&*thread.title, &*thread.origin), ("Fix", "cloud"));
    assert!(sent(&app.claude).is_empty(), "nothing went to the session");
    // The session goes on by itself, and the chat still follows it.
    sessions(&mut app, true).await;
    assert_eq!(refresh(&app, &chat).await.1["added"], 1);
    let after = texts(&app, &chat).await;
    assert_eq!(after.len(), now.len() + 1);
    assert_eq!(after[..3], ["Fix it", "Half done.", "Done."]);
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}
