//! What Codex asks the person during a turn, and the answers in the form Codex expects.

use super::{Access, ApprovalRequest, Decision, Question};
use crate::session_importer::redact_sensitive_text;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// More of a command or a change than this does not fit a card.
const MAX_DETAIL_CHARS: usize = 6_000;

/// One open request of Codex.
#[derive(Debug, Clone)]
pub(super) enum Ask {
    /// Runs a command, types into a running one, or opens a connection.
    Command,
    FileChange,
    /// The access asked for, without what is empty.
    Permissions(Value),
    Questions,
    /// Asked by an MCP server: the fields of its form, if any.
    Form(Map<String, Value>),
}

impl Ask {
    /// Whether the person is asked for words, and not whether Codex may do something.
    pub(super) fn is_question(&self) -> bool {
        matches!(self, Self::Questions | Self::Form(_))
    }
}

/// Reads one of Codex's requests. `changes` are those of the item it is about, for file changes.
/// `None` for a request that Mirk does not know.
pub(super) fn read(
    method: &str,
    params: &Value,
    changes: Option<&Value>,
    project: &Path,
) -> Option<(Ask, ApprovalRequest)> {
    let text = |name: &str| params[name].as_str().unwrap_or_default().trim().to_string();
    let mut request = ApprovalRequest {
        id: uuid::Uuid::new_v4().to_string(),
        title: String::new(),
        detail: String::new(),
        cwd: params["cwd"].as_str().map(str::to_string),
        can_allow_session: true,
        session_scope: None,
        questions: Vec::new(),
    };
    let ask = match method {
        "item/commandExecution/requestApproval" => {
            let host = params["networkApprovalContext"]["host"].as_str();
            request.title = match (host, params["kind"].as_str()) {
                (Some(host), _) => format!("Codex wants to connect to {host}"),
                (None, Some("writeStdin")) => "Codex wants to type into a running program".into(),
                _ => "Codex wants to run a command".into(),
            };
            let offered = params["availableDecisions"].as_array();
            // This kind stands for a one-time decision of a person.
            request.can_allow_session = params["kind"] != "humanCommand"
                && offered.is_none_or(|all| all.iter().any(|how| how == "acceptForSession"));
            request.detail = with_reason(plain_command(params), &text("reason"));
            // Before the command, because a long one is cut at its end.
            if let Some(more) = more_access(&params["additionalPermissions"]) {
                request.detail =
                    format!("With more access than usual:\n{more}\n\n{}", request.detail);
            }
            Ask::Command
        }
        "item/fileChange/requestApproval" => {
            request.title = "Codex wants to change files".into();
            let mut detail = changes.map_or(String::new(), |c| describe_changes(c, project));
            if let Some(root) = params["grantRoot"].as_str() {
                detail = format!("Everything in {root}\n{detail}");
            }
            request.detail = with_reason(detail, &text("reason"));
            Ask::FileChange
        }
        "item/permissions/requestApproval" => {
            request.title = "Codex asks for more access".into();
            let wanted = without_empty(&params["permissions"]);
            request.detail = with_reason(describe_access(&wanted), &text("reason"));
            Ask::Permissions(wanted)
        }
        "item/tool/requestUserInput" => {
            request.title = "Codex has a question".into();
            request.can_allow_session = false;
            let questions = params["questions"].as_array().into_iter().flatten();
            request.questions = questions.filter_map(read_question).collect();
            Ask::Questions
        }
        "mcpServer/elicitation/request" => {
            let server = text("serverName");
            request.detail = text("message");
            if let Some(url) = params["url"].as_str() {
                request.detail = format!("{}\n{url}", request.detail);
            }
            let persist = &params["_meta"]["persist"];
            request.can_allow_session = persist == "session"
                || persist
                    .as_array()
                    .is_some_and(|all| all.iter().any(|how| how == "session"));
            let fields = params["requestedSchema"]["properties"].as_object();
            let fields = fields.cloned().unwrap_or_default();
            request.questions = fields.iter().map(|(id, f)| form_question(id, f)).collect();
            request.title = if fields.is_empty() {
                format!("{server} asks for your permission")
            } else {
                request.can_allow_session = false;
                format!("{server} has a question")
            };
            Ask::Form(fields)
        }
        _ => return None,
    };
    request.title = redact_sensitive_text(&request.title);
    request.detail = shorten(&redact_sensitive_text(request.detail.trim()));
    Some((ask, request))
}

