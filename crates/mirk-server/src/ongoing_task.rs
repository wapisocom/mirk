//! What a message takes over from the task that is already under way in its chat.

use super::*;
use mirk_core::{classify_in_chat, message_kind, MessageKind, TaskProfile};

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
}

/// Looks at `prompt` together with the messages before it.
pub(crate) fn look_at(
    prompt: &str,
    earlier: &[ChatMessageRecord],
    context_tokens: usize,
) -> Ongoing {
    let asked: Vec<&str> = earlier
        .iter()
        .filter(|message| message.role == "user")
        .map(|message| message.content.as_str())
        .collect();
    let mut profile = classify_in_chat(prompt, &asked, context_tokens);
    let mut kept = None;
    if message_kind(prompt) == MessageKind::GoOn {
        kept = last_answer(earlier);
        if let Some(kept) = kept.as_mut().filter(|kept| kept.did_not_pass) {
            profile.is_second_try = true;
            // Going on as before would most likely end as before.
            kept.effort = kept.effort.map(EffortLevel::one_up);
        }
    }
    Ongoing { profile, kept }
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
            match message_kind(&message.content) {
                MessageKind::SmallTalk | MessageKind::Aside => {}
                MessageKind::GoOn if found.is_none() => {}
                _ => return found.or(tried),
            }
            (found, tried) = (None, None);
            continue;
        }
        let starts = |start: &str| message.message_id.starts_with(start);
        if message.role != "assistant" || starts("gate-") || starts("compact-") {
            continue;
        }
        let place = if starts("error-") {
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
        assert_eq!(look_at("Write a poem about rain", &chat, 0).kept, None);
        chat.drain(..2);
        chat.truncate(4);
        assert_eq!(look_at("Şimdi uygula", &chat, 0).kept, None);
    }
}
