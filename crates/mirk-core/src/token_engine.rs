use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Safety margin applied on top of the raw heuristic estimate. The estimator is not a real
/// tokenizer, so `budget_satisfied` is only meaningful with headroom for under-counting.
pub const TOKEN_ESTIMATE_SAFETY_MARGIN: f64 = 1.10;

/// Characters that real BPE vocabularies split into (at least) one token per character:
/// CJK ideographs, kana, hangul and fullwidth forms.
fn is_wide_script(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x11FF      // Hangul Jamo
        | 0x2E80..=0x303F    // CJK radicals, punctuation
        | 0x3040..=0x30FF    // Hiragana, Katakana
        | 0x3100..=0x312F    // Bopomofo
        | 0x3130..=0x318F    // Hangul compatibility Jamo
        | 0x31F0..=0x31FF    // Katakana extensions
        | 0x3400..=0x4DBF    // CJK extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xAC00..=0xD7AF    // Hangul syllables
        | 0xF900..=0xFAFF    // CJK compatibility ideographs
        | 0xFF00..=0xFFEF    // Halfwidth / fullwidth forms
        | 0x20000..=0x2FA1F  // CJK extensions B-F, compatibility supplement
    )
}

fn word_token_cost(chars: usize, has_non_ascii: bool) -> usize {
    if chars >= 24 && !has_non_ascii {
        // Long unbroken runs (hex digests, base64, minified blobs) tokenize at ~3 chars/token.
        chars.div_ceil(3)
    } else if has_non_ascii {
        // Non-Latin / accented words (Cyrillic, Arabic, Turkish...) cost ~1 token per 2 chars.
        1 + chars.saturating_sub(1) / 2
    } else {
        // Long identifiers split into ~1 token per 4-5 chars in cl100k/o200k
        1 + chars.saturating_sub(1) / 5
    }
}

/// Deterministic BPE-calibrated token estimator for source code and natural language.
/// Avoids external network calls and executes in $O(n)$ single pass.
///
/// This is a conservative *heuristic*: CJK characters are counted individually (1.5 tokens each),
/// non-Latin words at ~2 chars/token, emoji/symbols at 2 tokens, and a
/// [`TOKEN_ESTIMATE_SAFETY_MARGIN`] is applied. Validate against the provider tokenizer when an
/// exact budget matters.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut word_tokens = 0usize;
    let mut punct_count = 0usize;
    let mut symbol_tokens = 0usize;
    let mut wide_chars = 0usize;
    let mut in_word = false;
    let mut word_chars = 0usize;
    let mut word_non_ascii = false;

    for ch in text.chars() {
        let wide = is_wide_script(ch);
        if !wide && (ch.is_alphanumeric() || ch == '_') {
            in_word = true;
            word_chars += 1;
            word_non_ascii |= !ch.is_ascii();
        } else {
            if in_word {
                word_tokens += word_token_cost(word_chars, word_non_ascii);
                in_word = false;
                word_chars = 0;
                word_non_ascii = false;
            }
            if wide {
                wide_chars += 1;
            } else if !ch.is_whitespace() {
                if ch.is_ascii() {
                    punct_count += 1;
                } else {
                    // Emoji, typographic symbols, etc. are multi-byte: ~2 tokens each.
                    symbol_tokens += 2;
                }
            }
        }
    }
    if in_word {
        word_tokens += word_token_cost(word_chars, word_non_ascii);
    }

    // Operators and braces frequently merge in pairs (e.g. `->`, `::`, `{}`)
    let punct_tokens = punct_count.div_ceil(2);
    let wide_tokens = (wide_chars * 3).div_ceil(2);
    let raw = word_tokens + punct_tokens + symbol_tokens + wide_tokens;
    (((raw as f64) * TOKEN_ESTIMATE_SAFETY_MARGIN).ceil() as usize).max(1)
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

/// Words that make a `{ ... }` block a *container* whose members are part of the public contract.
const CONTAINER_KEYWORDS: [&str; 14] = [
    "struct",
    "enum",
    "trait",
    "impl",
    "class",
    "interface",
    "mod",
    "namespace",
    "union",
    "extern",
    "module",
    "object",
    "record",
    "type",
];

const FUNCTION_KEYWORDS: [&str; 5] = ["fn", "function", "func", "def", "fun"];

const CONTROL_KEYWORDS: [&str; 10] = [
    "if", "else", "for", "while", "loop", "match", "switch", "try", "catch", "finally",
];

/// Decides whether the block opened after `header` is an implementation body that must collapse.
fn header_is_function_like(header: &str) -> bool {
    // Attributes, decorators and comment lines that precede the declaration are not part of it.
    let cleaned: String = header
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !(t.starts_with("#[")
                || t.starts_with("#![")
                || t.starts_with('@')
                || t.starts_with("//")
                || t.starts_with("/*")
                || t.starts_with('*'))
        })
        .collect::<Vec<_>>()
        .join(" ");
    let before_paren = cleaned.split('(').next().unwrap_or("");
    let words: Vec<&str> = before_paren
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    if words.iter().any(|w| FUNCTION_KEYWORDS.contains(w)) {
        return true;
    }
    if words.iter().any(|w| CONTAINER_KEYWORDS.contains(w)) {
        return false;
    }
    cleaned.contains('(')
        || cleaned.contains("=>")
        || words.first().is_some_and(|w| CONTROL_KEYWORDS.contains(w))
}

