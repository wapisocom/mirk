//! Shows in the window what a chat made: pages, pictures and documents of its folder, and the dev
//! servers that run on this computer.
//!
//! A page of a project is not to be trusted. It is served from this daemon, so it gets an origin of its
//! own (`sandbox` in its policy), an address that nobody can guess, and only files that a page is made
//! of. It cannot read a file of the folder either: its policy lets it load them, not fetch them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::{json_error, new_id, paths, resolve_local_terminal_target, AppState};

/// Where the files are served.
pub(crate) const PREFIX: &str = "/preview/";
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Messages of the chat in which names and addresses are looked for.
const LAST_MESSAGES: usize = 80;
const MAX_ITEMS: usize = 40;
/// So many names are looked up.
const MAX_NAMES: usize = 1000;
const MAX_OTHER_PAGES: usize = 15;
/// The search for pages in the folder ends after so many entries: a folder can hold a million files.
const MAX_ENTRIES: usize = 4000;
const MAX_DEPTH: usize = 3;
const MAX_TICKETS: usize = 32;
const KNOCK_TIMEOUT: Duration = Duration::from_millis(300);

/// Folders that hold the work of others.
const FOREIGN_FOLDERS: [&str; 8] = [
    "node_modules",
    "target",
    "vendor",
    "venv",
    "__pycache__",
    "bower_components",
    "Library",
    "AppData",
];

/// The files that are shown or that a page loads, with their type. No data: a page cannot read it.
const TYPES: [(&str, &str); 31] = [
    ("html", "text/html; charset=utf-8"),
    ("htm", "text/html; charset=utf-8"),
    ("xhtml", "application/xhtml+xml; charset=utf-8"),
    ("css", "text/css; charset=utf-8"),
    ("js", "text/javascript; charset=utf-8"),
    ("mjs", "text/javascript; charset=utf-8"),
    ("cjs", "text/javascript; charset=utf-8"),
    ("svg", "image/svg+xml; charset=utf-8"),
    ("png", "image/png"),
    ("apng", "image/apng"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
    ("pdf", "application/pdf"),
    ("md", "text/plain; charset=utf-8"),
    ("markdown", "text/plain; charset=utf-8"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("mp3", "audio/mpeg"),
    ("ogg", "audio/ogg"),
    ("wav", "audio/wav"),
    ("m4a", "audio/mp4"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("mov", "video/quicktime"),
];

fn extension_of(path: &Path) -> String {
    let extension = path.extension().and_then(|e| e.to_str());
    extension.unwrap_or_default().to_ascii_lowercase()
}

fn type_of(path: &Path) -> Option<&'static str> {
    let extension = extension_of(path);
    TYPES.iter().find(|(e, _)| *e == extension).map(|(_, t)| *t)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Page,
    Picture,
    Document,
    Text,
}

impl Kind {
    /// What is worth a look of its own.
    fn of(path: &Path) -> Option<Self> {
        Some(match extension_of(path).as_str() {
            "html" | "htm" | "xhtml" => Self::Page,
            "svg" | "png" | "apng" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" => {
                Self::Picture
            }
            "pdf" => Self::Document,
            "md" | "markdown" => Self::Text,
            _ => return None,
        })
    }
}

/// A folder whose files are shown to whoever knows its ticket.
struct Folder {
    root: PathBuf,
    used: Instant,
    /// What was loaded, and when it had been changed last at that time.
    served: HashMap<PathBuf, u64>,
    /// When one of them was seen to be changed, in ms. A new file that is loaded changes nothing.
    changed_at: u64,
}

#[derive(Default)]
pub(crate) struct Previews(std::sync::Mutex<HashMap<String, Folder>>);

impl Previews {
    fn all(&self) -> std::sync::MutexGuard<'_, HashMap<String, Folder>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn ticket(&self, root: &Path) -> String {
        let mut all = self.all();
        if let Some((ticket, folder)) = all.iter_mut().find(|(_, f)| f.root == root) {
            folder.used = Instant::now();
            return ticket.clone();
        }
        if all.len() >= MAX_TICKETS {
            let oldest = all.iter().min_by_key(|(_, f)| f.used);
            if let Some(ticket) = oldest.map(|(ticket, _)| ticket.clone()) {
                all.remove(&ticket);
            }
        }
        let ticket = new_id("p");
        let folder = Folder {
            root: root.to_path_buf(),
            used: Instant::now(),
            served: HashMap::new(),
            changed_at: millis(Ok(SystemTime::now())),
        };
        all.insert(ticket.clone(), folder);
        ticket
    }

    fn root(&self, ticket: &str) -> Option<PathBuf> {
        let mut all = self.all();
        let folder = all.get_mut(ticket)?;
        folder.used = Instant::now();
        Some(folder.root.clone())
    }

    pub(crate) fn knows(&self, path: &str) -> bool {
        let ticket = path.strip_prefix(PREFIX).and_then(|p| p.split('/').next());
        ticket.is_some_and(|ticket| self.all().contains_key(ticket))
    }
}

