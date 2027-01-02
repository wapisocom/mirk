//! Mirk's page on the internet: an address, a password, and a certificate that browsers trust.
//!
//! Mirk itself still listens only on this computer. This is a door beside it, which the person opens
//! with `mirk web on`. It has its own connections (`door`), decides what comes in (`gate`), knows who
//! is signed in (`sign_in`), and gets its certificate itself (`acme`, `der`).

mod acme;
mod beside;
mod der;
mod door;
mod gate;
mod sign_in;
#[cfg(test)]
mod tests;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, TimeDelta, Utc};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::ServerConfig;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub use acme::terms;

use crate::{auth, json_error, preview, AppState};
use sign_in::{Hashed, Known, Secrets, Sessions, Tries};

/// A request that came through the door. The gate has checked it.
#[derive(Clone)]
pub(crate) struct ViaDoor {
    /// `https://203.0.113.7`
    pub(crate) origin: Arc<str>,
    /// Otherwise it may only load a file of a page that is shown.
    pub(crate) is_signed_in: bool,
    /// Turns true when the session ends.
    pub(crate) ended: Option<watch::Receiver<bool>>,
}

/// What the door is called: what people type into their browser, and what the certificate names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Name {
    Ip(IpAddr),
    Dns(String),
}

impl Name {
    /// Takes what a person types or copies, also with `https://` before it.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim().to_ascii_lowercase();
        let text = text.strip_prefix("https://").unwrap_or(&text);
        let text = text.strip_prefix("http://").unwrap_or(text);
        let text = text.split('/').next().unwrap_or_default();
        let inner = text.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
        if let Ok(ip) = inner.unwrap_or(text).parse::<IpAddr>() {
            return Ok(Self::Ip(ip.to_canonical()));
        }
        let text = text.trim_end_matches('.');
        let is_part = |part: &str| {
            let is_sign = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
            (1..=63).contains(&part.len())
                && part.bytes().all(is_sign)
                && !part.starts_with('-')
                && !part.ends_with('-')
        };
        let has_letters = |part: &str| part.bytes().any(|b| b.is_ascii_lowercase());
        let is_name = text.len() <= 253
            && text.contains('.')
            && text.split('.').all(is_part)
            && text.rsplit('.').next().is_some_and(has_letters);
        if !is_name {
            bail!("\"{text}\" is no address and no domain.");
        }
        Ok(Self::Dns(text.to_string()))
    }

    /// As it stands in an address.
    pub fn host(&self) -> String {
        match self {
            Self::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            _ => self.to_string(),
        }
    }

    /// Whether others can reach it from the internet.
    pub fn is_public(&self) -> bool {
        match self {
            Self::Ip(IpAddr::V4(ip)) => is_public_v4(*ip),
            Self::Ip(IpAddr::V6(ip)) => is_public_v6(*ip),
            Self::Dns(name) => {
                let end = name.rsplit('.').next().unwrap_or_default();
                let inside = ["local", "localhost", "lan", "internal", "test", "arpa"];
                !inside.contains(&end) && !name.ends_with(".home")
            }
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Ip(ip) => ip.fmt(f),
            Self::Dns(name) => name.fmt(f),
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let is_inside = ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b));
    !is_inside && a != 0 && a < 224
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    // Only this part is given out. It also holds the examples of books.
    a & 0xe000 == 0x2000 && !(a == 0x2001 && b == 0x0db8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// Only the administrator may open the port.
    Permission,
    /// Another program has the port.
    Taken,
    /// Another web server has the port 80, and the proof does not get through it.
    NoWay,
    /// Nobody can come in from outside.
    Unreachable,
    /// The domain leads nowhere yet.
    NoName,
    /// Something answers at the address, but it is not this Mirk.
    SomeoneElse,
    /// Too many certificates were asked for.
    Limited,
    NoInternet,
    Clock,
    /// The address only counts inside a network, or is none.
    Address,
    Other,
}

/// Why the door does not open, or stays open for only so long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub why: Why,
    pub detail: String,
    /// Before that it makes no sense, in seconds since 1970.
    pub again_at: Option<i64>,
}

impl Failure {
    fn new(why: Why, detail: String) -> Self {
        Self {
            why,
            detail,
            again_at: None,
        }
    }

    fn other(detail: String) -> Self {
        Self::new(Why::Other, detail)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(err: anyhow::Error) -> Self {
        Self::other(format!("{err:#}"))
    }
}

/// What `web.json` holds.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    is_on: bool,
    #[serde(flatten)]
    place: Place,
    password: Option<Hashed>,
    sessions: Sessions,
}

/// Where the page is, and how its certificate gets there.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Place {
    name: Option<String>,
    /// The port of the page, if not 443.
    port: Option<u16>,
    /// Port 80 was free when the person opened the page. Otherwise it belongs to another web server.
    /// That one can start later than Mirk, and would find its port taken.
    has_80: bool,
    /// What the web server on port 80 gives out.
    folder: Option<PathBuf>,
    /// Where certificates come from, if not from Let's Encrypt.
    directory: Option<String>,
    /// The terms that the person has agreed to.
    agreed_to: Option<String>,
}

