//! Whole invented chats, run through the choice of the model without asking any model.
//!
//! A single message says little about Auto: whether it holds a model, and what it does after a
//! failure, only shows over a chat.

use super::*;
use crate::ongoing_task::{look_at, nearest_effort, Ongoing};
use crate::staying::{Memory, NextMessage, Seat};
use mirk_core::{embedded_benchlm_catalog, message_kind, still_fails, MessageKind};

/// What became of the answer to a message.
#[derive(Clone, Copy, PartialEq)]
enum Went {
    Well,
    /// Its tests or its review failed.
    Wrong,
}
use Went::{Well, Wrong};

struct Said {
    text: &'static str,
    went: Went,
    /// What the tool has in mind after the answer.
    context: u64,
}

const fn said(text: &'static str, went: Went, context: u64) -> Said {
    Said {
        text,
        went,
        context,
    }
}

struct Chat {
    name: &'static str,
    said: &'static [Said],
}

const CHATS: &[Chat] = &[
    Chat {
        name: "shop, a day of work",
        said: &[
            said("Add a discount code field to the checkout page and save it with the order", Well, 32_000),
            said("What does this mean?", Well, 33_000),
            said("Now show the discount in the order summary too", Well, 48_000),
            said("The total is wrong when two codes are used", Wrong, 61_000),
            said("still wrong", Well, 74_000),
            said("thanks", Well, 74_500),
            said("Write a test for the discount calculation", Well, 83_000),
            said("Rename the variable dc to discountCode everywhere", Well, 90_000),
            said("Why is the query on the orders table so slow?", Well, 104_000),
            said("apply it now", Well, 118_000),
            said("Make the button on that page a little smaller", Well, 121_000),
            said("Update the README with the new field", Well, 126_000),
            said("continue with the rest", Well, 139_000),
        ],
    },
    Chat {
        name: "a login fault, in Turkish",
        said: &[
            said("Giriş sayfasında şifre doğru olsa bile hata veriyor, bulup düzelt", Wrong, 41_000),
            said("hala olmuyor", Wrong, 58_000),
            said("olmadı, yine aynı", Well, 77_000),
            said("teşekkürler", Well, 77_500),
            said("Hata mesajını daha anlaşılır yaz", Well, 80_000),
            said("aynısını kayıt sayfası için de yap", Well, 95_000),
            said("Testleri çalıştır", Well, 99_000),
        ],
    },
    Chat {
        name: "small things first, then a large one",
        said: &[
            said("Fix the typo in the footer", Well, 24_000),
            said("Make the logo a bit larger", Well, 27_000),
            said(
                "Redesign the architecture of the payment service: split it into an api, a worker \
                 and a ledger, keep the old endpoints working and write down the migration plan",
                Well,
                88_000,
            ),
            said("Start with the first step of the plan", Well, 120_000),
            said("continue", Well, 150_000),
            said("Is this ready?", Well, 151_000),
            said("Check the new endpoints for security holes such as sql injection", Well, 171_000),
        ],
    },
    Chat {
        name: "a page, in Turkish",
        said: &[
            said("Ana sayfaya koyu tema ekle ve seçimi tarayıcıda sakla", Well, 36_000),
            said("Butonlar koyu temada okunmuyor", Well, 45_000),
            said("rengi biraz daha açık olsun", Well, 47_000),
            said("Menüyü telefonda da düzgün göster", Well, 59_000),
            said("bu ne demek?", Well, 60_000),
            said("devam et", Well, 71_000),
            said("Sayfanın yüklenmesi çok yavaş, nedenini araştır", Well, 90_000),
            said("Önerdiğin değişiklikleri uygula", Well, 104_000),
        ],
    },
    Chat {
        name: "orders and a basket, with breaks",
        said: &[
            said("Siparişler iki kez işleniyor: src/orders/worker.rs içindeki kuyruk işçisini incele ve hatayı bul", Well, 30_000),
            said("Bu neden oluyor?", Well, 31_000),
            said("Tamam, düzelt", Well, 45_000),
            said("hâlâ aynı sipariş iki kez işleniyor", Well, 60_000),
            said("teşekkürler, şimdi oldu", Well, 60_000),
            said("README'ye bu ayarı ekle", Well, 64_000),
            said("Now add a test for two workers running at the same time", Well, 80_000),
            said("devam et", Well, 95_000),
            said("Sepet sayfasındaki butonu mavi yap", Well, 98_000),
            said("What does this log line mean?", Well, 99_000),
            said("Ödeme servisinin giriş kontrolünü güvenlik açısından incele", Well, 130_000),
            said("önerdiğin değişiklikleri yap", Well, 150_000),
            said("Sürüm notunu yaz", Well, 155_000),
        ],
    },
];

