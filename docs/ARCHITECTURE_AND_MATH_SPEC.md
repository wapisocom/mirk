# Mirk — Formal Mathematical & Systems Architecture Specification

> **Version:** 1.0.0 (design specification)  
> **Target Arbiter Threshold:** $\ge 95.0 / 100.0$ (design target)  
> **Released binaries (v0.3.x):** Windows x64, macOS arm64, Linux x64. Other platforms and mobile/web remote clients are future work.

> **STATUS NOTICE: this is a design specification, not a description of shipped behavior.**
> It states targets and formulas. The implementation (v0.3.x) diverges in several places:
>
> - **Not implemented / not wired up:** PostgreSQL (SQLite only), Devsly MCP OAuth and the "16 tools" index, mobile/web/voice approval relay, EWMA latency in the running router, federated telemetry, the Phase 4 verification orchestrator, direct provider SDK dispatch, KV-prefix pinning, <450-token capsule bound.
> - **Weaker than specified:** "signed human confirmation" (approval is a client-asserted event, no signature); the arbiter rubric (`state_invariants_intact`, `step_budget_satisfied`, `router_feasible_and_optimal`, `safety_and_path_hygiene_ok` and `linter_warnings` are fixed placeholder inputs in the server and in `mirk audit`); AST skeletonization (line-based heuristic); knapsack (greedy); hub mode (no authentication).
> - **Different constants:** routing-mode weights and skill weights/threshold in code differ from the tables below (e.g. `CriticalCode` is 0.72/0.20/0.04/0.04 in code; skill α/β/γ = 0.68/0.25/0.07 and θ = 0.22, k = 3).
> - **Known behavioral gaps:** FIFO ordering after a `FAILED` terminal, token estimation under-counting CJK text, substring-based approval and category matching.
>
> Percentages such as "82%-94%" or "75%-90%" token savings and "100% budget compliance" are design goals, not measurements.

---

## 1. Hybrid Dual-Mode Topology (Workstation + Cloud Relay)

To serve both solo local developers (requiring sub-millisecond CLI/Desktop response and offline capability) and multi-device workflows (requiring Mobile/Web/Voice remote control across NAT/firewalls without port forwarding), `mirkd` operates as a **Unified Hybrid Daemon** from a single Rust binary:

```mermaid
flowchart LR
    subgraph Workstation["Developer Machine (Windows / macOS / Linux)"]
        CLI["mirk CLI"]
        Studio["Mirk Studio (web UI; native window on Windows)"]
        LocalDaemon["mirkd (--mode local)"]
        Bridge["mirk-bridge Executor"]
        LocalTools["Local Engines (claude, gemini, codex, ollama, git)"]
        SQLite[("SQLite WAL")]
    end

    subgraph Cloud["PLANNED: Cloud Hub & Devsly Ecosystem"]
        Hub["mirkd (--mode hub)"]
        PG[("PostgreSQL (planned)")]
        DevslyMCP["devsly.io/mcp (planned; not connected)"]
        Mobile["Mobile / Web / Voice Gate (planned)"]
    end

    CLI <-->|"WS Loopback <1ms"| LocalDaemon
    Studio <-->|"WS / Native IPC"| LocalDaemon
    LocalDaemon <--> SQLite
    LocalDaemon <--> Bridge
    Bridge <--> LocalTools
    LocalDaemon <-->|"Outbound WS tunnel (experimental, unauthenticated)"| Hub
    Hub <--> PG
    Mobile <-->|"WSS + Push Approval"| Hub
    LocalDaemon <-->|"Streamable HTTP JSON-RPC 2.0"| DevslyMCP
```

1. **Local Workstation Mode (`mirkd --mode local`):** Runs on `127.0.0.1:7420` backed by ACID SQLite WAL (`~/.mirk/mirk.db` unless overridden). Both the `mirk` CLI and the Mirk Desktop Studio connect to the exact same `session_id` state machine in real time.
2. **Cloud Hub Mode (`mirkd --mode hub`) — experimental, NOT safe to expose:** Runs the same daemon backed by SQLite WAL (PostgreSQL is planned, not implemented). Remote workstations can attach via `mirk agent` outbound WebSocket tunnels. The hub and tunnel currently have **no authentication or TLS requirement**; do not run them on an untrusted network. The Mobile/Web/Voice approval flow described in the design is not built.

