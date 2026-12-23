//! `POST /api/v1/desktop/activate`: how a second start of the desktop app reaches the first one.

use mirk_server::{spawn_server, AppState, DaemonMode};
use mirk_store::MirkStore;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

async fn activate(url: &str, token: Option<&str>, action: &str) -> u16 {
    let mut req = reqwest::Client::new()
        .post(url)
        .json(&serde_json::json!({ "action": action }));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    req.send().await.unwrap().status().as_u16()
}

async fn serve(state: AppState) -> (String, String) {
    let token = state.auth_token().to_string();
    let (addr, _) = spawn_server("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    (format!("http://{addr}/api/v1/desktop/activate"), token)
}

#[tokio::test]
async fn the_window_is_told_once_it_exists() {
    let window_exists = Arc::new(AtomicBool::new(false));
    let told = Arc::new(Mutex::new(Vec::<String>::new()));
    let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap())
        .with_desktop_hook({
            let (window_exists, told) = (window_exists.clone(), told.clone());
            Arc::new(move |action| {
                let ready = window_exists.load(Ordering::SeqCst);
                if ready {
                    told.lock().unwrap().push(action.to_string());
                }
                ready
            })
        });
    let (url, token) = serve(state).await;

    assert_eq!(activate(&url, None, "open").await, 401);
    assert_eq!(activate(&url, Some(&token), "open").await, 409);
    window_exists.store(true, Ordering::SeqCst);
    assert_eq!(activate(&url, Some(&token), "format_disk").await, 400);
    for action in ["open", "new_chat", "quit"] {
        assert_eq!(activate(&url, Some(&token), action).await, 204);
    }
    assert_eq!(*told.lock().unwrap(), ["open", "new_chat", "quit"]);
}

#[tokio::test]
async fn a_daemon_without_a_window_says_so() {
    let state = AppState::new(DaemonMode::Local, MirkStore::open_in_memory().unwrap());
    let (url, token) = serve(state).await;
    assert_eq!(activate(&url, Some(&token), "open").await, 409);
}
