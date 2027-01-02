//! What a message takes over from the task that is already under way in its chat.

use super::*;
use mirk_bridge::JudgedRequest;
use mirk_core::planning::PlanMark;
use mirk_core::{
    asks_to_try_again, classify_in_chat, is_fault_report, message_kind, says_still_wrong,
    MessageKind, TaskProfile,
};

/// The model and the effort of the last answer, for a message that only says "go on".
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Kept {
    pub slug: String,
    /// `None`: the provider's own setting.
    pub effort: Option<EffortLevel>,
    /// Its tests or its review failed, so `effort` is one level higher than it was.
    pub did_not_pass: bool,
}

pub(crate) struct Ongoing {
    pub profile: TaskProfile,
    pub kept: Option<Kept>,
    /// The task that the person says is still not right.
    pub still_wrong: Option<String>,
    /// The task at hand got no answer yet.
    pub is_unanswered: bool,
    /// "Try again" after an error: the complaint that it stands for.
    pub stands_for: Option<String>,
}

/// Looks at `prompt` together with the messages before it.
pub(crate) fn look_at(
    prompt: &str,
    earlier: &[ChatMessageRecord],
    context_tokens: usize,
) -> Ongoing {
    let asked: Vec<&str> = earlier
        .iter()
        .filter(|message| message.role == "user" && !starts_a_plan(message))
        .map(|message| message.content.as_str())
        .collect();
    let mut profile = classify_in_chat(prompt, &asked, context_tokens);
    let is_only_again = message_kind(prompt) == MessageKind::Unclear
        && asks_to_try_again(prompt)
        && !is_fault_report(prompt);
    let complaint = unanswered_complaint(earlier).filter(|_| is_only_again);
    profile.is_second_try |= complaint.is_some();
    // A limit or a sign-in that has ended says nothing about the work.
    profile.is_second_try &= was_answered(earlier);
    let mut kept = None;
    if message_kind(prompt) == MessageKind::GoOn {
        kept = last_answer(earlier);
        if let Some(kept) = kept.as_mut().filter(|kept| kept.did_not_pass) {
            profile.is_second_try = true;
            // Going on as before would most likely end as before.
            kept.effort = kept.effort.map(EffortLevel::one_up);
        }
    }
    let still_wrong = says_still_wrong(prompt).then(|| last_task(earlier));
    Ongoing {
        profile,
        kept,
        still_wrong: still_wrong.flatten(),
        is_unanswered: is_unanswered(earlier),
        stands_for: complaint.map(str::to_string),
    }
}

/// Such a message stands for the one that asked for the plan.
fn starts_a_plan(message: &ChatMessageRecord) -> bool {
    matches!(message.planning, Some(PlanMark::Started { .. }))
}

fn kind_of(message: &ChatMessageRecord) -> MessageKind {
    match starts_a_plan(message) {
        true => MessageKind::GoOn,
        false => message_kind(&message.content),
    }
}

fn is_note(message: &ChatMessageRecord) -> bool {
    Note::of(&message.message_id).is_some_and(|note| note != Note::Error)
}

fn is_error(message: &ChatMessageRecord) -> bool {
    Note::of(&message.message_id) == Some(Note::Error)
}

fn is_answer(message: &ChatMessageRecord) -> bool {
    message.role == "assistant" && Note::of(&message.message_id).is_none()
}

/// Whether the task at hand got more than an error.
fn was_answered(earlier: &[ChatMessageRecord]) -> bool {
    let newest = earlier.iter().rev().filter(|message| !is_note(message));
    let mut errors_only = false;
    for message in newest {
        if message.role == "assistant" {
            if !is_error(message) {
                return true;
            }
            errors_only = true;
        } else if errors_only
            && (starts_a_plan(message)
                || message_kind(&message.content) == MessageKind::Own
                    && !is_fault_report(&message.content))
        {
            return false;
        }
    }
    !errors_only
}

