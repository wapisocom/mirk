//! What goes on in a session that runs outside of Mirk, from its transcript: whether the agent works,
//! what it does right now, and the task list it keeps.
//!
//! A transcript only grows, and it can be hundreds of megabytes long. So each part is read once, and
//! of the old part only the lines that change the task list are looked at.

use super::claude::words;
use super::{plan_of, AgentKind};
use crate::gentle_reading;
use crate::session_importer::{is_claude_plumbing, redact_sensitive_text};
use chrono::{DateTime, Utc};
use mirk_core::{AgentPlan, PlanNews};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// What the agent does now stands in the last part of the transcript.
const RECENT: u64 = 512 << 10;
/// A longer line is what a tool printed. Parsing it takes a while and tells nothing.
const LONG_LINE: u64 = 2 << 20;
/// No line that matters here is longer.
const LONGEST_LINE: u64 = 64 << 20;
/// Longest text for what the agent does.
const MAX_LINE: usize = 140;

/// Every line that changes a task list has one of these words.
const PLAN_WORDS: [&[u8]; 6] = [
    b"TodoWrite",
    b"TaskCreate",
    b"TaskUpdate",
    b"update_plan",
    b"ccd_turn__wrap_up",
    b"Task #",
];

/// What the agent does in its session right now.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Work {
    pub is_working: bool,
    /// One short line, e.g. "Running: npm test".
    pub doing: Option<String>,
}

impl Work {
    fn on(doing: Option<String>) -> Self {
        Self {
            is_working: true,
            doing: doing.map(|line| redact_sensitive_text(&line)),
        }
    }
}

#[derive(Debug)]
pub struct SessionWatch {
    kind: AgentKind,
    session: String,
    /// The end of the last whole line that was read.
    read_to: u64,
    pub plan: AgentPlan,
    pub work: Work,
    /// When the newest line was written, as the tool says.
    pub written: Option<DateTime<Utc>>,
    /// Claude's new tasks by their call: the answer to it tells the number of the task.
    new_tasks: HashMap<String, String>,
}

impl SessionWatch {
    pub fn new(kind: AgentKind, session: &str) -> Self {
        Self {
            kind,
            session: session.to_string(),
            read_to: 0,
            plan: AgentPlan::default(),
            work: Work::default(),
            written: None,
            new_tasks: HashMap::new(),
        }
    }

    /// Whether this can tell anything about the sessions of the tool.
    pub fn knows(kind: AgentKind) -> bool {
        kind != AgentKind::Antigravity
    }

    /// Reads what was added since the last time. A part that is broken off is read the next time.
    pub fn read_on(&mut self, path: &Path) -> io::Result<()> {
        let file = gentle_reading::open(path)?;
        let len = file.len()?;
        if len < self.read_to {
            // It was written anew.
            *self = Self::new(self.kind, &self.session);
        }
        let mut file = BufReader::with_capacity(1 << 20, file);
        file.seek(SeekFrom::Start(self.read_to))?;
        let recent = len.saturating_sub(RECENT);
        let words = PLAN_WORDS.map(memchr::memmem::Finder::new);
        let mut line = Vec::new();
        loop {
            line.clear();
            let length = file
                .by_ref()
                .take(LONGEST_LINE)
                .read_until(b'\n', &mut line)? as u64;
            // The last line may still be written.
            if length == 0 || (line.last() != Some(&b'\n') && length < LONGEST_LINE) {
                return Ok(());
            }
            self.read_to += length;
            let is_recent = self.read_to > recent && length < LONG_LINE;
            if is_recent || words.iter().any(|word| word.find(&line).is_some()) {
                if let Ok(row) = serde_json::from_slice(&line) {
                    self.row(&row);
                }
            }
        }
    }

    fn row(&mut self, row: &Value) {
        let time = row["timestamp"].as_str().and_then(|time| time.parse().ok());
        self.written = self.written.max(time);
        match self.kind {
            AgentKind::Claude => self.claude_row(row),
            AgentKind::Codex => self.codex_row(row),
            AgentKind::Antigravity => {}
        }
    }

    fn note(&mut self, news: Option<PlanNews>) {
        if let Some(news) = news {
            self.plan.apply(&self.session, news);
        }
    }

