//! How long the answers took and how good they were. Nothing of what was written is in here.

use super::*;

/// One answer. The words are fixed ones of Mirk, the names those of the provider's list.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnFacts {
    pub task_id: String,
    pub thread_id: String,
    pub provider: &'static str,
    pub model: String,
    pub model_name: String,
    pub effort: String,
    pub category: TaskCategory,
    /// `auto`, `person`, or `took_over` when the first choice did not answer.
    pub chosen: &'static str,
    /// More than 1: several models worked on it.
    pub steps: usize,
    /// The model of the answer before it. `None`: there is none, or nobody knows.
    pub model_before: Option<String>,
    /// Milliseconds since the message began, like the next two and `total_ms`.
    pub started_ms: Option<u64>,
    /// `None` for a tool that does not tell.
    pub ready_ms: Option<u64>,
    pub first_ms: Option<u64>,
    pub total_ms: u64,
    /// How long the Judge and the corrections took. `None`: there were none.
    pub check_ms: Option<u64>,
    /// The person had to answer a question, and that is in the times too.
    pub asked: bool,
    /// `passed`, `failed` or `none`, before anything was corrected.
    pub tests: &'static str,
    /// The first verdict: `approved`, `advisory` or `needs_changes`; `failed` without one.
    pub judge: Option<String>,
    /// `kept`, `dropped` or `failed`.
    pub rework: Option<&'static str>,
    /// `completed`, `needs_changes` or `failed`.
    pub ended: &'static str,
}

/// The answer that the person says did not repair it.
#[derive(Debug, Clone, PartialEq)]
pub struct StillWrong {
    pub model: String,
    pub category: TaskCategory,
    pub steps: usize,
    pub ended: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WorkReport {
    /// The one with the most answers first.
    pub models: Vec<ModelTimes>,
    /// Answers after another one for which Mirk chose the model, and how many changed it.
    pub chosen: u64,
    pub changed: u64,
    pub judge: JudgeWork,
}

/// The middle times of a model: a few very slow answers do not move them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelTimes {
    pub name: String,
    pub answers: u64,
    pub first_ms: Option<u64>,
    pub done_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct JudgeWork {
    pub answers: u64,
    pub corrected: u64,
    pub check_ms: Option<u64>,
    /// Of the Judge and of the corrections.
    pub tokens: u64,
    /// A tool did not tell its numbers, so there were more.
    pub at_least: bool,
}

pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS turn_facts (
        task_id TEXT PRIMARY KEY,
        at TEXT NOT NULL,
        thread_id TEXT NULL REFERENCES chat_threads(thread_id) ON DELETE SET NULL,
        provider TEXT NOT NULL,
        model TEXT NOT NULL,
        model_name TEXT NOT NULL,
        effort TEXT NOT NULL,
        category TEXT NOT NULL,
        chosen TEXT NOT NULL,
        steps INTEGER NOT NULL,
        model_before TEXT NULL,
        started_ms INTEGER NULL,
        ready_ms INTEGER NULL,
        first_ms INTEGER NULL,
        total_ms INTEGER NOT NULL,
        check_ms INTEGER NULL,
        asked INTEGER NOT NULL,
        tests TEXT NOT NULL,
        judge TEXT NULL,
        rework TEXT NULL,
        ended TEXT NOT NULL,
        still_wrong INTEGER NOT NULL DEFAULT 0
     );
     CREATE INDEX IF NOT EXISTS turn_facts_by_time ON turn_facts(at);";

/// Fewer say nothing certain about a model.
const MIN_ANSWERS: usize = 5;

fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let last = values.len().checked_sub(1)?;
    Some((values[last / 2] + values[values.len() / 2]) / 2)
}

fn millis(value: Option<i64>) -> Option<u64> {
    value.map(|n| n.max(0) as u64)
}

