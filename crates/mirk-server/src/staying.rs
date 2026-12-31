//! Whether a chat stays with the model that knows its work.
//!
//! The router ranks the models for one message alone. Between two messages of a chat another model
//! would first have to read all that was said and done, so it takes over only when it is better by
//! more than that is worth.

use super::*;
use crate::ongoing_task::nearest_effort;
use mirk_core::decomposition::DecompositionPlan;
use mirk_core::{
    is_real_work, message_kind, still_fails, MessageKind, RankedModelCandidate, RoutingDecision,
    TaskProfile,
};

/// What another tool gets to read of a chat, and up to where a chat is small enough for a relay of
/// several models. In tokens.
const SMALL_CHAT: u64 = 15_000;
/// How much better a model has to be, in points of its measurements, before anything is said about
/// the price of reading the chat.
const CLEARLY_BETTER: f64 = 2.0;
/// Another tool gets only the texts of a chat, not the files it has read and the commands it ran.
const LOST_WITH_THE_TOOL: f64 = 4.0;
/// A US dollar more for reading the chat is worth this many points in the balanced mode.
const POINTS_PER_DOLLAR: f64 = 1.0;
/// Above this part of its memory a model would have to sum the chat up at once.
const FITS: f64 = 0.85;

/// The model that gave the last real answer of a chat.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Seat {
    pub slug: String,
    /// `None`: the provider's own setting.
    pub effort: Option<EffortLevel>,
    /// The tests or the review of that answer failed.
    pub did_not_pass: bool,
    /// Only a summary is left of what was said until then.
    pub is_compacted: bool,
}

impl Seat {
    pub fn of(earlier: &[ChatMessageRecord]) -> Option<Self> {
        let answers = || (0..earlier.len()).rev();
        let last = answers().find(|at| Self::from(&earlier[*at]).is_some())?;
        let mut seat = Self::from(&earlier[last])?;
        let is_note =
            |m: &ChatMessageRecord| m.model_slug.as_deref() == Some(COMPACT_CHECKPOINT_SLUG);
        seat.is_compacted = earlier[last..].iter().any(is_note);
        // How the work was tried, and not the thanks or the question on the side after it.
        let on_the_side = |at: usize| {
            let asked = earlier[..at].iter().rev().find(|message| {
                message.role == "user"
                    && message.selection_reason.as_deref() != Some(mirk_store::READ_DURING_ANSWER)
            });
            let kind = asked.map(|message| message_kind(&message.content));
            matches!(kind, Some(MessageKind::SmallTalk | MessageKind::Aside))
        };
        let tried = answers()
            .filter(|at| !on_the_side(*at))
            .find_map(|at| Self::from(&earlier[at]))
            .filter(|tried| tried.slug == seat.slug);
        if let Some(tried) = tried {
            seat.effort = tried.effort;
            seat.did_not_pass = tried.did_not_pass;
        }
        Some(seat)
    }

    /// `None`: not an answer. So are Mirk's own notes, and what several models shared: the last of
    /// them did not work in the chat's own session.
    fn from(message: &ChatMessageRecord) -> Option<Self> {
        let id = message.message_id.as_str();
        let review = message.arbiter.as_ref();
        if message.role != "assistant"
            || ["error-", "gate-", "compact-"]
                .iter()
                .any(|own| id.starts_with(own))
            || review.is_some_and(|review| !review.pipeline_steps.is_empty())
        {
            return None;
        }
        let label = message.effort.as_deref()?;
        let effort = EffortLevel::from_label(label);
        let slug = message.model_slug.as_deref()?;
        let is_real = effort.is_some() || label == PROVIDER_DEFAULT;
        is_real.then(|| Self {
            slug: slug.to_string(),
            effort,
            did_not_pass: review.is_some_and(|review| review.verdict == NEEDS_CHANGES),
            is_compacted: false,
        })
    }
}

/// Whether the provider still has the chat ready, so that it is cheap to read again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum State {
    Warm,
    /// Not any more, after this many minutes.
    Expired(i64),
    /// The provider does not say how long it keeps a chat.
    Unknown,
    /// Only a summary is left of the chat.
    Compacted,
}

/// What the tool of the last answer knows of the chat.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Memory {
    pub tokens: u64,
    /// The tool said so; else it is an estimate.
    pub is_told: bool,
    pub state: State,
    /// It can go on in its own session.
    pub has_session: bool,
}