/// The file of the folder that a page asks for. No hidden ones, none outside, also not through a link.
fn file_in(root: &Path, asked: &str) -> Option<PathBuf> {
    // `:` also opens a second stream of a file on Windows.
    if asked.contains([':', '\\', '\0']) {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in Path::new(asked).components() {
        match part {
            Component::Normal(name) if !name.to_string_lossy().starts_with('.') => path.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if path.is_dir() {
        path.push("index.html");
    }
    let real = paths::canonical(&path).ok()?;
    let real_root = paths::canonical(root).ok()?;
    let inside = real.strip_prefix(&real_root).ok()?;
    let is_hidden = |part: Component<'_>| part.as_os_str().to_string_lossy().starts_with('.');
    let is_allowed = type_of(&real).is_some() && !inside.components().any(is_hidden);
    (is_allowed && real.is_file()).then_some(real)
}

fn modified_at(file: &Path) -> u64 {
    millis(file.metadata().and_then(|m| m.modified()))
}

fn millis(at: std::io::Result<SystemTime>) -> u64 {
    let since = at
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    since.map_or(0, |since| since.as_millis() as u64)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Item {
    /// Below the folder of the chat, with `/`.
    path: String,
    kind: Kind,
    modified_at_ms: u64,
    /// Whether the chat speaks of it. The others are pages that lie in its folder.
    in_chat: bool,
}

/// `name` as a text writes it, as a path below `root`. Texts name files in full, below the folder, or
/// as an address.
fn below(root: &Path, name: &str) -> Option<String> {
    let address = if cfg!(windows) { "file:///" } else { "file://" };
    let name = name.trim().trim_start_matches(address);
    let name = name.trim_start_matches("./").replace('\\', "/");
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    let start = name.get(..root.len());
    let is_inside = start.is_some_and(|start| {
        if cfg!(windows) {
            start.eq_ignore_ascii_case(root)
        } else {
            start == root
        }
    });
    let rest = if is_inside && name[root.len()..].starts_with('/') {
        name[root.len() + 1..].to_string()
    } else {
        name
    };
    let is_plain = !rest.is_empty() && !rest.starts_with('/') && !rest.contains(':');
    (is_plain && !paths::has_parent_segment(&rest)).then_some(rest)
}

/// The words of a text that can name a file: what stands in backticks or in the brackets of a link, and
/// single words.
fn names_in(text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for (i, part) in text.split('`').enumerate() {
        if i % 2 == 1 && !part.contains('\n') {
            names.push(part);
        }
    }
    for part in text.split("](").skip(1) {
        if let Some((target, _)) = part.split_once(')') {
            names.push(target);
        }
    }
    let ends = |c: char| c.is_whitespace() || "()[]<>\"'`*|,;".contains(c);
    names.extend(text.split(ends).filter(|word| word.contains('.')));
    names
        .into_iter()
        .map(|name| name.trim().trim_end_matches(['.', ':', '!', '?']))
        .filter(|name| !name.is_empty() && name.len() < 400)
        .collect()
}

/// Without the colors of a terminal: they can stand in the middle of an address.
fn without_colors(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
        } else if chars.next_if_eq(&'[').is_some() {
            while chars.next().is_some_and(|c| !c.is_ascii_alphabetic()) {}
        }
    }
    plain
}

/// The addresses of servers on this computer, each as `(port, address)`.
fn servers_in(text: &str) -> Vec<(u16, String)> {
    let mut found = Vec::new();
    for scheme in ["http://", "https://"] {
        for (at, _) in text.match_indices(scheme) {
            let rest = &text[at + scheme.len()..];
            let host = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "[::]"]
                .into_iter()
                .find(|host| rest.starts_with(host));
            let Some(rest) = host.and_then(|host| rest[host.len()..].strip_prefix(':')) else {
                continue;
            };
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let Some(port) = rest[..digits].parse().ok().filter(|port| *port != 0) else {
                continue;
            };
            let path = rest[digits..].strip_prefix('/').unwrap_or_default();
            let is_end = |c: char| c.is_whitespace() || "()[]<>\"'`*|,;\\{}".contains(c);
            let path = path.split(is_end).next().unwrap_or_default();
            let path = path.trim_end_matches(['.', ':', '!', '?']);
            // The address `0.0.0.0` listens everywhere, but nobody can open it everywhere.
            found.push((port, format!("{scheme}localhost:{port}/{path}")));
        }
    }
    found
}

/// Pages in the folder, the newest first. A look, not a search: it ends early in a large folder.
fn pages_in(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut pages = Vec::new();
    let mut folders = std::collections::VecDeque::from([(root.to_path_buf(), 0)]);
    let mut left = MAX_ENTRIES;
    while let Some((folder, depth)) = folders.pop_front() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            if left == 0 {
                break;
            }
            left -= 1;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if name.starts_with('.') || kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if depth < MAX_DEPTH && !FOREIGN_FOLDERS.contains(&name.as_ref()) {
                    folders.push_back((entry.path(), depth + 1));
                }
            } else if Kind::of(&entry.path()) == Some(Kind::Page) {
                let modified = millis(entry.metadata().and_then(|m| m.modified()));
                pages.push((entry.path(), modified));
            }
        }
    }
    pages.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    pages
}

