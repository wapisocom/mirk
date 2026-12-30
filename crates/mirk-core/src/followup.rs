//! Messages that only make sense together with what was said before them.
//!
//! "Apply it now" has no topic of its own: judged by its words alone it looks like a quick edit, and
//! the task it belongs to would go on with less effort than it was planned with.

use crate::router::{
    classify_task, describes_a_fault, fold_text, has_keyword, score_task_categories,
    tells_of_a_fault, tokenize_words, TaskProfile,
};

/// How a chat message relates to the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// Asks to go on with the work at hand: "apply it now", "devam et", "yes".
    GoOn,
    /// Thanks or a greeting. It says nothing about the work.
    SmallTalk,
    /// A short question on the side: "what does this mean?" The work before it is still the task.
    Aside,
    /// Short, and without a hint of its own about what kind of work it is.
    Unclear,
    /// Says itself what it is about.
    Own,
}

/// Longest message that can be a mere "go on".
const MAX_GO_ON_WORDS: usize = 12;
/// Longest message without a topic of its own that takes the one of the task before it.
const MAX_UNCLEAR_WORDS: usize = 14;

/// Longest question that is only asked on the side.
const MAX_ASIDE_WORDS: usize = 8;
/// Such a question is about the talk or the state of the work, not about the software.
const ABOUT_THE_TALK: [&str; 28] = [
    "bu", "bunu", "bunun", "bunlar", "su", "o", "onu", "demek", "yani", "emin", "bitti", "biter",
    "hazir", "tamam", "oldu", "zaman", "this", "that", "these", "it", "mean", "means", "sure",
    "done", "finished", "ready", "long", "ok",
];

/// Beginnings of words that ask to go on, after [`fold_text`].
const GO_ON_STEMS: [&str; 11] = [
    "uygula",
    "basla",
    "devam",
    "tamamla",
    "bitir",
    "hallet",
    "ilerle",
    "surdur",
    "gerceklestir",
    "duzelt",
    "yap",
];
/// Whole words, because other words begin like them: "gecikme" is a delay.
const GO_ON_WORDS: [&str; 11] = [
    "gec",
    "gecer",
    "gecebilir",
    "gecin",
    "gecelim",
    "gecebilirsin",
    "kodla",
    "kodlayin",
    "kodlayalim",
    "kodlamaya",
    "kodlayabilirsin",
];
/// Look like the stems above but are nouns or tell not to do it.
const NOT_GO_ON: [&str; 7] = [
    "uygulama",
    "baslama",
    "baslik",
    "tamamlama",
    "yapma",
    "yapi",
    "yapay",
];
const NEVER: [&str; 6] = ["not", "don", "dont", "never", "degil", "sakin"];
const GO_ON_ENGLISH: [&str; 15] = [
    "follow",
    "apply",
    "continue",
    "proceed",
    "implement",
    "execute",
    "start",
    "finish",
    "resume",
    "go",
    "do",
    "fix",
    "begin",
    "complete",
    "ahead",
];
const YES: [&str; 14] = [
    "evet",
    "tamam",
    "tamamdir",
    "olur",
    "onayliyorum",
    "onay",
    "aynen",
    "yes",
    "yep",
    "ok",
    "okay",
    "sure",
    "approved",
    "peki",
];
/// Words that point back to the work at hand, or only link the others.
const POINTS_BACK: [&str; 74] = [
    "simdi",
    "hemen",
    "hadi",
    "haydi",
    "lutfen",
    "artik",
    "o",
    "zaman",
    "bunu",
    "bunlari",
    "sunu",
    "sunlari",
    "onu",
    "onlari",
    "hepsini",
    "tumunu",
    "hepsi",
    "et",
    "edelim",
    "edebilirsin",
    "edin",
    "ver",
    "bu",
    "su",
    "ve",
    "de",
    "da",
    "sonraki",
    "siradaki",
    "kalan",
    "kalani",
    "kalanlari",
    "adim",
    "adima",
    "adimi",
    "adimlari",
    "is",
    "ise",
    "isi",
    "isleri",
    "islere",
    "onerdigin",
    "soyledigin",
    "dedigin",
    "gibi",
    "sekilde",
    "planladigin",
    "degisiklikleri",
    "onerileri",
    "onerini",
    "buna",
    "the",
    "it",
    "this",
    "that",
    "them",
    "all",
    "now",
    "please",
    "with",
    "on",
    "and",
    "then",
    "rest",
    "next",
    "step",
    "steps",
    "changes",
    "suggestions",
    "your",
    "to",
    "let",
    "s",
    "work",
];
/// "The plan" names work that was agreed on before, whatever else the message says.
const AGREED_WORK: [&str; 7] = [
    "plani",
    "planini",
    "plana",
    "planindaki",
    "plandaki",
    "plan",
    "planned",
];
/// What is done with a plan. "Fix the plan page" is about something else.
const CARRY_OUT: [&str; 9] = [
    "uygula",
    "gerceklestir",
    "basla",
    "devam",
    "apply",
    "implement",
    "execute",
    "follow",
    "start",
];
const AFTER_DEVAM: [&str; 10] = [
    "et",
    "eder",
    "edebilir",
    "edin",
    "edelim",
    "edebilirsin",
    "edebiliriz",
    "etmeni",
    "etmek",
    "etsin",
];
/// "Devam et butonu", "the continue link": the words are written on the screen.
const ON_THE_SCREEN: [&str; 6] = ["buton", "yazisi", "etiket", "link", "button", "label"];
const AFTER_CONTINUE: [&str; 13] = [
    "with", "and", "on", "from", "to", "the", "this", "that", "your", "working", "until", "but",
    "please",
];
const MAKES_A_PLAN: [&str; 8] = [
    "plan yap",
    "plan hazirla",
    "plan olustur",
    "plan cikar",
    "plan yaz",
    "a plan",
    "yeni plan",
    "new plan",
];
const SMALL_TALK: [&str; 15] = [
    "merhaba",
    "selam",
    "gunaydin",
    "tesekkur",
    "tesekkurler",
    "sagol",
    "sagolun",
    "eyvallah",
    "super",
    "harika",
    "hello",
    "hi",
    "hey",
    "thanks",
    "thank",
];
/// "Uygular mısın?", "can you …?": a request in polite words.
const WOULD_YOU: [&str; 4] = ["misin", "misiniz", "musun", "musunuz"];
const QUESTION_WORDS: [&str; 27] = [
    "ne", "neden", "niye", "nicin", "nasil", "nedir", "neler", "hangi", "hangisi", "kim", "kac",
    "nerede", "mi", "mu", "misin", "misiniz", "musun", "musunuz", "midir", "mudur", "what", "why",
    "how", "which", "who", "where", "when",
];
/// The person limits the answer themself: "only reply ok".
const ONLY: [&str; 3] = ["only", "just", "sadece"];

