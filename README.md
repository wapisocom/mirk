# Mirk

**Cross-Platform Deterministic AI Session Engine, Bayesian Smart Router, Ultra Token Compressor & Devsly MCP Orchestrator**

Mirk unifies local developer CLI workflows (`claude`, `gemini`, `codex`, `ollama`), multi-provider cloud AI SDKs, Devsly MCP (`devsly.io/mcp`) tools, Desktop Studio, and Mobile remote approval gates onto a single authoritative **Session State Machine** written in safe Rust (`#[forbid(unsafe_code)]`).

---

## Architecture & Workspace Layout

```text
mirk/
├── crates/
│   ├── mirk-core/      # S_{t+1}=delta(S_t,E_t), Bayesian Router U(m,T), Skill Score(s,T),
│   │                   # 5-Stage Ultra Token Compressor, Circuit Breaker & 95+ Arbiter
│   ├── mirk-store/     # ACID SQLite WAL + PostgreSQL schema migrations & FIFO queue store
│   ├── mirk-bridge/    # Windows/macOS/Linux path normalizer, live CLI streamer & WSS tunnel
│   ├── mirk-server/    # `mirkd` Hybrid Local/Hub Daemon (Axum WebSocket + REST Hub)
│   └── mirk-cli/       # Unified single-binary `mirk` CLI
└── docs/
    ├── ARCHITECTURE_AND_MATH_SPEC.md     # Formal mathematical specification & >=95/100 rubric
    └── DEVSLY_PHP_INTEGRATION_SPEC.md    # Devsly (devsly.io) PHP 8.3+ API & MCP sync blueprint
```

---

## Core Guarantees

1. **Authoritative Session State Machine ($S_{t+1} = \delta(S_t, E_t)$):**
   - States: `IDLE`, `PLANNING`, `WAITING_SKILL_CONFIRM`, `EXECUTING`, `VERIFYING`, `WAITING_APPROVAL`, `COMPLETED`, `FAILED`, `ROLLED_BACK`.
   - **Hard Safety Invariant:** Direct transition `EXECUTING -> COMPLETED` is strictly forbidden in both Rust state logic and SQL `CHECK` constraints. Every run must pass `VERIFYING` with a deterministic **Arbiter score $\ge 95.0 / 100.0$**.
   - **FIFO Lock (`PENDING_QUEUE`):** Concurrent commands from CLI, Desktop, or Mobile while `EXECUTING` or `VERIFYING` is active are serialized in monotonic FIFO order.
2. **Bayesian Smart Router ($U(m, T)$):**
   - Evaluates $U(m, T) = w_1 Q(m, c_T) + w_2 F_{\text{ctx}}(m, T) - w_3 \hat{C}(m, T) - w_4 \hat{L}(m)$ with online Beta-Binomial posteriors and hard local-bridge feasibility filtering.
3. **5-Stage Ultra Token Engine ($B_{\text{step}}$):**
   - Enforces $\tau_{\text{system}} + \tau_{\text{skills}} + \tau_{\text{context}} + \tau_{\text{output}} \le B_{\text{step}}$ via Top-$k$ lazy Devsly MCP schema loading, Canonical KV-Prefix Pinning, Git diff slicing, and AST signature skeletonization.
4. **Cross-Platform Bridge (`mirk agent`):**
   - Normalizes paths seamlessly across **PowerShell**, **CMD**, **Git Bash (`/c/...`)**, **WSL (`/mnt/c/...`)**, and **macOS/Linux POSIX**, streaming live subprocess output over outbound WebSockets.

---

## Quickstart

```bash
# Build workspace & run unit + E2E WebSocket integration tests
cargo test --workspace

# Run 100-Point Arbiter self-audit (enforces >= 95.0/100)
cargo run -p mirk-cli -- audit

# Evaluate Bayesian Smart Router + Top-k Devsly MCP Skill Selection
cargo run -p mirk-cli -- route "Check HTTP security headers and DNS records on devsly.io"

# Compress repository context within a strict step token budget
cargo run -p mirk-cli -- compress crates/mirk-core --step-budget 1400

# Cross-platform Windows / Git Bash / WSL / POSIX path normalization
cargo run -p mirk-cli -- normalize-path 'C:\Users\Musa\Projects\mirk\src' --dialect git-bash

# Start local workstation daemon (`mirkd`) + attach local bridge agent
cargo run -p mirk-cli -- daemon --mode local
cargo run -p mirk-cli -- agent --hub ws://127.0.0.1:7420/ws/agent
```

---

## License

GPL-3.0 — see [LICENSE](./LICENSE).