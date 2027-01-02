//! The page of a Claude session inside the Mirk window: Claude gives the messages of a session on
//! another computer only to its own page.
//!
//! The page is a second WebView2 over an area that the Mirk page leaves free. It has its own saved
//! profile and no message channel to Mirk, and so cannot reach Mirk at all. Mirk only gives it the look
//! of a chat, see [`crate::remote_rules::look_script`], and asks it for `location.protocol`, see
//! [`check_document`]. What the Mirk page may ask is in [`crate::remote_rules`].

use crate::remote_rules::{
    host_of, look_script, may_navigate, new_window, page_title, Area, Arrival, Keyboard, NewWindow,
    Place, RemoteError, RemoteRequest, RemoteState, SessionId, SignIn, MENU_SCRIPT,
};
use crate::{app_icon, open_in_system_browser, write_studio_log, DesktopCmd};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{EventLoopProxy, EventLoopWindowTarget},
    platform::windows::{WindowBuilderExtWindows, WindowExtWindows},
    window::{Window, WindowBuilder, WindowId},
};
use wry::{
    MemoryUsageLevel, NewWindowFeatures, NewWindowResponse, PageLoadEvent, Rect, Theme, WebContext,
    WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

/// A page that nobody looked at for this long gives its memory back.
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A site that shows nothing for this long gets an error message. It is still shown if it comes.
const LOAD_PATIENCE: Duration = Duration::from_secs(20);
/// Pages change their address without a new page load, which nothing reports.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// How soon a sign-in window that closed itself disappears.
const POPUP_CHECK: Duration = Duration::from_millis(300);
/// A window that has not moved for this long has arrived.
const SETTLE_TIME: Duration = Duration::from_millis(150);
const MAX_POPUPS: usize = 4;
/// Links a page may open in the user's browser within [`LINK_WINDOW`]; a person clicks slower.
const MAX_LINKS: usize = 5;
const LINK_WINDOW: Duration = Duration::from_secs(10);
/// wry's defaults without the part that turns SmartScreen off: this page comes from the internet.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI";

#[derive(Debug, Clone)]
pub enum RemoteEvent {
    Page { page_id: u64, event: PageEvent },
    Popup { window: WindowId, event: PopupEvent },
}

#[derive(Debug, Clone)]
pub enum PageEvent {
    /// With the address it goes to.
    NavigationStarted(String),
    ContentStarted,
    Finished,
    /// Whether the document of navigation number `navigation` is the browser's own error page.
    Checked {
        navigation: u64,
        /// The load was over when the question was asked.
        finished: bool,
        failed: bool,
    },
}

#[derive(Debug, Clone)]
pub enum PopupEvent {
    Title(String),
    Address(String),
}

struct Page {
    id: u64,
    session: SessionId,
    webview: WebView,
    arrival: Arrival,
    sign_in: SignIn,
    loading: bool,
    load_since: Instant,
    /// Counts page loads, so that a late answer about an old one is not taken for the new one.
    navigation: u64,
    has_content: bool,
    error: Option<RemoteError>,
    shown: bool,
    place: Option<Place>,
    hidden_since: Instant,
}

impl Page {
    /// Goes to the address of the session. What was there is out of sight until the new document
    /// has content; the caller has hidden the page.
    fn load(&mut self) {
        self.arrival = Arrival::Asked;
        self.loading = true;
        self.load_since = Instant::now();
        self.has_content = false;
        self.error = None;
        // Someone waits for it, although it is still hidden.
        let _ = self
            .webview
            .set_memory_usage_level(MemoryUsageLevel::Normal);
        let _ = self.webview.load_url(&self.session.address());
    }

    fn load_started(&mut self) {
        if !self.loading {
            self.load_since = Instant::now();
        }
        self.loading = true;
    }

    /// When to stop waiting for a page that has not shown anything yet.
    fn load_deadline(&self) -> Option<Instant> {
        let waiting = self.loading && !self.has_content && self.error.is_none();
        waiting.then(|| self.load_since + LOAD_PATIENCE)
    }

    /// `false` once the page closed its own window or its browser process ended.
    fn is_alive(&self) -> bool {
        self.webview.bounds().is_ok() && self.webview.can_go_back().is_ok()
    }

    /// The present address. On the way to the session it is still the old one, which says nothing.
    fn url(&self) -> Option<String> {
        let there = self.arrival == Arrival::There;
        self.webview.url().ok().filter(|_| there)
    }

    fn show(&mut self, place: Place, focus: bool) {
        if self.place != Some(place) {
            self.place = Some(place);
            let _ = self.webview.set_bounds(rect(place));
        }
        if !self.shown {
            self.shown = true;
            let _ = self
                .webview
                .set_memory_usage_level(MemoryUsageLevel::Normal);
            let _ = self.webview.set_visible(true);
            if focus {
                let _ = self.webview.focus();
            }
        }
    }

    /// `leave`: the keyboard must not stay in a page that is no longer there.
    fn hide(&mut self, leave: bool) {
        if self.shown {
            self.shown = false;
            self.hidden_since = Instant::now();
            let _ = self.webview.set_visible(false);
            let _ = self.webview.set_memory_usage_level(MemoryUsageLevel::Low);
            if leave {
                let _ = self.webview.focus_parent();
            }
        }
    }

    fn state(&self) -> RemoteState {
        let url = self.url();
        let address = url.clone().unwrap_or_else(|| self.session.address());
        RemoteState {
            session: self.session.clone(),
            open: true,
            visible: self.shown,
            loading: self.loading,
            host: host_of(&address),
            on_session: url.as_ref().is_some_and(|url| self.session.is_at(url)),
            sign_in: url.is_some_and(|url| self.sign_in.is_at(&url)),
            error: self.error,
        }
    }
}

/// A sign-in window. The web view comes first, so that it is dropped before its window.
struct Popup {
    webview: WebView,
    window: Window,
    title: String,
    host: String,
}

impl Popup {
    /// The address is always part of the title, so that people see where they type a password.
    fn show_title(&self) {
        let title = match (&self.host, page_title(&self.title, &self.host)) {
            (host, _) if host.is_empty() => "Mirk Studio".to_string(),
            (host, title) if title.is_empty() => host.clone(),
            (host, title) => format!("{host} - {title}"),
        };
        self.window.set_title(&title);
    }
}

/// What the page needs to open another window. Cheap to copy into the handlers.
#[derive(Clone)]
struct WindowOpener {
    main: Rc<Window>,
    target: EventLoopWindowTarget<DesktopCmd>,
    proxy: EventLoopProxy<DesktopCmd>,
    popups: Rc<RefCell<Vec<Popup>>>,
    links: Rc<RefCell<Vec<Instant>>>,
}

pub struct RemotePage {
    opener: WindowOpener,
    context: WebContext,
    page: Option<Page>,
    /// The session asked for last. Stays when the page ends, so that it can be opened again.
    session: Option<SessionId>,
    area: Option<Area>,
    dark: bool,
    /// The Mirk page wants the page to be seen.
    wanted: bool,
    /// The whole Mirk window is hidden in the tray.
    window_hidden: bool,
    keyboard: Keyboard,
    next_id: u64,
    next_look: Instant,
    /// When the main window or a sign-in window moved last.
    moved: Option<Instant>,
    sent: Option<RemoteState>,
    outbox: Vec<RemoteState>,
}

impl RemotePage {
    pub fn new(
        main: Rc<Window>,
        target: EventLoopWindowTarget<DesktopCmd>,
        proxy: EventLoopProxy<DesktopCmd>,
        profile_dir: PathBuf,
    ) -> Self {
        Self {
            opener: WindowOpener {
                main,
                target,
                proxy,
                popups: Rc::default(),
                links: Rc::default(),
            },
            context: WebContext::new(Some(profile_dir)),
            page: None,
            session: None,
            area: None,
            dark: false,
            wanted: false,
            window_hidden: false,
            keyboard: Keyboard::default(),
            next_id: 0,
            next_look: Instant::now(),
            moved: None,
            sent: None,
            outbox: Vec::new(),
        }
    }

    pub fn request(&mut self, request: RemoteRequest) {
        match request {
            RemoteRequest::Open {
                session,
                dark,
                keyboard,
                area,
            } => {
                self.area = Some(area);
                self.set_dark(dark);
                self.open(session, keyboard);
            }
            RemoteRequest::Bounds { area } => self.area = Some(area),
            RemoteRequest::Hide {} => {
                if std::mem::take(&mut self.wanted) {
                    self.keyboard.cover();
                }
            }
            RemoteRequest::Show { keyboard } => {
                self.wanted = self.session.is_some();
                self.keyboard.uncover(keyboard && self.wanted);
            }
            RemoteRequest::Used {} => self.keyboard.choose(false),
            RemoteRequest::Theme { dark } => self.set_dark(dark),
            RemoteRequest::Reload {} => self.reload(),
            RemoteRequest::Browser {} => self.open_in_browser(),
            RemoteRequest::Close {} => self.end(None),
        }
        self.arrange();
    }

    /// Claude follows Mirk's look, unless the person chose one on Claude's page.
    fn set_dark(&mut self, dark: bool) {
        if std::mem::replace(&mut self.dark, dark) != dark {
            if let Some(page) = &self.page {
                let _ = page.webview.set_theme(theme(dark));
            }
        }
    }

    fn open(&mut self, session: SessionId, keyboard: bool) {
        self.session = Some(session.clone());
        self.wanted = true;
        self.drop_dead_page();
        if self
            .page
            .as_ref()
            .is_some_and(|page| page.session != session)
        {
            // Every session gets a new page: "back" must never lead to another one under its title.
            self.hide_page();
            self.drop_page();
        }
        match &mut self.page {
            Some(page) => {
                let left = |url: String| session.has_been_left(&url);
                if page.error.is_some() || page.url().is_some_and(left) {
                    page.sign_in = SignIn::default();
                    self.load();
                }
            }
            None => match self.create(session) {
                Ok(page) => self.page = Some(page),
                Err(err) => {
                    let _ = write_studio_log(&format!("could not open the page: {err}"));
                    self.end(Some(RemoteError::Unavailable));
                }
            },
        }
        self.keyboard.choose(keyboard);
        if self.opener.main.is_focused() {
            self.window_focused();
        }
        // The Mirk page asked, so it gets an answer even when nothing changed.
        self.sent = None;
    }

    /// Sends the page to the address of its session, out of sight until the new document is there.
    fn load(&mut self) {
        // A sign-in window belongs to the document that goes away.
        self.opener.popups.borrow_mut().clear();
        self.hide_page();
        if let Some(page) = &mut self.page {
            page.load();
        }
    }

    fn hide_page(&mut self) {
        let leave = self.keyboard.is_remote() && self.opener.main.is_focused();
        if let Some(page) = &mut self.page {
            page.hide(leave);
        }
    }

    fn create(&mut self, session: SessionId) -> wry::Result<Page> {
        self.next_id += 1;
        let page_id = self.next_id;
        let proxy = self.opener.proxy.clone();
        let tell = move |event| {
            let _ = proxy.send_event(DesktopCmd::Remote(RemoteEvent::Page { page_id, event }));
        };
        let (on_navigation, on_load) = (tell.clone(), tell);
        let webview = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_additional_browser_args(BROWSER_ARGS)
            .with_url(session.address())
            .with_initialization_script(look_script())
            .with_initialization_script(MENU_SCRIPT)
            .with_theme(theme(self.dark))
            .with_visible(false)
            .with_focused(false)
            .with_hotkeys_zoom(true)
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(move |url| {
                let allowed = may_navigate(&url);
                if allowed {
                    on_navigation(PageEvent::NavigationStarted(url));
                }
                allowed
            })
            .with_on_page_load_handler(move |event, _url| {
                on_load(match event {
                    PageLoadEvent::Started => PageEvent::ContentStarted,
                    PageLoadEvent::Finished => PageEvent::Finished,
                });
            })
            .with_new_window_req_handler(self.opener.clone().handler())
            .build_as_child(&*self.opener.main)?;
        Ok(Page {
            id: page_id,
            session,
            webview,
            arrival: Arrival::Asked,
            sign_in: SignIn::default(),
            loading: true,
            load_since: Instant::now(),
            navigation: 0,
            has_content: false,
            error: None,
            shown: false,
            place: None,
            hidden_since: Instant::now(),
        })
    }

    fn reload(&mut self) {
        self.drop_dead_page();
        match (&mut self.page, self.session.clone()) {
            (Some(page), _) => {
                page.sign_in = SignIn::default();
                self.load();
            }
            // It failed to start or has ended: try from the beginning.
            (None, Some(session)) => self.open(session, false),
            (None, None) => {}
        }
    }

    fn open_in_browser(&self) {
        if let Some(session) = &self.session {
            let url = self.page.as_ref().and_then(Page::url);
            open_in_system_browser(&session.browser_address(url.as_deref()));
        }
    }

    pub fn handle(&mut self, event: RemoteEvent) {
        match event {
            RemoteEvent::Page { page_id, event } => {
                if self.page.as_ref().is_some_and(|page| page.id == page_id) {
                    self.page_event(event);
                    self.arrange();
                }
            }
            RemoteEvent::Popup { window, event } => {
                let mut popups = self.opener.popups.borrow_mut();
                if let Some(popup) = popups.iter_mut().find(|p| p.window.id() == window) {
                    match event {
                        PopupEvent::Title(title) => popup.title = title,
                        PopupEvent::Address(url) => popup.host = host_of(&url),
                    }
                    popup.show_title();
                }
            }
        }
    }

    fn page_event(&mut self, event: PageEvent) {
        let proxy = self.opener.proxy.clone();
        let Some(page) = &mut self.page else {
            return;
        };
        match event {
            PageEvent::NavigationStarted(url) => {
                page.navigation += 1;
                page.load_started();
                page.arrival.navigation_started(&page.session, &url);
                if page.arrival != Arrival::Asked {
                    page.sign_in.look(&page.session, &url, false);
                }
            }
            PageEvent::ContentStarted => {
                page.arrival.content_started();
                check_document(page, false, proxy);
            }
            // Still "loading" until it is known whether the page or an error page is there.
            PageEvent::Finished => check_document(page, true, proxy),
            PageEvent::Checked {
                navigation,
                finished,
                failed,
            } if navigation == page.navigation && page.arrival == Arrival::There => {
                page.error = failed.then_some(RemoteError::Network);
                page.has_content = !failed;
                // The browser does not always report the end of a load that failed.
                page.loading &= !(finished || failed);
            }
            PageEvent::Checked { .. } => {}
        }
    }

    /// Puts the page into its place or hides it, and notes what changed.
    fn arrange(&mut self) {
        let main = &self.opener.main;
        let inner = main.inner_size();
        let place = self
            .area
            .filter(|_| self.wanted && !self.window_hidden)
            .and_then(|area| area.place((inner.width, inner.height), main.is_maximized()));
        if let Some(page) = &mut self.page {
            let ready = page.has_content && page.error.is_none();
            match place.filter(|_| ready) {
                Some(place) => {
                    self.keyboard.arrive();
                    page.show(place, self.keyboard.is_remote() && main.is_focused());
                }
                // Mirk's own page would lose the keyboard for a moment, and close its menu.
                None => page.hide(self.keyboard.was_remote() && main.is_focused()),
            }
        }
        self.note_changes();
    }

    fn note_changes(&mut self) {
        if let Some(state) = self.page.as_ref().map(Page::state) {
            self.note(state);
        }
    }

    fn note(&mut self, state: RemoteState) {
        if self.sent.as_ref() != Some(&state) {
            self.sent = Some(state.clone());
            self.outbox.push(state);
        }
    }

    /// What the Mirk page has not been told yet.
    pub fn take_states(&mut self) -> Vec<RemoteState> {
        std::mem::take(&mut self.outbox)
    }

    fn drop_dead_page(&mut self) {
        if self.page.as_ref().is_some_and(|page| !page.is_alive()) {
            self.drop_page();
        }
    }

    fn drop_page(&mut self) {
        self.opener.popups.borrow_mut().clear();
        self.page = None;
    }

    /// Ends the page and says why. "reload" and "browser" still mean its session.
    fn end(&mut self, error: Option<RemoteError>) {
        self.drop_page();
        self.wanted = false;
        if let Some(session) = self.session.clone() {
            self.note(RemoteState::closed(session, error));
        }
    }

    /// Ends the page and every sign-in window, before Mirk quits.
    pub fn close_all(&mut self) {
        self.drop_page();
        self.session = None;
    }

    /// The main window changed its size.
    pub fn window_resized(&mut self) {
        self.arrange();
    }

    /// The main window changed its position.
    pub fn window_moved(&mut self) {
        self.moved = Some(Instant::now());
    }

    /// A web view that is a child window is not told when the window around it moves, and then
    /// opens its lists and menus at the old position. Only a new size makes it look again.
    fn refresh_positions(&self) {
        let nudge = |webview: &WebView, bounds: PhysicalSize<u32>, corner: (i32, i32)| {
            for height in [bounds.height.saturating_sub(1), bounds.height] {
                let _ = webview.set_bounds(Rect {
                    position: PhysicalPosition::new(corner.0, corner.1).into(),
                    size: PhysicalSize::new(bounds.width, height).into(),
                });
            }
        };
        if let Some(page) = self.page.as_ref().filter(|page| page.shown) {
            if let Some(place) = page.place {
                let size = PhysicalSize::new(place.width, place.height);
                nudge(&page.webview, size, (place.x, place.y));
            }
        }
        for popup in self.opener.popups.borrow().iter() {
            nudge(&popup.webview, popup.window.inner_size(), (0, 0));
        }
    }

    /// The main window went into the tray or came back.
    pub fn set_window_hidden(&mut self, hidden: bool) {
        self.window_hidden = hidden;
        // Windows hides them only when the main window is minimized.
        for popup in self.opener.popups.borrow().iter() {
            popup.window.set_visible(!hidden);
        }
        self.arrange();
    }

    /// The Mirk page got or lost the keyboard. Losing it while the window stays in front means that
    /// the person works in the remote page.
    pub fn mirk_page_focused(&mut self, focused: bool) {
        if focused {
            self.keyboard.set_remote(false);
        } else if self.opener.main.is_focused() {
            let remote = self.page.as_ref().is_some_and(|page| page.shown);
            self.keyboard.set_remote(remote);
        }
    }

    pub fn has_keyboard(&self) -> bool {
        self.keyboard.is_remote() && self.page.as_ref().is_some_and(|page| page.shown)
    }

    /// Windows gives the keyboard to the Mirk page when the window comes to the front.
    pub fn window_focused(&self) {
        if let Some(page) = self.page.as_ref().filter(|_| self.has_keyboard()) {
            let _ = page.webview.focus();
        }
    }

    /// Handles an event of a sign-in window.
    pub fn popup_window_event(&mut self, window: WindowId, event: &WindowEvent) {
        let mut popups = self.opener.popups.borrow_mut();
        match event {
            WindowEvent::CloseRequested => popups.retain(|popup| popup.window.id() != window),
            WindowEvent::Resized(size) => {
                if let Some(popup) = popups.iter().find(|p| p.window.id() == window) {
                    let _ = popup.webview.set_bounds(whole(*size));
                }
            }
            WindowEvent::Moved(_) => self.moved = Some(Instant::now()),
            _ => {}
        }
    }

    /// Regular work: windows that closed themselves, a changed address, a page nobody uses.
    pub fn tick(&mut self, now: Instant) {
        if self.moved.is_some_and(|moved| now >= moved + SETTLE_TIME) {
            self.moved = None;
            self.refresh_positions();
        }
        if let Some(page) = &mut self.page {
            if page.load_deadline().is_some_and(|deadline| now >= deadline) {
                page.loading = false;
                page.error = Some(RemoteError::Network);
                self.next_look = now;
            }
        }
        if now < self.next_look {
            return;
        }
        self.next_look = now
            + if self.opener.popups.borrow().is_empty() {
                LOOK_AGAIN
            } else {
                POPUP_CHECK
            };
        // `window.close()` ends the web view but not the window around it.
        self.opener
            .popups
            .borrow_mut()
            .retain(|popup| popup.webview.bounds().is_ok());
        let no_popup = self.opener.popups.borrow().is_empty();
        let Some(page) = &mut self.page else { return };
        // Someone who only minimized the window comes back to the same page.
        let in_use = !self.window_hidden && (self.wanted || !no_popup);
        let idle = !page.shown
            && !in_use
            && now.saturating_duration_since(page.hidden_since) >= IDLE_LIMIT;
        if idle || (page.shown && !page.is_alive()) {
            return self.end(None);
        }
        if let Some(url) = page.url() {
            let settled = page.has_content && !page.loading && no_popup;
            if page.sign_in.look(&page.session, &url, settled) {
                self.keyboard.interrupt();
                self.load();
            }
        }
        self.note_changes();
    }

    /// When [`RemotePage::tick`] has something to do next.
    pub fn next_tick(&self) -> Option<Instant> {
        let settled = self.moved.map(|moved| moved + SETTLE_TIME);
        let load = self.page.as_ref().and_then(Page::load_deadline);
        load.into_iter()
            .chain(settled)
            .chain(self.next_look())
            .min()
    }

    fn next_look(&self) -> Option<Instant> {
        let page = self.page.as_ref()?;
        if page.shown || !self.opener.popups.borrow().is_empty() {
            return Some(self.next_look);
        }
        Some((page.hidden_since + IDLE_LIMIT).max(self.next_look))
    }
}

/// Asks the web view whether it shows its own error page. Nothing reports a failed load, and the
/// address of a failed page looks like that of a good one.
fn check_document(page: &Page, finished: bool, proxy: EventLoopProxy<DesktopCmd>) {
    if page.arrival != Arrival::There {
        return;
    }
    let (page_id, navigation) = (page.id, page.navigation);
    let _ = page
        .webview
        .evaluate_script_with_callback("location.protocol", move |answer| {
            let event = PageEvent::Checked {
                navigation,
                finished,
                failed: answer == "\"chrome-error:\"",
            };
            let _ = proxy.send_event(DesktopCmd::Remote(RemoteEvent::Page { page_id, event }));
        });
}

impl WindowOpener {
    fn handler(self) -> impl Fn(String, NewWindowFeatures) -> NewWindowResponse + 'static {
        move |url, features| {
            match new_window(&url, features.size.is_some()) {
                NewWindow::Refuse => {}
                NewWindow::Browser => self.open_link(&url),
                NewWindow::Popup => match self.open_popup(&url, &features) {
                    Ok(Some(response)) => return response,
                    Ok(None) => {}
                    Err(err) => {
                        let _ = write_studio_log(&format!("could not open a window: {err}"));
                        self.open_link(&url);
                    }
                },
            }
            NewWindowResponse::Deny
        }
    }

    fn open_link(&self, url: &str) {
        let mut links = self.links.borrow_mut();
        links.retain(|opened| opened.elapsed() < LINK_WINDOW);
        if links.len() < MAX_LINKS {
            links.push(Instant::now());
            open_in_system_browser(url);
        }
    }

    /// A small window on the same profile. It stays connected to the page that opened it, which is
    /// how sign-in windows hand over their result.
    fn open_popup(
        &self,
        url: &str,
        features: &NewWindowFeatures,
    ) -> anyhow::Result<Option<NewWindowResponse>> {
        if self.popups.borrow().len() >= MAX_POPUPS {
            return Ok(None);
        }
        let asked = features
            .size
            .map_or((520.0, 720.0), |s| (s.width, s.height));
        let size = LogicalSize::new(asked.0.clamp(420.0, 1200.0), asked.1.clamp(480.0, 860.0));
        let window = WindowBuilder::new()
            .with_title("Mirk Studio")
            .with_window_icon(app_icon(32))
            .with_owner_window(self.main.hwnd())
            .with_inner_size(size)
            .with_position(self.centered(size))
            .build(&self.target)?;
        let id = window.id();
        let proxy = self.proxy.clone();
        let tell = move |event| {
            let _ = proxy.send_event(DesktopCmd::Remote(RemoteEvent::Popup { window: id, event }));
        };
        let on_title = tell.clone();
        let webview = WebViewBuilder::new()
            // The same environment as the page is what connects the two.
            .with_environment(features.opener.environment.clone())
            .with_bounds(whole(window.inner_size()))
            .with_initialization_script(MENU_SCRIPT)
            .with_hotkeys_zoom(true)
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(|url| may_navigate(&url))
            .with_on_page_load_handler(move |_, url| tell(PopupEvent::Address(url)))
            .with_document_title_changed_handler(move |title| on_title(PopupEvent::Title(title)))
            .with_new_window_req_handler(self.clone().handler())
            .build_as_child(&window)?;
        let response = NewWindowResponse::Create {
            webview: webview.webview(),
        };
        let popup = Popup {
            webview,
            window,
            title: String::new(),
            host: host_of(url),
        };
        popup.show_title();
        self.popups.borrow_mut().push(popup);
        // Wakes the loop, which then watches for the window to close itself.
        let _ = self.proxy.send_event(DesktopCmd::Wake);
        Ok(Some(response))
    }

    fn centered(&self, size: LogicalSize<f64>) -> PhysicalPosition<i32> {
        let size = size.to_physical::<i32>(self.main.scale_factor());
        let outer = self.main.outer_size().cast::<i32>();
        let corner = self.main.outer_position().unwrap_or_default();
        PhysicalPosition::new(
            corner.x + (outer.width - size.width) / 2,
            corner.y + ((outer.height - size.height) / 2).max(0),
        )
    }
}

fn theme(dark: bool) -> Theme {
    if dark {
        Theme::Dark
    } else {
        Theme::Light
    }
}

fn rect(place: Place) -> Rect {
    Rect {
        position: PhysicalPosition::new(place.x, place.y).into(),
        size: PhysicalSize::new(place.width, place.height).into(),
    }
}

fn whole(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: size.into(),
    }
}
