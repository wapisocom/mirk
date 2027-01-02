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
use mirk_store::{ImportedMessageInput, MirkStore, NewRemoteChat, RemoteMark};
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
async fn a_session_is_pinned_also_before_it_has_a_chat() {
    let steps = [
        listed(&[session("A", "Fix", 5, json!({}))]),
        read("A", &[said("user", "u1", 1, "Fix it")]),
    ];
    let mut app = App::start(claude(&[helper(&steps)]), codex(&[]), CLAUDE).await;
    let tool = sessions(&mut app, true).await;
    assert_eq!(row(&tool, "A")["pinned_at"], Value::Null);
    let pin = |is_pinned: bool| json!({ "session": "A", "pinned": is_pinned });
    assert_eq!(app.call(Method::POST, "/pins", pin(true)).await.0, 204);
    let tool = sessions(&mut app, false).await;
    assert!(row(&tool, "A")["pinned_at"].is_string(), "{tool}");

    let chat = opened(&app, "A").await;
    let tool = sessions(&mut app, false).await;
    assert_eq!(row(&tool, "A")["pinned_at"], Value::Null);
    let found = app.get("/threads?origin=remote&pinned=true").await;
    assert_eq!(found["threads"][0]["thread_id"], chat, "{found}");
    // The page that asks does not know the chat.
    assert_eq!(app.call(Method::POST, "/pins", pin(false)).await.0, 204);
    let found = app.get("/threads?pinned=true").await;
    assert_eq!(found["threads"], json!([]));
    app.close().await;
}

/// It was opened for other devices again, and has no chat here yet.
#[tokio::test]
async fn a_pin_stays_when_a_session_gets_another_name() {
    let store = MirkStore::open_in_memory().unwrap();
    let marked = |names: &[&str]| {
        let names = names.iter().map(ToString::to_string).collect();
        let (tool, id) = ("claude".to_string(), "s".to_string());
        vec![RemoteMark { tool, id, names }]
    };
    store.mark_remote_sessions(&marked(&["One"])).unwrap();
    let both = [bridge("Two", 5), bridge("One", 4)];
    let tool = claude(&[helper(&[listed(&both[1..]), listed(&both)])]);
    let mut app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    sessions(&mut app, true).await;
    let pin = |name: &str, pinned: bool| json!({ "session": name, "pinned": pinned });
    let done = app.call(Method::POST, "/pins", pin("One", true)).await;
    assert_eq!(done.0, 204);
    let names = marked(&["One", "Two"]);
    app.store.mark_remote_sessions(&names).unwrap();
    let tool = sessions(&mut app, true).await;
    assert_eq!(tool["sessions"].as_array().unwrap().len(), 1, "{tool}");
    assert!(row(&tool, "Two")["pinned_at"].is_string(), "{tool}");
    let done = app.call(Method::POST, "/pins", pin("Two", true)).await;
    assert_eq!(done.0, 204);
    assert_eq!(app.store.pinned_sessions().unwrap().len(), 1);
    let done = app.call(Method::POST, "/pins", pin("Two", false)).await;
    assert_eq!(done.0, 204);
    assert!(app.store.pinned_sessions().unwrap().is_empty());
    app.close().await;
}