**Connected computers.** The local daemon can also use the coding tools of another Linux or macOS computer. It starts the user's own `ssh` program (`BatchMode`, no forwarding; only the sign-in of the Connect dialog may ask, through `SSH_ASKPASS`) and speaks the same protocol with `claude`, `codex` or `agy` there as it does with a local process. A chat belongs to one computer for good: its folder, tools, models, changes and transcripts are those of that computer. Routing uses the models found there, while the state machine, the queue, the approvals and the Judge stay in the local daemon. Transcripts are read there and mirrored in `~/.mirk/computers`, from which the normal session sync imports them.

---

## 2. Deterministic Session State Machine ($S_{t+1} = \delta(S_t, E_t)$)

Every session $S_i$ exists as a single authoritative finite-state machine. All attached clients (CLI, Desktop Studio, Mobile, Web, Agent Bridge) observe identical state transitions ordered by a monotonic `transition_seq`.

### 2.1 State Space $\mathcal{S}$

$$\mathcal{S} = \{\texttt{IDLE}, \texttt{PLANNING}, \texttt{WAITING\_SKILL\_CONFIRM}, \texttt{EXECUTING}, \texttt{VERIFYING}, \texttt{WAITING\_APPROVAL}, \texttt{COMPLETED}, \texttt{NEEDS\_CHANGES}, \texttt{FAILED}, \texttt{ROLLED\_BACK}\}$$

### 2.2 Formal Transition Function & Hard Safety Invariants

Let $\delta: \mathcal{S} \times \mathcal{E} \to \mathcal{S} \cup \{\bot\}$ be the partial deterministic transition function:

| Current State $S_t$ | Event $E_t$ | Guard Condition | Next State $S_{t+1}$ |
| :--- | :--- | :--- | :--- |
| `IDLE` | `SubmitTask` | Queue empty or popped head | `PLANNING` |
| `PLANNING` | `PlanReady` | `skills_need_confirm == true` | `WAITING_SKILL_CONFIRM` |
| `PLANNING` | `PlanReady` | `skills_need_confirm == false` | `EXECUTING` |
| `WAITING_SKILL_CONFIRM` | `ConfirmSkills` | User approved skill subset | `EXECUTING` |
| `WAITING_SKILL_CONFIRM` | `RejectSkills` | Proceed without external write skills | `EXECUTING` |
| `EXECUTING` | `ExecutionFinished` | Valid execution output | `VERIFYING` |
| `EXECUTING` | *Any completion event* | **HARD INVARIANT** | **FORBIDDEN ($\bot$)** |
| `VERIFYING` | `VerificationPassed` | $\text{ArbiterScore} \ge 95.0 \land \neg\text{needs\_approval}$ | `COMPLETED` |
| `VERIFYING` | `VerificationPassed` | $\text{ArbiterScore} \ge 95.0 \land \text{needs\_approval}$ | `WAITING_APPROVAL` |
| `VERIFYING` | `VerificationPassed` | $\text{ArbiterScore} < 95.0$ | Auto-coerced to `VerificationFailed` |
| `VERIFYING` | `ChangesNeeded` | The answer is saved, but a test Mirk saw failed or the Judge asks for changes | `NEEDS_CHANGES` |
| `VERIFYING` | `VerificationFailed` | $\neg\text{CircuitBroken}$ (retry / failover) | `EXECUTING` |
| `VERIFYING` | `VerificationFailed` | $\text{CircuitBroken} \land \text{approval\_escalation}$ | `WAITING_APPROVAL` |
| `VERIFYING` | `VerificationFailed` | $\text{CircuitBroken} \land \text{terminal}$ | `FAILED` |
| `WAITING_APPROVAL` | `ApproveAction` | Human confirmation (design: signed; v0.3.x: client-asserted, unsigned) | `COMPLETED` |
| `WAITING_APPROVAL` | `RejectAction` | Human rejected diff / action | `ROLLED_BACK` |
| `FAILED` / `WAITING_APPROVAL` | `TriggerRollback` | Git worktree / checkpoint restored | `ROLLED_BACK` |
| `COMPLETED` / `NEEDS_CHANGES` / `FAILED` / `ROLLED_BACK` | `ResetToIdle` | Auto-drains `PENDING_QUEUE` if non-empty | `IDLE` (or `PLANNING` on dequeue) |

### 2.3 Mutual Exclusion & Strict FIFO Queue (`PENDING_QUEUE`)

