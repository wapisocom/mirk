//! The door with everything behind it, and the ways to get past it that are known.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Bytes;
use axum::extract::Path as AxumPath;
use axum::http::{HeaderMap, Method};
use axum::routing::{any, get, post};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{SinkExt, StreamExt};
use mirk_store::MirkStore;
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::{spawn_server, DaemonMode};

const LOCAL: &str = "127.0.0.1";

// ---- a small Let's Encrypt ----

struct Authority {
    at: String,
    key: Vec<u8>,
    certificate: Vec<u8>,
    nonces: Mutex<HashSet<String>>,
    accounts: Mutex<HashMap<String, Vec<u8>>>,
    orders: Mutex<Vec<Order>>,
    /// Refuses so many good numbers.
    bad_nonces: AtomicUsize,
    /// From when and until when its certificates are good, in hours from now.
    hours: Mutex<(i64, i64)>,
    /// Refuses each proof, or each order, with this.
    refuses: Mutex<Option<(&'static str, &'static str)>>,
    door: Mutex<u16>,
    /// Where it looks for the proof over port 80.
    site: Mutex<String>,
}

#[derive(Clone)]
struct Order {
    name: Name,
    token: String,
    account: String,
    status: &'static str,
    error: Value,
    certificate: String,
}

/// Takes what a server shows, whatever it is.
#[derive(Debug)]
struct Anything(Mutex<Vec<u8>>);

impl ServerCertVerifier for Anything {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.0.lock().unwrap() = certificate.to_vec();
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

fn client_config() -> rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
}

/// What the door shows to whoever asks with this word.
async fn shown(port: u16, way: &[u8]) -> Result<Vec<u8>> {
    let seen = Arc::new(Anything(Mutex::default()));
    let mut config = client_config()
        .dangerous()
        .with_custom_certificate_verifier(Arc::clone(&seen) as Arc<dyn ServerCertVerifier>)
        .with_no_client_auth();
    config.alpn_protocols = vec![way.to_vec()];
    let tcp = TcpStream::connect((LOCAL, port)).await?;
    let name = ServerName::try_from(LOCAL)?;
    let connector = TlsConnector::from(Arc::new(config));
    connector.connect(name, tcp).await?;
    let seen = seen.0.lock().unwrap().clone();
    Ok(seen)
}

fn decoded(text: &Value) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text.as_str().unwrap()).unwrap()
}

impl Authority {
    async fn start() -> Arc<Self> {
        let tcp = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let key = der::new_key().unwrap();
        let now = Utc::now();
        let says = der::Says {
            name: &Name::parse("ca.example.org").unwrap(),
            half: &der::public_half(&key).unwrap(),
            from: now - TimeDelta::days(1),
            until: now + TimeDelta::days(1),
            proof: None,
        };
        let authority = Arc::new(Self {
            at: format!("http://{}", tcp.local_addr().unwrap()),
            certificate: der::certificate(&says, der::OURS, &key).unwrap(),
            key,
            nonces: Mutex::default(),
            accounts: Mutex::default(),
            orders: Mutex::default(),
            bad_nonces: 0.into(),
            hours: Mutex::new((-1, 159)),
            refuses: Mutex::default(),
            door: Mutex::default(),
            site: Mutex::default(),
        });
        let (dir, all) = (Arc::clone(&authority), Arc::clone(&authority));
        let router = Router::new()
            .route("/dir", get(move || async move { Json(dir.directory()) }))
            .route(
                "/:what/:id",
                post(move |path, body| async move { all.answer(path, body).await }),
            );
        let nonces = Arc::clone(&authority);
        let router = router.route("/nonce", any(move || async move { nonces.headers("") }));
        tokio::spawn(async move { axum::serve(tcp, router).await });
        authority
    }

    fn directory(&self) -> Value {
        let at = &self.at;
        json!({
            "newNonce": format!("{at}/nonce"),
            "newAccount": format!("{at}/account/new"),
            "newOrder": format!("{at}/order/new"),
            "meta": {"termsOfService": "https://example.org/terms", "profiles": {"shortlived": ""}},
        })
    }

    fn url(&self) -> String {
        format!("{}/dir", self.at)
    }

    fn headers(&self, location: &str) -> HeaderMap {
        let nonce = hex::encode(sign_in::random::<8>().unwrap());
        self.nonces.lock().unwrap().insert(nonce.clone());
        let mut headers = HeaderMap::new();
        headers.insert("replay-nonce", nonce.parse().unwrap());
        if !location.is_empty() {
            headers.insert("location", location.parse().unwrap());
        }
        headers
    }

    fn problem(&self, kind: &str, detail: &str) -> Response {
        let kind = format!("urn:ietf:params:acme:error:{kind}");
        let body = Json(json!({"type": kind, "detail": detail}));
        let mut headers = self.headers("");
        headers.insert("retry-after", "3600".parse().unwrap());
        (StatusCode::FORBIDDEN, headers, body).into_response()
    }