/// How long after an answer the provider still has the chat ready, a little less than it says.
/// Claude Code keeps it for an hour.
fn minutes_kept(provider: ProviderId) -> Option<i64> {
    match provider {
        ProviderId::ClaudeCode => Some(55),
        ProviderId::OpenAiCodex => Some(30),
        _ => None,
    }
}

impl Memory {
    /// `last`: the newest call of the tool in this chat. `estimate`: the size of the written texts.
    pub fn of(
        last: Option<mirk_store::LastCall>,
        model: &ProviderModelSpec,
        (is_compacted, has_session): (bool, bool),
        estimate: usize,
        now: chrono::DateTime<Utc>,
    ) -> Self {
        let last = last.filter(|_| !is_compacted);
        let told = last.as_ref().map(|last| last.context);
        let told = told.filter(|tokens| *tokens > 0);
        let state = match (last, minutes_kept(model.provider_id)) {
            _ if is_compacted => State::Compacted,
            (Some(last), Some(kept)) => {
                let age = (now - last.at).num_minutes().max(0);
                if last.model == model.name && age <= kept {
                    State::Warm
                } else {
                    State::Expired(age)
                }
            }
            _ => State::Unknown,
        };
        Self {
            tokens: told.unwrap_or(estimate as u64),
            is_told: told.is_some(),
            state,
            has_session,
        }
    }
}

impl AppState {
    /// The model that knows a chat, and how much. `now`: when the person wrote the next message, for
    /// one that had to wait for an approval keeps its model.
    pub(crate) fn seat_in(
        &self,
        thread: &mirk_store::ChatThreadSummary,
        earlier: &[ChatMessageRecord],
        (providers, models): (&[ProviderProbeReport], &[ProviderModelSpec]),
        estimate: usize,
        now: chrono::DateTime<Utc>,
    ) -> Option<(Seat, Memory)> {
        let seat = Seat::of(earlier)?;
        let model = models.iter().find(|model| model.slug == seat.slug)?;
        let id = model.provider_id;
        let report = providers.iter().find(|report| report.provider_id == id)?;
        let has_session = self.session_that_goes_on(thread, earlier, report).is_some();
        let last = self.store.last_call(&thread.thread_id, id.as_str());
        let last = last.unwrap_or_else(|err| {
            warn!("Could not read what a chat holds: {err:#}");
            None
        });
        let last_at = last.as_ref().map(|last| last.at);
        let last = last.map(|last| at_work_until(last, earlier, model));
        let session = (seat.is_compacted, has_session);
        let mut memory = Memory::of(last, model, session, estimate, now);
        // The person went on in a terminal, so nobody knows with which model.
        let in_terminal = |message: &ChatMessageRecord| {
            let from = message.selection_reason.as_deref();
            message.role == "assistant"
                && from.is_some_and(|from| from.starts_with(IMPORTED_FROM))
                && utc_time(&message.created_at) > last_at
        };
        if last_at.is_some()
            && memory.state != State::Compacted
            && earlier.iter().rev().any(in_terminal)
        {
            memory.state = State::Unknown;
        }
        Some((seat, memory))
    }
}

/// A stopped answer leaves no note of what it used, but the tool was at work until then.
fn at_work_until(
    last: mirk_store::LastCall,
    earlier: &[ChatMessageRecord],
    model: &ProviderModelSpec,
) -> mirk_store::LastCall {
    let newest = earlier.iter().rev().find(|m| Seat::from(m).is_some());
    let is_own = |message: &&ChatMessageRecord| {
        let from = message.selection_reason.as_deref();
        !from.is_some_and(|from| from.starts_with(IMPORTED_FROM))
    };
    let ended = newest.filter(is_own).and_then(|m| utc_time(&m.created_at));
    match ended.filter(|at| *at > last.at) {
        Some(at) => mirk_store::LastCall {
            at,
            model: model.name.clone(),
            ..last
        },
        None => last,
    }
}

/// `level`, else the next higher one that the model has, else its highest one.
fn fitting_effort(spec: &ProviderModelSpec, level: EffortLevel) -> Option<EffortLevel> {
    let mut higher = EffortLevel::ALL.into_iter().filter(|other| *other >= level);
    higher
        .find(|other| spec.chat_effort(Some(*other), None).is_ok())
        .or_else(|| nearest_effort(spec, level))
}

