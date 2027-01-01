//! DevSly (<https://devsly.io>) integration.
//!
//! * **Network lookups** (DNS, WHOIS, IP info, HTTP headers) through the DevSly REST API with
//!   the user's API key (`X-API-Key`). Mirk runs them when a chat asks about a domain, so the
//!   model answers from live data instead of guessing.
//! * **Agent-skill suggestions** from DevSly's public Best Skills catalog
//!   (`/api/v1/skills/list?tab=index`). The catalog is cached on disk for a day and ranked
//!   locally against what the chat is about. Mirk only suggests and links skills; it never
//!   installs one, because a skill can tell an agent to run commands.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::morse_agent::{load_stored_credentials, validate_api_key_input};

pub const DEVSLY_BASE_URL: &str = "https://devsly.io";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a downloaded skills catalog is used before it is fetched again.
const CATALOG_TTL_SECS: i64 = 24 * 60 * 60;
/// Most lookups Mirk runs for one chat message (the free plan allows 10 a minute).
const MAX_LOOKUPS_PER_PROMPT: usize = 3;

// ---------------------------------------------------------------------------------------------
// API key

/// The DevSly API key: `DEVSLY_API_KEY` / `MIRK_DEVSLY_API_KEY`, else `~/.mirk/credentials.json`.
pub fn devsly_api_key(home: &Path) -> Option<String> {
    ["MIRK_DEVSLY_API_KEY", "DEVSLY_API_KEY"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| load_stored_credentials(home).devsly_api_key)
}

/// Stores the key in `~/.mirk/credentials.json` next to the provider keys.
pub fn save_devsly_api_key(home: &Path, api_key: &str) -> Result<()> {
    let key = validate_api_key_input(api_key)?;
    let mut creds = crate::morse_agent::credentials_to_change(home)?;
    creds.devsly_api_key = Some(key);
    crate::morse_agent::write_stored_credentials(home, &creds)
}

pub fn clear_devsly_api_key(home: &Path) -> Result<()> {
    let mut creds = crate::morse_agent::credentials_to_change(home)?;
    if creds.devsly_api_key.take().is_none() {
        return Ok(());
    }
    crate::morse_agent::write_stored_credentials(home, &creds)
}

// ---------------------------------------------------------------------------------------------
// Network lookups

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevslyLookup {
    Dns,
    Whois,
    IpInfo,
    HttpHeaders,
}

impl DevslyLookup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dns => "DNS lookup",
            Self::Whois => "WHOIS",
            Self::IpInfo => "IP info",
            Self::HttpHeaders => "HTTP headers",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dns" | "dns_lookup" => Some(Self::Dns),
            "whois" | "domain" => Some(Self::Whois),
            "ip" | "ip_info" => Some(Self::IpInfo),
            "headers" | "http_headers" => Some(Self::HttpHeaders),
            _ => None,
        }
    }
}

/// File-name endings that look like a TLD but are almost always a file in a chat about code.
const FILE_LIKE_TLDS: &[&str] = &[
    "rs", "js", "ts", "py", "md", "json", "toml", "yaml", "yml", "html", "css", "txt", "lock",
    "sh", "ps1", "exe", "dll", "png", "jpg", "jpeg", "gif", "svg", "pdf", "zip", "log", "csv",
    "xml", "env", "cfg", "ini", "tsx", "jsx", "mjs", "cjs", "go", "java", "kt", "swift", "rb",
    "php", "sql", "db", "bak", "tmp", "mp4", "mov", "wav", "mp3", "doc", "docx", "xlsx", "pptx",
    "c", "h", "cpp", "hpp", "cs", "vue", "scss", "map", "wasm", "bin", "iso", "dmg", "msi",
];

/// A bare host name such as `wapi.com.tr` (no scheme, no path), lower-cased.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let d = raw
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let d = d.strip_prefix("www.").unwrap_or(&d).to_string();
    if d.len() < 4 || d.len() > 253 || !d.contains('.') {
        return None;
    }
    let labels: Vec<&str> = d.split('.').collect();
    let valid_label = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if !labels.iter().all(valid_label) {
        return None;
    }
    let tld = labels.last()?;
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    if labels.len() == 2 && FILE_LIKE_TLDS.contains(tld) {
        return None;
    }
    Some(d)
}

/// The text without the files that are named with an `@`. Their names are not words of the request, and
/// `@page.test.ts` is no address.
fn without_named_files(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        // Else it is within a word, as in a mail address.
        let begins = |c: char| c.is_whitespace() || "([{<,;:'\"`".contains(c);
        if !out.chars().next_back().is_none_or(begins) {
            out.push('@');
            continue;
        }
        let quoted = rest.strip_prefix('"').and_then(|name| {
            let end = name.find(['"', '\n'])?;
            name[end..].starts_with('"').then_some(end + 2)
        });
        let end = quoted.or_else(|| rest.find(char::is_whitespace));
        rest = &rest[end.unwrap_or(rest.len())..];
    }
    out + rest
}

/// An `http(s)://` URL with a real host.
fn normalize_url(raw: &str) -> Option<String> {
    let t = raw
        .trim()
        .trim_end_matches([',', '.', ')', ']', '"', '\'', ';']);
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next()?.split(':').next()?;
    normalize_domain(host).map(|_| t.to_string())
}

fn host_of_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    normalize_domain(rest.split(['/', '?', '#', ':']).next()?)
}

fn has_any(lower: &str, words: &[&str]) -> bool {
    words.iter().any(|w| lower.contains(w))
}

