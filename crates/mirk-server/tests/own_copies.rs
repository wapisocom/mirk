//! A chat works in a copy of its project of its own, and its work comes into the project when the person
//! says so.

#[path = "support/claude_work.rs"]
mod claude_work;
#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use claude_work::*;
use reqwest::Method;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tools_app::{new_id, until};

const AT_FIRST: &str = "let total = 0;\n";

fn message(prompt: &str, more: Value) -> Value {
    let mut body = json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
        "auto_finish": false, "permission_mode": "auto_edit", "arbiter_mode": "off"});
    for (name, value) in more.as_object().unwrap() {
        body[name] = value.clone();
    }
    body
}

impl Shop {
    async fn say_in(&self, chat: &str, prompt: &str) {
        let (status, reply) = self.app.send(chat, message(prompt, json!({}))).await;
        assert_eq!(status, 200, "{reply}\n{}", self.app.what_happened());
    }

    /// Does not wait for the answer.
    async fn begin_in(&self, chat: &str, prompt: &str, more: Value) -> (u16, Value) {
        let path = format!("/threads/{chat}/messages?wait=false");
        self.app
            .call(Method::POST, &path, message(prompt, more))
            .await
    }

    async fn post(&self, what: &str, body: Value) -> (u16, Value) {
        let path = format!("/threads/{}/copy{what}", self.chat);
        self.app.call(Method::POST, &path, body).await
    }

    async fn copy(&self) -> Value {
        self.app.get(&format!("/threads/{}/copy", self.chat)).await
    }

    async fn plan(&self) -> Value {
        self.app
            .get(&format!("/threads/{}/copy/plan", self.chat))
            .await
    }

