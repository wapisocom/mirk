//! What the tools tell about their single steps, clean and in one form.

use super::claude::words::{cut, short_path};
use crate::session_importer::plain;
use mirk_core::steps::{StepKind, StepState};
use std::path::{Component, Path};

const MAX_TITLE: usize = 2_000;
/// The characters of an output that are kept: this much of its beginning, and the rest of its end.
const MAX_OUTPUT: usize = 8_000;
const HEAD: usize = 2_000;
/// More than this is not even read, in bytes.
const MAX_RAW: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepWhat {
    pub kind: StepKind,
    pub title: String,
    pub path: Option<String>,
}

/// News of one step. The same `id` is the same step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepNews {
    pub id: String,
    /// The `id` of the helper that does it.
    pub parent: Option<String>,
    /// `None`: as it was. News of a step that nobody has named are left out.
    pub what: Option<StepWhat>,
    pub state: StepState,
    pub exit_code: Option<i32>,
    pub output: Option<String>,
}

impl StepWhat {
    pub fn new(kind: StepKind, title: &str) -> Self {
        Self {
            kind,
            title: cut(&plain(title.trim()), MAX_TITLE),
            path: None,
        }
    }

    pub(crate) fn on_file(kind: StepKind, path: &str, project: &Path) -> Self {
        let short = short_path(path, project);
        let begin = Path::new(&short).components().next();
        let is_inside = matches!(begin, Some(Component::Normal(_)));
        let changes = matches!(kind, StepKind::Edit | StepKind::Delete);
        Self {
            path: (is_inside && changes).then(|| plain(&short.replace('\\', "/"))),
            ..Self::new(kind, &short)
        }
    }
}

impl StepNews {
    pub(crate) fn begins(id: &str, parent: Option<&str>, what: StepWhat) -> Self {
        Self {
            parent: parent.map(str::to_string),
            what: Some(what),
            ..Self::ends(id, StepState::Running, None, "")
        }
    }

    pub(crate) fn ends(id: &str, state: StepState, exit_code: Option<i32>, output: &str) -> Self {
        Self {
            id: id.to_string(),
            parent: None,
            what: None,
            state,
            exit_code,
            output: shown_output(output),
        }
    }
}

/// What a step printed, clean and not too long. `None`: nothing.
fn shown_output(raw: &str) -> Option<String> {
    let mut from = raw.len().saturating_sub(MAX_RAW);
    while !raw.is_char_boundary(from) {
        from += 1;
    }
    let mut kept = &raw[from..];
    // The beginning of a private key was cut away, and without it nobody would know the rest.
    if let (true, Some(end)) = (from > 0, kept.find("-----END ")) {
        if kept.find("-----BEGIN ").is_none_or(|begin| begin > end) {
            kept = kept[end..].split_once('\n').map_or("", |(_, rest)| rest);
        }
    }
    // First clean, then cut: half of a secret would not be recognized.
    let text = plain(&last_states(kept));
    let text = text.trim_end();
    if text.trim().is_empty() {
        return None;
    }
    let long = text.chars().count();
    if long <= MAX_OUTPUT && from == 0 {
        return Some(text.to_string());
    }
    let tail = long.saturating_sub(MAX_OUTPUT - HEAD);
    let (head, left_out) = match from {
        0 => (HEAD, format!("{} characters are", tail - HEAD)),
        _ => (0, "The beginning is".to_string()),
    };
    let head: String = text.chars().take(head).collect();
    // The end says what went wrong.
    let tail: String = text.chars().skip(tail).collect();
    let text = format!("{head}\n… ({left_out} left out) …\n{tail}");
    Some(text.trim_start().to_string())
}

/// A progress bar writes over its own line, and only its last state counts.
fn last_states(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let last = |line: &str| {
        let line = line.trim_end_matches('\r');
        line.rsplit('\r').next().unwrap_or_default().to_string()
    };
    text.split('\n').map(last).collect::<Vec<_>>().join("\n")
}

