//! What `agy acp` asks during a turn, permissions and questions, and what it says about its tools.

use super::super::rpc::Rpc;
use super::super::{
    AgentError, ApprovalRequest, Decision, EndedCommand, Question, StepNews, StepWhat,
};
use crate::session_importer::redact_sensitive_text;
use mirk_core::steps::{StepKind, StepState};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) const PERMISSION: &str = "session/request_permission";
pub(super) const QUESTION: &str = "elicitation/create";

const MAX_DETAIL: usize = 6_000;

/// Text of the tool for the person: without secrets and without characters that could make it look
/// like something else, and not longer than `max` characters.
pub(super) fn clean(text: &str, max: usize) -> String {
    let text: String = text
        .chars()
        .filter(|&c| {
            let hidden = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
            !hidden && (!c.is_control() || matches!(c, '\n' | '\t'))
        })
        .collect();
    let text = redact_sensitive_text(text.trim());
    if text.chars().count() <= max {
        return text;
    }
    let mut short: String = text.chars().take(max).collect();
    short.push('…');
    short
}

pub(super) fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clean(&line, max)
}

/// The answer when nobody can be asked.
pub(super) fn turn_away(rpc: &Rpc, id: Value, method: &str) {
    match method {
        PERMISSION => rpc.respond(id, json!({"outcome": {"outcome": "cancelled"}})),
        QUESTION => rpc.respond(id, json!({"action": "cancel"})),
        _ => rpc.refuse(id, method),
    }
}

/// What is known about one use of a tool. Updates name only what changed.
#[derive(Debug, Default, Clone)]
pub(super) struct ToolCall {
    title: String,
    kind: String,
    command: Option<String>,
    paths: Vec<String>,
    changes: Vec<String>,
    /// `content` and `rawOutput` as they were last told. The update that ends the call may have none.
    result: Value,
    /// What was last told about it as a step.
    told: Option<StepWhat>,
}

/// A call that failed can have told 0 in an earlier update, while it still ran.
fn code_at_end(code: Option<i32>, update: &Value) -> Option<i32> {
    code.filter(|code| *code != 0 || update["status"] == "completed")
}

/// The exit code and the output of a call that is over. The protocol has no place for an exit code,
/// so it is only known when agy adds it to its own output.
fn result_of(result: &Value) -> (Option<i32>, String) {
    let raw = &result["rawOutput"];
    let code = ["exitCode", "exit_code", "ExitCode"]
        .iter()
        .find_map(|name| raw[*name].as_i64())
        .and_then(|code| i32::try_from(code).ok());
    let parts = result["content"].as_array().into_iter().flatten();
    let texts: Vec<&str> = parts
        .filter_map(|part| part["content"]["text"].as_str())
        .collect();
    (code, texts.join("\n"))
}

impl ToolCall {
    /// How the step of a call that is over ended.
    pub(super) fn step_end(&self, id: &str, update: &Value, is_refused: bool) -> StepNews {
        let (code, output) = result_of(&self.result);
        let state = match (update["status"].as_str(), code) {
            (Some("failed"), _) if is_refused => {
                return StepNews::ends(id, StepState::Refused, None, "")
            }
            (Some("completed"), None | Some(0)) => StepState::Done,
            _ => StepState::Failed,
        };
        let code = code_at_end(code, update);
        StepNews::ends(id, state, code, &output)
    }

    pub(super) fn update(&mut self, call: &Value) {
        let text = |value: &Value| {
            let text = value.as_str().map(str::trim).unwrap_or_default();
            (!text.is_empty()).then(|| text.to_string())
        };
        if let Some(title) = text(&call["title"]) {
            self.title = title;
        }
        if let Some(kind) = text(&call["kind"]) {
            self.kind = kind;
        }
        let input = &call["rawInput"];
        let command = ["command", "CommandLine", "commandLine", "cmd"]
            .iter()
            .find_map(|name| text(&input[*name]));
        if command.is_some() {
            self.command = command;
        }
        if let Some(places) = call["locations"].as_array().filter(|l| !l.is_empty()) {
            self.paths = places.iter().filter_map(|l| text(&l["path"])).collect();
        }
        if let Some(content) = call["content"].as_array().filter(|c| !c.is_empty()) {
            self.changes = content
                .iter()
                .filter(|part| part["type"] == "diff")
                .map(describe_change)
                .collect();
            self.result["content"] = call["content"].clone();
        }
        if !call["rawOutput"].is_null() {
            self.result["rawOutput"] = call["rawOutput"].clone();
        }
    }

