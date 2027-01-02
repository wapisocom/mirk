//! The text of the answers that are being written. It can be very long, and it changes several times a
//! second. So the event only says that there is more, and each page gets what it does not have yet.
//! One that reads slowly skips what it has missed.

use super::*;
use mirk_core::protocol::StreamChannel;

#[derive(Default)]
struct Texts {
    /// By session of the chat: the task and its whole text.
    all: HashMap<String, (String, Arc<str>)>,
    /// A session whose answer has ended. Its last words may still be on their way to a page, so they
    /// stay until the next answer ends.
    ended: Option<String>,
}

#[derive(Default)]
pub(crate) struct LiveTexts(Mutex<Texts>);

/// What one page has heard so far.
#[derive(Default)]
pub(crate) struct Heard {
    /// Session, task and text.
    last: Option<(String, String, Arc<str>)>,
    /// It can put a text together. All others get the whole text each time: a page from before this was
    /// possible stays open while Mirk is updated.
    joins: bool,
}

impl Heard {
    pub(crate) fn by(joins: bool) -> Self {
        Self { last: None, joins }
    }

    pub(crate) fn forget(&mut self) {
        self.last = None;
    }
}

impl LiveTexts {
    fn lock(&self) -> std::sync::MutexGuard<'_, Texts> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, session_id: &str, task_id: &str, text: String) {
        let mut texts = self.lock();
        texts.ended.take_if(|ended| ended == session_id);
        let text = (task_id.to_string(), Arc::from(text));
        texts.all.insert(session_id.to_string(), text);
    }

    /// Whether this is what the pages have been told.
    fn is(&self, session_id: &str, task_id: &str, text: &str) -> bool {
        let told = self.get(session_id);
        told.is_some_and(|(task, told)| task == task_id && *told == *text)
    }

    fn get(&self, session_id: &str) -> Option<(String, Arc<str>)> {
        self.lock().all.get(session_id).cloned()
    }

    pub(crate) fn end(&self, session_id: &str, task_id: &str) {
        let mut texts = self.lock();
        if texts
            .all
            .get(session_id)
            .is_none_or(|(task, _)| task != task_id)
        {
            return;
        }
        let before = texts.ended.replace(session_id.to_string());
        if let Some(before) = before.filter(|before| before != session_id) {
            texts.all.remove(&before);
        }
    }

    /// `event` as this page has to get it. `None`: it knows that already.
    pub(crate) fn for_page(
        &self,
        event: ServerWsEvent,
        heard: &mut Heard,
    ) -> Option<ServerWsEvent> {
        let ServerWsEvent::AgentStreamChunk {
            session_id,
            job_id,
            stream: stream @ StreamChannel::AssistantDraft,
            line,
            ..
        } = &event
        else {
            return Some(event);
        };
        if !line.is_empty() {
            heard.forget();
            return Some(event);
        }
        let (task, text) = self.get(session_id)?;
        if task != *job_id {
            return None;
        }
        let same = heard.last.as_ref().filter(|(session, task, _)| {
            (session.as_str(), task.as_str()) == (session_id.as_str(), job_id.as_str())
        });
        if same.is_some_and(|(_, _, old)| Arc::ptr_eq(old, &text) || *old == text) {
            return None;
        }
        let joined = same.filter(|_| heard.joins);
        let stays = joined.map_or(0, |(_, _, old)| common_start(old, &text));
        let (before, line) = text.split_at(stays);
        let chunk = ServerWsEvent::AgentStreamChunk {
            session_id: session_id.clone(),
            job_id: task.clone(),
            stream: *stream,
            line: line.to_string(),
            from: before.encode_utf16().count(),
        };
        heard.last = Some((session_id.clone(), task, Arc::clone(&text)));
        Some(chunk)
    }
}

/// How many bytes both begin with, without cutting a character.
fn common_start(a: &str, b: &str) -> usize {
    let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    (0..=same)
        .rev()
        .find(|at| b.is_char_boundary(*at))
        .unwrap_or(0)
}

impl AppState {
    /// `text`: all that the person has to see of the running answer now.
    pub(crate) fn tell_text(&self, session_id: &str, task_id: &str, text: String) {
        self.live_texts.set(session_id, task_id, text);
        let _ = self.events_tx.send(ServerWsEvent::AgentStreamChunk {
            session_id: session_id.to_string(),
            job_id: task_id.to_string(),
            stream: StreamChannel::AssistantDraft,
            line: String::new(),
            from: 0,
        });
    }

    /// The same for a text that may be known already.
    pub(crate) fn tell_changed_text(&self, session_id: &str, task_id: &str, text: String) {
        if !text.is_empty() && !self.live_texts.is(session_id, task_id, &text) {
            self.tell_text(session_id, task_id, text);
        }
    }

