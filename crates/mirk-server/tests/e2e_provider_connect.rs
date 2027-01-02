//! One-click provider connect (`POST /providers/:id/connect`, `GET|DELETE /providers/:id/job`).
//!
//! The tests run the real bridge code against a fake `gemini` script on a private PATH and a
//! private HOME (nothing of the machine's own sign-ins is read). The environment is process
//! wide, so every test takes one lock and resets the sandbox first.
#![cfg(unix)]

use mirk_bridge::LoginPollOptions;
use mirk_server::{spawn_server, AppState, DaemonMode, ProviderActionRunner};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, Instant};

const EMAIL: &str = "someone.private@example.com";

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static ONCE: Once = Once::new();
static ROOT: OnceLock<PathBuf> = OnceLock::new();

fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        std::env::temp_dir().join(format!("mirk-connect-e2e-{}", uuid::Uuid::new_v4()))
    })
}

fn bin_dir() -> PathBuf {
    root().join("bin")
}
fn home_dir() -> PathBuf {
    root().join("home")
}
fn fake_dir() -> PathBuf {
    root().join("fake")
}

const FAKE_GEMINI: &str = r#"#!/bin/sh
case "$1" in
  --version) echo "0.72.0"; exit 0;;
  models) cat "$FAKE_DIR/models.json"; exit 0;;
  --acp)
    echo $$ > "$FAKE_DIR/acp.pid"
    read l1
    echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal","name":"Login with Google"}]}}'
    read l2
    if [ "$(cat "$FAKE_DIR/mode" 2>/dev/null)" = "complete" ]; then
      sleep 0.6
      mkdir -p "$HOME/.gemini"
      cp "$FAKE_DIR/oauth_creds.json" "$HOME/.gemini/oauth_creds.json"
      cp "$FAKE_DIR/settings.json" "$HOME/.gemini/settings.json"
      echo '{"jsonrpc":"2.0","id":2,"result":{}}'
      sleep 1
      exit 0
    fi
    exec sleep 300;;
esac
echo "fake reply"
"#;

