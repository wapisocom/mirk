//! What Mirk shows of Claude's work: the answer, one line per step, and why a turn failed.

use super::super::{AgentError, AgentEvent, LiveText};
use crate::provider_setup::strip_ansi;
use crate::session_importer::redact_sensitive_text;
use mirk_core::{PlanNews, PlanStep, StepStatus};
use serde_json::Value;
use std::path::Path;

/// Longest line for one step.
const MAX_LINE: usize = 140;
/// Longest part of an error text that Claude Code wrote.
const MAX_ERROR: usize = 400;

/// Text from the tool for showing: no colour codes, no secrets, and nothing that is invisible or
/// turns the reading direction around, because it could hide what a command really does.
pub(super) fn plain(text: &str) -> String {
    let visible: String = strip_ansi(text)
        .replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            // Not U+200C and U+200D: Persian words and many emoji need them.
            '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect();
    redact_sensitive_text(&visible)
}

/// Cuts a long text and says how much is missing.
pub(super) fn cut(text: &str, max: usize) -> String {
    let more = text.chars().count().saturating_sub(max);
    if more == 0 {
        return text.to_string();
    }
    let start: String = text.chars().take(max).collect();
    format!("{start}\n… ({more} more characters)")
}

/// The first line of `text`, not longer than `max`.
pub(in crate::agents) fn one_line(text: &str, max: usize) -> String {
    let text = plain(text);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = lines.next().unwrap_or_default();
    let mut short: String = line.chars().take(max).collect();
    if lines.next().is_some() || line.chars().count() > max {
        short.push('…');
    }
    short
}

/// `path` as the person knows it: inside the project without the project's own path.
pub(super) fn short_path(path: &str, cwd: &Path) -> String {
    let inside = Path::new(path).strip_prefix(cwd).ok();
    inside
        .filter(|rest| !rest.as_os_str().is_empty())
        .map_or_else(|| path.to_string(), |rest| rest.display().to_string())
}

/// `mcp__github__create_issue` is the tool `create_issue` of the server `github`.
pub(super) fn mcp_tool(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?.split_once("__")
}

/// The exit code and the output of a command. Claude Code begins the result of a command that failed
/// with `Exit code 1`; any other error means that the command did not run or was cut off.
pub(super) fn command_result(result: &Value) -> (Option<i32>, String) {
    let text = match &result["content"] {
        Value::String(text) => text.clone(),
        parts => {
            let parts = parts.as_array().into_iter().flatten();
            let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
            texts.join("\n")
        }
    };
    let code = if result["is_error"] == true {
        let first = text.lines().next().unwrap_or_default();
        let number = first.trim().strip_prefix("Exit code ");
        number.and_then(|number| number.trim().parse().ok())
    } else if text.starts_with("Command running in background") {
        None
    } else {
        Some(0)
    };
    (code, text)
}

/// What a step says about Claude's own task list. A new task gets its id with the result.
pub(in crate::agents) fn plan_news(tool: &str, input: &Value) -> Option<PlanNews> {
    let status = |of: &Value| StepStatus::from_tool(of["status"].as_str().unwrap_or_default());
    match tool {
        "TodoWrite" => {
            let todos = input["todos"].as_array()?.iter();
            let step = |todo: &Value| {
                Some(PlanStep {
                    id: None,
                    title: todo["content"].as_str()?.to_string(),
                    status: status(todo)?,
                })
            };
            Some(PlanNews::All(todos.filter_map(step).collect()))
        }
        "TaskUpdate" => Some(PlanNews::Changed {
            id: input["taskId"].as_str()?.to_string(),
            title: input["subject"].as_str().map(str::to_string),
            status: input["status"].is_string().then(|| status(input)),
        }),
        // The list of the Claude app, which it keeps under the chat.
        "mcp__ccd_turn__update_plan" => {
            let place = |at: &Value| usize::try_from(at.as_u64()?).ok();
            if input["items"].is_array() {
                Some(super::super::plan_of(&input["items"], "content"))
            } else if input["advance"] == true {
                Some(PlanNews::Next)
            } else {
                let done = input["done"].as_array().into_iter().flatten();
                Some(PlanNews::Marked {
                    done: done.filter_map(place).collect(),
                    start: place(&input["start"]),
                })
            }
        }
        "mcp__ccd_turn__wrap_up" => Some(PlanNews::Over),
        _ => None,
    }
}

/// `Task #3 created successfully: ...`
pub(in crate::agents) fn created_task(result: &Value, title: String) -> Option<PlanNews> {
    let (_, text) = command_result(result);
    let after = text.split_once("Task #")?.1;
    let id: String = after.chars().take_while(char::is_ascii_digit).collect();
    let failed = result["is_error"] == true || id.is_empty();
    (!failed).then_some(PlanNews::Added(PlanStep {
        id: Some(id),
        title,
        status: StepStatus::Pending,
    }))
}

