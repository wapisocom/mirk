//! What was done for an answer: its steps and the files it changed, as the page asks for them.

#[path = "support/claude_work.rs"]
mod claude_work;
#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use claude_work::*;
use mirk_core::protocol::ServerWsEvent;
use mirk_store::MirkStore;
use reqwest::Method;
use serde_json::{json, Value};
use std::path::PathBuf;
use tools_app::{new_id, until, App};

async fn steps_of(app: &App, chat: &str, answer: &Value) -> Vec<Value> {
    let task = answer["work"]["task"].as_str().unwrap();
    let path = format!("/threads/{chat}/steps?task={task}");
    let body = app.get(&path).await;
    let steps = body["steps"].as_array().unwrap().clone();
    assert_eq!(body["count"], steps.len());
    steps
}

/// Whose step it was, what it did and how it ended.
fn told_steps(steps: &[Value]) -> Vec<String> {
    let word = |step: &Value, name: &str| step[name].as_str().unwrap().to_string();
    let lines = steps.iter().map(|step| {
        ["who", "kind", "title", "state"]
            .map(|name| word(step, name))
            .join(" | ")
    });
    lines.collect()
}

#[tokio::test]
async fn an_answer_has_its_steps() {
    let id = new_id();
    let read = uses(
        "Read",
        json!({"file_path": "cart.js"}),
        false,
        "let total = 0;",
    );
    let steps = [read, npm_test(RED), edit("cart.js", "let total = 1;\n")].concat();
    let steps = [steps, npm_test(GREEN)].concat();
    let (app, chat) = shop(&[work(&id, &steps, "Done.")], &[]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    let numbers = ["steps", "commands", "failed"].map(|name| &answer["work"][name]);
    assert_eq!(numbers, [4, 2, 1], "{answer}");
    let steps = steps_of(&app, &chat, &answer).await;
    let expected = [
        "claude-opus-4-8 | read | cart.js | done",
        "claude-opus-4-8 | command | npm test | failed",
        "claude-opus-4-8 | edit | cart.js | done",
        "claude-opus-4-8 | command | npm test | done",
    ];
    assert_eq!(told_steps(&steps), expected);
    assert_eq!(
        (&steps[1]["exit_code"], &steps[2]["path"]),
        (&json!(1), &json!("cart.js"))
    );

    let task = answer["work"]["task"].as_str().unwrap();
    let of_task = format!("/threads/{chat}/steps/{task}");
    let whole = app.get(&format!("{of_task}/2")).await;
    let printed = whole["output"].as_str().unwrap();
    assert_eq!(
        (whole["title"].as_str(), printed),
        (Some("npm test"), "1 failed, 3 passed")
    );
    // What was read is not kept.
    assert_eq!(
        app.get(&format!("{of_task}/1")).await["output"],
        Value::Null
    );

    for (path, status, why) in [
        (format!("{of_task}/99"), 404, "This step is not known."),
        (
            "/threads/nobody/steps?task=x".into(),
            404,
            "Thread not found",
        ),
        ("/threads/nobody/steps/x/1".into(), 404, "Thread not found"),
    ] {
        let (code, body) = app.call(Method::GET, &path, json!({})).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (status, Some(why)),
            "{path}"
        );
    }
    let nothing = app.get(&format!("/threads/{chat}/steps?task=other")).await;
    assert_eq!(nothing, json!({"count": 0, "steps": []}));
    let stranger = reqwest::Client::builder().no_proxy().build().unwrap();
    let path = format!("{}/threads/{chat}/steps?task={task}", app.base);
    let answer = stranger.get(path).send().await.unwrap();
    assert_eq!(answer.status().as_u16(), 401);
}