/// A certificate with what has to be known about it.
#[derive(Clone)]
struct Certificate {
    name: Name,
    config: Arc<ServerConfig>,
    until: i64,
    renew_at: i64,
}

/// What does not work now.
#[derive(Clone)]
struct Trouble {
    failure: Failure,
    since: i64,
    /// How often it failed in a row.
    count: usize,
    /// When to try again. The clock of the computer can be set meanwhile, this one not.
    next: Instant,
}

#[derive(Default)]
struct Live {
    /// Ends what listens. There is one for each time the door opens.
    closing: Option<watch::Sender<bool>>,
    /// What listens. The ports are free again when these have ended.
    listeners: Vec<JoinHandle<()>>,
    /// The same for port 80.
    on_80: Option<JoinHandle<()>>,
    port: u16,
    /// The page is not on 443, so the proof has to go over port 80.
    is_beside: bool,
    /// Port 80 is ours.
    has_80: bool,
    /// Why not.
    no_80: Option<std::io::ErrorKind>,
    /// The folder of the other web server through which the proof goes.
    through: Option<PathBuf>,
    certificate: Option<Certificate>,
    proof: Option<Arc<ServerConfig>>,
    /// The proof over port 80: what is asked for, and the answer.
    word: Option<(String, String)>,
    trouble: Option<Trouble>,
}

/// Where the door listens. In each list, the first that works counts.
#[derive(Clone)]
struct Ports {
    page: Vec<SocketAddr>,
    /// When another program has the one above, these in turn.
    beside: Vec<Vec<SocketAddr>>,
    redirect: Vec<SocketAddr>,
    /// Where the other web server answers, if not at the name.
    other: Option<SocketAddr>,
    /// How long a new certificate is used at least, whatever it says itself.
    at_least: Duration,
}

impl Ports {
    fn usual() -> Self {
        let on = |port| {
            vec![
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
            ]
        };
        Self {
            page: on(443),
            // Two that most networks let out.
            beside: vec![on(8443), on(7443)],
            redirect: on(80),
            other: None,
            at_least: Duration::from_secs(60 * 60),
        }
    }
}

pub struct Web {
    folder: PathBuf,
    ports: Ports,
    kept: Mutex<Kept>,
    live: RwLock<Live>,
    tries: Mutex<Tries>,
    strangers: Arc<door::Strangers>,
    /// How far the clock of this computer is behind, in seconds.
    behind: std::sync::atomic::AtomicI64,
    /// Opening and closing happen one after the other.
    changing: tokio::sync::Mutex<()>,
    /// Tells the one who looks after the door that something has changed.
    changed: Notify,
    app: std::sync::OnceLock<App>,
}

struct App {
    router: Router,
    previews: Arc<preview::Previews>,
    shutdown: watch::Receiver<bool>,
}

/// What `mirk web on` asks for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct On {
    pub name: String,
    /// For the page, instead of 443.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The address of the terms that the person has agreed to.
    pub agreed_to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Do {
    On(On),
    Off,
    Password,
}

/// The answer to all three.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Done {
    pub address: Option<String>,
    /// Shown once. Nothing when there is one already.
    pub password: Option<String>,
}

fn seconds(count: i64) -> Duration {
    Duration::from_secs(u64::try_from(count).unwrap_or_default())
}

const HOUR: i64 = 60 * 60;
/// How long to wait after the first failures in a row, in seconds.
const WAITS: [i64; 3] = [60, 10 * 60, 100 * 60];
const LATER_WAIT: i64 = 4 * HOUR;
const NOT_80: &str = "Port 80 may not be opened.";
const LONGEST_WAIT: i64 = 7 * 24 * HOUR;
/// Smaller differences between two clocks are normal.
const CLOCK_MAY_DIFFER: i64 = 5 * 60;
/// After so long the page tells about it.
const TELL_AFTER: i64 = 24 * HOUR;

impl Web {
    /// `folder` belongs to the door alone.
    pub fn load(folder: &Path) -> Result<Arc<Self>> {
        Self::with_ports(folder, Ports::usual())
    }

