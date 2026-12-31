//! What Mirk does to spend fewer tokens on the same work.

use crate::router::{ArbiterMode, RoutingMode, TaskCategory};
use crate::test_runs::{ChangedFile, TestStatus};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSaver {
    /// The tools work as they would without Mirk.
    Off,
    /// Leaves out only what does not make an answer better.
    #[default]
    On,
    /// Also prefers cheaper models, short answers and fewer reviews.
    Strong,
}

/// Up to this many changed lines, passed tests can take the place of the Judge.
const SMALL_CHANGE_LINES: usize = 40;

/// What follows an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Nothing,
    Judge,
    /// A test failed. The model that did the work corrects that before anybody looks at it.
    BackToTheWorker,
    TestsDecide,
}

/// What is known of an answer when it is done.
#[derive(Debug, Clone, Copy)]
pub struct Checked<'a> {
    pub mode: ArbiterMode,
    /// Several models worked on it one after the other.
    pub is_relay: bool,
    /// Morse checks its own work.
    pub is_by_morse: bool,
    /// See [`is_about_security`].
    pub is_security: bool,
    /// See [`should_invoke_arbiter`](crate::should_invoke_arbiter).
    pub wants_judge: bool,
    pub changed: &'a [ChangedFile<'a>],
    pub tests: TestStatus,
    /// See [`TestRuns::covers_change`](crate::TestRuns::covers_change).
    pub is_proven: bool,
    /// All that fails has failed like this before, see [`had_failed`](crate::had_failed).
    pub failed_before: bool,
    /// A test failed after the last change, see [`TestRuns::still_fail`](crate::TestRuns::still_fail).
    pub still_fails: bool,
    /// Once a failed test went back to the worker: whether files were changed for it.
    pub correction: Option<bool>,
}