#[tokio::test]
async fn a_stopped_answer_keeps_its_steps() {
    let id = new_id();
    let mut slow = uses(
        "Bash",
        json!({"command": "npm run build"}),
        false,
        "too late",
    );
    let late = slow.pop().unwrap();
    let mut turn = work(&id, &[npm_test(GREEN), slow].concat(), "");
    turn.truncate(turn.len() - 2);
    turn.extend([
        json!({"note": "it builds"}),
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}},
            "skip_others": true}),
        late,
        json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
            "terminal_reason": "aborted_streaming", "user_message_uuids": ["$message/uuid"]}}),
    ]);
    let (app, chat) = shop(&[turn], &[]).await;
    let builds = |app: &App| app.claude.notes().contains(&"it builds".into());
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Build it", "model_override": OPUS, "auto_finish": false});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    until("the build", || builds(&app)).await;
    // Whoever opens the chat now sees the numbers so far.
    let mut live = Value::Null;
    while live["steps"] != 2 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        live = app.get(&format!("/threads/{chat}")).await["live_work"].clone();
    }
    app.stop(&chat).await;
    sending.await.unwrap().unwrap();
    let detail = app.get(&format!("/threads/{chat}")).await;
    assert_eq!(detail["live_work"], Value::Null);
    let answer = last(&detail);
    assert_eq!(answer["work"]["steps"], 2, "{answer}");
    let expected = [
        "claude-opus-4-8 | command | npm test | done",
        "claude-opus-4-8 | command | npm run build | unfinished",
    ];
    let steps = steps_of(&app, &chat, answer).await;
    assert_eq!(told_steps(&steps), expected);
}