    fn with_ports(folder: &Path, ports: Ports) -> Result<Arc<Self>> {
        let path = folder.join("web.json");
        let kept = match std::fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).unwrap_or_else(|err| {
                // Mirk itself has to start all the same. The page stays closed.
                warn!("web: {} cannot be read: {err}", path.display());
                let _ = std::fs::rename(&path, path.with_extension("broken"));
                Kept::default()
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(err) => return Err(err).context(path.display().to_string()),
        };
        Ok(Arc::new(Self {
            folder: folder.to_path_buf(),
            ports,
            kept: Mutex::new(kept),
            live: RwLock::default(),
            tries: Mutex::default(),
            strangers: Arc::default(),
            behind: 0.into(),
            changing: tokio::sync::Mutex::default(),
            changed: Notify::new(),
            app: std::sync::OnceLock::new(),
        }))
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn live(&self) -> std::sync::RwLockReadGuard<'_, Live> {
        self.live.read().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&self) -> std::sync::RwLockWriteGuard<'_, Live> {
        self.live.write().unwrap_or_else(|e| e.into_inner())
    }

    fn tries(&self) -> MutexGuard<'_, Tries> {
        self.tries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn strangers(&self) -> &Arc<door::Strangers> {
        &self.strangers
    }

    /// The time, also when the clock of this computer is wrong.
    fn now(&self) -> DateTime<Utc> {
        let behind = self.behind.load(std::sync::atomic::Ordering::Relaxed);
        Utc::now() + TimeDelta::seconds(behind)
    }

    /// Writes a file that only this user can read, whole or not at all.
    fn write(&self, name: &str, text: &str) -> Result<()> {
        auth::ensure_private_dir(&self.folder)?;
        let path = self.folder.join(name);
        let beside = self.folder.join(format!("{name}.new"));
        auth::write_private_file(&beside, text)?;
        std::fs::rename(&beside, &path).with_context(|| format!("Cannot write {}", path.display()))
    }

    fn save(&self, kept: &Kept) -> Result<()> {
        self.write("web.json", &serde_json::to_string_pretty(kept)?)
    }

    /// For what goes on when it cannot be saved. The next time it is saved again.
    fn save_or_warn(&self, kept: &Kept) {
        if let Err(err) = self.save(kept) {
            warn!("web: saving failed: {err:#}");
        }
    }

    // ---- what the gate asks ----

    fn name(&self) -> Option<Name> {
        Name::parse(self.kept().place.name.as_deref()?).ok()
    }

    fn host(&self) -> String {
        self.name().map(|name| name.host()).unwrap_or_default()
    }

    /// `https://203.0.113.7`
    fn origin(&self) -> Arc<str> {
        let host = self.host();
        // One after the other: whoever holds both locks takes `kept` first.
        let port = self.live().port;
        let port = match port {
            0 => self.kept().place.port.unwrap_or(443),
            port => port,
        };
        match port {
            443 => format!("https://{host}").into(),
            port => format!("https://{host}:{port}").into(),
        }
    }

    fn is_host(&self, host: &str) -> bool {
        let (ours, port) = (self.host(), self.live().port);
        let host = host.to_ascii_lowercase();
        !ours.is_empty() && ((port == 443 && host == ours) || host == format!("{ours}:{port}"))
    }

    fn shows(&self, path: &str) -> bool {
        let app = self.app.get();
        app.is_some_and(|app| app.previews.knows(path))
    }

    fn is_password(&self, typed: &str) -> bool {
        let password = self.kept().password.clone();
        password.is_some_and(|password| password.is_of(typed))
    }

    /// `None` when the password is another one by now.
    fn begin_session(
        &self,
        typed: &str,
        from: IpAddr,
        device: &str,
        before: Option<&str>,
    ) -> Result<Option<Secrets>> {
        let mut kept = self.kept();
        // Looked at again under the same lock. Otherwise a sign-in could slip through just while a
        // new password throws everybody out.
        if !kept.password.as_ref().is_some_and(|now| now.is_of(typed)) {
            return Ok(None);
        }
        let now = Utc::now().timestamp();
        // The same browser signs in again: what it had is of no use any more.
        if let Some(before) = before {
            kept.sessions.end(before, now);
        }
        let secrets = kept.sessions.begin(from, device, now)?;
        self.save(&kept)?;
        Ok(Some(secrets))
    }

    fn find_session(&self, cookie: &str, key: Option<&str>, from: IpAddr) -> Option<Known> {
        let mut kept = self.kept();
        let known = kept
            .sessions
            .find(cookie, key, from, Utc::now().timestamp())?;
        if known.is_old && known.has_key {
            self.save_or_warn(&kept);
        }
        Some(known)
    }

    fn is_used_from(&self, from: IpAddr, within: i64) -> bool {
        let now = Utc::now().timestamp();
        self.kept().sessions.is_used_from(from, now, within)
    }

    fn end_session(&self, cookie: &str) {
        let mut kept = self.kept();
        kept.sessions.end(cookie, Utc::now().timestamp());
        self.save_or_warn(&kept);
    }

    fn end_all_sessions(&self) {
        let mut kept = self.kept();
        kept.sessions.end_all();
        self.save_or_warn(&kept);
    }

    /// The certificate for browsers, as long as it is good.
    fn certificate(&self) -> Option<Arc<ServerConfig>> {
        let now = self.now().timestamp();
        let live = self.live();
        let certificate = live.certificate.as_ref()?;
        (now < certificate.until).then(|| Arc::clone(&certificate.config))
    }

    fn proof(&self) -> Option<Arc<ServerConfig>> {
        self.live().proof.clone()
    }

    // ---- opening and closing ----

    /// Keeps what the door needs, and opens it when it was open before.
    pub(crate) fn start(
        self: &Arc<Self>,
        router: Router,
        previews: Arc<preview::Previews>,
        shutdown: watch::Receiver<bool>,
    ) {
        let app = App {
            router,
            previews,
            shutdown,
        };
        if self.app.set(app).is_ok() {
            tokio::spawn(Arc::clone(self).keep());
        }
    }

    /// Opens the page, or moves it. Until everything for it is there, what worked before goes on, and
    /// when something is missing it stays. `asker` is gone when nobody waits for the answer any more.
    async fn on(self: &Arc<Self>, ask: On, asker: &watch::Receiver<()>) -> Result<Done, Failure> {
        let _one = self.changing.lock().await;
        let name = Name::parse(&ask.name).map_err(|err| Failure {
            why: Why::Address,
            ..err.into()
        })?;
        if !name.is_public() && ask.directory.is_none() {
            let text = format!("{name} cannot be reached from the internet.");
            return Err(Failure::new(Why::Address, text));
        }
        let (before, was_on) = {
            let kept = self.kept();
            (kept.place.clone(), kept.is_on)
        };
        let is_same = was_on && before.name == Some(name.to_string());
        let mut place = Place {
            name: Some(name.to_string()),
            agreed_to: Some(ask.agreed_to),
            directory: ask.directory,
            ..before.clone()
        };
        if let Some(port) = ask.port {
            place.port = (port != 443).then_some(port);
        }
        let (had, moves, had_80) = {
            let live = self.live();
            let is_open = live.closing.is_some();
            let moves = is_open && ask.port.is_some_and(|port| port != live.port);
            let had = is_open.then(|| (live.certificate.clone(), live.trouble.clone()));
            (had, moves, live.has_80)
        };
        if moves {
            self.close().await;
        }
        let may_move = ask.port.is_none();
        let stays = is_same && had.is_some() && !moves;
        let done = match self.prepare(&name, &mut place, may_move).await {
            // It counts from now on, whoever waits: the page is open already and has its password.
            Ok(certificate) if stays => {
                self.change().certificate = Some(certificate.clone());
                self.settle(place, certificate).map_err(Failure::from)
            }
            // The certificate is kept, so the next time is quick. But nobody would see the password,
            // and whoever pressed Ctrl+C does not want an open page.
            Ok(_) if asker.has_changed().is_err() => {
                Err(Failure::other("Nobody waits for the answer.".into()))
            }
            Ok(certificate) => self.settle(place, certificate).map_err(Failure::from),
            Err(failure) => Err(failure),
        };
        match &done {
            Ok(done) => {
                let address = done.address.as_deref().unwrap_or_default();
                info!("web: open at {address}");
            }
            Err(failure) => match had {
                Some((certificate, trouble)) if moves => {
                    self.close().await;
                    let mut before = before;
                    let back = self.listen(&mut before, None).await;
                    let mut live = self.change();
                    (live.certificate, live.trouble) = (certificate, trouble);
                    drop(live);
                    if let Err(failure) = back {
                        self.note(Err(failure));
                    }
                }
                Some(_) => {
                    if !had_80 {
                        self.leave_80().await;
                    }
                    if is_same {
                        // It was a try like the ones that Mirk makes by itself.
                        self.note(Err(failure.clone()));
                    }
                }
                None => {
                    let trouble = self.live().trouble.clone();
                    self.close().await;
                    self.change().trouble = trouble;
                }
            },
        }
        self.changed.notify_one();
        done
    }

    /// Listens, and gets a certificate unless there is one that is good.
    async fn prepare(
        self: &Arc<Self>,
        name: &Name,
        place: &mut Place,
        may_move: bool,
    ) -> Result<Certificate, Failure> {
        self.listen(place, Some(may_move)).await?;
        match self.good_certificate(name) {
            Some(good) => Ok(good),
            None => self.get_certificate(name, place, true).await,
        }
    }

    /// From here on the page is at the new place. All of it, or nothing.
    fn settle(&self, place: Place, certificate: Certificate) -> Result<Done> {
        let mut password = None;
        let mut kept = self.kept();
        let mut new = kept.clone();
        new.place = place;
        new.is_on = true;
        if new.password.is_none() {
            let made = sign_in::new_password()?;
            new.password = Some(Hashed::of(&made)?);
            password = Some(made);
        }
        self.save(&new)?;
        *kept = new;
        drop(kept);
        let mut live = self.change();
        live.certificate = Some(certificate);
        live.trouble = None;
        drop(live);
        Ok(Done {
            address: Some(self.origin().to_string()),
            password,
        })
    }

    async fn off(&self) -> Result<Done, Failure> {
        // At once, also while a certificate is on its way. That can take minutes.
        self.close().await;
        self.end_all_sessions();
        let _one = self.changing.lock().await;
        self.close().await;
        let mut kept = self.kept();
        kept.is_on = false;
        kept.sessions.end_all();
        self.save(&kept).map_err(|err| {
            Failure::other(format!(
                "The page is closed, but it opens again when Mirk starts: {err:#}"
            ))
        })?;
        info!("web: closed");
        Ok(Done::default())
    }

    /// Makes a new password. Everybody has to sign in again.
    fn renew_password(&self) -> Result<Done, Failure> {
        let password = sign_in::new_password()?;
        let mut kept = self.kept();
        kept.password = Some(Hashed::of(&password)?);
        kept.sessions.end_all();
        self.save(&kept)?;
        let is_on = kept.is_on;
        drop(kept);
        info!("web: there is a new password");
        Ok(Done {
            address: is_on.then(|| self.origin().to_string()),
            password: Some(password),
        })
    }

    /// Nothing listens any more when this is done. Who is connected gets a last answer.
    async fn close(&self) {
        let live = std::mem::take(&mut *self.change());
        if let Some(closing) = live.closing {
            closing.send_replace(true);
        }
        for listener in live.listeners.into_iter().chain(live.on_80) {
            let _ = listener.await;
        }
    }

    /// Gives port 80 back.
    async fn leave_80(&self) {
        let listener = {
            let mut live = self.change();
            live.has_80 = false;
            live.on_80.take()
        };
        if let Some(listener) = listener {
            listener.abort();
            let _ = listener.await;
        }
    }

    async fn bind(all: &[SocketAddr]) -> std::io::Result<TcpListener> {
        let mut result = Err(std::io::ErrorKind::AddrNotAvailable.into());
        for at in all {
            result = TcpListener::bind(at).await;
            // The next one only helps a computer that has no addresses of the sixth version.
            let is_final = |err: &std::io::Error| {
                use std::io::ErrorKind::{AddrInUse, PermissionDenied};
                matches!(err.kind(), AddrInUse | PermissionDenied)
            };
            if result.as_ref().map_or_else(is_final, |_| true) {
                break;
            }
        }
        result
    }

    /// The port of the page, and whether it is another one than usual.
    async fn bind_page(
        &self,
        port: Option<u16>,
        may_move: bool,
    ) -> std::io::Result<(TcpListener, bool)> {
        if let Some(port) = port {
            let mut all = self.ports.page.clone();
            all.iter_mut().for_each(|at| at.set_port(port));
            return Ok((Self::bind(&all).await?, true));
        }
        let mut result = Self::bind(&self.ports.page).await.map(|tcp| (tcp, false));
        for beside in self.ports.beside.iter().filter(|_| may_move) {
            match &result {
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    result = Self::bind(beside).await.map(|tcp| (tcp, true));
                }
                _ => break,
            }
        }
        result
    }

    /// `asked`: the person is there. Then port 80 is tried too, and with `true` the page can get
    /// another port. Without, everything is as it was.
    async fn listen(
        self: &Arc<Self>,
        place: &mut Place,
        asked: Option<bool>,
    ) -> Result<(), Failure> {
        let app = self.app.get();
        let app = app.ok_or_else(|| Failure::other("Mirk is still starting.".into()))?;
        if self.live().closing.is_none() {
            let bound = self.bind_page(place.port, asked == Some(true)).await;
            let (page, is_beside) = bound.map_err(|err| {
                let why = match err.kind() {
                    std::io::ErrorKind::PermissionDenied => Why::Permission,
                    std::io::ErrorKind::AddrInUse => Why::Taken,
                    _ => Why::Other,
                };
                Failure::new(why, err.to_string())
            })?;
            let port = page.local_addr().map_err(anyhow::Error::from)?.port();
            let closing = watch::Sender::new(false);
            let listener = tokio::spawn(door::listen(
                Arc::clone(self),
                app.router.clone(),
                page,
                closing.subscribe(),
            ));
            // The door closes with Mirk.
            let mut shutdown = app.shutdown.clone();
            let with_mirk = closing.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = shutdown.wait_for(|stop| *stop) => drop(with_mirk.send_replace(true)),
                    () = with_mirk.closed() => {}
                }
            });
            let mut live = self.change();
            (live.port, live.is_beside) = (port, is_beside);
            live.closing = Some(closing);
            live.listeners.push(listener);
        }
        let (port, is_beside, has_80) = {
            let live = self.live();
            (live.port, live.is_beside, live.has_80)
        };
        if is_beside {
            place.port = Some(port);
        }
        // A web server whose folder is known has this port, also when it does not run now.
        let is_theirs = is_beside && place.folder.is_some() && !place.has_80;
        if !has_80 && !is_theirs && (place.has_80 || asked.is_some()) {
            self.listen_80().await;
        }
        if asked.is_some() {
            place.has_80 = self.live().has_80;
        }
        Ok(())
    }

    /// Port 80 sends people on, and shows the proof when the page is not on 443.
    async fn listen_80(self: &Arc<Self>) {
        let bound = Self::bind(&self.ports.redirect).await;
        let mut live = self.change();
        let Some(closed) = live.closing.as_ref().map(watch::Sender::subscribe) else {
            return;
        };
        live.no_80 = bound.as_ref().err().map(std::io::Error::kind);
        match bound {
            Ok(tcp) => {
                let listener = tokio::spawn(door::redirect(Arc::clone(self), tcp, closed));
                live.on_80 = Some(listener);
                live.has_80 = true;
            }
            Err(err) => info!("web: port 80 stays as it is: {err}"),
        }
    }

    fn certificate_file(name: &Name) -> String {
        // Windows takes no colon in a name.
        format!("certificate-{}.pem", name.to_string().replace(':', "-"))
    }

    fn read_certificate(&self, name: &Name) -> Option<Certificate> {
        let found = match std::fs::read(self.folder.join(Self::certificate_file(name))) {
            Ok(pem) => certificate_from(name, &pem),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => Err(err.into()),
        };
        let problem = |err| warn!("web: the certificate cannot be used: {err:#}");
        found.map_err(problem).ok()
    }

    /// One that does not have to be renewed yet: the one that is shown, or one that lies in the folder
    /// because the page could not be opened with it.
    fn good_certificate(&self, name: &Name) -> Option<Certificate> {
        let now = self.now().timestamp();
        let is_good = |it: &Certificate| it.name == *name && now < it.renew_at;
        let shown = self.live().certificate.clone();
        let shown = shown.filter(is_good);
        shown.or_else(|| self.read_certificate(name).filter(is_good))
    }

    /// The same key for good: with a new one, the limits for this server would count anew.
    fn account_key(&self) -> Result<Vec<u8>> {
        let path = self.folder.join("account.key");
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(STANDARD.decode(text.trim())?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let key = der::new_key()?;
                self.write("account.key", &STANDARD.encode(&key))?;
                Ok(key)
            }
            Err(err) => Err(err).context(path.display().to_string()),
        }
    }

    /// Whether somebody takes connections on port 80.
    async fn is_80_used(&self) -> bool {
        let port = self.ports.redirect.first().map_or(80, SocketAddr::port);
        let here = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
        matches!(
            tokio::time::timeout(Duration::from_secs(3), here).await,
            Ok(Ok(_))
        )
    }

    async fn get_certificate(
        self: &Arc<Self>,
        name: &Name,
        place: &mut Place,
        is_asked: bool,
    ) -> Result<Certificate, Failure> {
        let key = self.account_key()?;
        let (is_through_other, no_80, failed) = {
            let live = self.live();
            let failed = live.trouble.as_ref().map_or(0, |trouble| trouble.count);
            (live.is_beside && !live.has_80, live.no_80, failed)
        };
        let (mut through, mut borrowed) = (None, None);
        if is_through_other {
            let is_forbidden = no_80 == Some(std::io::ErrorKind::PermissionDenied);
            if is_forbidden && !self.is_80_used().await {
                return Err(Failure::new(Why::Permission, NOT_80.into()));
            }
            // Looked at from here first: after five failures Let's Encrypt wants an hour of peace.
            let known = place.folder.clone();
            match beside::find(name, known, self.ports.other).await {
                Ok(folder) => {
                    place.folder = Some(folder.clone());
                    through = Some(folder);
                }
                // The other web server is gone, and not only for a moment.
                Err(failure) if is_asked || failed > 1 => {
                    let tcp = match Self::bind(&self.ports.redirect).await {
                        Ok(tcp) => tcp,
                        Err(err) => {
                            let is_forbidden = err.kind() == std::io::ErrorKind::PermissionDenied;
                            return Err(if is_forbidden && !self.is_80_used().await {
                                Failure::new(Why::Permission, NOT_80.into())
                            } else {
                                failure
                            });
                        }
                    };
                    // Only for the proof: it could come back.
                    let done = watch::Sender::new(false);
                    let work = door::redirect(Arc::clone(self), tcp, done.subscribe());
                    borrowed = Some((done, tokio::spawn(work)));
                }
                Err(failure) => return Err(failure),
            }
        }
        self.change().through = through;
        info!("web: asking for a certificate for {name}");
        let directory = place.directory.as_deref();
        let issued = acme::issue(self, directory, &key, name).await;
        if let Some((done, work)) = borrowed {
            done.send_replace(true);
            let _ = work.await;
        }
        let issued = issued?;
        let pem = pem("PRIVATE KEY", &issued.key) + &issued.chain;
        let mut certificate = certificate_from(name, pem.as_bytes())?;
        let at_least = self.now() + self.ports.at_least;
        certificate.renew_at = certificate.renew_at.max(at_least.timestamp());
        // There are only five of them in a week, so it counts also when the disk is full.
        if let Err(err) = self.write(&Self::certificate_file(name), &pem) {
            warn!("web: the certificate cannot be kept: {err:#}");
        }
        let until = DateTime::from_timestamp(certificate.until, 0).unwrap_or_default();
        info!("web: the certificate is good until {until}");
        Ok(certificate)
    }

    /// Notes how a try has ended.
    fn note(&self, result: Result<(), Failure>) {
        let now = self.now().timestamp();
        let mut live = self.change();
        let before = live.trouble.take();
        let Err(failure) = result else { return };
        warn!("web: {:?}: {}", failure.why, failure.detail);
        let (since, count) = before.map_or((now, 1), |it| (it.since, it.count + 1));
        let wait = WAITS.get(count - 1).unwrap_or(&LATER_WAIT);
        let told = failure.again_at.map_or(0, |at| at - now);
        live.trouble = Some(Trouble {
            failure,
            since,
            count,
            next: Instant::now() + seconds(told.clamp(*wait, LONGEST_WAIT)),
        });
    }

    /// How long there is nothing to do for the one who looks after the door.
    fn pause(&self) -> Duration {
        if !self.kept().is_on {
            return seconds(HOUR);
        }
        let now = self.now().timestamp();
        let live = self.live();
        match (&live.trouble, &live.certificate) {
            (Some(trouble), _) => trouble.next.saturating_duration_since(Instant::now()),
            (None, Some(certificate)) => seconds(certificate.renew_at - now),
            (None, None) => Duration::ZERO,
        }
    }

    /// Looks after the door for as long as Mirk runs: opens it at the start, renews the certificate in
    /// time, and tries again when something has failed.
    async fn keep(self: Arc<Self>) {
        let Some(app) = self.app.get() else { return };
        let mut shutdown = app.shutdown.clone();
        loop {
            // An hour at most: a server can be stopped for days and go on as if nothing was.
            let pause = self.pause().min(seconds(HOUR));
            let (clock, began) = (Utc::now(), Instant::now());
            tokio::select! {
                _ = shutdown.wait_for(|stop| *stop) => return,
                () = self.changed.notified() => {}
                () = tokio::time::sleep(pause) => {}
            }
            self.look_at_the_clock(Utc::now() - clock, began.elapsed());
            if !self.pause().is_zero() {
                continue;
            }
            let _one = self.changing.lock().await;
            // The person was faster.
            if !self.pause().is_zero() {
                continue;
            }
            let result = self.look_after().await;
            self.note(result);
        }
    }

    async fn look_after(self: &Arc<Self>) -> Result<(), Failure> {
        let mut place = self.kept().place.clone();
        let name = self.name();
        let name = name.ok_or_else(|| Failure::other("The door has no name.".into()))?;
        self.listen(&mut place, None).await?;
        if let Some(good) = self.good_certificate(&name) {
            self.change().certificate = Some(good);
            return Ok(());
        }
        // Until the new one is there, the old one may still do.
        let has_one = self.live().certificate.is_some();
        if !has_one {
            let found = self.read_certificate(&name);
            self.change().certificate = found;
        }
        let new = self.get_certificate(&name, &mut place, false).await?;
        self.change().certificate = Some(new);
        let mut kept = self.kept();
        if kept.place.folder != place.folder {
            kept.place.folder = place.folder;
            self.save_or_warn(&kept);
        }
        Ok(())
    }

    fn report(&self) -> Report {
        let origin = self.origin().to_string();
        let now = self.now().timestamp();
        let kept = self.kept();
        let live = self.live();
        let until = live.certificate.as_ref().map(|c| c.until);
        let listens = live.closing.as_ref().map(|_| live.port);
        let devices = kept.sessions.all().iter().map(|session| Device {
            name: session.device.clone(),
            from: session.from.to_string(),
            began: session.began(),
            used: session.used(),
        });
        let trouble = live.trouble.as_ref();
        Report {
            is_on: kept.is_on,
            is_open: kept.is_on && listens.is_some() && until.is_some_and(|at| now < at),
            address: kept.place.name.is_some().then_some(origin),
            listens,
            has_80: live.has_80,
            until,
            trouble: trouble.map(|t| t.failure.clone()),
            tell: trouble.is_some_and(|t| now - t.since > TELL_AFTER),
            devices: devices.collect(),
        }
    }
}

