//! The vendors' own pages (Claude, Codex, Antigravity) inside the Mirk window.
//!
//! Each page is a second WebView2 over an area that the Mirk page leaves free. It has its own saved
//! profile and no message channel to Mirk, and so cannot reach Mirk at all. Mirk only asks it for
//! `location.protocol`, see [`check_document`]. What the Mirk page may ask is in
//! [`crate::remote_rules`].

use crate::remote_rules::{
    host_of, may_navigate, new_window, page_title, Area, Keyboard, NewWindow, Place, RemoteError,
    RemoteRequest, RemoteState, Vendor,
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
    MemoryUsageLevel, NewWindowFeatures, NewWindowResponse, PageLoadEvent, Rect, WebContext,
    WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

/// A page that nobody looked at for this long gives its memory back.
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A site that shows nothing for this long gets an error message. It is still shown if it comes.
const LOAD_PATIENCE: Duration = Duration::from_secs(20);
/// Pages change their title and history without a new page load, which nothing reports.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// How soon a sign-in window that closed itself disappears.
const POPUP_CHECK: Duration = Duration::from_millis(300);
/// A window that has not moved for this long has arrived.
const SETTLE_TIME: Duration = Duration::from_millis(150);
const MAX_POPUPS: usize = 4;
/// Links a page may open in the user's browser within [`LINK_WINDOW`]; a person clicks slower.
const MAX_LINKS: usize = 5;
const LINK_WINDOW: Duration = Duration::from_secs(10);
/// wry's defaults without the part that turns SmartScreen off: these pages come from the internet.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI";

#[derive(Debug, Clone)]
pub enum RemoteEvent {
    Page {
        vendor: Vendor,
        page_id: u64,
        event: PageEvent,
    },
    Popup {
        window: WindowId,
        event: PopupEvent,
    },
}

#[derive(Debug, Clone)]
pub enum PageEvent {
    NavigationStarted,
    ContentStarted,
    Finished,
    Title(String),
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
    webview: WebView,
    title: String,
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

    fn state(&self, vendor: Vendor) -> RemoteState {
        let host = self.webview.url().map(|u| host_of(&u)).unwrap_or_default();
        RemoteState {
            vendor,
            open: true,
            visible: self.shown,
            loading: self.loading,
            title: page_title(&self.title, &host),
            host,
            can_go_back: self.webview.can_go_back().unwrap_or(false),
            can_go_forward: self.webview.can_go_forward().unwrap_or(false),
            error: self.error,
        }
    }
}

/// A sign-in window. The web view comes first, so that it is dropped before its window.
struct Popup {
    webview: WebView,
    window: Window,
    vendor: Vendor,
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

/// What a page needs to open another window. Cheap to copy into the handlers.
#[derive(Clone)]
struct WindowOpener {
    main: Rc<Window>,
    target: EventLoopWindowTarget<DesktopCmd>,
    proxy: EventLoopProxy<DesktopCmd>,
    popups: Rc<RefCell<Vec<Popup>>>,
    links: Rc<RefCell<Vec<Instant>>>,
}

pub struct RemotePages {
    opener: WindowOpener,
    context: WebContext,
    pages: Vec<(Vendor, Page)>,
    current: Option<Vendor>,
    area: Option<Area>,
    /// The Mirk page wants the current page to be seen.
    wanted: bool,
    /// The whole Mirk window is hidden in the tray.
    window_hidden: bool,
    keyboard: Keyboard,
    next_id: u64,
    next_look: Instant,
    /// When the main window or a sign-in window moved last.
    moved: Option<Instant>,
    sent: Vec<RemoteState>,
    outbox: Vec<RemoteState>,
}

impl RemotePages {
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
            pages: Vec::new(),
            current: None,
            area: None,
            wanted: false,
            window_hidden: false,
            keyboard: Keyboard::default(),
            next_id: 0,
            next_look: Instant::now(),
            moved: None,
            sent: Vec::new(),
            outbox: Vec::new(),
        }
    }

    pub fn request(&mut self, request: RemoteRequest) {
        match request {
            RemoteRequest::Open { vendor, area } => {
                self.area = Some(area);
                self.open(vendor);
            }
            RemoteRequest::Bounds { area } => self.area = Some(area),
            RemoteRequest::Hide => {
                if std::mem::take(&mut self.wanted) {
                    self.keyboard.cover();
                }
            }
            RemoteRequest::Show { keyboard } => {
                self.wanted = self.current.is_some();
                self.keyboard.uncover(keyboard && self.wanted);
            }
            RemoteRequest::Back => self.with_current(|page| page.webview.go_back()),
            RemoteRequest::Forward => self.with_current(|page| page.webview.go_forward()),
            RemoteRequest::Reload => self.reload(),
            RemoteRequest::Browser => self.open_in_browser(),
            RemoteRequest::Close => {
                if let Some(vendor) = self.current {
                    self.drop_page(vendor, None);
                }
            }
        }
        self.arrange();
    }

    fn open(&mut self, vendor: Vendor) {
        self.current = Some(vendor);
        self.wanted = true;
        self.keyboard.set_remote(true);
        if self.page(vendor).is_some_and(|page| !page.is_alive()) {
            self.drop_page(vendor, None);
            self.current = Some(vendor);
            self.wanted = true;
        }
        match self.page(vendor) {
            Some(page) if page.error.is_some() => self.reload(),
            Some(_) => {}
            None => match self.create(vendor) {
                Ok(page) => self.pages.push((vendor, page)),
                Err(err) => {
                    let _ = write_studio_log(&format!("could not open {vendor:?}: {err}"));
                    self.drop_page(vendor, Some(RemoteError::Unavailable));
                }
            },
        }
        // The Mirk page asked, so it gets an answer even when nothing changed.
        self.sent.retain(|state| state.vendor != vendor);
    }

    fn create(&mut self, vendor: Vendor) -> wry::Result<Page> {
        self.next_id += 1;
        let page_id = self.next_id;
        let proxy = self.opener.proxy.clone();
        let tell = move |event| {
            let _ = proxy.send_event(DesktopCmd::Remote(RemoteEvent::Page {
                vendor,
                page_id,
                event,
            }));
        };
        let (on_navigation, on_load, on_title) = (tell.clone(), tell.clone(), tell);
        let webview = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_additional_browser_args(BROWSER_ARGS)
            .with_url(vendor.address())
            .with_visible(false)
            .with_focused(false)
            .with_hotkeys_zoom(true)
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(move |url| {
                let allowed = may_navigate(&url);
                if allowed {
                    on_navigation(PageEvent::NavigationStarted);
                }
                allowed
            })
            .with_on_page_load_handler(move |event, _url| {
                on_load(match event {
                    PageLoadEvent::Started => PageEvent::ContentStarted,
                    PageLoadEvent::Finished => PageEvent::Finished,
                });
            })
            .with_document_title_changed_handler(move |title| on_title(PageEvent::Title(title)))
            .with_new_window_req_handler(self.opener.clone().handler(vendor))
            .build_as_child(&*self.opener.main)?;
        Ok(Page {
            id: page_id,
            webview,
            title: String::new(),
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
        let Some(vendor) = self.current else { return };
        let Some(page) = self.page_mut(vendor) else {
            // It failed to start or was dropped: try from the beginning.
            return self.open(vendor);
        };
        page.load_since = Instant::now();
        page.loading = true;
        page.error = None;
        let _ = page.webview.reload();
    }

    fn open_in_browser(&self) {
        if let Some(vendor) = self.current {
            let url = self.page(vendor).and_then(|page| page.webview.url().ok());
            open_in_system_browser(&vendor.browser_address(url.as_deref()));
        }
    }

    pub fn handle(&mut self, event: RemoteEvent) {
        match event {
            RemoteEvent::Page {
                vendor,
                page_id,
                event,
            } => {
                if self.page(vendor).is_some_and(|page| page.id == page_id) {
                    self.page_event(vendor, page_id, event);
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

    fn page_event(&mut self, vendor: Vendor, page_id: u64, event: PageEvent) {
        let proxy = self.opener.proxy.clone();
        let Some(page) = self.page_mut(vendor) else {
            return;
        };
        match event {
            PageEvent::NavigationStarted => {
                page.navigation += 1;
                page.load_started();
            }
            PageEvent::ContentStarted => check_document(page, vendor, page_id, false, proxy),
            // Still "loading" until it is known whether the page or an error page is there.
            PageEvent::Finished => check_document(page, vendor, page_id, true, proxy),
            PageEvent::Title(title) => page.title = title,
            PageEvent::Checked {
                navigation,
                finished,
                failed,
            } if navigation == page.navigation => {
                page.error = failed.then_some(RemoteError::Network);
                page.has_content = !failed;
                // The browser does not always report the end of a load that failed.
                page.loading &= !(finished || failed);
            }
            PageEvent::Checked { .. } => {}
        }
    }

    /// Puts the current page into its place, hides all others and notes what changed.
    fn arrange(&mut self) {
        let main = self.opener.main.clone();
        let inner = main.inner_size();
        let place = self
            .area
            .filter(|_| self.wanted && !self.window_hidden)
            .and_then(|area| area.place((inner.width, inner.height), main.is_maximized()));
        let focus = self.keyboard.is_remote() && main.is_focused();
        for (vendor, page) in &mut self.pages {
            let ready = page.has_content && page.error.is_none();
            match place.filter(|_| ready && self.current == Some(*vendor)) {
                Some(place) => {
                    if page.place != Some(place) {
                        page.place = Some(place);
                        let _ = page.webview.set_bounds(rect(place));
                    }
                    if !page.shown {
                        page.shown = true;
                        let _ = page
                            .webview
                            .set_memory_usage_level(MemoryUsageLevel::Normal);
                        let _ = page.webview.set_visible(true);
                        if focus {
                            let _ = page.webview.focus();
                        }
                    }
                }
                None if page.shown => {
                    page.shown = false;
                    page.hidden_since = Instant::now();
                    let _ = page.webview.set_visible(false);
                    let _ = page.webview.set_memory_usage_level(MemoryUsageLevel::Low);
                    if main.is_focused() {
                        // The keyboard must not stay in a page that is no longer there.
                        let _ = page.webview.focus_parent();
                    }
                }
                None => {}
            }
        }
        self.note_changes();
    }

    fn note_changes(&mut self) {
        let states: Vec<_> = self.pages.iter().map(|(v, p)| p.state(*v)).collect();
        for state in states {
            self.note(state);
        }
    }

    fn note(&mut self, state: RemoteState) {
        if !self.sent.contains(&state) {
            self.sent.retain(|old| old.vendor != state.vendor);
            self.sent.push(state.clone());
            self.outbox.push(state);
        }
    }

    /// What the Mirk page has not been told yet.
    pub fn take_states(&mut self) -> Vec<RemoteState> {
        std::mem::take(&mut self.outbox)
    }

    fn drop_page(&mut self, vendor: Vendor, error: Option<RemoteError>) {
        self.pages.retain(|(v, _)| *v != vendor);
        self.opener
            .popups
            .borrow_mut()
            .retain(|popup| popup.vendor != vendor);
        if self.current == Some(vendor) {
            self.wanted = false;
            // After a failure "reload" and "browser" still mean this vendor.
            if error.is_none() {
                self.current = None;
            }
        }
        self.note(RemoteState::closed(vendor, error));
    }

    /// Ends every page and sign-in window, before Mirk quits.
    pub fn close_all(&mut self) {
        self.opener.popups.borrow_mut().clear();
        self.pages.clear();
        self.current = None;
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
        for (_, page) in self.pages.iter().filter(|(_, page)| page.shown) {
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
        self.arrange();
    }

    /// Leaves the remote page for something in Mirk itself.
    pub fn uncover(&mut self) {
        self.request(RemoteRequest::Hide);
    }

    /// The Mirk page got or lost the keyboard. Losing it while the window stays in front means that
    /// the person works in the remote page.
    pub fn mirk_page_focused(&mut self, focused: bool) {
        if focused {
            self.keyboard.set_remote(false);
        } else if self.opener.main.is_focused() {
            let remote = self.current_page().is_some_and(|page| page.shown);
            self.keyboard.set_remote(remote);
        }
    }

    /// Windows gives the keyboard to the Mirk page when the window comes to the front.
    pub fn window_focused(&self) {
        if let Some(page) = self.current_page() {
            if page.shown && self.keyboard.is_remote() {
                let _ = page.webview.focus();
            }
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

    /// Regular work: windows that closed themselves, changed titles, pages nobody uses.
    pub fn tick(&mut self, now: Instant) {
        if self.moved.is_some_and(|moved| now >= moved + SETTLE_TIME) {
            self.moved = None;
            self.refresh_positions();
        }
        for (_, page) in &mut self.pages {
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
        let over: Vec<_> = self
            .pages
            .iter()
            .filter(|(vendor, page)| {
                // Someone who only minimized the window comes back to the same page.
                let in_use = self.has_popup(*vendor)
                    || (self.current == Some(*vendor) && self.wanted && !self.window_hidden);
                let idle = !page.shown
                    && !in_use
                    && now.saturating_duration_since(page.hidden_since) >= IDLE_LIMIT;
                idle || (page.shown && !page.is_alive())
            })
            .map(|(vendor, _)| *vendor)
            .collect();
        for vendor in over {
            self.drop_page(vendor, None);
        }
        self.note_changes();
    }

    /// When [`RemotePages::tick`] has something to do next.
    pub fn next_tick(&self) -> Option<Instant> {
        let settled = self.moved.map(|moved| moved + SETTLE_TIME);
        let loads = self.pages.iter().filter_map(|p| p.1.load_deadline());
        loads.chain(settled).chain(self.next_look()).min()
    }

    fn next_look(&self) -> Option<Instant> {
        let busy = !self.opener.popups.borrow().is_empty() || self.pages.iter().any(|p| p.1.shown);
        if busy {
            return Some(self.next_look);
        }
        let oldest = self.pages.iter().map(|(_, page)| page.hidden_since).min()?;
        Some((oldest + IDLE_LIMIT).max(self.next_look))
    }

    fn has_popup(&self, vendor: Vendor) -> bool {
        let popups = self.opener.popups.borrow();
        popups.iter().any(|popup| popup.vendor == vendor)
    }

    fn current_page(&self) -> Option<&Page> {
        self.current.and_then(|vendor| self.page(vendor))
    }

    fn page(&self, vendor: Vendor) -> Option<&Page> {
        self.pages.iter().find(|(v, _)| *v == vendor).map(|p| &p.1)
    }

    fn page_mut(&mut self, vendor: Vendor) -> Option<&mut Page> {
        let mut pages = self.pages.iter_mut();
        pages.find(|(v, _)| *v == vendor).map(|p| &mut p.1)
    }

    fn with_current(&self, act: impl FnOnce(&Page) -> wry::Result<()>) {
        if let Some(page) = self.current_page() {
            let _ = act(page);
        }
    }
}

/// Asks the web view whether it shows its own error page. Nothing reports a failed load, and the
/// address of a failed page looks like that of a good one.
fn check_document(
    page: &Page,
    vendor: Vendor,
    page_id: u64,
    finished: bool,
    proxy: EventLoopProxy<DesktopCmd>,
) {
    let navigation = page.navigation;
    let _ = page
        .webview
        .evaluate_script_with_callback("location.protocol", move |answer| {
            let event = PageEvent::Checked {
                navigation,
                finished,
                failed: answer == "\"chrome-error:\"",
            };
            let _ = proxy.send_event(DesktopCmd::Remote(RemoteEvent::Page {
                vendor,
                page_id,
                event,
            }));
        });
}

impl WindowOpener {
    fn handler(
        self,
        vendor: Vendor,
    ) -> impl Fn(String, NewWindowFeatures) -> NewWindowResponse + 'static {
        move |url, features| {
            match new_window(vendor, &url, features.size.is_some()) {
                NewWindow::Refuse => {}
                NewWindow::Browser => self.open_link(&url),
                NewWindow::Popup => match self.open_popup(vendor, &url, &features) {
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
        vendor: Vendor,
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
            .with_hotkeys_zoom(true)
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(|url| may_navigate(&url))
            .with_on_page_load_handler(move |_, url| tell(PopupEvent::Address(url)))
            .with_document_title_changed_handler(move |title| on_title(PopupEvent::Title(title)))
            .with_new_window_req_handler(self.clone().handler(vendor))
            .build_as_child(&window)?;
        let response = NewWindowResponse::Create {
            webview: webview.webview(),
        };
        let popup = Popup {
            webview,
            window,
            vendor,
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
