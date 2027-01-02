//! Token based authentication, request limiting and connection accounting for `mirkd`.
//!
//! Model: the daemon owns one random bearer token (256 bit). It is stored in
//! `~/.mirk/token` (mode 0600) so same-user tooling (`mirk session ...`) can read
//! it. The embedded Studio receives it from the very same origin (see
//! `studio_js_handler`); browsers on other origins can neither read nor guess it.
//! In hub mode the token is mandatory and is never embedded into served pages.

use anyhow::{Context, Result};
use axum::http::{header, HeaderMap};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const TOKEN_MIN_LEN: usize = 24;
pub const TOKEN_MAX_LEN: usize = 256;
/// `Sec-WebSocket-Protocol` entry carrying the token for browser WebSockets
/// (browsers cannot set an `Authorization` header on a WebSocket).
pub const WS_TOKEN_PROTOCOL_PREFIX: &str = "mirk.token.";

/// 256-bit (hex, 64 chars) random token.
pub fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Tokens travel in headers, sub-protocol names and query strings: keep the alphabet
/// to RFC 7230 token characters that need no escaping.
pub fn is_valid_token_format(token: &str) -> bool {
    (TOKEN_MIN_LEN..=TOKEN_MAX_LEN).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
}

/// Comparison whose duration does not depend on where the inputs differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `~/.mirk`
pub fn mirk_home_dir() -> PathBuf {
    home_dir().join(".mirk")
}

/// Default database location (matches SECURITY.md): `~/.mirk/mirk.db`.
pub fn default_user_db_path() -> PathBuf {
    mirk_home_dir().join("mirk.db")
}

/// Default location of the BenchLM snapshot cache: `~/.mirk/benchlm_snapshot.json`.
pub fn default_benchlm_cache_path() -> PathBuf {
    mirk_home_dir().join("benchlm_snapshot.json")
}

/// `~/.mirk/token`
pub fn default_token_path() -> PathBuf {
    mirk_home_dir().join("token")
}

/// `~/.mirk/chosen-folders.json`: folders outside the home folder that the person chose in the
/// window. The window writes it and the daemon reads it, so both have to ask here.
pub fn chosen_folders_path() -> PathBuf {
    mirk_home_dir().join("chosen-folders.json")
}

/// `~/.mirk/agent_id`
pub fn default_agent_id_path() -> PathBuf {
    mirk_home_dir().join("agent_id")
}

#[cfg(unix)]
pub(crate) fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Cannot write {}", path.display()))?;
    f.write_all(contents.as_bytes())?;
    // an already existing file keeps its old mode on open(): tighten it explicitly
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    // On Windows the file lives in the user profile, which is protected by per-user ACLs.
    std::fs::write(path, contents).with_context(|| format!("Cannot write {}", path.display()))
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Reads the token at `path`, or creates a fresh random one (file mode 0600).
pub fn load_or_create_token(path: &Path) -> Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let t = existing.trim();
        if is_valid_token_format(t) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            return Ok(t.to_string());
        }
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let token = generate_token();
    write_private_file(path, &token)?;
    Ok(token)
}

/// Reads (or creates) a stable random agent id for this machine.
pub fn load_or_create_agent_id(path: &Path) -> Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let id = existing.trim();
        if is_valid_agent_id(id) {
            return Ok(id.to_string());
        }
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let id = format!("agent-{}", &Uuid::new_v4().simple().to_string()[..16]);
    write_private_file(path, &id)?;
    Ok(id)
}

/// Agent ids end up in logs and routing tables.
pub fn is_valid_agent_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Token for client tooling: `MIRK_TOKEN`, else the token file written by the daemon.
pub fn read_client_token() -> Option<String> {
    if let Ok(t) = std::env::var("MIRK_TOKEN") {
        let t = t.trim().to_string();
        if is_valid_token_format(&t) {
            return Some(t);
        }
    }
    let t = std::fs::read_to_string(default_token_path()).ok()?;
    let t = t.trim().to_string();
    is_valid_token_format(&t).then_some(t)
}

