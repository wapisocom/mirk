//! An earlier message is edited and sent again, and the chat goes back to what stood there before.

#[path = "support/claude_work.rs"]
mod claude_work;
#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use claude_work::*;
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{new_id, until};

const AT_FIRST: &str = "let total = 0;\n";

/// As the page sends it: nobody waits for the answer.
fn message(prompt: &str, more: Value) -> Value {
    let mut body = json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
        "auto_finish": false, "permission_mode": "auto_edit", "arbiter_mode": "off"});
    for (name, value) in more.as_object().unwrap() {
        body[name] = value.clone();
    }
    body
}

impl Shop {
    async fn say(&self, prompt: &str) {
        let (status, reply) = self.app.send(&self.chat, message(prompt, json!({}))).await;
        assert_eq!(status, 200, "{reply}\n{}", self.app.what_happened());
    }

    /// Does not wait for the answer.
    async fn begin(&self, prompt: &str) {
        let path = format!("/threads/{}/messages?wait=false", self.chat);
        let body = message(prompt, json!({}));
        let (status, reply) = self.app.call(Method::POST, &path, body).await;
        assert_eq!(status, 202, "{reply}");
    }

    async fn detail(&self) -> Value {
        self.app.get(&format!("/threads/{}", self.chat)).await
    }

    async fn texts(&self) -> Vec<String> {
        let messages = self.app.messages(&self.chat).await;
        messages.into_iter().map(|(_, text)| text).collect()
    }

    /// The id of the message of the person with this text.
    async fn id_of(&self, text: &str) -> String {
        let detail = self.detail().await;
        let mut messages = detail["messages"].as_array().unwrap().iter();
        let found = messages.find(|m| m["role"] == "user" && m["content"] == text);
        let found = found.unwrap_or_else(|| panic!("no {text} in {detail}"));
        found["message_id"].as_str().unwrap().to_string()
    }

    fn place(&self, message: &str) -> String {
        format!("/threads/{}/messages/{message}/correct", self.chat)
    }

    async fn correct(&self, old: &str, new: &str, more: Value) -> (u16, Value) {
        let path = self.place(&self.id_of(old).await);
        self.app.call(Method::POST, &path, message(new, more)).await
    }

