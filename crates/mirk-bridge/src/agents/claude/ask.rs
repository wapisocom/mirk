//! Claude's questions during a turn: may it use a tool (`can_use_tool`), or what does the person
//! want (the tool `AskUserQuestion`, which comes the same way).

use super::super::{ApprovalRequest, Decision, Question};
use super::words::{cut, is_plan_file, mcp_tool, one_line, short_path};
use crate::session_importer::plain;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Longer details are cut, and the card says so.
const MAX_DETAIL: usize = 12_000;
/// What does not fit next to a button is not offered there.
const MAX_SCOPE: usize = 600;

/// What Claude hears when the person says no. It stands in the result of the step then.
pub(super) const NOT_ALLOWED: &str = "The person did not allow this.";
pub(super) const CLOSED: &str =
    "The person closed the question without an answer. Go on without it, or stop here.";
pub(super) const ONLY_PLANS: &str = "This message only makes a plan: nothing is changed and no \
     command runs now. Put it into the plan.";

/// An open question.
pub(super) struct Ask {
    input: Value,
    tool_use_id: Value,
    /// The questions exactly as Claude asked them: they are the keys of the answers.
    questions: Vec<String>,
    /// What "allow for this chat" allows from now on.
    session_rules: Vec<Value>,
}

impl Ask {
    /// `request` is the inner part of the `control_request` with the id `id`.
    pub(super) fn read(id: &str, request: &Value, cwd: &Path) -> (Self, ApprovalRequest) {
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        let questions = if tool == "AskUserQuestion" {
            questions(input)
        } else {
            Vec::new()
        };
        let flag = |name: &str| request[name] == true;
        // Claude marks requests that deserve a second look, and those for which a lasting yes
        // would allow more than what is shown.
        let careful = flag("default_to_no") || flag("auto_mode_unchecked");
        let (session_rules, scope): (Vec<Value>, Vec<String>) =
            if careful || flag("suppress_always_allow_rule") {
                Default::default()
            } else {
                session_rules(&request["permission_suggestions"])
            };
        let mut detail = Vec::new();
        if careful {
            detail.push("Check this one carefully before you allow it.".to_string());
        }
        // First, because a long command is cut at its end.
        if input["dangerouslyDisableSandbox"] == true {
            detail.push("Runs outside Claude's sandbox.".to_string());
        }
        detail.push(if questions.is_empty() {
            what(tool, input, cwd)
        } else {
            explanations(input)
        });
        for field in ["description", "decision_reason"] {
            let text = request[field].as_str().unwrap_or_default().trim();
            if !text.is_empty() && !detail.iter().any(|part| part.contains(text)) {
                detail.push(text.to_string());
            }
        }
        detail.retain(|part| !part.is_empty());
        let approval = ApprovalRequest {
            id: id.to_string(),
            title: title(tool, request),
            detail: cut(&plain(&detail.join("\n\n")), MAX_DETAIL),
            cwd: Some(cwd.display().to_string()),
            can_allow_session: !session_rules.is_empty(),
            session_scope: (!scope.is_empty()).then(|| scope.join("\n")),
            questions: questions
                .iter()
                .enumerate()
                .map(|(index, question)| Question {
                    id: index.to_string(),
                    text: shown_question(question),
                    options: labels(question),
                    // Claude is told that the person can always write an answer of their own.
                    free_text: true,
                    secret: false,
                })
                .collect(),
        };
        let ask = Self {
            input: input.clone(),
            tool_use_id: request["tool_use_id"].clone(),
            questions: questions
                .iter()
                .filter_map(|question| question["question"].as_str())
                .map(str::to_string)
                .collect(),
            session_rules,
        };
        (ask, approval)
    }