impl MirkStore {
    /// Notes an answer that is done. A message that runs again takes the place of its first try.
    pub fn add_turn(&self, turn: &TurnFacts) -> Result<()> {
        let number = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let took = chrono::Duration::milliseconds(number(turn.total_ms));
        let began = Utc::now().checked_sub_signed(took);
        self.lock().execute(
            "INSERT OR REPLACE INTO turn_facts (task_id, at, thread_id, provider, model,
                 model_name, effort, category, chosen, steps, model_before, started_ms, ready_ms,
                 first_ms, total_ms, check_ms, asked, tests, judge, rework, ended)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21)",
            params![
                turn.task_id,
                began.unwrap_or_else(Utc::now).to_rfc3339(),
                turn.thread_id,
                turn.provider,
                turn.model,
                turn.model_name,
                turn.effort,
                enum_to_string(&turn.category)?,
                turn.chosen,
                number(turn.steps as u64),
                turn.model_before,
                turn.started_ms.map(number),
                turn.ready_ms.map(number),
                turn.first_ms.map(number),
                number(turn.total_ms),
                turn.check_ms.map(number),
                turn.asked,
                turn.tests,
                turn.judge,
                turn.rework,
                turn.ended,
            ],
        )?;
        Ok(())
    }

    /// The person says that this answer did not repair it. `None` when that is noted already, so
    /// that it counts once.
    pub fn note_still_wrong(&self, task_id: &str) -> Result<Option<StillWrong>> {
        let conn = self.lock();
        let turn = conn
            .query_row(
                "UPDATE turn_facts SET still_wrong = 1 WHERE task_id = ?1 AND still_wrong = 0
                 RETURNING model, category, steps, ended",
                [task_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .optional()?;
        // A category that this build does not know was written by another version.
        Ok(turn.and_then(|(model, category, steps, ended)| {
            Some(StillWrong {
                model,
                category: serde_json::from_value(serde_json::Value::String(category)).ok()?,
                steps: usize::try_from(steps).ok()?,
                ended,
            })
        }))
    }

    /// What the finished answers since then say about the models, about Auto and about the Judge.
    pub fn work_report(&self, since: DateTime<Utc>) -> Result<WorkReport> {
        let (conn, since) = (self.lock(), since.to_rfc3339());
        // The clock of an answer that went from one model to another belongs to neither of them.
        let mut stmt = conn.prepare(
            "SELECT model, model_name, first_ms, CASE asked WHEN 0 THEN total_ms END
               FROM turn_facts WHERE at >= ?1 AND ended <> 'failed' AND steps = 1
                AND chosen <> 'took_over' ORDER BY at",
        )?;
        let mut of_model: HashMap<String, (String, u64, Vec<u64>, Vec<u64>)> = HashMap::new();
        let mut rows = stmt.query([&since])?;
        while let Some(row) = rows.next()? {
            let (name, answers, first, done) = of_model.entry(row.get(0)?).or_default();
            *name = row.get(1)?;
            *answers += 1;
            first.extend(millis(row.get(2)?));
            done.extend(millis(row.get(3)?));
        }
        let typical = |times: Vec<u64>| match times.len() {
            0..MIN_ANSWERS => None,
            _ => median(times),
        };
        let mut models: Vec<ModelTimes> = of_model
            .into_values()
            .filter(|(_, answers, ..)| *answers >= MIN_ANSWERS as u64)
            .map(|(name, answers, first, done)| ModelTimes {
                name,
                answers,
                first_ms: typical(first),
                done_ms: typical(done),
            })
            .collect();
        models.sort_by(|a, b| b.answers.cmp(&a.answers).then_with(|| a.name.cmp(&b.name)));

        let (chosen, changed) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(model <> model_before), 0) FROM turn_facts
              WHERE at >= ?1 AND ended <> 'failed' AND steps = 1 AND chosen <> 'person'
                AND model_before IS NOT NULL",
            [&since],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
        )?;

        // Reviews from before this table have no answer in it, so they are not added.
        let mut stmt = conn.prepare(
            "SELECT CASE f.asked WHEN 0 THEN f.check_ms END, f.rework, COALESCE(SUM(t.fresh + t.cached + t.output), 0),
                    COUNT(*) FILTER (WHERE t.purpose = 'review'),
                    COUNT(*) FILTER (WHERE t.purpose = 'rework')
               FROM turn_facts f LEFT JOIN token_use t
                 ON t.task_id = f.task_id AND t.purpose IN ('review', 'rework')
              WHERE f.at >= ?1 AND f.judge IN ('approved', 'advisory', 'needs_changes')
              GROUP BY f.task_id",
        )?;
        let (mut judge, mut took) = (JudgeWork::default(), Vec::new());
        let mut rows = stmt.query([&since])?;
        while let Some(row) = rows.next()? {
            took.extend(millis(row.get(0)?));
            let rework: Option<String> = row.get(1)?;
            let told = |i: usize| Ok::<_, rusqlite::Error>(row.get::<_, i64>(i)? > 0);
            judge.answers += 1;
            judge.corrected += u64::from(rework.as_deref() == Some("kept"));
            judge.tokens += row.get::<_, i64>(2)?.max(0) as u64;
            judge.at_least |= !told(3)? || rework.is_some() && !told(4)?;
        }
        judge.check_ms = median(took);
        Ok(WorkReport {
            models,
            chosen,
            changed,
            judge,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(task_id: &str) -> TurnFacts {
        TurnFacts {
            task_id: task_id.into(),
            thread_id: "t1".into(),
            provider: "claude_code",
            model: "opus".into(),
            model_name: "Opus".into(),
            effort: "High".into(),
            category: TaskCategory::Debugging,
            chosen: "auto",
            steps: 1,
            model_before: None,
            started_ms: Some(100),
            ready_ms: Some(900),
            first_ms: Some(2_000),
            total_ms: 10_000,
            check_ms: None,
            asked: false,
            tests: "none",
            judge: None,
            rework: None,
            ended: "completed",
        }
    }

    fn store_with(turns: impl IntoIterator<Item = TurnFacts>) -> MirkStore {
        let store = MirkStore::open_in_memory().unwrap();
        store
            .create_thread_full("t1", "F", None, "Chat", "mirk", None, None, 0)
            .unwrap();
        for turn in turns {
            store.add_turn(&turn).unwrap();
        }
        store
    }

    fn of_today(store: &MirkStore) -> WorkReport {
        let since = Utc::now() - chrono::Duration::days(1);
        store.work_report(since).unwrap()
    }

    fn used(store: &MirkStore, task_id: &str, purpose: &str, fresh: u64) {
        let item = TokenUse {
            thread_id: "t1".into(),
            task_id: task_id.into(),
            purpose: purpose.into(),
            sums: TokenSums {
                calls: 1,
                fresh,
                cached: 10,
                output: 1,
            },
            ..TokenUse::default()
        };
        store.add_token_use(&item).unwrap();
    }

    #[test]
    fn an_answer_is_noted_once_and_outlives_its_chat() {
        let again = TurnFacts {
            model: "sonnet".into(),
            ..turn("k1")
        };
        let store = store_with([turn("k1"), again]);
        let rows = |sql: &str| -> Vec<(String, Option<String>)> {
            let conn = store.lock();
            let mut stmt = conn.prepare(sql).unwrap();
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
            rows.unwrap().map(Result::unwrap).collect()
        };
        let all = "SELECT model, thread_id FROM turn_facts";
        assert_eq!(rows(all), [("sonnet".into(), Some("t1".into()))]);
        store.delete_thread("t1").unwrap();
        assert_eq!(rows(all), [("sonnet".into(), None)]);
    }

    #[test]
    fn a_time_is_that_of_the_beginning() {
        let slow = TurnFacts {
            total_ms: 2 * 24 * 3_600_000,
            judge: Some("approved".into()),
            ..turn("slow")
        };
        let store = store_with([slow]);
        assert_eq!(of_today(&store), WorkReport::default());
        let since = Utc::now() - chrono::Duration::days(3);
        assert_eq!(store.work_report(since).unwrap().judge.answers, 1);
    }

    #[test]
    fn an_answer_that_did_not_repair_it_counts_once() {
        let relay = TurnFacts {
            steps: 3,
            ended: "needs_changes",
            ..turn("k2")
        };
        let store = store_with([turn("k1"), relay, turn("future")]);
        let found = StillWrong {
            model: "opus".into(),
            category: TaskCategory::Debugging,
            steps: 1,
            ended: "completed".into(),
        };
        assert_eq!(store.note_still_wrong("k1").unwrap(), Some(found.clone()));
        assert_eq!(store.note_still_wrong("k1").unwrap(), None);
        assert_eq!(store.note_still_wrong("nobody").unwrap(), None);
        let relay = StillWrong {
            steps: 3,
            ended: "needs_changes".into(),
            ..found
        };
        assert_eq!(store.note_still_wrong("k2").unwrap(), Some(relay));
        let newer = "UPDATE turn_facts SET category = 'from_the_future' WHERE task_id = 'future'";
        store.lock().execute(newer, []).unwrap();
        assert_eq!(store.note_still_wrong("future").unwrap(), None);
    }

    #[test]
    fn a_model_shows_its_middle_times_from_five_answers_on() {
        assert_eq!(of_today(&store_with([])), WorkReport::default());

        let timed = |i: u64| TurnFacts {
            first_ms: Some(i * 1_000),
            total_ms: i * i * 1_000,
            ..turn(&format!("k{i}"))
        };
        let store = store_with((1..=4).map(timed));
        assert!(of_today(&store).models.is_empty());

        // One slow answer of five, and then an even number of them.
        store.add_turn(&timed(60)).unwrap();
        let opus = |answers, first_ms, done_ms| ModelTimes {
            name: "Opus".into(),
            answers,
            first_ms: Some(first_ms),
            done_ms: Some(done_ms),
        };
        assert_eq!(of_today(&store).models, [opus(5, 3_000, 9_000)]);
        store.add_turn(&timed(6)).unwrap();
        assert_eq!(of_today(&store).models, [opus(6, 3_500, 12_500)]);

        // None of these says how long this model takes.
        let slow = |task_id: &str| TurnFacts {
            first_ms: Some(900_000),
            total_ms: 900_000,
            ..turn(task_id)
        };
        for other in [
            TurnFacts {
                steps: 2,
                ..slow("relay")
            },
            TurnFacts {
                chosen: "took_over",
                ..slow("after")
            },
            TurnFacts {
                ended: "failed",
                ..slow("broken")
            },
        ] {
            store.add_turn(&other).unwrap();
        }
        assert_eq!(of_today(&store).models, [opus(6, 3_500, 12_500)]);

        // The person thought about a question for a while; the first sign came before that.
        let asked = TurnFacts {
            first_ms: Some(3_500),
            asked: true,
            ..slow("asked")
        };
        store.add_turn(&asked).unwrap();
        assert_eq!(of_today(&store).models, [opus(7, 3_500, 12_500)]);
    }

    #[test]
    fn a_time_that_too_few_answers_have_is_missing() {
        let store = store_with((0..6).map(|i| TurnFacts {
            first_ms: (i < 4).then_some(1_000),
            ready_ms: None,
            ..turn(&format!("k{i}"))
        }));
        let expected = ModelTimes {
            name: "Opus".into(),
            answers: 6,
            first_ms: None,
            done_ms: Some(10_000),
        };
        assert_eq!(of_today(&store).models, [expected]);
    }

    #[test]
    fn only_the_choices_of_mirk_count_as_changes() {
        let after = |task_id: &str, before: Option<&str>| TurnFacts {
            model_before: before.map(str::to_string),
            ..turn(task_id)
        };
        let store = store_with([
            after("first", None),
            after("same", Some("opus")),
            after("other", Some("sonnet")),
            TurnFacts {
                chosen: "took_over",
                ..after("after", Some("sonnet"))
            },
            TurnFacts {
                chosen: "person",
                ..after("mine", Some("sonnet"))
            },
            TurnFacts {
                steps: 2,
                ..after("relay", Some("sonnet"))
            },
            TurnFacts {
                ended: "failed",
                ..after("broken", Some("sonnet"))
            },
        ]);
        let report = of_today(&store);
        assert_eq!((report.chosen, report.changed), (3, 2));
    }

    #[test]
    fn the_judge_is_added_up_from_the_answers_it_read() {
        let judged = |task_id: &str, verdict: &str, rework, check_ms| TurnFacts {
            judge: Some(verdict.into()),
            check_ms: Some(check_ms),
            rework,
            ..turn(task_id)
        };
        let store = store_with([
            turn("alone"),
            judged("good", "approved", None, 10_000),
            judged("better", "needs_changes", Some("kept"), 60_000),
            judged("not better", "advisory", Some("dropped"), 40_000),
            judged("no judge", "failed", None, 900_000),
        ]);
        for (task_id, purpose, fresh) in [
            ("before the update", "review", 9_000_000),
            ("alone", "answer", 8_000_000),
            ("good", "answer", 7_000_000),
            ("good", "review", 100),
            ("better", "review", 200),
            ("better", "rework", 300),
            ("better", "review", 200),
            ("not better", "review", 400),
            ("not better", "rework", 500),
        ] {
            used(&store, task_id, purpose, fresh);
        }
        let expected = JudgeWork {
            answers: 3,
            corrected: 1,
            check_ms: Some(40_000),
            tokens: 1_700 + 6 * 11,
            at_least: false,
        };
        assert_eq!(of_today(&store).judge, expected);

        // The person had to answer a question during the correction, and was away.
        let slow = TurnFacts {
            asked: true,
            ..judged("asked", "needs_changes", Some("kept"), 1_500_000)
        };
        store.add_turn(&slow).unwrap();
        used(&store, "asked", "review", 100);
        used(&store, "asked", "rework", 100);
        let expected = JudgeWork {
            answers: 4,
            corrected: 2,
            tokens: expected.tokens + 200 + 2 * 11,
            ..expected
        };
        assert_eq!(of_today(&store).judge, expected);

        // The tool of this Judge does not tell its numbers.
        let silent = judged("silent", "approved", None, 20_000);
        store.add_turn(&silent).unwrap();
        let expected = JudgeWork {
            answers: 5,
            check_ms: Some(30_000),
            at_least: true,
            ..expected
        };
        assert_eq!(of_today(&store).judge, expected);
    }

    #[test]
    fn a_correction_without_numbers_is_said_too() {
        let store = store_with([TurnFacts {
            judge: Some("needs_changes".into()),
            rework: Some("failed"),
            check_ms: Some(5_000),
            ..turn("k1")
        }]);
        used(&store, "k1", "review", 100);
        let judge = of_today(&store).judge;
        assert_eq!((judge.tokens, judge.at_least), (111, true));
    }
}