Define the active lock set:
$$\mathcal{S}_{\text{locked}} = \{\texttt{PLANNING}, \texttt{WAITING\_SKILL\_CONFIRM}, \texttt{EXECUTING}, \texttt{VERIFYING}, \texttt{WAITING\_APPROVAL}\}$$
with strict execution critical section $\mathcal{S}_{\text{crit}} = \{\texttt{EXECUTING}, \texttt{VERIFYING}\}$.

Whenever $S_t \in \mathcal{S}_{\text{locked}}$ (and strictly enforced during $\mathcal{S}_{\text{crit}}$), any newly arriving `SubmitTask` command $c$ on `session_id` is **never executed concurrently**. Inside a single serializable transaction:
1. $c$ receives monotonic sequence number $q_{\text{next}} = \max(q) + 1$.
2. $c$ is persisted to `pending_queue(session_id, seq_no, client_origin, payload)`.
3. A `QueueUpdated` event is broadcast to all subscribers.
4. When the active run reaches `COMPLETED`, `NEEDS_CHANGES` or `ROLLED_BACK` and settles, the head item $\arg\min_{\text{seq\_no}} \texttt{PENDING\_QUEUE}(\text{session\_id})$ is atomically popped and transitions the session into `PLANNING`.

---

## 3. Bayesian Smart Router Mathematics ($U(m, T)$)

Let $M = \{\texttt{ClaudeCode}, \texttt{Gemini}, \texttt{Codex}, \texttt{LocalLLM}\}$ be the set of candidate execution engines.

### 3.1 Feasibility Gate & Utility Equation

For a task step $T$ with classified category $c_T$, complexity $\kappa_T \in [0, 1]$, and local capability requirement $R_{\text{local}}(T) \in \{0, 1\}$:

$$U(m, T) = \begin{cases} -\infty & \text{if } R_{\text{local}}(T) = 1 \land \text{Cap}_{\text{local}}(m) = 0 \\ w_1 \cdot Q(m, c_T) + w_2 \cdot F_{\text{ctx}}(m, T) - w_3 \cdot \hat{C}(m, T) - w_4 \cdot \hat{L}(m) & \text{otherwise} \end{cases}$$

where $\sum_{i=1}^4 w_i = 1, \; w_i \ge 0$, and $m^* = \arg\max_{m \in M} U(m, T)$.

### 3.2 Component Formulations

1. **Bayesian Beta-Binomial Quality Posterior $Q(m, c_T) \in [0, 1]$:**
   Each $(m, c_T)$ pair maintains Beta parameters $(\alpha_{m, c_T}, \beta_{m, c_T})$, updated online after every answer whose quality is known, with exponential forgetting factor $\lambda = 0.96$:
   $$Q(m, c_T) = \frac{\alpha_{m, c_T}}{\alpha_{m, c_T} + \beta_{m, c_T}}$$
   - For an answer of quality $g \in [0, 1]$ that counts with weight $w \in (0, 1]$:
     $$\alpha_{m, c_T} \leftarrow \lambda \alpha_{m, c_T} + w g, \qquad \beta_{m, c_T} \leftarrow \lambda \beta_{m, c_T} + w (1 - g)$$
   - Tests give $g = 0.95$ when they passed and $g = 0$ when they failed, with $w = 1$. A failure counts only when it came after the last change and when the same tests had passed at the end of an earlier answer of the chat: otherwise it may be an old one, and the tests say nothing. When Mirk sent the failure back to the model, it does not count either if the model answered without correcting a file. Where nothing is sent back (*Judge: Off* or *Always*, *Token saver: Off*, security work), or when the correction ended with an error, the first two conditions decide alone. A review alone gives $g = s / 100$ for its score $s$, or $g = 0$ when it did not pass, with $w = 1/2$; together with tests it is a third of the mean. The person's word that something still does not work gives $g = 0$ with $w = 1$.
   - The pair is used only when $\alpha_{m, c_T} + \beta_{m, c_T} \ge 4.6$, that is from five answers with $w = 1$ on.

2. **Context & Cache Warmth Affinity $F_{\text{ctx}}(m, T) \in [0, 1]$:**
   - $1.0$ if $R_{\text{local}}(T) = 1$ and $m$ runs through an attached local `mirk-bridge` with warm workspace access (e.g., `ClaudeCode`), OR if $m$ holds an active KV-prefix cache for `session_id`.
   - $0.5$ if $m$ is a bridge-capable engine with cold cache.
   - $0.0$ if $m$ is a cold stateless remote call without local bridge affinity.

