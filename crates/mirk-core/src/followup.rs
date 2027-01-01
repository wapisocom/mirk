//! Messages that only make sense together with what was said before them.
//!
//! "Apply it now" has no topic of its own: judged by its words alone it looks like a quick edit, and
//! the task it belongs to would go on with less effort than it was planned with.

use crate::comments::is_comments;
use crate::router::{
    classify_task, describes_a_fault, fold_text, has_fault_sign, has_keyword,
    score_task_categories, tells_of_a_fault, tells_of_now, tokenize_words, TaskProfile,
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
    if is_comments(prompt) {
        return MessageKind::Unclear;
    }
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
    let takes_over = matches!(kind, MessageKind::GoOn | MessageKind::Unclear);
    let is_fault = is_fault_report(prompt);
    if !(takes_over || is_fault) {
        return profile;
    }
    let task = earlier
        .iter()
        .rev()
        .take(LOOK_BACK)
        .find(|message| message_kind(message) == MessageKind::Own);
    let Some(task) = task.map(|message| classify_task(message, context_tokens)) else {
        // "Add a discount field" names no kind of work, but it is what does not work now.
        let is_work = |message: &&str| message_kind(message) == MessageKind::Unclear;
        profile.is_second_try = is_fault && earlier.iter().any(is_work);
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

/// A short message that only tells what does not work: about the task before it, not a new one.
pub fn is_fault_report(prompt: &str) -> bool {
    let is_short = prompt.split_whitespace().count() <= MAX_UNCLEAR_WORDS;
    let lower = fold_text(prompt);
    // "It does not save the order anymore" is about the work before, whatever it names.
    let worked_before = || tokenize_words(&lower).contains(&"anymore") && tells_of_a_fault(prompt);
    is_short
        && message_kind(prompt) == MessageKind::Own
        && (describes_a_fault(prompt) || worked_before())
        && !is_solved(&lower)
        && !is_a_wish(&lower)
        || still_fails(prompt)
}

/// Words that say that it was to be repaired before.
const STILL: [&str; 6] = ["hala", "halen", "yine", "gene", "still", "again"];
/// "Yine" and "again" also ask to do something once more.
const ONLY_STILL: [&str; 3] = ["hala", "halen", "still"];
/// Something is not done, or was not, or the person cannot do it.
const NOT_DONE: [&str; 8] = [
    "miyor", "muyor", "madi", "medi", "emiyorum", "amiyorum", "emiyoruz", "amiyoruz",
];
/// End like the words above and say nothing about the work.
const NO_COMPLAINT: [&str; 9] = [
    "gerekmiyor",
    "istemiyor",
    "bilmiyor",
    "istemiyorum",
    "bilmiyorum",
    "anlamiyorum",
    "anlayamiyorum",
    "hatirlamiyorum",
    "beklemiyorum",
];

/// Words that name nothing but the work at hand.
const ABOUT_IT: [&str; 29] = [
    "it", "its", "is", "s", "isn", "the", "this", "that", "bu", "o", "ama", "but", "not", "does",
    "doesn", "did", "didn", "t", "var", "veriyor", "verdi", "aldim", "aliyorum", "maalesef",
    "work", "artik", "hic", "anymore", "simdi",
];

const A_FAULT: [&str; 10] = [
    "hata", "sorun", "error", "problem", "wrong", "broken", "fails", "failing", "yanlis", "bozuk",
];

fn is_not_done(word: &str) -> bool {
    NOT_DONE.iter().any(|end| word.ends_with(end)) && !NO_COMPLAINT.contains(&word)
}

/// "Error", "crashes", "donuyor".
fn names_a_fault(word: &str) -> bool {
    const BEGINS: [&str; 7] = [
        "crash", "freez", "fail", "broke", "flicker", "hata", "sorun",
    ];
    const WORDS: [&str; 18] = [
        "hang",
        "hangs",
        "hanging",
        "bug",
        "bugs",
        "errors",
        "problems",
        "stuck",
        "cokuyor",
        "coktu",
        "donuyor",
        "dondu",
        "takiliyor",
        "takildi",
        "kayboluyor",
        "kayboldu",
        "bozuluyor",
        "bozuldu",
    ];
    A_FAULT.contains(&word)
        || WORDS.contains(&word)
        || BEGINS.iter().any(|begin| word.starts_with(begin))
            && !["hatasiz", "sorunsuz"].contains(&word)
}

fn is_bad(word: &str) -> bool {
    is_not_done(word) || names_a_fault(word)
}

/// "Not working", "does not work".
fn does_not_work(words: &[&str]) -> bool {
    let does_not = |pair: &[&str]| matches!(pair, ["not" | "t", "work" | "working"]);
    words.windows(2).any(does_not)
}

struct Clause<'a> {
    words: Vec<&'a str>,
    /// What comes after "but".
    is_objection: bool,
}

/// "It does not crash anymore, but the total is wrong" has two.
fn clauses(lower: &str) -> Vec<Clause<'_>> {
    let mut clauses = Vec::new();
    for part in lower.split([',', ';', ':', '.', '!', '?', '\n']) {
        let mut clause = Clause {
            words: Vec::new(),
            is_objection: false,
        };
        for word in tokenize_words(part) {
            if ["ama", "fakat", "ancak", "but", "however"].contains(&word) {
                let after = Clause {
                    words: Vec::new(),
                    is_objection: true,
                };
                clauses.push(std::mem::replace(&mut clause, after));
            } else {
                clause.words.push(word);
            }
        }
        clauses.push(clause);
    }
    clauses.retain(|clause| !clause.words.is_empty());
    clauses
}

