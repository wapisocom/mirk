//! Looks for words in the messages of all chats. Nothing is kept for it: a plain look through some tens
//! of megabytes takes a moment, and an index would have to be right after every import.

use crate::{
    fold_char, fold_into, folded, read_thread, thread_columns, ChatThreadSummary, MirkStore,
    CLOUD_THREAD_SQL, NO_COPY_SQL, REMOTE_THREAD_SQL,
};
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::time::{Duration, Instant};

/// Messages that are read at once. Deleting has to wait for a reader to be done.
const AT_ONCE: usize = 400;
/// Bytes of a text before what was found, and altogether. The list has room for two short lines.
const BEFORE: usize = 32;
const EXCERPT: usize = 150;

/// The chats with the words in one of their messages, the newest first, but those where the words stand
/// together before all others.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FoundInMessages {
    pub chats: Vec<FoundChat>,
    /// So many chats have the words; `chats` can be fewer.
    pub total: usize,
    /// All messages were looked at.
    pub is_complete: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FoundChat {
    pub thread: ChatThreadSummary,
    /// Messages of the chat with the words.
    pub hits: usize,
    /// The one that is shown: the newest where the words stand together, else the newest.
    pub message_id: String,
    pub role: String,
    pub created_at: String,
    /// A piece of it, in parts. `true`: this is one of the words.
    pub excerpt: Vec<(String, bool)>,
    #[serde(skip)]
    is_together: bool,
    /// In the list of all chats.
    #[serde(skip)]
    place: usize,
}

pub struct SearchLimits {
    pub chats: usize,
    pub time: Duration,
}

/// The words of a search, as they are compared.
struct Wanted {
    phrase: String,
    words: Vec<String>,
}

impl Wanted {
    fn of(query: &str) -> Option<Self> {
        let folded = folded(query);
        let mut words: Vec<String> = Vec::new();
        for word in folded.split_whitespace() {
            if !words.iter().any(|known| known == word) {
                words.push(word.to_string());
            }
        }
        let phrase = folded.split_whitespace().collect::<Vec<_>>().join(" ");
        // One letter is in every message. In Chinese or Japanese it is a word.
        let is_enough = phrase.chars().count() > 1 || !phrase.is_ascii();
        (is_enough && !words.is_empty()).then_some(Self { phrase, words })
    }

    /// `None`: a word is missing in the folded text. Else whether they stand together.
    fn is_in(&self, text: &str) -> Option<bool> {
        if !self.words.iter().all(|word| text.contains(word.as_str())) {
            return None;
        }
        Some(self.words.len() == 1 || text.contains(&self.phrase))
    }
}