    /// The folder that the chat works in.
    /// By its real name, as Mirk notes it.
    fn project(&self) -> PathBuf {
        let project = self.app.root.join("demo").canonicalize().unwrap();
        PathBuf::from(project.to_string_lossy().replace(r"\\?\", ""))
    }

    fn folder(&self) -> PathBuf {
        let thread = self.app.store.get_thread(&self.chat).unwrap().unwrap();
        PathBuf::from(thread.working_dir.unwrap())
    }

    async fn last_text(&self) -> String {
        let messages = self.app.messages(&self.chat).await;
        messages.last().unwrap().1.clone()
    }

    async fn is_idle(&self, chat: &str) {
        let store = &self.app.store;
        let session = store.get_thread(chat).unwrap().unwrap().session_id;
        let is_idle = || {
            let session = store.get_or_create_session(&session).unwrap();
            !session.state.is_locked() && session.pending_queue.is_empty()
        };
        until("the end of the answer", is_idle).await;
    }
}

/// Git may write a copy with the line ends of Windows.
fn read(folder: &Path, name: &str) -> String {
    let text = std::fs::read_to_string(folder.join(name)).unwrap_or_default();
    text.replace("\r\n", "\n")
}

fn names(files: &Value) -> Vec<String> {
    let files = files.as_array().unwrap().iter();
    let name = |file: &Value| file["path"].as_str().or(file.as_str()).unwrap().to_string();
    files.map(name).collect()
}

fn resumed(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--resume")
}

#[tokio::test]
async fn the_work_of_a_copy_comes_into_the_project_and_can_be_taken_back() {
    let ids = [new_id(), new_id(), new_id(), new_id()];
    let red = [edit("cart.js", "red\n"), edit("new.js", "new\n")].concat();
    let shop = Shop::open(&[
        program(true, &[work(&ids[0], &[], "A shop.")]),
        program(true, &[work(&ids[1], &red, "It is red.")]),
        program(true, &[work(&ids[2], &[], "Here again.")]),
        program(false, &[work(&ids[3], &[], "In the copy.")]),
    ])
    .await;
    let project = shop.project();
    shop.write("login.js", "mine\n");
    shop.say_in(&shop.chat, "What is this?").await;
    let before = shop.copy().await;
    assert_eq!(
        (&before["copy"], &before["can_copy"]),
        (&Value::Null, &json!(true))
    );

    let (status, thread) = shop.post("", json!({"words": "Paint the cart"})).await;
    assert_eq!(status, 200, "{thread}");
    let folder = shop.folder();
    let home = project.parent().unwrap().join("home");
    assert!(folder.starts_with(home), "{folder:?}");
    assert!(folder.ends_with("demo"), "{folder:?}");
    assert_eq!(thread["copy"]["files"], 0);
    assert_eq!(thread["folder"], "demo", "it stays at its project");
    assert_eq!(
        read(&folder, "login.js"),
        "mine\n",
        "with what is not committed"
    );
    // The same request again makes no second one.
    let (status, again) = shop.post("", json!({})).await;
    assert_eq!((status, &again["copy"]["id"]), (200, &thread["copy"]["id"]));

    shop.say_in(&shop.chat, "Paint it red").await;
    assert_eq!(
        (shop.read("cart.js"), shop.read("new.js")),
        (AT_FIRST.to_string(), String::new())
    );
    let heard = told(&shop.app).pop().unwrap();
    assert!(heard.contains("works in a copy of the project"), "{heard}");
    assert!(heard.contains("A shop."), "{heard}");
    let starts = shop.app.claude.starts();
    assert!(!resumed(&starts.last().unwrap().args), "{starts:?}");

    let plan = shop.plan().await;
    assert_eq!(names(&plan["files"]), ["cart.js", "new.js"], "{plan}");
    assert_eq!(plan["files"][1]["kind"], "new");
    for none in ["conflicts", "kept", "both_versions", "left_out"] {
        assert_eq!(plan[none], json!([]), "{none}");
    }
    assert_eq!(shop.copy().await["copy"]["files"], 2);
    let (status, body) = shop.post("/add", json!({"stamp": "old"})).await;
    assert_eq!((status, &body["code"]), (409, &json!("plan_changed")));
    assert_eq!(body["plan"], plan);

    let (status, done) = shop.post("/add", json!({"stamp": plan["stamp"]})).await;
    assert_eq!((status, &done["done"]), (200, &json!(2)), "{done}");
    assert_eq!(
        (shop.read("cart.js"), shop.read("new.js")),
        ("red\n".to_string(), "new\n".to_string())
    );
    assert_eq!(shop.read("login.js"), "mine\n");
    let words = shop.last_text().await;
    assert!(
        words.starts_with("The user added your work from this copy to the project."),
        "{words}"
    );
    let copy = shop.copy().await["copy"].clone();
    assert_eq!(
        (&copy["files"], &copy["is_brought"]),
        (&json!(0), &json!(true))
    );
    // It is the same work, in one project.
    let path = format!("/threads/{}/changes", shop.chat);
    let changes = shop.app.get(&path).await;
    assert_eq!(names(&changes["files"]), ["cart.js", "new.js"], "{changes}");
    // Nothing to add is no change.
    let plan = shop.plan().await;
    assert_eq!(plan["files"], json!([]));

    // It is taken back in the project, though the chat works in its copy.
    let undo = json!({"undo": done["task"], "only_if_clean": true});
    let path = format!("/threads/{}/restore", shop.chat);
    let (status, body) = shop.app.call(Method::POST, &path, undo).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(shop.read("cart.js"), AT_FIRST);
    assert!(!project.join("new.js").exists());
    assert_eq!(read(&folder, "cart.js"), "red\n");
    until("the number of files that are not in the project", || {
        let copy = shop.app.store.copy_of_chat(&shop.chat).unwrap();
        copy.unwrap().files == 2
    })
    .await;
    assert_eq!(names(&shop.plan().await["files"]), ["cart.js", "new.js"]);

    // Something would be lost, so the person is asked.
    let (status, body) = shop.post("/remove", json!({})).await;
    assert_eq!((status, &body["code"]), (409, &json!("would_lose")));
    assert_eq!(names(&body["losing"]["files"]), ["cart.js", "new.js"]);
    let (status, body) = shop.post("/remove", json!({"sure": true})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["copy"], Value::Null);
    assert_eq!(shop.folder(), project);
    assert!(!folder.exists());
    let copy = shop.copy().await;
    assert_eq!(copy["copy"]["state"], "removed");
    assert_eq!(copy["can_copy"], true);
    shop.say_in(&shop.chat, "And now?").await;
    let heard = told(&shop.app).pop().unwrap();
    assert!(
        heard.contains("works in the project itself again"),
        "{heard}"
    );

    let (status, body) = shop.post("/back", json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(shop.folder(), folder);
    assert_eq!(read(&folder, "cart.js"), "red\n");
    assert_eq!(names(&shop.plan().await["files"]), ["cart.js", "new.js"]);

    // Somebody deletes its folder. Mirk has the files.
    shop.say_in(&shop.chat, "Still there?").await;
    until("the look at the copy", || {
        let copy = shop.app.store.copy_of_chat(&shop.chat).unwrap();
        copy.unwrap().last.is_some()
    })
    .await;
    for session in &ids {
        mirk_bridge::agents::let_go(session);
    }
    let gone = || std::fs::remove_dir_all(&folder).is_ok() || !folder.exists();
    until("the end of the folder", gone).await;
    let (status, body) = shop.begin_in(&shop.chat, "Go on", json!({})).await;
    assert_eq!((status, &body["code"]), (409, &json!("copy_missing")));
    assert_eq!(shop.copy().await["copy"]["is_missing"], true);
    let (status, body) = shop.post("/back", json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(read(&folder, "new.js"), "new\n");
    shop.close().await;
}

#[tokio::test]
async fn the_chat_joins_what_both_sides_changed() {
    let id = new_id();
    let shop = Shop::open(&[program(
        false,
        &[
            work(&id, &edit("cart.js", "red\n"), "It is red."),
            work(&id, &edit("cart.js", "red and green\n"), "It is both."),
        ],
    )])
    .await;
    let (status, body) = shop.post("", json!({})).await;
    assert_eq!(status, 200, "{body}");
    shop.say_in(&shop.chat, "Paint it red").await;
    shop.write("cart.js", "green\n");
    shop.write("login.js", "mine\n");

    let plan = shop.plan().await;
    assert_eq!(names(&plan["conflicts"]), ["cart.js"], "{plan}");
    let stamp = json!({"stamp": plan["stamp"]});
    let (status, body) = shop.post("/add", stamp.clone()).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("conflicts")),
        "{body}"
    );
    assert_eq!(shop.read("cart.js"), "green\n");

    let (status, body) = shop.post("/join", stamp).await;
    assert_eq!(status, 200, "{body}");
    let words = body["message"].as_str().unwrap();
    assert!(words.contains("the same lines: cart.js."), "{words}");
    let text = read(&shop.folder(), "cart.js");
    assert!(text.contains("red\n") && text.contains("green\n"), "{text}");
    assert!(text.contains("<<<<<<< the project now"), "{text}");
    assert_eq!(read(&shop.folder(), "login.js"), "mine\n");
    assert_eq!(shop.read("cart.js"), "green\n", "nothing in the project");
    // What others did in the project is no work of this chat.
    let path = format!("/threads/{}/changes", shop.chat);
    let changes = shop.app.get(&path).await;
    assert_eq!(names(&changes["files"]), ["cart.js"], "{changes}");

    // Half joined files do not come into the project.
    let plan = shop.plan().await;
    assert_eq!(names(&plan["both_versions"]), ["cart.js"], "{plan}");
    assert_eq!(
        shop.copy().await["copy"]["both_versions"],
        json!(["cart.js"])
    );
    let (status, body) = shop.post("/add", json!({"stamp": plan["stamp"]})).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("both_versions")),
        "{body}"
    );