fn tells_a_fault(clause: &[&str]) -> bool {
    clause.iter().any(|word| is_bad(word))
        || does_not_work(clause)
        || has_fault_sign(clause)
        || COMPLAINTS.iter().any(|text| has_keyword(clause, text))
}

/// "Eski fiyatı gösteriyor", which nobody says of what is as it should be.
fn tells_what_happens(clause: &[&str]) -> bool {
    const PRAISE: [&str; 7] = [
        "guzel", "iyi", "sorunsuz", "duzgun", "hizli", "harika", "super",
    ];
    let happens = |word: &&str| tells_of_now(word) && !NO_COMPLAINT.contains(word);
    clause.iter().any(happens) && !clause.iter().any(|word| PRAISE.contains(word))
}

/// "Artık donmuyor", "it does not crash anymore", "giriş artık çalışıyor", "gerek kalmadı": all is
/// well, or it does not matter. "Artık kaydetmiyor" and "it does not work anymore" tell the
/// opposite, and so does what is wrong beside it.
fn is_solved(lower: &str) -> bool {
    let mut is_solved = false;
    for clause in clauses(lower) {
        let words = &clause.words;
        let is_still = words.iter().any(|word| ONLY_STILL.contains(word));
        let is_well = match is_still {
            // "Hâlâ hata yok", "still no errors".
            true => is_nothing_wrong(words) || is_no_complaint(words),
            false => tells_that_all_is_well(words),
        };
        if is_well {
            is_solved = true;
        } else if is_still
            || clause.is_objection
            || tells_a_fault(words)
            || tells_what_happens(words)
        {
            return false;
        }
    }
    is_solved
}

/// "Hata vermedi", "sorun kalmadı", but not "sorun çözülmedi".
fn did_not_come(word: &str) -> bool {
    const CAME: [&str; 7] = ["ver", "cik", "kal", "ol", "gel", "gorun", "yasan"];
    CAME.iter().any(|begin| word.starts_with(begin)) && is_not_done(word)
}

/// "Hata yok", "hata vermiyor", "no errors".
fn is_nothing_wrong(words: &[&str]) -> bool {
    words.windows(2).any(|pair| {
        A_FAULT.contains(&pair[0]) && (did_not_come(pair[1]) || pair[1] == "yok")
            || pair[0] == "no" && names_a_fault(pair[1])
    })
}