3. **Cache-Aware Saturating Token Cost $\hat{C}(m, T) \in [0, 1]$:**
   $$\text{Cost}(m, T) = \tau_{\text{cached}} \cdot p_m^{\text{cache}} + \tau_{\text{fresh}} \cdot p_m^{\text{in}} + \hat{\tau}_{\text{out}} \cdot p_m^{\text{out}}$$
   $$\hat{C}(m, T) = \min\!\left(1.0,\; \frac{\text{Cost}(m, T)}{\max(\epsilon, B_{\text{rem}})}\right), \quad \epsilon = 10^{-6}$$

4. **Michaelis-Menten EWMA Normalized Latency (design; code uses a constant latency estimate) $\hat{L}(m) \in [0, 1)$:**
   Given EWMA response latency $L_{\text{ewma}}(m)$ in milliseconds and reference half-saturation constant $L_{\text{ref}} = 2500\text{ ms}$:
   $$\hat{L}(m) = \frac{L_{\text{ewma}}(m)}{L_{\text{ewma}}(m) + L_{\text{ref}}}$$

### 3.3 Routing Mode Weight Vectors (design values; code constants differ, e.g. `CriticalCode` = 0.72/0.20/0.04/0.04)

| Routing Mode | $w_1$ (Quality) | $w_2$ (Context) | $w_3$ (Cost) | $w_4$ (Latency) | Primary Use Case |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `CriticalCode` | `0.62` | `0.23` | `0.08` | `0.07` | Production migrations, security, core state logic |
| `Balanced` | `0.40` | `0.25` | `0.20` | `0.15` | Daily feature engineering & multi-file edits |
| `EconomyUltraToken` | `0.25` | `0.20` | `0.42` | `0.13` | High-volume tasks under strict token conservation |
| `HyperSpeed` | `0.25` | `0.20` | `0.15` | `0.40` | Quick CLI fixes, boilerplate, log triage |

### 3.4 BenchLM 8-Axis Capability Tensor & Uncertainty-Penalized LCB (`benchlm.ai`)

Mirk ingests live 8-axis capability profiles, 90% confidence intervals (`interval90`), context windows, throughput (`tok/s`), and API prices from `https://benchlm.ai/api/data/leaderboard` and `/api/data/pricing` (cached locally for 24 hours):

$$\vec{b}(m) = \big[b_{\text{AG}}, \; b_{\text{CO}}, \; b_{\text{RE}}, \; b_{\text{MM}}, \; b_{\text{KN}}, \; b_{\text{ML}}, \; b_{\text{IF}}, \; b_{\text{MA}}\big]^\top \in [0, 100]^8$$

1. **Task Projection ($\vec{\phi}(T) \in \Delta^7$):** Each task $T$ maps deterministically onto the 8 axes (dynamically boosting `Multilingual` on non-ASCII/Turkish prompts, `Math` on algorithmic tasks, and `Agentic` on multi-step local tasks).
2. **Evidence-Aware Lower Confidence Bound (LCB):** Given BenchLM's 90% interval $[L_{90}(m), U_{90}(m)]$, define $\sigma_{90}(m) = \frac{U_{90}(m) - L_{90}(m)}{3.29}$ and risk-aversion weight $\eta_{\text{unc}}$ (`Supported` vs. `Estimated`):
   $$S_{\text{bench}}(m, T) = \frac{1}{100} \left( \frac{\sum_{d \in \mathcal{D}_m} \phi_d(T) b_{m,d}}{\sum_{d \in \mathcal{D}_m} \phi_d(T)} - \eta_{\text{unc}} \cdot \sigma_{90}(m) \right)$$
3. **Empirical Bayes Fusion:** $S_{\text{bench}}(m, T)$ initializes the Beta prior with pseudo-count $N_0 = 12$ (`Supported`) or $N_0 = 5$ (`Estimated`), blending smoothly with live repository verification outcomes $(s_m, f_m)$:
   $$Q(m, T) = \frac{N_0 \cdot S_{\text{bench}}(m, T) + s_m}{N_0 + s_m + f_m}$$
4. **90%-Retention Pareto Value Champion:** Among all feasible models ($0.85 \cdot \text{CtxWindow}(m) \ge \tau_{\text{step}}$), Mirk identifies the minimum-cost model satisfying $S_{\text{bench}}(m, T) \ge 0.90 \cdot \max_{m'} S_{\text{bench}}(m', T)$, intended to reduce token spend on non-frontier steps (savings are a design goal and have not been measured).

