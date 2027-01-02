//! Messages that ask for a plan first, and those that start one (see [`mirk_core::planning`]).

use super::*;
use crate::agent_turns::AgentTurns;
use crate::ongoing_task::{Kept, Ongoing};
use mirk_bridge::JudgedRequest;
use mirk_core::planning::{agrees, PlanMark, PlanState, APPROVED};

/// Why a plan cannot be started. The page reads `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub code: &'static str,
    pub error: &'static str,
}

const STARTED: Refusal = Refusal {
    code: "plan_started",
    error: "This plan was started already.",
};
const CHANGED: Refusal = Refusal {
    code: "plan_changed",
    error: "There is a newer plan below.",
};
const GONE: Refusal = Refusal {
    code: "plan_gone",
    error: "This plan is no longer in the chat. Ask for it again.",
};

impl IntoResponse for Refusal {
    fn into_response(self) -> axum::response::Response {
        let answer = serde_json::json!({ "code": self.code, "error": self.error });
        (StatusCode::CONFLICT, Json(answer)).into_response()
    }
}

/// Whether this provider can look at a project without changing it, and say what it would do.
pub(crate) fn can_plan(turns: &AgentTurns, report: &ProviderProbeReport) -> bool {
    match report.provider_id {
        ProviderId::GoogleGemini | ProviderId::MorseApi => true,
        _ => turns.can_ask(report),
    }
}

/// The models of `models` whose provider can make a plan.
pub(crate) fn planners(
    turns: &AgentTurns,
    providers: &[ProviderProbeReport],
    models: &[ProviderModelSpec],
) -> HashSet<String> {
    let can_plan = |model: &&ProviderModelSpec| {
        let mut reports = providers.iter();
        let report = reports.find(|report| report.provider_id == model.provider_id);
        report.is_some_and(|report| can_plan(turns, report))
    };
    let planners = models.iter().filter(can_plan);
    planners.map(|model| model.slug.clone()).collect()
}

/// Why no model is left for a plan.
pub(crate) fn nobody_plans(pinned: Option<&str>) -> String {
    match pinned {
        Some(model) => format!(
            "{model} cannot plan first. Choose Auto or a model of Claude, Codex, Antigravity, \
             Gemini or Morse, or turn Plan first off."
        ),
        None => "No connected model can plan first. Connect Claude, Codex, Antigravity, Gemini or \
                 Morse, or turn Plan first off."
            .to_string(),
    }
}

/// Settles what a message means for the plans of its chat, before the chat takes it.
pub(crate) fn settle(
    body: &mut PostThreadMessageBody,
    session: &mirk_core::SessionMachine,
    earlier: &[ChatMessageRecord],
) -> Result<(), Refusal> {
    if body.handoff {
        (body.plan_first, body.starts_plan) = (false, None);
        return Ok(());
    }
    if let Some(id) = &body.starts_plan {
        let is_locked = session.state.is_locked();
        let runs = session.active_task.as_ref().filter(|_| is_locked);
        let runs = runs.and_then(|task| task.chat.as_ref());
        let waiting = session.pending_queue.iter();
        let waiting = waiting.filter_map(|next| next.chat.as_ref());
        if runs
            .into_iter()
            .chain(waiting)
            .any(|chat| chat.request["starts_plan"] == **id)
        {
            return Err(STARTED);
        }
        plan_to_start(id, earlier)?;
        body.plan_first = false;
        return Ok(());
    }
    let is_free = !session.state.is_locked();
    let newest = earlier.iter().rev().find(|m| m.plan_state.is_some());
    let waits = newest.filter(|plan| is_free && plan.plan_state == Some(PlanState::Waiting));
    if let Some(plan) = waits.filter(|_| body.pictures.is_empty() && agrees(&body.prompt)) {
        body.starts_plan = Some(plan.message_id.clone());
        body.plan_first = false;
    }
    if body.plan_first {
        body.auto_finish = Some(false);
    }
    Ok(())
}

