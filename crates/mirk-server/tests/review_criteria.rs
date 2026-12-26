//! What a person relies on when Mirk says that something is done: the same model goes on with a
//! task, a failed test keeps it open, and questions from before are no steps.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use mirk_bridge::ProviderId;
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude_menu, codex, new_id, says, until, App};

const CLAUDE: &[ProviderId] = &[ProviderId::ClaudeCode];
const OPUS: &str = "claude-opus-4-8";
const SONNET: &str = "claude-sonnet-4-6";

/// The next part of the script: one program that takes `turns` messages.
fn program(once: bool, turns: &[Vec<Value>]) -> Vec<Value> {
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

fn block(role: &str, content: Value) -> Value {
    json!({"send": {"type": role, "uuid": new_id(), "parent_tool_use_id": null,
        "message": {"content": [content]}}})
}

/// A turn that runs `command`, gets its result and then says `text`.
fn turn(session: &str, command: Option<(&str, bool, &str)>, text: &str) -> Vec<Value> {
    let mut steps = vec![
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
    ];
    if let Some((command, is_error, output)) = command {
        steps.push(block(
            "assistant",
            json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": command}}),
        ));
        steps.push(block(
            "user",
            json!({"type": "tool_result", "tool_use_id": "t1", "is_error": is_error,
                "content": output}),
        ));
    }
    steps.push(block("assistant", json!({"type": "text", "text": text})));
    steps.push(json!({"send": {
        "type": "result", "subtype": "success", "is_error": false, "result": text,
        "terminal_reason": "completed", "num_turns": 1, "user_message_uuids": ["$message/uuid"],
        "usage": {"input_tokens": 3, "output_tokens": 7},
    }}));
    steps
}

async fn app(models: &[&str], programs: &[Vec<Value>]) -> App {
    let parts = [&[says(&["agents"], "[]")], programs].concat();
    let model = |id: &&str| {
        json!({"value": id, "displayName": id, "supportsEffort": true,
            "supportedEffortLevels": ["low", "medium", "high", "max"]})
    };
    let models = models.iter().map(model).collect();
    App::start(claude_menu(models, &parts), codex(&[]), CLAUDE).await
}

fn last(reply: &Value) -> &Value {
    reply["messages"].as_array().unwrap().last().unwrap()
}

fn statuses(reply: &Value) -> Vec<&str> {
    let tasks = reply["tasks"].as_array().unwrap().iter();
    tasks.map(|task| task["status"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_failed_test_keeps_the_task_open_until_it_passes() {
    let id = new_id();
    let failed = Some(("npm test", true, "Exit code 1\n1 failed, 3 passed"));
    let turns = [
        turn(&id, failed, "Düzelttim, test geçti."),
        turn(&id, None, "Now it is really fixed."),
        turn(&id, Some(("npm test", false, "4 passed")), "All pass."),
    ];
    let app = app(&[OPUS], &[program(false, &turns)]).await;
    let chat = app.chat().await;
    // One effort, so that one program takes all messages.
    let say =
        |prompt: &str| json!({"prompt": prompt, "arbiter_mode": "off", "effort_override": "high"});

    let (status, reply) = app.send(&chat, say("Fix the failing test")).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    assert_eq!(reply["status"], "needs_changes");
    assert_eq!(reply["session"]["state"], "NEEDS_CHANGES");
    assert_eq!(statuses(&reply), ["needs_changes"]);
    let answer = last(&reply);
    assert_eq!(answer["content"], "Düzelttim, test geçti.", "it is saved");
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["verdict"], "needs_changes");
    assert_eq!(verdict["tests"]["status"], "failed");
    assert_eq!(verdict["tests"]["runs"][0]["exit_code"], 1);
    assert!(verdict["score"].as_f64().unwrap() <= 70.0, "{verdict}");

    // Nobody can clear away what is still open, and saying it is fixed changes nothing.
    let path = format!("/threads/{chat}/tasks/clear");
    let (_, _) = app.call(Method::POST, &path, json!({})).await;
    let (_, reply) = app.send(&chat, say("Is it done?")).await;
    assert_eq!(statuses(&reply), ["needs_changes", "completed"], "{reply}");
    assert_eq!(last(&reply)["arbiter"]["verdict"], "unverified");

    let (_, reply) = app.send(&chat, say("Run the tests again")).await;
    assert_eq!(reply["status"], "completed");
    assert_eq!(last(&reply)["arbiter"]["tests"]["status"], "passed");
    assert_eq!(statuses(&reply), ["completed"; 3]);
    assert_eq!(reply["session"]["state"], "COMPLETED");
}

#[tokio::test]
async fn the_task_list_of_the_agent_is_shown_while_it_works() {
    let id = new_id();
    let calls = |name: &str, step: &str, input: Value| {
        block(
            "assistant",
            json!({"type": "tool_use", "id": step, "name": name, "input": input}),
        )
    };
    let result = |step: &str, text: &str| {
        block(
            "user",
            json!({"type": "tool_result", "tool_use_id": step, "content": text}),
        )
    };
    let mut steps = turn(&id, None, "Done.");
    let work = [
        calls("TaskCreate", "a", json!({"subject": "Read the code"})),
        result("a", "Task #1 created successfully: Read the code"),
        calls("TaskCreate", "b", json!({"subject": "Fix the bug"})),
        result("b", "Task #2 created successfully: Fix the bug"),
        calls(
            "TaskUpdate",
            "c",
            json!({"taskId": "1", "status": "completed"}),
        ),
        calls(
            "TaskUpdate",
            "d",
            json!({"taskId": "2", "status": "in_progress"}),
        ),
    ];
    steps.splice(2..2, work);
    let mut app = app(&[OPUS], &[program(false, &[steps])]).await;
    let chat = app.chat().await;
    app.ask(&chat, "Fix it").await;

    let mut shown = Vec::new();
    while let Ok(event) = app.events.try_recv() {
        if let mirk_core::protocol::ServerWsEvent::PlanUpdated { plan, .. } = event {
            shown.push(plan.steps.len());
        }
    }
    assert_eq!(shown, [1, 2, 2, 2], "each change is told");
    let detail = app.get(&format!("/threads/{chat}")).await;
    let plan = &detail["plan"];
    assert_eq!(plan["model_name"], OPUS);
    let question = &detail["messages"][0]["message_id"];
    let task_id = plan["task_id"].as_str().unwrap();
    assert_eq!(*question, format!("user-{task_id}"), "whose list it is");
    let steps = plan["steps"].as_array().unwrap().iter();
    let view: Vec<_> = steps.map(|s| (&s["title"], &s["status"])).collect();
    let (first, second) = (json!("Read the code"), json!("Fix the bug"));
    let (done, now) = (json!("completed"), json!("in_progress"));
    assert_eq!(view, [(&first, &done), (&second, &now)]);
}

#[tokio::test]
async fn an_edit_after_the_test_needs_a_new_test() {
    let id = new_id();
    let edit = |path: &str, is_error: bool| {
        let input = json!({"file_path": path, "old_string": "a", "new_string": "b"});
        [
            block(
                "assistant",
                json!({"type": "tool_use", "id": "e1", "name": "Edit", "input": input}),
            ),
            block(
                "user",
                json!({"type": "tool_result", "tool_use_id": "e1", "is_error": is_error,
                    "content": "-"}),
            ),
        ]
    };
    let edits = [
        edit("/work/shop/cart.js", false),
        edit("/work/shop/cart.js", true),
        edit("/home/me/.claude/projects/shop/memory/note.md", false),
    ];
    let turns = edits.map(|edit| {
        let mut steps = turn(&id, Some(("npm test", false, "4 passed")), "All pass.");
        steps.splice(4..4, edit);
        steps
    });
    let app = app(&[OPUS], &[program(false, &turns)]).await;
    let chat = app.chat().await;
    let say = json!({"prompt": "Fix the cart", "arbiter_mode": "off", "effort_override": "high"});
    for wanted in ["unverified", "passed", "passed"] {
        let (status, reply) = app.send(&chat, say.clone()).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
        assert_eq!(last(&reply)["arbiter"]["tests"]["status"], wanted);
    }
}

#[tokio::test]
async fn a_task_closes_only_when_its_own_tests_pass() {
    let id = new_id();
    let turns = [
        turn(&id, Some(("npm test", true, "Exit code 1")), "One."),
        turn(&id, Some(("cargo test", true, "Exit code 101")), "Two."),
        turn(&id, Some(("npm test -- --silent", false, "ok")), "Three."),
        turn(&id, Some(("cargo test --lib", false, "ok")), "Four."),
        turn(&id, Some(("cargo test", false, "ok")), "Five."),
    ];
    let app = app(&[OPUS], &[program(false, &turns)]).await;
    let chat = app.chat().await;
    let open = "needs_changes";
    for wanted in [
        [open, "-"],
        [open, open],
        ["completed", open],
        ["completed", open],
        ["completed"; 2],
    ] {
        let say = json!({"prompt": "Fix the tests of the cart", "arbiter_mode": "off",
            "effort_override": "high"});
        let (status, reply) = app.send(&chat, say).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
        let now = statuses(&reply);
        for (at, wanted) in wanted
            .iter()
            .enumerate()
            .filter(|(_, wanted)| **wanted != "-")
        {
            assert_eq!(now[at], *wanted, "{now:?}");
        }
    }
}

#[tokio::test]
async fn a_hidden_exit_code_proves_nothing() {
    let id = new_id();
    let hidden = Some(("npm test | tail -5", false, "done"));
    let app = app(&[OPUS], &[program(false, &[turn(&id, hidden, "Passed.")])]).await;
    let chat = app.chat().await;
    let body = json!({"prompt": "Run the tests", "arbiter_mode": "off"});
    let (_, reply) = app.send(&chat, body).await;
    assert_eq!(reply["status"], "completed");
    assert_eq!(last(&reply)["arbiter"]["tests"]["status"], "unverified");
}

#[tokio::test]
async fn go_on_keeps_the_model_and_the_effort() {
    let id = new_id();
    let same = ["The plan.", "Applied.", "Went on."].map(|text| turn(&id, None, text));
    // Another model or effort needs a program of its own.
    let programs = [
        program(true, &same),
        program(true, &[turn(&id, None, "Low.")]),
    ];
    let app = app(&[OPUS, SONNET], &programs).await;
    let chat = app.chat().await;
    let plan = json!({"prompt": "Plan the migration of the payment service",
        "arbiter_mode": "off", "model_override": OPUS, "effort_override": "max"});
    let (status, reply) = app.send(&chat, plan).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    assert_eq!(last(&reply)["effort"], "Max");

    let say = json!({"prompt": "Şimdi uygula", "arbiter_mode": "off"});
    let shown = json!({"prompt": "Şimdi uygula", "thread_id": chat});
    let (_, preview) = app.call(Method::POST, "/route/preview", shown).await;
    assert_eq!(preview["routing"]["selected_effort"], "max", "{preview}");
    let (_, reply) = app.send(&chat, say).await;
    let answer = last(&reply);
    assert_eq!(
        (&answer["effort"], &answer["model_slug"]),
        (&json!("Max"), &json!(OPUS))
    );
    let why = answer["selection_reason"].as_str().unwrap();
    assert!(
        why.starts_with("Goes on with the same model and effort"),
        "{why}"
    );

    // The same through the way of the command line.
    let thread = app.store.get_thread(&chat).unwrap().unwrap();
    let path = format!("/sessions/{}/commands", thread.session_id);
    let started = |body: Value| async {
        let before = app.messages(&chat).await.len();
        let (status, reply) = app.call(Method::POST, &path, body).await;
        assert_eq!(status, 202, "{reply}");
        let count = || app.store.list_messages(&chat).unwrap().len();
        until("the answer", || count() == before + 2).await;
        app.get(&format!("/threads/{chat}")).await
    };
    let reply = started(json!({"prompt": "devam et"})).await;
    assert_eq!(last(&reply)["effort"], "Max");

    // Only a new choice changes it.
    let body = json!({"prompt": "devam et", "model_override": SONNET, "effort_override": "low"});
    let reply = started(body).await;
    let answer = last(&reply);
    assert_eq!(
        (&answer["effort"], &answer["model_slug"]),
        (&json!("Low"), &json!(SONNET))
    );
    let starts = app
        .claude
        .starts()
        .into_iter()
        .map(|start| start.args.join(" "));
    let chats: Vec<String> = starts
        .filter(|args| args.contains("--permission-prompt-tool"))
        .collect();
    let has = |at: usize, words: &str| assert!(chats[at].contains(words), "{chats:#?}");
    assert_eq!(chats.len(), 2, "{chats:#?}");
    has(0, "--effort max");
    has(0, &format!("--model {OPUS}"));
    has(1, "--effort low");
    has(1, &format!("--model {SONNET}"));

    let body = json!({"prompt": "devam et", "model_override": "no-such-model"});
    let (status, reply) = app.call(Method::POST, &path, body).await;
    assert_eq!(status, 400, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains(OPUS), "{reply}");
}

#[tokio::test]
async fn earlier_questions_are_no_steps() {
    let id = new_id();
    let mut turns: Vec<_> = (1..=6)
        .map(|n| turn(&id, None, &format!("Answer {n}.")))
        .collect();
    turns[5] = turn(&id, None, "Answer 6.\n[finished-step] 1");
    let app = app(&[OPUS], &[program(false, &turns)]).await;
    let chat = app.chat().await;
    let asks = |n: usize| {
        json!({"prompt": format!("Question number {n} about this"), "arbiter_mode": "off",
            "auto_finish": true})
    };
    let sent = || {
        let mut lines = app.claude.received().into_iter();
        let last = lines.rfind(|line| line["type"] == "user");
        last.unwrap()["message"]["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for n in 1..=5 {
        let (status, reply) = app.send(&chat, asks(n)).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
        let prompt = sent();
        assert!(prompt.contains(&format!("Question number {n}")));
        for before in 1..n {
            assert!(
                !prompt.contains(&format!("Question number {before}")),
                "{prompt}"
            );
        }
    }
    // A step that is really open is given to the model.
    let path = format!("/threads/{chat}/tasks");
    let (status, _) = app
        .call(Method::POST, &path, json!({"title": "Write the docs"}))
        .await;
    assert!(status < 300);
    app.send(&chat, asks(6)).await;
    let prompt = sent();
    assert!(prompt.contains("Write the docs") && !prompt.contains("Question number 5"));
}
