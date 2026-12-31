//! What is done with a finished answer before the person gets it: its tests, the Judge, and a
//! correction by the model that wrote it.

use super::*;
use mirk_bridge::{ArbiterReviewOutput, JudgedRequest, JUDGE_ADVISORY_MIN_SCORE};
use mirk_core::{
    is_about_security, ChangedFile, Check, Checked, JudgeFinding, TaskProfile, TestReport,
    TestRunSummary, TestStatus, TokenSaver,
};
use mirk_store::AnswerCourse;

/// The worker writes this when a failed test or a remark of the Judge is no fault of its answer.
const NOTHING_TO_CORRECT: &str = "[nothing-to-correct]";

/// The answer as the person will see it.
pub(crate) struct Answer {
    pub text: String,
    pub diff: Option<RealGitDiff>,
}

pub(crate) struct Worker<'a> {
    pub report: &'a ProviderProbeReport,
    pub spec: &'a ProviderModelSpec,
    pub effort: &'a str,
    /// All models of a relay.
    pub names: &'a str,
    pub is_relay: bool,
    /// The session of its tool, when the answer is the last one there.
    pub session: Option<&'a str>,
}

/// The programs, the models and the slugs that may judge.
pub(crate) type JudgePool<'a> = (
    &'a [ProviderProbeReport],
    &'a [ProviderModelSpec],
    &'a HashSet<String>,
);

pub(crate) struct AnswerCheck<'a> {
    pub scope: &'a TurnScope<'a>,
    pub worker: Worker<'a>,
    pub mode: ArbiterMode,
    pub profile: &'a TaskProfile,
    /// What the Judge measures the answer by.
    pub request: JudgedRequest,
    /// The words of the message, and the chat before it.
    pub prompt: String,
    pub history: &'a [(String, String)],
    pub earlier: &'a [ChatMessageRecord],
    /// `None`: the work was done on another computer, and the Judge is a model of this one.
    pub judges: Option<JudgePool<'a>>,
}

/// What came of it.
#[derive(Default)]
pub(crate) struct Findings {
    /// The Judge's word about the text that the person sees, and why this model judged.
    pub review: Option<(ArbiterReviewOutput, String)>,
    pub course: Option<AnswerCourse>,
    /// Why the Judge did not answer.
    pub no_answer: Option<String>,
    /// Unlike `in_session` only when the session of the tool ends with another text than the one
    /// that the person sees.
    pub is_corrected: bool,
    pub in_session: bool,
    /// The Judge's score before its remarks were worked in.
    pub first_score: Option<f64>,
    /// How good the model was before anybody helped it, see [`mirk_core::outcome`].
    pub lesson: Option<(f64, f64)>,
    pub first_tests: Option<TestReport>,
    /// The first verdict, or `failed`.
    pub first_verdict: Option<String>,
    /// `kept`, `dropped` or `failed`.
    pub rework: Option<&'static str>,
    /// Where the worker goes on after a correction: its session, or a copy of it.
    session: Option<String>,
    /// How long the Judge and the corrections took.
    pub took: Option<Duration>,
}

struct Judge<'a> {
    report: &'a ProviderProbeReport,
    spec: &'a ProviderModelSpec,
    why: String,
}

