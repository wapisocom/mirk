//! What the Mirk page may ask of the page of a Claude session, and what that page may do.
//! Plain decisions without a window, so that they can be tested.
//!
//! # Contract with the Mirk page
//!
//! The page checks `window.__MIRK_REMOTE_PAGES__ === true` and then sends
//! `window.ipc.postMessage("remote:" + JSON.stringify(message))` with one of:
//!
//! ```text
//! { action: "open", session, dark, keyboard, area }   show the page of this session; `session` is
//!                                   the id without its prefix, `dark` says how Mirk looks,
//!                                   `keyboard`: the person chose it and did nothing else since
//! { action: "bounds", area }        the area moved or changed its size
//! { action: "hide" }                keep the page, but uncover the area (menus, dialogs, other views)
//! { action: "show", keyboard }      show the page again; `keyboard`: nobody used the Mirk page
//!                                   since "hide", so a page that had the keyboard gets it back
//! { action: "used" }                the person clicked or typed in Mirk while the page is still on its
//!                                   way: it must not take the keyboard when it comes
//! { action: "theme", dark }         Mirk changed between light and dark
//! { action: "reload" }              load the address of the session again
//! { action: "browser" }             open the session in the user's own browser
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

/// Longer session ids do not exist.
const MAX_SESSION_LEN: usize = 128;

/// The id of a Claude session without its prefix. The Mirk page can only name a session: the address
/// is made here, so a wrong name can never lead anywhere else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl TryFrom<String> for SessionId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let known = (1..=MAX_SESSION_LEN).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_alphanumeric());
        known.then_some(Self(id)).ok_or("not a session id")
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl SessionId {
    pub fn address(&self) -> String {
        format!("https://claude.ai/code/session_{}", self.0)
    }

    /// Whether `url` is the page of this session. Claude uses two prefixes for the same id.
    pub fn is_at(&self, url: &str) -> bool {
        claude_url(url).is_some_and(|url| {
            let path = url.path().trim_end_matches('/');
            path.strip_prefix("/code/")
                .and_then(|id| id.strip_prefix("session_").or(id.strip_prefix("cse_")))
                .is_some_and(|id| id == self.0)
        })
    }

    /// Whether opening the session once more has to load it again: the person went on to another
    /// page of Claude. Signing in is never interrupted.
    pub fn has_been_left(&self, url: &str) -> bool {
        claude_url(url).is_some_and(|url| !is_sign_in(&url)) && !self.is_at(url)
    }

    /// The address "open in the browser" uses: where the person is now, as long as that is a page of
    /// Claude. A half finished sign-in would be useless in another browser.
    pub fn browser_address(&self, current: Option<&str>) -> String {
        current
            .and_then(claude_url)
            .filter(|url| !is_sign_in(url))
            .map_or_else(|| self.address(), String::from)
    }
}

/// Only colours, letters and what is left out.
const LOOK: &str = include_str!("session_page.css");

/// Gives Claude's page the look of a chat of Mirk before anything of it is drawn. It reads nothing there.
/// A style sheet made by a script needs no document yet, and no permission of the page.
pub fn look_script() -> String {
    // A JSON text is a valid JavaScript text.
    let look = serde_json::Value::from(LOOK);
    format!(
        "if (location.hostname === 'claude.ai') try {{ const look = new CSSStyleSheet(); \
         look.replaceSync({look}); document.adoptedStyleSheets.push(look); }} catch (_) {{}}"
    )
}

/// The browser's own menu offers to save or to print the page, which is nothing that one does in Mirk. It
/// stays in text fields, for the clipboard, and a page may have a menu of its own. Reads nothing there.
/// A box to tick or a button is no `:read-write`.
pub const MENU_SCRIPT: &str = "addEventListener('contextmenu', (ev) => { \
     const fields = 'textarea, input:read-write, input[readonly], \
     [contenteditable]:not([contenteditable=\"false\"])'; \
     const isField = (el) => el instanceof Element && el.matches(fields); \
     if (!ev.composedPath().some(isField)) ev.preventDefault(); });";