/// `Authorization: Bearer <token>`
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim().to_string())
}

/// The `mirk.token.<token>` entry of `Sec-WebSocket-Protocol`, if offered.
/// Returns `(full protocol string, token)`.
pub fn ws_protocol_token(headers: &HeaderMap) -> Option<(String, String)> {
    let raw = headers.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
    raw.split(',').map(str::trim).find_map(|p| {
        p.strip_prefix(WS_TOKEN_PROTOCOL_PREFIX)
            .map(|t| (p.to_string(), t.to_string()))
    })
}

// ---------------------------------------------------------------------------
// Rate limiting
// ---------------------------------------------------------------------------

struct Window {
    started: Instant,
    count: u32,
}

#[derive(Default)]
struct LimiterInner {
    hits: HashMap<IpAddr, Window>,
    failures: HashMap<IpAddr, Window>,
}

/// Fixed-window per-IP limiter for all requests plus a stricter budget for failed
/// authentication attempts (brute-force guard).
pub struct RateLimiter {
    inner: Mutex<LimiterInner>,
    max_requests: u32,
    window: Duration,
    max_auth_failures: u32,
    failure_window: Duration,
}

impl RateLimiter {
    pub fn new(max_requests: u32, window: Duration) -> Self {
        Self {
            inner: Mutex::new(LimiterInner::default()),
            max_requests,
            window,
            max_auth_failures: 20,
            failure_window: Duration::from_secs(60),
        }
    }

    pub fn with_auth_failures(mut self, max: u32, window: Duration) -> Self {
        self.max_auth_failures = max;
        self.failure_window = window;
        self
    }

    fn prune(map: &mut HashMap<IpAddr, Window>, now: Instant, ttl: Duration) {
        if map.len() > 4096 {
            map.retain(|_, w| now.duration_since(w.started) < ttl);
        }
    }

    /// Counts one request. `Err(retry_after_secs)` when the caller is over budget.
    pub fn check_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let Ok(mut g) = self.inner.lock() else {
            return Ok(());
        };
        // a client that keeps failing authentication is locked out entirely
        if let Some(w) = g.failures.get(&ip) {
            let age = now.duration_since(w.started);
            if age < self.failure_window && w.count >= self.max_auth_failures {
                return Err((self.failure_window - age).as_secs().max(1));
            }
        }
        Self::prune(&mut g.hits, now, self.window);
        let w = g.hits.entry(ip).or_insert(Window {
            started: now,
            count: 0,
        });
        if now.duration_since(w.started) >= self.window {
            w.started = now;
            w.count = 0;
        }
        w.count += 1;
        if w.count > self.max_requests {
            return Err((self.window - now.duration_since(w.started))
                .as_secs()
                .max(1));
        }
        Ok(())
    }

    pub fn check(&self, ip: IpAddr) -> Result<(), u64> {
        self.check_at(ip, Instant::now())
    }

    pub fn record_auth_failure_at(&self, ip: IpAddr, now: Instant) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        Self::prune(&mut g.failures, now, self.failure_window);
        let w = g.failures.entry(ip).or_insert(Window {
            started: now,
            count: 0,
        });
        if now.duration_since(w.started) >= self.failure_window {
            w.started = now;
            w.count = 0;
        }
        w.count += 1;
    }

    pub fn record_auth_failure(&self, ip: IpAddr) {
        self.record_auth_failure_at(ip, Instant::now());
    }
}

// ---------------------------------------------------------------------------
// Connection accounting
// ---------------------------------------------------------------------------

/// Counts open WebSocket connections of one kind; refuses new ones above `max`.
#[derive(Clone)]
pub struct ConnectionCounter {
    open: Arc<AtomicUsize>,
    max: usize,
}