impl AnswerCheck<'_> {
    pub(crate) async fn run(&self, answer: &mut Answer) -> Findings {
        let began = Instant::now();
        let mut found = Findings {
            first_tests: self.tests(answer),
            ..Findings::default()
        };
        let mut tests_say = found
            .first_tests
            .as_ref()
            .filter(|_| answer.diff.is_some())
            .and_then(|tests| self.what_tests_say(tests));
        let mut judge_says = None;
        let mut next = self.next(answer, None);
        let mut correction = None;
        if next == Check::BackToTheWorker {
            correction = self.send_back(answer, &mut found).await;
            if correction == Some(false) {
                // It was not the work of the model, or nobody can tell.
                tests_say = None;
            }
            let tests = self.tests(answer);
            let is_red = tests.is_some_and(|tests| tests.failed().is_some());
            next = match correction {
                // All that is known is that the tests fail.
                None if is_red => Check::Nothing,
                // It was repaired before the worker had to stop, and nobody has told how.
                None => Check::Judge,
                Some(_) => self.next(answer, correction),
            };
        }
        match next {
            Check::Judge => {
                // Without a correction it is still the first answer.
                let is_first = found.rework.is_none() || correction == Some(false);
                let first_pass = self.ask_the_judge(answer, &mut found).await;
                // What the Judge says after a correction is not about the first answer.
                judge_says = first_pass.filter(|_| is_first);
            }
            Check::TestsDecide => found.course = Some(AnswerCourse::TestsDecided),
            Check::Nothing if correction == Some(true) && self.scope.tests_still_fail() => {
                found.course = Some(AnswerCourse::SentBack);
            }
            Check::Nothing | Check::BackToTheWorker => {}
        }
        // The score of a relay is about several models, so it says nothing certain about the last.
        if !self.worker.is_relay {
            found.lesson = mirk_core::outcome(tests_say, judge_says);
        }
        let has_worked = found.first_verdict.is_some() || found.rework.is_some();
        found.took = has_worked.then(|| began.elapsed());
        found
    }

    pub(crate) fn tests(&self, answer: &Answer) -> Option<TestReport> {
        self.scope.seen_tests(answer.diff.is_some())
    }

    fn next(&self, answer: &Answer, correction: Option<bool>) -> Check {
        let changed = self.changed_files(answer);
        let tests = self.tests(answer);
        self.scope.saver.next_check(&Checked {
            mode: self.mode,
            is_relay: self.worker.is_relay,
            is_by_morse: self.worker.report.provider_id == ProviderId::MorseApi,
            is_security: self.is_security(&changed),
            wants_judge: should_invoke_arbiter(self.mode, self.profile, answer.diff.is_some()),
            changed: &changed,
            tests: tests
                .as_ref()
                .map_or(TestStatus::Unverified, |tests| tests.status),
            is_proven: self.scope.is_proven(&changed),
            failed_before: tests.is_some_and(|tests| self.failed_before(&tests)),
            still_fails: self.scope.tests_still_fail(),
            correction,
        })
    }

    fn is_security(&self, changed: &[ChangedFile<'_>]) -> bool {
        let task = self.request.task.as_deref();
        let task = task.map(|task| classify_task(task, 0).category);
        is_about_security(self.profile.category, task, changed)
    }

    fn changed_files<'b>(&self, answer: &'b Answer) -> Vec<ChangedFile<'b>> {
        let Some(diff) = &answer.diff else {
            return Vec::new();
        };
        if diff.files.is_empty() {
            return vec![ChangedFile {
                path: &diff.file_path,
                added: diff.additions,
                removed: diff.deletions,
                is_deleted: true,
                ..ChangedFile::default()
            }];
        }
        let is_here = |path: &str| {
            let is_far = self.scope.state.computer.is_some();
            !is_far && self.scope.working_dir.join(path).is_file()
        };
        let files = diff.files.iter().map(|file| ChangedFile {
            path: &file.path,
            added: file.additions,
            removed: file.deletions,
            is_deleted: match &file.texts {
                Some(texts) => texts.after.is_none(),
                // A file with new lines is there, also on another computer.
                None => file.additions == 0 && !is_here(&file.path),
            },
            is_exact: !file.is_whole,
            diff: &file.text,
        });
        files.collect()
    }

    /// What was tested for the answers before this one, the newest first.
    fn earlier_tests(&self) -> impl Iterator<Item = &TestReport> {
        let answers = self.earlier.iter().rev();
        answers.filter_map(|m| m.arbiter.as_ref()?.tests.as_ref())
    }

    fn had_failed(&self, run: &TestRunSummary) -> bool {
        mirk_core::had_failed(run, self.earlier_tests())
    }

    /// Whether all that fails had failed in the same way before this answer.
    fn failed_before(&self, tests: &TestReport) -> bool {
        let mut failures = tests.failures().peekable();
        failures.peek().is_some() && failures.all(|run| self.had_failed(run))
    }

    /// What the worker is asked to correct: what fails since its last change, and not what failed
    /// like that before.
    fn to_be_corrected<'t>(&self, tests: &'t TestReport) -> Vec<&'t TestRunSummary> {
        let is_new = |run: &&TestRunSummary| !run.is_old && !self.had_failed(run);
        let new: Vec<_> = tests.failures().filter(is_new).collect();
        match new.is_empty() {
            true => tests.failures().collect(),
            false => new,
        }
    }

    /// Whether the tests speak for or against the model. `None`: a failure may be an old one.
    fn what_tests_say(&self, tests: &TestReport) -> Option<bool> {
        match tests.status {
            TestStatus::Passed => Some(true),
            TestStatus::Unverified => None,
            TestStatus::Failed => {
                let had_passed = |run: &TestRunSummary| {
                    let mut reports = self.earlier_tests();
                    reports.find_map(|report| report.last_result(run)) == Some(true)
                };
                // What failed before the last change may work by now.
                let mut failures = tests.failures().filter(|run| !run.is_old);
                failures.any(had_passed).then_some(false)
            }
        }
    }

    fn show(&self, who: (&str, &str), phase: &str, detail: String, label: &str, pct: u8) {
        let news = ServerWsEvent::AgentStageActivity {
            session_id: self.scope.thread.session_id.clone(),
            agent_source: who.0.to_string(),
            model_name: who.1.to_string(),
            phase: phase.to_string(),
            detail,
            subagent_label: Some(label.to_string()),
            progress_pct: pct,
        };
        let _ = self.scope.state.events_tx.send(news);
    }

    fn show_correction(&self, detail: String, label: &str) {
        let who = (
            self.worker.report.provider_id.as_str(),
            &*self.worker.spec.name,
        );
        self.show(who, "refining", detail, label, 91);
    }

    /// The model that wrote the answer gets one chance to correct what a failed test shows. Tells
    /// whether it corrected files; `None`: it could not answer.
    async fn send_back(&self, answer: &mut Answer, found: &mut Findings) -> Option<bool> {
        let tests = self.tests(answer)?;
        let failed = self.to_be_corrected(&tests);
        let detail = format!("A test failed. {} is correcting it.", self.worker.spec.name);
        self.show_correction(detail, "Correction");
        let code = |run: &TestRunSummary| {
            let code = run.exit_code.map(|code| format!(" (exit code {code})"));
            code.unwrap_or_default()
        };
        let what = match &failed[..] {
            [] => return None,
            [run] => format!(
                "`{}` failed at the end of your work{}. Correct the cause and run it again.",
                run.command,
                code(run)
            ),
            runs => {
                let line = |run: &&TestRunSummary| format!("- `{}`{}\n", run.command, code(run));
                let lines: String = runs.iter().map(line).collect();
                format!(
                    "These commands failed at the end of your work:\n{lines}\
                     Correct the causes and run each of them again. If only some of them can be \
                     corrected, say in your answer why the others still fail."
                )
            }
        };
        let task = format!(
            "{what} Do not weaken or remove a test. Then give your whole last answer again with \
             the corrections, in the user's language: it takes the place of the last one. Do not \
             mention this message.\n\
             If there is nothing to correct because it passes by now, failed before your work \
             already, has nothing to do with the request, or was meant to fail, change nothing. \
             Then answer {NOTHING_TO_CORRECT} on a line of its own, and below it only why, in one \
             or two sentences."
        );
        let prompt = match self.worker.session {
            Some(_) => format!("[MIRK SAW A FAILED TEST]\n{task}"),
            None => format!(
                "[MIRK SAW A FAILED TEST]\nThe request:\n{}\n\nYour last answer:\n{}\n\n{task}",
                self.prompt, answer.text
            ),
        };
        let Some((text, has_changed)) = self.correct(answer, &prompt, found).await else {
            found.rework = Some("failed");
            return None;
        };
        let reason = reason_in(&text);
        let is_corrected = has_changed && reason.is_none();
        // Other programs change files too, also the tests themselves.
        let has_result = has_changed || self.scope.tests_passed() || repeats(&text, &answer.text);
        if reason.is_none() && has_result {
            self.take_over(answer, text, found);
        } else {
            // Why nothing had to be corrected.
            self.put_below(answer, reason.unwrap_or(&text), found);
            found.rework = Some("dropped");
        }
        let (whole, is_apart) = (answer.text.clone(), found.is_corrected != found.in_session);
        let (id, task_id) = (&self.scope.thread.session_id, self.scope.task_id);
        let state = &self.scope.state;
        state.keep_draft(id, task_id, |draft| draft.was_corrected(whole, is_apart));
        Some(is_corrected)
    }

    /// Gives the text of the correction and tells whether files changed. `None`: the model could
    /// not answer.
    async fn correct(
        &self,
        answer: &mut Answer,
        prompt: &str,
        found: &mut Findings,
    ) -> Option<(String, bool)> {
        let scope = self.scope;
        let session = self.worker.session.map(|first| {
            let last = found.session.as_deref();
            last.unwrap_or(first).to_string()
        });
        if session.is_some() {
            // From here on the session may hold a text that the chat does not show.
            found.in_session = true;
            let id = &scope.thread.session_id;
            scope
                .state
                .keep_draft(id, scope.task_id, |draft| draft.is_reworked());
        }
        // Only read when the session is gone.
        let mut so_far = Vec::new();
        if session.is_some() {
            so_far = self.history.to_vec();
            so_far.push(("user".to_string(), self.prompt.clone()));
            so_far.push(("assistant".to_string(), answer.text.clone()));
        }
        let call = Call {
            purpose: Purpose::Rework,
            report: self.worker.report,
            spec: self.worker.spec,
            effort: self.worker.effort,
            history: &so_far,
            prompt,
            tasks: &[],
            auto_finish: false,
            place: match session.as_deref() {
                Some(session_id) => Place::Chat(Some(Resume {
                    session_id,
                    catch_up: &[],
                    news: None,
                })),
                None => Place::Aside,
            },
            progress: None,
        };
        let out = match scope.run(call).await {
            Ok(out) => out,
            Err(_) => {
                RealGitDiff::merge(&mut answer.diff, scope.take_left_behind());
                return None;
            }
        };
        if session.is_some() {
            found.session = out.provider_session_id.or(session);
        }
        let has_changed = out.git_diff.is_some();
        // Files that it changed are on disk, whichever text is kept.
        RealGitDiff::merge(&mut answer.diff, out.git_diff);
        if out.is_stopped {
            return None;
        }
        let mut text = out.content;
        mirk_bridge::take_finished_steps(&mut text);
        if text.trim().is_empty() {
            text.clone_from(&answer.text);
        }
        Some((text, has_changed))
    }

    /// The person gets the text of a correction. A short one does not take the place of a whole
    /// answer: some models only say what they did.
    fn take_over(&self, answer: &mut Answer, text: String, found: &mut Findings) {
        if text.len() * 2 >= answer.text.len() {
            answer.text = text;
            self.note_correction(found, true);
        } else {
            self.put_below(answer, &text, found);
            found.rework = Some("kept");
        }
    }

    fn put_below(&self, answer: &mut Answer, text: &str, found: &mut Findings) {
        let text = text.trim();
        if text == answer.text.trim() {
            found.in_session = found.is_corrected;
            return;
        }
        answer.text = format!("{}\n\n{text}", answer.text.trim_end());
        // The session has both, but a call aside has told it nothing.
        found.in_session = found.is_corrected != self.worker.session.is_none();
    }

    fn note_correction(&self, found: &mut Findings, is_kept: bool) {
        match self.worker.session {
            Some(_) => found.is_corrected = is_kept,
            // An earlier correction is still not in the session.
            None if is_kept => (found.is_corrected, found.in_session) = (true, false),
            None => {}
        }
        found.rework = Some(if is_kept { "kept" } else { "dropped" });
    }

    /// Tells whether the answer was good as it came, and its score.
    async fn ask_the_judge(
        &self,
        answer: &mut Answer,
        found: &mut Findings,
    ) -> Option<(bool, f64)> {
        let here = self.scope.state.here();
        let of_this_computer;
        let (reports, models, pool) = match self.judges {
            Some(pool) => pool,
            None => {
                of_this_computer = here.judges().await;
                let list = &of_this_computer.list;
                let pool = &of_this_computer.allowed;
                (&list.reports[..], &list.active_models[..], pool)
            }
        };
        let is_always = self.mode == ArbiterMode::Always;
        let candidate = here.router.lock().ok().and_then(|router| {
            let worker = &self.worker.spec.slug;
            router.select_arbiter(self.profile, worker, Some(pool), &HashSet::new(), is_always)
        })?;
        let spec = models
            .iter()
            .find(|model| model.slug == candidate.slug && router_runnable(model))?;
        let judge = Judge {
            report: reports
                .iter()
                .find(|report| report.provider_id == spec.provider_id && report.ready)?,
            spec,
            why: candidate.role_reason,
        };
        let detail = format!(
            "Judge {} reviewing {} output (target ≥ 95/100)...",
            spec.name, self.worker.names
        );
        let who = (judge.report.provider_id.as_str(), &*spec.name);
        self.show(who, "verifying", detail, "Mirk Judge (Read-Only)", 86);

        let review = match self.review(&judge, &answer.text, answer).await {
            Ok(review) => review,
            Err(err) => {
                let err = err.to_string();
                if let Some(until) = detect_limit_error(&err, Utc::now().timestamp()) {
                    here.mark_limit_hit(reports, judge.report, spec, until, &err);
                }
                found.first_verdict = Some("failed".to_string());
                found.course = Some(AnswerCourse::NoAnswer);
                let why = err.lines().next().unwrap_or_default();
                found.no_answer = Some(redact_sensitive_text(why).chars().take(200).collect());
                return None;
            }
        };
        found.first_verdict = Some(review.verdict.clone());
        let first_pass = review.score.map(|score| {
            let is_good = review.verdict != NEEDS_CHANGES && score >= JUDGE_ADVISORY_MIN_SCORE;
            (is_good, score)
        });
        let review = match self.is_to_be_corrected(&review, answer, found.rework.is_some()) {
            true => self.work_in(&judge, review, answer, found).await,
            false => review,
        };
        found.review = Some((review, judge.why));
        first_pass
    }

    async fn review(
        &self,
        judge: &Judge<'_>,
        text: &str,
        answer: &Answer,
    ) -> Result<ArbiterReviewOutput> {
        let creds = self.scope.state.discovery.creds();
        let tests = self.tests(answer);
        let review = execute_arbiter_review_turn_with_creds(
            judge.report,
            judge.spec,
            self.profile.category.label(),
            &self.request,
            self.worker.names,
            text,
            answer.diff.as_ref(),
            tests.as_ref(),
            self.is_security(&self.changed_files(answer)),
            &creds,
        );
        let review = self.scope.state.unless_closing(review).await?;
        let usage = review.usage.as_ref();
        self.scope.note_use(Purpose::Review, judge.spec, usage);
        Ok(review)
    }

    /// Whether what the Judge found is worth another round. `was_sent_back`: there was one already.
    fn is_to_be_corrected(
        &self,
        review: &ArbiterReviewOutput,
        answer: &Answer,
        was_sent_back: bool,
    ) -> bool {
        let is_new_failure = || {
            let tests = self.tests(answer).filter(|tests| tests.failed().is_some());
            tests.is_some_and(|tests| !self.failed_before(&tests))
        };
        let severities = review.findings.iter().map(|found| found.severity.as_str());
        let saver = self.scope.saver;
        let has_reason = saver.is_worth_a_rework(&review.verdict, severities);
        let needs_changes = review.verdict == NEEDS_CHANGES;
        review.score.is_none_or(|score| score < MIN_ARBITER_SCORE)
            && (needs_changes || !review.issues.is_empty())
            && match was_sent_back {
                true => needs_changes && has_reason,
                false => has_reason || is_new_failure(),
            }
    }

    /// The model works in what the Judge found. Gives what is known of the text that stays.
    async fn work_in(
        &self,
        judge: &Judge<'_>,
        mut first: ArbiterReviewOutput,
        answer: &mut Answer,
        found: &mut Findings,
    ) -> ArbiterReviewOutput {
        let score = first
            .score
            .map_or("no score".to_string(), |score| format!("{score:.0}/100"));
        let detail = format!(
            "Judge: {score} (gate 95) — {} refining Judge findings...",
            self.worker.spec.name
        );
        self.show_correction(detail, "95+ Self-Healing");
        let findings = match first.findings.is_empty() {
            true => format!("- {}", first.summary),
            false => list_of(&first.findings),
        };
        let or_not = format!(
            "If none of the findings is right, change nothing. Then answer {NOTHING_TO_CORRECT} on \
             a line of its own, and below it only why, in one or two sentences."
        );
        let prompt = match self.worker.session {
            // The session knows the request, the files and the answer already.
            Some(_) => format!(
                "[MIRK REVIEW OF YOUR LAST ANSWER]\n\
                 {score}. {}\nFindings:\n{findings}\n\n\
                 Fix what is right about these findings, in the files too if they are concerned, \
                 and leave the rest as it is. Then give your whole last answer again with the \
                 corrections, in the user's language: it takes the place of the last one. Do not \
                 mention the review.\n{or_not}",
                first.summary
            ),
            None => format!(
                "[MIRK 95+ QUALITY GATE REFINEMENT]\n\
                 Original User Request:\n{}\n\n\
                 Current Deliverable:\n{}\n\n\
                 Judge ({}) Review ({score} — target ≥ 95/100):\nSummary: {}\n\
                 Specific Findings to Fix:\n{findings}\n\n\
                 Produce the complete, corrected deliverable, addressing every finding above that \
                 is right, while preserving the user's language and seamless structure. Do NOT \
                 mention the Judge in your reply.\n{or_not}",
                self.prompt, answer.text, judge.spec.name, first.summary
            ),
        };
        let Some((text, has_changed)) = self.correct(answer, &prompt, found).await else {
            self.note_correction(found, false);
            found.rework = Some("failed");
            return first;
        };
        // The tests write files too, so a change alone does not mean that anything was corrected.
        let refusal = reason_in(&text).map(|why| format!("{}\n\n{why}", answer.text.trim_end()));
        let is_corrected = has_changed && refusal.is_none();
        let text = refusal.unwrap_or(text);
        if let Some(passed) = self
            .settled_by_tests(&first, answer)
            .filter(|_| is_corrected)
        {
            self.take_over(answer, text, found);
            found.first_score = first.score;
            let (course, verdict) = match passed {
                true => (AnswerCourse::SettledByTests, "advisory"),
                false => (AnswerCourse::SentBack, NEEDS_CHANGES),
            };
            found.course = Some(course);
            return ArbiterReviewOutput {
                verdict: verdict.to_string(),
                score: None,
                ..first
            };
        }
        if let Ok(second) = self.review(judge, &text, answer).await {
            let is_better = match (second.score, first.score) {
                (Some(new), Some(old)) => new > old,
                (new, _) => new.is_some(),
            };
            if is_better {
                answer.text = text;
                self.note_correction(found, true);
                found.first_score = first.score;
                return second;
            }
        }
        // The first text stays, and what was found in it still holds.
        self.note_correction(found, false);
        if has_changed {
            first
                .summary
                .push_str(" The file changes of the correction stay in the project.");
        }
        first
    }

    /// Whether the tests passed after the correction, when that is enough to know.
    fn settled_by_tests(&self, first: &ArbiterReviewOutput, answer: &Answer) -> Option<bool> {
        // Tests say nothing about a remark on safety.
        let mut criteria = first.criteria.iter();
        let is_safe = criteria
            .any(|one| one.name == "safety" && one.score >= JUDGE_ADVISORY_MIN_SCORE)
            && !self.is_security(&self.changed_files(answer));
        let may_decide = self.mode == ArbiterMode::Auto
            && !self.worker.is_relay
            && self.scope.saver != TokenSaver::Off;
        let tests = self.tests(answer).filter(|_| is_safe && may_decide)?;
        match tests.status {
            TestStatus::Passed => Some(true),
            TestStatus::Failed => {
                let is_new = self.scope.tests_still_fail() && !self.failed_before(&tests);
                is_new.then_some(false)
            }
            TestStatus::Unverified => None,
        }
    }
}

