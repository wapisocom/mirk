//! Which test commands an agent ran during a turn, and how the last run of each ended.
//!
//! An agent saying "the tests pass" is no evidence. The exit code of the command it ran is, as long
//! as the command line lets the test runner's own code through: `npm test | tail` always ends with 0.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Passed,
    Failed,
    /// No test ran, or its result cannot be told.
    Unverified,
}

/// One line of the report, as stored with the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunSummary {
    pub command: String,
    pub status: TestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// What it tested. `command` is only for reading: it may be cut.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<TestTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestReport {
    pub status: TestStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<TestRunSummary>,
    /// Files changed after the last passing run, so it says nothing about them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed_since: bool,
}

impl TestReport {
    /// The first command that failed.
    pub fn failed(&self) -> Option<&TestRunSummary> {
        self.runs
            .iter()
            .find(|run| run.status == TestStatus::Failed)
    }

    /// The facts for the Judge, one line per test command.
    pub fn for_judge(&self) -> String {
        if self.runs.is_empty() {
            return "No test was run, so nothing about the result is proven.".into();
        }
        let mut lines: Vec<String> = Vec::new();
        for run in &self.runs {
            let end = match (run.status, run.exit_code) {
                (TestStatus::Failed, Some(code)) => format!("FAILED (exit code {code})"),
                (TestStatus::Failed, None) => "FAILED".into(),
                (TestStatus::Passed, _) => "passed".into(),
                (TestStatus::Unverified, _) => "ended without a result that Mirk can tell".into(),
            };
            lines.push(format!("- {}: {end}", run.command));
        }
        if self.changed_since {
            lines.push("Files were changed after the last passing run.".into());
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone)]
struct Run {
    summary: TestRunSummary,
    /// More than one for `npm test && cargo test`.
    what: Vec<TestTarget>,
    stale: bool,
}

/// What a test command covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestTarget {
    /// The language or tool family: `npm test` and `npx vitest` run the same tests.
    family: String,
    /// What narrows the run down, by kind: `-p` and its packages, files and names under "", another
    /// folder under "cd", the name of a script such as `test:unit` under "target".
    limits: BTreeMap<String, BTreeSet<String>>,
}

impl TestTarget {
    /// This run looked at everything that `other` looked at.
    fn covers(&self, other: &Self) -> bool {
        let same = |kind: &str| self.limits.get(kind) == other.limits.get(kind);
        // Without a "cd" it may well be the same folder: the shell of an agent stays where it went.
        self.family == other.family
            && same("target")
            && self.limits.iter().all(|(kind, own)| {
                let Some(others) = other.limits.get(kind) else {
                    return false;
                };
                if LEAVES_OUT.contains(&kind.as_str()) {
                    return own.is_subset(others);
                }
                let mut others = others.iter();
                others.all(|one| own.iter().any(|wide| is_within(one, wide)))
            })
    }
}

