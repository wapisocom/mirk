# Mirk

**Cross-Platform Deterministic AI Session Engine, Connected-Company Auto `(Model*, Effort*)` Router & 3-Pane Apple-Grade AI IDE**

Mirk unifies local developer CLI workflows (`claude`, `gemini`, `codex`, `ollama`), cloud AI SDKs, live `benchlm.ai` capability & pricing intelligence, background Devsly MCP (`devsly.io/mcp`) skill discovery, a distraction-free 3-pane Chat + Project Folder + Task/Workflow IDE, and Mobile/Voice approval gates onto a single authoritative **Session State Machine** written in safe Rust (`#[forbid(unsafe_code)]`).

---

## Architecture & Workspace Layout

```text
mirk/
├── apps/
│   └── studio/             # 3-Pane Space-Graphite / Sequoia Alabaster AI IDE (Web + Tauri v2)
│       ├── public/         # Pure Geometric Vector Brand + Zero-Dependency ES Module IDE
│       └── src-tauri/      # Native Windows (.exe/.msi), macOS (.app/.dmg), Linux (.AppImage/.deb)
├── crates/
│   ├── mirk-core/          # S_{t+1}=delta(S_t,E_t), Connected-Pool Router U(m,e,T), Skill Score(s,T),
│   │                       # 5-Stage Ultra Token Engine, Workflow DAG Compiler & 95+ Arbiter
│   ├── mirk-adapters/      # Anthropic/Gemini/OpenAI/Ollama SDKs, Devsly MCP OAuth 2.1 + PKCE,
│   │                       # Live BenchLM Sync & Phase 4 Closed-Loop Verification Orchestrator
│   ├── mirk-store/         # ACID SQLite WAL + PostgreSQL schema migrations & FIFO queue store
│   ├── mirk-bridge/        # Cross-OS path normalizer, Claude/Antigravity/Codex JSONL importer,
│   │                       # StateCapsule Cross-Agent Handoff, live CLI streamer & WSS tunnel
│   ├── mirk-server/        # `mirkd` Hybrid Local/Hub Daemon (Embedded Studio UI + WS/REST Hub)
│   └── mirk-cli/           # Unified single-binary `mirk` CLI
└── docs/
    ├── ARCHITECTURE_AND_MATH_SPEC.md     # Formal mathematical specification & >=95/100 rubric
    ├── DESIGN_AND_ANIMATION_SPEC.md      # Brand identity, WCAG dual-theme & motion specification
    └── DEVSLY_PHP_INTEGRATION_SPEC.md    # Devsly (devsly.io) PHP 8.3+ API & MCP sync blueprint
```

---

## Quickstart

```bash
# Run workspace unit + WebSocket E2E + Phase 4 Orchestrator tests
cargo test --workspace

# Run 100-Point Arbiter self-audit (enforces >= 95.0/100)
cargo run -p mirk-cli -- audit

# Launch Mirk Daemon + Embedded Visual Studio (serves Studio + WS Hub on 127.0.0.1:7420)
cargo run -p mirk-cli -- daemon --mode local

# Attach local workstation bridge (Windows PowerShell/GitBash, macOS, Linux)
cargo run -p mirk-cli -- agent --hub ws://127.0.0.1:7420/ws/agent

# Inspect 8-axis BenchLM models, compile Workflow DAG, or preview Smart Routing
cargo run -p mirk-cli -- models
cargo run -p mirk-cli -- workflow
cargo run -p mirk-cli -- route "Check HTTP security headers and DNS records on devsly.io"
```

---

## Attribution & License

- Benchmark & pricing telemetry powered by [BenchLM.ai](https://benchlm.ai) (`CC BY-NC 4.0` for public exports).
- MCP tool ecosystem powered by [Devsly.io](https://devsly.io/mcp-tools).
- Source code licensed under GPL-3.0 — see [LICENSE](./LICENSE).