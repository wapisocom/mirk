//! What the Mirk page may ask of the remote pages, and what a remote page may do.
//! Plain decisions without a window, so that they can be tested.
//!
//! # Contract with the Mirk page
//!
//! The page checks `window.__MIRK_REMOTE_PAGES__ === true` and then sends
//! `window.ipc.postMessage("remote:" + JSON.stringify(message))` with one of:
//!
//! ```text
//! { action: "open", vendor: "claude" | "codex" | "antigravity", area }
//! { action: "bounds", area }        the area moved or changed its size
//! { action: "hide" }                keep the page, but uncover the area (menus, dialogs, other views)
//! { action: "show", keyboard }      show the current page again; `keyboard`: nobody used the Mirk page
//!                                   since "hide", so a page that had the keyboard gets it back
//! { action: "back" } { action: "forward" } { action: "reload" }
//! { action: "browser" }             open the current address in the user's own browser
//! { action: "close" }               end the page (the sign-in stays saved)
//!
//! area = { x, y, width, height,             getBoundingClientRect() of the area, CSS pixels
//!          viewportWidth, viewportHeight,   window.innerWidth, window.innerHeight
//!          scale }                          window.devicePixelRatio (screen scaling and zoom)
//! ```
//!
//! Every change is answered with `window.__mirkRemote?.(state)`, see [`RemoteState`]. A native page
//! always lies above the Mirk page: whatever the Mirk page draws in the area is covered.

use reqwest::Url;
use serde::{Deserialize, Serialize};

/// Longer messages are not from our own page.
const MAX_MESSAGE_LEN: usize = 4096;
/// The Mirk title bar (CSS pixels): a remote page never covers the window buttons.
const TITLE_BAR: f64 = 32.0;
/// The window's resize edge (CSS pixels), a little wider than the grips of the Mirk page.
const RESIZE_EDGE: f64 = 6.0;
/// An area smaller than this (screen pixels) is not worth showing.
const MIN_SIDE: i32 = 40;

/// A page Mirk can show. The addresses live here: the Mirk page can only choose one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Claude,
    Codex,
    Antigravity,
}

impl Vendor {
    pub fn address(self) -> &'static str {
        match self {
            Self::Claude => "https://claude.ai/code",
            Self::Codex => "https://chatgpt.com/codex",
            Self::Antigravity => "https://antigravity.google.com/",
        }
    }

    /// Sites that belong to the vendor's own page.
    fn sites(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["claude.ai", "claude.com"],
            Self::Codex => &["chatgpt.com"],
            Self::Antigravity => &["antigravity.google.com", "antigravity.google"],
        }
    }

    fn owns(self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        self.sites().iter().any(|site| is_site(host, site))
    }

    /// The address "open in the browser" uses: where the person is now, as long as that is the
    /// vendor's own site. A half finished sign-in address would be useless in another browser.
    pub fn browser_address(self, current: Option<&str>) -> String {
        current
            .and_then(secure_url)
            .filter(|url| self.owns(url))
            .map_or_else(|| self.address().to_string(), String::from)
    }
}

/// Where the page goes, in CSS pixels of the Mirk page.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub scale: f64,
}