/// The files that a chat with these texts can show.
fn items_of(root: &Path, texts: &[String]) -> Vec<Item> {
    let mut items: BTreeMap<String, Item> = BTreeMap::new();
    let mut asked = HashSet::new();
    let mut add = |path: String, in_chat: bool, items: &mut BTreeMap<String, Item>| {
        let is_new = asked.len() < MAX_NAMES && asked.insert(path.to_lowercase());
        if !is_new || items.len() >= MAX_ITEMS {
            return;
        }
        let Some(kind) = Kind::of(Path::new(&path)) else {
            return;
        };
        let Some(file) = file_in(root, &path) else {
            return;
        };
        let modified_at_ms = modified_at(&file);
        let item = Item {
            path: path.clone(),
            kind,
            modified_at_ms,
            in_chat,
        };
        items.insert(path, item);
    };
    // The newest first: they have a place in any case.
    for text in texts.iter().rev() {
        for name in names_in(text) {
            // `index.html:12` names a line.
            let is_line = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
            let name = match name.rsplit_once(':') {
                Some((file, line)) if is_line(line) => file,
                _ => name,
            };
            if Kind::of(Path::new(name)).is_none() {
                continue;
            }
            if let Some(path) = below(root, &name.replace("%20", " ")) {
                add(path, true, &mut items);
            }
        }
    }
    for (page, _) in pages_in(root).into_iter().take(MAX_OTHER_PAGES) {
        if let Some(path) = below(root, &page.to_string_lossy()) {
            add(path, false, &mut items);
        }
    }
    let mut items: Vec<_> = items.into_values().collect();
    let is_page = |item: &Item| item.kind == Kind::Page;
    items.sort_by_key(|item| {
        let newest = std::cmp::Reverse(item.modified_at_ms);
        (!item.in_chat, !is_page(item), newest)
    });
    items
}

