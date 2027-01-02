//! Codex chats that run in the cloud, through `codex exec --cloud --json` and the person's own
//! ChatGPT sign-in. One program per message; it writes whole messages, no single words.
//!
//! OpenAI offers no way to read a cloud chat again later. So the caller has to save the id at
//! [`AgentEvent::Session`] and the text at every [`AgentEvent::Text`].

use super::child::{self, AgentChild, ErrorTail};
use super::rpc::JsonLines;
use super::{codex, TurnCommand, EVENT_BUFFER};
use super::{
    AgentError, AgentEvent, AgentKind, Turn, TurnHandle, TurnOutcome, TurnRequest, TurnStatus,
};
use crate::morse_agent::MorseUsage;
use crate::providers::ensure_safe_model_id;
use crate::session_importer::redact_sensitive_text;
use serde_json::Value;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// Also sent as the last activity of a stopped turn. Ending the program here only ends listening.
pub const STOPPED_NOTE: &str = "Mirk stopped listening, but the task may still be running in the \
                                cloud. Open chatgpt.com/codex to check or stop it.";

/// The program ends by itself right after its last line.
const END_LIMIT: Duration = Duration::from_secs(10);

/// Sends one message: a new cloud chat, or the next message of `req.session_id`. Codex chooses the
/// repository from the GitHub address of `req.cwd`. It accepts neither an effort nor the access
/// setting, so those are not used; the model counts only for a new chat.
///
/// The turn never asks for an approval: Codex takes those only on its own page.
pub async fn start_turn(req: TurnRequest) -> Result<Turn, AgentError> {
    let args = arguments(&req)?;
    let program = child::find_program(AgentKind::Codex, req.program).await?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut child = AgentChild::spawn(AgentKind::Codex, &program, &args, Some(&req.cwd)).await?;
    let (Some(mut stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
        return Err(AgentError::Failed("Codex cannot be reached.".to_string()));
    };
    let prompt = req.prompt;
    // Apart from reading, because Codex may write before it has read everything. If this fails,
    // Codex has ended and says why.
    tokio::spawn(async move {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let (handle, commands) = TurnHandle::new();
    let (events, receiver) = mpsc::channel(EVENT_BUFFER);
    let run = Run {
        events,
        project: req.cwd,
        session: None,
        messages: Vec::new(),
        usage: None,
        end: None,
    };
    let task = tokio::spawn(run.play(child, JsonLines::new(stdout), commands));
    Ok((handle, receiver, task))
}

fn arguments(req: &TurnRequest) -> Result<Vec<String>, AgentError> {
    let failed = |why: &str| AgentError::Failed(why.to_string());
    if req.fork {
        return Err(failed("Codex cannot copy a cloud chat."));
    }
    let mut args = vec!["exec"];
    if let Some(id) = &req.session_id {
        // Anything else would be taken for the name of a chat, or for an option.
        if uuid::Uuid::parse_str(id).is_err() {
            return Err(failed("This is not the id of a Codex cloud chat."));
        }
        args.push("resume");
    }
    args.extend(["--cloud", "--json", "--skip-git-repo-check"]);
    // A chat keeps the model it began with.
    if let (None, Some(model)) = (&req.session_id, &req.model) {
        ensure_safe_model_id(model).map_err(|e| failed(&e.to_string()))?;
        args.extend(["--model", model]);
    }
    let mut args: Vec<String> = args.into_iter().map(str::to_string).collect();
    for image in &req.images {
        let path = image.to_str();
        let path = path.ok_or_else(|| failed("The name of an image cannot be used."))?;
        args.extend(["--image".to_string(), path.to_string()]);
    }
    // Without it, "-" would be one more image.
    args.push("--".to_string());
    args.extend(req.session_id.clone());
    args.push("-".to_string());
    Ok(args)
}

struct Run {
    events: mpsc::Sender<AgentEvent>,
    project: PathBuf,
    session: Option<String>,
    /// Item id and text.
    messages: Vec<(String, String)>,
    usage: Option<MorseUsage>,
    /// What Codex itself said about the end of the turn.
    end: Option<Result<TurnStatus, AgentError>>,
}

impl Run {
    async fn play(
        mut self,
        child: AgentChild,
        mut lines: JsonLines<tokio::process::ChildStdout>,
        mut commands: mpsc::UnboundedReceiver<TurnCommand>,
    ) -> Result<TurnOutcome, AgentError> {
        let errors = child.errors();
        let mut has_handle = true;
        while self.end.is_none() {
            tokio::select! {
                line = lines.next() => match line {
                    Some(line) => self.told(&line).await,
                    None => break,
                },
                command = commands.recv(), if has_handle => match command {
                    Some(TurnCommand::Stop) => {
                        child.finish(Duration::ZERO).await;
                        self.emit(AgentEvent::Activity(STOPPED_NOTE.to_string())).await;
                        return Ok(self.outcome(TurnStatus::Stopped));
                    }
                    // There is never anything to decide, and nobody listens; dropping it says so.
                    Some(TurnCommand::Decide { .. } | TurnCommand::Say { .. }) => {}
                    None => has_handle = false,
                },
            }
        }
        let status = child.finish(END_LIMIT).await;
        let end = match self.end.take() {
            Some(end) => end,
            None => {
                let said = last_error(&errors, status).await;
                ended_early(&said, status, self.session.is_some())
            }
        };
        end.map(|status| self.outcome(status))
    }

    fn outcome(&mut self, status: TurnStatus) -> TurnOutcome {
        TurnOutcome {
            reply: self.text(),
            session_id: self.session.clone(),
            status,
            usage: self.usage.take(),
            plan: None,
        }
    }

    fn text(&self) -> String {
        let texts = self.messages.iter().map(|(_, text)| text.trim());
        let texts: Vec<&str> = texts.filter(|text| !text.is_empty()).collect();
        texts.join("\n\n")
    }

    /// Everything here has to be saved, so nothing is left out. An error means that nobody listens.
    async fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event).await;
    }

    async fn told(&mut self, line: &Value) {
        let item = &line["item"];
        let kind = line["type"].as_str().unwrap_or_default();
        match kind {
            "thread.started" => {
                if let Some(id) = line["thread_id"].as_str() {
                    self.session = Some(id.to_string());
                    let (id, forked) = (id.to_string(), false);
                    self.emit(AgentEvent::Session { id, forked }).await;
                }
            }
            "item.started" | "item.updated" | "item.completed" => match item["type"].as_str() {
                Some("agent_message") => {
                    let id = item["id"].as_str().unwrap_or_default();
                    let text = item["text"].as_str().unwrap_or_default().to_string();
                    let before = self.text();
                    match self.messages.iter_mut().find(|(known, _)| known == id) {
                        Some((_, known)) => *known = text,
                        None => self.messages.push((id.to_string(), text)),
                    }
                    let now = self.text();
                    if now != before {
                        self.emit(AgentEvent::Text(now)).await;
                    }
                }
                // Only a warning: the turn goes on, and a real failure comes as `turn.failed`.
                Some("error") => {
                    let text = item["message"].as_str().unwrap_or_default();
                    let text = redact_sensitive_text(text);
                    self.emit(AgentEvent::Activity(text)).await;
                }
                _ if kind == "item.started" => {
                    if let Some(line) = codex::activity(item, &self.project) {
                        self.emit(AgentEvent::Activity(line)).await;
                    }
                }
                _ => {}
            },
            "turn.completed" => {
                let count = |name: &str| line["usage"][name].as_u64().unwrap_or(0);
                self.usage = Some(MorseUsage {
                    context_tokens: 0,
                    requests: 1,
                    prompt_tokens: count("input_tokens"),
                    cached_tokens: count("cached_input_tokens"),
                    completion_tokens: count("output_tokens"),
                    cost: None,
                });
                self.end = Some(Ok(TurnStatus::Completed));
            }
            "turn.failed" => {
                self.end = Some(Err(codex::turn_error(&line["error"])));
            }
            _ => {}
        }
    }
}

/// What the program wrote about its end, without the warnings before it.
async fn last_error(errors: &ErrorTail, status: Option<ExitStatus>) -> String {
    let mut text = errors.text();
    // The reader may still be a moment behind the end of the program.
    for _ in 0..20 {
        if status.is_some_and(|s| s.success()) || text.contains("rror:") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        text = errors.text();
    }
    let line = text.lines().rev().find_map(|l| l.strip_prefix("Error: "));
    line.map_or_else(|| text.clone(), str::to_string)
}

/// The turn ended without `turn.completed` or `turn.failed`. `opened`: the chat had an id.
fn ended_early(
    said: &str,
    status: Option<ExitStatus>,
    opened: bool,
) -> Result<TurnStatus, AgentError> {
    let code = status.and_then(|status| status.code());
    let has = |part: &str| said.contains(part);
    Err(if has("waiting for approval or user input") {
        // The message has arrived, so this must not lead to sending it again.
        AgentError::MaybeSent(
            "Codex waits for your approval or an answer in the cloud. Mirk cannot give it: open \
             chatgpt.com/codex and answer there."
                .to_string(),
        )
    } else if has("already has an active turn") {
        AgentError::Busy(
            "Codex is still working on an earlier message of this cloud chat. Try again when it \
             is done."
                .to_string(),
        )
    } else if !opened && (has("Sign in with ChatGPT") || has("credential expired")) {
        AgentError::NotSignedIn(
            "Codex needs your ChatGPT sign-in to work in the cloud. Sign in to Codex again."
                .to_string(),
        )
    } else if !opened && code == Some(2) {
        // The usual exit code of a program that does not know its arguments.
        AgentError::TooOld(
            "This version of Codex cannot work in the cloud. Update Codex to use this.".to_string(),
        )
    } else if opened && code == Some(1) && said.is_empty() {
        // Stopped by somebody, for example on the page of Codex.
        return Ok(TurnStatus::Stopped);
    } else if opened {
        let text = format!(
            "Mirk lost the connection to this cloud task. Your message may have arrived, so Mirk \
             does not send it again. Open chatgpt.com/codex to see how it went. {said}"
        );
        AgentError::MaybeSent(text.trim_end().to_string())
    } else if said.is_empty() {
        AgentError::Failed("Codex could not start the cloud chat.".to_string())
    } else {
        AgentError::Failed(format!("Codex could not start the cloud chat: {said}"))
    })
}

#[cfg(test)]
mod tests {
    use super::super::fake_agent::FakeAgent;
    use super::super::{Access, Decision};
    use super::*;
    use serde_json::json;

    const CHAT: &str = "0199a213-81c0-7800-8aa1-bbab2a035a53";

    fn request(fake: &FakeAgent, session_id: Option<&str>) -> TurnRequest {
        TurnRequest {
            program: Some(fake.program()),
            cwd: fake.dir().to_path_buf(),
            prompt: "Fix the test\nand \"quote\" it".into(),
            model: Some("gpt-6.3-astra".into()),
            effort: Some("high".into()),
            access: Access::FullAuto,
            session_id: session_id.map(str::to_string),
            fork: false,
            client_id: "task-1".into(),
            images: Vec::new(),
            context_window: None,
        }
    }

    async fn run(req: TurnRequest) -> (Vec<AgentEvent>, Result<TurnOutcome, AgentError>) {
        let (_handle, mut receiver, task) = start_turn(req).await.unwrap();
        let mut events = Vec::new();
        while let Some(event) = receiver.recv().await {
            events.push(event);
        }
        (events, task.await.unwrap())
    }

    fn started() -> Value {
        json!({"send": {"type": "thread.started", "thread_id": CHAT}})
    }

    fn session() -> AgentEvent {
        AgentEvent::Session {
            id: CHAT.into(),
            forked: false,
        }
    }

    #[tokio::test]
    async fn a_new_cloud_chat_reports_every_piece() {
        let item = |state: &str, item: Value| json!({"send": {"type": state, "item": item}});
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            started(),
            json!({"send": {"type": "turn.started"}}),
            item(
                "item.completed",
                json!({"id": "0", "type": "error", "message": "Slow", "severity": "warning"}),
            ),
            item(
                "item.completed",
                json!({"id": "1", "type": "agent_message", "text": "I look."}),
            ),
            item(
                "item.started",
                json!({"id": "2", "type": "command_execution", "command": "/bin/bash -lc 'npm test'"}),
            ),
            item(
                "item.completed",
                json!({"id": "2", "type": "command_execution", "command": "/bin/bash -lc 'npm test'"}),
            ),
            item(
                "item.completed",
                json!({"id": "3", "type": "agent_message", "text": "Done."}),
            ),
            json!({"send": {"type": "turn.completed", "usage": {"input_tokens": 9, "cached_input_tokens": 4, "output_tokens": 2}}}),
            json!({"exit": 0}),
        ]);
        let (events, outcome) = run(request(&fake, None)).await;
        let text = |t: &str| AgentEvent::Text(t.into());
        let activity = |t: &str| AgentEvent::Activity(t.into());
        assert_eq!(
            events,
            [
                session(),
                activity("Slow"),
                text("I look."),
                activity("Running: npm test"),
                text("I look.\n\nDone."),
            ]
        );
        let outcome = outcome.unwrap();
        assert_eq!(outcome.reply, "I look.\n\nDone.");
        assert_eq!(outcome.session_id.as_deref(), Some(CHAT));
        assert_eq!(outcome.status, TurnStatus::Completed);
        assert_eq!(outcome.usage.unwrap().prompt_tokens, 9);

        let start = &fake.starts()[0];
        let model = ["--model", "gpt-6.3-astra", "--", "-"];
        let args = ["exec", "--cloud", "--json", "--skip-git-repo-check"];
        assert_eq!(start.args, [args, model].concat());
        assert_eq!(start.api_keys, Vec::<String>::new());
        assert_eq!(fake.texts(), ["Fix the test\nand \"quote\" it"]);
    }

    #[tokio::test]
    async fn the_next_message_names_the_chat_and_no_model() {
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            started(),
            json!({"send": {"type": "turn.failed", "error": {"message": "No credits left"}}}),
            json!({"exit": 1}),
        ]);
        let mut req = request(&fake, Some(CHAT));
        req.images = vec!["a picture.png".into()];
        let (events, outcome) = run(req).await;
        assert_eq!(events, [session()]);
        let failed = AgentError::Failed("No credits left".into());
        assert_eq!(outcome.unwrap_err(), failed);
        assert_eq!(
            fake.starts()[0].args,
            [
                "exec",
                "resume",
                "--cloud",
                "--json",
                "--skip-git-repo-check",
                "--image",
                "a picture.png",
                "--",
                CHAT,
                "-",
            ]
        );
    }

    #[tokio::test]
    async fn wrong_ids_and_models_never_reach_the_command_line() {
        let fake = FakeAgent::new(&[]);
        let mut copy = request(&fake, Some(CHAT));
        copy.fork = true;
        let mut model = request(&fake, None);
        model.model = Some("--remote=ws://example.com".into());
        for req in [request(&fake, Some("--last")), copy, model] {
            assert!(matches!(start_turn(req).await, Err(AgentError::Failed(_))));
        }
        assert!(fake.starts().is_empty());
    }

    #[tokio::test]
    async fn stop_says_that_the_task_may_go_on() {
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            started(),
            json!({"wait_ms": 120_000}),
        ]);
        let (handle, mut receiver, task) = start_turn(request(&fake, None)).await.unwrap();
        assert_eq!(receiver.recv().await, Some(session()));
        let undecided = handle.decide("none", Decision::Allow).await;
        assert!(undecided.is_err());
        handle.stop().await;
        let note = AgentEvent::Activity(STOPPED_NOTE.into());
        assert_eq!(receiver.recv().await, Some(note));
        let outcome = task.await.unwrap().unwrap();
        assert_eq!(outcome.status, TurnStatus::Stopped);
        assert_eq!(outcome.session_id.as_deref(), Some(CHAT));
    }

    #[tokio::test]
    async fn an_early_end_is_told_apart() {
        let end = |opened: bool, said: &str, code: i32| {
            let mut steps = vec![json!({"read_text": true})];
            steps.extend(opened.then(started));
            steps.push(json!({"stderr": format!("WARNING: some alias\n{said}")}));
            steps.push(json!({"exit": code}));
            async move {
                let fake = FakeAgent::new(&steps);
                run(request(&fake, Some(CHAT))).await.1
            }
        };
        let sign_in = "Error: Sign in with ChatGPT and reopen Codex to use Cloud.\n";
        let error = end(false, sign_in, 1).await.unwrap_err();
        assert!(matches!(error, AgentError::NotSignedIn(_)), "{error:?}");
        let error = end(false, "error: unexpected argument '--cloud' found\n", 2).await;
        assert!(matches!(error, Err(AgentError::TooOld(_))), "{error:?}");
        let busy = "Error: remote thread already has an active turn\n";
        let error = end(false, busy, 1).await;
        assert!(matches!(error, Err(AgentError::Busy(_))), "{error:?}");
        let rules = "Error: Cloud cannot enforce managed execution requirements\n";
        let error = end(false, rules, 1).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::Failed(why) if why.ends_with("managed execution requirements")),
            "{error:?}"
        );
        let waits = format!(
            "Error: Cloud thread {CHAT} is waiting for approval or user input. Open it in an \
             interactive client to continue.\n"
        );
        let error = end(true, &waits, 1).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::MaybeSent(why) if why.contains("chatgpt.com/codex")),
            "{error:?}"
        );
        let unsure = format!("Error: Check Cloud thread {CHAT} before retrying submission\n");
        let error = end(true, &unsure, 1).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::MaybeSent(why) if why.contains(CHAT)),
            "{error:?}"
        );
    }

    #[test]
    fn a_quiet_end_after_the_start_is_a_stop_from_elsewhere() {
        let status = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args([if cfg!(windows) { "/C" } else { "-c" }, "exit 1"])
            .status()
            .unwrap();
        assert_eq!(ended_early("", Some(status), true), Ok(TurnStatus::Stopped));
        assert!(matches!(
            ended_early("", Some(status), false),
            Err(AgentError::Failed(_))
        ));
        assert!(matches!(
            ended_early("", None, true),
            Err(AgentError::MaybeSent(_))
        ));
    }
}