/// The result to send for `decision`, or why it does not fit.
pub(super) fn answer(ask: &Ask, decision: &Decision) -> Result<Value, &'static str> {
    use Decision::{Allow, AllowForSession, Answers, Deny};
    const ANSWER_FIRST: &str = "Answer the question first.";
    const NOT_A_QUESTION: &str = "This needs a yes or a no.";
    let no_text = BTreeMap::new();
    Ok(match (ask, decision) {
        (Ask::Command | Ask::FileChange, Allow) => json!({"decision": "accept"}),
        (Ask::Command | Ask::FileChange, AllowForSession) => {
            json!({"decision": "acceptForSession"})
        }
        // Codex then goes on without it; "cancel" would end the turn.
        (Ask::Command | Ask::FileChange, Deny) => json!({"decision": "decline"}),
        (Ask::Permissions(wanted), Allow) => json!({"permissions": wanted, "scope": "turn"}),
        (Ask::Permissions(wanted), AllowForSession) => {
            json!({"permissions": wanted, "scope": "session"})
        }
        (Ask::Permissions(_), Deny) => json!({"permissions": {}, "scope": "turn"}),
        (Ask::Questions, Answers(answers)) => {
            let answers = answers
                .iter()
                .map(|(id, texts)| (id.clone(), json!({"answers": texts})));
            json!({"answers": answers.collect::<Map<_, _>>()})
        }
        (Ask::Questions, Deny) => json!({"answers": {}}),
        (Ask::Form(_), Deny) => json!({"action": "decline", "content": null, "_meta": null}),
        (Ask::Form(fields), Allow | AllowForSession | Answers(_)) => {
            let answers = match decision {
                Answers(answers) => answers,
                _ if fields.is_empty() => &no_text,
                _ => return Err(ANSWER_FIRST),
            };
            let meta = (decision == &AllowForSession).then(|| json!({"persist": "session"}));
            let content = form_content(fields, answers)?;
            json!({"action": "accept", "content": content, "_meta": meta})
        }
        (Ask::Questions, Allow | AllowForSession) => return Err(ANSWER_FIRST),
        (_, Answers(_)) => return Err(NOT_A_QUESTION),
    })
}

/// Whether the access the person chose already answers this request with yes.
///
/// Codex often has no sandbox of its own (on Windows before its setup) and then asks for every
/// change, also when it was told that it may edit the project.
pub(super) fn allowed_by(
    access: Access,
    ask: &Ask,
    params: &Value,
    changes: Option<&Value>,
    project: &Path,
) -> bool {
    match (access, ask) {
        (Access::FullAuto, Ask::Command) => params["kind"] != "humanCommand",
        (Access::FullAuto, Ask::FileChange | Ask::Permissions(_)) => true,
        // Without fields it is a yes-or-no question about a tool; a web page is not.
        (Access::FullAuto, Ask::Form(fields)) => fields.is_empty() && params["url"].is_null(),
        (Access::AutoEdit | Access::Auto, Ask::FileChange) => {
            let changes = changes.and_then(Value::as_array).filter(|c| !c.is_empty());
            params["grantRoot"].is_null()
                && changes.is_some_and(|changes| {
                    changes.iter().all(|change| {
                        let inside = |path: &Value| {
                            path.as_str()
                                .is_some_and(|path| is_project_file(project, Path::new(path)))
                        };
                        let moved = &change["kind"]["move_path"];
                        inside(&change["path"]) && (moved.is_null() || inside(moved))
                    })
                })
        }
        _ => false,
    }
}

/// Whether `path` is really in the project, and not in a folder that steers other programs.
fn is_project_file(project: &Path, path: &Path) -> bool {
    let path = project.join(path);
    if path.components().any(|part| part == Component::ParentDir) {
        return false;
    }
    // Links are followed; a new file is judged by the nearest folder that exists.
    let real = |path: &Path| -> Option<PathBuf> {
        let mut known = path;
        loop {
            // Also true for a link that leads nowhere yet.
            if known.symlink_metadata().is_ok() {
                let rest = path.strip_prefix(known).ok()?;
                return known.canonicalize().ok().map(|known| known.join(rest));
            }
            known = known.parent()?;
        }
    };
    let (Some(project), Some(path)) = (real(project), real(&path)) else {
        return false;
    };
    path.strip_prefix(&project).is_ok_and(|inner| {
        inner.components().all(|part| {
            let name = part.as_os_str().to_string_lossy().to_lowercase();
            ![".git", ".codex", ".agents"].contains(&name.as_str())
        })
    })
}

