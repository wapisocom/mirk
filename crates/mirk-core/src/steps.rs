//! What the tools do for an answer, step by step.

use crate::file_changes::Sight;
use crate::restore::FilesNote;
use serde::{Deserialize, Serialize};

/// So many steps of an answer are kept with their words. The others are only counted.
pub const LISTED_STEPS: u32 = 2_000;
/// The characters of a title in the list. The opened step has all of them.
const LISTED_TITLE: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Command,
    Read,
    Edit,
    Delete,
    Search,
    Web,
    Helper,
    Tool,
    /// Stands for all the work of a tool that does not report its steps. It is not counted.
    Unseen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Running,
    Done,
    Failed,
    /// The person, a rule or the tool itself did not allow it.
    Refused,
    /// It goes on beside the answer.
    Background,
    /// Nobody saw its end.
    Unfinished,
}

/// One step, as the list shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnStep {
    /// Its place in the answer, from 1.
    pub seq: u32,
    /// The step of the helper that did it.
    pub parent: Option<u32>,
    /// Whose step it was, e.g. "Step 2 of 3 · Write the tests · GPT-5.5".
    pub who: String,
    pub kind: StepKind,
    pub title: String,
    /// The one file that it changed, as git names it.
    pub path: Option<String>,
    pub state: StepState,
    pub exit_code: Option<i32>,
    /// From its begin to its end. `None`: not over, or nobody saw both.
    pub ms: Option<u64>,
}

impl TurnStep {
    pub fn for_the_list(mut self) -> Self {
        if let Some((at, _)) = self.title.char_indices().nth(LISTED_TITLE) {
            self.title.truncate(at);
            self.title.push('…');
        }
        self
    }
}

/// The numbers at an answer. `task` leads to its steps and files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnswerWork {
    pub task: String,
    #[serde(default)]
    pub steps: u32,
    #[serde(default)]
    pub commands: u32,
    #[serde(default)]
    pub failed: u32,
    /// A tool that does not report its steps did a part of it.
    #[serde(default)]
    pub unseen: bool,
    #[serde(default)]
    pub files: u32,
    #[serde(default)]
    pub sight: Sight,
    /// This is no answer: Mirk itself wrote the files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_mirk: Option<Box<FilesNote>>,
}

impl AnswerWork {
    /// For the answer of this task. The store fills in the numbers.
    pub fn of(task: &str) -> Self {
        Self {
            task: task.to_string(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_without_new_fields_is_still_read() {
        let work: AnswerWork = serde_json::from_str(r#"{"task":"t"}"#).unwrap();
        assert_eq!(work, AnswerWork::of("t"));
        assert_eq!(work.sight, Sight::None);
    }

    #[test]
    fn a_long_title_is_cut_for_the_list() {
        let step = |title: String| TurnStep {
            seq: 1,
            parent: None,
            who: "Opus".to_string(),
            kind: StepKind::Command,
            title,
            path: None,
            state: StepState::Done,
            exit_code: Some(0),
            ms: None,
        };
        let short = "ş".repeat(LISTED_TITLE);
        assert_eq!(step(short.clone()).for_the_list().title, short);
        let long = step(format!("{short}ğ")).for_the_list();
        assert_eq!(long.title, format!("{short}…"));
    }
}