#[tokio::test]
async fn another_model_and_a_correction_go_on_in_the_same_list() {
    let id = new_id();
    let red = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let green = [edit("cart.js", "let total = 2;\n"), npm_test(GREEN)].concat();
    let turns = [work(&id, &red, "Done."), work(&id, &green, "Now it works.")];
    let (app, chat) = shop(&turns, &[]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    let steps = steps_of(&app, &chat, &answer).await;
    let expected = [
        "claude-opus-4-8 | edit | cart.js | done",
        "claude-opus-4-8 | command | npm test | failed",
        "Correction · claude-opus-4-8 | edit | cart.js | done",
        "Correction · claude-opus-4-8 | command | npm test | done",
    ];
    assert_eq!(told_steps(&steps), expected);
}

#[tokio::test]
async fn a_relay_says_whose_step_it_was() {
    let part = |command: &str| {
        let steps = uses("Bash", json!({ "command": command }), false, "ok");
        program(true, &[work(&new_id(), &steps, "Done.")])
    };
    let programs = [part("make graph"), part("make picture"), part("make safe")];
    let app = app(&["claude-opus-5-5", "claude-sonnet-5-5"], &programs).await;
    let chat = app.chat().await;
    let prompt =
        "1. Implement Dijkstra shortest path graph algorithm with O((V+E) log V) priority queue\n\
                  2. Draw an interactive SVG canvas vector visualization of the shortest path\n\
                  3. Run a security scan for XSS injection vulnerabilities and harden the output";
    let body = json!({"prompt": prompt, "arbiter_mode": "off", "auto_finish": false});
    let (status, reply) = app.send(&chat, body).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    let steps = told_steps(&steps_of(&app, &chat, last(&reply)).await);
    let begins = ["Step 1 of 3 · ", "Step 2 of 3 · ", "Step 3 of 3 · "];
    assert_eq!(steps.len(), 3, "{steps:?}");
    for (step, begin) in steps.iter().zip(begins) {
        assert!(step.starts_with(begin), "{step}");
    }
    let ends = " · claude-sonnet-5-5 | command | make picture | done";
    assert!(steps[1].ends_with(ends), "{}", steps[1]);
}

/// A shop whose database is a file, so that the changed files are kept beside it.
struct Shop {
    app: App,
    chat: String,
    data: PathBuf,
}

impl Shop {
    async fn open(programs: &[Vec<Value>]) -> Self {
        let data = std::env::temp_dir().join(format!("mirk-data-{}", new_id()));
        std::fs::create_dir_all(&data).unwrap();
        let store = MirkStore::open(data.join("mirk.db")).unwrap();
        let app = app_with(store, &[OPUS, SONNET], programs).await;
        let chat = open_shop(&app).await;
        Self { app, chat, data }
    }

    async fn close(self) {
        let Self { mut app, data, .. } = self;
        app.close().await;
        drop(app);
        let _ = std::fs::remove_dir_all(data);
    }

    /// The changes of one answer, or of the whole chat.
    async fn changes(&self, answer: Option<&Value>) -> Value {
        let task = answer.map(|answer| answer["work"]["task"].as_str().unwrap());
        let task = task.map_or(String::new(), |task| format!("?task={task}"));
        let path = format!("/threads/{}/changes{task}", self.chat);
        self.app.get(&path).await
    }

    async fn file(&self, wanted: &[(&str, &str)]) -> (u16, Value) {
        let path = format!("{}/threads/{}/changes/file", self.app.base, self.chat);
        let answer = self.app.http.get(path).query(wanted).send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    /// The archives of the chat.
    fn archives(&self) -> usize {
        let folder = self.data.join("mirk.db.changes").join(&self.chat);
        folder.read_dir().map_or(0, Iterator::count)
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.app.root.join("demo").join(path), text).unwrap();
    }
}

fn told_files(changes: &Value) -> Vec<String> {
    let files = changes["files"].as_array().unwrap().iter();
    let line = |file: &Value| {
        let number = |name: &str| file[name].as_u64().map_or("?".into(), |n| n.to_string());
        format!(
            "{} {} +{} -{}",
            file["kind"].as_str().unwrap(),
            file["path"].as_str().unwrap(),
            number("additions"),
            number("deletions")
        )
    };
    files.map(line).collect()
}

/// Changes a file, and no step tells of it.
fn writes(path: &str, text: &str) -> Value {
    json!({"write": {"path": path, "text": text}})
}

#[tokio::test]
async fn the_changes_of_an_answer_over_http() {
    let id = new_id();
    let long: String = (1..=1_000).map(|n| format!("line {n}\n")).collect();
    let steps = [
        edit("cart.js", "let total = 1;\n"),
        vec![writes("yeni şey+100%.rs", &long)],
    ];
    let turns = [
        work(&id, &steps.concat(), "Done."),
        work(&id, &edit("cart.js", "let total = 2;\n"), "And again."),
        work(&id, &[], "Nothing to do."),
    ];
    let shop = Shop::open(&[program(false, &turns)]).await;
    let (app, chat) = (&shop.app, &shop.chat);
    let first = fix(app, chat, "Fix the sum of the cart").await;
    assert_eq!(
        (&first["work"]["files"], &first["work"]["sight"]),
        (&json!(2), &json!("all"))
    );
    let changes = shop.changes(Some(&first)).await;
    let expected = ["changed cart.js +1 -1", "new yeni şey+100%.rs +1000 -0"];
    assert_eq!(told_files(&changes), expected);
    assert_eq!(
        (&changes["sight"], &changes["notes"]),
        (&json!("all"), &json!([]))
    );

    let task = first["work"]["task"].as_str().unwrap();
    let (status, view) = shop
        .file(&[("task", task), ("path", "yeni şey+100%.rs")])
        .await;
    let lines = view["parts"][0]["lines"].as_array().unwrap();
    assert_eq!((status, lines.len()), (200, 1_000));
    assert_eq!(
        lines[999],
        json!({"kind": "add", "new": 1000, "text": "line 1000"})
    );

    // The person writes something in between.
    shop.write("login.js", "let mine = 1;\n");
    let second = fix(app, chat, "Fix the sum of the cart once more").await;
    let changes = shop.changes(Some(&second)).await;
    assert_eq!(told_files(&changes), ["changed cart.js +1 -1"]);
    let (_, view) = shop.file(&[("path", "cart.js")]).await;
    let texts = [("del", "let total = 0;"), ("add", "let total = 2;")];
    let lines = view["parts"][0]["lines"].as_array().unwrap();
    for (line, (kind, text)) in lines.iter().zip(texts) {
        assert_eq!((&line["kind"], &line["text"]), (&json!(kind), &json!(text)));
    }
    assert_eq!(told_files(&shop.changes(None).await), expected);
    assert_eq!(shop.archives(), 2);

    let third = fix(app, chat, "Fix the sum of the cart a last time").await;
    let changes = shop.changes(Some(&third)).await;
    let none =
        "Git shows no changed files for this answer. Files that Git ignores are not looked at.";
    assert_eq!(changes["notes"], json!([none]));
    assert_eq!(shop.changes(None).await["count"], 2);

    for wanted in [
        vec![("task", task), ("path", "login.js")],
        vec![("path", "../demo/cart.js")],
        vec![("task", "../x"), ("path", "cart.js")],
        vec![("path", "cart.js"), ("from", "login.js")],
    ] {
        let (status, body) = shop.file(&wanted).await;
        let why = "This file is not in the list of changes.";
        assert_eq!((status, &body["error"]), (404, &json!(why)), "{wanted:?}");
    }
    let path = "/threads/nobody/changes";
    let (status, body) = app.call(Method::GET, path, json!({})).await;
    assert_eq!((status, &body["error"]), (404, &json!("Thread not found")));
    let stranger = reqwest::Client::builder().no_proxy().build().unwrap();
    let path = format!("{}/threads/{chat}/changes", app.base);
    let answer = stranger.get(path).send().await.unwrap();
    assert_eq!(answer.status().as_u16(), 401);

    let empty = app.chat().await;
    let changes = app.get(&format!("/threads/{empty}/changes")).await;
    assert_eq!(changes["sight"], "none");
    let note = changes["notes"][0].as_str().unwrap();
    assert!(note.starts_with("Nothing is kept here."), "{note}");

    // The copies go with the chat.
    let path = format!("/threads/{chat}");
    let (status, body) = app.call(Method::DELETE, &path, json!({})).await;
    assert_eq!((status, shop.archives()), (200, 0), "{body}");
    shop.close().await;
}

/// Works, says that it does, and ends with `last` steps when the person stops it.
fn stopped_work(session: &str, steps: Vec<Value>, last: Vec<Value>) -> Vec<Value> {
    let mut turn = work(session, &steps, "");
    turn.truncate(turn.len() - 2);
    turn.extend([
        json!({"note": "it works"}),
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}},
            "skip_others": true}),
    ]);
    turn.extend(last);
    turn.push(
        json!({"send": {"type": "result", "subtype": "error_during_execution",
        "is_error": true, "terminal_reason": "aborted_streaming",
        "user_message_uuids": ["$message/uuid"]}}),
    );
    turn
}

