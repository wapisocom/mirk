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

/// Claude uses a tool and gets what it gives.
fn uses(tool: &str, input: Value, is_error: bool, output: &str) -> Vec<Value> {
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
fn turn(session: &str, command: Option<(&str, bool, &str)>, text: &str) -> Vec<Value> {
    let run = command.map(|(command, is_error, output)| {
        let input = json!({ "command": command });
        uses("Bash", input, is_error, output)
    });
    work(session, &run.unwrap_or_default(), text)
}

/// A turn that plays `steps` and then says `text`.
fn work(session: &str, steps: &[Value], text: &str) -> Vec<Value> {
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
fn refused(session: &str, why: &str) -> Vec<Value> {
    let mut steps = work(session, &[], "");
    steps.truncate(2);
    steps.push(
        json!({"send": {"type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "result": why}}),
    );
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

// ---------------------------------------------------------------------------------------------
// Tests, the Judge and the correction

const FABLE: &str = "claude-fable-5-2";
const RED: bool = true;
const GREEN: bool = false;

fn npm_test(is_red: bool) -> Vec<Value> {
    let output = match is_red {
        true => "Exit code 1\n1 failed, 3 passed",
        false => "4 passed",
    };
    uses("Bash", json!({"command": "npm test"}), is_red, output)
}

fn edit(path: &str, text: &str) -> Vec<Value> {
    let input = json!({"file_path": path, "old_string": "a", "new_string": "b"});
    let write = json!({"write": {"path": path, "text": text}});
    [vec![write], uses("Edit", input, false, "Edited")].concat()
}

/// One look of the Judge, as `claude -p --output-format json` prints it.
fn judge(score: u32, safety: u32) -> Vec<Value> {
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
async fn shop(turns: &[Vec<Value>], reviews: &[Vec<Value>]) -> (App, String) {
    shop_with(&[&[program(false, turns)], reviews].concat()).await
}

async fn shop_with(programs: &[Vec<Value>]) -> (App, String) {
    let app = app(&[OPUS, FABLE], programs).await;
    let folder = app.root.join("demo");
    for file in ["cart.js", "login.js"] {
        std::fs::write(folder.join(file), "let total = 0;\n").unwrap();
    }
    let git = |args: &[&str]| {
        let person = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let mut git = std::process::Command::new("git");
        let done = git.current_dir(&folder).args(person).args(args).output();
        assert!(done.unwrap().status.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "first"]);
    let chat = app.chat().await;
    (app, chat)
}

/// Sends the message with the Judge on Auto, and gives the answer.
async fn fix(app: &App, chat: &str, prompt: &str) -> Value {
    let body = json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
        "auto_finish": false});
    let (status, reply) = app.send(chat, body).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    last(&reply).clone()
}

fn reviews(app: &App) -> usize {
    let starts = app.claude.starts().into_iter();
    starts
        .filter(|start| start.args.contains(&"json".to_string()))
        .count()
}

/// What the tool was told, the messages of the person included.
fn told(app: &App) -> Vec<String> {
    let lines = app.claude.received().into_iter();
    lines
        .filter(|line| line["type"] == "user")
        .map(|line| line["message"]["content"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn tests_that_prove_a_small_change_take_the_place_of_the_judge() {
    let id = new_id();
    let steps = |file: &str| {
        let fixed = edit(file, "let total = 1;\n");
        [npm_test(RED), fixed, npm_test(GREEN)].concat()
    };
    let turns = [
        work(&id, &steps("cart.js"), "Fixed."),
        work(&id, &steps("login.js"), "Fixed too."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["course"], "tests_decided", "{verdict}");
    assert_eq!(verdict["tests"]["status"], "passed");
    assert_eq!((reviews(&app), told(&app).len()), (0, 1));

    // Whatever the tests say, somebody looks at a sign-in.
    let answer = fix(&app, &chat, "Fix the sum in the other file").await;
    assert_eq!(answer["arbiter"]["judge_model_slug"], FABLE, "{answer}");
    assert_eq!(reviews(&app), 1);
}

#[tokio::test]
async fn a_failed_test_goes_back_once_before_anybody_looks() {
    let id = new_id();
    let work_and = |text: &str, is_red: bool| [edit("cart.js", text), npm_test(is_red)].concat();
    let turns = [
        work(&id, &work_and("let total = 1;\n", RED), "Done."),
        work(&id, &work_and("let total = 2;\n", GREEN), "Now it works."),
        work(&id, &work_and("let total = 3;\n", RED), "Done again."),
        work(&id, &work_and("let total = 4;\n", RED), "Better."),
        // The same test was red at the end of the last answer.
        work(&id, &work_and("let total = 5;\n", RED), "A title."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97), judge(96, 96)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    assert_eq!(answer["content"], "Now it works.");
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["judge_model_slug"], FABLE, "{verdict}");
    assert_eq!(verdict["refinement_applied"], true);
    assert_eq!(verdict["refined_in_session"], true);
    let sent = told(&app);
    assert!(sent[1].contains("`npm test` failed at the end"), "{sent:?}");
    assert!(!sent[1].contains("Fix the sum of the cart"), "{sent:?}");
    assert_eq!(reviews(&app), 1);

    let answer = fix(&app, &chat, "Round the sum of the cart").await;
    assert_eq!(answer["content"], "Better.");
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["verdict"], "needs_changes");
    assert_eq!(verdict["course"], "sent_back", "{verdict}");
    assert_eq!((reviews(&app), told(&app).len()), (1, 4));

    // A project whose tests are always red still gets its review, and no round for nothing.
    let answer = fix(&app, &chat, "Add a title to the cart").await;
    assert_eq!(answer["arbiter"]["judge_model_slug"], FABLE, "{answer}");
    assert_eq!((reviews(&app), told(&app).len()), (2, 5));
}

#[tokio::test]
async fn a_correction_that_nobody_tested_goes_to_the_judge() {
    let id = new_id();
    let steps = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let turns = [
        work(&id, &steps, "Done."),
        work(&id, &edit("cart.js", "let total = 2;\n"), "Now it works."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    assert_eq!(answer["content"], "Now it works.");
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["judge_model_slug"], FABLE, "{verdict}");
    assert_eq!(verdict["course"], Value::Null, "{verdict}");
    assert_eq!(reviews(&app), 1);
}

/// Tests also write files, so a change on the disk does not mean that the worker corrected something.
#[tokio::test]
async fn an_answer_is_neither_lost_nor_doubled_by_its_correction() {
    const WHOLE: &str = "The sum was wrong because of the discount. I corrected cart.js.";
    let report = || vec![json!({"write": {"path": "report.xml", "text": new_id()}})];
    let first = [edit("cart.js", "let total = 1;\n"), report(), npm_test(RED)].concat();
    let again = |is_red: bool| [report(), npm_test(is_red)].concat();
    let why = "The database is not there.";
    let marked = format!("I ran it again.\n\n[nothing-to-correct]\n{why}");
    let below = format!("{WHOLE}\n\n{why}");
    let passes = "It passes by now.";
    let and_passes = format!("{WHOLE}\n\n{passes}");
    let better = format!("{WHOLE} The package is there now.");
    for (steps, said, wanted) in [
        (again(RED), marked.as_str(), below.as_str()),
        (again(RED), why, below.as_str()),
        // A package was missing, and git does not see that it is there now.
        (npm_test(GREEN), WHOLE, WHOLE),
        (npm_test(GREEN), passes, and_passes.as_str()),
        (npm_test(RED), better.as_str(), better.as_str()),
    ] {
        let id = new_id();
        let turns = [work(&id, &first, WHOLE), work(&id, &steps, said)];
        let (app, chat) = shop(&turns, &[judge(97, 97)]).await;
        let answer = fix(&app, &chat, "Fix the sum of the cart").await;
        assert_eq!(answer["content"], wanted);
        assert_eq!(told(&app).len(), 2);
    }
}

/// Some models do not give their answer again, but only say what they corrected.
#[tokio::test]
async fn a_short_word_after_the_judge_stands_below_the_answer() {
    const WHOLE: &str = "The sum was wrong because of the discount. I corrected cart.js.";
    for (is_red, course) in [(GREEN, "settled_by_tests"), (RED, "sent_back")] {
        let id = new_id();
        let better = [edit("cart.js", "let sum = 1;\n"), npm_test(is_red)].concat();
        let turns = [
            work(&id, &edit("cart.js", "let total = 1;\n"), WHOLE),
            work(&id, &better, "I renamed it."),
        ];
        let (app, chat) = shop(&turns, &[judge(85, 90)]).await;
        let answer = fix(&app, &chat, "Fix the sum of the cart").await;
        assert_eq!(answer["content"], format!("{WHOLE}\n\nI renamed it."));
        assert_eq!(answer["arbiter"]["course"], course, "{answer}");
    }
}

/// The limit of the plan can come after the repair and before the answer.
#[tokio::test]
async fn a_repair_without_an_answer_goes_to_the_judge() {
    let id = new_id();
    let red = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let green = [edit("login.js", "let total = 2;\n"), npm_test(GREEN)].concat();
    let mut repaired = refused(&id, "API Error: 500");
    let end = repaired.pop().unwrap();
    repaired.extend(green);
    repaired.push(end);
    let turns = [work(&id, &red, "Done."), repaired];
    let (app, chat) = shop(&turns, &[judge(97, 97)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    assert_eq!(answer["content"], "Done.");
    assert_eq!(answer["arbiter"]["judge_model_slug"], FABLE, "{answer}");
    let changed = answer["code_diff"].to_string();
    assert!(changed.contains("login.js"), "{changed}");
}

/// A correction next to the chat's session is told to it with the next message.
#[tokio::test]
async fn the_session_hears_what_a_call_aside_has_said() {
    let (id, aside) = (new_id(), new_id());
    let why = "The database is not there.";
    let first = edit("cart.js", "let total = 1;\n");
    let turns = [
        work(&id, &first, "I began."),
        work(&id, &npm_test(RED), "Done."),
        work(&id, &[], "It runs."),
    ];
    let answers = [work(&aside, &npm_test(RED), why)];
    let (app, chat) = shop_with(&[
        program(true, &turns),
        program(true, &answers),
        judge(97, 97),
    ])
    .await;
    let path = format!("/threads/{chat}/tasks");
    let step = json!({"title": "Correct the sum"});
    let (status, _) = app.call(Method::POST, &path, step).await;
    assert!(status < 300);
    let ask = |prompt: &str, is_whole_task: bool| {
        json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
            "arbiter_mode": if is_whole_task { "auto" } else { "off" },
            "auto_finish": is_whole_task})
    };
    let (status, reply) = app.send(&chat, ask("Fix the sum of the cart", true)).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    let text = last(&reply)["content"].as_str().unwrap();
    assert!(text.ends_with(&format!("Done.\n\n{why}")), "{text}");
    app.send(&chat, ask("Then start it", false)).await;
    let heard = told(&app).pop().unwrap();
    assert!(
        heard.contains(why) && heard.contains("Then start it"),
        "{heard}"
    );
}

/// Agents often run only the test they have just repaired.
#[tokio::test]
async fn a_failure_before_the_last_change_teaches_nothing() {
    let id = new_id();
    let green = |command: &str| uses("Bash", json!({ "command": command }), GREEN, "4 passed");
    let repaired = [
        edit("cart.js", "let total = 1;\n"),
        npm_test(RED),
        edit("cart.js", "let total = 2;\n"),
        green("npm test -- cart"),
    ];
    let turns = [
        work(
            &id,
            &[edit("login.js", "// 1\n"), npm_test(GREEN)].concat(),
            "Done.",
        ),
        work(&id, &repaired.concat(), "Done again."),
    ];
    let (app, chat) = shop(&turns, &[]).await;
    for prompt in ["Fix the sum of the cart", "Round the sum of the cart"] {
        let body = json!({"prompt": prompt, "model_override": OPUS, "arbiter_mode": "off",
            "auto_finish": false});
        let (status, reply) = app.send(&chat, body).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    }
    let learned = app.store.router_outcomes().unwrap();
    assert!(!learned.is_empty());
    let bad: f64 = learned.iter().map(|(_, _, _, bad)| bad).sum();
    assert!(bad < 0.2, "{learned:?}");
}

/// The worker hears of what fails now, and not of the first command that ever failed.
#[tokio::test]
async fn the_test_that_fails_now_goes_back_to_the_worker() {
    let id = new_id();
    let run = |command: &str, is_red: bool| {
        let output = if is_red {
            "Exit code 1\n1 failed, 3 passed"
        } else {
            "4 passed"
        };
        uses("Bash", json!({ "command": command }), is_red, output)
    };
    let first = [
        edit("cart.js", "let total = 1;\n"),
        run("npm test", RED),
        edit("cart.js", "let total = 2;\n"),
        run("npm test -- cart", GREEN),
        run("pytest", RED),
    ];
    let second = [
        edit("cart.js", "let total = 3;\n"),
        run("npm test", RED),
        run("cargo test", RED),
    ];
    let good = |text: &str, commands: &[&str]| {
        let tests = commands.iter().flat_map(|command| run(command, GREEN));
        [edit("cart.js", text), tests.collect()].concat()
    };
    let turns = [
        work(&id, &first.concat(), "Done."),
        work(&id, &good("// 2\n", &["npm test", "pytest"]), "Better."),
        work(&id, &second.concat(), "Done again."),
        work(&id, &good("// 3\n", &["npm test", "cargo test"]), "Good."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97), judge(97, 97)]).await;
    for prompt in ["Fix the sum of the cart", "Round the sum of the cart"] {
        fix(&app, &chat, prompt).await;
    }
    let sent = told(&app);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(sent[1].contains("`pytest` failed at the end"), "{sent:?}");
    assert!(!sent[1].contains("npm test"), "{sent:?}");
    for command in ["- `npm test`", "- `cargo test`"] {
        assert!(sent[3].contains(command), "{command}: {sent:?}");
    }
}

#[tokio::test]
async fn a_remark_that_the_worker_refuses_is_not_settled_by_the_tests() {
    let id = new_id();
    let report = vec![json!({"write": {"path": "report.xml", "text": "<ok/>"}})];
    let again = [report, npm_test(GREEN)].concat();
    let turns = [
        work(&id, &edit("cart.js", "let total = 1;\n"), "Done."),
        work(
            &id,
            &again,
            "[nothing-to-correct]\nThe sum is meant to be 1.",
        ),
    ];
    let (app, chat) = shop(&turns, &[judge(60, 90), judge(70, 90)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    let text = "Done.\n\nThe sum is meant to be 1.";
    assert_eq!(answer["content"], text, "{}", app.what_happened());
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["course"], Value::Null, "{verdict}");
    assert_eq!(verdict["score"], 70.0, "{verdict}");
    assert_eq!((reviews(&app), told(&app).len()), (2, 2));
}

#[tokio::test]
async fn a_failure_that_was_not_its_fault_teaches_nothing_bad() {
    let id = new_id();
    let steps = |is_red| [edit("cart.js", &format!("// {is_red}\n")), npm_test(is_red)].concat();
    let turns = [
        work(&id, &steps(GREEN), "Done."),
        work(&id, &steps(RED), "Done again."),
        work(&id, &[], "[nothing-to-correct]\nThe database is not there."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97), judge(97, 97)]).await;
    for prompt in ["Fix the sum of the cart", "Round the sum of the cart"] {
        fix(&app, &chat, prompt).await;
    }
    assert_eq!(told(&app).len(), 3);
    let learned = app.store.router_outcomes().unwrap();
    assert!(!learned.is_empty());
    let bad: f64 = learned.iter().map(|(_, _, _, bad)| bad).sum();
    assert!(bad < 0.2, "{learned:?}");
}

/// Sends a message, stops it when it `is_time` and gives what stays in the chat.
async fn stop_when(app: &App, chat: &str, is_time: impl Fn(&App) -> bool) -> Value {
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

#[tokio::test]
async fn a_corrected_answer_is_kept_when_the_judge_is_stopped() {
    let id = new_id();
    let work_and = |text: &str, is_red: bool| [edit("cart.js", text), npm_test(is_red)].concat();
    let turns = [
        work(&id, &work_and("let total = 1;\n", RED), "Done."),
        work(&id, &work_and("let total = 2;\n", GREEN), "Now it works."),
    ];
    let slow = vec![
        json!({"args": ["--output-format", "json"]}),
        json!({"wait_ms": 60_000}),
    ];
    let (app, chat) = shop(&turns, &[slow]).await;
    let answer = stop_when(&app, &chat, |app| reviews(app) == 1).await;
    let text = answer["content"].as_str().unwrap();
    assert!(text.starts_with("Now it works.\n\n> You stopped"), "{text}");
    assert_eq!(answer["arbiter"], Value::Null, "the session has it as well");
}

/// Mirk is closed while the worker corrects its answer.
#[tokio::test]
async fn half_a_correction_never_takes_the_place_of_an_answer() {
    let id = new_id();
    let red = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let mut half = work(&id, &edit("cart.js", "let total = 2;\n"), "I look at it.");
    half.pop();
    half.extend([
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}},
            "skip_others": true}),
        json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
            "terminal_reason": "aborted_streaming", "user_message_uuids": ["$message/uuid"]}}),
    ]);
    let turns = [work(&id, &red, "Done."), half];
    let (mut app, chat) = shop(&turns, &[]).await;
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = json!({"prompt": "Fix the sum of the cart", "model_override": OPUS,
        "effort_override": "high", "auto_finish": false});
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let file = app.root.join("demo/cart.js");
    until("the correction", || {
        std::fs::read_to_string(&file).is_ok_and(|text| text.contains("total = 2"))
    })
    .await;
    app.close().await;
    let _ = sending.await;
    let messages = app.store.list_messages(&chat).unwrap();
    let answer = &messages.last().unwrap().content;
    assert!(answer.starts_with("Done."), "{answer}");
    assert!(!answer.contains("I look at it."), "{answer}");
}

#[tokio::test]
async fn a_worker_that_had_nothing_to_correct_says_why() {
    let id = new_id();
    let steps = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let turns = [
        work(&id, &steps, "Done."),
        work(&id, &[], "The database is not there."),
        work(&id, &[], "You are welcome."),
    ];
    let (app, chat) = shop(&turns, &[judge(97, 97)]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    assert_eq!(answer["content"], "Done.\n\nThe database is not there.");
    assert_eq!(answer["arbiter"]["refinement_applied"], false);
    assert_eq!(answer["arbiter"]["verdict"], "needs_changes", "{answer}");
    assert_eq!(reviews(&app), 1);
    // The session has both already.
    fix(&app, &chat, "Thanks").await;
    assert_eq!(told(&app)[2], "Thanks");
}

#[tokio::test]
async fn an_answer_stays_when_its_correction_fails() {
    let id = new_id();
    let steps = [edit("cart.js", "let total = 1;\n"), npm_test(RED)].concat();
    let turns = [work(&id, &steps, "Done."), refused(&id, "API Error: 500")];
    let (app, chat) = shop(&turns, &[]).await;
    let answer = fix(&app, &chat, "Fix the sum of the cart").await;
    assert_eq!(answer["content"], "Done.");
    let verdict = &answer["arbiter"];
    assert_eq!(verdict["verdict"], "needs_changes", "{verdict}");
    assert_eq!(verdict["refinement_applied"], false);
    assert_eq!((reviews(&app), told(&app).len()), (0, 2));
}

#[tokio::test]
async fn tests_settle_a_remark_of_the_judge_unless_it_is_about_safety() {
    for (safety, looks, course) in [(90, 1, json!("settled_by_tests")), (60, 2, Value::Null)] {
        let id = new_id();
        let better = [edit("cart.js", "let sum = 1;\n"), npm_test(GREEN)].concat();
        let turns = [
            work(&id, &edit("cart.js", "let total = 1;\n"), "Done."),
            work(&id, &better, "Renamed."),
        ];
        let (app, chat) = shop(&turns, &[judge(85, safety), judge(97, 97)]).await;
        let answer = fix(&app, &chat, "Fix the sum of the cart").await;
        assert_eq!(answer["content"], "Renamed.");
        let verdict = &answer["arbiter"];
        assert_eq!(verdict["course"], course, "{verdict}");
        assert_eq!(verdict["initial_score"], 85.0);
        assert_eq!(
            verdict["judge_unscored"].as_bool(),
            (looks == 1).then_some(true)
        );
        assert_eq!(reviews(&app), looks);
    }
}

#[tokio::test]
async fn a_judge_that_does_not_answer_is_named() {
    let id = new_id();
    let red = [edit("login.js", "let total = 1;\n"), npm_test(RED)].concat();
    let turns = [
        work(&id, &edit("cart.js", "let total = 1;\n"), "Done."),
        work(&id, &red, "Done."),
    ];
    let silent = vec![
        json!({"args": ["--output-format", "json"]}),
        json!({"stderr": "The server is busy"}),
        json!({"exit": 1}),
    ];
    let (app, chat) = shop(&turns, &[silent]).await;
    for prompt in ["Fix the sum of the cart", "Fix the sum in the other file"] {
        let answer = fix(&app, &chat, prompt).await;
        assert_eq!(answer["content"], "Done.");
        let verdict = &answer["arbiter"];
        assert_eq!(verdict["course"], "no_answer", "{verdict}");
        let said = verdict["summary"].as_str().unwrap();
        assert!(said.contains("The server is busy"), "{said}");
    }
}

/// No tool tells which files a command changed.
#[tokio::test]
async fn a_file_that_a_command_changed_after_the_test_needs_a_new_one() {
    let id = new_id();
    let by_command = |text: &str| {
        let write = json!({"write": {"path": "cart.js", "text": text}});
        let input = json!({"command": "node tools/format.js"});
        [vec![write], uses("Bash", input, false, "ok")].concat()
    };
    let pause = vec![json!({"wait_ms": 300})];
    let after = [npm_test(GREEN), pause, by_command("let total = 1;\n")].concat();
    let before = [by_command("let total = 2;\n"), npm_test(GREEN)].concat();
    let turns = [work(&id, &after, "Done."), work(&id, &before, "Done.")];
    let (app, chat) = shop(&turns, &[]).await;
    for wanted in ["unverified", "passed"] {
        let body = json!({"prompt": "Fix the sum of the cart", "arbiter_mode": "off",
            "model_override": OPUS, "effort_override": "high", "auto_finish": false});
        let (status, reply) = app.send(&chat, body).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
        assert_eq!(
            last(&reply)["arbiter"]["tests"]["status"],
            wanted,
            "{reply}"
        );
    }
}

#[tokio::test]
async fn what_still_does_not_work_counts_against_its_model() {
    let id = new_id();
    let turns = ["Fixed.", "Now it is fixed."].map(|text| turn(&id, None, text));
    let app = app(&[OPUS], &[program(false, &turns)]).await;
    let chat = app.chat().await;
    let mut learned = Vec::new();
    for (prompt, count) in [
        ("Fix the crash of the login page", 0),
        ("hâlâ çalışmıyor", 1),
    ] {
        let body = json!({"prompt": prompt, "arbiter_mode": "off", "effort_override": "high"});
        let (status, reply) = app.send(&chat, body).await;
        assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
        learned = app.store.router_outcomes().unwrap();
        assert_eq!(learned.len(), count, "{learned:?}");
    }
    let (model, _, good, bad) = &learned[0];
    assert_eq!((model.as_str(), *good), (OPUS, 0.0));
    assert!(*bad > 0.0);
    // The page can show what the answers took.
    let used = app.get("/tokens?days=30").await;
    assert_eq!(used["work"]["judge"]["answers"], 0, "{used}");
}

// ---------------------------------------------------------------------------------------------
// The model of a chat

#[tokio::test]
async fn a_chat_stays_with_the_model_that_knows_it() {
    let id = new_id();
    let turns = ["Designed.", "Fixed."].map(|text| {
        let mut steps = turn(&id, None, text);
        // What the session holds after this answer.
        steps[2]["send"]["message"]["usage"] = json!({"input_tokens": 60_000, "output_tokens": 9});
        steps
    });
    let app = app(&[OPUS, SONNET], &[program(false, &turns)]).await;
    let ask = |chat: &str, prompt: &str| {
        let body = json!({"prompt": prompt, "arbiter_mode": "off", "auto_finish": false});
        let chat = chat.to_string();
        let app = &app;
        async move {
            let shown = json!({"prompt": body["prompt"], "thread_id": chat});
            let (_, preview) = app.call(Method::POST, "/route/preview", shown).await;
            let (status, reply) = app.send(&chat, body).await;
            assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
            let answer = last(&reply).clone();
            let promised = &preview["routing"]["selected_model_slug"];
            assert_eq!(*promised, answer["model_slug"], "{preview}");
            answer
        }
    };
    let chat = app.chat().await;
    let hard =
        "Design the architecture of a payment service that survives the loss of a data center";
    let first = ask(&chat, hard).await;
    let small = "Fix the typo in the title of the readme";
    let next = ask(&chat, small).await;
    assert_eq!(next["model_slug"], first["model_slug"]);
    let why = next["selection_reason"].as_str().unwrap();
    assert!(
        why.contains("already knows this chat (60k tokens)"),
        "{why}"
    );
    // The effort still follows the work.
    assert_ne!(next["effort"], first["effort"]);

    let new_chat = app.chat().await;
    let shown = json!({"prompt": small, "thread_id": new_chat});
    let (_, preview) = app.call(Method::POST, "/route/preview", shown).await;
    let free = &preview["routing"]["selected_model_slug"];
    assert_ne!(
        *free, first["model_slug"],
        "a new chat takes the usual model"
    );
}

/// Also when it asks before it changes something, and for a message that only says "go on".
#[tokio::test]
async fn another_model_goes_on_when_a_plan_is_used_up() {
    let id = new_id();
    let resets = chrono::Utc::now() + chrono::Duration::hours(5);
    let why = format!(
        "You've hit your Opus limit · resets {} (UTC)",
        resets.format("%-I%P")
    );
    let programs = [
        program(true, &[turn(&id, None, "Designed."), refused(&id, &why)]),
        program(
            true,
            &["Went on.", "Done."].map(|text| turn(&id, None, text)),
        ),
    ];
    let app = app(&[OPUS, SONNET], &programs).await;
    let chat = app.chat().await;
    let ask = |prompt: &str| {
        let body = json!({"prompt": prompt, "permission_mode": "ask", "arbiter_mode": "off",
            "auto_finish": false});
        let (app, chat) = (&app, &chat);
        async move {
            let (status, reply) = app.send(chat, body).await;
            assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
            last(&reply).clone()
        }
    };
    let hard =
        "Design the architecture of a payment service that survives the loss of a data center";
    let first = ask(hard).await;
    let next = ask("devam et").await;
    assert_eq!(next["content"], "Went on.");
    assert_ne!(next["model_slug"], first["model_slug"]);
    // It is the one that knows the chat now.
    let third = ask("Refactor src/pay.rs so that it follows the plan").await;
    assert_eq!(third["content"], "Done.");
    assert_eq!(third["model_slug"], next["model_slug"]);
}