    pub(super) fn changes_files(&self) -> bool {
        matches!(self.kind.as_str(), "edit" | "delete" | "move")
    }

    /// What the step is, when that is news. Every piece of an output comes as an update too.
    pub(super) fn begins(&mut self, id: &str, project: &Path) -> Option<StepNews> {
        let what = self.step(project)?;
        if self.told.as_ref() == Some(&what) {
            return None;
        }
        self.told = Some(what.clone());
        Some(StepNews::begins(id, None, what))
    }

    fn step(&self, project: &Path) -> Option<StepWhat> {
        let on_file = |kind| match self.paths.first() {
            Some(path) => StepWhat::on_file(kind, path, project),
            None => StepWhat::new(kind, &self.title),
        };
        let what = match self.kind.as_str() {
            "execute" => {
                let command = self.command.as_ref().unwrap_or(&self.title);
                StepWhat::new(StepKind::Command, command)
            }
            "edit" | "move" => on_file(StepKind::Edit),
            "delete" => on_file(StepKind::Delete),
            "read" => on_file(StepKind::Read),
            "search" => StepWhat::new(StepKind::Search, &self.title),
            "fetch" => StepWhat::new(StepKind::Web, &self.title),
            "think" | "switch_mode" => return None,
            _ => StepWhat::new(StepKind::Tool, &self.title),
        };
        (!what.title.is_empty()).then_some(what)
    }

    /// The command of a call that is over; "completed" alone does not mean success.
    pub(super) fn ended_command(&self, update: &Value) -> Option<EndedCommand> {
        let command = self.command.as_ref().filter(|_| self.kind == "execute")?;
        let (code, output) = result_of(&self.result);
        let code = code_at_end(code, update);
        Some(EndedCommand::new(command, code, &output))
    }

    /// One short line, e.g. "Running: npm test".
    pub(super) fn activity(&self) -> Option<String> {
        let path = self.paths.first();
        let known = match self.kind.as_str() {
            "execute" => self.command.as_ref().map(|command| ("Running", command)),
            "edit" => path.map(|path| ("Editing", path)),
            "delete" => path.map(|path| ("Deleting", path)),
            "read" => path.map(|path| ("Reading", path)),
            _ => None,
        };
        let line = match known {
            Some((what, of)) => format!("{what}: {of}"),
            None => self.title.clone(),
        };
        let line = one_line(&line, 200);
        (!line.is_empty()).then_some(line)
    }

    fn question(&self) -> &'static str {
        match self.kind.as_str() {
            "execute" => "Run this command?",
            "edit" => "Change this file?",
            "delete" => "Delete this?",
            "move" => "Move this?",
            "read" | "search" => "Read this?",
            "fetch" => "Get this from the internet?",
            _ => "Allow this?",
        }
    }

    fn detail(&self) -> String {
        let mut parts = Vec::new();
        match &self.command {
            Some(command) => parts.push(command.clone()),
            None => parts.push(self.title.clone()),
        }
        parts.extend(self.paths.iter().cloned());
        parts.extend(self.changes.iter().cloned());
        parts.retain(|part| !part.is_empty());
        clean(&parts.join("\n"), MAX_DETAIL)
    }
}