/// Whether the person wants a plan changed that waits for them. Only the service knows that: the page
/// sends every word about a plan, because an "ok" starts the work also with a model that cannot plan.
pub(crate) fn changes_plan(body: &PostThreadMessageBody, earlier: &[ChatMessageRecord]) -> bool {
    let newest = earlier.iter().rev().find(|m| m.plan_state.is_some());
    body.plan_first && newest.is_some_and(|plan| plan.plan_state == Some(PlanState::Waiting))
}

impl AppState {
    /// Why the chosen model cannot make a plan. `None` also if nobody knows that yet.
    pub(crate) async fn why_not_planned(&self, body: &PostThreadMessageBody) -> Option<String> {
        let chosen = body.model_override.as_deref()?;
        let (providers, models) = refresh_live_providers_and_router(self).await;
        let model = models.iter().find(|model| model.slug == chosen)?;
        let can_plan = planners(&self.agent_turns, &providers, std::slice::from_ref(model));
        can_plan.is_empty().then(|| nobody_plans(Some(&model.name)))
    }
}

fn plan_to_start<'a>(
    id: &str,
    earlier: &'a [ChatMessageRecord],
) -> Result<(usize, &'a ChatMessageRecord, PlanState), Refusal> {
    let at = earlier.iter().position(|message| message.message_id == id);
    let at = at.ok_or(GONE)?;
    let plan = &earlier[at];
    match plan.plan_state {
        Some(state) if state.can_start() => Ok((at, plan, state)),
        Some(PlanState::Changed) => Err(CHANGED),
        Some(_) => Err(STARTED),
        None => Err(GONE),
    }
}

/// What a message is there for.
pub(crate) enum Aim {
    Work,
    Plan {
        /// The person wants the last plan to be different.
        changes: bool,
        /// The model that has begun to plan goes on with it.
        kept: Option<Kept>,
    },
    Start(Box<Plan>),
}

/// A plan that the person started.
pub(crate) struct Plan {
    id: String,
    text: String,
    /// What the person wrote for it, the oldest first.
    asked: Vec<String>,
    pub pictures: Vec<String>,
    kept: Option<Kept>,
    state: PlanState,
}

impl Aim {
    /// `earlier`: the messages before this one. Whoever pressed Start in two windows started once.
    pub(crate) fn of(
        plan_first: bool,
        starts_plan: Option<&str>,
        earlier: &[ChatMessageRecord],
    ) -> Result<Self, Refusal> {
        if let Some(id) = starts_plan {
            let (at, plan, state) = plan_to_start(id, earlier)?;
            return Ok(Self::Start(Box::new(Plan::of(plan, state, &earlier[..at]))));
        }
        if !plan_first {
            return Ok(Self::Work);
        }
        let is_talk = |message: &&ChatMessageRecord| Note::is_talk(&message.message_id);
        let mut talk = earlier.iter().rev().filter(is_talk);
        let newest = talk.next().filter(|message| message.role == "assistant");
        let asked = talk.find(|message| message.role == "user");
        let goes_on = asked.is_some_and(|message| message.planning == Some(PlanMark::Asked));
        Ok(Self::Plan {
            changes: newest.is_some_and(|m| m.plan_state == Some(PlanState::Waiting)),
            // Also after a question of the model.
            kept: newest.filter(|_| goes_on).and_then(kept_from),
        })
    }

    /// What the chat keeps of it, at the message of the person.
    pub(crate) fn mark(&self) -> Option<PlanMark> {
        match self {
            Self::Work => None,
            Self::Plan { .. } => Some(PlanMark::Asked),
            Self::Start(plan) => Some(PlanMark::Started {
                plan: plan.id.clone(),
                cut: false,
            }),
        }
    }

    pub(crate) fn plans(&self) -> bool {
        matches!(self, Self::Plan { .. })
    }