/// Whether something listens on this port of this computer.
async fn is_running(port: u16) -> bool {
    let knock = |addr: SocketAddr| async move {
        let connection = tokio::net::TcpStream::connect(addr);
        matches!(
            tokio::time::timeout(KNOCK_TIMEOUT, connection).await,
            Ok(Ok(_))
        )
    };
    let (v4, v6) = tokio::join!(
        knock((Ipv4Addr::LOCALHOST, port).into()),
        knock((Ipv6Addr::LOCALHOST, port).into()),
    );
    v4 || v6
}

fn port_of(headers: &HeaderMap) -> Option<u16> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    host.rsplit_once(':')?.1.parse().ok()
}

/// What there is to see of a chat.
pub(crate) async fn list_handler(
    AxumPath(thread_id): AxumPath<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let (_, root) = match resolve_local_terminal_target(&state, &thread_id) {
        Ok(target) => target,
        Err(refused) => return refused,
    };
    let messages = state.store.last_messages(&thread_id, LAST_MESSAGES);
    let messages = messages.unwrap_or_default().messages;
    let mut texts = Vec::new();
    for message in messages {
        let changed = message.code_diff.map(|diff| diff.file_path);
        texts.extend(changed.map(|path| format!("`{path}`")));
        texts.push(message.content);
    }
    let terminal = state.terminals.snapshot(&thread_id, &root);
    let output: Vec<_> = terminal
        .entries
        .iter()
        .map(|e| without_colors(&e.output))
        .collect();

    // The page of this daemon is no dev server.
    let own = port_of(&headers);
    let mut servers: Vec<(u16, String)> = Vec::new();
    for text in output.iter().rev().chain(texts.iter().rev()) {
        for (port, url) in servers_in(text) {
            if Some(port) != own && !servers.iter().any(|(p, _)| *p == port) {
                servers.push((port, url));
            }
        }
    }
    servers.truncate(12);
    let running = servers.iter().map(|(port, _)| is_running(*port));
    let running = futures_util::future::join_all(running).await;
    let servers: Vec<_> = servers
        .into_iter()
        .zip(running)
        .filter_map(|((_, url), runs)| runs.then_some(url))
        .collect();

    let folder = root.clone();
    let items = tokio::task::spawn_blocking(move || items_of(&folder, &texts)).await;
    Json(serde_json::json!({
        "ticket": state.previews.ticket(&root),
        "folder": root.to_string_lossy(),
        "items": items.unwrap_or_default(),
        "servers": servers,
    }))
    .into_response()
}

/// When the files that are shown were changed last, in ms.
pub(crate) async fn changed_handler(
    AxumPath(ticket): AxumPath<String>,
    State(state): State<AppState>,
) -> Response {
    let over = || json_error(StatusCode::NOT_FOUND, "This preview is over");
    let served = state.previews.all().get(&ticket).map(|f| f.served.clone());
    let Some(served) = served else {
        return over();
    };
    let changed = tokio::task::spawn_blocking(move || {
        let now = served
            .into_iter()
            .map(|(file, was)| (modified_at(&file), file, was));
        // A file that is not there is probably being written.
        let changed = now.filter(|(is, _, was)| *is != 0 && is != was);
        changed.map(|(is, file, _)| (file, is)).collect::<Vec<_>>()
    });
    let changed = changed.await.unwrap_or_default();
    let mut all = state.previews.all();
    let Some(folder) = all.get_mut(&ticket) else {
        return over();
    };
    let mut is_news = false;
    for (file, is) in changed {
        // Another window may have asked at the same time.
        is_news |= folder.served.insert(file, is) != Some(is);
    }
    if is_news {
        let now = millis(Ok(SystemTime::now()));
        folder.changed_at = now.max(folder.changed_at + 1);
    }
    Json(serde_json::json!({ "changed_at_ms": folder.changed_at })).into_response()
}

