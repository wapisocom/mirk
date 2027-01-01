//! A message that the page makes of comments at changed lines ("Changes" tab).
//!
//! It quotes code. Judged by all its words, `NODE_ENV === "production"` in a quoted line would ask for
//! an approval, and a quoted bug would choose the kind of work. So every rule that reads words reads
//! only the ones of the person.

use std::borrow::Cow;

/// The first line of such a message. `COMMENTS_HEAD` in apps/studio/public/app.js is the same text.
pub const COMMENTS_HEAD: &str =
    "Comments on the changes (if a line has moved, go by the quoted code):";

pub fn is_comments(prompt: &str) -> bool {
    prompt.trim_start().starts_with(COMMENTS_HEAD)
}

/// What the person wrote: without the first line, the quoted lines and the places above them. Any other
/// message is given back as it is.
pub fn own_words(prompt: &str) -> Cow<'_, str> {
    if !is_comments(prompt) {
        return Cow::Borrowed(prompt);
    }
    let lines: Vec<&str> = prompt.trim_start().lines().skip(1).collect();
    let is_quoted = |at: usize| lines.get(at).is_some_and(|line| line.starts_with('>'));
    // "2. src/app.js, line 42": the page writes a quoted line below each of them.
    let is_place = |at: usize| {
        lines[at].starts_with(|c: char| c.is_ascii_digit())
            && lines[at].contains(", line")
            && is_quoted(at + 1)
    };
    let own = (0..lines.len()).filter(|&at| !is_quoted(at) && !is_place(at));
    Cow::Owned(own.map(|at| lines[at]).collect::<Vec<_>>().join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_words_of_the_person_count() {
        let message = format!(
            "{COMMENTS_HEAD}\n\nThanks.\n\n1. src/a.rs, line 3\n> deploy to production\nWhy?\n\n\
             2. b c.rs, lines 4-9 before the change (deleted)\n> x\n>\n> [2 more lines]\nSee a.rs, line 3\n > so"
        );
        assert!(is_comments(&message) && is_comments(&format!("\n{message}")));
        assert_eq!(
            own_words(&message),
            "\nThanks.\n\nWhy?\n\nSee a.rs, line 3\n > so"
        );
        let other = "1. a.rs, line 3\n> x\nWhy?";
        assert!(!is_comments(other));
        assert_eq!(own_words(other), other);
    }
}