---

## 4. Devsly MCP Vector & Telemetry Skill Engine ($\text{Score}(s, T)$)

Loading all $N$ tool definitions into every prompt wastes thousands of tokens per step and degrades tool-calling precision. Mirk scores every skill $s \in K$ locally and loads **at most top-$k$ ($k \in [3, 5]$)** schemas satisfying $\text{Score}(s, T) \ge \theta$:

$$\text{Score}(s, T) = \alpha \cdot \cos(\vec{v}_T, \vec{v}_s) + \beta \cdot R_{\text{hist}}(s, c_T) - \gamma \cdot \frac{\tau_s}{\tau_{\max}}$$

- Design weights: $\alpha = 0.58, \; \beta = 0.30, \; \gamma = 0.12$, threshold $\theta = 0.38$ (the code currently uses $\alpha = 0.68, \beta = 0.25, \gamma = 0.07$, $\theta = 0.22$, $k = 3$; the weights are not empirically calibrated). The Devsly skill catalog is not connected in v0.3.x.
- $\cos(\vec{v}_T, \vec{v}_s) = \frac{\vec{v}_T \cdot \vec{v}_s}{\|\vec{v}_T\|_2 \|\vec{v}_s\|_2} \in [-1, 1]$ clamped to $[0, 1]$ for non-negative relevance alignment, computed via pluggable local embeddings (BGE-M3 ONNX runtime when installed, with deterministic $L_2$-normalized character/word n-gram semantic projection built-in for zero-dependency offline execution).
- $R_{\text{hist}}(s, c_T) = \frac{a_{s,c} + 1}{n_{s,c} + 2} \in (0, 1)$: Laplace-smoothed historical approval and execution success rate from `skill_telemetry`.
- $\frac{\tau_s}{\tau_{\max}} \in (0, 1]$: Schema token overhead penalty relative to the heaviest schema in pool $K$.
- **Safety Annotations Gate:** Skills marked `destructiveHint = true` or `readOnlyHint = false` (e.g., `skill_publish`, `webhook_delete`, `devsly_kit` shell install) automatically set `skills_need_confirm = true`, routing the session through `WAITING_SKILL_CONFIRM`.

---

## 5. Ultra Token-Saving Engine & Hard Context Budget ($B_{\text{step}}$)

### 5.1 Hard Step Budget Constraint

Every execution step strictly satisfies:
$$\tau_{\text{system}} + \tau_{\text{skills}} + \tau_{\text{context}} + \tau_{\text{output}} \le B_{\text{step}}$$

Define available context budget:
$$B_{\text{ctx}} = \max\!\big(0,\; B_{\text{step}} - (\tau_{\text{system}} + \tau_{\text{skills}} + \tau_{\text{output}})\big)$$

### 5.2 Five-Stage Deterministic Token Minimization Pipeline

1. **Zero-Token Local Task Decomposition:** Splits compound tasks locally into atomic sub-steps (e.g., `Index/Inspect` $\to$ `Edit` $\to$ `Verify`) so simple steps run on `LocalLLM` / `HyperSpeed` and frontier models receive only surgical context.
2. **Top-$k$ Lazy MCP Schema Pruning:** Intended to cut MCP schema overhead by omitting unselected tool definitions (not measured).
3. **Canonical KV-Prefix Pinning:** Isolates static system instructions and repo symbol maps at the byte-identical prefix of the prompt, intended to improve provider prompt-cache hits (not implemented beyond a short hash).
4. **Multi-Tier Representation Knapsack Solver:** Each candidate file $f_j$ with relevance $r_j \in (0, 1]$ has four deterministic representations:
   - **Tier L0 (`FullSlice`):** Target symbol span $\pm 25$ lines ($\tau_{j,0}$ tokens, fidelity $1.00$).
   - **Tier L1 (`GitDiffHunk`):** Active unified diff hunks + headers only ($\tau_{j,1} \approx 0.22 \tau_{j,0}$, fidelity $0.88$).
   - **Tier L2 (`AstSkeleton`):** Structural signature stripper (design: retains `pub struct`, `fn`, `trait`, `interface`, `class`, type signatures and collapses implementation blocks; the current implementation is a line-based heuristic that can produce incorrect output, $\tau_{j,2} \approx 0.14 \tau_{j,0}$, fidelity $0.76$ — figures are design estimates).
   - **Tier L3 (`IndexSummary`):** Single-line path + exported symbol list ($\tau_{j,3} \approx 0.03 \tau_{j,0}$, fidelity $0.45$).
   The engine greedily upgrades highest-relevance files from `L3` $\to$ `L2` $\to$ `L1` $\to$ `L0` subject to $\sum_j \tau_{j, \ell(j)} \le B_{\text{ctx}}$, which is the design goal. The current implementation is a greedy packer with a rough character-based token estimate (under-counts CJK text), so budget compliance is not guaranteed.
