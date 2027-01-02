use super::super::fake_agent::FakeAgent;
use super::*;

fn request(fake: &FakeAgent) -> TurnRequest {
    TurnRequest {
        program: Some(fake.program()),
        cwd: fake.dir().to_path_buf(),
        prompt: "hello".to_string(),
        model: None,
        effort: None,
        access: Access::Ask,
        session_id: None,
        fork: false,
        client_id: "task".to_string(),
        images: Vec::new(),
        context_window: None,
    }
}

fn continued(fake: &FakeAgent, session: &str) -> TurnRequest {
    TurnRequest {
        session_id: Some(session.to_string()),
        ..request(fake)
    }
}

fn answer(result: Value) -> Value {
    json!({"send": {"jsonrpc": "2.0", "id": "$last/id", "result": result}})
}

fn refuse(code: i64, message: &str) -> Value {
    json!({"send": {"jsonrpc": "2.0", "id": "$last/id",
        "error": {"code": code, "message": message}}})
}

fn expect(method: &str) -> Value {
    json!({"expect": {"method": method}, "skip_others": true})
}

fn greeting(version: &str) -> Vec<Value> {
    vec![
        json!({"args": ["acp"]}),
        json!({"expect": {"method": "initialize", "params": {"protocolVersion": 1}}}),
        answer(json!({"protocolVersion": 1,
            "agentInfo": {"name": "Antigravity ACP Server", "version": version},
            "agentCapabilities": {"promptCapabilities": {"image": true}}})),
    ]
}

fn options(mode: &str, model: &str, level: &str) -> Value {
    let list = |ids: &[&str]| -> Vec<Value> {
        ids.iter()
            .map(|id| json!({"value": id, "name": id}))
            .collect()
    };
    json!([
        {"id": "mode", "currentValue": mode,
         "options": list(&["default", "accept-edits", "auto", "plan"])},
        {"id": "model", "currentValue": model, "options": list(&["pro", "neon"])},
        {"id": "thought_level", "currentValue": level, "options": list(&["low", "high", "xhigh"])},
    ])
}

fn opened(session: &str) -> Value {
    let options = options("default", "pro", "low");
    answer(json!({"sessionId": session, "configOptions": options}))
}

/// Opens a new session and takes the message, which is `$prompt` from then on.
fn begin(session: &str) -> Vec<Value> {
    vec![
        expect("session/new"),
        opened(session),
        json!({"expect": {"method": "session/prompt", "params": {"sessionId": session}},
            "skip_others": true, "as": "prompt"}),
    ]
}

fn update(session: &str, update: Value) -> Value {
    json!({"send": {"method": "session/update",
        "params": {"sessionId": session, "update": update}}})
}

fn said(session: &str, message: &str, text: &str) -> Value {
    update(
        session,
        json!({"sessionUpdate": "agent_message_chunk", "messageId": message,
            "content": {"type": "text", "text": text}}),
    )
}

fn end(reason: &str) -> Value {
    json!({"send": {"id": "$prompt/id", "result": {"stopReason": reason,
        "_meta": {"antigravity": {"turnUsage": {"inputTokens": 5, "outputTokens": 2}}}}}})
}

fn may_i(id: u32, session: &str, call: Value) -> Value {
    json!({"send": {"id": id, "method": "session/request_permission", "params": {
    "sessionId": session, "toolCall": call,
    "options": [
        {"optionId": "yes-1", "name": "Allow", "kind": "allow_once"},
        {"optionId": "no-1", "name": "Deny", "kind": "reject_once"},
    ]}}})
}

fn script(parts: &[Vec<Value>]) -> FakeAgent {
    FakeAgent::new(&parts.concat())
}

async fn next_approval(events: &mut mpsc::Receiver<AgentEvent>) -> super::super::ApprovalRequest {
    loop {
        match events.recv().await.expect("the turn ended") {
            AgentEvent::Approval(approval) => return approval,
            _ => continue,
        }
    }
}