/// What the person wrote since the newest answer, the newest first.
fn unanswered(earlier: &[ChatMessageRecord]) -> impl Iterator<Item = &ChatMessageRecord> {
    let is_answer = |message: &&ChatMessageRecord| is_answer(message);
    let since = earlier.iter().rev().take_while(move |m| !is_answer(m));
    since.filter(|message| {
        message.role == "user"
            && message.selection_reason.as_deref() != Some(mirk_store::READ_DURING_ANSWER)
    })
}

/// Whether the newest task of the person has no answer: it was stopped at once, or it failed.
fn is_unanswered(earlier: &[ChatMessageRecord]) -> bool {
    unanswered(earlier).any(|m| starts_a_plan(m) || message_kind(&m.content) == MessageKind::Own)
}

/// The newest message about the work, when it is a complaint that got no answer.
fn unanswered_complaint(earlier: &[ChatMessageRecord]) -> Option<&str> {
    let is_about_it = |text: &&str| is_fault_report(text) || message_kind(text) == MessageKind::Own;
    let mut texts = unanswered(earlier).map(|message| message.content.as_str());
    let newest = texts.find(is_about_it);
    newest.filter(|text| is_fault_report(text))
}

/// The newest real answer: no error, no approval card and no note.
fn newest_answer(earlier: &[ChatMessageRecord]) -> Option<&ChatMessageRecord> {
    earlier.iter().rev().find(|message| is_answer(message))
}

/// The task of the last message that was about the work.
fn last_task(earlier: &[ChatMessageRecord]) -> Option<String> {
    let about_the_work = |message: &&ChatMessageRecord| {
        message.role == "user"
            && message.selection_reason.as_deref() != Some(mirk_store::READ_DURING_ANSWER)
            // A plan is no work yet.
            && message.planning != Some(PlanMark::Asked)
            && !matches!(
                kind_of(message),
                MessageKind::SmallTalk | MessageKind::Aside
            )
    };
    let last = earlier.iter().rev().find(about_the_work)?;
    last.message_id.strip_prefix("user-").map(str::to_string)
}

/// How many messages of the person back the task at hand is looked for.
const LOOK_BACK: usize = 12;

/// What the answer to `prompt` is measured by. "Apply it now" and "still broken" say nothing without
/// the task they belong to.
pub(crate) fn words_of_the_task(prompt: &str, earlier: &[ChatMessageRecord]) -> JudgedRequest {
    let mut request = JudgedRequest {
        message: prompt.to_string(),
        ..JudgedRequest::default()
    };
    let kind = message_kind(prompt);
    let is_fault = is_fault_report(prompt);
    if !is_fault && matches!(kind, MessageKind::Own | MessageKind::SmallTalk) {
        return request;
    }
    if kind != MessageKind::Own {
        let last = newest_answer(earlier);
        request.before = last.map(|answer| redact_sensitive_text(&answer.content));
    }
    if kind == MessageKind::Aside && !is_fault {
        return request;
    }
    let asked = earlier
        .iter()
        .rev()
        .filter(|message| message.role == "user");
    let mut later = Vec::new();
    for message in asked.take(LOOK_BACK) {
        let text = message.content.as_str();
        let added = message.selection_reason.as_deref() == Some(mirk_store::READ_DURING_ANSWER);
        match kind_of(message) {
            _ if added || is_fault_report(text) => {}
            MessageKind::Own => {
                later.push(redact_sensitive_text(text));
                break;
            }
            MessageKind::Unclear => {}
            MessageKind::GoOn | MessageKind::SmallTalk | MessageKind::Aside => continue,
        }
        later.push(redact_sensitive_text(text));
    }
    // Without a message that says it clearly, the oldest one is the nearest to it.
    request.task = later.pop();
    later.reverse();
    request.later = later;
    request
}