    async fn is_answered(&self, text: &str) {
        let last = || {
            let messages = self.app.store.list_messages(&self.chat).unwrap();
            let last = messages.last().unwrap().content.clone();
            last == text && !self.session().state.is_locked()
        };
        let waited = tokio::time::timeout(tools_app::LIMIT, async {
            while !last() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        if waited.await.is_err() {
            panic!("{:?}\n{}", self.texts().await, self.app.what_happened());
        }
    }

    fn session(&self) -> mirk_core::SessionMachine {
        let store = &self.app.store;
        let thread = store.get_thread(&self.chat).unwrap().unwrap();
        store.get_or_create_session(&thread.session_id).unwrap()
    }

    async fn versions(&self) -> Vec<Value> {
        let detail = self.detail().await;
        detail["versions"].as_array().unwrap().clone()
    }

    async fn use_version(&self, version: &Value, body: Value) -> (u16, Value) {
        let id = version["id"].as_str().unwrap();
        let path = format!("/threads/{}/versions/{id}/use", self.chat);
        self.app.call(Method::POST, &path, body).await
    }

    async fn works(&self) {
        let works = || self.app.claude.notes().contains(&"it works".into());
        until("Claude works", works).await;
    }

    /// The arguments of the programs that took messages.
    fn starts(&self) -> Vec<Vec<String>> {
        let starts = self.app.claude.starts().into_iter().map(|start| start.args);
        let takes = |args: &Vec<String>| args.iter().any(|arg| arg == "--permission-prompt-tool");
        starts.filter(takes).collect()
    }
}

fn resumed(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|arg| arg == "--resume")?;
    Some(&args[at + 1])
}

#[tokio::test]
async fn a_corrected_message_stands_in_its_place_and_the_old_ones_come_back() {
    let (first, second) = (new_id(), new_id());
    let red = [edit("cart.js", "red\n"), edit("new.js", "new\n")];
    let shop = Shop::open(&[
        program(
            true,
            &[
                work(&first, &[], "A shop."),
                work(&first, &red.concat(), "It is red."),
                work(&first, &edit("login.js", "red too\n"), "That as well."),
            ],
        ),
        program(
            true,
            &[work(&second, &edit("cart.js", "blue\n"), "It is blue.")],
        ),
        program(false, &[work(&first, &[], "Red, as I said.")]),
    ])
    .await;
    shop.say("What is this?").await;
    shop.say("Paint it red").await;
    shop.say("And the login").await;
    let id = shop.id_of("Paint it red").await;

    let opened = shop.app.get(&shop.place(&id)).await;
    assert_eq!(opened["prompt"], "Paint it red");
    assert_eq!(
        (&opened["replaces"], &opened["is_working"]),
        (&json!(3), &json!(false))
    );
    let plan = &opened["plan"];
    let files = plan["files"].as_array().unwrap().iter();
    let files: Vec<&str> = files.map(|file| file["path"].as_str().unwrap()).collect();
    assert_eq!(files, ["cart.js", "login.js", "new.js"]);
    assert_eq!((&plan["left"], &opened["ends"]), (&json!([]), &json!([])));

    let back = json!({"files": {"stamp": plan["stamp"]}});
    let (status, body) = shop.correct("Paint it red", "Paint it blue", back).await;
    assert_eq!(
        (status, &body["status"]),
        (202, &json!("started")),
        "{body}"
    );
    shop.is_answered("It is blue.").await;
    let texts = shop.texts().await;
    assert_eq!(texts.len(), 5, "{texts:?}");
    assert_eq!(texts[..2], ["What is this?", "A shop."]);
    assert!(texts[2].starts_with("The files were put back"), "{texts:?}");
    assert_eq!(texts[3..], ["Paint it blue", "It is blue."]);
    assert_eq!(shop.read("cart.js"), "blue\n");
    assert_eq!(shop.read("login.js"), AT_FIRST);
    assert!(!shop.app.root.join("demo/new.js").exists());

    // The tool begins a new session, which knows what was said before and nothing of the red.
    let starts = shop.starts();
    assert_eq!((starts.len(), resumed(&starts[1])), (2, None), "{starts:?}");
    let blue = told(&shop.app).pop().unwrap();
    assert!(
        blue.contains("What is this?") && blue.contains("A shop."),
        "{blue}"
    );
    assert!(
        !blue.contains("red") && !blue.contains("And the login"),
        "{blue}"
    );
    assert!(
        !blue.contains("earlier try"),
        "the files are as they were: {blue}"
    );

    let versions = shop.versions().await;
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0]["messages"], 4);
    assert_eq!(versions[0]["at"], json!(shop.id_of("Paint it blue").await));
    let id = versions[0]["id"].as_str().unwrap();
    let path = format!("/threads/{}/versions/{id}", shop.chat);
    let version = shop.app.get(&path).await;
    let words = version["messages"].as_array().unwrap().iter();
    let words: Vec<&str> = words.map(|m| m["content"].as_str().unwrap()).collect();
    let red = [
        "Paint it red",
        "It is red.",
        "And the login",
        "That as well.",
    ];
    assert_eq!(words, red);

    // Back to the red, with its files and its session.
    let path = format!("/threads/{}/restore?version={id}", shop.chat);
    let plan = shop.app.get(&path).await;
    let body = json!({"files": {"stamp": plan["stamp"]}});
    let (status, body) = shop.use_version(&versions[0], body).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(shop.texts().await[4..], red);
    assert_eq!(shop.read("cart.js"), "red\n");
    assert_eq!(shop.read("login.js"), "red too\n");
    assert_eq!(shop.read("new.js"), "new\n");
    let versions = shop.versions().await;
    assert_eq!((versions.len(), &versions[0]["messages"]), (1, &json!(2)));

    shop.say("Which color?").await;
    let starts = shop.starts();
    assert_eq!(resumed(&starts[2]), Some(first.as_str()));
    let asked = told(&shop.app).pop().unwrap();
    // The files are as this session left them, so there is nothing to tell.
    assert_eq!(asked, "Which color?");
    assert_eq!(shop.app.claude.off_script(), [""; 0]);
    shop.close().await;
}

