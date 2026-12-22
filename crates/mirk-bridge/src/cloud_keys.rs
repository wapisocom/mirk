//! API keys of the cloud chats, kept in `~/.mirk/credentials.json`.
//!
//! They are only used for cloud chats. The keys of the local tools are never reused for them:
//! cloud agents are billed per use, which the person has to choose.

use std::path::Path;

use anyhow::{bail, Result};

use crate::cloud::{CloudCtx, CloudEngine, CloudKeys};
use crate::morse_agent::{
    credentials_to_change, load_stored_credentials, validate_api_key_input,
    write_stored_credentials,
};

/// Page where the person creates the key.
pub fn key_page(engine: CloudEngine) -> Option<&'static str> {
    match engine {
        CloudEngine::Jules => Some(crate::jules::JULES_KEY_PAGE),
        CloudEngine::Antigravity => Some("https://aistudio.google.com/apikey"),
        CloudEngine::Claude => Some("https://platform.claude.com/settings/keys"),
        CloudEngine::Codex => None,
    }
}

pub fn load_cloud_keys(home: &Path) -> CloudKeys {
    let stored = load_stored_credentials(home);
    CloudKeys {
        jules: crate::jules::jules_api_key(home),
        gemini: stored.cloud_gemini_api_key,
        anthropic: stored.cloud_anthropic_api_key,
    }
}

/// Keys and the saved Claude agent, ready for [`crate::cloud::start`].
pub fn load_cloud_ctx(home: &Path) -> CloudCtx {
    let ctx = CloudCtx::new(load_cloud_keys(home));
    match load_stored_credentials(home).cloud_claude_agent {
        Some((agent, environment)) => ctx.with_claude_agent(agent, environment),
        None => ctx,
    }
}

pub fn save_cloud_key(home: &Path, engine: CloudEngine, api_key: &str) -> Result<()> {
    let key = validate_api_key_input(api_key)?;
    let mut creds = credentials_to_change(home)?;
    match engine {
        CloudEngine::Jules => creds.jules_api_key = Some(key),
        CloudEngine::Antigravity => creds.cloud_gemini_api_key = Some(key),
        CloudEngine::Claude => {
            // The agent belongs to the account of the earlier key.
            if creds.cloud_anthropic_api_key.as_deref() != Some(key.as_str()) {
                creds.cloud_claude_agent = None;
            }
            creds.cloud_anthropic_api_key = Some(key);
        }
        CloudEngine::Codex => bail!("Codex in the cloud needs no key."),
    }
    write_stored_credentials(home, &creds)
}

pub fn clear_cloud_key(home: &Path, engine: CloudEngine) -> Result<()> {
    let mut creds = credentials_to_change(home)?;
    match engine {
        CloudEngine::Jules => creds.jules_api_key = None,
        CloudEngine::Antigravity => creds.cloud_gemini_api_key = None,
        CloudEngine::Claude => {
            creds.cloud_anthropic_api_key = None;
            creds.cloud_claude_agent = None;
        }
        CloudEngine::Codex => return Ok(()),
    }
    write_stored_credentials(home, &creds)
}

/// Remembers the agent made by [`crate::cloud::ensure_claude_agent`]; `None` forgets it.
pub fn save_claude_agent(home: &Path, agent: Option<(String, String)>) -> Result<()> {
    let mut creds = credentials_to_change(home)?;
    creds.cloud_claude_agent = agent;
    write_stored_credentials(home, &creds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cloud_key_is_kept_apart_from_the_local_tools_keys() {
        let home = std::env::temp_dir().join(format!("mirk-cloud-keys-{}", uuid::Uuid::new_v4()));
        let key = "sk-ant-test-0000000000000000";
        save_cloud_key(&home, CloudEngine::Claude, key).unwrap();
        save_claude_agent(&home, Some(("agent".into(), "env".into()))).unwrap();
        let stored = load_stored_credentials(&home);
        assert_eq!(stored.cloud_anthropic_api_key.as_deref(), Some(key));
        assert!(stored.anthropic_api_key.is_none());
        assert_eq!(
            load_cloud_ctx(&home).claude_agent_id.as_deref(),
            Some("agent")
        );

        // The same key again keeps the agent, another account's key does not.
        save_cloud_key(&home, CloudEngine::Claude, key).unwrap();
        assert!(load_cloud_ctx(&home).claude_agent_id.is_some());
        save_cloud_key(&home, CloudEngine::Claude, "sk-ant-test-1111111111111111").unwrap();
        assert!(load_cloud_ctx(&home).claude_agent_id.is_none());

        clear_cloud_key(&home, CloudEngine::Claude).unwrap();
        assert!(load_cloud_keys(&home).anthropic.is_none());
        let _ = std::fs::remove_dir_all(home);
    }
}
