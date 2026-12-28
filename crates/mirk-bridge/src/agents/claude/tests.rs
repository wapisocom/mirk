use super::super::fake_agent::FakeAgent;
use super::*;

/// An id of its own for each test: Mirk's open sessions are known to the whole process.
fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn request(fake: &FakeAgent) -> TurnRequest {
    TurnRequest {
        program: Some(fake.program()),
        cwd: fake.dir().to_path_buf(),
        prompt: "hello".to_string(),
        model: Some("opus".to_string()),
        effort: Some("high".to_string()),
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

/// The greeting at the start of a program that is signed in.
fn greeting() -> Vec<Value> {
    vec![
        json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}},
        }}}),
    ]
}

/// Waits for a message and begins the turn; the message is `$message` from then on.
fn begin(session: &str) -> Vec<Value> {
    vec![
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
    ]
}

fn result(text: &str) -> Value {
    json!({"send": {
        "type": "result", "subtype": "success", "is_error": false, "result": text,
        "terminal_reason": "completed", "num_turns": 2, "total_cost_usd": 1.5,
        "user_message_uuids": ["$message/uuid"],
        "usage": {"input_tokens": 3, "cache_creation_input_tokens": 10,
                  "cache_read_input_tokens": 100, "output_tokens": 7},
    }})
}

fn assistant(block: Value) -> Value {
    json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
        "message": {"content": [block]}}})
}

fn said(text: &str) -> Value {
    assistant(json!({"type": "text", "text": text}))
}

fn stream(event: Value) -> Value {
    json!({"send": {"type": "stream_event", "parent_tool_use_id": null, "event": event}})
}

fn delta(text: &str) -> Value {
    stream(json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}}))
}

fn may_i(id: &str, request: Value) -> Value {
    let mut request = request;
    request["subtype"] = "can_use_tool".into();
    request["tool_use_id"] = "toolu_1".into();
    json!({"send": {"type": "control_request", "request_id": id, "request": request}})
}

fn script(parts: &[Vec<Value>]) -> FakeAgent {
    FakeAgent::new(&parts.concat())
}

async fn all_events(events: &mut mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut all = Vec::new();
    while let Some(event) = events.recv().await {
        all.push(event);
    }
    all
}

async fn next_approval(events: &mut mpsc::Receiver<AgentEvent>) -> super::super::ApprovalRequest {
    loop {
        if let AgentEvent::Approval(approval) = events.recv().await.expect("an approval") {
            return approval;
        }
    }
}

/// Runs a turn in which nobody has to do anything.
async fn play(req: TurnRequest) -> (Vec<AgentEvent>, TurnResult) {
    let (_handle, mut events, turn) = start_turn(req).await.unwrap();
    let all = all_events(&mut events).await;
    (all, turn.await.unwrap())
}

/// Ends the program that waits for the next message.
async fn end_idle(session: &str) {
    if let Taken::Idle(kept) = pool::take(session).await {
        kept.process.close().await;
    }
}

fn received(fake: &FakeAgent, kind: &str) -> Vec<Value> {
    let all = fake.received().into_iter();
    all.filter(|message| message["type"] == kind).collect()
}

#[tokio::test]
async fn a_chat_goes_on_in_the_same_program() {
    let id = new_id();
    let steps = [
        greeting(),
        begin(&id),
        vec![
            stream(json!({"type": "message_start"})),
            stream(json!({"type": "content_block_start", "content_block": {"type": "text"}})),
            delta("Let me "),
            delta("look."),
            said("Let me look."),
            assistant(json!({"type": "tool_use", "name": "Bash",
                "input": {"command": "npm test\necho done"}})),
            // What a helper writes is not the answer.
            json!({"send": {"type": "assistant", "parent_tool_use_id": "toolu_9", "uuid": "h",
                "message": {"content": [{"type": "text", "text": "helper"}]}}}),
            stream(json!({"type": "message_start"})),
            stream(json!({"type": "content_block_start", "content_block": {"type": "text"}})),
            delta("All "),
            // The connection broke: the same answer comes again.
            stream(json!({"type": "message_start"})),
            stream(json!({"type": "content_block_start", "content_block": {"type": "text"}})),
            delta("All good."),
            said("All good."),
            result("All good."),
        ],
        begin(&id),
        vec![
            // The end of a turn that Claude began by itself.
            json!({"send": {"type": "result", "subtype": "success", "result": "other",
                "user_message_uuids": ["someone-else"]}}),
            said("Again."),
            result("Again."),
        ],
    ];
    let fake = script(&steps);
    let (events, outcome) = play(request(&fake)).await;
    let outcome = outcome.unwrap();
    assert_eq!(outcome.reply, "Let me look.\n\nAll good.");
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.session_id.as_deref(), Some(id.as_str()));
    let usage = outcome.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.cached_tokens), (113, 100));
    assert_eq!((usage.completion_tokens, usage.requests), (7, 2));
    assert_eq!(usage.cost, None);
    let session = AgentEvent::Session {
        id: id.clone(),
        forked: false,
    };
    assert_eq!(events[0], session);
    let step = AgentEvent::Activity("Running: npm test…".to_string());
    let at = events.iter().position(|event| *event == step).unwrap();
    assert_eq!(events[at - 1], AgentEvent::Text("Let me look.".to_string()));
    assert_eq!(events.last(), Some(&AgentEvent::Text(outcome.reply)));

    let (events, outcome) = play(continued(&fake, &id)).await;
    assert_eq!(outcome.unwrap().reply, "Again.");
    assert_eq!(events[0], session);
    end_idle(&id).await;
    assert_eq!(fake.off_script(), Vec::<String>::new());
    let starts = fake.starts();
    assert_eq!(starts.len(), 1, "one program for both messages");
    let args = starts[0].args.join(" ");
    assert_eq!(
        args,
        "-p --input-format stream-json --output-format stream-json --verbose \
         --include-partial-messages --permission-prompt-tool stdio \
         --permission-mode default --model opus --effort high"
    );
    assert!(starts[0].api_keys.is_empty());
    let messages = received(&fake, "user");
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0]["message"],
        json!({"role": "user", "content": "hello"})
    );
}

