//! A scripted stand-in for `claude`, `codex` and `agy` that works on every system. The program
//! itself is `examples/fake_agent.rs`; this file gives each test its own copy with its own script.
//!
//! In the unit tests of `agents`: `use super::super::fake_agent::FakeAgent;`. In the integration
//! tests of another crate:
//!
//! ```text
//! #[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
//! mod fake_agent;
//! ```
//!
//! A test hands over the steps and starts the program at [`FakeAgent::program`], for example as
//! `TurnRequest::program`. (`MIRK_CODEX_BIN` and the like work too, but count for the whole test
//! process.)
//!
//! ```text
//! let fake = FakeAgent::new(&[
//!     json!({"expect": {"method": "turn/start", "params": {"threadId": "t1"}}}),
//!     json!({"send": {"id": "$last/id", "result": {}}}),
//!     json!({"exit": 1}),
//! ]);
//! ```
//!
//! Steps, played one after the other:
//!
//! * `{"expect": {…}}` waits for one line that has at least these fields. Another line ends the
//!   program with exit code 97 and a message on stderr. `"skip_others": true` ignores other lines,
//!   `"as": "name"` remembers this one. When stdin closes instead, the program ends normally.
//! * `{"send": {…}}` writes one line. In `send` and `expect`, a string such as `"$last/id"` or
//!   `"$name/params/threadId"` stands for that value of the last or the named line.
//! * `{"raw": "text"}` writes a line that need not be JSON.
//! * `{"stderr": "text"}` writes to stderr, without a line break.
//! * `{"wait_ms": 100}` waits; what arrives in the meantime is read afterwards.
//! * `{"read_text": true}` reads stdin to its end as plain text, see [`FakeAgent::texts`].
//! * `{"read_line": true}` reads one line of plain text, also for [`FakeAgent::texts`].
//! * `{"write": {"path": "a.txt", "text": "…"}}` writes a file in the folder of the program.
//! * `{"note": "text"}` leaves a mark for the test, see [`FakeAgent::notes`].
//! * `{"run_last": {"shell": "/bin/sh", "env": {…}}}` plays `ssh`: the shell runs the last argument
//!   with the input and output of the program, which ends with its exit code.
//! * `{"exit": 3}` ends the program at once, as in a crash.
//!
//! After the last step the program goes on reading (and logging) until stdin closes.
//!
//! A tool that is started in several ways has one part per way. A part begins with a line of words
//! that must all be among the arguments; `"once": true` uses it for a single start, so that a
//! second start gets a later part. Steps before the first such line are for all other starts.
//!
//! ```text
//! json!({"args": ["--version"]}), json!({"raw": "1.2.3"}), json!({"exit": 0}),
//! json!({"args": ["app-server"], "once": true}), json!({"exit": 1}),
//! json!({"args": ["app-server"]}), json!({"expect": {"method": "initialize"}}), …
//! ```

#![allow(dead_code)] // Not every test uses every part.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

pub struct FakeAgent {
    dir: PathBuf,
    program: PathBuf,
}

/// One start of the program.
#[derive(Debug, Clone)]
pub struct Start {
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The names of all variables it got.
    pub env: Vec<String>,
    /// Those of them that would make a tool use an API key.
    pub api_keys: Vec<String>,
}

