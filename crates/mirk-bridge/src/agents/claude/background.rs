//! What Claude has started and left running beside its answers. Commands, such as a dev server, are
//! shown in the chat and can be stopped there. Helpers work for the answer, so a turn waits for them.
//! All of it belongs to Claude's program and ends with it.

use super::super::{BackgroundEnd, BackgroundTask, HowEnded};
use super::words::{blocks, one_line};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};

const MAX_TITLE: usize = 200;
const MAX_COMMAND: usize = 2_000;
/// So many commands of a session are remembered, in case one goes on in the background.
const MAX_COMMANDS: usize = 200;

/// The commands of one session.
#[derive(Default)]
struct Session {
    tasks: Vec<BackgroundTask>,
    /// The person has asked to stop these, so their end is no news.
    asked_to_stop: Vec<String>,
    /// Leads to the program, as long as there is one.
    input: Option<mpsc::WeakUnboundedSender<Value>>,
}

static SESSIONS: Mutex<BTreeMap<String, Session>> = Mutex::new(BTreeMap::new());
/// Sends the id of a session whose commands have changed.
static CHANGES: LazyLock<broadcast::Sender<String>> = LazyLock::new(|| broadcast::channel(256).0);

fn sessions() -> MutexGuard<'static, BTreeMap<String, Session>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(in super::super) fn changes() -> broadcast::Receiver<String> {
    CHANGES.subscribe()
}

pub(in super::super) fn known() -> Vec<String> {
    let sessions = sessions();
    let known = sessions.iter().filter(|(_, known)| !known.tasks.is_empty());
    known.map(|(session, _)| session.clone()).collect()
}

pub(in super::super) fn of(session: &str) -> Vec<BackgroundTask> {
    let sessions = sessions();
    let tasks = sessions.get(session).map(|known| known.tasks.clone());
    tasks.unwrap_or_default()
}

/// Asks Claude to stop a command, or forgets one that has ended. `false`: there is none.
pub(in super::super) fn stop(session: &str, task: &str) -> bool {
    let mut all = sessions();
    let Some(known) = all.get_mut(session) else {
        return false;
    };
    let Some(at) = known.tasks.iter().position(|one| one.id == task) else {
        return false;
    };
    if known.tasks[at].ended.is_none() {
        known.asked_to_stop.push(task.to_string());
        let input = known.input.as_ref().and_then(|input| input.upgrade());
        // Without a program it is over in this moment.
        return input.is_some_and(|input| input.send(stop_request(task)).is_ok());
    }
    known.tasks.remove(at);
    if known.tasks.is_empty() {
        all.remove(session);
    }
    drop(all);
    let _ = CHANGES.send(session.to_string());
    true
}

pub(super) fn stop_request(task: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": format!("mirk-stop-{task}"),
        "request": {"subtype": "stop_task", "task_id": task},
    })
}

/// The next message is with Claude: it hears by itself what had ended until then.
pub(super) fn forget_ended(session: &str, before: &[BackgroundTask]) {
    change(session, |known| {
        let is_old = |task: &BackgroundTask| task.ended.is_some() && before.contains(task);
        known.tasks.retain(|task| !is_old(task))
    });
}

fn change(session: &str, change: impl FnOnce(&mut Session)) {
    let mut all = sessions();
    let known = all.entry(session.to_string()).or_default();
    let before = known.tasks.clone();
    change(known);
    let is_new = known.tasks != before;
    if known.tasks.is_empty() {
        all.remove(session);
    }
    drop(all);
    if is_new {
        let _ = CHANGES.send(session.to_string());
    }
}

/// Keeps the list for one program. It reads every message of the program.
pub(super) struct Watch {
    input: mpsc::WeakUnboundedSender<Value>,
    session: String,
    /// Commands by the id of their step, and by the id of their task.
    steps: BTreeMap<String, String>,
    commands: BTreeMap<String, String>,
    /// Helpers that work right now, and those that nobody waits for any more.
    helpers: Vec<String>,
    given_up: Vec<String>,
    running: Vec<BackgroundTask>,
    /// Claude works on an answer, so it hears by itself what ends.
    pub(super) is_working: bool,
    /// Why what still runs ends when the program does.
    pub(super) why_ended: &'static str,
}

impl Watch {
    pub(super) fn new(input: mpsc::WeakUnboundedSender<Value>) -> Self {
        Self {
            input,
            session: String::new(),
            steps: BTreeMap::new(),
            commands: BTreeMap::new(),
            helpers: Vec::new(),
            given_up: Vec::new(),
            running: Vec::new(),
            is_working: false,
            why_ended: "Claude Code was closed.",
        }
    }

    pub(super) fn has_commands(&self) -> bool {
        !self.running.is_empty()
    }