async fn all_events(events: &mut mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut all = Vec::new();
    while let Some(event) = events.recv().await {
        all.push(event);
    }
    all
}

/// Runs a turn to its end without answering anything.
async fn run(request: TurnRequest) -> Result<(Vec<AgentEvent>, TurnOutcome), AgentError> {
    let (_handle, mut events, result) = start_turn(request).await?;
    let events = all_events(&mut events).await;
    Ok((events, result.await.unwrap()?))
}

fn sent(fake: &FakeAgent, method: &str) -> Vec<Value> {
    let lines = fake.received().into_iter();
    lines.filter(|line| line["method"] == method).collect()
}

/// What Mirk answered to a request of the tool.
fn answered(fake: &FakeAgent, id: u32) -> Option<Value> {
    let mut lines = fake.received().into_iter();
    lines.rfind(|line| line.get("method").is_none() && line["id"] == id)
}

async fn until(what: impl Fn() -> bool) {
    for _ in 0..500 {
        if what() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("it did not happen");
}

#[tokio::test]
async fn a_new_chat_streams_its_answer_and_leaves_the_session_free() {
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![
            said("s1", "m1", "Hello "),
            said("other", "m9", "not for this chat"),
            said("s1", "m1", "there"),
            update(
                "s1",
                json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "kind": "read",
                    "title": "Read", "locations": [{"path": "/work/a.rs"}]}),
            ),
            json!({"send": {"id": 900, "method": "fs/read_text_file", "params": {"sessionId": "s1"}}}),
            said("s1", "m2", "Done."),
            end("end_turn"),
        ],
    ]);
    let (events, outcome) = run(request(&fake)).await.unwrap();
    let session = AgentEvent::Session {
        id: "s1".to_string(),
        forked: false,
    };
    assert_eq!(events[0], session);
    assert!(events.contains(&AgentEvent::Activity("Reading: /work/a.rs".to_string())));
    let reply = "Hello there\n\nDone.";
    assert_eq!(events.last(), Some(&AgentEvent::Text(reply.to_string())));
    assert_eq!(outcome.reply, reply);
    assert_eq!(outcome.session_id.as_deref(), Some("s1"));
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.usage.unwrap().prompt_tokens, 5);

    until(|| !sent(&fake, "session/close").is_empty()).await;
    assert_eq!(answered(&fake, 900).unwrap()["error"]["code"], -32601);
    let start = &fake.starts()[0];
    assert_eq!(start.args, ["acp"]);
    assert!(start.api_keys.is_empty());
    let prompt = &sent(&fake, "session/prompt")[0]["params"]["prompt"];
    assert_eq!(*prompt, json!([{"type": "text", "text": "hello"}]));
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_chat_goes_on_in_its_session_without_repeating_old_messages() {
    let fake = script(&[
        greeting("1.6.2"),
        vec![
            expect("session/resume"),
            refuse(
                -32603,
                "Failed to read session s1; retry, or load it with session/load",
            ),
            expect("session/load"),
            said("s1", "m0", "an old answer"),
            opened("s1"),
            json!({"expect": {"method": "session/prompt"}, "as": "prompt"}),
            said("s1", "m1", "new"),
            end("end_turn"),
            // The copy.
            expect("session/fork"),
            opened("s2"),
            json!({"expect": {"method": "session/prompt", "params": {"sessionId": "s2"}},
                "skip_others": true, "as": "prompt"}),
            said("s2", "m1", "copied"),
            end("end_turn"),
            expect("session/resume"),
            refuse(-32002, "Session not found: s3"),
        ],
    ]);
    let (events, outcome) = run(continued(&fake, "s1")).await.unwrap();
    assert_eq!(outcome.reply, "new");
    let old = |event: &AgentEvent| matches!(event, AgentEvent::Text(text) if text.contains("old"));
    assert!(!events.iter().any(old));

    let mut copy = continued(&fake, "s1");
    copy.fork = true;
    let (events, outcome) = run(copy).await.unwrap();
    let session = AgentEvent::Session {
        id: "s2".to_string(),
        forked: true,
    };
    assert_eq!(events[0], session);
    assert_eq!(outcome.reply, "copied");
    assert_eq!(sent(&fake, "session/fork")[0]["params"]["sessionId"], "s1");

    let gone = start_turn(continued(&fake, "s3")).await.unwrap_err();
    assert!(matches!(gone, AgentError::Failed(why) if why.contains("no longer has this chat")));
    // All in one program.
    assert_eq!(fake.starts().len(), 1);
    let bad = start_turn(continued(&fake, "../x")).await.unwrap_err();
    assert!(matches!(bad, AgentError::Failed(_)));
}

