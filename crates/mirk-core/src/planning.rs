//! A message can ask for a plan first. The answer is then a plan, and the work begins when the person
//! starts it. The plan is a message like any other: only its mark tells it apart, and what became of
//! it is read from the messages after it. So nothing can be out of date after a crash.

use crate::router::{fold_text, tokenize_words};
use crate::Note;
use serde::{Deserialize, Serialize};

/// What a message has to do with a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum PlanMark {
    /// The person wants a plan.
    Asked,
    /// This answer is a plan.
    Proposed {
        /// What the tool wrote beside it, such as the answer to a question about the last plan.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        said: Option<String>,
    },
    /// The person started the plan of this message.
    Started {
        plan: String,
        /// The work was stopped, or Mirk was closed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
}

/// So begins what Mirk tells a tool when the person starts a plan.
pub const APPROVED: &str = "The person approved";

/// Goes to a tool that has no signal of its own for a plan, see [`plan_in`].
pub const BETWEEN_LINES: &str = "[Put the plan between a line with only <plan> and a line with only \
                                 </plan>. If you must ask something first, ask it and write no plan.]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    Waiting,
    /// The person wrote about something else since.
    Left,
    Started,
    /// The work ended with an error or was stopped.
    Unfinished,
    /// There is a newer plan.
    Changed,
}

impl PlanState {
    pub fn can_start(self) -> bool {
        matches!(self, Self::Waiting | Self::Left | Self::Unfinished)
    }
}

/// A message as [`plan_states`] sees it. What an agent read during an answer is none: it belongs to
/// the message before it.
#[derive(Debug, Clone, Copy)]
pub struct Marked<'a> {
    pub id: &'a str,
    pub is_person: bool,
    pub mark: Option<&'a PlanMark>,
}

/// What became of each plan of a chat, in the order of its messages.
pub fn plan_states<'a>(
    messages: impl IntoIterator<Item = Marked<'a>>,
) -> Vec<(&'a str, PlanState)> {
    let mut plans: Vec<(&str, PlanState)> = Vec::new();
    // The plan that the last message of the person started.
    let mut begun: Option<usize> = None;
    for Marked {
        id,
        is_person,
        mark,
    } in messages
    {
        if !is_person {
            if matches!(mark, Some(PlanMark::Proposed { .. })) {
                if let Some((_, state)) = plans.last_mut().filter(|(_, state)| state.can_start()) {
                    *state = PlanState::Changed;
                }
                plans.push((id, PlanState::Waiting));
            } else if Note::of(id) == Some(Note::Error) {
                if let Some(at) = begun.filter(|at| at + 1 == plans.len()) {
                    plans[at].1 = PlanState::Unfinished;
                }
            }
            continue;
        }
        let mut was_cut = false;
        begun = match mark {
            Some(PlanMark::Started { plan, cut }) => {
                was_cut = *cut;
                plans.iter().position(|(id, _)| id == plan)
            }
            _ => None,
        };
        if let Some(at) = begun {
            // Only the newest plan can be started again.
            plans[at].1 = match was_cut && at + 1 == plans.len() {
                true => PlanState::Unfinished,
                false => PlanState::Started,
            };
        } else if let Some((_, state)) = plans.last_mut() {
            *state = match *state {
                PlanState::Waiting => PlanState::Left,
                PlanState::Unfinished => PlanState::Started,
                other => other,
            };
        }
    }
    plans
}

/// A plan, and what the tool wrote beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proposal {
    pub plan: String,
    pub said: Option<String>,
}

impl Proposal {
    /// Some tools also write the plan as text, or only name it. That says nothing more.
    pub fn new(plan: &str, beside: &str) -> Self {
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let (plan, beside) = (plan.trim(), beside.trim());
        let (whole, said) = (words(plan), words(beside));
        let is_more = !said.is_empty() && !said.contains(&whole) && !whole.contains(&said);
        Self {
            plan: plan.to_string(),
            said: is_more.then(|| beside.to_string()),
        }
    }

    pub fn mark(&self) -> PlanMark {
        PlanMark::Proposed {
            said: self.said.clone(),
        }
    }
}

/// The plan in an answer of a tool that has no signal of its own for one.
pub fn plan_in(reply: &str) -> Option<Proposal> {
    let lines: Vec<&str> = reply.lines().collect();
    let line = |tag: &str| lines.iter().position(|line| line.trim() == tag);
    if let Some(begin) = line("<plan>") {
        let rest = &lines[begin + 1..];
        let end = rest.iter().position(|line| line.trim() == "</plan>");
        let end = end.unwrap_or(rest.len());
        let plan = rest[..end].join("\n");
        if !plan.trim().is_empty() {
            let after = rest.get(end + 1..).unwrap_or_default().join("\n");
            let beside = [lines[..begin].join("\n"), after];
            let beside = beside.each_ref().map(|part| part.trim());
            return Some(Proposal::new(&plan, &beside.join("\n\n")));
        }
    }
    let mut written = lines.iter().map(|line| line.trim());
    let count = written.clone().filter(|line| !line.is_empty()).count();
    let last = written.rfind(|line| !line.is_empty())?;
    let last = last.trim_end_matches(|c: char| "\"'”’)*_".contains(c));
    let asks = last.ends_with(['?', '？', '؟']);
    // A plan has parts. One sentence is an answer.
    (!asks && count >= 3).then(|| Proposal::new(reply, ""))
}