/// The last answer to the task at hand, not to small talk or a question on the side. When the task
/// failed, the model and effort it was tried with.
fn last_answer(earlier: &[ChatMessageRecord]) -> Option<Kept> {
    let mut found: Option<Kept> = None;
    let mut tried: Option<Kept> = None;
    for message in earlier.iter().rev() {
        if message.selection_reason.as_deref() == Some(mirk_store::READ_DURING_ANSWER) {
            // Only a part of the message before it.
            continue;
        }
        if message.role == "user" {
            match kind_of(message) {
                MessageKind::SmallTalk | MessageKind::Aside => {}
                MessageKind::GoOn if found.is_none() => {}
                _ => return found.or(tried),
            }
            (found, tried) = (None, None);
            continue;
        }
        if message.role != "assistant" || is_note(message) {
            continue;
        }
        let place = if is_error(message) {
            &mut tried
        } else {
            &mut found
        };
        if let (None, Some(slug), Some(label)) = (&place, &message.model_slug, &message.effort) {
            let effort = EffortLevel::from_label(label);
            if slug != COMPACT_CHECKPOINT_SLUG && (effort.is_some() || label == PROVIDER_DEFAULT) {
                let review = message.arbiter.as_ref();
                *place = Some(Kept {
                    slug: slug.clone(),
                    effort,
                    did_not_pass: review.is_some_and(|review| review.verdict == NEEDS_CHANGES),
                });
            }
        }
    }
    found
}

