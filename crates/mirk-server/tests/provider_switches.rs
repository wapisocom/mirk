//! Switching a provider off and on again, over HTTP, as the page does it.

use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use mirk_bridge::{discovery_http_client, DiscoveryService, ProviderCredentials};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A model list that can start to fail.
async fn fake_provider(broken: Arc<AtomicBool>) -> String {
    let app = Router::new()
        .route(
            "/v1/models",
            get(|State(broken): State<Arc<AtomicBool>>| async move {
                if broken.load(Ordering::SeqCst) {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                Json(json!({"object": "list", "data": [
                    {"id": "z-ai/glm-5.3-flash", "object": "model", "type": "chat",
                     "label": "GLM 5.3 Flash", "context_length": 1_048_576}
                ]}))
                .into_response()
            }),
        )
        .with_state(broken);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

struct App {
    http: reqwest::Client,
    base: String,
}

impl App {
    async fn switch(&self, on: bool) -> Value {
        let answer = self
            .http
            .put(format!("{}/api/v1/providers/morse_api/toggle", self.base))
            .json(&json!({ "enabled": on }))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        answer.json().await.unwrap()
    }

    async fn providers(&self) -> Value {
        let answer = self
            .http
            .get(format!("{}/api/v1/providers", self.base))
            .send()
            .await
            .unwrap();
        answer.json().await.unwrap()
    }
}

fn provider(body: &Value) -> &Value {
    body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider_id"] == "morse_api")
        .unwrap()
}

/// Every model of the provider can be used for a chat, and there is at least one.
fn models_usable(body: &Value) -> bool {
    let models = provider(body)["models"].as_array().unwrap();
    !models.is_empty()
        && models
            .iter()
            .all(|m| body["model_state"][m["slug"].as_str().unwrap()]["available"] == true)
}

#[tokio::test]
async fn a_provider_switched_off_comes_back_completely_when_switched_on() {
    let broken = Arc::new(AtomicBool::new(false));
    let creds = ProviderCredentials {
        morse_api_key: Some("sk_morse_9aBc1234567890abcdef".into()),
        morse_base_url: Some(fake_provider(broken.clone()).await),
        ollama_host: Some("127.0.0.1:9".into()),
        ..Default::default()
    };
    let home = std::env::temp_dir().join(format!("mirk-switch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let service = DiscoveryService::with_clients(discovery_http_client(), discovery_http_client())
        .with_min_force_interval(Duration::ZERO);
    let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
        .with_discovery(service, Some(creds), Some(home.clone()));
    let (addr, server) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    let app = App {
        http: reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap(),
        base: format!("http://{addr}"),
    };

    let probe = format!("{}/api/v1/providers/probe", app.base);
    let first: Value = app
        .http
        .post(probe)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(provider(&first)["ready"], true, "{}", provider(&first));
    assert!(models_usable(&first));

    // The second round runs while the provider's own list cannot be read.
    for list_fails in [false, true] {
        broken.store(list_fails, Ordering::SeqCst);
        let off = app.switch(false).await;
        assert_eq!(provider(&off)["enabled"], false);
        assert_eq!(provider(&off)["ready"], false);
        // The page asks again in between, which marks the models as unavailable.
        let seen = app.providers().await;
        assert_eq!(provider(&seen)["enabled"], false);
        assert!(!models_usable(&seen));

        let on = app.switch(true).await;
        assert_eq!(provider(&on)["enabled"], true);
        assert_eq!(provider(&on)["ready"], true);
        assert!(models_usable(&on), "list fails: {list_fails}");
        assert!(!on["active_models"].as_array().unwrap().is_empty());
        assert!(models_usable(&app.providers().await));
    }
    server.abort();
    let _ = std::fs::remove_dir_all(home);
}