/// Collapses implementation bodies into structural signature skeletons (Rust, TS/JS, Go, PHP, C/Java, Python).
/// Preserves type signatures, structs, enums, traits, interfaces, imports, and public contracts.
///
/// Function-like bodies become `{ /* ... */ }`; containers (`impl`, `class`, `trait`, `struct`,
/// `enum`, `mod`, ...) keep their members. Braces inside strings, char literals and comments are
/// ignored, so the output stays brace-balanced and syntactically plausible.
pub fn skeletonize_source(path: &str, source: &str) -> String {
    if path.ends_with(".py") {
        return skeletonize_python(source);
    }
    let is_rust = path.ends_with(".rs");
    let chars: Vec<char> = source.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(source.len() / 2);
    let mut i = 0usize;
    let mut hdr_start = 0usize; // byte offset into `out` where the current declaration header starts
    let mut stack_depth = 0usize;
    let mut collapse_base: Option<usize> = None; // stack depth (after push) of the collapsed block
    let mut paren_depth = 0i32;

    // Emits chars[from..to] to `out` unless a collapsed block is being skipped.
    macro_rules! emit {
        ($from:expr, $to:expr) => {
            if collapse_base.is_none() {
                out.extend(&chars[$from..$to]);
            }
        };
    }

    while i < n {
        let c = chars[i];
        let next = chars.get(i + 1).copied();

        // ---- comments
        if c == '/' && next == Some('/') {
            let start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            emit!(start, i);
            continue;
        }
        if c == '/' && next == Some('*') {
            let start = i;
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else if is_rust && chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            emit!(start, i.min(n));
            continue;
        }

        // ---- rust raw strings: r"..", r#".."#, br#".."#
        if is_rust
            && (c == 'r' || (c == 'b' && next == Some('r')))
            && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'))
        {
            let mut j = i + if c == 'b' { 2 } else { 1 };
            let mut hashes = 0usize;
            while j < n && chars[j] == '#' {
                hashes += 1;
                j += 1;
            }
            if j < n && chars[j] == '"' {
                let start = i;
                j += 1;
                'raw: while j < n {
                    if chars[j] == '"' {
                        let mut k = 0usize;
                        while k < hashes && chars.get(j + 1 + k) == Some(&'#') {
                            k += 1;
                        }
                        if k == hashes {
                            j += 1 + hashes;
                            break 'raw;
                        }
                    }
                    j += 1;
                }
                i = j.min(n);
                emit!(start, i);
                continue;
            }
        }

        // ---- strings and char literals
        if c == '"' || c == '`' || c == '\'' {
            let start = i;
            if c == '\'' && is_rust {
                // Char literal ('x', '\n', '\u{..}') vs lifetime ('a).
                let end = if next == Some('\\') {
                    (i + 2..(i + 12).min(n)).find(|&k| chars[k] == '\'')
                } else if chars.get(i + 2) == Some(&'\'') {
                    Some(i + 2)
                } else {
                    None
                };
                match end {
                    Some(e) => i = e + 1,
                    None => i += 1, // lifetime tick
                }
                emit!(start, i);
                continue;
            }
            if c == '"' && chars.get(i + 1) == Some(&'"') && chars.get(i + 2) == Some(&'"') {
                // Triple-quoted text block (Java/Kotlin/Scala).
                i += 3;
                while i < n
                    && !(chars[i] == '"'
                        && chars.get(i + 1) == Some(&'"')
                        && chars.get(i + 2) == Some(&'"'))
                {
                    i += 1;
                }
                i = (i + 3).min(n);
                emit!(start, i);
                continue;
            }
            i += 1;
            let multiline = c == '`' || (c == '"' && is_rust);
            while i < n {
                if chars[i] == '\\' && c != '`' {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    i += 1;
                    break;
                }
                if chars[i] == '\n' && !multiline {
                    break;
                }
                i += 1;
            }
            i = i.min(n);
            emit!(start, i);
            continue;
        }

        // ---- structure
        match c {
            '(' | '[' => paren_depth += 1,
            ')' | ']' => paren_depth = (paren_depth - 1).max(0),
            ';' if collapse_base.is_none() && paren_depth == 0 => {
                out.push(c);
                i += 1;
                hdr_start = out.len();
                continue;
            }
            '{' => {
                if collapse_base.is_none() {
                    if header_is_function_like(&out[hdr_start.min(out.len())..]) {
                        out.push_str("{ /* ... */ }");
                        stack_depth += 1;
                        collapse_base = Some(stack_depth);
                    } else {
                        out.push('{');
                        stack_depth += 1;
                        hdr_start = out.len();
                    }
                } else {
                    stack_depth += 1;
                }
                i += 1;
                continue;
            }
            '}' => {
                if let Some(base) = collapse_base {
                    if stack_depth == base {
                        collapse_base = None;
                        hdr_start = out.len();
                    }
                    stack_depth = stack_depth.saturating_sub(1);
                } else {
                    stack_depth = stack_depth.saturating_sub(1);
                    out.push('}');
                    hdr_start = out.len();
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        emit!(i, i + 1);
        i += 1;
    }

    out
}

fn skeletonize_python(source: &str) -> String {
    let mut out = Vec::new();
    let mut skipped_lines = 0usize;
    for line in source.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with("def ")
            || trimmed.starts_with("async def ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("from ")
            || trimmed.starts_with('@')
            || indent == 0
        {
            if skipped_lines > 0 {
                out.push(format!(
                    "    # ... ({skipped_lines} implementation lines omitted)"
                ));
                skipped_lines = 0;
            }
            out.push(line.to_string());
        } else {
            skipped_lines += 1;
        }
    }
    if skipped_lines > 0 {
        out.push(format!(
            "    # ... ({skipped_lines} implementation lines omitted)"
        ));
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
            l.starts_with("@@") || l.starts_with('+') || l.starts_with('-') || l.starts_with(' ')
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
            self.last_verification_note.as_deref().unwrap_or("clean"),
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
    inputs.sort_by(|a, b| crate::router::cmp_desc(a.relevance, b.relevance));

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

    #[test]
    fn estimate_tokens_counts_cjk_per_character_with_margin() {
        let cjk: String = "漢".repeat(100);
        // >= 1 token per CJK char (was 20 before the fix).
        assert!(
            estimate_tokens(&cjk) >= 100,
            "got {}",
            estimate_tokens(&cjk)
        );
        let jp = "これはテストです".repeat(10);
        assert!(estimate_tokens(&jp) >= jp.chars().count());
        assert!(estimate_tokens("😀😀😀😀") >= 8);
        // Long hex/base64 blobs are not 1 token per 5 chars.
        let blob = "a1b2c3d4".repeat(16);
        assert!(estimate_tokens(&blob) >= blob.len() / 3);
        assert_eq!(estimate_tokens(""), 0);
        assert!(estimate_tokens("x") >= 1);
    }

    #[test]
    fn skeleton_collapses_function_bodies_but_keeps_signatures_and_types() {
        let src = r#"use std::fmt;

#[derive(Debug, Clone)]
pub enum Mode {
    Idle,
    Busy(u8),
}

pub struct Router {
    mode: u8,
    name: String,
}

impl Router {
    pub(crate) fn new() -> Self {
        let a = 1;
        let b = a + 1;
        Self { mode: b, name: "}{".into() }
    }

    const fn mode(&self) -> u8 {
        if self.mode > 1 { 1 } else { 0 }
    }
}

pub fn free(x: u8) -> u8 {
    let s = "unbalanced { in string";
    let c = '}';
    // comment with { brace
    x + 1
}
"#;
        let sk = skeletonize_source("src/lib.rs", src);
        // Types and signatures survive.
        for must in [
            "use std::fmt;",
            "#[derive(Debug, Clone)]",
            "Idle,",
            "Busy(u8),",
            "mode: u8,",
            "name: String,",
            "impl Router {",
            "pub(crate) fn new() -> Self { /* ... */ }",
            "const fn mode(&self) -> u8 { /* ... */ }",
            "pub fn free(x: u8) -> u8 { /* ... */ }",
        ] {
            assert!(sk.contains(must), "missing `{must}` in:\n{sk}");
        }
        // Bodies are gone.
        for gone in ["let a = 1", "a + 1", "unbalanced", "x + 1", "comment with"] {
            assert!(!sk.contains(gone), "leaked `{gone}` in:\n{sk}");
        }
        // Output stays brace-balanced.
        assert_eq!(sk.matches('{').count(), sk.matches('}').count(), "{sk}");
    }

    #[test]
    fn skeleton_handles_typescript_classes_and_arrow_functions() {
        let src = "export class A {\n  private x = 1;\n  run(a: string): void {\n    const t = `}{`;\n    this.x++;\n  }\n}\nexport const f = (a: number) => {\n  return a + 1;\n};\n";
        let sk = skeletonize_source("a.ts", src);
        assert!(sk.contains("export class A {"));
        assert!(sk.contains("private x = 1;"));
        assert!(sk.contains("run(a: string): void { /* ... */ }"));
        assert!(sk.contains("=> { /* ... */ };"));
        assert!(!sk.contains("this.x++"));
        assert_eq!(sk.matches('{').count(), sk.matches('}').count());
    }

    #[test]
    fn skeleton_python_keeps_decorators_and_defs() {
        let src = "import os\n\nclass A:\n    @property\n    def x(self):\n        return 1\n";
        let sk = skeletonize_source("a.py", src);
        assert!(sk.contains("@property"));
        assert!(sk.contains("def x(self):"));
        assert!(!sk.contains("return 1"));
    }
}
