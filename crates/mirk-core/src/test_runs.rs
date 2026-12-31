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
    /// Files changed after it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_old: bool,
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
        self.failures().next()
    }

    pub fn failures(&self) -> impl Iterator<Item = &TestRunSummary> {
        let runs = self.runs.iter();
        runs.filter(|run| run.status == TestStatus::Failed)
    }

    /// Whether `later` fails here already, in the same way. What passed in one of the `newer`
    /// reports was repaired in between.
    fn has_failed_like(&self, later: &TestRunSummary, newer: &[&Self]) -> bool {
        let is_open = |old: &&TestRunSummary| {
            let mut newer = newer.iter();
            !newer.any(|report| report.last_result(old) == Some(true))
        };
        let has_failed = |target: &TestTarget| {
            self.failures().filter(is_open).any(|old| {
                let codes = old.exit_code.zip(later.exit_code);
                // A narrower run may have left out what failed then.
                codes.is_none_or(|(old, new)| old == new)
                    && old.targets.iter().any(|old| target.covers(old))
            })
        };
        !later.targets.is_empty() && later.targets.iter().all(has_failed)
    }

    /// Whether what `run` tested was right at the end, by the newest run of it here. `None`: it was
    /// not tested.
    pub fn last_result(&self, run: &TestRunSummary) -> Option<bool> {
        if run.targets.is_empty() {
            return None;
        }
        // What changed after a good run may have broken it.
        let is_good = |run: &TestRunSummary| {
            run.status == TestStatus::Passed && !run.is_old && !self.changed_since
        };
        let last = |asked: &TestTarget| {
            let has_result = |run: &&TestRunSummary| run.status != TestStatus::Unverified;
            let runs = self.runs.iter().filter(has_result);
            let about: Vec<(&TestTarget, bool)> = runs
                .flat_map(|run| run.targets.iter().map(move |target| (target, is_good(run))))
                .filter(|(target, _)| target.covers(asked))
                .collect();
            // A later run takes the place of those it covers, so the narrowest is the newest.
            let is_newest = |one: &TestTarget| about.iter().all(|(other, _)| other.covers(one));
            let newest = about.iter().find(|(one, _)| is_newest(one));
            newest.map(|(_, passed)| *passed)
        };
        let results: Option<Vec<bool>> = run.targets.iter().map(last).collect();
        results.map(|results| results.iter().all(|passed| *passed))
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
            let when = match run.is_old {
                true => ", before the last change of a file",
                false => "",
            };
            lines.push(format!("- {}: {end}{when}", run.command));
        }
        if self.changed_since {
            lines.push("Files were changed after the last passing run.".into());
        }
        lines.join("\n")
    }
}

/// Whether `run` failed in the same way when it last ran for an earlier answer. `earlier`: what was
/// tested then, the newest first.
pub fn had_failed<'a>(
    run: &TestRunSummary,
    earlier: impl IntoIterator<Item = &'a TestReport>,
) -> bool {
    let mut newer: Vec<&TestReport> = Vec::new();
    for report in earlier {
        if report.has_failed_like(run, &newer) {
            return true;
        }
        if report.last_result(run).is_some() {
            return false;
        }
        newer.push(report);
    }
    false
}

#[derive(Debug, Clone)]
struct Run {
    summary: TestRunSummary,
    /// More than one for `npm test && cargo test`.
    what: Vec<TestTarget>,
    /// Its output names a number of passed tests.
    counted: bool,
    stale: bool,
}

/// A file that a turn changed.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChangedFile<'a> {
    /// From the folder of the turn: `src/a.rs`, or `../docs/a.md` beside it.
    pub path: &'a str,
    pub added: usize,
    pub removed: usize,
    /// Also when nobody can tell whether it is still there.
    pub is_deleted: bool,
    /// The lines are all of this turn. Otherwise earlier work that is not committed may be among them.
    pub is_exact: bool,
    /// What `git diff` writes from the first `@@` on.
    pub diff: &'a str,
}