/// Words that only make sense as a registration question.
const WHOIS_WORDS: &[&str] = &[
    "whois",
    "registrar",
    "kayıt şirketi",
    "kayit sirketi",
    "expire",
    "expiry",
    "expiration",
    "bitiş tarihi",
    "bitis tarihi",
    "sona er",
    "ne zaman bit",
    "kimin",
    "sahibi",
    "available",
    "availability",
    "müsait",
    "musait",
    "boşta",
    "alınabilir",
    "satın al",
];
/// "Domain" on its own: a registration question unless the message is about DNS records.
const DOMAIN_WORDS: &[&str] = &["alan adı", "alan adi", "domain"];
const DNS_WORDS: &[&str] = &[
    "dns",
    " mx",
    "mx ",
    "txt kayd",
    "txt record",
    "cname",
    "nameserver",
    "name server",
    " ns ",
    "a kaydı",
    "a record",
    "aaaa",
    "spf",
    "dmarc",
    "dkim",
    "kayıtlar",
    "records",
    "resolve",
    "çözümle",
    "nereye yönlen",
    "propagation",
];
const IP_WORDS: &[&str] = &[
    "ip info",
    "ip bilgi",
    "ip adresi",
    "ip address",
    "isp",
    "asn",
    "geolocation",
    "konum",
    "location",
    "hangi ülke",
    "which country",
];
/// The DevSly lookups a chat message asks for, at most [`MAX_LOOKUPS_PER_PROMPT`].
///
/// Only explicit asks count: a domain merely mentioned in a coding request ("build a landing
/// page for acme.com") triggers nothing. HTTP header checks are never automatic: DevSly only
/// serves them to a signed-in web session, not to an API key.
pub fn detect_network_lookups(prompt: &str) -> Vec<(DevslyLookup, String)> {
    let prompt = &without_named_files(&mirk_core::own_words(prompt));
    let lower = format!(" {} ", prompt.to_lowercase());
    let mut domains = Vec::new();
    let mut ips = Vec::new();
    for raw in prompt.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '`') {
        if raw.is_empty() {
            continue;
        }
        if let Some(u) = normalize_url(raw) {
            if let Some(h) = host_of_url(&u) {
                if !domains.contains(&h) {
                    domains.push(h);
                }
            }
            continue;
        }
        let cleaned = raw.trim_matches(|c: char| !(c.is_alphanumeric() || c == ':' || c == '.'));
        if let Ok(ip) = cleaned.trim_end_matches('.').parse::<IpAddr>() {
            let s = ip.to_string();
            if !ips.contains(&s) {
                ips.push(s);
            }
            continue;
        }
        if let Some(d) = normalize_domain(raw) {
            if !domains.contains(&d) {
                domains.push(d);
            }
        }
    }

    let wants_dns = has_any(&lower, DNS_WORDS);
    let wants_whois = has_any(&lower, WHOIS_WORDS) || (has_any(&lower, DOMAIN_WORDS) && !wants_dns);
    let wants_ip = has_any(&lower, IP_WORDS);

    let mut out = Vec::new();
    for d in domains.iter().take(2) {
        if wants_dns {
            out.push((DevslyLookup::Dns, d.clone()));
        }
        if wants_whois {
            out.push((DevslyLookup::Whois, d.clone()));
        }
    }
    for ip in ips.iter().take(2) {
        if wants_ip || wants_whois || prompt.trim().len() <= ip.len() + 24 {
            out.push((DevslyLookup::IpInfo, ip.clone()));
        }
    }
    out.truncate(MAX_LOOKUPS_PER_PROMPT);
    out
}

/// Calls one DevSly network endpoint and returns its JSON.
pub async fn run_lookup(
    http: &reqwest::Client,
    base: &str,
    api_key: &str,
    kind: DevslyLookup,
    target: &str,
) -> Result<Value> {
    let (path, params): (&str, Vec<(&str, String)>) = match kind {
        DevslyLookup::Dns => {
            let d = normalize_domain(target).context("Enter a domain such as example.com.")?;
            ("dns-lookup", vec![("domain", d), ("type", "ALL".into())])
        }
        DevslyLookup::Whois => {
            let d = normalize_domain(target).context("Enter a domain such as example.com.")?;
            ("whois", vec![("domain", d), ("mode", "full".into())])
        }
        DevslyLookup::IpInfo => {
            let ip: IpAddr = target
                .trim()
                .parse()
                .context("Enter an IPv4 or IPv6 address.")?;
            ("ip-info", vec![("ip", ip.to_string())])
        }
        DevslyLookup::HttpHeaders => {
            let u = normalize_url(target)
                .or_else(|| normalize_domain(target).map(|d| format!("https://{d}")))
                .context("Enter a URL such as https://example.com.")?;
            ("http-headers", vec![("url", u)])
        }
    };
    let url = format!("{}/api/v1/network/{path}", base.trim_end_matches('/'));
    let resp = http
        .get(&url)
        .query(&params)
        .header("X-API-Key", api_key)
        .header("Accept", "application/json")
        .timeout(LOOKUP_TIMEOUT)
        .send()
        .await
        .context("Could not reach DevSly")?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if body.get("login_url").is_some() {
        anyhow::bail!(
            "DevSly only runs {} for a signed-in devsly.io session, not with an API key.",
            kind.label()
        );
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        anyhow::bail!("DevSly rejected the API key. Check it in Settings → DevSly.");
    }
    if status.as_u16() == 429 {
        anyhow::bail!("DevSly rate limit reached. Try again in a minute.");
    }
    if !status.is_success() || body.get("success") == Some(&Value::Bool(false)) {
        let msg = body
            .get("message")
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("lookup failed");
        anyhow::bail!("DevSly {}: {msg} (HTTP {})", kind.label(), status.as_u16());
    }
    Ok(body)
}

/// Drops bulky or noisy parts (raw WHOIS text, every response header) so a lookup fits in a
/// prompt and a chat card.
pub fn compact_lookup(kind: DevslyLookup, v: &Value) -> Value {
    let mut out = compact_fields(kind, v);
    strip_nulls(&mut out);
    out
}

/// Removes `null` members so the prompt only carries what DevSly actually knows.
fn strip_nulls(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|_, x| !x.is_null());
            m.values_mut().for_each(strip_nulls);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

fn compact_fields(kind: DevslyLookup, v: &Value) -> Value {
    let pick = |keys: &[&str]| -> Value {
        let mut m = serde_json::Map::new();
        for k in keys {
            if let Some(x) = v.get(*k) {
                if !x.is_null() {
                    m.insert((*k).to_string(), x.clone());
                }
            }
        }
        Value::Object(m)
    };
    match kind {
        DevslyLookup::Dns => pick(&["domain", "records"]),
        DevslyLookup::Whois => pick(&[
            "domain",
            "available",
            "is_registered",
            "is_premium",
            "is_reserved",
            "availability_confidence",
            "parsed_data",
            "pricing",
        ]),
        DevslyLookup::IpInfo => pick(&["ip", "info", "location", "network", "data"]),
        DevslyLookup::HttpHeaders => {
            let mut out = pick(&[
                "url",
                "effective_url",
                "http_code",
                "http_version",
                "response_time",
                "overall_score",
            ]);
            if let (Some(o), Some(sec)) = (
                out.as_object_mut(),
                v.get("analysis").and_then(|a| a.get("security")),
            ) {
                let mut s = serde_json::Map::new();
                for k in ["score", "max_score", "grade", "summary"] {
                    if let Some(x) = sec.get(k) {
                        s.insert(k.to_string(), x.clone());
                    }
                }
                o.insert("security".into(), Value::Object(s));
            }
            out
        }
    }
}