#[tokio::test]
async fn a_stopped_answer_tells_what_it_changed() {
    let id = new_id();
    let steps = [
        edit("cart.js", "let total = 1;\n"),
        vec![block(
            "assistant",
            json!({"type": "text", "text": "I begin."}),
        )],
    ];
    // It takes a while to stop, and changes one more file meanwhile.
    let late = vec![json!({"wait_ms": 1500}), writes("late.js", "late\n")];
    let turns = [
        stopped_work(&id, steps.concat(), late),
        work(&id, &edit("login.js", "let login = 1;\n"), "Done."),
    ];
    let mut shop = Shop::open(&[program(false, &turns)]).await;
    let works = |app: &App| app.claude.notes().contains(&"it works".into());
    let stopped = stop_when(&shop.app, &shop.chat, works).await;
    let next = fix(&shop.app, &shop.chat, "Now the login").await;
    let changes = shop.changes(Some(&next)).await;
    assert_eq!(told_files(&changes), ["changed login.js +1 -1"]);

    let task = &stopped["work"]["task"];
    let detail = shop.app.get(&format!("/threads/{}", shop.chat)).await;
    let mut messages = detail["messages"].as_array().unwrap().iter();
    let now = messages
        .find(|message| message["work"]["task"] == *task)
        .unwrap();
    assert_eq!(
        (&now["work"]["files"], &now["work"]["sight"]),
        (&json!(2), &json!("all"))
    );
    let changes = shop.changes(Some(now)).await;
    assert_eq!(
        told_files(&changes),
        ["changed cart.js +1 -1", "new late.js +1 -0"]
    );
    let mut is_told = false;
    while let Ok(event) = shop.app.events.try_recv() {
        is_told |= matches!(event, ServerWsEvent::ChatChanged { .. });
    }
    assert!(is_told);
    shop.close().await;
}