#[tokio::test]
async fn a_running_answer_is_stopped_for_it_and_the_waiting_message_comes_after() {
    let (first, second) = (new_id(), new_id());
    let steps = [
        edit("cart.js", "red\n"),
        vec![block(
            "assistant",
            json!({"type": "text", "text": "I begin."}),
        )],
    ];
    // What it began is written while it ends.
    let late = edit("late.js", "late\n");
    let (began, written) = (late[1].clone(), [&late[..1], &late[2..]].concat());
    let steps = [steps.concat(), vec![began]].concat();
    let late = [vec![json!({"wait_ms": 800})], written].concat();
    let shop = Shop::open(&[
        program(true, &[stopped_work(&first, steps, late)]),
        program(
            false,
            &[
                work(&second, &edit("cart.js", "blue\n"), "It is blue."),
                work(&second, &[], "Tested."),
            ],
        ),
    ])
    .await;
    shop.begin("Paint it red").await;
    shop.works().await;
    shop.begin("Then test it").await;
    assert_eq!(shop.session().pending_queue.len(), 1);

    let (status, body) = shop
        .correct("Paint it red", "Paint it blue", json!({}))
        .await;
    assert_eq!((status, &body["code"]), (409, &json!("chat_is_working")));
    assert!(shop.session().state.is_locked());
    let opened = shop
        .app
        .get(&shop.place(&shop.id_of("Paint it red").await))
        .await;
    assert_eq!(opened["is_working"], true);

    let more = json!({"stop": true, "files": {}});
    // The page asks again when the answer was lost.
    let path = shop.place(&shop.id_of("Paint it red").await);
    let name = "0123456789abcdef0123456789abcdef";
    for _ in 0..2 {
        let body = message("Paint it blue", more.clone());
        let (status, body) = shop.app.post_as(name, &path, body).await;
        assert_eq!(status, 202, "{body}");
        assert_eq!(body["task_id"], format!("t-{name}"));
    }
    shop.is_answered("Tested.").await;
    let texts = shop.texts().await;
    assert!(texts[0].starts_with("The files were put back"), "{texts:?}");
    let now = ["Paint it blue", "It is blue.", "Then test it", "Tested."];
    assert_eq!(texts[1..], now);
    assert_eq!(shop.read("cart.js"), "blue\n");
    assert!(!shop.app.root.join("demo/late.js").exists());
    let thread = shop.app.store.get_thread(&shop.chat).unwrap().unwrap();
    assert_eq!(thread.title, "Paint it blue");

    let versions = shop.versions().await;
    assert_eq!((versions.len(), &versions[0]["messages"]), (1, &json!(2)));
    let id = versions[0]["id"].as_str().unwrap();
    let messages = shop.app.store.messages_of_version(&shop.chat, id).unwrap();
    assert!(messages[1].content.contains("I begin."), "{messages:?}");
    assert_eq!(messages[1].work.as_ref().unwrap().files, 2);
    shop.close().await;
}

