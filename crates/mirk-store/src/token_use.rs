//! What the calls to the models used, as the tools report it.

use super::*;

/// One call to a model.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TokenUse {
    pub thread_id: String,
    pub task_id: String,
    /// `answer`, `step`, `review` or `rework`.
    pub purpose: String,
    pub provider: String,
    pub model: String,
    pub sums: TokenSums,
    /// How much the tool had in mind at the end; 0 when it does not say.
    pub context: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TokenSums {
    pub calls: u64,
    /// Read for the first time, at the full price.
    pub fresh: u64,
    /// Read again from the provider's memory, for about a tenth of the price.
    pub cached: u64,
    pub output: u64,
}

impl TokenSums {
    fn from_row(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Self> {
        let count =
            |i: usize| Ok::<_, rusqlite::Error>(row.get::<_, i64>(first + i)?.max(0) as u64);
        Ok(Self {
            calls: count(0)?,
            fresh: count(1)?,
            cached: count(2)?,
            output: count(3)?,
        })
    }
}

/// The columns that [`TokenSums::from_row`] reads.
const SUMS: &str = "COUNT(*), COALESCE(SUM(fresh), 0), COALESCE(SUM(cached), 0), \
                    COALESCE(SUM(output), 0)";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenShare {
    pub name: String,
    #[serde(flatten)]
    pub sums: TokenSums,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TokenReport {
    pub total: TokenSums,
    pub by_purpose: Vec<TokenShare>,
    pub by_model: Vec<TokenShare>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ChatTokens {
    pub total: TokenSums,
    /// What the tool that answered last has in mind; 0 when it does not say.
    pub context: u64,
    /// By the id of the answer.
    pub messages: HashMap<String, TokenSums>,
}

/// The newest answer a tool gave in a chat.
#[derive(Debug, Clone, PartialEq)]
pub struct LastCall {
    pub at: DateTime<Utc>,
    pub model: String,
    /// How much the tool had in mind at the end; 0 when it does not say.
    pub context: u64,
}

pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS token_use (
        id INTEGER PRIMARY KEY,
        at TEXT NOT NULL,
        thread_id TEXT NULL REFERENCES chat_threads(thread_id) ON DELETE SET NULL,
        task_id TEXT NOT NULL,
        message_id TEXT NULL,
        purpose TEXT NOT NULL,
        provider TEXT NOT NULL,
        model TEXT NOT NULL,
        fresh INTEGER NOT NULL,
        cached INTEGER NOT NULL,
        output INTEGER NOT NULL,
        context INTEGER NOT NULL
     );
     CREATE INDEX IF NOT EXISTS token_use_by_thread ON token_use(thread_id);
     CREATE INDEX IF NOT EXISTS token_use_by_time ON token_use(at);";

impl MirkStore {
    pub fn add_token_use(&self, item: &TokenUse) -> Result<()> {
        let number = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        self.lock().execute(
            "INSERT INTO token_use (at, thread_id, task_id, purpose, provider, model,
                                    fresh, cached, output, context)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                Utc::now().to_rfc3339(),
                item.thread_id,
                item.task_id,
                item.purpose,
                item.provider,
                item.model,
                number(item.sums.fresh),
                number(item.sums.cached),
                number(item.sums.output),
                number(item.context),
            ],
        )?;
        Ok(())
    }

    /// The calls of a task led to this answer.
    pub fn token_use_led_to(&self, task_id: &str, message_id: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE token_use SET message_id = ?2 WHERE task_id = ?1 AND message_id IS NULL",
            params![task_id, message_id],
        )?;
        Ok(())
    }

