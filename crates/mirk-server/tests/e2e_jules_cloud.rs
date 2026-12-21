//! End-to-end test for the Cloud tab's Jules source against a local fake of the Jules API:
//! 1. A wrong key is rejected and never stored.
//! 2. A working key is stored, its sessions are imported as `origin: "cloud"` chats, and the
//!    key itself never appears in any reply.
//! 3. `GET /api/v1/threads?origin=cloud|local` splits the list and reports `cloud_total`.
//! 4. Disconnecting removes the key but keeps the imported chats.
//! 5. A Mirk without user integrations refuses to store a key at all.

use axum::{
    extract::Path,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use serde_json::{json, Value};
use std::sync::Arc;

const GOOD_KEY: &str = "AQ.julesTestKey1234567890";

fn key_ok(headers: &HeaderMap) -> bool {
    headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|k| k == GOOD_KEY)
}

async fn start_fake_jules() -> String {
    let app = Router::new()
        .route(
            "/v1alpha/sessions",
            get(|headers: HeaderMap| async move {
                if !key_ok(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({
                    "sessions": [{
                        "name": "sessions/s1",
                        "id": "s1",
                        "title": "Add dark mode",
                        "prompt": "Add a dark mode toggle",
                        "sourceContext": { "source": "sources/github/acme/webapp" },
                        "state": "COMPLETED",
                        "url": "https://jules.google.com/session/s1",
                        "createTime": "2026-12-20T09:00:00Z",
                        "updateTime": "2026-12-20T09:30:00Z",
                        "outputs": [{ "pullRequest": {
                            "url": "https://github.com/acme/webapp/pull/7",
                            "title": "Dark mode"
                        }}]
                    }]
                }))
                .into_response()
            }),
        )
        .route(
            "/v1alpha/sessions/:id/activities",
            get(|Path(id): Path<String>, headers: HeaderMap| async move {
                if !key_ok(&headers) || id != "s1" {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({
                    "activities": [
                        { "id": "a1", "createTime": "2026-12-20T09:00:05Z", "originator": "agent",
                          "progressUpdated": { "title": "Reading the theme code" } },
                        { "id": "a2", "createTime": "2026-12-20T09:20:00Z", "originator": "agent",
                          "agentMessaged": { "agentMessage": "Added the toggle and saved the choice." } }
                    ]
                }))
                .into_response()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1alpha")
}

fn client(state: &AppState) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", state.auth_token()).parse().unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

#[tokio::test]
async fn jules_sessions_become_cloud_chats_and_the_key_stays_private() {
    let jules = start_fake_jules().await;
    let home = std::env::temp_dir().join(format!("mirk-e2e-jules-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(home.join(".mirk")).unwrap();

    let store = MirkStore::open_in_memory().unwrap();
    // A hub with a home turns user integrations on for this test home only (never the real one).
    let hub = mirk_bridge::DevslyHub::new(
        home.clone(),
        Some(home.join(".mirk").join("devsly_skills.json")),
        "http://127.0.0.1:9",
    );
    let state = AppState::new(DaemonMode::Local, store.clone())
        .with_devsly(Arc::new(hub))
        .with_jules_base(&jules);
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let base = format!("http://{addr}");
    let http = client(&state);

    // Before a key: available, not configured.
    let status: Value = http
        .get(format!("{base}/api/v1/cloud/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["jules"]["available"], true);
    assert_eq!(status["jules"]["key_configured"], false);

    // 1. A wrong key is refused and not stored.
    let res = http
        .put(format!("{base}/api/v1/cloud/jules/key"))
        .json(&json!({ "api_key": "AQ.wrongKey000000000000" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body = res.text().await.unwrap();
    assert!(
        !body.contains("wrongKey"),
        "the key must not be echoed: {body}"
    );
    assert!(mirk_bridge::jules::jules_api_key(&home).is_none());

    // 2. A working key is stored and the session is imported at once.
    let res = http
        .put(format!("{base}/api/v1/cloud/jules/key"))
        .json(&json!({ "api_key": GOOD_KEY }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.unwrap();
    assert!(
        !body.contains(GOOD_KEY),
        "the key must not be echoed: {body}"
    );
    let saved: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(saved["jules"]["key_configured"], true);
    assert_eq!(saved["imported_count"], 1);
    assert_eq!(saved["jules"]["last_sync"]["sessions"], 1);
    assert_eq!(
        mirk_bridge::jules::jules_api_key(&home).as_deref(),
        Some(GOOD_KEY)
    );

    // 3. The list splits by origin.
    let cloud: Value = http
        .get(format!("{base}/api/v1/threads?origin=cloud"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let threads = cloud["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(cloud["cloud_total"], 1);
    let t = &threads[0];
    assert_eq!(t["origin"], "cloud");
    assert_eq!(t["source_agent"], "jules_cloud");
    assert_eq!(t["folder"], "webapp");
    assert_eq!(t["title"], "Add dark mode");

    let local: Value = http
        .get(format!("{base}/api/v1/threads?origin=local&limit=1000"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(local["threads"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["origin"] == "local"));

    let detail: Value = http
        .get(format!(
            "{base}/api/v1/threads/{}",
            t["thread_id"].as_str().unwrap()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let texts: Vec<&str> = detail["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(texts.contains(&"Add a dark mode toggle"), "{texts:?}");
    assert!(texts
        .iter()
        .any(|c| c.contains("Added the toggle and saved the choice.")));
    assert!(texts.iter().any(|c| c.contains("/pull/7")));

    // 4. Disconnecting removes the key, the chat stays.
    let res = http
        .delete(format!("{base}/api/v1/cloud/jules/key"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert!(mirk_bridge::jules::jules_api_key(&home).is_none());
    let after: Value = http
        .get(format!("{base}/api/v1/threads?origin=cloud"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after["threads"].as_array().unwrap().len(), 1);

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn without_user_integrations_no_key_is_stored() {
    let store = MirkStore::open_in_memory().unwrap();
    let state = AppState::new(DaemonMode::Local, store).with_jules_base("http://127.0.0.1:9");
    let (addr, handle) = spawn_server("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let http = client(&state);
    let res = http
        .put(format!("http://{addr}/api/v1/cloud/jules/key"))
        .json(&json!({ "api_key": GOOD_KEY }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::CONFLICT);
    let status: Value = http
        .get(format!("http://{addr}/api/v1/cloud/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["jules"]["available"], false);
    handle.abort();
}