    /// The `response` for Claude, or why this decision does not fit the question.
    pub(super) fn answer(&self, decision: Decision) -> Result<Value, &'static str> {
        let asks = !self.questions.is_empty();
        match decision {
            Decision::Deny if asks => Ok(self.deny(CLOSED, false)),
            Decision::Deny => Ok(self.deny(NOT_ALLOWED, false)),
            Decision::Answers(answers) if asks => self.with_answers(&answers),
            Decision::Answers(_) => Err("This needs a yes or a no."),
            _ if asks => Err("Answer the question first."),
            Decision::Allow => Ok(self.allow(self.input.clone(), &[])),
            Decision::AllowForSession => Ok(self.allow(self.input.clone(), &self.session_rules)),
        }
    }

    /// Claude hears why and goes on.
    pub(super) fn refused(&self, why: &str) -> Value {
        self.deny(why, false)
    }

    /// The plan that Claude has made.
    pub(super) fn plan(&self) -> Option<String> {
        let plan = self.input["plan"].as_str()?.trim();
        (!plan.is_empty()).then(|| plan.to_string())
    }

    /// Whether Claude wants to write a plan of its own, which is no file of the project.
    pub(super) fn is_about_a_plan_file(&self) -> bool {
        self.input["file_path"].as_str().is_some_and(is_plan_file)
    }

    /// The answer when the person stops the turn.
    pub(super) fn stopped(&self) -> Value {
        self.deny("The person stopped the work.", true)
    }

    fn with_answers(&self, answers: &BTreeMap<String, Vec<String>>) -> Result<Value, &'static str> {
        let mut given = serde_json::Map::new();
        for (index, question) in self.questions.iter().enumerate() {
            let chosen = answers.get(&index.to_string()).into_iter().flatten();
            let chosen: Vec<&str> = chosen.map(|a| a.trim()).filter(|a| !a.is_empty()).collect();
            if !chosen.is_empty() {
                given.insert(question.clone(), chosen.join(", ").into());
            }
        }
        if given.is_empty() {
            return Err("Choose or write an answer first.");
        }
        let mut input = self.input.clone();
        input["answers"] = given.into();
        Ok(self.allow(input, &[]))
    }

    fn allow(&self, input: Value, rules: &[Value]) -> Value {
        let mut answer = json!({
            "behavior": "allow",
            // Versions before 2.1.207 refuse an answer without it.
            "updatedInput": input,
            "toolUseID": self.tool_use_id,
        });
        if !rules.is_empty() {
            answer["updatedPermissions"] = rules.into();
        }
        answer
    }

    fn deny(&self, message: &str, interrupt: bool) -> Value {
        json!({
            "behavior": "deny",
            "message": message,
            "interrupt": interrupt,
            "toolUseID": self.tool_use_id,
        })
    }
}

/// The answer when no turn is running that could show the question.
pub(super) fn nobody_there() -> Value {
    json!({"behavior": "deny", "message": "Nobody is there to allow this.", "interrupt": true})
}

/// Claude's own suggestions with what each of them allows, in words for the person. They are limited
/// to this session: Mirk never changes the person's settings. What cannot be told is left out.
fn session_rules(suggestions: &Value) -> (Vec<Value>, Vec<String>) {
    let suggestions = suggestions.as_array().into_iter().flatten();
    suggestions
        .filter_map(|update| {
            let words = what_it_allows(update)?;
            let mut update = update.clone();
            update["destination"] = "session".into();
            Some((update, words))
        })
        .unzip()
}

fn what_it_allows(update: &Value) -> Option<String> {
    let list = |field: &str| update[field].as_array().filter(|list| !list.is_empty());
    let lines: Vec<String> = match update["type"].as_str()? {
        "addRules" if update["behavior"] == "allow" => {
            list("rules")?.iter().map(rule).collect::<Option<_>>()?
        }
        "setMode" if update["mode"] == "acceptEdits" => vec![
            "All file changes in this project, also by simple commands such as mkdir, mv and rm"
                .to_string(),
        ],
        "addDirectories" => {
            let folder = |path: &Value| Some(format!("Use the folder {}", path.as_str()?));
            list("directories")?
                .iter()
                .map(folder)
                .collect::<Option<_>>()?
        }
        _ => return None,
    };
    let words = plain(&lines.join("\n"));
    (words.chars().count() <= MAX_SCOPE).then_some(words)
}