#[tokio::test]
async fn claude_tells_its_limits_during_a_chat() {
    let end = chrono::Utc::now().timestamp() + 3600;
    let limits = json!({"status": "allowed", "unifiedWindows": {
        "five_hour": {"utilization": 0.42, "resetsAt": end}}});
    let limits = json!({"send": {"type": "rate_limit_event", "rate_limit_info": limits,
        "uuid": "u", "session_id": "s"}});
    let fake = script(&[
        greeting(),
        begin(&new_id()),
        vec![limits, said("Yes."), result("Yes.")],
    ]);
    play(request(&fake)).await.1.unwrap();
    let window = crate::usage::claude_usage().windows.remove(0);
    let told = (window.key.as_str(), window.resets_at);
    assert_eq!(told, ("five_hour", Some(end)));
    assert_eq!(window.used_percent.round(), 42.0);
}

#[tokio::test]
async fn other_settings_start_the_program_again_in_the_same_session() {
    let id = new_id();
    let turn = [greeting(), begin(&id), vec![said("Yes."), result("Yes.")]].concat();
    let fake = script(&[
        vec![json!({"args": ["--resume"]})],
        turn.clone(),
        vec![json!({"args": ["-p"]})],
        turn,
    ]);
    play(request(&fake)).await.1.unwrap();
    let again = TurnRequest {
        access: Access::AutoEdit,
        ..continued(&fake, &id)
    };
    play(again).await.1.unwrap();
    end_idle(&id).await;
    let starts = fake.starts();
    assert_eq!(starts.len(), 2);
    assert!(starts[1]
        .args
        .join(" ")
        .contains("--permission-mode acceptEdits"));
    assert!(starts[1].args.ends_with(&["--resume".to_string(), id]));
}