fn tells_that_all_is_well(words: &[&str]) -> bool {
    const ALL_WELL: [&str; 3] = ["fark etmiyor", "gerek kalmadi", "ihtiyac kalmadi"];
    /// What goes wrong, by the beginning of the word.
    const GOES_WRONG: [&str; 18] = [
        "crash",
        "freez",
        "hang",
        "fail",
        "happen",
        "occur",
        "break",
        "broke",
        "flicker",
        "slow",
        "lag",
        "stuck",
        "disappear",
        "vanish",
        "duplicat",
        "lost",
        "missing",
        "twice",
    ];
    const GOES_WRONG_TR: [&str; 7] = [
        "donm", "takilm", "cokm", "kaybolm", "cakism", "olusm", "kasm",
    ];
    const GOES_WELL: [&str; 5] = ["calisiyor", "aciliyor", "geciyor", "duzeldi", "works"];
    /// "Şimdi boş sayfa açılıyor", "now only the first one works".
    const FLAWS: [&str; 20] = [
        "yavas", "bos", "bembeyaz", "beyaz", "baska", "eski", "gec", "ters", "ust", "sadece",
        "yalniz", "yalnizca", "disinda", "iki", "only", "empty", "blank", "old", "another",
        "slowly",
    ];
    const BY_NOW: [&str; 3] = ["artik", "simdi", "now"];
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let begins = |word: &str, list: &[&str]| list.iter().any(|begin| word.starts_with(begin));
    if ALL_WELL.iter().any(|text| has_keyword(words, text)) || is_nothing_wrong(words) {
        return true;
    }
    // "Eski siparişler artık açılıyor" is good news, "şimdi eski sayfa açılıyor" is not.
    let has_a_flaw = || {
        let after = words.iter().skip_while(|word| !BY_NOW.contains(word));
        after.into_iter().any(|word| FLAWS.contains(word))
    };
    if has(&BY_NOW) && has(&GOES_WELL) && !tells_a_fault(words) && !has_a_flaw() {
        return true;
    }
    let was_so = has(&["artik", "anymore"]) || has_keyword(words, "no longer");
    if !was_so || does_not_work(words) {
        return false;
    }
    // Next to each other: "the error page does not open anymore" is no good news.
    let is_denied = |at: usize| {
        let after = words[at + 1..].iter().take(3);
        ["not", "t", "no"].contains(&words[at])
            && after
                .into_iter()
                .any(|word| names_a_fault(word) || begins(word, &GOES_WRONG))
    };
    let is_denied_tr = |word: &&str| begins(word, &GOES_WRONG_TR) && is_not_done(word);
    let names_it = || {
        let mut words = words.iter();
        words.any(|word| A_FAULT.contains(word) || word.starts_with("yavas"))
    };
    let is_gone = || has(&["yok", "degil"]) || words.iter().any(|word| did_not_come(word));
    (0..words.len()).any(is_denied) || words.iter().any(is_denied_tr) || names_it() && is_gone()
}

/// "Show a warning when the payment is still missing" is a new wish, "find the cause, it still
/// fails" is none.
fn is_a_wish(lower: &str) -> bool {
    const FILLS: [&str; 12] = [
        "please", "lutfen", "now", "also", "then", "and", "simdi", "ayrica", "ve", "so", "ok",
        "tamam",
    ];
    const CONDITIONS: [&str; 7] = ["if", "when", "whenever", "while", "unless", "once", "eger"];
    let (mut is_asked, mut is_needed, mut is_more, mut happens) = (false, false, false, false);
    for clause in clauses(lower) {
        let mut words = &clause.words[..];
        loop {
            words = match words {
                [first, rest @ ..] if FILLS.contains(first) => rest,
                ["can" | "could" | "would" | "will", "you", rest @ ..] => rest,
                _ => break,
            };
        }
        if words.first().is_some_and(|word| CONDITIONS.contains(word)) {
            continue;
        }
        if is_an_order(words) {
            is_asked = true;
        } else if names_a_need(words) {
            is_needed = true;
            is_more |= words
                .iter()
                .any(|word| ["da", "de", "also", "too"].contains(word));
        } else if tells_a_fault(words) {
            return false;
        } else {
            happens |= tells_what_happens(words);
        }
    }
    // "12 gösteriyor, 10 olması lazım" is a complaint, "listede görünüyor, toplam da lazım" is not.
    is_asked || is_needed && (is_more || !happens)
}

