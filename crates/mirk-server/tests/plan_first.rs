//! A message that asks for a plan first, and what the person does with the plan.

#[path = "support/claude_work.rs"]
mod claude_work;
#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use claude_work::*;
use mirk_core::planning::PlanMark;
use mirk_store::{ChatMessageRecord, MirkStore};
use reqwest::Method;
use serde_json::{json, Value};
use tools_app::{claude, codex, new_id, until, App};

const PLAN: &str = "1. Count the prices\n2. Test it";

/// A turn in plan mode that plays `steps`.
fn plans(session: &str, steps: &[Value]) -> Vec<Value> {
    let settings = json!({"useAutoModeDuringPlan": false});
    let own_check = json!({"subtype": "apply_flag_settings", "settings": settings});
    let begin = vec![
        json!({"expect": {"type": "control_request", "request": own_check}}),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session,
            "permissionMode": "plan"}}),
    ];
    [&begin, steps].concat()
}

/// Claude is through with `plan` and wants to begin.
fn proposes(plan: &str) -> Vec<Value> {
    vec![
        json!({"send": {"type": "control_request", "request_id": "end", "request": {
            "subtype": "can_use_tool", "tool_name": "ExitPlanMode", "tool_use_id": new_id(),
            "input": {"plan": plan}}}}),
        json!({"expect": {"type": "control_response", "response": {"request_id": "end",
            "response": {"behavior": "deny", "interrupt": true}}}}),
        json!({"expect": {"type": "control_request", "request": {"subtype": "interrupt"}}}),
        json!({"send": {"type": "result", "subtype": "error_during_execution", "is_error": true,
            "errors": ["aborted"], "terminal_reason": "aborted_tools",
            "user_message_uuids": ["$message/uuid"],
            "usage": {"input_tokens": 3, "output_tokens": 7}}}),
    ]
}

/// The program that has made the plan gets another access.
fn access(mode: &str) -> Vec<Value> {
    let does = |request: Value, response: Value| {
        vec![
            json!({"expect": {"type": "control_request", "request": request}}),
            json!({"send": {"type": "control_response", "response": {"subtype": "success",
                "request_id": "$last/request_id", "response": response}}}),
        ]
    };
    let settings = json!({"applied": {"model": OPUS, "effort": "high"}});
    [
        does(
            json!({"subtype": "set_permission_mode", "mode": mode}),
            json!({ "mode": mode }),
        ),
        does(json!({"subtype": "get_settings"}), settings),
    ]
    .concat()
}

fn message(prompt: &str, more: Value) -> Value {
    let mut body = json!({"prompt": prompt, "model_override": OPUS, "effort_override": "high",
        "auto_finish": true, "permission_mode": "auto_edit", "arbiter_mode": "off"});
    for (name, value) in more.as_object().unwrap() {
        body[name] = value.clone();
    }
    body
}

async fn says(app: &App, chat: &str, prompt: &str, more: Value) -> Value {
    let (status, reply) = app.send(chat, message(prompt, more)).await;
    assert_eq!(status, 200, "{reply}\n{}", app.what_happened());
    reply
}

fn plan_first() -> Value {
    json!({"plan_first": true})
}

/// What each message has to do with a plan, and what became of it.
fn marks(reply: &Value) -> Vec<String> {
    let messages = reply["messages"].as_array().unwrap().iter();
    messages
        .map(|message| {
            let is = message["planning"]["is"].as_str().unwrap_or("-");
            match message["plan_state"].as_str() {
                Some(state) => format!("{is}: {state}"),
                None => is.to_string(),
            }
        })
        .collect()
}