/// The next message of a chat.
pub(crate) struct NextMessage<'a> {
    /// Or the complaint that "try again" stands for.
    pub prompt: &'a str,
    pub task: &'a TaskProfile,
    pub models: &'a [ProviderModelSpec],
    pub allowed: &'a HashSet<String>,
    pub mode: RoutingMode,
    /// The person's own choice.
    pub effort: Option<EffortLevel>,
    /// The task before it got no answer, so "try again" is that task.
    pub is_unanswered: bool,
}

impl NextMessage<'_> {
    /// The choice of the router and its plan, or without a plan the model that knows the chat.
    pub fn settle(
        &self,
        router: &SmartRouter,
        seat: Option<&(Seat, Memory)>,
        routed: Option<RoutingDecision>,
        plan: Option<DecompositionPlan>,
    ) -> (Option<RoutingDecision>, Option<DecompositionPlan>) {
        let is_relay = plan.as_ref().is_some_and(|plan| plan.is_multi_agent);
        let settled = seat
            .filter(|(_, memory)| !is_relay || memory.tokens > SMALL_CHAT)
            .zip(routed.as_ref())
            .and_then(|((seat, memory), routed)| {
                let known = KnownChat {
                    next: self,
                    seat,
                    memory,
                };
                known.settle(router, routed)
            });
        match settled {
            Some(settled) => (Some(settled), None),
            None => (routed, plan),
        }
    }
}

struct KnownChat<'a> {
    next: &'a NextMessage<'a>,
    seat: &'a Seat,
    memory: &'a Memory,
}

