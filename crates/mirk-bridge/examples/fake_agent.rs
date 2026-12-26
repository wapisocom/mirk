//! Plays a command-line tool in tests: a scripted conversation of JSON lines over stdin and stdout.
//! It is an example target so that it never becomes part of a release. Tests use it through
//! `tests/support/fake_agent.rs`, which also explains the script.
//!
//! The program reads `script.jsonl` from its own folder and writes `log.jsonl` next to it.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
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

const ACTIONS: [&str; 9] = [
    "expect",
    "send",
    "raw",
    "stderr",
    "note",
    "wait_ms",
    "read_text",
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