    shop.say_in(&shop.chat, words).await;
    let plan = shop.plan().await;
    assert_eq!(names(&plan["files"]), ["cart.js"], "{plan}");
    assert_eq!(
        (&plan["conflicts"], &plan["both_versions"]),
        (&json!([]), &json!([]))
    );
    let (status, body) = shop.post("/add", json!({"stamp": plan["stamp"]})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(shop.read("cart.js"), "red and green\n");
    let (status, body) = shop.post("/remove", json!({})).await;
    assert_eq!(status, 200, "nothing would be lost: {body}");
    shop.close().await;
}

/// Two chats in one project: the second one waits, or works in a copy.
#[tokio::test]
async fn the_person_decides_what_a_second_chat_does_in_a_folder() {
    let ids = [new_id(), new_id(), new_id()];
    let shop = Shop::open(&[
        program(
            true,
            &[stopped_work(&ids[0], edit("cart.js", "red\n"), Vec::new())],
        ),
        program(
            true,
            &[work(&ids[1], &edit("cart.js", "blue\n"), "It is blue.")],
        ),
        program(false, &[work(&ids[2], &[], "I waited.")]),
    ])
    .await;
    let first = shop.app.chat().await;
    let third = {
        // A new chat is only made when the last one is used.
        shop.begin_in(&first, "Paint it red", json!({})).await;
        until("Claude works", || {
            shop.app.claude.notes().contains(&"it works".into())
        })
        .await;
        shop.app.chat().await
    };
    assert!(third != shop.chat && third != first);

    let ask = json!({"beside": "ask"});
    let (status, body) = shop
        .begin_in(&shop.chat, "Paint it blue", ask.clone())
        .await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("folder_busy")),
        "{body}"
    );
    assert_eq!(body["chats"][0]["thread_id"], json!(first));
    assert_eq!(body["chats"][0]["waits_for_answer"], false);
    assert_eq!(body["can_copy"], true);
    assert!(shop.app.messages(&shop.chat).await.is_empty());
    // A plan changes nothing, so nobody is asked.
    let (status, body) = shop
        .begin_in(&third, "Later", json!({"beside": "wait"}))
        .await;
    assert_eq!(status, 202, "{body}");

    let (status, body) = shop.post("", json!({"words": "Paint it blue"})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = shop.begin_in(&shop.chat, "Paint it blue", ask).await;
    assert_eq!(status, 202, "{body}");
    shop.is_idle(&shop.chat).await;
    assert_eq!(shop.last_text().await, "It is blue.");
    assert_eq!(read(&shop.folder(), "cart.js"), "blue\n");
    assert_eq!(shop.read("cart.js"), "red\n");

    // The third one still waits, and begins when the first one has ended.
    let words = |chat: &str| {
        let messages = shop.app.store.list_messages(chat).unwrap();
        messages.last().map(|message| message.content.clone())
    };
    assert_ne!(words(&third).as_deref(), Some("I waited."));
    shop.app.stop(&first).await;
    shop.is_idle(&third).await;
    assert_eq!(words(&third).as_deref(), Some("I waited."));
    shop.close().await;
}