impl KnownChat<'_> {
    /// `None`: whichever the router chose. Only models that the router would let work are in
    /// question, so the one kept for reviews never is.
    fn settle(&self, router: &SmartRouter, routed: &RoutingDecision) -> Option<RoutingDecision> {
        let (model, effort, why) = self.choose(router, &routed.model_rankings)?;
        let effort = self.next.effort.unwrap_or(effort);
        let effort = self
            .spec(&model.slug)
            .and_then(|spec| fitting_effort(spec, effort))
            .unwrap_or(effort);
        let mut settled = routed.clone().with_model(model, effort);
        settled.selection_reason = format!(
            "{why} · {} · {} effort",
            self.next.task.category.label(),
            effort.label()
        );
        let none = HashSet::new();
        settled.recommended_arbiter = router.select_arbiter(
            self.next.task,
            &model.slug,
            Some(self.next.allowed),
            &none,
            false,
        );
        Some(settled)
    }

    fn choose<'r>(
        &self,
        router: &SmartRouter,
        ranked: &'r [RankedModelCandidate],
    ) -> Option<(&'r RankedModelCandidate, EffortLevel, String)> {
        let place = ranked
            .iter()
            .position(|row| row.slug == self.seat.slug && row.feasible)?;
        let seat = &ranked[place];
        let effort_of = |row: &RankedModelCandidate| row.effort.unwrap_or(EffortLevel::Medium);
        let same_tool = |row: &RankedModelCandidate| self.has_same_tool(row);
        let stays = |effort| Some((seat, effort, self.stays(seat)));

        if self.next.task.is_second_try {
            let tried = self.seat.effort;
            let top = self.spec(&seat.slug);
            let top = top.and_then(|spec| nearest_effort(spec, EffortLevel::Max));
            let last = match (tried, top) {
                // It has no levels, or no higher one.
                (None, None) => Some(EffortLevel::Max),
                (Some(tried), Some(top)) if tried >= top => Some(EffortLevel::Max),
                (tried, _) => tried,
            };
            let fails_again = self.seat.did_not_pass || still_fails(self.next.prompt);
            let Some(last) = last.filter(|last| fails_again && *last >= EffortLevel::High) else {
                let least = match tried {
                    Some(last) if fails_again => last.one_up(),
                    last => last.unwrap_or(EffortLevel::Low),
                };
                return stays(effort_of(seat).max(least).min(EffortLevel::High));
            };
            let better = |row: &&RankedModelCandidate| {
                self.is_candidate(row) && self.gain(row, seat) >= CLEARLY_BETTER
            };
            let elsewhere = last == EffortLevel::Max;
            let next = ranked
                .iter()
                .find(|row| better(row) && same_tool(row))
                .or_else(|| ranked.iter().find(|row| better(row) && elsewhere));
            return match next {
                Some(row) => {
                    let at = tried.map(|tried| format!(" at {}", tried.label()));
                    let why = format!(
                        "Changes to {}: the last try{} did not work",
                        row.name,
                        at.unwrap_or_default()
                    );
                    Some((row, EffortLevel::High, why))
                }
                None => stays(EffortLevel::Max),
            };
        }
        let category = self.next.task.category;
        let is_task = match message_kind(self.next.prompt) {
            MessageKind::Own => true,
            MessageKind::GoOn | MessageKind::Unclear => self.next.is_unanswered,
            MessageKind::SmallTalk | MessageKind::Aside => false,
        };
        if !is_real_work(category) || !is_task {
            return stays(effort_of(seat));
        }
        match self.memory.state {
            State::Compacted => return None,
            State::Expired(minutes) => {
                let row = ranked
                    .iter()
                    .find(|row| same_tool(row) && (self.is_candidate(row) || row.slug == seat.slug))
                    .filter(|row| row.slug != seat.slug);
                return match row {
                    Some(row) => {
                        let ago = time_ago(minutes);
                        let why = format!("Chosen anew, {}: the last answer was {ago}", row.name);
                        Some((row, effort_of(row), why))
                    }
                    None => stays(effort_of(seat)),
                };
            }
            State::Warm | State::Unknown => {}
        }
        let ahead = || ranked[..place].iter().filter(|row| self.is_candidate(row));
        let next = ahead()
            .find(|row| same_tool(row))
            .into_iter()
            .chain(ahead().next());
        for row in next {
            if self.gain(row, seat) >= self.needed(router, seat, row) {
                let why = format!(
                    "Changes to {}: harder work, worth reading the chat anew",
                    row.name
                );
                return Some((row, effort_of(row), why));
            }
        }
        stays(effort_of(seat))
    }

    fn stays(&self, seat: &RankedModelCandidate) -> String {
        let size = match (self.memory.is_told, self.memory.tokens / 1000) {
            (true, thousands @ 1..) => format!(" ({thousands}k tokens)"),
            _ => String::new(),
        };
        format!(
            "Stays with {}, which already knows this chat{size}",
            seat.name
        )
    }

    fn spec(&self, slug: &str) -> Option<&ProviderModelSpec> {
        self.next.models.iter().find(|model| model.slug == slug)
    }

    fn has_same_tool(&self, row: &RankedModelCandidate) -> bool {
        let tool = |slug: &str| self.spec(slug).map(|spec| spec.provider_id);
        tool(&row.slug).is_some() && tool(&row.slug) == tool(&self.seat.slug)
    }

    /// Could take over: it was measured, and the chat fits into its memory.
    fn is_candidate(&self, row: &RankedModelCandidate) -> bool {
        row.feasible
            && row.strength.is_some()
            && row.slug != self.seat.slug
            && (!self.has_same_tool(row)
                || self.memory.tokens as f64 <= FITS * row.context_window_tokens as f64)
    }

    fn gain(&self, row: &RankedModelCandidate, seat: &RankedModelCandidate) -> f64 {
        row.strength.unwrap_or(0.0) - seat.strength.unwrap_or(0.0)
    }

    /// How many points better `row` has to be, so that it is worth reading the chat anew.
    fn needed(
        &self,
        router: &SmartRouter,
        seat: &RankedModelCandidate,
        row: &RankedModelCandidate,
    ) -> f64 {
        let same_tool = self.has_same_tool(row);
        // A hole that is not seen costs more than any reading.
        if same_tool && self.next.task.category == mirk_core::TaskCategory::SecurityAudit {
            return CLEARLY_BETTER;
        }
        let price = |slug: &str| {
            let model = router.catalog().iter().find(|model| model.slug == slug);
            model.map(|model| model.cache_price())
        };
        let (Some(seat), Some(other)) = (price(&seat.slug), price(&row.slug)) else {
            return f64::INFINITY;
        };
        let tokens = self.memory.tokens;
        let dollars = |tokens: u64, per_million: f64| tokens as f64 / 1_000_000.0 * per_million;
        let is_ready = self.memory.state == State::Warm;
        let staying = dollars(tokens, if is_ready { seat.read } else { seat.write });
        let to_read = if same_tool {
            tokens
        } else {
            tokens.min(SMALL_CHAT)
        };
        let more = (dollars(to_read, other.write) - staying).max(0.0);
        let (_, _, weight, _) = self.next.mode.normalized_weights();
        let (_, _, balanced, _) = RoutingMode::Balanced.normalized_weights();
        let leaves_much = !same_tool && self.memory.has_session && tokens > SMALL_CHAT;
        CLEARLY_BETTER
            + more * POINTS_PER_DOLLAR * weight / balanced
            + if leaves_much { LOST_WITH_THE_TOOL } else { 0.0 }
    }
}