    pub fn token_report(&self, since: DateTime<Utc>) -> Result<TokenReport> {
        let (conn, since) = (self.lock(), since.to_rfc3339());
        let shares = |column: &str| -> Result<Vec<TokenShare>> {
            let mut stmt = conn.prepare(&format!(
                "SELECT {column}, {SUMS} FROM token_use WHERE at >= ?1 GROUP BY {column}
                 ORDER BY SUM(fresh + cached + output) DESC"
            ))?;
            let rows = stmt.query_map([&since], |row| {
                let sums = TokenSums::from_row(row, 1)?;
                Ok(TokenShare {
                    name: row.get(0)?,
                    sums,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        Ok(TokenReport {
            total: conn.query_row(
                &format!("SELECT {SUMS} FROM token_use WHERE at >= ?1"),
                [&since],
                |row| TokenSums::from_row(row, 0),
            )?,
            by_purpose: shares("purpose")?,
            by_model: shares("model")?,
        })
    }

    /// The last one that the chat still shows: a corrected message is not a part of it any more.
    pub fn last_call(&self, thread_id: &str, provider: &str) -> Result<Option<LastCall>> {
        let row = self
            .lock()
            .query_row(
                "SELECT at, model, context FROM token_use WHERE thread_id = ?1 AND provider = ?2
                    AND purpose IN ('answer', 'rework')
                    AND NOT EXISTS (SELECT 1 FROM earlier_messages e
                                     WHERE e.message_id = 'user-' || token_use.task_id)
                  ORDER BY context > 0 DESC, id DESC LIMIT 1",
                [thread_id, provider],
                |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get::<_, i64>(2)?)),
            )
            .optional()?;
        Ok(row.and_then(|(at, model, context)| {
            Some(LastCall {
                at: DateTime::parse_from_rfc3339(&at).ok()?.with_timezone(&Utc),
                model,
                context: context.max(0) as u64,
            })
        }))
    }

    pub fn chat_tokens(&self, thread_id: &str) -> Result<ChatTokens> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT message_id, {SUMS} FROM token_use
              WHERE thread_id = ?1 AND message_id IS NOT NULL GROUP BY message_id"
        ))?;
        let rows = stmt.query_map([thread_id], |row| {
            Ok((row.get(0)?, TokenSums::from_row(row, 1)?))
        })?;
        Ok(ChatTokens {
            total: conn.query_row(
                &format!("SELECT {SUMS} FROM token_use WHERE thread_id = ?1"),
                [thread_id],
                |row| TokenSums::from_row(row, 0),
            )?,
            context: conn
                .query_row(
                    "SELECT context FROM token_use WHERE thread_id = ?1
                        AND purpose IN ('answer', 'rework') AND context > 0 ORDER BY id DESC LIMIT 1",
                    [thread_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map_or(0, |n| n.max(0) as u64),
            messages: rows.collect::<rusqlite::Result<_>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(purpose: &str, model: &str, fresh: u64, context: u64) -> TokenUse {
        TokenUse {
            thread_id: "t1".into(),
            task_id: "k1".into(),
            purpose: purpose.into(),
            provider: "claude_code".into(),
            model: model.into(),
            sums: TokenSums {
                calls: 1,
                fresh,
                cached: 10 * fresh,
                output: 1,
            },
            context,
        }
    }

    #[test]
    fn what_a_message_used_is_added_up_and_outlives_its_chat() {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .create_thread_full("t1", "F", None, "Chat", "mirk", None, None, 0)
            .unwrap();
        store
            .add_token_use(&used("answer", "opus", 100, 5000))
            .unwrap();
        store
            .add_token_use(&used("review", "haiku", 7, 90))
            .unwrap();
        store.token_use_led_to("k1", "m1").unwrap();
        // The next message has the same task id only when it is another task: this one is new.
        store
            .add_token_use(&TokenUse {
                task_id: "k2".into(),
                ..used("answer", "opus", 1, 6000)
            })
            .unwrap();

        let chat = store.chat_tokens("t1").unwrap();
        let sums = TokenSums {
            calls: 2,
            fresh: 107,
            cached: 1070,
            output: 2,
        };
        assert_eq!(chat.messages, HashMap::from([("m1".to_string(), sums)]));
        assert_eq!((chat.total.calls, chat.context), (3, 6000));
        let last = store.last_call("t1", "claude_code").unwrap().unwrap();
        assert_eq!((last.model.as_str(), last.context), ("opus", 6000));
        store.add_token_use(&used("step", "haiku", 1, 1)).unwrap();
        // A correction outside of the chat's own session, too.
        store.add_token_use(&used("rework", "opus", 2, 0)).unwrap();
        assert_eq!(store.last_call("t1", "claude_code").unwrap(), Some(last));
        assert_eq!(store.last_call("t1", "openai_codex").unwrap(), None);

        store.delete_thread("t1").unwrap();
        assert_eq!(store.chat_tokens("t1").unwrap(), ChatTokens::default());
        let report = store
            .token_report(Utc::now() - chrono::Duration::days(1))
            .unwrap();
        assert_eq!((report.total.calls, report.total.fresh), (5, 111));
        let names = |list: &[TokenShare]| list.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(
            names(&report.by_purpose),
            ["answer", "review", "rework", "step"]
        );
        assert_eq!(names(&report.by_model), ["opus", "haiku"]);
        let later = store
            .token_report(Utc::now() + chrono::Duration::days(1))
            .unwrap();
        assert_eq!(later, TokenReport::default());
    }
}