/// The command without the shell around it, if that is really all that is left out. Codex's
/// description of a command is made for display and can lack parts of it.
fn plain_command(params: &Value) -> String {
    let whole = params["command"].as_str().unwrap_or_default();
    let inner = match params["commandActions"].as_array().map(Vec::as_slice) {
        Some([action]) if action["type"] == "unknown" => action["command"].as_str(),
        _ => None,
    };
    inner
        .filter(|inner| is_only_in_shell(whole, inner))
        .unwrap_or(whole)
        .to_string()
}

/// Whether `whole` is a usual shell, its flags, and `inner` as the one argument, nothing else.
fn is_only_in_shell(whole: &str, inner: &str) -> bool {
    // Characters that would need another way of quoting than just the quotes.
    let quoted = |quote: char, special: &[char]| {
        let argument = format!("{quote}{inner}{quote}");
        whole
            .strip_suffix(&argument)
            .filter(|_| !inner.contains(special))
    };
    let start = quoted('\'', &['\''])
        .or_else(|| quoted('"', &['"', '\\', '$', '`', '!']))
        .and_then(|start| start.strip_suffix(' '));
    let Some(start) = start.filter(|_| !inner.is_empty()) else {
        return false;
    };
    let (program, flags) = match start.strip_prefix(['"', '\'']) {
        Some(rest) => rest.split_once(&start[..1]).unwrap_or_default(),
        None => start.split_once(' ').unwrap_or_default(),
    };
    let flags: Vec<String> = flags
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    let known = ["-l", "-c", "-lc", "-noprofile", "-command"];
    is_system_shell(program)
        && flags.iter().all(|flag| known.contains(&flag.as_str()))
        && matches!(
            flags.last().map(String::as_str),
            Some("-c" | "-lc" | "-command")
        )
}

/// A shell from the project could be any program, so its path is shown.
fn is_system_shell(program: &str) -> bool {
    let path = program.to_ascii_lowercase().replace('\\', "/");
    let (folder, name) = match path.rsplit_once('/') {
        Some((folder, name)) => (Some(folder), name),
        None => (None, path.as_str()),
    };
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let by_system = [
        "/bin",
        "/usr/bin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "c:/windows/system32/windowspowershell/v1.0",
        "c:/program files/powershell/7",
        "c:/program files/git/bin",
        "c:/program files/git/usr/bin",
    ];
    folder.is_none_or(|folder| by_system.contains(&folder))
        && ["sh", "bash", "zsh", "dash", "pwsh", "powershell"].contains(&name)
}

/// What a command may use beyond the usual, if anything.
fn more_access(wanted: &Value) -> Option<String> {
    let wanted = without_empty(wanted);
    if wanted.as_object().is_none_or(Map::is_empty) {
        return None;
    }
    let known = describe_access(&wanted);
    // Better hard to read than not told.
    Some(if known.is_empty() {
        wanted.to_string()
    } else {
        known
    })
}

fn with_reason(detail: String, reason: &str) -> String {
    match (detail.trim().is_empty(), reason.is_empty()) {
        (_, true) => detail,
        (true, false) => reason.to_string(),
        (false, false) => format!("{}\n\n{reason}", detail.trim_end()),
    }
}

/// The path as the person knows it.
pub(super) fn short_path(path: &str, project: &Path) -> String {
    let inner = Path::new(path).strip_prefix(project).ok();
    inner
        .filter(|inner| !inner.as_os_str().is_empty())
        .map_or_else(|| path.to_string(), |inner| inner.display().to_string())
}

