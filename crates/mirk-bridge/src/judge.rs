//! The Judge: a second model that reads an answer, the changes and the tests, and gives its verdict.

use crate::agents::{self, child::use_own_sign_in};
use crate::model_discovery::{credentials_from_env, ollama_base_from_host, ProviderCredentials};
use crate::morse_agent::MorseUsage;
use crate::providers::{
    ask_ollama, checked_cli_reply, clip_middle, configured_ollama_context, ensure_safe_model_id,
    is_unknown_cli_flag_error, ollama_client, ollama_context_size, parse_claude_cli_output,
    run_cli_with_timeout, ClaudeOutputError, ProviderId, ProviderModelSpec, ProviderProbeReport,
    RealGitDiff,
};
use crate::sdk_bin::{check_launch_args, cli_command, locate_sdk_binary, Platform};
use crate::session_importer::redact_sensitive_text;
use anyhow::{Context, Result};
use mirk_core::EffortLevel;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;
use std::time::Duration;

/// Hard timeout for the secondary read-only Arbiter (`Hakem`) pass so a slow or rate-limited
/// judge never stalls a completed worker reply. All tries of one review share it.
const ARBITER_REVIEW_TIMEOUT: Duration = Duration::from_secs(120);

/// Below this the Judge's rubric says "needs_changes" (see [`build_arbiter_review_prompt`]).
pub const JUDGE_ADVISORY_MIN_SCORE: f64 = 80.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbiterReviewOutput {
    pub judge_model_slug: String,
    pub judge_model_name: String,
    /// `"approved"` | `"advisory"` | `"needs_changes"`
    pub verdict: String,
    /// `None` when the Judge gave no usable score. Never filled with a guess: the score is shown
    /// to the user and teaches the router.
    #[serde(default)]
    pub score: Option<f64>,
    pub summary: String,
    pub issues: Vec<String>,
    /// Rubric scores ([`mirk_core::JUDGE_CRITERIA`]) when the Judge returned them.
    #[serde(default)]
    pub criteria: Vec<mirk_core::JudgeCriterion>,
    /// `issues` with severity and a suggested fix; same order as `issues`.
    #[serde(default)]
    pub findings: Vec<mirk_core::JudgeFinding>,
    /// The tokens of the review, when the tool reports them.
    #[serde(default)]
    pub usage: Option<MorseUsage>,
}

/// Maps the many words judges use for seriousness onto `high` / `medium` / `low`.
fn normalize_severity(raw: Option<&str>, verdict: &str) -> String {
    let s = raw.unwrap_or("").trim().to_ascii_lowercase();
    match s.as_str() {
        "high" | "critical" | "blocker" | "severe" | "major" | "error" => "high",
        "medium" | "moderate" | "warning" | "warn" => "medium",
        "low" | "minor" | "nit" | "info" | "trivial" | "suggestion" => "low",
        _ if verdict == "approved" => "low",
        _ => "medium",
    }
    .to_string()
}

/// Reads the Judge's `issues`, which may be plain strings or `{severity, text, fix}` objects.
fn parse_judge_findings(val: &Value, verdict: &str) -> Vec<mirk_core::JudgeFinding> {
    let clip =
        |s: &str, n: usize| -> String { redact_sensitive_text(s.trim()).chars().take(n).collect() };
    val.get("issues")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        let text = s.trim();
                        return (!text.is_empty()).then(|| mirk_core::JudgeFinding {
                            severity: normalize_severity(None, verdict),
                            text: clip(text, 220),
                            fix: None,
                        });
                    }
                    let text = ["text", "issue", "finding", "description"]
                        .iter()
                        .find_map(|k| item.get(*k).and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let fix = ["fix", "suggestion", "recommendation"]
                        .iter()
                        .find_map(|k| item.get(*k).and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| clip(s, 200));
                    Some(mirk_core::JudgeFinding {
                        severity: normalize_severity(
                            item.get("severity").and_then(Value::as_str),
                            verdict,
                        ),
                        text: clip(text, 220),
                        fix,
                    })
                })
                .take(6)
                .collect()
        })
        .unwrap_or_default()
}

/// Reads `criteria` as `{name: score}` (or a list of `{name, score}`) in rubric order.
fn parse_judge_criteria(val: &Value) -> Vec<mirk_core::JudgeCriterion> {
    let Some(raw) = val.get("criteria") else {
        return Vec::new();
    };
    let lookup = |name: &str| -> Option<f64> {
        let v = match raw {
            Value::Object(map) => map.get(name).cloned(),
            Value::Array(items) => items
                .iter()
                .find(|i| i.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|i| i.get("score").cloned()),
            _ => None,
        }?;
        v.as_f64()
            .filter(|s| s.is_finite())
            .map(|s| s.clamp(0.0, 100.0))
    };
    mirk_core::JUDGE_CRITERIA
        .iter()
        .filter_map(|name| {
            lookup(name).map(|score| mirk_core::JudgeCriterion {
                name: (*name).to_string(),
                score,
            })
        })
        .collect()
}

/// What the answer is measured by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JudgedRequest {
    /// The message that began the work, when the last one only goes on with it.
    pub task: Option<String>,
    /// What the person said about the work between those two, the oldest first.
    pub later: Vec<String>,
    /// The answer that the last message goes on from.
    pub before: Option<String>,
    pub message: String,
    /// Live data that the model got with the message; empty when there was none.
    pub lookups: String,
}

/// Most that the Judge reads of a message, and of the answer before it.
const MESSAGE_CHARS: usize = 4_000;
const CORRECTION_CHARS: usize = 1_000;
const CORRECTIONS_CHARS: usize = 4_000;
const REPLY_CHARS: usize = 6_000;

/// The newest corrections that fit, in the order in which they were said.
fn later_corrections(later: &[String]) -> String {
    let mut room = CORRECTIONS_CHARS;
    let mut lines = Vec::new();
    for said in later.iter().rev() {
        let size = said.chars().count().min(CORRECTION_CHARS);
        if size > room {
            break;
        }
        room -= size;
        lines.push(format!("- {}", clip_middle(said, CORRECTION_CHARS)));
    }
    let left_out = later.len() - lines.len();
    if left_out > 0 {
        lines.push(format!("[… {left_out} earlier corrections left out …]"));
    }
    lines.reverse();
    lines.join("\n")
}