#[tokio::test]
async fn nothing_is_replaced_when_a_file_is_not_sure() {
    let (first, second) = (new_id(), new_id());
    let steps = vec![block(
        "assistant",
        json!({"type": "text", "text": "I begin."}),
    )];
    let shop = Shop::open(&[
        program(
            true,
            &[
                work(&first, &edit("cart.js", "red\n"), "It is red."),
                stopped_work(&first, steps, Vec::new()),
            ],
        ),
        program(
            false,
            &[
                work(&second, &[], "It is blue."),
                work(&second, &[], "Tested."),
            ],
        ),
    ])
    .await;
    shop.say("Paint it red").await;
    shop.write("cart.js", "red, and mine\n");
    shop.begin("Look at it").await;
    shop.works().await;
    shop.begin("Then test it").await;

    let more = json!({"stop": true, "files": {}});
    let (status, body) = shop.correct("Paint it red", "Paint it blue", more).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("not_clean")),
        "{body}"
    );
    assert_eq!(body["stopped"], true);
    assert_eq!(body["plan"]["files"][0]["path"], "cart.js");
    assert_eq!(shop.read("cart.js"), "red, and mine\n");
    let texts = shop.texts().await;
    assert_eq!(texts[..3], ["Paint it red", "It is red.", "Look at it"]);
    assert!(texts[3].contains("I begin."), "{texts:?}");
    assert_eq!((texts.len(), shop.versions().await.len()), (4, 0));
    // What waits does not begin while the person still decides.
    let session = shop.session();
    assert!(!session.state.is_locked());
    assert_eq!(session.pending_queue.len(), 1);
    assert!(session.pending_queue[0].held);

    let also = json!({"stamp": body["plan"]["stamp"], "also": ["cart.js"]});
    let more = json!({ "files": also });
    let (status, body) = shop.correct("Paint it red", "Paint it blue", more).await;
    assert_eq!(status, 202, "{body}");
    shop.is_answered("Tested.").await;
    assert_eq!(shop.read("cart.js"), AT_FIRST);
    assert_eq!(shop.versions().await[0]["messages"], 4);
    shop.close().await;
}

#[tokio::test]
async fn the_agent_hears_that_the_files_stayed() {
    let (first, second) = (new_id(), new_id());
    let shop = Shop::open(&[
        program(
            true,
            &[
                work(&first, &edit("cart.js", "red\n"), "It is red."),
                work(&first, &[], "Yes."),
            ],
        ),
        program(
            false,
            &[
                work(&second, &[], "It is blue."),
                work(&second, &[], "Blue."),
            ],
        ),
    ])
    .await;
    shop.say("Paint it red").await;
    shop.say("Is it red?").await;
    let (status, body) = shop
        .correct("Paint it red", "Paint it blue", json!({}))
        .await;
    assert_eq!(status, 202, "{body}");
    shop.is_answered("It is blue.").await;
    shop.say("Which color?").await;
    assert_eq!(shop.read("cart.js"), "red\n");
    let told = told(&shop.app);
    assert!(told[2].contains("an earlier try"), "{told:?}");
    assert!(told[2].ends_with("Paint it blue"), "{told:?}");
    assert!(!told[3].contains("an earlier try"), "{told:?}");
    let expected = ["Paint it blue", "It is blue.", "Which color?", "Blue."];
    assert_eq!(shop.texts().await, expected);
    shop.close().await;
}

/// Otherwise the files would stay as they are without a word.
#[tokio::test]
async fn without_git_it_says_that_the_files_stay() {
    let (first, second) = (new_id(), new_id());
    let red = edit("cart.js", "red\n");
    let shop = Shop::open(&[
        program(true, &[work(&first, &red, "It is red.")]),
        program(false, &[work(&second, &[], "It is blue.")]),
    ])
    .await;
    std::fs::rename(shop.app.root.join("demo/.git"), shop.data.join("git")).unwrap();
    shop.say("Paint it red").await;
    let place = shop.place(&shop.id_of("Paint it red").await);
    let opened = shop.app.get(&place).await;
    assert_eq!(opened["plan"], Value::Null);
    let why = opened["no_plan"].as_str().unwrap();
    assert!(why.contains("only in projects with Git"), "{why}");

    let more = json!({ "files": {} });
    let (status, body) = shop.correct("Paint it red", "Paint it blue", more).await;
    assert_eq!((status, &body["code"]), (409, &json!("no_git")), "{body}");
    assert_eq!(shop.texts().await, ["Paint it red", "It is red."]);
    let (status, body) = shop
        .correct("Paint it red", "Paint it blue", json!({}))
        .await;
    assert_eq!((status, &body["files_unknown"]), (202, &json!(false)));
    shop.is_answered("It is blue.").await;
    assert_eq!(shop.read("cart.js"), "red\n");
    shop.close().await;
}