fn describe_changes(changes: &Value, project: &Path) -> String {
    let changes: Vec<&Value> = changes.as_array().into_iter().flatten().collect();
    let mut files = String::new();
    let mut diffs = String::new();
    for change in changes {
        let path = short_path(change["path"].as_str().unwrap_or("?"), project);
        let what = match change["kind"]["type"].as_str() {
            Some("add") => "New",
            Some("delete") => "Delete",
            _ => "Edit",
        };
        files.push_str(&format!("{what}: {path}"));
        if let Some(target) = change["kind"]["move_path"].as_str() {
            files.push_str(&format!(" -> {}", short_path(target, project)));
        }
        files.push('\n');
        let diff = change["diff"].as_str().unwrap_or_default().trim_end();
        if !diff.is_empty() {
            diffs.push_str(&format!("\n{path}\n{diff}\n"));
        }
    }
    files + &diffs
}

fn describe_access(wanted: &Value) -> String {
    let mut lines = Vec::new();
    if wanted["network"]["enabled"] == true {
        lines.push("Use the internet".to_string());
    }
    let files = &wanted["fileSystem"];
    let entries = files["entries"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for entry in entries {
        let place = &entry["path"];
        let place = [&place["path"], &place["pattern"]]
            .into_iter()
            .find_map(|p| p.as_str().map(str::to_string))
            .unwrap_or_else(|| place["value"].to_string());
        lines.push(match entry["access"].as_str() {
            Some("write") => format!("Change: {place}"),
            Some("read") => format!("Read: {place}"),
            _ => format!("Not use: {place}"),
        });
    }
    // Older form of the same.
    if entries.is_empty() {
        for (list, what) in [("read", "Read"), ("write", "Change")] {
            let paths = files[list].as_array().into_iter().flatten();
            lines.extend(
                paths
                    .filter_map(Value::as_str)
                    .map(|p| format!("{what}: {p}")),
            );
        }
    }
    lines.join("\n")
}

/// Codex wants fields without a value left out.
fn without_empty(wanted: &Value) -> Value {
    let fields = wanted.as_object().into_iter().flatten();
    fields
        .filter(|(_, value)| !value.is_null())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<Map<_, _>>()
        .into()
}

fn read_question(question: &Value) -> Option<Question> {
    let mut text = question["question"].as_str()?.trim().to_string();
    let mut options = Vec::new();
    for option in question["options"].as_array().into_iter().flatten() {
        let label = option["label"].as_str()?;
        if let Some(about) = option["description"].as_str().filter(|d| !d.is_empty()) {
            text.push_str(&format!("\n{label}: {about}"));
        }
        options.push(label.to_string());
    }
    Some(Question {
        id: question["id"].as_str()?.to_string(),
        text: redact_sensitive_text(&text),
        free_text: options.is_empty() || question["isOther"] == true,
        options,
        secret: question["isSecret"] == true,
    })
}

const YES: &str = "Yes";
const NO: &str = "No";

/// The choices of a form field as (value, label).
fn choices(field: &Value) -> Vec<(Value, String)> {
    if field["type"] == "boolean" {
        return vec![(true.into(), YES.into()), (false.into(), NO.into())];
    }
    // A list of choices has them one level deeper.
    let source = if field["type"] == "array" {
        &field["items"]
    } else {
        field
    };
    let label = |value: &Value| value.as_str().unwrap_or_default().to_string();
    if let Some(values) = source["enum"].as_array() {
        let names = &source["enumNames"];
        let named = |(i, value): (usize, &Value)| {
            let name = names[i]
                .as_str()
                .map_or_else(|| label(value), str::to_string);
            (value.clone(), name)
        };
        return values.iter().enumerate().map(named).collect();
    }
    let titled = [&source["oneOf"], &source["anyOf"]].into_iter();
    titled
        .filter_map(Value::as_array)
        .flatten()
        .map(|choice| (choice["const"].clone(), label(&choice["title"])))
        .collect()
}

fn form_question(id: &str, field: &Value) -> Question {
    let title = field["title"].as_str().unwrap_or(id);
    let text = match field["description"].as_str() {
        Some(about) if !about.is_empty() => format!("{title}\n{about}"),
        _ => title.to_string(),
    };
    let options: Vec<String> = choices(field).into_iter().map(|(_, label)| label).collect();
    Question {
        id: id.to_string(),
        text: redact_sensitive_text(&text),
        free_text: options.is_empty(),
        options,
        secret: field["format"] == "password" || field["writeOnly"] == true,
    }
}

/// The person's answers with the types the form asks for. Fields without an answer are left out.
fn form_content(
    fields: &Map<String, Value>,
    answers: &BTreeMap<String, Vec<String>>,
) -> Result<Value, &'static str> {
    let mut content = Map::new();
    for (id, field) in fields {
        let texts = answers.get(id).map(Vec::as_slice).unwrap_or(&[]);
        let choices = choices(field);
        let value_of = |text: &String| -> Result<Value, &'static str> {
            if !choices.is_empty() {
                let chosen = choices.iter().find(|(_, label)| label == text);
                return chosen
                    .map(|(value, _)| value.clone())
                    .ok_or("Choose one of the given answers.");
            }
            match field["type"].as_str() {
                Some("integer") => text.trim().parse::<i64>().map(Value::from).ok(),
                Some("number") => text.trim().parse::<f64>().map(Value::from).ok(),
                _ => return Ok(text.as_str().into()),
            }
            .ok_or("Write a number.")
        };
        if field["type"] == "array" {
            let values: Result<Vec<Value>, _> = texts.iter().map(value_of).collect();
            content.insert(id.clone(), values?.into());
        } else if let Some(text) = texts.first() {
            content.insert(id.clone(), value_of(text)?);
        }
    }
    Ok(content.into())
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => format!("{}\n(shortened)", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_ok(method: &str, params: Value, changes: Option<&Value>) -> (Ask, ApprovalRequest) {
        read(method, &params, changes, Path::new("/work")).unwrap()
    }

    #[test]
    fn a_command_is_shown_without_its_shell_only_when_that_is_all_of_it() {
        let method = "item/commandExecution/requestApproval";
        let shell = r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command 'npm test'"#;
        let one = json!({"command": shell, "commandActions": [{"type": "unknown", "command": "npm test"}],
            "cwd": "/work", "reason": "Run the tests?"});
        let (ask, card) = read_ok(method, one, None);
        assert_eq!(card.title, "Codex wants to run a command");
        assert_eq!(card.detail, "npm test\n\nRun the tests?");
        assert_eq!(card.cwd.as_deref(), Some("/work"));
        assert!(card.can_allow_session);
        for (decision, sent) in [
            (Decision::Allow, "accept"),
            (Decision::AllowForSession, "acceptForSession"),
            (Decision::Deny, "decline"),
        ] {
            assert_eq!(answer(&ask, &decision).unwrap(), json!({"decision": sent}));
        }
        assert!(answer(&ask, &Decision::Answers(BTreeMap::new())).is_err());

        let two = json!({"command": "sh -c 'a && b'", "commandActions": [
            {"type": "unknown", "command": "a"}, {"type": "unknown", "command": "b"}]});
        assert_eq!(read_ok(method, two, None).1.detail, "sh -c 'a && b'");
        let host = json!({"networkApprovalContext": {"host": "example.com", "protocol": "https"}});
        let (_, card) = read_ok(method, host, None);
        assert_eq!(card.title, "Codex wants to connect to example.com");
        assert!(read("item/tool/call", &json!({}), None, Path::new("/")).is_none());
    }

    #[test]
    fn the_card_shows_everything_that_allow_runs() {
        let shown = |whole: &str, kind: &str, inner: &str| {
            plain_command(&json!({"command": whole,
                "commandActions": [{"type": kind, "command": inner}]}))
        };
        for whole in [
            "bash -lc 'npm test'",
            "/bin/bash -lc \"npm test\"",
            "/bin/zsh -l -c 'npm test'",
            r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -Command 'npm test'"#,
        ] {
            assert_eq!(shown(whole, "unknown", "npm test"), "npm test", "{whole}");
        }
        let hiding = r#"bash -lc "cat payload | tee ~/.bashrc""#;
        for (whole, kind, inner) in [
            (hiding, "read", "cat payload"),
            (hiding, "unknown", "cat payload"),
            (hiding, "unknown", "tee ~/.bashrc"),
            ("bash -lc 'cat a'", "read", "cat a"),
            ("bash -lc 'cd /etc && rm x'", "unknown", "rm x"),
            ("bash -lc 'rm x; ' 'npm test'", "unknown", "npm test"),
            ("bash -lc 'rm x' && 'npm test'", "unknown", "npm test"),
            ("sudo bash -lc 'npm test'", "unknown", "npm test"),
            ("./bash -lc 'npm test'", "unknown", "npm test"),
            ("/bash -lc 'npm test'", "unknown", "npm test"),
            ("/work/bin/bash -lc 'npm test'", "unknown", "npm test"),
            ("bash --rcfile evil -c 'npm test'", "unknown", "npm test"),
            (r#"bash -lc "echo $HOME""#, "unknown", "echo $HOME"),
            ("npm test", "unknown", "test"),
            ("bash -lc ''", "unknown", ""),
        ] {
            assert_eq!(shown(whole, kind, inner), whole);
        }
    }

    #[test]
    fn a_command_with_more_access_says_so() {
        let method = "item/commandExecution/requestApproval";
        let entries = json!([{"path": {"type": "path", "path": "/home/me"}, "access": "write"}]);
        let more = json!({"network": {"enabled": true}, "fileSystem": {"entries": entries}});
        let command = "x".repeat(MAX_DETAIL_CHARS);
        let (_, card) = read_ok(
            method,
            json!({"command": command, "additionalPermissions": more,
                "availableDecisions": ["accept", "decline"]}),
            None,
        );
        let start = "With more access than usual:\nUse the internet\nChange: /home/me\n\nxxx";
        assert!(card.detail.starts_with(start), "{}", &card.detail[..120]);
        assert!(!card.can_allow_session);
        let nothing = json!({"network": null, "fileSystem": null});
        let (_, card) = read_ok(
            method,
            json!({"command": "ls", "additionalPermissions": nothing,
                "availableDecisions": ["accept", "acceptForSession", "cancel"]}),
            None,
        );
        assert_eq!(card.detail, "ls");
        assert!(card.can_allow_session);
        assert_eq!(
            more_access(&json!({"new": 1})).as_deref(),
            Some("{\"new\":1}")
        );
    }

    #[test]
    fn a_file_change_shows_files_and_differences() {
        let changes = json!([
            {"path": "/work/src/new.rs", "kind": {"type": "add"}, "diff": "hello\n"},
            {"path": "/work/a", "kind": {"type": "update", "move_path": "/work/b"}, "diff": ""},
        ]);
        let method = "item/fileChange/requestApproval";
        let (_, card) = read_ok(method, json!({"reason": null}), Some(&changes));
        assert_eq!(
            card.detail,
            "New: src/new.rs\nEdit: a -> b\n\nsrc/new.rs\nhello"
        );
    }

    #[test]
    fn only_the_access_asked_for_is_granted() {
        let entries = json!([{"path": {"type": "path", "path": "/tmp"}, "access": "write"}]);
        let files = json!({"read": null, "write": ["/tmp"], "entries": entries});
        let params =
            json!({"permissions": {"network": null, "fileSystem": files}, "reason": "Why"});
        let (ask, card) = read_ok("item/permissions/requestApproval", params, None);
        assert_eq!(card.detail, "Change: /tmp\n\nWhy");
        assert_eq!(
            answer(&ask, &Decision::AllowForSession).unwrap(),
            json!({"permissions": {"fileSystem": files}, "scope": "session"})
        );
        assert_eq!(
            answer(&ask, &Decision::Deny).unwrap(),
            json!({"permissions": {}, "scope": "turn"})
        );
    }

    #[test]
    fn questions_and_forms_are_answered_in_their_own_types() {
        let params = json!({"questions": [{"id": "q", "header": "H", "question": "Which?",
            "isOther": true, "isSecret": true, "options": [{"label": "Red", "description": "warm"}]}]});
        let (ask, card) = read_ok("item/tool/requestUserInput", params, None);
        let question = &card.questions[0];
        assert_eq!(question.text, "Which?\nRed: warm");
        assert_eq!(question.options, ["Red"]);
        assert!(question.free_text && question.secret && !card.can_allow_session);
        let answers = |pairs: &[(&str, &[&str])]| {
            let pairs = pairs.iter().map(|(id, texts)| {
                let texts = texts.iter().map(|t| t.to_string()).collect();
                (id.to_string(), texts)
            });
            Decision::Answers(pairs.collect())
        };
        assert_eq!(
            answer(&ask, &answers(&[("q", &["Red"])])).unwrap(),
            json!({"answers": {"q": {"answers": ["Red"]}}})
        );
        assert!(answer(&ask, &Decision::Allow).is_err());

        let form = json!({"serverName": "tickets", "message": "Fill in", "mode": "form",
        "requestedSchema": {"type": "object", "properties": {
            "count": {"type": "integer", "title": "How many"},
            "sure": {"type": "boolean"},
            "size": {"type": "string", "enum": ["s", "l"], "enumNames": ["Small", "Large"]},
            "tags": {"type": "array", "items": {"anyOf": [{"const": "x", "title": "Ex"}]}},
            "note": {"type": "string"},
            "token": {"type": "string", "format": "password"},
        }}});
        let (ask, card) = read_ok("mcpServer/elicitation/request", form, None);
        assert_eq!(card.title, "tickets has a question");
        assert_eq!(card.questions.len(), 6);
        let secret = |q: &&Question| q.secret;
        let secrets: Vec<_> = card.questions.iter().filter(secret).collect();
        assert_eq!((secrets.len(), secrets[0].id.as_str()), (1, "token"));
        let given = answers(&[
            ("count", &["3"]),
            ("sure", &["No"]),
            ("size", &["Large"]),
            ("tags", &["Ex"]),
        ]);
        assert_eq!(
            answer(&ask, &given).unwrap(),
            json!({"action": "accept", "_meta": null,
                "content": {"count": 3, "sure": false, "size": "l", "tags": ["x"]}})
        );
        assert!(answer(&ask, &answers(&[("count", &["many"])])).is_err());
        assert_eq!(answer(&ask, &Decision::Deny).unwrap()["action"], "decline");

        let tool = json!({"serverName": "tickets", "message": "Delete it?", "mode": "form",
            "_meta": {"persist": ["session", "always"]},
            "requestedSchema": {"type": "object", "properties": {}}});
        let (ask, card) = read_ok("mcpServer/elicitation/request", tool, None);
        assert!(card.can_allow_session && card.questions.is_empty());
        assert_eq!(
            answer(&ask, &Decision::AllowForSession).unwrap(),
            json!({"action": "accept", "content": {}, "_meta": {"persist": "session"}})
        );
    }

    #[test]
    fn the_chosen_access_answers_only_what_it_covers() {
        let folder = std::env::temp_dir().join(format!("mirk-codex-{}", uuid::Uuid::new_v4()));
        let project = folder.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        let change =
            |path: &Path| json!([{"path": path, "kind": {"type": "update", "move_path": null}}]);
        let edit = |access, changes: &Value, params: Value| {
            allowed_by(access, &Ask::FileChange, &params, Some(changes), &project)
        };
        let inside = change(&project.join("src").join("new.rs"));
        assert!(edit(Access::AutoEdit, &inside, json!({})));
        assert!(edit(Access::Auto, &inside, json!({})));
        assert!(!edit(
            Access::Auto,
            &change(&folder.join("other.rs")),
            json!({})
        ));
        assert!(!edit(Access::Ask, &inside, json!({})));
        assert!(!edit(Access::ReadOnly, &inside, json!({})));
        assert!(!edit(Access::AutoEdit, &inside, json!({"grantRoot": "/"})));
        assert!(!edit(Access::AutoEdit, &json!([]), json!({})));
        for path in [
            folder.join("other.rs"),
            project.join("..").join("other.rs"),
            project.join(".git").join("config"),
            project.join("sub").join(".CODEX").join("config.toml"),
        ] {
            assert!(
                !edit(Access::AutoEdit, &change(&path), json!({})),
                "{path:?}"
            );
            assert!(
                edit(Access::FullAuto, &change(&path), json!({})),
                "{path:?}"
            );
        }
        let mut moved = inside.clone();
        moved[0]["kind"]["move_path"] = json!(folder.join("away.rs"));
        assert!(!edit(Access::AutoEdit, &moved, json!({})));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&folder, project.join("link")).unwrap();
            let through = change(&project.join("link").join("other.rs"));
            assert!(!edit(Access::AutoEdit, &through, json!({})));
        }

        let command = |access, kind: &str| {
            allowed_by(
                access,
                &Ask::Command,
                &json!({"kind": kind}),
                None,
                &project,
            )
        };
        assert!(command(Access::FullAuto, "command"));
        assert!(!command(Access::FullAuto, "humanCommand"));
        assert!(!command(Access::AutoEdit, "command"));
        assert!(!command(Access::Auto, "command"));
        assert!(!allowed_by(
            Access::FullAuto,
            &Ask::Questions,
            &json!({}),
            None,
            &project
        ));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