impl MirkStore {
    /// Looks through the chats of a tab, see [`crate::ThreadFilter::origin`]. Ends early when `is_wanted`
    /// says no. Blocks, but not the rest of Mirk.
    pub fn search_messages(
        &self,
        query: &str,
        origin: Option<&str>,
        limits: &SearchLimits,
        is_wanted: &dyn Fn() -> bool,
    ) -> Result<FoundInMessages> {
        let Some(wanted) = Wanted::of(query) else {
            return Ok(FoundInMessages {
                is_complete: true,
                ..FoundInMessages::default()
            });
        };
        let ends = Instant::now() + limits.time;
        // Whatever writes meanwhile does not have to wait for this.
        let own = self.path().and_then(|path| reader(&path).ok());
        let read = |run: &mut dyn FnMut(&Connection) -> Result<()>| match &own {
            Some(conn) => run(conn),
            None => run(&self.lock()),
        };

        let mut chats = Vec::new();
        read(&mut |conn| {
            chats = chats_of(conn, origin)?;
            Ok(())
        })?;
        let mut found = Vec::new();
        let mut is_complete = true;
        let mut buffer = String::new();
        // A branch has a copy of what was said before it: that counts for the first chat with it only.
        let mut known = HashSet::new();
        let mut family = String::new();
        'chats: for (place, thread) in by_family(chats) {
            let own = thread.main_id.as_ref().unwrap_or(&thread.thread_id);
            if *own != family {
                family.clone_from(own);
                known.clear();
            }
            let mut best: Option<FoundChat> = None;
            let mut before = i64::MAX;
            loop {
                if Instant::now() > ends || !is_wanted() {
                    is_complete = false;
                    found.extend(best);
                    break 'chats;
                }
                let mut count = 0;
                read(&mut |conn| {
                    let mut stmt = conn.prepare_cached(
                        // What Mirk tells the agent about restored files stands nowhere in the chat.
                        "SELECT seq, content, message_id, role, created_at FROM chat_messages
                          WHERE thread_id = ?1 AND seq < ?2 AND message_id NOT GLOB 'restore-*'
                          ORDER BY seq DESC LIMIT ?3",
                    )?;
                    let mut rows = stmt.query(params![thread.thread_id, before, AT_ONCE as i64])?;
                    while let Some(row) = rows.next()? {
                        count += 1;
                        before = row.get(0)?;
                        let content = row.get_ref(1)?.as_str()?;
                        fold_into(&mut buffer, content);
                        let Some(is_together) = wanted.is_in(&buffer) else {
                            continue;
                        };
                        let (role, created_at): (String, String) = (row.get(3)?, row.get(4)?);
                        let mut sign = DefaultHasher::new();
                        (&role, &created_at, content).hash(&mut sign);
                        if !known.insert(sign.finish()) && thread.main_id.is_some() {
                            continue;
                        }
                        let hits = best.as_ref().map_or(0, |chat| chat.hits) + 1;
                        match &mut best {
                            Some(chat) if chat.is_together || !is_together => chat.hits = hits,
                            _ => {
                                best = Some(FoundChat {
                                    thread: thread.clone(),
                                    hits,
                                    message_id: row.get(2)?,
                                    role,
                                    created_at,
                                    excerpt: excerpt(content, &wanted),
                                    is_together,
                                    place,
                                });
                            }
                        }
                    }
                    Ok(())
                })?;
                if count < AT_ONCE {
                    break;
                }
            }
            found.extend(best);
        }
        let total = found.len();
        found.sort_by_key(|chat| (!chat.is_together, chat.place));
        found.truncate(limits.chats);
        Ok(FoundInMessages {
            chats: found,
            total,
            is_complete,
        })
    }
}

/// The chats with their places in the list, the parts of a chat right behind it.
fn by_family(chats: Vec<ChatThreadSummary>) -> Vec<(usize, ChatThreadSummary)> {
    let mut newest: HashMap<String, usize> = HashMap::new();
    let mut chats: Vec<_> = chats.into_iter().enumerate().collect();
    let family =
        |chat: &ChatThreadSummary| chat.main_id.as_ref().unwrap_or(&chat.thread_id).clone();
    for (place, chat) in &chats {
        newest.entry(family(chat)).or_insert(*place);
    }
    chats.sort_by_key(|(place, chat)| (newest[&family(chat)], chat.main_id.is_some(), *place));
    chats
}

fn reader(path: &std::path::Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(1))?;
    Ok(conn)
}

