//! Gets a certificate from Let's Encrypt, as RFC 8555 describes it.
//!
//! The proof that this server has the name goes over port 443 (RFC 8737), so no other port has to be
//! open. When another web server has that one, it goes over port 80. Certificates for addresses live
//! for less than a week, so those for names do too: one way for both.

use std::net::IpAddr;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::{HeaderMap, DATE, LOCATION, RETRY_AFTER};
use reqwest::{Response, StatusCode};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{der, Failure, Name, Shown, Web, Why};

pub(super) const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// Six days. The only kind that also names addresses.
const PROFILE: &str = "shortlived";
const PER_REQUEST: Duration = Duration::from_secs(15);
const IN_ALL: Duration = Duration::from_secs(180);
const MAX_ANSWER_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    new_nonce: String,
    new_account: String,
    new_order: String,
    #[serde(default)]
    meta: Meta,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Meta {
    terms_of_service: Option<String>,
    profiles: std::collections::HashMap<String, Value>,
}

/// What the answer to a certificate brings with it.
pub(super) struct Issued {
    /// All certificates that came, the one for this server first.
    pub(super) chain: String,
    /// The key that belongs to it, as it is kept.
    pub(super) key: Vec<u8>,
}

fn is_this_computer(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let ip = host.trim_matches(['[', ']']).parse::<IpAddr>();
    host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
}

/// Keys and proofs are only sent where nobody can listen.
fn checked(url: &str) -> Result<&str, Failure> {
    let parsed = reqwest::Url::parse(url);
    let is_safe = parsed.is_ok_and(|url| match url.scheme() {
        "https" => true,
        "http" => is_this_computer(&url),
        _ => false,
    });
    if is_safe {
        Ok(url)
    } else {
        Err(Failure::other(format!("This is no safe address: {url}")))
    }
}

fn why_not(err: &reqwest::Error) -> Failure {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(inner) = source {
        text = inner.to_string();
        source = inner.source();
    }
    let is_clock = ["NotValidYet", "Expired", "not valid yet", "expired"];
    let why = if is_clock.iter().any(|part| text.contains(part)) {
        Why::Clock
    } else {
        Why::NoInternet
    };
    Failure::new(why, text)
}

async fn text_of(mut answer: Response) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    while let Some(part) = answer.chunk().await.map_err(|err| why_not(&err))? {
        bytes.extend_from_slice(&part);
        if bytes.len() > MAX_ANSWER_BYTES {
            return Err(Failure::other("The answer is too long.".into()));
        }
    }
    String::from_utf8(bytes).map_err(|_| Failure::other("The answer cannot be read.".into()))
}

fn http() -> Result<reqwest::Client, Failure> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("mirk/", env!("CARGO_PKG_VERSION")))
        .timeout(PER_REQUEST)
        .redirect(reqwest::redirect::Policy::none())
        .build();
    client.map_err(|err| Failure::other(err.to_string()))
}

async fn directory(http: &reqwest::Client, url: &str) -> Result<(Directory, HeaderMap), Failure> {
    let answer = http.get(checked(url)?).send().await;
    let answer = answer.map_err(|err| why_not(&err))?;
    let (status, headers) = (answer.status(), answer.headers().clone());
    let text = text_of(answer).await?;
    let found = serde_json::from_str(&text);
    match found {
        Ok(found) if status.is_success() => Ok((found, headers)),
        _ => Err(Failure::other(format!("{url} answers with {status}."))),
    }
}

/// The address of the terms that whoever wants a certificate has to agree to.
pub async fn terms(url: Option<&str>) -> Result<String, Failure> {
    let (found, _) = directory(&http()?, url.unwrap_or(LETS_ENCRYPT)).await?;
    let terms = found.meta.terms_of_service;
    terms.ok_or_else(|| Failure::other("There are no terms to agree to.".into()))
}

/// When to ask again, in seconds since 1970.
fn again_at(headers: &HeaderMap, now: DateTime<Utc>) -> Option<i64> {
    let text = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = text.parse::<u32>() {
        return Some(now.timestamp() + i64::from(seconds));
    }
    let at = DateTime::parse_from_rfc2822(text).ok()?;
    Some(at.timestamp())
}

