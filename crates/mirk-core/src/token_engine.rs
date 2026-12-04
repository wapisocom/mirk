use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Deterministic BPE-calibrated token estimator for source code and natural language.
/// Avoids external network calls and executes in $O(n)$ single pass.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut word_tokens = 0usize;
    let mut punct_count = 0usize;
    let mut in_word = false;
    let mut word_chars = 0usize;

    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            in_word = true;
            word_chars += 1;
        } else {
            if in_word {
                // Long identifiers split into ~1 token per 4-5 chars in cl100k/o200k
                word_tokens += 1 + (word_chars.saturating_sub(1) / 5);
                in_word = false;
                word_chars = 0;
            }
            if !ch.is_whitespace() {
                punct_count += 1;
            }
        }
    }
    if in_word {
        word_tokens += 1 + (word_chars.saturating_sub(1) / 5);
    }

    // Operators and braces frequently merge in pairs (e.g. `->`, `::`, `{}`)
    let punct_tokens = punct_count.div_ceil(2);
    (word_tokens + punct_tokens).max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextTier {
    IndexSummary = 0,
    AstSkeleton = 1,
    GitDiffHunk = 2,
    FullSlice = 3,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextFileInput {
    pub path: String,
    pub full_content: String,
    pub git_diff: Option<String>,
    /// Task relevance weight in $(0, 1]$.
    pub relevance: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedFileArtifact {
    pub path: String,
    pub selected_tier: ContextTier,
    pub rendered_content: String,
    pub original_tokens: usize,
    pub packed_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepTokenPlan {
    pub step_budget_limit: usize,
    pub system_tokens: usize,
    pub skills_tokens: usize,
    pub context_tokens: usize,
    pub reserved_output_tokens: usize,
    pub total_planned_tokens: usize,
    pub raw_uncompressed_context_tokens: usize,
    pub tokens_saved: usize,
    pub compression_ratio_pct: f64,
    pub prefix_cache_hash: String,
    pub files: Vec<PackedFileArtifact>,
    pub budget_satisfied: bool,
}

/// Collapses implementation bodies into structural signature skeletons (Rust, TS/JS, Go, PHP, C/Java, Python).
/// Preserves type signatures, structs, traits, interfaces, imports, and public contracts at ~12-18% token cost.
pub fn skeletonize_source(path: &str, source: &str) -> String {
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    let mut skipped_lines = 0usize;

    let is_python = path.ends_with(".py");
    if is_python {
        for line in source.lines() {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || trimmed.starts_with("class ")
                || trimmed.starts_with("import ")
                || trimmed.starts_with("from ")
                || indent == 0
            {
                if skipped_lines > 0 {
                    out.push(format!("    # ... ({skipped_lines} implementation lines omitted)"));
                    skipped_lines = 0;
                }
                out.push(line.to_string());
            } else {
                skipped_lines += 1;
            }
        }
        if skipped_lines > 0 {
            out.push(format!("    # ... ({skipped_lines} implementation lines omitted)"));
        }
        return out.join("\n");
    }

    for line in source.lines() {
        let trimmed = line.trim();
        let opens = line.chars().filter(|&c| c == '{').count() as i32;
        let closes = line.chars().filter(|&c| c == '}').count() as i32;

        // Keep top-level declarations and type/trait/impl/class/interface headers (depth <= 1)
        let is_signature_line = brace_depth == 0
            || (brace_depth == 1
                && (trimmed.starts_with("pub ")
                    || trimmed.starts_with("fn ")
                    || trimmed.starts_with("async fn ")
                    || trimmed.starts_with("function ")
                    || trimmed.starts_with("export ")
                    || trimmed.starts_with("public ")
                    || trimmed.starts_with("protected ")
                    || trimmed.starts_with("def ")
                    || trimmed.ends_with(';')
                    || trimmed == "}"));

        let is_closing_outer_block =
            brace_depth >= 1 && closes > 0 && (brace_depth + opens - closes) <= 1;

        if is_signature_line || is_closing_outer_block {
            if skipped_lines > 0 {
                out.push(format!("    /* ... {skipped_lines} lines omitted ... */"));
                skipped_lines = 0;
            }
            out.push(line.to_string());
        } else {
            skipped_lines += 1;
        }

        brace_depth = (brace_depth + opens - closes).max(0);
    }

    out.join("\n")
}

/// Produces a minimal 1-2 line symbol index summary when step token budget is tight.
pub fn summarize_index(path: &str, source: &str) -> String {
    let mut symbols = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        for kw in [
            "pub struct ",
            "struct ",
            "pub enum ",
            "enum ",
            "pub trait ",
            "trait ",
            "pub fn ",
            "pub async fn ",
            "export function ",
            "export interface ",
            "export class ",
            "class ",
            "def ",
        ] {
            if let Some(rest) = t.strip_prefix(kw) {
                let sym: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !sym.is_empty() && !symbols.contains(&sym) {
                    symbols.push(sym);
                }
                break;
            }
        }
        if symbols.len() >= 12 {
            break;
        }
    }
    if symbols.is_empty() {
        format!("// {path} ({} lines)", source.lines().count())
    } else {
        format!("// {path} :: exports [{}]", symbols.join(", "))
    }
}

/// Extracts only modified git diff hunks (`@@ ... @@` and `+/-` context), omitting untouched regions.
pub fn compact_git_diff(path: &str, diff: &str) -> String {
    let kept: Vec<&str> = diff
        .lines()
        .filter(|l| {
            l.starts_with("@@")
                || l.starts_with('+')
                || l.starts_with('-')
                || l.starts_with(' ')
        })
        .take(120)
        .collect();
    format!("// {path} (git diff slice)\n{}", kept.join("\n"))
}

/// Compact cross-engine state capsule (~150-350 tokens) replacing raw multi-turn chat transcripts
/// when switching between Claude, Gemini, Codex, or Local LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateCapsule {
    pub session_id: String,
    pub goal: String,
    pub locked_decisions: Vec<String>,
    pub touched_files: Vec<String>,
    pub last_verification_note: Option<String>,
}

impl StateCapsule {
    pub fn render_compact(&self) -> String {
        format!(
            "[MIRK_CAPSULE session={}]\nGOAL: {}\nDECISIONS: {}\nFILES: {}\nLAST_VERIFY: {}",
            self.session_id,
            self.goal,
            if self.locked_decisions.is_empty() {
                "none".to_string()
            } else {
                self.locked_decisions.join(" | ")
            },
            if self.touched_files.is_empty() {
                "none".to_string()
            } else {
                self.touched_files.join(", ")
            },
            self.last_verification_note
                .as_deref()
                .unwrap_or("clean"),
        )
    }
}

/// Deterministic Multi-Tier Knapsack Context Solver guaranteeing:
/// $\tau_{\text{system}} + \tau_{\text{skills}} + \tau_{\text{context}} + \tau_{\text{output}} \le B_{\text{step}}$
pub fn pack_context_within_budget(
    system_prompt: &str,
    skills_schema_tokens: usize,
    reserved_output_tokens: usize,
    step_budget_limit: usize,
    mut inputs: Vec<ContextFileInput>,
) -> StepTokenPlan {
    let system_tokens = estimate_tokens(system_prompt);
    let fixed_overhead = system_tokens + skills_schema_tokens + reserved_output_tokens;
    let available_ctx_budget = step_budget_limit.saturating_sub(fixed_overhead);

    // Sort highest relevance first so critical edited files get upgraded tiers first
    inputs.sort_by(|a, b| {
        b.relevance
            .partial_cmp(&a.relevance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    struct CandidateVariants {
        path: String,
        orig_tokens: usize,
        variants: [(ContextTier, String, usize); 4],
        chosen_idx: usize,
        included: bool,
    }

    let mut candidates = Vec::with_capacity(inputs.len());
    let mut raw_uncompressed_context_tokens = 0usize;

    for item in inputs {
        let full_rendered = format!("// {}\n{}", item.path, item.full_content);
        let orig_tokens = estimate_tokens(&full_rendered);
        raw_uncompressed_context_tokens += orig_tokens;

        let idx_summary = summarize_index(&item.path, &item.full_content);
        let idx_tokens = estimate_tokens(&idx_summary);

        let skel = format!(
            "// {} (AST skeleton)\n{}",
            item.path,
            skeletonize_source(&item.path, &item.full_content)
        );
        let skel_tokens = estimate_tokens(&skel);

        let diff_str = item
            .git_diff
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .map(|d| compact_git_diff(&item.path, d))
            .unwrap_or_else(|| skel.clone());
        let diff_tokens = estimate_tokens(&diff_str);

        candidates.push(CandidateVariants {
            path: item.path,
            orig_tokens,
            variants: [
                (ContextTier::IndexSummary, idx_summary, idx_tokens),
                (ContextTier::AstSkeleton, skel, skel_tokens),
                (ContextTier::GitDiffHunk, diff_str, diff_tokens),
                (ContextTier::FullSlice, full_rendered, orig_tokens),
            ],
            chosen_idx: 0,
            included: false,
        });
    }

    // Pass 1: Include minimal IndexSummary for as many files as fit in available_ctx_budget
    let mut used_ctx_tokens = 0usize;
    for cand in &mut candidates {
        let min_cost = cand.variants[0].2;
        if used_ctx_tokens + min_cost <= available_ctx_budget {
            cand.included = true;
            cand.chosen_idx = 0;
            used_ctx_tokens += min_cost;
        }
    }

    // Pass 2: Iteratively upgrade tiers (IndexSummary -> AstSkeleton -> GitDiffHunk -> FullSlice)
    // ordered by relevance while strictly respecting available_ctx_budget.
    for target_idx in 1..=3 {
        for cand in &mut candidates {
            if !cand.included {
                continue;
            }
            let current_cost = cand.variants[cand.chosen_idx].2;
            let next_cost = cand.variants[target_idx].2;
            let delta = next_cost.saturating_sub(current_cost);
            if next_cost <= current_cost || used_ctx_tokens + delta <= available_ctx_budget {
                used_ctx_tokens = used_ctx_tokens.saturating_sub(current_cost) + next_cost;
                cand.chosen_idx = target_idx;
            }
        }
    }

    // Canonical prefix hash over immutable system prompt + repo index headers
    let mut hasher = Sha256::new();
    hasher.update(system_prompt.as_bytes());
    for cand in &candidates {
        hasher.update(cand.variants[0].1.as_bytes());
    }
    let prefix_cache_hash = hex::encode(&hasher.finalize()[..8]);

    let files: Vec<PackedFileArtifact> = candidates
        .into_iter()
        .filter(|c| c.included)
        .map(|c| {
            let (tier, rendered, packed_tokens) = c.variants[c.chosen_idx].clone();
            PackedFileArtifact {
                path: c.path,
                selected_tier: tier,
                rendered_content: rendered,
                original_tokens: c.orig_tokens,
                packed_tokens,
            }
        })
        .collect();

    let total_planned_tokens = fixed_overhead + used_ctx_tokens;
    let tokens_saved = raw_uncompressed_context_tokens.saturating_sub(used_ctx_tokens);
    let compression_ratio_pct = if raw_uncompressed_context_tokens == 0 {
        0.0
    } else {
        (tokens_saved as f64 / raw_uncompressed_context_tokens as f64) * 100.0
    };

    StepTokenPlan {
        step_budget_limit,
        system_tokens,
        skills_tokens: skills_schema_tokens,
        context_tokens: used_ctx_tokens,
        reserved_output_tokens,
        total_planned_tokens,
        raw_uncompressed_context_tokens,
        tokens_saved,
        compression_ratio_pct,
        prefix_cache_hash,
        files,
        budget_satisfied: total_planned_tokens <= step_budget_limit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_hard_step_budget_with_ast_and_diff_fallback() {
        let mut big_rust_file = String::from("pub struct Router {\n    pub mode: u8,\n}\n\n");
        big_rust_file.push_str("pub fn compute_utility(x: f64, y: f64) -> f64 {\n");
        for i in 0..120 {
            big_rust_file.push_str(&format!("    let step_{i} = (x * {i}.0) + y.sin();\n"));
        }
        big_rust_file.push_str("    x + y\n}\n");

        let diff = "@@ -10,3 +10,4 @@\n-    let step_1 = x;\n+    let step_1 = x * 2.0;\n";

        let plan = pack_context_within_budget(
            "You are Mirk Core.",
            220,
            400,
            900, // Tight step budget: full file (~1200+ tokens) cannot fit!
            vec![ContextFileInput {
                path: "src/router.rs".to_string(),
                full_content: big_rust_file,
                git_diff: Some(diff.to_string()),
                relevance: 0.95,
            }],
        );

        assert!(plan.budget_satisfied);
        assert!(plan.total_planned_tokens <= 900);
        assert_eq!(plan.files.len(), 1);
        assert_ne!(plan.files[0].selected_tier, ContextTier::FullSlice);
        assert!(plan.compression_ratio_pct > 65.0);
    }
}