fn time_ago(minutes: i64) -> String {
    let (count, unit) = match minutes {
        ..=119 => (minutes, "minute"),
        120..=2879 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{s} ago")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_core::embedded_benchlm_catalog;
    use EffortLevel::{High, Low, Max, Medium};

    const FABLE: &str = "claude-fable-5-2";
    const OPUS: &str = "claude-opus-5-5";
    const SONNET: &str = "claude-sonnet-5-5";
    const ASTRA: &str = "gpt-6-2-astra";
    const SOL: &str = "gpt-6-2-sol";
    const TERRA: &str = "gpt-6-1-terra";

    fn connected(slugs: &[&str]) -> (SmartRouter, Vec<ProviderModelSpec>) {
        let mut catalog = embedded_benchlm_catalog();
        catalog.retain(|model| slugs.contains(&model.slug.as_str()));
        let spec = |model: &mirk_core::BenchLmModelProfile| {
            let is_claude = model.slug.starts_with("claude");
            serde_json::from_value(serde_json::json!({
                "slug": model.slug, "api_model_id": model.api_model_id, "name": model.name,
                "provider_id": if is_claude { "claude_code" } else { "open_ai_codex" },
                "company": "", "supports_effort": true,
                "context_window_tokens": model.context_window_tokens,
                "effort_levels": ["low", "medium", "high", "max"],
            }))
            .expect("a model")
        };
        let models = catalog.iter().map(spec).collect();
        let mut router = SmartRouter::new();
        router.set_connected_catalog(catalog);
        (router, models)
    }

    fn seat(slug: &str, effort: EffortLevel) -> Seat {
        Seat {
            slug: slug.into(),
            effort: Some(effort),
            did_not_pass: false,
            is_compacted: false,
        }
    }

    fn holds(tokens: u64) -> Memory {
        Memory {
            tokens,
            is_told: true,
            state: State::Warm,
            has_session: true,
        }
    }

    /// The model and the effort for `prompt`, and whether they differ from the router's own choice
    /// only because the chat is known.
    fn next(slugs: &[&str], seat: Seat, memory: Memory, prompt: &str) -> (String, EffortLevel) {
        next_of(connected(slugs), seat, memory, prompt, false)
    }

    fn next_of(
        (router, models): (SmartRouter, Vec<ProviderModelSpec>),
        seat: Seat,
        memory: Memory,
        prompt: &str,
        is_unanswered: bool,
    ) -> (String, EffortLevel) {
        let allowed: HashSet<String> = models.iter().map(|model| model.slug.clone()).collect();
        let task = "Repair the race condition in the order queue worker of src/orders.rs";
        let task = mirk_core::classify_in_chat(prompt, &[task], 20_000);
        let mode = RoutingMode::Balanced;
        let none = HashSet::new();
        let routed =
            router.route_with_connections("s", &task, mode, 2.0, &none, Some(&allowed), None);
        let message = NextMessage {
            prompt,
            task: &task,
            models: &models,
            allowed: &allowed,
            mode,
            effort: None,
            is_unanswered,
        };
        let free = routed.clone().expect("a model");
        let row = free.model_rankings.iter().find(|row| row.slug == seat.slug);
        let usual = row.and_then(|row| row.effort);
        let known = (seat, memory);
        let (choice, plan) = message.settle(&router, Some(&known), routed, None);
        let choice = choice.expect("a model");
        assert!(plan.is_none());
        let slug = choice.selected_model_slug.as_str();
        let chosen = choice.model_rankings.iter().find(|row| row.slug == slug);
        assert!(
            chosen.is_some_and(|row| row.feasible),
            "{slug} may not work"
        );
        let judge = choice.recommended_arbiter.as_ref();
        assert!(
            judge.is_none_or(|judge| judge.slug != slug),
            "{slug} judges itself"
        );
        if slug == known.0.slug && !task.is_second_try {
            assert_eq!(Some(choice.selected_effort), usual, "{prompt}");
        }
        (choice.selected_model_slug.clone(), choice.selected_effort)
    }

    const CLAUDE: &[&str] = &[FABLE, OPUS, SONNET];
    const HARD: &str = "Refactor the payment module so that two workers can run at the same time \
                        without a deadlock, and keep the public functions as they are";
    const SAFETY: &str = "Check the login form for sql injection and other security holes";

    #[test]
    fn small_work_never_moves_a_chat() {
        for prompt in [
            "Fix the typo in the footer",
            "What does this mean?",
            "thanks",
            "the second option",
            "Update the README with the new field",
        ] {
            for slug in [OPUS, SONNET] {
                assert_eq!(
                    next(CLAUDE, seat(slug, High), holds(90_000), prompt).0,
                    slug
                );
            }
        }
    }

    #[test]
    fn hard_work_moves_a_chat_while_it_is_small() {
        let from_sonnet = |tokens| next(CLAUDE, seat(SONNET, High), holds(tokens), HARD).0;
        assert_eq!(from_sonnet(20_000), OPUS);
        assert_eq!(from_sonnet(150_000), OPUS);
        assert_eq!(from_sonnet(600_000), SONNET);
        // A hole that is not seen costs more than reading the chat.
        assert_eq!(
            next(CLAUDE, seat(SONNET, High), holds(600_000), SAFETY).0,
            OPUS
        );
        // Not back to a weaker one, whatever it costs to stay.
        assert_eq!(next(CLAUDE, seat(OPUS, High), holds(20_000), HARD).0, OPUS);
    }

    #[test]
    fn a_new_fault_is_no_reason_for_the_highest_level() {
        let fault = "The total is wrong when two codes are used";
        for last in [Medium, High, Max] {
            let (slug, effort) = next(CLAUDE, seat(OPUS, last), holds(50_000), fault);
            assert_eq!((slug.as_str(), effort), (OPUS, High), "after {last:?}");
        }
    }

    #[test]
    fn what_fails_again_is_tried_harder() {
        let again = |slugs: &[&str], slug: &str, last| {
            next(slugs, seat(slug, last), holds(50_000), "hâlâ çalışmıyor")
        };
        assert_eq!(again(CLAUDE, OPUS, Low), (OPUS.into(), High));
        assert_eq!(again(CLAUDE, OPUS, Medium), (OPUS.into(), High));
        // Fable is kept for reviews, so nothing better is left in the tool.
        assert_eq!(again(CLAUDE, OPUS, High), (OPUS.into(), Max));
        assert_eq!(again(CLAUDE, SONNET, High), (OPUS.into(), High));
        // Another tool knows nothing of the work: only when all else has failed.
        let both = &[SONNET, ASTRA, TERRA];
        assert_eq!(again(both, SONNET, High), (SONNET.into(), Max));
        assert_ne!(again(both, SONNET, Max).0, SONNET);
        let failed = Seat {
            did_not_pass: true,
            ..seat(SONNET, High)
        };
        let fault = "The total is wrong when the list is empty";
        assert_eq!(next(CLAUDE, failed, holds(50_000), fault).0, OPUS);
    }

    #[test]
    fn a_model_without_a_higher_level_does_not_keep_what_fails() {
        let again = |slugs: &[&str], levels: &[&str], last| {
            let (router, mut models) = connected(slugs);
            let sonnet = models.iter_mut().find(|model| model.slug == SONNET);
            let sonnet = sonnet.expect("Sonnet");
            sonnet.effort_levels = levels.iter().map(ToString::to_string).collect();
            sonnet.supports_effort = !levels.is_empty();
            let seat = Seat {
                effort: last,
                ..seat(SONNET, High)
            };
            let known = (router, models);
            next_of(known, seat, holds(50_000), "hâlâ çalışmıyor", false).0
        };
        let both = &[SONNET, ASTRA, TERRA];
        assert_ne!(again(both, &["low", "medium", "high"], Some(High)), SONNET);
        assert_eq!(
            again(both, &["low", "medium", "high"], Some(Medium)),
            SONNET
        );
        assert_eq!(again(CLAUDE, &[], None), OPUS);
    }

    #[test]
    fn a_missing_level_is_never_replaced_by_a_lower_one_when_there_is_a_higher() {
        let (_, models) = connected(CLAUDE);
        for (levels, wanted) in [
            (&["low", "high", "max"][..], [Low, High, High, Max]),
            (&["low", "high"], [Low, High, High, High]),
            (&["low", "medium", "high", "max"], [Low, Medium, High, Max]),
        ] {
            let model = ProviderModelSpec {
                effort_levels: levels.iter().map(ToString::to_string).collect(),
                ..models[0].clone()
            };
            let fitting = [Low, Medium, High, Max].map(|level| fitting_effort(&model, level));
            assert_eq!(fitting, wanted.map(Some), "{levels:?}");
        }
        let without = ProviderModelSpec {
            supports_effort: false,
            ..models[0].clone()
        };
        assert_eq!(fitting_effort(&without, Medium), None);
    }

    #[test]
    fn a_hard_task_that_never_ran_goes_to_the_model_that_was_to_do_it() {
        // Sonnet gave the answer before it. The router works with the category of the task.
        let after = |is_unanswered| {
            let (router, models) = connected(CLAUDE);
            let allowed: HashSet<String> = CLAUDE.iter().map(ToString::to_string).collect();
            let task = mirk_core::classify_in_chat("devam et", &[HARD], 20_000);
            let (mode, none) = (RoutingMode::Balanced, HashSet::new());
            let routed =
                router.route_with_connections("s", &task, mode, 2.0, &none, Some(&allowed), None);
            let message = NextMessage {
                prompt: "devam et",
                task: &task,
                models: &models,
                allowed: &allowed,
                mode,
                effort: None,
                is_unanswered,
            };
            let known = (seat(SONNET, High), holds(20_000));
            let choice = message.settle(&router, Some(&known), routed, None).0;
            choice.expect("a model").selected_model_slug
        };
        assert_eq!(after(true), OPUS);
        assert_eq!(after(false), SONNET);
    }

    #[test]
    fn a_model_that_cannot_work_holds_nothing() {
        // Picked by the person before; Auto keeps it for reviews.
        assert_ne!(
            next(CLAUDE, seat(FABLE, High), holds(50_000), HARD).0,
            FABLE
        );
        assert_ne!(
            next(CLAUDE, seat("gone", High), holds(50_000), HARD).0,
            "gone"
        );
    }

    #[test]
    fn after_a_long_break_the_choice_is_free_within_the_tool() {
        let old = |state| Memory {
            state,
            ..holds(300_000)
        };
        let after = |state, prompt| next(CLAUDE, seat(SONNET, High), old(state), prompt).0;
        assert_eq!(after(State::Expired(180), HARD), OPUS);
        assert_eq!(
            after(State::Expired(180), "Fix the typo in the footer"),
            SONNET
        );
        assert_eq!(after(State::Compacted, HARD), OPUS);
        assert_eq!(after(State::Unknown, HARD), OPUS);
        assert_eq!(after(State::Warm, HARD), SONNET);
    }

    #[test]
    fn a_chat_that_a_tool_knows_is_not_given_to_another_one_easily() {
        let both = &[SONNET, SOL];
        let new = Memory {
            has_session: false,
            ..holds(4_000)
        };
        let small = next(both, seat(SONNET, High), new, HARD).0;
        let known = next(both, seat(SONNET, High), holds(120_000), HARD).0;
        assert_eq!((small.as_str(), known.as_str()), (SOL, SONNET));
    }

    #[test]
    fn several_models_share_only_the_work_of_a_small_chat() {
        let (router, models) = connected(CLAUDE);
        let allowed: HashSet<String> = CLAUDE.iter().map(ToString::to_string).collect();
        let (task, mode) = (mirk_core::classify_task(HARD, 0), RoutingMode::Balanced);
        let none = HashSet::new();
        let routed =
            router.route_with_connections("s", &task, mode, 2.0, &none, Some(&allowed), None);
        let routed = routed.expect("a model");
        let message = NextMessage {
            prompt: HARD,
            task: &task,
            models: &models,
            allowed: &allowed,
            mode,
            effort: None,
            is_unanswered: false,
        };
        let is_shared = |tokens| {
            let plan = DecompositionPlan {
                is_multi_agent: true,
                steps: Vec::new(),
                monolithic_routing: routed.clone(),
                single_agent_utility: 0.0,
                multi_agent_utility: 1.0,
                handoff_penalty_total: 0.0,
                net_utility_gain: 1.0,
                distinct_model_count: 2,
                requires_human_approval: false,
                recommended_arbiter: None,
                rationale: String::new(),
            };
            let known = (seat(OPUS, High), holds(tokens));
            let settled = message.settle(&router, Some(&known), Some(routed.clone()), Some(plan));
            settled.1.is_some()
        };
        assert!(is_shared(9_000));
        assert!(!is_shared(40_000));
    }

    #[test]
    fn what_a_chat_holds_comes_from_its_own_tool() {
        let (_, models) = connected(CLAUDE);
        let opus = models.iter().find(|model| model.slug == OPUS).unwrap();
        let now = Utc::now();
        let last = |minutes: i64, model: &str, context| {
            Some(mirk_store::LastCall {
                at: now - chrono::Duration::minutes(minutes),
                model: model.into(),
                context,
            })
        };
        let of = |last, compacted| Memory::of(last, opus, (compacted, true), 9_000, now);
        let warm = of(last(50, &opus.name, 70_000), false);
        assert_eq!(
            (warm.tokens, warm.is_told, warm.state),
            (70_000, true, State::Warm)
        );
        assert_eq!(of(last(60, &opus.name, 1), false).state, State::Expired(60));
        // Another model of the tool answered last: this one has nothing ready.
        assert_eq!(of(last(5, "Sonnet", 1), false).state, State::Expired(5));
        let silent = of(last(5, &opus.name, 0), false);
        assert_eq!((silent.tokens, silent.is_told), (9_000, false));
        assert_eq!(of(None, false).state, State::Unknown);
        let short = of(last(5, &opus.name, 70_000), true);
        assert_eq!((short.tokens, short.state), (9_000, State::Compacted));
    }

    /// An answer to `asked`, of `slug`.
    fn said(chat: &mut Vec<ChatMessageRecord>, asked: &str, slug: &str, effort: &str) {
        let one = |role: &str, content: &str| {
            let id = format!("{role}-{}", chat.len());
            let message = serde_json::json!({"message_id": id, "thread_id": "t", "seq": 0,
                "role": role, "content": content, "needs_approval": false, "created_at": ""});
            serde_json::from_value::<ChatMessageRecord>(message).expect("a message")
        };
        let answer = ChatMessageRecord {
            model_slug: Some(slug.into()),
            effort: Some(effort.into()),
            ..one("assistant", "Done")
        };
        let question = one("user", asked);
        chat.extend([question, answer]);
    }

    #[test]
    fn a_question_on_the_side_does_not_hide_how_the_work_was_tried() {
        let mut chat = Vec::new();
        said(&mut chat, "Fix the crash in the parser", SONNET, "High");
        chat[1].arbiter = serde_json::from_value(serde_json::json!({
            "judge_model_slug": "", "judge_model_name": "", "verdict": NEEDS_CHANGES,
            "score": 40.0, "summary": "2 tests fail",
        }))
        .expect("a review");
        let tried = Seat {
            did_not_pass: true,
            ..seat(SONNET, High)
        };
        assert_eq!(Seat::of(&chat), Some(tried.clone()));
        said(&mut chat, "teşekkürler", SONNET, "Low");
        assert_eq!(Seat::of(&chat), Some(tried.clone()));
        let next = next(CLAUDE, tried, holds(50_000), "hâlâ çalışmıyor");
        assert_eq!(next, (OPUS.into(), High));
        // Another model has not tried it yet.
        said(&mut chat, "teşekkürler", OPUS, "Low");
        assert_eq!(Seat::of(&chat), Some(seat(OPUS, Low)));
        said(&mut chat, "Fix the typo in the footer", SONNET, "Low");
        assert_eq!(Seat::of(&chat), Some(seat(SONNET, Low)));
    }

    #[test]
    fn a_stopped_answer_counts_as_work_of_its_model() {
        let (_, models) = connected(CLAUDE);
        let opus = models.iter().find(|model| model.slug == OPUS).unwrap();
        let now = Utc::now();
        let ago = |minutes| now - chrono::Duration::minutes(minutes);
        let row = |model: &str| mirk_store::LastCall {
            at: ago(71),
            model: model.into(),
            context: 70_000,
        };
        let mut chat = Vec::new();
        said(&mut chat, "Fix the crash in the parser", OPUS, "High");
        let state = |row, chat: &[ChatMessageRecord]| {
            let last = at_work_until(row, chat, opus);
            Memory::of(Some(last), opus, (false, true), 0, now).state
        };
        assert_eq!(state(row(&opus.name), &chat), State::Expired(71));
        chat[1].created_at = ago(1).to_rfc3339();
        assert_eq!(state(row(&opus.name), &chat), State::Warm);
        // Its first answer in this chat was stopped.
        assert_eq!(state(row("Sonnet"), &chat), State::Warm);
        // Written in a terminal: nobody knows by which model.
        chat[1].selection_reason = Some(format!("{IMPORTED_FROM} Claude Code"));
        assert_eq!(state(row(&opus.name), &chat), State::Expired(71));
    }

    #[test]
    fn times_are_said_in_words() {
        assert_eq!(time_ago(1), "1 minute ago");
        assert_eq!(time_ago(80), "80 minutes ago");
        assert_eq!(time_ago(190), "3 hours ago");
        assert_eq!(time_ago(3000), "2 days ago");
    }
}