#[tokio::test]
async fn a_chat_is_not_deleted_together_with_work_that_is_nowhere_else() {
    let id = new_id();
    let red = edit("cart.js", "red\n");
    let shop = Shop::open(&[program(false, &[work(&id, &red, "It is red.")])]).await;
    let (status, body) = shop.post("", json!({})).await;
    assert_eq!(status, 200, "{body}");
    shop.say_in(&shop.chat, "Paint it red").await;
    let folder = shop.folder();

    // A new chat begins in the project, also when the page names the folder of the copy.
    let body = json!({"folder": "demo", "working_dir": folder});
    let (status, thread) = shop.app.call(Method::POST, "/threads", body).await;
    assert!(status < 300, "{thread}");
    let dir = PathBuf::from(thread["working_dir"].as_str().unwrap());
    assert_eq!(dir, shop.project());

    let path = format!("/threads/{}", shop.chat);
    let (status, body) = shop.app.call(Method::DELETE, &path, json!({})).await;
    assert_eq!(
        (status, &body["code"]),
        (409, &json!("would_lose")),
        "{body}"
    );
    assert_eq!(names(&body["losing"]["files"]), ["cart.js"]);
    assert!(folder.exists());
    let path = format!("{path}?sure=true");
    let (status, body) = shop.app.call(Method::DELETE, &path, json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!folder.exists());
    assert_eq!(shop.read("cart.js"), AT_FIRST);
    shop.close().await;
}
