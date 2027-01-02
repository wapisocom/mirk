//! Who may come in from the internet: the password, who is signed in, and who tried too often.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::auth::constant_time_eq;

/// Without signs that look alike. 32 of them: each stands for five bits.
const SIGNS: &[u8; 32] = b"23456789abcdefghijkmnpqrstuvwxyz";
/// 80 bits. Nobody guesses that, however fast they try, so it needs no slow hash.
const PASSWORD_LENGTH: usize = 16;

const DAY: i64 = 24 * 60 * 60;
/// A device that was not used for so long has to sign in again.
const UNUSED_ENDS: i64 = 30 * DAY;
const ENDS_ALWAYS: i64 = 90 * DAY;
const MAX_SESSIONS: usize = 50;

pub(super) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    let filled = SystemRandom::new().fill(&mut bytes);
    filled.map_err(|_| anyhow!("There are no random numbers."))?;
    Ok(bytes)
}

fn new_secret() -> Result<String> {
    Ok(hex::encode(random::<32>()?))
}

fn digest(salt: &[u8], text: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(salt);
    digest.update(text);
    hex::encode(digest.finalize())
}

/// `k7qm-4xwp-9tra-h3fd`
pub(super) fn new_password() -> Result<String> {
    let bytes = random::<PASSWORD_LENGTH>()?;
    let signs: Vec<u8> = bytes.map(|b| SIGNS[usize::from(b) % SIGNS.len()]).to_vec();
    let groups: Vec<_> = signs.chunks(4).map(String::from_utf8_lossy).collect();
    Ok(groups.join("-"))
}

/// A phone makes the first letter a capital and two dashes a long one.
fn plain(typed: &str) -> String {
    let signs = typed.chars().filter(char::is_ascii_alphanumeric);
    signs.map(|sign| sign.to_ascii_lowercase()).collect()
}

/// What is kept of a password.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Hashed {
    salt: String,
    hash: String,
}

impl Hashed {
    pub(super) fn of(password: &str) -> Result<Self> {
        let salt = hex::encode(random::<16>()?);
        let hash = digest(salt.as_bytes(), &plain(password));
        Ok(Self { salt, hash })
    }

    pub(super) fn is_of(&self, typed: &str) -> bool {
        let hash = digest(self.salt.as_bytes(), &plain(typed));
        constant_time_eq(hash.as_bytes(), self.hash.as_bytes())
    }
}

/// One device that is signed in. Only the hashes of its two secrets are kept.
///
/// A browser sends cookies to every port of an address. Another program on the server that has a page
/// of its own gets the cookie too, so the cookie alone opens nothing. The key lies in the storage of
/// this page, which no other port can read.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Session {
    cookie: String,
    key: String,
    began: i64,
    used: i64,
    pub(super) device: String,
    pub(super) from: IpAddr,
    /// Turns true when the session ends, for what is still open.
    #[serde(skip)]
    ended: watch::Sender<bool>,
}

impl Session {
    fn is_over(&self, now: i64) -> bool {
        now - self.used > UNUSED_ENDS || now - self.began > ENDS_ALWAYS
    }

    pub(super) fn began(&self) -> i64 {
        self.began
    }

    pub(super) fn used(&self) -> i64 {
        self.used
    }
}

/// What a device needs to come in, given out once.
pub(super) struct Secrets {
    pub(super) cookie: String,
    pub(super) key: String,
}

/// A session that a request belongs to.
#[derive(Clone)]
pub(super) struct Known {
    /// Also shows the key, not only the cookie.
    pub(super) has_key: bool,
    /// The cookie should be given out again, so that the browser keeps it for longer.
    pub(super) is_old: bool,
    pub(super) ended: watch::Receiver<bool>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Sessions(Vec<Session>);

impl Sessions {
    pub(super) fn all(&self) -> &[Session] {
        &self.0
    }

    pub(super) fn begin(&mut self, from: IpAddr, device: &str, now: i64) -> Result<Secrets> {
        self.forget_old(now);
        while self.0.len() >= MAX_SESSIONS {
            let oldest = (0..self.0.len()).min_by_key(|at| self.0[*at].used);
            self.end_at(oldest.unwrap_or_default());
        }
        let secrets = Secrets {
            cookie: new_secret()?,
            key: new_secret()?,
        };
        self.0.push(Session {
            cookie: digest(b"", &secrets.cookie),
            key: digest(b"", &secrets.key),
            began: now,
            used: now,
            device: device.to_string(),
            from,
            ended: watch::Sender::new(false),
        });
        Ok(secrets)
    }

