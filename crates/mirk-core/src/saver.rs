//! What Mirk does to spend fewer tokens on the same work.

use crate::router::{ArbiterMode, RoutingMode, TaskCategory};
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

/// Up to this many changed lines, passed tests are enough for [`TokenSaver::Strong`].
const SMALL_CHANGE_LINES: usize = 40;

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

    /// Whether a change can do without the Judge, because its tests passed and it is small.
    pub fn trusts_the_tests(
        self,
        mode: ArbiterMode,
        category: TaskCategory,
        changed_lines: usize,
        tests_passed: bool,
    ) -> bool {
        self == Self::Strong
            && mode == ArbiterMode::Auto
            && category != TaskCategory::SecurityAudit
            && tests_passed
            && (1..=SMALL_CHANGE_LINES).contains(&changed_lines)
    }

    /// Whether what the Judge found is worth another round of the model and of the Judge. Remarks
    /// of low weight are shown to the person all the same.
    pub fn is_worth_a_rework<'a>(
        self,
        verdict: &str,
        severities: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let mut severities = severities.into_iter().peekable();
        self == Self::Off
            || verdict == "needs_changes"
            || severities.peek().is_none()
            || severities.any(|severity| severity != "low")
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
        // Nothing is known of how serious it is.
        assert!(on("advisory", &[]));
        assert!(TokenSaver::Off.is_worth_a_rework("advisory", ["low"]));
    }

    #[test]
    fn only_strong_trusts_the_tests_and_never_for_security() {
        let trusts = |saver: TokenSaver, mode, category, lines, passed| {
            saver.trusts_the_tests(mode, category, lines, passed)
        };
        let (auto, code) = (ArbiterMode::Auto, TaskCategory::ComplexCode);
        assert!(trusts(TokenSaver::Strong, auto, code, 40, true));
        assert!(!trusts(TokenSaver::On, auto, code, 40, true));
        assert!(!trusts(TokenSaver::Strong, auto, code, 41, true));
        assert!(!trusts(TokenSaver::Strong, auto, code, 40, false));
        assert!(!trusts(TokenSaver::Strong, auto, code, 0, true));
        assert!(!trusts(
            TokenSaver::Strong,
            ArbiterMode::Always,
            code,
            9,
            true
        ));
        let security = TaskCategory::SecurityAudit;
        assert!(!trusts(TokenSaver::Strong, auto, security, 9, true));
    }
}