/// Pages often keep something in the storage of the browser. In a world of its own a page has none and
/// stops at the first try, so it gets one that lasts until it is loaded again.
const STORAGE: &str = r#"<script>(()=>{const box=()=>{const m=new Map,a={getItem:k=>m.get(String(k))??null,setItem:(k,v)=>{m.set(String(k),String(v))},removeItem:k=>{m.delete(String(k))},clear:()=>m.clear(),key:i=>[...m.keys()][i]??null,get length(){return m.size}};return new Proxy(a,{get:(t,k)=>k in t?t[k]:m.get(k),set:(t,k,v)=>(m.set(String(k),String(v)),true),has:(t,k)=>k in t||m.has(k),deleteProperty:(t,k)=>(m.delete(k),true),ownKeys:()=>[...m.keys()],getOwnPropertyDescriptor:(t,k)=>m.has(k)?{value:m.get(k),writable:true,enumerable:true,configurable:true}:undefined})};for(const n of["localStorage","sessionStorage"])try{window[n]}catch{Object.defineProperty(window,n,{configurable:true,value:box()})}try{document.cookie}catch{const c=new Map;Object.defineProperty(document,"cookie",{configurable:true,get:()=>[...c].map(p=>p.join("=")).join("; "),set:t=>{const[p,...r]=String(t).split(";"),i=p.indexOf("="),k=p.slice(0,i).trim(),o=r.join(";");/max-age=(0|-)/i.test(o)||Date.parse((/expires=([^;]*)/i.exec(o)||[])[1])<Date.now()?c.delete(k):c.set(k,p.slice(i+1).trim())}})}document.currentScript.remove()})()</script>"#;

/// The page with [`STORAGE`], which comes before its own scripts and behind the line that says what
/// kind of page it is.
fn with_storage(page: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&page) else {
        return page;
    };
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    while let Some((_, after)) = rest
        .strip_prefix("<!--")
        .and_then(|rest| rest.split_once("-->"))
    {
        rest = after.trim_start();
    }
    let is_kind = |start: &str| start.eq_ignore_ascii_case("<!doctype");
    let begin = rest.get(..9).filter(|start| is_kind(start));
    let kind = begin.and_then(|_| rest.find('>')).map(|end| end + 1);
    let at = match kind {
        Some(end) => text.len() - rest.len() + end,
        None => text.len() - text.trim_start_matches('\u{feff}').len(),
    };
    [&page[..at], STORAGE.as_bytes(), &page[at..]].concat()
}

/// A part of a file: a player asks for one to go to a place in it.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    Whole,
    Bytes(std::ops::Range<usize>),
    /// The file has no such part.
    Nothing,
}

impl Part {
    fn asked_for(headers: &HeaderMap, length: usize) -> Self {
        // It would need a mark of the file, which it does not get here.
        if headers.contains_key(header::IF_RANGE) {
            return Self::Whole;
        }
        let asked = headers.get(header::RANGE).and_then(|r| r.to_str().ok());
        let ends = asked.and_then(|r| r.trim().strip_prefix("bytes=")?.split_once('-'));
        let Some((first, last)) = ends else {
            return Self::Whole;
        };
        let part = match (first.trim().parse::<usize>(), last.trim().parse::<usize>()) {
            (Ok(first), Ok(last)) if first <= last => first..last.saturating_add(1).min(length),
            (Ok(first), Err(_)) if last.trim().is_empty() => first..length,
            (Err(_), Ok(count)) if first.trim().is_empty() => length.saturating_sub(count)..length,
            // Several parts, or no such words.
            _ => return Self::Whole,
        };
        if part.start < part.end {
            Self::Bytes(part)
        } else {
            Self::Nothing
        }
    }
}