/// One answer of a chat.
struct Answer {
    model: String,
    effort: EffortLevel,
    /// How good the model is at this kind of work, and how good the one before it would have been.
    strength: Option<(f64, f64)>,
    is_reviewed: bool,
}

struct Run {
    answers: Vec<Answer>,
}

impl Run {
    fn changes(&self) -> usize {
        let pairs = self.answers.windows(2);
        pairs.filter(|two| two[0].model != two[1].model).count()
    }

    fn reviews(&self) -> usize {
        self.answers
            .iter()
            .filter(|answer| answer.is_reviewed)
            .count()
    }
}

/// `points`: how much better or worse than measured each model is, in turns.
fn router_with(models: &[&str], points: f64) -> SmartRouter {
    let mut catalog = embedded_benchlm_catalog();
    catalog.retain(|m| models.contains(&m.slug.as_str()));
    assert_eq!(
        catalog.len(),
        models.len(),
        "a model is missing in the built-in list"
    );
    for (at, model) in catalog.iter_mut().enumerate() {
        // As the providers list them.
        model.supports_local_bridge = true;
        let by = if at % 2 == 0 { points } else { -points };
        let scores = &mut model.categories;
        for score in [
            &mut scores.agentic,
            &mut scores.coding,
            &mut scores.reasoning,
            &mut scores.multimodal_grounded,
            &mut scores.instruction_following,
            &mut scores.math,
        ] {
            *score = score.map(|score| (score + by).min(100.0));
        }
        model.overall_score += by;
    }
    let mut router = SmartRouter::new();
    router.set_connected_catalog(catalog);
    router
}

fn specs(router: &SmartRouter) -> Vec<ProviderModelSpec> {
    let provider = |slug: &str| match &slug[..3] {
        "cla" => ProviderId::ClaudeCode,
        "gpt" => ProviderId::OpenAiCodex,
        _ => ProviderId::Antigravity,
    };
    let spec = |m: &mirk_core::BenchLmModelProfile| {
        serde_json::from_value(serde_json::json!({
            "slug": m.slug, "api_model_id": m.api_model_id, "name": m.name,
            "provider_id": provider(&m.slug), "company": "", "supports_effort": true,
            "context_window_tokens": m.context_window_tokens,
            "effort_levels": ["low", "medium", "high", "max"],
        }))
        .expect("a model")
    };
    router.catalog().iter().map(spec).collect()
}