/// `level`, or the next lower one that the model can be asked for.
pub(crate) fn nearest_effort(spec: &ProviderModelSpec, level: EffortLevel) -> Option<EffortLevel> {
    let lower = EffortLevel::ALL.into_iter().rev();
    lower
        .filter(|other| *other <= level)
        .find(|other| spec.chat_effort(Some(*other), None).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, id: &str, content: &str, slug: &str, effort: &str) -> ChatMessageRecord {
        let some = |text: &str| (!text.is_empty()).then(|| text.to_string());
        ChatMessageRecord {
            message_id: id.into(),
            thread_id: "t".into(),
            seq: 0,
            role: role.into(),
            content: content.into(),
            model_slug: some(slug),
            model_name: some(slug),
            effort: some(effort),
            selection_reason: None,
            saved_tokens_pct: None,
            code_diff: None,
            handoff: None,
            arbiter: None,
            pictures: Vec::new(),
            work: None,
            planning: None,
            plan_state: None,
            needs_approval: false,
            created_at: String::new(),
        }
    }

    #[test]
    fn work_that_did_not_pass_goes_on_with_more_effort() {
        let answer = |verdict: &str| {
            let mut answer = message("assistant", "m1", "Done", "opus", "Medium");
            answer.arbiter = serde_json::from_value(serde_json::json!({
                "judge_model_slug": "", "judge_model_name": "", "verdict": verdict,
                "score": 40.0, "summary": "2 tests fail",
            }))
            .expect("a review");
            vec![message("user", "u1", "Fix the login bug", "", ""), answer]
        };
        let failed = answer(NEEDS_CHANGES);
        let next = look_at("devam et", &failed, 0);
        assert!(next.profile.is_second_try);
        assert_eq!(next.kept.unwrap().effort, Some(EffortLevel::High));
        // Small talk or a compacted chat in between does not make it right.
        let mut later = failed.clone();
        later.push(message("user", "u2", "teşekkürler", "", ""));
        later.push(message("assistant", "m2", "Rica ederim", "haiku", "Low"));
        later.push(message("assistant", "compact-1", "Summary", "", ""));
        let next = look_at("devam et", &later, 0);
        assert!(next.profile.is_second_try);
        assert_eq!(next.kept.unwrap().effort, Some(EffortLevel::High));
        let next = look_at("devam et", &answer("approved"), 0);
        assert!(!next.profile.is_second_try);
        assert_eq!(next.kept.unwrap().effort, Some(EffortLevel::Medium));
        // Something else has not been tried.
        let other = look_at("Write a poem about rain", &failed, 0).profile;
        assert!(!other.is_second_try);
    }

    #[test]
    fn a_complaint_that_got_an_error_still_counts_when_it_is_sent_again() {
        let mut chat = vec![
            message("user", "u1", "Fix the crash in the parser", "", ""),
            message("assistant", "m1", "Done", "opus", "High"),
            message("user", "u2", "hâlâ çalışmıyor", "", ""),
            message(
                "assistant",
                "error-2",
                "The sign-in has ended",
                "opus",
                "High",
            ),
        ];
        assert!(look_at("hâlâ çalışmıyor", &chat, 0).profile.is_second_try);
        for complaint in ["hâlâ çalışmıyor", "olmadı"] {
            chat[2].content = complaint.into();
            for again in ["try again", "tekrar dene"] {
                let next = look_at(again, &chat, 0);
                assert!(next.profile.is_second_try, "{again}");
                assert_eq!(next.stands_for.as_deref(), Some(complaint));
                assert_eq!(next.still_wrong, None);
            }
        }
        for wish in ["Add a dark theme", "Butonu mavi yap"] {
            let next = look_at(wish, &chat, 0);
            assert!(!next.profile.is_second_try, "{wish}");
            assert_eq!(next.stands_for, None, "{wish}");
        }
        assert_eq!(look_at("try again", &chat[..2], 0).stands_for, None);
        chat.remove(1);
        assert!(!look_at("try again", &chat, 0).profile.is_second_try);
        assert!(!look_at("hâlâ çalışmıyor", &chat, 0).profile.is_second_try);
    }

    #[test]
    fn go_on_keeps_the_last_real_answer() {
        let mut chat = vec![
            message("user", "u1", "Plan the payment service migration", "", ""),
            message("assistant", "m1", "The plan", "opus", "Max"),
            message("user", "u2", "teşekkürler", "", ""),
            message("assistant", "m2", "Rica ederim", "haiku", "Low"),
            message("user", "u3", "devam et", "", ""),
            message("assistant", "error-3", "limit", "opus", "Max"),
        ];
        let kept = Kept {
            slug: "opus".into(),
            effort: Some(EffortLevel::Max),
            did_not_pass: false,
        };
        assert_eq!(look_at("Şimdi uygula", &chat, 0).kept, Some(kept.clone()));
        chat.push(message("user", "u4", "Bu ne demek?", "", ""));
        chat.push(message("assistant", "m4", "It means", "haiku", "Low"));
        assert_eq!(look_at("Şimdi uygula", &chat, 0).kept, Some(kept.clone()));
        // Not the small task before the one that failed.
        let css = message("user", "u5", "Fix the css of the navbar", "", "");
        let done = message("assistant", "m5", "Done", "haiku", "Low");
        let large = message("user", "u6", "Redesign the architecture", "", "");
        let failed = message("assistant", "error-6", "limit", "opus", "Max");
        let failed = [css, done, large, failed];
        assert_eq!(look_at("devam et", &failed, 0).kept, Some(kept));
        assert_eq!(look_at("devam et", &failed[..3], 0).kept, None);
        assert!(look_at("devam et", &failed[..3], 0).is_unanswered);
        assert!(look_at("try again", &failed, 0).is_unanswered);
        assert!(!look_at("devam et", &failed[..2], 0).is_unanswered);
        assert!(!look_at("devam et", &chat, 0).is_unanswered);
        assert_eq!(look_at("Write a poem about rain", &chat, 0).kept, None);
        chat.drain(..2);
        chat.truncate(4);
        assert_eq!(look_at("Şimdi uygula", &chat, 0).kept, None);
    }

    #[test]
    fn a_started_plan_stands_for_the_message_that_asked_for_it() {
        let marked = |id: &str, role: &str, content: &str, planning| ChatMessageRecord {
            planning: Some(planning),
            ..message(role, id, content, "opus", "High")
        };
        // What the person wrote to start it is no task, whatever it says.
        let started = PlanMark::Started {
            plan: "m1".into(),
            cut: false,
        };
        let task = "Fix the discount in src/cart.js";
        let mut chat = vec![
            marked("user-1", "user", task, PlanMark::Asked),
            marked(
                "m1",
                "assistant",
                "1. Count it",
                PlanMark::Proposed { said: None },
            ),
            marked("user-2", "user", "Write it with tests", started),
        ];
        assert!(look_at("devam et", &chat, 0).is_unanswered);
        chat.push(message("assistant", "m2", "Done", "opus", "High"));
        let next = words_of_the_task("devam et", &chat);
        assert_eq!(next.task.as_deref(), Some(task));
        assert_eq!(next.before.as_deref(), Some("Done"));
        // The work is what did not go well, not the plan.
        let next = look_at("hâlâ çalışmıyor", &chat, 0);
        assert!(next.profile.is_second_try);
        assert_eq!(next.still_wrong.as_deref(), Some("2"));
    }

    #[test]
    fn a_complaint_counts_only_against_an_answer() {
        let mut chat = vec![
            message("user", "user-1", "Fix the crash in the parser", "", ""),
            message("assistant", "error-1", "limit", "opus", "High"),
        ];
        assert!(!look_at("hâlâ çalışmıyor", &chat, 0).profile.is_second_try);
        chat.push(message("assistant", "m1", "Done", "opus", "High"));
        chat.push(message("user", "user-2", "teşekkürler", "", ""));
        chat.push(message("assistant", "m2", "Rica ederim", "opus", "Low"));
        let next = look_at("hâlâ çalışmıyor", &chat, 0);
        assert!(next.profile.is_second_try);
        assert_eq!(next.still_wrong.as_deref(), Some("1"));
        assert_eq!(look_at("Add a dark theme", &chat, 0).still_wrong, None);
    }

    #[test]
    fn the_judge_reads_the_task_and_not_only_go_on() {
        let chat = [
            message("user", "user-0", "Write a poem about rain", "", ""),
            message("assistant", "m0", "Rain", "opus", "Low"),
            message("user", "user-1", "Fix the discount in src/cart.js", "", ""),
            message(
                "assistant",
                "m1",
                "Which place, top or bottom?",
                "opus",
                "High",
            ),
            message("user", "user-2", "the second option", "", ""),
            message("assistant", "m2", "Done", "opus", "High"),
            message("user", "user-3", "thanks", "", ""),
            message("assistant", "m3", "Welcome", "opus", "Low"),
            message("user", "user-4", "hala olmuyor", "", ""),
            message("assistant", "m4", "Now it does", "opus", "High"),
            message("assistant", "error-5", "limit", "opus", "High"),
        ];
        let next = words_of_the_task("devam et", &chat);
        assert_eq!(
            next.task.as_deref(),
            Some("Fix the discount in src/cart.js")
        );
        assert_eq!(next.later, ["the second option", "hala olmuyor"]);
        assert_eq!(next.before.as_deref(), Some("Now it does"));
        assert_eq!(next.message, "devam et");

        // Nothing says clearly what it is about: then all of it counts.
        let vague = &chat[4..7];
        let next = words_of_the_task("devam et", vague);
        assert_eq!(next.task.as_deref(), Some("the second option"));
        assert_eq!(next.later.len(), 0);

        let own = words_of_the_task("Check the login form for sql injection", &chat);
        assert_eq!((own.task, own.before, own.later.len()), (None, None, 0));
        let aside = words_of_the_task("bu ne demek?", &chat);
        assert_eq!(aside.task, None);
        assert_eq!(aside.before.as_deref(), Some("Now it does"));

        let key = "sk-ant-1234567890abcdef";
        let secret = format!("Fix the login, the key is {key}");
        let secret = [message("user", "user-1", &secret, "", "")];
        let task = words_of_the_task("devam et", &secret).task.unwrap();
        assert!(!task.contains(key), "{task}");
    }
}
