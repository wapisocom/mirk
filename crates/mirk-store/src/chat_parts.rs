//! Which chats belong together, and which are put away.
//!
//! One conversation of a tool can be in several sessions: a branch begins as a copy of the messages,
//! and the tool's app can go on in a new session and leave the old one behind. Each is a chat of its
//! own here. `chat_parts` names the main chat of the others, so that a list shows the conversation
//! once. It is worked out from what is stored and nothing else depends on it: a chat keeps all its
//! messages, whatever is noted here.

use super::*;

pub(crate) const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS app_sessions (
        session_id TEXT PRIMARY KEY,
        archived INTEGER NOT NULL DEFAULT 0,
        main_session TEXT NULL,
        part TEXT NULL
     );
     CREATE TABLE IF NOT EXISTS chat_parts (
        thread_id TEXT PRIMARY KEY REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        main_id TEXT NOT NULL REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        part TEXT NOT NULL
     );
     CREATE INDEX IF NOT EXISTS idx_chat_parts_main ON chat_parts(main_id);
     CREATE TABLE IF NOT EXISTS chat_choices (
        thread_id TEXT PRIMARY KEY REFERENCES chat_threads(thread_id) ON DELETE CASCADE,
        archived INTEGER NULL,
        named INTEGER NOT NULL DEFAULT 0
     );";

/// Whether a chat is put away: the person's choice in Mirk, else that in the tool's own app.
pub(crate) const ARCHIVED_SQL: &str = "COALESCE(
    (SELECT c.archived FROM chat_choices c WHERE c.thread_id = chat_threads.thread_id),
    (SELECT a.archived FROM app_sessions a WHERE a.session_id = chat_threads.external_session_id),
    0)";

/// Prompts that Mirk sent to a tool begin like this and end with what the person wrote.
const RUN_PREFIX: &str = "Below are the previous conversation turns in this project.";
const RUN_REQUEST: &str = "[New request]:";

/// What a chat is to its main chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatPart {
    /// Nothing that the others do not have. Lists leave it out.
    Same,
    /// Went on from one of its messages in another way.
    Branch,
    /// What was said before the tool's app went on in a new session.
    Earlier,
}

impl ChatPart {
    fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Branch => "branch",
            Self::Earlier => "earlier",
        }
    }

    pub(crate) fn of(text: &str) -> Self {
        match text {
            "same" => Self::Same,
            "earlier" => Self::Earlier,
            _ => Self::Branch,
        }
    }
}

/// What the app of a tool says about one of its sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSession {
    pub id: String,
    pub archived: bool,
    /// The session of the chat that it belongs to.
    pub part_of: Option<(String, ChatPart)>,
}

struct Chat {
    id: String,
    is_claude: bool,
    tool: String,
    session: String,
    computer: String,
    created_at: String,
    updated_at: String,
    /// The history import writes to this one.
    is_current: bool,
    /// The person's choice in Mirk.
    archived: Option<bool>,
}

/// Groups of things that belong together, directly or through others.
struct Families(Vec<usize>);

impl Families {
    fn root(&self, mut one: usize) -> usize {
        while self.0[one] != one {
            one = self.0[one];
        }
        one
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }

    fn add(&mut self) -> usize {
        self.0.push(self.0.len());
        self.0.len() - 1
    }
}

fn app_sessions_in(conn: &Connection) -> Result<HashMap<String, AppSession>> {
    let mut stmt =
        conn.prepare("SELECT session_id, archived, main_session, part FROM app_sessions")?;
    let rows = stmt.query_map([], |r| {
        let part: Option<String> = r.get(3)?;
        let main: Option<String> = r.get(2)?;
        Ok(AppSession {
            id: r.get(0)?,
            archived: r.get(1)?,
            part_of: main.zip(part.as_deref().map(ChatPart::of)),
        })
    })?;
    let rows = rows.map(|row| row.map(|session| (session.id.clone(), session)));
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Messages that were written in Mirk, so nothing else has them.
fn has_own_messages(conn: &Connection, id: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM chat_messages
          WHERE thread_id = ?1 AND external_message_key IS NULL
            AND (selection_reason IS NULL OR selection_reason NOT LIKE 'Imported from %'))",
    )?;
    Ok(stmt.query_row([id], |r| r.get(0))?)
}

/// Whether every message of `copy` is in `whole` too. Copies of Claude keep the names of the
/// messages, those of other tools have other names and the same words and times.
fn is_within(conn: &Connection, copy: &str, whole: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT role, created_at, content FROM chat_messages b
          WHERE thread_id = ?1
            AND NOT EXISTS(SELECT 1 FROM all_chat_messages a WHERE a.thread_id = ?2
                            AND a.external_message_key = b.external_message_key)",
    )?;
    let mut others = stmt.query([copy, whole])?;
    let Some(first) = others.next()? else {
        return Ok(true);
    };
    let first = hash_of(first)?;
    // Compared here: SQLite would go through the whole chat for each message.
    let mut stmt = conn.prepare_cached(
        "SELECT role, created_at, content FROM all_chat_messages WHERE thread_id = ?1",
    )?;
    let there = stmt.query_map([whole], hash_of)?;
    let there: HashSet<u64> = there.collect::<rusqlite::Result<_>>()?;
    if !there.contains(&first) {
        return Ok(false);
    }
    while let Some(other) = others.next()? {
        if !there.contains(&hash_of(other)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Who wrote a message, when, and the words.
fn hash_of(message: &rusqlite::Row<'_>) -> rusqlite::Result<u64> {
    let mut hash = DefaultHasher::new();
    for column in 0..3 {
        message.get_ref(column)?.as_str()?.hash(&mut hash);
    }
    Ok(hash.finish())
}

/// How a conversation begins: when, by whom and with which words. A branch begins like its original,
/// also when the first message was corrected since.
fn beginning(conn: &Connection, id: &str) -> Result<Option<u64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT role, created_at, content FROM (
            SELECT * FROM (SELECT role, created_at, content, seq FROM chat_messages
                            WHERE thread_id = ?1 ORDER BY seq LIMIT 1)
            UNION ALL
            SELECT * FROM (SELECT role, created_at, content, seq FROM earlier_messages
                            WHERE thread_id = ?1 ORDER BY seq, created_at LIMIT 1)
         ) ORDER BY seq, created_at LIMIT 1",
    )?;
    Ok(stmt.query_row([id], hash_of).optional()?)
}

/// What was written in the chats of Mirk: the words, and in which chat when.
type Requests = HashMap<u64, Vec<(String, DateTime<Utc>)>>;

fn words(text: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    text.trim().hash(&mut hash);
    hash.finish()
}

fn time_of(at: &str) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(at).ok()?.to_utc())
}

fn requests_in(conn: &Connection) -> Result<Requests> {
    let mut requests = Requests::new();
    // CROSS JOIN: SQLite would read the messages of all other chats too.
    let mut stmt = conn.prepare(
        "SELECT t.thread_id, m.created_at, m.content
           FROM chat_threads t CROSS JOIN all_chat_messages m ON m.thread_id = t.thread_id
          WHERE t.source_agent IN ('mirk', 'morse_api') AND m.role = 'user'
          ORDER BY t.created_at, m.seq",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(at) = time_of(row.get_ref(1)?.as_str()?) {
            let chats = requests.entry(words(row.get_ref(2)?.as_str()?));
            chats.or_default().push((row.get(0)?, at));
        }
    }
    Ok(requests)
}

/// The chat of Mirk whose turn this session was. Older versions did not note the sessions that they
/// began, so the history import made chats of them. `None` also when the person went on in the
/// session: then it has more than the chat of Mirk.
fn chat_of_run(
    conn: &Connection,
    id: &str,
    requests: &mut Option<Requests>,
) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT content, created_at FROM chat_messages WHERE thread_id = ?1 AND role = 'user'
          ORDER BY seq LIMIT 2",
    )?;
    let asked = stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let asked: Vec<(String, String)> = asked.collect::<rusqlite::Result<_>>()?;
    let [(asked, at)] = asked.as_slice() else {
        return Ok(None);
    };
    let request = asked.starts_with(RUN_PREFIX).then_some(asked);
    let request = request.and_then(|asked| asked.rsplit_once(RUN_REQUEST));
    let (Some((_, request)), Some(at)) = (request, time_of(at)) else {
        return Ok(None);
    };
    if has_own_messages(conn, id)? {
        return Ok(None);
    }
    if requests.is_none() {
        *requests = Some(requests_in(conn)?);
    }
    let chats = requests.as_ref().and_then(|all| all.get(&words(request)));
    let chat = chats.into_iter().flatten().find(|(_, sent)| {
        let between = (*sent - at).abs();
        between < chrono::Duration::minutes(43)
    });
    Ok(chat.map(|(chat, _)| chat.clone()))
}