#[tokio::test]
async fn access_and_model_are_set_before_the_message() {
    let set = |option: &str, value: &str, now: Value| {
        vec![
            json!({"expect": {"method": "session/set_config_option",
                "params": {"sessionId": "s1", "configId": option, "value": value}}}),
            answer(json!({"configOptions": now})),
        ]
    };
    let fake = script(&[
        greeting("1.6.2"),
        vec![
            expect("session/new"),
            // The person's own settings give more freedom than Mirk was told.
            answer(json!({"sessionId": "s1", "configOptions": options("auto", "pro", "low")})),
        ],
        set("mode", "default", options("default", "pro", "low")),
        set("model", "neon", options("default", "neon", "low")),
        set(
            "thought_level",
            "xhigh",
            options("default", "neon", "xhigh"),
        ),
        vec![
            json!({"expect": {"method": "session/prompt"}, "as": "prompt"}),
            end("end_turn"),
            expect("session/new"),
            opened("s2"),
            expect("session/new"),
            answer(json!({"sessionId": "s3", "configOptions": options("auto", "pro", "low")})),
            expect("session/set_config_option"),
            answer(json!({"configOptions": options("auto", "pro", "low")})),
        ],
    ]);
    let mut wanted = request(&fake);
    wanted.model = Some("neon".to_string());
    wanted.effort = Some("max".to_string());
    run(wanted.clone()).await.unwrap();

    // Nothing is sent to another model than the chosen one, or with more freedom.
    wanted.model = Some("gone-1".to_string());
    let error = start_turn(wanted).await.unwrap_err();
    assert!(matches!(error, AgentError::Failed(why) if why.contains("gone-1")));
    let error = start_turn(request(&fake)).await.unwrap_err();
    assert!(matches!(error, AgentError::Failed(why) if why.contains("nothing was sent")));
    assert_eq!(sent(&fake, "session/prompt").len(), 1);
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn the_person_decides_with_the_offered_answers() {
    let command = json!({"toolCallId": "c1", "title": "Run", "kind": "execute",
        "rawInput": {"command": "npm test"}});
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![
            may_i(901, "s1", command.clone()),
            json!({"expect": {"id": 901, "result": {"outcome":
                {"outcome": "selected", "optionId": "yes-1"}}}, "skip_others": true}),
            may_i(902, "s1", json!({"toolCallId": "c2"})),
            json!({"send": {"id": 903, "method": "elicitation/create", "params": {
                "sessionId": "s1", "mode": "form", "message": "Which one?",
                "requestedSchema": {"type": "object", "required": ["q"], "properties": {
                    "q": {"type": "string", "enum": ["a", "b"]}}}}}}),
            json!({"expect": {"id": 903, "result": {"action": "accept", "content": {"q": "b"}}},
                "skip_others": true}),
            // Another program answered it, or it is out of date.
            json!({"send": {"method": "$/cancel_request", "params": {"requestId": 902}}}),
            // Nobody can answer for a session that has no turn.
            may_i(904, "elsewhere", command),
            json!({"expect": {"id": 904}, "skip_others": true}),
            end("end_turn"),
        ],
    ]);
    let (handle, mut events, result) = start_turn(request(&fake)).await.unwrap();
    let approval = next_approval(&mut events).await;
    assert_eq!(approval.title, "Run this command?");
    assert_eq!(approval.detail, "npm test");
    assert!(!approval.can_allow_session);
    let refused = handle.decide(&approval.id, Decision::AllowForSession).await;
    assert!(refused.is_err());
    handle.decide(&approval.id, Decision::Allow).await.unwrap();
    let again = handle.decide(&approval.id, Decision::Allow).await;
    assert!(again.is_err());

    let open = next_approval(&mut events).await;
    let question = next_approval(&mut events).await;
    assert_eq!(question.questions[0].options, ["a", "b"]);
    let choice = |answer: &str| {
        let answers = [("q".to_string(), vec![answer.to_string()])];
        Decision::Answers(answers.into())
    };
    assert!(handle.decide(&question.id, choice("c")).await.is_err());
    handle.decide(&question.id, choice("b")).await.unwrap();
    let rest = all_events(&mut events).await;
    assert!(rest.contains(&AgentEvent::ApprovalGone(open.id)));
    result.await.unwrap().unwrap();
    let elsewhere = &answered(&fake, 904).unwrap()["result"];
    assert_eq!(*elsewhere, json!({"outcome": {"outcome": "cancelled"}}));
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn what_was_decided_before_the_turn_is_not_asked() {
    for (access, option) in [
        (Access::FullAuto, "yes-1"),
        (Access::ReadOnly, "no-1"),
        (Access::Plan, "no-1"),
    ] {
        let mut steps = greeting("1.6.2");
        steps.extend([
            expect("session/new"),
            // Without options the older request sets the mode.
            answer(json!({"sessionId": "s1"})),
            expect("session/set_mode"),
            answer(json!({})),
            json!({"expect": {"method": "session/prompt"}, "as": "prompt"}),
            may_i(901, "s1", json!({"toolCallId": "c1", "kind": "edit"})),
            json!({"expect": {"id": 901, "result": {"outcome": {"optionId": option}}}}),
            end("end_turn"),
        ]);
        let fake = FakeAgent::new(&steps);
        let mut wanted = request(&fake);
        wanted.access = access;
        let (events, _) = run(wanted).await.unwrap();
        let asked = |event: &AgentEvent| matches!(event, AgentEvent::Approval(_));
        assert!(!events.iter().any(asked));
        let mode = &sent(&fake, "session/set_mode")[0]["params"]["modeId"];
        let expected = match access {
            Access::FullAuto => "accept-edits",
            _ => "default",
        };
        assert_eq!(mode, expected);
        assert_eq!(fake.off_script(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_plan_is_read_from_the_answer() {
    let text = "I looked.\n<plan>\n1. A\n2. B\n</plan>\n";
    for (access, plan) in [(Access::Plan, Some("1. A\n2. B")), (Access::Ask, None)] {
        let fake = script(&[
            greeting("1.6.2"),
            begin("s1"),
            vec![said("s1", "m1", text), end("end_turn")],
        ]);
        let mut wanted = request(&fake);
        wanted.access = access;
        let (_, outcome) = run(wanted).await.unwrap();
        assert_eq!(outcome.plan_text(), plan);
        assert_eq!(outcome.reply.trim(), plan.unwrap_or(text.trim()));
    }
}

#[tokio::test]
async fn stop_denies_what_is_open_and_ends_the_turn() {
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![
            said("s1", "m1", "so far"),
            may_i(901, "s1", json!({"toolCallId": "c1"})),
            json!({"expect": {"method": "session/cancel", "params": {"sessionId": "s1"}},
                "skip_others": true}),
            json!({"expect": {"id": 901, "result": {"outcome": {"outcome": "cancelled"}}}}),
            end("cancelled"),
        ],
    ]);
    let (handle, mut events, result) = start_turn(request(&fake)).await.unwrap();
    next_approval(&mut events).await;
    // The same chat cannot run twice: opening it again would end the turn that runs.
    let busy = start_turn(continued(&fake, "s1")).await.unwrap_err();
    assert!(matches!(busy, AgentError::Busy(_)));
    handle.stop().await;
    let outcome = result.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Stopped);
    assert_eq!(outcome.reply, "so far");
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn a_chat_that_ignores_stop_does_not_end_another_one() {
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![
            expect("session/new"),
            opened("s2"),
            json!({"expect": {"method": "session/prompt", "params": {"sessionId": "s2"}},
                "skip_others": true, "as": "prompt"}),
            expect("session/cancel"),
            // Only when the first chat was given up.
            json!({"expect": {"method": "session/close", "params": {"sessionId": "s1"}},
                "skip_others": true}),
            said("s2", "m1", "still here"),
            end("end_turn"),
        ],
    ]);
    let (stuck, _events, first) = start_turn(request(&fake)).await.unwrap();
    until(|| !sent(&fake, "session/prompt").is_empty()).await;
    let (_handle, _others, second) = start_turn(request(&fake)).await.unwrap();
    until(|| sent(&fake, "session/prompt").len() == 2).await;
    stuck.stop().await;
    let outcome = first.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Stopped);
    let outcome = second.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.reply, "still here");
    // The next chat gets a program that listens.
    let (_server, new) = server::connect(&fake.program()).await.unwrap();
    assert!(new);
}