    pub(crate) fn started(&self) -> Option<&Plan> {
        match self {
            Self::Start(plan) => Some(plan),
            _ => None,
        }
    }

    /// What the work is about: "ok" says nothing about it.
    pub(crate) fn subject<'a>(&'a self, prompt: &'a str) -> &'a str {
        let asked = self.started().and_then(|plan| plan.asked.first());
        asked.map_or(prompt, String::as_str)
    }

    /// The name of the row under Tasks.
    pub(crate) fn title(&self, prompt: &str) -> String {
        match self {
            Self::Plan { .. } => format!("Plan: {prompt}"),
            _ => self.subject(prompt).to_string(),
        }
    }

    /// The model that made the plan also does the work, and it changes its own plan.
    pub(crate) fn settle(&mut self, ongoing: &mut Ongoing) {
        let kept = match self {
            Self::Work => return,
            Self::Plan { changes, kept } => {
                if *changes {
                    // That was said about the plan.
                    ongoing.still_wrong = None;
                }
                kept.take()
            }
            Self::Start(plan) => {
                (ongoing.still_wrong, ongoing.stands_for) = (None, None);
                plan.kept.take()
            }
        };
        ongoing.kept = kept.or(ongoing.kept.take());
    }

    /// Goes to the model with the message.
    pub(crate) fn note(&self) -> Option<&'static str> {
        match self {
            Self::Plan { changes: true, .. } => {
                Some("[Mirk: this is about the plan above. Write the whole plan again with it.]")
            }
            _ => None,
        }
    }
}

/// Goes to every tool that is to make a plan.
pub(crate) const ONLY_PLAN: &str = "[Mirk: plan first. Only look and plan now; change nothing. The \
    person reads the plan and decides. Say what you will do in which order, which files it touches, \
    how it is checked and what could go wrong. Short sentences, in the language of the person.]";

/// What the page sends with the Start button.
const START_BUTTON: &str = "Start with the plan.";

impl Plan {
    fn of(plan: &ChatMessageRecord, state: PlanState, before: &[ChatMessageRecord]) -> Self {
        let mut asked = Vec::new();
        let mut pictures = Vec::new();
        for message in before.iter().rev().filter(|m| m.role == "user") {
            // So are those marked that the tool read while it made the plan.
            if message.planning != Some(PlanMark::Asked) {
                break;
            }
            asked.push(message.content.clone());
            pictures.splice(0..0, message.pictures.iter().cloned());
        }
        asked.reverse();
        pictures.truncate(pictures::MAX_PER_MESSAGE);
        Self {
            id: plan.message_id.clone(),
            text: plan.content.clone(),
            asked,
            pictures,
            kept: kept_from(plan),
            state,
        }
    }

    /// Nothing was said since the plan was made.
    pub(crate) fn is_fresh(&self) -> bool {
        self.state == PlanState::Waiting
    }

    /// What the tool gets. `is_known`: its session made this plan and heard nothing since.
    pub(crate) fn words(&self, prompt: &str, is_known: bool) -> String {
        let is_known = is_known && self.is_fresh();
        let mut words = APPROVED.to_string();
        words.push_str(match is_known {
            true => " your plan. Plan mode is over: carry it out now, all of it,",
            false => " the plan below. Carry it out now, all of it,",
        });
        words.push_str(" and say at the end what you did. Answer in the language of the chat.");
        if self.state == PlanState::Unfinished {
            words.push_str(" An earlier start ended early, so look first what is done already.");
        }
        let own = prompt.trim();
        if own != START_BUTTON && !agrees(own) {
            words.push_str(&format!("\n\n[What the person wrote now]\n{own}"));
        }
        if !is_known {
            let asked = self.asked.join("\n\n");
            let text = &self.text;
            words.push_str(&format!(
                "\n\n[What the person asked for]\n{asked}\n\n[The approved plan]\n{text}"
            ));
        }
        words
    }