fn install_fake_gemini() {
    let p = bin_dir().join("gemini");
    std::fs::write(&p, FAKE_GEMINI).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Fresh sandbox: no CLI installed, nobody signed in, sign-in scripted to `mode`.
fn reset(mode: &str) {
    ONCE.call_once(|| {
        for d in [bin_dir(), home_dir(), fake_dir()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::env::set_var("HOME", home_dir());
        std::env::remove_var("USERPROFILE");
        for v in [
            "GEMINI_CLI_HOME",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "MIRK_GEMINI_BIN",
            "MIRK_CLAUDE_BIN",
            "MIRK_CODEX_BIN",
            "MIRK_OLLAMA_BIN",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
        ] {
            std::env::remove_var(v);
        }
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin_dir().display()));
        // makes the bridge take the ACP sign-in path (no terminal needed)
        std::env::set_var("DISPLAY", ":99");
        std::env::set_var("FAKE_DIR", fake_dir());
    });
    let _ = std::fs::remove_file(bin_dir().join("gemini"));
    let _ = std::fs::remove_dir_all(home_dir().join(".gemini"));
    let _ = std::fs::remove_file(fake_dir().join("acp.pid"));
    mirk_bridge::sdk_bin::forget_lookup_caches();
    let f = fake_dir();
    std::fs::write(f.join("mode"), mode).unwrap();
    std::fs::write(
        f.join("models.json"),
        r#"[{"id":"gemini-2.5-pro","displayName":"Gemini 2.5 Pro"},{"id":"gemini-2.5-flash","displayName":"Gemini 2.5 Flash"}]"#,
    )
    .unwrap();
    // the account's e-mail sits in the credential file: it must never reach an API answer
    std::fs::write(
        f.join("oauth_creds.json"),
        format!(r#"{{"access_token":"a-tok","refresh_token":"r-tok","email":"{EMAIL}"}}"#),
    )
    .unwrap();
    std::fs::write(
        f.join("settings.json"),
        r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
    )
    .unwrap();
}

struct Srv {
    base: String,
    token: String,
    http: reqwest::Client,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Srv {
    async fn start(state: AppState) -> Self {
        let token = state.auth_token().to_string();
        let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
            .await
            .unwrap();
        Self {
            base: format!("http://{addr}"),
            token,
            http: reqwest::Client::new(),
            handle,
        }
    }
    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(m, format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {}", self.token))
    }
    async fn json(&self, m: reqwest::Method, path: &str) -> (u16, Value) {
        let r = self.req(m, path).send().await.unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        assert!(
            !text.contains(EMAIL),
            "an account e-mail leaked from {path}: {text}"
        );
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn job(&self) -> (u16, Value) {
        self.json(reqwest::Method::GET, "/api/v1/providers/google_gemini/job")
            .await
    }
}

fn fast_poll() -> LoginPollOptions {
    LoginPollOptions {
        max_wait: Duration::from_secs(20),
        interval: Duration::from_millis(100),
    }
}

fn local_state() -> AppState {
    AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
        .with_login_poll(fast_poll())
}

async fn wait_for<F: Fn(&Value) -> bool>(srv: &Srv, what: &str, f: F) -> Value {
    let start = Instant::now();
    loop {
        let (code, v) = srv.job().await;
        if code == 200 && f(&v["job"]) {
            return v["job"].clone();
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}; last job: {v}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn pid_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// "Installer": takes a moment, then the CLI exists; "sign-in": the real bridge launcher.
fn installing_runner() -> ProviderActionRunner {
    Arc::new(|pid, action| {
        Box::pin(async move {
            if action == "install" {
                tokio::time::sleep(Duration::from_millis(500)).await;
                install_fake_gemini();
                Ok(mirk_bridge::SdkActionOutcome {
                    provider_id: pid,
                    action: action.to_string(),
                    ok: true,
                    message: "fake installed".to_string(),
                })
            } else {
                mirk_bridge::launch_provider_sdk_login(pid).await
            }
        })
    })
}

#[tokio::test]
async fn connect_walks_install_sign_in_verify_and_reports_models() {
    let _l = LOCK.lock().await;
    reset("complete");
    let srv = Srv::start(local_state().with_provider_action_runner(installing_runner())).await;

    // a person-triggered forced refresh just ran: the post-sign-in discovery must not be
    // swallowed by the 10 s limit that guards those
    let (code, _) = srv
        .json(reqwest::Method::POST, "/api/v1/providers/probe")
        .await;
    assert_eq!(code, 200);
    let (_, before) = srv.json(reqwest::Method::GET, "/api/v1/providers").await;
    let g = before["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "google_gemini")
        .unwrap()
        .clone();
    assert_eq!(g["installed"], false);
    assert_eq!(g["auth_state"], "not_authenticated");
    assert_eq!(g["ready"], false);

    let (code, none) = srv.job().await;
    assert_eq!(code, 404, "no job yet: {none}");

    let (code, started) = srv
        .json(
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        )
        .await;
    assert_eq!(code, 202, "{started}");
    assert!(started["job_id"].as_str().is_some_and(|s| !s.is_empty()));

    // Whoever loads the page again meanwhile goes on with it.
    let path = "/api/v1/providers?known=1";
    let (_, during) = srv.json(reqwest::Method::GET, path).await;
    assert_eq!(during["connecting"], json!(["google_gemini"]));

    let mut seen: Vec<String> = Vec::new();
    let done = {
        let start = Instant::now();
        loop {
            let (_, v) = srv.job().await;
            let phase = v["job"]["phase"].as_str().unwrap_or("").to_string();
            if seen.last() != Some(&phase) {
                seen.push(phase.clone());
            }
            if phase == "done" || phase == "failed" {
                break v["job"].clone();
            }
            assert!(start.elapsed() < Duration::from_secs(30), "stuck: {v}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };
    assert_eq!(done["phase"], "done", "{done} (seen {seen:?})");
    // the very first poll may still show the initial "checking" state
    if seen.first().map(String::as_str) == Some("verifying") {
        seen.remove(0);
    }
    assert_eq!(done["active"], false);
    assert!(done["models"].as_u64().unwrap() >= 2, "{done}");
    assert!(
        done["message"].as_str().unwrap().contains("connected"),
        "{done}"
    );
    assert_eq!(
        seen.first().map(String::as_str),
        Some("installing"),
        "{seen:?}"
    );
    let pos = |p: &str| seen.iter().position(|s| s == p);
    assert!(pos("signing_in").is_some(), "{seen:?}");
    assert!(pos("installing") < pos("signing_in"), "{seen:?}");
    assert!(pos("signing_in") < pos("done"), "{seen:?}");

    // the provider now really is signed in and lists the account's models from the CLI
    let (_, after) = srv.json(reqwest::Method::GET, "/api/v1/providers").await;
    assert_eq!(after["connecting"], json!([]));
    let g = after["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "google_gemini")
        .unwrap()
        .clone();
    assert_eq!(g["installed"], true);
    assert_eq!(g["authenticated"], true);
    assert_eq!(g["auth_state"], "authenticated");
    assert_eq!(g["ready"], true);
    assert_eq!(g["discovery"]["source"], "cli_list", "{g}");
    let models = g["models"].as_array().unwrap();
    assert!(models.iter().any(|m| m["api_model_id"] == "gemini-2.5-pro"));
    assert!(models
        .iter()
        .all(|m| m["runnable_via"] == "cli" || m["runnable_via"] == "both"));

    // a finished job is not cancellable; the lock is released
    let (code, c) = srv
        .json(
            reqwest::Method::DELETE,
            "/api/v1/providers/google_gemini/job",
        )
        .await;
    assert_eq!((code, &c["cancelled"]), (200, &json!(false)));
    srv.handle.abort();
}

#[tokio::test]
async fn second_connect_is_409_and_cancel_ends_the_sign_in_process() {
    let _l = LOCK.lock().await;
    reset("wait");
    install_fake_gemini();
    let srv = Srv::start(local_state()).await;

    let (code, v) = srv
        .json(
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        )
        .await;
    assert_eq!(code, 202, "{v}");
    let job = wait_for(&srv, "signing_in", |j| j["phase"] == "signing_in").await;
    assert_eq!(job["active"], true);

    // same provider again: 409, also for the legacy endpoints; another provider is not blocked
    for path in [
        "/api/v1/providers/google_gemini/connect",
        "/api/v1/providers/google_gemini/install",
        "/api/v1/providers/google_gemini/login",
    ] {
        let (code, v) = srv.json(reqwest::Method::POST, path).await;
        assert_eq!(code, 409, "{path}: {v}");
    }

    // the sign-in helper process is running
    let pid_file = fake_dir().join("acp.pid");
    let start = Instant::now();
    let pid = loop {
        if let Ok(p) = std::fs::read_to_string(&pid_file) {
            if !p.trim().is_empty() {
                break p.trim().to_string();
            }
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no ACP process");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(pid_alive(&pid));

    let (code, c) = srv
        .json(
            reqwest::Method::DELETE,
            "/api/v1/providers/google_gemini/job",
        )
        .await;
    assert_eq!(code, 200, "{c}");
    assert_eq!(c["cancelled"], true);
    assert_eq!(c["job"]["phase"], "failed");
    assert_eq!(c["job"]["cancelled"], true);
    assert_eq!(c["job"]["active"], false);

    // the process really ended
    let start = Instant::now();
    while pid_alive(&pid) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "sign-in process {pid} survived the cancel"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // the lock is free again: a new attempt starts (and is cancelled again to clean up)
    let start = Instant::now();
    loop {
        let (code, _) = srv
            .json(
                reqwest::Method::POST,
                "/api/v1/providers/google_gemini/connect",
            )
            .await;
        if code == 202 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "lock not released"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    srv.json(
        reqwest::Method::DELETE,
        "/api/v1/providers/google_gemini/job",
    )
    .await;
    srv.handle.abort();
}

#[tokio::test]
async fn failed_install_is_reported_with_the_installers_message() {
    let _l = LOCK.lock().await;
    reset("wait");
    let runner: ProviderActionRunner = Arc::new(|pid, action| {
        Box::pin(async move {
            Ok(mirk_bridge::SdkActionOutcome {
                provider_id: pid,
                action: action.to_string(),
                ok: false,
                message: "npm can't write to its global folder (permission denied).".to_string(),
            })
        })
    });
    let srv = Srv::start(local_state().with_provider_action_runner(runner)).await;
    let (code, _) = srv
        .json(
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        )
        .await;
    assert_eq!(code, 202);
    let job = wait_for(&srv, "failure", |j| j["phase"] == "failed").await;
    assert!(job["message"]
        .as_str()
        .unwrap()
        .contains("permission denied"));
    assert_eq!(job["cancelled"], false);
    assert_eq!(job["active"], false);
    // and the card can try again
    let (code, _) = srv
        .json(
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        )
        .await;
    assert_eq!(code, 202);
    srv.handle.abort();
}

#[tokio::test]
async fn hub_is_forbidden_and_token_and_origin_protections_apply() {
    let _l = LOCK.lock().await;
    reset("wait");
    // Hub: 403 for all three, nothing is started
    let hub = AppState::with_token(
        DaemonMode::Hub,
        MirkStore::open_in_memory().unwrap(),
        "h".repeat(40),
    )
    .unwrap();
    let hub = Srv::start(hub).await;
    for (m, path) in [
        (
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        ),
        (reqwest::Method::GET, "/api/v1/providers/google_gemini/job"),
        (
            reqwest::Method::DELETE,
            "/api/v1/providers/google_gemini/job",
        ),
    ] {
        let (code, _) = hub.json(m, path).await;
        assert_eq!(code, 403, "{path} on a hub");
    }
    hub.handle.abort();

    let srv = Srv::start(local_state()).await;
    let (code, _) = srv
        .json(reqwest::Method::POST, "/api/v1/providers/nope/connect")
        .await;
    assert_eq!(code, 400);

    // no token -> 401; foreign Origin -> 403; cross-site fetch -> 403
    let url = format!("{}/api/v1/providers/google_gemini/connect", srv.base);
    let r = srv.http.post(&url).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = srv
        .req(
            reqwest::Method::POST,
            "/api/v1/providers/google_gemini/connect",
        )
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = srv
        .req(
            reqwest::Method::DELETE,
            "/api/v1/providers/google_gemini/job",
        )
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // none of the refused calls started anything
    let (code, _) = srv.job().await;
    assert_eq!(code, 404);
    srv.handle.abort();
}