/// The chats of a tab without copies, the newest first.
fn chats_of(conn: &Connection, origin: Option<&str>) -> Result<Vec<ChatThreadSummary>> {
    let origin_sql = match origin {
        Some("local") => format!("NOT {CLOUD_THREAD_SQL}"),
        Some("cloud") => CLOUD_THREAD_SQL.to_string(),
        Some("remote") => format!("({CLOUD_THREAD_SQL} OR {REMOTE_THREAD_SQL})"),
        _ => "1".to_string(),
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {} FROM chat_threads WHERE {NO_COPY_SQL} AND {origin_sql}
          ORDER BY updated_at DESC, thread_id DESC",
        thread_columns()
    ))?;
    let chats = stmt.query_map([], read_thread)?;
    Ok(chats.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Where the words are in the text itself, in order and without overlap.
fn places(text: &str, wanted: &Wanted) -> Vec<Range<usize>> {
    // Which byte of the text each byte of the folded one comes from.
    let mut plain = String::with_capacity(text.len());
    let mut from = Vec::with_capacity(text.len());
    for (at, sign) in text.char_indices() {
        fold_char(sign, |c| plain.push(c));
        from.resize(plain.len(), at);
    }
    let end_of = |byte: usize| {
        let at = from[byte];
        let signs = text[at..].chars().enumerate();
        let own = signs.take_while(|(i, sign)| *i == 0 || matches!(sign, '\u{300}'..='\u{36f}'));
        at + own.map(|(_, sign)| sign.len_utf8()).sum::<usize>()
    };
    let find = |word: &str| -> Vec<Range<usize>> {
        let hits = plain.match_indices(word);
        hits.map(|(at, _)| from[at]..end_of(at + word.len() - 1))
            .collect()
    };
    let together = find(&wanted.phrase);
    if !together.is_empty() {
        return together;
    }
    let mut all: Vec<Range<usize>> = wanted.words.iter().flat_map(|word| find(word)).collect();
    all.sort_by_key(|place| (place.start, std::cmp::Reverse(place.end)));
    let mut end = 0;
    all.retain(|place| {
        let is_free = place.start >= end;
        if is_free {
            end = place.end;
        }
        is_free
    });
    all
}

/// The nearest place at or before `at` where a letter begins.
fn letter_at(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A piece of the text around the place with the most of the words, on one line and without the signs
/// for bold and code.
fn excerpt(text: &str, wanted: &Wanted) -> Vec<(String, bool)> {
    let places = places(text, wanted);
    let near = |first: &Range<usize>| {
        let end = first.start + EXCERPT - BEFORE;
        let mut words: Vec<String> = places
            .iter()
            .filter(|place| place.start >= first.start && place.end <= end)
            .map(|place| folded(&text[place.start..place.end]))
            .collect();
        words.sort();
        words.dedup();
        words.len()
    };
    // Of those with as many words the first one.
    let first = places
        .iter()
        .take(200)
        .map(|place| (near(place), place))
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map_or(0..0, |(_, place)| place.clone());

    let mut start = letter_at(text, first.start.saturating_sub(BEFORE));
    if start > 0 {
        // Not in the middle of a word, unless it is a very long one.
        let gap = text[start..first.start].find(char::is_whitespace);
        start += gap.unwrap_or(0);
    }
    let mut end = letter_at(text, (start + EXCERPT).max(first.end));
    if end < text.len() {
        // Not before a word that was found, even if it is the beginning of a long path.
        let hits = places.iter().map(|place| place.end);
        let last = hits.filter(|at| (first.end..=end).contains(at)).max();
        let last = last.unwrap_or(first.end);
        let gap = text[last..end].rfind(char::is_whitespace);
        end = gap.map_or(end, |gap| last + gap);
    }

    let mut parts: Vec<(String, bool)> = Vec::new();
    let add = |parts: &mut Vec<(String, bool)>, sign: char, is_hit: bool| {
        let ends_blank = parts.last().is_none_or(|(part, _)| part.ends_with(' '));
        let sign = if sign.is_whitespace() { ' ' } else { sign };
        if sign == ' ' && ends_blank {
            return;
        }
        match parts.last_mut() {
            Some((part, was_hit)) if *was_hit == is_hit => part.push(sign),
            _ => parts.push((sign.to_string(), is_hit)),
        }
    };
    if start > 0 {
        parts.push(("… ".to_string(), false));
    }
    let mut hits = places.iter().skip_while(|place| place.end <= start);
    let mut hit = hits.next();
    for (at, sign) in text[start..end].char_indices() {
        let at = start + at;
        while hit.is_some_and(|place| place.end <= at) {
            hit = hits.next();
        }
        let is_hit = hit.is_some_and(|place| place.contains(&at));
        if is_hit || !matches!(sign, '*' | '`') {
            add(&mut parts, sign, is_hit);
        }
    }
    if end < text.len() {
        add(&mut parts, ' ', false);
        add(&mut parts, '…', false);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: SearchLimits = SearchLimits {
        chats: 50,
        time: Duration::from_secs(20),
    };

    fn text_of(parts: &[(String, bool)]) -> String {
        parts.iter().map(|(part, _)| part.as_str()).collect()
    }

    fn hits_of(parts: &[(String, bool)]) -> Vec<&str> {
        let hits = parts.iter().filter(|(_, is_hit)| *is_hit);
        hits.map(|(part, _)| part.as_str()).collect()
    }

    fn excerpt_of(text: &str, query: &str) -> Vec<(String, bool)> {
        excerpt(text, &Wanted::of(query).unwrap())
    }

    #[test]
    fn a_word_is_found_whatever_its_accents_and_the_text_keeps_them() {
        let parts = excerpt_of("Bugün İSTANBUL'da **şık** bir çözüm", "istanbul");
        assert_eq!(hits_of(&parts), ["İSTANBUL"]);
        assert_eq!(text_of(&parts), "Bugün İSTANBUL'da şık bir çözüm");
        assert_eq!(hits_of(&excerpt_of("bir ÇÖZÜM", "cozum")), ["ÇÖZÜM"]);
        assert_eq!(
            hits_of(&excerpt_of("Příliš žluťoučký", "prilis")),
            ["Příliš"]
        );
        assert_eq!(
            hits_of(&excerpt_of("bằng Tiếng Việt", "tieng viet")),
            ["Tiếng Việt"]
        );
        assert_eq!(hits_of(&excerpt_of("ひらがな 한국어", "국어")), ["국어"]);
        assert_eq!(hits_of(&excerpt_of("ο λόγος", "ΛΟΓΟΣ")), ["λόγος"]);
        // Written with an accent of its own behind the letter.
        assert_eq!(
            hits_of(&excerpt_of("cafe\u{301} noir", "café")),
            ["cafe\u{301}"]
        );
    }

    #[test]
    fn what_mirk_tells_only_the_agent_is_not_found() {
        let store = store_with(&[("t1", &["Make it blue"])]);
        let words = "Read a file again before you edit it.";
        let id = format!("{}1", mirk_core::notes::Note::FILES);
        let note = MirkStore::note_of("t1", id, "assistant", words.to_string());
        store.append_message(&note).unwrap();
        let find = |words: &str| {
            let found = store.search_messages(words, None, &LIMITS, &|| true);
            found.unwrap().chats.len()
        };
        assert_eq!([find("blue"), find("again")], [1, 0]);
    }

    #[test]
    fn a_long_text_is_cut_around_what_was_found() {
        let far = "word ".repeat(400);
        let parts = excerpt_of(&format!("{far}the needle\n\n is here {far}"), "needle");
        let text = text_of(&parts);
        assert!(text.starts_with("… word "), "{text}");
        assert!(text.contains("the needle is here word"), "{text}");
        assert!(text.ends_with(" …"), "{text}");
        assert!(text.len() < EXCERPT + 12, "{}", text.len());
        // Not one blank in it, and letters of several bytes.
        let parts = excerpt_of(
            &format!("{}needle{}", "ş".repeat(900), "ç".repeat(900)),
            "needle",
        );
        assert_eq!(hits_of(&parts), ["needle"]);
    }

    #[test]
    fn the_piece_with_the_most_words_is_shown() {
        let gap = "x ".repeat(200);
        let text = format!("cache alone. {gap} the prompt cache of Morse {gap} cache");
        let parts = excerpt_of(&text, "morse cache prompt");
        assert_eq!(hits_of(&parts), ["prompt", "cache", "Morse"]);
        // The second word begins a path that is longer than the piece.
        let path = "cache/src/lib.rs/".repeat(9);
        let text = format!("{gap} morse {} {path}", "x ".repeat(48));
        assert_eq!(
            hits_of(&excerpt_of(&text, "morse cache"))[..2],
            ["morse", "cache"]
        );
        let text = format!("cache alone. {gap} the prompt cache of Morse {gap} cache");
        // Together they are one place.
        assert_eq!(
            hits_of(&excerpt_of(&text, "prompt cache")),
            ["prompt cache"]
        );
    }

    #[test]
    fn one_letter_is_not_looked_for() {
        assert!(Wanted::of(" a ").is_none());
        assert!(Wanted::of("  ").is_none());
        assert!(Wanted::of("字").is_some());
        assert_eq!(Wanted::of("Go  go GO on").unwrap().words, ["go", "on"]);
    }

    fn store_with(chats: &[(&str, &[&str])]) -> MirkStore {
        let store = MirkStore::open_in_memory().unwrap();
        for (id, texts) in chats {
            store.create_thread(id, "shop", id).unwrap();
            for (seq, text) in (1..).zip(*texts) {
                let message = serde_json::json!({
                    "message_id": format!("{id}-{seq}"), "thread_id": id, "seq": seq,
                    "role": "assistant", "content": text, "needs_approval": false,
                    "created_at": "2026-12-31T00:00:00Z",
                });
                store
                    .append_message(&serde_json::from_value(message).unwrap())
                    .unwrap();
            }
        }
        store
    }

    #[test]
    fn chats_are_found_by_what_was_said_in_them() {
        let store = store_with(&[
            ("a", &["The cache of the prompt", "nothing"]),
            (
                "b",
                &[
                    "prompt cache one",
                    "about the cache and a prompt",
                    "Prompt Cache two",
                    "x",
                ],
            ),
            ("c", &["only a cache"]),
        ]);
        let found = store
            .search_messages("prompt cache", None, &LIMITS, &|| true)
            .unwrap();
        assert!(found.is_complete);
        let seen: Vec<_> = found
            .chats
            .iter()
            .map(|chat| (chat.thread.thread_id.as_str(), chat.hits))
            .collect();
        assert_eq!(
            seen,
            [("b", 3), ("a", 1)],
            "words that stand together come first"
        );
        assert_eq!(text_of(&found.chats[0].excerpt), "Prompt Cache two");

        let few = SearchLimits { chats: 1, ..LIMITS };
        let found = store
            .search_messages("cache", None, &few, &|| true)
            .unwrap();
        assert_eq!((found.chats.len(), found.total), (1, 3));
    }

    #[test]
    fn what_a_branch_has_from_its_chat_is_found_once() {
        let store = store_with(&[
            ("main", &["the plan", "more"]),
            ("branch", &["the plan", "another plan"]),
            ("copied", &["the plan", "x"]),
        ]);
        for part in ["branch", "copied"] {
            let sql =
                "INSERT INTO chat_parts (thread_id, main_id, part) VALUES (?1, 'main', 'branch')";
            store.lock().execute(sql, [part]).unwrap();
        }
        let found = store.search_messages("plan", None, &LIMITS, &|| true);
        let found = found.unwrap();
        let mut seen: Vec<_> = found
            .chats
            .iter()
            .map(|chat| (chat.thread.thread_id.as_str(), text_of(&chat.excerpt)))
            .collect();
        seen.sort();
        let expected = [("branch", "another plan"), ("main", "the plan")];
        assert_eq!(seen, expected.map(|(id, text)| (id, text.to_string())));
        assert_eq!(found.total, 2);
    }

    #[test]
    fn a_search_that_nobody_waits_for_ends() {
        let store = store_with(&[("a", &["word"])]);
        let found = store
            .search_messages("word", None, &LIMITS, &|| false)
            .unwrap();
        assert!(found.chats.is_empty() && !found.is_complete);
    }
}