5. **Cross-Engine State Capsule:** Replaces raw multi-turn chat transcripts during model switches with a structured state capsule (design target: $< 450$ tokens; no hard bound in code) (`goal`, `locked_decisions`, `touched_files`, `last_error_digest`).

---

## 6. Circuit Breaker & 100-Point Deterministic Arbiter (`Hakem`)

### 6.1 Deterministic Circuit Breaker

For any step $T$, track consecutive verification failures $r$ and normalized error fingerprint map $H: \text{SHA256}(\text{err\_code} \| \text{span}) \mapsto \mathbb{N}$.
The circuit trips immediately when:
$$r \ge R_{\max} \quad (\text{default } R_{\max} = 2) \qquad \lor \qquad \exists h,\; H(h) \ge 2$$

**Trip Resolution Policy:**
1. If `failover_used == false` and an untried healthy engine $m' \in M \setminus \{m_{\text{current}}\}$ satisfies $U(m', T) > -\infty$, Mirk switches to $m'$ with a compressed State Capsule (`failover_used = true`) and resets step attempt once.
2. Otherwise, execution halts deterministically and transitions to `WAITING_APPROVAL` (emitting high-priority alert to Desktop, CLI, and Mobile).

### 6.2 100-Point Deterministic Arbiter Rubric (`min_score = 95.0`)

Design: every architecture plan, routing decision, context package, and verification artifact is evaluated by `MirkArbiter`. **Current implementation:** the server and `mirk audit` feed placeholder values for dimensions 1, 2, 4 and 5 (and linter warnings), so the score effectively reflects only the verification exit code.

| Dimension | Max Points | Deterministic Deductions |
| :--- | :---: | :--- |
| **1. State & Lock Invariants** | `25.0` | `-25` if `EXECUTING -> COMPLETED` attempted or lock bypassed |
| **2. Token Budget & Compression** | `25.0` | `-25` if $\sum \tau > B_{\text{step}}$; `-5` if unpruned schemas $> k_{\max}$ |
| **3. Verification Proof (Test/Lint/Exit)** | `25.0` | `-25` on non-zero test/build exit; `-10` on linter warnings |
| **4. Router & Skill Optimality** | `15.0` | `-15` on infeasible local capability match; `-4` on sub-optimal utility |
| **5. Cross-Platform & Safety Hygiene** | `10.0` | `-10` on unnormalized shell path traversal or unconfirmed destructive op |
| **Total** | **`100.0`** | **`PASS` iff $\text{Score} \ge 95.0$** |

---

## 7. Design Targets per Subsystem (NOT a measured audit)

The previous revision of this section contained a "Self-Scored Arbiter Audit" with a composite
score of 97.6/100. That score was self-assigned, was not produced by running the arbiter against the
implementation and has been withdrawn. An independent review (not in this repository) scored the
implementation at 44/100 under its own rubric and found that the code does not meet the >= 95 target.

| Subsystem | Status in v0.3.x |
| :--- | :--- |
| Session State Machine & FIFO Lock | Implemented. `EXECUTING -> COMPLETED` is forbidden in the FSM and in a DB `CHECK`. Known gaps: FIFO ordering after `FAILED`, client-supplied events can bypass the verification/approval gates. |
| Smart Router $U(m, T)$ | Implemented as a heuristic using BenchLM data. It learns from tests, reviews and what the person reports (section 3.2). EWMA latency and skill telemetry are not wired in. |
| Devsly MCP Skill Scorer | Scoring code exists; the Devsly catalog/OAuth client is a stub and not used by the running app. |
| Ultra Token Engine | Partial: heuristic token estimation, line-based skeletonizer, greedy packing. |
| Cross-Platform Bridge | Implemented for path normalization and importers. The tunnel is experimental and unauthenticated. |
| Arbiter | Rubric implemented; production inputs are partly placeholders. |

No composite score is claimed. Add one only when it is produced by an automated, reproducible run.