/// One short line for a step, e.g. "Running: npm test".
pub(in crate::agents) fn activity(tool: &str, input: &Value, cwd: &Path) -> Option<String> {
    let text = |field: &str| input[field].as_str().unwrap_or_default();
    let path = |field: &str| short_path(text(field), cwd);
    let (doing, what) = match tool {
        "Bash" | "PowerShell" => ("Running", text("command").to_string()),
        "Read" => ("Reading", path("file_path")),
        "Edit" | "MultiEdit" => ("Editing", path("file_path")),
        "NotebookEdit" => ("Editing", path("notebook_path")),
        "Write" => ("Writing", path("file_path")),
        "Glob" | "Grep" => ("Searching", text("pattern").to_string()),
        "WebFetch" => ("Reading", text("url").to_string()),
        "WebSearch" => ("Searching the web", text("query").to_string()),
        "Task" | "Agent" => ("Working on", text("description").to_string()),
        "Skill" => ("Using the skill", text("skill").to_string()),
        // These two become a card.
        "AskUserQuestion" | "ExitPlanMode" => return None,
        // Looking for its own tools is of no interest.
        "ToolSearch" => return None,
        "TodoWrite"
        | "TaskCreate"
        | "TaskUpdate"
        | "mcp__ccd_turn__update_plan"
        | "mcp__ccd_turn__wrap_up" => return Some("Updating the task list".into()),
        _ => {
            let name = mcp_tool(tool).map_or(tool.to_string(), |(server, tool)| {
                format!("{tool} ({server})")
            });
            ("Using", name)
        }
    };
    let what = one_line(&what, MAX_LINE);
    Some(if what.is_empty() {
        doing.to_string()
    } else {
        format!("{doing}: {what}")
    })
}

/// The answer of one turn. Claude writes it in several pieces with work in between; all of them
/// belong to it.
#[derive(Default)]
pub(super) struct Answer {
    /// Complete pieces with the id of their message.
    done: Vec<(String, String)>,
    pub(super) live: LiveText,
    /// The next piece begins a new paragraph.
    new_piece: bool,
}

impl Answer {
    /// An event of the streaming Messages API.
    pub(super) fn stream(&mut self, event: &Value) -> Option<AgentEvent> {
        match event["type"].as_str()? {
            // Also after a broken connection: what came of the failed try is sent again.
            "message_start" => {
                let text = self.complete();
                self.live.set(text)
            }
            "content_block_start" => {
                self.new_piece = true;
                None
            }
            "content_block_delta" if event["delta"]["type"] == "text_delta" => {
                let piece = event["delta"]["text"].as_str()?;
                if std::mem::take(&mut self.new_piece) && !self.live.text().is_empty() {
                    self.live.push(&format!("\n\n{piece}"))
                } else {
                    self.live.push(piece)
                }
            }
            _ => None,
        }
    }

    /// A complete message, which follows what was streamed of it.
    pub(super) fn message(&mut self, message: &Value) -> Option<AgentEvent> {
        // A refused or broken answer is taken back when another one replaces it.
        if let Some(replaced) = message["supersedes"].as_array() {
            self.done
                .retain(|(id, _)| !replaced.iter().any(|old| old == id.as_str()));
        }
        let id = message["uuid"].as_str().unwrap_or_default();
        for text in blocks(message, "text").filter_map(|block| block["text"].as_str()) {
            if !text.trim().is_empty() {
                self.done.push((id.to_string(), text.to_string()));
            }
        }
        let text = self.complete();
        // A message without text comes while the next one may already be streaming.
        let shorter = text.len() < self.live.text().len();
        if shorter && message["supersedes"].is_null() {
            return None;
        }
        self.live.set(text)
    }

    /// Claude has answered, but it goes on: another message waits for it.
    pub(super) fn goes_on(&mut self, result: &str) -> Option<AgentEvent> {
        let result = result.trim();
        if self.live.text().contains(result) {
            return None;
        }
        self.done.push((String::new(), result.to_string()));
        let text = self.complete();
        self.live.set(text)
    }

    /// The whole answer once the turn is over. `result` is what Claude itself calls the answer.
    pub(super) fn finish(&mut self, result: &str) -> String {
        let (written, result) = (self.live.text().trim(), result.trim());
        if written.is_empty() {
            result.to_string()
        } else if written.contains(result) {
            written.to_string()
        } else {
            format!("{written}\n\n{result}")
        }
    }

    fn complete(&self) -> String {
        let pieces: Vec<&str> = self.done.iter().map(|(_, text)| text.as_str()).collect();
        pieces.join("\n\n")
    }
}

/// The content blocks of one kind in an `assistant` message.
pub(super) fn blocks<'a>(message: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    let content = message["message"]["content"].as_array();
    content
        .into_iter()
        .flatten()
        .filter(move |block| block["type"] == kind)
}

pub(super) fn not_signed_in() -> AgentError {
    AgentError::NotSignedIn(
        "You are not signed in to Claude Code. Sign in, then send your message again.".to_string(),
    )
}

/// `source` is Claude Code's name for the place of the key.
pub(super) fn uses_api_key(source: &str) -> AgentError {
    let source = one_line(source, 60);
    AgentError::NotSignedIn(format!(
        "Claude Code is set up with an API key ({source}), which Mirk does not use. Remove the key \
         from Claude Code's settings if there is one, and sign in with your Claude account."
    ))
}

