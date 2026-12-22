//! Cloud chats over HTTP against a local fake of the Gemini Interactions API: connect, chat,
//! follow up, stop, and pick up an answer that was still awaited when Mirk closed.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use mirk_server::{spawn_server, AppState, CloudBases, DaemonMode};
use mirk_store::{CloudThread, MirkStore};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KEY: &str = "AIzaTestKey-000000000000";

#[derive(Default)]
struct Fake {
    /// Bodies of the messages that arrived, in order. Turn `n` is interaction `i<n>`.
    sent: Vec<Value>,
    reads: usize,
    cancelled: Vec<String>,
}
type Shared = Arc<Mutex<Fake>>;

fn allowed(headers: &HeaderMap) -> bool {
    headers.get("x-goog-api-key").is_some_and(|k| k == KEY)
}

async fn fake_google(fake: Shared) -> String {
    let app = Router::new()
        .route(
            "/v1beta/models",
            get(|headers: HeaderMap| async move {
                if allowed(&headers) {
                    Json(json!({ "models": [] })).into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        )
        .route(
            "/v1beta/interactions",
            post(
                |State(f): State<Shared>, Json(body): Json<Value>| async move {
                    let slow = body["input"] == "slow start";
                    let n = {
                        let mut f = f.lock().unwrap();
                        f.sent.push(body);
                        f.sent.len()
                    };
                    if slow {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Json(json!({ "id": format!("i{n}"), "status": "in_progress",
                             "environment_id": "env1" }))
                },
            ),
        )
        .route(
            "/v1beta/interactions/:id",
            get(
                |State(f): State<Shared>, headers: HeaderMap, Path(id): Path<String>| async move {
                    if !allowed(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let mut f = f.lock().unwrap();
                    f.reads += 1;
                    let n: usize = id[1..].parse().unwrap();
                    let prompt = f
                        .sent
                        .get(n - 1)
                        .map_or("", |b| b["input"].as_str().unwrap());
                    let done = prompt != "wait forever" && f.reads % 2 == 0;
                    Json(json!({
                    "id": id, "environment_id": "env1",
                    "status": if done { "completed" } else { "in_progress" },
                    "steps": [{ "type": "model_output",
                                "content": [{ "type": "text", "text": format!("Answer {n}") }] }]
                }))
                .into_response()
                },
            ),
        )
        .route(
            "/v1beta/interactions/:id/cancel",
            post(
                |State(f): State<Shared>, Path(id): Path<String>| async move {
                    f.lock().unwrap().cancelled.push(id);
                    Json(json!({}))
                },
            ),
        )
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct App {
    http: reqwest::Client,
    base: String,
    home: std::path::PathBuf,
}

impl App {
    async fn start(store: MirkStore, google: &str) -> Self {
        Self::start_with_key(store, google, Some(KEY)).await
    }

    async fn start_with_key(store: MirkStore, google: &str, key: Option<&str>) -> Self {
        let home = std::env::temp_dir().join(format!("mirk-cloud-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".mirk")).unwrap();
        // A hub with a home turns user integrations on for this test home only.
        let hub = mirk_bridge::DevslyHub::new(
            home.clone(),
            Some(home.join(".mirk").join("devsly_skills.json")),
            "http://127.0.0.1:9",
        );
        if let Some(key) = key {
            let engine = mirk_bridge::CloudEngine::Antigravity;
            mirk_bridge::cloud_keys::save_cloud_key(&home, engine, key).unwrap();
        }
        let state = AppState::new(DaemonMode::Local, store)
            .with_devsly(Arc::new(hub))
            .with_cloud_bases(CloudBases {
                jules: Some("http://127.0.0.1:9".into()),
                gemini: Some(google.into()),
                anthropic: Some("http://127.0.0.1:9".into()),
            });
        let (addr, _server) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
            .await
            .unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", state.auth_token()).parse().unwrap(),
        );
        Self {
            http: reqwest::Client::builder()
                .default_headers(headers)
                .build()
                .unwrap(),
            base: format!("http://{addr}/api/v1"),
            home,
        }
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
        let answer = self
            .http
            .request(method, format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    async fn texts(&self, thread: &str) -> Vec<String> {
        let path = format!("/threads/{thread}");
        let (_, body) = self.call(reqwest::Method::GET, &path, json!({})).await;
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn a_cloud_chat_works_like_a_local_one() {
    use reqwest::Method;
    let fake = Shared::default();
    let app = App::start(
        MirkStore::open_in_memory().unwrap(),
        &fake_google(fake.clone()).await,
    )
    .await;

    // Status names no key; a wrong key is refused and the good one stays.
    let (_, status) = app.call(Method::GET, "/cloud/status", json!({})).await;
    assert_eq!(status["engines"]["antigravity"]["key_configured"], true);
    assert_eq!(status["engines"]["claude"]["key_configured"], false);
    assert_eq!(status["engines"]["codex"]["can_chat"], false);
    assert!(!status.to_string().contains(KEY));
    let wrong = json!({ "api_key": "AIzaWrongKey-11111111111" });
    let (code, _) = app.call(Method::PUT, "/cloud/antigravity/key", wrong).await;
    assert_eq!(code, 401);
    let (code, _) = app
        .call(
            Method::POST,
            "/cloud/threads",
            json!({ "engine": "claude" }),
        )
        .await;
    assert_eq!(code, 409, "no key for Claude");

    let bad = json!({ "engine": "antigravity", "repo": "webapp" });
    let (code, _) = app.call(Method::POST, "/cloud/threads", bad).await;
    assert_eq!(code, 400, "no message could ever be sent there");
    let new = json!({ "engine": "antigravity", "repo": "https://github.com/acme/webapp.git" });
    let (code, thread) = app.call(Method::POST, "/cloud/threads", new).await;
    assert_eq!(code, 201);
    assert_eq!(thread["origin"], "cloud");
    assert_eq!(thread["folder"], "webapp");
    let id = thread["thread_id"].as_str().unwrap();
    let messages = format!("/threads/{id}/messages");

    for (n, prompt) in ["Add a test", "And another"].into_iter().enumerate() {
        let (code, body) = app
            .call(Method::POST, &messages, json!({ "prompt": prompt }))
            .await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["session"]["state"], "COMPLETED");
        let last = body["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["content"], format!("Answer {}", n + 1));
        assert_eq!(last["model_name"], "Antigravity · Cloud");
    }
    {
        let fake = fake.lock().unwrap();
        assert!(fake.sent[0]["environment"]["sources"][0]["source"]
            .as_str()
            .unwrap()
            .ends_with("acme/webapp"));
        assert_eq!(fake.sent[1]["previous_interaction_id"], "i1");
        assert_eq!(fake.sent[1]["environment"], "env1");
    }

    let (code, body) = app
        .call(Method::POST, &messages, json!({ "prompt": "/compact" }))
        .await;
    assert_eq!(code, 409, "{body}");

    // Stop reaches the vendor, and the chat goes on afterwards.
    let sending = app.call(Method::POST, &messages, json!({ "prompt": "wait forever" }));
    let stopping = async {
        while fake.lock().unwrap().sent.len() < 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        app.call(Method::POST, &format!("/threads/{id}/cancel"), json!({}))
            .await
    };
    let (_, (code, body)) = tokio::join!(sending, stopping);
    assert_eq!(code, 200, "{body}");
    for _ in 0..50 {
        if !fake.lock().unwrap().cancelled.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fake.lock().unwrap().cancelled, ["i3"]);
    let (code, body) = app
        .call(Method::POST, &messages, json!({ "prompt": "Go on" }))
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(app.texts(id).await.last().unwrap(), "Answer 4");
    // The stopped turn cannot be continued, the one before it can.
    assert_eq!(
        fake.lock().unwrap().sent[3]["previous_interaction_id"],
        "i2"
    );

    // Stopped while the message is still on its way: the agent is stopped once it has started,
    // and only then does the next message go out.
    let sending = app.call(Method::POST, &messages, json!({ "prompt": "slow start" }));
    let stopping = async {
        while fake.lock().unwrap().sent.len() < 5 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let cancel = format!("/threads/{id}/cancel");
        app.call(Method::POST, &cancel, json!({})).await.0
    };
    assert_eq!(tokio::join!(sending, stopping).1, 200);
    let (code, body) = app
        .call(Method::POST, &messages, json!({ "prompt": "Once more" }))
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(app.texts(id).await.last().unwrap(), "Answer 6");
    let fake = fake.lock().unwrap();
    assert_eq!(fake.cancelled, ["i3", "i5"]);
    assert_eq!(fake.sent[5]["previous_interaction_id"], "i4");
}

/// A chat `t1` whose first message is with the cloud agent.
fn store_with_awaited_answer(fake: &Shared) -> MirkStore {
    fake.lock()
        .unwrap()
        .sent
        .push(json!({ "input": "Slow job" }));
    let store = MirkStore::open_in_memory().unwrap();
    store
        .create_thread_full(
            "t1",
            "webapp",
            None,
            "Slow job",
            "antigravity_cloud",
            None,
            None,
            0,
        )
        .unwrap();
    store
        .save_cloud_thread(&CloudThread {
            thread_id: "t1".into(),
            engine: "antigravity".into(),
            repo: None,
            reference: json!({ "session_id": "i1", "last_run_id": "i1" }).to_string(),
            run_id: Some("i1".into()),
            task_id: Some("task-1".into()),
            url: None,
        })
        .unwrap();
    store
}

async fn expect_the_answer(app: &App, store: &MirkStore) {
    for _ in 0..200 {
        if !app.texts("t1").await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(app.texts("t1").await, ["Answer 1"]);
    assert!(store.awaited_cloud_threads().unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_awaited_when_mirk_closed_arrives_after_the_next_start() {
    let fake = Shared::default();
    let store = store_with_awaited_answer(&fake);
    let app = App::start(store.clone(), &fake_google(fake).await).await;
    expect_the_answer(&app, &store).await;
}

#[tokio::test]
async fn a_missing_key_does_not_lose_an_awaited_answer() {
    use reqwest::Method;
    let fake = Shared::default();
    let store = store_with_awaited_answer(&fake);
    let app = App::start_with_key(store.clone(), &fake_google(fake).await, None).await;

    // Stopping something else in the chat leaves the earlier answer awaited.
    let (code, body) = app
        .call(Method::POST, "/threads/t1/cancel", json!({}))
        .await;
    assert_eq!(code, 200, "{body}");
    // A new message cannot overtake it, and nothing is written into the chat as its answer.
    let (code, _) = app
        .call(
            Method::POST,
            "/threads/t1/messages",
            json!({ "prompt": "Next" }),
        )
        .await;
    assert_eq!(code, 401);
    assert_eq!(store.awaited_cloud_threads().unwrap().len(), 1);

    let (code, body) = app
        .call(
            Method::PUT,
            "/cloud/antigravity/key",
            json!({ "api_key": KEY }),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    for _ in 0..200 {
        if store.awaited_cloud_threads().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let texts = app.texts("t1").await;
    assert_eq!(
        texts.iter().filter(|t| *t == "Answer 1").count(),
        1,
        "{texts:?}"
    );
}
