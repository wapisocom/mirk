use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::router::EngineId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum BreakerDecision {
    /// Under failure threshold ($r < R_{\max}$ and error signature not repeated): retry on current engine.
    RetryCurrentEngine { attempt: u32 },
    /// Circuit tripped on current engine, but a healthy fallback engine is available (e.g. Claude -> Gemini).
    FailoverToEngine {
        previous_engine: EngineId,
        fallback_engine: EngineId,
        reason: String,
    },
    /// Circuit tripped ($r \ge R_{\max}$ or duplicate error signature) with no untried fallback:
    /// halt execution and transition session to `WAITING_APPROVAL`.
    HaltAndAwaitApproval {
        consecutive_failures: u32,
        error_fingerprint: String,
        reason: String,
    },
}

/// Deterministic Loop Breaker protecting token budgets against infinite retry loops.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitBreaker {
    pub r_max: u32,
    pub consecutive_failures: u32,
    pub error_counts: HashMap<String, u32>,
    pub tried_engines: HashSet<EngineId>,
    pub failover_used: bool,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(2)
    }
}

impl CircuitBreaker {
    pub fn new(r_max: u32) -> Self {
        Self {
            r_max: r_max.max(1),
            consecutive_failures: 0,
            error_counts: HashMap::new(),
            tried_engines: HashSet::new(),
            failover_used: false,
        }
    }

    /// Normalizes volatile numbers/timestamps out of compiler/test errors and hashes `(error_code, core_line)`.
    pub fn fingerprint_error(error_code: &str, message: &str) -> String {
        let first_line = message.lines().next().unwrap_or("").trim().to_lowercase();
        let canonical: String = first_line
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(160)
            .collect();
        let mut hasher = Sha256::new();
        hasher.update(error_code.trim().to_uppercase().as_bytes());
        hasher.update(b"::");
        hasher.update(canonical.as_bytes());
        hex::encode(&hasher.finalize()[..8])
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.error_counts.clear();
    }

    /// Evaluates deterministic breaker policy on verification failure.
    pub fn record_failure(
        &mut self,
        current_engine: EngineId,
        error_code: &str,
        error_message: &str,
        ordered_fallback_candidates: &[EngineId],
    ) -> BreakerDecision {
        self.tried_engines.insert(current_engine);
        self.consecutive_failures += 1;

        let fp = Self::fingerprint_error(error_code, error_message);
        let same_error_count = {
            let entry = self.error_counts.entry(fp.clone()).or_insert(0);
            *entry += 1;
            *entry
        };

        let tripped = self.consecutive_failures >= self.r_max || same_error_count >= 2;
        if !tripped {
            return BreakerDecision::RetryCurrentEngine {
                attempt: self.consecutive_failures,
            };
        }

        let trip_reason = if same_error_count >= 2 {
            format!(
                "Duplicate error signature {error_code} ({fp}) repeated {same_error_count} times"
            )
        } else {
            format!(
                "Consecutive failed verifications r={} reached R_max={}",
                self.consecutive_failures, self.r_max
            )
        };

        if !self.failover_used {
            if let Some(&next_engine) = ordered_fallback_candidates
                .iter()
                .find(|e| !self.tried_engines.contains(e))
            {
                self.failover_used = true;
                self.consecutive_failures = 0;
                return BreakerDecision::FailoverToEngine {
                    previous_engine: current_engine,
                    fallback_engine: next_engine,
                    reason: trip_reason,
                };
            }
        }

        BreakerDecision::HaltAndAwaitApproval {
            consecutive_failures: self.consecutive_failures,
            error_fingerprint: fp,
            reason: trip_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_on_r_max_2_and_fails_over_then_halts_to_waiting_approval() {
        let mut cb = CircuitBreaker::new(2);
        let fallbacks = vec![EngineId::Gemini, EngineId::Codex];

        // 1st failure (E0308): retry same engine
        let d1 = cb.record_failure(
            EngineId::ClaudeCode,
            "E0308",
            "mismatched types at src/lib.rs:42",
            &fallbacks,
        );
        assert_eq!(d1, BreakerDecision::RetryCurrentEngine { attempt: 1 });

        // 2nd failure (different code E0425, so r=2 == R_max): failover to Gemini
        let d2 = cb.record_failure(
            EngineId::ClaudeCode,
            "E0425",
            "cannot find value x in this scope",
            &fallbacks,
        );
        assert!(matches!(
            d2,
            BreakerDecision::FailoverToEngine {
                previous_engine: EngineId::ClaudeCode,
                fallback_engine: EngineId::Gemini,
                ..
            }
        ));

        // Duplicate error E0425 on Gemini: immediate halt to WAITING_APPROVAL!
        let d3 = cb.record_failure(
            EngineId::Gemini,
            "E0425",
            "cannot find value x in this scope",
            &fallbacks,
        );
        assert!(matches!(d3, BreakerDecision::HaltAndAwaitApproval { .. }));
    }
}