/// The lines that differ, each with its sign. Only the common start and end are left out.
fn describe_change(diff: &Value) -> String {
    let old: Vec<&str> = diff["oldText"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .collect();
    let new: Vec<&str> = diff["newText"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .collect();
    let same = |a: &mut dyn Iterator<Item = (&&str, &&str)>| a.take_while(|(a, b)| a == b).count();
    let start = same(&mut old.iter().zip(&new));
    let rest = old.len().min(new.len()) - start;
    let end = same(&mut old.iter().rev().zip(new.iter().rev())).min(rest);
    let mut lines = vec![diff["path"].as_str().unwrap_or_default().to_string()];
    let removed = old[start..old.len() - end].iter();
    let added = new[start..new.len() - end].iter();
    lines.extend(removed.map(|line| format!("- {line}")));
    lines.extend(added.map(|line| format!("+ {line}")));
    lines.join("\n")
}

/// A request of agy that waits for the person.
#[derive(Debug)]
pub(super) struct Open {
    /// The id Mirk uses. Those of agy begin again with every start of the program, and an old
    /// answer must never meet a new question.
    pub(super) id: String,
    pub(super) rpc_id: Value,
    /// The use of a tool it is about.
    pub(super) tool_call: Option<String>,
    what: What,
}

#[derive(Debug)]
enum What {
    Permission(Options),
    Form(Vec<Field>),
}

/// Ids that agy offered; nothing else is ever sent.
#[derive(Debug, Default)]
struct Options {
    once: Option<String>,
    session: Option<String>,
    reject: Option<String>,
}

impl Options {
    fn read(options: &Value) -> Self {
        let mut found = Self::default();
        for option in options.as_array().into_iter().flatten() {
            let Some(id) = option["optionId"].as_str() else {
                continue;
            };
            let place = match option["kind"].as_str() {
                Some("allow_once") => &mut found.once,
                Some("reject_once") => &mut found.reject,
                // How long "always" lasts is up to agy. Only one that ends with the chat is what the
                // person is offered; a permanent rule belongs into Antigravity's own settings.
                Some("allow_always") if ends_with_chat(id, &option["name"]) => &mut found.session,
                _ => continue,
            };
            place.get_or_insert_with(|| id.to_string());
        }
        found
    }
}

fn ends_with_chat(id: &str, name: &Value) -> bool {
    let text = format!("{id} {}", name.as_str().unwrap_or_default()).to_ascii_lowercase();
    text.contains("session") || text.contains("conversation")
}

#[derive(Debug)]
struct Field {
    name: String,
    kind: FieldKind,
    required: bool,
}

#[derive(Debug)]
enum FieldKind {
    Text,
    Number,
    Integer,
    /// What the person sees, with what agy wants to hear.
    Choice(Vec<(String, Value)>),
    Choices(Vec<(String, Value)>),
}

fn selected(option: &str) -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": option}})
}

fn failed(why: &str) -> AgentError {
    AgentError::Failed(why.to_string())
}

impl Open {
    pub(super) fn permission(
        rpc_id: Value,
        params: &Value,
        call: &ToolCall,
        cwd: &str,
    ) -> (Self, ApprovalRequest) {
        let options = Options::read(&params["options"]);
        let open = Self {
            id: uuid::Uuid::new_v4().to_string(),
            rpc_id,
            tool_call: params["toolCall"]["toolCallId"]
                .as_str()
                .map(str::to_string),
            what: What::Permission(options),
        };
        let request = ApprovalRequest {
            id: open.id.clone(),
            title: call.question().to_string(),
            detail: call.detail(),
            cwd: Some(cwd.to_string()),
            can_allow_session: matches!(&open.what, What::Permission(o) if o.session.is_some()),
            session_scope: None,
            questions: Vec::new(),
        };
        (open, request)
    }

    /// `None` for a form Mirk cannot show; agy then asks in the chat.
    pub(super) fn form(rpc_id: Value, params: &Value) -> Option<(Self, ApprovalRequest)> {
        if params["mode"].as_str().is_some_and(|mode| mode != "form") {
            return None;
        }
        let schema = &params["requestedSchema"];
        let required: Vec<&str> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let message = clean(params["message"].as_str().unwrap_or_default(), MAX_DETAIL);
        let (mut fields, mut questions) = (Vec::new(), Vec::new());
        for (name, property) in schema["properties"].as_object().into_iter().flatten() {
            let kind = FieldKind::read(property)?;
            let label = ["description", "title"]
                .iter()
                .find_map(|key| property[*key].as_str().filter(|t| !t.trim().is_empty()));
            questions.push(Question {
                id: name.clone(),
                text: label.map_or_else(|| message.clone(), |label| clean(label, 2_000)),
                options: kind.labels(),
                free_text: kind.labels().is_empty(),
                secret: property["format"] == "password" || property["writeOnly"] == true,
            });
            fields.push(Field {
                required: required.contains(&name.as_str()),
                name: name.clone(),
                kind,
            });
        }
        let open = Self {
            id: uuid::Uuid::new_v4().to_string(),
            rpc_id,
            tool_call: params["toolCallId"].as_str().map(str::to_string),
            what: What::Form(fields),
        };
        let request = ApprovalRequest {
            id: open.id.clone(),
            title: "Antigravity has a question".to_string(),
            detail: message,
            cwd: None,
            can_allow_session: false,
            session_scope: None,
            questions,
        };
        Some((open, request))
    }

    pub(super) fn is_permission(&self) -> bool {
        matches!(self.what, What::Permission(_))
    }

    /// What to send for the person's decision, or why it does not fit; the request then stays open.
    pub(super) fn answer(&self, decision: &Decision) -> Result<Value, AgentError> {
        match (&self.what, decision) {
            (What::Permission(options), Decision::Allow) => options
                .once
                .as_deref()
                .map(selected)
                .ok_or_else(|| failed("Antigravity does not offer to allow this once.")),
            (What::Permission(options), Decision::AllowForSession) => options
                .session
                .as_deref()
                .map(selected)
                .ok_or_else(|| failed("Antigravity can only allow this once.")),
            (What::Permission(options), Decision::Deny) => Ok(options
                .reject
                .as_deref()
                .map_or_else(|| self.cancelled(), selected)),
            (What::Permission(_), Decision::Answers(_)) => Err(failed("This needs a yes or a no.")),
            (What::Form(_), Decision::Deny) => Ok(json!({"action": "decline"})),
            (What::Form(fields), Decision::Answers(answers)) => accept(fields, answers),
            (What::Form(fields), Decision::Allow | Decision::AllowForSession) => {
                accept(fields, &BTreeMap::new())
            }
        }
    }

    pub(super) fn cancelled(&self) -> Value {
        match self.what {
            What::Permission(_) => json!({"outcome": {"outcome": "cancelled"}}),
            What::Form(_) => json!({"action": "cancel"}),
        }
    }
}

fn accept(fields: &[Field], answers: &BTreeMap<String, Vec<String>>) -> Result<Value, AgentError> {
    let mut content = Map::new();
    for field in fields {
        let given = answers.get(&field.name).map_or(&[][..], Vec::as_slice);
        match field.kind.convert(given)? {
            Some(value) => {
                content.insert(field.name.clone(), value);
            }
            None if field.required => return Err(failed("Please answer every question.")),
            None => {}
        }
    }
    Ok(json!({"action": "accept", "content": content}))
}

impl FieldKind {
    fn read(property: &Value) -> Option<Self> {
        let choices = |property: &Value| -> Option<Vec<(String, Value)>> {
            if let Some(values) = property["enum"].as_array() {
                let texts = values.iter().filter_map(Value::as_str);
                return Some(texts.map(|t| (clean(t, 500), t.into())).collect());
            }
            let titled = property["oneOf"]
                .as_array()
                .or_else(|| property["anyOf"].as_array())?;
            let choice = |option: &Value| {
                let value = option["const"].as_str()?;
                let title = option["title"].as_str().unwrap_or(value);
                Some((clean(title, 500), value.into()))
            };
            Some(titled.iter().filter_map(choice).collect())
        };
        let kind = match property["type"].as_str()? {
            "string" => choices(property).map_or(Self::Text, Self::Choice),
            "array" => Self::Choices(choices(&property["items"])?),
            "boolean" => Self::Choice(vec![
                ("Yes".to_string(), true.into()),
                ("No".to_string(), false.into()),
            ]),
            "number" => Self::Number,
            "integer" => Self::Integer,
            _ => return None,
        };
        // Nothing to choose from cannot be answered.
        let empty = matches!(&kind, Self::Choice(c) | Self::Choices(c) if c.is_empty());
        (!empty).then_some(kind)
    }

    fn labels(&self) -> Vec<String> {
        match self {
            Self::Choice(choices) | Self::Choices(choices) => {
                choices.iter().map(|(label, _)| label.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    fn convert(&self, given: &[String]) -> Result<Option<Value>, AgentError> {
        let choose = |choices: &[(String, Value)], answer: &String| {
            choices
                .iter()
                .find(|(label, value)| label == answer || value.as_str() == Some(answer))
                .map(|(_, value)| value.clone())
                .ok_or_else(|| failed("Please choose one of the offered answers."))
        };
        let first = given.iter().find(|answer| !answer.trim().is_empty());
        let Some(first) = first else {
            return Ok(None);
        };
        let value = match self {
            Self::Text => first.as_str().into(),
            Self::Number => {
                let number: f64 = first.trim().parse().unwrap_or(f64::NAN);
                match serde_json::Number::from_f64(number) {
                    Some(number) => number.into(),
                    None => return Err(failed("Please enter a number.")),
                }
            }
            Self::Integer => match first.trim().parse::<i64>() {
                Ok(number) => number.into(),
                Err(_) => return Err(failed("Please enter a whole number.")),
            },
            Self::Choice(choices) => choose(choices, first)?,
            Self::Choices(choices) => {
                let chosen: Result<Vec<Value>, _> =
                    given.iter().map(|answer| choose(choices, answer)).collect();
                chosen?.into()
            }
        };
        Ok(Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permission(options: Value) -> (Open, ApprovalRequest) {
        let params = json!({"toolCall": {"toolCallId": "c1"}, "options": options});
        Open::permission(1.into(), &params, &ToolCall::default(), "/work")
    }

    #[test]
    fn only_offered_options_are_ever_sent() {
        let (open, request) = permission(json!([
            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            {"optionId": "ever", "name": "Always allow", "kind": "allow_always"},
            {"optionId": "no", "name": "Deny", "kind": "reject_once"},
        ]));
        assert_eq!(open.answer(&Decision::Allow).unwrap(), selected("yes"));
        assert_eq!(open.answer(&Decision::Deny).unwrap(), selected("no"));
        // A rule for ever is not what the person was asked about.
        assert!(!request.can_allow_session);
        open.answer(&Decision::AllowForSession).unwrap_err();

        let (open, request) = permission(json!([
            {"optionId": "allow_conversation", "name": "Allow in this chat", "kind": "allow_always"},
        ]));
        assert!(request.can_allow_session);
        let session = open.answer(&Decision::AllowForSession).unwrap();
        assert_eq!(session, selected("allow_conversation"));
        open.answer(&Decision::Allow).unwrap_err();
        let denied = open.answer(&Decision::Deny).unwrap();
        assert_eq!(denied, json!({"outcome": {"outcome": "cancelled"}}));
    }

    #[test]
    fn the_person_sees_the_whole_command_and_what_changes() {
        let mut call = ToolCall::default();
        call.update(&json!({"title": "Run tests", "kind": "execute",
            "rawInput": {"command": "npm test\u{202e} && echo done"}}));
        call.update(&json!({"status": "in_progress"}));
        assert_eq!(call.activity().unwrap(), "Running: npm test && echo done");
        assert_eq!(call.detail(), "npm test && echo done");
        assert_eq!(call.question(), "Run this command?");

        let mut call = ToolCall::default();
        call.update(&json!({"title": "Edit a.rs", "kind": "edit",
            "locations": [{"path": "/work/a.rs"}],
            "content": [{"type": "diff", "path": "/work/a.rs", "oldText": "a\nb\nc\n", "newText": "a\nB\nc\n"}]}));
        assert_eq!(call.activity().unwrap(), "Editing: /work/a.rs");
        assert!(call.detail().ends_with("/work/a.rs\n- b\n+ B"));
        let same = describe_change(&json!({"path": "p", "oldText": "x\nx", "newText": "x\nx\nx"}));
        assert_eq!(same, "p\n+ x");
    }

    #[test]
    fn a_form_becomes_questions_and_answers_in_its_own_terms() {
        let params = json!({"mode": "form", "message": "How?", "requestedSchema": {
            "type": "object",
            "properties": {
                "a_way": {"type": "string", "oneOf": [{"const": "f", "title": "Fast"}, {"const": "s", "title": "Safe"}]},
                "b_parts": {"type": "array", "title": "Parts", "items": {"type": "string", "enum": ["ui", "api"]}},
                "c_sure": {"type": "boolean", "title": "Sure?"},
                "d_count": {"type": "integer", "title": "Count"},
                "e_token": {"type": "string", "title": "Token", "format": "password"},
            },
            "required": ["a_way", "b_parts"],
        }});
        let (open, request) = Open::form(1.into(), &params).unwrap();
        assert_eq!(request.questions[0].text, "How?");
        assert_eq!(request.questions[0].options, ["Fast", "Safe"]);
        assert_eq!(request.questions[2].options, ["Yes", "No"]);
        assert!(request.questions[4].secret && request.questions[4].free_text);

        let answers = |given: &[(&str, &[&str])]| {
            let list = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
            Decision::Answers(
                given
                    .iter()
                    .map(|(q, a)| (q.to_string(), list(a)))
                    .collect(),
            )
        };
        let good = answers(&[
            ("a_way", &["Safe"]),
            ("b_parts", &["ui", "api"]),
            ("c_sure", &["No"]),
            ("d_count", &["3"]),
        ]);
        let sent = open.answer(&good).unwrap();
        assert_eq!(
            sent,
            json!({"action": "accept", "content":
            {"a_way": "s", "b_parts": ["ui", "api"], "c_sure": false, "d_count": 3}})
        );
        open.answer(&answers(&[("a_way", &["Safe"])])).unwrap_err();
        open.answer(&answers(&[("a_way", &["Other"]), ("b_parts", &["ui"])]))
            .unwrap_err();
        open.answer(&Decision::Allow).unwrap_err();
        let declined = open.answer(&Decision::Deny).unwrap();
        assert_eq!(declined, json!({"action": "decline"}));

        assert!(Open::form(1.into(), &json!({"mode": "url", "url": "https://x"})).is_none());
    }
}