/// What the other side says about what went wrong.
fn told(problem: &Value, status: StatusCode, again_at: Option<i64>) -> Failure {
    let kind = problem["type"].as_str().unwrap_or_default();
    let kind = kind.rsplit(':').next().unwrap_or_default();
    let detail = problem["detail"].as_str().unwrap_or_default();
    let detail: String = detail.chars().filter(|c| !c.is_control()).collect();
    let why = match kind {
        "connection" => Why::Unreachable,
        "dns" => Why::NoName,
        "tls" | "unauthorized" => Why::SomeoneElse,
        "rateLimited" => Why::Limited,
        _ => Why::Other,
    };
    let text = if detail.is_empty() {
        format!("Let's Encrypt answers with {status} {kind}.")
    } else {
        detail
    };
    Failure {
        again_at,
        ..Failure::new(why, text)
    }
}

struct Client<'a> {
    http: reqwest::Client,
    key: EcdsaKeyPair,
    /// Who we are for the other side, once it knows our key.
    account: Option<String>,
    /// The next number that a request has to carry.
    nonce: Option<String>,
    new_nonce: String,
    web: &'a Web,
}

/// An answer of the other side.
struct Answer {
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Result<Value, Failure> {
        serde_json::from_str(&self.text)
            .map_err(|_| Failure::other("The answer cannot be read.".into()))
    }

    fn location(&self) -> Result<String, Failure> {
        let at = self.headers.get(LOCATION).and_then(|at| at.to_str().ok());
        at.map(str::to_string)
            .ok_or_else(|| Failure::other("The answer names no address.".into()))
    }
}

