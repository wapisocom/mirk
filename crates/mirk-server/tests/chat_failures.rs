use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use mirk_bridge::{discoverer_for, DiscoveryService, ProviderCredentials, ProviderId};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Studio {
    http: reqwest::Client,
    base: String,
}

impl Studio {
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.http
            .post(format!("{}/{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn attach(&self, dir: &Path) {
        self.post(
            "folders",
            json!({"folder_name": "demo", "working_dir": dir}),
        )
        .await
        .error_for_status()
        .unwrap();
    }

    async fn create_thread(&self, dir: Option<&Path>) -> String {
        let thread: Value = self
            .post("threads", json!({"folder": "demo", "working_dir": dir}))
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        thread["thread_id"].as_str().unwrap().to_owned()
    }

    async fn detail(&self, thread: &str) -> Value {
        self.http
            .get(format!("{}/threads/{thread}", self.base))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn message(&self, thread: &str, prompt: &str) -> reqwest::Response {
        self.post(
            &format!("threads/{thread}/messages"),
            json!({"prompt": prompt}),
        )
        .await
    }

    async fn assert_failed(&self, thread: &str, title: &str) {
        let detail = self.detail(thread).await;
        assert_eq!(detail["session"]["state"], "FAILED", "{detail}");
        assert_eq!(detail["session"]["last_arbiter_score"], Value::Null);
        let task = detail["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["title"] == title)
            .expect("the failed turn has a task");
        assert_eq!(task["status"], "failed", "{detail}");
    }
}

#[tokio::test]
async fn failed_chat_turns_and_explicit_project_reattachment() {
    let root = std::env::temp_dir().join(format!("mirk-turns-{}", uuid::Uuid::new_v4()));
    let old = root.join("original");
    let moved = root.join("moved");
    let independent = root.join("independent");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&independent).unwrap();

    // The first message fails, the second gets an empty reply (both on each of the two models, since
    // Auto tries the other one) and the third succeeds.
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let mock = Router::new()
        .route(
            "/api/tags",
            get(|| async { Json(json!({"models": [{"name": "fixture:latest"}, {"name": "gpt-oss:20b"}]})) }),
        )
        .route(
            "/api/show",
            post(|| async { Json(json!({"capabilities": ["completion"]})) }),
        )
        .route(
            "/api/chat",
            post(move |Json(request): Json<Value>| {
                let attempt = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt < 2 {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error": "fixture failure"})),
                        )
                    } else if attempt < 4 {
                        (StatusCode::OK, Json(json!({"message": {"content": ""}})))
                    } else if request["messages"].as_array().unwrap().last().unwrap()["content"] == "Read effort" {
                        let level = request["think"].as_str().unwrap_or("missing");
                        (StatusCode::OK, Json(json!({"message": {"content": level}})))
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({"message": {"role": "assistant", "content": "fixture reply"}})),
                        )
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_url = format!("http://{}", listener.local_addr().unwrap());
    let mock_handle = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    // OLLAMA_HOST is also read by the bridge executing a turn. This integration-test
    // executable contains one test, so its process environment is isolated.
    let previous_host = std::env::var_os("OLLAMA_HOST");
    std::env::set_var("OLLAMA_HOST", &provider_url);
    let store = MirkStore::open_in_memory().unwrap();
    for provider in ProviderId::ALL {
        store
            .set_provider_enabled(provider.as_str(), false)
            .unwrap();
    }
    let credentials = ProviderCredentials {
        ollama_host: Some(provider_url),
        ..Default::default()
    };
    let discovery = DiscoveryService::default();
    let ollama = discoverer_for(ProviderId::OllamaLocal, &credentials);
    let outcome = discovery.discover(ollama.as_ref(), &root, false).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome
        .models
        .iter()
        .any(|m| m.api_model_id == "fixture:latest"));
    let state = AppState::new(DaemonMode::Local, store.clone())
        .with_allowed_root(&root)
        .with_discovery(discovery, Some(credentials), Some(root.clone()));
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    let (addr, daemon) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let studio = Studio {
        base: format!("http://{addr}/api/v1"),
        http: reqwest::Client::builder()
            .no_proxy()
            .default_headers(headers)
            .build()
            .unwrap(),
    };

    studio.attach(&old).await;
    let thread = studio.create_thread(None).await;
    let separate = studio.create_thread(Some(&independent)).await;
    let response = studio.message(&thread, "Describe the project").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    studio.assert_failed(&thread, "Describe the project").await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    store
        .set_provider_enabled(ProviderId::OllamaLocal.as_str(), true)
        .unwrap();
    let providers: Value = studio
        .http
        .get(format!("{}/providers", studio.base))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let runnable: Vec<_> = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["ready"] == true)
        .collect();
    assert_eq!(runnable.len(), 1, "{providers}");
    assert_eq!(runnable[0]["provider_id"], "ollama_local");
    let response = studio.message(&thread, "Summarize the notes").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    studio.assert_failed(&thread, "Summarize the notes").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "Auto tries the other model once"
    );
    let response = studio.message(&thread, "Describe the changes").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    studio.assert_failed(&thread, "Describe the changes").await;