#[tokio::test]
async fn a_message_that_is_stopped_while_the_chat_opens_is_not_sent() {
    let fake = script(&[greeting("1.6.2"), begin("s1")]);
    // The turn of a test runs only once the test itself waits, so Stop is there first.
    let (handle, _events, turn) = start_turn(request(&fake)).await.unwrap();
    handle.stop().await;
    let outcome = turn.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Stopped);
    assert_eq!(outcome.session_id.as_deref(), Some("s1"));
    until(|| !sent(&fake, "session/close").is_empty()).await;
    assert!(sent(&fake, "session/prompt").is_empty());
    assert!(sent(&fake, "session/cancel").is_empty());
}

#[tokio::test]
async fn a_new_sign_in_is_seen_by_a_new_program() {
    let signed_out = refuse(-32000, "Authentication required");
    let first = vec![
        json!({"args": ["acp"], "once": true}),
        expect("initialize"),
        answer(json!({"agentInfo": {"version": "1.6.2"}})),
        expect("session/new"),
        signed_out.clone(),
        expect("session/new"),
        signed_out,
    ];
    let second = vec![end("end_turn")];
    let fake = script(&[first, greeting("1.6.2"), begin("s1"), second]);
    let error = start_turn(request(&fake)).await.unwrap_err();
    assert!(matches!(error, AgentError::NotSignedIn(_)));
    assert_eq!(fake.starts().len(), 1);
    run(request(&fake)).await.unwrap();
    assert_eq!(fake.starts().len(), 2);
    assert_eq!(sent(&fake, "session/prompt").len(), 1);
}