impl FakeAgent {
    pub fn new(steps: &[Value]) -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let original = built_program();
        // On the same drive as the program, so that it can be linked instead of copied.
        let dir = profile_dir().join("fake-agents").join(format!(
            "{}-{}",
            std::process::id(),
            NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join(original.file_name().unwrap());
        if std::fs::hard_link(original, &program).is_err() {
            std::fs::copy(original, &program).unwrap();
        }
        let script: String = steps.iter().map(|step| format!("{step}\n")).collect();
        std::fs::write(dir.join("script.jsonl"), script).unwrap();
        Self { dir, program }
    }

    pub fn program(&self) -> PathBuf {
        self.program.clone()
    }

    /// A folder of this fake's own, removed with it.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn starts(&self) -> Vec<Start> {
        let strings = |list: &Value| -> Vec<String> {
            let list = list.as_array().unwrap().iter();
            list.map(|s| s.as_str().unwrap().to_string()).collect()
        };
        let is_key = |name: &String| {
            let name = name.to_ascii_uppercase();
            let of_tool = ["ANTHROPIC_", "OPENAI_", "CODEX_", "GEMINI_", "GOOGLE_"]
                .iter()
                .any(|vendor| name.starts_with(vendor));
            (of_tool && (name.ends_with("_API_KEY") || name.ends_with("_AUTH_TOKEN")))
                || name.starts_with("GOOGLE_GENAI_USE_")
                || name == "AGY_ADC_AUTH"
        };
        self.log("start")
            .iter()
            .map(|start| {
                let env = strings(&start["env"]);
                Start {
                    args: strings(&start["args"]),
                    cwd: PathBuf::from(start["cwd"].as_str().unwrap_or_default()),
                    api_keys: env.iter().filter(|name| is_key(name)).cloned().collect(),
                    env,
                }
            })
            .collect()
    }

    /// Every line it got on stdin; a line that is not JSON is a string.
    pub fn received(&self) -> Vec<Value> {
        self.log("in")
    }

    pub fn texts(&self) -> Vec<String> {
        self.strings("text")
    }

    pub fn notes(&self) -> Vec<String> {
        self.strings("note")
    }

    /// The texts that a tool which listens has answered, together as it did.
    pub fn answered(&self) -> Vec<Vec<String>> {
        let texts = |list: Value| -> Vec<String> { serde_json::from_value(list).unwrap() };
        self.log("answered").into_iter().map(texts).collect()
    }

    /// Where the conversation left the script; empty when all went as planned.
    pub fn off_script(&self) -> Vec<String> {
        self.strings("off_script")
    }

    /// How often it ended because its stdin was closed, as a tool does that is no longer needed.
    pub fn hung_up(&self) -> usize {
        self.log("hung_up").len()
    }

    fn strings(&self, what: &str) -> Vec<String> {
        let entries = self.log(what);
        entries
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_string))
            .collect()
    }

    fn log(&self, what: &str) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|mut entry| entry.get_mut(what).map(Value::take))
            .collect()
    }
}

impl Drop for FakeAgent {
    fn drop(&mut self) {
        // Windows keeps the program's file while it still runs; `target` is cleaned with it.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `target/debug`: test programs are in its `deps` folder.
fn profile_dir() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    test.parent().and_then(Path::parent).unwrap().to_path_buf()
}

/// The compiled example. A plain `cargo test` of the whole workspace has built it already; a run of
/// single tests builds it here once.
fn built_program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        // Both crates that include this file are in `crates/`.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = root.join("crates/mirk-bridge/examples/fake_agent.rs");
        let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
        let program = profile_dir().join("examples").join(name);
        let changed = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if changed(&program) < changed(&source) {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut build = Command::new(cargo);
            build
                .args(["build", "--quiet", "--locked", "-p", "mirk-bridge"])
                .args(["--example", "fake_agent"])
                .current_dir(&root);
            // What cargo tells a test about its own package makes build scripts run again, and with
            // them half of the dependencies.
            for (name, _) in std::env::vars_os() {
                let of_package = ["CARGO_PKG_", "CARGO_MANIFEST_", "CARGO_BIN_"];
                let text = name.to_string_lossy();
                if of_package.iter().any(|prefix| text.starts_with(prefix)) {
                    build.env_remove(&name);
                }
            }
            if profile_dir().ends_with("release") {
                build.arg("--release");
            }
            assert!(build.status().unwrap().success(), "fake_agent build failed");
        }
        assert!(program.is_file(), "{} is missing", program.display());
        program
    })
}