impl<'a> ChangedFile<'a> {
    /// The lines that went and came, with their `-` or `+`.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &'a str> {
        let lines = self.diff.lines();
        lines.filter(|line| line.starts_with(['-', '+']))
    }

    /// Whether it takes a test away or keeps one from running.
    fn weakens_tests(&self, is_test: bool) -> bool {
        let has = |mark: char, words: &[&str]| {
            let mut lines = self.lines().filter(|line| line.starts_with(mark));
            lines.any(|line| {
                let line = line.to_ascii_lowercase();
                words.iter().any(|word| line.contains(word))
            })
        };
        if is_test {
            let off = ["skip", "ignore", "xfail", ".only("];
            self.removed > 0 || self.is_deleted || has('+', &off)
        } else {
            // Tests may stand in the same file as the code.
            has('-', &["assert", "#[test]"]) || has('+', &["#[ignore"])
        }
    }
}

/// A changed file as a run may have looked at it.
struct Seen<'a> {
    file: &'a ChangedFile<'a>,
    full_path: String,
    /// What can test it.
    families: &'static [&'static str],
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

    /// Where it ran, in a turn that works in `folder`.
    fn place(&self, folder: &str) -> String {
        let to = self.limits.get("cd").and_then(|to| to.first());
        full_path(folder, to.map_or(".", String::as_str))
    }

    /// Whether it ran all tests that there are for the kind, the folder and the package of the file,
    /// or those that it names.
    fn is_about(&self, seen: &Seen<'_>, folder: &str) -> bool {
        let (folders, ..) = parts_of(seen.file.path);
        seen.families.contains(&self.family.as_str())
            && is_within(&seen.full_path, &self.place(folder))
            && self.limits.iter().all(|(kind, names)| match kind.as_str() {
                "" | "cd" => true,
                "--package" => names.iter().any(|name| folders.contains(&name.as_str())),
                _ => false,
            })
    }

    /// Whether this changed test file was part of it.
    fn includes(&self, test: &Seen<'_>, folder: &str) -> bool {
        let place = self.place(folder);
        let is_named = |name: &String| is_within(&test.full_path, &full_path(&place, name));
        let mut names = self.limits.get("").into_iter().flatten();
        self.is_about(test, folder) && (!self.limits.contains_key("") || names.any(is_named))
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
    /// What failed before any file was changed. `None`: none was changed yet.
    red_at_first: Option<Vec<TestTarget>>,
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
        if !only_reads(command, 0) {
            // No tool tells which files a command changes.
            self.first_change();
        }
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
        // Of several in one line, nobody knows whose tests were counted.
        let counted = what.len() == 1 && read_summary(output) == TestStatus::Passed;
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
                is_old: false,
            },
            what,
            counted,
            stale: false,
        });
        true
    }

    /// Files changed and no test ran after it: earlier passes no longer count, failures stay.
    pub fn files_changed(&mut self) {
        self.first_change();
        for run in &mut self.runs {
            run.stale = true;
        }
    }

    /// Files were changed, and nobody knows whether before or after a test: its failure may be the
    /// agent's own.
    pub fn first_change_unseen(&mut self) {
        self.red_at_first.get_or_insert_default();
    }

    fn first_change(&mut self) {
        if self.red_at_first.is_none() {
            let failed = self.runs.iter().filter(|run| {
                let code = run.summary.exit_code;
                // With these codes the program itself could not be started. And of several in one
                // line, nobody knows which one failed.
                run.summary.status == TestStatus::Failed
                    && !matches!(code, Some(126 | 127 | 9009))
                    && run.what.len() == 1
            });
            self.red_at_first = Some(failed.flat_map(|run| run.what.clone()).collect());
        }
    }

    /// Whether a run that came after the last change has failed.
    pub fn still_fail(&self) -> bool {
        let mut runs = self.runs.iter();
        runs.any(|run| !run.stale && run.summary.status == TestStatus::Failed)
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

    /// Whether the tests show that this change does what it is for. That all of them pass only shows
    /// that nothing else broke: one must have failed before the first change, or be new. `folder` is
    /// where the turn works. In doubt it is no.
    pub fn covers_change(&self, changed: &[ChangedFile<'_>], folder: &str) -> bool {
        if self.report().status != TestStatus::Passed {
            return false;
        }
        let (mut code, mut tests) = (Vec::new(), Vec::new());
        for file in changed {
            let seen = Seen {
                file,
                full_path: full_path(folder, file.path),
                families: families_of(file.path),
            };
            let is_test = is_test_path(file.path);
            if is_document(file.path) {
                continue;
            }
            if !file.is_exact
                || seen.families.is_empty()
                || is_test_settings(file.path)
                || file.weakens_tests(is_test)
            {
                return false;
            }
            match is_test {
                true => tests.push(seen),
                false => code.push(seen),
            }
        }
        let shows = |run: &Run, target: &TestTarget, file: &Seen<'_>| {
            let included = || tests.iter().filter(|test| target.includes(test, folder));
            let is_new = |test: &Seen<'_>| test.file.added > 0 && holds_tests(test.file.path);
            let is_narrow = target.limits.contains_key("");
            let mut red = self.red_at_first.iter().flatten();
            target.is_about(file, folder)
                && (!is_narrow || code.len() == 1 && included().next().is_some())
                && (red.any(|red| target.covers(red)) || run.counted && included().any(is_new))
        };
        let is_covered = |file: &Seen<'_>| {
            let mut runs = self.runs.iter();
            runs.any(|run| run.what.iter().any(|target| shows(run, target, file)))
        };
        !code.is_empty() && code.iter().all(is_covered)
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
        let is_good = |run: &Run| !run.stale && run.summary.status == TestStatus::Passed;
        let has_good = self.runs.iter().any(is_good);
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
            is_old: run.stale,
            ..run.summary.clone()
        };
        let mut runs: Vec<TestRunSummary> = self.runs.iter().map(summary).collect();
        runs.sort_by_key(|run| run.status != TestStatus::Failed);
        runs.truncate(MAX_RUNS_SHOWN);
        TestReport {
            status,
            runs,
            changed_since: status == TestStatus::Unverified
                && stale
                && has(TestStatus::Passed)
                && !has_good,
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

/// Whether a command line surely changes no file of the project. In doubt it is no.
fn only_reads(line: &str, depth: usize) -> bool {
    const READS: [&str; 36] = [
        "cd",
        "pushd",
        "popd",
        "set-location",
        "ls",
        "dir",
        "tree",
        "cat",
        "type",
        "head",
        "tail",
        "nl",
        "wc",
        "stat",
        "file",
        "grep",
        "egrep",
        "rg",
        "findstr",
        "pwd",
        "echo",
        "which",
        "where",
        "true",
        "sleep",
        "printf",
        "clear",
        "cls",
        // Only for the commands after it.
        "export",
        "set",
        "get-content",
        "get-childitem",
        "get-location",
        "select-string",
        "select-object",
        "measure-object",
    ];
    let (parts, _) = split_line(line);
    parts.iter().all(|(_, words)| {
        let to_a_file = |(at, word): (usize, &String)| {
            let is_stream = word.rsplit_once(">&").is_some_and(|(_, to)| {
                !to.is_empty() && to.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            });
            let to = match word.ends_with('>') {
                true => words.get(at + 1).unwrap_or(word),
                false => word,
            };
            word.contains('>') && !is_stream && !to.ends_with("/dev/null") && !to.ends_with("$null")
        };
        if words.iter().enumerate().any(to_a_file) {
            return false;
        }
        let words = without_wrappers(words);
        let Some(program) = words.first().map(|word| program_name(word)) else {
            return true;
        };
        if let Some(script) = shell_script(&program, words) {
            return depth < 3 && only_reads(&script, depth + 1);
        }
        let sub = words.get(1).map(String::as_str).unwrap_or_default();
        READS.contains(&program.as_str())
            || match program.as_str() {
                "git" => matches!(
                    sub,
                    "status" | "diff" | "log" | "show" | "blame" | "ls-files"
                ),
                "sed" => sub == "-n",
                // `.venv/bin/activate`
                "source" | "." => parts_of(sub).1.eq_ignore_ascii_case("activate"),
                "find" => !words.iter().any(|word| {
                    ["-delete", "-exec", "-execdir", "-ok", "-fprint"].contains(&word.as_str())
                }),
                // It brings what the project already names.
                "npm" | "pnpm" | "yarn" | "bun" => {
                    sub == "ci" || matches!(sub, "install" | "i") && words.len() == 2
                }
                _ => matches!(sub, "--version" | "-v" | "-V") && words.len() == 2,
            }
            || test_of(&program, words).is_some()
    })
}

fn same_folder(to: &str, folder: &str) -> bool {
    to == "." || (!folder.is_empty() && plain_path(to) == plain_path(folder))
}

fn plain_path(path: &str) -> String {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    let path = path.trim_end_matches('/').to_string();
    // Git Bash writes `C:\work` as `/c/work`.
    match path.as_bytes() {
        [b'/', drive, b'/', ..] if drive.is_ascii_alphabetic() => {
            format!("{}:{}", *drive as char, &path[2..])
        }
        _ => path,
    }
}

/// `path` as seen from `folder`, only for comparing: `../app` and `C:\work\app` can be the same.
fn full_path(folder: &str, path: &str) -> String {
    let is_full = path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':');
    let path = match is_full {
        true => plain_path(path),
        false => format!("{}/{}", plain_path(folder), plain_path(path)),
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    parts.join("/")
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

/// The words of a name: `CartTest.php` and `test_cart.py` have `test` among them, `latest.ts` has not.
fn words_of(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut was_small = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || c.is_uppercase() && was_small {
            words.push(String::new());
        }
        if let (true, Some(word)) = (c.is_alphanumeric(), words.last_mut()) {
            word.extend(c.to_lowercase());
        }
        was_small = c.is_lowercase();
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The folders of a path, the name of the file and its ending.
fn parts_of(path: &str) -> (Vec<&str>, &str, &str) {
    let mut folders: Vec<&str> = path.split(['/', '\\']).collect();
    let file = folders.pop().unwrap_or_default();
    let (name, end) = file.rsplit_once('.').unwrap_or((file, ""));
    (folders, name, end)
}

/// The families of the runners that can test this file. Empty: none that is known.
fn families_of(path: &str) -> &'static [&'static str] {
    let (_, _, end) = parts_of(path);
    match end {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" => {
            let is_browser =
                |word: &String| ["e2e", "cypress", "playwright"].contains(&word.as_str());
            match words_of(path).iter().any(is_browser) {
                true => &[E2E],
                false => &[JS, E2E],
            }
        }
        "rs" => &["rust"],
        "py" => &[PYTHON],
        "go" => &["go"],
        "cs" => &["dotnet"],
        "php" => &["php"],
        "rb" => &["ruby"],
        "swift" => &["swift"],
        "dart" => &["dart"],
        "ex" | "exs" => &["elixir"],
        "c" | "cc" | "cpp" | "h" | "hpp" => &["cpp"],
        _ => &[],
    }
}

/// Not `.txt`: `requirements.txt` and `CMakeLists.txt` are none.
fn is_document(path: &str) -> bool {
    let end = parts_of(path).2.to_ascii_lowercase();
    matches!(&*end, "md" | "markdown" | "rst" | "adoc")
}

fn is_test_word(word: Option<&String>) -> bool {
    word.is_some_and(|word| ["test", "tests", "spec", "specs"].contains(&word.as_str()))
}

/// `cart_test.go`, `cart.spec.ts`, `CartTests.cs`, `test_cart.py`; but `test_runs.rs` is code.
fn is_named_as_test(path: &str) -> bool {
    let (_, name, end) = parts_of(path);
    let words = words_of(name);
    let may_begin = ["py", "rb", "js", "mjs", "cjs", "ts"].contains(&end);
    is_test_word(words.last()) || may_begin && is_test_word(words.first())
}

/// A test, or what lies beside the tests to help them.
fn is_test_path(path: &str) -> bool {
    let (folders, ..) = parts_of(path);
    let mut folders = folders.into_iter();
    is_named_as_test(path) || folders.any(|folder| is_test_word(words_of(folder).last()))
}

/// A file whose tests a runner finds, and not a helper such as `tests/tools.py`.
fn holds_tests(path: &str) -> bool {
    let (folders, _, end) = parts_of(path);
    let folder = folders.last().copied().unwrap_or_default();
    is_named_as_test(path) || folder == "__tests__" || folder == "tests" && end == "rs"
}

/// Decides which tests run and how: `conftest.py`, `jest.config.js`, `tests/setup.ts`.
fn is_test_settings(path: &str) -> bool {
    const NAMES: [&str; 10] = [
        "config",
        "conf",
        "setup",
        "conftest",
        "setuptests",
        "noxfile",
        "mix",
        "test_helper",
        "spec_helper",
        "rails_helper",
    ];
    let name = parts_of(path).1.to_ascii_lowercase();
    let last = name.rsplit('.').next().unwrap_or_default();
    NAMES.contains(&last)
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

    const SHOP: &str = "C:\\work\\shop";
    const EDIT: (&str, i32, &str) = ("", 0, "");
    const NEW_TEST: &str = "@@ -4,0 +5,2 @@\n+def test_empty():\n+    assert total([]) == 0";

    fn runs(steps: &[(&str, i32, &str)]) -> TestRuns {
        let mut runs = TestRuns::default();
        for step in steps {
            match *step {
                EDIT => runs.files_changed(),
                (command, code, output) => {
                    assert!(runs.note(command, Some(code), output, SHOP), "{command}");
                }
            }
        }
        runs
    }

    fn file<'a>(path: &'a str, diff: &'a str) -> ChangedFile<'a> {
        let count = |mark: char| diff.lines().filter(|line| line.starts_with(mark)).count();
        ChangedFile {
            path,
            added: count('+'),
            removed: count('-'),
            is_deleted: false,
            is_exact: true,
            diff,
        }
    }

    fn code(path: &str) -> ChangedFile<'_> {
        file(path, "@@ -1 +1 @@\n-    total = 1\n+    total = 0")
    }

    #[test]
    fn a_test_that_was_red_before_the_change_and_passes_now_covers_it() {
        let covers = |steps: &[(&str, i32, &str)], path: &str| {
            runs(steps).covers_change(&[code(path)], SHOP)
        };
        let red = ("pytest", 1, "");
        let green = ("pytest", 0, "5 passed in 0.10s");
        assert!(covers(&[red, EDIT, green], "cart.py"));
        assert!(covers(&[red, EDIT, EDIT, red, EDIT, green], "cart.py"));
        let one_red = ("pytest tests/test_cart.py", 1, "");
        assert!(covers(&[one_red, EDIT, green], "cart.py"));

        for steps in [
            &[][..],
            &[green],
            &[EDIT, green],
            // The change itself broke it.
            &[EDIT, red, EDIT, green],
            &[green, EDIT, red, EDIT, green],
            // It was right again before anything was changed.
            &[red, green, EDIT, green],
            // Not looked at since the last change.
            &[red, EDIT, green, EDIT],
            // There was no such program.
            &[("pytest", 127, ""), EDIT, green],
            // Another test was red.
            &[("npm test", 1, ""), EDIT, green, ("npm test", 0, "")],
            &[
                ("npm test && pytest", 1, ""),
                EDIT,
                ("npm test && pytest", 0, ""),
            ],
            &[red, EDIT, green, ("npm test", 1, "")],
        ] {
            assert!(!covers(steps, "cart.py"), "{steps:?}");
        }
    }

    #[test]
    fn what_a_command_changed_before_the_test_is_not_red_at_first() {
        let covers = |first: &[&str], unseen: bool| {
            let mut runs = TestRuns::default();
            for command in first {
                runs.note(command, Some(0), "", SHOP);
            }
            runs.note("pytest", Some(1), "", SHOP);
            if unseen {
                runs.first_change_unseen();
            }
            runs.files_changed();
            runs.note("pytest", Some(0), "5 passed in 0.10s", SHOP);
            runs.covers_change(&[code("cart.py")], SHOP)
        };
        assert!(covers(&[], false));
        assert!(!covers(&[], true));
        for command in [
            "ls -la && cat cart.py | head -20",
            "cd shop; git status 2>&1",
            "rg -n total src 2>/dev/null",
            "bash -lc \"sed -n '1,40p' cart.py\"",
            "find . -name '*.py'",
            "npm install",
            "node --version",
            "source .venv/bin/activate",
            "export CI=1",
            "set -o pipefail; ls | head",
        ] {
            assert!(covers(&[command], false), "{command}");
        }
        for command in [
            "sed -i 's/1/2/' cart.py",
            "cat > cart.py <<'EOF'\ntotal = 1\nEOF",
            "echo 'total = 1' >> cart.py",
            "python fix.py",
            "powershell -Command \"Set-Content cart.py 'total = 1'\"",
            "git checkout main -- cart.py",
            "find . -name '*.orig' -delete",
            "npm install left-pad",
            "source setup.sh",
            "printf 'total = 1' > cart.py",
        ] {
            assert!(!covers(&[command], false), "{command}");
        }
        // Red before the command that changed it.
        let steps = [("pytest", 1), ("sed -i 's/1/2/' cart.py", 0), ("pytest", 0)];
        let mut runs = TestRuns::default();
        for (command, code) in steps {
            runs.note(command, Some(code), "", SHOP);
        }
        runs.first_change_unseen();
        assert!(runs.covers_change(&[code("cart.py")], SHOP));
    }

    #[test]
    fn the_judge_reads_when_a_test_failed() {
        let steps = [("npm test", 1, ""), EDIT, ("pytest", 2, "")];
        let text = runs(&steps).report().for_judge();
        assert_eq!(
            text,
            "- npm test: FAILED (exit code 1), before the last change of a file\n\
             - pytest: FAILED (exit code 2)"
        );
        for (code, last) in [(0, "passed"), (1, "FAILED (exit code 1)")] {
            let report =
                runs(&[("npm test", 0, ""), EDIT, ("npm test -- cart", code, "")]).report();
            let text = report.for_judge();
            assert!(text.contains(&format!("cart: {last}")), "{text}");
            let old = "npm test: passed, before the last change of a file";
            assert!(text.contains(old), "{text}");
            assert!(!text.contains("after the last passing run"), "{text}");
        }
        let changed = runs(&[("npm test", 0, ""), EDIT]).report();
        assert!(changed.for_judge().contains("after the last passing run"));
    }

    #[test]
    fn new_lines_in_a_test_that_ran_cover_a_change() {
        let covers = |command: &str, output: &str, files: &[ChangedFile<'_>]| {
            runs(&[EDIT, (command, 0, output)]).covers_change(files, SHOP)
        };
        let ok = "5 passed in 0.10s";
        let new_test = file("tests/test_cart.py", NEW_TEST);
        let both = [code("cart.py"), new_test];
        assert!(covers("pytest", ok, &both));
        assert!(covers("pytest tests/", ok, &both));
        assert!(covers("pytest tests/test_cart.py -q", ok, &both));
        let readme = file("README.md", "@@ -1 +1 @@\n-old\n+new");
        assert!(covers("pytest", ok, &[both[0], both[1], readme]));
        let shipping = code("shipping.py");
        assert!(covers("pytest", ok, &[both[0], both[1], shipping]));

        for (command, output) in [
            ("pytest", ""),
            ("pytest", "no tests ran in 0.01s"),
            ("pytest -k cart", ok),
            ("pytest --ignore tests/slow", ok),
            ("pytest tests/test_shipping.py", ok),
            ("pytest tests/test_cart.py::test_total", ok),
            ("cd ui && pytest", ok),
            ("make test", ok),
            ("npm test", ok),
            ("npm test && pytest", ok),
        ] {
            assert!(!covers(command, output, &both), "{command} {output}");
        }
        let two = [both[0], both[1], shipping];
        assert!(!covers("pytest tests/test_cart.py", ok, &two));

        let weaker = file("tests/test_cart.py", "@@ -1 +1 @@\n-assert a\n+assert b");
        let skipped = file("tests/test_cart.py", "@@ -1,0 +2 @@\n+@pytest.mark.skip");
        for other in [
            weaker,
            skipped,
            file("tests/conftest.py", NEW_TEST),
            file("tests/tools.py", NEW_TEST),
            file("package.json", NEW_TEST),
            ChangedFile {
                is_exact: false,
                ..new_test
            },
            ChangedFile {
                is_deleted: true,
                ..new_test
            },
        ] {
            assert!(!covers("pytest", ok, &[both[0], other]), "{other:?}");
        }
        assert!(
            !covers("pytest", ok, &[new_test, readme]),
            "no code changed"
        );
        assert!(
            !covers("pytest", ok, &[both[0], readme]),
            "a green suite alone"
        );
        // The name of a test says nothing about what is new in the code.
        assert!(!covers("pytest tests/test_cart.py", ok, &[both[0]]));
    }

    #[test]
    fn a_run_covers_only_the_folder_and_the_package_it_was_for() {
        let covers = |command: &str, path: &str| {
            runs(&[(command, 1, ""), EDIT, (command, 0, "")]).covers_change(&[code(path)], SHOP)
        };
        for (command, path) in [
            ("cd app && npm test", "app/src/cart.ts"),
            ("cd app && npm test", "app\\src\\cart.ts"),
            ("cd ./app/ && npm test", "app/src/cart.ts"),
            ("cd C:\\work\\shop\\app; npm test", "app/src/cart.ts"),
            ("cd /c/Work/shop/app && npm test", "app\\src\\cart.ts"),
            ("cd .. && npm test", "app/src/cart.ts"),
            ("cd ../lib && npm test", "../lib/cart.ts"),
            ("cargo test -p cart", "crates/cart/src/lib.rs"),
            ("cargo test -p cart -p ship", "crates\\ship\\src\\lib.rs"),
            ("cargo test --workspace", "crates/ship/src/test_runs.rs"),
            ("npx playwright test", "src/cart.vue"),
            ("go test ./...", "cart/cart.go"),
        ] {
            assert!(covers(command, path), "{command} {path}");
        }
        for (command, path) in [
            ("cd app && npm test", "application/cart.ts"),
            ("cd app && npm test", "../app/cart.ts"),
            ("npm test", "../lib/cart.ts"),
            ("cd / && npm test", "app/src/cart.ts"),
            ("npm run test:unit", "src/cart.ts"),
            ("cargo test -p cart", "crates/ship/src/lib.rs"),
            // The folder of the project has this name, which says nothing about the package.
            ("cargo test -p shop", "crates/ship/src/lib.rs"),
            ("cargo test --exclude ship", "crates/cart/src/lib.rs"),
            ("make test", "src/cart.c"),
            ("npm test", "src/cart.css"),
        ] {
            assert!(!covers(command, path), "{command} {path}");
        }
        // Tests that stand beside the code they test.
        let rust = |diff: &str| {
            let steps = [("cargo test", 101, ""), EDIT, ("cargo test", 0, "")];
            runs(&steps).covers_change(&[file("src/cart.rs", diff)], SHOP)
        };
        assert!(rust("@@ -1 +1 @@\n-    a + b\n+    a - b"));
        assert!(!rust(
            "@@ -1 +1 @@\n-        assert_eq!(sum(), 3);\n+    a - b"
        ));
        assert!(!rust("@@ -1,0 +2 @@\n+    #[ignore]"));
    }

    #[test]
    fn test_files_are_known_by_their_name_or_their_folder() {
        for path in [
            "tests/tools.py",
            "src/__tests__/cart.js",
            "Shop.Tests\\Helper.cs",
            "test_cart.py",
            "cart_test.go",
            "src/cart.spec.ts",
            "CartTest.php",
            "src/cart/tests.rs",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "src/latest.ts",
            "src/contest.py",
            "src/test_runs.rs",
            "src/test-runner/run.ts",
            "src/Testimonials.tsx",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn an_old_failure_is_told_from_a_new_one() {
        let ends = |command: &str, code: i32| after(&[(command, code)]);
        // The newest first.
        let is_old = |now: &TestReport, earlier: &[TestReport]| {
            let mut failures = now.failures().peekable();
            failures.peek().is_some() && failures.all(|run| had_failed(run, earlier))
        };
        let red = ends("npm test", 1);
        // As stored with the answer.
        let stored = serde_json::to_string(&red).unwrap();
        let stored: TestReport = serde_json::from_str(&stored).unwrap();
        for (now, earlier) in [
            (red.clone(), vec![red.clone()]),
            (ends("npx jest --silent", 1), vec![red.clone()]),
            (red.clone(), vec![ends("npm test -- cart", 1)]),
            (red.clone(), vec![stored]),
            // The report between them says nothing about it.
            (red.clone(), vec![ends("npm test -- cart", 0), red.clone()]),
            (
                red.clone(),
                vec![ends("pytest", 0), after(&[]), red.clone()],
            ),
        ] {
            assert!(is_old(&now, &earlier), "{now:?} {earlier:?}");
        }
        for (now, earlier) in [
            (red.clone(), vec![ends("npm test", 0)]),
            (red.clone(), vec![after(&[])]),
            (red.clone(), vec![]),
            (ends("npm test", 0), vec![red.clone()]),
            (ends("npm test", 2), vec![red.clone()]),
            (ends("npm test -- cart", 1), vec![red.clone()]),
            (ends("pytest", 1), vec![red.clone()]),
            (after(&[("npm test", 1), ("pytest", 1)]), vec![red.clone()]),
            // It was right again in between.
            (red.clone(), vec![ends("npm test", 0), red.clone()]),
            (
                red.clone(),
                vec![ends("npm test -- cart", 0), ends("npm test -- cart", 1)],
            ),
        ] {
            assert!(!is_old(&now, &earlier), "{now:?} {earlier:?}");
        }
    }

    #[test]
    fn an_older_report_tells_how_the_same_tests_ended() {
        let asked = |command: &str| after(&[(command, 1)]).runs.remove(0);
        let npm = asked("npm test");
        assert_eq!(after(&[("npm test", 0)]).last_result(&npm), Some(true));
        assert_eq!(after(&[("npm test", 1)]).last_result(&npm), Some(false));
        assert_eq!(after(&[("npx vitest", 0)]).last_result(&npm), Some(true));
        let cart = asked("npm test -- cart");
        assert_eq!(after(&[("npm test", 0)]).last_result(&cart), Some(true));
        for (runs, wanted) in [
            (["npm test", "npm test -- cart"], [Some(false), Some(true)]),
            (["npm test -- cart", "pytest"], [None, Some(false)]),
        ] {
            let report = after(&[(runs[0], 1), (runs[1], 0)]);
            assert_eq!(report.status, TestStatus::Failed);
            let results = [&npm, &cart].map(|run| report.last_result(run));
            assert_eq!(results, wanted, "{runs:?}");
        }
        let part = runs(&[("npm test", 0, ""), EDIT, ("npm test -- cart", 0, "")]).report();
        let results = [&npm, &cart].map(|run| part.last_result(run));
        assert_eq!(results, [Some(false), Some(true)]);
        let newer = after(&[("npm test", 0), ("npm test -- cart", 1)]);
        assert_eq!(newer.last_result(&cart), Some(false));
        let two = asked("npm test && pytest");
        assert_eq!(after(&[("npm test", 0)]).last_result(&two), None);
        let all = after(&[("npm test", 0), ("pytest", 0)]);
        assert_eq!(all.last_result(&two), Some(true));

        // Nobody can tell.
        assert_eq!(after(&[]).last_result(&npm), None);
        assert_eq!(after(&[("pytest", 0)]).last_result(&npm), None);
        // It was good, and nobody looked again after the last change.
        for steps in [
            &[("npm test", 0, ""), EDIT][..],
            &[("npm test", 0, ""), EDIT, ("pytest", 1, "")],
        ] {
            let report = runs(steps).report();
            assert_eq!(report.last_result(&npm), Some(false), "{steps:?}");
            let stored = serde_json::to_string(&report).unwrap();
            let stored: TestReport = serde_json::from_str(&stored).unwrap();
            assert_eq!(stored, report);
        }
        let without_targets = TestRunSummary {
            targets: Vec::new(),
            ..npm
        };
        let passed = after(&[("npm test", 0)]);
        assert_eq!(passed.last_result(&without_targets), None);
    }
}