fn goes_on(word: &str) -> bool {
    GO_ON_ENGLISH.contains(&word)
        || GO_ON_WORDS.contains(&word)
        || (GO_ON_STEMS.iter().any(|stem| word.starts_with(stem))
            && !NOT_GO_ON.iter().any(|other| word.starts_with(other)))
}

fn asks_to_go_on(words: &[&str]) -> bool {
    if words.is_empty()
        || words.len() > MAX_GO_ON_WORDS
        || MAKES_A_PLAN.iter().any(|making| has_keyword(words, making))
        || words.iter().any(|word| NEVER.contains(word))
    {
        return false;
    }
    let verb = words.iter().any(|word| goes_on(word));
    let nothing_else = words.iter().all(|word| {
        goes_on(word)
            || YES.contains(word)
            || POINTS_BACK.contains(word)
            || AGREED_WORK.contains(word)
            || word.bytes().all(|b| b.is_ascii_digit())
    });
    if nothing_else {
        return verb || words.iter().all(|word| YES.contains(word));
    }
    // "Planı projeye uygula", "devam et ama testleri de ekle", but not "devam butonunu mavi yap"
    let next = |at: usize| words.get(at + 1).copied();
    let carries_out =
        |word: &&str| CARRY_OUT.iter().any(|begin| word.starts_with(begin)) && goes_on(word);
    // "Apply the plan", "start with the plan", but not "add a discount to the plan"
    let the_plan = words.iter().enumerate().any(|(at, word)| {
        let mut before = words[..at].iter().rev();
        *word == "plan"
            && next(at).is_none_or(|word| POINTS_BACK.contains(&word))
            && before
                .next()
                .is_some_and(|word| ["the", "this", "that", "your"].contains(word))
            && before
                .find(|word| **word != "with")
                .is_some_and(carries_out)
    });
    let agreed = |word: &&str| AGREED_WORK.contains(word) && !["plan", "planned"].contains(word);
    let plani = words.iter().any(agreed) && words.iter().any(carries_out);
    let devam = words.iter().enumerate().any(|(at, word)| {
        *word == "devam" && next(at).is_none_or(|word| AFTER_DEVAM.contains(&word))
    });
    // "Continue with the tests", but not "continue with Google is missing"
    let goes_on_with = words[0] == "continue"
        && next(0).is_some_and(|word| match word {
            "with" | "to" | "on" | "from" => {
                next(1).is_some_and(|word| POINTS_BACK.contains(&word) || goes_on(word))
            }
            word => AFTER_CONTINUE.contains(&word),
        });
    let on_the_screen = |word: &&str| ON_THE_SCREEN.iter().any(|begin| word.starts_with(begin));
    the_plan || plani || (devam || goes_on_with) && !words.iter().any(on_the_screen)
}

