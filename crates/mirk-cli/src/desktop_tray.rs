//! The icon next to the clock, its menu, and what the person has chosen there.

use crate::{brand_icon, DesktopCmd};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tao::event_loop::EventLoopProxy;
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    /// Closing the window quits Mirk unless the person decided otherwise.
    pub keep_running: bool,
    /// Windows tells when a chat is done or needs the person.
    pub notices: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            keep_running: false,
            notices: true,
        }
    }
}

/// The icon disappears when this is dropped.
pub struct Tray {
    _icon: TrayIcon,
    keep_running: CheckMenuItem,
    notices: CheckMenuItem,
}

impl Tray {
    /// Must be called on the thread of the event loop, once it runs.
    pub fn new(proxy: &EventLoopProxy<DesktopCmd>, chosen: Choices) -> anyhow::Result<Self> {
        let keep = CheckMenuItem::with_id(
            "keep",
            "Keep running when I close the window",
            true,
            chosen.keep_running,
            None,
        );
        let notices = CheckMenuItem::with_id(
            "notices",
            "Tell me when a chat is done or needs me",
            true,
            chosen.notices,
            None,
        );
        let menu = Menu::with_items(&[
            &MenuItem::with_id("open", "Open Mirk", true, None),
            &MenuItem::with_id("new_chat", "New chat", true, None),
            &PredefinedMenuItem::separator(),
            &notices,
            &keep,
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id("quit", "Quit Mirk", true, None),
        ])?;

        let on_click = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = on_click.send_event(DesktopCmd::Open);
            }
        }));
        let on_choice = proxy.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some(cmd) = menu_command(event.id().as_ref()) {
                let _ = on_choice.send_event(cmd);
            }
        })));

        // Without a size Windows picks the one that fits the taskbar.
        let icon = Icon::from_resource(1, None)
            .or_else(|_| Icon::from_rgba(brand_icon::mark_rgba(32), 32, 32))?;
        let tray = TrayIconBuilder::new()
            .with_id("mirk")
            .with_tooltip("Mirk Studio")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(icon)
            .build()?;
        Ok(Self {
            _icon: tray,
            keep_running: keep,
            notices,
        })
    }

    pub fn choices(&self) -> Choices {
        Choices {
            keep_running: self.keep_running.is_checked(),
            notices: self.notices.is_checked(),
        }
    }
}

fn menu_command(id: &str) -> Option<DesktopCmd> {
    match id {
        "open" => Some(DesktopCmd::Open),
        "new_chat" => Some(DesktopCmd::NewChat),
        "keep" | "notices" => Some(DesktopCmd::ChoicesChanged),
        "quit" => Some(DesktopCmd::Quit),
        _ => None,
    }
}

fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("studio-window.json")
}

pub fn load_choices(data_dir: &Path) -> Choices {
    let raw = std::fs::read(settings_path(data_dir)).unwrap_or_default();
    serde_json::from_slice(&raw).unwrap_or_default()
}

pub fn save_choices(data_dir: &Path, chosen: Choices) -> std::io::Result<()> {
    std::fs::write(
        settings_path(data_dir),
        serde_json::json!(chosen).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_quits_until_the_person_chooses_otherwise() {
        let dir = std::env::temp_dir().join(format!("mirk-tray-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let usual = Choices {
            keep_running: false,
            notices: true,
        };
        assert_eq!(load_choices(&dir), usual);
        for (keep_running, notices) in [(true, false), (true, true), (false, false)] {
            let chosen = Choices {
                keep_running,
                notices,
            };
            save_choices(&dir, chosen).unwrap();
            assert_eq!(load_choices(&dir), chosen);
        }
        // As versions before 0.9.0 wrote it.
        std::fs::write(settings_path(&dir), r#"{"keep_running":true}"#).unwrap();
        let old = Choices {
            keep_running: true,
            ..usual
        };
        assert_eq!(load_choices(&dir), old);
        std::fs::write(settings_path(&dir), "not json").unwrap();
        assert_eq!(load_choices(&dir), usual);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_menu_entry_does_something() {
        assert!(matches!(menu_command("open"), Some(DesktopCmd::Open)));
        assert!(matches!(
            menu_command("new_chat"),
            Some(DesktopCmd::NewChat)
        ));
        for choice in ["keep", "notices"] {
            assert!(matches!(
                menu_command(choice),
                Some(DesktopCmd::ChoicesChanged)
            ));
        }
        assert!(matches!(menu_command("quit"), Some(DesktopCmd::Quit)));
        assert!(menu_command("other").is_none());
    }
}