/// What a page asked for.
enum Found {
    Page(Vec<u8>),
    File(std::fs::File, u64),
}

const PIECE_BYTES: usize = 256 * 1024;

/// A phone can take minutes for a film. Only what it takes next is in the memory.
fn piece_by_piece(mut file: std::fs::File, part: std::ops::Range<usize>) -> Body {
    use std::io::{Read, Seek, SeekFrom};
    let start = SeekFrom::Start(part.start as u64);
    if let Err(err) = file.seek(start) {
        return Body::from_stream(futures_util::stream::iter([Err::<Vec<u8>, _>(err)]));
    }
    let pieces =
        futures_util::stream::try_unfold((file, part.len()), |(mut file, left)| async move {
            if left == 0 {
                return Ok(None);
            }
            let read = tokio::task::spawn_blocking(move || {
                let mut piece = vec![0; left.min(PIECE_BYTES)];
                // A file that became shorter ends the answer with an error: its length is told by now.
                file.read_exact(&mut piece).map(|()| (piece, file))
            });
            let (piece, file) = read.await.map_err(std::io::Error::other)??;
            let left = left - piece.len();
            Ok::<_, std::io::Error>(Some((piece, (file, left))))
        });
    Body::from_stream(pieces)
}

pub(crate) async fn file_handler(
    AxumPath((ticket, asked)): AxumPath<(String, String)>,
    uri: axum::http::Uri,
    State(state): State<AppState>,
    asked_with: HeaderMap,
) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "There is no such file here.").into_response();
    // The ticket in another spelling: the gate did not take this for a page that is shown.
    if !state.previews.knows(uri.path()) {
        return not_found();
    }
    let Some(root) = state.previews.root(&ticket) else {
        return not_found();
    };
    let is_named_as_file = !uri.path().ends_with('/');
    let read = tokio::task::spawn_blocking(move || {
        let file = file_in(&root, &asked)?;
        if is_named_as_file && root.join(&asked).is_dir() {
            return Some(None);
        }
        // Before it is read, so that a change after that is seen.
        let modified = modified_at(&file);
        let open = std::fs::File::open(&file).ok()?;
        let length = open.metadata().ok()?.len();
        // A page is changed before it is sent, so it has to be there as a whole. A film does not.
        let is_page = type_of(&file).is_some_and(|kind| kind.starts_with("text/html"));
        let found = if is_page {
            let page = (length <= MAX_FILE_BYTES).then(|| std::fs::read(&file).ok());
            Found::Page(with_storage(page.flatten()?))
        } else {
            Found::File(open, length)
        };
        Some(Some((file, modified, found)))
    });
    let (file, modified, found) = match read.await {
        Ok(Some(Some(read))) => read,
        // The page of a folder. Its files are found only below the address of the folder.
        Ok(Some(None)) => {
            let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
            let folder = format!("{}/{query}", uri.path());
            let mut response = axum::response::Redirect::temporary(&folder).into_response();
            let no_store = HeaderValue::from_static("no-store");
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, no_store);
            return response;
        }
        _ => return not_found(),
    };
    let content_type = type_of(&file).unwrap_or("application/octet-stream");
    if let Some(folder) = state.previews.all().get_mut(&ticket) {
        if folder.served.len() < 500 {
            folder.served.entry(file).or_insert(modified);
        }
    }
    let length = match &found {
        Found::Page(page) => page.len(),
        Found::File(_, length) => usize::try_from(*length).unwrap_or(usize::MAX),
    };
    let (status, part, range) = match Part::asked_for(&asked_with, length) {
        Part::Whole => (StatusCode::OK, 0..length, None),
        Part::Bytes(part) => {
            let range = format!("bytes {}-{}/{length}", part.start, part.end - 1);
            (StatusCode::PARTIAL_CONTENT, part, Some(range))
        }
        Part::Nothing => {
            let range = format!("bytes */{length}");
            (StatusCode::RANGE_NOT_SATISFIABLE, 0..0, Some(range))
        }
    };
    let size = part.len();
    let body = match found {
        Found::Page(page) => Body::from(page[part].to_vec()),
        Found::File(file, _) => piece_by_piece(file, part),
    };
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(range) = range.and_then(|range| HeaderValue::from_str(&range).ok()) {
        headers.insert(header::CONTENT_RANGE, range);
    }
    response
}