/// Git is gone since. What Mirk made itself can still go, and the rest is not called unchanged.
#[tokio::test]
async fn without_git_a_list_is_empty_only_if_nothing_is_left() {
    let session = new_id();
    let shop = Shop::open(&[program(
        false,
        &[
            work(&session, &edit("new.js", "new\n"), "It is there."),
            work(&session, &edit(".env", "KEY=2\n"), "It is added."),
        ],
    )])
    .await;
    std::fs::write(shop.app.root.join("demo/.gitignore"), ".env\n").unwrap();
    shop.say("Make a file").await;
    shop.say("Add the key").await;
    std::fs::rename(shop.app.root.join("demo/.git"), shop.data.join("git")).unwrap();
    let ids = (
        shop.id_of("Make a file").await,
        shop.id_of("Add the key").await,
    );
    let restore = format!("/threads/{}/restore", shop.chat);

    let opened = shop.app.get(&shop.place(&ids.1)).await;
    let why = opened["no_plan"].as_str().unwrap_or_default();
    assert!(why.contains("only in projects with Git"), "{opened}");
    let plan = shop.app.get(&format!("{restore}?message={}", ids.0)).await;
    assert_eq!(plan["files"][0]["path"], "new.js", "{plan}");
    let go = json!({"message": ids.0, "stamp": plan["stamp"], "also": []});
    let (status, done) = shop.app.call(Method::POST, &restore, go).await;
    assert_eq!((status, &done["done"]), (200, &json!(1)), "{done}");
    // Now only the other file is left.
    let again = shop.app.get(&shop.place(&ids.0)).await;
    assert_eq!(again["plan"], Value::Null, "{again}");
    std::fs::remove_file(shop.app.root.join("demo/.env")).unwrap();
    let again = shop.app.get(&shop.place(&ids.0)).await;
    assert_eq!(again["plan"]["files"], json!([]), "{again}");
    shop.close().await;
}

/// The answer was stopped for it, so nobody could say before that Mirk does not know all files.
#[tokio::test]
async fn it_says_when_there_may_be_more_changed_files() {
    let (first, second) = (new_id(), new_id());
    let begins = block("assistant", json!({"type": "text", "text": "I begin."}));
    let shop = Shop::open(&[
        program(
            true,
            &[
                work(&first, &edit("cart.js", "red\n"), "It is red."),
                stopped_work(&first, vec![begins], Vec::new()),
            ],
        ),
        program(false, &[work(&second, &[], "It is blue.")]),
    ])
    .await;
    shop.say("Paint it red").await;
    // As of a model that Mirk cannot follow.
    let entries = shop.app.store.changes_in(&shop.chat, None).unwrap();
    let blind = mirk_store::TurnChanges {
        sight: mirk_core::file_changes::Sight::None,
        ..entries[0].clone()
    };
    shop.app.store.save_changes(&shop.chat, &blind).unwrap();
    shop.begin("Look at it").await;
    shop.works().await;
    let more = json!({"stop": true, "files": {}});
    let (status, body) = shop.correct("Paint it red", "Paint it blue", more).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(
        (&body["files_unknown"], &body["files_back"]),
        (&json!(true), &json!(true))
    );
    shop.is_answered("It is blue.").await;
    assert_eq!(shop.read("cart.js"), AT_FIRST);
    shop.close().await;
}