/// The news of steps among `events`, one short line each, for the tests of the tools:
/// `id<parent kind "title" state code "output"`, without what is not there.
#[cfg(test)]
pub(super) fn told_steps(events: &[super::AgentEvent]) -> Vec<String> {
    let line = |event: &super::AgentEvent| {
        let super::AgentEvent::Step(news) = event else {
            return None;
        };
        let parent = news.parent.iter().map(|parent| format!("<{parent}"));
        let what = news.what.iter().map(|what| {
            let path = what.path.iter().map(|path| format!(" at {path}"));
            let path = path.collect::<String>();
            format!(" {:?} {:?}{path}", what.kind, what.title)
        });
        let code = news.exit_code.iter().map(|code| format!(" {code}"));
        let output = news.output.iter().map(|output| format!(" {output:?}"));
        Some(format!(
            "{}{}{} {:?}{}{}",
            news.id,
            parent.collect::<String>(),
            what.collect::<String>(),
            news.state,
            code.collect::<String>(),
            output.collect::<String>()
        ))
    };
    events.iter().filter_map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

    #[test]
    fn a_secret_in_an_output_is_hidden_before_it_is_cut() {
        // The cut goes through the middle of the secret.
        let before = "a".repeat(HEAD - 20);
        let raw = format!("{before} {SECRET} {}", "b ".repeat(MAX_OUTPUT));
        let shown = shown_output(&raw).unwrap();
        assert!(!shown.contains("ghp_"), "{}", &shown[HEAD - 40..HEAD + 60]);
        assert!(shown.chars().count() < MAX_OUTPUT + 100);
    }

    #[test]
    fn a_key_whose_beginning_was_cut_away_is_not_shown() {
        let body = "MIIEabcdefghijklmnop0123456789AB\n".repeat(MAX_RAW / 20);
        let raw =
            format!("-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\nall done\n");
        let shown = shown_output(&raw).unwrap();
        assert_eq!(shown, "… (The beginning is left out) …\nall done");
    }

    #[test]
    fn a_long_output_keeps_its_beginning_and_its_end() {
        let raw = format!("begin {} end", "ş".repeat(MAX_OUTPUT * 2));
        let shown = shown_output(&raw).unwrap();
        assert!(shown.starts_with("begin ş") && shown.ends_with("ş end"));
        let left_out = MAX_OUTPUT * 2 + 10 - MAX_OUTPUT;
        let note = format!("\n… ({left_out} characters are left out) …\n");
        assert!(shown.contains(&note), "{note}");
        assert_eq!(shown.chars().count(), MAX_OUTPUT + note.chars().count());
        assert_eq!(
            shown_output(&"x".repeat(MAX_OUTPUT)).unwrap().len(),
            MAX_OUTPUT
        );
        assert_eq!(shown_output(" \n\t\n"), None);
    }

    #[test]
    fn a_progress_bar_shows_its_last_state() {
        let raw = "get\r\n10%\r55%\r100%\r\n\u{1b}[32mdone\u{1b}[0m\r\n";
        assert_eq!(shown_output(raw).as_deref(), Some("get\n100%\ndone"));
    }

    #[test]
    fn a_path_is_named_as_git_names_it() {
        let project = std::env::temp_dir().join("p");
        let on = |kind, path: &Path| StepWhat::on_file(kind, &path.display().to_string(), &project);
        let inside = on(StepKind::Edit, &project.join("src").join("ş.rs"));
        assert_eq!(inside.path.as_deref(), Some("src/ş.rs"));
        assert_eq!(on(StepKind::Read, &project.join("a.rs")).path, None);
        let outside = project.with_file_name("other").join("a.rs");
        let outside = on(StepKind::Edit, &outside);
        assert_eq!(outside.path, None);
        assert!(outside.title.ends_with("a.rs") && outside.title.contains("other"));
        assert_eq!(on(StepKind::Delete, Path::new("../a.rs")).path, None);
        // Another computer has other paths than this one.
        let far = StepWhat::on_file(
            StepKind::Edit,
            "/work/shop/src/a.rs",
            Path::new("/work/shop"),
        );
        assert_eq!(far.path.as_deref(), Some("src/a.rs"));
    }
}