    pub(super) fn helpers(&self) -> &[String] {
        &self.helpers
    }

    /// The helpers until now. They do not count any more, even if they go on.
    pub(super) fn give_up_helpers(&mut self) -> Vec<String> {
        let helpers = std::mem::take(&mut self.helpers);
        self.given_up.extend(helpers.iter().cloned());
        helpers
    }

    /// Nobody wants to know any more what runs here.
    pub(super) fn forget(&mut self) {
        self.running.clear();
        change(&self.session, |known| known.tasks.clear());
    }

    pub(super) fn note(&mut self, message: &Value) {
        match (message["type"].as_str(), message["subtype"].as_str()) {
            (Some("assistant"), _) => {
                for step in blocks(message, "tool_use") {
                    if let (Some(id), Some(command)) =
                        (step["id"].as_str(), step["input"]["command"].as_str())
                    {
                        if self.steps.len() >= MAX_COMMANDS {
                            self.steps.clear();
                        }
                        let command = command.chars().take(MAX_COMMAND).collect();
                        self.steps.insert(id.to_string(), command);
                    }
                }
            }
            (Some("system"), Some("task_started")) => {
                let step = message["tool_use_id"].as_str().unwrap_or_default();
                if let (Some(task), Some(command)) =
                    (message["task_id"].as_str(), self.steps.remove(step))
                {
                    if self.commands.len() >= MAX_COMMANDS {
                        self.commands.clear();
                    }
                    self.commands.insert(task.to_string(), command);
                }
            }
            (Some("system"), Some("background_tasks_changed")) => self.set_running(message),
            (Some("system"), Some("task_notification")) if !self.is_working => {
                self.note_end(message);
            }
            _ => {}
        }
    }

    /// The message has all tasks that go on in the background now.
    fn set_running(&mut self, message: &Value) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = i64::try_from(now.unwrap_or_default().as_millis()).unwrap_or(i64::MAX);
        let (mut helpers, mut running) = (Vec::new(), Vec::new());
        for task in message["tasks"].as_array().into_iter().flatten() {
            let Some(id) = task["task_id"].as_str() else {
                continue;
            };
            match task["task_type"].as_str().unwrap_or_default() {
                // What Claude does for its own purposes is not the person's.
                _ if task["ambient"] == true => {}
                "local_agent" | "local_workflow" | "mcp_task" => helpers.push(id.to_string()),
                "local_bash" => {
                    let known = self.running.iter().find(|known| known.id == id);
                    let command = self.commands.get(id).cloned();
                    let title = task["description"].as_str().unwrap_or_default();
                    let title = match &command {
                        Some(command) if title.trim().is_empty() => command,
                        _ => title,
                    };
                    running.push(BackgroundTask {
                        id: id.to_string(),
                        title: one_line(title, MAX_TITLE),
                        since_ms: known.map_or(now, |known| known.since_ms),
                        command,
                        ended: None,
                    });
                }
                _ => {}
            }
        }
        helpers.retain(|id| !self.given_up.contains(id));
        (self.helpers, self.running) = (helpers, running);
        let id = message["session_id"].as_str().unwrap_or_default();
        if !id.is_empty() {
            self.session = id.to_string();
        }
        self.show();
    }

    fn show(&self) {
        change(&self.session, |known| {
            known.tasks.retain(|task| task.ended.is_some());
            let is_new = |task: &&BackgroundTask| known.tasks.iter().all(|old| old.id != task.id);
            let running: Vec<_> = self.running.iter().filter(is_new).cloned().collect();
            known.tasks.extend(running);
            known.input = Some(self.input.clone());
        });
    }

    /// A command has ended while nobody waits for an answer.
    fn note_end(&mut self, message: &Value) {
        let Some(at) = self
            .running
            .iter()
            .position(|task| message["task_id"] == task.id.as_str())
        else {
            return;
        };
        let task = self.running.remove(at);
        self.commands.remove(&task.id);
        let how = match message["status"].as_str() {
            Some("completed") => HowEnded::Completed,
            Some("failed") => HowEnded::Failed,
            _ => HowEnded::Stopped,
        };
        let words = one_line(message["summary"].as_str().unwrap_or_default(), MAX_TITLE);
        self.show_end(task, BackgroundEnd { how, words });
    }

    fn show_end(&self, task: BackgroundTask, ended: BackgroundEnd) {
        change(&self.session, |known| {
            known.tasks.retain(|known| known.id != task.id);
            if !known.asked_to_stop.contains(&task.id) {
                let ended = Some(ended);
                known.tasks.push(BackgroundTask { ended, ..task });
            }
        });
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        for task in std::mem::take(&mut self.running) {
            let (how, words) = (HowEnded::Stopped, self.why_ended.to_string());
            self.show_end(task, BackgroundEnd { how, words });
        }
    }
}
