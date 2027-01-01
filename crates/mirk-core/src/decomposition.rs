//! Mathematical Multi-Agent Task Decomposition & Loss-Bounded Context Relay Baton.
//!
//! Decomposes a multi-faceted prompt $P$ into an acyclic topological pipeline
//! $\Pi = (T_1, T_2, \dots, T_{k'})$ ($1 \le k' \le K_{\max}$) across distinct connected
//! specialist models **if and only if** the net benchmark-calibrated utility gain beats
//! the monolithic single-agent optimum after accounting for inter-agent relay overhead:
//!
//! $$\Delta U(\Pi) = \sum_{j=1}^{k'} \omega_j \Big( U(m_j^*, T_j) - U(m_{\text{single}}^*, T_j) \Big) - \lambda_{\text{handoff}}(k' - 1) > \tau_{\text{split}}$$
//!
//! Between every step $j \to j+1$, [`compile_relay_baton`] packs an AST-skeletonized
//! interface & diff contract strictly inside token budget $B_{\text{relay}}$ so downstream
//! agents continue seamlessly as if extending their own chain of work.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::comments::is_comments;
use crate::router::{
    classify_task, count_prompt_keywords, fold_text, score_task_categories, ArbiterCandidate,
    EffortLevel, EngineId, RoutingDecision, RoutingMode, SmartRouter, TaskCategory, TaskProfile,
};
use crate::token_engine::{compact_git_diff, estimate_tokens, skeletonize_source};

/// Hard cap on decomposed specialist stages per user turn so serial latency and cost remain bounded.
pub const MAX_PIPELINE_STEPS: usize = 4;

/// Per-handoff context-transfer & boundary overhead subtracted from gross specialist utility gain.
pub const RELAY_HANDOFF_PENALTY: f64 = 0.016;

/// Minimum strictly positive net utility gain required to prefer multi-agent execution over 1 agent.
pub const MIN_NET_SPLIT_GAIN: f64 = 0.004;