#[tokio::test]
async fn a_message_that_may_have_arrived_is_not_sent_again() {
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![json!({"stderr": "it broke\n"}), json!({"exit": 3})],
    ]);
    let error = run(request(&fake)).await.unwrap_err();
    assert!(matches!(error, AgentError::MaybeSent(_)), "{error}");
    assert_eq!(sent(&fake, "session/prompt").len(), 1);
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn an_old_version_is_told_from_a_broken_one() {
    let old = FakeAgent::new(&greeting("1.5.2"));
    let error = start_turn(request(&old)).await.unwrap_err();
    assert!(matches!(error, AgentError::TooOld(_)));

    let unknown = FakeAgent::new(&[
        json!({"stderr": "unknown command acp\n"}),
        json!({"exit": 2}),
    ]);
    let error = start_turn(request(&unknown)).await.unwrap_err();
    assert!(matches!(error, AgentError::TooOld(_)), "{error}");

    let broken = FakeAgent::new(&[json!({"exit": 1})]);
    let error = start_turn(request(&broken)).await.unwrap_err();
    assert!(matches!(error, AgentError::Failed(_)), "{error}");
}

#[tokio::test]
async fn an_unused_program_ends() {
    let fake = FakeAgent::new(&greeting("1.6.2"));
    let idle = Duration::from_millis(200);
    let (server, new) = server::connect_with(&fake.program(), idle).await.unwrap();
    assert!(new);
    tokio::time::sleep(idle * 3).await;
    let (same, new) = server::connect_with(&fake.program(), idle).await.unwrap();
    assert!(!new && Arc::ptr_eq(&server, &same));
    let gone = Arc::downgrade(&server);
    drop((server, same));
    until(|| gone.strong_count() == 0).await;
    let (_server, new) = server::connect_with(&fake.program(), idle).await.unwrap();
    assert!(new);
    assert_eq!(fake.starts().len(), 2);
}

