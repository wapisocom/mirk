//! Claude Code that works in a project: it runs commands, edits files, is tested and reviewed.

#![allow(dead_code)] // Not every test uses every part.

use super::tools_app::{claude_menu, codex, new_id, says, until, App};
use mirk_bridge::ProviderId;
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::path::PathBuf;

pub const CLAUDE: &[ProviderId] = &[ProviderId::ClaudeCode];
pub const OPUS: &str = "claude-opus-4-8";
pub const SONNET: &str = "claude-sonnet-4-6";

/// The next part of the script: one program that takes `turns` messages.
pub fn program(once: bool, turns: &[Vec<Value>]) -> Vec<Value> {
    let start = vec![
        json!({"args": ["--permission-prompt-tool"], "once": once}),
        json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}},
        }}}),
    ];
    [&[start], turns].concat().concat()
}

pub fn block(role: &str, content: Value) -> Value {
    json!({"send": {"type": role, "uuid": new_id(), "parent_tool_use_id": null,
        "message": {"content": [content]}}})
}

/// Claude uses a tool and gets what it gives.
pub fn uses(tool: &str, input: Value, is_error: bool, output: &str) -> Vec<Value> {
    let id = new_id();
    vec![
        block(
            "assistant",
            json!({"type": "tool_use", "id": id, "name": tool, "input": input}),
        ),
        block(
            "user",
            json!({"type": "tool_result", "tool_use_id": id, "is_error": is_error,
                "content": output}),
        ),
    ]
}

/// A turn that runs `command`, gets its result and then says `text`.
pub fn turn(session: &str, command: Option<(&str, bool, &str)>, text: &str) -> Vec<Value> {
    let run = command.map(|(command, is_error, output)| {
        let input = json!({ "command": command });
        uses("Bash", input, is_error, output)
    });
    work(session, &run.unwrap_or_default(), text)
}

/// A turn that plays `steps` and then says `text`.
pub fn work(session: &str, steps: &[Value], text: &str) -> Vec<Value> {
    let mut steps = [
        &[
            json!({"expect": {"type": "user"}, "as": "message"}),
            json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
        ],
        steps,
    ]
    .concat();
    steps.push(block("assistant", json!({"type": "text", "text": text})));
    steps.push(json!({"send": {
        "type": "result", "subtype": "success", "is_error": false, "result": text,
        "terminal_reason": "completed", "num_turns": 1, "user_message_uuids": ["$message/uuid"],
        "usage": {"input_tokens": 3, "output_tokens": 7},
    }}));
    steps
}

