//! Checks the internal arbiter runs on a finished chat turn when no judge model reviewed it.
//!
//! These look at what the turn produced (reply text, changed-file preview, touched paths); they
//! do not judge whether the reply is correct.

use mirk_bridge::redact_sensitive_text;
use std::path::{Component, Path};

/// Returns one finding per safety or path-hygiene problem in the turn output; empty when clean.
pub fn output_hygiene_findings(
    reply: &str,
    diff_lines: &[String],
    touched_paths: &[String],
    working_dir: &str,
) -> Vec<String> {
    let mut findings = Vec::new();
    if reply.trim().is_empty() {
        findings.push("The provider returned an empty reply.".to_string());
    }
    if redact_sensitive_text(reply) != reply {
        findings.push("The reply contains text that looks like a credential or secret.".into());
    }
    // Diff previews are redacted when captured, so a redaction marker on an added line means the
    // agent wrote a secret into a file.
    if diff_lines
        .iter()
        .any(|l| l.starts_with('+') && !l.starts_with("+++") && l.contains("[REDACTED_"))
    {
        findings.push("A changed file adds what looks like a credential or secret.".into());
    }
    for path in touched_paths {
        if !path_stays_inside(path, working_dir) {
            findings.push(format!(
                "Touched path `{path}` is outside the working directory."
            ));
        }
    }
    findings
}

/// `true` when `path` (relative to `working_dir`, or absolute) cannot leave `working_dir`.
fn path_stays_inside(path: &str, working_dir: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "workspace" {
        return true;
    }
    let normalized = trimmed.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let windows_absolute = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if windows_absolute || normalized.starts_with('/') {
        let root = working_dir.replace('\\', "/");
        let root = root.trim_end_matches('/');
        let lower = |s: &str| {
            if windows_absolute {
                s.to_ascii_lowercase()
            } else {
                s.to_string()
            }
        };
        let (candidate, root) = (lower(&normalized), lower(root));
        return !root.is_empty()
            && (candidate == root || candidate.starts_with(&format!("{root}/")))
            && !has_parent_component(&candidate[root.len()..]);
    }
    !has_parent_component(&normalized)
}

fn has_parent_component(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/home/dev/project";

    #[test]
    fn clean_turn_has_no_findings() {
        let diff = vec!["+fn main() {}".to_string(), " context".to_string()];
        let paths = vec![
            "src/main.rs".to_string(),
            "/home/dev/project/Cargo.toml".into(),
        ];
        assert!(output_hygiene_findings("Done.", &diff, &paths, ROOT).is_empty());
    }

    #[test]
    fn flags_empty_reply_and_leaked_secret() {
        let empty = output_hygiene_findings("   ", &[], &[], ROOT);
        assert_eq!(empty.len(), 1);
        assert!(empty[0].contains("empty reply"));

        let leak = output_hygiene_findings(
            "Use this key: ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            &[],
            &[],
            ROOT,
        );
        assert!(leak.iter().any(|f| f.contains("credential")));
    }

    #[test]
    fn flags_secret_added_to_a_file_but_not_removed_or_context_lines() {
        let added = vec!["+API_KEY=[REDACTED_SECRET]".to_string()];
        assert_eq!(output_hygiene_findings("ok", &added, &[], ROOT).len(), 1);

        let removed = vec![
            "-API_KEY=[REDACTED_SECRET]".to_string(),
            " token = [REDACTED_SECRET]".to_string(),
        ];
        assert!(output_hygiene_findings("ok", &removed, &[], ROOT).is_empty());
    }

    #[test]
    fn flags_paths_that_escape_the_working_directory() {
        for bad in [
            "../other/file.rs",
            "src/../../etc/passwd",
            "/etc/passwd",
            "/home/dev/project-evil/x.rs",
            "/home/dev/project/../secrets",
            "C:\\Windows\\system.ini",
        ] {
            let findings = output_hygiene_findings("ok", &[], &[bad.to_string()], ROOT);
            assert_eq!(findings.len(), 1, "{bad} should be flagged");
        }
        for good in [
            "src/lib.rs",
            "./README.md",
            "/home/dev/project",
            "workspace",
        ] {
            assert!(
                output_hygiene_findings("ok", &[], &[good.to_string()], ROOT).is_empty(),
                "{good} should pass"
            );
        }
    }

    #[test]
    fn windows_paths_inside_the_project_pass() {
        let paths = vec!["c:\\Users\\dev\\proj\\src\\main.rs".to_string()];
        assert!(output_hygiene_findings("ok", &[], &paths, "C:\\Users\\dev\\proj").is_empty());
    }
}