/// Without what stands between quotation marks: that is a text to use, not a wish.
fn without_quotes(prompt: &str) -> String {
    let mut open = false;
    let keep = |c: char| match c {
        '"' | '“' | '”' | '„' | '«' | '»' => {
            open = !open;
            ' '
        }
        _ if open => ' ',
        c => c,
    };
    prompt.chars().map(keep).collect()
}

/// The words without "would you", when that is the only question in them.
fn polite_request<'a>(words: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut rest = words.to_vec();
    let is_wish = |pair: &[&str]| WOULD_YOU.contains(&pair[1]) && pair[0].ends_with('r');
    if let Some(at) = words.windows(2).position(is_wish) {
        rest.remove(at + 1);
    } else if matches!(words, ["can" | "could" | "would" | "will", "you", ..]) {
        rest.drain(..2);
    } else {
        return None;
    }
    let asks = rest.iter().any(|word| QUESTION_WORDS.contains(word));
    (!asks && !rest.is_empty()).then_some(rest)
}

pub fn message_kind(prompt: &str) -> MessageKind {
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    // "iş" looks the same as "is" when it is folded.
    let first = prompt.split_whitespace().next().unwrap_or_default();
    let unquoted = fold_text(&without_quotes(prompt));
    let wish = tokenize_words(&unquoted);
    let polite = polite_request(&wish);
    let asks = polite.is_none()
        && (prompt.contains('?')
            || first.eq_ignore_ascii_case("is")
            || words.iter().any(|word| QUESTION_WORDS.contains(word)));
    if !asks && asks_to_go_on(polite.as_deref().unwrap_or(&wish)) {
        return MessageKind::GoOn;
    }
    if words.is_empty() || (words.len() <= 4 && words.iter().any(|w| SMALL_TALK.contains(w))) {
        return MessageKind::SmallTalk;
    }
    let says_nothing = words.len() <= MAX_UNCLEAR_WORDS
        && !words.iter().any(|word| ONLY.contains(word))
        && score_task_categories(prompt).is_empty()
        && !describes_a_fault(prompt);
    // "Neden bu çalışmıyor?" tells of a fault.
    let fails = |word: &&str| ["miyor", "muyor"].iter().any(|end| word.ends_with(end));
    let is_short = words.len() <= 2
        || words.len() <= MAX_ASIDE_WORDS && words.iter().any(|word| ABOUT_THE_TALK.contains(word));
    if says_nothing && asks && is_short && !words.iter().any(fails) {
        MessageKind::Aside
    } else if says_nothing && !asks {
        MessageKind::Unclear
    } else {
        MessageKind::Own
    }
}

/// How many messages back the task at hand is looked for.
const LOOK_BACK: usize = 12;

/// [`classify_task`] for a message in a chat. `earlier` are the person's messages before it, the
/// newest last. A message that only goes on, or does not say what it is about, takes the category of
/// the task it belongs to; a short report of a fault keeps its own, but counts as at least as hard as
/// that task, and as a second try.
pub fn classify_in_chat(prompt: &str, earlier: &[&str], context_tokens: usize) -> TaskProfile {
    let mut profile = classify_task(prompt, context_tokens);
    let kind = message_kind(prompt);
    let short = prompt.split_whitespace().count() <= MAX_UNCLEAR_WORDS;
    let takes_over = matches!(kind, MessageKind::GoOn | MessageKind::Unclear);
    let is_fault = kind == MessageKind::Own
        && (short && describes_a_fault(prompt) || says_still(prompt) && tells_of_a_fault(prompt));
    if !(takes_over || is_fault) {
        return profile;
    }
    let task = earlier
        .iter()
        .rev()
        .take(LOOK_BACK)
        .find(|message| message_kind(message) == MessageKind::Own);
    let Some(task) = task.map(|message| classify_task(message, context_tokens)) else {
        return profile;
    };
    if takes_over {
        profile.category = task.category;
        for step in &mut profile.decomposed_steps {
            step.category = task.category;
        }
    }
    if task.complexity > profile.complexity {
        profile.complexity = task.complexity;
        profile.estimated_output_tokens = profile
            .estimated_output_tokens
            .max(task.estimated_output_tokens);
    }
    profile.requires_local_access |= task.requires_local_access;
    profile.is_second_try = is_fault;
    profile
}