/// A turn that ends without an answer, because of `why`.
pub fn refused(session: &str, why: &str) -> Vec<Value> {
    let mut steps = work(session, &[], "");
    steps.truncate(2);
    steps.push(
        json!({"send": {"type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "result": why}}),
    );
    steps
}

pub async fn app(models: &[&str], programs: &[Vec<Value>]) -> App {
    app_with(MirkStore::open_in_memory().unwrap(), models, programs).await
}

pub async fn app_with(store: MirkStore, models: &[&str], programs: &[Vec<Value>]) -> App {
    let parts = [&[says(&["agents"], "[]")], programs].concat();
    let model = |id: &&str| {
        json!({"value": id, "displayName": id, "supportsEffort": true,
            "supportedEffortLevels": ["low", "medium", "high", "max"]})
    };
    let models = models.iter().map(model).collect();
    App::start_with(store, claude_menu(models, &parts), codex(&[]), CLAUDE).await
}

pub fn last(reply: &Value) -> &Value {
    reply["messages"].as_array().unwrap().last().unwrap()
}

pub const FABLE: &str = "claude-fable-5-2";
pub const RED: bool = true;
pub const GREEN: bool = false;

pub fn npm_test(is_red: bool) -> Vec<Value> {
    let output = match is_red {
        true => "Exit code 1\n1 failed, 3 passed",
        false => "4 passed",
    };
    uses("Bash", json!({"command": "npm test"}), is_red, output)
}

pub fn edit(path: &str, text: &str) -> Vec<Value> {
    let input = json!({"file_path": path, "old_string": "a", "new_string": "b"});
    let write = json!({"write": {"path": path, "text": text}});
    [vec![write], uses("Edit", input, false, "Edited")].concat()
}

/// One look of the Judge, as `claude -p --output-format json` prints it.
pub fn judge(score: u32, safety: u32) -> Vec<Value> {
    let review = json!({"score": score, "summary": "One thing.",
        "criteria": {"correctness": score, "completeness": score, "safety": safety, "clarity": 98},
        "verdict": if score < 80 { "needs_changes" } else { "advisory" },
        "issues": [{"severity": "medium", "text": "The name is wrong"}]});
    let printed = json!({"type": "result", "is_error": false, "result": review.to_string(),
        "usage": {"input_tokens": 40, "output_tokens": 5}});
    vec![
        json!({"args": ["--output-format", "json"], "once": true}),
        json!({"raw": printed.to_string()}),
        json!({"exit": 0}),
    ]
}

/// A project with a shop, and Claude that plays `turns` in one session. The Judge has the words of
/// `reviews`, one after the other.
pub async fn shop(turns: &[Vec<Value>], reviews: &[Vec<Value>]) -> (App, String) {
    shop_with(&[&[program(false, turns)], reviews].concat()).await
}

pub async fn shop_with(programs: &[Vec<Value>]) -> (App, String) {
    let app = app(&[OPUS, FABLE], programs).await;
    let chat = open_shop(&app).await;
    (app, chat)
}

/// Makes the project of the shop, and a chat in it.
pub async fn open_shop(app: &App) -> String {
    let folder = app.root.join("demo");
    for file in ["cart.js", "login.js"] {
        std::fs::write(folder.join(file), "let total = 0;\n").unwrap();
    }
    let git = |args: &[&str]| {
        let person = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let mut git = std::process::Command::new("git");
        let done = git.current_dir(&folder).args(person).args(args).output();
        let done = done.unwrap();
        let said = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{args:?}: {} {said}", done.status);
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "first"]);
    app.chat().await
}

/// Sends the message with the Judge on Auto, and gives the answer.
pub async fn fix(app: &App, chat: &str, prompt: &str) -> Value {
    let body = json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
        "auto_finish": false});
    let (status, reply) = app.send(chat, body).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    last(&reply).clone()
}

pub fn reviews(app: &App) -> usize {
    let starts = app.claude.starts().into_iter();
    starts
        .filter(|start| start.args.contains(&"json".to_string()))
        .count()
}

/// What the tool was told, the messages of the person included.
pub fn told(app: &App) -> Vec<String> {
    let lines = app.claude.received().into_iter();
    lines
        .filter(|line| line["type"] == "user")
        .map(|line| line["message"]["content"].as_str().unwrap().to_owned())
        .collect()
}

/// Sends a message, stops it when it `is_time` and gives what stays in the chat.
pub async fn stop_when(app: &App, chat: &str, is_time: impl Fn(&App) -> bool) -> Value {
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Fix the sum of the cart", "model_override": OPUS,
        "effort_override": "high", "auto_finish": false});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    until("the time to stop", || is_time(app)).await;
    app.stop(chat).await;
    let _ = sending.await;
    let detail = app.get(&format!("/threads/{chat}")).await;
    last(&detail).clone()
}

/// Works, says that it does, and ends with `last` steps when the person stops it.
pub fn stopped_work(session: &str, steps: Vec<Value>, last: Vec<Value>) -> Vec<Value> {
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

/// A shop whose database is a file, so that the changed files are kept beside it.
pub struct Shop {
    pub app: App,
    pub chat: String,
    pub data: PathBuf,
}

impl Shop {
    pub async fn open(programs: &[Vec<Value>]) -> Self {
        let data = std::env::temp_dir().join(format!("mirk-data-{}", new_id()));
        std::fs::create_dir_all(&data).unwrap();
        let store = MirkStore::open(data.join("mirk.db")).unwrap();
        let app = app_with(store, &[OPUS, SONNET], programs).await;
        let chat = open_shop(&app).await;
        Self { app, chat, data }
    }

    pub async fn close(self) {
        let Self { mut app, data, .. } = self;
        app.close().await;
        drop(app);
        let _ = std::fs::remove_dir_all(data);
    }

    pub fn write(&self, path: &str, text: &str) {
        std::fs::write(self.app.root.join("demo").join(path), text).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.app.root.join("demo").join(path)).unwrap_or_default()
    }
}