#[tokio::test]
async fn a_list_neither_keeps_nor_often_starts_the_program() {
    let part = |id: &str| {
        let mut steps = greeting("1.6.2");
        steps[0]["once"] = true.into();
        let sessions = json!({"sessions": [{"sessionId": id, "cwd": "/x"}]});
        steps.extend([expect("session/list"), answer(sessions)]);
        steps
    };
    let fake = script(&[part("a"), part("b")]);
    let idle = Duration::from_secs(2);
    let (server, _) = server::connect_with(&fake.program(), idle).await.unwrap();
    let gone = Arc::downgrade(&server);
    drop(server);
    let ask = || async {
        let sessions = live_sessions(Some(fake.program())).await.unwrap();
        sessions[0].id.clone()
    };
    assert_eq!(ask().await, "a");
    until(|| gone.strong_count() == 0).await;
    assert_eq!(ask().await, "a");
    assert_eq!(fake.starts().len(), 1);
    let chats = fake.dir().join("conversations");
    std::fs::create_dir_all(&chats).unwrap();
    std::fs::write(chats.join("b.db"), "").unwrap();
    assert_eq!(ask().await, "a", "too early for the next start");
    super::last_list::age(&fake.program(), Duration::from_secs(6 * 60));
    assert_eq!(ask().await, "b");
    assert_eq!(fake.starts().len(), 2);
}

#[tokio::test]
async fn sessions_are_listed_from_all_pages() {
    let fake = script(&[
        greeting("1.6.2"),
        vec![
            expect("session/list"),
            answer(json!({"nextCursor": "p2", "sessions": [
                {"sessionId": "a", "cwd": "/D:/work/app", "title": "First\nchat",
                 "updatedAt": "2026-12-01T10:00:00Z"},
                {"sessionId": "../b", "cwd": "/x"},
            ]})),
            json!({"expect": {"method": "session/list", "params": {"cursor": "p2"}}}),
            answer(json!({"sessions": [{"sessionId": "c", "cwd": "/home/me/app"}]})),
        ],
    ]);
    let list = live_sessions(Some(fake.program())).await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].cwd.as_deref(), Some(r"D:\work\app"));
    assert_eq!(list[0].title, "First chat");
    assert_eq!(list[0].updated_at_ms, Some(1_796_119_200_000));
    assert_eq!(list[1].cwd.as_deref(), Some("/home/me/app"));
    assert_eq!(list[1].title, "Antigravity chat");
    assert_eq!(list[1].state, SessionState::Idle);
}