fn is_an_order(words: &[&str]) -> bool {
    const FIRST: [&str; 22] = [
        "add",
        "show",
        "make",
        "create",
        "write",
        "build",
        "implement",
        "change",
        "remove",
        "delete",
        "use",
        "find",
        "list",
        "send",
        "try",
        "retry",
        "run",
        "ensure",
        "refactor",
        "update",
        "let",
        "allow",
    ];
    /// "Delete button still doesn't work" and "build fails" name a thing.
    const NO_ORDER: [&str; 17] = [
        "button", "link", "label", "field", "form", "page", "to", "of", "is", "does", "doesn",
        "did", "didn", "isn", "still", "fails", "failed",
    ];
    const LAST: [&str; 10] = [
        "ekle", "goster", "yap", "kaldir", "bul", "listele", "yaz", "isaretle", "degistir", "sil",
    ];
    // "Create order still does not save", but not "find what does not work".
    let names_a_thing = match words {
        ["ensure", ..] | [_, "what" | "why" | "who" | "which" | "where" | "how", ..] => false,
        [_, second, ..] if NO_ORDER.contains(second) => true,
        [_, _, "still", verb, ..] | [_, _, verb, ..] => {
            ["does", "doesn", "did", "didn", "fails"].contains(verb)
        }
        _ => false,
    };
    words.first().is_some_and(|word| FIRST.contains(word)) && !names_a_thing
        || words.last().is_some_and(|word| LAST.contains(word))
}

fn names_a_need(words: &[&str]) -> bool {
    const NEEDS: [&str; 7] = [
        "need",
        "needs",
        "want",
        "should",
        "must",
        "istiyorum",
        "lazim",
    ];
    let Some(at) = words.iter().position(|word| NEEDS.contains(word)) else {
        return false;
    };
    // "It does not do what I want" is a complaint, "a page that does not scroll" can be a wish.
    let is_denied = |pair: &[&str]| {
        matches!(
            pair,
            ["does" | "did" | "is", "not"] | ["doesn" | "didn" | "isn", "t"]
        )
    };
    !words[..at].windows(2).any(is_denied)
        && !does_not_work(words)
        && !words.iter().any(|word| is_not_done(word))
}

/// "Tekrar dene", "try again": the same once more, and nothing about what.
pub fn asks_to_try_again(prompt: &str) -> bool {
    if is_comments(prompt) {
        return false;
    }
    const AGAIN: [&str; 14] = [
        "try again",
        "try it again",
        "try once more",
        "do it again",
        "run it again",
        "once more",
        "tekrar dene",
        "tekrar deneyin",
        "tekrar dener",
        "yeniden dene",
        "bir daha dene",
        "tekrar yap",
        "yeniden yap",
        "bir daha yap",
    ];
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    let is_retry = matches!(
        words[..],
        ["retry", ..] | ["please" | "lutfen", "retry", ..]
    );
    is_retry || AGAIN.iter().any(|text| has_keyword(&words, text))
}

/// "Testler hâlâ geçiyor" is good news, and "hâlâ devam ediyor mu" and "is the bug still there" are
/// questions without their sign.
fn is_no_complaint(words: &[&str]) -> bool {
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let is_well = || !has(&["yavas", "eksik"]) && !words.iter().any(|word| is_bad(word));
    let asks = matches!(
        words,
        ["is" | "are" | "was" | "were" | "do" | "does" | "did" | "has" | "have", second, ..]
            if !["not", "still", "again"].contains(second)
    );
    has(&["mi", "mu"])
        || asks && has(&["still", "again"])
        || has(&["geciyor", "calisiyor"]) && is_well()
        || has_keyword(words, "still works")
}

const COMPLAINTS: [&str; 14] = [
    "wrong",
    "yanlis",
    "yanlis oldu",
    "olmamis",
    "olmus degil",
    "duzelmemis",
    "calismamis",
    "ayni hata",
    "same error",
    "still the same",
    "not like that",
    "boyle degil",
    "not fixed",
    "not working",
];