fn is_small(changed: &[ChangedFile<'_>]) -> bool {
    let lines = |file: &ChangedFile<'_>| file.added + file.removed;
    // Of a file without counted lines, such as a picture, nobody knows how much is different.
    let is_known = |file: &ChangedFile<'_>| !file.is_deleted && lines(file) > 0;
    (1..=SMALL_CHANGE_LINES).contains(&changed.iter().map(lines).sum())
        && changed.iter().all(is_known)
}

/// Whether the Judge has to look at an answer whatever its tests say. `task` is the kind of the
/// earlier work that the message goes on with. A false alarm only costs a review.
pub fn is_about_security(
    category: TaskCategory,
    task: Option<TaskCategory>,
    changed: &[ChangedFile<'_>],
) -> bool {
    let is_risky = |file: &ChangedFile<'_>| {
        has_risky_word(&file.path.to_lowercase())
            || file.lines().any(|line| {
                let line = line[1..].to_lowercase();
                has_risky_word(&line) || has_risky_call(&line)
            })
    };
    category == TaskCategory::SecurityAudit
        || !changed.is_empty() && task == Some(TaskCategory::SecurityAudit)
        || changed.iter().any(is_risky)
}

fn has_risky_word(text: &str) -> bool {
    const WORDS: [&str; 12] = [
        "auth",
        "login",
        "password",
        "passwd",
        "crypt",
        "secret",
        "token",
        "session",
        "permission",
        "payment",
        ".env",
        // Here stood one of these before Mirk took it out.
        "[redacted",
    ];
    WORDS.iter().any(|word| text.contains(word))
}

/// A line that runs text as a program, or puts a database query together from pieces.
fn has_risky_call(line: &str) -> bool {
    const CALLS: [&str; 10] = [
        "eval(",
        "exec(",
        "execsync(",
        "execfile(",
        "execfilesync(",
        "os.system(",
        "popen(",
        "shell=true",
        "child_process",
        "innerhtml",
    ];
    const QUERIES: [(&str, &str); 4] = [
        ("select ", " from "),
        ("insert into ", ""),
        ("update ", " set "),
        ("delete from ", ""),
    ];
    let bare: String = line.split_whitespace().collect();
    let is_query = |(start, rest): &(&str, &str)| line.contains(start) && line.contains(rest);
    CALLS.iter().any(|call| bare.contains(call))
        || QUERIES.iter().any(is_query) && line.contains(['+', '%', '{', '$', '|'])
}

impl TokenSaver {
    /// How much of a chat a tool may keep before it sums it up by itself. Every step of the tool
    /// reads all of it again, so this is most of what a long chat costs. Much smaller does not save
    /// more: the summaries, and reading files again after them, then cost more than they spare.
    pub const CONTEXT_WINDOW: u64 = 200_000;

    pub fn context_window(self) -> Option<u64> {
        (self != Self::Off).then_some(Self::CONTEXT_WINDOW)
    }

    /// The person's own choice of a mode always counts.
    pub fn routing_mode(self, chosen: Option<RoutingMode>) -> RoutingMode {
        chosen.unwrap_or(match self {
            Self::Strong => RoutingMode::EconomyUltraToken,
            _ => RoutingMode::Balanced,
        })
    }

    /// What follows an answer. In doubt it is the Judge, so nobody without tests loses the review.
    pub fn next_check(self, seen: &Checked<'_>) -> Check {
        let otherwise = match seen.wants_judge {
            true => Check::Judge,
            false => Check::Nothing,
        };
        let failed = !seen.changed.is_empty() && seen.tests == TestStatus::Failed;
        let trusts_the_tests = seen.tests == TestStatus::Passed
            && is_small(seen.changed)
            && (seen.is_proven || self == Self::Strong);
        match seen.mode {
            ArbiterMode::Off => Check::Nothing,
            ArbiterMode::Always => Check::Judge,
            ArbiterMode::Auto if seen.is_relay => Check::Judge,
            ArbiterMode::Auto if seen.is_by_morse => Check::Nothing,
            ArbiterMode::Auto if seen.is_security => Check::Judge,
            ArbiterMode::Auto if self == Self::Off => otherwise,
            ArbiterMode::Auto if failed && seen.correction.is_none() && !seen.failed_before => {
                Check::BackToTheWorker
            }
            // It is known what is wrong, and one more round did not help.
            ArbiterMode::Auto
                if failed
                    && seen.still_fails
                    && seen.correction == Some(true)
                    && !seen.failed_before =>
            {
                Check::Nothing
            }
            ArbiterMode::Auto if trusts_the_tests => Check::TestsDecide,
            ArbiterMode::Auto => otherwise,
        }
    }

    /// Whether what the Judge found is worth another round of the model and of the Judge. Remarks
    /// of low weight are shown to the person all the same, and without any remark the model would
    /// only guess what to change.
    pub fn is_worth_a_rework<'a>(
        self,
        verdict: &str,
        severities: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let mut severities = severities.into_iter().peekable();
        self == Self::Off
            || severities.peek().is_some()
                && (verdict == "needs_changes" || severities.any(|severity| severity != "low"))
    }

    /// Goes with every message.
    pub fn note(self) -> Option<&'static str> {
        (self == Self::Strong).then_some(
            "[Mirk token saver] Answer briefly, in the user's language. Read only the parts of \
             files you need, and do not print code that is already in the files.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remarks_of_low_weight_are_not_worth_a_rework() {
        let on = |verdict, found: &[&'static str]| {
            TokenSaver::On.is_worth_a_rework(verdict, found.iter().copied())
        };
        assert!(!on("advisory", &["low", "low"]));
        assert!(on("advisory", &["low", "medium"]));
        assert!(on("needs_changes", &["low"]));
        assert!(!on("advisory", &[]));
        assert!(!on("needs_changes", &[]));
        assert!(TokenSaver::Off.is_worth_a_rework("advisory", ["low"]));
        assert!(TokenSaver::Off.is_worth_a_rework("advisory", []));
    }

    fn file<'a>(path: &'a str, added: usize, removed: usize) -> ChangedFile<'a> {
        ChangedFile {
            path,
            added,
            removed,
            is_exact: true,
            ..Default::default()
        }
    }

    /// A small change whose tests passed and show that it works.
    fn proven<'a>(changed: &'a [ChangedFile<'a>]) -> Checked<'a> {
        Checked {
            mode: ArbiterMode::Auto,
            is_relay: false,
            is_by_morse: false,
            is_security: false,
            wants_judge: true,
            changed,
            tests: TestStatus::Passed,
            is_proven: true,
            failed_before: false,
            still_fails: false,
            correction: None,
        }
    }

    #[test]
    fn tests_take_the_place_of_the_judge_only_for_a_small_change_that_they_cover() {
        let changed = [file("cart.py", 20, 10), file("tests/test_cart.py", 10, 0)];
        let seen = proven(&changed);
        let on = |seen: Checked<'_>| TokenSaver::On.next_check(&seen);
        assert_eq!(on(seen), Check::TestsDecide);
        let mode = |mode| Checked { mode, ..seen };
        assert_eq!(on(mode(ArbiterMode::Off)), Check::Nothing);
        assert_eq!(on(mode(ArbiterMode::Always)), Check::Judge);
        for (is_relay, is_by_morse, is_security, wanted) in [
            (true, false, false, Check::Judge),
            (true, true, false, Check::Judge),
            (false, true, false, Check::Nothing),
            (false, true, true, Check::Nothing),
            (false, false, true, Check::Judge),
        ] {
            let seen = Checked {
                is_relay,
                is_by_morse,
                is_security,
                ..seen
            };
            assert_eq!(on(seen), wanted, "{seen:?}");
            let mode = ArbiterMode::Off;
            assert_eq!(on(Checked { mode, ..seen }), Check::Nothing);
        }

        let unsure = Checked {
            is_proven: false,
            ..seen
        };
        assert_eq!(on(unsure), Check::Judge);
        assert_eq!(TokenSaver::Strong.next_check(&unsure), Check::TestsDecide);
        assert_eq!(TokenSaver::Off.next_check(&seen), Check::Judge);
        for saver in [TokenSaver::Off, TokenSaver::On, TokenSaver::Strong] {
            let untested = Checked {
                tests: TestStatus::Unverified,
                is_proven: false,
                ..seen
            };
            assert_eq!(saver.next_check(&untested), Check::Judge, "{saver:?}");
            let question = Checked {
                wants_judge: false,
                changed: &[],
                ..untested
            };
            assert_eq!(saver.next_check(&question), Check::Nothing, "{saver:?}");
        }
    }

    #[test]
    fn a_large_change_or_one_that_nobody_can_count_keeps_the_judge() {
        let gone = ChangedFile {
            is_deleted: true,
            ..file("old.py", 0, 3)
        };
        for (changed, wanted) in [
            (vec![file("cart.py", 30, 10)], Check::TestsDecide),
            (vec![file("cart.py", 30, 11)], Check::Judge),
            (vec![file("a.py", 30, 0), file("b.py", 0, 11)], Check::Judge),
            (
                vec![file("cart.py", 3, 1), file("a.png", 0, 0)],
                Check::Judge,
            ),
            (vec![file("cart.py", 3, 1), gone], Check::Judge),
        ] {
            for saver in [TokenSaver::On, TokenSaver::Strong] {
                assert_eq!(saver.next_check(&proven(&changed)), wanted, "{changed:?}");
            }
        }
    }

    #[test]
    fn a_failed_test_goes_back_to_the_worker_once() {
        let changed = [file("cart.py", 300, 0)];
        let failed = Checked {
            tests: TestStatus::Failed,
            is_proven: false,
            ..proven(&changed)
        };
        let on = |seen: Checked<'_>| TokenSaver::On.next_check(&seen);
        assert_eq!(on(failed), Check::BackToTheWorker);
        assert_eq!(TokenSaver::Off.next_check(&failed), Check::Judge);
        let old = Checked {
            failed_before: true,
            ..failed
        };
        assert_eq!(on(old), Check::Judge);
        let security = Checked {
            is_security: true,
            ..failed
        };
        assert_eq!(on(security), Check::Judge);
        // Somebody only asked how the tests are doing.
        let question = Checked {
            changed: &[],
            wants_judge: false,
            ..failed
        };
        assert_eq!(on(question), Check::Nothing);

        for (correction, tests, still_fails, wanted) in [
            (true, TestStatus::Failed, true, Check::Nothing),
            // Nobody ran the test again.
            (true, TestStatus::Failed, false, Check::Judge),
            // The worker says that it is not its fault, which somebody else has to judge.
            (false, TestStatus::Failed, true, Check::Judge),
            (true, TestStatus::Passed, false, Check::Judge),
            (true, TestStatus::Unverified, false, Check::Judge),
        ] {
            let seen = Checked {
                correction: Some(correction),
                tests,
                still_fails,
                ..failed
            };
            assert_eq!(on(seen), wanted, "{correction} {tests:?} {still_fails}");
        }
        // It corrected what was new, and only what always fails is left.
        let only_the_old = Checked {
            correction: Some(true),
            still_fails: true,
            failed_before: true,
            ..failed
        };
        assert_eq!(on(only_the_old), Check::Judge);
    }

    #[test]
    fn security_is_seen_in_the_task_the_path_and_the_changed_lines() {
        use TaskCategory::{ComplexCode, SecurityAudit};
        let plain = [file("src/cart.py", 1, 0)];
        assert!(is_about_security(SecurityAudit, None, &[]));
        assert!(!is_about_security(ComplexCode, None, &plain));
        assert!(is_about_security(ComplexCode, Some(SecurityAudit), &plain));
        // "Thanks" after such work changes nothing.
        assert!(!is_about_security(ComplexCode, Some(SecurityAudit), &[]));
        for path in [
            "app/Login.py",
            "src\\auth\\user.py",
            "payments.go",
            ".env.local",
        ] {
            let changed = [file(path, 1, 0)];
            assert!(is_about_security(ComplexCode, None, &changed), "{path}");
        }
        let line = |line: &str| {
            let diff = format!("@@ -1,2 +1,2 @@\n     total = 0\n{line}\n");
            let mut changed = file("src/routes.py", 1, 0);
            changed.diff = &diff;
            is_about_security(ComplexCode, None, &[changed])
        };
        for risky in [
            "+    user.password = value",
            "-    check_permission(user)",
            "+    key = \"[REDACTED_SECRET]\"",
            "+    subprocess.run(command, shell = True)",
            "+    eval(text)",
            "+const out = execSync(`git log ${name}`);",
            "+import { exec } from 'child_process';",
            "+  box.innerHTML = name;",
            "+    query = \"SELECT * FROM users WHERE id = \" + id",
            "+    cursor.execute(f\"DELETE FROM users WHERE id = {id}\")",
        ] {
            assert!(line(risky), "{risky}");
        }
        for harmless in [
            "+    total += price",
            "+    rows = db.run(\"SELECT * FROM users WHERE id = ?\", id)",
            "+    render(text)  # one from the list + more",
            "     user.password = value",
        ] {
            assert!(!line(harmless), "{harmless}");
        }
    }
}