/// What `mirk web status` shows, and what the page shows about itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub is_on: bool,
    pub is_open: bool,
    /// Also when it is closed: where it was the last time.
    pub address: Option<String>,
    /// The port on which Mirk listens for the page, also without a good certificate.
    #[serde(default)]
    pub listens: Option<u16>,
    /// Port 80 belongs to Mirk.
    #[serde(default)]
    pub has_80: bool,
    pub until: Option<i64>,
    pub trouble: Option<Failure>,
    /// It lasts for so long that the person should do something.
    pub tell: bool,
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub from: String,
    pub began: i64,
    pub used: i64,
}

/// Takes the proof away again when it is not needed any more.
struct Shown<'a> {
    web: &'a Web,
    _placed: Option<beside::Placed>,
}

impl Drop for Shown<'_> {
    fn drop(&mut self) {
        let mut live = self.web.change();
        (live.proof, live.word) = (None, None);
    }
}

impl Web {
    /// Shows the proof to whoever asks for it, for as long as the answer lives.
    fn show(&self, certificate: Vec<u8>, key: &[u8]) -> Result<Shown<'_>> {
        let config = config(&[certificate], key, &[door::PROOF])?;
        self.change().proof = Some(Arc::new(config));
        Ok(Shown {
            web: self,
            _placed: None,
        })
    }

    /// The same over port 80, by ourselves or through the web server that has it.
    fn show_word(&self, asked: &str, answer: &str) -> Result<Shown<'_>> {
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
        if asked.is_empty() || asked.len() > 200 || !asked.bytes().all(is_name) {
            bail!("The proof has a strange name.");
        }
        let through = self.live().through.clone();
        let placed = match through {
            Some(folder) => Some(beside::place(&folder, asked, answer)?),
            None => None,
        };
        self.change().word = Some((asked.to_string(), answer.to_string()));
        Ok(Shown {
            web: self,
            _placed: placed,
        })
    }

    /// The answer to who asks over port 80.
    fn word_for(&self, path: &str) -> Option<String> {
        let asked = path.strip_prefix('/')?.strip_prefix(beside::WHERE)?;
        let live = self.live();
        let (name, answer) = live.word.as_ref()?;
        (asked.strip_prefix('/')? == name).then(|| answer.clone())
    }

    fn clock_is_behind(&self, by: TimeDelta) {
        let seconds = by.num_seconds();
        let is_wrong = seconds.abs() > CLOCK_MAY_DIFFER;
        if is_wrong {
            warn!("web: the clock of this computer is wrong by {seconds} seconds");
        }
        let behind = if is_wrong { seconds } else { 0 };
        self.behind
            .store(behind, std::sync::atomic::Ordering::Relaxed);
    }

    /// Somebody has set the clock right, so what was known about it does not count any more.
    fn look_at_the_clock(&self, by_clock: TimeDelta, in_truth: Duration) {
        let in_truth = i64::try_from(in_truth.as_secs()).unwrap_or(i64::MAX);
        let jump = by_clock.num_seconds() - in_truth;
        let behind = self.behind.load(std::sync::atomic::Ordering::Relaxed);
        // Forward alone says nothing: a computer that was paused jumps as well.
        let is_right_now = (jump - behind).abs() <= CLOCK_MAY_DIFFER;
        if behind != 0 && (is_right_now || jump < -CLOCK_MAY_DIFFER) {
            self.behind.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn pem(kind: &str, bytes: &[u8]) -> String {
    let text = STANDARD.encode(bytes);
    let lines: Vec<_> = text
        .as_bytes()
        .chunks(64)
        .map(String::from_utf8_lossy)
        .collect();
    format!(
        "-----BEGIN {kind}-----\n{}\n-----END {kind}-----\n",
        lines.join("\n")
    )
}

fn config(chain: &[Vec<u8>], key: &[u8], ways: &[&[u8]]) -> Result<ServerConfig> {
    // The other one has to be built with a compiler for C. Browsers fall back to what this one knows.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let chain = chain.iter().cloned().map(CertificateDer::from).collect();
    let key = PrivateKeyDer::try_from(key.to_vec()).map_err(|why| anyhow!("{why}"))?;
    let key = provider.key_provider.load_private_key(key)?;
    let both = CertifiedKey::new(chain, key);
    // The proof has a part that only Let's Encrypt has to understand. This check stumbles over it.
    if ways != [door::PROOF] {
        both.keys_match()?;
    }
    // Every browser of today has the newest version, and so does Let's Encrypt.
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(both)));
    config.alpn_protocols = ways.iter().map(|way| way.to_vec()).collect();
    Ok(config)
}