fn build_arbiter_review_prompt(
    category_label: &str,
    request: &JudgedRequest,
    worker_model_name: &str,
    worker_reply: &str,
    git_diff: Option<&RealGitDiff>,
    tests: Option<&mirk_core::TestReport>,
) -> String {
    let mut prompt = String::from(
        "You are Mirk's read-only Arbiter (Judge). Do NOT run commands, and do not look for or edit any files: \
all you need is below. \
Mirk enforces a strict >= 95/100 quality gate. Review the solution (including seamless cross-agent interface \
and naming continuity when multiple specialists collaborated) strictly for correctness, security vulnerabilities, \
algorithmic edge cases, and completeness against the user's request.\n\
Scoring rubric: >= 95 = \"approved\" (production-ready, zero security/logic flaws); 80..94 = \"advisory\" \
(minor non-blocking caveats); < 80 = \"needs_changes\" (concrete bug, security flaw, broken cross-step interface, or missing requirement).\n\
Score each criterion 0..100: correctness (facts, logic and code are right), completeness (every part of the request is done), \
safety (no security flaw, data loss or leaked secret), clarity (the reply is easy to follow and act on). The overall score is your \
judgement, never higher than the lowest criterion by more than 10.\n\
Judge completeness against the last message in the light of the task, when one is given. Earlier parts may be done already.\n\
The diff, when present, lists all files this turn changed. Whatever Mirk left out, there or in a text, is marked; \
do not report the gap itself as a problem. \
[Test Runs] is what Mirk itself saw of the tests. It outweighs anything the worker claims: a failed test, or a claim of passed \
tests that Mirk did not see, belongs into the issues. If the request needed no code (a question, a short reply), \
judge the answer itself and do not mark it down for having no code. Never invent problems: cite only what you can see.\n\
Reply ONLY with a single compact JSON object (no markdown fences, no extra prose). If you have a tool for the structured \
answer, give the object to that tool:\n\
{\"verdict\":\"approved\"|\"advisory\"|\"needs_changes\",\"score\":0..100,\
\"criteria\":{\"correctness\":0..100,\"completeness\":0..100,\"safety\":0..100,\"clarity\":0..100},\
\"summary\":\"one concise sentence\",\
\"issues\":[{\"severity\":\"high\"|\"medium\"|\"low\",\"text\":\"what is wrong and where\",\"fix\":\"one-line fix\"}]}\n\
Use an empty issues array when there is nothing to fix. Write summary, issues and fixes in the user's language.\n\n",
    );
    prompt.push_str(&format!("[Task Category]: {category_label}\n"));
    prompt.push_str(&format!("[Worker Model(s)]: {worker_model_name}\n\n"));
    let task = request.task.as_deref().unwrap_or_default();
    let before = request.before.as_deref().unwrap_or_default();
    for (title, text) in [
        ("Task", clip_middle(task, MESSAGE_CHARS)),
        ("Later corrections", later_corrections(&request.later)),
        (
            "The answer before this message",
            clip_middle(before, MESSAGE_CHARS),
        ),
        ("Last message", clip_middle(&request.message, MESSAGE_CHARS)),
        ("Lookups", clip_middle(&request.lookups, REPLY_CHARS)),
        ("Worker Reply", clip_middle(worker_reply, REPLY_CHARS)),
    ] {
        if !text.is_empty() {
            prompt.push_str(&format!("[{title}]:\n{text}\n\n"));
        }
    }
    if let Some(diff) = git_diff {
        prompt.push_str(&format!(
            "[Modified File Diff — {} (+{} / -{})]:\n",
            diff.file_path, diff.additions, diff.deletions
        ));
        prompt.push_str(&diff.for_judge());
    }
    if let Some(tests) = tests {
        prompt.push_str(&format!("\n[Test Runs]:\n{}\n", tests.for_judge()));
    }
    prompt
}

/// The form of the verdict, for the tools that can hold a model to one. Codex wants every field to
/// be required and no other ones.
const VERDICT_SCHEMA: &str = concat!(
    r#"{"type":"object","properties":{"#,
    r#""verdict":{"type":"string","enum":["approved","advisory","needs_changes"]},"#,
    r#""score":{"type":"number"},"#,
    r#""criteria":{"type":"object","properties":{"correctness":{"type":"number"},"#,
    r#""completeness":{"type":"number"},"safety":{"type":"number"},"clarity":{"type":"number"}},"#,
    r#""required":["correctness","completeness","safety","clarity"],"additionalProperties":false},"#,
    r#""summary":{"type":"string"},"#,
    r#""issues":{"type":"array","items":{"type":"object","properties":{"#,
    r#""severity":{"type":"string","enum":["high","medium","low"]},"#,
    r#""text":{"type":"string"},"fix":{"type":"string"}},"#,
    r#""required":["severity","text","fix"],"additionalProperties":false}}},"#,
    r#""required":["verdict","score","criteria","summary","issues"],"additionalProperties":false}"#,
);

/// The schema as a file, which is how Codex takes it. All reviews of this process share one, so
/// none can read it half-written.
fn schema_file() -> Option<&'static str> {
    static FILE: OnceLock<Option<String>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        // Others can write to the folder too, so the name must not be known before.
        let (process, id) = (std::process::id(), uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(format!("mirk-verdict-{process}-{id}.json"));
        std::fs::write(&path, VERDICT_SCHEMA).ok()?;
        path.to_str().map(str::to_string)
    });
    let file = file.as_deref()?;
    // Something may have tidied up the folder since.
    let is_there = Path::new(file).exists() || std::fs::write(file, VERDICT_SCHEMA).is_ok();
    is_there.then_some(file)
}

/// Whether `bin` can be given this argument: a `.cmd` launcher takes no quotes, for example.
fn takes(bin: &Path, arg: &str) -> bool {
    check_launch_args(bin, &[arg], Platform::current()).is_ok()
}