/// One rule, e.g. `Bash(npm test:*)`.
fn rule(rule: &Value) -> Option<String> {
    let tool = rule["toolName"].as_str().filter(|tool| !tool.is_empty())?;
    let limit = match &rule["ruleContent"] {
        Value::Null => None,
        // One line per rule, so that none can look like two.
        limit => Some(limit.as_str()?.trim().replace('\n', " \u{23ce} ")),
    };
    let limit = limit.filter(|limit| !limit.is_empty());
    let (what, all) = match tool {
        "Bash" => ("Run", "Run any command".to_string()),
        "PowerShell" => (
            "Run in PowerShell",
            "Run any PowerShell command".to_string(),
        ),
        "Read" => ("Read", "Read any file".to_string()),
        "Edit" | "Write" => ("Change", "Change any file".to_string()),
        "WebFetch" => ("Open web pages", "Open any web page".to_string()),
        "WebSearch" => ("Search the web", "Search the web".to_string()),
        _ => {
            let name = mcp_tool(tool).map_or(tool.to_string(), |(server, tool)| {
                format!("{tool} from {server}")
            });
            let all = format!("Use {name}");
            return Some(limit.map_or(all.clone(), |limit| format!("{all}: {limit}")));
        }
    };
    Some(limit.map_or(all, |limit| format!("{what}: {limit}")))
}

fn title(tool: &str, request: &Value) -> String {
    let known = match tool {
        "Bash" | "PowerShell" => "Run a command",
        "Edit" | "MultiEdit" | "NotebookEdit" => "Change a file",
        "Write" => "Write a file",
        "Read" => "Read a file",
        "Glob" | "Grep" => "Search in files",
        "WebFetch" => "Open a web page",
        "WebSearch" => "Search the web",
        "ExitPlanMode" => "Plan",
        "AskUserQuestion" => "Claude has a question",
        _ => {
            let name = request["display_name"].as_str();
            let title = match (name, mcp_tool(tool)) {
                (_, Some((server, tool))) => format!("Use {tool} from {server}"),
                (Some(name), None) => format!("Use {name}"),
                (None, None) => format!("Use {tool}"),
            };
            return one_line(&title, 80);
        }
    };
    known.to_string()
}

/// What exactly would happen.
fn what(tool: &str, input: &Value, cwd: &Path) -> String {
    let text = |field: &str| input[field].as_str().unwrap_or_default();
    match tool {
        "Bash" | "PowerShell" => text("command").to_string(),
        "Edit" => {
            let lines = |text: &str, sign: char| -> String {
                text.lines().map(|l| format!("{sign} {l}\n")).collect()
            };
            let everywhere = if input["replace_all"] == true {
                "\nEverywhere in the file"
            } else {
                ""
            };
            format!(
                "{}{everywhere}\n\n{}{}",
                short_path(text("file_path"), cwd),
                lines(text("old_string"), '-'),
                lines(text("new_string"), '+')
            )
        }
        "Write" => format!(
            "{}\n\n{}",
            short_path(text("file_path"), cwd),
            text("content")
        ),
        "Read" => short_path(text("file_path"), cwd),
        "WebFetch" => text("url").to_string(),
        "WebSearch" => text("query").to_string(),
        "ExitPlanMode" => text("plan").to_string(),
        _ => match input.as_object() {
            Some(fields) if fields.is_empty() => String::new(),
            _ => serde_json::to_string_pretty(input).unwrap_or_default(),
        },
    }
}

fn questions(input: &Value) -> Vec<Value> {
    let all = input["questions"].as_array().into_iter().flatten();
    all.filter(|q| q["question"].as_str().is_some_and(|q| !q.is_empty()))
        .cloned()
        .collect()
}

fn shown_question(question: &Value) -> String {
    let text = plain(question["question"].as_str().unwrap_or_default());
    if question["multiSelect"] == true {
        format!("{text} (You can choose more than one.)")
    } else {
        text
    }
}

/// Not cleaned or shortened: Claude recognises its own words in the answer.
fn labels(question: &Value) -> Vec<String> {
    let options = question["options"].as_array().into_iter().flatten();
    options
        .filter_map(|option| option["label"].as_str())
        .map(str::to_string)
        .collect()
}

/// What the choices mean, one per line.
fn explanations(input: &Value) -> String {
    let questions = questions(input);
    let options = questions
        .iter()
        .flat_map(|question| question["options"].as_array().into_iter().flatten());
    let lines: Vec<String> = options
        .filter_map(|option| {
            let (label, meaning) = (option["label"].as_str()?, option["description"].as_str()?);
            (!meaning.trim().is_empty()).then(|| format!("{label}: {meaning}"))
        })
        .collect();
    lines.join("\n")
}