#[tokio::test]
async fn a_tool_that_breaks_off_leaves_the_end_open() {
    let id = new_id();
    let mut turn = work(&id, &edit("cart.js", "let total = 1;\n"), "");
    turn.truncate(turn.len() - 2);
    turn.push(json!({"exit": 1}));
    let shop = Shop::open(&[program(true, &[turn])]).await;
    let body = json!({"prompt": "Fix the sum of the cart", "model_override": OPUS,
        "auto_finish": false});
    let (status, reply) = shop.app.send(&shop.chat, body).await;
    assert!(status >= 400, "{reply}");
    let detail = shop.app.get(&format!("/threads/{}", shop.chat)).await;
    let answer = last(&detail);
    assert_eq!(
        (&answer["work"]["files"], &answer["work"]["sight"]),
        (&json!(1), &json!("partly"))
    );
    // Its card is there too.
    assert_eq!(answer["code_diff"]["file_path"], "cart.js", "{answer}");
    let changes = shop.changes(Some(answer)).await;
    assert_eq!(told_files(&changes), ["changed cart.js +1 -1"]);
    assert_eq!(changes["notes"].as_array().unwrap().len(), 1);
    shop.close().await;
}

#[tokio::test]
async fn a_failed_model_and_the_one_after_it_are_one_answer() {
    // It changes a file and tells nothing of it, so another model may take over.
    let mut failing = refused(&new_id(), "API Error: the server broke down");
    failing.insert(2, writes("cart.js", "let total = 1;\n"));
    let taking_over = work(
        &new_id(),
        &edit("login.js", "let login = 1;\n"),
        "I took over.",
    );
    let shop = Shop::open(&[program(true, &[failing]), program(true, &[taking_over])]).await;
    let body = json!({"prompt": "Add one line", "arbiter_mode": "off", "auto_finish": false});
    let (status, reply) = shop.app.send(&shop.chat, body).await;
    assert_eq!(status, 200, "{reply}\n{}", shop.app.what_happened());
    let answer = last(&reply);
    assert_eq!(answer["work"]["sight"], "all");
    let changes = shop.changes(Some(answer)).await;
    let expected = ["changed cart.js +1 -1", "changed login.js +1 -1"];
    assert_eq!(told_files(&changes), expected);
    let card = answer["code_diff"]["file_path"].as_str().unwrap();
    assert_eq!(card, "cart.js, login.js");
    assert_eq!(shop.archives(), 1);
    shop.close().await;
}

#[tokio::test]
async fn a_correction_belongs_to_its_answer_and_a_message_that_never_started_to_none() {
    let id = new_id();
    let red = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let green = [edit("cart.js", "let total = 2;\n"), npm_test(GREEN)].concat();
    let turns = [work(&id, &red, "Done."), work(&id, &green, "Now it works.")];
    let no_start = vec![
        json!({"args": ["--permission-prompt-tool"], "once": true}),
        json!({"exit": 1}),
    ];
    let shop = Shop::open(&[no_start, program(false, &turns)]).await;
    let body = json!({"prompt": "Fix the sum of the cart", "model_override": OPUS,
        "auto_finish": false});
    let (status, reply) = shop.app.send(&shop.chat, body).await;
    assert!(status >= 400, "{reply}\n{}", shop.app.what_happened());
    let changes = shop.changes(None).await;
    let note = changes["notes"][0].as_str().unwrap();
    assert!(note.starts_with("Nothing is kept here."), "{note}");

    let answer = fix(&shop.app, &shop.chat, "Fix the sum of the cart").await;
    let changes = shop.changes(Some(&answer)).await;
    assert_eq!(told_files(&changes), ["changed cart.js +1 -1"]);
    let (_, view) = shop.file(&[("path", "cart.js")]).await;
    assert_eq!(view["parts"][0]["lines"][1]["text"], "let total = 2;");
    shop.close().await;
}