#[tokio::test]
async fn a_plan_is_carried_out_by_the_session_that_made_it() {
    let id = new_id();
    let read = uses("Read", json!({"file_path": "cart.js"}), false, "let total");
    let turns = [
        plans(&id, &[read, proposes(PLAN)].concat()),
        access("acceptEdits"),
        work(&id, &edit("cart.js", "let total = 1;\n"), "Done."),
    ];
    let (app, chat) = shop(&turns, &[]).await;
    let reply = says(&app, &chat, "Fix the sum of the cart", plan_first()).await;
    assert_eq!(marks(&reply), ["asked", "proposed: waiting"]);
    let plan = last(&reply);
    assert_eq!(plan["content"], PLAN);
    assert_eq!(
        (&plan["arbiter"], &plan["code_diff"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(reply["tasks"][0]["title"], "Plan: Fix the sum of the cart");
    assert_eq!(reply["tasks"][0]["status"], "completed");
    assert!(
        told(&app)[0].ends_with("in the language of the person.]"),
        "{:?}",
        told(&app)
    );

    let start = json!({"starts_plan": plan["message_id"]});
    let reply = says(&app, &chat, "Start with the plan.", start.clone()).await;
    assert_eq!(
        marks(&reply),
        ["asked", "proposed: started", "started", "-"]
    );
    assert_eq!(last(&reply)["content"], "Done.");
    assert_eq!(last(&reply)["code_diff"]["file_path"], "cart.js");
    assert_eq!(reply["tasks"][1]["title"], "Fix the sum of the cart");
    let told = told(&app);
    assert!(
        told[1].starts_with("The person approved your plan."),
        "{told:?}"
    );
    assert!(!told[1].contains("[The approved plan]"), "{told:?}");
    // Where it was written down, it is as if the button was pressed once.
    let (status, body) = app
        .send(&chat, message("Start with the plan.", start))
        .await;
    assert_eq!((status, &body["code"]), (409, &json!("plan_started")));
    let gone = json!({"starts_plan": "m-nobody"});
    let (status, body) = app.send(&chat, message("Start with the plan.", gone)).await;
    assert_eq!((status, &body["code"]), (409, &json!("plan_gone")));
    assert_eq!(app.messages(&chat).await.len(), 4);
}

#[tokio::test]
async fn a_plan_is_changed_in_words_and_started_with_a_yes() {
    let id = new_id();
    let question = "Should it round?";
    let does_it = block("assistant", json!({"type": "text", "text": "It did not."}));
    let turns = [
        plans(&id, &proposes(PLAN)),
        plans(&id, &[vec![does_it], proposes("1. Round it")].concat()),
        access("acceptEdits"),
        work(&id, &[], "Done."),
        access("plan"),
        plans(&id, &work(&id, &[], question)[2..]),
    ];
    let (app, chat) = shop(&turns, &[]).await;
    says(&app, &chat, "Fix the sum of the cart", plan_first()).await;
    let reply = says(&app, &chat, "Round it too", plan_first()).await;
    let expected = ["asked", "proposed: changed", "asked", "proposed: waiting"];
    assert_eq!(marks(&reply), expected);
    assert_eq!(last(&reply)["content"], "1. Round it");
    assert_eq!(last(&reply)["planning"]["said"], "It did not.");
    assert!(
        told(&app)[1].contains("[Mirk: this is about the plan above."),
        "{:?}",
        told(&app)
    );
    // The switch may still be on.
    let reply = says(&app, &chat, "Looks good!", plan_first()).await;
    assert_eq!(marks(&reply)[3..], ["proposed: started", "started", "-"]);
    assert_eq!(app.messages(&chat).await[4].1, "Looks good!");
    // An answer without a plan is a question.
    let reply = says(&app, &chat, "Now the login", plan_first()).await;
    assert_eq!(marks(&reply)[6..], ["asked", "-"]);
    assert_eq!(last(&reply)["content"], question);
}

#[tokio::test]
async fn work_waits_until_the_person_has_said_yes() {
    let id = new_id();
    let mut slow = vec![json!({"note": "it plans"}), json!({"wait_ms": 2500})];
    slow.extend(proposes(PLAN));
    let turns = [
        plans(&id, &slow),
        access("acceptEdits"),
        work(&id, &[], "Done."),
        work(&id, &[], "Tested."),
    ];
    let (app, chat) = shop(&turns, &[]).await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let send = |body: Value| app.call(Method::POST, &path, body);
    send(message("Fix the sum of the cart", plan_first())).await;
    until("Claude plans", || {
        app.claude.notes().contains(&"it plans".into())
    })
    .await;
    let (_, body) = send(message("then run the tests", json!({"now": true}))).await;
    assert_eq!(body["status"], "queued", "{body}");
    let session = || {
        let thread = app.store.get_thread(&chat).unwrap().unwrap();
        app.store.get_or_create_session(&thread.session_id).unwrap()
    };
    until("the plan", || session().state.is_terminal_cycle_end()).await;
    let detail = app.get(&format!("/threads/{chat}")).await;
    assert_eq!(marks(&detail), ["asked", "proposed: waiting"]);
    assert!(!session().has_next());
    assert_eq!(told(&app).len(), 1, "the tool did not get the other one");

    let plan = last(&detail)["message_id"].clone();
    send(message(
        "Start with the plan.",
        json!({ "starts_plan": plan }),
    ))
    .await;
    until("everything is done", || {
        let messages = app.store.list_messages(&chat).unwrap();
        messages
            .last()
            .is_some_and(|last| last.content == "Tested.")
    })
    .await;
    let order: Vec<String> = app.messages(&chat).await.into_iter().map(|m| m.1).collect();
    let expected = [
        "Fix the sum of the cart",
        PLAN,
        "Start with the plan.",
        "Done.",
        "then run the tests",
        "Tested.",
    ];
    assert_eq!(order, expected);
}

#[tokio::test]
async fn work_that_is_held_begins_only_with_run_now() {
    let id = new_id();
    let mut slow = vec![json!({"note": "it plans"}), json!({"wait_ms": 2000})];
    slow.extend(proposes(PLAN));
    let turns = [
        plans(&id, &slow),
        access("acceptEdits"),
        work(&id, &[], "A cart."),
        work(&id, &[json!({"wait_ms": 1500})], "Tested."),
    ];
    let (app, chat) = shop(&turns, &[]).await;
    let path = format!("/threads/{chat}/messages?wait=false");
    let send = |body: Value| app.call(Method::POST, &path, body);
    send(message("Fix the sum of the cart", plan_first())).await;
    until("Claude plans", || {
        app.claude.notes().contains(&"it plans".into())
    })
    .await;
    send(message("then run the tests", json!({}))).await;
    let session = || {
        let thread = app.store.get_thread(&chat).unwrap().unwrap();
        app.store.get_or_create_session(&thread.session_id).unwrap()
    };
    until("the plan", || session().state.is_terminal_cycle_end()).await;
    let held = || session().pending_queue.iter().all(|next| next.held);

    // A Stop for the answer that has just ended begins nothing.
    let cancel = format!("/threads/{chat}/cancel");
    let cancel = |body: Value| app.call(Method::POST, &cancel, body);
    let (status, body) = cancel(json!({"clear_queue": false})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!session().state.is_locked());
    assert_eq!((session().pending_queue.len(), held()), (1, true));

    // Neither does a question.
    let reply = says(&app, &chat, "What is it?", json!({})).await;
    assert_eq!(last(&reply)["content"], "A cart.");
    assert!(!session().state.is_locked());
    assert_eq!((session().pending_queue.len(), held()), (1, true));

    // The second click does not stop what the first one began.
    for _ in 0..2 {
        let (status, body) = cancel(json!({"run_held": true})).await;
        assert_eq!(status, 200, "{body}");
        assert!(session().state.is_locked() && session().pending_queue.is_empty());
    }
    until("the tests", || session().state.is_terminal_cycle_end()).await;
    let order: Vec<String> = app.messages(&chat).await.into_iter().map(|m| m.1).collect();
    assert_eq!(
        order[2..],
        ["What is it?", "A cart.", "then run the tests", "Tested."]
    );
}

#[tokio::test]
async fn ask_first_asks_while_it_works_and_not_before_the_plan() {
    let id = new_id();
    let input = json!({"file_path": "cart.js", "old_string": "0", "new_string": "1"});
    let may_i = vec![
        json!({"send": {"type": "control_request", "request_id": "edit", "request": {
            "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": new_id(),
            "input": input}}}),
        json!({"expect": {"type": "control_response", "response": {"request_id": "edit",
            "response": {"behavior": "allow"}}}}),
    ];
    let turns = [
        plans(&id, &proposes(PLAN)),
        access("default"),
        work(&id, &may_i, "Done."),
    ];
    let (mut app, chat) = shop(&turns, &[]).await;
    let ask = json!({"plan_first": true, "permission_mode": "ask"});
    let reply = says(&app, &chat, "Delete the login and deploy it", ask).await;
    assert_eq!(marks(&reply), ["asked", "proposed: waiting"]);
    let start = json!({"starts_plan": last(&reply)["message_id"], "permission_mode": "ask"});
    let path = format!("{}/threads/{chat}/messages", app.base);
    let body = message("Start with the plan.", start);
    let sending = tokio::spawn(app.http.post(path).json(&body).send());
    let question = app.question().await;
    let question = question["id"].as_str().unwrap();
    app.decide(&chat, question, json!("allow")).await;
    let reply: Value = sending.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(last(&reply)["content"], "Done.", "{}", app.what_happened());
}

#[tokio::test]
async fn a_tool_that_cannot_plan_is_never_started_with_more_access() {
    let old = "error: unknown option '--permission-prompt-tool'\n";
    let tool = claude(&[vec![
        json!({"args": ["--permission-prompt-tool"]}),
        json!({ "stderr": old }),
        json!({"exit": 1}),
    ]]);
    let app = App::start(tool, codex(&[]), CLAUDE).await;
    let chat = app.chat().await;
    // This model has no levels of effort.
    let body = json!({"plan_first": true, "effort_override": null});
    let preview = json!({"prompt": "Write it", "plan_first": true, "thread_id": chat});
    let preview = || app.call(Method::POST, "/route/preview", preview.clone());
    let (_, seen) = preview().await;
    assert_eq!(seen["can_plan"], true, "{seen}");
    assert_eq!(seen["arbiter_will_run"], false);
    assert_eq!(seen["decomposition"], Value::Null);
    let (status, reply) = app.send(&chat, message("Write it", body.clone())).await;
    assert_eq!(status, 502, "{reply}");
    let why = reply["error"].as_str().unwrap();
    assert!(why.contains("cannot plan first"), "{why}");
    let starts = app.claude.starts().into_iter();
    let wrong = starts.filter(|start| start.args.join(" ").contains("--output-format json"));
    assert_eq!(wrong.count(), 0, "{}", app.what_happened());
    // From now on the page knows it before.
    assert_eq!(preview().await.1["can_plan"], false);
    let (status, reply) = app.send(&chat, message("Write it", body)).await;
    assert_eq!(status, 422, "{reply}");
    let why = reply["error"].as_str().unwrap();
    assert!(why.contains("turn Plan first off"), "{why}");

    // With a plan it still can start, so only the service can say that this is no start.
    let note = |id: &str, role: &str, planning| ChatMessageRecord {
        planning: Some(planning),
        ..MirkStore::note_of(&chat, id.to_string(), role, PLAN.to_string())
    };
    let asked = note("user-t-0", "user", PlanMark::Asked);
    let plan = note("m-0", "assistant", PlanMark::Proposed { said: None });
    for message in [asked, plan] {
        app.store.append_message(&message).unwrap();
    }
    let count = app.messages(&chat).await.len();
    let model = &preview().await.1["active_models"][0]["slug"];
    let body = json!({"plan_first": true, "effort_override": null, "model_override": model});
    let (status, reply) = app.send(&chat, message("Round it too", body.clone())).await;
    assert_eq!(
        (status, &reply["code"]),
        (409, &json!("cannot_plan")),
        "{reply}"
    );
    // The same for a message that is to stand in the place of an earlier one.
    let path = format!("/threads/{chat}/messages/user-t-0/correct");
    let body = message("Round it too", body);
    let (status, reply) = app.call(Method::POST, &path, body).await;
    assert_eq!(
        (status, &reply["code"]),
        (409, &json!("cannot_plan")),
        "{reply}"
    );
    assert_eq!(app.messages(&chat).await.len(), count, "nothing was sent");
}
