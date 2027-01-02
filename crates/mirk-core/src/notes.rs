//! Notes that Mirk itself writes into a chat. They stand there like answers; only the beginning of
//! their id tells them apart.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// A message waits for the person's approval.
    Gate,
    /// Why there is no answer.
    Error,
    /// The summary that stands for everything before it.
    Compact,
    /// Mirk wrote files in the project, e.g. to restore them.
    Files,
}

const BEGINNINGS: [(&str, Note); 4] = [
    ("gate-", Note::Gate),
    ("error-", Note::Error),
    ("compact-", Note::Compact),
    (Note::FILES, Note::Files),
];

impl Note {
    pub const FILES: &'static str = "restore-";

    /// `None`: a message of the person or a real answer.
    pub fn of(message_id: &str) -> Option<Self> {
        let known = BEGINNINGS
            .iter()
            .find(|(start, _)| message_id.starts_with(start));
        known.map(|(_, note)| *note)
    }

    /// Whether an agent reads the message as a part of the conversation. The others are only for the
    /// person.
    pub fn is_talk(message_id: &str) -> bool {
        !matches!(Self::of(message_id), Some(Self::Gate | Self::Error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_beginning_of_the_id_counts() {
        let of = |id| (Note::of(id), Note::is_talk(id));
        assert_eq!(of("gate-t1"), (Some(Note::Gate), false));
        assert_eq!(of("error-restart-t1"), (Some(Note::Error), false));
        assert_eq!(of("compact-c1"), (Some(Note::Compact), true));
        assert_eq!(of("restore-9f"), (Some(Note::Files), true));
        for id in ["user-t1", "m-1", "user-error-1", ""] {
            assert_eq!(of(id), (None, true), "{id}");
        }
    }
}
