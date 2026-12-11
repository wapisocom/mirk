//! Checks the internal arbiter runs on a finished chat turn.
//!
//! They look at what the turn produced; they do not judge whether the reply is correct.

/// Markers `mirk_bridge::redact_sensitive_text` leaves in place of a secret.
const REDACTION_MARKERS: [&str; 2] = ["[REDACTED_SECRET]", "[REDACTED_PRIVATE_KEY]"];

/// Returns one finding per safety problem in the provider reply; empty when clean.
///
/// Provider replies are redacted before they reach the server, so a redaction marker means the
/// provider emitted something that looked like a credential.
pub fn output_hygiene_findings(reply: &str) -> Vec<String> {
    if REDACTION_MARKERS.iter().any(|m| reply.contains(m)) {
        vec!["The reply contained what looks like a credential or secret (redacted).".to_string()]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_bridge::redact_sensitive_text;

    #[test]
    fn clean_reply_has_no_findings() {
        assert!(output_hygiene_findings("Done. Updated src/main.rs.").is_empty());
    }

    #[test]
    fn flags_a_secret_the_provider_emitted() {
        // The bridge redacts provider output before the server sees it.
        let reply = redact_sensitive_text("Use this key: ghp_abcdefghijklmnopqrstuvwxyz0123456789");
        assert_ne!(
            reply,
            "Use this key: ghp_abcdefghijklmnopqrstuvwxyz0123456789"
        );
        assert_eq!(output_hygiene_findings(&reply).len(), 1);

        let pem =
            redact_sensitive_text("-----BEGIN PRIVATE KEY-----\nMIIBVQ\n-----END PRIVATE KEY-----");
        assert_eq!(output_hygiene_findings(&pem).len(), 1);
    }
}