fn encoded(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn public_part(key: &EcdsaKeyPair) -> (String, String) {
    let point = key.public_key().as_ref();
    (encoded(&point[1..33]), encoded(&point[33..65]))
}

/// RFC 7638: without spaces, and the parts in this order.
fn thumbprint(key: &EcdsaKeyPair) -> String {
    let (x, y) = public_part(key);
    let text = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
    encoded(Sha256::digest(text))
}

fn note_nonce(headers: &HeaderMap) -> Option<String> {
    let nonce = headers.get("replay-nonce")?.to_str().ok()?;
    Some(nonce.to_string())
}

impl<'a> Client<'a> {
    fn signed(&self, url: &str, nonce: &str, content: Option<&Value>) -> Result<Value, Failure> {
        let mut head = json!({"alg": "ES256", "nonce": nonce, "url": url});
        match &self.account {
            Some(account) => head["kid"] = json!(account),
            None => {
                let (x, y) = public_part(&self.key);
                head["jwk"] = json!({"crv": "P-256", "kty": "EC", "x": x, "y": y});
            }
        }
        let head = encoded(head.to_string());
        // Nothing at all stands for "only tell me".
        let content = content.map_or_else(String::new, |content| encoded(content.to_string()));
        let text = format!("{head}.{content}");
        let signature = self.key.sign(&SystemRandom::new(), text.as_bytes());
        let signature = signature.map_err(|_| Failure::other("Nothing could be signed.".into()))?;
        Ok(json!({"protected": head, "payload": content, "signature": encoded(signature)}))
    }

    async fn nonce(&mut self) -> Result<String, Failure> {
        if let Some(nonce) = self.nonce.take() {
            return Ok(nonce);
        }
        let answer = self.http.head(checked(&self.new_nonce)?).send().await;
        let answer = answer.map_err(|err| why_not(&err))?;
        note_nonce(answer.headers())
            .ok_or_else(|| Failure::other("The answer has no number.".into()))
    }

    async fn ask(&mut self, url: &str, content: Option<Value>) -> Result<Answer, Failure> {
        let mut tries = 0;
        loop {
            tries += 1;
            let nonce = self.nonce().await?;
            let body = self.signed(url, &nonce, content.as_ref())?;
            let request = self.http.post(checked(url)?);
            let request = request.header("content-type", "application/jose+json");
            let answer = request.body(body.to_string()).send().await;
            let answer = answer.map_err(|err| why_not(&err))?;
            let (status, headers) = (answer.status(), answer.headers().clone());
            self.nonce = note_nonce(&headers);
            let text = text_of(answer).await?;
            if status.is_success() {
                return Ok(Answer { headers, text });
            }
            let problem: Value = serde_json::from_str(&text).unwrap_or_default();
            let kind = problem["type"].as_str().unwrap_or_default();
            if kind.ends_with(":badNonce") && tries < 5 {
                continue;
            }
            return Err(told(&problem, status, again_at(&headers, self.web.now())));
        }
    }

    /// Asks until it is done: `Some` ends it.
    async fn wait_for(
        &mut self,
        url: &str,
        done: impl Fn(&Value) -> Option<Result<(), Failure>>,
    ) -> Result<Value, Failure> {
        let mut pause = 1;
        loop {
            let answer = self.ask(url, None).await?;
            let state = answer.json()?;
            if let Some(result) = done(&state) {
                return result.map(|()| state);
            }
            let now = self.web.now();
            let asked = again_at(&answer.headers, now).map(|at| at - now.timestamp());
            let seconds = asked.unwrap_or(pause).clamp(1, 15);
            tokio::time::sleep(Duration::from_secs(seconds as u64)).await;
            pause = (pause * 2).min(8);
        }
    }

    /// Shows that this server has the name.
    async fn prove(&mut self, name: &Name, url: &str) -> Result<(), Failure> {
        let state = self.ask(url, None).await?.json()?;
        if state["status"] == "valid" {
            return Ok(());
        }
        let all = state["challenges"].as_array().cloned().unwrap_or_default();
        let is_beside = self.web.live().is_beside;
        let kind = if is_beside { "http-01" } else { "tls-alpn-01" };
        let way = all.iter().find(|way| way["type"] == kind);
        let parts = way.and_then(|way| Some((way["token"].as_str()?, way["url"].as_str()?)));
        let Some((token, answer_at)) = parts else {
            let why = format!("Let's Encrypt does not offer the proof {kind}.");
            return Err(Failure::other(why));
        };
        let word = format!("{token}.{}", thumbprint(&self.key));
        let shown = if is_beside {
            self.web.show_word(token, &word)?
        } else {
            self.show_certificate(name, Sha256::digest(word).into())?
        };
        self.ask(answer_at, Some(json!({}))).await?;
        let proven = self.wait_for(url, |state| match state["status"].as_str() {
            Some("valid") => Some(Ok(())),
            Some("pending") => None,
            _ => {
                let all = state["challenges"].as_array();
                let problem = all.and_then(|all| all.iter().find(|way| way["error"].is_object()));
                let problem = problem.map_or(Value::Null, |way| way["error"].clone());
                Some(Err(told(&problem, StatusCode::OK, None)))
            }
        });
        let proven = proven.await.map(|_| ());
        drop(shown);
        proven
    }

    fn show_certificate(&self, name: &Name, proof: [u8; 32]) -> Result<Shown<'a>, Failure> {
        let now = self.web.now();
        let key = der::new_key()?;
        let says = der::Says {
            name,
            half: &der::public_half(&key)?,
            from: now - TimeDelta::hours(1),
            until: now + TimeDelta::days(1),
            proof: Some(proof),
        };
        let certificate = der::certificate(&says, der::OURS, &key)?;
        Ok(self.web.show(certificate, &key)?)
    }
}

/// Gets a new certificate for `name`. The person has agreed to the terms.
pub(super) async fn issue(
    web: &Web,
    url: Option<&str>,
    account_key: &[u8],
    name: &Name,
) -> Result<Issued, Failure> {
    let work = issue_in_time(web, url.unwrap_or(LETS_ENCRYPT), account_key, name);
    match tokio::time::timeout(IN_ALL, work).await {
        Ok(issued) => issued,
        Err(_) => Err(Failure::new(
            Why::NoInternet,
            "Let's Encrypt did not finish in time.".into(),
        )),
    }
}