/// `tests/test_cart.py::test_total` is within `tests/`.
fn is_within(narrow: &str, wide: &str) -> bool {
    let plain = |path: &str| -> String {
        let path = path.replace('\\', "/").replace("::", "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        path.trim_end_matches("...")
            .trim_end_matches('/')
            .to_string()
    };
    let (narrow, wide) = (plain(narrow), plain(wide));
    let rest = narrow.strip_prefix(&wide);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[derive(Debug, Clone, Default)]
pub struct TestRuns {
    runs: Vec<Run>,
}

const MAX_RUNS_SHOWN: usize = 8;
const MAX_COMMAND_CHARS: usize = 160;

impl TestRuns {
    /// Notes a finished command. Anything that is not a test is ignored. `exit_code` is `None` when
    /// the command was not allowed, ran into a time limit or went on in the background. `folder` is
    /// where the turn works. Returns whether it was a test.
    pub fn note(
        &mut self,
        command: &str,
        exit_code: Option<i32>,
        output: &str,
        folder: &str,
    ) -> bool {
        let Some(found) = find_test(command, folder, 0) else {
            return false;
        };
        // One that goes on in the background has no result yet.
        let exit_code = exit_code.filter(|_| !found.goes_on);
        let conclusive = match exit_code {
            Some(0) => found.passes,
            Some(_) => found.fails,
            None => false,
        };
        let status = match exit_code {
            Some(0) if conclusive => TestStatus::Passed,
            Some(_) if conclusive => TestStatus::Failed,
            Some(_) => read_summary(output),
            None => TestStatus::Unverified,
        };
        let what = found.targets;
        // A command that never ran says nothing about an earlier one, and one without a result does
        // not repair a failure.
        if exit_code.is_some() {
            self.runs.retain_mut(|run| {
                let failed = run.summary.status == TestStatus::Failed;
                if !(failed && status == TestStatus::Unverified) {
                    run.what
                        .retain(|old| !what.iter().any(|new| new.covers(old)));
                }
                !run.what.is_empty()
            });
        }
        let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
        self.runs.push(Run {
            summary: TestRunSummary {
                command: line.chars().take(MAX_COMMAND_CHARS).collect(),
                status,
                exit_code: exit_code.filter(|_| conclusive),
                targets: Vec::new(),
            },
            what,
            stale: false,
        });
        true
    }

    /// Files changed and no test ran after it: earlier passes no longer count, failures stay.
    pub fn files_changed(&mut self) {
        for run in &mut self.runs {
            run.stale = true;
        }
    }

    /// Whether runs that still count have passed everything that `earlier` tested.
    pub fn have_passed(&self, earlier: &TestRunSummary) -> bool {
        let good = self.runs.iter().filter(|run| !run.stale);
        let good: Vec<&TestTarget> = good
            .filter(|run| run.summary.status == TestStatus::Passed)
            .flat_map(|run| &run.what)
            .collect();
        let mut asked = earlier.targets.iter();
        !earlier.targets.is_empty() && asked.all(|one| good.iter().any(|run| run.covers(one)))
    }

    pub fn len(&self) -> usize {
        self.runs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub fn report(&self) -> TestReport {
        let has = |status| self.runs.iter().any(|run| run.summary.status == status);
        let stale = self.runs.iter().any(|run| run.stale);
        let status = if has(TestStatus::Failed) {
            TestStatus::Failed
        } else if has(TestStatus::Passed) && !has(TestStatus::Unverified) && !stale {
            TestStatus::Passed
        } else {
            TestStatus::Unverified
        };
        // Failures first: they are the reason why a task stays open.
        let summary = |run: &Run| TestRunSummary {
            targets: run.what.clone(),
            ..run.summary.clone()
        };
        let mut runs: Vec<TestRunSummary> = self.runs.iter().map(summary).collect();
        runs.sort_by_key(|run| run.status != TestStatus::Failed);
        runs.truncate(MAX_RUNS_SHOWN);
        TestReport {
            status,
            runs,
            changed_since: status == TestStatus::Unverified && stale && has(TestStatus::Passed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// The first command, or one after `;`, a new line or a single `&`.
    Fresh,
    And,
    Or,
    Pipe,
}

/// Splits a command line at `&&`, `||`, `|`, `;` and line ends outside of quotes, and each part into
/// words. Also tells whether a single `&` ends the line, which leaves its last command running.
fn split_line(line: &str) -> (Vec<(Link, Vec<String>)>, bool) {
    let mut parts = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut quote: Option<char> = None;
    let mut link = Link::Fresh;
    let mut goes_on = false;
    let mut chars = line.chars().peekable();
    let end_word = |word: &mut String, quoted: &mut bool, words: &mut Vec<String>| {
        if !word.is_empty() || *quoted {
            words.push(std::mem::take(word));
        }
        *quoted = false;
    };
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        let next = match c {
            '"' | '\'' => {
                quote = Some(c);
                quoted = true;
                continue;
            }
            // `2>&1` and `&>file` are redirections, not a new command.
            '&' if word.ends_with('>') || chars.peek() == Some(&'>') => {
                word.push(c);
                continue;
            }
            '&' if chars.next_if_eq(&'&').is_some() => Link::And,
            '|' if chars.next_if_eq(&'|').is_some() => Link::Or,
            '|' => Link::Pipe,
            '&' | ';' | '\n' => Link::Fresh,
            c if c.is_whitespace() => {
                end_word(&mut word, &mut quoted, &mut words);
                continue;
            }
            c => {
                word.push(c);
                continue;
            }
        };
        end_word(&mut word, &mut quoted, &mut words);
        if !words.is_empty() {
            parts.push((link, std::mem::take(&mut words)));
            goes_on = c == '&' && next == Link::Fresh;
        }
        link = next;
    }
    end_word(&mut word, &mut quoted, &mut words);
    if !words.is_empty() {
        parts.push((link, words));
        goes_on = false;
    }
    (parts, goes_on)
}

struct Found {
    targets: Vec<TestTarget>,
    /// Exit code 0 of the whole line means that the tests passed.
    passes: bool,
    /// Any other code means that a test failed, and not something else in the line.
    fails: bool,
    /// It was only started.
    goes_on: bool,
}

/// Only prepares or reports; its end says nothing about the tests.
fn is_harmless(words: &[String]) -> bool {
    let words = without_wrappers(words);
    // Only sets variables.
    let Some(program) = words.first().map(|word| program_name(word)) else {
        return true;
    };
    matches!(
        program.as_str(),
        "cd" | "pushd"
            | "popd"
            | "set-location"
            | "set"
            | "export"
            | "source"
            | "."
            | "echo"
            | "printf"
            | "true"
            | "clear"
            | "cls"
            | "mkdir"
            | "sleep"
    )
}

/// The tests that a command line runs, and what its exit code says about them.
fn find_test(line: &str, folder: &str, depth: usize) -> Option<Found> {
    let (parts, goes_on) = split_line(line);
    let mut place: Option<String> = None;
    let mut found: Option<Found> = None;
    let pipefail = line.contains("pipefail");
    let mut tests = vec![false; parts.len()];
    for (index, (link, words)) in parts.iter().enumerate() {
        let words = without_wrappers(words);
        let Some(program) = words.first().map(|word| program_name(word)) else {
            continue;
        };
        if matches!(program.as_str(), "cd" | "pushd" | "set-location") {
            place = words.get(1).filter(|to| !same_folder(to, folder)).cloned();
            continue;
        }
        let mut inner = match shell_script(&program, words) {
            Some(script) if depth < 3 => match find_test(&script, folder, depth + 1) {
                Some(found) => found,
                None => continue,
            },
            _ => match test_of(&program, words) {
                Some(target) => Found {
                    targets: vec![target],
                    passes: true,
                    fails: true,
                    goes_on: false,
                },
                None => continue,
            },
        };
        tests[index] = true;
        if let Some(place) = &place {
            for target in &mut inner.targets {
                target
                    .limits
                    .insert("cd".to_string(), BTreeSet::from([place.clone()]));
            }
        }
        // Later parts may hide the code of the test.
        let shown = parts[index + 1..].iter().all(|(link, _)| match link {
            Link::And => true,
            Link::Pipe => pipefail,
            Link::Or | Link::Fresh => false,
        });
        // After `||` it runs only when something else failed.
        inner.passes &= shown && *link != Link::Or;
        inner.fails &= shown;
        found = Some(match found {
            Some(mut all) => {
                all.targets.extend(inner.targets);
                all.passes &= inner.passes;
                all.fails &= inner.fails;
                all.goes_on |= inner.goes_on;
                all
            }
            None => inner,
        });
    }
    let mut found = found?;
    found.goes_on |= goes_on;
    // `npm run build && npm test`: any of them may have ended the line.
    let first = tests.iter().position(|is_test| *is_test)?;
    let begin = (1..=first).rev().find(|at| parts[*at].0 != Link::And);
    let chain = parts.iter().zip(&tests).skip(begin.unwrap_or(0));
    found.fails &= chain
        .filter(|((link, _), is_test)| !**is_test && *link != Link::Pipe)
        .all(|((_, words), _)| is_harmless(words));
    Some(found)
}

fn same_folder(to: &str, folder: &str) -> bool {
    let plain = |path: &str| -> String {
        let path = path.replace('\\', "/").to_ascii_lowercase();
        let path = path.trim_end_matches('/').to_string();
        // Git Bash writes `C:\work` as `/c/work`.
        match path.as_bytes() {
            [b'/', drive, b'/', ..] if drive.is_ascii_alphabetic() => {
                format!("{}:{}", *drive as char, &path[2..])
            }
            _ => path,
        }
    };
    to == "." || (!folder.is_empty() && plain(to) == plain(folder))
}

fn program_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.to_ascii_lowercase();
    for end in [".exe", ".cmd", ".bat"] {
        if let Some(short) = name.strip_suffix(end) {
            return short.to_string();
        }
    }
    name
}

/// Leaves out what only starts another program: `FOO=1 sudo npx jest` is `jest`.
fn without_wrappers(words: &[String]) -> &[String] {
    let mut rest = words;
    while let Some(first) = rest.first() {
        let name = program_name(first);
        let second = rest.get(1).map(String::as_str).unwrap_or_default();
        let skip = match name.as_str() {
            _ if first.contains('=') && !first.starts_with('-') && !first.contains('/') => 1,
            "sudo" | "time" | "env" | "npx" | "bunx" | "cross-env" | "command" | "exec" | "&"
            | "nice" | "nohup" | "winpty" => 1,
            "timeout" if second.starts_with(|c: char| c.is_ascii_digit()) => 2,
            "uv" | "poetry" | "pipenv" | "pdm" | "hatch" | "rye" if second == "run" => 2,
            "bundle" | "pnpm" | "npm" | "yarn" if second == "exec" => 2,
            "pnpm" | "yarn" if second == "dlx" => 2,
            "python" | "python3" | "py" if second == "-m" => 2,
            _ => return rest,
        };
        rest = rest.get(skip..).unwrap_or_default();
        while rest
            .first()
            .is_some_and(|word| matches!(word.as_str(), "--" | "--yes" | "-y"))
        {
            rest = &rest[1..];
        }
    }
    rest
}

/// `bash -lc "npm test"`, `cmd /c npm test`, `powershell -Command "npm test"`
fn shell_script(program: &str, words: &[String]) -> Option<String> {
    let flags: &[&str] = match program {
        "bash" | "sh" | "zsh" | "dash" => &["-c", "-lc", "-ic", "-ec"],
        "cmd" => &["/c", "/C"],
        "powershell" | "pwsh" => &["-Command", "-command", "-c"],
        _ => return None,
    };
    let at = words
        .iter()
        .position(|word| flags.contains(&word.as_str()))?;
    Some(words[at + 1..].join(" "))
}

/// Options that narrow down which tests run. The next word belongs to them.
const NARROWS: [&str; 29] = [
    "-k",
    "-m",
    "-t",
    "-p",
    "-g",
    "-c",
    "-C",
    "-w",
    "-f",
    "-run",
    "--package",
    "--filter",
    "--grep",
    "--testNamePattern",
    "--testPathPattern",
    "--testPathPatterns",
    "--test",
    "--bin",
    "--example",
    "--project",
    "--features",
    "--config",
    "--manifest-path",
    "--prefix",
    "--shard",
    "--suite",
    "--testsuite",
    "--group",
    "--tests",
];
/// The same without a word of their own.
const NARROWS_ALONE: [&str; 13] = [
    "--lib",
    "--bins",
    "--doc",
    "--examples",
    "--ignored",
    "--last-failed",
    "--lf",
    "--changed",
    "--onlyChanged",
    "--onlyFailures",
    "--no-default-features",
    "-short",
    "-o",
];
/// These name what does not run.
const LEAVES_OUT: [&str; 5] = [
    "--exclude",
    "--ignore",
    "--deselect",
    "--skip",
    "--testPathIgnorePatterns",
];
/// Options that change nothing about the tests, but the next word belongs to them.
const TAKES_WORD: [&str; 14] = [
    "--reporter",
    "--reporters",
    "--test-reporter",
    "--color",
    "--colour",
    "--tb",
    "--max-workers",
    "--maxWorkers",
    "--jobs",
    "-j",
    "-n",
    "--target-dir",
    "--outputFile",
    "--logger",
];

/// What the words after the name of the runner limit it to. Other options do not matter.
fn limits_of(words: &[String]) -> BTreeMap<String, BTreeSet<String>> {
    let mut limits: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut words = words.iter().peekable();
    while let Some(word) = words.next() {
        if word.contains(['>', '<']) {
            // `> out.txt`, but not `2>&1` or `>out.txt`
            if word.ends_with(['>', '<']) {
                words.next();
            }
            continue;
        }
        if !word.starts_with('-') {
            let is_noise = matches!(word.as_str(), "run" | "./..." | "." | "./")
                || word.bytes().all(|b| b.is_ascii_digit());
            if !is_noise {
                let names = limits.entry(String::new()).or_default();
                names.insert(word.clone());
            }
            continue;
        }
        let (name, own) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (word.as_str(), None),
        };
        if NARROWS_ALONE.contains(&name) {
            limits.entry(name.to_string()).or_default();
        } else if NARROWS.contains(&name) || LEAVES_OUT.contains(&name) {
            let value = own.or_else(|| words.next().cloned()).unwrap_or_default();
            let name = if name == "-p" { "--package" } else { name };
            limits.entry(name.to_string()).or_default().insert(value);
        } else if TAKES_WORD.contains(&name) && own.is_none() {
            words.next_if(|next| !next.starts_with('-'));
        }
    }
    limits
}

const JS: &str = "js";
const PYTHON: &str = "python";
/// Tests in a browser are not among those that `npm test` runs.
const E2E: &str = "e2e";

fn test_of(program: &str, words: &[String]) -> Option<TestTarget> {
    // Only lists or explains the tests.
    const NO_RUN: [&str; 8] = [
        "--list",
        "--listTests",
        "--collect-only",
        "--co",
        "--no-run",
        "--help",
        "-h",
        "--version",
    ];
    if words.iter().any(|word| NO_RUN.contains(&word.as_str())) {
        return None;
    }
    let sub = words.get(1).map(String::as_str).unwrap_or_default();
    let is_test = |name: &str| name == "test" || name == "tests" || name.starts_with("test:");
    // How many words name the runner; the rest limits what runs.
    let (family, named): (&'static str, usize) = match program {
        "cargo" => match words
            .iter()
            .position(|w| w == "test" || w == "nextest" || w == "t")
        {
            Some(at) if words[1..at].iter().all(|w| w.starts_with(['+', '-'])) => ("rust", at + 1),
            _ => return None,
        },
        "npm" | "pnpm" | "yarn" | "bun" => match sub {
            "test" | "t" | "tst" => (JS, 2),
            "run" | "run-script" if words.get(2).is_some_and(|name| is_test(name)) => (JS, 3),
            _ if program != "npm" && is_test(sub) => (JS, 2),
            _ => return None,
        },
        "node" | "deno" if words.iter().any(|w| w == "--test") || sub == "test" => (JS, 2),
        "jest" | "vitest" | "mocha" | "ava" | "karma" | "tap" => (JS, 1),
        "playwright" | "cypress" if matches!(sub, "test" | "run") => (E2E, 2),
        "ng" if sub == "test" => (JS, 2),
        "pytest" | "py.test" | "unittest" | "tox" | "nox" => (PYTHON, 1),
        "go" if sub == "test" => ("go", 2),
        "dotnet" if sub == "test" => ("dotnet", 2),
        "mvn" | "mvnw" | "gradle" | "gradlew" | "sbt"
            if words
                .iter()
                .any(|w| matches!(w.as_str(), "test" | "verify" | "check")) =>
        {
            ("jvm", 1)
        }
        "phpunit" | "pest" => ("php", 1),
        "php" if sub == "artisan" && words.get(2).is_some_and(|w| w == "test") => ("php", 3),
        "composer" if is_test(sub) => ("php", 2),
        "rspec" | "minitest" => ("ruby", 1),
        "rake" | "rails" if is_test(sub) || sub == "spec" => ("ruby", 2),
        "ctest" => ("cpp", 1),
        "swift" if sub == "test" => ("swift", 2),
        "flutter" | "dart" if sub == "test" => ("dart", 2),
        "mix" if sub == "test" => ("elixir", 2),
        "zig" if sub == "test" => ("zig", 2),
        "make" | "just" | "task" if is_test(sub) || sub == "check" => ("task", 2),
        "python" | "python3" | "py" if sub.ends_with("manage.py") => {
            if words.get(2).is_none_or(|w| w != "test") {
                return None;
            }
            (PYTHON, 3)
        }
        "node" | "deno" | "tsx" | "ts-node" if is_test_file(sub) => (JS, 1),
        "python" | "python3" | "py" if is_test_file(sub) => (PYTHON, 1),
        "bash" | "sh" | "zsh" if is_test_file(sub) => ("script", 1),
        _ if is_test_file(&words[0]) => ("script", 0),
        _ => return None,
    };
    let mut rest = words[named.min(words.len())..].to_vec();
    if program == "node" || program == "deno" {
        // Here it is the name of the runner.
        rest.retain(|word| word != "--test");
    }
    let mut limits = limits_of(&rest);
    // `go test` and `go test .` test one folder, `go test ./...` all of them.
    if family == "go" && !limits.contains_key("") && !rest.iter().any(|word| word == "./...") {
        limits.insert(String::new(), BTreeSet::from([".".to_string()]));
    }
    // `test:unit` says nothing about `test:e2e`, nor `make check` about `make test`.
    let has_names = matches!(
        program,
        "npm" | "pnpm" | "yarn" | "bun" | "composer" | "rake" | "rails" | "make" | "just" | "task"
    );
    let name = words[..named.min(words.len())].last();
    let name =
        name.filter(|name| has_names && !["test", "tests", "t", "tst"].contains(&name.as_str()));
    if let Some(name) = name {
        limits.insert("target".to_string(), BTreeSet::from([name.clone()]));
    }
    Some(TestTarget {
        family: family.to_string(),
        limits,
    })
}

/// `run_tests.sh`, `tests/test_cart.py`, `cart.test.mjs`
fn is_test_file(word: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let Some((stem, end)) = name.rsplit_once('.') else {
        return false;
    };
    ["sh", "ps1", "bat", "cmd", "py", "js", "mjs", "cjs", "ts"].contains(&end)
        && stem
            .split(['_', '-', '.'])
            .any(|part| matches!(part.to_ascii_lowercase().as_str(), "test" | "tests"))
}

/// The result in the words of the test runner, for a command line that hides its exit code:
/// `3 passed, 1 failed`, `# fail 0`, `test result: ok`. [`TestStatus::Unverified`] when unsure.
fn read_summary(output: &str) -> TestStatus {
    let mut passed = false;
    for line in output.lines().rev().take(60) {
        let lower = line.to_ascii_lowercase();
        let words: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let number = |at: Option<usize>| -> Option<u64> { words.get(at?)?.parse().ok() };
        // "4 passed, 1 error in 0.30s" of pytest; "3 errors" of a linter is not about tests.
        let counts = |wanted: &[&str]| {
            words.iter().enumerate().any(|(at, word)| {
                wanted.contains(word) && number(at.checked_sub(1)).is_some_and(|n| n > 0)
            })
        };
        let is_total = counts(&["passed", "failed", "skipped"])
            || line.starts_with("==")
            || lower.contains(" error in ")
            || lower.contains(" errors in ");
        let cargo = lower.trim_start().strip_prefix("error: ");
        let cargo_failed = cargo.is_some_and(|rest| {
            rest.starts_with("test failed")
                || rest.contains(" target") && rest.trim_end().ends_with("failed:")
        });
        if cargo_failed || is_total && counts(&["error", "errors"]) {
            return TestStatus::Failed;
        }
        for (at, word) in words.iter().enumerate() {
            let before = number(at.checked_sub(1));
            // `# fail 0`, `failures: 2`; "0 failed" counts the number before the word.
            let count = before.or_else(|| {
                (words.len() <= 3 || line.trim_start().starts_with(['#', 'ℹ']))
                    .then(|| number(Some(at + 1)))
                    .flatten()
            });
            match *word {
                "failed" | "failing" | "fail" | "failures" if count.is_some_and(|n| n > 0) => {
                    return TestStatus::Failed;
                }
                "passed" | "passing" | "pass" if count.is_some_and(|n| n > 0) => passed = true,
                _ => {}
            }
        }
        if lower.contains("test result: failed") {
            return TestStatus::Failed;
        }
    }
    if passed {
        TestStatus::Passed
    } else {
        TestStatus::Unverified
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(runs: &[(&str, i32)]) -> TestReport {
        let mut all = TestRuns::default();
        for (command, code) in runs {
            all.note(command, Some(*code), "", "C:\\work\\shop");
        }
        all.report()
    }

    fn status(runs: &[(&str, i32)]) -> TestStatus {
        after(runs).status
    }

    #[test]
    fn the_exit_code_decides_and_not_what_the_agent_says() {
        assert_eq!(status(&[]), TestStatus::Unverified);
        assert_eq!(status(&[("npm test", 1)]), TestStatus::Failed);
        assert_eq!(status(&[("npm test", 0)]), TestStatus::Passed);
        assert_eq!(
            status(&[("npm test", 1), ("npm test", 0)]),
            TestStatus::Passed
        );
        assert_eq!(
            status(&[("npm test", 0), ("npm test", 1)]),
            TestStatus::Failed
        );
        let report = after(&[("cargo test -p shop", 0), ("npm  test", 1)]);
        assert_eq!(report.runs[0].command, "npm test");
        assert_eq!(report.runs[0].exit_code, Some(1));
    }

    #[test]
    fn commands_that_are_no_tests_say_nothing() {
        for command in [
            "ls -la tests",
            "cat cart.test.js",
            "git status",
            "npm run build",
            "npm install",
            "cargo build",
            "cargo test --no-run",
            "grep -rn \"npm test\" .",
            "echo 'cargo test'",
            "pytest --collect-only",
            "git commit -m \"test && npm test\"",
        ] {
            assert_eq!(status(&[(command, 1)]), TestStatus::Unverified, "{command}");
            assert!(after(&[(command, 0)]).runs.is_empty(), "{command}");
        }
    }

    #[test]
    fn tests_are_recognised_in_the_ways_agents_write_them() {
        for command in [
            "cargo test --workspace --locked",
            "cargo +nightly test",
            "cargo nextest run",
            "npm run test:unit",
            "yarn test",
            "npx vitest run",
            "CI=1 npx jest",
            "pnpm exec playwright test",
            "node --test",
            "node cart.test.js",
            "python -m pytest -q",
            "python3 -m unittest",
            "uv run pytest tests",
            "python manage.py test",
            "go test ./...",
            "./gradlew test",
            "./run_tests.sh",
            "make test",
            "timeout 60 npm test 2>&1",
            "bash -lc \"npm test\"",
            "cmd /c npm test",
            "cd app && npm test",
            "powershell.exe -Command 'npm test'",
        ] {
            assert_eq!(status(&[(command, 1)]), TestStatus::Failed, "{command}");
            assert_eq!(status(&[(command, 0)]), TestStatus::Passed, "{command}");
        }
    }

    #[test]
    fn a_hidden_exit_code_is_no_proof() {
        for command in [
            "npm test | tail -5",
            "npm test || true",
            "npm test; echo done",
            "npm test 2>&1 | tee log.txt",
        ] {
            assert_eq!(status(&[(command, 0)]), TestStatus::Unverified, "{command}");
        }
        assert_eq!(
            status(&[("set -o pipefail; npm test | tail -5", 1)]),
            TestStatus::Failed
        );
        // What the runner printed can still tell.
        for (output, expected) in [
            ("Tests: 1 failed, 4 passed, 5 total", TestStatus::Failed),
            ("===== 5 passed in 0.12s =====", TestStatus::Passed),
            (
                "test result: ok. 12 passed; 0 failed; 0 ignored",
                TestStatus::Passed,
            ),
            ("ℹ pass 84\nℹ fail 0", TestStatus::Passed),
            ("# pass 3\n# fail 1", TestStatus::Failed),
            ("done", TestStatus::Unverified),
        ] {
            let mut runs = TestRuns::default();
            runs.note("npm test | tail -5", Some(0), output, "");
            assert_eq!(runs.report().status, expected, "{output}");
        }
    }

    #[test]
    fn a_narrow_pass_does_not_close_a_wider_failure() {
        assert_eq!(
            status(&[("cargo test", 101), ("cargo test -p shop", 0)]),
            TestStatus::Failed
        );
        for (failed, passed) in [
            ("cargo test -p shop cart", "cargo test --workspace"),
            ("npm test -- cart", "npm test"),
            ("npm test", "npx vitest run"),
            ("npm test", "npm test -- --verbose"),
            ("cd app && npm test", "npm test"),
            ("npm test", "cd /c/work/shop && npm test"),
            ("pytest tests/test_cart.py", "pytest tests/"),
            (
                "pytest tests/test_cart.py::test_total",
                "pytest tests/test_cart.py -x",
            ),
            ("pytest", "pytest -ra"),
            ("go test ./...", "go test -count=1 ./..."),
            ("go test ./cart", "go test ./cart/..."),
            ("npm test", "npm test > out.txt"),
            ("npm test", "npx jest --reporter dot"),
            ("npm run test:unit", "npm run test:unit -- --silent"),
            ("cd crates/a && cargo test", "cargo test --workspace"),
            ("cargo test -p a", "cargo test -p a -p b"),
            (
                "cargo test --exclude a --exclude b",
                "cargo test --exclude a",
            ),
        ] {
            let runs = [(failed, 1), (passed, 0)];
            assert_eq!(status(&runs), TestStatus::Passed, "{failed} / {passed}");
        }
        for (failed, passed) in [
            ("pytest tests/", "pytest tests/test_cart.py"),
            ("pytest tests/a.py tests/b.py", "pytest tests/a.py"),
            ("pytest tests/cart.py", "pytest tests/car"),
            ("pytest", "pytest -k cart"),
            ("pytest", "pytest --lf"),
            ("cargo test -p a -p b", "cargo test -p b"),
            (
                "cargo test --exclude a",
                "cargo test --exclude a --exclude b",
            ),
            ("node --test", "node --test cart.test.js"),
            ("npm test", "npx cypress run"),
            ("npx playwright test", "npm test"),
            ("npx playwright test", "npx playwright test a.spec.ts"),
            ("make test", "make check"),
            ("task test:e2e", "task test:unit"),
            ("npm run test:unit", "npm run test:unit -- cart"),
            ("flutter test", "flutter test test/a_test.dart"),
            ("npm test", "cd app && npm test"),
            ("go test ./...", "go test ."),
            ("npm test", "npm test > out.log 2>&1 &"),
            ("cargo test a && cargo test b", "cargo test b"),
        ] {
            let runs = [(failed, 1), (passed, 0)];
            assert_eq!(status(&runs), TestStatus::Failed, "{failed} / {passed}");
        }
        // Another part of the repository, or another language.
        assert_eq!(
            status(&[("cd a && npm test", 1), ("cd b && npm test", 0)]),
            TestStatus::Failed
        );
        assert_eq!(
            status(&[("pytest", 1), ("npm test", 0)]),
            TestStatus::Failed
        );
    }

    #[test]
    fn a_line_with_other_commands_fails_only_when_a_test_did() {
        let end = |command: &str, code: i32, output: &str| {
            let mut runs = TestRuns::default();
            runs.note(command, Some(code), output, "");
            runs.report().status
        };
        let ok = "test result: ok. 12 passed; 0 failed";
        for command in ["cargo test && cargo clippy", "cargo build && cargo test"] {
            assert_eq!(end(command, 101, ok), TestStatus::Passed, "{command}");
            assert_eq!(
                end(command, 101, "error"),
                TestStatus::Unverified,
                "{command}"
            );
            assert_eq!(end(command, 0, ""), TestStatus::Passed, "{command}");
        }
        for command in [
            "cd app && CI=1 npm test && echo ok",
            "npm run build; npm test",
            "npm test && cargo test",
        ] {
            assert_eq!(end(command, 1, ""), TestStatus::Failed, "{command}");
        }
        assert_eq!(
            end("npm run fast || npm test", 0, ""),
            TestStatus::Unverified
        );

        // A build that fails before the test does not repair the test, two runs that pass do.
        let mut runs = TestRuns::default();
        runs.note("npm test && cargo test", Some(1), "", "");
        runs.note("npm run build && npm test", Some(2), "no such file", "");
        assert_eq!(runs.report().status, TestStatus::Failed);
        runs.note("npm test", Some(0), "", "");
        assert_eq!(runs.report().status, TestStatus::Failed);
        let mut both = TestRuns::default();
        both.note("cd app\nnpm test && cargo test", Some(1), "", "/work/app");
        let both = both.report().runs.remove(0);
        assert!(!runs.have_passed(&both), "it ran in another folder");
        let mut both = TestRuns::default();
        both.note("export CI=1\nnpm test && cargo test", Some(1), "", "");
        let both = both.report().runs.remove(0);
        assert!(!runs.have_passed(&both));
        runs.note("cargo test", Some(0), "", "");
        assert_eq!(runs.report().status, TestStatus::Passed);
        assert!(runs.have_passed(&both));
        let stored = serde_json::to_string(&both).unwrap();
        assert!(runs.have_passed(&serde_json::from_str(&stored).unwrap()));
    }

    #[test]
    fn a_hidden_exit_code_is_read_from_the_words_of_the_runner() {
        for (output, wanted) in [
            ("==== 4 passed, 1 error in 0.30s ====", TestStatus::Failed),
            ("4 passed, 2 errors", TestStatus::Failed),
            ("1 error in 0.12s", TestStatus::Failed),
            (
                "test result: ok. 12 passed; 0 failed\nerror: 1 target failed:\n    `-p a --lib`",
                TestStatus::Failed,
            ),
            (
                "4 passed\n3 problems (3 errors, 0 warnings)",
                TestStatus::Passed,
            ),
            (
                "test handles_2_errors ... ok\ntest result: ok. 1 passed; 0 failed",
                TestStatus::Passed,
            ),
            ("4 passed, 0 errors", TestStatus::Passed),
        ] {
            assert_eq!(read_summary(output), wanted, "{output}");
        }
    }

    #[test]
    fn a_test_that_did_not_run_proves_nothing_and_later_changes_undo_a_pass() {
        let mut runs = TestRuns::default();
        runs.note("npm test", None, "", "");
        assert_eq!(runs.report().status, TestStatus::Unverified);
        runs.note("npm test", Some(1), "", "");
        runs.note("npm test", None, "", "");
        assert_eq!(runs.report().status, TestStatus::Failed);
        runs.files_changed();
        assert_eq!(runs.report().status, TestStatus::Failed);
        runs.note("npm test", Some(0), "", "");
        assert_eq!(runs.report().status, TestStatus::Passed);
        runs.files_changed();
        let report = runs.report();
        assert_eq!(report.status, TestStatus::Unverified);
        assert!(report.changed_since);
    }
}