/// Mirk had only a copy of the session, or nothing but its name.
#[tokio::test]
async fn the_pin_of_a_session_goes_to_the_chat_that_it_gets() {
    let store = MirkStore::open_in_memory().unwrap();
    let copy = copy_of(&store, "Copied");
    let list = [bridge("Copied", 5), bridge("Named", 4)];
    let tool = claude(&[helper(&[listed(&list), listed(&list)])]);
    let mut app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    sessions(&mut app, false).await;
    for body in [
        json!({ "threads": [copy], "pinned": true }),
        json!({ "session": "Named", "pinned": true }),
    ] {
        assert_eq!(app.call(Method::POST, "/pins", body).await.0, 204);
    }
    // With the same words at the same minute they would be one chat.
    let own = [(1, "Copied"), (2, "Named")].map(|(at, name)| transcript(&app, at, name));
    scan(&app).await;
    let own = own.map(|id| chat_of(&app, &id));
    let tool = sessions(&mut app, true).await;
    assert_eq!(row(&tool, "Named")["pinned_at"], Value::Null, "{tool}");
    let found = app.get("/threads?pinned=true").await;
    let found = found["threads"].as_array().unwrap().iter();
    let mut found: Vec<_> = found.map(|chat| chat["thread_id"].clone()).collect();
    found.sort_by_key(ToString::to_string);
    let mut expected = own.clone().map(Value::from);
    expected.sort_by_key(ToString::to_string);
    assert_eq!(found, expected);

    // A page with an older list does not know that there is a chat.
    for is_pinned in [false, true] {
        let body = json!({ "session": "Named", "pinned": is_pinned });
        assert_eq!(app.call(Method::POST, "/pins", body).await.0, 204);
        let chat = app.store.get_thread(&own[1]).unwrap().unwrap();
        assert_eq!(chat.pinned_at.is_some(), is_pinned);
    }
    assert!(app.store.pinned_sessions().unwrap().is_empty());
    app.close().await;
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

/// A session on a computer.
fn bridge(id: &str, minute: u32) -> Value {
    session(
        id,
        &format!("Listed {id}"),
        minute,
        json!({"environment_kind": "bridge"}),
    )
}

/// The copy of a session, without a message.
fn copy_of(store: &MirkStore, session_id: &str) -> String {
    let reference = json!({"session_id": session_id, "title": "Copy"}).to_string();
    let new = NewRemoteChat {
        thread_id: &format!("copy-{session_id}"),
        session_id,
        folder: "Claude",
        title: "Copy",
        reference: &reference,
        url: "https://claude.ai/code/x",
    };
    store.open_remote_chat(&new).unwrap()
}

fn own_message(store: &MirkStore, chat: &str) {
    let ours = json!({"message_id": format!("user-{chat}"), "thread_id": chat, "seq": 0,
        "role": "user", "content": "Hello there", "needs_approval": false,
        "created_at": "2026-12-23T10:00:00Z"});
    let ours = serde_json::from_value(ours).unwrap();
    store.append_message(&ours).unwrap();
}

/// Claude Code wrote this transcript here, and calls the session by this name on claude.ai. Returns
/// the id of the session.
fn transcript(app: &App, minute: u32, name: &str) -> String {
    let id = new_id();
    let folder = app.root.join("home/.claude/projects/demo");
    std::fs::create_dir_all(&folder).unwrap();
    let message = json!({"type": "user", "uuid": new_id(), "cwd": app.root.join("demo"),
        "timestamp": format!("2026-12-23T10:{minute:02}:00Z"),
        "message": {"role": "user", "content": format!("Look at {minute}")}});
    let note = json!({"type": "bridge-session", "sessionId": id,
        "bridgeSessionId": format!("cse_{name}")});
    let text = format!("{message}\n{note}\n");
    std::fs::write(folder.join(format!("{id}.jsonl")), text).unwrap();
    id
}

async fn scan(app: &App) {
    let scan = json!({"source": "claude_code"});
    let (status, body) = app
        .call(Method::POST, "/external-sessions/scan", scan)
        .await;
    assert_eq!(status, 200, "{body}");
}

fn chat_of(app: &App, session: &str) -> String {
    app.store.thread_of_agent_session(session).unwrap().unwrap()
}

#[tokio::test]
async fn a_copy_makes_way_for_the_chat_of_its_session() {
    let store = MirkStore::open_in_memory().unwrap();
    let empty = copy_of(&store, "Empty");
    let written = copy_of(&store, "Written");
    let open = copy_of(&store, "Open");
    own_message(&store, &written);
    let list = [bridge("Empty", 5), bridge("Written", 4), bridge("Open", 3)];
    let tool = claude(&[helper(&[listed(&list), listed(&list)])]);
    let mut app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    let tool = sessions(&mut app, false).await;
    assert_eq!(row(&tool, "Empty")["thread_id"], empty, "{tool}");
    assert_eq!(row(&tool, "Empty")["others"], json!([]));
    assert_eq!(refresh(&app, &open).await.0, 200);

    // Long transcripts are read later.
    let names = ["Empty", "Written", "Open"];
    let own = names.map(|name| transcript(&app, 1, name));
    scan(&app).await;
    let own = own.map(|id| chat_of(&app, &id));
    let tool = sessions(&mut app, true).await;
    for (name, chat) in names.iter().zip(&own) {
        assert_eq!(row(&tool, name)["thread_id"], *chat, "{tool}");
    }
    // The open one goes when nobody looks at it any more.
    let others = names.map(|name| row(&tool, name)["others"].clone());
    assert_eq!(others, [json!([]), json!([written]), json!([open])]);
    let chats = app.chats().await;
    assert!(!chats.contains(&empty), "it never had a message");
    assert!(chats.contains(&written) && chats.contains(&open));
    assert_eq!(texts(&app, &written).await, ["Hello there"]);
    // Whoever chooses the session leaves the copy.
    assert_eq!(opened(&app, "Open").await, own[2]);
    assert!(!app.chats().await.contains(&open));
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn chats_that_share_one_remote_session_are_one_row() {
    let list = [bridge("One", 5)];
    let tool = claude(&[helper(&[listed(&list), listed(&list)])]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let ids = [30, 20, 10].map(|minute| transcript(&app, minute, "One"));
    scan(&app).await;
    let chats = ids.clone().map(|id| chat_of(&app, &id));
    let shown = |tool: &Value| {
        let others = row(tool, "One")["others"].as_array().unwrap().clone();
        (row(tool, "One")["thread_id"].clone(), others.len())
    };
    let tool = sessions(&mut app, false).await;
    assert_eq!(shown(&tool), (json!(chats[0]), 2), "the newest: {tool}");
    // The one in which Claude works now.
    let folder = app.root.join("home/.claude/sessions");
    std::fs::create_dir_all(&folder).unwrap();
    let record = json!({"sessionId": ids[2], "bridgeSessionId": "cse_One", "pid": 1});
    std::fs::write(folder.join("1.json"), record.to_string()).unwrap();
    let tool = sessions(&mut app, true).await;
    assert_eq!(shown(&tool), (json!(chats[2]), 2), "{tool}");
    assert_eq!(opened(&app, "One").await, chats[2]);
    assert_eq!(app.chats().await.len(), 3);
}

#[tokio::test]
async fn a_session_without_a_message_stays_one_of_this_computer() {
    let list = [bridge("Here", 5)];
    let tool = claude(&[helper(&[listed(&list), listed(&list)])]);
    let mut app = App::start(tool, codex(&[]), CLAUDE).await;
    let folder = app.root.join("home/.claude/sessions");
    std::fs::create_dir_all(&folder).unwrap();
    let record = json!({"sessionId": new_id(), "bridgeSessionId": "cse_Here", "pid": 1});
    std::fs::write(folder.join("1.json"), record.to_string()).unwrap();
    let tool = sessions(&mut app, false).await;
    assert_eq!(row(&tool, "Here")["place"], "this_computer", "{tool}");
    // It is closed.
    std::fs::remove_file(folder.join("1.json")).unwrap();
    let tool = sessions(&mut app, true).await;
    assert_eq!(row(&tool, "Here")["place"], "this_computer", "{tool}");
    let (status, body) = open(&app, "Here").await;
    assert_eq!(status, 409, "{body}");
    let why = body["error"].as_str().unwrap();
    assert!(why.contains("no messages of this session"), "{why}");
    assert!(app.chats().await.is_empty(), "no copy that shows nothing");
}

/// Claude Code answers these messages on this computer. It stays open between them.
fn local_turns(own: &str, texts: &[&str]) -> Vec<Value> {
    let mut part = vec![
        json!({"args": ["--permission-prompt-tool"]}),
        json!({"expect": {"type": "control_request"}}),
        answer(json!({"account": {"tokenSource": "claude.ai"}})),
    ];
    for text in texts {
        part.extend([
            json!({"expect": {"type": "user"}, "as": "message"}),
            json!({"send": {"type": "system", "subtype": "init", "session_id": own}}),
            json!({"send": {"type": "result", "subtype": "success", "is_error": false,
                "result": text, "terminal_reason": "completed", "num_turns": 1,
                "user_message_uuids": ["$message/uuid"], "usage": {}}}),
        ]);
    }
    part
}

#[tokio::test]
async fn a_session_that_is_gone_goes_on_with_a_model_of_this_computer() {
    let store = MirkStore::open_in_memory().unwrap();
    let empty = copy_of(&store, "B");
    let begin = [
        said("user", "u1", 1, "Fix it"),
        said("assistant", "a1", 2, "Half done."),
    ];
    let is_gone = vec![
        json!({"expect": {"request": {"subtype": "get_cloud_session_transcript"}}}),
        answer(json!({"status": "not_found"})),
    ];
    let session = |id: &str| session(id, "Fix", 5, json!({}));
    let own = new_id();
    let tool = claude(&[
        helper(&[
            listed(&[session("A"), session("B")]),
            read("A", &begin),
            is_gone.clone(),
            listed(&[]),
        ]),
        says(&["agents"], "[]"),
        local_turns(&own, &["I take over.", "The rest is done."]),
    ]);
    let mut app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    let chat = opened(&app, "A").await;
    let dir = json!({"working_dir": app.root.join("demo")});
    let path = format!("/threads/{chat}");
    assert_eq!(app.call(Method::PATCH, &path, dir).await.0, 204);
    let code = |body: &Value| body["code"].clone();

    // Claude's cloud gets no pictures from Mirk.
    let png = b"\x89PNG\r\n\x1a\n";
    let is_elsewhere = |body: Value| body["error"].to_string().contains("on another computer");
    assert!(is_elsewhere(app.add_picture(&chat, png).await.1));

    // The message shows it, and says so in the chat.
    let (status, body) = app.send(&chat, json!({"prompt": "Go on"})).await;
    assert_eq!(
        (status, code(&body)),
        (404, json!("session_gone")),
        "{body}"
    );
    let now = texts(&app, &chat).await;
    assert_eq!(now.len(), 4);
    assert!(now[3].contains("your message was not sent"), "{now:?}");
    assert!(!is_elsewhere(app.add_picture(&chat, png).await.1));
    // From now on nothing is written into a chat that takes no message.
    let (status, body) = app.send(&chat, json!({"prompt": "Go on"})).await;
    assert_eq!(
        (status, code(&body)),
        (409, json!("cloud_chat_read_only")),
        "{body}"
    );
    assert_eq!(texts(&app, &chat).await.len(), 4);
    assert!(app.chats().await.contains(&empty));
    sessions(&mut app, true).await;
    assert_eq!(
        app.chats().await,
        std::slice::from_ref(&chat),
        "an empty copy of nothing is no use"
    );

    let hand_over = json!({"continuation_prompt": "Say what is left"});
    let path = format!("/threads/{chat}/handoff");
    let (status, body) = app.call(Method::POST, &path, hand_over).await;
    assert_eq!(status, 200, "{body}\n{}", app.what_happened());
    assert_eq!(texts(&app, &chat).await.last().unwrap(), "I take over.");
    assert_eq!(app.ask(&chat, "Do it").await, "The rest is done.");
    // The chat stays with that model, also when a page looks for news.
    let (status, body) = refresh(&app, &chat).await;
    assert_eq!((status, code(&body)), (404, json!("session_gone")));
    assert!(sent(&app.claude).is_empty(), "nothing went to the session");
    assert_eq!(app.claude.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_session_that_claude_has_again_takes_messages_again() {
    let is_gone = vec![
        json!({"expect": {"request": {"subtype": "get_cloud_session_transcript"}}}),
        answer(json!({"status": "not_found"})),
    ];
    let list = [session("A", "Copy", 5, json!({}))];
    let store = MirkStore::open_in_memory().unwrap();
    let chat = copy_of(&store, "A");
    let tool = claude(&[helper(&[is_gone, listed(&list)])]);
    let mut app = App::start_with(store, tool, codex(&[]), CLAUDE).await;
    let (status, body) = refresh(&app, &chat).await;
    assert_eq!(
        (status, &body["code"]),
        (404, &json!("session_gone")),
        "{body}"
    );
    let gone = |app: &App| {
        let record = app.store.get_cloud_thread(&chat).unwrap().unwrap();
        let reference: Value = serde_json::from_str(&record.reference).unwrap();
        reference["gone"].clone()
    };
    assert_eq!(gone(&app), true);
    // The person has signed in with the other account.
    sessions(&mut app, true).await;
    assert_eq!(gone(&app), false);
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