/// Recency decay $\gamma \in (0, 1]$ allocating richer relay token share to immediate predecessors.
const RELAY_RECENCY_GAMMA: f64 = 0.78;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecomposedSubTask {
    pub step_index: usize,
    pub id: String,
    pub title: String,
    pub objective: String,
    pub profile: TaskProfile,
    /// Normalized demand weight $\omega_i \in (0, 1]$ with $\sum_i \omega_i = 1$.
    pub weight: f64,
    pub depends_on: Vec<String>,
    pub mutates_workspace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedAgentStep {
    pub subtask: DecomposedSubTask,
    pub routing: RoutingDecision,
    pub specialist_utility: f64,
    pub monolithic_baseline_utility: f64,
    pub specialist_utility_gain: f64,
    pub relay_token_budget: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecompositionPlan {
    pub is_multi_agent: bool,
    pub steps: Vec<PlannedAgentStep>,
    pub monolithic_routing: RoutingDecision,
    pub single_agent_utility: f64,
    pub multi_agent_utility: f64,
    pub handoff_penalty_total: f64,
    pub net_utility_gain: f64,
    pub distinct_model_count: usize,
    pub requires_human_approval: bool,
    #[serde(default)]
    pub recommended_arbiter: Option<ArbiterCandidate>,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedStepRelay {
    pub step_index: usize,
    pub total_steps: usize,
    pub title: String,
    pub category: TaskCategory,
    pub model_slug: String,
    pub model_name: String,
    pub effort: String,
    pub touched_files: Vec<String>,
    pub interface_skeleton: String,
    pub key_decisions: String,
    pub diff_excerpt: Option<String>,
    pub raw_reply_tokens: usize,
    pub relay_capsule_tokens: usize,
    #[serde(default)]
    pub failover_from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledRelayBaton {
    pub prompt_for_agent: String,
    pub baton_tokens: usize,
    pub budget_limit: usize,
    pub budget_satisfied: bool,
    pub compression_saved_pct: f64,
    pub contracts_preserved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SpecialistStage {
    Architecture = 0,
    Algorithms = 1,
    CoreEngineering = 2,
    VisualAndUi = 3,
    DevOps = 4,
    SecurityHardening = 5,
}

impl SpecialistStage {
    fn from_category(cat: TaskCategory) -> Option<Self> {
        match cat {
            TaskCategory::Architecture => Some(Self::Architecture),
            TaskCategory::Algorithms => Some(Self::Algorithms),
            TaskCategory::ComplexCode
            | TaskCategory::Debugging
            | TaskCategory::FastEdit
            | TaskCategory::Boilerplate => Some(Self::CoreEngineering),
            TaskCategory::GraphicsVisual | TaskCategory::FrontendUi => Some(Self::VisualAndUi),
            TaskCategory::DevOpsNetwork | TaskCategory::LogAnalysis => Some(Self::DevOps),
            TaskCategory::SecurityAudit => Some(Self::SecurityHardening),
        }
    }

    fn default_title(self, cat: TaskCategory) -> &'static str {
        match (self, cat) {
            (Self::Architecture, _) => "Architecture & System Blueprint",
            (Self::Algorithms, _) => "Algorithm & Data Structure Core",
            (Self::CoreEngineering, TaskCategory::Debugging) => "Root-Cause Fix & Edge Cases",
            (Self::CoreEngineering, _) => "Core Implementation & Integration",
            (Self::VisualAndUi, TaskCategory::GraphicsVisual) => "Graphics, SVG & Visual Rendering",
            (Self::VisualAndUi, _) => "Frontend UI & Interaction Layer",
            (Self::DevOps, _) => "Runtime, DevOps & Diagnostics",
            (Self::SecurityHardening, _) => "Security Audit & Hardening Patch",
        }
    }

    fn synthesized_directive(self, cat: TaskCategory, global_prompt: &str) -> String {
        match (self, cat) {
            (Self::Architecture, _) => format!(
                "Design the clean module architecture, state invariants, and public type boundaries for: {global_prompt}"
            ),
            (Self::Algorithms, _) => format!(
                "Implement the core algorithm, mathematical logic, and complexity-optimal data structures for: {global_prompt}"
            ),
            (Self::CoreEngineering, TaskCategory::Debugging) => format!(
                "Diagnose and fix the functional code bug and edge cases in: {global_prompt}"
            ),
            (Self::CoreEngineering, _) => format!(
                "Implement the clean software module and application glue code for: {global_prompt}"
            ),
            (Self::VisualAndUi, TaskCategory::GraphicsVisual) => format!(
                "Draw and build the SVG / Canvas / visual graphics rendering component integrating the core data structures for: {global_prompt}"
            ),
            (Self::VisualAndUi, _) => format!(
                "Build the responsive UI layout, styling, and accessible controls for: {global_prompt}"
            ),
            (Self::DevOps, _) => format!(
                "Configure the deployment, networking, and operational verification setup for: {global_prompt}"
            ),
            (Self::SecurityHardening, _) => format!(
                "Run a thorough security vulnerability scan (injection, XSS, SSRF, auth, bounds, secret leaks) and apply defensive hardening fixes for: {global_prompt}"
            ),
        }
    }
}

/// Computes a byte-indexed mask marking every byte inside fenced code blocks (```` ``` ````)
/// or single-line backtick spans (`` ` ``) so delimiters inside pasted code are never split.
fn compute_code_byte_mask(text: &str) -> Vec<bool> {
    let bytes = text.as_bytes();
    let mut mask = vec![false; bytes.len()];
    let mut i = 0usize;
    let mut in_fence = false;
    let mut in_inline = false;

    while i < bytes.len() {
        if i + 2 < bytes.len() && bytes[i] == b'`' && bytes[i + 1] == b'`' && bytes[i + 2] == b'`' {
            mask[i] = true;
            mask[i + 1] = true;
            mask[i + 2] = true;
            in_fence = !in_fence;
            in_inline = false;
            i += 3;
            continue;
        }
        if !in_fence && bytes[i] == b'`' {
            mask[i] = true;
            in_inline = !in_inline;
            i += 1;
            continue;
        }
        if !in_fence && bytes[i] == b'\n' {
            in_inline = false;
        }
        if in_fence || in_inline {
            mask[i] = true;
        }
        i += 1;
    }
    mask
}

fn strip_list_marker(line: &str) -> Option<&str> {
    let t = line.trim_start();
    for bullet in ["- ", "* ", "• "] {
        if let Some(rest) = t.strip_prefix(bullet) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    let digits_end = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=2).contains(&digits_end) {
        let after = &t[digits_end..];
        if let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
            .or_else(|| after.strip_prefix(" - "))
        {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Extracts explicit structural list items or discourse-connected clauses while preserving code fences.
fn extract_explicit_clauses(prompt: &str) -> Vec<String> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mask = compute_code_byte_mask(trimmed);

    // 1. Check for explicit numbered/bulleted multi-line lists outside code blocks.
    let mut items: Vec<String> = Vec::new();
    let mut preamble = String::new();
    let mut byte_cursor = 0usize;
    let mut list_markers_seen = 0usize;

    for raw_line in trimmed.split('\n') {
        let line_start = byte_cursor;
        byte_cursor += raw_line.len() + 1;
        let in_code = mask.get(line_start).copied().unwrap_or(false);
        if !in_code {
            if let Some(body) = strip_list_marker(raw_line) {
                list_markers_seen += 1;
                items.push(body.to_string());
                continue;
            }
        }
        if items.is_empty() {
            if !raw_line.trim().is_empty() {
                if !preamble.is_empty() {
                    preamble.push(' ');
                }
                preamble.push_str(raw_line.trim());
            }
        } else if let Some(last) = items.last_mut() {
            last.push('\n');
            last.push_str(raw_line);
        }
    }

    if list_markers_seen >= 2 {
        let prefix = preamble.trim().trim_end_matches(':').trim();
        return items
            .into_iter()
            .filter(|s| s.split_whitespace().count() >= 2)
            .map(|item| {
                if !prefix.is_empty() && prefix.split_whitespace().count() <= 14 {
                    format!("{prefix}: {}", item.trim())
                } else {
                    item.trim().to_string()
                }
            })
            .collect();
    }

    // 2. Scan for sequential bilingual discourse connectors outside code blocks & parentheses.
    const CONNECTORS: &[&str] = &[
        " ve ardından ",
        ", ardından ",
        ". ardından ",
        " ardından ",
        ", daha sonra ",
        ". daha sonra ",
        " daha sonra ",
        " ondan sonra ",
        ", son olarak ",
        ". son olarak ",
        " son olarak ",
        " ve sonra ",
        " sonra da ",
        ", ayrıca ",
        ". ayrıca ",
        " and then ",
        ", then ",
        ". then ",
        ". next ",
        ", next ",
        " after that ",
        " afterwards ",
        ". finally ",
        ", finally ",
        " and finally ",
        ". additionally ",
        "; ",
    ];

    let mut split_ranges: Vec<(usize, usize)> = Vec::new();
    let mut paren_depth = 0i32;
    let bytes = trimmed.as_bytes();
    let folded_connectors: Vec<(usize, String)> =
        CONNECTORS.iter().map(|c| (c.len(), fold_text(c))).collect();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if mask[pos] {
            pos += 1;
            continue;
        }
        match bytes[pos] {
            b'(' | b'[' | b'{' => paren_depth += 1,
            b')' | b']' | b'}' => paren_depth = (paren_depth - 1).max(0),
            _ => {}
        }
        // Every connector starts with one of these bytes.
        if paren_depth == 0 && matches!(bytes[pos], b' ' | b',' | b'.' | b';') {
            let tail = &trimmed[pos..];
            let mut matched_len = None;
            let next = bytes.get(pos + 1).map(u8::to_ascii_lowercase);
            for (conn_len, conn) in &folded_connectors {
                if next.is_some_and(|next| next.is_ascii() && next != conn.as_bytes()[1]) {
                    continue;
                }
                let conn_len = *conn_len;
                // Case-insensitive prefix check on `tail` preserving exact UTF-8 byte length in `trimmed`.
                if tail.len() >= conn_len && tail.is_char_boundary(conn_len) {
                    let head = &tail[..conn_len];
                    if fold_text(head) == *conn {
                        matched_len = Some(conn_len);
                        break;
                    }
                }
            }
            if let Some(len) = matched_len {
                split_ranges.push((pos, pos + len));
                pos += len;
                continue;
            }
        }
        pos += 1;
    }

    if split_ranges.is_empty() {
        return vec![trimmed.to_string()];
    }

    let mut raw_parts: Vec<String> = Vec::new();
    let mut last_end = 0usize;
    for (s, e) in split_ranges {
        let seg = trimmed[last_end..s].trim();
        if !seg.is_empty() {
            raw_parts.push(seg.to_string());
        }
        last_end = e;
    }
    let tail = trimmed[last_end..].trim();
    if !tail.is_empty() {
        raw_parts.push(tail.to_string());
    }

    // Merge tiny fragments (< 3 words) into neighbors so phrases like "First, do X" don't orphan "First".
    let mut cleaned: Vec<String> = Vec::new();
    for part in raw_parts {
        let clean_part = strip_leading_sequencer(&part).trim().to_string();
        if clean_part.is_empty() {
            continue;
        }
        if clean_part.split_whitespace().count() < 3 {
            if let Some(prev) = cleaned.last_mut() {
                prev.push_str(", ");
                prev.push_str(&clean_part);
            } else {
                cleaned.push(clean_part);
            }
        } else if cleaned.len() == 1 && cleaned[0].split_whitespace().count() < 3 {
            cleaned[0].push_str(", ");
            cleaned[0].push_str(&clean_part);
        } else {
            cleaned.push(clean_part);
        }
    }

    if cleaned.is_empty() {
        vec![trimmed.to_string()]
    } else {
        cleaned
    }
}

fn strip_leading_sequencer(s: &str) -> &str {
    let t = s.trim();
    for prefix in [
        "önce ",
        "Önce ",
        "ilk olarak ",
        "İlk olarak ",
        "first, ",
        "First, ",
        "first ",
        "First ",
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.split_whitespace().count() >= 3 {
                return rest;
            }
        }
    }
    t
}

/// Counts how many distinct specialist action-verb groups fire in `prompt`.
/// Requires $\ge 2$ distinct action groups before decomposing a single compound sentence so prompts
/// like `"Run a security scan on the SVG chart"` (only 1 action group: security) never false-split!
fn count_distinct_action_verb_groups(prompt: &str) -> usize {
    const BUILD_CODE_VERBS: &[&str] = &[
        "write",
        "implement",
        "build",
        "create",
        "develop",
        "code",
        "compute",
        "solve",
        "optimize",
        "refactor",
        "yaz",
        "geliştir",
        "gelistir",
        "kodla",
        "oluştur",
        "olustur",
        "kur",
        "hesapla",
        "optimiz",
    ];
    const VISUAL_DRAW_VERBS: &[&str] = &[
        "draw",
        "render",
        "visualize",
        "plot",
        "animate",
        "sketch",
        "design",
        "style",
        "çiz",
        "ciz",
        "çizim",
        "cizim",
        "görselleştir",
        "tasarla",
    ];
    const SECURITY_AUDIT_VERBS: &[&str] = &[
        "scan",
        "audit",
        "harden",
        "sanitize",
        "patch",
        "protect",
        "pentest",
        "tara",
        "tarama",
        "denetle",
        "yamala",
        "güçlendir",
        "koru",
    ];
    const ARCH_PLAN_VERBS: &[&str] = &[
        "architect",
        "plan",
        "structure",
        "blueprint",
        "kurgula",
        "planla",
    ];

    [
        BUILD_CODE_VERBS,
        VISUAL_DRAW_VERBS,
        SECURITY_AUDIT_VERBS,
        ARCH_PLAN_VERBS,
    ]
    .iter()
    .filter(|kws| count_prompt_keywords(prompt, kws) > 0)
    .count()
}

/// Projects a single compound multi-domain sentence onto ordered orthogonal specialist stages when
/// both multi-domain salience AND multi-action verb evidence hold.
fn project_compound_specialist_stages(prompt: &str) -> Vec<(String, String, Option<TaskCategory>)> {
    if prompt.split_whitespace().count() < 7 {
        return Vec::new();
    }
    if count_distinct_action_verb_groups(prompt) < 2 {
        return Vec::new();
    }

    let cat_hits = score_task_categories(prompt);
    if cat_hits.len() < 2 {
        return Vec::new();
    }

    let max_hits = cat_hits.iter().map(|(_, n)| *n).max().unwrap_or(1);
    // Keep categories with meaningful salience relative to primary domain.
    let mut stage_best: Vec<(SpecialistStage, TaskCategory, usize)> = Vec::new();
    for (cat, hits) in cat_hits {
        if hits * 3 < max_hits {
            continue;
        }
        let Some(stage) = SpecialistStage::from_category(cat) else {
            continue;
        };
        if let Some(existing) = stage_best.iter_mut().find(|(st, _, _)| *st == stage) {
            if hits > existing.2 {
                *existing = (stage, cat, hits);
            }
        } else {
            stage_best.push((stage, cat, hits));
        }
    }

    if stage_best.len() < 2 {
        return Vec::new();
    }

    // Sort in canonical software engineering topological order:
    // Architecture -> Algorithms -> CoreEngineering -> VisualAndUi -> DevOps -> SecurityHardening
    stage_best.sort_by_key(|(stage, _, _)| *stage);
    stage_best.truncate(MAX_PIPELINE_STEPS);

    stage_best
        .into_iter()
        .map(|(stage, cat, _)| {
            (
                stage.default_title(cat).to_string(),
                stage.synthesized_directive(cat, prompt),
                Some(cat),
            )
        })
        .collect()
}

fn short_title_for_clause(clause: &str, cat: TaskCategory) -> String {
    let first_line = clause.lines().next().unwrap_or(clause).trim();
    let clipped: String = first_line.chars().take(46).collect();
    if first_line.chars().count() > 46 {
        format!("{} · {clipped}…", cat.label())
    } else if clipped.is_empty() {
        cat.label().to_string()
    } else {
        clipped
    }
}

fn build_subtask(
    step_index: usize,
    title: String,
    objective: String,
    forced_cat: Option<TaskCategory>,
    inherited_local_access: bool,
    repo_tokens: usize,
    prev_id: Option<String>,
) -> DecomposedSubTask {
    let mut profile = classify_task(&objective, repo_tokens);
    if let Some(cat) = forced_cat {
        profile.category = cat;
        // Synthesized English wrapper directives must not fabricate a local-bridge requirement
        // that was absent from the user's actual prompt.
        profile.requires_local_access = inherited_local_access;
    }
    let mutates = profile.requires_local_access
        || matches!(
            profile.category,
            TaskCategory::ComplexCode
                | TaskCategory::Debugging
                | TaskCategory::FastEdit
                | TaskCategory::FrontendUi
                | TaskCategory::GraphicsVisual
                | TaskCategory::Algorithms
                | TaskCategory::SecurityAudit
        );
    let demand = (estimate_tokens(&objective) as f64).max(24.0) * (0.65 + profile.complexity);
    DecomposedSubTask {
        step_index,
        id: format!("step-{step_index}"),
        title,
        objective,
        profile,
        weight: demand,
        depends_on: prev_id.into_iter().collect(),
        mutates_workspace: mutates,
    }
}

fn normalize_weights(steps: &mut [PlannedAgentStep]) {
    let n = steps.len().max(1) as f64;
    let sum: f64 = steps.iter().map(|s| s.subtask.weight.max(1.0)).sum();
    if sum <= 0.0 || !sum.is_finite() {
        for s in steps.iter_mut() {
            s.subtask.weight = 1.0 / n;
        }
        return;
    }
    let floor = (0.5 / n).min(0.20);
    let mut floored_sum = 0.0;
    for s in steps.iter_mut() {
        s.subtask.weight = (s.subtask.weight.max(1.0) / sum).max(floor);
        floored_sum += s.subtask.weight;
    }
    for s in steps.iter_mut() {
        s.subtask.weight /= floored_sum;
    }
}

fn lookup_utility(routing: &RoutingDecision, slug: &str) -> Option<f64> {
    routing
        .model_rankings
        .iter()
        .find(|r| r.slug == slug && r.feasible && r.utility.is_finite())
        .map(|r| r.utility)
}

fn relay_budget_for_routing(router: &SmartRouter, slug: &str) -> usize {
    let ctx = router
        .catalog()
        .iter()
        .find(|m| m.slug == slug)
        .map(|m| m.context_window_tokens)
        .unwrap_or(32_000);
    if ctx > 1_200_000 {
        let extra = ((ctx as f64 / 1_000_000.0).ln() * 600.0) as usize;
        (3_600 + extra).clamp(900, 4_800)
    } else {
        (ctx / 6).clamp(900, 3_600)
    }
}

/// Evaluates whether `prompt` should execute as a single-agent turn or decompose into a
/// multi-specialist topological pipeline $\Pi = (T_1, \dots, T_{k'})$ across connected models.
#[allow(clippy::too_many_arguments)]
pub fn decompose_and_plan(
    router: &SmartRouter,
    session_id: &str,
    prompt: &str,
    estimated_repo_context_tokens: usize,
    mode: RoutingMode,
    session_budget_usd: f64,
    excluded: &HashSet<EngineId>,
    connected_slugs: Option<&HashSet<String>>,
    effort_override: Option<EffortLevel>,
) -> Option<DecompositionPlan> {
    plan_task(
        router,
        session_id,
        &classify_task(prompt, estimated_repo_context_tokens),
        estimated_repo_context_tokens,
        mode,
        session_budget_usd,
        excluded,
        connected_slugs,
        effort_override,
    )
}

/// [`decompose_and_plan`] for a message that was judged already, together with the chat it is in.
#[allow(clippy::too_many_arguments)]
pub fn plan_task(
    router: &SmartRouter,
    session_id: &str,
    mono_profile: &TaskProfile,
    estimated_repo_context_tokens: usize,
    mode: RoutingMode,
    session_budget_usd: f64,
    excluded: &HashSet<EngineId>,
    connected_slugs: Option<&HashSet<String>>,
    effort_override: Option<EffortLevel>,
) -> Option<DecompositionPlan> {
    let prompt = mono_profile.raw_prompt.as_str();
    let monolithic_routing = router.route_with_connections(
        session_id,
        mono_profile,
        mode,
        session_budget_usd,
        excluded,
        connected_slugs,
        effort_override,
    )?;

    let mono_u = lookup_utility(&monolithic_routing, &monolithic_routing.selected_model_slug)
        .unwrap_or(0.75);
    let mono_relay_budget =
        relay_budget_for_routing(router, &monolithic_routing.selected_model_slug);

    let single_step_fallback = |why: String| {
        let step = PlannedAgentStep {
            subtask: DecomposedSubTask {
                step_index: 1,
                id: "step-1".to_string(),
                title: short_title_for_clause(prompt, mono_profile.category),
                objective: prompt.trim().to_string(),
                profile: mono_profile.clone(),
                weight: 1.0,
                depends_on: Vec::new(),
                mutates_workspace: true,
            },
            routing: monolithic_routing.clone(),
            specialist_utility: mono_u,
            monolithic_baseline_utility: mono_u,
            specialist_utility_gain: 0.0,
            relay_token_budget: mono_relay_budget,
        };
        DecompositionPlan {
            is_multi_agent: false,
            steps: vec![step],
            recommended_arbiter: monolithic_routing.recommended_arbiter.clone(),
            requires_human_approval: mono_profile.requires_human_approval,
            monolithic_routing: monolithic_routing.clone(),
            single_agent_utility: mono_u,
            multi_agent_utility: mono_u,
            handoff_penalty_total: 0.0,
            net_utility_gain: 0.0,
            distinct_model_count: 1,
            rationale: why,
        }
    };

    if is_comments(prompt) {
        return Some(single_step_fallback(
            "Comments on the changes: one model answers all of them.".to_string(),
        ));
    }

    // Fast exit: if <= 1 connected candidate model is feasible, multi-agent split is impossible.
    if monolithic_routing.connected_candidate_count <= 1 {
        return Some(single_step_fallback(
            "Single connected worker model available; executing cohesively without handoff overhead."
                .to_string(),
        ));
    }

    // 1. Extract explicit clauses or project compound multi-domain stages.
    let explicit = extract_explicit_clauses(prompt);
    let raw_specs: Vec<(String, String, Option<TaskCategory>)> = if explicit.len() >= 2 {
        // Bound to MAX_PIPELINE_STEPS by folding trailing clauses into the final step.
        let mut bounded: Vec<String> = Vec::new();
        for clause in explicit {
            if bounded.len() < MAX_PIPELINE_STEPS {
                bounded.push(clause);
            } else if let Some(last) = bounded.last_mut() {
                last.push_str("\n\n");
                last.push_str(&clause);
            }
        }
        bounded
            .into_iter()
            .map(|c| {
                let cat = classify_task(&c, estimated_repo_context_tokens).category;
                (short_title_for_clause(&c, cat), c, None)
            })
            .collect()
    } else {
        project_compound_specialist_stages(prompt)
    };

    if raw_specs.len() < 2 {
        return Some(single_step_fallback(
            "Atomic single-domain task; single specialist execution avoids unnecessary context handoff."
                .to_string(),
        ));
    }

    // 2. Route every candidate sub-task individually.
    let per_step_budget = (session_budget_usd / raw_specs.len() as f64).max(0.02);
    let mut planned: Vec<PlannedAgentStep> = Vec::with_capacity(raw_specs.len());
    for (idx, (title, objective, forced_cat)) in raw_specs.into_iter().enumerate() {
        let prev_id = idx.checked_sub(1).map(|p| format!("step-{}", p + 1));
        let mut sub = build_subtask(
            idx + 1,
            title,
            objective,
            forced_cat,
            mono_profile.requires_local_access,
            estimated_repo_context_tokens,
            prev_id,
        );
        sub.profile.requires_human_approval |= mono_profile.requires_human_approval;
        let Some(rt) = router.route_with_connections(
            session_id,
            &sub.profile,
            mode,
            per_step_budget,
            excluded,
            connected_slugs,
            effort_override,
        ) else {
            return Some(single_step_fallback(
                "A decomposed sub-task had no feasible specialist; falling back to single-agent execution."
                    .to_string(),
            ));
        };
        let u_spec = lookup_utility(&rt, &rt.selected_model_slug).unwrap_or(mono_u);
        let u_mono_sub =
            lookup_utility(&rt, &monolithic_routing.selected_model_slug).unwrap_or(u_spec - 0.06);
        let budget_tok = relay_budget_for_routing(router, &rt.selected_model_slug);
        planned.push(PlannedAgentStep {
            subtask: sub,
            specialist_utility: u_spec,
            monolithic_baseline_utility: u_mono_sub,
            specialist_utility_gain: u_spec - u_mono_sub,
            relay_token_budget: budget_tok,
            routing: rt,
        });
    }

    // 3. Coalesce adjacent steps assigned to the exact same model (`m_i == m_{i+1}`) so Mirk never
    //    pays a context-relay handoff boundary to talk to the exact same model twice in a row.
    let mut coalesced: Vec<PlannedAgentStep> = Vec::with_capacity(planned.len());
    for step in planned {
        if let Some(prev) = coalesced.last_mut() {
            if prev.routing.selected_model_slug == step.routing.selected_model_slug {
                let w_prev = prev.subtask.weight.max(1.0);
                let w_curr = step.subtask.weight.max(1.0);
                let w_tot = w_prev + w_curr;
                prev.subtask.objective =
                    format!("{}\n\n{}", prev.subtask.objective, step.subtask.objective);
                prev.subtask.title = format!("{} + {}", prev.subtask.title, step.subtask.title)
                    .chars()
                    .take(64)
                    .collect();
                prev.subtask.weight = w_tot;
                prev.subtask.mutates_workspace |= step.subtask.mutates_workspace;
                prev.subtask.profile.requires_local_access |=
                    step.subtask.profile.requires_local_access;
                prev.subtask.profile.requires_human_approval |=
                    step.subtask.profile.requires_human_approval;
                prev.subtask.profile.complexity = prev
                    .subtask
                    .profile
                    .complexity
                    .max(step.subtask.profile.complexity);
                prev.specialist_utility =
                    (prev.specialist_utility * w_prev + step.specialist_utility * w_curr) / w_tot;
                prev.monolithic_baseline_utility = (prev.monolithic_baseline_utility * w_prev
                    + step.monolithic_baseline_utility * w_curr)
                    / w_tot;
                prev.specialist_utility_gain =
                    prev.specialist_utility - prev.monolithic_baseline_utility;
                if step.routing.selected_effort > prev.routing.selected_effort {
                    prev.routing.selected_effort = step.routing.selected_effort;
                }
                continue;
            }
        }
        coalesced.push(step);
    }

    // Re-index topological IDs and dependencies after coalescing.
    for (idx, s) in coalesced.iter_mut().enumerate() {
        s.subtask.step_index = idx + 1;
        s.subtask.id = format!("step-{}", idx + 1);
        s.subtask.depends_on = if idx == 0 {
            Vec::new()
        } else {
            vec![format!("step-{idx}")]
        };
    }

    if coalesced.len() < 2 {
        return Some(single_step_fallback(
            "All sub-tasks resolved to the same optimal specialist model; coalesced into a single coherent turn."
                .to_string(),
        ));
    }

    normalize_weights(&mut coalesced);

    let distinct_models: HashSet<&str> = coalesced
        .iter()
        .map(|s| s.routing.selected_model_slug.as_str())
        .collect();
    let distinct_model_count = distinct_models.len();

    let single_agent_utility: f64 = coalesced
        .iter()
        .map(|s| s.subtask.weight * s.monolithic_baseline_utility)
        .sum();
    let multi_agent_utility: f64 = coalesced
        .iter()
        .map(|s| s.subtask.weight * s.specialist_utility)
        .sum();
    let handoff_penalty_total = RELAY_HANDOFF_PENALTY * ((coalesced.len() - 1) as f64);
    let net_utility_gain = (multi_agent_utility - single_agent_utility) - handoff_penalty_total;

    if distinct_model_count < 2 || net_utility_gain <= MIN_NET_SPLIT_GAIN {
        return Some(single_step_fallback(format!(
            "Single-agent execution retained (net multi-agent ΔU = {net_utility_gain:+.4} <= +{MIN_NET_SPLIT_GAIN:.4} threshold after handoff cost)."
        )));
    }

    let requires_human_approval = mono_profile.requires_human_approval
        || coalesced
            .iter()
            .any(|s| s.subtask.profile.requires_human_approval);

    let chain_desc = coalesced
        .iter()
        .map(|s| {
            format!(
                "Step {} [{}] -> {}",
                s.subtask.step_index,
                s.subtask.profile.category.label(),
                s.routing.selected_model_name
            )
        })
        .collect::<Vec<_>>()
        .join("  ==>  ");

    // Pick Judge distinct from final worker (or Fable across the whole pipeline).
    let final_worker = &coalesced.last().unwrap().routing.selected_model_slug;
    let recommended_arbiter = router
        .select_arbiter(mono_profile, final_worker, connected_slugs, excluded, false)
        .or_else(|| monolithic_routing.recommended_arbiter.clone());

    Some(DecompositionPlan {
        is_multi_agent: true,
        steps: coalesced,
        monolithic_routing,
        single_agent_utility,
        multi_agent_utility,
        handoff_penalty_total,
        net_utility_gain,
        distinct_model_count,
        requires_human_approval,
        recommended_arbiter,
        rationale: format!(
            "Decomposed into {distinct_model_count} specialists (ΔU = {net_utility_gain:+.4}, handoff cost = -{handoff_penalty_total:.3}): {chain_desc}"
        ),
    })
}

fn looks_like_file_path(token: &str) -> bool {
    let clean = token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ':' | ';'
        )
    });
    if clean.len() < 3
        || clean.len() > 120
        || clean.starts_with("http://")
        || clean.starts_with("https://")
    {
        return false;
    }
    const EXTS: &[&str] = &[
        ".rs", ".js", ".ts", ".tsx", ".jsx", ".py", ".go", ".html", ".css", ".svg", ".sql",
        ".toml", ".json", ".yaml", ".yml", ".sh", ".ps1", ".c", ".cpp", ".h", ".java", ".kt",
    ];
    EXTS.iter().any(|ext| clean.ends_with(ext))
}

fn extract_fenced_blocks_and_prose(reply: &str) -> (Vec<(String, String)>, String) {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut prose = String::new();
    let mut in_fence = false;
    let mut cur_lang = String::new();
    let mut cur_code = String::new();

    for line in reply.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_fence {
                blocks.push((cur_lang.clone(), cur_code.trim_end().to_string()));
                cur_lang.clear();
                cur_code.clear();
                in_fence = false;
            } else {
                cur_lang = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                cur_code.clear();
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            cur_code.push_str(line);
            cur_code.push('\n');
        } else {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    if in_fence && !cur_code.trim().is_empty() {
        blocks.push((cur_lang, cur_code.trim_end().to_string()));
    }
    (blocks, prose)
}

fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 || text.is_empty() {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        let candidate = if out.is_empty() {
            line.to_string()
        } else {
            format!("{out}\n{line}")
        };
        if estimate_tokens(&candidate) + 6 > max_tokens {
            break;
        }
        out = candidate;
    }
    if out.is_empty() {
        // Single long line fallback: slice on char boundaries.
        let approx_chars = (max_tokens * 3).max(24);
        let clipped: String = text.chars().take(approx_chars).collect();
        let mut s = clipped;
        while estimate_tokens(&s) > max_tokens && s.len() > 8 {
            let next_len = s.chars().count() * 4 / 5;
            s = s.chars().take(next_len).collect();
        }
        return s;
    }
    out.push_str("\n/* ... */");
    out
}

/// Extracts a deterministic, loss-bounded artifact contract from a completed agent step
/// (file paths, code interfaces/AST skeletons, key decisions, and compact diff).
#[allow(clippy::too_many_arguments)]
pub fn extract_completed_step_relay(
    step_index: usize,
    total_steps: usize,
    title: &str,
    category: TaskCategory,
    model_slug: &str,
    model_name: &str,
    effort: &str,
    raw_reply: &str,
    diff_file_path: Option<&str>,
    diff_lines: Option<&[String]>,
    failover_from: Option<String>,
) -> CompletedStepRelay {
    let raw_reply_tokens = estimate_tokens(raw_reply);
    let (blocks, prose) = extract_fenced_blocks_and_prose(raw_reply);

    // 1. Collect touched/referenced file paths deterministically.
    let mut touched_files: Vec<String> = Vec::new();
    let mut push_file = |p: &str| {
        let clean = p
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ':' | ';'
                )
            })
            .to_string();
        if !clean.is_empty() && !touched_files.contains(&clean) && touched_files.len() < 12 {
            touched_files.push(clean);
        }
    };
    if let Some(df) = diff_file_path {
        push_file(df);
    }
    for word in raw_reply.split_whitespace() {
        if looks_like_file_path(word) {
            push_file(word);
        }
    }

    // 2. Build code / interface contract (keep full concise code when <= 720 tokens; otherwise
    //    apply AST skeletonization so downstream agents see every function signature, struct,
    //    DOM/SVG id, and type without context bloat!).
    let mut full_code = String::new();
    for (lang, code) in &blocks {
        if !full_code.is_empty() {
            full_code.push_str("\n\n");
        }
        full_code.push_str(&format!("```{lang}\n{code}\n```"));
    }
    let interface_skeleton = if blocks.is_empty() {
        String::new()
    } else if estimate_tokens(&full_code) <= 720 {
        full_code
    } else {
        let mut skel = String::new();
        for (idx, (lang, code)) in blocks.iter().enumerate() {
            let ext_hint = if lang.is_empty() {
                "snippet.rs".to_string()
            } else {
                format!("block_{idx}.{lang}")
            };
            let s = skeletonize_source(&ext_hint, code);
            if !skel.is_empty() {
                skel.push_str("\n\n");
            }
            skel.push_str(&format!("```{lang}\n{}\n```", s.trim()));
        }
        truncate_to_token_budget(&skel, 720)
    };

    // 3. Extract concise key decisions from prose.
    let meaningful_prose: Vec<&str> = prose
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.to_lowercase().starts_with("sure,")
                && !l.to_lowercase().starts_with("here is")
                && !l.to_lowercase().starts_with("tabii")
        })
        .collect();
    let joined_prose = meaningful_prose.join("\n");
    let key_decisions = truncate_to_token_budget(&joined_prose, 300);

    // 4. Compact diff excerpt if workspace files changed on disk.
    let diff_excerpt = match (diff_file_path, diff_lines) {
        (Some(path), Some(lines)) if !lines.is_empty() => {
            let raw_diff = lines.join("\n");
            let compacted = compact_git_diff(path, &raw_diff);
            Some(truncate_to_token_budget(&compacted, 260))
        }
        _ => None,
    };

    let relay_capsule_tokens = estimate_tokens(&interface_skeleton)
        + estimate_tokens(&key_decisions)
        + diff_excerpt.as_deref().map(estimate_tokens).unwrap_or(0)
        + 32;

    CompletedStepRelay {
        step_index,
        total_steps,
        title: title.to_string(),
        category,
        model_slug: model_slug.to_string(),
        model_name: model_name.to_string(),
        effort: effort.to_string(),
        touched_files,
        interface_skeleton,
        key_decisions,
        diff_excerpt,
        raw_reply_tokens,
        relay_capsule_tokens,
        failover_from,
    }
}