/// One lookup Mirk ran for a chat message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupOutcome {
    pub kind: DevslyLookup,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Context block prepended to the model's prompt so it answers from the live results.
pub fn lookup_context_block(outcomes: &[LookupOutcome]) -> String {
    let mut s = String::from(
        "[Live network data from DevSly, fetched just now for this request. Base your answer on it; \
say when a lookup failed instead of guessing.]\n",
    );
    for o in outcomes {
        match (&o.data, &o.error) {
            (Some(d), _) => {
                let json = serde_json::to_string(d).unwrap_or_default();
                let clipped: String = json.chars().take(3_500).collect();
                s.push_str(&format!("- {} {}: {clipped}\n", o.kind.label(), o.target));
            }
            (None, Some(e)) => s.push_str(&format!(
                "- {} {}: failed ({e})\n",
                o.kind.label(),
                o.target
            )),
            (None, None) => {}
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Skills catalog

/// DevSly sends `null` for numbers it has not computed yet (e.g. `gain` on new repositories).
fn null_as_default<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevslySkill {
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub desc: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub stars: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub gain: i64,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub topics: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub badges: Vec<String>,
    #[serde(default)]
    pub skills_n: Option<u32>,
}

/// Catalog entries, skipping any single entry that does not parse.
fn parse_catalog_items(raw: Vec<Value>) -> Vec<DevslySkill> {
    raw.into_iter()
        .filter_map(|v| serde_json::from_value::<DevslySkill>(v).ok())
        .collect()
}

/// What the skills catalog cache file holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatalogFile {
    #[serde(default)]
    version: String,
    fetched_at: i64,
    items: Vec<DevslySkill>,
}

/// A skill suggested for the current chat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillHit {
    /// `owner/repo`
    pub name: String,
    pub description: String,
    pub stars: u64,
    pub gain: i64,
    pub platforms: Vec<String>,
    pub topics: Vec<String>,
    pub matched: Vec<String>,
    pub github_url: String,
    pub devsly_url: String,
    pub score: f64,
}

/// Words that say nothing about what a skill does (they are on almost every listing) or about
/// what a chat is about.
const STOP_WORDS: &[&str] = &[
    "the",
    "and",
    "for",
    "with",
    "that",
    "this",
    "from",
    "into",
    "your",
    "you",
    "are",
    "was",
    "can",
    "how",
    "what",
    "why",
    "use",
    "using",
    "make",
    "build",
    "write",
    "create",
    "please",
    "need",
    "want",
    "help",
    "about",
    "some",
    "all",
    "any",
    "new",
    "one",
    "two",
    "get",
    "set",
    "ai",
    "agent",
    "agents",
    "skill",
    "skills",
    "claude",
    "code",
    "codex",
    "cursor",
    "gemini",
    "copilot",
    "opencode",
    "llm",
    "tool",
    "tools",
    "mcp",
    "awesome",
    "collection",
    "list",
    "script",
    "scripts",
    "program",
    "function",
    "file",
    "files",
    "simple",
    "quick",
    "example",
    "end",
    "içindeki",
    "icindeki",
    "alan",
    "adı",
    "adının",
    "adi",
    "nedir",
    "bilgisi",
    "eden",
    "edilen",
    "yapan",
    "olup",
    "olmadığını",
    "olmadigini",
    "kontrol",
    "hazırla",
    "hazirla",
    "lazım",
    "lazim",
    "bunu",
    "şunu",
    "bir",
    "ve",
    "ile",
    "için",
    "icin",
    "bu",
    "şu",
    "su",
    "da",
    "de",
    "mi",
    "mı",
    "ne",
    "nasıl",
    "nasil",
    "yap",
    "yaz",
    "olan",
    "olarak",
    "gibi",
    "daha",
    "çok",
    "cok",
    "her",
    "şimdi",
    "simdi",
    "sadece",
    "lütfen",
    "lutfen",
    "bana",
    "benim",
    "kısa",
    "kisa",
    "uygun",
    "şekilde",
    "sekilde",
    "istiyorum",
    "yapalım",
    "yapalim",
    "kısmı",
    "kismi",
    "kodu",
    "dosya",
];

/// Turkish words mapped onto the English terms listings use.
const TR_TERMS: &[(&str, &str)] = &[
    ("tasarım", "design"),
    ("tasarim", "design"),
    ("arayüz", "ui"),
    ("arayuz", "ui"),
    ("veritabanı", "database"),
    ("veritabani", "database"),
    ("güvenlik", "security"),
    ("guvenlik", "security"),
    ("görsel", "image"),
    ("gorsel", "image"),
    ("resim", "image"),
    // "belgele…" (document it) before "belge" (a document): the first prefix that fits wins.
    ("belgele", "documentation"),
    ("belge", "document"),
    ("sunum", "presentation"),
    ("slayt", "slides"),
    ("tablo", "table"),
    ("form", "form"),
    ("doldur", "fill"),
    ("çıkar", "extract"),
    ("cikar", "extract"),
    ("şema", "schema"),
    ("sema", "schema"),
    ("giriş", "login"),
    ("giris", "login"),
    ("sayfa", "page"),
    ("uygulama", "app"),
    ("site", "website"),
    ("yatırımcı", "investor"),
    ("yatirimci", "investor"),
    ("rapor", "report"),
    ("analiz", "analysis"),
    ("otomasyon", "automation"),
    ("özet", "summary"),
    ("ozet", "summary"),
    ("video", "video"),
    ("fatura", "invoice"),
    ("sözleşme", "contract"),
    ("sozlesme", "contract"),
    ("çeviri", "translation"),
    ("ceviri", "translation"),
    ("çevir", "convert"),
    ("cevir", "convert"),
    ("dönüştür", "convert"),
    ("donustur", "convert"),
    ("tasarla", "design"),
    ("ödeme", "payment"),
    ("odeme", "payment"),
    ("abonelik", "subscription"),
    ("denetim", "audit"),
    ("geçiş", "migration"),
    ("gecis", "migration"),
    ("aktar", "export"),
    ("ticaret", "ecommerce"),
    ("kimlik", "auth"),
    ("bildirim", "notification"),
    ("yedek", "backup"),
    ("izleme", "monitoring"),
    ("veri", "data"),
    ("sohbet", "chat"),
    ("kazı", "scraping"),
    ("kazi", "scraping"),
    ("dokümantasyon", "documentation"),
    ("performans", "performance"),
    ("erişilebilir", "accessibility"),
    ("erisilebilir", "accessibility"),
    ("eklenti", "plugin"),
    ("animasyon", "animation"),
    ("telefon", "mobile"),
    ("eposta", "email"),
    ("posta", "email"),
    ("test", "testing"),
    ("hata", "debugging"),
    ("dağıtım", "deploy"),
    ("dagitim", "deploy"),
    ("sunucu", "server"),
    ("mobil", "mobile"),
    ("oyun", "game"),
    ("müzik", "music"),
    ("muzik", "music"),
    ("seslendir", "audio"),
    ("araştırma", "research"),
    ("arastirma", "research"),
    ("pazarlama", "marketing"),
    ("finans", "finance"),
    ("grafik", "chart"),
    ("harita", "map"),
    ("tarayıcı", "browser"),
    ("tarayici", "browser"),
];

/// Turkish phrases whose meaning is not the sum of their words.
const TR_PHRASES: &[(&str, &[&str])] = &[
    ("yatırımcı sunum", &["pitch", "deck"]),
    ("yatirimci sunum", &["pitch", "deck"]),
    ("kimlik doğrula", &["authentication"]),
    ("kimlik dogrula", &["authentication"]),
    ("birim test", &["unit", "test"]),
    ("uçtan uca", &["e2e"]),
    ("uctan uca", &["e2e"]),
    ("web kazı", &["scraping"]),
    ("web kazi", &["scraping"]),
    ("end-to-end", &["e2e"]),
    ("end to end", &["e2e"]),
];

fn words_of(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(str::to_string)
        .collect()
}

/// English plural to singular, so "tests" finds "test" and "libraries" finds "library".
/// Applied to the catalog and to the message alike, so both sides meet on the same form.
fn stem(w: &str) -> String {
    if !w.is_ascii() {
        return w.to_string();
    }
    if w.len() >= 5 && w.ends_with("ies") {
        return format!("{}y", &w[..w.len() - 3]);
    }
    if w.len() >= 4
        && w.ends_with('s')
        && !w.ends_with("ss")
        && !w.ends_with("us")
        && !w.ends_with("is")
    {
        return w[..w.len() - 1].to_string();
    }
    w.to_string()
}

fn stems_of(text: &str) -> impl Iterator<Item = String> {
    words_of(text).into_iter().map(|w| stem(&w))
}

/// The meaningful terms of a chat message, with Turkish words also given in English.
pub fn query_terms(text: &str) -> Vec<String> {
    query_terms_shown(text)
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

/// Each term as matched (singular) with the word to show for it (as the user wrote it).
fn query_terms_shown(text: &str) -> Vec<(String, String)> {
    // Domains, URLs and addresses say what to look up, not which skill fits ("com", "www").
    let prose: String = without_named_files(text)
        .split_whitespace()
        .filter(|tok| {
            !tok.contains("://")
                && normalize_domain(tok).is_none()
                && tok
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != ':' && c != '.')
                    .parse::<IpAddr>()
                    .is_err()
        })
        // A Turkish suffix after an apostrophe is grammar, not a word: "PDF'den" is "PDF".
        .map(|tok| tok.split(['\'', '’']).next().unwrap_or(tok))
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: Vec<(String, String)> = Vec::new();
    let push = |stemmed: String, shown: String, out: &mut Vec<(String, String)>| {
        if !out.iter().any(|(t, _)| *t == stemmed) {
            out.push((stemmed, shown));
        }
    };
    let lower = prose.to_lowercase();
    for (phrase, terms) in TR_PHRASES {
        if lower.contains(phrase) {
            for t in *terms {
                push(stem(t), (*t).to_string(), &mut out);
            }
        }
    }
    for w in words_of(&prose) {
        if w.chars().count() < 3 && w != "ui" && w != "ux" && w != "db" {
            continue;
        }
        let s = stem(&w);
        if STOP_WORDS.contains(&w.as_str())
            || STOP_WORDS.contains(&s.as_str())
            || w.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        push(s.clone(), w.clone(), &mut out);
        // The English term for a Turkish word, unless it is the same word in another form
        // ("tests" is not also "testing": counting it twice would favour listings that say both).
        if let Some((_, en)) = TR_TERMS.iter().find(|(tr, _)| w.starts_with(tr)) {
            let en_stem = stem(en);
            if !en_stem.starts_with(&s) {
                push(en_stem, (*en).to_string(), &mut out);
            }
        }
        if out.len() >= 24 {
            break;
        }
    }
    out
}

struct IndexedSkill {
    skill: DevslySkill,
    name_words: HashSet<String>,
    topic_words: HashSet<String>,
    desc_words: HashSet<String>,
}

/// The catalog, tokenised once for fast matching while the user types.
pub struct SkillIndex {
    items: Vec<IndexedSkill>,
    /// How many repositories mention each word (name, topics or description).
    doc_freq: HashMap<String, u32>,
    pub version: String,
    pub fetched_at: i64,
}

impl SkillIndex {
    fn build(file: CatalogFile) -> Self {
        let items: Vec<IndexedSkill> = file
            .items
            .into_iter()
            .filter(|s| s.name.contains('/'))
            .map(|skill| {
                // The repository part only: owner names ("alan-…", "john…") are not topics.
                let repo = skill.name.split_once('/').map_or(&*skill.name, |(_, r)| r);
                let name_words = stems_of(repo).collect();
                let topic_words = skill.topics.iter().flat_map(|t| stems_of(t)).collect();
                let desc_words = stems_of(&skill.desc).collect();
                IndexedSkill {
                    skill,
                    name_words,
                    topic_words,
                    desc_words,
                }
            })
            .collect();
        let mut doc_freq: HashMap<String, u32> = HashMap::new();
        for it in &items {
            let all: HashSet<&String> = it
                .name_words
                .iter()
                .chain(&it.topic_words)
                .chain(&it.desc_words)
                .collect();
            for w in all {
                *doc_freq.entry(w.clone()).or_default() += 1;
            }
        }
        Self {
            items,
            doc_freq,
            version: file.version,
            fetched_at: file.fetched_at,
        }
    }

    /// Rare words say more about what a request needs than words on thousands of listings.
    fn term_weight(&self, term: &str) -> f64 {
        let n = self.items.len() as f64;
        let df = f64::from(self.doc_freq.get(term).copied().unwrap_or(0));
        1.0 + ((n + 1.0) / (df + 1.0)).ln()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Skills that fit `text`, best first. A match in the repository name or topics counts most;
    /// popularity only breaks near-ties so a famous but unrelated repository never wins.
    pub fn search(&self, text: &str, limit: usize) -> Vec<SkillHit> {
        // What is wanted stands before or after a pasted log, whose words fit everything.
        let length = text.chars().count();
        let parts: String = text
            .chars()
            .enumerate()
            .filter_map(|(at, c)| match at {
                _ if at < 4_000 || at + 2_000 >= length => Some(c),
                4_000 => Some(' '),
                _ => None,
            })
            .collect();
        let terms: Vec<(String, String, f64)> = query_terms_shown(&parts)
            .into_iter()
            .filter(|(t, _)| self.doc_freq.contains_key(t))
            .map(|(t, shown)| {
                let w = self.term_weight(&t);
                (t, shown, w)
            })
            .collect();
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }
        // A word on more than 1 in 60 listings is broad (e.g. "python", "react", "api").
        // Small catalogs (tests, a partial download) have too few listings to tell.
        let specific_weight = if self.items.len() >= 600 {
            1.0 + 60f64.ln()
        } else {
            0.0
        };
        type Scored<'a> = (f64, Vec<String>, Vec<String>, &'a IndexedSkill);
        let mut scored: Vec<Scored> = self
            .items
            .iter()
            .filter_map(|it| {
                let mut score = 0.0;
                let mut strong = 0;
                let mut matched = Vec::new();
                let mut shown_words = Vec::new();
                for (t, shown, idf) in &terms {
                    let w = if it.name_words.contains(t) {
                        strong += 1;
                        3.0
                    } else if it.topic_words.contains(t) {
                        strong += 1;
                        2.5
                    } else if it.desc_words.contains(t) {
                        1.0
                    } else {
                        continue;
                    };
                    score += w * idf;
                    matched.push(t.clone());
                    shown_words.push(shown.clone());
                }
                if strong == 0 && matched.len() < 2 {
                    return None;
                }
                // One broad word ("python", "react") alone is not a reason to suggest a skill.
                if matched.len() == 1 && self.term_weight(&matched[0]) < specific_weight {
                    return None;
                }
                let popularity = ((it.skill.stars as f64) + 10.0).log10();
                let momentum = if it.skill.gain > 0 {
                    ((it.skill.gain as f64) + 1.0).log10() * 0.15
                } else {
                    0.0
                };
                // Covering more of what was asked beats one rare word matched loudly, but only
                // the telling words count in full: "page" or "design" next to "playwright" says
                // little about which Playwright skill fits.
                let telling: Vec<String> = matched
                    .iter()
                    .filter(|t| self.term_weight(t) >= specific_weight)
                    .cloned()
                    .collect();
                let specific = telling.len().max(1);
                let broad_extra = matched.len().saturating_sub(specific);
                let coverage = 1.0 + 0.6 * (specific - 1) as f64 + 0.15 * broad_extra as f64;
                Some((
                    score * coverage * (1.0 + 0.2 * popularity) + momentum,
                    telling,
                    shown_words,
                    it,
                ))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        scored.truncate(200);
        let top = scored.first().map_or(0.0, |s| s.0);
        // Pick one at a time. A suggestion that covers a part of the request the earlier picks
        // do not ("kubernetes" after three Docker skills) moves up and may sit lower than the
        // usual floor; one that only repeats what is already covered moves down.
        let mut covered: HashSet<String> = HashSet::new();
        let mut picked: Vec<Scored> = Vec::new();
        while picked.len() < limit && !scored.is_empty() {
            let adjusted = |s: &Scored| {
                let adds = s.1.iter().any(|t| !covered.contains(t));
                // Only a listing that fits on two telling words earns the lift: one word
                // ("express", "ecommerce") is too thin to be worth a slot on its own.
                let (factor, floor) = if picked.is_empty() {
                    (1.0, 0.0)
                } else if adds && s.1.len() >= 2 {
                    (1.3, 0.35)
                } else if adds {
                    (1.0, 0.5)
                } else {
                    (0.85, 0.5)
                };
                (s.0 >= top * floor).then_some(s.0 * factor)
            };
            let Some(best) = scored
                .iter()
                .enumerate()
                .filter_map(|(i, s)| adjusted(s).map(|a| (i, a)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
            else {
                break;
            };
            let chosen = scored.remove(best);
            covered.extend(chosen.1.iter().cloned());
            picked.push(chosen);
        }
        // Shown strongest first: the lift decides what gets a slot, not the order.
        picked.sort_by(|a, b| b.0.total_cmp(&a.0));
        picked
            .into_iter()
            .map(|(score, _, matched, it)| {
                let s = &it.skill;
                SkillHit {
                    name: s.name.clone(),
                    description: s.desc.chars().take(180).collect(),
                    stars: s.stars,
                    gain: s.gain,
                    platforms: s.platforms.clone(),
                    topics: s.topics.iter().take(6).cloned().collect(),
                    matched,
                    github_url: format!("https://github.com/{}", s.name),
                    devsly_url: format!("{DEVSLY_BASE_URL}/git/{}", s.name),
                    score: (score * 100.0).round() / 100.0,
                }
            })
            .collect()
    }

    /// The catalog description of `owner/repo`, for telling a model what a picked skill does.
    pub fn describe(&self, name: &str) -> Option<String> {
        self.items
            .iter()
            .find(|it| it.skill.name.eq_ignore_ascii_case(name))
            .map(|it| {
                it.skill
                    .desc
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|d| !d.is_empty())
            .map(|d| d.chars().take(220).collect())
    }
}

/// Shared DevSly state for the daemon: HTTP client, key lookup and the skills catalog.
pub struct DevslyHub {
    http: reqwest::Client,
    base: String,
    home: PathBuf,
    /// `None`: the catalog is never fetched (tests and offline use).
    catalog_path: Option<PathBuf>,
    index: RwLock<Option<Arc<SkillIndex>>>,
    loading: AtomicBool,
}

impl DevslyHub {
    /// No network: lookups need an explicit key and the catalog stays empty.
    pub fn disabled() -> Self {
        Self::new(PathBuf::from("."), None, DEVSLY_BASE_URL)
    }

    /// The daemon's hub: key from `home`, catalog cached at `~/.mirk/devsly_skills.json`.
    pub fn for_user(home: &Path) -> Self {
        Self::new(
            home.to_path_buf(),
            Some(home.join(".mirk").join("devsly_skills.json")),
            DEVSLY_BASE_URL,
        )
    }

    pub fn new(home: PathBuf, catalog_path: Option<PathBuf>, base: &str) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("Mirk/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            home,
            catalog_path,
            index: RwLock::new(None),
            loading: AtomicBool::new(false),
        }
    }

    pub fn api_key(&self) -> Option<String> {
        // Disabled hubs never read the user's real credentials.
        self.catalog_path.as_ref()?;
        devsly_api_key(&self.home)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The shared HTTP client (also used to download skills from GitHub).
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn is_enabled(&self) -> bool {
        self.catalog_path.is_some()
    }

    pub async fn lookup(&self, kind: DevslyLookup, target: &str) -> Result<Value> {
        let key = self
            .api_key()
            .context("Add your DevSly API key in Settings → DevSly to run live lookups.")?;
        run_lookup(&self.http, &self.base, &key, kind, target).await
    }

    /// One cheap DNS lookup that proves a key works before it is stored.
    pub async fn verify_key(&self, api_key: &str) -> Result<()> {
        run_lookup(
            &self.http,
            &self.base,
            api_key,
            DevslyLookup::Dns,
            "example.com",
        )
        .await
        .map(|_| ())
    }

    /// Runs every lookup a chat message asks for (none when no key is set).
    pub async fn lookups_for_prompt(&self, prompt: &str) -> Vec<LookupOutcome> {
        if self.api_key().is_none() {
            return Vec::new();
        }
        let wanted = detect_network_lookups(prompt);
        let mut out = Vec::with_capacity(wanted.len());
        for (kind, target) in wanted {
            match self.lookup(kind, &target).await {
                Ok(v) => out.push(LookupOutcome {
                    kind,
                    target,
                    data: Some(compact_lookup(kind, &v)),
                    error: None,
                }),
                Err(e) => out.push(LookupOutcome {
                    kind,
                    target,
                    data: None,
                    error: Some(e.to_string()),
                }),
            }
        }
        out
    }

    /// The loaded catalog, if any. Starts loading it in the background the first time.
    pub fn skill_index(self: &Arc<Self>) -> Option<Arc<SkillIndex>> {
        let current = self.index.read().ok().and_then(|g| g.clone());
        let stale = current
            .as_ref()
            .is_none_or(|ix| chrono::Utc::now().timestamp() - ix.fetched_at > CATALOG_TTL_SECS);
        if stale {
            self.warm_catalog();
        }
        current
    }

    /// Loads the cached catalog from disk, then refreshes it from DevSly when it is old.
    pub fn warm_catalog(self: &Arc<Self>) {
        let Some(path) = self.catalog_path.clone() else {
            return;
        };
        if self.loading.swap(true, Ordering::SeqCst) {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let now = chrono::Utc::now().timestamp();
            let cached = tokio::task::spawn_blocking({
                let path = path.clone();
                move || {
                    std::fs::read(&path)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<CatalogFile>(&b).ok())
                }
            })
            .await
            .ok()
            .flatten();
            let fresh = cached
                .as_ref()
                .is_some_and(|c| now - c.fetched_at <= CATALOG_TTL_SECS && !c.items.is_empty());
            if let Some(c) = cached {
                hub.install(c);
            }
            if !fresh {
                match hub.fetch_catalog().await {
                    Ok(file) => {
                        let bytes = serde_json::to_vec(&file).unwrap_or_default();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Some(dir) = path.parent() {
                                let _ = std::fs::create_dir_all(dir);
                            }
                            std::fs::write(&path, bytes)
                        })
                        .await;
                        hub.install(file);
                    }
                    Err(e) => tracing::warn!("DevSly skills catalog not refreshed: {e:#}"),
                }
            }
            hub.loading.store(false, Ordering::SeqCst);
        });
    }

    fn install(&self, file: CatalogFile) {
        let index = Arc::new(SkillIndex::build(file));
        if let Ok(mut g) = self.index.write() {
            *g = Some(index);
        }
    }

    async fn fetch_catalog(&self) -> Result<CatalogFile> {
        #[derive(Deserialize)]
        struct Listing {
            #[serde(default)]
            version: String,
            items: Vec<Value>,
        }
        let url = format!("{}/api/v1/skills/list", self.base);
        let listing: Listing = self
            .http
            .get(&url)
            .query(&[("tab", "index")])
            .header("Accept", "application/json")
            .timeout(CATALOG_TIMEOUT)
            .send()
            .await
            .context("Could not reach DevSly")?
            .error_for_status()?
            .json()
            .await
            .context("DevSly returned an unreadable skills catalog")?;
        Ok(CatalogFile {
            version: listing.version,
            fetched_at: chrono::Utc::now().timestamp(),
            items: parse_catalog_items(listing.items),
        })
    }

    /// Installs a catalog directly (tests).
    pub fn install_catalog_for_tests(&self, items: Vec<DevslySkill>) {
        self.install(CatalogFile {
            version: "test".into(),
            fetched_at: chrono::Utc::now().timestamp(),
            items,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(p: &str) -> Vec<(DevslyLookup, String)> {
        detect_network_lookups(p)
    }

    #[test]
    fn a_domain_in_quoted_code_is_not_looked_up() {
        let comment = |quote: &str, text: &str| {
            let head = mirk_core::COMMENTS_HEAD;
            format!("{head}\n\n1. src/a.js, line 3\n> {quote}\n{text}")
        };
        let quoted = comment("whois example.org", "Give it a name.");
        assert!(detect_network_lookups(&quoted).is_empty());
        let asked = comment("x", "whois example.org");
        assert!(!detect_network_lookups(&asked).is_empty());
    }

    #[test]
    fn domains_are_recognised_but_files_are_not() {
        assert_eq!(
            normalize_domain("WAPI.com.tr,").as_deref(),
            Some("wapi.com.tr")
        );
        assert_eq!(
            normalize_domain("www.example.org").as_deref(),
            Some("example.org")
        );
        assert_eq!(normalize_domain("main.rs"), None);
        assert_eq!(normalize_domain("index.html"), None);
        assert_eq!(normalize_domain("1.2.3.4"), None);
        assert_eq!(normalize_domain("-bad-.com"), None);
        // A file-like ending is fine deeper in a real host name.
        assert_eq!(
            normalize_domain("docs.rs.example.com").as_deref(),
            Some("docs.rs.example.com")
        );
    }

    #[test]
    fn files_that_are_named_are_no_words() {
        for (text, rest) in [
            ("look at @src/cart.ts and fix it", "look at  and fix it"),
            ("(see @\"docs/my notes.md\"), please", "(see ), please"),
            (
                "mail me@example.com or a@b @c",
                "mail me@example.com or a@b ",
            ),
            ("@\"never closed\n next", " closed\n next"),
            ("çözüm @ü", "çözüm "),
            ("@", ""),
        ] {
            assert_eq!(without_named_files(text), rest);
        }
        assert!(query_terms("@src/pages/react.tsx").is_empty());
        assert_eq!(query_terms("@src/api.rs react"), ["react"]);
    }

    #[test]
    fn explicit_asks_trigger_lookups_and_mentions_do_not() {
        assert_eq!(
            kinds("wapi.com.tr whois bilgisi nedir?"),
            vec![(DevslyLookup::Whois, "wapi.com.tr".into())]
        );
        assert_eq!(
            kinds("example.com için MX ve TXT kayıtlarını göster"),
            vec![(DevslyLookup::Dns, "example.com".into())]
        );
        let both = kinds("acme.io alan adı kimin ve DNS kayıtları ne?");
        assert!(both.contains(&(DevslyLookup::Dns, "acme.io".into())));
        assert!(both.contains(&(DevslyLookup::Whois, "acme.io".into())));
        assert_eq!(
            kinds("8.8.8.8 hangi ülke?"),
            vec![(DevslyLookup::IpInfo, "8.8.8.8".into())]
        );
        // A URL counts as its host; header checks are never automatic (they need a web login).
        assert_eq!(
            kinds("https://example.com/login whois"),
            vec![(DevslyLookup::Whois, "example.com".into())]
        );
        assert!(kinds("https://example.com security headers check").is_empty());
        // Just mentioning a domain or a file in a coding task does nothing.
        assert!(kinds("Build a landing page for acme.com in React").is_empty());
        assert!(kinds("Edit src/main.rs and fix the build").is_empty());
        assert!(kinds("add the domain model to @cart.test.ts").is_empty());
        // Never more than three lookups for one message.
        assert!(kinds("a.com b.com c.com whois dns").len() <= MAX_LOOKUPS_PER_PROMPT);
    }

    #[test]
    fn lookup_results_are_trimmed_for_the_prompt() {
        let whois = serde_json::json!({
            "success": true, "domain": "x.com", "available": false, "raw_data": "very long text",
            "parsed_data": {"registrar": "R", "registrant": null}, "execution_time_ms": 5
        });
        let c = compact_lookup(DevslyLookup::Whois, &whois);
        assert!(c.get("raw_data").is_none());
        assert!(c["parsed_data"].get("registrant").is_none());
        assert_eq!(c["parsed_data"]["registrar"], "R");
        let block = lookup_context_block(&[
            LookupOutcome {
                kind: DevslyLookup::Whois,
                target: "x.com".into(),
                data: Some(c),
                error: None,
            },
            LookupOutcome {
                kind: DevslyLookup::Dns,
                target: "x.com".into(),
                data: None,
                error: Some("rate limit".into()),
            },
        ]);
        assert!(block.contains("WHOIS x.com"));
        assert!(block.contains("DNS lookup x.com: failed (rate limit)"));
    }

    fn skill(name: &str, desc: &str, topics: &[&str], stars: u64) -> DevslySkill {
        DevslySkill {
            name: name.into(),
            desc: desc.into(),
            stars,
            gain: 0,
            lang: None,
            topics: topics.iter().map(|s| s.to_string()).collect(),
            platforms: vec!["claude".into()],
            kind: Some("skills".into()),
            badges: vec![],
            skills_n: Some(1),
        }
    }

    #[test]
    fn skills_are_ranked_by_fit_before_popularity() {
        let hub = DevslyHub::disabled();
        hub.install_catalog_for_tests(vec![
            skill(
                "huge/ui-kit",
                "Professional UI and UX design system",
                &["design", "ui"],
                160_000,
            ),
            skill(
                "acme/pdf-forms",
                "Fill PDF forms and extract tables from PDF files",
                &["pdf", "forms"],
                900,
            ),
            skill(
                "acme/excel-tools",
                "Spreadsheet automation",
                &["xlsx", "spreadsheet"],
                5_000,
            ),
            skill(
                "noise/awesome-claude",
                "Awesome list of Claude skills for agents",
                &["claude", "agent-skills"],
                90_000,
            ),
        ]);
        let ix = hub.index.read().unwrap().clone().unwrap();
        let hits = ix.search(
            "Bu PDF formunu doldurmam lazım, pdf içindeki tabloları çıkar",
            3,
        );
        assert_eq!(
            hits.first().map(|h| h.name.as_str()),
            Some("acme/pdf-forms")
        );
        assert!(hits.iter().all(|h| h.name != "noise/awesome-claude"));
        // Turkish words map onto listing terms.
        let design = ix.search("arayüz tasarımı yap", 2);
        assert_eq!(design.first().map(|h| h.name.as_str()), Some("huge/ui-kit"));
        assert_eq!(design[0].github_url, "https://github.com/huge/ui-kit");
        // Nothing meaningful to match: no suggestions.
        assert!(ix.search("merhaba nasılsın", 3).is_empty());
        // A pasted log neither hides what is wanted nor counts itself.
        let log = "spreadsheet xlsx ".repeat(10_000);
        for asked in [
            format!("Fill in this PDF form\n{}{log}", "- ".repeat(2_000)),
            format!(
                "{}{log}{}Fill in this PDF form",
                "- ".repeat(2_000),
                "- ".repeat(1_000)
            ),
        ] {
            let names: Vec<String> = ix.search(&asked, 3).into_iter().map(|h| h.name).collect();
            assert_eq!(
                names.first().map(String::as_str),
                Some("acme/pdf-forms"),
                "{names:?}"
            );
        }
        // Owner names and domains are not topics.
        let hub = DevslyHub::disabled();
        hub.install_catalog_for_tests(vec![
            skill(
                "alan-smith/recipes",
                "Cooking recipes by Alan",
                &["food"],
                900,
            ),
            skill("acme/com-tools", "COM interop helpers", &["com"], 900),
        ]);
        let ix = hub.index.read().unwrap().clone().unwrap();
        assert!(ix
            .search("wapi.com.tr alan adının whois bilgisi nedir", 3)
            .is_empty());
    }

    #[test]
    fn plurals_suffixes_and_phrases_meet_the_catalog_words() {
        // Plurals on either side, and a Turkish suffix after an apostrophe, are the same word.
        let t = query_terms("PDF'den tabloları çıkar, Kubernetes'e taşı, write tests");
        assert!(t.contains(&"pdf".to_string()), "{t:?}");
        assert!(!t.contains(&"den".to_string()), "{t:?}");
        assert!(t.contains(&"kubernete".to_string()), "{t:?}");
        assert!(t.contains(&"table".to_string()), "{t:?}");
        assert!(t.contains(&"test".to_string()), "{t:?}");
        // "tests" is not counted a second time as "testing".
        assert!(!t.contains(&"testing".to_string()), "{t:?}");
        // A Turkish word with a suffix still gets its English term.
        assert!(query_terms("YouTube videosunun özeti").contains(&"video".to_string()));
        // Phrases whose meaning is not in their words.
        let pitch = query_terms("Yatırımcı sunumu hazırla");
        assert!(pitch.contains(&"pitch".to_string()) && pitch.contains(&"deck".to_string()));
        assert!(query_terms("Write end-to-end tests").contains(&"e2e".to_string()));

        let hub = DevslyHub::disabled();
        hub.install_catalog_for_tests(vec![
            skill(
                "a/table-extractor",
                "Extract tables from PDF files",
                &["pdfs"],
                300,
            ),
            skill("b/libraries", "Curated libraries", &["libraries"], 300),
        ]);
        let ix = hub.index.read().unwrap().clone().unwrap();
        let hits = ix.search("pdf tablosunu çıkar", 2);
        assert_eq!(
            hits.first().map(|h| h.name.as_str()),
            Some("a/table-extractor")
        );
        // The matched words are shown as the user wrote them, not as stems.
        assert!(
            hits[0].matched.contains(&"pdf".to_string()),
            "{:?}",
            hits[0].matched
        );
        assert_eq!(
            ix.describe("A/Table-Extractor").as_deref(),
            Some("Extract tables from PDF files")
        );
        assert!(ix.describe("nobody/nothing").is_none());
    }

    #[test]
    fn a_suggestion_for_another_part_of_the_request_gets_a_slot() {
        let hub = DevslyHub::disabled();
        let mut items = vec![
            skill(
                "x/docker-a",
                "Docker compose helpers",
                &["docker", "compose"],
                900,
            ),
            skill(
                "x/docker-b",
                "Docker compose stacks",
                &["docker", "compose"],
                800,
            ),
            skill(
                "x/docker-c",
                "Docker compose recipes",
                &["docker", "compose"],
                700,
            ),
            skill(
                "x/docker-d",
                "Docker compose files",
                &["docker", "compose"],
                600,
            ),
            skill(
                "y/kube-move",
                "Move from Docker to Kubernetes",
                &["kubernetes", "docker"],
                40,
            ),
        ];
        // Enough unrelated listings that "docker" and "kubernetes" count as telling words.
        for i in 0..700 {
            items.push(skill(
                &format!("z/filler-{i}"),
                "Unrelated helper",
                &["misc"],
                5,
            ));
        }
        hub.install_catalog_for_tests(items);
        let ix = hub.index.read().unwrap().clone().unwrap();
        let names: Vec<String> = ix
            .search("Docker compose ile Kubernetes'e geçiş", 4)
            .into_iter()
            .map(|h| h.name)
            .collect();
        assert!(names.contains(&"y/kube-move".to_string()), "{names:?}");
        assert_eq!(names.len(), 4);
    }

    /// Prints suggestions from a downloaded catalog:
    /// `DEVSLY_CATALOG_FILE=<skills/list?tab=index JSON> cargo test -p mirk-bridge -- --ignored --nocapture print_real_catalog`
    #[test]
    #[ignore = "needs a downloaded DevSly catalog"]
    fn print_real_catalog_suggestions() {
        let path = std::env::var("DEVSLY_CATALOG_FILE").expect("DEVSLY_CATALOG_FILE");
        let raw: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let items = parse_catalog_items(raw["items"].as_array().unwrap().clone());
        let ix = SkillIndex::build(CatalogFile {
            version: String::new(),
            fetched_at: 0,
            items,
        });
        for q in std::env::var("DEVSLY_QUERIES")
            .unwrap_or_default()
            .split('|')
        {
            println!("\n== {q}");
            println!("  terms {:?}", query_terms(q));
            for h in ix.search(q, 4) {
                println!(
                    "  {:7.2}  {}  ★{}  {:?}",
                    h.score, h.name, h.stars, h.matched
                );
            }
        }
    }

    #[test]
    fn catalog_entries_with_nulls_still_load() {
        let raw = serde_json::json!([
            {"name": "a/new-repo", "desc": "Fresh", "stars": 3, "gain": null, "skills_n": null,
             "topics": ["pdf"], "platforms": ["claude"], "badges": [], "pick": null},
            {"name": "b/old-repo", "desc": null, "stars": 10, "gain": 5, "topics": null},
            {"desc": "no name, skipped"}
        ]);
        let items = parse_catalog_items(raw.as_array().unwrap().clone());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].gain, 0);
        assert_eq!(items[1].desc, "");
        assert!(items[1].topics.is_empty());
    }

    #[test]
    fn a_disabled_hub_never_reads_the_users_key() {
        assert!(DevslyHub::disabled().api_key().is_none());
        assert!(!DevslyHub::disabled().is_enabled());
    }
}
