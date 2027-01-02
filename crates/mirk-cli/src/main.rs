mod service;
mod session_client;
mod web;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use mirk_adapters::{build_dynamic_schemas_for_selection, BenchLmSyncClient, BENCHLM_ATTRIBUTION};
use mirk_bridge::{
    discover_installed_clis, is_path_hygienic, normalize_path_for_dialect, quote_shell_arg,
    run_persistent_tunnel, BridgeConfig, ShellDialect,
};
use mirk_core::{
    arbiter::MIN_ARBITER_SCORE, classify_task, pack_context_within_budget, ContextFileInput,
    EffortLevel, RoutingMode, SkillEngine, SmartRouter, WorkflowBlueprint,
};
use mirk_server::{
    default_agent_id_path, default_benchlm_cache_path, default_token_path, default_user_db_path,
    evaluate_measured, load_or_create_agent_id, load_or_create_token, read_client_token,
    self_check_inputs, shutdown_signal, spawn_server_with_shutdown, validate_bind, AppState,
    DaemonMode,
};
use mirk_store::MirkStore;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

fn parse_budget_usd(raw: &str) -> Result<f64, String> {
    let v: f64 = raw
        .parse()
        .map_err(|_| format!("`{raw}` is not a number"))?;
    if v.is_finite() && v > 0.0 {
        Ok(v)
    } else {
        Err("must be a finite number greater than 0".to_string())
    }
}