/// Room for the user's whole request in a relay prompt.
const RELAY_GOAL_TOKENS: usize = 2_000;

/// Compiles the seamless continuation prompt & Context Relay Baton for downstream Agent $i+1$,
/// strictly enforcing `baton_tokens <= budget_limit` while preserving upstream public interfaces.
pub fn compile_relay_baton(
    global_user_prompt: &str,
    current_step: &PlannedAgentStep,
    total_steps: usize,
    upstream_completed: &[CompletedStepRelay],
    downstream_remaining_titles: &[String],
) -> CompiledRelayBaton {
    // The budget is for upstream results. The step's own instructions are never cut, and the
    // user's request gets room of its own, because only the first step sees the chat history.
    let base_budget = current_step.relay_token_budget.clamp(700, 4_000);
    let objective = current_step.subtask.objective.trim();
    let goal_budget = (base_budget / 4).max(RELAY_GOAL_TOKENS);
    let own_text =
        estimate_tokens(objective) + estimate_tokens(global_user_prompt.trim()).min(goal_budget);
    let budget_limit = base_budget + own_text.saturating_sub(base_budget / 2);
    let raw_upstream_tokens: usize = upstream_completed
        .iter()
        .map(|u| u.raw_reply_tokens.max(u.relay_capsule_tokens))
        .sum();

    let clipped_goal = truncate_to_token_budget(global_user_prompt.trim(), goal_budget);

    let mut header = format!(
        "[MIRK SEAMLESS MULTI-AGENT RELAY — STEP {}/{}]\n\
Role: {} ({})\n\
Overarching User Request:\n{}\n",
        current_step.subtask.step_index,
        total_steps,
        current_step.subtask.title,
        current_step.subtask.profile.category.label(),
        clipped_goal,
    );

    if !downstream_remaining_titles.is_empty() {
        header.push_str(&format!(
            "\nUpcoming Downstream Steps (leave clean interfaces for them; do NOT pre-empt their scope): {}\n",
            downstream_remaining_titles.join(" -> ")
        ));
    }

    let footer = format!(
        "\n[YOUR ASSIGNED SUB-TASK — STEP {}/{}]\n{}\n\n\
[CONTINUITY CONTRACT]\n\
1. Write in the exact same human language as the Overarching User Request.\n\
2. Continue seamlessly from the completed upstream work above as ONE unified engineering deliverable.\n\
3. Do NOT repeat upstream code verbatim or add meta-commentary like 'As the previous agent wrote...'.\n\
4. Reuse the exact function names, types, structs, DOM/SVG IDs, and file paths established upstream.\n",
        current_step.subtask.step_index,
        total_steps,
        objective,
    );

    let fixed_overhead = estimate_tokens(&header) + estimate_tokens(&footer) + 40;
    let available_for_upstream = budget_limit.saturating_sub(fixed_overhead).max(160);

    // Recency-weighted budget allocation across upstream steps 0..n
    let n = upstream_completed.len();
    let mut upstream_section = String::new();
    let mut contracts_preserved = true;

    if n > 0 {
        upstream_section.push_str("\n[COMPLETED UPSTREAM STEPS — LIVE CONTEXT BATON]\n");
        let weights: Vec<f64> = (0..n)
            .map(|j| RELAY_RECENCY_GAMMA.powi((n - 1 - j) as i32))
            .collect();
        let w_sum: f64 = weights.iter().sum::<f64>().max(1e-6);

        for (u, w) in upstream_completed.iter().zip(weights.iter()) {
            let step_share =
                (((available_for_upstream as f64) * (*w / w_sum)).floor() as usize).max(90);
            let mut block = format!(
                "--- Step {}/{}: {} (by {} · {}) ---\n",
                u.step_index,
                u.total_steps,
                u.title,
                u.model_name,
                u.category.label()
            );
            if !u.touched_files.is_empty() {
                block.push_str(&format!("Files: {}\n", u.touched_files.join(", ")));
            }

            // Priority 1: Code / Interface skeleton
            let mut rem = step_share.saturating_sub(estimate_tokens(&block));
            if !u.interface_skeleton.is_empty() {
                let iface_cap = (rem * 3 / 4).max(60);
                let clipped_iface = truncate_to_token_budget(&u.interface_skeleton, iface_cap);
                if clipped_iface.is_empty() {
                    contracts_preserved = false;
                } else {
                    block.push_str("Interfaces / Code:\n");
                    block.push_str(&clipped_iface);
                    block.push('\n');
                }
                rem = step_share.saturating_sub(estimate_tokens(&block));
            }

            // Priority 2: Diff excerpt
            if rem > 45 {
                if let Some(ref diff) = u.diff_excerpt {
                    let clipped_diff = truncate_to_token_budget(diff, rem / 2);
                    if !clipped_diff.is_empty() {
                        block.push_str("Disk Diff:\n");
                        block.push_str(&clipped_diff);
                        block.push('\n');
                        rem = step_share.saturating_sub(estimate_tokens(&block));
                    }
                }
            }

            // Priority 3: Prose decisions
            if rem > 35 && !u.key_decisions.is_empty() {
                let clipped_notes = truncate_to_token_budget(&u.key_decisions, rem);
                if !clipped_notes.is_empty() {
                    block.push_str("Notes:\n");
                    block.push_str(&clipped_notes);
                    block.push('\n');
                }
            }
            upstream_section.push_str(&block);
        }
    }

    let trimmed_upstream = truncate_to_token_budget(&upstream_section, available_for_upstream);
    let mut prompt_for_agent = format!("{header}{trimmed_upstream}{footer}");
    if estimate_tokens(&prompt_for_agent) > budget_limit {
        prompt_for_agent = truncate_to_token_budget(&prompt_for_agent, budget_limit);
    }
    let baton_tokens = estimate_tokens(&prompt_for_agent);
    let budget_satisfied = baton_tokens <= budget_limit;
    let baseline = (raw_upstream_tokens + fixed_overhead).max(baton_tokens.max(1));
    let compression_saved_pct = if baseline > baton_tokens {
        ((baseline - baton_tokens) as f64 / baseline as f64) * 100.0
    } else {
        0.0
    };

    CompiledRelayBaton {
        prompt_for_agent,
        baton_tokens,
        budget_limit,
        budget_satisfied,
        compression_saved_pct,
        contracts_preserved,
    }
}

