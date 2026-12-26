//! What a running answer has shown so far. Stop, or an error, must not take away what the person
//! has already read.

use super::*;
use mirk_store::PipelineStepSummary;

const STOPPED: &str = "You stopped this answer. Files may already have been changed.";

/// By session of the chat.
#[derive(Default)]
pub(crate) struct Drafts(Mutex<HashMap<String, Draft>>);

#[derive(Clone, Default)]
pub(crate) struct Draft {
    task_id: String,
    thread_id: String,
    model_slug: String,
    model_name: String,
    effort: String,
    /// Passes or relay steps that are done, or the whole answer while a Judge reads it.
    finished: String,
    /// Finished steps of a relay, and the one that runs now.
    steps: Vec<PipelineStepSummary>,
    running_step: Option<PipelineStepSummary>,
    /// See [`Draft::is_reworked`].
    reworked: bool,
    text: String,
    /// The tool showed that it has the message: it wrote, did something or asked.
    worked: bool,
}

impl Drafts {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<String, Draft>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin(&self, session_id: &str, task_id: &str, thread_id: &str) {
        let draft = Draft {
            task_id: task_id.to_string(),
            thread_id: thread_id.to_string(),
            ..Default::default()
        };
        self.all().insert(session_id.to_string(), draft);
    }

    /// A late sign of a stopped task must not touch the draft of the next one.
    pub(crate) fn change(&self, session_id: &str, task_id: &str, change: impl FnOnce(&mut Draft)) {
        let mut all = self.all();
        if let Some(draft) = all.get_mut(session_id).filter(|d| d.task_id == task_id) {
            change(draft);
        }
    }

    pub(crate) fn get(&self, session_id: &str) -> Option<Draft> {
        self.all().get(session_id).cloned()
    }

    pub(crate) fn remove(&self, session_id: &str, task_id: &str) {
        let mut all = self.all();
        if all.get(session_id).is_some_and(|d| d.task_id == task_id) {
            all.remove(session_id);
        }
    }
}

impl Draft {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    /// A provider call begins.
    pub(crate) fn runs(&mut self, spec: &ProviderModelSpec, effort: &str) {
        self.model_slug.clone_from(&spec.slug);
        self.model_name.clone_from(&spec.name);
        self.effort = effort.to_string();
        self.text.clear();
        if let Some(step) = &mut self.running_step {
            step.model_slug.clone_from(&spec.slug);
            step.model_name.clone_from(&spec.name);
            step.effort = effort.to_string();
        }
    }

    pub(crate) fn runs_step(&mut self, step: PipelineStepSummary) {
        self.running_step = Some(step);
    }

    /// The session of the tool gets another text for the finished answer.
    pub(crate) fn is_reworked(&mut self) {
        self.reworked = true;
    }

    pub(crate) fn works(&mut self) {
        self.worked = true;
    }

    pub(crate) fn shows(&mut self, text: &str) {
        self.worked |= !text.trim().is_empty();
        self.text = text.to_string();
    }

    /// A pass, a relay step or the answer is done. `whole`: the answer up to here.
    pub(crate) fn finishes(&mut self, whole: String, steps: &[PipelineStepSummary]) {
        self.worked = true;
        self.finished = whole;
        self.text.clear();
        self.steps = steps.to_vec();
        self.running_step = None;
    }

    /// What `slug` had written of the part that is not finished; empty when there is nothing.
    pub(crate) fn unfinished(&self, slug: &str) -> String {
        let mut text = self.text.clone();
        mirk_bridge::take_finished_steps(&mut text);
        if self.model_slug != slug || text.trim().is_empty() {
            return String::new();
        }
        redact_sensitive_text(text.trim())
    }

    /// The message that stays in the chat after Stop. `None`: the tool never showed that it has the
    /// message, so there is nothing to keep.
    pub(crate) fn stopped(self) -> Option<ChatMessageRecord> {
        if !self.worked {
            return None;
        }
        let unfinished = self.unfinished(&self.model_slug);
        let parts = [self.finished.trim(), &unfinished];
        let mut content: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        let note = format!("> {STOPPED}");
        content.push(&note);
        let content = redact_sensitive_text(&content.join("\n\n"));
        let mut steps = self.steps;
        steps.extend(self.running_step);
        let mut names: Vec<&str> = steps.iter().map(|s| s.model_name.as_str()).collect();
        if names.is_empty() {
            names.push(&self.model_name);
        }
        Some(ChatMessageRecord {
            message_id: new_id("m"),
            thread_id: self.thread_id,
            seq: 0,
            role: "assistant".to_string(),
            content,
            model_name: Some(names.join(" → ")),
            model_slug: Some(self.model_slug),
            effort: Some(self.effort),
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: (self.reworked || !steps.is_empty())
                .then(|| stopped_verdict(steps, self.reworked)),
            needs_approval: false,
            created_at: Utc::now().to_rfc3339(),
        })
    }
}

/// For a stopped relay or rework. It also tells that no session of the chat holds this answer.
fn stopped_verdict(pipeline_steps: Vec<PipelineStepSummary>, reworked: bool) -> ArbiterVerdictData {
    ArbiterVerdictData {
        judge_model_slug: "mirk-internal-arbiter".to_string(),
        judge_model_name: "Mirk Arbiter".to_string(),
        verdict: "unverified".to_string(),
        score: 0.0,
        min_required: MIN_ARBITER_SCORE,
        summary: match reworked {
            true => "The corrections after the Judge were stopped before they were done.",
            false => "This relay was stopped before it was done.",
        }
        .to_string(),
        issues: Vec::new(),
        role_reason: String::new(),
        execution_score: None,
        routing_score: None,
        data_flow_score: None,
        refinement_applied: false,
        refined_in_session: reworked,
        pipeline_steps,
        criteria: Vec::new(),
        judge_unscored: true,
        findings: Vec::new(),
        initial_score: None,
        tests: None,
        only_tests_failed: false,
    }
}