#[tokio::test]
async fn claude_sums_up_long_chats_in_time() {
    let windows = |fake: &FakeAgent| -> Vec<Option<String>> {
        let starts = fake.starts().into_iter();
        let window = |args: Vec<String>| {
            let at = args.iter().position(|arg| arg == SUMMARY_WINDOW)?;
            args.get(at + 1).cloned()
        };
        starts.map(|start| window(start.args)).collect()
    };
    let with_window = |request: TurnRequest| TurnRequest {
        context_window: Some(200_000),
        ..request
    };
    let turn = |id: &str| {
        let mut said = said("Yes.");
        said["send"]["message"]["usage"] = json!({"input_tokens": 5, "output_tokens": 2,
            "cache_read_input_tokens": 700});
        [greeting(), begin(id), vec![said, result("Yes.")]].concat()
    };

    let id = new_id();
    let fake = script(&[turn(&id)]);
    let outcome = play(with_window(request(&fake))).await.1.unwrap();
    assert_eq!(outcome.usage.unwrap().context_tokens, 707);
    end_idle(&id).await;
    assert_eq!(windows(&fake), [Some("200000".to_string())]);

    // The person has chosen a size themself.
    let id = new_id();
    let fake = script(&[turn(&id)]);
    let settings = r#"{"autoCompactWindow": 400000}"#;
    std::fs::write(fake.dir().join("settings.json"), settings).unwrap();
    play(with_window(request(&fake))).await.1.unwrap();
    end_idle(&id).await;
    assert_eq!(windows(&fake), [None]);
    let own = |file: &str, settings: &str| {
        let fake = FakeAgent::new(&[]);
        let nowhere = fake.dir().join("nowhere");
        std::fs::create_dir_all(fake.dir().join(".claude")).unwrap();
        std::fs::write(fake.dir().join(".claude").join(file), settings).unwrap();
        has_own_window(&nowhere, fake.dir())
    };
    let for_model = r#"{"modelSettings": {"opus": {"autoCompactWindow": 500000}}}"#;
    assert!(own("settings.json", for_model));
    let variable = r#"{"env": {"CLAUDE_CODE_AUTO_COMPACT_WINDOW": "300000"}}"#;
    assert!(own("settings.local.json", variable));
    assert!(!own("settings.json", r#"{"model": "opus"}"#));

    // A version from before the option works all the same, and is asked only once.
    let id = new_id();
    let old = "error: unknown option '--autocompact'\n";
    let fake = script(&[
        vec![
            json!({"args": [SUMMARY_WINDOW], "once": true}),
            json!({"stderr": old}),
            json!({"exit": 1}),
            json!({"args": ["-p"]}),
        ],
        turn(&id),
    ]);
    play(with_window(request(&fake))).await.1.unwrap();
    end_idle(&id).await;
    assert_eq!(windows(&fake), [Some("200000".to_string()), None]);
    assert!(!knows_the_window(&fake.program()));
}

#[tokio::test]
async fn approvals_are_asked_answered_and_withdrawn() {
    let id = new_id();
    let rules = json!([
        {"type": "addRules", "behavior": "allow", "destination": "localSettings",
         "rules": [{"toolName": "Bash", "ruleContent": "npm test:*"}]},
        {"type": "setMode", "mode": "bypassPermissions", "destination": "session"},
    ]);
    let answered = |id: &str, response: Value| {
        json!({"expect": {"type": "control_response", "response": {
            "subtype": "success", "request_id": id, "response": response}}})
    };
    let command = json!({"command": "npm test"});
    let fake = script(&[
        greeting(),
        begin(&id),
        vec![
            may_i(
                "a",
                json!({"tool_name": "Bash", "input": command,
                "permission_suggestions": rules, "description": "Runs the tests"}),
            ),
            answered(
                "a",
                json!({"behavior": "allow", "updatedInput": command, "toolUseID": "toolu_1",
                "updatedPermissions": [{"type": "addRules", "destination": "session"}]}),
            ),
            may_i(
                "b",
                json!({"tool_name": "Bash", "input": {"command": "rm -rf x\u{202e}"},
                "permission_suggestions": rules, "default_to_no": true}),
            ),
            answered("b", json!({"behavior": "deny", "interrupt": false})),
            may_i(
                "c",
                json!({"tool_name": "Write", "input": {"file_path": "a", "content": "b"},
                "permission_suggestions": rules, "suppress_always_allow_rule": true}),
            ),
            json!({"send": {"type": "control_cancel_request", "request_id": "c"}}),
            // Not for Mirk; every request needs an answer though.
            json!({"send": {"type": "control_request", "request_id": "d",
                "request": {"subtype": "mcp_message"}}}),
            json!({"expect": {"response": {"subtype": "error", "request_id": "d"}}}),
            result("Done."),
        ],
    ]);
    let (handle, mut events, turn) = start_turn(request(&fake)).await.unwrap();
    let first = next_approval(&mut events).await;
    assert_eq!(
        (first.id.as_str(), first.title.as_str()),
        ("a", "Run a command")
    );
    assert_eq!(first.detail, "npm test\n\nRuns the tests");
    assert_eq!(first.session_scope.as_deref(), Some("Run: npm test:*"));
    assert!(first.can_allow_session && first.questions.is_empty());
    let answers = Decision::Answers(BTreeMap::new());
    handle.decide("a", answers).await.unwrap_err();
    handle.decide("a", Decision::AllowForSession).await.unwrap();
    handle.decide("a", Decision::Allow).await.unwrap_err();

    let second = next_approval(&mut events).await;
    assert!(!second.can_allow_session && second.session_scope.is_none());
    assert!(second.detail.starts_with("Check this one carefully"));
    assert!(
        second.detail.contains("rm -rf x\u{fffd}"),
        "{}",
        second.detail
    );
    handle.decide("b", Decision::Deny).await.unwrap();

    let third = next_approval(&mut events).await;
    assert!(!third.can_allow_session);
    let rest = all_events(&mut events).await;
    assert!(rest.contains(&AgentEvent::ApprovalGone("c".to_string())));
    handle.decide("c", Decision::Allow).await.unwrap_err();
    assert_eq!(turn.await.unwrap().unwrap().reply, "Done.");
    end_idle(&id).await;
    assert_eq!(fake.off_script(), Vec::<String>::new());
    let first = &received(&fake, "control_response")[0]["response"]["response"];
    assert_eq!(first["updatedPermissions"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn questions_are_answered_in_claudes_own_words() {
    let id = new_id();
    let input = json!({"questions": [
        {"question": "Which one?", "header": "Pick", "multiSelect": false, "options": [
            {"label": "Red", "description": "Warm"}, {"label": "Blue", "description": "Cold"}]},
        {"question": "What else?", "header": "More", "multiSelect": true, "options": [
            {"label": "Tests", "description": ""}, {"label": "Docs", "description": ""}]},
    ]});
    let fake = script(&[
        greeting(),
        begin(&id),
        vec![
            may_i(
                "q",
                json!({"tool_name": "AskUserQuestion", "input": input,
                "requires_user_interaction": true}),
            ),
            json!({"expect": {"response": {"request_id": "q", "response": {
                "behavior": "allow",
                "updatedInput": {
                    "questions": input["questions"],
                    "answers": {"Which one?": "Green", "What else?": "Tests, Docs"},
                },
            }}}}),
            result("Fine."),
        ],
    ]);
    let (handle, mut events, turn) = start_turn(request(&fake)).await.unwrap();
    let card = next_approval(&mut events).await;
    assert_eq!(card.detail, "Red: Warm\nBlue: Cold");
    assert_eq!(card.questions[0].options, ["Red", "Blue"]);
    assert!(card.questions[1]
        .text
        .ends_with("(You can choose more than one.)"));
    handle.decide("q", Decision::Allow).await.unwrap_err();
    let list = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let answers = BTreeMap::from([
        (card.questions[0].id.clone(), list(&["Green"])),
        (card.questions[1].id.clone(), list(&["Tests", "Docs"])),
    ]);
    handle
        .decide("q", Decision::Answers(answers))
        .await
        .unwrap();
    all_events(&mut events).await;
    turn.await.unwrap().unwrap();
    end_idle(&id).await;
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[tokio::test]
async fn stop_denies_what_is_open_and_keeps_the_chat() {
    let id = new_id();
    let interrupt = json!({"expect": {"type": "control_request",
        "request": {"subtype": "interrupt", "cancel_queued": true}}});
    let fake = script(&[
        greeting(),
        begin(&id),
        vec![
            said("Half an"),
            may_i(
                "a",
                json!({"tool_name": "Bash", "input": {"command": "sleep 9"}}),
            ),
            json!({"expect": {"response": {"request_id": "a",
                "response": {"behavior": "deny", "interrupt": true}}}}),
            interrupt.clone(),
            json!({"send": {"type": "result", "subtype": "error_during_execution",
                "is_error": true, "errors": ["aborted"], "terminal_reason": "aborted_tools",
                "user_message_uuids": ["$message/uuid"]}}),
            // The second message is stopped before Claude begins with it: no result.
            json!({"expect": {"type": "user"}, "as": "message"}),
            interrupt,
            json!({"send": {"type": "command_lifecycle", "command_uuid": "$message/uuid",
                "state": "cancelled"}}),
        ],
    ]);
    let (handle, mut events, turn) = start_turn(request(&fake)).await.unwrap();
    next_approval(&mut events).await;
    handle.stop().await;
    handle.stop().await;
    let rest = all_events(&mut events).await;
    assert_eq!(rest, [AgentEvent::ApprovalGone("a".to_string())]);
    let outcome = turn.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Stopped);
    assert_eq!(outcome.reply, "Half an");

    let (handle, _events, turn) = start_turn(continued(&fake, &id)).await.unwrap();
    handle.stop().await;
    let outcome = turn.await.unwrap().unwrap();
    assert_eq!(outcome.status, TurnStatus::Stopped);
    assert_eq!(outcome.session_id.as_deref(), Some(id.as_str()));
    end_idle(&id).await;
    assert_eq!(fake.off_script(), Vec::<String>::new());
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn a_program_that_ignores_stop_is_ended() {
    let id = new_id();
    let fake = script(&[greeting(), begin(&id)]);
    let (handle, mut events, turn) = start_turn(request(&fake)).await.unwrap();
    events.recv().await.unwrap();
    handle.stop().await;
    assert_eq!(turn.await.unwrap().unwrap().status, TurnStatus::Stopped);
    assert!(!pool::is_held(&id));
}

#[tokio::test]
async fn a_session_has_one_owner() {
    let (open, copy) = (new_id(), new_id());
    let fake = script(&[
        vec![
            json!({"args": ["agents", "--json"]}),
            json!({"raw": json!([{"pid": 7, "kind": "interactive", "cwd": "/a/shop",
                "startedAt": 5, "sessionId": open, "status": "idle"}]).to_string()}),
            json!({"exit": 0}),
            json!({"args": ["--fork-session"]}),
        ],
        greeting(),
        begin(&copy),
        // Until the test has looked.
        vec![
            may_i("a", json!({"tool_name": "Bash", "input": {}})),
            json!({"expect": {}}),
        ],
        vec![result("Copied.")],
    ]);
    let busy = start_turn(continued(&fake, &open)).await;
    assert!(matches!(busy, Err(AgentError::Busy(_))));
    // On a busy computer the list takes long and a start runs alongside; it is ended unused.
    assert!(received(&fake, "user").is_empty(), "nothing was sent");
    assert!(!pool::is_held(&open));

    let fork = TurnRequest {
        fork: true,
        ..continued(&fake, &open)
    };
    let (handle, mut events, turn) = start_turn(fork).await.unwrap();
    let forked = AgentEvent::Session {
        id: copy.clone(),
        forked: true,
    };
    assert_eq!(events.recv().await, Some(forked));
    let second = start_turn(continued(&fake, &copy)).await;
    assert!(matches!(second, Err(AgentError::Busy(why)) if why.contains("still working")));
    // Only a question that has arrived can be answered.
    while !matches!(
        events.recv().await.expect("a question"),
        AgentEvent::Approval(_)
    ) {}
    handle.decide("a", Decision::Allow).await.unwrap();
    turn.await.unwrap().unwrap();
    end_idle(&copy).await;
    let args = fake.starts().pop().unwrap().args;
    let tail = ["--resume".to_string(), open, "--fork-session".to_string()];
    assert!(args.ends_with(&tail), "{args:?}");
}

#[tokio::test]
async fn problems_at_the_start_are_told_apart() {
    let refusal = |reason: &str, text: &str| {
        vec![
            json!({"stderr": format!("{text}\n")}),
            json!({"send": {"type": "result", "subtype": "error_during_execution",
                "is_error": true, "errors": [text], "startup_failure_reason": reason}}),
            json!({"exit": 1}),
        ]
    };
    let id = new_id();
    let gone = format!("No conversation found with session ID: {id}");
    let list = [
        json!({"args": ["agents"]}),
        json!({"raw": "[]"}),
        json!({"exit": 0}),
    ];
    let gone = [
        list.to_vec(),
        vec![json!({"args": ["-p"]})],
        refusal("resume_target_not_found", &gone),
    ]
    .concat();
    let fake = FakeAgent::new(&gone);
    let error = start_turn(continued(&fake, &id)).await.unwrap_err();
    assert!(matches!(error, AgentError::SessionGone(_)), "{error:?}");
    assert!(!pool::is_held(&id));

    let old = "error: unknown option '--include-partial-messages'\n";
    let fake = FakeAgent::new(&[json!({"stderr": old}), json!({"exit": 1})]);
    let error = start_turn(request(&fake)).await.unwrap_err();
    assert!(matches!(error, AgentError::TooOld(_)), "{error:?}");

    let fake = script(&[
        vec![
            json!({"args": ["auth", "status"]}),
            json!({"raw": "{\"loggedIn\": false, \"authMethod\": \"none\"}"}),
            json!({"exit": 1}),
            json!({"args": ["-p"]}),
        ],
        vec![
            json!({"expect": {"request": {"subtype": "initialize"}}}),
            json!({"send": {"type": "control_response", "response": {
                "subtype": "success", "request_id": "$last/request_id",
                "response": {"account": {"tokenSource": "none", "apiProvider": "firstParty"}},
            }}}),
        ],
    ]);
    let error = start_turn(request(&fake)).await.unwrap_err();
    assert!(matches!(error, AgentError::NotSignedIn(_)), "{error:?}");
    assert!(received(&fake, "user").is_empty(), "nothing was sent");

    // Full access as the administrator of a Unix system.
    let id = new_id();
    let root = "--dangerously-skip-permissions cannot be used with root/sudo privileges";
    let fake = script(&[
        vec![
            json!({"args": ["bypassPermissions"]}),
            json!({"stderr": format!("{root} for security reasons\n")}),
            json!({"exit": 1}),
            json!({"args": ["acceptEdits"]}),
        ],
        greeting(),
        begin(&id),
        vec![result("Ok.")],
    ]);
    let full = TurnRequest {
        access: Access::FullAuto,
        ..request(&fake)
    };
    assert_eq!(play(full).await.1.unwrap().reply, "Ok.");
    end_idle(&id).await;
}

#[tokio::test]
async fn a_crash_tells_whether_the_message_may_have_arrived() {
    let fake = script(&[
        greeting(),
        vec![json!({"expect": {"type": "user"}}), json!({"exit": 3})],
    ]);
    let (events, error) = play(request(&fake)).await;
    assert!(events.is_empty());
    assert!(matches!(error, Err(AgentError::MaybeSent(why)) if why.contains("does not send it")));

    let id = new_id();
    let fake = script(&[greeting(), begin(&id), vec![said("Hm"), json!({"exit": 3})]]);
    let (_, error) = play(request(&fake)).await;
    assert!(matches!(error, Err(AgentError::MaybeSent(why)) if why.contains("had arrived")));
    assert!(!pool::is_held(&id));
}

/// Writes to the session's file, as Claude does.
fn write_transcript(fake: &FakeAgent, session: &str, text: &str) {
    let project = fake.dir().join("projects").join("-work");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join(format!("{session}.jsonl")), text).unwrap();
}

/// The answer to `claude agents --json`.
fn list_of(sessions: Value) -> Vec<Value> {
    vec![
        json!({"args": ["agents", "--json"]}),
        json!({"raw": sessions.to_string()}),
        json!({"exit": 0}),
    ]
}

#[tokio::test]
async fn a_waiting_program_is_not_used_after_the_session_went_on_elsewhere() {
    let id = new_id();
    let turn = [greeting(), begin(&id), vec![result("Yes.")]].concat();
    let fake = script(&[
        list_of(json!([])),
        vec![json!({"args": ["--resume"]})],
        turn.clone(),
        vec![json!({"args": ["-p"]})],
        turn,
    ]);
    write_transcript(&fake, &id, "one");
    play(request(&fake)).await.1.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    write_transcript(&fake, &id, "one, and two in a terminal");
    play(continued(&fake, &id)).await.1.unwrap();
    end_idle(&id).await;
    let starts = fake.starts();
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[1].args, ["agents", "--json"], "the list comes first");
    assert!(starts[2].args.contains(&"--resume".to_string()));
}

#[tokio::test]
async fn a_session_nobody_else_has_written_to_starts_without_waiting_for_the_list() {
    let id = new_id();
    let turn = [greeting(), begin(&id), vec![result("Yes.")]].concat();
    let fake = script(&[
        vec![
            json!({"args": ["agents", "--json"]}),
            json!({"wait_ms": 60_000}),
        ],
        vec![json!({"args": ["-p"]})],
        turn,
    ]);
    write_transcript(&fake, &id, "one");
    play(request(&fake)).await.1.unwrap();
    pool::restart(&fake.program()).await;
    assert!(!pool::is_held(&id));
    let started = Instant::now();
    play(continued(&fake, &id)).await.1.unwrap();
    end_idle(&id).await;
    // The list has at most its three seconds, and the start is one of a small program.
    assert!(started.elapsed() < Duration::from_secs(12));
    assert_eq!(fake.starts().len(), 3);

    // It is open in a window all the same. Mirk's own new program in the list does not count.
    for (started_at, open) in [(5, true), (9_000_000_000_000_i64, false)] {
        let id = new_id();
        let entry = json!([{"pid": 7, "kind": "interactive", "cwd": "/a", "sessionId": id,
            "startedAt": started_at, "status": "idle"}]);
        let turn = [greeting(), begin(&id), vec![result("Yes.")]].concat();
        let fake = script(&[list_of(entry), vec![json!({"args": ["-p"]})], turn]);
        write_transcript(&fake, &id, "one");
        play(request(&fake)).await.1.unwrap();
        pool::restart(&fake.program()).await;
        let again = start_turn(continued(&fake, &id)).await;
        if open {
            assert!(matches!(again, Err(AgentError::Busy(_))));
            assert!(!pool::is_held(&id));
        } else {
            again.unwrap().2.await.unwrap().unwrap();
            end_idle(&id).await;
        }
    }
}

#[tokio::test]
async fn a_slow_list_is_still_heard_before_the_message_goes_out() {
    // The start may also fail, because the session is open elsewhere.
    for start in [greeting(), vec![json!({"exit": 1})]] {
        let id = new_id();
        let entry = json!([{"pid": 7, "kind": "interactive", "cwd": "/a", "sessionId": id,
            "startedAt": 5, "status": "idle"}]);
        let mut list = list_of(entry);
        list.insert(1, json!({"wait_ms": 4_000}));
        let fake = script(&[list, vec![json!({"args": ["--resume"]})], start]);
        let error = start_turn(continued(&fake, &id)).await.unwrap_err();
        assert!(matches!(error, AgentError::Busy(_)), "{error:?}");
        assert_eq!(fake.starts().len(), 2, "it started without waiting longer");
        assert!(received(&fake, "user").is_empty());
        assert!(!pool::is_held(&id));
    }
}

#[tokio::test]
async fn a_restart_ends_waiting_programs_and_those_that_work_after_their_turn() {
    let (waits, works) = (new_id(), new_id());
    let part = |id: &str, more: Vec<Value>| {
        let end = vec![result("Yes.")];
        let start = vec![json!({"args": ["-p"], "once": true})];
        [start, greeting(), begin(id), more, end].concat()
    };
    let ask = may_i("a", json!({"tool_name": "Bash", "input": {}}));
    let fake = script(&[
        part(&waits, vec![]),
        part(
            &works,
            vec![ask, json!({"expect": {"type": "control_response"}})],
        ),
    ]);
    play(request(&fake)).await.1.unwrap();
    let (handle, mut events, turn) = start_turn(request(&fake)).await.unwrap();
    next_approval(&mut events).await;
    assert!(pool::is_held(&waits));
    super::super::restart(AgentKind::Claude, &fake.program()).await;
    assert!(!pool::is_held(&waits), "it is gone, not just going");
    assert!(pool::is_held(&works), "a turn is never cut off");
    handle.decide("a", Decision::Allow).await.unwrap();
    turn.await.unwrap().unwrap();
    assert!(matches!(pool::take(&works).await, Taken::Free(_)));
}

#[tokio::test]
async fn a_message_during_a_restart_waits_for_the_new_program() {
    let id = new_id();
    let turn = [greeting(), begin(&id), vec![result("Yes.")]].concat();
    // It takes its time to end.
    let slow = vec![json!({"wait_ms": 1_500})];
    let start = |once: bool| vec![json!({"args": ["-p"], "once": once})];
    let fake = script(&[start(true), turn.clone(), slow, start(false), turn]);
    play(request(&fake)).await.1.unwrap();
    let program = fake.program();
    let restart = tokio::spawn(async move { pool::restart(&program).await });
    while pool::restarts(&fake.program()) == 0 {
        tokio::task::yield_now().await;
    }
    play(continued(&fake, &id)).await.1.unwrap();
    restart.await.unwrap();
    end_idle(&id).await;
}

#[tokio::test]
async fn another_sign_in_starts_the_program_again() {
    let id = new_id();
    let fake = script(&[greeting(), begin(&id), vec![result("Yes.")]]);
    let sign_in = fake.dir().join(".credentials.json");
    std::fs::write(&sign_in, "first").unwrap();
    play(request(&fake)).await.1.unwrap();
    std::fs::write(&sign_in, "the other").unwrap();
    play(continued(&fake, &id)).await.1.unwrap();
    end_idle(&id).await;
    assert_eq!(fake.starts().len(), 2);
}

#[tokio::test]
async fn an_api_key_from_claudes_own_settings_is_not_used() {
    let account = |account: Value| {
        let mut steps = greeting();
        steps[1]["send"]["response"]["response"]["account"] = account;
        FakeAgent::new(&steps)
    };
    let fake = account(json!({"tokenSource": "apiKeyHelper", "apiKeySource": "apiKeyHelper"}));
    let error = start_turn(request(&fake)).await.unwrap_err();
    assert!(
        matches!(&error, AgentError::NotSignedIn(why) if why.contains("(apiKeyHelper)")),
        "{error:?}"
    );
    assert!(received(&fake, "user").is_empty(), "nothing was sent");

    let used = |account: Value| api_key(&account);
    for key in ["ANTHROPIC_API_KEY", "/login managed key", "apiKeyHelper"] {
        let console = json!({"tokenSource": "none", "apiKeySource": key, "email": "a@b.c"});
        assert_eq!(used(console).as_deref(), Some(key));
    }
    let token = json!({"tokenSource": "ANTHROPIC_AUTH_TOKEN"});
    assert!(used(token).is_some());
    for own in [
        json!({"subscriptionType": "Claude Max", "email": "a@b.c"}),
        json!({"subscriptionType": "Claude Pro", "apiKeySource": "/login managed key"}),
        json!({"tokenSource": "claude.ai"}),
        json!({"tokenSource": "CLAUDE_CODE_OAUTH_TOKEN", "apiKeySource": "none"}),
        json!({"apiProvider": "bedrock"}),
        Value::Null,
    ] {
        assert_eq!(used(own), None);
    }
}

#[test]
fn a_card_tells_what_changes_the_effect() {
    let cwd = Path::new("/work");
    let card = |tool: &str, input: Value, suggestions: Value| {
        let request = json!({"tool_name": tool, "input": input,
            "permission_suggestions": suggestions});
        Ask::read("a", &request, cwd)
    };
    let command = json!({"command": "make install", "dangerouslyDisableSandbox": true});
    let (_, shown) = card("Bash", command, json!([]));
    assert_eq!(
        shown.detail,
        "Runs outside Claude's sandbox.\n\nmake install"
    );
    let edit = json!({"file_path": "/work/a.rs", "old_string": "a", "new_string": "b",
        "replace_all": true});
    let mode = json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]);
    let (_, shown) = card("Edit", edit, mode);
    assert_eq!(shown.detail, "a.rs\nEverywhere in the file\n\n- a\n+ b\n");
    let scope = shown.session_scope.unwrap();
    assert!(
        scope.starts_with("All file changes in this project"),
        "{scope}"
    );

    let rules = |rules: Value| json!({"type": "addRules", "behavior": "allow", "rules": rules});
    let suggestions = json!([
        rules(json!([{"toolName": "Bash"}, {"toolName": "Read", "ruleContent": "//etc/**"}])),
        {"type": "addDirectories", "directories": ["/other"]},
        // Each of these is more than the card could tell, so it is not granted either.
        rules(json!([{"toolName": "Bash", "ruleContent": 5}])),
        rules(json!([{"toolName": "Bash", "ruleContent": "x".repeat(MANY)}])),
        {"type": "removeRules", "behavior": "deny", "rules": [{"toolName": "Bash"}]},
    ]);
    let (ask, shown) = card("Bash", json!({"command": "ls"}), suggestions);
    assert_eq!(
        shown.session_scope.as_deref(),
        Some("Run any command\nRead: //etc/**\nUse the folder /other")
    );
    let answer = ask.answer(Decision::AllowForSession).unwrap();
    assert_eq!(answer["updatedPermissions"].as_array().unwrap().len(), 2);
    let (ask, shown) = card("Bash", json!({}), json!([rules(json!([{"toolName": ""}]))]));
    assert!(!shown.can_allow_session && shown.session_scope.is_none());
    let answer = ask.answer(Decision::AllowForSession).unwrap();
    assert!(answer.get("updatedPermissions").is_none());
}

const MANY: usize = 5_000;

#[tokio::test]
async fn an_error_result_is_explained_and_ends_the_program() {
    let id = new_id();
    let limit = "You've hit your session limit · resets 5pm (Europe/Istanbul)";
    let fake = script(&[
        greeting(),
        begin(&id),
        vec![
            json!({"send": {"type": "assistant", "uuid": "x", "error": "rate_limit",
                "message": {"content": [{"type": "text", "text": limit}]}}}),
            json!({"send": {"type": "result", "subtype": "success", "is_error": true,
                "terminal_reason": "api_error", "result": limit}}),
        ],
    ]);
    let (events, error) = play(request(&fake)).await;
    let why = format!("Claude Code returned an error: {limit}");
    assert!(crate::usage::detect_limit_error(&why, 0).is_some());
    assert_eq!(error, Err(AgentError::Failed(why)));
    assert_eq!(
        events.len(),
        1,
        "the error is not part of the answer: {events:?}"
    );
    assert!(matches!(pool::take(&id).await, Taken::Free(_)));
}

#[test]
fn errors_become_plain_sentences() {
    let sentence = |kind, detail| words::failure(kind, detail).to_string();
    let signed_out = words::failure("authentication_failed", "Not logged in · Please run /login");
    assert!(matches!(signed_out, AgentError::NotSignedIn(why) if !why.contains("/login")));
    assert!(sentence("overloaded", "API Error: 529").contains("very busy"));
    assert!(sentence("model_not_found", "x").contains("another model"));
    let old = "Claude AI usage limit reached|1900007200";
    assert_eq!(sentence("", old), old);
    let secret = sentence(
        "",
        "bad key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789",
    );
    assert!(!secret.contains("abcdefgh"), "{secret}");
    let held = words::start_failure("session_held_by_background", "x");
    assert!(matches!(held, AgentError::Busy(_)));
}

#[tokio::test]
async fn a_waiting_program_ends_after_its_time_or_when_claude_goes_on_alone() {
    let id = new_id();
    let fake = script(&[greeting(), begin(&id), vec![result("Yes.")]]);
    play(request(&fake)).await.1.unwrap();
    let Taken::Idle(kept) = pool::take(&id).await else {
        panic!("the program should wait");
    };
    pool::keep(*kept, Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Waits until the program is gone.
    assert!(matches!(pool::take(&id).await, Taken::Free(_)));

    let id = new_id();
    let fake = script(&[
        greeting(),
        begin(&id),
        vec![
            result("Yes."),
            json!({"wait_ms": 300}),
            json!({"send": {"type": "system", "subtype": "init", "session_id": id}}),
            json!({"expect": {"request": {"subtype": "interrupt"}}}),
            json!({"note": "stopped"}),
        ],
    ]);
    play(request(&fake)).await.1.unwrap();
    for _ in 0..500 {
        if !pool::is_held(&id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pool::is_held(&id));
    assert_eq!(fake.notes(), ["stopped"]);
}

#[tokio::test]
async fn sessions_of_this_computer_are_listed() {
    let ids: Vec<String> = (0..5).map(|_| new_id()).collect();
    let _ours = Hold::new(&ids[3]).unwrap();
    let list = json!([
        {"pid": 1, "cwd": "/work/shop", "kind": "interactive", "startedAt": 1_797_978_985_741_i64,
         "sessionId": ids[0], "name": "shop-82", "status": "busy", "new_field": {}},
        {"pid": 2, "cwd": "/work/shop", "kind": "interactive", "startedAt": 2,
         "sessionId": ids[1], "status": "waiting", "waitingFor": "permission prompt"},
        {"id": "7c5dcf5d", "cwd": "/work/shop", "kind": "background", "startedAt": 3,
         "sessionId": ids[2], "state": "blocked"},
        {"pid": 4, "cwd": "/work/shop", "kind": "interactive", "startedAt": 4,
         "sessionId": ids[3], "status": "idle"},
        {"cwd": "/work/shop", "kind": "background", "startedAt": 5,
         "sessionId": ids[4], "state": "done"},
        {"pid": 6, "cwd": "/work/new", "kind": "interactive", "startedAt": 6},
    ]);
    let fake = FakeAgent::new(&[json!({"raw": list.to_string()}), json!({"exit": 0})]);
    let ask = || live_sessions(Some(fake.program()));
    let (sessions, same) = tokio::join!(ask(), ask());
    let sessions = sessions.unwrap();
    assert_eq!(sessions, same.unwrap());
    assert_eq!(fake.starts().len(), 1, "both share one list");
    assert_eq!(fake.starts()[0].args, ["agents", "--json"]);
    let seen: Vec<_> = sessions
        .iter()
        .map(|s| (s.title.as_str(), s.state, s.open_elsewhere))
        .collect();
    let expected = [
        ("shop-82", SessionState::Working, true),
        ("shop", SessionState::NeedsApproval, true),
        ("shop", SessionState::NeedsInput, true),
        ("shop", SessionState::Idle, false),
        ("shop", SessionState::Idle, false),
    ];
    assert_eq!(seen, expected);
    assert_eq!(sessions[0].updated_at_ms, Some(1_797_978_985_741));

    let old = json!({"stderr": "error: unknown option '--json'\n"});
    let fake = FakeAgent::new(&[old, json!({"exit": 1})]);
    let error = live_sessions(Some(fake.program())).await.unwrap_err();
    assert!(matches!(error, AgentError::TooOld(_)), "{error:?}");
}

/// A page asks for the sessions so long after the last question. Returns also how often the program
/// was started for it.
async fn asked_later(
    fake: &FakeAgent,
    seconds: u64,
) -> (Result<Vec<SessionInfo>, AgentError>, usize) {
    let last = LISTS.lock().unwrap().get(&fake.program()).cloned();
    if let Some(last) = last {
        let mut last = last.lock().await;
        let older = |at: &mut Instant| *at = at.checked_sub(Duration::from_secs(seconds)).unwrap();
        last.failed.as_mut().map(|(at, _)| at).map(older);
        last.list.as_mut().map(|list| &mut list.ended).map(older);
    }
    let before = fake.starts().len();
    let answer = live_sessions(Some(fake.program())).await;
    (answer, fake.starts().len() - before)
}

#[tokio::test]
async fn an_unchanged_list_starts_nothing() {
    let id = new_id();
    let list = json!([{"pid": 1, "cwd": "/work", "startedAt": 1, "sessionId": id,
        "status": "idle"}]);
    let fake = FakeAgent::new(&[json!({"raw": list.to_string()}), json!({"exit": 0})]);
    let (records, project) = (
        fake.dir().join("sessions"),
        fake.dir().join("projects/work"),
    );
    std::fs::create_dir_all(&records).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(records.join("1.json"), "{}").unwrap();
    let transcript = project.join(format!("{id}.jsonl"));
    std::fs::write(&transcript, "1").unwrap();
    // One question a minute, as pages ask. Returns how often the program was started for it.
    let seconds_later = |seconds: u64| {
        let asked = asked_later(&fake, seconds);
        async move {
            let (answer, starts) = asked.await;
            answer.unwrap();
            starts
        }
    };
    assert_eq!(seconds_later(0).await, 1);
    assert_eq!(seconds_later(60).await, 0, "nothing has changed");
    // The records stay the same while a session works, its transcript does not.
    std::fs::write(&transcript, "12").unwrap();
    for expected in [1, 1, 1, 0] {
        assert_eq!(seconds_later(60).await, expected);
    }
    std::fs::write(records.join("2.json"), "{}").unwrap();
    std::fs::write(records.join("2.key"), "secret").unwrap();
    for expected in [1, 1, 1, 0] {
        assert_eq!(seconds_later(60).await, expected);
    }
    std::fs::write(records.join("2.key"), "other secret").unwrap();
    assert_eq!(seconds_later(60).await, 0);
    assert_eq!(seconds_later(301).await, 1, "now and then without a sign");
    assert_eq!(seconds_later(60).await, 0);

    // Before a session goes on, only a list of this moment will do.
    let starts = fake.starts().len();
    let now = Wish::Now(Some(Instant::now()));
    read_sessions(&fake.program(), fake.dir(), now)
        .await
        .unwrap();
    assert_eq!(fake.starts().len(), starts + 1);
}

#[tokio::test]
async fn a_working_session_is_looked_at_more_often() {
    let id = new_id();
    let list = json!([{"pid": 1, "cwd": "/work", "startedAt": 1, "sessionId": id,
        "status": "busy"}]);
    let fake = FakeAgent::new(&[json!({"raw": list.to_string()}), json!({"exit": 0})]);
    let project = fake.dir().join("projects/work");
    let agents = project.join(&id).join("subagents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(project.join(format!("{id}.jsonl")), "1").unwrap();
    assert_eq!(asked_later(&fake, 0).await.1, 1);
    assert_eq!(asked_later(&fake, 60).await.1, 0);
    assert_eq!(asked_later(&fake, 60).await.1, 1, "it may wait by now");
    // Its agents work while its own transcript stays the same.
    for text in ["1", "12"] {
        assert_eq!(asked_later(&fake, 60).await.1, 0);
        std::fs::write(agents.join("agent-1.jsonl"), text).unwrap();
        for expected in [1, 1, 1] {
            assert_eq!(asked_later(&fake, 60).await.1, expected);
        }
    }
}

#[tokio::test]
async fn a_program_that_gives_no_list_is_left_alone_for_a_while() {
    let list = |once: bool| json!({"args": ["agents", "--json"], "once": once});
    let fake = FakeAgent::new(&[
        list(true),
        json!({"raw": "[]"}),
        json!({"exit": 0}),
        list(false),
        json!({"stderr": "error: unknown option '--json'\n"}),
        json!({"exit": 1}),
    ]);
    let records = fake.dir().join("sessions");
    std::fs::create_dir_all(&records).unwrap();
    let (answer, starts) = asked_later(&fake, 0).await;
    assert_eq!((answer.unwrap().len(), starts), (0, 1));
    std::fs::write(records.join("1.json"), "{}").unwrap();
    for expected in [1, 0, 0, 0, 0, 1, 0] {
        let (answer, starts) = asked_later(&fake, 61).await;
        assert!(matches!(answer, Err(AgentError::TooOld(_))), "{answer:?}");
        assert_eq!(starts, expected);
    }
    // A session that is about to go on does not wait for that.
    let starts = fake.starts().len();
    let now = Wish::Now(None);
    let answer = read_sessions(&fake.program(), fake.dir(), now).await;
    assert!(answer.is_err());
    assert_eq!(fake.starts().len(), starts + 1);
    // After an update.
    super::super::restart(AgentKind::Claude, &fake.program()).await;
    assert_eq!(asked_later(&fake, 0).await.1, 1);
}

#[tokio::test]
async fn after_a_failure_that_can_pass_a_page_soon_asks_again() {
    let fake = FakeAgent::new(&[json!({"stderr": "busy\n"}), json!({"exit": 1})]);
    for expected in [1, 0, 1, 0, 1] {
        let (answer, starts) = asked_later(&fake, 61).await;
        assert!(!matches!(answer, Ok(_) | Err(AgentError::TooOld(_))));
        assert_eq!(starts, expected);
    }
}

#[tokio::test]
async fn a_session_that_refused_mirk_stays_open_elsewhere() {
    let id = new_id();
    let list = json!([{"pid": 1, "cwd": "/work", "startedAt": 1, "sessionId": id,
        "status": "idle"}]);
    let fake = FakeAgent::new(&[json!({"raw": list.to_string()}), json!({"exit": 0})]);
    // As before a message: Mirk has the session while it looks who else has it.
    let hold = Hold::new(&id).unwrap();
    let now = Wish::Now(None);
    read_sessions(&fake.program(), fake.dir(), now)
        .await
        .unwrap();
    drop(hold);
    for (seconds, expected) in [(0, 1), (60, 0)] {
        let (answer, starts) = asked_later(&fake, seconds).await;
        assert!(answer.unwrap()[0].open_elsewhere);
        assert_eq!(starts, expected);
    }
}

#[tokio::test]
async fn pictures_go_with_the_message() {
    let fake = FakeAgent::new(&[]);
    let (picture, text) = (fake.dir().join("a.png"), fake.dir().join("b.png"));
    std::fs::write(&picture, b"\x89PNG\r\n").unwrap();
    std::fs::write(&text, "no picture").unwrap();
    let with = |path: &Path| TurnRequest {
        images: vec![path.to_path_buf()],
        ..request(&fake)
    };
    let content = message_content(&with(&picture)).await.unwrap();
    let expected = json!([
        {"type": "image", "source":
            {"type": "base64", "media_type": "image/png", "data": "iVBORw0K"}},
        {"type": "text", "text": "hello"},
    ]);
    assert_eq!(content, expected);
    let error = start_turn(with(&text)).await.unwrap_err();
    assert!(error.to_string().contains("b.png is not a PNG"), "{error}");
    assert!(fake.starts().is_empty());
}

#[test]
fn unsafe_arguments_are_refused() {
    let fake = FakeAgent::new(&[]);
    let model = TurnRequest {
        model: Some("--bare".to_string()),
        ..request(&fake)
    };
    arguments(&model).unwrap_err();
    let effort = TurnRequest {
        effort: Some("high --bare".to_string()),
        ..request(&fake)
    };
    arguments(&effort).unwrap_err();
    let read_only = TurnRequest {
        access: Access::ReadOnly,
        ..request(&fake)
    };
    let args = arguments(&read_only).unwrap().join(" ");
    assert!(args.contains("dontAsk --disallowedTools Bash,PowerShell,Edit,Write"));
}

#[test]
fn steps_are_one_short_line() {
    let cwd = std::env::temp_dir().join("shop");
    let line = |tool: &str, input: Value| activity(tool, &input, &cwd);
    let file = cwd.join("main.rs");
    assert_eq!(
        line("Edit", json!({"file_path": file})),
        Some("Editing: main.rs".to_string())
    );
    assert_eq!(
        line("mcp__github__create_issue", json!({})),
        Some("Using: create_issue (github)".to_string())
    );
    assert_eq!(line("Bash", json!({})), Some("Running".to_string()));
    assert_eq!(line("AskUserQuestion", json!({})), None);
    let long = line("Grep", json!({"pattern": "x".repeat(500)})).unwrap();
    assert!(long.chars().count() < 170 && long.ends_with('…'));
}

#[test]
fn a_replaced_message_leaves_the_answer() {
    let message = |id: &str, text: &str, old: &[&str]| {
        json!({"uuid": id, "supersedes": old, "message":
            {"content": [{"type": "text", "text": text}]}})
    };
    let mut answer = Answer::default();
    answer.message(&message("1", "First.", &[]));
    answer.message(&message("2", "Refused.", &[]));
    answer.message(&message("3", "New.", &["2"]));
    assert_eq!(answer.finish("New."), "First.\n\nNew.");
    assert_eq!(answer.finish("Extra."), "First.\n\nNew.\n\nExtra.");
    assert_eq!(Answer::default().finish(" Only. "), "Only.");
}