    fn place_of(&self, cookie: &str, now: i64) -> Option<usize> {
        let hash = digest(b"", cookie);
        let is_it = |s: &Session| constant_time_eq(s.cookie.as_bytes(), hash.as_bytes());
        self.0.iter().position(|s| is_it(s) && !s.is_over(now))
    }

    /// Finds the session of a request and notes that it was used.
    pub(super) fn find(
        &mut self,
        cookie: &str,
        key: Option<&str>,
        from: IpAddr,
        now: i64,
    ) -> Option<Known> {
        let at = self.place_of(cookie, now)?;
        let session = &mut self.0[at];
        let has_key = key.is_some_and(|key| {
            constant_time_eq(digest(b"", key).as_bytes(), session.key.as_bytes())
        });
        let is_old = now / DAY != session.used / DAY;
        // Somebody who only got hold of the cookie must not keep the session alive.
        if has_key {
            session.used = now;
            session.from = from;
        }
        Some(Known {
            has_key,
            is_old,
            ended: session.ended.subscribe(),
        })
    }

    /// Somebody who is signed in came from there a short time ago.
    pub(super) fn is_used_from(&self, from: IpAddr, now: i64, within: i64) -> bool {
        let near = |s: &Session| network(s.from) == network(from) && now - s.used <= within;
        self.0.iter().any(near)
    }

    fn end_at(&mut self, at: usize) {
        self.0.remove(at).ended.send_replace(true);
    }

    pub(super) fn end(&mut self, cookie: &str, now: i64) {
        if let Some(at) = self.place_of(cookie, now) {
            self.end_at(at);
        }
    }

    pub(super) fn end_all(&mut self) {
        while !self.0.is_empty() {
            self.end_at(0);
        }
    }

    /// Whether there was one.
    pub(super) fn forget_old(&mut self, now: i64) -> bool {
        let before = self.0.len();
        while let Some(at) = self.0.iter().position(|s| s.is_over(now)) {
            self.end_at(at);
        }
        self.0.len() != before
    }
}

/// Whoever has one address of the sixth version has a whole network of them, and every program on this
/// computer has all that start with 127.
pub(super) fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        ip if ip.is_loopback() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        ip => ip,
    }
}

const TRIES: u32 = 10;
const TRIES_WITHIN: Duration = Duration::from_secs(15 * 60);
const MAX_TRIED: usize = 4096;

/// Who typed a wrong password, how often, and since when.
///
/// There is no limit for all together: with one, strangers could lock out the person it belongs to.
#[derive(Default)]
pub(super) struct Tries(HashMap<IpAddr, (u32, Instant)>);

impl Tries {
    /// How long this address has to wait.
    pub(super) fn wait(&self, from: IpAddr, now: Instant) -> Option<Duration> {
        let (count, since) = self.0.get(&network(from))?;
        let left = TRIES_WITHIN.checked_sub(now.duration_since(*since))?;
        (*count >= TRIES && !left.is_zero()).then_some(left)
    }

    /// How often it was wrong by now.
    pub(super) fn wrong(&mut self, from: IpAddr, now: Instant) -> u32 {
        let from = network(from);
        let is_over = |since: &Instant| now.duration_since(*since) >= TRIES_WITHIN;
        if !self.0.contains_key(&from) && self.0.len() >= MAX_TRIED {
            self.0.retain(|_, (_, since)| !is_over(since));
            let oldest = self.0.iter().min_by_key(|(_, (_, since))| *since);
            if let Some(oldest) = oldest.map(|(ip, _)| *ip) {
                if self.0.len() >= MAX_TRIED {
                    self.0.remove(&oldest);
                }
            }
        }
        let (count, since) = self.0.entry(from).or_insert((0, now));
        if is_over(since) {
            (*count, *since) = (0, now);
        }
        *count += 1;
        *count
    }

    pub(super) fn right(&mut self, from: IpAddr) {
        self.0.remove(&network(from));
    }
}

