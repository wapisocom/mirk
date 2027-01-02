//! The list of the chats, and what a chat has to show, over HTTP, as a page does it.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use mirk_bridge::ProviderId;
use mirk_core::protocol::ServerWsEvent;
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude, codex, new_id, says, until, App};

const CLAUDE: &[ProviderId] = &[ProviderId::ClaudeCode];

/// Claude Code that answers one message with `text`, half a second after it got it.
async fn app_that_says(text: &str) -> App {
    app_that_begins("", text, 500).await
}

/// The same with some first words, so long before the rest.
async fn app_that_begins(words: &str, text: &str, wait_ms: u64) -> App {
    let id = new_id();
    let said = |text: &str| {
        json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
            "message": {"content": [{"type": "text", "text": text}]}}})
    };
    let mut chat = vec![
        json!({ "args": ["--permission-prompt-tool"] }),
        json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}},
        }}}),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": id}}),
    ];
    chat.extend((!words.is_empty()).then(|| said(words)));
    chat.extend([
        json!({ "wait_ms": wait_ms }),
        said(text),
        json!({"send": {
            "type": "result", "subtype": "success", "is_error": false, "result": text,
            "terminal_reason": "completed", "num_turns": 1,
            "user_message_uuids": ["$message/uuid"],
            "usage": {"input_tokens": 3, "output_tokens": 7},
        }}),
    ]);
    let tool = claude(&[says(&["agents"], "[]"), chat]);
    App::start(tool, codex(&[]), CLAUDE).await
}

async fn quiet_app() -> App {
    App::start(claude(&[]), codex(&[]), &[]).await
}

/// Ids of the chats in the list with these words in the address.
async fn listed(app: &App, query: &str) -> Vec<String> {
    let page = app.get(&format!("/threads?{query}")).await;
    let id = |t: &Value| t["thread_id"].as_str().unwrap().to_owned();
    page["threads"].as_array().unwrap().iter().map(id).collect()
}

async fn change(app: &App, chat: &str, body: Value) -> (u16, Value) {
    app.call(Method::PATCH, &format!("/threads/{chat}"), body)
        .await
}