pub struct ConnectionPermit {
    open: Arc<AtomicUsize>,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ConnectionCounter {
    pub fn new(max: usize) -> Self {
        Self {
            open: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    pub fn try_acquire(&self) -> Option<ConnectionPermit> {
        let prev = self.open.fetch_add(1, Ordering::SeqCst);
        if prev >= self.max {
            self.open.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnectionPermit {
            open: Arc::clone(&self.open),
        })
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_valid_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert!(is_valid_token_format(&a));
        assert_ne!(a, b);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn token_format_rejects_short_and_odd_characters() {
        assert!(!is_valid_token_format("short"));
        assert!(!is_valid_token_format(&"a b".repeat(20)));
        assert!(!is_valid_token_format(&"é".repeat(30)));
        assert!(is_valid_token_format(&"a".repeat(24)));
    }

    #[test]
    fn constant_time_eq_matches_equality() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn token_file_is_created_private_and_reused() {
        let dir = std::env::temp_dir().join(format!("mirk-token-{}", Uuid::new_v4()));
        let path = dir.join("sub").join("token");
        let t1 = load_or_create_token(&path).unwrap();
        let t2 = load_or_create_token(&path).unwrap();
        assert_eq!(t1, t2);
        assert!(is_valid_token_format(&t1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dmode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dmode, 0o700);
        }
        // a corrupt file is replaced by a valid token
        std::fs::write(&path, "x").unwrap();
        let t3 = load_or_create_token(&path).unwrap();
        assert!(is_valid_token_format(&t3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_id_is_stable_and_valid() {
        let dir = std::env::temp_dir().join(format!("mirk-agent-id-{}", Uuid::new_v4()));
        let path = dir.join("agent_id");
        let a = load_or_create_agent_id(&path).unwrap();
        assert!(is_valid_agent_id(&a));
        assert_eq!(a, load_or_create_agent_id(&path).unwrap());
        assert!(!is_valid_agent_id("bad id"));
        assert!(!is_valid_agent_id(""));
        assert!(!is_valid_agent_id(&"a".repeat(65)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_tokens_from_all_carriers() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "Bearer abc123".parse().unwrap());
        assert_eq!(bearer_token(&h).as_deref(), Some("abc123"));
        h.insert(header::AUTHORIZATION, "Basic abc123".parse().unwrap());
        assert_eq!(bearer_token(&h), None);

        let mut h = HeaderMap::new();
        h.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "foo, mirk.token.tok-1".parse().unwrap(),
        );
        assert_eq!(
            ws_protocol_token(&h),
            Some(("mirk.token.tok-1".to_string(), "tok-1".to_string()))
        );
    }

    #[test]
    fn rate_limiter_blocks_over_budget_and_recovers() {
        let rl = RateLimiter::new(3, Duration::from_secs(10));
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..3 {
            assert!(rl.check_at(ip, t0).is_ok());
        }
        assert!(rl.check_at(ip, t0).is_err());
        // other clients are unaffected
        assert!(rl.check_at("10.0.0.2".parse().unwrap(), t0).is_ok());
        // next window
        assert!(rl.check_at(ip, t0 + Duration::from_secs(11)).is_ok());
    }

    #[test]
    fn repeated_auth_failures_lock_the_client_out() {
        let rl = RateLimiter::new(1000, Duration::from_secs(10))
            .with_auth_failures(3, Duration::from_secs(60));
        let ip: IpAddr = "10.0.0.9".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..3 {
            rl.record_auth_failure_at(ip, t0);
        }
        assert!(rl.check_at(ip, t0 + Duration::from_secs(1)).is_err());
        assert!(rl.check_at(ip, t0 + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn connection_counter_enforces_the_cap() {
        let c = ConnectionCounter::new(2);
        let a = c.try_acquire().unwrap();
        let _b = c.try_acquire().unwrap();
        assert!(c.try_acquire().is_none());
        drop(a);
        assert_eq!(c.open(), 1);
        assert!(c.try_acquire().is_some());
    }
}