/// Main chat and part of every chat that is not a main one.
type Parts = HashMap<String, (String, ChatPart)>;

fn work_out(conn: &Connection) -> Result<Parts> {
    let app = app_sessions_in(conn)?;
    let chats: Vec<Chat> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT thread_id, source_agent, external_session_id, COALESCE(computer, ''),
                    created_at, updated_at,
                    COALESCE((SELECT s.thread_id = chat_threads.thread_id FROM imported_sources s
                       WHERE s.external_session_id = chat_threads.external_session_id), 0),
                    (SELECT c.archived FROM chat_choices c
                      WHERE c.thread_id = chat_threads.thread_id)
               FROM chat_threads
              WHERE external_session_id IS NOT NULL AND NOT {CLOUD_THREAD_SQL}"
        ))?;
        let rows = stmt.query_map([], |r| {
            let source: String = r.get(1)?;
            let is_claude = matches!(source.as_str(), "claude_code" | "claude_app");
            Ok(Chat {
                id: r.get(0)?,
                is_claude,
                tool: if is_claude { "claude".into() } else { source },
                session: r.get(2)?,
                computer: r.get(3)?,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
                is_current: r.get(6)?,
                archived: r.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    // A session belongs to one chat. Earlier versions could make a second one of it.
    let mut of_session: HashMap<(&str, &str, &str), Vec<usize>> = HashMap::new();
    for (i, chat) in chats.iter().enumerate() {
        let key = (
            chat.tool.as_str(),
            chat.session.as_str(),
            chat.computer.as_str(),
        );
        of_session.entry(key).or_default().push(i);
    }
    let mut firsts = Vec::new();
    let mut seconds: Vec<(usize, usize)> = Vec::new();
    for group in of_session.values() {
        let rank = |i: &usize| {
            let chat = &chats[*i];
            (!chat.is_current, chat.created_at.as_str(), chat.id.as_str())
        };
        let Some(first) = group.iter().copied().min_by_key(rank) else {
            continue;
        };
        firsts.push(first);
        let others = group.iter().filter(|i| **i != first);
        seconds.extend(others.map(|i| (*i, first)));
    }
    firsts.sort_unstable();

    let mut families = Families((0..chats.len()).collect());
    let mut by_name: HashMap<(&str, &str), usize> = HashMap::new();
    for i in firsts.iter().copied().filter(|i| chats[*i].is_claude) {
        by_name.insert((&chats[i].session, &chats[i].computer), i);
    }
    let mut by_beginning: HashMap<(u64, &str, &str), usize> = HashMap::new();
    for i in firsts.iter().copied() {
        let chat = &chats[i];
        // The app names the session of the chat that it shows, even when Mirk does not have it.
        let mut name = chat.session.as_str();
        for _ in 0..16 {
            let main = app.get(name).and_then(|session| session.part_of.as_ref());
            let Some((main, _)) = main.filter(|_| chat.is_claude) else {
                break;
            };
            name = main;
            let key = (name, chat.computer.as_str());
            let of_main = *by_name.entry(key).or_insert_with(|| families.add());
            families.join(i, of_main);
        }
        if let Some(begins) = beginning(conn, &chat.id)? {
            let key = (begins, chat.tool.as_str(), chat.computer.as_str());
            let same = *by_beginning.entry(key).or_insert(i);
            families.join(i, same);
        }
    }
    let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in firsts.iter().copied() {
        members.entry(families.root(i)).or_default().push(i);
    }

    let is_away = |chat: &Chat| {
        let of_app = app.get(&chat.session).map(|session| session.archived);
        let unknown = (!chat.is_claude).then_some(false);
        chat.archived.or(of_app).or(unknown)
    };
    let mut parts = Parts::new();
    for family in members.into_values().filter(|family| family.len() > 1) {
        let mut ranked = Vec::new();
        for i in family {
            let chat = &chats[i];
            let of_app = app.get(&chat.session);
            // Only of Claude is it known which sessions its app has.
            let is_main = of_app.map_or(!chat.is_claude, |session| session.part_of.is_none());
            let is_in_sight = is_main && is_away(chat) != Some(true);
            let messages: i64 = conn.query_row(
                "SELECT COUNT(*) FROM all_chat_messages WHERE thread_id = ?1",
                [&chat.id],
                |r| r.get(0),
            )?;
            let is_known = of_app.is_some();
            ranked.push((
                is_in_sight,
                is_main,
                is_known,
                messages,
                &chat.updated_at,
                i,
            ));
        }
        ranked.sort_unstable_by(|a, b| b.cmp(a));
        let main = &chats[ranked[0].5];
        let main_is_away = is_away(main).unwrap_or(false);
        // Those that have something of their own.
        let mut kept = vec![main];
        let mut apart: HashSet<&str> = HashSet::new();
        let mut earlier = Vec::new();
        for chat in ranked[1..].iter().map(|(.., i)| &chats[*i]) {
            let mut whole = None;
            let of_app = app.get(&chat.session).and_then(|s| s.part_of.as_ref());
            let is_branch_in_sight =
                matches!(of_app, Some((_, ChatPart::Branch))) && is_away(chat) == Some(false);
            if !has_own_messages(conn, &chat.id)? {
                for other in &kept {
                    // The app shows it, so it cannot be a copy of something that is put away.
                    if is_branch_in_sight && is_away(other) == Some(true) {
                        continue;
                    }
                    if is_within(conn, &chat.id, &other.id)? {
                        whole = Some(other.id.clone());
                        break;
                    }
                }
            }
            if let Some(whole) = whole {
                parts.insert(chat.id.clone(), (whole, ChatPart::Same));
                continue;
            }
            kept.push(chat);
            if let Some((session, ChatPart::Earlier)) = of_app {
                earlier.push((chat, session));
            } else if is_away(chat).is_some_and(|is_away| is_away != main_is_away) {
                // One of the two is put away, so they cannot be in one place.
                apart.insert(&chat.id);
            } else {
                let branch = (main.id.clone(), ChatPart::Branch);
                parts.insert(chat.id.clone(), branch);
            }
        }
        for (chat, session) in earlier {
            let later = by_name.get(&(session.as_str(), chat.computer.as_str()));
            let later = later.and_then(|i| chats.get(*i));
            let main = later.filter(|later| apart.contains(later.id.as_str()));
            let main = main.map_or(&kept[0].id, |later| &later.id).clone();
            parts.insert(chat.id.clone(), (main, ChatPart::Earlier));
        }
    }
    let mut requests = None;
    for i in firsts {
        let id = &chats[i].id;
        let is_free = !parts.contains_key(id) && !parts.values().any(|(main, _)| main == id);
        if let Some(chat) = is_free
            .then(|| chat_of_run(conn, id, &mut requests))
            .transpose()?
            .flatten()
        {
            parts.insert(id.clone(), (chat, ChatPart::Same));
        }
    }
    for (second, first) in seconds {
        let first = &chats[first].id;
        let id = &chats[second].id;
        let part = match has_own_messages(conn, id)? {
            true => ChatPart::Branch,
            false => ChatPart::Same,
        };
        // A copy belongs to the chat that has its messages, a branch to the one in the list.
        let mut main = first;
        while let Some((next, of_first)) = parts.get(main) {
            if part == ChatPart::Same && *of_first != ChatPart::Same {
                break;
            }
            main = next;
        }
        let main = main.clone();
        parts.insert(id.clone(), (main, part));
    }
    Ok(parts)
}

/// Not a chat that the tool's app shows as one of its own.
const IS_COPY_SQL: &str = "(a.part IS NULL OR a.part <> 'branch' OR a.archived = 1)";

/// The chat, the parts that hang on it, and those that hang on them. `which`: a condition for the
/// parts `p` and what the app says about them, `a`.
fn with_parts(conn: &Connection, thread_id: &str, which: &str) -> Result<Vec<String>> {
    // Of an earlier part: the chat that went on from it, which can be a branch in the list.
    let mut stmt = conn.prepare(&format!(
        "SELECT p.thread_id, COALESCE(
                    (SELECT later.thread_id FROM chat_threads later
                      WHERE p.part = 'earlier' AND later.external_session_id = a.main_session
                      ORDER BY later.created_at LIMIT 1),
                    p.main_id)
           FROM chat_parts p JOIN chat_threads t ON t.thread_id = p.thread_id
           LEFT JOIN app_sessions a ON a.session_id = t.external_session_id
          WHERE {which}"
    ))?;
    let parts = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let parts: Vec<(String, String)> = parts.collect::<rusqlite::Result<_>>()?;
    let mut all = vec![thread_id.to_string()];
    let mut at = 0;
    while let Some(main) = all.get(at).cloned() {
        for (part, of) in &parts {
            if *of == main && !all.contains(part) {
                all.push(part.clone());
            }
        }
        at += 1;
    }
    Ok(all)
}

/// Chats with which the app went on in a new session. The name that the person gave one in Mirk is
/// that of the conversation, so the new chat gets it unless it has one: that chat and the name.
fn names_to_pass_on(conn: &Connection, parts: &Parts) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT t.thread_id, later.thread_id, t.title
           FROM chat_choices c
           JOIN chat_threads t ON t.thread_id = c.thread_id
           JOIN app_sessions a ON a.session_id = t.external_session_id AND a.part = 'earlier'
           JOIN chat_threads later ON later.external_session_id = a.main_session
            AND later.computer IS t.computer
          WHERE c.named = 1 AND NOT EXISTS (SELECT 1 FROM chat_choices own
                 WHERE own.thread_id = later.thread_id AND own.named = 1)
          ORDER BY t.updated_at DESC, later.created_at",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?;
    let mut names = Vec::new();
    for row in rows {
        let (id, name) = row?;
        // One that is still a chat of its own keeps its name for itself.
        if parts
            .get(&id)
            .is_some_and(|part| part.1 != ChatPart::Branch)
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn name_in(tx: &Transaction<'_>, thread_id: &str, name: &str) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE chat_threads SET title = ?2 WHERE thread_id = ?1",
        params![thread_id, name],
    )?;
    if changed > 0 {
        tx.execute(
            "INSERT INTO chat_choices (thread_id, named) VALUES (?1, 1)
             ON CONFLICT(thread_id) DO UPDATE SET named = 1",
            [thread_id],
        )?;
    }
    Ok(changed > 0)
}

pub(crate) fn is_named_in(conn: &Connection, thread_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM chat_choices WHERE thread_id = ?1 AND named = 1)",
        [thread_id],
        |r| r.get(0),
    )?)
}