/// Reads a key and the certificates behind it.
fn certificate_from(name: &Name, pem: &[u8]) -> Result<Certificate> {
    let key = PrivateKeyDer::from_pem_slice(pem).map_err(|why| anyhow!("no key: {why}"))?;
    let chain: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem).collect();
    let chain = chain.map_err(|why| anyhow!("no certificate: {why}"))?;
    let chain: Vec<Vec<u8>> = chain.iter().map(|one| one.to_vec()).collect();
    let first = chain.first().ok_or_else(|| anyhow!("no certificate"))?;
    let (from, until) = der::valid_between(first)?;
    // Not all servers of the world in the same second. The same certificate says the same again.
    let chance = first.last().map_or(0, |byte| i64::from(*byte) * HOUR / 256);
    let renew_at = from + (until - from) / 2 + chance;
    Ok(Certificate {
        name: name.clone(),
        config: Arc::new(config(&chain, key.secret_der(), &[b"http/1.1"])?),
        until,
        renew_at: renew_at.min(until),
    })
}

fn no_door() -> Response {
    json_error(
        StatusCode::CONFLICT,
        "Mirk does not run as a service here. Set it up with: mirk service install",
    )
}

pub(crate) async fn report_handler(State(state): State<AppState>) -> Response {
    let Some(web) = &state.web else {
        return no_door();
    };
    Json(web.report()).into_response()
}

pub(crate) async fn change_handler(
    State(state): State<AppState>,
    Json(what): Json<Do>,
) -> Response {
    let Some(web) = state.web.clone() else {
        return no_door();
    };
    // It goes on when the one who asked gives up: a certificate that comes has to be kept.
    let (asker, asked) = watch::channel(());
    let work = tokio::spawn(async move {
        match what {
            Do::On(ask) => web.on(ask, &asked).await,
            Do::Off => web.off().await,
            Do::Password => web.renew_password(),
        }
    });
    let done = work.await;
    drop(asker);
    match done {
        Ok(Ok(done)) => Json(done).into_response(),
        Ok(Err(failure)) => (StatusCode::CONFLICT, Json(failure)).into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    }
}