/// Why a turn failed. `kind` is the `error` field of Claude's last message.
pub(super) fn failure(kind: &str, detail: &str) -> AgentError {
    let detail: String = plain(detail).trim().chars().take(MAX_ERROR).collect();
    AgentError::Failed(match kind {
        "authentication_failed" => return not_signed_in(),
        "oauth_org_not_allowed" | "account_on_hold" | "verification_required" => {
            return AgentError::NotSignedIn(format!(
                "Your Claude account cannot be used here: {detail}"
            ))
        }
        "overloaded" => "Claude is very busy right now. Try again in a few minutes.".to_string(),
        "model_not_found" => {
            "This model is not available with your Claude account. Choose another model."
                .to_string()
        }
        // The usage view reads the time from this text, so it stays as Claude wrote it.
        _ if is_old_limit_text(&detail) => detail,
        _ if detail.is_empty() => "Claude Code could not finish the answer. Try again.".to_string(),
        _ => format!("Claude Code returned an error: {detail}"),
    })
}

/// Old versions report a used-up limit as a normal answer.
pub(super) fn is_old_limit_text(reply: &str) -> bool {
    reply
        .trim()
        .strip_prefix("Claude AI usage limit reached|")
        .is_some_and(|time| time.parse::<u64>().is_ok())
}

/// Why the program did not start. `reason` is the `startup_failure_reason` of its result.
pub(super) fn start_failure(reason: &str, detail: &str) -> AgentError {
    let text = detail.to_lowercase();
    if reason == "resume_target_not_found" || text.contains("no conversation found with session id")
    {
        return AgentError::SessionGone(
            "Claude Code no longer has this chat on this computer.".to_string(),
        );
    }
    if reason == "session_held_by_background" {
        return busy();
    }
    if text.contains("unknown option") || text.contains("unsupported control request") {
        return AgentError::TooOld(
            "This version of Claude Code is too old for live chats. Update Claude Code."
                .to_string(),
        );
    }
    failure("", detail)
}

pub(super) fn busy() -> AgentError {
    AgentError::Busy("This chat is open in another Claude Code window.".to_string())
}

/// Whether this file is one of Claude's own: a plan or a memory. Its worktrees are below `.claude`
/// too, but hold the project.
pub(super) fn is_own_note(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let mut rest = path.as_str();
    while let Some((_, below)) = rest.split_once("/.claude/") {
        let Some(tree) = below.strip_prefix("worktrees/") else {
            return true;
        };
        // From the slash behind the name of the worktree.
        rest = tree.find('/').map_or("", |at| &tree[at..]);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_a_worktree_are_no_notes() {
        for note in [
            "/home/me/.claude/plans/a.md",
            "C:\\Users\\me\\.claude\\projects\\shop\\memory\\a.md",
            "/work/shop/.claude/worktrees/fix/.claude/settings.json",
        ] {
            assert!(is_own_note(note), "{note}");
        }
        for code in [
            "/work/shop/cart.js",
            "C:\\work\\shop\\.claude\\worktrees\\fix\\src\\cart.js",
            "src/cart.js",
            "",
        ] {
            assert!(!is_own_note(code), "{code}");
        }
    }
    use serde_json::json;

    #[test]
    fn a_command_tells_how_it_ended() {
        let result = |is_error: bool, content: Value| {
            command_result(&json!({"is_error": is_error, "content": content})).0
        };
        assert_eq!(result(false, json!("4 passed")), Some(0));
        let failed = json!([{"type": "text", "text": "Exit code 101\n1 failed"}]);
        assert_eq!(result(true, failed), Some(101));
        // Not allowed, timed out or still running: nobody knows.
        assert_eq!(result(true, json!("The user doesn't want to run it")), None);
        let running = json!("Command running in background with ID: x");
        assert_eq!(result(false, running), None);
    }

    #[test]
    fn claude_changes_its_task_list() {
        let todos = json!({"todos": [{"content": "Read", "status": "completed"},
            {"content": "Fix", "status": "pending", "activeForm": "Fixing"}]});
        let Some(PlanNews::All(steps)) = plan_news("TodoWrite", &todos) else {
            panic!("a whole list")
        };
        assert_eq!((steps.len(), steps[0].status), (2, StepStatus::Completed));

        let gone = plan_news("TaskUpdate", &json!({"taskId": "3", "status": "deleted"}));
        let (id, title) = ("3".to_string(), None);
        let status = Some(None);
        assert_eq!(gone, Some(PlanNews::Changed { id, title, status }));
        let owner = plan_news("TaskUpdate", &json!({"taskId": "3", "owner": "me"}));
        assert!(matches!(
            owner,
            Some(PlanNews::Changed { status: None, .. })
        ));
        assert_eq!(plan_news("Bash", &json!({"command": "ls"})), None);

        let made = |text: &str| created_task(&json!({"content": text}), "Fix".into());
        let Some(PlanNews::Added(step)) = made("Task #12 created successfully: Fix") else {
            panic!("a new step")
        };
        assert_eq!(step.id.as_deref(), Some("12"));
        assert_eq!(made("No"), None);
    }
}