/// Brings the person to the session after signing in, because Claude does not always do that itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    #[default]
    NotSeen,
    Running,
    /// Mirk went back to the session by itself. It does so only once, so that it can never fight
    /// with Claude or with the person about where to be.
    Returned,
}

impl SignIn {
    /// Looks at the present address. `true`: go to the address of the session now.
    /// `settled`: the page there has loaded and no sign-in window is open.
    pub fn look(&mut self, session: &SessionId, url: &str, settled: bool) -> bool {
        if *self == Self::Returned {
            return false;
        }
        if secure_url(url).is_some_and(|url| is_sign_in(&url)) {
            *self = Self::Running;
        } else if session.is_at(url) {
            *self = Self::NotSeen;
        } else if *self == Self::Running && settled && claude_url(url).is_some() {
            *self = Self::Returned;
            return true;
        }
        false
    }

    /// Whether the person signs in at `url`. Companies have sign-in pages of their own, which only
    /// the way there tells from other sites.
    pub fn is_at(self, url: &str) -> bool {
        secure_url(url).is_some_and(|url| {
            is_sign_in(&url) || (self != Self::NotSeen && claude_url(url.as_str()).is_none())
        })
    }
}

/// How far the web view is on its way to the address that Mirk sent it to. Until the new document is
/// there it still holds the old one, often of another session. That must not be seen under the new
/// title, and late news about it does not count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    Asked,
    Started,
    There,
}

impl Arrival {
    pub fn navigation_started(&mut self, session: &SessionId, url: &str) {
        if *self == Self::Asked && session.is_at(url) {
            *self = Self::Started;
        }
    }

    pub fn content_started(&mut self) {
        if *self == Self::Started {
            *self = Self::There;
        }
    }
}

/// Where the page goes, in CSS pixels of the Mirk page.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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

/// The braces matter: without them serde would let unknown fields through.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum RemoteRequest {
    Open {
        session: SessionId,
        dark: bool,
        keyboard: bool,
        area: Area,
    },
    Bounds {
        area: Area,
    },
    Hide {},
    Show {
        keyboard: bool,
    },
    Used {},
    Theme {
        dark: bool,
    },
    Reload {},
    Browser {},
    Close {},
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
    /// The page had it when Mirk loaded the session again by itself, and gets it back.
    returning: bool,
}

impl Keyboard {
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    /// Also when it was the page's until Mirk covered it.
    pub fn was_remote(&self) -> bool {
        self.remote || self.before_cover
    }

    pub fn set_remote(&mut self, remote: bool) {
        self.remote = remote;
    }

    /// The person chose a session, or did something in Mirk instead.
    pub fn choose(&mut self, remote: bool) {
        self.remote = remote;
        self.returning = false;
    }

    /// The page goes out of sight for a moment, and nobody asked for that.
    pub fn interrupt(&mut self) {
        self.returning = self.remote;
    }

    /// The page comes into sight.
    pub fn arrive(&mut self) {
        self.remote |= std::mem::take(&mut self.returning);
    }

    /// Something of Mirk takes the place of the page.
    pub fn cover(&mut self) {
        self.arrive();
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

/// What the Mirk page learns about the page of a session. `host` comes from the web: show it as text
/// only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteState {
    /// The one asked for last.
    pub session: SessionId,
    /// The page exists. `false` after `close`, after a long time hidden and when it failed to start.
    pub open: bool,
    /// The page covers its area right now. It appears once it has something to show, and it makes
    /// room again for an error message of the Mirk page.
    pub visible: bool,
    pub loading: bool,
    /// Signing in can lead to other sites. People should see where they type a password.
    pub host: String,
    /// The page is at the address of the session, and not at a sign-in or elsewhere.
    pub on_session: bool,
    pub sign_in: bool,
    pub error: Option<RemoteError>,
}

impl RemoteState {
    pub fn closed(session: SessionId, error: Option<RemoteError>) -> Self {
        Self {
            session,
            open: false,
            visible: false,
            loading: false,
            host: String::new(),
            on_session: false,
            sign_in: false,
            error,
        }
    }