    fn claude_row(&mut self, row: &Value) {
        // Helpers have lists of their own.
        if ["isSidechain", "isMeta", "isCompactSummary"]
            .iter()
            .any(|flag| row[*flag] == true)
        {
            return;
        }
        let message = &row["message"];
        let parts = || message["content"].as_array().into_iter().flatten();
        match row["type"].as_str() {
            Some("user") => {
                for result in parts().filter(|part| part["type"] == "tool_result") {
                    let id = result["tool_use_id"].as_str().unwrap_or_default();
                    if let Some(title) = self.new_tasks.remove(id) {
                        self.note(words::created_task(result, title));
                    }
                }
                let text = message["content"].as_str();
                let text = text.or_else(|| parts().find_map(|part| part["text"].as_str()));
                let text = text.unwrap_or_default();
                if text.starts_with("[Request interrupted") {
                    self.work = Work::default();
                } else if !is_claude_plumbing(text) {
                    self.work = Work::on(None);
                }
            }
            Some("assistant") => {
                let is_over = matches!(
                    message["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal")
                );
                if is_over {
                    self.work = Work::default();
                } else if !self.work.is_working {
                    self.work = Work::on(None);
                }
                for step in parts().filter(|part| part["type"] == "tool_use") {
                    let (tool, input) = (step["name"].as_str().unwrap_or_default(), &step["input"]);
                    self.note(words::plan_news(tool, input));
                    if let ("TaskCreate", Some(id), Some(title)) =
                        (tool, step["id"].as_str(), input["subject"].as_str())
                    {
                        self.new_tasks.insert(id.to_string(), title.to_string());
                    }
                    let cwd = Path::new(row["cwd"].as_str().unwrap_or_default());
                    if let Some(line) = words::activity(tool, input, cwd) {
                        self.work = Work::on(Some(line));
                    }
                }
            }
            _ => {}
        }
    }

    fn codex_row(&mut self, row: &Value) {
        let payload = &row["payload"];
        match (row["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("task_started" | "turn_started" | "user_message")) => {
                self.work = Work::on(None);
            }
            (
                Some("event_msg"),
                Some("task_complete" | "turn_complete" | "turn_aborted" | "error"),
            ) => self.work = Work::default(),
            (Some("response_item"), Some("function_call" | "custom_tool_call")) => {
                let tool = payload["name"].as_str().unwrap_or_default();
                let input = payload["arguments"].as_str().unwrap_or_default();
                let input: Value = serde_json::from_str(input).unwrap_or_default();
                if tool == "update_plan" {
                    self.note(Some(plan_of(&input["plan"], "step")));
                }
                self.work = Work::on(Some(codex_activity(tool, &input)));
            }
            _ => {}
        }
    }
}

