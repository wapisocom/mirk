//! What Mirk knows about the limits of Codex, from the question to the page. A process of its own,
//! because the program and its folder are found through variables.

#[path = "support/fake_agent.rs"]
mod fake_agent;

use fake_agent::FakeAgent;
use mirk_bridge::agents::{self, AgentKind};
use mirk_bridge::{ask_for_limits, fetch_provider_usage, LimitQuestion, ProviderUsage};
use mirk_bridge::{ProviderId, ProviderProbeReport};
use serde_json::json;

fn codex() -> ProviderProbeReport {
    ProviderProbeReport {
        provider_id: ProviderId::OpenAiCodex,
        company_name: String::new(),
        sdk_label: String::new(),
        installed: true,
        authenticated: true,
        enabled: true,
        ready: true,
        binary_path: None,
        version: None,
        auth_detail: String::new(),
        install_hint: String::new(),
        login_hint: String::new(),
        models: Vec::new(),
        desktop_app: None,
        discovery: None,
        has_api_key: false,
        api_key_prefix: None,
    }
}

fn used(usage: &[ProviderUsage]) -> Vec<f64> {
    let windows = usage.iter().flat_map(|one| &one.windows);
    windows.map(|window| window.used_percent).collect()
}

#[tokio::test]
async fn a_look_asks_codex_once_and_a_sign_in_forgets_the_answer() {
    let now = chrono::Utc::now().timestamp();
    let window = json!({"usedPercent": 30, "windowDurationMins": 10_080, "resetsAt": now + 90_000});
    let fake = FakeAgent::new(&[
        json!({"args": ["app-server"]}),
        json!({"expect": {"method": "initialize"}}),
        json!({"send": {"id": "$last/id", "result": {}}}),
        json!({"expect": {"method": "initialized"}}),
        json!({"expect": {"method": "account/rateLimits/read"}}),
        json!({"send": {"id": "$last/id", "result": {"rateLimits": {"primary": window}}}}),
    ]);
    let home = fake.dir().join("home");
    let chats = home.join("sessions/2026/12/31");
    std::fs::create_dir_all(&chats).unwrap();
    for name in ["HOME", "USERPROFILE", "CODEX_HOME"] {
        std::env::set_var(name, &home);
    }
    std::env::set_var("MIRK_CODEX_BIN", fake.program());

    let reports = [codex()];
    let known = || fetch_provider_usage(&reports);
    let ask = |why| ask_for_limits(&reports, why);
    let first = known().await;
    assert!(first[0].note.is_some() && first[0].windows.is_empty());
    assert!(ask(LimitQuestion::AfterTurn).await.is_empty());
    assert!(ask_for_limits(&[], LimitQuestion::Now).await.is_empty());
    assert!(fake.starts().is_empty(), "a message starts nothing for it");

    assert_eq!(used(&ask(LimitQuestion::Look).await), [30.0]);
    assert_eq!(used(&known().await), [30.0]);
    assert!(
        ask(LimitQuestion::Look).await.is_empty(),
        "it was just told"
    );
    assert_eq!(fake.starts().len(), 1);

    // Another program has written a newer number into the chats.
    let write = |after: i64, used: f64| {
        let time = chrono::DateTime::from_timestamp(now + after, 0).unwrap();
        let window =
            json!({"used_percent": used, "window_minutes": 10_080, "resets_at": now + 90_000});
        let payload = json!({"type": "token_count", "rate_limits": {"primary": window}});
        let line = json!({"timestamp": time.to_rfc3339(), "type": "event_msg", "payload": payload});
        std::fs::write(chats.join("rollout-a.jsonl"), format!("{line}\n")).unwrap();
    };
    write(-60, 10.0);
    assert_eq!(used(&known().await), [30.0], "an older one");
    write(60, 40.0);
    assert_eq!(used(&known().await), [40.0]);

    write(-60, 40.0);
    let far = std::path::Path::new("ssh://devbox/usr/bin/codex");
    agents::restart(AgentKind::Codex, far).await;
    assert_eq!(
        used(&known().await),
        [40.0],
        "a sign-in on another computer"
    );
    agents::restart(AgentKind::Codex, &fake.program()).await;
    assert!(known().await[0].windows.is_empty(), "of the account before");
    assert_eq!(used(&ask(LimitQuestion::Look).await), [30.0]);
    assert_eq!(fake.starts().len(), 2);
    assert_eq!(fake.off_script(), Vec::<String>::new());
}
