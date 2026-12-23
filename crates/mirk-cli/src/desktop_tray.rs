//! The icon next to the clock, its menu, and whether closing the window keeps Mirk running.

use crate::{brand_icon, DesktopCmd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tao::event_loop::EventLoopProxy;
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

/// The icon disappears when this is dropped.
pub struct Tray {
    _icon: TrayIcon,
    keep_running: CheckMenuItem,
}

impl Tray {
    /// Must be called on the thread of the event loop, once it runs.
    pub fn new(proxy: &EventLoopProxy<DesktopCmd>, keep_running: bool) -> anyhow::Result<Self> {
        let keep = CheckMenuItem::with_id(
            "keep",
            "Keep running when I close the window",
            true,
            keep_running,
            None,
        );
        let menu = Menu::with_items(&[
            &MenuItem::with_id("open", "Open Mirk", true, None),
            &MenuItem::with_id("new_chat", "New chat", true, None),
            &PredefinedMenuItem::separator(),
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
        })
    }

    pub fn keep_running(&self) -> bool {
        self.keep_running.is_checked()
    }
}

fn menu_command(id: &str) -> Option<DesktopCmd> {
    match id {
        "open" => Some(DesktopCmd::Open),
        "new_chat" => Some(DesktopCmd::NewChat),
        "keep" => Some(DesktopCmd::KeepRunningChanged),
        "quit" => Some(DesktopCmd::Quit),
        _ => None,
    }
}

fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("studio-window.json")
}

/// The saved choice. Closing the window quits Mirk unless the person decided otherwise.
pub fn load_keep_running(data_dir: &Path) -> bool {
    std::fs::read(settings_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|settings| settings["keep_running"].as_bool())
        .unwrap_or(false)
}

pub fn save_keep_running(data_dir: &Path, keep_running: bool) -> std::io::Result<()> {
    let settings = serde_json::json!({ "keep_running": keep_running });
    std::fs::write(settings_path(data_dir), settings.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_quits_until_the_person_chooses_otherwise() {
        let dir = std::env::temp_dir().join(format!("mirk-tray-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!load_keep_running(&dir));
        save_keep_running(&dir, true).unwrap();
        assert!(load_keep_running(&dir));
        save_keep_running(&dir, false).unwrap();
        assert!(!load_keep_running(&dir));
        std::fs::write(settings_path(&dir), "not json").unwrap();
        assert!(!load_keep_running(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_menu_entry_does_something() {
        assert!(matches!(menu_command("open"), Some(DesktopCmd::Open)));
        assert!(matches!(
            menu_command("new_chat"),
            Some(DesktopCmd::NewChat)
        ));
        assert!(matches!(
            menu_command("keep"),
            Some(DesktopCmd::KeepRunningChanged)
        ));
        assert!(matches!(menu_command("quit"), Some(DesktopCmd::Quit)));
        assert!(menu_command("other").is_none());
    }
}