fn codex_activity(tool: &str, input: &Value) -> String {
    let command =
        [&input["cmd"], &input["command"]]
            .into_iter()
            .find_map(|command| match command {
                Value::String(command) => Some(command.clone()),
                // `["bash", "-lc", "npm test"]`
                Value::Array(words) => words.last()?.as_str().map(str::to_string),
                _ => None,
            });
    match (tool, command) {
        ("update_plan", _) => "Updating the task list".into(),
        ("apply_patch", _) => "Editing files".into(),
        (_, Some(command)) => format!("Running: {}", words::one_line(&command, MAX_LINE)),
        _ => format!("Using: {}", words::one_line(tool, MAX_LINE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_core::StepStatus::{self, *};
    use serde_json::json;
    use std::io::Write;
    use std::path::PathBuf;

    struct Transcript(PathBuf);

    impl Transcript {
        fn new() -> Self {
            let name = format!("mirk-watch-{}.jsonl", uuid::Uuid::new_v4());
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, "").unwrap();
            Self(path)
        }

        fn write(&self, text: &str) {
            let mut file = std::fs::File::options().append(true).open(&self.0).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        fn add(&self, row: Value) {
            self.write(&format!("{row}\n"));
        }
    }

    impl Drop for Transcript {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn uses(tool: &str, input: Value) -> Value {
        json!({"type": "assistant", "cwd": "/w/demo", "message": {"stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "c1", "name": tool, "input": input}]}})
    }

    fn answers(text: &str) -> Value {
        json!({"type": "user", "message":
            {"content": [{"type": "tool_result", "tool_use_id": "c1", "content": text}]}})
    }

    fn steps(watch: &SessionWatch) -> Vec<(&str, StepStatus)> {
        let steps = watch.plan.steps.iter();
        steps.map(|s| (s.title.as_str(), s.status)).collect()
    }

    fn doing(watch: &SessionWatch) -> (bool, Option<&str>) {
        (watch.work.is_working, watch.work.doing.as_deref())
    }

    #[test]
    fn claude_is_followed_while_it_works() {
        let file = Transcript::new();
        let mut watch = SessionWatch::new(AgentKind::Claude, "s");
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (false, None));

        assert_eq!(watch.written, None);
        file.add(
            json!({"type": "user", "timestamp": "2026-05-07T10:00:01.5Z",
            "message": {"content": "Fix the tests"}}),
        );
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (true, None));
        let written = "2026-05-07T10:00:01.5Z".parse().ok();
        assert_eq!(watch.written, written);

        file.add(uses("Bash", json!({"command": "npm test"})));
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (true, Some("Running: npm test")));

        // The result is only half written.
        let answer = format!("{}\n", answers("ok"));
        let (first, rest) = answer.split_at(20);
        file.write(first);
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (true, Some("Running: npm test")));
        file.write(rest);
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (true, None));

        // A helper does not count, nor what the program notes for itself.
        let mut helper = uses("Bash", json!({"command": "helper"}));
        helper["isSidechain"] = json!(true);
        file.add(helper);
        file.add(
            json!({"type": "assistant", "message": {"stop_reason": "end_turn",
            "content": [{"type": "text", "text": "Done."}]}}),
        );
        file.add(json!({"type": "user",
            "message": {"content": "<local-command-stdout>x</local-command-stdout>"}}));
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (false, None));
        assert!(watch.plan.steps.is_empty());
    }

    #[test]
    fn the_list_of_the_claude_app_goes_on_step_by_step() {
        let file = Transcript::new();
        let mut watch = SessionWatch::new(AgentKind::Claude, "s");
        let tool = "mcp__ccd_turn__update_plan";
        let items = json!([{"content": "Look", "status": "in_progress"},
            {"content": "Fix", "status": "pending"}, {"content": "Test", "status": "pending"}]);
        file.add(uses(tool, json!({"intro": "x", "items": items})));
        // So much that the list is no longer in the last part.
        file.add(answers(&"x".repeat(RECENT as usize + 10)));
        watch.read_on(&file.0).unwrap();
        let expected = [("Look", InProgress), ("Fix", Pending), ("Test", Pending)];
        assert_eq!(steps(&watch), expected);

        file.add(uses(tool, json!({"advance": true})));
        watch.read_on(&file.0).unwrap();
        let expected = [("Look", Completed), ("Fix", InProgress), ("Test", Pending)];
        assert_eq!(steps(&watch), expected);

        file.add(uses(tool, json!({"done": [2], "start": 3})));
        watch.read_on(&file.0).unwrap();
        let expected = [
            ("Look", Completed),
            ("Fix", Completed),
            ("Test", InProgress),
        ];
        assert_eq!(steps(&watch), expected);
        assert_eq!(doing(&watch), (true, Some("Updating the task list")));

        file.add(uses("mcp__ccd_turn__wrap_up", json!({"recap": "x"})));
        watch.read_on(&file.0).unwrap();
        assert!(steps(&watch).iter().all(|step| step.1 == Completed));

        // Reading all of it at once ends the same way.
        let mut fresh = SessionWatch::new(AgentKind::Claude, "s");
        fresh.read_on(&file.0).unwrap();
        assert_eq!(fresh.plan, watch.plan);
    }

    #[test]
    fn new_tasks_get_their_number_with_the_answer() {
        let file = Transcript::new();
        let mut watch = SessionWatch::new(AgentKind::Claude, "s");
        file.add(uses("TaskCreate", json!({"subject": "Write it"})));
        watch.read_on(&file.0).unwrap();
        assert!(steps(&watch).is_empty());
        file.add(answers("Task #7 created successfully: Write it"));
        file.add(uses(
            "TaskUpdate",
            json!({"taskId": "7", "status": "in_progress"}),
        ));
        watch.read_on(&file.0).unwrap();
        assert_eq!(steps(&watch), [("Write it", InProgress)]);

        // The transcript is written anew, shorter than before.
        std::fs::write(&file.0, "{}\n").unwrap();
        watch.read_on(&file.0).unwrap();
        assert!(steps(&watch).is_empty());
    }

    #[test]
    fn codex_is_followed_as_well() {
        let file = Transcript::new();
        let mut watch = SessionWatch::new(AgentKind::Codex, "s");
        let event = |kind| json!({"type": "event_msg", "payload": {"type": kind}});
        let call = |name, input: Value| {
            json!({"type": "response_item", "payload":
                {"type": "function_call", "name": name, "arguments": input.to_string()}})
        };
        file.add(event("task_started"));
        file.add(call(
            "update_plan",
            json!({"plan": [{"step": "Look", "status": "completed"},
                {"step": "Fix", "status": "in_progress"}]}),
        ));
        file.add(call("shell", json!({"command": ["bash", "-lc", "ls"]})));
        watch.read_on(&file.0).unwrap();
        assert_eq!(steps(&watch), [("Look", Completed), ("Fix", InProgress)]);
        assert_eq!(doing(&watch), (true, Some("Running: ls")));
        file.add(event("task_complete"));
        watch.read_on(&file.0).unwrap();
        assert_eq!(doing(&watch), (false, None));
    }
}