    /// Who signed this. Everything that is asked for has to be right.
    fn signed_by(&self, url: &str, body: &Value) -> Result<(String, Value), &'static str> {
        let head: Value = serde_json::from_slice(&decoded(&body["protected"])).unwrap();
        assert_eq!((&head["alg"], &head["url"]), (&json!("ES256"), &json!(url)));
        let nonce = head["nonce"].as_str().unwrap();
        if !self.nonces.lock().unwrap().remove(nonce) {
            return Err("badNonce");
        }
        let take = |left: usize| left.checked_sub(1);
        let bad = self
            .bad_nonces
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, take);
        if bad.is_ok() {
            return Err("badNonce");
        }
        let (account, point) = match head["kid"].as_str() {
            Some(account) => {
                assert!(head.get("jwk").is_none());
                let all = self.accounts.lock().unwrap();
                (account.to_string(), all[account].clone())
            }
            None => {
                let jwk = &head["jwk"];
                let point = [&[4][..], &decoded(&jwk["x"]), &decoded(&jwk["y"])].concat();
                // serde_json writes the names in order, which is what the print asks for.
                let print = URL_SAFE_NO_PAD.encode(Sha256::digest(jwk.to_string()));
                let account = format!("{}/account/{print}", self.at);
                let mut all = self.accounts.lock().unwrap();
                all.insert(account.clone(), point.clone());
                (account, point)
            }
        };
        let text = [&body["protected"], &body["payload"]].map(|part| part.as_str().unwrap());
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
            .verify(text.join(".").as_bytes(), &decoded(&body["signature"]))
            .expect("the account signed this");
        let content = decoded(&body["payload"]);
        let content = match &content[..] {
            [] => Value::Null,
            content => serde_json::from_slice(content).unwrap(),
        };
        Ok((account, content))
    }

    fn told(&self, at: usize, kind: &str) -> Value {
        let (base, order) = (&self.at, self.orders.lock().unwrap()[at].clone());
        match kind {
            "proof" => json!({
                "status": match order.status { "pending" | "invalid" => order.status, _ => "valid" },
                "challenges": [
                    {"type": "http-01", "url": format!("{base}/word/{at}"),
                        "token": order.token, "error": order.error},
                    {"type": "tls-alpn-01", "url": format!("{base}/challenge/{at}"),
                        "token": order.token, "error": order.error},
                ],
            }),
            _ => json!({
                "status": order.status,
                "authorizations": [format!("{base}/proof/{at}")],
                "finalize": format!("{base}/finish/{at}"),
                "certificate": format!("{base}/certificate/{at}"),
            }),
        }
    }

    async fn answer(
        &self,
        AxumPath((what, id)): AxumPath<(String, String)>,
        body: Bytes,
    ) -> Response {
        let body: Value = serde_json::from_slice(&body).unwrap();
        let here = format!("{}/{what}/{id}", self.at);
        let (account, content) = match self.signed_by(&here, &body) {
            Ok(signed) => signed,
            Err(kind) => return self.problem(kind, "again"),
        };
        let refuses = *self.refuses.lock().unwrap();
        let at = id.parse::<usize>();
        match (what.as_str(), at) {
            ("account", _) => {
                assert_eq!(content, json!({"termsOfServiceAgreed": true}));
                (self.headers(&account), Json(json!({}))).into_response()
            }
            ("order", Err(_)) => {
                if let Some(("rateLimited", detail)) = refuses {
                    return self.problem("rateLimited", detail);
                }
                let wanted = &content["identifiers"][0];
                let name = Name::parse(wanted["value"].as_str().unwrap()).unwrap();
                let kind = if name == Name::parse(LOCAL).unwrap() {
                    "ip"
                } else {
                    "dns"
                };
                assert_eq!(wanted["type"], kind);
                assert_eq!(content["profile"], "shortlived");
                let at = {
                    let mut orders = self.orders.lock().unwrap();
                    orders.push(Order {
                        name,
                        token: hex::encode(sign_in::random::<16>().unwrap()),
                        account,
                        status: "pending",
                        error: Value::Null,
                        certificate: String::new(),
                    });
                    orders.len() - 1
                };
                let headers = self.headers(&format!("{}/order/{at}", self.at));
                (StatusCode::CREATED, headers, Json(self.told(at, "order"))).into_response()
            }
            ("challenge" | "word", Ok(at)) => {
                let order = self.orders.lock().unwrap()[at].clone();
                let print = order.account.rsplit('/').next().unwrap();
                let word = format!("{}.{print}", order.token);
                let is_proven = if what == "word" {
                    let site = self.site.lock().unwrap().clone();
                    let at = format!("http://{site}/.well-known/acme-challenge/{}", order.token);
                    let seen = reqwest::get(at).await.expect("the site answers");
                    seen.text().await.unwrap().trim_end() == word
                } else {
                    let port = *self.door.lock().unwrap();
                    let seen = shown(port, door::PROOF).await.expect("the door answers");
                    let proof = Sha256::digest(word);
                    seen.windows(32).any(|part| part == &proof[..])
                };
                let mut orders = self.orders.lock().unwrap();
                orders[at].status = match (is_proven, refuses) {
                    (true, None) => "ready",
                    (_, refuses) => {
                        let (kind, detail) = refuses.unwrap_or(("unauthorized", "wrong proof"));
                        let kind = format!("urn:ietf:params:acme:error:{kind}");
                        orders[at].error = json!({"type": kind, "detail": detail});
                        "invalid"
                    }
                };
                drop(orders);
                (self.headers(""), Json(json!({}))).into_response()
            }
            ("finish", Ok(at)) => {
                let request = decoded(&content["csr"]);
                let start = request.windows(3).position(|part| part == [3, 0x42, 0]);
                let half = &request[start.unwrap() + 3..][..65];
                let (from, until) = *self.hours.lock().unwrap();
                let now = Utc::now();
                let name = self.orders.lock().unwrap()[at].name.clone();
                let says = der::Says {
                    name: &name,
                    half,
                    from: now + TimeDelta::hours(from),
                    until: now + TimeDelta::hours(until),
                    proof: None,
                };
                let made = der::certificate(&says, der::OURS, &self.key).unwrap();
                let mut orders = self.orders.lock().unwrap();
                orders[at].certificate =
                    pem("CERTIFICATE", &made) + &pem("CERTIFICATE", &self.certificate);
                orders[at].status = "valid";
                drop(orders);
                (self.headers(""), Json(self.told(at, "order"))).into_response()
            }
            ("certificate", Ok(at)) => {
                let chain = self.orders.lock().unwrap()[at].certificate.clone();
                (self.headers(""), chain).into_response()
            }
            (what, Ok(at)) => (self.headers(""), Json(self.told(at, what))).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    fn count(&self) -> usize {
        self.orders.lock().unwrap().len()
    }
}

// ---- a Mirk with a door ----

struct Home {
    authority: Arc<Authority>,
    folder: PathBuf,
    state: AppState,
    /// Of Mirk itself, on this computer.
    near: String,
    web: Arc<Web>,
}

impl Drop for Home {
    fn drop(&mut self) {
        self.state.request_shutdown();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn ports() -> Ports {
    let any = vec![SocketAddr::from(([127, 0, 0, 1], 0))];
    Ports {
        page: any.clone(),
        beside: Vec::new(),
        redirect: any,
        other: None,
        at_least: Duration::ZERO,
    }
}

impl Home {
    fn folder() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("mirk-web-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        // A link in the way to it would make a project look as if it lay elsewhere.
        crate::paths::canonical(&folder).unwrap()
    }

    async fn new() -> Self {
        Self::at(Self::folder(), Authority::start().await).await
    }

    async fn at(folder: PathBuf, authority: Arc<Authority>) -> Self {
        Self::with(folder, authority, ports()).await
    }

    async fn with(folder: PathBuf, authority: Arc<Authority>, ports: Ports) -> Self {
        let web = Web::with_ports(&folder.join("web"), ports).unwrap();
        let store = MirkStore::open_in_memory().unwrap();
        let mut state = AppState::new(DaemonMode::Local, store).with_allowed_root(&folder);
        state.web = Some(Arc::clone(&web));
        let (at, _) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
            .await
            .unwrap();
        Self {
            authority,
            folder,
            state,
            near: format!("http://{at}"),
            web,
        }
    }

    async fn open(&self) -> Result<Done, Failure> {
        self.open_at(LOCAL, None).await
    }

    /// From now on the certificate is due, and there is no other one.
    fn needs_a_new_one(&self) {
        let _ = std::fs::remove_file(self.certificate_file());
        self.is_due();
    }

    fn is_due(&self) {
        self.web.change().certificate.as_mut().unwrap().renew_at = 0;
    }

    fn certificate_file(&self) -> PathBuf {
        let file = Web::certificate_file(&Name::parse(LOCAL).unwrap());
        self.folder.join("web").join(file)
    }

    /// Opens the door, with the port that the authority has to know.
    async fn open_at(&self, name: &str, port: Option<u16>) -> Result<Done, Failure> {
        let knows = async {
            loop {
                let port = self.web.live().port;
                if port != 0 {
                    *self.authority.door.lock().unwrap() = port;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let ask = On {
            name: name.into(),
            port,
            agreed_to: "https://example.org/terms".into(),
            directory: Some(self.authority.url()),
        };
        let (_asker, asked) = watch::channel(());
        tokio::select! {
            () = knows => unreachable!(),
            done = self.web.on(ask, &asked) => done,
        }
    }

    async fn opened() -> (Self, Browser) {
        let home = Self::new().await;
        let password = home.open().await.unwrap().password.unwrap();
        let browser = home.browser();
        let (status, _) = browser.sign_in(&password).await;
        assert_eq!(status, 200);
        (home, browser)
    }

    fn port(&self) -> u16 {
        self.web.live().port
    }

    fn browser(&self) -> Browser {
        let root = reqwest::Certificate::from_der(&self.authority.certificate).unwrap();
        let http = reqwest::Client::builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(root)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap();
        Browser {
            http,
            at: self.web.origin().to_string(),
            cookie: Mutex::default(),
            key: Mutex::default(),
        }
    }

    /// The same browser, when the door has another port now.
    fn same(&self, browser: &Browser) -> Browser {
        Browser {
            cookie: Mutex::new(browser.cookie.lock().unwrap().clone()),
            key: Mutex::new(browser.key.lock().unwrap().clone()),
            ..self.browser()
        }
    }

    async fn tls(&self) -> tokio_rustls::client::TlsStream<TcpStream> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.authority.certificate.clone()))
            .unwrap();
        let config = client_config()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = TcpStream::connect((LOCAL, self.port())).await.unwrap();
        TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(LOCAL).unwrap(), tcp)
            .await
            .unwrap()
    }
}

struct Browser {
    http: reqwest::Client,
    at: String,
    cookie: Mutex<String>,
    key: Mutex<String>,
}

type Head<'a> = (&'a str, &'a str);
/// What the page of Mirk sends along.
const PAGE: &[Head] = &[
    ("sec-fetch-site", "same-origin"),
    ("sec-fetch-dest", "empty"),
];
const VISIT: &[Head] = &[
    ("sec-fetch-site", "none"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];

impl Browser {
    fn request(&self, method: Method, path: &str, heads: &[Head]) -> reqwest::RequestBuilder {
        let mut request = self.http.request(method, format!("{}{path}", self.at));
        for (name, value) in heads {
            request = request.header(*name, *value);
        }
        request
    }

    /// With what this browser has, apart from what `heads` says.
    async fn ask(&self, method: Method, path: &str, heads: &[Head<'_>]) -> reqwest::Response {
        let cookie = format!("a=b; __Host-mirk={}", self.cookie.lock().unwrap());
        let key = format!("Bearer {}", self.key.lock().unwrap());
        let mut all: Vec<Head> = vec![("cookie", &cookie), ("authorization", &key)];
        if method != Method::GET {
            all.push(("origin", &self.at));
        }
        for head in heads {
            all.retain(|(name, _)| name != &head.0);
            if !head.1.is_empty() {
                all.push(*head);
            }
        }
        self.request(method, path, &all).send().await.unwrap()
    }

    async fn status(&self, method: Method, path: &str, heads: &[Head<'_>]) -> u16 {
        self.ask(method, path, heads).await.status().as_u16()
    }

    async fn sign_in(&self, password: &str) -> (u16, String) {
        let request = self.request(Method::POST, "/sign-in", &[("origin", &self.at)]);
        let agent = "Mozilla/5.0 (iPhone; x) Version/20.0 Mobile/15E148 Safari/604.1";
        let form = [("name", "mirk"), ("password", password)];
        let answer = request.header("user-agent", agent).form(&form).send().await;
        let answer = answer.unwrap();
        let status = answer.status().as_u16();
        if let Some(cookie) = answer.headers().get("set-cookie") {
            let cookie = cookie.to_str().unwrap();
            for part in ["Path=/", "Secure", "HttpOnly", "SameSite=Strict"] {
                assert!(cookie.contains(part), "{cookie}");
            }
            let cookie = cookie.strip_prefix("__Host-mirk=").unwrap();
            *self.cookie.lock().unwrap() = cookie.split(';').next().unwrap().to_string();
        }
        let text = answer.text().await.unwrap();
        if let Some(key) = text.split("data-key=\"").nth(1) {
            *self.key.lock().unwrap() = key.split('"').next().unwrap().to_string();
        }
        (status, text)
    }

    async fn is_in(&self) -> bool {
        self.status(Method::GET, "/api/v1/threads", PAGE).await == 200
    }
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

async fn socket(home: &Home, browser: &Browser, origin: Option<&str>) -> Result<Socket, u16> {
    let at = browser.at.replace("https://", "wss://");
    let mut request = format!("{at}/ws/client").into_client_request().unwrap();
    let headers = request.headers_mut();
    let cookie = format!("__Host-mirk={}", browser.cookie.lock().unwrap());
    let key = format!("mirk.token.{}", browser.key.lock().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    headers.insert("sec-websocket-protocol", key.parse().unwrap());
    if let Some(origin) = origin {
        headers.insert("origin", origin.parse().unwrap());
    }
    match tokio_tungstenite::client_async(request, home.tls().await).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => Err(answer.status().as_u16()),
        Err(err) => panic!("{err}"),
    }
}

async fn is_alive(socket: &mut Socket) -> bool {
    let ping = json!({"op": "ping"}).to_string();
    if socket.send(Message::Text(ping)).await.is_err() {
        return false;
    }
    let pong = async {
        while let Some(Ok(message)) = socket.next().await {
            if matches!(&message, Message::Text(text) if text.contains("pong")) {
                return true;
            }
        }
        false
    };
    tokio::time::timeout(Duration::from_secs(10), pong)
        .await
        .expect("an answer or the end")
}

// ---- opening ----

#[tokio::test]
async fn the_door_opens_with_a_certificate_and_a_password() {
    let home = Home::new().await;
    assert!(!home.web.report().is_on);
    assert!(home.web.report().address.is_none());
    // Let's Encrypt refuses a number now and then.
    home.authority.bad_nonces.store(2, Ordering::SeqCst);
    let done = home.open().await.unwrap();
    let address = done.address.unwrap();
    assert_eq!(address, format!("https://{LOCAL}:{}", home.port()));
    let password = done.password.unwrap();

    let browser = home.browser();
    let start = browser.request(Method::GET, "/", VISIT).send().await;
    let start = start.unwrap();
    assert_eq!(start.status(), 200);
    let policy = start.headers()["content-security-policy"].to_str().unwrap();
    assert!(
        policy.contains("default-src 'none'") && !policy.contains("script-src"),
        "{policy}"
    );
    assert!(start.text().await.unwrap().contains("Sign in to Mirk"));
    let (status, text) = browser.sign_in("k7qm-4xwp-9tra-h3fd").await;
    assert_eq!(status, 403);
    assert!(text.contains("That is not the password."));
    assert!(!browser.is_in().await);
    let (status, _) = browser.sign_in(&password.to_uppercase()).await;
    assert_eq!(status, 200);
    assert!(browser.is_in().await);
    let start = browser.ask(Method::GET, "/", VISIT).await.text().await;
    assert!(start.unwrap().contains("composer-input"));

    let report = home.web.report();
    assert!(report.is_on && report.is_open && report.trouble.is_none());
    assert_eq!(report.devices[0].name, "Safari on iPhone");
    assert_eq!(report.devices[0].from, LOCAL);

    // Once more: the same password, and no other certificate.
    let again = home.open().await.unwrap();
    assert!(again.password.is_none());
    assert_eq!(home.authority.count(), 1);
    assert!(browser.is_in().await);

    // The files hold nothing with which somebody could come in.
    let kept = std::fs::read_to_string(home.folder.join("web/web.json")).unwrap();
    let plain = password.replace('-', "");
    for secret in [
        &password,
        &plain,
        &*browser.cookie.lock().unwrap(),
        &*browser.key.lock().unwrap(),
    ] {
        assert!(!kept.contains(secret.as_str()));
    }
    // The proof is shown only as long as it is asked for.
    assert!(shown(home.port(), door::PROOF).await.is_err());
}

#[tokio::test]
async fn what_goes_wrong_is_told_and_the_door_stays_closed() {
    let home = Home::new().await;
    let refuse = |what| *home.authority.refuses.lock().unwrap() = what;
    for (kind, why) in [
        ("connection", Why::Unreachable),
        ("dns", Why::NoName),
        ("unauthorized", Why::SomeoneElse),
        ("rateLimited", Why::Limited),
    ] {
        refuse(Some((kind, "told why")));
        let failure = home.open().await.unwrap_err();
        assert_eq!((failure.why, failure.detail.as_str()), (why, "told why"));
        assert_eq!(failure.again_at.is_some(), why == Why::Limited);
        assert_eq!(home.port(), 0, "{kind}: nothing listens");
        assert!(!home.web.report().is_on);
    }
    refuse(None);
    let taken = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let mut ports = ports();
    ports.page = vec![taken.local_addr().unwrap()];
    let other = Web::with_ports(&home.folder.join("other"), ports).unwrap();
    other.start(
        Router::new(),
        Arc::default(),
        home.state.shutdown_tx.subscribe(),
    );
    let ask = |name: &str, directory| On {
        name: name.into(),
        port: None,
        agreed_to: String::new(),
        directory,
    };
    let url = Some(home.authority.url());
    let why = |failed: Result<Done, Failure>| failed.unwrap_err().why;
    let (_asker, asked) = watch::channel(());
    for (name, directory, expected) in [
        (LOCAL, url, Why::Taken),
        ("192.168.1.20", None, Why::Address),
        ("here", None, Why::Address),
    ] {
        assert_eq!(why(other.on(ask(name, directory), &asked).await), expected);
    }
    assert!(home.open().await.is_ok());
}

#[tokio::test]
async fn a_restart_keeps_everybody_signed_in_and_asks_for_no_certificate() {
    let (home, browser) = Home::opened().await;
    assert!(browser.is_in().await);
    let old = home.port();
    home.state.request_shutdown();
    while TcpStream::connect((LOCAL, old)).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (folder, authority) = (home.folder.clone(), Arc::clone(&home.authority));
    // As if the computer went off: nothing tidies up.
    std::mem::forget(home);
    let home = Home::at(folder, authority).await;
    while !home.web.report().is_open {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(home.same(&browser).is_in().await);
    assert_eq!(home.authority.count(), 1);

    home.web.off().await.unwrap();
    assert!(!home.web.report().is_on);
    assert!(TcpStream::connect((LOCAL, home.port().max(1)))
        .await
        .is_err());
    // It opens again with the same password, but everybody has to type it.
    assert!(home.open().await.unwrap().password.is_none());
    assert_eq!(home.authority.count(), 1);
    assert!(!home.same(&browser).is_in().await);
}

#[tokio::test]
async fn a_certificate_is_renewed_in_time_and_nobody_notices() {
    let home = Home::new().await;
    // Half of its time is over from the start.
    *home.authority.hours.lock().unwrap() = (-100, 60);
    let password = home.open().await.unwrap().password.unwrap();
    let browser = home.browser();
    browser.sign_in(&password).await;
    let mut open = socket(&home, &browser, Some(&browser.at)).await.unwrap();
    assert!(is_alive(&mut open).await);
    let first = shown(home.port(), b"http/1.1").await.unwrap();
    *home.authority.hours.lock().unwrap() = (-1, 159);
    *home.authority.door.lock().unwrap() = home.port();
    let changed = async {
        while shown(home.port(), b"http/1.1").await.unwrap() == first {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), changed)
        .await
        .expect("a new certificate");
    assert_eq!(home.authority.count(), 2);
    assert!(is_alive(&mut open).await);
    assert!(browser.is_in().await);
    assert!(home.web.report().trouble.is_none());
}

#[tokio::test]
async fn a_certificate_that_is_over_is_not_shown() {
    let home = Home::new().await;
    *home.authority.hours.lock().unwrap() = (-160, 0);
    home.open().await.unwrap();
    *home.authority.refuses.lock().unwrap() = Some(("connection", "closed"));
    assert!(shown(home.port(), b"http/1.1").await.is_err());
    let tries = async {
        while home.web.report().trouble.is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), tries)
        .await
        .expect("it tries to get a new one");
    let report = home.web.report();
    assert!(report.is_on && !report.is_open && !report.tell);
    assert_eq!(report.trouble.unwrap().why, Why::Unreachable);
}

/// A web server as others have it: it gives out the files of a folder, and sends nobody on.
async fn other_server(site: PathBuf) -> (SocketAddr, JoinHandle<()>) {
    let tcp = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let at = tcp.local_addr().unwrap();
    let give = move |AxumPath(path): AxumPath<String>| {
        let file = site.join(path);
        async move { std::fs::read(file).map_err(|_| StatusCode::NOT_FOUND) }
    };
    let router = Router::new().route("/*path", get(give));
    let gives = tokio::spawn(async move { axum::serve(tcp, router).await.unwrap() });
    (at, gives)
}

#[tokio::test]
async fn beside_another_web_server_the_page_gets_a_port_of_its_own() {
    let (folder, authority) = (Home::folder(), Authority::start().await);
    let site = folder.join("site");
    std::fs::create_dir_all(&site).unwrap();
    let (other, gives) = other_server(site.clone()).await;
    *authority.site.lock().unwrap() = other.to_string();
    let taken = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let beside = || Ports {
        page: vec![taken.local_addr().unwrap()],
        beside: vec![vec![taken.local_addr().unwrap()], ports().page],
        redirect: vec![other],
        other: Some(other),
        at_least: Duration::ZERO,
    };
    let home = Home::with(folder.clone(), Arc::clone(&authority), beside()).await;

    // The folder of the web server is not known, so the proof would not get through.
    let failure = home.open().await.unwrap_err();
    assert_eq!(failure.why, Why::NoWay);
    assert_eq!(authority.count(), 0, "Let's Encrypt is left in peace");
    assert!(home.web.kept().place.port.is_none());

    home.web.kept().place.folder = Some(site.clone());
    let done = home.open().await.unwrap();
    let port = home.port();
    assert_eq!(done.address.unwrap(), format!("https://{LOCAL}:{port}"));
    assert!(port != other.port() && port != taken.local_addr().unwrap().port());
    assert!(!site.join(".well-known").exists(), "nothing stays there");
    let browser = home.browser();
    let password = done.password.unwrap();
    assert_eq!(browser.sign_in(&password).await.0, 200);
    assert!(browser.is_in().await);

    // The address stays the same.
    home.state.request_shutdown();
    while TcpStream::connect((LOCAL, port)).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::mem::forget(home);
    let home = Home::with(folder, Arc::clone(&authority), beside()).await;
    while !home.web.report().is_open {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(home.port(), port);
    assert!(home.same(&browser).is_in().await);

    // The other web server is gone for good. Port 80 is taken for as long as the proof needs it.
    gives.abort();
    let _ = gives.await;
    let name = Name::parse(LOCAL).unwrap();
    home.needs_a_new_one();
    let before = authority.count();
    home.open().await.unwrap();
    assert_eq!(authority.count(), before + 1);
    assert!(!home.web.report().has_80 && !home.web.kept().place.has_80);
    drop(TcpListener::bind(other).await.expect("it can start again"));
    let mut place = home.web.kept().place.clone();
    let failed = |count| {
        home.web.change().trouble = Some(Trouble {
            failure: Failure::other("as before".into()),
            since: 0,
            count,
            next: Instant::now() + Duration::from_secs(600),
        });
    };
    failed(1);
    let first = home.web.get_certificate(&name, &mut place, false).await;
    assert_eq!(
        first.err().unwrap().why,
        Why::NoWay,
        "it may only start again"
    );
    failed(2);
    let before = authority.count();
    assert!(home
        .web
        .get_certificate(&name, &mut place, false)
        .await
        .is_ok());
    assert_eq!(authority.count(), before + 1);
    assert!(!home.web.live().has_80);
    TcpListener::bind(other)
        .await
        .expect("port 80 is free again");

    // The page moves to the usual port, which nobody else has now. Port 80 belongs to it.
    drop(taken);
    home.open_at(LOCAL, Some(443)).await.unwrap();
    assert!(home.web.report().has_80);
}

/// A port that nobody has now. The same one can be taken again and again.
async fn free_port() -> SocketAddr {
    let tcp = TcpListener::bind((LOCAL, 0)).await.unwrap();
    tcp.local_addr().unwrap()
}

#[tokio::test]
async fn the_page_moves_to_another_name_and_port_or_stays_as_it_was() {
    const DOMAIN: &str = "mirk.example.org";
    let (page, redirect) = (free_port().await, free_port().await);
    let fixed = Ports {
        page: vec![page],
        redirect: vec![redirect],
        ..ports()
    };
    let home = Home::with(Home::folder(), Authority::start().await, fixed).await;
    let password = home.open().await.unwrap().password.unwrap();
    let browser = home.browser();
    assert_eq!(browser.sign_in(&password).await.0, 200);
    let mut open = socket(&home, &browser, Some(&browser.at)).await.unwrap();
    let orders = || home.authority.count();
    let refuse = |what| *home.authority.refuses.lock().unwrap() = what;

    // The new name does not lead here yet. Whoever is in does not notice the try.
    refuse(Some(("dns", "no such name")));
    let failure = home.open_at(DOMAIN, None).await.unwrap_err();
    assert_eq!((failure.why, orders()), (Why::NoName, 2));
    assert!(is_alive(&mut open).await && browser.is_in().await);
    let report = home.web.report();
    assert!(report.is_open && report.trouble.is_none());
    assert_eq!(report.address.as_deref(), Some(browser.at.as_str()));

    // Another port that somebody has: back to the one from before, without a new certificate.
    let taken = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let other = taken.local_addr().unwrap().port();
    let failure = home.open_at(LOCAL, Some(other)).await.unwrap_err();
    assert_eq!((failure.why, orders()), (Why::Taken, 2));
    assert!(browser.is_in().await);
    assert!(home.web.report().trouble.is_none() && home.web.live().has_80);

    refuse(None);
    let done = home.open_at(DOMAIN, None).await.unwrap();
    assert_eq!(
        done.address,
        Some(format!("https://{DOMAIN}:{}", page.port()))
    );
    assert!(done.password.is_none());
    assert_eq!((home.port(), orders()), (page.port(), 3));
    assert!(home.web.report().has_80);

    drop(taken);
    let done = home.open_at(LOCAL, Some(other)).await.unwrap();
    assert_eq!(done.address, Some(format!("https://{LOCAL}:{other}")));
    assert_eq!(
        (home.port(), orders()),
        (other, 3),
        "its certificate is still good"
    );
    assert!(TcpStream::connect(page).await.is_err());
    assert!(home.same(&browser).is_in().await);
}

#[tokio::test]
async fn a_try_that_fails_costs_one_question_and_undoes_nothing_else() {
    let home = Home::new().await;
    // Over from the start, so Mirk wants a new one at once.
    *home.authority.hours.lock().unwrap() = (-160, 0);
    let old = home.open().await.unwrap().password.unwrap();
    *home.authority.refuses.lock().unwrap() = Some(("connection", "closed"));
    while home.web.report().trouble.is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (port, before) = (home.port(), home.authority.count());
    assert_eq!(home.web.report().listens, Some(port));

    // While it is asked, somebody who knows the old password is thrown out.
    let renews = async {
        while home.authority.count() == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        home.web.renew_password().unwrap().password.unwrap()
    };
    let (failed, new) = tokio::join!(home.open(), renews);
    assert_eq!(failed.unwrap_err().why, Why::Unreachable);
    assert!(home.web.is_password(&new) && !home.web.is_password(&old));
    let from = LOCAL.parse().unwrap();
    assert!(home
        .web
        .begin_session(&old, from, "x", None)
        .unwrap()
        .is_none());
    assert!(home
        .web
        .begin_session(&new, from, "x", None)
        .unwrap()
        .is_some());

    // One question, and the next one only after a while.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!((home.port(), home.authority.count()), (port, before + 1));
    assert_eq!(home.web.live().trouble.as_ref().unwrap().count, 2);
    assert!(home.web.pause() > Duration::from_secs(300));
}

#[tokio::test]
async fn nobody_waits_for_the_answer_or_it_cannot_be_kept_and_the_page_stays_closed() {
    let home = Home::new().await;
    let ask = || On {
        name: LOCAL.into(),
        port: None,
        agreed_to: String::new(),
        directory: Some(home.authority.url()),
    };
    let tells = async {
        while home.port() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        *home.authority.door.lock().unwrap() = home.port();
    };
    let (asker, asked) = watch::channel(());
    drop(asker);
    let (done, ()) = tokio::join!(home.web.on(ask(), &asked), tells);
    assert!(done.is_err());
    assert!(!home.web.report().is_on && home.port() == 0);

    // A folder at the place of the file, as if the disk was full.
    let file = home.folder.join("web/web.json");
    let _ = std::fs::remove_file(&file);
    std::fs::create_dir_all(file.join("x")).unwrap();
    assert!(home.open().await.is_err());
    assert!(!home.web.report().is_on && home.port() == 0);
    std::fs::remove_dir_all(&file).unwrap();
    assert!(home.open().await.unwrap().password.is_some());
    assert_eq!(home.authority.count(), 1, "the certificate was kept");

    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(file.join("x")).unwrap();
    let failure = home.web.off().await.unwrap_err();
    assert!(failure.detail.contains("opens again"), "{}", failure.detail);
    assert_eq!(home.port(), 0);
}

#[tokio::test]
async fn port_80_is_left_to_a_web_server_that_starts_later() {
    let (folder, authority) = (Home::folder(), Authority::start().await);
    let theirs = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let at = theirs.local_addr().unwrap();
    let fixed = || Ports {
        redirect: vec![at],
        ..ports()
    };
    let home = Home::with(folder.clone(), Arc::clone(&authority), fixed()).await;
    home.open().await.unwrap();
    assert!(!home.web.report().has_80);

    let restarted = |home: Home| async {
        let port = home.port();
        home.state.request_shutdown();
        while TcpStream::connect((LOCAL, port)).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::mem::forget(home);
        let home = Home::with(folder.clone(), Arc::clone(&authority), fixed()).await;
        while !home.web.report().is_open {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        home
    };
    drop(theirs);
    let home = restarted(home).await;
    assert!(!home.web.report().has_80, "it may only start later");
    drop(TcpListener::bind(at).await.expect("nobody took it"));

    // The person opens the page again, and now nobody has it.
    home.open().await.unwrap();
    assert!(home.web.report().has_80);
    assert!(restarted(home).await.web.report().has_80);
}

#[tokio::test]
async fn a_try_that_fails_gives_port_80_back() {
    let theirs = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let at = theirs.local_addr().unwrap();
    let ports = Ports {
        redirect: vec![at],
        ..ports()
    };
    let home = Home::with(Home::folder(), Authority::start().await, ports).await;
    home.open().await.unwrap();
    drop(theirs);
    home.needs_a_new_one();
    *home.authority.refuses.lock().unwrap() = Some(("connection", "closed"));
    assert!(home.open().await.is_err());
    assert!(home.web.report().is_open && !home.web.report().has_80);
    TcpListener::bind(at).await.expect("nobody has it");
}

#[tokio::test]
async fn a_new_certificate_for_an_open_page_is_never_lost() {
    let home = Home::new().await;
    home.open().await.unwrap();
    let is_good = || home.web.live().certificate.as_ref().unwrap().renew_at > 0;

    // Whoever asked for it is gone. The page is open already, so nobody misses anything.
    home.needs_a_new_one();
    let ask = On {
        name: LOCAL.into(),
        port: None,
        agreed_to: String::new(),
        directory: Some(home.authority.url()),
    };
    let (asker, asked) = watch::channel(());
    drop(asker);
    assert!(home.web.on(ask, &asked).await.is_ok());
    assert!(is_good() && home.web.report().trouble.is_none());
    assert_eq!(home.authority.count(), 2);

    // The settings cannot be written, as if the disk was full.
    let file = home.folder.join("web/web.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(file.join("x")).unwrap();
    home.needs_a_new_one();
    assert!(home.open().await.is_err());
    assert!(is_good());
    assert_eq!(home.authority.count(), 3);
    std::fs::remove_dir_all(&file).unwrap();

    // One that lies there and is good is taken before another one is asked for.
    assert!(home.certificate_file().exists());
    home.is_due();
    home.open().await.unwrap();
    assert!(is_good());
    assert_eq!(home.authority.count(), 3);
}

#[tokio::test]
async fn a_clock_that_was_set_right_counts_again() {
    let home = Home::new().await;
    const DAY: i64 = 86_400;
    let ten = Duration::from_secs(10);
    // How far the clock was behind, how far it jumped, and what counts afterwards.
    for (behind, jump, left) in [
        (-10 * DAY, -10 * DAY, 0),
        (-10 * DAY, 0, -10 * DAY),
        (-10 * DAY, -9 * DAY, 0),
        (10 * DAY, 10 * DAY, 0),
        (10 * DAY, 3 * DAY, 10 * DAY),
        (0, 5 * DAY, 0),
    ] {
        let known = &home.web.behind;
        known.store(behind, Ordering::Relaxed);
        home.web
            .look_at_the_clock(TimeDelta::seconds(jump + 10), ten);
        assert_eq!(known.load(Ordering::Relaxed), left, "{behind} {jump}");
    }
}

#[tokio::test]
async fn with_only_port_80_free_mirk_shows_the_proof_there() {
    let (folder, authority) = (Home::folder(), Authority::start().await);
    let taken = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let free = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let redirect = free.local_addr().unwrap();
    drop(free);
    *authority.site.lock().unwrap() = redirect.to_string();
    let ports = Ports {
        page: vec![taken.local_addr().unwrap()],
        beside: vec![ports().page],
        redirect: vec![redirect],
        ..ports()
    };
    let home = Home::with(folder, authority, ports).await;
    let address = home.open().await.unwrap().address.unwrap();
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let asked = http.build().unwrap().get(format!("http://{redirect}/"));
    let answer = asked.send().await.unwrap();
    assert_eq!(answer.headers()["location"], format!("{address}/"));
}

// ---- getting past it ----

#[tokio::test]
async fn without_the_password_there_is_nothing_to_see() {
    let (home, inside) = Home::opened().await;
    let stranger = home.browser();
    for path in [
        "/app.js",
        "/styles.css",
        "/start.js",
        "/index.html",
        "/assets/logo-mark.svg",
        "/health",
        "/api/v1/threads",
        "/api/v1/web",
        "/API/v1/threads",
        "//api/v1/threads",
        "/api/../api/v1/threads",
        "/%61pi/v1/threads",
        "/preview/",
        "/preview/x/index.html",
        "/download/Mirk-Studio.exe",
        "/sign-out",
        "/ws/client",
        "/favicon.ico",
    ] {
        for heads in [PAGE, VISIT, &[][..]] {
            let status = stranger.status(Method::GET, path, heads).await;
            let is_closed = matches!(status, 401 | 403 | 404);
            assert!(is_closed, "{path} {heads:?}: {status}");
        }
        let status = stranger.status(Method::POST, path, PAGE).await;
        assert!(matches!(status, 401 | 403 | 404), "POST {path}: {status}");
    }
    let token = home.state.auth_token().to_string();
    let bearer = format!("Bearer {token}");
    let with_token = [("authorization", bearer.as_str()), PAGE[0], PAGE[1]];
    assert_eq!(
        stranger
            .status(Method::GET, "/api/v1/threads", &with_token)
            .await,
        401,
        "the token of this computer opens nothing from outside"
    );
    assert_eq!(
        inside
            .status(Method::GET, "/api/v1/threads", &with_token)
            .await,
        401
    );

    // Nothing that is sent out has the token.
    for path in ["/", "/app.js", "/start.js", "/styles.css", "/api/v1/web"] {
        let answer = inside.ask(Method::GET, path, PAGE).await;
        assert_eq!(answer.status(), 200, "{path}");
        assert!(!format!("{:?}", answer.headers()).contains(&token));
        let text = answer.text().await.unwrap();
        assert!(!text.contains(&token), "{path}");
        if path == "/app.js" {
            assert!(text.contains("var EMBEDDED_TOKEN = null;"));
            assert!(text.contains("var IS_WEB = true;"));
            assert!(
                !text.contains("its key. To see"),
                "no path of this computer"
            );
        }
    }
    // The local page is for the user of Mirk, see `visitor`.
    let near = reqwest::get(format!("{}/app.js", home.near)).await.unwrap();
    let near = near.text().await.unwrap();
    assert!(near.contains(&token) && near.contains("var IS_WEB = false;"));
}

#[tokio::test]
async fn the_cookie_alone_opens_nothing() {
    let (home, browser) = Home::opened().await;
    // Another program with a page at this address gets the cookie, but not the key.
    for key in ["", "Bearer x", "Basic x"] {
        let heads = [("authorization", key), PAGE[0], PAGE[1]];
        let status = browser.status(Method::GET, "/api/v1/threads", &heads).await;
        assert_eq!(status, 401, "{key:?}");
        let status = browser.status(Method::POST, "/sign-out", &heads).await;
        assert_eq!(status, 401, "{key:?}");
    }
    // The page asks for a new sign-in instead of going in circles.
    let heads = [("authorization", ""), PAGE[0], PAGE[1]];
    let answer = browser.ask(Method::GET, "/api/v1/threads", &heads).await;
    assert_eq!(answer.headers()["x-mirk-sign-in"], "needed");
    let again = browser.ask(Method::GET, "/sign-in", VISIT).await;
    assert!(again.text().await.unwrap().contains("Sign in to Mirk"));

    let stolen = home.same(&browser);
    *stolen.key.lock().unwrap() = "x".repeat(64);
    assert_eq!(
        socket(&home, &stolen, Some(&stolen.at)).await.unwrap_err(),
        401
    );
    assert!(browser.is_in().await);
}

#[tokio::test]
async fn only_the_page_of_mirk_can_ask() {
    let (home, browser) = Home::opened().await;
    let at = browser.at.clone();
    let port = home.port();
    let other_port = format!("https://{LOCAL}:8443");
    let (get, post) = (Method::GET, Method::POST);
    let threads = "/api/v1/threads";
    let cases: &[(&Method, &str, &[Head], u16)] = &[
        (&get, threads, &[("origin", &at)], 200),
        // A program without a browser can say what it likes, but it needs cookie and key.
        (&get, threads, &[], 200),
        // another name for the same address
        (&get, threads, &[("host", "localhost")], 421),
        (&get, threads, &[("host", LOCAL)], 421),
        (&get, threads, &[("host", "evil.example.org")], 421),
        (&get, "/", &[("host", "evil.example.org")], 421),
        // pages elsewhere, and of other programs at the same address
        (&get, threads, &[("origin", &other_port)], 403),
        (&get, threads, &[("origin", "null")], 403),
        (
            &get,
            threads,
            &[("origin", "https://evil.example.org")],
            403,
        ),
        (&get, threads, &[("sec-fetch-site", "same-site")], 403),
        (&get, threads, &[("sec-fetch-site", "cross-site")], 403),
        (&get, "/app.js", &[("sec-fetch-site", "same-site")], 403),
        (&post, threads, &[("origin", "")], 403),
        (&post, threads, &[("origin", "null")], 403),
        (&post, threads, &[("origin", &other_port)], 403),
        (&post, "/sign-in", &[("origin", &other_port)], 403),
        (&post, "/sign-in", &[("origin", "")], 403),
        (&post, "/sign-out", &[("origin", "null")], 403),
        // only on the server itself
        (&get, "/health", PAGE, 404),
        (&get, "/ws/agent", &[("origin", &at)], 404),
        (&get, "/download/Mirk-Studio.exe", PAGE, 404),
        (&post, "/api/v1/desktop/activate", PAGE, 404),
        (&post, "/api/v1/web", PAGE, 404),
        (&get, "/api/v1/web", PAGE, 200),
    ];
    for (method, path, heads, expected) in cases {
        let status = browser.status((*method).clone(), path, heads).await;
        assert_eq!(status, *expected, "{method} {path} {heads:?}");
    }

    // A whole address in the first line, and two names.
    for request in [
        format!("GET https://{LOCAL}:{port}/ HTTP/1.1\r\nHost: {LOCAL}:{port}\r\n"),
        format!("GET / HTTP/1.1\r\nHost: {LOCAL}:{port}\r\nHost: {LOCAL}:{port}\r\n"),
        "GET / HTTP/1.0\r\n".to_string(),
    ] {
        let mut tls = home.tls().await;
        let text = format!("{request}Connection: close\r\n\r\n");
        tls.write_all(text.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = tls.read_to_end(&mut answer).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(
            answer.starts_with("HTTP/1.1 4") || answer.starts_with("HTTP/1.0 4"),
            "{request}: {answer}"
        );
    }

    // WebSockets ask nobody, so the door does.
    for origin in [None, Some("null"), Some(other_port.as_str())] {
        let refused = socket(&home, &browser, origin).await;
        assert_eq!(refused.unwrap_err(), 403, "{origin:?}");
    }
    let mut good = socket(&home, &browser, Some(&at)).await.unwrap();
    assert!(is_alive(&mut good).await);

    // A link on another page: the browser keeps the cookie back at first.
    let link = [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
        ("cookie", ""),
    ];
    let text = browser.ask(Method::GET, "/", &link).await.text().await;
    assert!(text.unwrap().contains("http-equiv=\"refresh\""));
}

#[tokio::test]
async fn whoever_guesses_waits_and_the_owner_does_not() {
    let (home, browser) = Home::opened().await;
    // Made up, to look like somebody else each time.
    let stranger = home.browser();
    let origin = stranger.at.clone();
    for count in 0..12 {
        let from = format!("203.0.113.{count}");
        let heads = [
            ("origin", origin.as_str()),
            ("x-forwarded-for", &from),
            ("x-real-ip", &from),
            ("forwarded", &from),
        ];
        let request = stranger.request(Method::POST, "/sign-in", &heads);
        let answer = request.form(&[("password", "wrong")]).send().await.unwrap();
        let expected = if count < 10 { 403 } else { 429 };
        assert_eq!(answer.status(), expected, "{count}");
        if expected == 429 {
            assert!(answer.headers().contains_key("retry-after"));
            assert!(answer.text().await.unwrap().contains("Wait 15 minutes."));
        }
    }
    // Who is in already stays in, also from the same address.
    assert!(browser.is_in().await);

    home.web.tries().right(LOCAL.parse().unwrap());
    let long = [("password", "x".repeat(5000))];
    let request = stranger.request(Method::POST, "/sign-in", &[("origin", &origin)]);
    assert_eq!(request.form(&long).send().await.unwrap().status(), 400);
    let request = stranger.request(Method::POST, "/sign-in", &[("origin", &origin)]);
    assert_eq!(request.body("{").send().await.unwrap().status(), 400);
}

#[tokio::test]
async fn signing_out_ends_everything_that_is_open() {
    let (home, browser) = Home::opened().await;
    let (_, password) = (0, home.web.renew_password().unwrap().password.unwrap());
    assert!(!browser.is_in().await, "a new password signs everybody out");
    let phone = home.browser();
    for browser in [&browser, &phone] {
        assert_eq!(browser.sign_in(&password).await.0, 200);
    }
    let mut first = socket(&home, &browser, Some(&browser.at)).await.unwrap();
    let mut second = socket(&home, &phone, Some(&phone.at)).await.unwrap();
    assert!(is_alive(&mut first).await && is_alive(&mut second).await);

    assert_eq!(browser.status(Method::GET, "/sign-out", PAGE).await, 405);
    let out = browser.ask(Method::POST, "/sign-out", PAGE).await;
    assert_eq!(out.status(), 204);
    let clears = out.headers()["clear-site-data"].to_str().unwrap();
    assert!(clears.contains("storage"), "{clears}");
    let cookie = out.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
    assert!(!is_alive(&mut first).await);
    assert!(!browser.is_in().await);
    assert!(is_alive(&mut second).await && phone.is_in().await);

    assert_eq!(browser.sign_in(&password).await.0, 200);
    let everywhere = browser.status(Method::POST, "/sign-out?everywhere", PAGE);
    assert_eq!(everywhere.await, 204);
    assert!(!is_alive(&mut second).await);
    assert!(!phone.is_in().await && !browser.is_in().await);
    assert!(home.web.report().devices.is_empty());
}

#[tokio::test]
async fn closing_ends_everything_at_once_also_while_a_certificate_is_on_its_way() {
    let (home, browser) = Home::opened().await;
    let mut open = socket(&home, &browser, Some(&browser.at)).await.unwrap();
    let busy = home.web.changing.lock().await;
    let ends = async {
        while is_alive(&mut open).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(busy);
    };
    let (closed, ended) = tokio::join!(
        home.web.off(),
        tokio::time::timeout(Duration::from_secs(10), ends)
    );
    assert!(closed.is_ok() && ended.is_ok());
}

#[tokio::test]
async fn a_shown_page_cannot_pose_as_mirk_or_read_files() {
    let (home, browser) = Home::opened().await;
    let root = home.folder.join("site");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("index.html"), "<p>Hello</p>").unwrap();
    std::fs::write(root.join("a.css"), "p{}").unwrap();
    let ticket = home.state.previews.ticket(&root);
    let (page, part) = (
        format!("/preview/{ticket}/index.html"),
        format!("/preview/{ticket}/a.css"),
    );
    assert!(browser.is_in().await);
    // The files of a page come from a page without an origin, and without a cookie.
    let stranger = home.browser();
    let as_part = |dest| [("sec-fetch-site", "cross-site"), ("sec-fetch-dest", dest)];
    let get = || Method::GET;
    for (path, dest) in [(&page, "iframe"), (&part, "style")] {
        let answer = stranger.ask(get(), path, &as_part(dest)).await;
        assert_eq!(answer.status(), 200, "{dest}");
        let policy = answer.headers()["content-security-policy"].to_str();
        let policy = policy.unwrap().to_string();
        assert!(policy.contains("sandbox"), "{policy}");
        assert!(!policy.contains("allow-popups-to-escape-sandbox"));
        assert!(policy.contains(&format!("{}/preview/{ticket}/", browser.at)));
    }
    let font = [
        ("origin", "null"),
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-dest", "font"),
    ];
    assert_eq!(stranger.status(get(), &part, &font).await, 200);
    // All by itself, it could ask for the password.
    for browser in [&browser, &stranger] {
        assert_eq!(browser.status(get(), &page, VISIT).await, 403);
        assert_eq!(browser.status(get(), &page, &[]).await, 403);
        assert_eq!(
            browser.status(get(), &page, &as_part("empty")).await,
            403,
            "a page that is shown reads a file"
        );
    }
    // Mirk itself shows a text that way.
    assert_eq!(browser.status(get(), &part, PAGE).await, 200);
    assert_eq!(stranger.status(get(), &part, PAGE).await, 403);
    assert_eq!(
        stranger
            .status(Method::POST, &page, &as_part("iframe"))
            .await,
        403
    );
    let unknown = "/preview/p-1/index.html";
    assert_eq!(browser.status(get(), unknown, PAGE).await, 404);

    // Nobody is signed in any more, so nobody looks at it.
    browser.ask(Method::POST, "/sign-out", PAGE).await;
    assert_eq!(stranger.status(get(), &page, &as_part("iframe")).await, 401);
}

#[tokio::test]
async fn strangers_who_only_wait_keep_nobody_out() {
    let (home, browser) = Home::opened().await;
    let port = home.port();
    let mut waiting = Vec::new();
    for _ in 0..60 {
        waiting.push(TcpStream::connect((LOCAL, port)).await.unwrap());
    }
    let mut half = home.tls().await;
    half.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
    assert!(browser.is_in().await);
    let (status, _) = home.browser().sign_in("wrong").await;
    assert_eq!(status, 403);
    // They all come from one network here, so the first ones had to go.
    let mut byte = [0];
    let gone = tokio::time::timeout(Duration::from_secs(5), waiting[0].read(&mut byte));
    assert!(matches!(gone.await, Ok(Ok(0) | Err(_))));

    // Too much before the end of the first line.
    let mut tls = home.tls().await;
    let long = format!("GET /{} HTTP/1.1\r\n", "x".repeat(40 * 1024));
    let _ = tls.write_all(long.as_bytes()).await;
    let mut answer = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(10), tls.read_to_end(&mut answer));
    assert!(end.await.is_ok(), "it ends");
    let answer = String::from_utf8_lossy(&answer);
    assert!(
        answer.is_empty() || answer.starts_with("HTTP/1.1 4"),
        "{answer}"
    );
}

#[tokio::test]
async fn the_large_parts_come_packed_and_only_once() {
    let (_home, browser) = Home::opened().await;
    for path in ["/app.js", "/styles.css", "/"] {
        let packed = [("accept-encoding", "gzip, br"), PAGE[0], PAGE[1]];
        let answer = browser.ask(Method::GET, path, &packed).await;
        assert_eq!(answer.headers()["content-encoding"], "gzip");
        let mark = answer.headers()["etag"].to_str().unwrap().to_string();
        let bytes = answer.bytes().await.unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut text)
            .unwrap();
        assert!(bytes.len() * 3 < text.len());
        let plain = browser.ask(Method::GET, path, PAGE).await;
        assert!(!plain.headers().contains_key("content-encoding"));
        assert_eq!(plain.text().await.unwrap(), text);
        let known = [("if-none-match", mark.as_str()), packed[0], PAGE[0]];
        assert_eq!(browser.status(Method::GET, path, &known).await, 304);
    }
    let start = browser.ask(Method::GET, "/", VISIT).await;
    let policy = start.headers()["content-security-policy"].to_str().unwrap();
    let socket = browser.at.replace("https://", "wss://");
    assert!(policy.contains(&format!("connect-src 'self' {socket};")));
    assert!(!policy.contains("localhost"), "{policy}");
}

#[tokio::test]
async fn a_long_chat_comes_packed_and_each_message_only_once() {
    let (home, browser) = Home::opened().await;
    let store = &home.state.store;
    store.create_thread("long", "demo", "Long").unwrap();
    let say = |text: &str| {
        let message = serde_json::json!({
            "message_id": format!("m-{}", text.len()),
            "thread_id": "long",
            "seq": 0,
            "role": "user",
            "content": text,
            "needs_approval": false,
            "created_at": "2027-01-02T10:00:00Z",
        });
        let message = serde_json::from_value(message).unwrap();
        store.append_message(&message).unwrap();
    };
    let words = "These are many words. ".repeat(4_000);
    say(&words);
    say("Short");
    let path = "/api/v1/threads/long";
    let gzip = [("accept-encoding", "gzip, br"), PAGE[0], PAGE[1]];
    let ask = |path: String| {
        let browser = &browser;
        async move {
            let answer = browser.ask(Method::GET, &path, &gzip).await;
            let is_packed = answer.headers().contains_key("content-encoding");
            let bytes = answer.bytes().await.unwrap();
            let mut text = Vec::new();
            match is_packed {
                true => {
                    let mut gzip = flate2::read::GzDecoder::new(&bytes[..]);
                    std::io::Read::read_to_end(&mut gzip, &mut text).unwrap();
                }
                false => text.extend_from_slice(&bytes),
            }
            let body: serde_json::Value = serde_json::from_slice(&text).unwrap();
            (is_packed, bytes.len(), body)
        }
    };
    let (is_packed, size, whole) = ask(path.to_string()).await;
    assert!(is_packed && size * 20 < words.len(), "{size}");
    assert_eq!(whole["messages"][0]["content"], words);
    let plain = browser.ask(Method::GET, path, PAGE).await;
    assert!(!plain.headers().contains_key("content-encoding"));
    assert_eq!(plain.json::<serde_json::Value>().await.unwrap(), whole);

    // The page says what it has.
    let mark = |n: usize| whole["messages"][n]["mark"].as_str().unwrap().to_string();
    let have = format!("{path}?last=60&have={}{}", mark(0), mark(1));
    say("New");
    let (is_packed, size, news) = ask(have.clone()).await;
    assert!(!is_packed && size < 4_096, "{size}");
    for n in 0..2 {
        let name = &whole["messages"][n]["message_id"];
        let known = serde_json::json!({ "message_id": name, "is_known": true });
        assert_eq!(news["messages"][n], known);
    }
    assert_eq!(news["messages"][2]["content"], "New");
    assert_eq!(news["message_count"], 3);
    // Nonsense is no reason to leave something out.
    for have in ["x", "%C3%A7%C3%A7%C3%A7%C3%A7%C3%A7%C3%A7", &mark(0)[1..]] {
        let (_, _, body) = ask(format!("{path}?have={have}")).await;
        assert_eq!(body["messages"][0]["content"], words, "{have}");
    }
}

#[tokio::test]
async fn whoever_comes_without_encryption_is_sent_to_the_right_address() {
    let tcp = TcpListener::bind((LOCAL, 0)).await.unwrap();
    let at = tcp.local_addr().unwrap();
    let (closing, closed) = watch::channel(false);
    let web = Web::with_ports(&Home::folder(), ports()).unwrap();
    web.kept().place.name = Some("203.0.113.7".into());
    let work = tokio::spawn(door::redirect(Arc::clone(&web), tcp, closed));
    let mut waiting = Vec::new();
    for _ in 0..3 {
        waiting.push(TcpStream::connect(at).await.unwrap());
    }
    let mut tcp = TcpStream::connect(at).await.unwrap();
    let asked = b"GET /x HTTP/1.1\r\nHost: evil.example.org\r\n\r\n";
    tcp.write_all(asked).await.unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 301 "), "{answer}");
    assert!(answer.contains("\r\nLocation: https://203.0.113.7/\r\n"));
    assert!(!answer.contains("evil"));

    // The proof, and only for as long as it is asked for.
    let asked = |name: &str| {
        let url = format!("http://{at}/.well-known/acme-challenge/{name}");
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        http.build().unwrap().get(url).send()
    };
    assert!(web.show_word("../x", "y").is_err());
    let shown = web.show_word("a-B_1", "a-B_1.print").unwrap();
    let proof = asked("a-B_1").await.unwrap();
    assert_eq!(proof.text().await.unwrap(), "a-B_1.print");
    assert_eq!(asked("other").await.unwrap().status(), 301);
    drop(shown);
    assert_eq!(asked("a-B_1").await.unwrap().status(), 301);
    closing.send_replace(true);
    work.await.unwrap();
}

#[test]
fn a_name_is_taken_as_people_write_it() {
    let host = |text: &str| Name::parse(text).map(|name| name.host()).ok();
    for (typed, expected) in [
        ("203.0.113.7", "203.0.113.7"),
        (" https://203.0.113.7/ ", "203.0.113.7"),
        ("2001:DB8:0:0::7", "[2001:db8::7]"),
        ("[2001:db8::7]", "[2001:db8::7]"),
        ("::ffff:203.0.113.7", "203.0.113.7"),
        ("Mirk.Example.org.", "mirk.example.org"),
        ("http://mirk.example.org/x", "mirk.example.org"),
    ] {
        assert_eq!(host(typed).as_deref(), Some(expected), "{typed}");
    }
    for wrong in [
        "",
        "mirk",
        "203.0.113",
        "203.0.113.700",
        "a b.org",
        "-a.org",
        "a..org",
        "x.org:8443",
        "b\u{fc}cher.example",
        "a.org\r\nx",
        "*.example.org",
    ] {
        assert_eq!(host(wrong), None, "{wrong}");
    }
}

#[test]
fn an_address_inside_a_network_is_not_public() {
    let is_public = |text: &str| Name::parse(text).unwrap().is_public();
    for public in [
        "5.6.7.8",
        "100.63.0.1",
        "100.128.0.1",
        "172.32.0.1",
        "2a01:4f9::1",
    ] {
        assert!(is_public(public), "{public}");
    }
    assert!(is_public("mirk.example.org"));
    for inside in [
        "127.0.0.1",
        "10.0.0.5",
        "172.16.0.1",
        "192.168.1.20",
        "100.64.0.1",
        "169.254.169.254",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "fe80::1",
        "fd00::1",
        "ff02::1",
        "2001:db8::1",
        "nas.local",
        "box.home",
        "a.internal",
    ] {
        assert!(!is_public(inside), "{inside}");
    }
}