/// "The button is still dead", "olmadı", "not like that": the last try did not do it.
pub fn still_fails(prompt: &str) -> bool {
    if is_comments(prompt) {
        return false;
    }
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    if is_solved(&lower) {
        return false;
    }
    let is_undone = || words.iter().any(|word| is_not_done(word));
    // "Olmadı, tekrar dene", but not "okunmadı olarak işaretle".
    let begins_with_it = || {
        let first = words.first();
        first.is_some_and(|word| ["olmadi", "calismadi", "duzelmedi"].contains(word))
            && words.len() <= MAX_UNCLEAR_WORDS
            && !words.iter().any(|word| ["mi", "mu"].contains(word))
    };
    let complains = || {
        words.len() <= 5
            && !is_a_wish(&lower)
            && message_kind(prompt) == MessageKind::Unclear
            && (is_undone() || COMPLAINTS.iter().any(|text| has_keyword(&words, text)))
    };
    // "Çalışmıyor" and "sorun çözülmedi" sound like a task of their own, but do not say what.
    let says_only_that = || {
        let is_bare = |word: &&str| is_bad(word) || ABOUT_IT.contains(word) || *word == "working";
        words.len() <= 5 && words.iter().all(is_bare) && (is_undone() || does_not_work(&words))
    };
    words.iter().any(|word| STILL.contains(word))
        && !is_a_wish(&lower)
        && !is_no_complaint(&words)
        && (tells_of_a_fault(prompt) || does_not_work(&words))
        || says_still_wrong(prompt)
        || !prompt.contains('?') && (says_only_that() || begins_with_it())
        || complains()
}