    /// The Judge compares the work with the plan.
    pub(crate) fn judged(&self, prompt: &str) -> JudgedRequest {
        let mut asked = self.asked.iter().map(|text| redact_sensitive_text(text));
        JudgedRequest {
            task: asked.next(),
            later: asked.collect(),
            before: Some(redact_sensitive_text(&self.text)),
            message: prompt.to_string(),
            ..JudgedRequest::default()
        }
    }
}

fn kept_from(message: &ChatMessageRecord) -> Option<Kept> {
    Some(Kept {
        slug: message.model_slug.clone()?,
        effort: message.effort.as_deref().and_then(EffortLevel::from_label),
        did_not_pass: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, role: &str, content: &str, mark: Option<PlanMark>) -> ChatMessageRecord {
        let message = MirkStore::note_of("t", id.to_string(), role, content.to_string());
        ChatMessageRecord {
            model_slug: (role == "assistant").then(|| "claude-opus-5-5".to_string()),
            effort: (role == "assistant").then(|| "High".to_string()),
            planning: mark,
            ..message
        }
    }

    /// The messages as the chat gives them back.
    fn chat(messages: &[ChatMessageRecord]) -> Vec<ChatMessageRecord> {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("t", "demo", "").unwrap();
        for message in messages {
            store.append_message(message).unwrap();
        }
        store.list_messages("t").unwrap()
    }

    fn asked(id: &str, content: &str) -> ChatMessageRecord {
        message(id, "user", content, Some(PlanMark::Asked))
    }

    fn plan(id: &str, content: &str) -> ChatMessageRecord {
        let mark = PlanMark::Proposed { said: None };
        message(id, "assistant", content, Some(mark))
    }

    fn body(prompt: &str) -> PostThreadMessageBody {
        let body = serde_json::json!({ "prompt": prompt, "plan_first": true });
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn whoever_did_not_make_the_plan_gets_all_of_it() {
        let mut picture = asked("user-1", "Add a login");
        picture.pictures = vec!["1.png".to_string()];
        // Read during an answer before the plan, so it says nothing about that.
        let mut added = message("user-0b", "user", "Use tabs", None);
        added.selection_reason = Some(mirk_store::READ_DURING_ANSWER.to_string());
        let mut messages = vec![
            message("user-0", "user", "Hello", None),
            added,
            message("m-0", "assistant", "Hi", None),
            picture,
            plan("m-1", "1. A"),
            asked("user-2", "With Postgres"),
            plan("m-2", "1. A\n2. B"),
        ];
        let start = |messages: &[ChatMessageRecord], id: &str| {
            let aim = Aim::of(false, Some(id), &chat(messages));
            match aim {
                Ok(Aim::Start(plan)) => Ok(plan),
                Ok(_) => panic!("no start"),
                Err(why) => Err(why.code),
            }
        };
        let of = start(&messages, "m-2").unwrap();
        assert_eq!(of.pictures, ["1.png"]);
        let known = of.words(START_BUTTON, true);
        assert!(known.starts_with("The person approved your plan. Plan mode is over"));
        assert!(!known.contains("2. B") && !known.contains(START_BUTTON));
        let whole = of.words("Use MySQL", false);
        for part in [
            "the plan below",
            "[What the person wrote now]\nUse MySQL",
            "[What the person asked for]\nAdd a login\n\nWith Postgres",
            "[The approved plan]\n1. A\n2. B",
        ] {
            assert!(whole.contains(part), "{part}: {whole}");
        }
        let judged = of.judged("ok");
        assert_eq!(judged.task.as_deref(), Some("Add a login"));
        assert_eq!(judged.later, ["With Postgres"]);
        assert_eq!(judged.before.as_deref(), Some("1. A\n2. B"));
        assert_eq!(start(&messages, "m-1").err(), Some("plan_changed"));
        assert_eq!(start(&messages, "user-0").err(), Some("plan_gone"));

        // After other talk the session gets the plan again, and after an error a word about that.
        messages.push(message("user-3", "user", "What is B?", None));
        let left = start(&messages, "m-2").unwrap();
        assert!(left
            .words(START_BUTTON, true)
            .contains("[The approved plan]"));
        let mark = PlanMark::Started {
            plan: "m-2".into(),
            cut: false,
        };
        messages.push(message("user-4", "user", START_BUTTON, Some(mark)));
        assert_eq!(start(&messages, "m-2").err(), Some("plan_started"));
        messages.push(message("error-4", "assistant", "No connection", None));
        let again = start(&messages, "m-2").unwrap().words("ok", true);
        assert!(again.contains("look first what is done already"), "{again}");
    }

    #[test]
    fn a_change_goes_to_the_model_that_made_the_plan() {
        let of = |messages: &[ChatMessageRecord]| match Aim::of(true, None, &chat(messages)) {
            Ok(Aim::Plan { changes, kept }) => (changes, kept.map(|kept| kept.slug)),
            _ => panic!("no plan"),
        };
        let opus = Some("claude-opus-5-5".to_string());
        let talk = message("m-0", "assistant", "Hi", None);
        assert_eq!(of(&[]), (false, None));
        assert_eq!(
            of(&[message("user-0", "user", "Hi", None), talk.clone()]),
            (false, None)
        );
        let request = asked("user-1", "Add a login");
        assert_eq!(
            of(&[request.clone(), plan("m-1", "1. A")]),
            (true, opus.clone())
        );
        let question = message("m-1", "assistant", "Postgres or SQLite?", None);
        assert_eq!(of(&[request.clone(), question]), (false, opus));
        let error = message("error-1", "assistant", "No connection", None);
        assert_eq!(of(&[request, error]), (false, None));
    }

    #[test]
    fn a_plain_yes_starts_the_plan_that_waits() {
        let session = mirk_core::SessionMachine::new("s");
        let waiting = [asked("user-1", "Add a login"), plan("m-1", "1. A")];
        let settled = |prompt: &str, messages: &[ChatMessageRecord]| {
            let mut body = body(prompt);
            settle(&mut body, &session, &chat(messages)).unwrap();
            assert_eq!(body.auto_finish, body.plan_first.then_some(false));
            (body.starts_plan, body.plan_first)
        };
        assert_eq!(settled("ok", &waiting), (Some("m-1".to_string()), false));
        assert_eq!(settled("ok, but use MySQL", &waiting), (None, true));
        assert_eq!(settled("ok", &[]), (None, true));
        let mut left = waiting.to_vec();
        left.push(message("user-2", "user", "What is B?", None));
        left.push(message("m-2", "assistant", "B is this.", None));
        assert_eq!(settled("ok", &left), (None, true));

        // One Start that waits already is enough.
        let mut busy = mirk_core::SessionMachine::new("s");
        for task in ["t-1", "t-2"] {
            let chat = ChatTurn {
                thread_id: "t".to_string(),
                request: serde_json::json!({ "starts_plan": "m-1" }),
                approval: ExecutionApproval::NotRequested,
                claimed: false,
                needs_resubmission: false,
            };
            let mut again = body("Start");
            again.starts_plan = Some("m-1".to_string());
            let refused = settle(&mut again, &busy, &chat_of(&waiting)).err();
            let expected = (task == "t-2").then_some(STARTED);
            assert_eq!(refused, expected, "{task}");
            let origin = ClientOrigin::DesktopStudio;
            busy.submit_with_chat(task, "Start", origin, false, Some(chat))
                .unwrap();
        }
    }

    fn chat_of(messages: &[ChatMessageRecord]) -> Vec<ChatMessageRecord> {
        chat(messages)
    }

    #[test]
    fn the_words_of_the_button_ask_for_no_approval() {
        use mirk_core::PermissionMode::{Ask, Auto, AutoEdit};
        for mode in [Ask, Auto, AutoEdit] {
            assert!(!mirk_core::requires_approval_for_mode(START_BUTTON, mode));
        }
    }
}
