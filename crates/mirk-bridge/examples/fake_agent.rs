//! Plays a command-line tool in tests: a scripted conversation of JSON lines over stdin and stdout.
//! It is an example target so that it never becomes part of a release. Tests use it through
//! `tests/support/fake_agent.rs`, which also explains the script.
//!
//! The program reads `script.jsonl` from its own folder and writes `log.jsonl` next to it.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

/// The exit code when the conversation does not follow the script.
const OFF_SCRIPT: i32 = 97;

fn main() {
    let program = std::env::current_exe().expect("own path");
    let dir = program.parent().expect("own folder").to_path_buf();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let script = std::fs::read_to_string(dir.join("script.jsonl")).expect("script.jsonl");
    let steps: Vec<Value> = script
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a JSON step"))
        .collect();

    let mut player = Player {
        dir,
        seen: HashMap::new(),
    };
    let variables: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .collect();
    player.log(
        "start",
        json!({"args": args, "env": variables, "cwd": std::env::current_dir().ok()}),
    );
    let Some(steps) = player.choose_section(&steps, &args) else {
        player.off_script(&format!("no part of the script is for {args:?}"));
    };
    for step in steps {
        player.play(step);
    }
    // Like a server: stay until the other side hangs up.
    while player.read_line().is_some() {}
}

struct Player {
    dir: PathBuf,
    /// Received messages by the name the script gives them.
    seen: HashMap<String, Value>,
}

impl Player {
    /// One write per line, so that several running fakes can share the file.
    fn log(&self, what: &str, value: Value) {
        let mut line = json!({ what: value }).to_string();
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("log.jsonl"))
            .expect("log.jsonl");
        file.write_all(line.as_bytes()).expect("log");
    }

    fn off_script(&self, why: &str) -> ! {
        self.log("off_script", why.into());
        eprintln!("fake agent: {why}");
        std::process::exit(OFF_SCRIPT);
    }

    /// The steps for these arguments: those before the first `args` line, or the first part whose
    /// words all occur in `args`.
    fn choose_section<'a>(&self, steps: &'a [Value], args: &[String]) -> Option<&'a [Value]> {
        let is_header = |step: &Value| step.get("args").is_some();
        let mut starts: Vec<usize> = (0..steps.len()).filter(|&i| is_header(&steps[i])).collect();
        let without_header = &steps[..starts.first().copied().unwrap_or(steps.len())];
        starts.push(steps.len());
        for (number, part) in starts.windows(2).enumerate() {
            let header = &steps[part[0]];
            let words = header["args"].as_array().expect("args is a list");
            let fits = words
                .iter()
                .all(|word| args.iter().any(|arg| Some(arg.as_str()) == word.as_str()));
            let free = || {
                header["once"] != true
                    || OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(self.dir.join(format!("used-{number}")))
                        .is_ok()
            };
            if fits && free() {
                return Some(&steps[part[0] + 1..part[1]]);
            }
        }
        (!without_header.is_empty() || starts.len() == 1).then_some(without_header)
    }

    fn play(&mut self, step: &Value) {
        let (what, value) = ACTIONS
            .iter()
            .find_map(|&what| Some((what, step.get(what)?)))
            .unwrap_or_else(|| self.off_script(&format!("unknown step {step}")));
        let text = || value.as_str().unwrap_or_default();
        match what {
            "expect" => self.expect(value, step),
            "send" => print(&format!("{}\n", self.fill_in(value))),
            "raw" => print(&format!("{}\n", text())),
            "stderr" => eprint!("{}", text()),
            "note" => self.log("note", value.clone()),
            "wait_ms" => std::thread::sleep(Duration::from_millis(value.as_u64().unwrap_or(0))),
            "read_text" => {
                let mut input = String::new();
                let _ = std::io::stdin().read_to_string(&mut input);
                self.log("text", input.into());
            }
            "read_line" => {
                let mut input = String::new();
                let _ = std::io::stdin().read_line(&mut input);
                self.log("text", input.trim_end().into());
            }
            "listen" => self.listen(value),
            "write" => {
                let path = value["path"].as_str().expect("write has a path");
                std::fs::write(path, value["text"].as_str().unwrap_or_default()).expect(path);
            }
            "run_last" => run_last(value),
            _ => std::process::exit(value.as_i64().unwrap_or(1) as i32),
        }
    }

    fn expect(&mut self, wanted: &Value, step: &Value) {
        let wanted = self.fill_in(wanted);
        loop {
            let Some(line) = self.read_line() else {
                // The other side hung up, which ends a real tool too.
                std::process::exit(0);
            };
            if contains(&line, &wanted) {
                if let Some(name) = step["as"].as_str() {
                    self.seen.insert(name.to_string(), line.clone());
                }
                self.seen.insert("last".to_string(), line);
                return;
            }
            if step["skip_others"] != true {
                self.off_script(&format!("expected {wanted}, got {line}"));
            }
        }
    }

    /// Plays Claude Code that reads messages while it works, until the other side hangs up. How
    /// long it works on what depends on `seed` alone. Notes the texts that it answers together.
    fn listen(&self, how: &Value) -> ! {
        let session = how["session"].as_str().expect("a session");
        let mut state = how["seed"].as_u64().expect("a seed");
        let mut roll = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % below
        };
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let line: Value = serde_json::from_str(&line).expect("JSON");
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let send = |message: Value| print(&format!("{message}\n"));
        let tell = |message: &Value, state: &str| {
            send(json!({"type": "command_lifecycle",
                "command_uuid": message["uuid"], "state": state}));
        };
        let text = |message: &Value| message["message"]["content"].clone();
        let mut waiting: VecDeque<Value> = VecDeque::new();
        loop {
            while waiting.is_empty() {
                let Ok(line) = lines.recv() else {
                    std::process::exit(0);
                };
                if line["type"] == "user" {
                    tell(&line, "queued");
                    waiting.push_back(line);
                }
            }
            let mut read: Vec<Value> = waiting.pop_front().into_iter().collect();
            send(json!({"type": "system", "subtype": "init", "session_id": session}));
            tell(&read[0], "started");
            let mut is_stopped = false;
            for _ in 0..roll(4) {
                std::thread::sleep(Duration::from_millis(roll(40)));
                for line in lines.try_iter() {
                    if line["type"] == "user" {
                        tell(&line, "queued");
                        waiting.push_back(line);
                    } else if line["request"]["subtype"] == "interrupt" {
                        is_stopped = true;
                    }
                }
                if is_stopped {
                    break;
                }
                for line in waiting.drain(..) {
                    tell(&line, "started");
                    read.push(line);
                }
                send(
                    json!({"type": "assistant", "uuid": format!("a{}", roll(u64::MAX)),
                    "parent_tool_use_id": null,
                    "message": {"content": [{"type": "text", "text": "Working."}]}}),
                );
            }
            std::thread::sleep(Duration::from_millis(roll(12)));
            let ids: Vec<&Value> = read.iter().map(|message| &message["uuid"]).collect();
            self.log("answered", read.iter().map(text).collect());
            if is_stopped {
                for line in waiting.drain(..) {
                    tell(&line, "cancelled");
                }
                send(
                    json!({"type": "result", "subtype": "error_during_execution",
                    "is_error": true, "terminal_reason": "aborted_streaming",
                    "user_message_uuids": ids}),
                );
                continue;
            }
            for message in &read[1..] {
                tell(message, "completed");
            }
            send(
                json!({"type": "result", "subtype": "success", "is_error": false,
                "result": "Done.", "terminal_reason": "completed", "num_turns": 1,
                "user_message_uuids": ids, "usage": {"input_tokens": 3, "output_tokens": 7}}),
            );
            tell(&read[0], "completed");
        }
    }

    fn read_line(&self) -> Option<Value> {
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line).unwrap_or(0);
        if read == 0 {
            self.log("hung_up", true.into());
            return None;
        }
        let value = serde_json::from_str(&line).unwrap_or_else(|_| line.trim_end().into());
        self.log("in", Value::clone(&value));
        Some(value)
    }

    /// Replaces every string of the form `$name/json/pointer`.
    fn fill_in(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => self.look_up(text).unwrap_or_else(|| value.clone()),
            Value::Array(items) => items.iter().map(|item| self.fill_in(item)).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, field)| (name.clone(), self.fill_in(field)))
                .collect::<Map<_, _>>()
                .into(),
            _ => value.clone(),
        }
    }

    fn look_up(&self, text: &str) -> Option<Value> {
        let (name, pointer) = text.strip_prefix('$')?.split_once('/')?;
        self.seen
            .get(name)?
            .pointer(&format!("/{pointer}"))
            .cloned()
    }
}