/// The person says that the last try did not repair it. Strict, because it counts against a model:
/// next to a word like "still" there is a fault, or nothing but words about the state of the work.
pub fn says_still_wrong(prompt: &str) -> bool {
    if is_comments(prompt) {
        return false;
    }
    let lower = fold_text(prompt);
    let words = tokenize_words(&lower);
    let only_still = words.iter().any(|word| ONLY_STILL.contains(word));
    if prompt.contains('?')
        || !words.iter().any(|word| STILL.contains(word))
        || is_solved(&lower)
        || is_no_complaint(&words)
    {
        return false;
    }
    let names_it = || {
        words.iter().any(|word| is_bad(word))
            || does_not_work(&words)
            || has_keyword(&words, "not fixed")
            || tells_of_a_fault(prompt)
    };
    if only_still && words.len() <= 8 && !is_a_wish(&lower) && names_it() {
        return true;
    }
    let same = |word: &str| ["ayni", "same"].contains(&word);
    let about_the_state = |word: &&str| {
        is_bad(word)
            || same(word)
            || STILL.contains(word)
            || ABOUT_IT.contains(word)
            || *word == "working"
    };
    (2..=6).contains(&words.len())
        && words.iter().all(about_the_state)
        && (words.iter().any(|word| is_bad(word))
            || does_not_work(&words)
            || only_still && words.iter().any(|word| same(word)))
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

    #[test]
    fn a_complaint_is_told_from_a_wish() {
        for text in [
            "hâlâ çalışmıyor",
            "hala olmuyor",
            "still wrong",
            "still not working",
            "olmadı, yine aynı",
            "same error again",
            "hala aynı",
            "it still does not work",
            "It still doesn't work",
            "sayfa hâlâ açılmıyor",
            "hâlâ yavaş çalışıyor",
            "Please fix it, it still does not work",
            "Please fix this, the total is still wrong",
            "Delete button still doesn't work",
            "It's still not working",
            "It's still broken",
            "It still isn't working",
            "It still crashes",
            "Still getting the same error",
            "It is still not fixed",
            "the bug is still there",
            "It still doesn't work as it should",
            "Find the cause, it still fails",
            "hâlâ 12 gösteriyor, 10 olması lazım",
            "It still doesn't do what I want",
            "It still doesn't load as it should",
            "it's still not working, try again",
            "still not working, no errors",
            "hâlâ çalışmıyor, hata yok",
            "is still not fixed",
            "Build still fails",
            "Sayfa hâlâ açılmıyor, nedenini bul",
            "hâlâ hata alıyorum",
            "hala aynı hatayı alıyorum",
            "hâlâ giriş yapamıyorum",
            "hâlâ göremiyorum",
            "yine hata verdi",
            "yine hata aldım",
            "hala çöküyor",
            "hala donuyor",
            "yine çöktü",
        ] {
            assert!(says_still_wrong(text), "{text}");
            assert!(still_fails(text), "{text}");
        }
        for text in [
            "no, not like that",
            "olmadı",
            "olmadı, baştan yaz",
            "olmadı, tekrar dene",
            "çalışmadı, tekrar dene",
            "not like that, try again",
            "still the same, try again",
            "it didn't work, try again",
            "hata yok ama hâlâ kaydetmiyor",
            "sorun yok gibi ama menü hâlâ açılmıyor",
            "no error, but it still does not save",
            "Send mail still does not work",
            "iş akışı hâlâ hata veriyor",
            "It didn't work",
            "That didn't work",
            "It did not work",
            "Please find the cause, it still does not work",
            "hata vermiyor ama kaydetmiyor",
            "çalışmıyor ama hata vermiyor",
            "böyle değil",
            "hâlâ aynı hata var",
        ] {
            assert!(still_fails(text), "{text}");
        }
        for text in [
            "use the same style again",
            "make it the same color again",
            "yine aynı rengi kullan",
            "aynı butonu yine ekle",
            "yine aynı butonu ekle",
            "run it again",
            "testleri yine çalıştır",
            "Hata mesajını yine kırmızı yap",
            "no error again",
            "the same again",
            "Is it still the same?",
            "I still want the same font",
            "try again",
            "gerekmiyor",
            "devam et",
            "teşekkürler, şimdi oldu",
            "thanks",
            "Show a warning when the payment is still missing",
            "Add a filter for customers who still have a missing address",
            "Please add a hint when the address is still missing",
            "Okunmadı olarak işaretle",
            "okunmadı bilgisi ekle",
            "Yanlış şifre uyarısı ekle",
            "yanlış olanları kırmızı yap",
            "testler hâlâ geçiyor",
            "eski özellikler hâlâ çalışıyor",
            "hala devam ediyor mu",
            "It still works, does not crash",
            "hâlâ sorunsuz çalışıyor",
            "hâlâ anlamıyorum",
            "olmadı mı",
            "hala hata yok",
            "hala sorun yok",
            "still no errors",
            "hâlâ hata vermiyor",
            "hâlâ çalışıyor, sorun yok",
            "is the bug still there",
            "does it still crash",
            "We still need a page that does not scroll",
            "Find what still fails",
            "we still need an error page",
            "run the failed tests again",
            "If the upload fails, try again three times",
            "When the request fails, try again after 5 seconds",
            "Send the mail again if it fails",
            "Now add a hint when the address is still missing",
            "Can you add a warning when the payment is still missing?",
            "Ensure the page still loads when the API does not answer",
            "Refactor the importer so that rows with a missing price are still counted",
        ] {
            assert!(!says_still_wrong(text), "{text}");
            assert!(!still_fails(text), "{text}");
        }
        for text in [
            "It doesn't crash anymore",
            "The page does not freeze anymore",
            "not broken anymore",
            "it no longer fails, no error",
            "artık donmuyor",
            "artık takılmıyor",
            "artık çökmüyor",
            "artık hata yok",
            "artık yavaş değil",
            "hata vermiyor",
            "hata vermedi",
            "sorun çıkmadı",
            "sorun kalmadı",
            "buna gerek kalmadı",
            "fark etmiyor",
            "giriş artık çalışıyor",
            "şimdi düzgün çalışıyor",
            "tamam şimdi çalışıyor",
            "sayfa artık açılıyor",
            "tüm testler artık geçiyor",
            "The page doesn't get stuck anymore",
            "The orders do not disappear anymore",
            "the bug doesn't occur anymore",
            "artık donmuyor, şimdi hızlı çalışıyor",
            "artık hata vermiyor, çok güzel görünüyor",
            "giriş artık çalışıyor ama butonu mavi yap",
            "eski siparişler artık açılıyor",
            "listede görünüyor, bir de toplam lazım",
            "Ensure text does not overflow",
            "Find what fails",
        ] {
            assert!(!is_fault_report(text), "{text}");
            assert!(!says_still_wrong(text), "{text}");
            assert!(!still_fails(text), "{text}");
        }
        for text in [
            "it does not work anymore",
            "It doesn't work",
            "çalışmıyor",
            "bu hiç çalışmıyor",
            "artık çalışmıyor",
            "artık açılmıyor",
            "sorun çözülmedi",
            "hata hâlâ düzelmedi",
            "artık çökmüyor ama hâlâ yavaş çalışıyor",
            "artık donmuyor ama toplam yanlış",
            "It doesn't crash anymore but the total is wrong",
            "It doesn't save the order anymore",
            "The cart does not update anymore",
            "Sipariş artık kaydedilmiyor",
            "Artık e-posta göndermiyor",
            "It doesn't crash anymore, now the total is wrong",
            "It does not crash anymore. The total is wrong now.",
            "artık çökmüyor, şimdi toplam yanlış",
            "artık donmuyor, şimdi menü görünmüyor",
            "the page hangs, it does not load anymore",
            "The error page does not open anymore",
            "artık iki kez çalışıyor",
            "It doesn't do what I want",
            "the menu doesn't open as it should",
            "toplam 12 gösteriyor, 10 olması lazım",
            "sayfa İngilizce açılıyor, Türkçe olması lazım",
            "giriş artık çalışıyor ama menü boş",
            "şimdi açılıyor ama liste boş",
            "tamam şimdi çalışıyor ama sayfa kayıyor",
            "giriş artık çalışıyor, menü üst üste biniyor",
            "şimdi boş sayfa açılıyor",
            "artık sadece ilk buton çalışıyor",
            "List view does not load",
            "Create order does not save the date",
            "Build step fails",
            "şimdi yavaş çalışıyor",
        ] {
            assert!(is_fault_report(text), "{text}");
        }
        // Harder than it seemed perhaps, but it says nothing against the last answer.
        assert!(!says_still_wrong("run the failed tests again"));
    }

    #[test]
    fn a_complaint_belongs_to_the_task_before_it() {
        let task = "Fix the race condition in the order queue worker";
        let next = classify_in_chat("hâlâ çalışmıyor", &[task], 0);
        assert!(next.is_second_try);
        assert_eq!(next.category, classify_task(task, 0).category);
        assert!(!classify_in_chat("hâlâ çalışmıyor", &[], 0).is_second_try);
        assert!(!classify_in_chat("yine aynı butonu ekle", &[task], 0).is_second_try);
        let unclear = "Add a discount field to the checkout page";
        assert_eq!(message_kind(unclear), MessageKind::Unclear);
        assert!(classify_in_chat("hâlâ çalışmıyor", &[unclear], 0).is_second_try);
        assert!(!classify_in_chat("hâlâ çalışmıyor", &["thanks"], 0).is_second_try);
    }
}

#[cfg(test)]
mod comment_tests {
    use super::*;
    use crate::comments::COMMENTS_HEAD;

    #[test]
    fn comments_go_on_with_the_work_of_the_chat() {
        let task = "Fix the SQL injection vulnerability in src/db.rs and audit the authentication";
        let message =
            format!("{COMMENTS_HEAD}\n\n1. src/db.rs, line 3\n> color: red;\nUse the helper here.");
        assert_eq!(message_kind(&message), MessageKind::Unclear);
        let (before, now) = (
            classify_task(task, 1000),
            classify_in_chat(&message, &[task], 1000),
        );
        assert_eq!(now.category, before.category);
        assert!(now.complexity >= before.complexity);
        assert!(!now.is_second_try);
    }

    #[test]
    fn quoted_words_are_no_complaint() {
        let message = format!(
            "{COMMENTS_HEAD}\n\n1. a.md, line 3\n> it is still wrong, try again\nShorter, please."
        );
        assert!(
            !asks_to_try_again(&message) && !still_fails(&message) && !says_still_wrong(&message)
        );
        assert!(!is_fault_report(&message));
    }
}