    std::fs::rename(&old, &moved).unwrap();
    let response = studio.message(&thread, "Read the project").await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "a missing directory must stop the turn before execution"
    );

    studio.attach(&moved).await;
    for (id, expected) in [(&thread, &moved), (&separate, &independent)] {
        let data = studio.detail(id).await;
        let saved = Path::new(data["thread"]["working_dir"].as_str().unwrap());
        assert_eq!(
            saved.canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
    }
    let reply: Value = studio
        .message(&thread, "Continue reading")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        reply["messages"].as_array().unwrap().last().unwrap()["content"],
        "fixture reply"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 5);

    let gpt_oss = runnable[0]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["api_model_id"] == "gpt-oss:20b")
        .unwrap();
    for level in ["low", "high"] {
        let reply: Value = studio.post(&format!("threads/{thread}/messages"), json!({
            "prompt": "Read effort", "model_override": gpt_oss["slug"], "effort_override": level,
        })).await.error_for_status().unwrap().json().await.unwrap();
        assert_eq!(
            reply["messages"].as_array().unwrap().last().unwrap()["content"],
            level
        );
    }

    let reconnect = format!("{}/threads/{separate}", studio.base);
    let rejected = studio
        .http
        .patch(&reconnect)
        .json(&json!({"working_dir": old}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rebound = studio
        .http
        .patch(&reconnect)
        .json(&json!({"working_dir": moved}))
        .send()
        .await
        .unwrap();
    assert_eq!(rebound.status(), StatusCode::NO_CONTENT);
    let detail = studio.detail(&separate).await;
    let rebound_path = Path::new(detail["thread"]["working_dir"].as_str().unwrap());
    assert_eq!(
        rebound_path.canonicalize().unwrap(),
        moved.canonicalize().unwrap()
    );

    // `mirk session send` to a chat is told at once that the turn started, and the turn still runs.
    let session = detail["thread"]["session_id"].as_str().unwrap();
    let sent = studio
        .post(
            &format!("sessions/{session}/commands"),
            json!({"prompt": "Sent from the terminal"}),
        )
        .await;
    assert_eq!(sent.status(), StatusCode::ACCEPTED);
    let sent: Value = sent.json().await.unwrap();
    assert_eq!(sent["status"], "started", "{sent}");
    let mut answered = false;
    for _ in 0..200 {
        let detail = studio.detail(&separate).await;
        let messages = detail["messages"].as_array().unwrap();
        answered = messages
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == "Sent from the terminal")
            && messages.last().unwrap()["content"] == "fixture reply";
        if answered {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(answered, "the turn started from the terminal finishes");

    daemon.abort();
    mock_handle.abort();
    if let Some(host) = previous_host {
        std::env::set_var("OLLAMA_HOST", host);
    } else {
        std::env::remove_var("OLLAMA_HOST");
    }
    std::fs::remove_dir_all(root).unwrap();
}