#[tokio::test]
async fn images_go_along_with_the_message() {
    let fake = script(&[greeting("1.6.2"), begin("s1"), vec![end("end_turn")]]);
    let image = fake.dir().join("shot.PNG");
    std::fs::write(&image, b"abc").unwrap();
    let mut wanted = request(&fake);
    wanted.images = vec![image];
    run(wanted.clone()).await.unwrap();
    let prompt = &sent(&fake, "session/prompt")[0]["params"]["prompt"];
    let expected = json!({"type": "image", "mimeType": "image/png", "data": "YWJj"});
    assert_eq!(prompt[1], expected);

    wanted.images = vec![fake.dir().join("script.jsonl")];
    let error = start_turn(wanted).await.unwrap_err();
    assert!(matches!(error, AgentError::Failed(why) if why.starts_with("script.jsonl is not")));
}

#[tokio::test]
async fn the_tools_of_agy_become_steps() {
    let call = |id: &str, more: Value| {
        let mut call = json!({"sessionUpdate": "tool_call_update", "toolCallId": id});
        let more = more.as_object().unwrap().clone();
        call.as_object_mut().unwrap().extend(more);
        update("s1", call)
    };
    let printed = |text: &str| json!([{"type": "content", "content": {"text": text}}]);
    let command = json!({"kind": "execute", "title": "Run", "rawInput": {"command": "npm test"}});
    let fake = script(&[
        greeting("1.6.2"),
        begin("s1"),
        vec![
            call("1", command.clone()),
            call("1", json!({"content": printed("1 of 2")})),
            call("1", json!({"content": printed("2 of 2")})),
            call(
                "1",
                json!({"status": "completed", "content": printed("all passed")}),
            ),
            call("2", command),
            call(
                "2",
                json!({"status": "completed", "rawOutput": {"exitCode": 3}}),
            ),
            call("3", json!({"kind": "think", "title": "Hm"})),
            call("3", json!({"status": "completed"})),
            call(
                "4",
                json!({"kind": "edit", "title": "Edit", "locations": [{"path": "a.rs"}]}),
            ),
            may_i(901, "s1", json!({"toolCallId": "4"})),
            json!({"expect": {"id": 901}, "skip_others": true}),
            call("4", json!({"status": "failed"})),
            call(
                "5",
                json!({"kind": "execute", "title": "ls", "rawInput": {"command": "ls"},
                    "content": printed("a.rs"), "rawOutput": {"exitCode": 0}}),
            ),
            call("5", json!({"status": "completed", "content": []})),
            // It said 0 before it failed.
            call(
                "6",
                json!({"kind": "execute", "title": "ls", "rawInput": {"command": "ls"},
                    "rawOutput": {"exitCode": 0}}),
            ),
            call("6", json!({"status": "failed"})),
            end("end_turn"),
        ],
    ]);
    let (handle, mut events, result) = start_turn(request(&fake)).await.unwrap();
    let mut all = Vec::new();
    while let Some(event) = events.recv().await {
        if let AgentEvent::Approval(approval) = &event {
            handle.decide(&approval.id, Decision::Deny).await.unwrap();
        }
        all.push(event);
    }
    result.await.unwrap().unwrap();
    let expected = [
        r#"1 Command "npm test" Running"#,
        // Nobody knows its exit code.
        r#"1 Done "all passed""#,
        r#"2 Command "npm test" Running"#,
        "2 Failed 3",
        "3 Done",
        r#"4 Edit "a.rs" at a.rs Running"#,
        "4 Refused",
        r#"5 Command "ls" Running"#,
        // The last update does not repeat what it printed.
        r#"5 Done 0 "a.rs""#,
        r#"6 Command "ls" Running"#,
        "6 Failed",
    ];
    assert_eq!(super::super::steps::told_steps(&all), expected);
    let commands = all.iter().filter_map(|event| match event {
        AgentEvent::Command(ended) => Some((ended.exit_code, ended.output.as_str())),
        _ => None,
    });
    let commands: Vec<_> = commands.collect();
    assert_eq!(
        commands,
        [
            (None, "all passed"),
            (Some(3), ""),
            (Some(0), "a.rs"),
            (None, "")
        ]
    );
}