fn record(role: &str, at: usize, content: &str) -> ChatMessageRecord {
    ChatMessageRecord {
        message_id: format!("{role}-{at}"),
        thread_id: "t".into(),
        seq: at as u64,
        role: role.into(),
        content: content.into(),
        model_slug: None,
        model_name: None,
        effort: None,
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

/// `minutes`: between an answer and the next message. `stays`: whether the chat may hold its model.
fn play(chat: &Chat, mut router: SmartRouter, minutes: i64, stays: bool) -> Run {
    let models = specs(&router);
    let slugs: HashSet<String> = models.iter().map(|m| m.slug.clone()).collect();
    let none = HashSet::new();
    let mode = RoutingMode::Balanced;
    let mut messages: Vec<ChatMessageRecord> = Vec::new();
    let mut answers: Vec<Answer> = Vec::new();
    let mut last: HashMap<ProviderId, mirk_store::LastCall> = HashMap::new();
    let mut now = Utc::now();
    for (at, said) in chat.said.iter().enumerate() {
        now += chrono::Duration::minutes(minutes);
        let context = context_of(&messages);
        let Ongoing {
            profile,
            kept,
            is_unanswered,
            stands_for,
            ..
        } = look_at(said.text, &messages, context);
        let allowed = match &kept {
            Some(kept) => HashSet::from([kept.slug.clone()]),
            None => slugs.clone(),
        };
        let routed = router.route_with_connections(
            "s",
            &profile,
            mode,
            CHAT_TURN_BUDGET_USD,
            &none,
            Some(&allowed),
            None,
        );
        let seat = Seat::of(&messages)
            .filter(|_| stays && kept.is_none())
            .map(|seat| {
                let model = models
                    .iter()
                    .find(|m| m.slug == seat.slug)
                    .expect("a model");
                let last = last.get(&model.provider_id).cloned();
                let memory = Memory::of(last, model, (seat.is_compacted, true), context, now);
                (seat, memory)
            });
        let next = NextMessage {
            prompt: stands_for.as_deref().unwrap_or(said.text),
            task: &profile,
            models: &models,
            allowed: &allowed,
            mode,
            effort: None,
            is_unanswered,
        };
        let (choice, _) = next.settle(&router, seat.as_ref(), routed, None);
        let choice = choice.expect("a model");
        let slug = choice.selected_model_slug.clone();
        let model = models.iter().find(|m| m.slug == slug).expect("a model");
        let same = kept
            .and_then(|kept| kept.effort)
            .and_then(|level| nearest_effort(model, level));
        let effort = same.unwrap_or(choice.selected_effort);

        let strength = |slug: &str| {
            let row = choice.model_rankings.iter().find(|row| row.slug == slug);
            row.and_then(|row| row.strength)
        };
        let judge = router.select_arbiter(&profile, &slug, Some(&slugs), &none, false);
        answers.push(Answer {
            strength: answers
                .last()
                .and_then(|before| Some((strength(&slug)?, strength(&before.model)?))),
            is_reviewed: should_invoke_arbiter(ArbiterMode::Auto, &profile, true)
                && judge.is_some(),
            model: slug.clone(),
            effort,
        });
        last.insert(
            model.provider_id,
            mirk_store::LastCall {
                at: now,
                model: model.name.clone(),
                context: said.context,
            },
        );
        router.mark_session_warm("s", model.provider_id.engine_family());
        messages.push(record("user", at, said.text));
        let mut answer = record("assistant", at, &"Done. ".repeat(60));
        answer.model_slug = Some(slug);
        answer.effort = Some(effort.label().to_string());
        let verdict = if said.went == Wrong {
            NEEDS_CHANGES
        } else {
            "approved"
        };
        answer.arbiter = serde_json::from_value(serde_json::json!({
            "judge_model_slug": "", "judge_model_name": "", "verdict": verdict, "score": 90.0,
            "summary": "",
        }))
        .ok();
        messages.push(answer);
    }
    Run { answers }
}

const CLAUDE: &[&str] = &["claude-fable-5-2", "claude-opus-5-5", "claude-sonnet-5-5"];
const WITHOUT_FABLE: &[&str] = &["claude-opus-5-5", "claude-sonnet-5-5"];
const CODEX: &[&str] = &["gpt-6-2-astra", "gpt-6-2-sol", "gpt-6-1-terra"];
const ALL: &[&str] = &[
    "claude-fable-5-2",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "gpt-6-2-astra",
    "gpt-6-2-sol",
    "gpt-6-1-terra",
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
];
const SETS: [(&str, &[&str]); 4] = [
    ("Claude", CLAUDE),
    ("Claude without Fable", WITHOUT_FABLE),
    ("Codex", CODEX),
    ("all", ALL),
];

/// Run with `--nocapture` to see each choice.
#[test]
fn a_chat_keeps_its_model() {
    for (name, models) in SETS {
        for chat in CHATS {
            let free = play(chat, router_with(models, 0.0), 6, false);
            let run = play(chat, router_with(models, 0.0), 6, true);
            println!(
                "{name} | {}: {} changes instead of {} in {}, {} reviews instead of {}",
                chat.name,
                run.changes(),
                free.changes(),
                run.answers.len(),
                run.reviews(),
                free.reviews()
            );
            for ((said, answer), before) in chat.said.iter().zip(&run.answers).zip(&free.answers) {
                println!(
                    "    {:<18} {:<7} | {:<18} {:<7} {}",
                    answer.model,
                    answer.effort.label(),
                    before.model,
                    before.effort.label(),
                    said.text.chars().take(60).collect::<String>()
                );
            }
        }
    }
    for (name, models) in SETS {
        for chat in CHATS {
            for points in [0.0, 2.0, -2.0] {
                let run = play(chat, router_with(models, points), 6, true);
                let what = format!("{name} | {} | {points}", chat.name);
                let has_failed = chat.said.iter().any(|said| said.went == Wrong);
                // With other strengths, a harder message can lead to a better model twice.
                let most = if has_failed || points != 0.0 { 2 } else { 1 };
                let models: Vec<&str> = run.answers.iter().map(|one| one.model.as_str()).collect();
                assert!(run.changes() <= most, "{what}: {models:?}");
                for (at, two) in run.answers.windows(2).enumerate() {
                    let (answer, said) = (&two[1], &chat.said[at + 1]);
                    if answer.model != two[0].model {
                        let (now, before) = answer.strength.expect("measured");
                        assert!(now > before, "{what}: {} to a weaker model", said.text);
                    }
                    let goes_on = message_kind(said.text) == MessageKind::GoOn;
                    let fails_again = still_fails(said.text) || chat.said[at].went == Wrong;
                    let is_right = answer.effort != EffortLevel::Max
                        || goes_on
                        || fails_again && two[0].effort >= EffortLevel::High;
                    assert!(is_right, "{what}: {} at the highest level", said.text);
                }
            }
        }
    }
}
