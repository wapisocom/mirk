//! The task list an agent keeps for itself while it works, as the person sees it: what is done,
//! what runs now and what comes next. Every tool tells it in its own way.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
}

impl StepStatus {
    /// The words of all tools. `None`: the step is no longer on the list.
    pub fn from_tool(word: &str) -> Option<Self> {
        match word {
            "in_progress" | "inProgress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "deleted" | "cancelled" => None,
            _ => Some(Self::Pending),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    /// The tool's own name for the step, when it changes steps one by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: String,
    pub status: StepStatus,
}

/// What a tool tells about its list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanNews {
    All(Vec<PlanStep>),
    Added(PlanStep),
    Changed {
        id: String,
        title: Option<String>,
        /// `Some(None)` takes the step off the list.
        status: Option<Option<StepStatus>>,
    },
    /// The step that runs is done, and the next one begins.
    Next,
    /// Steps by their place on the list, from 1.
    Marked {
        done: Vec<usize>,
        start: Option<usize>,
    },
    /// The work is over: the step that ran is done.
    Over,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPlan {
    pub steps: Vec<PlanStep>,
    /// Who keeps the list.
    #[serde(default)]
    pub model_name: String,
    /// The turn that changed it last.
    #[serde(default)]
    pub task_id: String,
    /// The session of the tool that has this list. Another one counts its steps from 1 again.
    #[serde(default)]
    pub session: String,
}

const MAX_STEPS: usize = 200;
const MAX_TITLE: usize = 300;

impl AgentPlan {
    fn is_over(&self) -> bool {
        let mut steps = self.steps.iter();
        steps.all(|step| step.status == StepStatus::Completed)
    }

    fn end_running(&mut self) {
        for step in &mut self.steps {
            if step.status == StepStatus::InProgress {
                step.status = StepStatus::Completed;
            }
        }
    }

    /// `session`: whose news it is. Returns whether anything is different now.
    pub fn apply(&mut self, session: &str, news: PlanNews) -> bool {
        let before = self.steps.clone();
        if self.session != session {
            if !matches!(news, PlanNews::All(_) | PlanNews::Added(_)) {
                return false;
            }
            self.steps.clear();
            self.session = session.to_string();
        }
        match news {
            PlanNews::All(steps) => self.steps = steps,
            PlanNews::Added(step) => {
                // A list that is finished makes room for the next one.
                if self.is_over() {
                    self.steps.clear();
                }
                self.steps
                    .retain(|old| old.id.is_none() || old.id != step.id);
                self.steps.push(step);
            }
            PlanNews::Changed { id, title, status } => {
                let known = self
                    .steps
                    .iter()
                    .position(|step| step.id.as_deref() == Some(id.as_str()));
                let Some(at) = known else { return false };
                if let Some(title) = title {
                    self.steps[at].title = title;
                }
                match status {
                    Some(Some(status)) => self.steps[at].status = status,
                    Some(None) => {
                        self.steps.remove(at);
                    }
                    None => {}
                }
            }
            PlanNews::Next => {
                self.end_running();
                let mut steps = self.steps.iter_mut();
                if let Some(next) = steps.find(|step| step.status == StepStatus::Pending) {
                    next.status = StepStatus::InProgress;
                }
            }
            PlanNews::Marked { done, start } => {
                let done = done.into_iter().map(|at| (at, StepStatus::Completed));
                let start = start.map(|at| (at, StepStatus::InProgress));
                for (at, status) in done.chain(start) {
                    if let Some(step) = at.checked_sub(1).and_then(|at| self.steps.get_mut(at)) {
                        step.status = status;
                    }
                }
            }
            PlanNews::Over => self.end_running(),
        }
        self.steps.retain(|step| !step.title.trim().is_empty());
        self.steps.truncate(MAX_STEPS);
        for step in &mut self.steps {
            if step.title.chars().count() > MAX_TITLE {
                step.title = step.title.chars().take(MAX_TITLE).chain(['…']).collect();
            }
        }
        self.steps != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, status: StepStatus) -> PlanStep {
        PlanStep {
            id: Some(id.into()),
            title: format!("Step {id}"),
            status,
        }
    }

    fn change(id: &str, status: &str) -> PlanNews {
        PlanNews::Changed {
            id: id.into(),
            title: None,
            status: Some(StepStatus::from_tool(status)),
        }
    }

    fn view(plan: &AgentPlan) -> Vec<(&str, StepStatus)> {
        let steps = plan.steps.iter();
        steps.map(|s| (s.title.as_str(), s.status)).collect()
    }

    #[test]
    fn steps_change_one_by_one() {
        use StepStatus::*;
        let mut plan = AgentPlan::default();
        for id in ["1", "2", "3"] {
            assert!(plan.apply("a", PlanNews::Added(step(id, Pending))));
        }
        assert!(plan.apply("a", change("1", "completed")));
        assert!(plan.apply("a", change("2", "in_progress")));
        assert!(!plan.apply("a", change("2", "in_progress")), "nothing new");
        assert!(plan.apply("a", change("3", "deleted")));
        assert!(
            !plan.apply("a", change("9", "completed")),
            "not on the list"
        );
        let shown = [("Step 1", Completed), ("Step 2", InProgress)];
        assert_eq!(view(&plan), shown);
        // More work for the same list, and then a new list.
        plan.apply("a", PlanNews::Added(step("4", Pending)));
        assert_eq!(plan.steps.len(), 3);
        for id in ["2", "4"] {
            plan.apply("a", change(id, "completed"));
        }
        plan.apply("a", PlanNews::Added(step("5", Pending)));
        assert_eq!(view(&plan), [("Step 5", Pending)]);
        // Another session has steps with the same names.
        assert!(!plan.apply("b", change("5", "completed")));
        assert!(plan.apply("b", PlanNews::Added(step("1", Pending))));
        assert_eq!(view(&plan), [("Step 1", Pending)]);
    }

    #[test]
    fn a_list_goes_on_step_by_step() {
        use StepStatus::*;
        let mut plan = AgentPlan::default();
        assert!(!plan.apply("a", PlanNews::Next), "there is no list");
        let steps = ["1", "2", "3", "4"].map(|id| step(id, Pending));
        plan.apply("a", PlanNews::All(steps.to_vec()));
        let looks = |plan: &AgentPlan| plan.steps.iter().map(|s| s.status).collect::<Vec<_>>();
        plan.apply("a", PlanNews::Next);
        plan.apply("a", PlanNews::Next);
        assert_eq!(looks(&plan), [Completed, InProgress, Pending, Pending]);
        let marked = PlanNews::Marked {
            done: vec![2, 3, 0, 99],
            start: Some(4),
        };
        assert!(plan.apply("a", marked));
        assert_eq!(looks(&plan), [Completed, Completed, Completed, InProgress]);
        assert!(!plan.apply("b", PlanNews::Over), "the list of another one");
        assert!(plan.apply("a", PlanNews::Over));
        assert_eq!(looks(&plan), [Completed; 4]);
        assert!(!plan.apply("a", PlanNews::Next), "nothing is left");
    }

    #[test]
    fn a_whole_list_replaces_the_old_one() {
        let mut plan = AgentPlan::default();
        let long = PlanStep {
            id: None,
            title: "ş".repeat(MAX_TITLE + 5),
            status: StepStatus::Pending,
        };
        let empty = PlanStep {
            title: " ".into(),
            ..long.clone()
        };
        assert!(plan.apply("a", PlanNews::All(vec![long, empty])));
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].title.chars().count(), MAX_TITLE + 1);
        assert!(plan.apply("a", PlanNews::All(vec![])));
    }
}