/// The words of a message without spaces and without the lines that mark a picture.
pub(crate) fn bare(text: &str) -> String {
    let is_mark = |line: &&str| {
        let line = line.trim();
        line == "</image>" || (line.starts_with("<image") && line.ends_with('>'))
    };
    let lines = text.lines().filter(|line| !is_mark(line));
    lines.flat_map(str::split_whitespace).collect()
}

fn drop_doubled_pictures(tx: &Transaction<'_>, codex: &str) -> Result<()> {
    let mut stmt = tx.prepare(&format!(
        "SELECT thread_id, message_id, created_at, content FROM chat_messages
          WHERE {codex} ORDER BY thread_id, seq"
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let all: Vec<(String, String, String, String)> = rows.collect::<rusqlite::Result<_>>()?;
    let mut marked: HashMap<(&str, u64), Vec<Option<DateTime<Utc>>>> = HashMap::new();
    for (chat, _, at, text) in all.iter().filter(|(.., text)| text.contains("<image")) {
        let times = marked.entry((chat, words(&bare(text))));
        times.or_default().push(time_of(at));
    }
    for (chat, id, at, text) in all.iter().filter(|(.., text)| !text.contains("<image")) {
        let at = time_of(at);
        let is_near = |other: &Option<DateTime<Utc>>| {
            let between = at.zip(*other).map(|(at, other)| (at - other).abs());
            between.is_some_and(|between| between < chrono::Duration::seconds(5))
        };
        let same = marked.get(&(chat.as_str(), words(&bare(text))));
        if same.is_some_and(|times| times.iter().any(is_near)) {
            tx.execute("DELETE FROM chat_messages WHERE message_id = ?1", [id])?;
        }
    }
    Ok(())
}

/// What older versions left behind that is no conversation.
pub(crate) fn tidy(tx: &Transaction<'_>) -> Result<()> {
    // The first ones marked what they imported in Turkish. Nothing knew these messages as imported
    // any more, so the next import put the same conversation beside them.
    // One look at all messages for both marks: there can be hundreds of megabytes.
    tx.execute(
        "UPDATE chat_messages
            SET selection_reason = 'Imported from ' ||
                    replace(replace(selection_reason, ?1, ' local history'), ?2, ' local history'),
                content = CASE
                    WHEN role = 'assistant' AND external_message_key IS NULL
                         AND substr(content, 1, length(?3)) = ?3
                    THEN ?4 || substr(content, length(?3) + 1) ELSE content END
          WHERE selection_reason LIKE '%' || ?1 OR selection_reason LIKE '%' || ?2",
        [
            " yerel geçmişinden içe aktarıldı",
            " yerel geçmişinden aktarıldı",
            "Araç çalıştırıldı: ",
            crate::TOOLS_RUN,
        ],
    )?;
    // Where the transcript was gone by then, only the prompts came once more, from the tool's list
    // of them, and nothing would take them away. They stand behind the old messages. One between
    // these is the old message itself, which has got a key.
    tx.execute(
        "WITH old AS (
            SELECT thread_id, MAX(seq) AS last,
                   MAX(CASE WHEN role <> 'user' THEN created_at END) AS last_answer
              FROM chat_messages
             WHERE external_message_key IS NULL AND selection_reason LIKE 'Imported from %'
             GROUP BY thread_id),
         again AS MATERIALIZED (
            SELECT m.message_id, m.thread_id, m.content,
                   ROW_NUMBER() OVER (PARTITION BY m.thread_id, m.content ORDER BY m.seq) AS nth
              FROM chat_messages m JOIN old ON old.thread_id = m.thread_id
             WHERE m.role = 'user' AND m.selection_reason LIKE 'Imported from %'
               AND (m.external_message_key GLOB 'h:*' OR m.external_message_key GLOB 'gmlog:*')
               AND m.seq > old.last AND m.created_at <= old.last_answer
               AND m.thread_id NOT IN (SELECT thread_id FROM chat_messages
                    WHERE role <> 'user' AND external_message_key IS NOT NULL)),
         prompts AS MATERIALIZED (
            SELECT thread_id, content, COUNT(*) AS times FROM chat_messages
             WHERE external_message_key IS NULL AND role = 'user'
               AND selection_reason LIKE 'Imported from %'
               AND thread_id IN (SELECT thread_id FROM again)
             GROUP BY thread_id, content)
         DELETE FROM chat_messages WHERE message_id IN (
            SELECT again.message_id FROM again JOIN prompts
                ON prompts.thread_id = again.thread_id AND prompts.content = again.content
             WHERE again.nth <= prompts.times)",
        [],
    )?;
    // They cut titles shorter, and then took their own for one that the person had chosen. Nobody
    // could give an imported chat a name.
    tx.execute(
        "UPDATE chat_threads SET title = s.imported_title FROM imported_sources s
          WHERE s.external_session_id = chat_threads.external_session_id
            AND s.thread_id = chat_threads.thread_id
            AND s.source_agent = chat_threads.source_agent
            AND s.imported_title <> '' AND s.imported_title <> chat_threads.title",
        [],
    )?;
    // What the Gemini CLI tells its model at the start.
    tx.execute(
        "DELETE FROM chat_messages
          WHERE role = 'user' AND selection_reason LIKE 'Imported from %'
            AND content LIKE '<session_context>%This is the Gemini CLI. We are setting up the context for our chat.%</session_context>'
            AND thread_id IN (SELECT thread_id FROM chat_threads WHERE source_agent = 'gemini_cli')",
        [],
    )?;
    // What the tools note for themselves between the messages, and pictures: a message with one was
    // stored with and without the marks around it. One that was really sent twice has another time.
    let of_tool = |tool: &str| {
        format!("thread_id IN (SELECT thread_id FROM chat_threads WHERE source_agent = '{tool}')")
    };
    let notes = [
        ("codex_cli", "<turn_aborted>", ""),
        ("codex_cli", "<skill>", ""),
        ("codex_cli", "<user_shell_command>", ""),
        ("codex_cli", "<subagent_notification>", ""),
        ("claude_code", "<task-notification>", ""),
        ("claude_code", "[Request interrupted by user", ""),
        // The first versions took these for messages of the person. With the end, so that nothing
        // goes that was written behind them.
        ("codex_cli", "# AGENTS.md instructions", "</INSTRUCTIONS>"),
        (
            "codex_cli",
            "# AGENTS.md instructions",
            "</environment_context>",
        ),
        ("codex_cli", "<user_instructions>", "</user_instructions>"),
        (
            "codex_cli",
            "<environment_context>",
            "</environment_context>",
        ),
        (
            "claude_code",
            "<local-command-caveat>",
            "</local-command-caveat>",
        ),
        (
            "claude_code",
            "<local-command-stdout>",
            "</local-command-stdout>",
        ),
        (
            "claude_code",
            "<command-name>/exit</command-name>",
            "</command-args>",
        ),
    ];
    let is_note = notes.map(|(tool, note, end)| {
        let ends = format!(
            "substr(rtrim(content, ' ' || char(10)), -{0}) = '{end}'",
            end.len()
        );
        let ends = if end.is_empty() { "1" } else { &ends };
        let is_there = format!("substr(content, 1, {}) = '{note}' AND {ends}", note.len());
        format!("({} AND {is_there})", of_tool(tool))
    });
    let imported = "role = 'user' AND selection_reason LIKE 'Imported from %'";
    let mut stmt = tx.prepare(&format!(
        "DELETE FROM chat_messages WHERE {imported} AND ({}) RETURNING thread_id",
        is_note.join(" OR ")
    ))?;
    let of_notes = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let of_notes: HashSet<String> = of_notes.collect::<rusqlite::Result<_>>()?;
    drop_doubled_pictures(tx, &format!("{imported} AND {}", of_tool("codex_cli")))?;
    // Chats without a message: of the above, and of every press on "New chat" that led to nothing.
    let mut stmt = tx.prepare(&format!(
        "SELECT thread_id FROM chat_threads
          WHERE (source_agent = 'gemini_cli' AND external_session_id IS NOT NULL
                 AND NOT EXISTS(SELECT 1 FROM chat_messages m
                                 WHERE m.thread_id = chat_threads.thread_id))
             OR (created_at < ?1 AND {EMPTY_CHAT_SQL})"
    ))?;
    let yesterday = (Utc::now() - chrono::Duration::days(1)).to_rfc3339();
    let empty = stmt.query_map([yesterday], |r| r.get::<_, String>(0))?;
    let mut empty: HashSet<String> = empty.collect::<rusqlite::Result<_>>()?;
    let mut has_messages =
        tx.prepare("SELECT EXISTS(SELECT 1 FROM chat_messages WHERE thread_id = ?1)")?;
    for id in of_notes {
        if !has_messages.query_row([&id], |r| r.get::<_, bool>(0))? {
            empty.insert(id);
        }
    }
    for id in empty {
        MirkStore::delete_thread_in_tx(tx, &id, false)?;
    }
    Ok(())
}

impl MirkStore {
    /// Works out again which chats belong together. Returns whether the lists look different now.
    pub fn refresh_chat_parts(&self) -> Result<bool> {
        let mut guard = self.lock();
        let parts = work_out(&guard)?;
        let known: Parts = {
            let mut stmt = guard.prepare("SELECT thread_id, main_id, part FROM chat_parts")?;
            let rows = stmt.query_map([], |r| {
                let part: String = r.get(2)?;
                Ok((r.get(0)?, (r.get(1)?, ChatPart::of(&part))))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let names = names_to_pass_on(&guard, &parts)?;
        if parts == known && names.is_empty() {
            return Ok(false);
        }
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in known.keys().filter(|id| !parts.contains_key(*id)) {
            tx.execute("DELETE FROM chat_parts WHERE thread_id = ?1", [id])?;
        }
        for (id, part) in parts
            .iter()
            .filter(|(id, part)| known.get(*id) != Some(part))
        {
            tx.execute(
                "INSERT INTO chat_parts (thread_id, main_id, part) VALUES (?1, ?2, ?3)
                 ON CONFLICT(thread_id) DO UPDATE SET
                    main_id = excluded.main_id, part = excluded.part",
                params![id, part.0, part.1.as_str()],
            )?;
        }
        for (later, name) in names {
            if !is_named_in(&tx, &later)? {
                name_in(&tx, &later, &name)?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Notes what the tools' own apps say about their sessions. `is_all`: a session that is not
    /// named is not in an app any more. Returns whether something is new.
    pub fn note_app_sessions(&self, sessions: &[AppSession], is_all: bool) -> Result<bool> {
        let mut guard = self.lock();
        let known = app_sessions_in(&guard)?;
        let named: HashMap<&str, &AppSession> =
            sessions.iter().map(|s| (s.id.as_str(), s)).collect();
        let new = named.values().filter(|s| known.get(&s.id) != Some(**s));
        let new: Vec<_> = new.collect();
        let gone = known
            .keys()
            .filter(|id| is_all && !named.contains_key(id.as_str()));
        let gone: Vec<_> = gone.collect();
        if new.is_empty() && gone.is_empty() {
            return Ok(false);
        }
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in gone {
            tx.execute("DELETE FROM app_sessions WHERE session_id = ?1", [id])?;
            // It is not put away there any more, so that is no longer what the person undid here.
            if known[id].archived {
                tx.execute(
                    "UPDATE chat_choices SET archived = NULL WHERE archived = 0 AND thread_id IN
                        (SELECT thread_id FROM chat_threads WHERE external_session_id = ?1)",
                    [id],
                )?;
            }
        }
        for session in new {
            let part_of = session.part_of.as_ref();
            tx.execute(
                "INSERT INTO app_sessions (session_id, archived, main_session, part)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO UPDATE SET archived = excluded.archived,
                    main_session = excluded.main_session, part = excluded.part",
                params![
                    session.id,
                    session.archived,
                    part_of.map(|(main, _)| main),
                    part_of.map(|(_, part)| part.as_str()),
                ],
            )?;
            // The person changed it there after they had chosen here.
            let was_archived = known.get(&session.id).is_some_and(|old| old.archived);
            if was_archived != session.archived {
                tx.execute(
                    "UPDATE chat_choices SET archived = NULL WHERE thread_id IN
                        (SELECT thread_id FROM chat_threads WHERE external_session_id = ?1)",
                    [&session.id],
                )?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Puts a chat away or takes it back, and its copies with it: one of them would take its place in
    /// the list. Returns whether there is such a chat.
    pub fn set_chat_archived(&self, thread_id: &str, archived: bool) -> Result<bool> {
        let changed = {
            let mut guard = self.lock();
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut changed = 0;
            for id in with_parts(
                &tx,
                thread_id,
                &format!("p.part = 'same' AND {IS_COPY_SQL}"),
            )? {
                if !archived && id != thread_id {
                    // What the app says about a copy counts again.
                    changed += tx.execute(
                        "UPDATE chat_choices SET archived = NULL WHERE thread_id = ?1",
                        [id],
                    )?;
                    continue;
                }
                changed += tx.execute(
                    "INSERT INTO chat_choices (thread_id, archived)
                     SELECT thread_id, ?2 FROM chat_threads WHERE thread_id = ?1
                     ON CONFLICT(thread_id) DO UPDATE SET archived = excluded.archived",
                    params![id, archived],
                )?;
            }
            tx.commit()?;
            changed
        };
        self.refresh_chat_parts()?;
        Ok(changed > 0)
    }

    /// The person goes on in this chat, so it is not put away any more. Returns whether it was.
    pub fn take_chat_back(&self, thread_id: &str) -> Result<bool> {
        let Some(chat) = self.get_thread(thread_id)? else {
            return Ok(false);
        };
        // A part is where its main chat is, an earlier one also when the app has put both away.
        let is_earlier = chat.part == Some(ChatPart::Earlier);
        let main = match &chat.main_id {
            Some(main) if is_earlier || !chat.archived => {
                self.get_thread(main)?.filter(|main| main.archived)
            }
            _ => None,
        };
        let id = match (&main, chat.part) {
            (Some(main), Some(ChatPart::Earlier)) => &main.thread_id,
            (Some(_), _) => &chat.thread_id,
            (None, _) if chat.archived => &chat.thread_id,
            _ => return Ok(false),
        };
        self.set_chat_archived(id, false)
    }

    /// The person's own name for a chat. Its source does not change it any more.
    pub fn rename_chat(&self, thread_id: &str, title: &str) -> Result<bool> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_there = name_in(&tx, thread_id, title)?;
        tx.commit()?;
        Ok(is_there)
    }

    /// Everything that goes when the person deletes this chat: itself, then its copies and what was
    /// said in it before. Its branches stay, and so does a copy that the tool's app shows as another
    /// chat.
    pub fn chat_with_copies(&self, thread_id: &str) -> Result<Vec<String>> {
        let which = format!("p.part = 'earlier' OR (p.part = 'same' AND {IS_COPY_SQL})");
        with_parts(&self.lock(), thread_id, &which)
    }

    /// Deletes these chats like [`Self::delete_thread`], all or none.
    pub fn delete_chats(&self, thread_ids: &[String]) -> Result<()> {
        {
            let mut guard = self.lock();
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for id in thread_ids {
                Self::delete_thread_in_tx(&tx, id, true)?;
            }
            tx.commit()?;
            purge_freed_pages(&guard)?;
        }
        self.refresh_chat_parts()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::tests::imported;

    /// `messages`: name, minute and words. The first is from the person, and so on in turns.
    fn import(store: &MirkStore, id: &str, messages: &[(&str, u32, &str)]) {
        import_of(store, "claude_code", id, messages);
    }

    fn import_of(store: &MirkStore, tool: &str, id: &str, messages: &[(&str, u32, &str)]) {
        let mut input = imported(id, "claude --resume x");
        input.source_agent = tool.to_string();
        input.title = format!("Title of {id}");
        input.messages = messages
            .iter()
            .enumerate()
            .map(|(i, (key, minute, words))| ImportedMessageInput {
                message_id: format!("{id}-{key}"),
                key: format!("cc:{key}"),
                role: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
                content: words.to_string(),
                model_name: None,
                created_at: Some(format!("2026-12-20T10:{minute:02}:00+00:00")),
            })
            .collect();
        store.upsert_imported_session(&input).unwrap();
    }

    fn chat_of(store: &MirkStore, session: &str) -> ChatThreadSummary {
        let all = store.list_chats(1000, None, ThreadFilter::default());
        let find = |t: &ChatThreadSummary| t.external_session_id.as_deref() == Some(session);
        all.unwrap().threads.into_iter().find(find).unwrap()
    }

    /// The rows of the list: the session, and what it is to the one above.
    fn rows(store: &MirkStore, archived: bool) -> Vec<(String, Option<ChatPart>)> {
        let filter = ThreadFilter {
            archived: Some(archived),
            ..ThreadFilter::default()
        };
        let page = store.list_chats(100, None, filter).unwrap();
        let mains = page.threads.iter().filter(|t| t.part.is_none());
        assert_eq!(page.total, mains.count());
        let row = |t: ChatThreadSummary| (t.external_session_id.unwrap_or(t.title), t.part);
        page.threads.into_iter().map(row).collect()
    }

    fn row(id: &str, part: Option<ChatPart>) -> (String, Option<ChatPart>) {
        (id.to_string(), part)
    }

    fn of_app(id: &str, part_of: Option<(&str, ChatPart)>) -> AppSession {
        AppSession {
            id: id.to_string(),
            archived: false,
            part_of: part_of.map(|(main, part)| (main.to_string(), part)),
        }
    }

    const START: [(&str, u32, &str); 2] = [("u1", 0, "Build it"), ("a1", 1, "Done")];

    #[test]
    fn a_second_chat_of_one_session_is_left_out() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "one", &START);
        let first = chat_of(&store, "one");
        store
            .create_thread_with_source("copy", "p", "Old", "claude_code", Some("one"), None, 0)
            .unwrap();
        assert!(store.refresh_chat_parts().unwrap());
        assert!(!store.refresh_chat_parts().unwrap(), "nothing new");
        assert_eq!(rows(&store, false), [row("one", None)]);
        assert_eq!(chat_of(&store, "one").thread_id, first.thread_id);

        let copy = store.get_thread("copy").unwrap().unwrap();
        assert_eq!(copy.main_id, Some(first.thread_id.clone()));
        assert_eq!(copy.part, Some(ChatPart::Same));
        // The session goes on in the chat that is shown, though the other one is there too.
        import(&store, "one", &[START[0], START[1], ("u2", 2, "Again")]);
        assert_eq!(store.list_messages(&first.thread_id).unwrap().len(), 3);
        assert!(store.list_messages("copy").unwrap().is_empty());

        let gone = store.chat_with_copies(&first.thread_id).unwrap();
        assert_eq!(gone, [first.thread_id, "copy".to_string()]);
        store.delete_chats(&gone).unwrap();
        assert_eq!(rows(&store, false), []);
    }

    #[test]
    fn a_copy_in_which_the_person_wrote_stays_in_sight() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "one", &START);
        store
            .create_thread_with_source("copy", "p", "Old", "claude_code", Some("one"), None, 0)
            .unwrap();
        store.refresh_chat_parts().unwrap();
        let own = ChatMessageRecord {
            message_id: "own".into(),
            thread_id: "copy".into(),
            role: "user".into(),
            content: "Only here".into(),
            created_at: "2026-12-20T11:00:00+00:00".into(),
            ..store
                .list_messages(&chat_of(&store, "one").thread_id)
                .unwrap()[0]
                .clone()
        };
        store.append_message(&own).unwrap();
        store
            .lock()
            .execute(
                "UPDATE chat_messages SET selection_reason = NULL WHERE message_id = 'own'",
                [],
            )
            .unwrap();
        store.refresh_chat_parts().unwrap();
        let shown = rows(&store, false);
        assert_eq!(
            shown,
            [row("one", None), row("one", Some(ChatPart::Branch))]
        );
    }

    #[test]
    fn branches_stand_under_the_chat_that_they_began_in() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "main", &[START[0], START[1], ("u2", 2, "On")]);
        import(
            &store,
            "fork",
            &[START[0], START[1], ("u3", 9, "Another way")],
        );
        import(&store, "copy", &START);
        import(&store, "other", &[("x1", 0, "Build that")]);
        store.refresh_chat_parts().unwrap();
        let (main, fork) = (row("main", None), row("fork", Some(ChatPart::Branch)));
        let other = row("other", None);
        // Two of the same length: the one with the latest message is the main one.
        let shown = rows(&store, false);
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert_eq!(shown[2], other);

        // The app knows which one it is.
        let app = [
            of_app("main", None),
            of_app("fork", Some(("main", ChatPart::Branch))),
        ];
        assert!(store.note_app_sessions(&app, true).unwrap());
        assert!(!store.note_app_sessions(&app, true).unwrap());
        store.refresh_chat_parts().unwrap();
        assert_eq!(
            rows(&store, false),
            [main.clone(), fork.clone(), other.clone()]
        );

        // Pages hold whole chats, and a search finds a chat by the title of its branch.
        let first = store.list_chats(1, None, ThreadFilter::default()).unwrap();
        assert_eq!((first.threads.len(), first.total), (2, 2));
        let next = store.list_chats(1, first.next_cursor.as_ref(), ThreadFilter::default());
        assert_eq!(
            next.unwrap().threads[0].external_session_id,
            Some("other".into())
        );
        let filter = ThreadFilter {
            query: Some(" title OF fork "),
            ..ThreadFilter::default()
        };
        assert_eq!(store.list_chats(10, None, filter).unwrap().threads.len(), 2);

        // Without the main chat the branch is a chat of its own again.
        let id = chat_of(&store, "main").thread_id;
        let gone = store.chat_with_copies(&id).unwrap();
        assert_eq!(gone.len(), 2, "the copy goes too");
        store.delete_chats(&gone).unwrap();
        assert_eq!(rows(&store, false), [row("fork", None), other]);
    }

    #[test]
    fn what_was_said_before_the_app_began_a_new_session_belongs_to_the_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "new", &[("n1", 30, "Go on")]);
        import(&store, "old", &START);
        import(&store, "older", &[("o1", 0, "The very first")]);
        let app = [
            of_app("new", None),
            of_app("old", Some(("new", ChatPart::Earlier))),
            of_app("older", Some(("new", ChatPart::Earlier))),
        ];
        store.note_app_sessions(&app, true).unwrap();
        store.refresh_chat_parts().unwrap();
        let shown = rows(&store, false);
        let earlier = Some(ChatPart::Earlier);
        assert_eq!(
            shown,
            [row("new", None), row("old", earlier), row("older", earlier)]
        );
        let all = store.chat_with_copies(&chat_of(&store, "new").thread_id);
        assert_eq!(all.unwrap().len(), 3);
        // The app does not know them any more.
        store.note_app_sessions(&[], false).unwrap();
        assert_eq!(rows(&store, false).len(), 3);
        store.note_app_sessions(&[], true).unwrap();
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false)[1].1, None);
    }

    #[test]
    fn chats_can_be_put_away_here_and_in_the_app() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "a", &START);
        import(&store, "b", &[("b1", 0, "Else")]);
        let archived = |id: &str, archived| AppSession {
            archived,
            ..of_app(id, None)
        };
        store
            .note_app_sessions(&[archived("a", true)], true)
            .unwrap();
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false), [row("b", None)]);
        assert_eq!(rows(&store, true), [row("a", None)]);
        let page = store.list_chats(10, None, ThreadFilter::default()).unwrap();
        assert_eq!((page.total, page.archived_total), (2, 1));
        assert_eq!(store.folder_chats().unwrap()["proj"].count, 1);
        let other = chat_of(&store, "b").thread_id;
        store.set_chat_archived(&other, true).unwrap();
        assert_eq!(store.folder_chats().unwrap()["proj"].count, 0);
        store.set_chat_archived(&other, false).unwrap();

        let id = chat_of(&store, "a").thread_id;
        assert!(store.set_chat_archived(&id, false).unwrap());
        assert_eq!(rows(&store, true), []);
        // Unchanged in the app: the choice made here holds. Changed: the app's.
        store
            .note_app_sessions(&[archived("a", true)], true)
            .unwrap();
        assert_eq!(rows(&store, true), []);
        store
            .note_app_sessions(&[archived("a", false)], true)
            .unwrap();
        store
            .note_app_sessions(&[archived("a", true)], true)
            .unwrap();
        assert_eq!(rows(&store, true), [row("a", None)]);
        assert!(!store.set_chat_archived("nothing", true).unwrap());
    }

    #[test]
    fn a_fork_stays_in_sight_when_the_longer_chat_is_put_away() {
        let store = MirkStore::open_in_memory().unwrap();
        let more = [START[0], START[1], ("u2", 2, "Again"), ("a2", 3, "Done")];
        import_of(&store, "codex", "long", &more);
        import_of(
            &store,
            "codex",
            "fork",
            &[START[0], START[1], ("u3", 4, "Or so")],
        );
        store.refresh_chat_parts().unwrap();
        let both = [row("long", None), row("fork", Some(ChatPart::Branch))];
        assert_eq!(rows(&store, false), both);

        let long = chat_of(&store, "long").thread_id;
        store.set_chat_archived(&long, true).unwrap();
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false), [row("fork", None)]);
        assert_eq!(rows(&store, true), [row("long", None)]);
        store.set_chat_archived(&long, false).unwrap();
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false), both);
    }

    #[test]
    fn a_copy_stays_hidden_when_a_message_of_its_chat_is_corrected() {
        let store = MirkStore::open_in_memory().unwrap();
        let all = [START[0], START[1], ("u2", 2, "Again"), ("a2", 3, "Done")];
        import_of(&store, "codex", "long", &all);
        import_of(&store, "codex", "copy", &all[..3]);
        let chat = chat_of(&store, "long");
        // First the second question, then the first one.
        for (at, task) in [(2, "b"), (0, "c")] {
            let messages = store.list_messages(&chat.thread_id).unwrap();
            let session = store.get_or_create_session(&chat.session_id).unwrap();
            let done = store.correct_message(crate::Correction {
                version_id: task,
                thread_id: &chat.thread_id,
                message_id: &messages[at].message_id,
                seen: session.transition_seq,
                stopped: None,
                files: crate::FilesThen::Stay,
                title: None,
                task_id: task,
                prompt: "Something else",
                requires_approval_on_commit: false,
                chat: ChatTurn {
                    thread_id: chat.thread_id.clone(),
                    request: serde_json::json!({}),
                    approval: Default::default(),
                    claimed: false,
                    needs_resubmission: false,
                },
            });
            assert!(matches!(done.unwrap(), crate::Corrected::Done(..)));
            // The tool still has its session as it was, and the import finds it again.
            import_of(&store, "codex", "long", &all);
            store.refresh_chat_parts().unwrap();
            assert_eq!(rows(&store, false), [row("long", None)], "{task}");
            let messages = store.list_messages(&chat.thread_id).unwrap();
            assert_eq!(messages.len(), at + 1);
        }
    }

    #[test]
    fn a_turn_of_mirk_that_was_imported_is_left_out() {
        let store = MirkStore::open_in_memory().unwrap();
        store.create_thread("own", "p", "Own").unwrap();
        import(&store, "x", &[("x1", 5, "Paint it blue")]);
        store
            .lock()
            .execute(
                "UPDATE chat_messages SET thread_id = 'own', external_message_key = NULL",
                [],
            )
            .unwrap();
        let prompt = format!("{RUN_PREFIX}\n…\n{RUN_REQUEST}\nPaint it blue\n");
        import(&store, "run", &[("r1", 6, &prompt), ("r2", 7, "Blue")]);
        import(&store, "late", &[("l1", 55, &prompt)]);
        let went_on = [
            ("w1", 9, &*prompt),
            ("w2", 10, "Done"),
            ("w3", 11, "Now red"),
        ];
        import(&store, "went on", &went_on);
        store.refresh_chat_parts().unwrap();
        let part = |session: &str| {
            let chat = store.get_thread(&chat_id_of(&store, session));
            let chat = chat.unwrap().unwrap();
            (chat.main_id, chat.part)
        };
        assert_eq!(part("run"), (Some("own".into()), Some(ChatPart::Same)));
        assert_eq!(part("late"), (None, None), "written at another time");
        assert_eq!(part("went on"), (None, None), "the person went on in it");
    }

    fn chat_id_of(store: &MirkStore, session: &str) -> String {
        let sql = "SELECT thread_id FROM chat_threads WHERE external_session_id = ?1";
        store
            .lock()
            .query_row(sql, [session], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn only_a_name_from_the_person_holds_against_the_source() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "a", &START);
        let id = chat_of(&store, "a").thread_id;
        // An older version cut the title.
        store
            .lock()
            .execute("UPDATE chat_threads SET title = 'Title'", [])
            .unwrap();
        import(&store, "a", &[START[0], START[1], ("u2", 2, "Again")]);
        assert_eq!(chat_of(&store, "a").title, "Title of a");
        assert!(store.rename_chat(&id, "Mine").unwrap());
        import(
            &store,
            "a",
            &[START[0], START[1], ("u2", 2, "Again"), ("a2", 3, "Yes")],
        );
        assert_eq!(chat_of(&store, "a").title, "Mine");
        assert!(!store.rename_chat("nothing", "Mine").unwrap());
    }

    #[test]
    fn a_search_ignores_accents_and_finds_tools() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "a", &START);
        let id = chat_of(&store, "a").thread_id;
        store.rename_chat(&id, "İstanbul ŞİFRE çözümü_1").unwrap();
        let finds = |query: &str| {
            let filter = ThreadFilter {
                query: Some(query),
                ..ThreadFilter::default()
            };
            store.list_chats(10, None, filter).unwrap().total == 1
        };
        for query in [
            "istanbul",
            "ISTANBUL ",
            "sifre",
            "Şifre",
            "cozum",
            "claude code",
            "",
            "_1",
        ] {
            assert!(finds(query), "{query}");
        }
        assert!(!finds("%") && !finds("ankara") && !finds("codex"));
    }

    #[test]
    fn an_unused_chat_is_found_again() {
        let store = MirkStore::open_in_memory().unwrap();
        let new =
            |id| store.create_thread_full(id, "p", Some("/p"), "New chat", "mirk", None, None, 0);
        assert!(store.empty_chat("p", Some("/p")).unwrap().is_none());
        new("one").unwrap();
        let found = store.empty_chat("p", Some("/p")).unwrap().unwrap();
        assert_eq!(found.thread_id, "one");
        assert!(store.empty_chat("p", Some("/q")).unwrap().is_none());
        assert!(store.empty_chat("q", Some("/p")).unwrap().is_none());
        store.update_thread_title("one", "Used").unwrap();
        assert!(store.empty_chat("p", Some("/p")).unwrap().is_none());
    }

    #[test]
    fn the_migration_removes_what_is_no_conversation() {
        let store = MirkStore::open_in_memory().unwrap();
        let long_ago = "2026-01-01T00:00:00+00:00";
        for (id, title) in [("old", "New chat"), ("new", "New chat"), ("named", "Plan")] {
            store.create_thread(id, "p", title).unwrap();
        }
        import(&store, "gemini", &[(
            "g1",
            0,
            "<session_context>\nThis is the Gemini CLI. We are setting up the context for our chat.\n</session_context>",
        )]);
        import(&store, "talk", &START);
        {
            let mut guard = store.lock();
            guard
                .execute(
                    "UPDATE chat_threads SET created_at = ?1 WHERE thread_id <> 'new'",
                    [long_ago],
                )
                .unwrap();
            guard
                .execute(
                    "UPDATE chat_threads SET source_agent = 'gemini_cli'
                      WHERE external_session_id IN ('gemini', 'talk')",
                    [],
                )
                .unwrap();
            let tx = guard.transaction().unwrap();
            tidy(&tx).unwrap();
            tx.commit().unwrap();
        }
        let mut left: Vec<_> = store.list_threads().unwrap();
        left.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
        let left: Vec<_> = left.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(left.len(), 3, "{left:?}");
        assert!(["New chat", "Plan", "Title of talk"]
            .iter()
            .all(|t| left.contains(t)));
    }

    #[test]
    fn the_migration_removes_notes_of_the_tools_and_doubled_pictures() {
        let store = MirkStore::open_in_memory().unwrap();
        let picture = "<image name=[Image #1]>\n</image>\nWhat is  this?";
        // The person wrote something behind what a tool had put there.
        let own = "<environment_context>x</environment_context>\n\
                   <local-command-stdout>y</local-command-stdout> And now?";
        let said = |session: &str| {
            let messages = store.list_messages(&chat_id_of(&store, session)).unwrap();
            let texts = messages.into_iter().map(|m| m.content);
            texts.collect::<Vec<_>>().join("|")
        };
        // Every second message is from the person.
        let messages = [
            ("u1", 0, picture),
            ("a1", 0, "<skill> is a tag"),
            ("u2", 0, "What is this?"),
            ("a2", 1, "A cat"),
            (
                "u3",
                2,
                "<turn_aborted>\nThe user interrupted</turn_aborted>",
            ),
            ("a3", 3, "Go on?"),
            ("u4", 9, "What is this?"),
            ("a4", 10, "A dog"),
            ("u5", 11, "<skill>\n<name>x</name></skill>"),
            ("a5", 12, "[Request interrupted by user] is a note"),
            ("u6", 13, "[Request interrupted by user for tool use]"),
            ("a6", 14, "Yes"),
            ("u7", 15, own),
            ("a7", 16, "Well"),
            (
                "u8",
                17,
                "<local-command-stdout>ok</local-command-stdout>\n",
            ),
        ];
        import_of(&store, "codex_cli", "x", &messages);
        import_of(&store, "claude_code", "c", &messages);
        // Nothing was said in these.
        let left_at_once = "<command-name>/exit</command-name>\n\
                            <command-args></command-args>";
        import_of(
            &store,
            "claude_code",
            "left",
            &[
                ("u1", 0, left_at_once),
                ("a1", 1, "x"),
                ("u2", 2, "<local-command-stdout>Bye!</local-command-stdout>"),
            ],
        );
        let left_chat = chat_id_of(&store, "left");
        let set = "DELETE FROM chat_messages WHERE thread_id = ?1 AND role <> 'user'";
        store.lock().execute(set, [&left_chat]).unwrap();
        {
            let mut guard = store.lock();
            let tx = guard.transaction().unwrap();
            tidy(&tx).unwrap();
            tx.commit().unwrap();
        }
        let left = [
            picture,
            "<skill> is a tag",
            "A cat",
            "Go on?",
            "What is this?",
            "A dog",
            "[Request interrupted by user] is a note",
            "[Request interrupted by user for tool use]",
            "Yes",
            own,
            "Well",
            "<local-command-stdout>ok</local-command-stdout>\n",
        ];
        assert_eq!(said("x"), left.join("|"));
        assert_eq!(said("c").matches("What is this?").count(), 2);
        assert!(store.get_thread(&left_chat).unwrap().is_none());
        let end = [
            "[Request interrupted by user] is a note",
            "Yes",
            own,
            "Well",
        ];
        assert!(said("c").ends_with(&format!("</skill>|{}", end.join("|"))));
    }

    #[test]
    fn a_copy_does_not_take_the_place_of_the_chat_that_was_put_away() {
        let store = MirkStore::open_in_memory().unwrap();
        let more = [START[0], START[1], ("u2", 2, "More"), ("a2", 3, "Yes")];
        import(&store, "whole", &more);
        import(&store, "copy", &START);
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false), [row("whole", None)]);
        let whole = chat_of(&store, "whole").thread_id;
        store.set_chat_archived(&whole, true).unwrap();
        assert_eq!(rows(&store, false), []);
        assert_eq!(rows(&store, true), [row("whole", None)]);
        // Somebody goes on in the copy, and then in the chat too.
        store.set_chat_archived(&whole, false).unwrap();
        assert_eq!(rows(&store, false), [row("whole", None)]);
        assert_eq!(rows(&store, true), []);
    }

    #[test]
    fn a_copy_that_the_app_put_away_stays_there_when_the_chat_is_taken_back() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "whole", &[START[0], START[1], ("u2", 2, "More")]);
        import(&store, "copy", &START);
        let app = |archived: bool| {
            let away = |id: &str, archived| AppSession {
                archived,
                ..of_app(id, None)
            };
            let sessions = [away("whole", archived), away("copy", true)];
            store.note_app_sessions(&sessions, true).unwrap();
            store.refresh_chat_parts().unwrap();
        };
        app(false);
        let whole = chat_id_of(&store, "whole");
        store.set_chat_archived(&whole, true).unwrap();
        assert_eq!(rows(&store, false), []);
        assert!(store.take_chat_back(&whole).unwrap());
        assert_eq!(rows(&store, false), [row("whole", None)]);
        app(true);
        assert_eq!(rows(&store, false), []);
    }

    #[test]
    fn a_branch_that_the_app_shows_is_no_copy_of_what_is_put_away() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "main", &[START[0], START[1], ("u2", 2, "More")]);
        // Nothing was said in it yet.
        import(&store, "branch", &START);
        let app = |archived: bool| {
            let sessions = [
                AppSession {
                    archived,
                    ..of_app("main", None)
                },
                of_app("branch", Some(("main", ChatPart::Branch))),
            ];
            store.note_app_sessions(&sessions, true).unwrap();
            store.refresh_chat_parts().unwrap();
        };
        app(false);
        assert_eq!(rows(&store, false)[0], row("main", None));
        app(true);
        assert_eq!(rows(&store, false), [row("branch", None)]);
        assert_eq!(rows(&store, true), [row("main", None)]);
    }

    #[test]
    fn whoever_writes_in_an_earlier_part_takes_the_chat_back() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "before", &START);
        import(&store, "after", &[("u8", 8, "On"), ("a8", 9, "Fine")]);
        let away = |id: &str, part_of| AppSession {
            archived: true,
            ..of_app(id, part_of)
        };
        let sessions = [
            away("after", None),
            away("before", Some(("after", ChatPart::Earlier))),
        ];
        store.note_app_sessions(&sessions, true).unwrap();
        store.refresh_chat_parts().unwrap();
        assert_eq!(rows(&store, false), []);
        let before = chat_of(&store, "before");
        assert_eq!(before.part, Some(ChatPart::Earlier));
        assert!(store.take_chat_back(&before.thread_id).unwrap());
        assert_eq!(rows(&store, false)[0], row("after", None));
    }

    #[test]
    fn the_name_from_the_person_goes_along_to_the_new_session() {
        let store = MirkStore::open_in_memory().unwrap();
        for (session, name) in [("a", "Mine"), ("b", "Also mine"), ("c", "")] {
            import(&store, session, &[(session, 0, session)]);
            let next = format!("{session} next");
            import(&store, &next, &[(&next, 5, &next)]);
            if !name.is_empty() {
                store
                    .rename_chat(&chat_id_of(&store, session), name)
                    .unwrap();
            }
        }
        store
            .rename_chat(&chat_id_of(&store, "b next"), "Its own")
            .unwrap();
        let sessions = ["a", "b", "c"].map(|session| {
            let next = format!("{session} next");
            [
                of_app(&next, None),
                of_app(session, Some((&next, ChatPart::Earlier))),
            ]
        });
        store.note_app_sessions(&sessions.concat(), true).unwrap();
        let names = || {
            store.refresh_chat_parts().unwrap();
            ["a next", "b next", "c next"].map(|next| chat_of(&store, next).title)
        };
        assert_eq!(names(), ["Mine", "Its own", "Title of c next"]);
        // Later the new chat gets another name, which stays.
        let next = chat_id_of(&store, "a next");
        store.rename_chat(&next, "Better").unwrap();
        assert_eq!(names()[0], "Better");
    }

    #[test]
    fn a_name_goes_along_when_the_new_session_began_as_a_copy() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "old", &START);
        let id = chat_id_of(&store, "old");
        store.rename_chat(&id, "Mine").unwrap();
        import(&store, "new", &[START[0], START[1], ("u2", 2, "More")]);
        // The transcripts are read before the app says that it is the same chat.
        store.refresh_chat_parts().unwrap();
        assert_eq!(chat_of(&store, "new").title, "Title of new");
        let sessions = [
            of_app("new", None),
            of_app("old", Some(("new", ChatPart::Earlier))),
        ];
        store.note_app_sessions(&sessions, true).unwrap();
        assert!(store.refresh_chat_parts().unwrap());
        assert_eq!(chat_of(&store, "new").title, "Mine");
        assert_eq!(rows(&store, false), [row("new", None)]);
        assert!(!store.refresh_chat_parts().unwrap());
    }

    #[test]
    fn the_earlier_part_of_a_branch_is_not_of_the_main_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        import(&store, "a", &[START[0], START[1], ("u2", 2, "More")]);
        import(&store, "b1", &[START[0], START[1], ("u3", 3, "Other")]);
        import(
            &store,
            "b2",
            &[START[0], ("a9", 4, "Summary"), ("u4", 5, "On")],
        );
        let app = |archived: bool| {
            let sessions = [
                AppSession {
                    archived,
                    ..of_app("a", None)
                },
                of_app("b2", Some(("a", ChatPart::Branch))),
                of_app("b1", Some(("b2", ChatPart::Earlier))),
            ];
            store.note_app_sessions(&sessions, true).unwrap();
            store.refresh_chat_parts().unwrap();
        };
        app(false);
        let id = |session: &str| chat_of(&store, session).thread_id;
        assert_eq!(rows(&store, false).len(), 3);
        assert_eq!(store.chat_with_copies(&id("a")).unwrap(), [id("a")]);
        let of_branch = store.chat_with_copies(&id("b2")).unwrap();
        assert_eq!(of_branch, [id("b2"), id("b1")]);
        // Only the main chat is put away: the branch stays, and what was said before in it too.
        app(true);
        let branch = [row("b2", None), row("b1", Some(ChatPart::Earlier))];
        assert_eq!(rows(&store, false), branch);
        assert_eq!(rows(&store, true), [row("a", None)]);
    }

    #[test]
    fn a_copy_goes_with_the_chat_that_has_its_messages() {
        let store = MirkStore::open_in_memory().unwrap();
        let more = [("u9", 9, "Main"), ("a9", 10, "Yes"), ("u10", 11, "Go")];
        import(&store, "m", &[&START[..], &more[..]].concat());
        let branch = [("u3", 3, "Other"), ("a3", 4, "Fine")];
        import(&store, "f", &[&START[..], &branch[..]].concat());
        import(&store, "c", &[&START[..], &branch[..1]].concat());
        store.refresh_chat_parts().unwrap();
        let list = [row("m", None), row("f", Some(ChatPart::Branch))];
        assert_eq!(rows(&store, false), list);
        let branch = chat_of(&store, "f").thread_id;
        let gone = store.chat_with_copies(&branch).unwrap();
        assert_eq!(gone.len(), 2);
        store.delete_chats(&gone).unwrap();
        assert_eq!(rows(&store, false), [row("m", None)]);
    }

    #[test]
    fn whoever_writes_in_a_branch_takes_it_out_of_the_archive() {
        let store = MirkStore::open_in_memory().unwrap();
        import(
            &store,
            "m",
            &[START[0], START[1], ("u2", 2, "A"), ("a2", 3, "B")],
        );
        import(&store, "f", &[START[0], START[1], ("u3", 4, "C")]);
        store.refresh_chat_parts().unwrap();
        let (main, branch) = (chat_of(&store, "m"), chat_of(&store, "f"));
        assert_eq!(branch.part, Some(ChatPart::Branch));
        assert!(!store.take_chat_back(&branch.thread_id).unwrap());
        store.set_chat_archived(&main.thread_id, true).unwrap();
        assert_eq!(rows(&store, false), []);
        assert!(store.take_chat_back(&branch.thread_id).unwrap());
        assert_eq!(rows(&store, false), [row("f", None)]);
        assert_eq!(rows(&store, true), [row("m", None)]);
        assert!(store.take_chat_back(&main.thread_id).unwrap());
        assert_eq!(rows(&store, true), []);
    }

    #[test]
    fn a_chat_that_is_put_away_again_in_its_app_goes_away_here() {
        let store = MirkStore::open_in_memory().unwrap();
        import_of(&store, "codex_cli", "x", &START);
        let chat = chat_of(&store, "x").thread_id;
        let app = |archived: Option<bool>| {
            let session = archived.map(|archived| AppSession {
                archived,
                ..of_app("x", None)
            });
            store.note_app_sessions(session.as_slice(), true).unwrap();
            chat_of(&store, "x").archived
        };
        assert!(app(Some(true)));
        store.set_chat_archived(&chat, false).unwrap();
        assert!(!app(Some(true)), "the person wants it here");
        assert!(!app(None));
        assert!(app(Some(true)), "put away once more");
        // Put away here, then there, and taken back there.
        store.set_chat_archived(&chat, true).unwrap();
        assert!(!app(Some(false)));
    }

    #[test]
    fn a_long_copy_of_a_tool_without_names_is_found() {
        let store = MirkStore::open_in_memory().unwrap();
        let words: Vec<String> = (0..900).map(|i| format!("Words {i}")).collect();
        let keys: Vec<String> = (0..1800).map(|i| format!("k{i}")).collect();
        let all = |from: usize, count: usize| -> Vec<(&str, u32, &str)> {
            let one = |i: usize| (&*keys[from + i], (i / 20) as u32, &*words[i]);
            (0..count).map(one).collect()
        };
        import_of(&store, "antigravity", "long", &all(0, 900));
        import_of(&store, "antigravity", "copy", &all(900, 899));
        let began = std::time::Instant::now();
        store.refresh_chat_parts().unwrap();
        assert!(began.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(rows(&store, false), [row("long", None)]);
        let copy = store.get_thread(&chat_id_of(&store, "copy"));
        assert_eq!(copy.unwrap().unwrap().part, Some(ChatPart::Same));
    }
}