fn parse_step_budget(raw: &str) -> Result<usize, String> {
    let v: usize = raw
        .parse()
        .map_err(|_| format!("`{raw}` is not a whole number"))?;
    if (1..=10_000_000).contains(&v) {
        Ok(v)
    } else {
        Err("must be between 1 and 10000000".to_string())
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "mirk",
    version,
    about = "Mirk — Cross-Platform BenchLM Tensor Router, Deterministic Session Engine & Devsly MCP Orchestrator"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ModePreset {
    Critical,
    Balanced,
    Economy,
    Speed,
}

impl From<ModePreset> for RoutingMode {
    fn from(val: ModePreset) -> Self {
        match val {
            ModePreset::Critical => RoutingMode::CriticalCode,
            ModePreset::Balanced => RoutingMode::Balanced,
            ModePreset::Economy => RoutingMode::EconomyUltraToken,
            ModePreset::Speed => RoutingMode::HyperSpeed,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EffortPreset {
    Low,
    Medium,
    High,
    Max,
}

impl From<EffortPreset> for EffortLevel {
    fn from(val: EffortPreset) -> Self {
        match val {
            EffortPreset::Low => Self::Low,
            EffortPreset::Medium => Self::Medium,
            EffortPreset::High => Self::High,
            EffortPreset::Max => Self::Max,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DialectArg {
    Powershell,
    Cmd,
    GitBash,
    Wsl,
    Posix,
}

impl From<DialectArg> for ShellDialect {
    fn from(val: DialectArg) -> Self {
        match val {
            DialectArg::Powershell => ShellDialect::PowerShell,
            DialectArg::Cmd => ShellDialect::Cmd,
            DialectArg::GitBash => ShellDialect::GitBash,
            DialectArg::Wsl => ShellDialect::Wsl,
            DialectArg::Posix => ShellDialect::Posix,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ServerModeArg {
    Local,
    Hub,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch Mirk Desktop/Web Studio IDE locally, auto-import local agent histories, and open window
    Studio {
        #[arg(long, default_value = "127.0.0.1:7420", env = "MIRK_BIND")]
        bind: SocketAddr,
        #[arg(long, env = "MIRK_DB_PATH")]
        db: Option<PathBuf>,
        #[arg(long)]
        no_open: bool,
    },
    /// Start the Mirk daemon (`mirkd`) in local workstation or cloud hub mode
    Daemon {
        #[arg(long, value_enum, default_value = "local")]
        mode: ServerModeArg,
        #[arg(long, default_value = "127.0.0.1:7420", env = "MIRK_BIND")]
        bind: SocketAddr,
        /// Database file (default: ~/.mirk/mirk.db)
        #[arg(long, env = "MIRK_DB_PATH")]
        db: Option<PathBuf>,
        /// Access token (24-256 chars of [A-Za-z0-9._~-]); default: random, kept in ~/.mirk/token
        #[arg(long, env = "MIRK_HUB_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Keep Mirk running in the background and start it with the computer (Linux servers)
    Service {
        #[command(subcommand)]
        action: service::ServiceAction,
    },
    /// Open Mirk in any browser, at the address of this server and with a password (Linux servers)
    Web {
        #[command(subcommand)]
        action: web::WebAction,
    },
    /// Connect this machine (Windows/macOS/Linux) to a Mirk Hub via outbound WebSocket tunnel
    Agent {
        #[arg(
            long,
            default_value = "ws://127.0.0.1:7420/ws/agent",
            env = "MIRK_HUB_WS"
        )]
        hub: String,
        /// Stable agent id (default: random id generated once and kept in ~/.mirk/agent_id)
        #[arg(long)]
        id: Option<String>,
        /// Hub access token (default: $MIRK_TOKEN, else ~/.mirk/token for a hub on this machine)
        #[arg(long, env = "MIRK_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Inspect 8-axis BenchLM model capabilities, 90% intervals, context windows, and pricing
    Models,
    /// Synchronize live model rankings and pricing from `https://benchlm.ai` (24h cached)
    BenchSync {
        /// Snapshot file (default: ~/.mirk/benchlm_snapshot.json)
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// Evaluate BenchLM 8-Axis Smart Router U(m, T) + Devsly MCP Top-k Skill Score(s, T)
    Route {
        prompt: String,
        #[arg(long, value_enum, default_value = "balanced")]
        mode: ModePreset,
        #[arg(long, default_value_t = 2.0, value_parser = parse_budget_usd)]
        budget_usd: f64,
    },
    /// Compile and preview multi-node Workflow DAG with per-step BenchLM model routing
    Workflow,
    /// Show how to connect DevSly (skill suggestions and live lookups)
    DevslyAuth,
    /// Run the 5-stage Ultra Token Compressor on a file or directory under a strict B_step token budget
    Compress {
        target: PathBuf,
        #[arg(long, default_value_t = 1600, value_parser = parse_step_budget)]
        step_budget: usize,
    },
    /// Normalize any Windows/GitBash/WSL/POSIX path and quote safely for target shell
    NormalizePath {
        raw_path: String,
        #[arg(long, value_enum)]
        dialect: Option<DialectArg>,
    },
    /// Interact with a live `mirkd` session (status, send task, approve, watch WebSocket stream)
    Session {
        #[arg(long, default_value = "http://127.0.0.1:7420", env = "MIRK_SERVER_URL")]
        server: String,
        /// Access token (default: $MIRK_TOKEN, else ~/.mirk/token written by the daemon)
        #[arg(long, env = "MIRK_TOKEN", hide_env_values = true)]
        token: Option<String>,
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Self-check of Mirk's own invariants with the 100-point Arbiter rubric. This is NOT an
    /// audit of your project: only dimensions that can really be measured are scored.
    Audit,
}

#[derive(Debug, Subcommand)]
enum SessionAction {
    Status {
        session_id: String,
    },
    Send {
        session_id: String,
        prompt: String,
        #[arg(long, value_enum, default_value = "balanced")]
        mode: ModePreset,
        #[arg(long)]
        require_approval: bool,
        /// The model to use, e.g. `claude-opus`. Without it Mirk chooses, as in Studio.
        #[arg(long)]
        model: Option<String>,
        /// How hard the model thinks. Without it Mirk chooses, as in Studio.
        #[arg(long, value_enum)]
        effort: Option<EffortPreset>,
    },
    Approve {
        session_id: String,
        #[arg(long, default_value = "operator")]
        approver: String,
    },
    Watch {
        session_id: String,
    },
}

/// Token from `--token`/`MIRK_TOKEN`, else the file the local daemon wrote.
fn resolve_client_token(explicit: Option<String>) -> Option<String> {
    explicit
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(read_client_token)
}

fn announce_token_location() {
    println!(
        "  Access   : token required for /api and /ws (file: {})",
        default_token_path().display()
    );
}

/// Opens the page, or says how to open it from the computer the person sits at.
fn open_or_explain(url: &str, bind: SocketAddr) {
    if service::has_screen(service::set_to) {
        open_native_desktop_window(url);
    }
    if service::is_elsewhere(service::set_to) {
        print!("{}", service::from_elsewhere(bind, service::set_to));
    }
}

fn open_native_desktop_window(url: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let app_arg = format!("--app={url}");
        let edge_ok = std::process::Command::new("cmd")
            .args(["/C", "start", "", "msedge", &app_arg])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok();
        if !edge_ok {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn main() -> Result<()> {
    if let Some(code) = mirk_bridge::ssh_sign_in::help_ssh() {
        std::process::exit(code);
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run());
    // A question to a computer that does not answer must not hold up the end.
    runtime.shutdown_timeout(std::time::Duration::from_secs(6));
    result
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Studio {
        bind: SocketAddr::from(([127, 0, 0, 1], 7420)),
        db: None,
        no_open: false,
    });

    match command {
        Commands::Studio { bind, db, no_open } => {
            // The service can listen somewhere else.
            let service = service::where_it_runs(db.as_deref()).await;
            let bind = service.unwrap_or(bind);
            let url = format!("http://{bind}");
            let is_taken = || service::is_taken(bind);
            // A bare TCP connect only proves that *something* listens: ask /health. The first
            // question can get lost, so it is asked again when somebody is there.
            if session_client::is_mirk_running(&url).await
                || (is_taken() && session_client::is_mirk_running(&url).await)
            {
                println!("Mirk is already running: {url}");
                if !no_open {
                    open_or_explain(&url, bind);
                }
                return Ok(());
            }
            if is_taken() {
                bail!("{bind} is in use by another program (it does not answer like Mirk). Stop it or pick another address with --bind.");
            }

            validate_bind(DaemonMode::Local, bind)?;
            let token = load_or_create_token(&default_token_path())?;
            let db_path = db.unwrap_or_else(default_user_db_path);
            let store = MirkStore::open(&db_path)?;
            let state = AppState::with_token(DaemonMode::Local, store.clone(), token)?
                .with_user_integrations();
            let (addr, handle) = spawn_server_with_shutdown(bind, state, shutdown_signal()).await?;
            let live_url = format!("http://{addr}");
            println!("Mirk workspace ready: {live_url}");
            println!("  Database : {}", db_path.display());
            announce_token_location();
            println!("  Press Ctrl+C to stop");
            if !no_open {
                open_or_explain(&live_url, addr);
            }
            handle.await??;
            // last handle: closing it lets SQLite fold the WAL back into the database file
            drop(store);
            println!("Mirk stopped.");
        }

        Commands::Daemon {
            mode,
            bind,
            db,
            token,
        } => {
            let dm = match mode {
                ServerModeArg::Local => DaemonMode::Local,
                ServerModeArg::Hub => DaemonMode::Hub,
            };
            validate_bind(dm, bind)?;
            let url = format!("http://{bind}");
            let is_here = bind.ip().is_loopback() && session_client::is_mirk_running(&url).await;
            let running = if is_here {
                Some(bind)
            } else {
                service::where_it_runs(db.as_deref()).await
            };
            if let Some(at) = running {
                bail!("Mirk is already running at http://{at}. A second one needs its own address and its own database (--bind and --db).");
            }
            let token = match token {
                Some(t) => t,
                None => load_or_create_token(&default_token_path())?,
            };
            let db_path = db.unwrap_or_else(default_user_db_path);
            let store = MirkStore::open(&db_path)?;
            let mut state =
                AppState::with_token(dm, store.clone(), token)?.with_user_integrations();
            if dm == DaemonMode::Local && service::set_to("MIRK_SERVICE").is_some() {
                let folder = default_token_path().with_file_name("web");
                state = state.with_web(&folder)?;
            }
            let (addr, handle) = spawn_server_with_shutdown(bind, state, shutdown_signal()).await?;
            println!("Mirk daemon ({dm:?}) active on http://{addr}");
            println!("  Client WS : ws://{addr}/ws/client");
            println!("  Agent WS  : ws://{addr}/ws/agent");
            println!("  Database  : {}", db_path.display());
            announce_token_location();
            if dm == DaemonMode::Local && service::set_to("SSH_CONNECTION").is_some() {
                print!("{}", service::from_elsewhere(addr, service::set_to));
            }
            if dm == DaemonMode::Hub && !addr.ip().is_loopback() {
                eprintln!("WARNING: the hub listens on a network address over plain HTTP/WS. Put it behind a TLS reverse proxy (wss://) before exposing it.");
            }
            handle.await??;
            drop(store);
            println!("Mirk daemon stopped.");
        }

        Commands::Service { action } => service::run(action).await?,
        Commands::Web { action } => web::run(action).await?,

        Commands::Agent { hub, id, token } => {
            let token = resolve_client_token(token).or_else(mirk_bridge::agent_token_from_env);
            let Some(token) = token else {
                bail!("An access token is required: pass --token, set MIRK_TOKEN, or run the hub on this machine so ~/.mirk/token exists.");
            };
            let id = match id {
                Some(id) => id,
                None => load_or_create_agent_id(&default_agent_id_path())?,
            };
            if !mirk_server::auth::is_valid_agent_id(&id) {
                bail!("Agent id must be 1-64 characters of [A-Za-z0-9._-]");
            }
            // wss:// (or loopback ws://) only; the token travels as `Authorization: Bearer`
            // and never appears in the URL, the logs or this banner.
            mirk_bridge::validate_hub_url(&hub, true)?;
            std::env::set_var(mirk_bridge::AGENT_TOKEN_ENV, &token);
            let clis = discover_installed_clis();
            println!(
                "Starting Mirk Local Bridge `{id}` ({}/{}, shell={:?}, tools={:?}) -> {hub}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                ShellDialect::detect_host_default(),
                clis,
            );
            run_persistent_tunnel(BridgeConfig {
                agent_id: id,
                hub_ws_url: hub,
            })
            .await?;
        }

        Commands::Models => {
            let router = SmartRouter::new();
            println!("=== MIRK BENCHLM 8-AXIS MODEL CATALOG ({BENCHLM_ATTRIBUTION}) ===");
            println!(
                "{:<26} {:>6} {:>6} {:>6} {:>6} {:>14} {:>8} {:>9}",
                "Model", "Score", "AG", "CO", "RE", "In/Out ($/1M)", "Ctx", "Bridge"
            );
            for m in &router.benchlm_catalog {
                println!(
                    "{:<26} {:>6.1} {:>6} {:>6} {:>6} {:>14} {:>8} {:>9}",
                    m.name,
                    m.overall_score,
                    m.categories
                        .agentic
                        .map(|v| format!("{v:.0}"))
                        .unwrap_or_else(|| "-".into()),
                    m.categories
                        .coding
                        .map(|v| format!("{v:.0}"))
                        .unwrap_or_else(|| "-".into()),
                    m.categories
                        .reasoning
                        .map(|v| format!("{v:.0}"))
                        .unwrap_or_else(|| "-".into()),
                    format!("${:.2}/${:.2}", m.input_price_per_m, m.output_price_per_m),
                    format!("{}K", m.context_window_tokens / 1000),
                    m.supports_local_bridge
                );
            }
        }

        Commands::BenchSync { cache, force } => {
            let syncer = BenchLmSyncClient::default();
            let cache = cache.unwrap_or_else(default_benchlm_cache_path);
            let snap = syncer.load_or_sync(&cache, force).await;
            println!(
                "{} {} BenchLM model profiles (source updated: {}, {})",
                if snap.stale {
                    "Could not reach BenchLM. Still using"
                } else {
                    "Synced"
                },
                snap.models.len(),
                snap.source_last_updated,
                snap.attribution
            );
        }

        Commands::Route {
            prompt,
            mode,
            budget_usd,
        } => {
            let profile = classify_task(&prompt, 4_800);
            let mut router = SmartRouter::new();
            let cached_snap = BenchLmSyncClient::default()
                .load_or_sync(&default_benchlm_cache_path(), false)
                .await;
            router.replace_benchlm_catalog(cached_snap.models);

            let skills = SkillEngine::with_devsly_catalog();

            let routing_mode: RoutingMode = mode.into();
            let decomp = mirk_core::decompose_and_plan(
                &router,
                "cli-preview",
                &prompt,
                4_800,
                routing_mode,
                budget_usd,
                &HashSet::new(),
                None,
                None,
            )
            .context("No feasible AI engine found for task")?;
            let decision = &decomp.monolithic_routing;
            let skill_rep = skills.recommend(&prompt, profile.category);
            let dyn_schemas = build_dynamic_schemas_for_selection(&skill_rep);

            println!("=== MIRK BENCHLM TENSOR ROUTER & DEVSLY MCP ANALYSIS ===");
            println!(
                "Category       : {} ({:?}, complexity={:.2}, local_bridge_req={}, approval_gate={})",
                profile.category.label(),
                profile.category,
                profile.complexity,
                profile.requires_local_access,
                profile.requires_human_approval
            );
            println!(
                "Arbiter Gate   : >= {:.1} / 100.0 (Execution, Model Routing & Relay Continuity)",
                MIN_ARBITER_SCORE
            );
            if decomp.is_multi_agent {
                println!(
                    "Multi-Agent DAG: {} specialists (ΔU = {:+.4}, handoff cost = -{:.3})",
                    decomp.steps.len(),
                    decomp.net_utility_gain,
                    decomp.handoff_penalty_total
                );
                for s in &decomp.steps {
                    println!(
                        "  Step {}/{} [{:<24}] -> {:<22} [{}] (w={:.2}, U={:.4}, relay_cap={} tok)",
                        s.subtask.step_index,
                        decomp.steps.len(),
                        s.subtask.profile.category.label(),
                        s.routing.selected_model_name,
                        s.routing.selected_effort.label(),
                        s.subtask.weight,
                        s.specialist_utility,
                        s.relay_token_budget
                    );
                }
            } else {
                println!(
                    "Selected Model : {} [{}] ({} · {:?})",
                    decision.selected_model_name,
                    decision.selected_model_slug,
                    decision.selected_engine.display_name(),
                    decision.selected_model_archetype
                );
            }
            if let Some(ref arb) = decomp.recommended_arbiter {
                println!(
                    "Judge          : {} [{}] ({}) — {}",
                    arb.name,
                    arb.slug,
                    arb.engine_family.display_name(),
                    arb.role_reason
                );
            }
            if let Some(ref val_slug) = decision.value_champion_slug {
                println!("90% Value Pick : {val_slug} (Cheapest model retaining >=90% frontier capability)");
            }

            println!("\n--- Top 5 BenchLM Model Candidates U(m, T) ---");
            for (idx, m) in decision.model_rankings.iter().take(5).enumerate() {
                println!(
                    "  {}. {:<26} | feasible={:<5} | U={:>7.4} | BenchLCB={:>5.1} | ${:.5} | {:.0}ms{}",
                    idx + 1,
                    m.name,
                    m.feasible,
                    m.utility,
                    m.benchlm_lcb_score * 100.0,
                    m.estimated_cost_usd,
                    m.estimated_latency_ms,
                    if m.value_champion_90pct {
                        " [90% VALUE]"
                    } else {
                        ""
                    }
                );
            }

            println!(
                "\n--- Top-k Devsly MCP Skills ({} dynamic schemas injected; saved {} / {} tokens) ---",
                dyn_schemas.len(),
                skill_rep.saved_schema_tokens,
                skill_rep.total_pool_schema_tokens
            );
            for s in &skill_rep.recommended {
                println!(
                    "  * {:<24} Score={:.3} (cos={:.3}, R_hist={:.3}, tokens={}, confirm={})",
                    s.mcp_tool_name,
                    s.score,
                    s.cosine_sim,
                    s.r_hist,
                    s.schema_tokens,
                    s.requires_confirmation
                );
            }
        }

        Commands::Workflow => {
            let router = SmartRouter::new();
            let skills = SkillEngine::with_devsly_catalog();
            let wf = WorkflowBlueprint::default_fullstack_ship_workflow();
            let compiled = wf.compile_plan("wf-cli", &router, &skills, 4.0)?;
            println!("=== WORKFLOW DAG: {} (`{}`) ===", wf.title, compiled.slug);
            println!(
                "Total Est. Cost: ${:.5} | Total Saved MCP Schema Tokens: {}",
                compiled.total_estimated_cost_usd, compiled.total_saved_skill_tokens
            );
            for step in &compiled.topological_steps {
                println!(
                    "  Step {} [{}] {:<34} -> {:<22} (mode={:?}, budget={} tok, skills={})",
                    step.order_index,
                    step.node.id,
                    step.node.title,
                    step.routing.selected_model_name,
                    step.node.mode,
                    step.node.step_token_budget,
                    step.skills.recommended.len()
                );
            }
        }

        Commands::DevslyAuth => {
            println!("Skill suggestions from the DevSly catalog work without signing in.");
            println!("For live domain, DNS and site lookups, add a DevSly API key in Mirk Studio:");
            println!("  Provider connections -> DevSly -> paste the key (create one at https://devsly.io)");
        }

        Commands::Compress {
            target,
            step_budget,
        } => {
            let inputs = collect_source_files(&target)?;
            let plan = pack_context_within_budget(
                "Mirk Canonical System Prefix v1",
                210,
                400,
                step_budget,
                inputs,
            );
            println!("=== MIRK ULTRA TOKEN ENGINE ===");
            println!(
                "Step Budget    : {} / {} tokens (satisfied={})",
                plan.total_planned_tokens, plan.step_budget_limit, plan.budget_satisfied
            );
            println!(
                "Raw Context    : {} tokens -> Packed: {} tokens ({:.1}% saved)",
                plan.raw_uncompressed_context_tokens,
                plan.context_tokens,
                plan.compression_ratio_pct
            );
            println!("Prefix Hash    : {}", plan.prefix_cache_hash);
            for f in &plan.files {
                println!(
                    "  - {:<42} [{:?}] {} -> {} tokens",
                    f.path, f.selected_tier, f.original_tokens, f.packed_tokens
                );
            }
        }

        Commands::NormalizePath { raw_path, dialect } => {
            let target = dialect
                .map(ShellDialect::from)
                .unwrap_or_else(ShellDialect::detect_host_default);
            let norm = normalize_path_for_dialect(&raw_path, target)?;
            let quoted = quote_shell_arg(&norm, target);
            let hygienic = is_path_hygienic(&raw_path);
            println!("Dialect   : {:?}", target);
            println!("Normalized: {norm}");
            println!("Quoted    : {quoted}");
            println!("Hygienic  : {hygienic}");
        }

        Commands::Session {
            server,
            token,
            action,
        } => {
            let token = resolve_client_token(token);
            let token = token.as_deref();
            match action {
                SessionAction::Status { session_id } => {
                    let val = session_client::session_status(&server, token, &session_id).await?;
                    println!("{}", serde_json::to_string_pretty(&val)?);
                }
                SessionAction::Send {
                    session_id,
                    prompt,
                    mode,
                    require_approval,
                    model,
                    effort,
                } => {
                    let choice = session_client::Choice {
                        model,
                        effort: effort.map(Into::into),
                    };
                    let resp = session_client::session_send(
                        &server,
                        token,
                        &session_id,
                        &prompt,
                        mode.into(),
                        require_approval,
                        &choice,
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                SessionAction::Approve {
                    session_id,
                    approver,
                } => {
                    let resp =
                        session_client::session_approve(&server, token, &session_id, &approver)
                            .await?;
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                SessionAction::Watch { session_id } => {
                    session_client::watch_session(
                        &server,
                        token,
                        &session_id,
                        None,
                        |line| println!("{line}"),
                        async {
                            let _ = tokio::signal::ctrl_c().await;
                        },
                    )
                    .await?;
                }
            }
        }

        Commands::Audit => {
            // Every input below is measured by exercising the real components; dimensions
            // that cannot be measured here (tests, linter) are reported as NOT MEASURED and
            // excluded from the score instead of being granted for free.
            let measured = evaluate_measured(&self_check_inputs());
            let report = &measured.report;
            println!("=== MIRK 100-POINT ARBITER (HAKEM): SELF-CHECK ===");
            println!("Scope: Mirk's own invariants only. This is not an audit of your project.");
            for d in &report.dimensions {
                println!(
                    "  - {:<48}: {:>5.1} / {:>5.1}",
                    d.name, d.earned, d.max_points
                );
            }
            for f in &report.findings {
                println!("  ! {f}");
            }
            println!(
                "SCORE (measured dimensions only): {:.2} / 100.00 (Minimum Required: {:.1}) -> {}",
                report.total_score,
                MIN_ARBITER_SCORE,
                if report.passed {
                    "SELF-CHECK PASSED"
                } else {
                    "SELF-CHECK REJECTED"
                }
            );
            if !report.passed {
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

const MAX_SOURCE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SOURCE_FILES: usize = 5_000;
const MAX_WALK_DEPTH: usize = 32;

/// Collects source files under `target`. Symlinks are never followed (no loops, no escapes),
/// huge files and huge trees are bounded, and unreadable files are reported on stderr.
fn collect_source_files(target: &Path) -> Result<Vec<ContextFileInput>> {
    let mut files = Vec::new();
    let meta = std::fs::symlink_metadata(target)
        .with_context(|| format!("Cannot read {}", target.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "{} is a symbolic link; pass the real path",
            target.display()
        );
    }
    if meta.is_file() {
        if meta.len() > MAX_SOURCE_FILE_BYTES {
            bail!(
                "{} is larger than {} bytes",
                target.display(),
                MAX_SOURCE_FILE_BYTES
            );
        }
        let content = std::fs::read_to_string(target)
            .with_context(|| format!("Cannot read {}", target.display()))?;
        files.push(ContextFileInput {
            path: target.display().to_string(),
            full_content: content,
            git_diff: None,
            relevance: 1.0,
        });
        return Ok(files);
    }

    fn walk(dir: &Path, depth: usize, acc: &mut Vec<ContextFileInput>) -> Result<()> {
        if depth > MAX_WALK_DEPTH {
            eprintln!("skipped {} (directory nesting too deep)", dir.display());
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            if acc.len() >= MAX_SOURCE_FILES {
                eprintln!("stopped after {MAX_SOURCE_FILES} files");
                return Ok(());
            }
            let entry = entry?;
            let p = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || name_str == "target" || name_str == "node_modules" {
                continue;
            }
            // `DirEntry::file_type` does not follow symlinks
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                walk(&p, depth + 1, acc)?;
            } else if ft.is_file()
                && matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("rs" | "ts" | "tsx" | "js" | "py" | "go" | "php" | "sql" | "md")
                )
            {
                if entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX) > MAX_SOURCE_FILE_BYTES {
                    eprintln!(
                        "skipped {} (larger than {MAX_SOURCE_FILE_BYTES} bytes)",
                        p.display()
                    );
                    continue;
                }
                match std::fs::read_to_string(&p) {
                    Ok(content) => {
                        let rel = 1.0 / (1.0 + acc.len() as f64 * 0.15);
                        acc.push(ContextFileInput {
                            path: p.display().to_string(),
                            full_content: content,
                            git_diff: None,
                            relevance: rel,
                        });
                    }
                    Err(e) => eprintln!("skipped {}: {e}", p.display()),
                }
            }
        }
        Ok(())
    }

    walk(target, 0, &mut files)?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("mirk-cli-{}", uuid_like()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn uuid_like() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{n}-{}", std::process::id())
    }

    #[test]
    fn budget_arguments_are_validated() {
        assert!(parse_budget_usd("2.5").is_ok());
        for bad in ["0", "-1", "NaN", "inf", "abc"] {
            assert!(parse_budget_usd(bad).is_err(), "{bad}");
        }
        assert!(parse_step_budget("1600").is_ok());
        for bad in ["0", "-5", "x", "99999999999"] {
            assert!(parse_step_budget(bad).is_err(), "{bad}");
        }
        assert!(Cli::try_parse_from(["mirk", "route", "x", "--budget-usd", "NaN"]).is_err());
        assert!(Cli::try_parse_from(["mirk", "compress", ".", "--step-budget", "0"]).is_err());
    }

    #[test]
    fn agent_hub_url_policy_is_enforced_before_connecting() {
        assert!(mirk_bridge::validate_hub_url("ws://127.0.0.1:7420/ws/agent", true).is_ok());
        assert!(mirk_bridge::validate_hub_url("wss://hub.example/ws/agent", true).is_ok());
        assert!(mirk_bridge::validate_hub_url("ws://hub.example/ws/agent", true).is_err());
        assert!(mirk_bridge::validate_hub_url("wss://hub.example/ws/agent", false).is_err());
    }

    #[test]
    fn collecting_sources_skips_symlinks_and_big_files() {
        let d = tmp();
        std::fs::write(d.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(
            d.join("big.rs"),
            vec![b'x'; (MAX_SOURCE_FILE_BYTES + 1) as usize],
        )
        .unwrap();
        #[cfg(unix)]
        {
            // a directory loop and an escape link must not be followed
            std::os::unix::fs::symlink(&d, d.join("loop")).unwrap();
            std::os::unix::fs::symlink("/etc", d.join("etc-link")).unwrap();
        }
        let files = collect_source_files(&d).unwrap();
        assert_eq!(
            files.len(),
            1,
            "{:?}",
            files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        assert!(files[0].path.ends_with("a.rs"));
        #[cfg(unix)]
        assert!(collect_source_files(&d.join("loop")).is_err());
        assert!(collect_source_files(&d.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn explicit_token_wins_and_blank_tokens_are_ignored() {
        assert_eq!(
            resolve_client_token(Some("  abc  ".into())).as_deref(),
            Some("abc")
        );
        // blank falls through to env/file lookup, never to an empty string
        assert_ne!(
            resolve_client_token(Some("   ".into())).as_deref(),
            Some("")
        );
    }
}