/// What a browser says about itself, in words that a person knows. Nothing of it is taken over.
pub(super) fn device(agent: &str) -> String {
    let first = |known: &[(&str, &'static str)], other| {
        let found = known.iter().find(|(part, _)| agent.contains(part));
        found.map_or(other, |(_, name)| *name)
    };
    // Every browser names the ones before it too.
    let browsers = [
        ("Edg", "Edge"),
        ("OPR/", "Opera"),
        ("SamsungBrowser/", "Samsung Internet"),
        ("Firefox/", "Firefox"),
        ("FxiOS/", "Firefox"),
        ("CriOS/", "Chrome"),
        ("Chrome/", "Chrome"),
        ("Safari/", "Safari"),
    ];
    let systems = [
        ("iPhone", "iPhone"),
        ("iPad", "iPad"),
        ("Android", "Android"),
        ("Windows", "Windows"),
        ("Macintosh", "Mac"),
        ("CrOS", "Chromebook"),
        ("Linux", "Linux"),
    ];
    let browser = first(&browsers, "A browser");
    let system = first(&systems, "an unknown device");
    format!("{browser} on {system}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 9));

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_password_is_right_however_a_phone_writes_it() {
        let password = new_password().unwrap();
        assert_eq!(password.len(), 19);
        assert!(password.split('-').all(|group| group.len() == 4));
        assert!(!password.contains(['0', '1', 'l', 'o']));
        assert_ne!(password, new_password().unwrap());

        let kept = Hashed::of(&password).unwrap();
        for typed in [
            password.clone(),
            password.to_uppercase(),
            password.replace('-', ""),
            password.replace('-', " "),
            password.replace('-', "\u{2014}"),
            format!(" {password}\n"),
        ] {
            assert!(kept.is_of(&typed), "{typed:?}");
        }
        for wrong in ["", "-", &password[1..], &format!("{password}x")] {
            assert!(!kept.is_of(wrong), "{wrong:?}");
        }
        let text = serde_json::to_string(&kept).unwrap();
        assert!(!text.contains(&plain(&password)));
        assert_ne!(Hashed::of(&password).unwrap().hash, kept.hash, "salted");
    }

    #[test]
    fn every_sign_is_as_likely_as_the_others() {
        let mut signs = SIGNS.to_vec();
        signs.sort_unstable();
        signs.dedup();
        assert_eq!((signs.len(), 256 % signs.len()), (32, 0));
    }

    #[test]
    fn a_session_needs_its_cookie_and_its_key() {
        let mut all = Sessions::default();
        let one = all.begin(HOME, "Safari on iPhone", 1_000).unwrap();
        let other = all.begin(HOME, "Chrome on Windows", 1_000).unwrap();
        let mut find = |cookie: &str, key| all.find(cookie, key, HOME, 2_000).map(|k| k.has_key);
        assert_eq!(find(&one.cookie, Some(&one.key)), Some(true));
        assert_eq!(find(&one.cookie, None), Some(false));
        assert_eq!(find(&one.cookie, Some(&other.key)), Some(false));
        assert_eq!(find(&one.cookie, Some(&one.cookie)), Some(false));
        assert_eq!(find(&one.key, Some(&one.key)), None);
        assert_eq!(find("", Some(&one.key)), None);

        // Nobody who reads the file can come in with what it says.
        let text = serde_json::to_string(&all).unwrap();
        let mut read: Sessions = serde_json::from_str(&text).unwrap();
        for secret in [&one.cookie, &one.key] {
            assert!(!text.contains(secret.as_str()));
        }
        let hash = read.0[0].cookie.clone();
        assert!(read.find(&hash, None, HOME, 2_000).is_none());
        assert!(read
            .find(&one.cookie, Some(&one.key), HOME, 2_000)
            .is_some());
    }

    #[test]
    fn a_session_ends_when_it_is_not_used_and_at_the_latest_after_three_months() {
        let mut all = Sessions::default();
        let one = all.begin(HOME, "", 0).unwrap();
        let key = Some(one.key.as_str());
        assert!(all.find(&one.cookie, key, HOME, UNUSED_ENDS).is_some());
        assert!(all.find(&one.cookie, key, HOME, 2 * UNUSED_ENDS).is_some());
        // The cookie alone does not keep it alive.
        let later = 2 * UNUSED_ENDS + 20 * DAY;
        assert!(all.find(&one.cookie, None, HOME, later).is_some());
        assert!(!all.forget_old(later));
        let known = all.find(&one.cookie, key, HOME, later).unwrap();
        assert!(known.is_old && !*known.ended.borrow());
        assert!(!all.find(&one.cookie, key, HOME, later).unwrap().is_old);
        assert!(all.find(&one.cookie, key, HOME, ENDS_ALWAYS + 1).is_none());
        assert!(all.forget_old(ENDS_ALWAYS + 1));
        assert!(*known.ended.borrow());
        assert!(all.all().is_empty());
    }

    #[test]
    fn the_end_of_a_session_is_heard_by_what_is_open() {
        let mut all = Sessions::default();
        let mut open = Vec::new();
        let mut secrets = Vec::new();
        for at in 0..MAX_SESSIONS + 1 {
            let now = at as i64;
            let one = all.begin(HOME, "", now).unwrap();
            open.push(all.find(&one.cookie, None, HOME, now).unwrap().ended);
            secrets.push(one);
        }
        let is_over = |at: usize| *open[at].borrow();
        assert!(is_over(0) && !is_over(1), "the oldest made room");
        all.end(&secrets[1].cookie, 60);
        assert!(is_over(1) && !is_over(2));
        all.end_all();
        assert!(open.iter().all(|ended| *ended.borrow()));
    }

    #[test]
    fn an_address_counts_with_its_whole_network() {
        let mut all = Sessions::default();
        let phone = all.begin(ip("2001:db8:1:2::3"), "", 0).unwrap();
        assert!(all.is_used_from(ip("2001:db8:1:2:ffff::"), 60, 60));
        assert!(!all.is_used_from(ip("2001:db8:1:3::3"), 60, 60));
        assert!(!all.is_used_from(ip("2001:db8:1:2::3"), 61, 60));
        // It took its network with it.
        let key = Some(phone.key.as_str());
        all.find(&phone.cookie, key, ip("::ffff:203.0.113.9"), 90);
        assert!(all.is_used_from(HOME, 90, 60));
        assert!(!all.is_used_from(ip("203.0.113.8"), 90, 60));
    }

    #[test]
    fn who_is_wrong_too_often_waits_and_nobody_else_does() {
        let mut tries = Tries::default();
        let now = Instant::now();
        let bad = ip("2001:db8::1");
        for count in 1..TRIES {
            assert_eq!(tries.wrong(bad, now), count);
            assert_eq!(tries.wait(bad, now), None);
        }
        tries.wrong(ip("2001:db8::2"), now);
        assert_eq!(tries.wait(bad, now), Some(TRIES_WITHIN));
        assert_eq!(tries.wait(HOME, now), None);
        let later = now + Duration::from_secs(60);
        assert_eq!(
            tries.wait(bad, later),
            Some(TRIES_WITHIN - Duration::from_secs(60))
        );
        assert_eq!(tries.wait(bad, now + TRIES_WITHIN), None);
        assert_eq!(tries.wrong(bad, now + TRIES_WITHIN), 1);
        tries.right(bad);
        assert_eq!(tries.wrong(bad, now + TRIES_WITHIN), 1);
    }

    #[test]
    fn many_strangers_do_not_fill_the_memory() {
        let mut tries = Tries::default();
        let now = Instant::now();
        for at in 0..2 * MAX_TRIED as u32 {
            let from = IpAddr::V4(std::net::Ipv4Addr::from(at));
            tries.wrong(from, now + Duration::from_millis(u64::from(at)));
        }
        assert_eq!(tries.0.len(), MAX_TRIED);
        assert!(!tries.0.contains_key(&ip("0.0.0.1")), "the oldest went");
    }

    #[test]
    fn a_device_is_named_in_words_of_ours() {
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 20_0 like Mac OS X) AppleWebKit/605.1.15 \
            (KHTML, like Gecko) Version/20.0 Mobile/15E148 Safari/604.1";
        let edge =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
            Chrome/140.0.0.0 Safari/537.36 Edg/140.0.0.0";
        assert_eq!(device(iphone), "Safari on iPhone");
        assert_eq!(device(edge), "Edge on Windows");
        assert_eq!(device("\u{1b}[31mcurl"), "A browser on an unknown device");
    }
}