/// What starts a plan that waits, when it is the whole message. Everything else changes the plan: a
/// "yes, but" must not begin the work.
const AGREED: [&str; 24] = [
    "ok",
    "okay",
    "yes",
    "yes please",
    "go",
    "go ahead",
    "start",
    "start it",
    "do it",
    "looks good",
    "lgtm",
    "approved",
    "evet",
    "tamam",
    "olur",
    "basla",
    "uygula",
    "plani uygula",
    "onayliyorum",
    "onay",
    "evet basla",
    "tamam basla",
    "evet uygula",
    "tamam uygula",
];

/// Whether the message says nothing but that the plan is good.
pub fn agrees(prompt: &str) -> bool {
    let folded = fold_text(prompt);
    !prompt.contains(['?', '？', '؟']) && AGREED.contains(&&*tokenize_words(&folded).join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use PlanState::{Changed, Left, Started, Unfinished, Waiting};

    /// `"ask plan p1"`: messages in short. `>p1` starts the plan p1, and `|p1` was cut off.
    fn states(chat: &str) -> Vec<(String, PlanState)> {
        let marks: Vec<(&str, bool, Option<PlanMark>)> = chat
            .split(' ')
            .map(|word| match word.as_bytes()[0] {
                b'?' => (word, true, Some(PlanMark::Asked)),
                b'u' => (word, true, None),
                b'p' => (word, false, Some(PlanMark::Proposed { said: None })),
                begin @ (b'>' | b'|') => {
                    let (plan, cut) = (word[1..].to_string(), begin == b'|');
                    (word, true, Some(PlanMark::Started { plan, cut }))
                }
                _ => (word, false, None),
            })
            .collect();
        let messages = marks.iter().map(|(id, is_person, mark)| Marked {
            id,
            is_person: *is_person,
            mark: mark.as_ref(),
        });
        let states = plan_states(messages).into_iter();
        states.map(|(id, state)| (id.to_string(), state)).collect()
    }

    #[test]
    fn the_messages_after_a_plan_say_what_became_of_it() {
        let cases: [(&str, &[PlanState]); 20] = [
            ("u a", &[]),
            ("? p1", &[Waiting]),
            ("? p1 >p1", &[Started]),
            ("? p1 >p1 a u", &[Started]),
            ("? p1 ? p2", &[Changed, Waiting]),
            // The new plan did not come.
            ("? p1 ? error-t2", &[Left]),
            ("? p1 u a", &[Left]),
            ("? p1 u a >p1 a", &[Started]),
            ("? p1 u a ? p2", &[Changed, Waiting]),
            ("? p1 >p1 error-t2", &[Unfinished]),
            ("? p1 >p1 error-t2 >p1 a", &[Started]),
            // Whoever goes on in words needs no button any more.
            ("? p1 >p1 error-t2 u a", &[Started]),
            ("? p1 >p1 a ? p2 u error-t3", &[Started, Left]),
            ("? p1 |p1", &[Unfinished]),
            ("? p1 |p1 a >p1", &[Started]),
            ("? p1 |p1 a u", &[Started]),
            ("? p1 |p1 a ? p2", &[Started, Waiting]),
            // Notes of Mirk change nothing.
            ("? p1 restore-9 gate-t", &[Waiting]),
            // Only the newest one can be unfinished.
            ("? p1 u ? p2 >p1 error-t", &[Started, Waiting]),
            (">gone a", &[]),
        ];
        for (chat, expected) in cases {
            let states: Vec<_> = states(chat).into_iter().map(|(_, state)| state).collect();
            assert_eq!(states, expected, "{chat}");
        }
    }

    #[test]
    fn a_plan_is_found_in_an_answer() {
        let plan = |reply| plan_in(reply);
        let some = |plan: &str| Some(Proposal::new(plan, ""));
        let found = plan("I looked.\n\n<plan>\r\n1. A\r\n2. B\r\n</plan>\nTell me.").unwrap();
        assert_eq!(found.plan, "1. A\n2. B");
        assert_eq!(found.said.as_deref(), Some("I looked.\n\nTell me."));
        assert_eq!(plan("<plan>\n1. A\n2. B"), some("1. A\n2. B"));
        assert_eq!(
            plan("Here it is\n1. A\n\n2. B\n"),
            some("Here it is\n1. A\n\n2. B")
        );
        let code = "In HTML `<plan>` is no tag.\nSo\nno.";
        assert_eq!(plan(code), some(code));
        // The plan as text again, or its first words.
        for beside in ["", " ", "1. A  2. B", "So: 1. A\n\n2. B", "1. A"] {
            assert_eq!(Proposal::new("1. A\n2. B", beside).said, None, "{beside}");
        }
        for none in [
            "",
            "It is a small web server.",
            "Some text\nand more\nPostgres or SQLite?",
            "a\nb\n**Hangi veritabanı?**\n",
            "<plan>\n</plan>",
        ] {
            assert_eq!(plan(none), None, "{none}");
        }
    }

    #[test]
    fn only_a_plain_yes_starts_a_plan() {
        for yes in [
            "ok",
            "OK!",
            "Go ahead.",
            "Başla",
            "BAŞLA 👍",
            "planı uygula",
            "  evet \n",
        ] {
            assert!(agrees(yes), "{yes}");
        }
        for no in [
            "",
            "ok?",
            "yes, but use Postgres",
            "tamam ama testleri de ekle",
            "fix these",
            "start with the tests",
            "evet mi",
        ] {
            assert!(!agrees(no), "{no}");
        }
    }

    #[test]
    fn a_mark_is_written_in_words() {
        let started = PlanMark::Started {
            plan: "m".into(),
            cut: false,
        };
        let json = serde_json::to_string(&started).unwrap();
        assert_eq!(json, r#"{"is":"started","plan":"m"}"#);
        let asked: PlanMark = serde_json::from_str(r#"{"is":"asked","later":1}"#).unwrap();
        assert_eq!(asked, PlanMark::Asked);
    }
}
