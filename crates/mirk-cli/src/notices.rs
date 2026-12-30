//! Windows shows that a chat is done or asks something while the person is in another window. A click
//! opens that chat. A notice names the chat and perhaps a command, never what was said in the chat.

use crate::DesktopCmd;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tao::event_loop::EventLoopProxy;
use windows::core::{Result, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};

const PICTURE: &[u8] = include_bytes!("../../../packaging/msix/Assets/Square150x150Logo.png");
/// Windows takes no longer name for a notice.
const MAX_TAG: usize = 64;
const MAX_LINE: usize = 200;

/// Something happened in a chat.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct News {
    /// The id of the chat.
    pub chat: String,
    pub title: String,
    pub text: String,
}

/// What the page tells after `win:news:`.
pub fn parse(json: &str) -> Option<News> {
    let news: News = serde_json::from_str(json).ok()?;
    let is_id = |id: &str| {
        let mut all = id.bytes();
        !id.is_empty()
            && id.len() <= 200
            && all.all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    is_id(&news.chat).then_some(news)
}

/// The name under which Windows lists the notices, and the picture it shows with them.
#[derive(Clone)]
pub struct Sender {
    pub app_id: &'static str,
    /// The package of the Store brings its own name.
    pub is_packaged: bool,
    pub picture: PathBuf,
}

/// The notices that Windows shows. A click arrives only as long as they are kept here.
pub struct Notices {
    sender: Sender,
    proxy: EventLoopProxy<DesktopCmd>,
    notifier: Option<ToastNotifier>,
    shown: HashMap<String, ToastNotification>,
}

impl Notices {
    pub fn new(sender: Sender, proxy: EventLoopProxy<DesktopCmd>) -> Self {
        Self {
            sender,
            proxy,
            notifier: None,
            shown: HashMap::new(),
        }
    }

    /// Shows the news in the place of older ones about the same chat.
    pub fn show(&mut self, news: &News) -> Result<()> {
        if self.notifier.is_none() {
            self.notifier = Some(self.sender.introduce()?);
        }
        let content = XmlDocument::new()?;
        content.LoadXml(&HSTRING::from(content_of(news)))?;
        let notice = ToastNotification::CreateToastNotification(&content)?;
        notice.SetTag(&HSTRING::from(tag_of(&news.chat)))?;
        let _ = notice.SetExpiresOnReboot(true);
        let (proxy, chat) = (self.proxy.clone(), news.chat.clone());
        notice.Activated(&TypedEventHandler::new(move |_, _| {
            let _ = proxy.send_event(DesktopCmd::OpenChat(chat.clone()));
            Ok(())
        }))?;
        if let Some(notifier) = &self.notifier {
            notifier.Show(&notice)?;
        }
        self.shown.insert(news.chat.clone(), notice);
        Ok(())
    }

    /// The person is here, or Mirk ends: a click would lead nowhere then.
    pub fn clear(&mut self) {
        if !self.shown.is_empty() {
            self.shown.clear();
            let _ = self.sender.take_away();
        }
    }
}

impl Sender {
    /// Takes away what Windows still lists, also from a Mirk that ended without doing it: a click
    /// on such a notice opens nothing.
    pub fn take_away(&self) -> Result<()> {
        let history = ToastNotificationManager::History()?;
        if self.is_packaged {
            return history.Clear();
        }
        history.ClearWithId(&HSTRING::from(self.app_id))
    }

    fn introduce(&self) -> Result<ToastNotifier> {
        if self.is_packaged {
            return ToastNotificationManager::CreateToastNotifier();
        }
        // Without it the notice comes all the same, only under a technical name.
        let _ = self.register();
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(self.app_id))
    }

    fn register(&self) -> std::io::Result<()> {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        write_picture(&self.picture)?;
        let path = format!(r"Software\Classes\AppUserModelId\{}", self.app_id);
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(path)?;
        key.set_value("DisplayName", &"Mirk")?;
        key.set_value("IconUri", &self.picture.as_os_str())
    }
}

fn write_picture(path: &Path) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|old| old == PICTURE) {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, PICTURE)
}

fn tag_of(chat: &str) -> &str {
    &chat[chat.len().saturating_sub(MAX_TAG)..]
}

fn content_of(news: &News) -> String {
    let (title, text) = (plain(&news.title), plain(&news.text));
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text hint-maxLines=\"1\">{title}</text>\
         <text>{text}</text></binding></visual></toast>"
    )
}

/// One line as XML has to spell it.
fn plain(text: &str) -> String {
    let line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut safe = String::new();
    for c in line.chars().filter(|c| !c.is_control()).take(MAX_LINE) {
        match c {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            '"' => safe.push_str("&quot;"),
            '\u{fffe}' | '\u{ffff}' => {}
            _ => safe.push(c),
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;

    fn news(title: &str) -> News {
        News {
            chat: "th-1".to_string(),
            title: title.to_string(),
            text: "Finished".to_string(),
        }
    }

    #[test]
    fn only_complete_news_about_a_chat_count() {
        let told = r#"{"chat":"th-1","title":"Shop","text":"Finished"}"#;
        assert_eq!(parse(told), Some(news("Shop")));
        for wrong in [
            "",
            "{}",
            r#"{"chat":"","title":"a","text":"b"}"#,
            r#"{"chat":"th-1\")","title":"a","text":"b"}"#,
        ] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
    }

    /// Windows shows nothing at all when the text is no XML.
    #[test]
    fn every_title_gives_valid_xml() {
        for title in [
            "Fix <b> & \"quotes\"",
            "Ünlü 🛒 \u{7}\u{0}\u{ffff}",
            "a\nb",
            &"&".repeat(5000),
        ] {
            let content = XmlDocument::new().unwrap();
            content
                .LoadXml(&HSTRING::from(content_of(&news(title))))
                .unwrap();
            let texts = content
                .GetElementsByTagName(&HSTRING::from("text"))
                .unwrap();
            assert_eq!(texts.Length().unwrap(), 2);
        }
        let content = content_of(&news("a\n <b> &"));
        assert!(content.contains(">a &lt;b&gt; &amp;</text>"), "{content}");
    }

    #[test]
    fn a_long_name_keeps_its_own_end() {
        assert_eq!(tag_of("th-1"), "th-1");
        let long = format!("{}-end", "x".repeat(100));
        assert_eq!(tag_of(&long).len(), MAX_TAG);
        assert!(tag_of(&long).ends_with("-end"));
    }
}