    /// The text that the last answer of this session has shown.
    pub fn live_text(&self, session_id: &str) -> Option<String> {
        let (_, text) = self.live_texts.get(session_id)?;
        Some(text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
    }

    /// What a page makes of the events, as app.js does it.
    struct Page {
        heard: Heard,
        text: Vec<u16>,
        received: usize,
    }

    impl Page {
        fn new() -> Self {
            Self {
                heard: Heard::by(true),
                text: Vec::new(),
                received: 0,
            }
        }

        fn hears(&mut self, state: &AppState, event: ServerWsEvent) -> bool {
            let Some(event) = state.live_texts.for_page(event, &mut self.heard) else {
                return false;
            };
            let ServerWsEvent::AgentStreamChunk { line, from, .. } = event else {
                panic!("{event:?}")
            };
            self.received += line.len();
            self.text.truncate(from);
            self.text.extend(line.encode_utf16());
            true
        }

        fn text(&self) -> String {
            String::from_utf16(&self.text).unwrap()
        }
    }

    #[test]
    fn a_page_gets_only_what_is_new_and_has_the_whole_text() {
        let state = state();
        let mut events = state.events_tx.subscribe();
        let mut page = Page::new();
        let long = "Çok uzun bir cevap 🙂. ".repeat(20_000);
        let texts = [
            long.clone(),
            format!("{long}One"),
            format!("{long}One and two"),
            // The last words change too, in the middle of a character.
            format!("{long}One and 🙂"),
            format!("{long}One and 🙃"),
            "Another beginning".to_string(),
            String::new(),
            "Again".to_string(),
        ];
        for text in &texts {
            state.tell_text("s", "t", text.clone());
            assert!(page.hears(&state, events.try_recv().unwrap()));
            assert_eq!(page.text(), *text);
        }
        assert!(page.received < long.len() + 200, "{}", page.received);
        // The next answer begins anew, also when it begins with the same words.
        state.tell_text("s", "t2", "Again and more".to_string());
        assert!(page.hears(&state, events.try_recv().unwrap()));
        assert_eq!(page.text(), "Again and more");
    }

    #[test]
    fn a_page_that_cannot_put_it_together_gets_the_whole_text() {
        let state = state();
        let mut events = state.events_tx.subscribe();
        let mut heard = Heard::by(false);
        for text in ["One", "One and two", "One and two"] {
            state.tell_text("s", "t", text.to_string());
        }
        let mut said = Vec::new();
        while let Ok(event) = events.try_recv() {
            let Some(event) = state.live_texts.for_page(event, &mut heard) else {
                continue;
            };
            let ServerWsEvent::AgentStreamChunk { line, from, .. } = event else {
                panic!("{event:?}")
            };
            said.push((line, from));
        }
        assert_eq!(said, [("One and two".to_string(), 0)]);
        state.tell_text("s", "t", "One and two, three".to_string());
        let event = state
            .live_texts
            .for_page(events.try_recv().unwrap(), &mut heard);
        let Some(ServerWsEvent::AgentStreamChunk { line, from, .. }) = event else {
            panic!("{event:?}")
        };
        assert_eq!((line.as_str(), from), ("One and two, three", 0));
    }

    #[test]
    fn a_slow_page_skips_what_it_has_missed_and_the_events_stay_small() {
        let state = state();
        let mut events = state.events_tx.subscribe();
        let mut text = "x".repeat(400_000);
        for n in 0..50 {
            text += &format!(" {n}");
            state.tell_text("s", "t", text.clone());
        }
        let mut page = Page::new();
        let mut told = 0;
        while let Ok(event) = events.try_recv() {
            let size = serde_json::to_string(&event).unwrap().len();
            assert!(size < 200, "{size}");
            told += usize::from(page.hears(&state, event));
        }
        assert_eq!((told, page.text()), (1, text));
    }

    #[test]
    fn the_text_of_an_answer_that_ended_does_not_stay_forever() {
        let state = state();
        let mut events = state.events_tx.subscribe();
        for chat in ["a", "b", "c"] {
            state.tell_text(chat, "t", format!("The end of {chat}"));
            state.live_texts.end(chat, "another task");
            state.live_texts.end(chat, "t");
            state.live_texts.end(chat, "t");
        }
        let left = |chat| state.live_text(chat);
        assert_eq!((left("a"), left("b")), (None, None));
        assert_eq!(left("c").as_deref(), Some("The end of c"));
        let mut page = Page::new();
        let heard: Vec<bool> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| page.hears(&state, event))
            .collect();
        assert_eq!(heard, [false, false, true]);
        // The chat goes on: its new answer must not go when another one ends.
        state.tell_text("c", "t2", "More".to_string());
        state.tell_text("a", "t3", "Short".to_string());
        state.live_texts.end("a", "t3");
        assert_eq!(left("c").as_deref(), Some("More"));
    }
}