#[tokio::test]
async fn what_cannot_be_edited_says_why() {
    let id = new_id();
    let shop = Shop::open(&[program(
        false,
        &[
            work(&id, &[], "Hello."),
            stopped_work(&id, Vec::new(), Vec::new()),
        ],
    )])
    .await;
    shop.say("Hi").await;
    let app = &shop.app;
    let refused = |path: String, body: Value| async move {
        let (status, body) = app.call(Method::POST, &path, body).await;
        assert_eq!(body["stopped"], false, "{body}");
        (status, body["code"].as_str().unwrap().to_string())
    };
    let hi = shop.place(&shop.id_of("Hi").await);
    let again = || message("Again", json!({}));
    let not_found = || (404, "not_found".to_string());
    assert_eq!(refused(shop.place("user-x"), again()).await, not_found());
    let chat = "/threads/th-0/messages/user-x/correct".to_string();
    assert_eq!(refused(chat, again()).await, not_found());
    let detail = shop.detail().await;
    let answer = last(&detail)["message_id"].as_str().unwrap();
    assert_eq!(refused(shop.place(answer), again()).await, not_found());
    for text in [" ", "/compact"] {
        let (status, _) = refused(hi.clone(), message(text, json!({}))).await;
        assert_eq!(status, 400, "{text}");
    }
    let picture = message("Look", json!({"pictures": ["x.png"]}));
    assert_eq!(refused(hi.clone(), picture).await.0, 400);
    let version = format!("/threads/{}/versions/v-0/use", shop.chat);
    assert_eq!(refused(version.clone(), json!({})).await, not_found());

    // A version cannot be used in the middle of an answer.
    shop.begin("Work").await;
    shop.works().await;
    let busy = (409, "chat_is_working".to_string());
    assert_eq!(refused(version, json!({})).await, busy);
    assert_eq!(refused(hi, again()).await, busy);
    shop.app.stop(&shop.chat).await;
    let texts = shop.texts().await;
    assert_eq!(texts[..3], ["Hi", "Hello.", "Work"]);

    // The beginning of this chat is not in Mirk.
    let store = &shop.app.store;
    let other = shop.app.chat().await;
    for (name, role) in [
        (format!("error-earlier-{other}"), "assistant"),
        ("user-o".into(), "user"),
    ] {
        let record = json!({"message_id": name, "thread_id": other, "seq": 0, "role": role,
            "content": "x", "needs_approval": false, "created_at": "2026-12-20T10:00:00Z"});
        let record = serde_json::from_value(record).unwrap();
        store.append_message(&record).unwrap();
    }
    let path = format!("/threads/{other}/messages/user-o/correct");
    let missing = (409, "earlier_messages_missing".to_string());
    assert_eq!(refused(path, again()).await, missing);
    shop.close().await;
}

/// What the replaced session left running ends with it, and what somebody writes into that session
/// afterwards does not come into the chat.
#[tokio::test]
async fn the_old_session_is_let_go() {
    let (first, second) = (new_id(), new_id());
    let mut serves = uses(
        "Bash",
        json!({"command": "npm run dev", "run_in_background": true}),
        false,
        "started",
    );
    serves.push(
        json!({"send": {"type": "system", "subtype": "background_tasks_changed",
        "session_id": first, "tasks": [{"task_id": "one", "task_type": "local_bash",
            "description": "Shop"}]}}),
    );
    let shop = Shop::open(&[
        program(true, &[work(&first, &serves, "It runs.")]),
        program(
            false,
            &[
                work(&second, &[], "It waits."),
                work(&second, &[], "Still."),
            ],
        ),
    ])
    .await;
    shop.say("Start the shop").await;
    let running = || mirk_bridge::agents::background_tasks(&first).len();
    assert_eq!(running(), 1);
    let opened = shop
        .app
        .get(&shop.place(&shop.id_of("Start the shop").await))
        .await;
    assert_eq!(opened["ends"], json!(["Shop"]));
    let (status, body) = shop.correct("Start the shop", "Only look", json!({})).await;
    assert_eq!(status, 202, "{body}");
    shop.is_answered("It waits.").await;
    until("the end of the server", || running() == 0).await;

    let files = shop.app.root.join("home/.claude/projects/demo");
    std::fs::create_dir_all(&files).unwrap();
    let line = json!({"type": "user", "sessionId": first, "uuid": new_id(),
        "cwd": shop.app.root.join("demo"), "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {"role": "user", "content": "Written in the terminal"}});
    std::fs::write(files.join(format!("{first}.jsonl")), format!("{line}\n")).unwrap();
    for _ in 0..3 {
        let scan = "/external-sessions/scan";
        let (status, body) = shop.app.call(Method::POST, scan, json!({})).await;
        assert_eq!(status, 200, "{body}");
    }
    shop.say("And now?").await;
    let expected = ["Only look", "It waits.", "And now?", "Still."];
    assert_eq!(shop.texts().await, expected);
    assert_eq!(shop.app.chats().await, [shop.chat.as_str()]);
    shop.close().await;
}