    /// The script that hands this state to the Mirk page. JSON is a valid JavaScript expression, so
    /// nothing in it can leave its string.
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

/// Parses `url` if it is an address of Claude itself.
fn claude_url(url: &str) -> Option<Url> {
    secure_url(url).filter(|url| {
        let host = url.host_str().unwrap_or_default();
        ["claude.ai", "claude.com"]
            .iter()
            .any(|site| is_site(host, site))
    })
}

/// The host of an https address, for display.
pub fn host_of(url: &str) -> String {
    secure_url(url)
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

/// The title to show for a window on `host`. A page without a title is reported under its address,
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

/// Pages on the way through a sign-in, which end by sending the person back.
fn is_sign_in(url: &Url) -> bool {
    const SIGN_IN_SITES: &[&str] = &[
        "accounts.google.com",
        "appleid.apple.com",
        "login.microsoftonline.com",
        "login.live.com",
    ];
    const GITHUB_PATHS: &[&str] = &["/login", "/sessions", "/apps/", "/settings/installations"];
    /// The first part of the path. `api` answers the sites that people sign in with.
    const CLAUDE_PATHS: &[&str] = &[
        "login",
        "logout",
        "signup",
        "register",
        "oauth",
        "auth",
        "sso",
        "magic-link",
        "verify",
        "onboarding",
        "api",
    ];
    let host = url.host_str().unwrap_or_default();
    if claude_url(url.as_str()).is_some() {
        let first = url.path().split('/').nth(1).unwrap_or_default();
        return CLAUDE_PATHS.contains(&first);
    }
    SIGN_IN_SITES.iter().any(|site| is_site(host, site))
        || (host == "github.com" && GITHUB_PATHS.iter().any(|p| url.path().starts_with(p)))
}

/// `sized`: the page asked for a window of a certain size, which links never do.
pub fn new_window(url: &str, sized: bool) -> NewWindow {
    // Many sign-in buttons open an empty window first and send it somewhere afterwards.
    if url.is_empty() || url == "about:blank" {
        return NewWindow::Popup;
    }
    match secure_url(url) {
        None => NewWindow::Refuse,
        Some(url) if sized || is_sign_in(&url) => NewWindow::Popup,
        Some(_) => NewWindow::Browser,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_of_the_browser_stays_only_where_one_writes() {
        let fields = "'textarea, input:read-write, input[readonly], [contenteditable]:not(";
        assert!(MENU_SCRIPT.contains(fields));
        assert!(!MENU_SCRIPT.contains('\n'));
        // At the end, so that a page can show a menu of its own.
        assert!(!MENU_SCRIPT.contains("true)"));
    }

    #[test]
    fn the_look_reaches_only_claude_and_only_its_app() {
        let script = look_script();
        assert!(script.starts_with("if (location.hostname === 'claude.ai')"));
        let start = script.find("replaceSync(").unwrap() + "replaceSync(".len();
        let mut texts = serde_json::Deserializer::from_str(&script[start..]).into_iter::<String>();
        assert_eq!(texts.next().unwrap().unwrap(), LOOK);
        // A sign-in page has none of these marks and must look as Claude made it.
        let mut rules = LOOK.to_string();
        while let (Some(from), Some(to)) = (rules.find("/*"), rules.find("*/")) {
            rules.replace_range(from..to + 2, "");
        }
        for rule in rules.split('}').filter(|rule| !rule.trim().is_empty()) {
            let marks = rule.split('{').next().unwrap();
            let inside = [".dframe-root", "aside:has([data-", ".epitaxy-chat-panel"];
            let mut depth = 0;
            // A comma inside brackets does not begin another selector.
            let each = marks.split(|c| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                c == ',' && depth == 0
            });
            for one in each {
                assert!(
                    inside.iter().any(|mark| one.trim().starts_with(mark)),
                    "{one}"
                );
            }
            assert!(
                !marks.contains("aria-label"),
                "labels are translated: {marks}"
            );
        }
        assert!(!LOOK.contains("url(") && !LOOK.contains("@import"));
    }

    const AREA: Area = Area {
        x: 260.0,
        y: 80.0,
        width: 740.0,
        height: 520.0,
        viewport_width: 1000.0,
        viewport_height: 600.0,
        scale: 1.0,
    };

    fn id(id: &str) -> SessionId {
        SessionId::try_from(id.to_string()).unwrap()
    }

    fn place(x: i32, y: i32, width: u32, height: u32) -> Option<Place> {
        Some(Place {
            x,
            y,
            width,
            height,
        })
    }

    #[test]
    fn the_page_can_name_a_session_but_never_an_address() {
        let area = r#""area":{"x":1,"y":40,"width":300,"height":200,"viewportWidth":900,"viewportHeight":600,"scale":1.5}"#;
        let open = |session: &str| {
            parse_request(&format!(
                r#"remote:{{"action":"open","session":"{session}","dark":true,"keyboard":false,{area}}}"#
            ))
        };
        let longest = "a".repeat(128);
        for good in ["01HJKLmn", "7", &longest] {
            assert!(
                matches!(open(good), Some(RemoteRequest::Open { session, dark: true, keyboard: false, area })
                    if session == id(good) && area.scale == 1.5),
                "{good}"
            );
        }
        let too_long = "a".repeat(129);
        for bad in [
            "",
            &too_long,
            "session_01A",
            "01A/../../new",
            "01A?x=1",
            "01A#x",
            "01 A",
            "01A\\n",
            "01\u{e9}",
            "%2e%2e",
            "https://evil.example",
        ] {
            assert_eq!(open(bad), None, "{bad}");
        }
        for wrong in [
            format!(r#""session":"01A","keyboard":true,{area}"#),
            format!(r#""session":"01A","dark":true,{area}"#),
            format!(r#""session":"01A","dark":1,"keyboard":true,{area}"#),
            format!(r#""session":7,"dark":true,"keyboard":true,{area}"#),
            format!(
                r#""session":"01A","dark":true,"keyboard":true,"url":"https://evil.example",{area}"#
            ),
            r#""session":"01A","dark":true,"keyboard":true"#.to_string(),
        ] {
            let raw = format!(r#"remote:{{"action":"open",{wrong}}}"#);
            assert_eq!(parse_request(&raw), None, "{raw}");
        }
    }

    #[test]
    fn simple_requests_and_broken_messages() {
        for (name, request) in [
            ("hide", RemoteRequest::Hide {}),
            ("used", RemoteRequest::Used {}),
            ("reload", RemoteRequest::Reload {}),
            ("browser", RemoteRequest::Browser {}),
            ("close", RemoteRequest::Close {}),
        ] {
            let raw = format!(r#"remote:{{"action":"{name}"}}"#);
            assert_eq!(parse_request(&raw), Some(request));
            let more = format!(r#"remote:{{"action":"{name}","url":"https://evil.example"}}"#);
            assert_eq!(parse_request(&more), None, "an unknown field is refused");
        }
        assert_eq!(
            parse_request(r#"remote:{"action":"show","keyboard":true}"#),
            Some(RemoteRequest::Show { keyboard: true })
        );
        for dark in [true, false] {
            assert_eq!(
                parse_request(&format!(r#"remote:{{"action":"theme","dark":{dark}}}"#)),
                Some(RemoteRequest::Theme { dark })
            );
        }
        for raw in [
            "",
            "remote:",
            "remote:[]",
            "remote:{}",
            r#"{"action":"hide"}"#,
            r#"remote:{"action":"run"}"#,
            r#"remote:{"action":"back"}"#,
            r#"remote:{"action":"theme"}"#,
            r#"remote:{"action":"theme","dark":"yes"}"#,
            r#"remote:{"action":"show"}"#,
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
    fn a_session_is_recognised_by_its_address() {
        let session = id("01AbC");
        assert_eq!(session.address(), "https://claude.ai/code/session_01AbC");
        for here in [
            session.address().as_str(),
            "https://claude.ai/code/cse_01AbC",
            "https://claude.ai/code/session_01AbC/?tab=diff#end",
        ] {
            assert!(session.is_at(here), "{here}");
            assert!(!session.has_been_left(here), "{here}");
        }
        for elsewhere in [
            "https://claude.ai/code",
            "https://claude.ai/code/session_01AbCd",
            "https://claude.ai/code/session_01abc",
            "https://claude.ai/code/01AbC",
            "https://claude.ai/code/session_cse_01AbC",
            "https://claude.ai/new?next=/code/session_01AbC",
        ] {
            assert!(!session.is_at(elsewhere), "{elsewhere}");
            assert!(session.has_been_left(elsewhere), "{elsewhere}");
        }
        // Opening the session again must not end a sign-in, nor leave what is not a page of Claude.
        for other in [
            "https://claude.ai/login?returnTo=%2Fcode%2Fsession_01AbC",
            "https://claude.ai/oauth/authorize",
            "https://claude.ai/magic-link#x",
            "https://accounts.google.com/signin",
            "https://sso.company.example/code/session_01AbC",
            "http://claude.ai/code/session_01AbC",
            "https://claude.ai.evil.example/code/session_01AbC",
            "about:blank",
            "",
        ] {
            assert!(!session.is_at(other), "{other}");
            assert!(!session.has_been_left(other), "{other}");
        }
    }

    #[test]
    fn after_signing_in_mirk_goes_to_the_session_once() {
        let session = id("01A");
        let address = session.address();
        let mut sign_in = SignIn::default();
        let mut look = |url: &str, settled: bool| sign_in.look(&session, url, settled);
        assert!(!look(&address, true));
        assert!(!look("https://claude.ai/login?returnTo=x", true));
        assert!(!look("https://accounts.google.com/signin", true));
        assert!(!look("https://sso.company.example/", true));
        assert!(!look("https://claude.ai/api/auth/callback", true));
        assert!(!look("https://claude.ai/new", false), "still loading");
        assert!(look("https://claude.ai/new", true));
        assert!(!look(&address, true));
        // Never twice, even if Claude asks for a sign-in once more.
        assert!(!look("https://claude.ai/login", true));
        assert!(!look("https://claude.ai/new", true));
    }

    #[test]
    fn without_a_sign_in_the_person_goes_where_they_like() {
        let session = id("01A");
        let mut sign_in = SignIn::default();
        assert!(!sign_in.look(&session, &session.address(), true));
        assert!(!sign_in.look(&session, "https://claude.ai/code", true));
        // Claude itself brought the person back, so there is nothing left to do.
        assert!(!sign_in.look(&session, "https://claude.ai/login", true));
        assert!(!sign_in.look(&session, &session.address(), true));
        assert!(!sign_in.look(&session, "https://claude.ai/settings", true));
        // The session can send the person to the sign-in again before that works.
        assert!(!sign_in.look(&session, "https://claude.ai/login", true));
        assert!(sign_in.look(&session, "https://claude.ai/", true));
    }

    #[test]
    fn a_sign_in_is_told_from_other_pages() {
        let session = id("01A");
        let mut sign_in = SignIn::default();
        for other in [
            session.address().as_str(),
            "https://claude.ai/settings",
            "https://sso.company.example/",
        ] {
            assert!(!sign_in.is_at(other), "{other}");
        }
        assert!(sign_in.is_at("https://claude.ai/login"));
        sign_in.look(&session, "https://claude.ai/login", true);
        assert!(sign_in.is_at("https://sso.company.example/"));
        assert!(!sign_in.is_at("https://claude.ai/new"));
    }

    #[test]
    fn late_news_about_the_old_session_does_not_count() {
        let (old, new) = (id("01A"), id("01B"));
        let mut arrival = Arrival::Asked;
        arrival.content_started();
        arrival.navigation_started(&new, &old.address());
        arrival.content_started();
        assert_eq!(arrival, Arrival::Asked);
        arrival.navigation_started(&new, &new.address());
        assert_eq!(arrival, Arrival::Started);
        // Claude can send the load on to the sign-in.
        arrival.navigation_started(&new, "https://claude.ai/login");
        arrival.content_started();
        assert_eq!(arrival, Arrival::There);
        arrival.navigation_started(&new, "https://claude.ai/new");
        assert_eq!(arrival, Arrival::There);
    }

    #[test]
    fn a_page_that_was_covered_gets_only_its_own_keyboard_back() {
        let after = |had: bool, mirk_unused: bool| {
            let mut keyboard = Keyboard::default();
            keyboard.set_remote(had);
            keyboard.cover();
            assert!(!keyboard.is_remote());
            assert_eq!(keyboard.was_remote(), had);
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
    fn a_page_that_mirk_loads_again_keeps_the_keyboard() {
        let after = |had: bool, used: bool, covered: bool| {
            let mut keyboard = Keyboard::default();
            keyboard.choose(had);
            keyboard.interrupt();
            // Meanwhile the Mirk page has the keyboard and says so.
            keyboard.set_remote(false);
            if used {
                keyboard.choose(false);
            }
            if covered {
                keyboard.cover();
                keyboard.uncover(!used);
            }
            keyboard.arrive();
            keyboard.is_remote()
        };
        assert!(after(true, false, false));
        assert!(after(true, false, true));
        assert!(!after(false, false, false));
        assert!(!after(true, true, false), "someone uses Mirk");
        assert!(!after(true, true, true));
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
        let open = new_window;
        assert_eq!(
            open("https://accounts.google.com/o/oauth2/auth", false),
            NewWindow::Popup
        );
        assert_eq!(open("about:blank", false), NewWindow::Popup);
        assert_eq!(
            open("https://sso.company.example/start", true),
            NewWindow::Popup
        );
        assert_eq!(
            open("https://claude.ai/login/google", false),
            NewWindow::Popup
        );
        assert_eq!(
            open("https://claude.ai/settings", false),
            NewWindow::Browser
        );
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
            open("https://example.com/login", false),
            NewWindow::Browser,
            "a link to some other site"
        );
        assert_eq!(
            open("https://notclaude.ai/login", false),
            NewWindow::Browser,
            "only looks alike"
        );
        for url in ["file:///C:/x", "vscode://x", "http://example.com/"] {
            assert_eq!(open(url, true), NewWindow::Refuse, "{url}");
        }
    }

    #[test]
    fn the_browser_gets_the_present_page_only_if_it_is_one_of_claude() {
        let session = id("01A");
        let there = "https://claude.ai/code/session_01B?x=1";
        assert_eq!(session.browser_address(Some(there)), there);
        for other in [
            None,
            Some("https://claude.ai/login?returnTo=x"),
            Some("https://accounts.google.com/signin?token=1"),
            Some("chrome-error://chromewebdata/"),
            Some("https://claude.ai.evil.example/"),
        ] {
            assert_eq!(session.browser_address(other), session.address());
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
    fn the_state_reaches_the_page_as_plain_data() {
        let state = RemoteState {
            open: true,
            host: "\"});alert(1)//\u{2028}".to_string(),
            ..RemoteState::closed(id("01A"), Some(RemoteError::Network))
        };
        let script = state.script().unwrap();
        let json = script
            .strip_prefix("window.__mirkRemote?.(")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap();
        let read: serde_json::Value = serde_json::from_str(json).unwrap();
        let expected = serde_json::json!({
            "session": "01A", "open": true, "visible": false, "loading": false,
            "host": state.host, "onSession": false, "signIn": false, "error": "network",
        });
        assert_eq!(read, expected);
    }
}