#[tokio::test]
async fn a_project_that_was_moved_is_found_again_with_one_of_its_chats() {
    let mut app = quiet_app().await;
    let dir = |name: &str| app.root.join(name);
    let made = |name: &str| std::fs::create_dir_all(dir(name)).unwrap();
    made("old");
    made("new");
    made("other");
    let project = json!({ "folder_name": "shop", "working_dir": dir("old") });
    let (status, body) = app.call(Method::POST, "/folders", project).await;
    assert_eq!(status, 201, "{body}");
    let chat = || async {
        let body = json!({ "folder": "shop", "working_dir": dir("old"), "title": "Fix" });
        let (status, body) = app.call(Method::POST, "/threads", body).await;
        assert_eq!(status, 201, "{body}");
        body["thread_id"].as_str().unwrap().to_owned()
    };
    let (one, two) = (chat().await, chat().await);
    let place = |body: Value| {
        let path = body["working_dir"].as_str().unwrap().replace('\\', "/");
        path.rsplit('/').next().unwrap().to_owned()
    };
    let shop = || async {
        let folders = app.get("/folders").await["folders"].clone();
        let folders = folders.as_array().unwrap().clone();
        let shop = folders.into_iter().find(|f| f["folder_name"] == "shop");
        place(shop.unwrap())
    };

    // The project is where it was, so only this chat goes to another folder.
    let (status, _) = change(&app, &one, json!({ "working_dir": dir("other") })).await;
    assert_eq!((status, shop().await), (204, "old".into()));

    std::fs::remove_dir(dir("old")).unwrap();
    let (status, _) = change(&app, &two, json!({ "working_dir": dir("new") })).await;
    assert_eq!((status, shop().await), (204, "new".into()));
    let of = |chat: String| {
        let app = &app;
        async move { place(app.get(&format!("/threads/{chat}")).await["thread"].clone()) }
    };
    assert_eq!(
        (of(one).await, of(two).await),
        ("other".into(), "new".into())
    );
    app.close().await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_name_that_windows_does_not_allow_makes_no_project() {
    let mut app = quiet_app().await;
    for name in ["Acme Inc.", "con", "aux.old", "what?", "a|b", "a:b"] {
        let (status, body) = app
            .call(Method::POST, "/folders", json!({ "folder_name": name }))
            .await;
        assert_eq!(status, 400, "{name}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("Windows does not allow"), "{error}");
    }
    assert_eq!(app.get("/folders").await["folders"], json!([]));
    app.close().await;
}

#[tokio::test]
async fn a_message_that_is_too_long_says_by_how_much_and_what_to_do() {
    let mut app = quiet_app().await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages");
    for (prompt, expected) in [
        (
            "ş".repeat(200_001),
            "This message has 200001 characters, and 200000 is the most.",
        ),
        (" \n".to_string(), "The message is empty"),
    ] {
        let body = json!({ "prompt": prompt });
        let (status, body) = app.call(Method::POST, &path, body).await;
        assert_eq!(status, 400, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.starts_with(expected), "{error}");
    }
    assert!(app.messages(&chat).await.is_empty());
    app.close().await;
}

#[tokio::test]
async fn a_message_can_be_sent_without_waiting_for_the_reply() {
    let mut app = app_that_says("Painted.").await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let body = json!({ "prompt": "## Paint the fence blue\nand quickly" });
    let (status, started) = app.call(Method::POST, &path, body).await;
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["status"], "started");
    let session = started["session_id"].as_str().unwrap().to_owned();
    let so_far = app.messages(&chat).await;
    assert!(
        so_far.iter().all(|m| m.0 == "user"),
        "no reply yet: {so_far:?}"
    );

    // Whoever looks at the list sees that it works, and hears when it no longer does.
    let mut told = Vec::new();
    until("the end of the work", || {
        while let Ok(event) = app.events.try_recv() {
            if let ServerWsEvent::ChatsWorking { session_ids, ended } = event {
                told.push((session_ids, ended));
            }
        }
        told.last().is_some_and(|(working, _)| working.is_empty())
    })
    .await;
    assert!(told.contains(&(vec![session.clone()], None)), "{told:?}");
    let ended = told.pop().unwrap().1.unwrap();
    assert_eq!(ended.session_id, session);
    assert_eq!(ended.state, mirk_core::SessionState::Completed);
    assert_eq!(app.get("/threads").await["working_sessions"], json!([]));
    let messages = app.messages(&chat).await;
    assert_eq!(messages.last().unwrap().1, "Painted.");
    let title = &app.get(&format!("/threads/{chat}")).await["thread"]["title"];
    assert_eq!(title, "Paint the fence blue");
    app.close().await;
}

#[tokio::test]
async fn a_chat_that_is_opened_while_it_works_has_the_words_up_to_now() {
    let mut app = app_that_begins("Let me look.", "All good.", 2000).await;
    let chat = app.chat().await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let (status, _) = app
        .call(Method::POST, &path, json!({ "prompt": "Look" }))
        .await;
    assert_eq!(status, 202);
    let began = std::time::Instant::now();
    let mut drafts = Vec::new();
    let open = loop {
        let open = app.get(&format!("/threads/{chat}")).await;
        if open["session"]["state"] == "COMPLETED" {
            break open;
        }
        drafts.extend(open["draft"]["text"].as_str().map(str::to_owned));
        assert!(began.elapsed().as_secs() < 60, "{open}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(drafts.contains(&"Let me look.".to_string()), "{drafts:?}");
    // Whoever hears of the end gets the answer with it, once.
    assert_eq!(open["draft"], Value::Null);
    let last = open["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"], "Let me look.\n\nAll good.");
    app.close().await;
}

#[tokio::test]
async fn a_chat_can_be_named_put_away_and_taken_back() {
    let mut app = quiet_app().await;
    let (a, b) = (app.chat().await, app.chat().await);
    let (status, _) = change(&app, &a, json!({ "title": "  Plan  " })).await;
    let title = &app.get(&format!("/threads/{a}")).await["thread"]["title"];
    assert_eq!((status, title), (204, &json!("Plan")));
    assert_eq!(change(&app, &a, json!({ "title": " " })).await.0, 400);
    assert_eq!(change(&app, "th-0", json!({ "title": "x" })).await.0, 404);

    assert_eq!(change(&app, &a, json!({ "archived": true })).await.0, 204);
    assert_eq!(listed(&app, "archived=false").await.join(" "), b);
    assert_eq!(listed(&app, "archived=true").await.join(" "), a);
    assert_eq!(app.get("/threads").await["archived_total"], 1);
    let project = |list: Value| {
        let projects = list["folders"].as_array().unwrap().clone();
        let demo = projects.into_iter().find(|f| f["folder_name"] == "demo");
        let demo = demo.unwrap();
        (demo["chat_count"].clone(), demo["is_put_away"].clone())
    };
    let shown = project(app.get("/folders").await);
    assert_eq!(shown, (json!(1), json!(false)));
    change(&app, &b, json!({ "archived": true })).await;
    let shown = project(app.get("/folders").await);
    assert_eq!(shown, (json!(0), json!(true)), "all its chats are archived");
    change(&app, &b, json!({ "archived": false })).await;
    assert_eq!(change(&app, &a, json!({ "archived": false })).await.0, 204);
    assert_eq!(listed(&app, "archived=true").await, [] as [String; 0]);
    let found = listed(&app, "folder=demo&archived=false").await;
    assert_eq!(found.len(), 2);
    assert_eq!(listed(&app, "folder=other").await, [] as [String; 0]);
    app.close().await;
}

#[tokio::test]
async fn a_chat_can_be_pinned_and_let_go() {
    let mut app = quiet_app().await;
    let (a, b) = (app.chat().await, app.chat().await);
    while app.events.try_recv().is_ok() {}
    let wish = json!({ "threads": [a], "pinned": true });
    assert_eq!(app.call(Method::POST, "/pins", wish).await.0, 204);
    assert_eq!(listed(&app, "pinned=true").await, [a.as_str()]);
    assert_eq!(listed(&app, "").await.len(), 2);
    let thread = app.get(&format!("/threads/{a}")).await["thread"].clone();
    assert!(thread["pinned_at"].is_string(), "{thread}");
    let other = app.get(&format!("/threads/{b}")).await["thread"].clone();
    assert!(other.get("pinned_at").is_none(), "{other}");
    // Other windows hear of it.
    let mut news = std::iter::from_fn(|| app.events.try_recv().ok());
    assert!(news.any(|event| matches!(event, ServerWsEvent::ChatsChanged)));

    let gone = json!({ "threads": ["th-0"], "pinned": true });
    assert_eq!(app.call(Method::POST, "/pins", gone).await.0, 404);
    let no_session = json!({ "session": "../x", "pinned": true });
    assert_eq!(app.call(Method::POST, "/pins", no_session).await.0, 400);
    let both = json!({ "threads": [a, "th-0"], "pinned": false });
    assert_eq!(app.call(Method::POST, "/pins", both).await.0, 204);
    assert_eq!(listed(&app, "pinned=true").await, [] as [String; 0]);
    app.close().await;
}

#[tokio::test]
async fn new_chat_opens_the_one_that_is_still_empty() {
    let mut app = quiet_app().await;
    let body =
        json!({ "folder": "demo", "working_dir": app.root.join("demo"), "reuse_empty": true });
    let (status, first) = app.call(Method::POST, "/threads", body.clone()).await;
    assert_eq!(status, 201, "{first}");
    let (status, again) = app.call(Method::POST, "/threads", body.clone()).await;
    assert_eq!((status, &again["thread_id"]), (200, &first["thread_id"]));
    // A chat that has a name is somebody's plan.
    let id = first["thread_id"].as_str().unwrap();
    change(&app, id, json!({ "title": "Plan" })).await;
    let (status, other) = app.call(Method::POST, "/threads", body).await;
    assert_eq!(status, 201);
    assert_ne!(other["thread_id"], first["thread_id"]);
    app.close().await;
}

// ---------------------------------------------------------------------------------------------
// Preview

struct Shown {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
}

impl Shown {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

/// Asks for a file as the page that is shown does it: without the token, from an origin of its own.
async fn load(app: &App, ticket: &str, file: &str) -> Shown {
    load_part(app, ticket, file, "").await
}

async fn load_part(app: &App, ticket: &str, file: &str, range: &str) -> Shown {
    let origin = app.base.trim_end_matches("/api/v1");
    let request = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut request = request
        .get(format!("{origin}/preview/{ticket}/{file}"))
        .header("origin", "null")
        .header("sec-fetch-site", "cross-site");
    if !range.is_empty() {
        request = request.header("range", range);
    }
    let answer = request.send().await.unwrap();
    Shown {
        status: answer.status().as_u16(),
        headers: answer.headers().clone(),
        text: answer.text().await.unwrap(),
    }
}

#[tokio::test]
async fn a_chat_shows_the_pages_of_its_folder_and_nothing_else() {
    let mut app = quiet_app().await;
    let demo = app.root.join("demo");
    for (name, text) in [
        (
            "site/index.html",
            "<script type=module src=app.js></script>",
        ),
        ("site/app.js", "document.title = 1"),
        ("site/look at me.html", "<b>Hi</b>"),
        ("keys.json", "{}"),
        (".hidden/page.html", "x"),
        ("node_modules/a/index.html", "x"),
        ("../outside.html", "x"),
    ] {
        let file = demo.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let chat = app.chat().await;
    let all = app.get(&format!("/threads/{chat}/preview")).await;
    let items = all["items"].as_array().unwrap();
    let mut paths: Vec<_> = items.iter().map(|i| i["path"].as_str().unwrap()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["site/index.html", "site/look at me.html"]);
    assert_eq!(items[0]["in_chat"], false);
    let ticket = all["ticket"].as_str().unwrap();

    let page = load(&app, ticket, "site/index.html").await;
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), "text/html; charset=utf-8");
    let policy = page.header("content-security-policy");
    assert!(policy.starts_with("sandbox allow-scripts"), "{policy}");
    assert!(!policy.contains("allow-same-origin"), "{policy}");
    assert!(!policy.contains("allow-top-navigation"), "{policy}");
    let asks = policy.split("; ").find(|p| p.starts_with("connect-src"));
    assert!(!asks.unwrap().contains("127.0.0.1"), "{policy}");
    assert_eq!(page.header("x-frame-options"), "");
    // It has a storage before its own scripts run.
    let own = page.text.find("<script type=module").unwrap();
    assert!(page.text[..own].contains("localStorage"));
    let page_text = load(&app, ticket, "site/look%20at%20me.html").await.text;
    assert!(page_text.ends_with("</script><b>Hi</b>"), "{page_text}");
    let script = load(&app, ticket, "site/app.js").await;
    assert_eq!(script.header("access-control-allow-origin"), "null");
    assert_eq!(page.header("access-control-allow-origin"), "");

    for not_shown in [
        "keys.json",
        ".hidden/page.html",
        "..%2Foutside.html",
        "site%2F..%2F..%2Foutside.html",
        "..%5Coutside.html",
        "site/nothing.html",
        "",
    ] {
        assert_eq!(
            load(&app, ticket, not_shown).await.status,
            404,
            "{not_shown}"
        );
    }
    // Without the ticket the usual rules hold.
    assert_eq!(load(&app, "p-0", "site/index.html").await.status, 403);
    // Opened in a browser, with the ticket in another spelling: it must not get out of its world.
    let origin = app.base.trim_end_matches("/api/v1");
    let other = format!("{origin}/preview/%70{}/site/index.html", &ticket[1..]);
    let opened = reqwest::Client::builder().no_proxy().build().unwrap();
    let opened = opened.get(other).send().await.unwrap();
    assert_eq!(opened.status(), 404);
    let policy = opened.headers()["content-security-policy"].to_str();
    assert!(policy.unwrap().starts_with("sandbox "));

    // A page with many parts does not lock Mirk's own page out.
    let request = reqwest::Client::builder().no_proxy().build().unwrap();
    let part = format!("{origin}/preview/{ticket}/site/app.js");
    for _ in 0..700 {
        let answer = request.get(&part).send().await.unwrap();
        assert_eq!(answer.status(), 200);
    }

    // The address of a folder without its slash: the files of its page are below it.
    let folder = load(&app, ticket, "site?a=1").await;
    assert_eq!(folder.status, 307);
    let there = format!("/preview/{ticket}/site/?a=1");
    assert_eq!(folder.header("location"), there);
    assert!(folder
        .header("content-security-policy")
        .starts_with("sandbox "));
    let page = load(&app, ticket, "site/").await;
    assert_eq!(page.header("content-type"), "text/html; charset=utf-8");

    // A player goes to a place in a film.
    let part = load_part(&app, ticket, "site/app.js", "bytes=9-13").await;
    assert_eq!((part.status, part.text.as_str()), (206, "title"));
    assert_eq!(part.header("content-range"), "bytes 9-13/18");
    let part = load_part(&app, ticket, "site/app.js", "bytes=99-").await;
    assert_eq!((part.status, part.text.as_str()), (416, ""));
    assert_eq!(part.header("content-range"), "bytes */18");
    assert_eq!(script.header("accept-ranges"), "bytes");

    let (status, _) = app.call(Method::GET, "/previews/p-0", json!({})).await;
    assert_eq!(status, 404);
    app.close().await;
}

#[tokio::test]
async fn only_a_change_of_what_is_shown_loads_the_page_again() {
    let mut app = quiet_app().await;
    let demo = app.root.join("demo");
    let write = |name: &str, text: &str, age: u64| {
        std::fs::write(demo.join(name), text).unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(demo.join(name))
            .unwrap();
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        file.set_modified(time).unwrap();
    };
    write("index.html", "<b>1</b>", 90);
    write("late.js", "1", 5);
    write("other.js", "1", 5);
    let chat = app.chat().await;
    let all = app.get(&format!("/threads/{chat}/preview")).await;
    let ticket = all["ticket"].as_str().unwrap();
    let news = format!("/previews/{ticket}");
    let changed = || async { app.get(&news).await["changed_at_ms"].as_u64().unwrap() };
    load(&app, ticket, "index.html").await;
    let first = changed().await;
    assert!(first > 0);
    // The page loads one more file, which is newer than the page.
    load(&app, ticket, "late.js").await;
    write("other.js", "2", 0);
    assert_eq!(changed().await, first);
    // Also when the new file is older than the one before, as after a checkout.
    write("late.js", "2", 60);
    let second = changed().await;
    assert!(second > first);
    load(&app, ticket, "index.html").await;
    load(&app, ticket, "late.js").await;
    assert_eq!(changed().await, second);
    // It is written anew: for a moment it is not there.
    std::fs::remove_file(demo.join("late.js")).unwrap();
    assert_eq!(changed().await, second);
    write("late.js", "3", 0);
    assert!(changed().await > second);
    app.close().await;
}

#[tokio::test]
async fn a_chat_shows_the_servers_that_run() {
    let mut app = quiet_app().await;
    let chat = app.chat().await;
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gone_port = gone.local_addr().unwrap().port();
    drop(gone);
    let own = app.base.clone();
    let text = format!(
        "Runs at http://localhost:{port}/app. The old one was http://127.0.0.1:{gone_port}/, and Mirk is {own}"
    );
    let message = json!({"message_id": "m1", "thread_id": chat, "seq": 0, "role": "assistant",
        "content": text, "needs_approval": false, "created_at": "2026-12-20T10:00:00Z"});
    let message = serde_json::from_value(message).unwrap();
    app.store.append_message(&message).unwrap();
    let all = app.get(&format!("/threads/{chat}/preview")).await;
    let expected = json!([format!("http://localhost:{port}/app")]);
    assert_eq!(all["servers"], expected);
    app.close().await;
}

#[tokio::test]
async fn a_message_can_name_the_files_of_its_project_only() {
    let app = quiet_app().await;
    let shop = app.root.join("shop");
    std::fs::create_dir_all(shop.join("src")).unwrap();
    std::fs::write(shop.join("src/Ürün.rs"), "").unwrap();
    std::fs::write(app.root.join("outside.rs"), "").unwrap();
    let body = json!({ "folder_name": "shop", "working_dir": shop });
    let (status, body) = app.call(Method::POST, "/folders", body).await;
    assert_eq!(status, 201, "{body}");
    let body = json!({ "folder": "shop", "title": "Prices" });
    let (_, chat) = app.call(Method::POST, "/threads", body).await;
    let chat = chat["thread_id"].as_str().unwrap();

    let file = json!([{ "path": "src/Ürün.rs" }]);
    for place in [format!("thread={chat}"), "folder=shop".into()] {
        let found = app.get(&format!("/files?{place}&q=urun")).await;
        assert_eq!((&found["files"], &found["total"]), (&file, &json!(1)));
    }
    let found = app.get("/files?folder=shop&q=outside").await;
    assert_eq!(found["files"], json!([]));

    let ask = |place: &'static str| app.call(Method::GET, place, json!({}));
    assert_eq!(ask("/files?thread=nobody").await.0, 404);
    assert_eq!(ask("/files?q=a").await.0, 400);
    assert_eq!(ask("/files?folder=nowhere").await.0, 409);
    std::fs::remove_dir_all(&shop).unwrap();
    assert_eq!(ask("/files?folder=shop").await.0, 409);
}

#[tokio::test]
async fn a_search_finds_the_chat_by_what_was_said() {
    let app = app_that_says("The **prompt cache** of Morse holds for five minutes.").await;
    let chat = app.chat().await;
    app.ask(&chat, "How long does it hold?").await;

    let found = app.get("/search?q=cache+morse&origin=local").await;
    assert_eq!(found["is_complete"], true, "{found}");
    let hit = &found["chats"][0];
    assert_eq!(
        (&hit["thread"]["thread_id"], &hit["hits"], &hit["role"]),
        (&json!(chat), &json!(1), &json!("assistant"))
    );
    let text: Vec<_> = hit["excerpt"].as_array().unwrap().iter().collect();
    let marked = text.iter().filter(|part| part[1] == true);
    let marked: Vec<_> = marked.map(|part| part[0].as_str().unwrap()).collect();
    assert_eq!(marked, ["cache", "Morse"]);
    let messages = app.get(&format!("/threads/{chat}")).await["messages"].clone();
    assert_eq!(hit["message_id"], messages[1]["message_id"]);

    assert_eq!(app.get("/search?q=nowhere").await["total"], 0);
    assert_eq!(app.get("/search?q=cache&origin=remote").await["total"], 0);
    // The list itself goes by names.
    assert!(listed(&app, "q=morse").await.is_empty());
}