/// Plays `ssh`: a shell runs the last argument and gets this program's input and output.
fn run_last(how: &Value) -> ! {
    let shell = how["shell"].as_str().expect("a shell");
    let mut command = std::process::Command::new(shell);
    command.arg("-c").args(std::env::args().next_back());
    for (name, value) in how["env"].as_object().into_iter().flatten() {
        command.env(name, value.as_str().expect("text"));
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let ended = command.status().expect("the shell runs");
    std::process::exit(ended.code().unwrap_or(255));
}

const ACTIONS: [&str; 12] = [
    "listen",
    "expect",
    "send",
    "raw",
    "stderr",
    "note",
    "wait_ms",
    "read_text",
    "read_line",
    "write",
    "run_last",
    "exit",
];

/// `value` has at least the fields of `wanted`; lists must have the same length.
fn contains(value: &Value, wanted: &Value) -> bool {
    match (value, wanted) {
        (Value::Object(value), Value::Object(wanted)) => wanted
            .iter()
            .all(|(name, wanted)| value.get(name).is_some_and(|v| contains(v, wanted))),
        (Value::Array(value), Value::Array(wanted)) => {
            value.len() == wanted.len() && value.iter().zip(wanted).all(|(v, w)| contains(v, w))
        }
        _ => value == wanted,
    }
}

fn print(text: &str) {
    let mut stdout = std::io::stdout().lock();
    // Nobody may be listening any more.
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}