fn strip_meta_relay_preamble(text: &str) -> String {
    let mut lines = text.lines().peekable();
    while let Some(first) = lines.peek() {
        let lower = first.trim().to_lowercase();
        if lower.is_empty() {
            lines.next();
            continue;
        }
        let is_meta = lower.starts_with("continuing from step")
            || lower.starts_with("building on the previous agent")
            || lower.starts_with("as the previous agent")
            || lower.starts_with("önceki ajanın")
            || lower.starts_with("1. adımdaki");
        if is_meta && first.len() < 140 {
            lines.next();
        }
        break;
    }
    lines.collect::<Vec<_>>().join("\n").trim().to_string()
}

/// Synthesizes multiple specialist agent outputs into one seamless, cohesive engineering response.
pub fn synthesize_multi_agent_reply(outputs: &[(CompletedStepRelay, String)]) -> String {
    if outputs.is_empty() {
        return String::new();
    }
    if outputs.len() == 1 {
        return outputs[0].1.trim().to_string();
    }

    let mut combined = String::new();
    for (idx, (meta, raw_text)) in outputs.iter().enumerate() {
        let cleaned = strip_meta_relay_preamble(raw_text);
        if cleaned.is_empty() {
            continue;
        }
        if idx > 0 && !combined.is_empty() {
            combined.push_str("\n\n");
        }
        // Only add a clean section heading if the agent didn't already start its section with a markdown heading.
        if !cleaned.trim_start().starts_with('#') {
            combined.push_str(&format!("### {}\n\n", meta.title));
        }
        combined.push_str(&cleaned);
    }
    combined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_domain_compound_prompt_splits_across_opus_neon_and_security_while_reserving_fable() {
        let router = SmartRouter::new();
        let connected: HashSet<String> = [
            "claude-fable-5-2",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "gemini-4-neon",
            "gemini-4-carbon",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Turkish single-sentence compound prompt across 3 specialist domains (Algorithms + Graphics + Security)
        let plan = decompose_and_plan(
            &router,
            "s-multi",
            "Hızlı bir Dijkstra en kısa yol algoritması yaz, interaktif SVG canvas grafik olarak çiz ve XSS güvenlik açıklarına karşı tarayıp yamala",
            4_000,
            RoutingMode::Balanced,
            4.0,
            &HashSet::new(),
            Some(&connected),
            None,
        )
        .expect("plan must succeed");

        assert!(
            plan.is_multi_agent,
            "expected multi-agent split: {}",
            plan.rationale
        );
        assert_eq!(plan.steps.len(), 3);
        assert!(plan.distinct_model_count >= 2);
        assert!(plan.net_utility_gain > MIN_NET_SPLIT_GAIN);

        // Step 1: Algorithms -> Opus or Carbon (never Fable)
        assert_eq!(
            plan.steps[0].subtask.profile.category,
            TaskCategory::Algorithms
        );
        assert!(matches!(
            plan.steps[0].routing.selected_model_slug.as_str(),
            "claude-opus-5-5" | "gemini-4-carbon"
        ));

        // Step 2: Graphics -> Gemini 4 Neon
        assert_eq!(
            plan.steps[1].subtask.profile.category,
            TaskCategory::GraphicsVisual
        );
        assert_eq!(plan.steps[1].routing.selected_model_slug, "gemini-4-neon");

        // Step 3: Security -> Claude Opus 5.5
        assert_eq!(
            plan.steps[2].subtask.profile.category,
            TaskCategory::SecurityAudit
        );
        assert_eq!(plan.steps[2].routing.selected_model_slug, "claude-opus-5-5");

        // Fable is never used as a worker and is reserved as the final pipeline Judge!
        assert!(plan
            .steps
            .iter()
            .all(|s| s.routing.selected_model_slug != "claude-fable-5-2"));
        assert_eq!(
            plan.recommended_arbiter.as_ref().map(|a| a.slug.as_str()),
            Some("claude-fable-5-2")
        );
    }

    #[test]
    fn single_action_security_scan_on_svg_noun_does_not_false_split() {
        let router = SmartRouter::new();
        let connected: HashSet<String> = [
            "claude-fable-5-2",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "gemini-4-neon",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // "SVG" is merely the target being audited; there is only ONE action ("scan")!
        let plan = decompose_and_plan(
            &router,
            "s-nosplit",
            "Run a security vulnerability scan on the SVG chart parser",
            3_000,
            RoutingMode::Balanced,
            4.0,
            &HashSet::new(),
            Some(&connected),
            None,
        )
        .unwrap();

        assert!(
            !plan.is_multi_agent,
            "must not false-split: {}",
            plan.rationale
        );
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].routing.selected_model_slug, "claude-opus-5-5");
    }

    #[test]
    fn code_fences_with_numbered_comments_and_semicolons_are_never_split() {
        let prompt = "Write a simple Rust helper for:\n```rust\n// 1. first thing; then second thing\nfn demo() { let a = 1; let b = 2; }\n```";
        let clauses = extract_explicit_clauses(prompt);
        assert_eq!(
            clauses.len(),
            1,
            "code fences must never split: {clauses:?}"
        );
    }

    #[test]
    fn adjacent_same_model_steps_coalesce_and_single_connected_model_stays_atomic() {
        let router = SmartRouter::new();
        let only_sonnet: HashSet<String> = ["claude-sonnet-5-5".to_string()].into_iter().collect();

        let single_plan = decompose_and_plan(
            &router,
            "s-one",
            "1. Implement Dijkstra shortest path algorithm\n2. Draw an SVG chart\n3. Scan for SQL injection vulnerabilities",
            3_000,
            RoutingMode::Balanced,
            4.0,
            &HashSet::new(),
            Some(&only_sonnet),
            None,
        )
        .unwrap();
        assert!(!single_plan.is_multi_agent);
        assert_eq!(single_plan.steps.len(), 1);
        assert_eq!(
            single_plan.steps[0].routing.selected_model_slug,
            "claude-sonnet-5-5"
        );

        // Two simple coding bullets that both prefer Sonnet must coalesce into 1 Sonnet call!
        let full_fleet: HashSet<String> = [
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "gemini-4-neon",
            "claude-fable-5-2",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let coalesced_plan = decompose_and_plan(
            &router,
            "s-coalesce",
            "1. Write a simple helper snippet to trim strings\n2. Write a small utility getter for usernames",
            2_000,
            RoutingMode::Balanced,
            4.0,
            &HashSet::new(),
            Some(&full_fleet),
            None,
        )
        .unwrap();
        assert!(!coalesced_plan.is_multi_agent);
        assert_eq!(coalesced_plan.steps.len(), 1);
        assert_eq!(
            coalesced_plan.steps[0].routing.selected_model_slug,
            "claude-sonnet-5-5"
        );
    }

    #[test]
    fn relay_baton_preserves_interfaces_and_strictly_satisfies_token_budget() {
        let router = SmartRouter::new();
        let connected: HashSet<String> = ["claude-opus-5-5", "gemini-4-neon", "claude-fable-5-2"]
            .into_iter()
            .map(String::from)
            .collect();
        let plan = decompose_and_plan(
            &router,
            "s-baton",
            "1. Implement Dijkstra shortest path algorithm in src/graph.rs\n2. Draw an interactive SVG canvas visualization of the shortest path",
            4_000,
            RoutingMode::Balanced,
            4.0,
            &HashSet::new(),
            Some(&connected),
            None,
        )
        .unwrap();
        assert!(plan.is_multi_agent);

        let mut big_reply = String::from("Implemented shortest path in `src/graph.rs`:\n```rust\npub struct PathResult {\n    pub nodes: Vec<usize>,\n    pub cost: u64,\n}\npub fn dijkstra_shortest_path(adj: &[Vec<(usize, u64)>], start: usize, goal: usize) -> Option<PathResult> {\n");
        for i in 0..180 {
            big_reply.push_str(&format!("    let step_{i} = start + {i};\n"));
        }
        big_reply.push_str("    None\n}\n```\n");

        let relay1 = extract_completed_step_relay(
            1,
            2,
            &plan.steps[0].subtask.title,
            plan.steps[0].subtask.profile.category,
            &plan.steps[0].routing.selected_model_slug,
            &plan.steps[0].routing.selected_model_name,
            "High",
            &big_reply,
            Some("src/graph.rs"),
            Some(&["+pub struct PathResult".to_string()]),
            None,
        );
        assert!(relay1.touched_files.contains(&"src/graph.rs".to_string()));
        assert!(relay1.interface_skeleton.contains("pub struct PathResult"));
        assert!(relay1
            .interface_skeleton
            .contains("pub fn dijkstra_shortest_path"));

        let mut step2 = plan.steps[1].clone();
        step2.relay_token_budget = 900; // strict 900-token cap!
        let baton = compile_relay_baton(
            "Implement Dijkstra shortest path and draw an SVG visualization",
            &step2,
            2,
            std::slice::from_ref(&relay1),
            &[],
        );
        assert!(
            baton.budget_satisfied,
            "baton {} exceeded budget {}",
            baton.baton_tokens, baton.budget_limit
        );
        assert!(baton.contracts_preserved);
        assert!(baton.prompt_for_agent.contains("PathResult"));

        // A long task text reaches the step whole, and still leaves room for the upstream result.
        let objective = format!(
            "Draw the graph. {} LAST DETAIL",
            "Use blue nodes. ".repeat(600)
        );
        step2.subtask.objective = objective.clone();
        let long = compile_relay_baton("Draw it", &step2, 2, std::slice::from_ref(&relay1), &[]);
        assert!(long.prompt_for_agent.contains(&objective));
        assert!(long.prompt_for_agent.contains("PathResult"));
        assert!(long.budget_satisfied);
        assert!(baton.prompt_for_agent.contains("src/graph.rs"));
    }
}

#[cfg(test)]
mod comment_tests {
    use super::*;

    #[test]
    fn comments_are_answered_by_one_model() {
        let connected: HashSet<String> = ["claude-opus-5-5", "gemini-4-neon"]
            .into_iter()
            .map(String::from)
            .collect();
        let parts = "1. a.js, line 3\n> x\nWrite a fast Dijkstra shortest path algorithm\n\n2. b.css, line 4\n> y\nDraw an interactive SVG canvas chart\n\n3. c.rs, line 5\n> z\nAudit it for XSS vulnerabilities";
        let plan = |prompt: &str| {
            decompose_and_plan(
                &SmartRouter::new(),
                "s",
                prompt,
                4_000,
                RoutingMode::Balanced,
                4.0,
                &HashSet::new(),
                Some(&connected),
                None,
            )
            .expect("plan must succeed")
        };
        assert!(plan(parts).steps.len() > 1);
        let message = format!("{}\n\n{parts}", crate::comments::COMMENTS_HEAD);
        let one = plan(&message);
        assert_eq!((one.steps.len(), one.is_multi_agent), (1, false));
        assert_eq!(one.steps[0].subtask.objective, message);
    }
}