/// "Hâlâ çalışmıyor", "the button is still dead": it was to be repaired before.
fn says_still(prompt: &str) -> bool {
    const STILL: [&str; 7] = ["hala", "halen", "yine", "gene", "still", "again", "anymore"];
    let lower = fold_text(prompt);
    tokenize_words(&lower)
        .iter()
        .any(|word| STILL.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::TaskCategory;

    #[test]
    fn go_on_messages_are_told_from_new_tasks() {
        for text in [
            "Şimdi uygula",
            "şimdi uygula.",
            "Uygula",
            "devam et",
            "Planı uygula",
            "planı projeye uygula",
            "Tamam, yap",
            "evet",
            "hadi başla",
            "bunları düzelt",
            "kalan işlere devam et",
            "önerdiğin değişiklikleri yap",
            "1. adımı uygula",
            "devam et ama testleri de ekle",
            "go ahead",
            "Now implement it",
            "apply the plan",
            "Continue",
            "yes, do it",
            "Kalan iş ile devam et",
            "sıradaki adıma geç",
            "Continue with the next step",
            "Follow the plan",
            "Start with the plan",
            "Planı uygular mısın?",
            "Devam eder misin?",
            "devam edebilir misiniz",
            "Can you continue?",
            "Could you apply the plan now?",
            "Continue with the tests",
        ] {
            assert_eq!(message_kind(text), MessageKind::GoOn, "{text}");
        }
        for text in [
            "Butonu mavi yap",
            "Uygulamayı aç",
            "uygulama açılmıyor",
            "Ödeme için bir plan yap",
            "make a plan for the payments",
            "bunu yapma",
            "devam edeyim mi?",
            "Neden böyle yaptın?",
            "merhaba",
            "teşekkürler",
            "start the docker container",
            "Fix the plan selection dropdown",
            "Fiyat planı sayfasını yap",
            "Gecikmeyi düzelt",
            "Geçmişi düzelt",
            "Devam butonunu kırmızı yap",
            "Continue button must be blue",
            "Do not apply the plan",
            "Butonun yazısını \"Devam et\" yap",
            "Devam et butonunu mavi yap",
            "Continue with Google button is missing on mobile",
            "Continue to checkout is broken",
            "Apply a 10% discount to the plan",
            "Devam ediyor musun?",
            "Can you add a discount to the cart?",
        ] {
            assert_ne!(message_kind(text), MessageKind::GoOn, "{text}");
        }
        assert_eq!(message_kind("teşekkürler"), MessageKind::SmallTalk);
        assert_eq!(message_kind("sadece ok yaz"), MessageKind::Own);
        for aside in ["Bu ne demek?", "Neden?", "ne zaman biter", "Is it done?"] {
            assert_eq!(message_kind(aside), MessageKind::Aside, "{aside}");
        }
        for own in [
            "Why does the login fail?",
            "Neden bu çalışmıyor?",
            "How do refunds work?",
        ] {
            assert_eq!(message_kind(own), MessageKind::Own, "{own}");
        }
    }

    #[test]
    fn a_go_on_message_takes_the_task_before_it() {
        let plan = "Ödeme sisteminin mimarisini planla: distributed state machine ve schema";
        let alone = classify_in_chat("Şimdi uygula", &[], 0);
        assert_eq!(alone.category, TaskCategory::FastEdit);

        let own = classify_task(plan, 0);
        for earlier in [
            vec![plan],
            vec!["merhaba", plan, "teşekkürler"],
            vec![plan, "devam et"],
            vec![plan, "Bu ne demek?"],
        ] {
            let next = classify_in_chat("Şimdi uygula", &earlier, 0);
            assert_eq!(next.category, TaskCategory::Architecture);
            assert!(next.complexity >= own.complexity);
        }
        // A new topic is judged by itself.
        let css = classify_in_chat("navbar css düzenle", &[plan], 0);
        assert_eq!(css.category, TaskCategory::FrontendUi);
        let thanks = classify_in_chat("teşekkürler", &[plan], 0);
        assert_eq!(thanks.category, TaskCategory::FastEdit);
    }

    #[test]
    fn a_short_fault_report_is_as_hard_as_the_task_it_is_about() {
        let task =
            "Sipariş servisinin mimarisini distributed olacak şekilde yeniden yaz ve kuyruk ekle";
        let alone = classify_task("aynı sipariş iki kez işleniyor", 0);
        let inside = classify_in_chat("aynı sipariş iki kez işleniyor", &[task], 0);
        assert_eq!(inside.category, TaskCategory::Debugging);
        assert!(inside.complexity > alone.complexity);
        assert!(inside.is_second_try);
        assert!(!alone.is_second_try, "nothing was done yet");
        assert!(!classify_in_chat("devam et", &[task], 0).is_second_try);
        let long =
            "Butona bastıktan sonra sayfa hâlâ açılmıyor ve beyaz bir ekran geliyor sonra da \
                    pencere kendi kendine kapanıyor";
        assert!(classify_in_chat(long, &[task], 0).is_second_try);
        assert!(!classify_in_chat(&long.replace("hâlâ ", ""), &[task], 0).is_second_try);
    }
}