fn extract_first_json_object(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    let start = bytes.iter().position(|&b| b == b'{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return raw.get(start..=start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// Reads the overall score: a number, or text such as `"97"` or `"97/100"`.
fn parse_judge_score(raw: Option<&Value>) -> Option<f64> {
    let raw = raw?;
    let score = raw.as_f64().or_else(|| {
        let text = raw.as_str()?;
        let number = text.trim().split(['/', '%']).next()?;
        number.trim().parse::<f64>().ok()
    })?;
    score.is_finite().then(|| score.clamp(0.0, 100.0))
}

/// Overall score from the Judge's own rubric scores when it left the total out: their mean,
/// capped by the prompt's rule that the total is at most 10 above the lowest criterion.
fn criteria_score(criteria: &[mirk_core::JudgeCriterion]) -> Option<f64> {
    if criteria.is_empty() {
        return None;
    }
    let mean = criteria.iter().map(|c| c.score).sum::<f64>() / criteria.len() as f64;
    let lowest = criteria
        .iter()
        .map(|c| c.score)
        .fold(f64::INFINITY, f64::min);
    Some(mean.min(lowest + 10.0).clamp(0.0, 100.0))
}

/// The stricter of the stated verdict and the one the rubric gives for `score`, so a reply
/// "approved" with 60/100 is not shown as approved.
fn settle_verdict(stated: Option<&'static str>, score: Option<f64>) -> &'static str {
    let from_score = score.map(|s| {
        if s >= mirk_core::arbiter::MIN_ARBITER_SCORE {
            "approved"
        } else if s >= JUDGE_ADVISORY_MIN_SCORE {
            "advisory"
        } else {
            "needs_changes"
        }
    });
    [stated, from_score]
        .into_iter()
        .flatten()
        .max_by_key(|v| match *v {
            "needs_changes" => 2,
            "advisory" => 1,
            _ => 0,
        })
        .unwrap_or("advisory")
}

/// Parses a structured JSON verdict from the Judge model (falling back cleanly if the model
/// emitted markdown fences or plain prose) and redacts any secret literals.
pub fn parse_arbiter_verdict(raw: &str, model: &ProviderModelSpec) -> ArbiterReviewOutput {
    if let Some(json_slice) = extract_first_json_object(raw) {
        if let Ok(val) = serde_json::from_str::<Value>(json_slice) {
            let raw_verdict = val
                .get("verdict")
                .and_then(Value::as_str)
                .map(|v| v.trim().to_ascii_lowercase().replace([' ', '-'], "_"));
            let stated = raw_verdict.as_deref().map(|v| match v {
                "approved" | "approve" | "pass" | "passed" | "ok" | "clean" => "approved",
                "needs_changes" | "fail" | "failed" | "rejected" | "critical" => "needs_changes",
                _ => "advisory",
            });
            let criteria = parse_judge_criteria(&val);
            let score = parse_judge_score(val.get("score")).or_else(|| criteria_score(&criteria));
            let verdict = settle_verdict(stated, score).to_string();
            let summary_raw = val
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(match verdict.as_str() {
                    "approved" => "The Judge approved the reply without a comment.",
                    "needs_changes" => "Judge flagged issues that should be reviewed before relying on this output.",
                    _ => "The Judge gave no comment.",
                });
            let summary: String = redact_sensitive_text(summary_raw)
                .chars()
                .take(280)
                .collect();
            let findings = parse_judge_findings(&val, &verdict);
            let issues: Vec<String> = findings.iter().map(|f| f.text.clone()).collect();

            return ArbiterReviewOutput {
                judge_model_slug: model.slug.clone(),
                judge_model_name: model.name.clone(),
                verdict,
                score,
                summary,
                issues,
                criteria,
                findings,
                usage: None,
            };
        }
    }

    // Prose instead of the requested JSON: show what the Judge said, but never as an approval.
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or("The Judge returned no usable answer.");
    ArbiterReviewOutput {
        judge_model_slug: model.slug.clone(),
        judge_model_name: model.name.clone(),
        verdict: "advisory".to_string(),
        score: None,
        summary: redact_sensitive_text(first_line)
            .chars()
            .take(280)
            .collect(),
        issues: Vec::new(),
        criteria: Vec::new(),
        findings: Vec::new(),
        usage: None,
    }
}

/// The text of a review and its tokens, when the tool reports them.
type Review = (String, Option<MorseUsage>);

/// The effort to ask for. Without one the level counts that the person set for their own work.
fn review_effort(model: &ProviderModelSpec, is_security: bool) -> Option<&'static str> {
    let (level, name) = match is_security {
        true => (EffortLevel::High, "high"),
        false => (EffortLevel::Medium, "medium"),
    };
    let level = model.chat_effort(None, Some(level)).ok().flatten();
    level.map(|_| name)
}

/// The last result record of what `claude -p --output-format json` prints.
fn claude_result(stdout: &str) -> Value {
    match serde_json::from_str(stdout.trim()).unwrap_or_default() {
        Value::Array(records) => {
            let last = records.into_iter().rev().find(|r| r["type"] == "result");
            last.unwrap_or_default()
        }
        record => record,
    }
}

/// The verdict that Claude Code has checked against [`VERDICT_SCHEMA`].
fn structured_verdict(stdout: &str) -> Option<String> {
    let result = claude_result(stdout);
    let went_well = result["is_error"] != true
        && result["subtype"]
            .as_str()
            .is_none_or(|end| end == "success");
    let verdict = &result["structured_output"];
    (went_well && verdict.is_object()).then(|| verdict.to_string())
}

/// The Judge reply from Claude's JSON output, or the reason there is none.
fn checked_claude_review(success: bool, stdout: &str, stderr: &str) -> Result<String> {
    // `result` is empty then.
    if let Some(verdict) = structured_verdict(stdout).filter(|_| success) {
        return Ok(verdict);
    }
    match parse_claude_cli_output(stdout) {
        Ok((text, _)) => checked_cli_reply("Claude Arbiter", success, text, stderr),
        Err(ClaudeOutputError::MissingSession(detail) | ClaudeOutputError::Failed(detail)) => {
            checked_cli_reply("Claude Arbiter", false, detail, stderr)
        }
    }
}

/// Whether Claude gave no verdict only because of the form it had to have. A limit or a missing
/// sign-in would stop the next try too.
fn failed_over_the_form(success: bool, stdout: &str, stderr: &str) -> bool {
    let result = claude_result(stdout);
    result["subtype"] == "error_max_structured_output_retries"
        || stderr.contains("json-schema")
        || (success && result["is_error"] != true)
}

/// The Judge gets all it needs in the message. Without the tools, the servers and the skills of the
/// person it starts with about a tenth of the tokens.
const NOTHING_BUT_THE_MESSAGE: [&str; 3] = [
    "--tools=",
    "--strict-mcp-config",
    "--disable-slash-commands",
];

async fn run_claude_review(
    bin: &Path,
    model_id: &str,
    effort: Option<&str>,
    dir: &Path,
    prompt: &str,
) -> Result<Review> {
    ensure_safe_model_id(model_id)?;
    let mut args = vec!["-p", "--model", model_id, "--output-format", "json"];
    let known_to_all = args.len();
    args.extend(NOTHING_BUT_THE_MESSAGE);
    let known_to_most = args.len();
    if let Some(level) = effort {
        args.extend(["--effort", level]);
    }
    let without_form = args.len();
    if takes(bin, VERDICT_SCHEMA) {
        args.extend(["--json-schema", VERDICT_SCHEMA]);
    }
    loop {
        let mut cmd = cli_command(bin, &args)?;
        use_own_sign_in(&mut cmd);
        cmd.current_dir(dir)
            .env("CLAUDE_CODE_SKIP_PROMPT_HISTORY", "1")
            // Claude Code would try up to five times to get the form right.
            .env("MAX_STRUCTURED_OUTPUT_RETRIES", "2");
        let name = "the Claude Arbiter";
        let out = run_cli_with_timeout(cmd, Some(prompt), ARBITER_REVIEW_TIMEOUT, name).await?;
        let success = out.status.success();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let is_old = !success && is_unknown_cli_flag_error(&stderr, "");
        if is_old && args.len() > known_to_all {
            let has_newest = args.len() > known_to_most;
            args.truncate(if has_newest {
                known_to_most
            } else {
                known_to_all
            });
            continue;
        }
        let review = checked_claude_review(success, &stdout, &stderr);
        let is_verdict = matches!(&review, Ok(text) if extract_first_json_object(text).is_some());
        if args.len() > without_form
            && !is_verdict
            && failed_over_the_form(success, &stdout, &stderr)
        {
            args.truncate(without_form);
            continue;
        }
        return Ok((review?, agents::usage_of_claude_print(&stdout)));
    }
}

/// What `codex exec --json` wrote.
#[derive(Debug, Default)]
struct CodexLines {
    reply: String,
    usage: Option<MorseUsage>,
    failure: Option<String>,
}

fn read_codex_lines(stdout: &str) -> CodexLines {
    let mut said = CodexLines::default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let lines = stdout.lines();
    for line in lines.filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        match line["type"].as_str().unwrap_or_default() {
            // Only the last message is the answer.
            "item.completed" if line["item"]["type"] == "agent_message" => {
                said.reply = text(&line["item"]["text"]);
            }
            "turn.completed" => {
                let count = |name: &str| line["usage"][name].as_u64().unwrap_or(0);
                said.usage = Some(MorseUsage {
                    requests: 1,
                    prompt_tokens: count("input_tokens"),
                    cached_tokens: count("cached_input_tokens"),
                    completion_tokens: count("output_tokens"),
                    ..MorseUsage::default()
                });
                // An error before it was only a notice, such as one about a lost connection.
                said.failure = None;
            }
            "turn.failed" => said.failure = Some(text(&line["error"]["message"])),
            "error" => said.failure = Some(text(&line["message"])),
            _ => {}
        }
    }
    said
}

/// The arguments of one review by Codex, which gets the message on stdin. The person's own settings
/// stay in force: they may name the company that their work goes to.
fn codex_review_args(model_id: &str, effort: Option<&str>, schema: Option<&str>) -> Vec<String> {
    let mut args = vec!["exec", "--skip-git-repo-check", "--ephemeral"];
    args.extend(["--sandbox", "read-only", "--json"]);
    if let Some(file) = schema {
        args.extend(["--output-schema", file]);
    }
    args.extend(["-m", model_id]);
    // Single quotes are TOML too, and `codex.cmd` cannot be given a `"`.
    let effort = effort.map(|level| format!("model_reasoning_effort='{level}'"));
    if let Some(setting) = &effort {
        args.extend(["-c", setting]);
    }
    args.push("-");
    args.into_iter().map(str::to_string).collect()
}

async fn start_codex(bin: &Path, args: &[&str], dir: &Path, prompt: &str) -> Result<Output> {
    let mut cmd = cli_command(bin, args)?;
    use_own_sign_in(&mut cmd);
    cmd.current_dir(dir);
    let name = "the Codex Arbiter";
    run_cli_with_timeout(cmd, Some(prompt), ARBITER_REVIEW_TIMEOUT, name).await
}

async fn run_codex_review(
    bin: &Path,
    model_id: &str,
    effort: Option<&str>,
    dir: &Path,
    prompt: &str,
) -> Result<Review> {
    const NAME: &str = "Codex Arbiter";
    ensure_safe_model_id(model_id)?;
    let schema = schema_file().filter(|file| takes(bin, file));
    let args = codex_review_args(model_id, effort, schema);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = start_codex(bin, &args, dir, prompt).await?;
    let said = read_codex_lines(&String::from_utf8_lossy(&out.stdout));
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let Some(why) = said
        .failure
        .or_else(|| (!out.status.success()).then_some(stderr))
    else {
        return Ok((checked_cli_reply(NAME, true, said.reply, "")?, said.usage));
    };
    // A company other than OpenAI may not know the form at all.
    let is_about_the_form = ["schema", "response_format", "text.format"]
        .iter()
        .any(|word| why.contains(word));
    if !is_about_the_form && !is_unknown_cli_flag_error(&why, "") {
        return Ok((checked_cli_reply(NAME, false, why, "")?, None));
    }
    let args = [
        &["exec", "--skip-git-repo-check"][..],
        &["--sandbox", "read-only", "-m", model_id, "-"],
    ]
    .concat();
    let out = start_codex(bin, &args, dir, prompt).await?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let reply = checked_cli_reply(NAME, out.status.success(), stdout, &stderr)?;
    Ok((reply, None))
}

async fn run_gemini_review(bin: &Path, model_id: &str, dir: &Path, prompt: &str) -> Result<String> {
    ensure_safe_model_id(model_id)?;
    let mut cmd = cli_command(bin, &["--prompt= ", "-m", model_id])?;
    cmd.current_dir(dir)
        .env("GEMINI_CLI_TRUST_WORKSPACE", "true");
    let name = "the Gemini Arbiter";
    let out = run_cli_with_timeout(cmd, Some(prompt), ARBITER_REVIEW_TIMEOUT, name).await?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    checked_cli_reply("Gemini Arbiter", out.status.success(), stdout, &stderr)
}

/// The program that was found for the provider, or else the installed one.
fn program_of(report: &ProviderProbeReport, name: &str, variable: &str) -> Result<PathBuf> {
    let extra: Vec<PathBuf> = std::env::var(variable)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let found = report.binary_path.as_ref().map(PathBuf::from);
    found
        .or_else(|| locate_sdk_binary(&[name], &extra))
        .with_context(|| format!("The program `{name}` was not found for the review"))
}

async fn ask_judge(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    dir: &Path,
    prompt: &str,
    is_security: bool,
    creds: &ProviderCredentials,
) -> Result<Review> {
    let model_id = model.api_model_id.as_str();
    let effort = review_effort(model, is_security);
    match report.provider_id {
        ProviderId::OllamaLocal => {
            let base = ollama_base_from_host(std::env::var("OLLAMA_HOST").ok().as_deref());
            let client = ollama_client(&base, ARBITER_REVIEW_TIMEOUT)?;
            let mut payload = serde_json::json!({
                "model": model_id,
                "messages": [{ "role": "user", "content": prompt }],
                "stream": false,
            });
            // Else Ollama would drop the beginning, which says how to judge.
            let chars = prompt.chars().count();
            let configured = configured_ollama_context(&client, &base, model_id).await;
            let size = ollama_context_size(chars, model.context_window_tokens, configured);
            if let Some(size) = size {
                payload["options"] = serde_json::json!({ "num_ctx": size });
            }
            let val = ask_ollama(client.post(format!("{base}/api/chat")).json(&payload)).await?;
            let text = val["message"]["content"].as_str().unwrap_or_default();
            Ok((text.trim().to_string(), None))
        }
        ProviderId::ClaudeCode => {
            let bin = program_of(report, "claude", "MIRK_CLAUDE_BIN")?;
            run_claude_review(&bin, model_id, effort, dir, prompt).await
        }
        ProviderId::OpenAiCodex => {
            let bin = program_of(report, "codex", "MIRK_CODEX_BIN")?;
            run_codex_review(&bin, model_id, effort, dir, prompt).await
        }
        ProviderId::GoogleGemini => {
            let bin = program_of(report, "gemini", "MIRK_GEMINI_BIN")?;
            let text = run_gemini_review(&bin, model_id, dir, prompt).await?;
            Ok((text, None))
        }
        ProviderId::MorseApi => {
            let api_key = creds
                .morse_api_key
                .as_deref()
                .context("Morse API key not configured for Arbiter review")?;
            let base =
                crate::morse_agent::normalize_morse_base_url(creds.morse_base_url.as_deref());
            let limit = ARBITER_REVIEW_TIMEOUT;
            let (text, used) = crate::morse_agent::execute_morse_arbiter_turn(
                &base, api_key, model_id, prompt, limit,
            )
            .await?;
            Ok((text, Some(used)))
        }
        ProviderId::Antigravity => anyhow::bail!("Antigravity does not review answers"),
    }
}

/// Dropping the review ends its program too.
async fn within<T>(limit: Duration, review: impl Future<Output = Result<T>>) -> Result<T> {
    let ended = tokio::time::timeout(limit, review).await;
    ended.unwrap_or_else(|_| {
        let seconds = limit.as_secs();
        Err(anyhow::anyhow!(
            "The Judge timed out after {seconds} seconds and was stopped"
        ))
    })
}

/// Runs the secondary read-only Judge (`Hakem`, e.g. Claude Fable) inside an isolated empty
/// sandbox directory so the Judge can NEVER modify repository files or pollute project sessions.
/// `is_security`: the work is about security, so the Judge thinks longer.
#[allow(clippy::too_many_arguments)]
pub async fn execute_arbiter_review_turn(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    category_label: &str,
    request: &JudgedRequest,
    worker_model_name: &str,
    worker_reply: &str,
    git_diff: Option<&RealGitDiff>,
    tests: Option<&mirk_core::TestReport>,
    is_security: bool,
) -> Result<ArbiterReviewOutput> {
    let creds = credentials_from_env();
    execute_arbiter_review_turn_with_creds(
        report,
        model,
        category_label,
        request,
        worker_model_name,
        worker_reply,
        git_diff,
        tests,
        is_security,
        &creds,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_arbiter_review_turn_with_creds(
    report: &ProviderProbeReport,
    model: &ProviderModelSpec,
    category_label: &str,
    request: &JudgedRequest,
    worker_model_name: &str,
    worker_reply: &str,
    git_diff: Option<&RealGitDiff>,
    tests: Option<&mirk_core::TestReport>,
    is_security: bool,
    creds: &ProviderCredentials,
) -> Result<ArbiterReviewOutput> {
    let sandbox_dir = std::env::temp_dir().join("mirk-arbiter-sandbox");
    std::fs::create_dir_all(&sandbox_dir)
        .context("Could not prepare isolated Arbiter sandbox directory")?;
    let prompt = build_arbiter_review_prompt(
        category_label,
        request,
        worker_model_name,
        worker_reply,
        git_diff,
        tests,
    );
    let review = ask_judge(report, model, &sandbox_dir, &prompt, is_security, creds);
    let (raw_reply, usage) = within(ARBITER_REVIEW_TIMEOUT, review).await?;
    if raw_reply.trim().is_empty() {
        anyhow::bail!("Arbiter returned an empty review");
    }
    Ok(ArbiterReviewOutput {
        usage,
        ..parse_arbiter_verdict(&raw_reply, model)
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agents::fake_agent::FakeAgent;
    use crate::model_discovery::{ModelSource, RunnableVia};
    use serde_json::json;
    use std::time::Instant;

    pub(crate) fn judge_spec() -> ProviderModelSpec {
        ProviderModelSpec {
            slug: "claude-fable-5-2".into(),
            api_model_id: "claude-fable-5-2".into(),
            name: "Claude Fable 5.2".into(),
            provider_id: ProviderId::ClaudeCode,
            company: "Anthropic".into(),
            overall_score: Some(89.5),
            coding_score: Some(86.2),
            reasoning_score: Some(92.4),
            context_window_tokens: 1_000_000,
            supports_effort: true,
            source: ModelSource::Live,
            runnable_via: RunnableVia::Cli,
            benchlm_match: Some("claude-fable-5-2".into()),
            deprecated: false,
            snapshot: false,
            stale: false,
            effort_levels: Vec::new(),
            description: None,
            more_models: false,
            restricted: false,
            restriction_reason: None,
            supplemental: false,
        }
    }

    #[test]
    fn parse_arbiter_verdict_handles_json_markdown_fences_redaction_and_prose_fallback() {
        let model = judge_spec();

        // 1. Clean JSON
        let clean = parse_arbiter_verdict(
            r#"{"verdict":"approved","score":98.5,"summary":"Parameterized query eliminates SQL injection.","issues":[]}"#,
            &model,
        );
        assert_eq!(clean.judge_model_slug, "claude-fable-5-2");
        assert_eq!(clean.verdict, "approved");
        assert_eq!(clean.score, Some(98.5));
        assert!(clean.issues.is_empty());

        // 2. Markdown-fenced JSON with secret leak + out-of-range score clamping
        let fenced = parse_arbiter_verdict(
            "Review output:\n```json\n{\"verdict\":\"fail\",\"score\":150,\"summary\":\"Leaked sk-abcdefghijklmnopqrstuvwxyz012345 in config\",\"issues\":[\"Rotate sk-abcdefghijklmnopqrstuvwxyz012345\",\"Bind SQL params\"]}\n```",
            &model,
        );
        assert_eq!(fenced.verdict, "needs_changes");
        assert_eq!(fenced.score, Some(100.0));
        assert!(
            !fenced
                .summary
                .contains("sk-abcdefghijklmnopqrstuvwxyz012345"),
            "{}",
            fenced.summary
        );
        assert_eq!(fenced.issues.len(), 2);
        assert!(
            !fenced.issues[0].contains("sk-abcdefghijklmnopqrstuvwxyz012345"),
            "{:?}",
            fenced.issues
        );

        // 3. Plain prose fallback when model fails to emit JSON
        let prose = parse_arbiter_verdict(
            "Potential vulnerability if untrusted HTML is rendered unescaped.",
            &model,
        );
        assert_eq!(prose.verdict, "advisory");
        assert_eq!(prose.score, None);
    }

    #[test]
    fn a_missing_judge_score_is_never_invented() {
        let model = judge_spec();
        let review = |raw: &str| parse_arbiter_verdict(raw, &model);

        for raw in [
            r#"{"verdict":"approved","summary":"Fine."}"#,
            r#"{"verdict":"needs_changes","issues":["Wrong result"]}"#,
        ] {
            assert_eq!(review(raw).score, None, "{raw}");
        }
        // Praise in prose, or nothing at all, is not an approval.
        for raw in ["Looks great to me!", "", "```\n```"] {
            let v = review(raw);
            assert_eq!((v.verdict.as_str(), v.score), ("advisory", None), "{raw:?}");
        }

        // A total the Judge did give, or that follows from its own rubric, is used.
        assert_eq!(
            review(r#"{"verdict":"approved","score":"97/100"}"#).score,
            Some(97.0)
        );
        let rubric =
            review(r#"{"verdict":"approved","criteria":{"correctness":60,"clarity":100}}"#);
        assert_eq!(rubric.score, Some(70.0));
        assert_eq!(rubric.verdict, "needs_changes");

        // Verdict and score that disagree: the stricter one wins.
        assert_eq!(
            review(r#"{"verdict":"approved","score":60}"#).verdict,
            "needs_changes"
        );
        assert_eq!(
            review(r#"{"verdict":"needs_changes","score":99}"#).verdict,
            "needs_changes"
        );
        assert_eq!(review(r#"{"score":85}"#).verdict, "advisory");
    }

    #[test]
    fn parse_arbiter_verdict_reads_criteria_and_structured_findings() {
        let model = judge_spec();
        let v = parse_arbiter_verdict(
            r#"{"verdict":"needs_changes","score":72,
                "criteria":{"correctness":70,"completeness":90,"safety":100,"clarity":"n/a"},
                "summary":"Off-by-one in the loop.",
                "issues":[
                  {"severity":"critical","text":"Loop skips the last item","fix":"Use <= len - 1"},
                  {"severity":"nit","issue":"Variable name is vague"},
                  "Missing test for empty input",
                  {"severity":"high"}
                ]}"#,
            &model,
        );
        assert_eq!(v.verdict, "needs_changes");
        let names: Vec<_> = v.criteria.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["correctness", "completeness", "safety"]);
        assert_eq!(v.criteria[0].score, 70.0);
        // The finding without text is dropped; plain strings take the verdict's default.
        assert_eq!(v.findings.len(), 3);
        assert_eq!(v.findings[0].severity, "high");
        assert_eq!(v.findings[0].fix.as_deref(), Some("Use <= len - 1"));
        assert_eq!(v.findings[1].severity, "low");
        assert_eq!(v.findings[2].severity, "medium");
        assert_eq!(v.findings[2].fix, None);
        assert_eq!(
            v.issues,
            [
                "Loop skips the last item",
                "Variable name is vague",
                "Missing test for empty input"
            ]
        );

        // Criteria may also come as a list.
        let listed = parse_arbiter_verdict(
            r#"{"verdict":"approved","score":97,"criteria":[{"name":"clarity","score":96}],"issues":[]}"#,
            &model,
        );
        assert_eq!(listed.criteria.len(), 1);
        assert_eq!(listed.criteria[0].name, "clarity");
        assert!(listed.findings.is_empty());
    }

    fn prompt_for(request: &JudgedRequest) -> String {
        build_arbiter_review_prompt("Debugging", request, "Opus", "Done.", None, None)
    }

    #[test]
    fn the_judge_gets_the_whole_change_and_the_tests() {
        let line = |n: usize| match n {
            50 => "+if user.is_admin = true {\n".to_string(),
            n => format!("+line {n}\n"),
        };
        let text: String = (1..=80).map(line).collect();
        let file = |path: &str, text: &str| crate::turn_diff::FileChange {
            path: path.into(),
            additions: 80,
            deletions: 0,
            text: text.into(),
            is_whole: true,
            ..Default::default()
        };
        let files = vec![
            file("src/auth.rs", &text),
            file("src/late.rs", "+last file\n"),
        ];
        let diff = RealGitDiff::of(files).unwrap();
        let mut tests = mirk_core::TestRuns::default();
        tests.note("cargo test", Some(101), "1 failed", "/demo");
        let request = JudgedRequest {
            message: "Fix it".into(),
            ..JudgedRequest::default()
        };
        let prompt = build_arbiter_review_prompt(
            "Debugging",
            &request,
            "Opus",
            "Fixed, the tests pass.",
            Some(&diff),
            Some(&tests.report()),
        );
        assert!(prompt.contains("if user.is_admin = true"), "{prompt}");
        assert!(prompt.contains("src/late.rs") && prompt.contains("+last file"));
        let seen = prompt.rsplit("[Test Runs]:").next().unwrap();
        assert!(
            seen.contains("cargo test") && seen.contains("101"),
            "{seen}"
        );
    }

    #[test]
    fn the_judge_reads_the_task_behind_a_short_message() {
        let request = JudgedRequest {
            task: Some("Build the cart".into()),
            later: vec!["With prices".into(), "In euros".into()],
            before: Some("I would begin with the total.".into()),
            message: "Go on".into(),
            lookups: "- DNS example.com".into(),
        };
        let prompt = prompt_for(&request);
        assert!(prompt.contains("read-only Arbiter (Judge)"));
        let parts = "[Task]:\nBuild the cart\n\n[Later corrections]:\n- With prices\n- In euros\n\n\
                     [The answer before this message]:\nI would begin with the total.\n\n\
                     [Last message]:\nGo on\n\n[Lookups]:\n- DNS example.com\n\n[Worker Reply]:\nDone.\n";
        assert!(prompt.contains(parts), "{prompt}");

        // A message of its own stands alone.
        let request = JudgedRequest {
            message: "Go on".into(),
            ..JudgedRequest::default()
        };
        let prompt = prompt_for(&request);
        for title in ["[Task]:", "[Later", "[The answer before", "[Lookups]:"] {
            assert!(!prompt.contains(title), "{title}");
        }
    }

    #[test]
    fn whatever_the_judge_does_not_get_is_marked() {
        let long = |name: &str| format!("{name}-start {} {name}-end", "x".repeat(10_000));
        let request = JudgedRequest {
            task: Some(long("task")),
            later: (1..=6).map(|n| long(&format!("said{n}"))).collect(),
            before: Some(long("before")),
            message: long("message"),
            lookups: long("lookup"),
        };
        let reply = long("reply");
        let prompt = build_arbiter_review_prompt("Coding", &request, "Opus", &reply, None, None);
        for name in [
            "task", "said3", "said6", "before", "message", "lookup", "reply",
        ] {
            for end in ["start", "end"] {
                assert!(prompt.contains(&format!("{name}-{end}")), "{name}-{end}");
            }
        }
        // Six texts of one kind each, of which four corrections fit.
        assert_eq!(prompt.matches(" characters left out …]").count(), 9);
        assert!(prompt.contains("[Later corrections]:\n[… 2 earlier corrections left out …]\n"));
        assert!(!prompt.contains("said2-start"));
        assert!(prompt.chars().count() < 40_000);
    }

    #[test]
    fn the_schema_asks_for_what_is_read() {
        fn check(part: &Value) {
            if let Some(fields) = part["properties"].as_object() {
                assert_eq!(part["additionalProperties"], false, "{part}");
                let required = part["required"].as_array().unwrap();
                assert_eq!(required.len(), fields.len(), "{part}");
                assert!(required
                    .iter()
                    .all(|f| fields.contains_key(f.as_str().unwrap())));
                fields.values().for_each(check);
            }
            if part["items"].is_object() {
                check(&part["items"]);
            }
        }
        let schema: Value = serde_json::from_str(VERDICT_SCHEMA).unwrap();
        check(&schema);
        let criteria = &schema["properties"]["criteria"]["properties"];
        assert!(mirk_core::JUDGE_CRITERIA
            .iter()
            .all(|name| criteria[name].is_object()));
    }

    #[test]
    fn reviews_that_begin_together_read_a_whole_schema() {
        let readers: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| std::fs::read_to_string(schema_file().unwrap())))
            .collect();
        for reader in readers {
            assert_eq!(reader.join().unwrap().unwrap(), VERDICT_SCHEMA);
        }
    }

    fn report_of(provider_id: ProviderId, fake: &FakeAgent) -> ProviderProbeReport {
        ProviderProbeReport {
            provider_id,
            company_name: String::new(),
            sdk_label: String::new(),
            installed: true,
            authenticated: true,
            enabled: true,
            ready: true,
            binary_path: Some(fake.program().to_string_lossy().into_owned()),
            version: None,
            auth_detail: String::new(),
            install_hint: String::new(),
            login_hint: String::new(),
            models: vec![],
            desktop_app: None,
            discovery: None,
            has_api_key: false,
            api_key_prefix: None,
        }
    }

    async fn review_by(
        provider_id: ProviderId,
        fake: &FakeAgent,
        is_security: bool,
    ) -> Result<ArbiterReviewOutput> {
        let model = ProviderModelSpec {
            provider_id,
            ..judge_spec()
        };
        let request = JudgedRequest {
            message: "Fix the cart".into(),
            ..JudgedRequest::default()
        };
        execute_arbiter_review_turn_with_creds(
            &report_of(provider_id, fake),
            &model,
            "Debugging",
            &request,
            "Opus",
            "Done.",
            None,
            None,
            is_security,
            &ProviderCredentials::default(),
        )
        .await
    }

    fn verdict(score: u32) -> Value {
        json!({"verdict": "approved", "score": score, "summary": "Fine.", "issues": []})
    }

    fn has(args: &[String], wanted: &[&str]) -> bool {
        args.windows(wanted.len()).any(|found| found == wanted)
    }

    #[tokio::test]
    async fn claude_answers_in_the_wanted_form_without_a_text() {
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            json!({"send": {"type": "result", "subtype": "success", "is_error": false,
                "result": "", "structured_output": verdict(97),
                "usage": {"input_tokens": 40, "output_tokens": 5}}}),
            json!({"exit": 0}),
        ]);
        let review = review_by(ProviderId::ClaudeCode, &fake, false).await;
        let review = review.unwrap();
        assert_eq!(review.score, Some(97.0));
        assert_eq!(review.usage.unwrap().prompt_tokens, 40);
        assert!(fake.texts()[0].contains("[Last message]:\nFix the cart"));

        let starts = fake.starts();
        assert_eq!(starts.len(), 1);
        let args = &starts[0].args;
        assert_eq!(args[3..5], ["--output-format", "json"]);
        assert_eq!(args[5..8], NOTHING_BUT_THE_MESSAGE);
        assert!(has(args, &["--effort", "medium"]), "{args:?}");
        assert!(has(args, &["--json-schema", VERDICT_SCHEMA]), "{args:?}");
        // It neither works in the project nor leaves a chat behind.
        assert!(starts[0].cwd.ends_with("mirk-arbiter-sandbox"));
        for name in [
            "CLAUDE_CODE_SKIP_PROMPT_HISTORY",
            "MAX_STRUCTURED_OUTPUT_RETRIES",
        ] {
            assert!(starts[0].env.iter().any(|n| n == name), "{name}");
        }

        review_by(ProviderId::ClaudeCode, &fake, true)
            .await
            .unwrap();
        assert!(has(&fake.starts()[1].args, &["--effort", "high"]));
    }

    #[test]
    fn only_models_with_levels_are_asked_for_an_effort() {
        let model = judge_spec();
        assert_eq!(review_effort(&model, false), Some("medium"));
        assert_eq!(review_effort(&model, true), Some("high"));
        let plain = ProviderModelSpec {
            supports_effort: false,
            ..judge_spec()
        };
        assert_eq!(review_effort(&plain, true), None);
    }

    #[test]
    fn a_failed_run_of_claude_is_no_review() {
        let printed = |is_error: bool, subtype: &str| {
            json!({"type": "result", "subtype": subtype, "is_error": is_error,
                "result": "Not signed in", "structured_output": verdict(97)})
            .to_string()
        };
        let read = |success: bool, stdout: &str| checked_claude_review(success, stdout, "");
        assert!(read(true, &printed(false, "success")).is_ok());
        for (success, stdout) in [
            (true, printed(true, "success")),
            (true, printed(false, "error_during_execution")),
            (false, printed(false, "success")),
        ] {
            assert!(read(success, &stdout).is_err(), "{success} {stdout}");
        }
        // That is no fault of the form, so nobody is asked again.
        assert!(!failed_over_the_form(
            true,
            &printed(true, "success"),
            "Not signed in"
        ));

        // An older version, or a model that wrote the object as its text.
        let text = json!({"type": "result", "result": verdict(90).to_string()}).to_string();
        assert_eq!(read(true, &text).unwrap(), verdict(90).to_string());
    }

    #[tokio::test]
    async fn an_older_claude_gets_the_newest_arguments_taken_away_first() {
        let fake = FakeAgent::new(&[
            json!({"args": ["--json-schema"]}),
            json!({"stderr": "error: unknown option '--json-schema'\n"}),
            json!({"exit": 1}),
            json!({"args": ["--tools="]}),
            json!({"stderr": "error: unknown option '--tools='\n"}),
            json!({"exit": 1}),
            json!({"args": ["-p"]}),
            json!({"send": {"type": "result", "result": verdict(96).to_string()}}),
            json!({"exit": 0}),
        ]);
        let review = review_by(ProviderId::ClaudeCode, &fake, false).await;
        assert_eq!(review.unwrap().score, Some(96.0));
        let counts: Vec<_> = fake.starts().iter().map(|s| s.args.len()).collect();
        assert_eq!(counts, [12, 8, 5]);
    }

    /// What goes wrong only because of the form must not cost the review.
    #[tokio::test]
    async fn claude_is_asked_again_without_the_form() {
        let failures = [
            json!({"type": "result", "subtype": "error_max_structured_output_retries",
                "is_error": true, "errors": ["No valid output after 2 attempts"]}),
            json!({"type": "result", "subtype": "success", "is_error": false, "result": ""}),
            json!({"type": "result", "subtype": "success", "is_error": false,
                "result": "I will not call that tool."}),
        ];
        for failure in failures {
            let code = i32::from(failure["is_error"] == true);
            let fake = FakeAgent::new(&[
                json!({"args": ["--json-schema"]}),
                json!({"send": failure}),
                json!({"exit": code}),
                json!({"args": ["--effort"]}),
                json!({"send": {"type": "result", "result": verdict(96).to_string()}}),
                json!({"exit": 0}),
            ]);
            let review = review_by(ProviderId::ClaudeCode, &fake, false).await;
            assert_eq!(review.unwrap().score, Some(96.0), "{failure}");
            assert_eq!(fake.starts().len(), 2, "{failure}");
        }

        let fake = FakeAgent::new(&[
            json!({"send": {"type": "result", "subtype": "success", "is_error": true,
                "result": "You've hit your limit"}}),
            json!({"exit": 1}),
        ]);
        let error = review_by(ProviderId::ClaudeCode, &fake, false).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("You've hit your limit"), "{error}");
        assert_eq!(fake.starts().len(), 1);
    }

    #[test]
    fn a_cmd_launcher_is_given_no_schema() {
        assert!(takes(Path::new("C:/tools/claude.exe"), VERDICT_SCHEMA));
        let is_taken = takes(Path::new("C:/tools/claude.cmd"), VERDICT_SCHEMA);
        assert_eq!(is_taken, !cfg!(windows));
    }

    #[tokio::test]
    async fn codex_answers_in_the_wanted_form_and_tells_its_tokens() {
        let said = |text: &str| {
            json!({"send": {"type": "item.completed",
                "item": {"id": "i", "type": "agent_message", "text": text}}})
        };
        let fake = FakeAgent::new(&[
            json!({"read_text": true}),
            json!({"stderr": "Reading prompt from stdin...\n"}),
            json!({"send": {"type": "thread.started", "thread_id": "t"}}),
            json!({"send": {"type": "error", "message": "Reconnecting... 1/5"}}),
            said("I look at it."),
            said(&verdict(97).to_string()),
            json!({"send": {"type": "turn.completed", "usage": {"input_tokens": 40,
                "cached_input_tokens": 30, "output_tokens": 5}}}),
            json!({"exit": 0}),
        ]);
        let review = review_by(ProviderId::OpenAiCodex, &fake, false).await;
        let review = review.unwrap();
        assert_eq!(review.score, Some(97.0));
        let used = review.usage.unwrap();
        let used = (
            used.prompt_tokens,
            used.cached_tokens,
            used.completion_tokens,
        );
        assert_eq!(used, (40, 30, 5));

        let args = &fake.starts()[0].args;
        for wanted in [
            &["exec", "--skip-git-repo-check", "--ephemeral"][..],
            &["--sandbox", "read-only", "--json"],
            &["--output-schema", schema_file().unwrap()],
            &["-c", "model_reasoning_effort='medium'", "-"],
        ] {
            assert!(has(args, wanted), "{wanted:?} {args:?}");
        }
        // That file may name the only company that is allowed to get the text.
        assert!(!args.contains(&"--ignore-user-config".to_string()));
    }

    #[tokio::test]
    async fn codex_is_asked_once_more_when_it_does_not_know_the_form() {
        let refusal = "Invalid schema for response_format 'codex_output_schema'";
        let failures = [
            json!({"stderr": "error: unexpected argument '--output-schema' found\n"}),
            json!({"send": {"type": "turn.failed", "error": {"message": refusal}}}),
        ];
        for failure in failures {
            let fake = FakeAgent::new(&[
                json!({"args": ["--json"]}),
                failure.clone(),
                json!({"exit": 1}),
                json!({"args": ["exec"]}),
                json!({"raw": verdict(96).to_string()}),
                json!({"exit": 0}),
            ]);
            let review = review_by(ProviderId::OpenAiCodex, &fake, false).await;
            assert_eq!(review.unwrap().score, Some(96.0), "{failure}");
            let starts = fake.starts();
            assert_eq!(starts.len(), 2);
            let id = judge_spec().api_model_id;
            let known = [
                &["exec", "--skip-git-repo-check"][..],
                &["--sandbox", "read-only", "-m", &id, "-"],
            ]
            .concat();
            assert_eq!(starts[1].args, known);
        }

        let fake = FakeAgent::new(&[
            json!({"stderr": "Reading prompt from stdin...\n"}),
            json!({"send": {"type": "turn.failed",
                "error": {"message": "You've hit your usage limit."}}}),
            json!({"exit": 1}),
        ]);
        let error = review_by(ProviderId::OpenAiCodex, &fake, false).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("You've hit your usage limit."), "{error}");
        assert_eq!(fake.starts().len(), 1);
    }

    #[tokio::test]
    async fn all_tries_of_a_review_share_one_time_limit() {
        let fake = FakeAgent::new(&[
            json!({"args": ["--json-schema"]}),
            json!({"wait_ms": 3_000}),
            json!({"stderr": "error: unknown option '--json-schema'\n"}),
            json!({"exit": 1}),
            json!({"args": ["-p"]}),
            json!({"wait_ms": 60_000}),
        ]);
        let started = Instant::now();
        let (bin, limit) = (fake.program(), Duration::from_secs(6));
        let review = run_claude_review(&bin, "claude-opus-5-5", None, fake.dir(), "Hello");
        let error = within(limit, review).await.unwrap_err();
        assert!(error.to_string().contains("timed out after 6 seconds"));
        assert!(started.elapsed() < Duration::from_millis(8_500));
        assert_eq!(fake.starts().len(), 2);
    }

    #[tokio::test]
    async fn antigravity_never_judges() {
        let fake = FakeAgent::new(&[]);
        let review = review_by(ProviderId::Antigravity, &fake, false).await;
        assert!(review.is_err());
        assert!(fake.starts().is_empty());
    }
}