async fn issue_in_time(
    web: &Web,
    url: &str,
    account_key: &[u8],
    name: &Name,
) -> Result<Issued, Failure> {
    let http = http()?;
    let (found, headers) = directory(&http, url).await?;
    let date = headers.get(DATE).and_then(|date| date.to_str().ok());
    if let Some(date) = date.and_then(|date| DateTime::parse_from_rfc2822(date).ok()) {
        web.clock_is_behind(date.to_utc() - Utc::now());
    }
    let random = SystemRandom::new();
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, account_key, &random);
    let key = key.map_err(|why| Failure::other(format!("The account key is broken: {why}")))?;
    let mut client = Client {
        http,
        key,
        account: None,
        nonce: None,
        new_nonce: found.new_nonce,
        web,
    };
    // Who is known already gets the same account.
    let agreed = json!({"termsOfServiceAgreed": true});
    let account = client.ask(&found.new_account, Some(agreed)).await?;
    client.account = Some(account.location()?);

    let (kind, value) = match name {
        Name::Ip(ip) => ("ip", ip.to_string()),
        Name::Dns(name) => ("dns", name.clone()),
    };
    let mut wanted = json!({"identifiers": [{"type": kind, "value": value}]});
    if found.meta.profiles.contains_key(PROFILE) {
        wanted["profile"] = json!(PROFILE);
    }
    let order = client.ask(&found.new_order, Some(wanted)).await?;
    let order_at = order.location()?;
    let order = order.json()?;
    for proof in order["authorizations"].as_array().into_iter().flatten() {
        client
            .prove(name, proof.as_str().unwrap_or_default())
            .await?;
    }
    let is_over = |state: &Value, good: &str| match state["status"].as_str() {
        Some(status) if status == good || status == "valid" => Some(Ok(())),
        Some("pending" | "processing") => None,
        _ => Some(Err(told(&state["error"], StatusCode::OK, None))),
    };
    let order = client
        .wait_for(&order_at, |state| is_over(state, "ready"))
        .await?;
    let key = der::new_key()?;
    let request = json!({"csr": encoded(der::request(name, &key)?)});
    let finish_at = order["finalize"].as_str().unwrap_or_default();
    client.ask(finish_at, Some(request)).await?;
    let order = client
        .wait_for(&order_at, |state| is_over(state, "valid"))
        .await?;
    let chain_at = order["certificate"].as_str().unwrap_or_default();
    let chain = client.ask(chain_at, None).await?.text;
    Ok(Issued { chain, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_goes_over_an_open_line() {
        for safe in [
            LETS_ENCRYPT,
            "http://127.0.0.1:14000/dir",
            "http://[::1]:1/dir",
            "http://localhost:14000/dir",
        ] {
            assert!(checked(safe).is_ok(), "{safe}");
        }
        for open in [
            "http://example.org/dir",
            "http://127.0.0.1.example.org/",
            "http://localhost.example.org/",
            "ftp://127.0.0.1/",
            "",
        ] {
            assert!(checked(open).is_err(), "{open}");
        }
    }

    #[test]
    fn what_went_wrong_is_told_in_a_way_that_helps() {
        let of = |kind: &str| {
            let kind = format!("urn:ietf:params:acme:error:{kind}");
            let problem = json!({"type": kind, "detail": "No\u{1b}[2J answer"});
            told(&problem, StatusCode::FORBIDDEN, Some(7))
        };
        assert!(matches!(of("connection").why, Why::Unreachable));
        assert!(matches!(of("dns").why, Why::NoName));
        assert!(matches!(of("unauthorized").why, Why::SomeoneElse));
        assert!(matches!(of("tls").why, Why::SomeoneElse));
        assert!(matches!(of("badCSR").why, Why::Other));
        let limited = of("rateLimited");
        assert!(matches!(limited.why, Why::Limited));
        assert_eq!(limited.again_at, Some(7));
        assert_eq!(limited.detail, "No[2J answer");
        let empty = told(&Value::Null, StatusCode::BAD_GATEWAY, None);
        assert!(empty.detail.contains("502"), "{}", empty.detail);
    }

    #[test]
    fn when_to_come_back_is_read_in_both_ways() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let read = |text: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, text.parse().unwrap());
            again_at(&headers, now)
        };
        assert_eq!(read("60"), Some(1_800_000_060));
        assert_eq!(read("Fri, 15 Jan 2027 08:01:00 GMT"), Some(1_800_000_060));
        assert_eq!(read("soon"), None);
        assert_eq!(again_at(&HeaderMap::new(), now), None);
    }

    #[test]
    fn the_print_of_a_key_has_its_parts_in_order() {
        let kept = der::new_key().unwrap();
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &kept, &random);
        let key = key.unwrap();
        let (x, y) = public_part(&key);
        assert_eq!((x.len(), y.len()), (43, 43));
        // serde_json sorts the names, which is the order that is asked for.
        let text = json!({"kty": "EC", "y": y, "x": x, "crv": "P-256"}).to_string();
        assert_eq!(thumbprint(&key), encoded(Sha256::digest(text)));
    }
}