/// A rectangle in screen pixels, relative to the inside of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    fn is_sane(&self) -> bool {
        let sizes = [
            self.x,
            self.y,
            self.width,
            self.height,
            self.viewport_width,
            self.viewport_height,
        ];
        sizes.iter().all(|v| v.is_finite() && v.abs() <= 100_000.0)
            && (0.1..=16.0).contains(&self.scale)
    }

    /// The place for a window whose inside is `inner` screen pixels large, `None` when there is no
    /// room. Only the distances to the four edges count, so the page follows a window that is being
    /// resized at once, before the Mirk page has measured its area again.
    pub fn place(&self, inner: (u32, u32), maximized: bool) -> Option<Place> {
        let px = |css: f64| (css * self.scale).round() as i32;
        // A maximized window has no edge to drag.
        let edge = if maximized { 0 } else { px(RESIZE_EDGE) };
        let left = px(self.x).max(edge);
        let top = px(self.y).max(px(TITLE_BAR));
        let right = px(self.viewport_width - self.x - self.width).max(edge);
        let bottom = px(self.viewport_height - self.y - self.height).max(edge);
        let width = i32::try_from(inner.0).ok()? - left - right;
        let height = i32::try_from(inner.1).ok()? - top - bottom;
        (width >= MIN_SIDE && height >= MIN_SIDE).then_some(Place {
            x: left,
            y: top,
            width: width.unsigned_abs(),
            height: height.unsigned_abs(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum RemoteRequest {
    Open { vendor: Vendor, area: Area },
    Bounds { area: Area },
    Hide,
    Show { keyboard: bool },
    Back,
    Forward,
    Reload,
    Browser,
    Close,
}

/// Reads one `remote:{json}` message of the Mirk page.
pub fn parse_request(raw: &str) -> Option<RemoteRequest> {
    let json = raw.strip_prefix("remote:")?;
    if json.len() > MAX_MESSAGE_LEN {
        return None;
    }
    let request: RemoteRequest = serde_json::from_str(json).ok()?;
    match &request {
        RemoteRequest::Open { area, .. } | RemoteRequest::Bounds { area } => {
            area.is_sane().then_some(request)
        }
        _ => Some(request),
    }
}

/// Whether the keyboard belongs to the remote page, also after coming back from another program.
#[derive(Debug, Default)]
pub struct Keyboard {
    remote: bool,
    /// How it was when Mirk covered the page.
    before_cover: bool,
}

impl Keyboard {
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    pub fn set_remote(&mut self, remote: bool) {
        self.remote = remote;
    }

    /// Something of Mirk, often only a short message, takes the place of the page.
    pub fn cover(&mut self) {
        self.before_cover = std::mem::take(&mut self.remote);
    }

    /// A page that comes back never takes the keyboard from someone who works in Mirk.
    pub fn uncover(&mut self, mirk_unused: bool) {
        self.remote = std::mem::take(&mut self.before_cover) && mirk_unused;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteError {
    /// The page did not load (offline, address not found, certificate). `reload` tries again.
    Network,
    /// Windows could not show the page. `browser` still works.
    Unavailable,
}

/// What the Mirk page learns about a remote page. `title` and `host` come from the web: show them
/// as text only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteState {
    pub vendor: Vendor,
    /// The page exists. `false` after `close`, after a long time hidden and when it failed to start.
    pub open: bool,
    /// The page covers its area right now. It appears once it has something to show, and it makes
    /// room again for an error message of the Mirk page.
    pub visible: bool,
    pub loading: bool,
    pub title: String,
    pub host: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub error: Option<RemoteError>,
}

impl RemoteState {
    pub fn closed(vendor: Vendor, error: Option<RemoteError>) -> Self {
        Self {
            vendor,
            open: false,
            visible: false,
            loading: false,
            title: String::new(),
            host: String::new(),
            can_go_back: false,
            can_go_forward: false,
            error,
        }
    }

    /// The script that hands this state to the Mirk page. JSON is a valid JavaScript expression, so
    /// nothing in a title can leave its string.
    pub fn script(&self) -> Option<String> {
        let json = serde_json::to_string(self).ok()?;
        Some(format!("window.__mirkRemote?.({json})"))
    }
}

/// Parses `url` if it is an ordinary https address.
fn secure_url(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    let plain = url.username().is_empty() && url.password().is_none();
    (url.scheme() == "https" && url.has_host() && plain).then_some(url)
}

/// `host` is `site` or below it.
fn is_site(host: &str, site: &str) -> bool {
    host.strip_suffix(site)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// The host of an https address, for display.
pub fn host_of(url: &str) -> String {
    secure_url(url)
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

/// The title to show for a page on `host`. A page without a title is reported under its address,
/// which can hold sign-in codes and says nothing to a person.
pub fn page_title(title: &str, host: &str) -> String {
    let is_address = title.contains("://") || (!host.is_empty() && title.starts_with(host));
    if is_address {
        return String::new();
    }
    // Titles come from the web and can have any length.
    title.chars().take(200).collect()
}

/// Signing in leads through other sites, so every https address may load. Local files, programs
/// (`vscode:`, `mailto:`) and unprotected pages may not.
pub fn may_navigate(url: &str) -> bool {
    url == "about:blank" || secure_url(url).is_some()
}

/// What happens when a remote page wants another window.
#[derive(Debug, PartialEq, Eq)]
pub enum NewWindow {
    /// A small window of Mirk that stays connected to the page that opened it (signing in).
    Popup,
    /// An ordinary link: the user's own browser.
    Browser,
    Refuse,
}

/// Pages that send the person back to the page that opened them.
fn is_sign_in(url: &Url) -> bool {
    const SIGN_IN_SITES: &[&str] = &[
        "accounts.google.com",
        "appleid.apple.com",
        "login.microsoftonline.com",
        "login.live.com",
        "auth.openai.com",
    ];
    const GITHUB_PATHS: &[&str] = &["/login", "/sessions", "/apps/", "/settings/installations"];
    let host = url.host_str().unwrap_or_default();
    SIGN_IN_SITES.iter().any(|site| is_site(host, site))
        || (host == "github.com" && GITHUB_PATHS.iter().any(|p| url.path().starts_with(p)))
}

/// `sized`: the page asked for a window of a certain size, which links never do.
pub fn new_window(vendor: Vendor, url: &str, sized: bool) -> NewWindow {
    // Many sign-in buttons open an empty window first and send it somewhere afterwards.
    if url.is_empty() || url == "about:blank" {
        return NewWindow::Popup;
    }
    match secure_url(url) {
        None => NewWindow::Refuse,
        Some(url) if sized || is_sign_in(&url) || vendor.owns(&url) => NewWindow::Popup,
        Some(_) => NewWindow::Browser,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Area = Area {
        x: 260.0,
        y: 80.0,
        width: 740.0,
        height: 520.0,
        viewport_width: 1000.0,
        viewport_height: 600.0,
        scale: 1.0,
    };

    fn place(x: i32, y: i32, width: u32, height: u32) -> Option<Place> {
        Some(Place {
            x,
            y,
            width,
            height,
        })
    }

    #[test]
    fn the_page_can_choose_a_vendor_but_never_an_address() {
        let area = r#""area":{"x":1,"y":40,"width":300,"height":200,"viewportWidth":900,"viewportHeight":600,"scale":1.5}"#;
        let open = |vendor: &str| {
            parse_request(&format!(
                r#"remote:{{"action":"open","vendor":"{vendor}",{area}}}"#
            ))
        };
        for (id, vendor) in [
            ("claude", Vendor::Claude),
            ("codex", Vendor::Codex),
            ("antigravity", Vendor::Antigravity),
        ] {
            assert!(
                matches!(open(id), Some(RemoteRequest::Open { vendor: v, area }) if v == vendor && area.scale == 1.5)
            );
            assert!(secure_url(vendor.address()).is_some_and(|url| vendor.owns(&url)));
        }
        assert_eq!(open("https://evil.example"), None);
        assert_eq!(open("Claude"), None);
        assert_eq!(
            parse_request(&format!(
                r#"remote:{{"action":"open","vendor":"claude","url":"https://evil.example",{area}}}"#
            )),
            None,
            "an unknown field is refused, not ignored"
        );
    }

    #[test]
    fn simple_requests_and_broken_messages() {
        for (name, request) in [
            ("hide", RemoteRequest::Hide),
            ("back", RemoteRequest::Back),
            ("forward", RemoteRequest::Forward),
            ("reload", RemoteRequest::Reload),
            ("browser", RemoteRequest::Browser),
            ("close", RemoteRequest::Close),
        ] {
            let raw = format!(r#"remote:{{"action":"{name}"}}"#);
            assert_eq!(parse_request(&raw), Some(request));
        }
        assert_eq!(
            parse_request(r#"remote:{"action":"show","keyboard":true}"#),
            Some(RemoteRequest::Show { keyboard: true })
        );
        for raw in [
            "",
            "remote:",
            "remote:[]",
            "remote:{}",
            r#"{"action":"hide"}"#,
            r#"remote:{"action":"run"}"#,
            r#"remote:{"action":"open","vendor":"claude"}"#,
        ] {
            assert_eq!(parse_request(raw), None, "{raw}");
        }
        assert_eq!(
            parse_request(&format!(
                "remote:{}{{\"action\":\"hide\"}}",
                " ".repeat(5000)
            )),
            None
        );
    }

    #[test]
    fn a_page_that_was_covered_gets_only_its_own_keyboard_back() {
        let after = |had: bool, mirk_unused: bool| {
            let mut keyboard = Keyboard::default();
            keyboard.set_remote(had);
            keyboard.cover();
            assert!(!keyboard.is_remote());
            // Hiding the page gives the keyboard to the Mirk page, which reports it.
            keyboard.set_remote(false);
            keyboard.uncover(mirk_unused);
            keyboard.is_remote()
        };
        assert!(after(true, true));
        assert!(!after(false, true), "someone types in Mirk");
        assert!(!after(true, false), "someone began to type in Mirk");
    }

    #[test]
    fn senseless_areas_are_refused() {
        let with = |scale: f64, width: f64| {
            parse_request(&format!(
                r#"remote:{{"action":"bounds","area":{{"x":0,"y":0,"width":{width},"height":9,"viewportWidth":9,"viewportHeight":9,"scale":{scale}}}}}"#
            ))
        };
        assert!(with(1.0, 50.0).is_some());
        assert_eq!(with(0.0, 50.0), None);
        assert_eq!(with(-1.0, 50.0), None);
        assert_eq!(with(99.0, 50.0), None);
        assert_eq!(with(1.0, 1e9), None);
    }

    #[test]
    fn the_resize_edges_and_the_title_bar_stay_free() {
        assert_eq!(
            AREA.place((1000, 600), false),
            place(260, 80, 740 - 6, 520 - 6)
        );
        assert_eq!(AREA.place((1000, 600), true), place(260, 80, 740, 520));
        let everything = Area {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 600.0,
            ..AREA
        };
        assert_eq!(
            everything.place((1000, 600), false),
            place(6, 32, 988, 600 - 32 - 6)
        );
    }

    #[test]
    fn screen_scaling_and_zoom_are_respected() {
        // 150 % scaling: the window has 1500x900 screen pixels for the same CSS area.
        let area = Area { scale: 1.5, ..AREA };
        assert_eq!(
            area.place((1500, 900), false),
            place(390, 120, 1500 - 390 - 9, 900 - 120 - 9)
        );
    }

    #[test]
    fn the_page_follows_the_window_before_it_is_measured_again() {
        // The area ends at the right and bottom edge. The window grew by 200x100 since.
        assert_eq!(AREA.place((1200, 700), true), place(260, 80, 940, 620));
        // A panel of 100 pixels on the right keeps its width.
        let with_panel = Area {
            width: 640.0,
            ..AREA
        };
        assert_eq!(
            with_panel.place((1200, 700), true),
            place(260, 80, 840, 620)
        );
        assert_eq!(AREA.place((290, 700), true), None, "no room left");
    }

    #[test]
    fn only_https_loads() {
        for url in [
            "https://claude.ai/code",
            "https://accounts.google.com/o/oauth2/v2/auth?x=1",
            "about:blank",
        ] {
            assert!(may_navigate(url), "{url}");
        }
        for url in [
            "http://claude.ai/",
            "http://127.0.0.1:7420/",
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "data:text/html,x",
            "vscode://file/x",
            "mailto:a@example.com",
            "ms-settings:",
            "edge://settings",
            "about:srcdoc",
            "https://user:pass@claude.ai/",
            "",
        ] {
            assert!(!may_navigate(url), "{url}");
        }
    }

    #[test]
    fn sign_in_windows_open_in_mirk_and_links_in_the_browser() {
        let open = |url: &str, sized: bool| new_window(Vendor::Claude, url, sized);
        assert_eq!(
            open("https://accounts.google.com/o/oauth2/auth", false),
            NewWindow::Popup
        );
        assert_eq!(open("about:blank", false), NewWindow::Popup);
        assert_eq!(
            open("https://sso.company.example/start", true),
            NewWindow::Popup
        );
        assert_eq!(open("https://claude.ai/settings", false), NewWindow::Popup);
        assert_eq!(
            open(
                "https://github.com/login/oauth/authorize?client_id=x",
                false
            ),
            NewWindow::Popup
        );
        assert_eq!(
            open("https://github.com/some/repo/pull/1", false),
            NewWindow::Browser
        );
        assert_eq!(
            open("https://chatgpt.com/codex", false),
            NewWindow::Browser,
            "another vendor's site"
        );
        assert_eq!(
            open("https://notclaude.ai/", false),
            NewWindow::Browser,
            "only looks alike"
        );
        for url in ["file:///C:/x", "vscode://x", "http://example.com/"] {
            assert_eq!(open(url, true), NewWindow::Refuse, "{url}");
        }
    }

    #[test]
    fn the_browser_gets_the_current_page_only_on_the_vendors_site() {
        let claude = Vendor::Claude;
        assert_eq!(
            claude.browser_address(Some("https://claude.ai/code/session_1")),
            "https://claude.ai/code/session_1"
        );
        for other in [
            None,
            Some("https://accounts.google.com/signin?token=1"),
            Some("chrome-error://chromewebdata/"),
            Some("https://claude.ai.evil.example/"),
        ] {
            assert_eq!(claude.browser_address(other), claude.address());
        }
    }

    #[test]
    fn an_address_is_not_a_title() {
        let title = |title: &str| page_title(title, "claude.ai");
        assert_eq!(title("Claude Code"), "Claude Code");
        assert_eq!(title("claude.ai/login?code=secret"), "");
        assert_eq!(title("https://claude.ai/login?code=secret"), "");
        assert_eq!(title(&"x".repeat(5000)).len(), 200);
        assert_eq!(page_title("New chat", ""), "New chat");
    }

    #[test]
    fn a_title_cannot_leave_its_string() {
        let state = RemoteState {
            open: true,
            title: "\"});alert(1)//\u{2028}".to_string(),
            ..RemoteState::closed(Vendor::Codex, Some(RemoteError::Network))
        };
        let script = state.script().unwrap();
        let json = script
            .strip_prefix("window.__mirkRemote?.(")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap();
        let read: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(read["title"], state.title);
        assert_eq!(read["vendor"], "codex");
        assert_eq!(read["canGoBack"], false);
        assert_eq!(read["error"], "network");
    }
}