/// Puts the page into a world of its own. It may load the files of its folder and things from the
/// internet, as in a browser. It may not ask this computer for anything, and it cannot read what it
/// loads from the folder.
///
/// `origin` is where Mirk itself is found, and `is_far` that the browser is not on this computer.
pub(crate) fn protect(headers: &mut HeaderMap, path: &str, origin: Option<&str>, is_far: bool) {
    let kind = headers.get(header::CONTENT_TYPE);
    let kind = kind.and_then(|kind| kind.to_str().ok());
    let kind = kind.unwrap_or_default().to_string();
    // Modules and fonts are only loaded from where it is allowed in so many words.
    let is_part = ["text/javascript", "text/css", "font/"]
        .iter()
        .any(|part| kind.starts_with(part));
    let mut set = |name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(header::HeaderName::from_static(name), value);
        }
    };
    set("x-content-type-options", "nosniff");
    set("referrer-policy", "no-referrer");
    // The page has another origin than its files.
    set("cross-origin-resource-policy", "cross-origin");
    if is_part {
        set("access-control-allow-origin", "null");
    }
    set(
        "permissions-policy",
        "camera=(), geolocation=(), payment=(), usb=(), microphone=()",
    );
    let ticket = path.strip_prefix(PREFIX).and_then(|p| p.split('/').next());
    let is_plain = |ticket: &&str| {
        let mut all = ticket.bytes();
        all.all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let ticket = ticket.filter(is_plain);
    let own = match (origin, ticket) {
        (Some(origin), Some(ticket)) => format!("{origin}{PREFIX}{ticket}/"),
        _ => String::new(),
    };
    if kind == "application/pdf" {
        // The reader for these is a page of the browser, which does not work in a sandbox.
        set("content-security-policy", "frame-ancestors 'self'");
        return;
    }
    // Elsewhere, the address of Mirk is one that people know. A page that gets a window of its own
    // there could ask for the password.
    let escape = if is_far {
        ""
    } else {
        " allow-popups-to-escape-sandbox"
    };
    let policy = format!(
        "sandbox allow-scripts allow-forms allow-modals allow-popups{escape}; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https: {own}; \
style-src 'unsafe-inline' data: https: {own}; img-src data: blob: https: {own}; \
font-src data: https: {own}; media-src data: blob: https: {own}; connect-src data: blob: https: wss:; \
worker-src blob:; frame-src https: {own}; object-src 'none'; form-action https:; base-uri {base}",
        base = if own.is_empty() { "'none'" } else { &own },
    );
    set("content-security-policy", &policy);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_gets_its_storage_before_its_own_scripts() {
        let with = |page: &str| String::from_utf8(with_storage(page.into())).unwrap();
        let page = "<!-- by me -->\n<!DOCTYPE html><html><script>a()</script>";
        let (kind, rest) = page.split_at(page.find("<html>").unwrap());
        assert_eq!(with(page), format!("{kind}{STORAGE}{rest}"));
        assert_eq!(with("<b>ö</b>"), format!("{STORAGE}<b>ö</b>"));
        assert_eq!(with("\u{feff}<b>"), format!("\u{feff}{STORAGE}<b>"));
        assert_eq!(with("<!-- open"), format!("{STORAGE}<!-- open"));
        assert_eq!(with(""), STORAGE);
        assert_eq!(
            with_storage(vec![0xff, 0xfe, b'<', 0]),
            [0xff, 0xfe, b'<', 0]
        );
    }

    #[test]
    fn a_player_gets_the_part_that_it_asks_for() {
        let part = |asked: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::RANGE, asked.parse().unwrap());
            Part::asked_for(&headers, 10)
        };
        assert_eq!(Part::asked_for(&HeaderMap::new(), 10), Part::Whole);
        assert_eq!(part("bytes=0-1"), Part::Bytes(0..2));
        assert_eq!(part("bytes=4-"), Part::Bytes(4..10));
        assert_eq!(part("bytes=4-99"), Part::Bytes(4..10));
        assert_eq!(part("bytes=-3"), Part::Bytes(7..10));
        assert_eq!(part("bytes=-99"), Part::Bytes(0..10));
        for nothing in ["bytes=10-", "bytes=-0", "bytes=12-14"] {
            assert_eq!(part(nothing), Part::Nothing, "{nothing}");
        }
        for unknown in ["bytes=5-2", "bytes=0-1,3-4", "bytes=-", "lines=1-2", "x"] {
            assert_eq!(part(unknown), Part::Whole, "{unknown}");
        }
    }

    #[test]
    fn a_text_names_files_in_many_ways() {
        let text = "See `my page.html` and [the logo](img/logo.svg), or open index.html:12.\n```\nx.html\n```";
        let names = names_in(text);
        for name in ["my page.html", "img/logo.svg", "index.html:12", "x.html"] {
            assert!(names.contains(&name), "{name}: {names:?}");
        }
        assert!(names_in("Nothing here.").iter().all(|n| *n == "here"));
    }

    #[test]
    fn a_name_is_taken_below_the_folder_only() {
        let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let full = format!("{}/a/b.html", root.display());
        assert_eq!(below(root, &full).as_deref(), Some("a/b.html"));
        let address = format!("file://{}{full}", if cfg!(windows) { "/" } else { "" });
        assert_eq!(below(root, &address).as_deref(), Some("a/b.html"));
        assert_eq!(below(root, "./a/b.html").as_deref(), Some("a/b.html"));
        assert_eq!(below(root, r"a\b.html").as_deref(), Some("a/b.html"));
        for outside in [
            "../b.html",
            "/etc/b.html",
            "D:/b.html",
            "http://x/b.html",
            "",
        ] {
            assert_eq!(below(root, outside), None, "{outside}");
        }
        let beside = format!("{}2/b.html", root.display());
        assert_eq!(below(root, &beside), None);
    }

    #[test]
    fn servers_are_found_in_the_output_of_their_tools() {
        let vite = without_colors(
            "  \u{1b}[32m➜\u{1b}[39m  Local:   \u{1b}[36mhttp://localhost:\u{1b}[1m5173\u{1b}[22m/\u{1b}[39m",
        );
        assert_eq!(servers_in(&vite), [(5173, "http://localhost:5173/".into())]);
        let text = "Serving on http://0.0.0.0:8000 (http://[::]:8000/), docs: https://localhost:3000/a?b=1.";
        let found: Vec<_> = servers_in(text).into_iter().map(|(_, url)| url).collect();
        assert_eq!(
            found,
            [
                "http://localhost:8000/",
                "http://localhost:8000/",
                "https://localhost:3000/a?b=1"
            ]
        );
        for other in [
            "http://localhost.evil.com:80/",
            "http://localhost/",
            "http://localhost:0/",
            "http://localhost:99999/",
            "http://example.com:3000",
        ] {
            assert_eq!(servers_in(other), [], "{other}");
        }
    }

    #[test]
    fn old_tickets_end_when_there_are_too_many() {
        let previews = Previews::default();
        let first = previews.ticket(Path::new("a"));
        assert_eq!(previews.ticket(Path::new("a")), first);
        for i in 0..MAX_TICKETS {
            previews.ticket(Path::new(&i.to_string()));
        }
        assert!(previews.root(&first).is_none());
        assert!(!previews.knows(&format!("{PREFIX}{first}/index.html")));
        assert_eq!(previews.all().len(), MAX_TICKETS);
    }
}