/// Why the worker had nothing to correct, when it says so.
fn reason_in(text: &str) -> Option<&str> {
    let (before, after) = text.split_once(NOTHING_TO_CORRECT)?;
    // Some models put it into bold or code.
    let after = after.trim_start_matches(['`', '*']).trim();
    let before = before.trim_end_matches(['`', '*']).trim();
    Some(if after.is_empty() { before } else { after })
}

/// Whether most words of the old answer are in `text`: then it is the whole answer again.
fn repeats(text: &str, old: &str) -> bool {
    let words: HashSet<&str> = text.split_whitespace().collect();
    let old: Vec<&str> = old.split_whitespace().collect();
    old.iter().filter(|word| words.contains(*word)).count() * 2 >= old.len()
}

fn list_of(findings: &[JudgeFinding]) -> String {
    let lines = findings.iter().map(|found| {
        let fix = found.fix.as_ref();
        let fix = fix.map(|fix| format!(" (suggested fix: {fix})"));
        let fix = fix.unwrap_or_default();
        format!("- [{}] {}{fix}", found.severity, found.text)
    });
    lines.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_what_stands_below_the_mark() {
        for (text, reason) in [
            ("[nothing-to-correct]\nNo database.", Some("No database.")),
            (
                "I looked.\n\n**[nothing-to-correct]**\n`npm test` has no `db`",
                Some("`npm test` has no `db`"),
            ),
            ("No database.\n`[nothing-to-correct]`", Some("No database.")),
            ("Now it works.", None),
        ] {
            assert_eq!(reason_in(text), reason);
        }
    }

    #[test]
    fn a_whole_answer_that_comes_again_is_known_by_its_words() {
        let old = "The sum was wrong because of the discount. I corrected cart.js.";
        let again = "The sum was wrong because of the discount and the tax. I corrected cart.js.";
        assert!(repeats(again, old));
        assert!(!repeats("The database is not there.", "Done."));
        assert!(!repeats(
            "I installed the missing package and ran it again.",
            old
        ));
    }
}
